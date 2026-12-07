//! JavaScript spelling of decoded language strings. No source escape decoder
//! belongs in this layer. Both JavaScript backends share this printer.

use crate::literal::StringValue;
use std::fmt::{self, Write};

pub(crate) fn literal(value: &StringValue, quote: char) -> String {
    let capacity = value
        .as_unicode()
        .map_or_else(
            || value.as_unpaired_utf16().unwrap().len().saturating_mul(3),
            str::len,
        )
        .saturating_add(2);
    let mut out = String::with_capacity(capacity);
    out.push(quote);
    contents(&mut out, value, quote, false).unwrap();
    out.push(quote);
    out
}

/// The exact emitted byte length, without a temporary quoted string.
pub(crate) fn literal_length(value: &StringValue, quote: char) -> Option<usize> {
    crate::text_measure::measure(|out| {
        out.write_char(quote)?;
        contents(out, value, quote, false)?;
        out.write_char(quote)
    })
}

/// `after_dollar` carries the preceding cooked chunk boundary for templates.
/// The writer can enforce an output bound without allocating a temporary text.
pub(crate) fn contents(
    out: &mut impl Write,
    value: &StringValue,
    quote: char,
    mut after_dollar: bool,
) -> fmt::Result {
    debug_assert!(matches!(quote, '\'' | '"' | '`'));
    if let Some(value) = value.as_unicode() {
        return unicode_contents(out, value, quote, after_dollar);
    } else {
        // Keep lone surrogates exact; valid pairs can use their UTF-8 spelling.
        // Each decoded segment is independent after a surrogate escape.
        for ch in char::decode_utf16(value.as_unpaired_utf16().unwrap().iter().copied()) {
            match ch {
                Ok(ch) => {
                    character(out, ch, quote, after_dollar)?;
                    after_dollar = ch == '$';
                }
                Err(error) => {
                    write!(out, "\\u{:04x}", error.unpaired_surrogate())?;
                    after_dollar = false;
                }
            }
        }
    }
    Ok(())
}

/// Borrowed UTF-8 spellings, including generated specifiers and export names.
pub(crate) fn unicode_contents(
    out: &mut impl Write,
    value: &str,
    quote: char,
    mut after_dollar: bool,
) -> fmt::Result {
    debug_assert!(matches!(quote, '\'' | '"' | '`'));
    for ch in value.chars() {
        character(out, ch, quote, after_dollar)?;
        after_dollar = ch == '$';
    }
    Ok(())
}

fn character(out: &mut impl Write, ch: char, quote: char, after_dollar: bool) -> fmt::Result {
    match ch {
        ch if ch == quote => {
            out.write_char('\\')?;
            out.write_char(ch)
        }
        '{' if quote == '`' && after_dollar => out.write_str("\\{"),
        '\\' => out.write_str("\\\\"),
        // A template literal holds both raw (a raw `\r` would cook to `\n`).
        '\n' | '\t' if quote == '`' => out.write_char(ch),
        '\n' => out.write_str("\\n"),
        '\r' => out.write_str("\\r"),
        '\t' => out.write_str("\\t"),
        '\u{8}' => out.write_str("\\b"),
        '\u{c}' => out.write_str("\\f"),
        ch if ch < ' ' => write!(out, "\\u{:04x}", ch as u32),
        ch => out.write_char(ch),
    }
}

/// Whether `value` prints shorter as a template literal than in `quote`:
/// newlines, tabs and `quote` itself cost an escape outside a template;
/// a backtick and the `{` of `${` cost one inside. Only a string with a
/// newline or tab qualifies: the delimiter of any other string stays the
/// `quotes` family's choice, which a codec judges.
pub(crate) fn template_shorter(value: &StringValue, quote: char) -> bool {
    let mut lines = 0usize;
    let mut saved = 0usize;
    let mut cost = 0usize;
    let mut after_dollar = false;
    let mut count = |ch: char| {
        match ch {
            '\n' | '\t' => lines += 1,
            '`' => cost += 1,
            '{' if after_dollar => cost += 1,
            ch if ch == quote => saved += 1,
            _ => {}
        }
        after_dollar = ch == '$';
    };
    match value.as_unicode() {
        Some(text) => text.chars().for_each(&mut count),
        None => char::decode_utf16(value.as_unpaired_utf16().unwrap().iter().copied())
            .for_each(|ch| count(ch.unwrap_or('\u{fffd}'))),
    }
    lines > 0 && lines + saved > cost
}
