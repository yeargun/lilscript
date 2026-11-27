//! Fail-closed ECMAScript 2022 regular-expression literal construction.
//!
//! This is deliberately an accepting subset, not a second regular-expression
//! engine. A rejected pattern remains a `RegExp` constructor at the call site,
//! which preserves the runtime position of syntax errors. Accepted patterns
//! use only grammar whose constructor and literal forms have the same meaning.

const MAX_GROUP_DEPTH: usize = 128;

/// Return a literal for decoded pattern/flag values in the proven ES2022
/// subset. Rejection preserves the runtime constructor and its syntax errors.
pub(crate) fn literal_from_decoded(pattern: &str, flags: &str) -> Option<String> {
    let parsed_flags = RegexFlags::parse(flags)?;
    if !PatternValidator::new(pattern, parsed_flags.unicode).validate() {
        return None;
    }

    let body = serialize_literal_body(pattern, parsed_flags.unicode)?;
    Some(format!("/{body}/{flags}"))
}

/// `literal_from_decoded`, extended to the complete pattern grammar of an
/// ES2018 or later output: named groups, lookbehind and property escapes.
/// Outside the proven subset a literal is emitted only when the standard
/// literal grammar accepts its serialized body. Serializing changes only `/`
/// and raw line terminators into escapes of the same characters, so an
/// accepted literal means what the constructor would have built, and a
/// pattern the constructor rejects never becomes an early error.
pub(crate) fn literal_from_decoded_checked(
    pattern: &str,
    flags: &str,
    es2018: bool,
) -> Option<String> {
    if let Some(literal) = literal_from_decoded(pattern, flags) {
        return Some(literal);
    }
    if !es2018 {
        return None;
    }
    let parsed_flags = RegexFlags::parse(flags)?;
    let body = serialize_literal_body(pattern, parsed_flags.unicode)?;
    let allocator = oxc_allocator::Allocator::default();
    oxc_regular_expression::LiteralParser::new(
        &allocator,
        &body,
        Some(flags),
        oxc_regular_expression::Options::default(),
    )
    .parse()
    .ok()?;
    Some(format!("/{body}/{flags}"))
}

#[derive(Debug, Clone, Copy)]
struct RegexFlags {
    unicode: bool,
}

impl RegexFlags {
    fn parse(flags: &str) -> Option<Self> {
        let mut seen = 0u8;
        let mut unicode = false;
        for flag in flags.chars() {
            let bit = match flag {
                'd' => 1 << 0,
                'g' => 1 << 1,
                'i' => 1 << 2,
                'm' => 1 << 3,
                's' => 1 << 4,
                'u' => {
                    unicode = true;
                    1 << 5
                }
                'y' => 1 << 6,
                // Unicode sets are newer than the ES2022 output contract.
                _ => return None,
            };
            if seen & bit != 0 {
                return None;
            }
            seen |= bit;
        }
        Some(Self { unicode })
    }
}

#[derive(Debug, Clone, Copy)]
enum ClassAtom {
    /// A single code point and therefore a valid range endpoint.
    Single(u32),
    /// A character set, backreference, or non-Unicode astral spelling.
    NonRange,
}

struct PatternValidator<'a> {
    pattern: &'a str,
    position: usize,
    unicode: bool,
    captures: usize,
    decimal_backreferences: Vec<(usize, usize)>,
}

impl<'a> PatternValidator<'a> {
    fn new(pattern: &'a str, unicode: bool) -> Self {
        Self {
            pattern,
            position: 0,
            unicode,
            captures: 0,
            decimal_backreferences: Vec::new(),
        }
    }

    fn validate(mut self) -> bool {
        self.parse_disjunction(0)
            && self.at_end()
            && self
                .decimal_backreferences
                .iter()
                .all(|(start, end)| decimal_at_most(&self.pattern[*start..*end], self.captures))
    }

    fn parse_disjunction(&mut self, depth: usize) -> bool {
        if !self.parse_alternative(depth) {
            return false;
        }
        while self.consume('|') {
            if !self.parse_alternative(depth) {
                return false;
            }
        }
        true
    }

    fn parse_alternative(&mut self, depth: usize) -> bool {
        while !self.at_end() && !matches!(self.peek(), Some('|' | ')')) {
            if !self.parse_term(depth) {
                return false;
            }
        }
        true
    }

    fn parse_term(&mut self, depth: usize) -> bool {
        if self.consume('^') || self.consume('$') {
            return !self.next_starts_quantifier();
        }
        if self.starts_with(r"\b") || self.starts_with(r"\B") {
            self.position += 2;
            return !self.next_starts_quantifier();
        }
        if self.starts_with("(?=") || self.starts_with("(?!") {
            self.position += 3;
            if !self.parse_group_body(depth) {
                return false;
            }
            // Quantified lookahead is an Annex-B-only production. Keeping it
            // as a constructor avoids making the accepted grammar mode-dependent.
            return !self.next_starts_quantifier();
        }
        if !self.parse_atom(depth) {
            return false;
        }
        self.parse_optional_quantifier()
    }

    fn parse_atom(&mut self, depth: usize) -> bool {
        match self.peek() {
            Some('.') => {
                self.advance();
                true
            }
            Some('[') => self.parse_character_class(),
            Some('\\') => self.parse_escape(false).is_some(),
            Some('(') => {
                self.advance();
                if self.consume('?') {
                    if !self.consume(':') {
                        return false;
                    }
                } else {
                    self.captures += 1;
                }
                self.parse_group_body(depth)
            }
            Some(character)
                if !is_pattern_syntax(character) && !unsupported_raw_control(character) =>
            {
                self.advance();
                true
            }
            _ => false,
        }
    }

    fn parse_group_body(&mut self, depth: usize) -> bool {
        if depth >= MAX_GROUP_DEPTH {
            return false;
        }
        self.parse_disjunction(depth + 1) && self.consume(')')
    }

    fn parse_optional_quantifier(&mut self) -> bool {
        match self.peek() {
            Some('*' | '+' | '?') => {
                self.advance();
            }
            Some('{') => {
                if !self.parse_braced_quantifier() {
                    return false;
                }
            }
            _ => return true,
        }
        self.consume('?');
        !self.next_starts_quantifier()
    }

    fn parse_braced_quantifier(&mut self) -> bool {
        if !self.consume('{') {
            return false;
        }
        let minimum_start = self.position;
        self.consume_decimal_digits();
        let minimum_end = self.position;
        if minimum_start == minimum_end {
            return false;
        }
        if self.consume('}') {
            return true;
        }
        if !self.consume(',') {
            return false;
        }
        let maximum_start = self.position;
        self.consume_decimal_digits();
        let maximum_end = self.position;
        if !self.consume('}') {
            return false;
        }
        maximum_start == maximum_end
            || decimal_not_greater(
                &self.pattern[minimum_start..minimum_end],
                &self.pattern[maximum_start..maximum_end],
            )
    }

    fn parse_character_class(&mut self) -> bool {
        if !self.consume('[') {
            return false;
        }
        self.consume('^');
        if self.consume(']') {
            return true;
        }

        let mut at_start = true;
        while !self.at_end() {
            if self.consume(']') {
                return true;
            }
            if self.peek() == Some('-') {
                if !at_start && !self.followed_by_closing_bracket() {
                    return false;
                }
                self.advance();
                at_start = false;
                continue;
            }

            let Some(left) = self.parse_class_atom() else {
                return false;
            };
            at_start = false;
            if self.peek() != Some('-') || self.followed_by_closing_bracket() {
                continue;
            }
            self.advance();
            let Some(right) = self.parse_class_atom() else {
                return false;
            };
            match (left, right) {
                (ClassAtom::Single(left), ClassAtom::Single(right)) if left <= right => {}
                _ => return false,
            }
        }
        false
    }

    fn parse_class_atom(&mut self) -> Option<ClassAtom> {
        if self.peek() == Some('\\') {
            return self.parse_escape(true);
        }
        let character = self.peek()?;
        if matches!(character, ']' | '-' | '[') || unsupported_raw_control(character) {
            return None;
        }
        self.advance();
        if self.unicode || character as u32 <= 0xffff {
            Some(ClassAtom::Single(character as u32))
        } else {
            // Without `u`, an astral spelling is two UTF-16 code units. It is
            // safe as an ordinary class member but not proven as a range end.
            Some(ClassAtom::NonRange)
        }
    }

    fn parse_escape(&mut self, in_class: bool) -> Option<ClassAtom> {
        if !self.consume('\\') {
            return None;
        }
        let escaped = self.advance()?;
        match escaped {
            'b' if in_class => Some(ClassAtom::Single(0x08)),
            'b' | 'B' => None,
            'd' | 'D' | 's' | 'S' | 'w' | 'W' => Some(ClassAtom::NonRange),
            'f' => Some(ClassAtom::Single(0x0c)),
            'n' => Some(ClassAtom::Single(0x0a)),
            'r' => Some(ClassAtom::Single(0x0d)),
            't' => Some(ClassAtom::Single(0x09)),
            'v' => Some(ClassAtom::Single(0x0b)),
            'c' => {
                let letter = self.advance()?;
                if !letter.is_ascii_alphabetic() {
                    return None;
                }
                Some(ClassAtom::Single(
                    (letter.to_ascii_uppercase() as u32) & 0x1f,
                ))
            }
            '0' => {
                if self.peek().is_some_and(|next| next.is_ascii_digit()) {
                    return None;
                }
                Some(ClassAtom::Single(0))
            }
            'x' => self.parse_fixed_hex(2).map(ClassAtom::Single),
            'u' if self.unicode && self.consume('{') => {
                let start = self.position;
                while self.peek().is_some_and(|next| next.is_ascii_hexdigit()) {
                    self.advance();
                }
                let end = self.position;
                if start == end || end - start > 6 || !self.consume('}') {
                    return None;
                }
                let value = u32::from_str_radix(&self.pattern[start..end], 16).ok()?;
                (value <= 0x10ffff).then_some(ClassAtom::Single(value))
            }
            'u' => self.parse_fixed_hex(4).map(ClassAtom::Single),
            '1'..='9' if !in_class => {
                let start = self.position - escaped.len_utf8();
                self.consume_decimal_digits();
                self.decimal_backreferences.push((start, self.position));
                Some(ClassAtom::NonRange)
            }
            character if valid_identity_escape(character, in_class) => {
                Some(ClassAtom::Single(character as u32))
            }
            _ => None,
        }
    }

    fn parse_fixed_hex(&mut self, digits: usize) -> Option<u32> {
        let start = self.position;
        for _ in 0..digits {
            if !self.peek().is_some_and(|next| next.is_ascii_hexdigit()) {
                return None;
            }
            self.advance();
        }
        u32::from_str_radix(&self.pattern[start..self.position], 16).ok()
    }

    fn consume_decimal_digits(&mut self) {
        while self.peek().is_some_and(|next| next.is_ascii_digit()) {
            self.advance();
        }
    }

    fn next_starts_quantifier(&self) -> bool {
        matches!(self.peek(), Some('*' | '+' | '?' | '{'))
    }

    fn followed_by_closing_bracket(&self) -> bool {
        self.remaining()
            .strip_prefix('-')
            .is_some_and(|rest| rest.starts_with(']'))
    }

    fn starts_with(&self, value: &str) -> bool {
        self.remaining().starts_with(value)
    }

    fn consume(&mut self, expected: char) -> bool {
        if self.peek() != Some(expected) {
            return false;
        }
        self.advance();
        true
    }

    fn peek(&self) -> Option<char> {
        self.remaining().chars().next()
    }

    fn advance(&mut self) -> Option<char> {
        let character = self.peek()?;
        self.position += character.len_utf8();
        Some(character)
    }

    fn remaining(&self) -> &'a str {
        &self.pattern[self.position..]
    }

    fn at_end(&self) -> bool {
        self.position == self.pattern.len()
    }
}

fn is_pattern_syntax(character: char) -> bool {
    matches!(
        character,
        '^' | '$' | '\\' | '.' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|'
    )
}

fn valid_identity_escape(character: char, in_class: bool) -> bool {
    matches!(
        character,
        '^' | '$' | '\\' | '.' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | '/'
    ) || (in_class && character == '-')
}

fn unsupported_raw_control(character: char) -> bool {
    character.is_control() && !matches!(character, '\n' | '\r')
}

fn decimal_at_most(value: &str, maximum: usize) -> bool {
    decimal_not_greater(value, &maximum.to_string())
}

fn decimal_not_greater(left: &str, right: &str) -> bool {
    let left = left.trim_start_matches('0');
    let right = right.trim_start_matches('0');
    let left = if left.is_empty() { "0" } else { left };
    let right = if right.is_empty() { "0" } else { right };
    left.len() < right.len() || (left.len() == right.len() && left <= right)
}

fn serialize_literal_body(pattern: &str, unicode: bool) -> Option<String> {
    if pattern.is_empty() {
        return Some("(?:)".to_string());
    }

    let mut body = String::with_capacity(pattern.len());
    let mut escaped = false;
    // Inside a character class a `/` needs no escape, and the constructor's
    // `source` keeps it bare there (it escapes a `/` only outside one), so
    // the literal leaves it bare: `source` stays what the program reads.
    let mut class = false;
    for character in pattern.chars() {
        if escaped {
            // A constructor may contain an identity-escaped line terminator
            // in legacy mode. Its literal must use a lexical escape. In
            // Unicode mode that constructor throws: never repair it into a
            // valid literal before the pattern grammar gets to reject it.
            let line = match character {
                '\n' => Some("n"),
                '\r' => Some("r"),
                '\u{2028}' => Some("u2028"),
                '\u{2029}' => Some("u2029"),
                _ => None,
            };
            if let Some(line) = line {
                if unicode {
                    return None;
                }
                body.push_str(line);
            } else {
                body.push(character);
            }
            escaped = false;
            continue;
        }
        match character {
            '\\' => {
                body.push('\\');
                escaped = true;
            }
            '[' if !class => {
                class = true;
                body.push('[');
            }
            ']' if class => {
                class = false;
                body.push(']');
            }
            '/' if class => body.push('/'),
            '/' => body.push_str(r"\/"),
            '\n' => body.push_str(r"\n"),
            '\r' => body.push_str(r"\r"),
            '\u{2028}' => body.push_str(r"\u2028"),
            '\u{2029}' => body.push_str(r"\u2029"),
            _ => body.push(character),
        }
    }
    Some(body)
}

#[cfg(test)]
mod tests {
    use super::literal_from_decoded;
    use super::literal_from_decoded_checked;

    /// A literal's `source` is the constructor's: a `/` is escaped outside a
    /// character class and left bare inside one.
    #[test]
    fn a_slash_is_escaped_only_outside_a_class() {
        assert_eq!(
            literal_from_decoded("a/b[+/=]c", "").as_deref(),
            Some(r"/a\/b[+/=]c/")
        );
        assert_eq!(
            literal_from_decoded(r"[\]/]/", "").as_deref(),
            Some(r"/[\]/]\//")
        );
    }

    #[test]
    fn the_checked_form_accepts_es2018_grammar_and_refuses_invalid_patterns() {
        let checked =
            |pattern: &str, flags: &str| literal_from_decoded_checked(pattern, flags, true);
        assert_eq!(
            checked(r"[\p{L}\p{N}]", "u").as_deref(),
            Some(r"/[\p{L}\p{N}]/u")
        );
        assert_eq!(
            checked(r"(?<a>`+)[^`]+\k<a>(?!`)", "").as_deref(),
            Some(r"/(?<a>`+)[^`]+\k<a>(?!`)/")
        );
        assert_eq!(checked(r"(?<!a)b", "").as_deref(), Some(r"/(?<!a)b/"));
        assert_eq!(checked(r"a\:b", "").as_deref(), Some(r"/a\:b/"));
        assert_eq!(checked("a/b", "g").as_deref(), Some(r"/a\/b/g"));
        // Invalid in every mode: the constructor must keep throwing at run time.
        assert_eq!(checked("(", ""), None);
        assert_eq!(checked(r"\p{Nope}", "u"), None);
        assert_eq!(checked(r"a\:b", "u"), None);
        assert_eq!(checked("a", "gg"), None);
        // An older output keeps the proven subset only.
        assert_eq!(literal_from_decoded_checked(r"(?<!a)b", "", false), None);
        for (line, escaped) in [
            ('\n', "n"),
            ('\r', "r"),
            ('\u{2028}', "u2028"),
            ('\u{2029}', "u2029"),
        ] {
            let pattern = format!("\\{line}");
            assert_eq!(checked(&pattern, ""), Some(format!("/\\{escaped}/")));
            assert_eq!(checked(&pattern, "u"), None);
        }
    }

    fn literal(pattern: &str, flags: &str) -> Option<String> {
        literal_from_decoded(pattern, flags)
    }

    #[test]
    fn accepts_structured_es2022_patterns() {
        let arithmetic = r"^(?:([+-])=|)([+-]?(?:\d*\.|)\d+(?:[eE][+-]?\d+|))([a-z%]*)$";
        assert_eq!(literal(arithmetic, "i"), Some(format!("/{arithmetic}/i")));

        let markup = r"^<([a-z][^\/\0>]*)>(?:<\/\1>|)$";
        assert_eq!(literal(markup, "i"), Some(format!("/{markup}/i")));

        let headers = r"^(.*?):[ \t]*([^\r\n]*)$";
        assert_eq!(literal(headers, "mg"), Some(format!("/{headers}/mg")));

        assert_eq!(literal(r"\1(a)", "u"), Some(r"/\1(a)/u".to_string()));
    }

    #[test]
    fn serializes_literal_lexical_boundaries_without_changing_pattern_source() {
        assert_eq!(literal("", ""), Some("/(?:)/".to_string()));
        assert_eq!(literal("^//", ""), Some(r"/^\/\//".to_string()));
        assert_eq!(literal(r"^\/$", ""), Some(r"/^\/$/".to_string()));
        assert_eq!(
            literal("\n\r\u{2028}\u{2029}", ""),
            Some(r"/\n\r\u2028\u2029/".to_string())
        );
        assert_eq!(literal("\t", ""), None);
    }

    #[test]
    fn accepts_classes_ranges_escapes_and_quantifiers() {
        for pattern in [
            r"[\0-\x1f\x7f]|[^\/\w-]",
            r"(?:\cA|\u0041|\x41|\n){2,4}?",
            r"a{2,}|b{999999999999999999999999}",
            r"[]|[^]",
            r"[-a]|[a-]|[\-]",
        ] {
            assert_eq!(
                literal(pattern, ""),
                Some(format!("/{pattern}/")),
                "{pattern}"
            );
        }
        assert_eq!(
            literal(r"\u{1f600}+", "u"),
            Some(r"/\u{1f600}+/u".to_string())
        );
    }

    #[test]
    fn rejects_invalid_or_unproven_patterns_and_flags() {
        for pattern in [
            "[",
            "(",
            ")",
            r"\",
            "*a",
            "a{2,1}",
            "[z-a]",
            r"[\d-a]",
            r"\2(a)",
            r"\01",
            r"(?<name>a)\k<name>",
            r"(?<=a)b",
            r"\p{L}",
            "a{}",
        ] {
            assert_eq!(literal(pattern, "u"), None, "{pattern}");
        }

        assert!(literal("sale", "dgimsuy").is_some());
        for flags in ["gg", "v", "uv", "z", "I"] {
            assert_eq!(literal("sale", flags), None, "{flags}");
        }
    }

    #[test]
    fn decoded_patterns_are_not_interpreted_as_source_string_escapes() {
        assert_eq!(literal(r"\d{2,4}", "gi"), Some(r"/\d{2,4}/gi".to_owned()));
        // This valid control remains outside the literal admission subset.
        assert_eq!(literal("\u{b}", ""), None);
    }
}
