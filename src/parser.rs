use crate::ast::ExprKind;
use admission::{ArenaVec as BumpVec, TokenStorage};
use bumpalo::Bump;

use crate::ast::{
    precedence, Argument, ArrayBinding, ArrayElement, ArrowBody, AssignmentOp, BinaryOp,
    CatchBinding, CatchClause, ClassDecl, ClassMember, ConstructorDecl, DynamicBinaryOp,
    DynamicUnaryOp, EnumDecl, ExportDecl, ExportKind, Expr, ExternClassDecl, ExternClassMember,
    ExternConstructorDecl, ExternDecl, ExternGlobalDecl, FieldDecl, ForInitializer,
    ForeignImportDecl, FunctionDecl, Ident, ImportDecl, ImportSpecifier, Item, MatchArm,
    MatchPattern, Param, ParamRole, ParameterType, Program, RecordBinding, RecordElement,
    RecordEntry, RegionPolicy, Stmt, StructDecl, TemplatePart, TypeKind, TypeRef, UnaryOp,
    UpdateOp, VarDecl,
};
use crate::lexer::{AdmittedLexError, LexError, Token, TokenKind};
use crate::primitive::ParameterPassing;
use crate::span::Span;

#[path = "parser_admission.rs"]
mod admission;
#[cfg(test)]
pub(crate) use admission::admitted_arena_activity_for_test;
pub(crate) use admission::{AdmittedArena, AdmittedParseError, BorrowedArena, ParsedSources};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    pub span: Span,
    pub message: String,
}

impl ParseError {
    fn new(span: Span, message: impl Into<String>) -> Self {
        Self {
            span,
            message: message.into(),
        }
    }

    pub const fn span(&self) -> Span {
        self.span
    }
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} at byte range {}..{}",
            self.message, self.span.start, self.span.end
        )
    }
}

impl std::error::Error for ParseError {}

impl From<LexError> for ParseError {
    fn from(value: LexError) -> Self {
        Self {
            span: value.span,
            message: value.message,
        }
    }
}

pub fn parse_source<'arena, 'src>(
    arena: &'arena Bump,
    source: &'src str,
) -> Result<Program<'arena, 'src>, ParseError> {
    Parser::new(arena, source)?.parse_program()
}

pub struct Parser<'arena, 'src>(ParserCore<'arena, 'src, 'arena>);

impl<'arena, 'src> Parser<'arena, 'src> {
    pub fn new(arena: &'arena Bump, source: &'src str) -> Result<Self, ParseError> {
        ParserCore::new(arena, source, None)
            .map(Self)
            .map_err(AdmittedParseError::inspection)
    }

    pub fn parse_program(self) -> Result<Program<'arena, 'src>, ParseError> {
        self.0
            .parse_program()
            .map_err(AdmittedParseError::inspection)
    }
}

struct ParserCore<'arena, 'src, 'admission> {
    arena: &'arena Bump,
    admission: Option<&'admission dyn admission::Admission>,
    source: &'arena crate::ast::SourceNodes,
    tokens: TokenStorage<'admission, 'src>,
    cursor: usize,
    source_len: usize,
    last_split_span: Option<Span>,
    /// Parsing the type of `value is T` or `value as T`, where a `?` that
    /// an operand follows starts a conditional expression instead of a
    /// nullable suffix: `v is string ? 1 : 2`.
    expression_type: bool,
}

impl<'arena, 'src, 'admission> ParserCore<'arena, 'src, 'admission> {
    fn new(
        arena: &'arena Bump,
        source: &'src str,
        admission: Option<&'admission dyn admission::Admission>,
    ) -> Result<Self, AdmittedParseError> {
        Self::new_fragment(
            arena,
            source,
            0,
            admission::alloc(arena, admission, crate::ast::SourceNodes::default())?,
            admission,
        )
    }

    fn new_fragment(
        arena: &'arena Bump,
        source: &'src str,
        base_offset: usize,
        nodes: &'arena crate::ast::SourceNodes,
        admission: Option<&'admission dyn admission::Admission>,
    ) -> Result<Self, AdmittedParseError> {
        let mut tokens = TokenStorage::new(source, admission).map_err(|error| match error {
            AdmittedLexError::Syntax(error) => AdmittedParseError::Syntax(ParseError {
                span: Span::new(error.span.start + base_offset, error.span.end + base_offset),
                message: error.message,
            }),
            AdmittedLexError::Resource(error) => AdmittedParseError::Resource(error),
        })?;
        if base_offset != 0 {
            for token in tokens.iter_mut() {
                token.span =
                    Span::new(token.span.start + base_offset, token.span.end + base_offset);
            }
        }
        Ok(Self {
            arena,
            admission,
            source: nodes,
            tokens,
            cursor: 0,
            source_len: source.len() + base_offset,
            last_split_span: None,
            expression_type: false,
        })
    }

    pub fn parse_program(mut self) -> Result<Program<'arena, 'src>, AdmittedParseError> {
        let start = self.peek_span().unwrap_or_else(|| Span::empty(0));
        let mut items = BumpVec::new_in(self.arena, self.admission);
        let mut imports = BumpVec::new_in(self.arena, self.admission);
        let mut foreign_imports = BumpVec::new_in(self.arena, self.admission);
        let mut exports = BumpVec::new_in(self.arena, self.admission);

        while !self.is_at_end() {
            if self.check(|kind| matches!(kind, TokenKind::Import))
                && !self.check_next(|kind| matches!(kind, TokenKind::LParen))
            {
                self.advance();
                if self.match_kind(|kind| matches!(kind, TokenKind::Extern)) {
                    foreign_imports.push(self.parse_foreign_import_after_keyword()?)?;
                } else {
                    imports.push(self.parse_import_after_keyword()?)?;
                }
                continue;
            }
            if self.match_kind(|kind| matches!(kind, TokenKind::Export)) {
                let export_start = self.previous_span();
                if self.match_kind(|kind| matches!(kind, TokenKind::LBrace)) {
                    self.parse_export_list_after_open(export_start, &mut exports)?;
                    continue;
                }
                if matches!(self.peek_kind(), Some(TokenKind::Ident("constructor"))) {
                    self.advance();
                    let local =
                        self.expect_ident("expected class name after `export constructor`")?;
                    let exported = if self.match_kind(|kind| matches!(kind, TokenKind::As)) {
                        self.expect_ident("expected export alias after `as`")?
                    } else {
                        local
                    };
                    let semi = self.expect_semicolon()?;
                    exports.push(ExportDecl {
                        local,
                        exported,
                        kind: ExportKind::ConstructorValue,
                        span: export_start.merge(semi.span),
                    })?;
                    continue;
                }
                let item = self.parse_item()?;
                let local = exported_item_name(&item).ok_or_else(|| {
                    AdmittedParseError::new(item.span(), "only declarations can be exported")
                })?;
                exports.push(ExportDecl {
                    local,
                    exported: local,
                    kind: ExportKind::Binding,
                    span: export_start.merge(item.span()),
                })?;
                items.push(item)?;
                continue;
            }
            items.push(self.parse_item()?)?;
        }

        let end = items
            .last()
            .map(Item::span)
            .unwrap_or_else(|| Span::empty(self.source_len));
        let span = if items.is_empty() {
            Span::empty(0)
        } else {
            start.merge(end)
        };
        Ok(Program::new(
            self.source.finish(),
            crate::ast::ProgramData {
                imports: imports.into_bump_slice(),
                foreign_imports: foreign_imports.into_bump_slice(),
                exports: exports.into_bump_slice(),
                items: items.into_bump_slice(),
                span,
            },
        ))
    }

    fn parse_foreign_import_after_keyword(
        &mut self,
    ) -> Result<ForeignImportDecl<'arena, 'src>, AdmittedParseError> {
        let start = self.previous_span();
        if let Some(TokenKind::StringLiteral(raw)) = self.peek_kind() {
            let source = strip_quotes(raw);
            self.advance();
            let semi = self.expect_semicolon()?;
            return Ok(ForeignImportDecl {
                specifiers: &[],
                source,
                span: start.merge(semi.span),
            });
        }
        let specifiers = self.parse_import_specifiers()?;
        let (source, end) = self.parse_import_source()?;
        Ok(ForeignImportDecl {
            specifiers,
            source,
            span: start.merge(end),
        })
    }

    fn parse_import_after_keyword(
        &mut self,
    ) -> Result<ImportDecl<'arena, 'src>, AdmittedParseError> {
        let start = self.previous_span();
        if let Some(TokenKind::StringLiteral(raw)) = self.peek_kind() {
            let source = strip_quotes(raw);
            self.advance();
            let semi = self.expect_semicolon()?;
            return Ok(ImportDecl {
                specifiers: &[],
                source,
                span: start.merge(semi.span),
            });
        }

        let specifiers = self.parse_import_specifiers()?;
        let (source, end) = self.parse_import_source()?;
        Ok(ImportDecl {
            specifiers,
            source,
            span: start.merge(end),
        })
    }

    fn parse_import_specifiers(
        &mut self,
    ) -> Result<&'arena [ImportSpecifier<'src>], AdmittedParseError> {
        self.expect(
            |kind| matches!(kind, TokenKind::LBrace),
            "expected `{` after import",
        )?;
        let mut specifiers = BumpVec::new_in(self.arena, self.admission);
        if !self.check(|kind| matches!(kind, TokenKind::RBrace)) {
            loop {
                // Module export names are IdentifierNames, not local binding
                // identifiers. A keyword export such as `number` requires a
                // local alias so it cannot become an unusable source binding.
                let binding_name = matches!(
                    self.peek_kind(),
                    Some(TokenKind::Ident(_) | TokenKind::From)
                );
                let imported = self.expect_property_ident("expected imported name")?;
                let local = if self.match_kind(|kind| matches!(kind, TokenKind::As)) {
                    self.expect_ident("expected local alias after `as`")?
                } else if binding_name {
                    imported
                } else {
                    return Err(AdmittedParseError::new(
                        imported.span,
                        "a keyword import requires a local alias with `as`",
                    ));
                };
                specifiers.push(ImportSpecifier { imported, local })?;
                if !self.match_kind(|kind| matches!(kind, TokenKind::Comma)) {
                    break;
                }
            }
        }
        self.expect(
            |kind| matches!(kind, TokenKind::RBrace),
            "expected `}` after import names",
        )?;
        Ok(specifiers.into_bump_slice())
    }

    fn parse_import_source(&mut self) -> Result<(&'src str, Span), AdmittedParseError> {
        self.expect(
            |kind| matches!(kind, TokenKind::From),
            "expected `from` after import names",
        )?;
        let path = self
            .advance()
            .ok_or_else(|| self.error_here("expected module path after `from`"))?;
        let TokenKind::StringLiteral(raw) = path.kind else {
            return Err(AdmittedParseError::new(
                path.span,
                "expected string module path after `from`",
            ));
        };
        let semi = self.expect_semicolon()?;
        Ok((strip_quotes(raw), semi.span))
    }

    fn parse_export_list_after_open(
        &mut self,
        start: Span,
        exports: &mut BumpVec<'arena, 'admission, ExportDecl<'src>>,
    ) -> Result<(), AdmittedParseError> {
        if !self.check(|kind| matches!(kind, TokenKind::RBrace)) {
            loop {
                let local = self.expect_ident("expected exported name")?;
                let exported = if self.match_kind(|kind| matches!(kind, TokenKind::As)) {
                    self.expect_property_ident("expected export alias after `as`")?
                } else {
                    local
                };
                exports.push(ExportDecl {
                    local,
                    exported,
                    kind: ExportKind::Binding,
                    span: start.merge(exported.span),
                })?;
                if !self.match_kind(|kind| matches!(kind, TokenKind::Comma)) {
                    break;
                }
            }
        }
        self.expect(
            |kind| matches!(kind, TokenKind::RBrace),
            "expected `}` after export names",
        )?;
        self.expect_semicolon()?;
        Ok(())
    }

    /// `@name` attributes preceding a declaration. Unknown names are rejected
    /// rather than ignored: an attribute that silently does nothing is worse
    /// than one that does not compile, because the author believes it worked.
    fn parse_region_policy(&mut self) -> Result<RegionPolicy, AdmittedParseError> {
        let mut region = RegionPolicy::default();
        while self.match_kind(|kind| matches!(kind, TokenKind::At)) {
            let name = self.expect_ident("expected attribute name after `@`")?;
            match name.name {
                "pool" => {
                    if region.pool_strings {
                        return Err(AdmittedParseError::new(
                            name.span,
                            "duplicate `@pool` attribute",
                        ));
                    }
                    region.pool_strings = true;
                }
                "choose" => {
                    use crate::representation::{AltId, RegionalChoices};
                    self.expect(
                        |kind| matches!(kind, TokenKind::LParen),
                        "expected `(` after `@choose`",
                    )?;
                    let family = self.expect_ident("expected a regional choice family")?;
                    let Some(choice) = RegionalChoices::named(family.name) else {
                        return Err(AdmittedParseError::new(family.span,
                            "unknown or nonregional choice family; use a documented @choose spelling family, or TOML for whole-program behavior"));
                    };
                    self.expect(
                        |kind| matches!(kind, TokenKind::Eq),
                        "expected `=` after choice family",
                    )?;
                    let token = self
                        .advance()
                        .ok_or_else(|| self.error_here("expected alternative 0 or 1"))?;
                    let alternative = match token.kind {
                        TokenKind::IntLiteral(0) => AltId(0),
                        TokenKind::IntLiteral(1) => AltId(1),
                        _ => return Err(AdmittedParseError::new(
                            token.span,
                            "regional choice alternative must be 0 (canonical) or 1 (alternative)",
                        )),
                    };
                    if !region.choices.insert(choice, alternative) {
                        return Err(AdmittedParseError::new(
                            family.span,
                            "duplicate regional choice family",
                        ));
                    }
                    self.expect(
                        |kind| matches!(kind, TokenKind::RParen),
                        "expected `)` after regional choice",
                    )?;
                }
                other => {
                    return Err(AdmittedParseError::new(
                        name.span,
                        format!("unknown region attribute `@{other}`; known attributes: `@pool`, `@choose`"),
                    ));
                }
            }
        }
        Ok(region)
    }

    fn parse_item(&mut self) -> Result<Item<'arena, 'src>, AdmittedParseError> {
        let region = self.parse_region_policy()?;
        let declared_define = self.data_modifier("define")?;
        if declared_define {
            self.advance();
        }
        let declared_const = declared_define || self.data_modifier("const")?;
        if declared_const && !declared_define {
            self.advance();
        }
        let declared_pure = self.match_kind(|kind| matches!(kind, TokenKind::Pure));
        let is_async = self.match_kind(|kind| matches!(kind, TokenKind::Async));
        let is_generator = self.match_kind(|kind| matches!(kind, TokenKind::Generator));
        if is_async && is_generator {
            return Err(self.error_here("async generators are not yet part of the portable core"));
        }
        if declared_pure && (is_async || is_generator) {
            return Err(self.error_here("async and generator functions cannot be declared `pure`"));
        }
        // `debug` (R15) is a contextual modifier: only before `extern` or
        // `void` is it one, where an identifier could not stand.
        let declared_debug = matches!(self.peek_kind(), Some(TokenKind::Ident("debug")))
            && matches!(
                self.lookahead_kind(self.cursor + 1)?,
                Some(TokenKind::Extern | TokenKind::Void)
            );
        if declared_const
            && (is_async
                || is_generator
                || declared_debug
                || matches!(
                    self.peek_kind(),
                    Some(
                        TokenKind::Extern
                            | TokenKind::Struct
                            | TokenKind::Class
                            | TokenKind::Enum
                            | TokenKind::Ident("shape" | "sealed" | "flags")
                    )
                ))
        {
            return Err(self.error_here("`const` requires synchronous source data or a function"));
        }
        if declared_debug {
            self.advance();
            if declared_pure {
                return Err(self.error_here(
                    "a `debug` function has an effect, which `strip_debug` removes: it cannot be `pure`",
                ));
            }
            if is_async || is_generator {
                return Err(self.error_here("a `debug` function runs to completion when called"));
            }
        }
        if self.match_kind(|kind| matches!(kind, TokenKind::Extern)) {
            if !region.is_default() {
                return Err(self.error_here("region attributes require a function body"));
            }
            if is_async || is_generator {
                return Err(self.error_here("externs must declare deferred return types directly"));
            }
            if self.match_kind(|kind| matches!(kind, TokenKind::Class)) {
                if declared_pure {
                    return Err(self.error_here("`pure` cannot modify an extern class declaration"));
                }
                if declared_debug {
                    return Err(self.error_here("`debug` modifies extern functions, not classes"));
                }
                return self
                    .parse_extern_class_after_keyword()
                    .map(Item::ExternClass);
            }
            let item = self.parse_extern_after_keyword(declared_pure)?;
            return match item {
                Item::Extern(mut declaration) => {
                    if declared_debug && !declaration.return_type.is_void() {
                        return Err(AdmittedParseError::new(
                            declaration.return_type.span,
                            "a `debug` function returns `void`",
                        ));
                    }
                    declaration.declared_debug = declared_debug;
                    Ok(Item::Extern(declaration))
                }
                Item::ExternGlobal(global) if declared_debug => Err(AdmittedParseError::new(
                    global.name.span,
                    "`debug` modifies extern functions, not values",
                )),
                item => Ok(item),
            };
        }
        if declared_debug {
            let ty = self.parse_type()?;
            let name = self.expect_ident("expected `debug` function name")?;
            let type_params = self.parse_type_params()?;
            self.expect(
                |kind| matches!(kind, TokenKind::LParen),
                "expected `(`: `debug` modifies functions",
            )?;
            let mut function = self.parse_function_after_signature(
                ty,
                name,
                type_params,
                region,
                false,
                false,
                false,
            )?;
            function.declared_debug = true;
            return Ok(Item::Function(function));
        }

        if self.match_kind(|kind| matches!(kind, TokenKind::Struct)) {
            if declared_pure || is_async || is_generator || !region.is_default() {
                return Err(self.error_here("modifiers can only apply to functions"));
            }
            return self.parse_struct_after_keyword().map(Item::Struct);
        }

        let flags = matches!(self.peek_kind(), Some(TokenKind::Ident("flags")))
            && matches!(self.lookahead_kind(self.cursor + 1)?, Some(TokenKind::Enum));
        if flags {
            self.advance();
        }
        if self.match_kind(|kind| matches!(kind, TokenKind::Enum)) {
            if declared_pure || is_async || is_generator || !region.is_default() {
                return Err(self.error_here("modifiers cannot apply to an enum declaration"));
            }
            return self.parse_enum_after_keyword(flags).map(Item::Enum);
        }

        let sealed = matches!(self.peek_kind(), Some(TokenKind::Ident("sealed")))
            && matches!(
                self.lookahead_kind(self.cursor + 1)?,
                Some(TokenKind::Class)
            );
        if sealed {
            self.advance();
        }
        if self.match_kind(|kind| matches!(kind, TokenKind::Class)) {
            if declared_pure || is_async || is_generator || !region.is_default() {
                return Err(self.error_here("modifiers can only apply to functions"));
            }
            let mut declaration = self.parse_class_after_keyword()?;
            declaration.sealed = sealed;
            return Ok(Item::Class(declaration));
        }
        if self.match_kind(|kind| matches!(kind, TokenKind::Ident("shape"))) {
            if declared_pure || is_async || is_generator || !region.is_default() {
                return Err(self.error_here("function modifiers cannot apply to a shape"));
            }
            return self.parse_shape_after_keyword().map(Item::Class);
        }
        if self.looks_like_object_declaration() {
            return Err(self.error_here(
                "`object` singletons were removed; use module exports or a const record",
            ));
        }

        if self.looks_like_typed_binding()? {
            let ty = self.parse_type()?;
            let name = self.expect_ident("expected declaration name")?;
            let type_params = self.parse_type_params()?;
            if self.match_kind(|kind| matches!(kind, TokenKind::LParen)) {
                if declared_define {
                    return Err(self.error_here("`define` requires scalar data, not a function"));
                }
                return self
                    .parse_function_after_signature(
                        ty,
                        name,
                        type_params,
                        region,
                        declared_pure,
                        is_async,
                        is_generator,
                    )
                    .map(|mut function| {
                        function.declared_const = declared_const;
                        Item::Function(function)
                    });
            }

            if !type_params.is_empty() {
                return Err(AdmittedParseError::new(
                    name.span,
                    "type parameters require a function declaration",
                ));
            }

            if declared_pure || is_async || is_generator || !region.is_default() {
                return Err(AdmittedParseError::new(
                    name.span,
                    "modifiers can only apply to functions",
                ));
            }

            return self.parse_var_decl_after_name(ty, name).map(|mut decl| {
                decl.declared_define = declared_define;
                decl.declared_const = declared_const;
                Item::Stmt(Stmt::VarDecl(decl, self.source.node()))
            });
        }

        if declared_pure || is_async || is_generator || !region.is_default() {
            return Err(self.error_here("expected function declaration after modifier"));
        }
        if declared_const {
            return Err(self.error_here("`const` requires a typed data or function declaration"));
        }
        self.parse_statement().map(Item::Stmt)
    }

    fn parse_extern_after_keyword(
        &mut self,
        declared_pure: bool,
    ) -> Result<Item<'arena, 'src>, AdmittedParseError> {
        let start = self.previous_span();
        let ty = self.parse_type()?;
        if ty.is_auto() {
            return Err(AdmittedParseError::new(
                ty.span,
                "extern type cannot be `auto`",
            ));
        }
        let name = self.expect_ident("expected extern function name")?;
        let type_params = self.parse_type_params()?;
        if self.match_kind(|kind| matches!(kind, TokenKind::LParen)) {
            let params = self.parse_params_after_open()?;
            let semi = self.expect_semicolon()?;
            return Ok(Item::Extern(ExternDecl {
                declared_pure,
                declared_debug: false,
                return_type: ty,
                name,
                type_params,
                params,
                span: start.merge(semi.span),
            }));
        }
        if declared_pure {
            return Err(AdmittedParseError::new(
                name.span,
                "`pure` can only modify extern functions and methods",
            ));
        }
        if !type_params.is_empty() {
            return Err(AdmittedParseError::new(
                name.span,
                "type parameters require an extern function",
            ));
        }
        let semi = self.expect_semicolon()?;
        Ok(Item::ExternGlobal(ExternGlobalDecl {
            ty,
            name,
            span: start.merge(semi.span),
        }))
    }

    fn parse_extern_class_after_keyword(
        &mut self,
    ) -> Result<ExternClassDecl<'arena, 'src>, AdmittedParseError> {
        let start = self.previous_span();
        let name = self.expect_ident("expected extern class name")?;
        let type_params = self.parse_type_params()?;
        let base = if self.match_kind(|kind| matches!(kind, TokenKind::Extends)) {
            Some(self.parse_type()?)
        } else {
            None
        };
        self.expect(|kind| matches!(kind, TokenKind::LBrace), "expected `{`")?;
        let mut members = BumpVec::new_in(self.arena, self.admission);
        while !self.check(|kind| matches!(kind, TokenKind::RBrace)) {
            if self.is_at_end() {
                return Err(self.error_here("unterminated extern class declaration"));
            }
            if self.match_kind(|kind| matches!(kind, TokenKind::Init)) {
                let init_span = self.previous_span();
                if members
                    .iter()
                    .any(|member| matches!(member, ExternClassMember::Constructor(_)))
                {
                    return Err(AdmittedParseError::new(
                        init_span,
                        "an extern class declares its host constructor at most once",
                    ));
                }
                self.expect(
                    |kind| matches!(kind, TokenKind::LParen),
                    "expected `(` after `init`",
                )?;
                let params = self.parse_params_after_open()?;
                let semi = self.expect_semicolon()?;
                members.push(ExternClassMember::Constructor(ExternConstructorDecl {
                    params,
                    span: init_span.merge(semi.span),
                }))?;
                continue;
            }
            let declared_pure = self.match_kind(|kind| matches!(kind, TokenKind::Pure));
            let is_async = self.match_kind(|kind| matches!(kind, TokenKind::Async));
            if is_async {
                return Err(self.error_here(
                    "`async` extern methods must declare a `Task<T>` return directly",
                ));
            }
            let ty = self.parse_type()?;
            let member_name = self.expect_property_ident("expected extern class member name")?;
            let member_type_params = self.parse_type_params()?;
            if self.match_kind(|kind| matches!(kind, TokenKind::LParen)) {
                let params = self.parse_params_after_open()?;
                let semi = self.expect_semicolon()?;
                members.push(ExternClassMember::Method(ExternDecl {
                    declared_pure,
                    declared_debug: false,
                    return_type: ty,
                    name: member_name,
                    type_params: member_type_params,
                    params,
                    span: ty.span.merge(semi.span),
                }))?;
            } else {
                if declared_pure {
                    return Err(AdmittedParseError::new(
                        member_name.span,
                        "`pure` can only modify extern methods",
                    ));
                }
                if !member_type_params.is_empty() {
                    return Err(AdmittedParseError::new(
                        member_name.span,
                        "type parameters require an extern method",
                    ));
                }
                members.push(ExternClassMember::Field(
                    self.parse_field_decl_after_name(ty, member_name)?,
                ))?;
            }
        }
        let close = self.expect(|kind| matches!(kind, TokenKind::RBrace), "expected `}`")?;
        Ok(ExternClassDecl {
            name,
            type_params,
            base,
            members: members.into_bump_slice(),
            span: start.merge(close.span),
        })
    }

    fn parse_statement(&mut self) -> Result<Stmt<'arena, 'src>, AdmittedParseError> {
        if self.data_modifier("define")? {
            return Err(self.error_here("`define` is a module-level declaration"));
        }
        if self.data_modifier("const")? {
            self.advance();
            let ty = self.parse_type()?;
            let name = self.expect_ident("expected const binding name")?;
            let mut decl = self.parse_var_decl_after_name(ty, name)?;
            decl.declared_const = true;
            return Ok(Stmt::VarDecl(decl, self.source.node()));
        }
        if self.match_kind(|kind| matches!(kind, TokenKind::Return)) {
            return self.parse_return_after_keyword();
        }

        if self.match_kind(|kind| matches!(kind, TokenKind::Throw)) {
            let start = self.previous_span();
            let value = self.parse_expression()?;
            let semi = self.expect_semicolon()?;
            return Ok(Stmt::Throw {
                id: self.source.node(),
                value,
                span: start.merge(semi.span),
            });
        }

        // `super.method(...)` is an expression statement; `super(...)` is the
        // constructor call.
        if self.check(|kind| matches!(kind, TokenKind::Super))
            && !matches!(self.lookahead_kind(self.cursor + 1)?, Some(TokenKind::Dot))
            && self.match_kind(|kind| matches!(kind, TokenKind::Super))
        {
            let start = self.previous_span();
            self.expect(
                |kind| matches!(kind, TokenKind::LParen),
                "expected `(` after `super`",
            )?;
            let (args, _) = self.parse_args_after_open()?;
            let semi = self.expect_semicolon()?;
            return Ok(Stmt::SuperCall {
                id: self.source.node(),
                args,
                span: start.merge(semi.span),
            });
        }

        if self.match_kind(|kind| matches!(kind, TokenKind::Yield)) {
            let start = self.previous_span();
            let delegate = self.match_kind(|kind| matches!(kind, TokenKind::Star));
            let value = self.parse_expression()?;
            let semi = self.expect_semicolon()?;
            return Ok(Stmt::Yield {
                id: self.source.node(),
                value,
                delegate,
                span: start.merge(semi.span),
            });
        }

        if self.match_kind(|kind| matches!(kind, TokenKind::Try)) {
            return self.parse_try_after_keyword();
        }

        if self.match_kind(|kind| matches!(kind, TokenKind::LBrace)) {
            return self
                .parse_block_after_open()
                .map(|(body, span)| Stmt::Block {
                    id: self.source.node(),
                    body,
                    span,
                });
        }

        if self.match_kind(|kind| matches!(kind, TokenKind::If)) {
            return self.parse_if_after_keyword();
        }

        if self.match_kind(|kind| matches!(kind, TokenKind::While)) {
            return self.parse_while_after_keyword();
        }

        if self.looks_like_inline_for() {
            self.advance();
            self.expect(
                |kind| matches!(kind, TokenKind::For),
                "expected `for` after `inline`",
            )?;
            return self.parse_for_after_keyword(true);
        }

        if self.match_kind(|kind| matches!(kind, TokenKind::For)) {
            return self.parse_for_after_keyword(false);
        }

        if self.match_kind(|kind| matches!(kind, TokenKind::Break)) {
            let start = self.previous_span();
            let semi = self.expect_semicolon()?;
            return Ok(Stmt::Break(start.merge(semi.span), self.source.node()));
        }

        if self.match_kind(|kind| matches!(kind, TokenKind::Continue)) {
            let start = self.previous_span();
            let semi = self.expect_semicolon()?;
            return Ok(Stmt::Continue(start.merge(semi.span), self.source.node()));
        }

        if self.check(|kind| matches!(kind, TokenKind::Auto))
            && self.check_next(|kind| matches!(kind, TokenKind::LBracket | TokenKind::LBrace))
        {
            self.advance();
            let start = self.previous_span();
            return if self.match_kind(|kind| matches!(kind, TokenKind::LBracket)) {
                self.parse_array_destructure_after_open(start)
            } else {
                self.expect(
                    |kind| matches!(kind, TokenKind::LBrace),
                    "expected destructuring pattern",
                )?;
                self.parse_record_destructure_after_open(start)
            };
        }

        if self.looks_like_local_binding()? {
            let ty = self.parse_type()?;
            let name = self.expect_ident("expected variable name")?;
            return self
                .parse_var_decl_after_name(ty, name)
                .map(|decl| Stmt::VarDecl(decl, self.source.node()));
        }

        let expr = self.parse_expression()?;
        self.expect_semicolon()?;
        Ok(Stmt::Expr(expr, self.source.node()))
    }

    fn parse_try_after_keyword(&mut self) -> Result<Stmt<'arena, 'src>, AdmittedParseError> {
        let start = self.previous_span();
        self.expect(
            |kind| matches!(kind, TokenKind::LBrace),
            "expected `{` after `try`",
        )?;
        let (body, body_span) = self.parse_block_after_open()?;

        let catch = if self.match_kind(|kind| matches!(kind, TokenKind::Catch)) {
            let catch_start = self.previous_span();
            let binding = if self.match_kind(|kind| matches!(kind, TokenKind::LParen)) {
                let ty = self.parse_type()?;
                let name = self.expect_ident("expected catch binding name")?;
                let close = self.expect(
                    |kind| matches!(kind, TokenKind::RParen),
                    "expected `)` after catch binding",
                )?;
                Some(CatchBinding {
                    ty,
                    name,
                    span: ty.span.merge(close.span),
                })
            } else {
                None
            };
            self.expect(
                |kind| matches!(kind, TokenKind::LBrace),
                "expected `{` after `catch`",
            )?;
            let (catch_body, catch_span) = self.parse_block_after_open()?;
            Some(CatchClause {
                binding,
                body: catch_body,
                span: catch_start.merge(catch_span),
            })
        } else {
            None
        };

        let finally = if self.match_kind(|kind| matches!(kind, TokenKind::Finally)) {
            self.expect(
                |kind| matches!(kind, TokenKind::LBrace),
                "expected `{` after `finally`",
            )?;
            Some(self.parse_block_after_open()?)
        } else {
            None
        };
        if catch.is_none() && finally.is_none() {
            return Err(AdmittedParseError::new(
                body_span,
                "`try` requires a `catch` or `finally` clause",
            ));
        }
        let end = finally.as_ref().map_or_else(
            || catch.as_ref().map_or(body_span, |clause| clause.span),
            |(_, span)| *span,
        );
        Ok(Stmt::Try {
            id: self.source.node(),
            body,
            catch,
            finally: finally.map(|(body, _)| body),
            span: start.merge(end),
        })
    }

    fn parse_array_destructure_after_open(
        &mut self,
        start: Span,
    ) -> Result<Stmt<'arena, 'src>, AdmittedParseError> {
        let mut bindings = BumpVec::new_in(self.arena, self.admission);
        while !self.check(|kind| matches!(kind, TokenKind::RBracket)) {
            if self.match_kind(|kind| matches!(kind, TokenKind::Comma)) {
                bindings.push(ArrayBinding::Hole(self.previous_span()))?;
                continue;
            }
            if self.match_kind(|kind| matches!(kind, TokenKind::Ellipsis)) {
                let name = self.expect_ident("expected rest binding name")?;
                bindings.push(ArrayBinding::Rest(name))?;
                if self.match_kind(|kind| matches!(kind, TokenKind::Comma)) {
                    return Err(AdmittedParseError::new(
                        self.previous_span(),
                        "array rest binding must be last",
                    ));
                }
                break;
            }
            bindings.push(ArrayBinding::Name(
                self.expect_ident("expected array binding name")?,
            ))?;
            if !self.match_kind(|kind| matches!(kind, TokenKind::Comma)) {
                break;
            }
        }
        if bindings.is_empty() {
            return Err(AdmittedParseError::new(
                start,
                "array destructuring requires a binding",
            ));
        }
        self.expect(
            |kind| matches!(kind, TokenKind::RBracket),
            "expected `]` after array bindings",
        )?;
        self.expect(
            |kind| matches!(kind, TokenKind::Eq),
            "expected `=` after destructuring pattern",
        )?;
        let value = self.parse_expression()?;
        let semi = self.expect_semicolon()?;
        Ok(Stmt::ArrayDestructure {
            id: self.source.node(),
            bindings: bindings.into_bump_slice(),
            value,
            span: start.merge(semi.span),
        })
    }

    fn parse_record_destructure_after_open(
        &mut self,
        start: Span,
    ) -> Result<Stmt<'arena, 'src>, AdmittedParseError> {
        let mut bindings = BumpVec::new_in(self.arena, self.admission);
        let mut rest = None;
        while !self.check(|kind| matches!(kind, TokenKind::RBrace)) {
            if self.match_kind(|kind| matches!(kind, TokenKind::Ellipsis)) {
                rest = Some(self.expect_ident("expected record rest binding name")?);
                if self.match_kind(|kind| matches!(kind, TokenKind::Comma)) {
                    return Err(AdmittedParseError::new(
                        self.previous_span(),
                        "record rest binding must be last",
                    ));
                }
                break;
            }
            let token = self
                .advance()
                .ok_or_else(|| self.error_here("expected record binding key"))?;
            let (key, quoted) = match token.kind {
                TokenKind::StringLiteral(raw) => {
                    (self.source.ident(strip_quotes(raw), token.span), true)
                }
                kind => {
                    let name = property_identifier_name(kind).ok_or_else(|| {
                        AdmittedParseError::new(token.span, "expected record binding key")
                    })?;
                    (self.source.ident(name, token.span), false)
                }
            };
            let name = if self.match_kind(|kind| matches!(kind, TokenKind::Colon)) {
                self.expect_ident("expected record binding name")?
            } else {
                if quoted {
                    return Err(AdmittedParseError::new(
                        token.span,
                        "quoted record keys require a binding name",
                    ));
                }
                key
            };
            bindings.push(RecordBinding {
                key,
                name,
                span: key.span.merge(name.span),
            })?;
            if !self.match_kind(|kind| matches!(kind, TokenKind::Comma)) {
                break;
            }
            if self.check(|kind| matches!(kind, TokenKind::RBrace)) {
                break;
            }
        }
        if bindings.is_empty() && rest.is_none() {
            return Err(AdmittedParseError::new(
                start,
                "record destructuring requires a binding",
            ));
        }
        self.expect(
            |kind| matches!(kind, TokenKind::RBrace),
            "expected `}` after record bindings",
        )?;
        self.expect(
            |kind| matches!(kind, TokenKind::Eq),
            "expected `=` after destructuring pattern",
        )?;
        let value = self.parse_expression()?;
        let semi = self.expect_semicolon()?;
        Ok(Stmt::RecordDestructure {
            id: self.source.node(),
            bindings: bindings.into_bump_slice(),
            rest,
            value,
            span: start.merge(semi.span),
        })
    }

    fn parse_struct_after_keyword(
        &mut self,
    ) -> Result<StructDecl<'arena, 'src>, AdmittedParseError> {
        let keyword_span = self.previous_span();
        let name = self.expect_ident("expected struct name")?;
        let type_params = self.parse_type_params()?;
        self.expect(|kind| matches!(kind, TokenKind::LBrace), "expected `{`")?;

        let mut fields = BumpVec::new_in(self.arena, self.admission);
        while !self.check(|kind| matches!(kind, TokenKind::RBrace)) {
            if self.is_at_end() {
                return Err(self.error_here("unterminated struct declaration"));
            }
            let field = self.parse_field_decl()?;
            if let Some(initializer) = &field.initializer {
                return Err(AdmittedParseError::new(
                    initializer.span(),
                    "a struct field takes its value from the construction literal, not an initializer",
                ));
            }
            fields.push(field)?;
        }

        let close = self.expect(|kind| matches!(kind, TokenKind::RBrace), "expected `}`")?;
        Ok(StructDecl {
            name,
            type_params,
            fields: fields.into_bump_slice(),
            span: keyword_span.merge(close.span),
        })
    }

    fn parse_enum_after_keyword(
        &mut self,
        flags: bool,
    ) -> Result<EnumDecl<'arena, 'src>, AdmittedParseError> {
        use crate::ast::{EnumAbi, EnumLiteral, EnumVariantDecl};
        let keyword_span = self.previous_span();
        let name = self.expect_ident("expected enum name")?;
        let abi = if self.match_kind(|kind| matches!(kind, TokenKind::Colon)) {
            if self.match_kind(|kind| matches!(kind, TokenKind::Int)) {
                if flags {
                    EnumAbi::Flags
                } else {
                    EnumAbi::Int
                }
            } else if !flags && self.match_kind(|kind| matches!(kind, TokenKind::String)) {
                EnumAbi::String
            } else {
                return Err(
                    self.error_here("an enum ABI is `int` or `string`; flag sets require `int`")
                );
            }
        } else if flags {
            EnumAbi::Flags
        } else {
            EnumAbi::Ordinal
        };
        self.expect(
            |kind| matches!(kind, TokenKind::LBrace),
            "expected `{` after enum name",
        )?;
        let mut variants = BumpVec::new_in(self.arena, self.admission);
        while !self.check(|kind| matches!(kind, TokenKind::RBrace)) {
            if self.is_at_end() {
                return Err(self.error_here("unterminated enum declaration"));
            }
            let variant = self.expect_property_ident("expected enum variant")?;
            let value = if self.match_kind(|kind| matches!(kind, TokenKind::Eq)) {
                let negative = self.match_kind(|kind| matches!(kind, TokenKind::Minus));
                let token = self
                    .advance()
                    .ok_or_else(|| self.error_here("expected a literal enum ABI value"))?;
                Some(match token.kind {
                    TokenKind::IntLiteral(value) => {
                        EnumLiteral::Int(if negative { -value } else { value }, token.span)
                    }
                    TokenKind::StringLiteral(raw) if !negative => {
                        EnumLiteral::String(strip_quotes(raw), token.span)
                    }
                    _ => {
                        return Err(AdmittedParseError::new(
                            token.span,
                            "an enum ABI value is an integer or string literal",
                        ))
                    }
                })
            } else {
                None
            };
            variants.push(EnumVariantDecl {
                name: variant,
                value,
            })?;
            if !self.match_kind(|kind| matches!(kind, TokenKind::Comma)) {
                break;
            }
        }
        let close = self.expect(
            |kind| matches!(kind, TokenKind::RBrace),
            "expected `}` after enum variants",
        )?;
        if variants.is_empty() {
            return Err(AdmittedParseError::new(
                name.span,
                "an enum requires at least one variant",
            ));
        }
        Ok(EnumDecl {
            name,
            abi,
            variants: variants.into_bump_slice(),
            span: keyword_span.merge(close.span),
        })
    }

    fn parse_shape_after_keyword(&mut self) -> Result<ClassDecl<'arena, 'src>, AdmittedParseError> {
        let start = self.previous_span();
        let name = self.expect_ident("expected shape name")?;
        let type_params = self.parse_type_params()?;
        self.expect(
            |kind| matches!(kind, TokenKind::LBrace),
            "expected `{` after shape name",
        )?;
        let mut members = BumpVec::new_in(self.arena, self.admission);
        while !self.check(|kind| matches!(kind, TokenKind::RBrace)) {
            let discriminant = self.match_kind(|kind| matches!(kind, TokenKind::Ident("tag")));
            let accessor = if discriminant {
                false
            } else if self.match_kind(|kind| matches!(kind, TokenKind::Ident("accessor"))) {
                true
            } else {
                self.expect(
                    |kind| matches!(kind, TokenKind::Ident("data")),
                    "shape fields declare `data`, `accessor` or `tag`",
                )?;
                false
            };
            let mut field = self.parse_field_decl()?;
            field.discriminant = discriminant;
            field.accessor = accessor;
            members.push(ClassMember::Field(field))?;
        }
        let close = self.expect(|kind| matches!(kind, TokenKind::RBrace), "expected `}`")?;
        Ok(ClassDecl {
            shape: true,
            sealed: false,
            name,
            type_params,
            base: None,
            members: members.into_bump_slice(),
            span: start.merge(close.span),
        })
    }

    fn parse_class_after_keyword(&mut self) -> Result<ClassDecl<'arena, 'src>, AdmittedParseError> {
        let keyword_span = self.previous_span();
        let name = self.expect_ident("expected class name")?;
        let type_params = self.parse_type_params()?;
        let base = if self.match_kind(|kind| matches!(kind, TokenKind::Extends)) {
            Some(self.parse_type()?)
        } else {
            None
        };
        self.expect(|kind| matches!(kind, TokenKind::LBrace), "expected `{`")?;

        let mut members = BumpVec::new_in(self.arena, self.admission);
        while !self.check(|kind| matches!(kind, TokenKind::RBrace)) {
            if self.is_at_end() {
                return Err(self.error_here("unterminated class declaration"));
            }

            if self.match_kind(|kind| matches!(kind, TokenKind::Init)) {
                let start = self.previous_span();
                self.expect(
                    |kind| matches!(kind, TokenKind::LParen),
                    "expected `(` after `init`",
                )?;
                let params = self.parse_params_after_open()?;
                self.expect(
                    |kind| matches!(kind, TokenKind::LBrace),
                    "expected constructor body",
                )?;
                let (body, body_span) = self.parse_block_after_open()?;
                let span = start.merge(body_span);
                members.push(ClassMember::Constructor(ConstructorDecl {
                    params,
                    body,
                    span,
                    this: self.source.ident("this", span),
                }))?;
                continue;
            }

            let region = self.parse_region_policy()?;
            let dispatch = match self.peek_kind() {
                Some(TokenKind::Ident("virtual"))
                    if self.looks_like_typed_binding_at(self.cursor + 1)?
                        || self.check_next(|kind| {
                            matches!(
                                kind,
                                TokenKind::Pure | TokenKind::Async | TokenKind::Generator
                            )
                        }) =>
                {
                    self.advance();
                    crate::ast::MethodDispatch::Virtual
                }
                Some(TokenKind::Ident("override"))
                    if self.looks_like_typed_binding_at(self.cursor + 1)?
                        || self.check_next(|kind| {
                            matches!(
                                kind,
                                TokenKind::Pure | TokenKind::Async | TokenKind::Generator
                            )
                        }) =>
                {
                    self.advance();
                    crate::ast::MethodDispatch::Override
                }
                _ => crate::ast::MethodDispatch::Static,
            };
            let declared_pure = self.match_kind(|kind| matches!(kind, TokenKind::Pure));
            let is_async = self.match_kind(|kind| matches!(kind, TokenKind::Async));
            let is_generator = self.match_kind(|kind| matches!(kind, TokenKind::Generator));
            if is_async && is_generator {
                return Err(self.error_here("async generator methods are not yet supported"));
            }
            if declared_pure && (is_async || is_generator) {
                return Err(
                    self.error_here("async and generator methods cannot be declared `pure`")
                );
            }
            let ty = self.parse_type()?;
            let member_name = self.expect_property_ident("expected class member name")?;
            let type_params = self.parse_type_params()?;
            if self.match_kind(|kind| matches!(kind, TokenKind::LParen)) {
                let mut method = self.parse_function_after_signature(
                    ty,
                    member_name,
                    type_params,
                    region,
                    declared_pure,
                    is_async,
                    is_generator,
                )?;
                method.dispatch = dispatch;
                members.push(ClassMember::Method(method))?;
            } else {
                if !type_params.is_empty() {
                    return Err(AdmittedParseError::new(
                        member_name.span,
                        "type parameters require a method declaration",
                    ));
                }
                if declared_pure
                    || is_async
                    || is_generator
                    || !region.is_default()
                    || dispatch != crate::ast::MethodDispatch::Static
                {
                    return Err(AdmittedParseError::new(
                        member_name.span,
                        "modifiers can only apply to methods",
                    ));
                }
                let field = self.parse_field_decl_after_name(ty, member_name)?;
                members.push(ClassMember::Field(field))?;
            }
        }

        let close = self.expect(|kind| matches!(kind, TokenKind::RBrace), "expected `}`")?;
        Ok(ClassDecl {
            shape: false,
            sealed: false,
            name,
            type_params,
            base,
            members: members.into_bump_slice(),
            span: keyword_span.merge(close.span),
        })
    }

    fn parse_field_decl(&mut self) -> Result<FieldDecl<'arena, 'src>, AdmittedParseError> {
        let ty = self.parse_type()?;
        let name = self.expect_property_ident("expected field name")?;
        self.parse_field_decl_after_name(ty, name)
    }

    fn parse_field_decl_after_name(
        &mut self,
        ty: TypeRef<'arena, 'src>,
        name: Ident<'src>,
    ) -> Result<FieldDecl<'arena, 'src>, AdmittedParseError> {
        let initializer = if self.match_kind(|kind| matches!(kind, TokenKind::Eq)) {
            Some(self.parse_expression()?)
        } else {
            None
        };
        let semi = self.expect_semicolon()?;
        Ok(FieldDecl {
            discriminant: false,
            accessor: false,
            ty,
            name,
            initializer,
            span: ty.span.merge(semi.span),
        })
    }

    fn parse_function_after_signature(
        &mut self,
        return_type: TypeRef<'arena, 'src>,
        name: Ident<'src>,
        type_params: &'arena [Ident<'src>],
        region: RegionPolicy,
        declared_pure: bool,
        is_async: bool,
        is_generator: bool,
    ) -> Result<FunctionDecl<'arena, 'src>, AdmittedParseError> {
        let params = self.parse_params_after_open()?;
        self.expect(
            |kind| matches!(kind, TokenKind::LBrace),
            "expected function body",
        )?;
        let (body, body_span) = self.parse_block_after_open()?;
        Ok(FunctionDecl {
            declared_const: false,
            dispatch: crate::ast::MethodDispatch::Static,
            region,
            declared_pure,
            declared_debug: false,
            is_async,
            is_generator,
            return_type,
            name,
            type_params,
            params,
            body,
            span: return_type.span.merge(body_span),
            this: self.source.ident("this", name.span),
        })
    }

    fn parse_var_decl_after_name(
        &mut self,
        ty: TypeRef<'arena, 'src>,
        name: Ident<'src>,
    ) -> Result<VarDecl<'arena, 'src>, AdmittedParseError> {
        let initializer = if self.match_kind(|kind| matches!(kind, TokenKind::Eq)) {
            Some(self.parse_expression()?)
        } else {
            None
        };
        let semi = self.expect_semicolon()?;
        Ok(VarDecl {
            declared_define: false,
            declared_const: false,
            ty,
            name,
            initializer,
            span: ty.span.merge(semi.span),
        })
    }

    fn parse_return_after_keyword(&mut self) -> Result<Stmt<'arena, 'src>, AdmittedParseError> {
        let start = self.previous_span();
        if self.check(|kind| matches!(kind, TokenKind::Semicolon)) {
            let semi = self.expect_semicolon()?;
            return Ok(Stmt::Return {
                id: self.source.node(),
                value: None,
                span: start.merge(semi.span),
            });
        }

        let value = self.parse_expression()?;
        let semi = self.expect_semicolon()?;
        Ok(Stmt::Return {
            id: self.source.node(),
            value: Some(value),
            span: start.merge(semi.span),
        })
    }

    fn parse_if_after_keyword(&mut self) -> Result<Stmt<'arena, 'src>, AdmittedParseError> {
        let start = self.previous_span();
        self.expect(
            |kind| matches!(kind, TokenKind::LParen),
            "expected `(` after `if`",
        )?;
        let condition = self.parse_expression()?;
        self.expect(
            |kind| matches!(kind, TokenKind::RParen),
            "expected `)` after condition",
        )?;
        let then_branch = admission::alloc(self.arena, self.admission, self.parse_statement()?)?;
        let else_branch = if self.match_kind(|kind| matches!(kind, TokenKind::Else)) {
            Some(&*admission::alloc(
                self.arena,
                self.admission,
                self.parse_statement()?,
            )?)
        } else {
            None
        };
        let end = else_branch.map_or_else(|| then_branch.span(), |branch| branch.span());
        Ok(Stmt::If {
            id: self.source.node(),
            condition,
            then_branch,
            else_branch,
            span: start.merge(end),
        })
    }

    fn parse_while_after_keyword(&mut self) -> Result<Stmt<'arena, 'src>, AdmittedParseError> {
        let start = self.previous_span();
        self.expect(
            |kind| matches!(kind, TokenKind::LParen),
            "expected `(` after `while`",
        )?;
        let condition = self.parse_expression()?;
        self.expect(
            |kind| matches!(kind, TokenKind::RParen),
            "expected `)` after condition",
        )?;
        let body = admission::alloc(self.arena, self.admission, self.parse_statement()?)?;
        Ok(Stmt::While {
            id: self.source.node(),
            condition,
            span: start.merge(body.span()),
            body,
        })
    }

    fn looks_like_inline_for(&self) -> bool {
        matches!(self.peek_kind(), Some(TokenKind::Ident("inline")))
            && self.check_next(|kind| matches!(kind, TokenKind::For))
    }

    fn parse_for_after_keyword(
        &mut self,
        inline: bool,
    ) -> Result<Stmt<'arena, 'src>, AdmittedParseError> {
        let start = self.previous_span();
        self.expect(
            |kind| matches!(kind, TokenKind::LParen),
            "expected `(` after `for`",
        )?;

        let initializer = if self.match_kind(|kind| matches!(kind, TokenKind::Semicolon)) {
            None
        } else if self.looks_like_local_binding()? {
            let ty = self.parse_type()?;
            let name = self.expect_ident("expected variable name")?;
            if self.match_kind(|kind| matches!(kind, TokenKind::In)) {
                if inline {
                    return Err(AdmittedParseError::new(
                        start,
                        "`inline for` requires `for (T name of constList)`",
                    ));
                }
                let object = self.parse_expression()?;
                self.expect(
                    |kind| matches!(kind, TokenKind::RParen),
                    "expected `)` after for-in object",
                )?;
                let body = admission::alloc(self.arena, self.admission, self.parse_statement()?)?;
                return Ok(Stmt::ForIn {
                    id: self.source.node(),
                    key_type: ty,
                    key: name,
                    object,
                    span: start.merge(body.span()),
                    body,
                });
            }
            // `for (K k, V v of map)`: a map's key and value (R14).
            let value = if self.check(|kind| matches!(kind, TokenKind::Comma))
                && !inline
                && self.looks_like_typed_binding_at(self.cursor + 1)?
            {
                self.advance();
                let ty = self.parse_type()?;
                let name = self.expect_ident("expected the value's name")?;
                if !self.check(|kind| matches!(kind, TokenKind::Of)) {
                    return Err(AdmittedParseError::new(
                        name.span,
                        "a key and a value iterate a map: `for (K k, V v of map)`",
                    ));
                }
                Some((ty, name))
            } else {
                None
            };
            if self.match_kind(|kind| matches!(kind, TokenKind::Of)) {
                let iterable = self.parse_expression()?;
                self.expect(
                    |kind| matches!(kind, TokenKind::RParen),
                    "expected `)` after for-of iterable",
                )?;
                let body = admission::alloc(self.arena, self.admission, self.parse_statement()?)?;
                return Ok(Stmt::ForOf {
                    id: self.source.node(),
                    element_type: ty,
                    element: name,
                    value,
                    iterable,
                    inline,
                    span: start.merge(body.span()),
                    body,
                });
            }
            Some(ForInitializer::VarDecl(
                self.parse_var_decl_after_name(ty, name)?,
            ))
        } else {
            let expression = self.parse_expression()?;
            self.expect_semicolon()?;
            Some(ForInitializer::Expr(expression))
        };

        let condition = if self.match_kind(|kind| matches!(kind, TokenKind::Semicolon)) {
            None
        } else {
            let expression = self.parse_expression()?;
            self.expect_semicolon()?;
            Some(expression)
        };

        let update = if self.check(|kind| matches!(kind, TokenKind::RParen)) {
            None
        } else {
            Some(self.parse_expression()?)
        };
        self.expect(
            |kind| matches!(kind, TokenKind::RParen),
            "expected `)` after for clauses",
        )?;
        let body = admission::alloc(self.arena, self.admission, self.parse_statement()?)?;
        if inline {
            return Err(AdmittedParseError::new(
                start,
                "`inline for` requires `for (T name of constList)`",
            ));
        }
        Ok(Stmt::For {
            id: self.source.node(),
            initializer,
            condition,
            update,
            span: start.merge(body.span()),
            body,
        })
    }

    fn parse_block_after_open(
        &mut self,
    ) -> Result<(&'arena [Stmt<'arena, 'src>], Span), AdmittedParseError> {
        let start = self.previous_span();
        let mut statements = BumpVec::new_in(self.arena, self.admission);

        while !self.check(|kind| matches!(kind, TokenKind::RBrace)) {
            if self.is_at_end() {
                return Err(self.error_here("unterminated block"));
            }
            statements.push(self.parse_statement()?)?;
        }

        let close = self.expect(|kind| matches!(kind, TokenKind::RBrace), "expected `}`")?;
        Ok((statements.into_bump_slice(), start.merge(close.span)))
    }

    fn parse_type_params(&mut self) -> Result<&'arena [Ident<'src>], AdmittedParseError> {
        if !self.match_kind(|kind| matches!(kind, TokenKind::Less)) {
            return Ok(&[]);
        }
        let mut params = BumpVec::new_in(self.arena, self.admission);
        loop {
            params.push(self.expect_ident("expected type parameter name")?)?;
            if !self.match_kind(|kind| matches!(kind, TokenKind::Comma)) {
                break;
            }
        }
        self.expect(
            |kind| matches!(kind, TokenKind::Greater),
            "expected `>` after type parameters",
        )?;
        Ok(params.into_bump_slice())
    }

    fn parse_type_args(&mut self) -> Result<&'arena [TypeRef<'arena, 'src>], AdmittedParseError> {
        if !self.match_kind(|kind| matches!(kind, TokenKind::Less)) {
            return Ok(&[]);
        }
        let mut args = BumpVec::new_in(self.arena, self.admission);
        loop {
            args.push(self.parse_type()?)?;
            if !self.match_kind(|kind| matches!(kind, TokenKind::Comma)) {
                break;
            }
        }
        self.close_type_arguments()?;
        Ok(args.into_bump_slice())
    }

    /// A type consumes one closing angle from a shift token. Splitting the
    /// remaining token in place preserves source spans and allocates nothing;
    /// expression parsing still sees ordinary shift operators everywhere else.
    fn close_type_arguments(&mut self) -> Result<(), AdmittedParseError> {
        let remainder = match self.peek_kind() {
            Some(TokenKind::Greater) => {
                self.advance();
                return Ok(());
            }
            Some(TokenKind::ShiftRight) => TokenKind::Greater,
            Some(TokenKind::UnsignedShiftRight) => TokenKind::ShiftRight,
            Some(TokenKind::GreaterEq) => TokenKind::Eq,
            Some(TokenKind::ShiftRightEq) => TokenKind::GreaterEq,
            Some(TokenKind::UnsignedShiftRightEq) => TokenKind::ShiftRightEq,
            _ => return Err(self.error_here("expected `>` after type arguments")),
        };
        let token = &mut self.tokens[self.cursor];
        self.last_split_span = Some(Span::new(token.span.start, token.span.start + 1));
        token.span.start += 1;
        token.kind = remainder;
        Ok(())
    }

    fn parse_type(&mut self) -> Result<TypeRef<'arena, 'src>, AdmittedParseError> {
        let first = self.parse_intersection_type()?;
        if !self.match_kind(|kind| matches!(kind, TokenKind::Pipe)) {
            return Ok(first);
        }

        let mut members = BumpVec::new_in(self.arena, self.admission);
        members.push(first)?;
        loop {
            members.push(self.parse_intersection_type()?)?;
            if !self.match_kind(|kind| matches!(kind, TokenKind::Pipe)) {
                break;
            }
        }
        let span = members
            .first()
            .expect("union has a first type")
            .span
            .merge(members.last().expect("union has a last type").span);
        Ok(TypeRef {
            kind: TypeKind::Union(members.into_bump_slice()),
            span,
        })
    }

    fn parse_intersection_type(&mut self) -> Result<TypeRef<'arena, 'src>, AdmittedParseError> {
        let first = self.parse_postfix_type()?;
        if !self.match_kind(|kind| matches!(kind, TokenKind::Ampersand)) {
            return Ok(first);
        }
        let mut members = BumpVec::new_in(self.arena, self.admission);
        members.push(first)?;
        loop {
            members.push(self.parse_postfix_type()?)?;
            if !self.match_kind(|kind| matches!(kind, TokenKind::Ampersand)) {
                break;
            }
        }
        let span = first.span.merge(members.last().unwrap().span);
        Ok(TypeRef {
            kind: TypeKind::Intersection(members.into_bump_slice()),
            span,
        })
    }

    fn parse_postfix_type(&mut self) -> Result<TypeRef<'arena, 'src>, AdmittedParseError> {
        let token = self
            .advance()
            .ok_or_else(|| self.error_here("expected type"))?;
        let mut ty = match token.kind {
            TokenKind::Int => TypeRef {
                kind: TypeKind::Int,
                span: token.span,
            },
            TokenKind::Float => TypeRef {
                kind: TypeKind::Float,
                span: token.span,
            },
            TokenKind::Number => TypeRef {
                kind: TypeKind::Float,
                span: token.span,
            },
            TokenKind::String => TypeRef {
                kind: TypeKind::String,
                span: token.span,
            },
            TokenKind::Bool => TypeRef {
                kind: TypeKind::Bool,
                span: token.span,
            },
            TokenKind::Void => TypeRef {
                kind: TypeKind::Void,
                span: token.span,
            },
            TokenKind::Null => TypeRef {
                kind: TypeKind::Null,
                span: token.span,
            },
            TokenKind::Ident("undefined") => TypeRef {
                kind: TypeKind::Undefined,
                span: token.span,
            },
            TokenKind::Auto => TypeRef {
                kind: TypeKind::Auto,
                span: token.span,
            },
            TokenKind::Func => {
                self.expect(
                    |kind| matches!(kind, TokenKind::LParen),
                    "expected `(` after `func`",
                )?;
                let mut params = BumpVec::new_in(self.arena, self.admission);
                if !self.check(|kind| matches!(kind, TokenKind::RParen)) {
                    loop {
                        params.push(self.parse_parameter_type(false)?)?;
                        if !self.match_kind(|kind| matches!(kind, TokenKind::Comma)) {
                            break;
                        }
                    }
                }
                self.expect(
                    |kind| matches!(kind, TokenKind::RParen),
                    "expected `)` after function parameter types",
                )?;
                self.expect(
                    |kind| matches!(kind, TokenKind::ThinArrow),
                    "expected `->` before function return type",
                )?;
                let return_type = self.parse_type()?;
                let return_type = admission::alloc(self.arena, self.admission, return_type)?;
                TypeRef {
                    kind: TypeKind::Function {
                        params: params.into_bump_slice(),
                        return_type,
                    },
                    span: token.span.merge(return_type.span),
                }
            }
            TokenKind::LParen => {
                let inner = self.parse_type()?;
                let close = self.expect(
                    |kind| matches!(kind, TokenKind::RParen),
                    "expected `)` after parenthesized type",
                )?;
                TypeRef {
                    kind: inner.kind,
                    span: token.span.merge(close.span),
                }
            }
            TokenKind::Ident(name) => {
                let args = self.parse_type_args()?;
                let span = args
                    .last()
                    .map_or(token.span, |argument| token.span.merge(argument.span));
                TypeRef {
                    kind: TypeKind::Named { name, args },
                    span,
                }
            }
            TokenKind::From => TypeRef::named("from", token.span),
            _ => return Err(AdmittedParseError::new(token.span, "expected type")),
        };

        loop {
            if self.match_kind(|kind| matches!(kind, TokenKind::LBracket)) {
                let open = self.previous_span();
                let close =
                    self.expect(|kind| matches!(kind, TokenKind::RBracket), "expected `]`")?;
                let element = admission::alloc(self.arena, self.admission, ty)?;
                ty = TypeRef {
                    kind: TypeKind::Array(element),
                    span: open.merge(close.span).merge(element.span),
                };
            } else if !self.question_starts_conditional()?
                && self.match_kind(|kind| {
                    matches!(kind, TokenKind::Question | TokenKind::QuestionQuestion)
                })
            {
                let question = self.previous_span();
                let inner = admission::alloc(self.arena, self.admission, ty)?;
                ty = TypeRef {
                    kind: TypeKind::Nullable(inner),
                    span: inner.span.merge(question),
                };
            } else {
                break;
            }
        }

        Ok(ty)
    }

    fn parse_expression(&mut self) -> Result<Expr<'arena, 'src>, AdmittedParseError> {
        self.parse_assignment_expression()
    }

    /// The target type of `is` or `as` (see `expression_type`).
    fn parse_expression_type(&mut self) -> Result<TypeRef<'arena, 'src>, AdmittedParseError> {
        let outer = std::mem::replace(&mut self.expression_type, true);
        let ty = self.parse_type();
        self.expression_type = outer;
        ty
    }

    /// In an expression's type, whether the `?` at the cursor is a
    /// conditional's: an operand follows it, which no nullable type does.
    fn question_starts_conditional(&self) -> Result<bool, AdmittedParseError> {
        if !self.expression_type || !matches!(self.peek_kind(), Some(TokenKind::Question)) {
            return Ok(false);
        }
        let next = self.cursor + 1;
        Ok(match self.lookahead_kind(next)? {
            // `T?[]` is an array of nullables; `c ? [] : x` a conditional.
            Some(TokenKind::LBracket) => !matches!(
                (self.lookahead_kind(next + 1)?, self.lookahead_kind(next + 2)?),
                (Some(TokenKind::RBracket), Some(kind)) if !matches!(kind, TokenKind::Colon)
            ),
            Some(kind) => token_starts_operand(kind),
            None => false,
        })
    }

    fn parse_assignment_expression(&mut self) -> Result<Expr<'arena, 'src>, AdmittedParseError> {
        let target = self.parse_binary_expression(0)?;
        // `c ? a : b` is the expression `if (c) { a } else { b }`. It binds
        // below `??` and `||` and to the right, as in JavaScript, and each
        // branch is an assignment expression.
        if self.match_kind(|kind| matches!(kind, TokenKind::Question)) {
            return self.parse_conditional_after_question(target);
        }
        let op = match self.peek_kind() {
            Some(TokenKind::Eq) => AssignmentOp::Assign,
            Some(TokenKind::QuestionQuestionEq) => AssignmentOp::Nullish,
            Some(TokenKind::PlusEq) => AssignmentOp::Add,
            Some(TokenKind::MinusEq) => AssignmentOp::Sub,
            Some(TokenKind::StarEq) => AssignmentOp::Mul,
            Some(TokenKind::SlashEq) => AssignmentOp::Div,
            Some(TokenKind::PercentEq) => AssignmentOp::Mod,
            Some(TokenKind::AmpersandEq) => AssignmentOp::BitAnd,
            Some(TokenKind::PipeEq) => AssignmentOp::BitOr,
            Some(TokenKind::CaretEq) => AssignmentOp::Xor,
            Some(TokenKind::ShiftLeftEq) => AssignmentOp::ShiftLeft,
            Some(TokenKind::ShiftRightEq) => AssignmentOp::ShiftRight,
            Some(TokenKind::UnsignedShiftRightEq) => AssignmentOp::UnsignedShiftRight,
            _ => return Ok(target),
        };
        self.advance();
        let value = self.parse_assignment_expression()?;
        let target = admission::alloc(self.arena, self.admission, target)?;
        let value = admission::alloc(self.arena, self.admission, value)?;
        Ok(self.source.expression(ExprKind::Assignment {
            op,
            target,
            value,
            span: target.span().merge(value.span()),
        }))
    }

    /// The branches of `target ? yes : no`, after its `?`. Kept out of
    /// `parse_assignment_expression` so that deeply nested expressions do
    /// not pay for this frame at every level.
    #[inline(never)]
    fn parse_conditional_after_question(
        &mut self,
        target: Expr<'arena, 'src>,
    ) -> Result<Expr<'arena, 'src>, AdmittedParseError> {
        let then_value = self.parse_assignment_expression()?;
        self.expect(
            |kind| matches!(kind, TokenKind::Colon),
            "expected `:` in conditional expression",
        )?;
        let else_value = self.parse_assignment_expression()?;
        let condition = admission::alloc(self.arena, self.admission, target)?;
        let then_value = admission::alloc(self.arena, self.admission, then_value)?;
        let else_value = admission::alloc(self.arena, self.admission, else_value)?;
        Ok(self.source.expression(ExprKind::If {
            condition,
            then_value,
            else_value,
            span: condition.span().merge(else_value.span()),
        }))
    }

    fn parse_binary_expression(
        &mut self,
        min_precedence: u8,
    ) -> Result<Expr<'arena, 'src>, AdmittedParseError> {
        let mut lhs = self.parse_unary_expression()?;

        loop {
            if self.check(|kind| matches!(kind, TokenKind::Is)) {
                let precedence = precedence::TYPE_TEST;
                if precedence < min_precedence {
                    break;
                }
                self.advance();
                let target = self.parse_expression_type()?;
                let value = admission::alloc(self.arena, self.admission, lhs)?;
                lhs = self.source.expression(ExprKind::TypeCheck {
                    value,
                    target,
                    span: value.span().merge(target.span),
                });
                continue;
            }

            // `value as T` binds like a relational operator, as in TypeScript:
            // `a + b as T` views the sum.
            if self.check(|kind| matches!(kind, TokenKind::As)) {
                let precedence = precedence::RELATIONAL;
                if precedence < min_precedence {
                    break;
                }
                self.advance();
                // `as?`: the checked narrowing to `T?`.
                let checked = self.match_kind(|kind| matches!(kind, TokenKind::Question));
                let target = self.parse_expression_type()?;
                let value = admission::alloc(self.arena, self.admission, lhs)?;
                lhs = self.source.expression(ExprKind::Cast {
                    value,
                    target,
                    checked,
                    span: value.span().merge(target.span),
                });
                continue;
            }

            if let Some((op, precedence)) = self.peek_dynamic_binary_op() {
                if precedence < min_precedence {
                    break;
                }
                self.advance();
                let rhs = self.parse_binary_expression(precedence + 1)?;
                let lhs_ref = admission::alloc(self.arena, self.admission, lhs)?;
                let rhs_ref = admission::alloc(self.arena, self.admission, rhs)?;
                lhs = self.source.expression(ExprKind::DynamicBinary {
                    op,
                    lhs: lhs_ref,
                    rhs: rhs_ref,
                    span: lhs_ref.span().merge(rhs_ref.span()),
                });
                continue;
            }

            let Some((op, precedence)) = self.peek_binary_op() else {
                break;
            };
            if precedence < min_precedence {
                break;
            }

            self.advance();
            let rhs = self.parse_binary_expression(precedence + 1)?;
            let lhs_ref = admission::alloc(self.arena, self.admission, lhs)?;
            let rhs_ref = admission::alloc(self.arena, self.admission, rhs)?;
            lhs = self.source.expression(ExprKind::Binary {
                op,
                lhs: lhs_ref,
                rhs: rhs_ref,
                span: lhs_ref.span().merge(rhs_ref.span()),
            });
        }

        Ok(lhs)
    }

    /// `~x` after its `~`, as `x ^ -1` (see `parse_unary_expression`).
    #[inline(never)]
    fn parse_complement_after_tilde(&mut self) -> Result<Expr<'arena, 'src>, AdmittedParseError> {
        let op_span = self.previous_span();
        let expr = self.parse_unary_expression()?;
        let expr_ref = admission::alloc(self.arena, self.admission, expr)?;
        let ones = self.source.expression(ExprKind::Int(-1, op_span));
        let ones = admission::alloc(self.arena, self.admission, ones)?;
        Ok(self.source.expression(ExprKind::Binary {
            op: BinaryOp::Xor,
            lhs: expr_ref,
            rhs: ones,
            span: op_span.merge(expr_ref.span()),
        }))
    }

    fn parse_unary_expression(&mut self) -> Result<Expr<'arena, 'src>, AdmittedParseError> {
        if self.match_kind(|kind| matches!(kind, TokenKind::Await)) {
            let start = self.previous_span();
            let task = self.parse_unary_expression()?;
            let task = admission::alloc(self.arena, self.admission, task)?;
            return Ok(self.source.expression(ExprKind::Await {
                task,
                span: start.merge(task.span()),
            }));
        }

        let update = if self.match_kind(|kind| matches!(kind, TokenKind::PlusPlus)) {
            Some(UpdateOp::Increment)
        } else if self.match_kind(|kind| matches!(kind, TokenKind::MinusMinus)) {
            Some(UpdateOp::Decrement)
        } else {
            None
        };
        if let Some(op) = update {
            let op_span = self.previous_span();
            let target = self.parse_unary_expression()?;
            let target = admission::alloc(self.arena, self.admission, target)?;
            return Ok(self.source.expression(ExprKind::Update {
                op,
                target,
                prefix: true,
                span: op_span.merge(target.span()),
            }));
        }

        if self.match_kind(|kind| matches!(kind, TokenKind::Bang)) {
            let op_span = self.previous_span();
            let expr = self.parse_unary_expression()?;
            let expr_ref = admission::alloc(self.arena, self.admission, expr)?;
            return Ok(self.source.expression(ExprKind::Unary {
                op: UnaryOp::Not,
                expr: expr_ref,
                span: op_span.merge(expr_ref.span()),
            }));
        }

        // `~x` is `x ^ -1`: the same int32 for every operand, so the typed
        // IR keeps one form of the complement and the JavaScript printer
        // spells it `~x` again.
        if self.match_kind(|kind| matches!(kind, TokenKind::Tilde)) {
            return self.parse_complement_after_tilde();
        }

        if self.match_kind(|kind| matches!(kind, TokenKind::Minus)) {
            let op_span = self.previous_span();
            let expr = self.parse_unary_expression()?;
            // The positive magnitude of int32::MIN is not itself an int32.
            // Admit the signed literal before checking its operand separately.
            if matches!(expr.kind, ExprKind::Int(2147483648, _)) {
                let span = op_span.merge(expr.span());
                return Ok(Expr {
                    id: expr.id,
                    kind: ExprKind::Int(-2147483648, span),
                });
            }
            let expr_ref = admission::alloc(self.arena, self.admission, expr)?;
            return Ok(self.source.expression(ExprKind::Unary {
                op: UnaryOp::Neg,
                expr: expr_ref,
                span: op_span.merge(expr_ref.span()),
            }));
        }

        if let Some(op) = self.peek_dynamic_unary_op()? {
            let op_span = self.advance().expect("peeked a prefix operator").span;
            let expr = self.parse_unary_expression()?;
            let expr_ref = admission::alloc(self.arena, self.admission, expr)?;
            return Ok(self.source.expression(ExprKind::DynamicUnary {
                op,
                expr: expr_ref,
                span: op_span.merge(expr_ref.span()),
            }));
        }

        self.parse_postfix_expression()
    }

    fn parse_postfix_expression(&mut self) -> Result<Expr<'arena, 'src>, AdmittedParseError> {
        let mut expr = self.parse_primary_expression()?;

        loop {
            if self.match_kind(|kind| matches!(kind, TokenKind::Ident("with"))) {
                self.expect(
                    |kind| matches!(kind, TokenKind::LBrace),
                    "expected `{` after `with`",
                )?;
                let mut fields = BumpVec::new_in(self.arena, self.admission);
                while !self.check(|kind| matches!(kind, TokenKind::RBrace)) {
                    let key =
                        self.expect_property_ident("expected a field name in value update")?;
                    self.expect(
                        |kind| matches!(kind, TokenKind::Colon),
                        "expected `:` after field name",
                    )?;
                    let value = self.parse_expression()?;
                    fields.push(RecordEntry {
                        span: key.span.merge(value.span()),
                        key,
                        value,
                    })?;
                    if !self.match_kind(|kind| matches!(kind, TokenKind::Comma)) {
                        break;
                    }
                }
                let close = self.expect(
                    |kind| matches!(kind, TokenKind::RBrace),
                    "expected `}` after value update",
                )?;
                let value = admission::alloc(self.arena, self.admission, expr)?;
                expr = self.source.expression(ExprKind::With {
                    value,
                    fields: fields.into_bump_slice(),
                    span: value.span().merge(close.span),
                });
                continue;
            }
            if self.match_kind(|kind| matches!(kind, TokenKind::QuestionDot)) {
                if self.match_kind(|kind| matches!(kind, TokenKind::LBracket)) {
                    let index = self.parse_expression()?;
                    let close = self.expect(
                        |kind| matches!(kind, TokenKind::RBracket),
                        "expected `]` after optional index",
                    )?;
                    let object = admission::alloc(self.arena, self.admission, expr)?;
                    let index = admission::alloc(self.arena, self.admission, index)?;
                    expr = self.source.expression(ExprKind::OptionalIndex {
                        object,
                        index,
                        span: object.span().merge(close.span),
                    });
                } else {
                    let property =
                        self.expect_property_ident("expected property name after `?.`")?;
                    let object = admission::alloc(self.arena, self.admission, expr)?;
                    expr = self.source.expression(ExprKind::OptionalMember {
                        object,
                        property,
                        span: object.span().merge(property.span),
                    });
                }
                continue;
            }
            if self.match_kind(|kind| matches!(kind, TokenKind::Dot)) {
                let property = self.expect_property_ident("expected property name after `.`")?;
                let object = admission::alloc(self.arena, self.admission, expr)?;
                expr = self.source.expression(ExprKind::Member {
                    object,
                    property,
                    span: object.span().merge(property.span),
                });
                continue;
            }

            if self.match_kind(|kind| matches!(kind, TokenKind::LParen)) {
                let (args, close_span) = self.parse_args_after_open()?;
                let callee = admission::alloc(self.arena, self.admission, expr)?;
                expr = self.source.expression(ExprKind::Call {
                    callee,
                    args,
                    span: callee.span().merge(close_span),
                });
                continue;
            }

            if self.match_kind(|kind| matches!(kind, TokenKind::LBracket)) {
                let index = self.parse_expression()?;
                let close = self.expect(
                    |kind| matches!(kind, TokenKind::RBracket),
                    "expected `]` after index",
                )?;
                let object = admission::alloc(self.arena, self.admission, expr)?;
                let index = admission::alloc(self.arena, self.admission, index)?;
                expr = self.source.expression(ExprKind::Index {
                    object,
                    index,
                    span: object.span().merge(close.span),
                });
                continue;
            }

            let update = if self.match_kind(|kind| matches!(kind, TokenKind::PlusPlus)) {
                Some(UpdateOp::Increment)
            } else if self.match_kind(|kind| matches!(kind, TokenKind::MinusMinus)) {
                Some(UpdateOp::Decrement)
            } else {
                None
            };
            if let Some(op) = update {
                let target = admission::alloc(self.arena, self.admission, expr)?;
                expr = self.source.expression(ExprKind::Update {
                    op,
                    target,
                    prefix: false,
                    span: target.span().merge(self.previous_span()),
                });
                continue;
            }

            break;
        }

        Ok(expr)
    }

    fn parse_primary_expression(&mut self) -> Result<Expr<'arena, 'src>, AdmittedParseError> {
        if self.check(|kind| matches!(kind, TokenKind::LParen)) && self.is_arrow_function_start()? {
            return self.parse_arrow_function();
        }

        let token = self
            .advance()
            .ok_or_else(|| self.error_here("expected expression"))?;
        match token.kind {
            TokenKind::IntLiteral(value) => {
                Ok(self.source.expression(ExprKind::Int(value, token.span)))
            }
            TokenKind::FloatLiteral(value) => {
                Ok(self.source.expression(ExprKind::Float(value, token.span)))
            }
            TokenKind::StringLiteral(raw) => Ok(self
                .source
                .expression(ExprKind::String(strip_quotes(raw), token.span))),
            TokenKind::TemplateLiteral(id) => {
                let (raw, expressions) = self.tokens.template(id);
                self.parse_template_literal(raw, expressions, token.span)
            }
            TokenKind::True => Ok(self.source.expression(ExprKind::Bool(true, token.span))),
            TokenKind::False => Ok(self.source.expression(ExprKind::Bool(false, token.span))),
            TokenKind::Null => Ok(self.source.expression(ExprKind::Null(token.span))),
            TokenKind::If => self.parse_if_expression(token.span),
            TokenKind::Match => self.parse_match_expression(token.span),
            TokenKind::Record => self.parse_record_literal(token.span),
            TokenKind::LBrace => self.parse_record_literal_after_open(token.span),
            TokenKind::Import => {
                self.expect(
                    |kind| matches!(kind, TokenKind::LParen),
                    "expected `(` after dynamic `import`",
                )?;
                let path = self
                    .advance()
                    .ok_or_else(|| self.error_here("expected module path in dynamic `import`"))?;
                let TokenKind::StringLiteral(raw) = path.kind else {
                    return Err(AdmittedParseError::new(
                        path.span,
                        "dynamic `import` requires a static string module path",
                    ));
                };
                let close = self.expect(
                    |kind| matches!(kind, TokenKind::RParen),
                    "expected `)` after dynamic module path",
                )?;
                Ok(self.source.expression(ExprKind::DynamicImport {
                    source: strip_quotes(raw),
                    span: token.span.merge(close.span),
                }))
            }
            TokenKind::New => {
                if let Some(callee) = self.parse_constructor_value()? {
                    self.expect(
                        |kind| matches!(kind, TokenKind::LParen),
                        "expected `(` after the constructor",
                    )?;
                    let (args, close_span) = self.parse_args_after_open()?;
                    let callee = admission::alloc(self.arena, self.admission, callee)?;
                    return Ok(self.source.expression(ExprKind::Construct {
                        callee,
                        args,
                        span: token.span.merge(close_span),
                    }));
                }
                let class = self.expect_ident("expected class name after `new`")?;
                let type_args = self.parse_type_args()?;
                self.expect(
                    |kind| matches!(kind, TokenKind::LParen),
                    "expected `(` after class name",
                )?;
                let (args, close_span) = self.parse_args_after_open()?;
                Ok(self.source.expression(ExprKind::New {
                    class,
                    type_args,
                    args,
                    span: token.span.merge(close_span),
                }))
            }
            // `super.method(...)`: the base class's implementation called on
            // `this`. The checker admits `super` only as such a receiver.
            TokenKind::Super if self.check(|kind| matches!(kind, TokenKind::Dot)) => Ok(self
                .source
                .expression(ExprKind::Ident(self.source.ident("super", token.span)))),
            TokenKind::Ident(name) => {
                let ident = self.source.ident(name, token.span);
                if self.match_kind(|kind| matches!(kind, TokenKind::LBrace)) {
                    if name == "object" {
                        let literal = self.parse_record_literal_after_open(token.span)?;
                        let Expr {
                            kind: ExprKind::RecordLiteral { entries, span, .. },
                            ..
                        } = literal
                        else {
                            unreachable!();
                        };
                        return Ok(self
                            .source
                            .expression(ExprKind::ObjectLiteral { entries, span }));
                    }
                    return self.parse_struct_literal_after_open(ident);
                }
                Ok(self.source.expression(ExprKind::Ident(ident)))
            }
            TokenKind::From => {
                let ident = self.source.ident("from", token.span);
                if self.match_kind(|kind| matches!(kind, TokenKind::LBrace)) {
                    return self.parse_struct_literal_after_open(ident);
                }
                Ok(self.source.expression(ExprKind::Ident(ident)))
            }
            TokenKind::LParen => {
                let expr = self.parse_expression()?;
                self.expect(|kind| matches!(kind, TokenKind::RParen), "expected `)`")?;
                Ok(expr)
            }
            TokenKind::LBracket => self.parse_array_literal_after_open(token.span),
            // `string(v)`, `float(v)`, `number(v)`, `bool(v)`: explicit
            // conversions (R12).
            TokenKind::String | TokenKind::Float | TokenKind::Number | TokenKind::Bool
                if self.check(|kind| matches!(kind, TokenKind::LParen)) =>
            {
                let target = TypeRef {
                    kind: match token.kind {
                        TokenKind::String => TypeKind::String,
                        TokenKind::Bool => TypeKind::Bool,
                        _ => TypeKind::Float,
                    },
                    span: token.span,
                };
                self.advance();
                let value = self.parse_expression()?;
                let close = self.expect(
                    |kind| matches!(kind, TokenKind::RParen),
                    "expected `)` after the converted value",
                )?;
                let value = admission::alloc(self.arena, self.admission, value)?;
                Ok(self.source.expression(ExprKind::Convert {
                    target,
                    value,
                    span: token.span.merge(close.span),
                }))
            }
            _ => Err(AdmittedParseError::new(token.span, "expected expression")),
        }
    }

    fn parse_if_expression(
        &mut self,
        keyword_span: Span,
    ) -> Result<Expr<'arena, 'src>, AdmittedParseError> {
        self.expect(
            |kind| matches!(kind, TokenKind::LParen),
            "expected `(` after expression `if`",
        )?;
        let condition = self.parse_expression()?;
        self.expect(
            |kind| matches!(kind, TokenKind::RParen),
            "expected `)` after expression-if condition",
        )?;
        self.expect(
            |kind| matches!(kind, TokenKind::LBrace),
            "expected `{` before expression-if value",
        )?;
        let then_value = self.parse_expression()?;
        self.expect(
            |kind| matches!(kind, TokenKind::RBrace),
            "expected `}` after expression-if value",
        )?;
        self.expect(
            |kind| matches!(kind, TokenKind::Else),
            "expression `if` requires `else`",
        )?;
        self.expect(
            |kind| matches!(kind, TokenKind::LBrace),
            "expected `{` before expression-if else value",
        )?;
        let else_value = self.parse_expression()?;
        let close = self.expect(
            |kind| matches!(kind, TokenKind::RBrace),
            "expected `}` after expression-if else value",
        )?;
        Ok(self.source.expression(ExprKind::If {
            condition: admission::alloc(self.arena, self.admission, condition)?,
            then_value: admission::alloc(self.arena, self.admission, then_value)?,
            else_value: admission::alloc(self.arena, self.admission, else_value)?,
            span: keyword_span.merge(close.span),
        }))
    }

    fn parse_match_expression(
        &mut self,
        keyword_span: Span,
    ) -> Result<Expr<'arena, 'src>, AdmittedParseError> {
        self.expect(
            |kind| matches!(kind, TokenKind::LParen),
            "expected `(` after `match`",
        )?;
        let value = self.parse_expression()?;
        self.expect(
            |kind| matches!(kind, TokenKind::RParen),
            "expected `)` after match value",
        )?;
        self.expect(
            |kind| matches!(kind, TokenKind::LBrace),
            "expected `{` before match arms",
        )?;
        let mut arms = BumpVec::new_in(self.arena, self.admission);
        while !self.check(|kind| matches!(kind, TokenKind::RBrace)) {
            let pattern_token = self
                .advance()
                .ok_or_else(|| self.error_here("expected match pattern"))?;
            let pattern = match pattern_token.kind {
                TokenKind::Ident("_") => MatchPattern::Wildcard(pattern_token.span),
                TokenKind::Ident(name) => {
                    let enum_name = self.source.ident(name, pattern_token.span);
                    if self.match_kind(|kind| matches!(kind, TokenKind::LParen)) {
                        let binding = self.expect_ident("expected payload binding")?;
                        let close = self.expect(
                            |kind| matches!(kind, TokenKind::RParen),
                            "expected `)` after payload binding",
                        )?;
                        MatchPattern::Payload {
                            variant: enum_name,
                            binding,
                            span: enum_name.span.merge(close.span),
                        }
                    } else {
                        self.expect(
                            |kind| matches!(kind, TokenKind::Dot),
                            "expected `.` in enum pattern",
                        )?;
                        let variant = self.expect_property_ident("expected enum variant")?;
                        MatchPattern::EnumVariant {
                            enum_name,
                            variant,
                            span: enum_name.span.merge(variant.span),
                        }
                    }
                }
                TokenKind::IntLiteral(value) => MatchPattern::Int(value, pattern_token.span),
                TokenKind::StringLiteral(raw) => {
                    MatchPattern::String(strip_quotes(raw), pattern_token.span)
                }
                TokenKind::True => MatchPattern::Bool(true, pattern_token.span),
                TokenKind::False => MatchPattern::Bool(false, pattern_token.span),
                TokenKind::Minus => {
                    let literal = self.advance().ok_or_else(|| {
                        AdmittedParseError::new(pattern_token.span, "expected integer after `-`")
                    })?;
                    let TokenKind::IntLiteral(value) = literal.kind else {
                        return Err(AdmittedParseError::new(
                            literal.span,
                            "only integer literals may be negative match patterns",
                        ));
                    };
                    MatchPattern::Int(
                        value.checked_neg().ok_or_else(|| {
                            AdmittedParseError::new(
                                literal.span,
                                "negative match pattern is out of range",
                            )
                        })?,
                        pattern_token.span.merge(literal.span),
                    )
                }
                _ => {
                    return Err(AdmittedParseError::new(
                        pattern_token.span,
                        "expected enum, int, string, bool, or `_` match pattern",
                    ));
                }
            };
            self.expect(
                |kind| matches!(kind, TokenKind::FatArrow),
                "expected `=>` after match pattern",
            )?;
            let value = self.parse_expression()?;
            let span = pattern.span().merge(value.span());
            arms.push(MatchArm {
                pattern,
                value,
                span,
            })?;
            if !self.match_kind(|kind| matches!(kind, TokenKind::Comma)) {
                break;
            }
        }
        let close = self.expect(
            |kind| matches!(kind, TokenKind::RBrace),
            "expected `}` after match arms",
        )?;
        if arms.is_empty() {
            return Err(AdmittedParseError::new(
                keyword_span.merge(close.span),
                "a match expression requires at least one arm",
            ));
        }
        Ok(self.source.expression(ExprKind::Match {
            value: admission::alloc(self.arena, self.admission, value)?,
            arms: arms.into_bump_slice(),
            span: keyword_span.merge(close.span),
        }))
    }

    fn parse_record_literal(
        &mut self,
        keyword_span: Span,
    ) -> Result<Expr<'arena, 'src>, AdmittedParseError> {
        self.expect(
            |kind| matches!(kind, TokenKind::LBrace),
            "expected `{` after `record`",
        )?;
        self.parse_record_literal_after_open(keyword_span)
    }

    fn parse_record_literal_after_open(
        &mut self,
        keyword_span: Span,
    ) -> Result<Expr<'arena, 'src>, AdmittedParseError> {
        let mut entries = BumpVec::new_in(self.arena, self.admission);
        while !self.check(|kind| matches!(kind, TokenKind::RBrace)) {
            if self.match_kind(|kind| matches!(kind, TokenKind::Ellipsis)) {
                let spread = self.previous_span();
                let value = self.parse_expression()?;
                entries.push(RecordElement::Spread {
                    span: spread.merge(value.span()),
                    value,
                })?;
                if !self.match_kind(|kind| matches!(kind, TokenKind::Comma)) {
                    break;
                }
                if self.check(|kind| matches!(kind, TokenKind::RBrace)) {
                    break;
                }
                continue;
            }
            let token = self
                .advance()
                .ok_or_else(|| self.error_here("expected record key"))?;
            let key = match token.kind {
                TokenKind::StringLiteral(raw) => self.source.ident(strip_quotes(raw), token.span),
                kind => {
                    let name = property_identifier_name(kind).ok_or_else(|| {
                        AdmittedParseError::new(token.span, "expected record key")
                    })?;
                    self.source.ident(name, token.span)
                }
            };
            self.expect(
                |kind| matches!(kind, TokenKind::Colon),
                "expected `:` after record key",
            )?;
            let value = self.parse_expression()?;
            entries.push(RecordElement::Entry(RecordEntry {
                key,
                span: key.span.merge(value.span()),
                value,
            }))?;
            if !self.match_kind(|kind| matches!(kind, TokenKind::Comma)) {
                break;
            }
            if self.check(|kind| matches!(kind, TokenKind::RBrace)) {
                break;
            }
        }
        let close = self.expect(
            |kind| matches!(kind, TokenKind::RBrace),
            "expected `}` after record entries",
        )?;
        Ok(self.source.expression(ExprKind::RecordLiteral {
            name: None,
            entries: entries.into_bump_slice(),
            span: keyword_span.merge(close.span),
        }))
    }

    fn parse_template_literal(
        &self,
        raw: &'src str,
        expressions: &[Span],
        span: Span,
    ) -> Result<Expr<'arena, 'src>, AdmittedParseError> {
        let mut parts = BumpVec::new_in(self.arena, self.admission);
        let mut segment_start = 1;
        for expression in expressions {
            let segment_end = expression.start - 2;
            if segment_start < segment_end {
                parts.push(TemplatePart::String(
                    &raw[segment_start..segment_end],
                    Span::new(span.start + segment_start, span.start + segment_end),
                ))?;
            }
            let mut parser = ParserCore::new_fragment(
                self.arena,
                &raw[expression.start..expression.end],
                span.start + expression.start,
                self.source,
                self.admission,
            )?;
            let value = parser.parse_expression()?;
            if !parser.is_at_end() {
                return Err(parser.error_here("unexpected token in template interpolation"));
            }
            parts.push(TemplatePart::Expr(value))?;
            segment_start = expression.end + 1;
        }

        let content_end = raw.len() - 1;
        if segment_start < content_end {
            parts.push(TemplatePart::String(
                &raw[segment_start..content_end],
                Span::new(span.start + segment_start, span.start + content_end),
            ))?;
        }

        Ok(self.source.expression(ExprKind::Template {
            parts: parts.into_bump_slice(),
            span,
        }))
    }

    fn parse_array_literal_after_open(
        &mut self,
        open: Span,
    ) -> Result<Expr<'arena, 'src>, AdmittedParseError> {
        let mut elements = BumpVec::new_in(self.arena, self.admission);

        if !self.check(|kind| matches!(kind, TokenKind::RBracket)) {
            loop {
                if self.match_kind(|kind| matches!(kind, TokenKind::Ellipsis)) {
                    let spread = self.previous_span();
                    let value = self.parse_expression()?;
                    elements.push(ArrayElement::Spread {
                        span: spread.merge(value.span()),
                        value,
                    })?;
                } else {
                    elements.push(ArrayElement::Value(self.parse_expression()?))?;
                }
                if !self.match_kind(|kind| matches!(kind, TokenKind::Comma)) {
                    break;
                }
                if self.check(|kind| matches!(kind, TokenKind::RBracket)) {
                    break;
                }
            }
        }

        let close = self.expect(|kind| matches!(kind, TokenKind::RBracket), "expected `]`")?;
        Ok(self.source.expression(ExprKind::ArrayLiteral {
            elements: elements.into_bump_slice(),
            span: open.merge(close.span),
        }))
    }

    fn parse_struct_literal_after_open(
        &mut self,
        name: Ident<'src>,
    ) -> Result<Expr<'arena, 'src>, AdmittedParseError> {
        if self.check(|kind| matches!(kind, TokenKind::Ellipsis))
            || matches!(
                self.lookahead_kind(self.cursor + 1)?,
                Some(TokenKind::Colon)
            )
        {
            let literal = self.parse_record_literal_after_open(name.span)?;
            let ExprKind::RecordLiteral { entries, span, .. } = literal.kind else {
                unreachable!()
            };
            return Ok(self.source.expression(ExprKind::RecordLiteral {
                name: Some(name),
                entries,
                span,
            }));
        }
        let open = self.previous_span();
        let mut values = BumpVec::new_in(self.arena, self.admission);

        if !self.check(|kind| matches!(kind, TokenKind::RBrace)) {
            loop {
                values.push(self.parse_expression()?)?;
                if !self.match_kind(|kind| matches!(kind, TokenKind::Comma)) {
                    break;
                }
                if self.check(|kind| matches!(kind, TokenKind::RBrace)) {
                    break;
                }
            }
        }

        let close = self.expect(|kind| matches!(kind, TokenKind::RBrace), "expected `}`")?;
        Ok(self.source.expression(ExprKind::StructLiteral {
            name,
            values: values.into_bump_slice(),
            span: name.span.merge(open).merge(close.span),
        }))
    }

    fn parse_arrow_function(&mut self) -> Result<Expr<'arena, 'src>, AdmittedParseError> {
        let open = self.expect(|kind| matches!(kind, TokenKind::LParen), "expected `(`")?;
        let params = self.parse_lambda_params_after_open()?;
        self.expect(|kind| matches!(kind, TokenKind::FatArrow), "expected `=>`")?;

        let (body, body_span) = if self.match_kind(|kind| matches!(kind, TokenKind::LBrace)) {
            let (body, span) = self.parse_block_after_open()?;
            (ArrowBody::Block(body), span)
        } else {
            let expr = self.parse_expression()?;
            let span = expr.span();
            (
                ArrowBody::Expr(admission::alloc(self.arena, self.admission, expr)?),
                span,
            )
        };

        Ok(self.source.expression(ExprKind::ArrowFunction {
            params,
            body,
            span: open.span.merge(body_span),
        }))
    }

    /// A declaration's parameters: a receiver or rest parameter is a
    /// lambda's in this version (R7, M10.4's first part).
    fn parse_params_after_open(
        &mut self,
    ) -> Result<&'arena [Param<'arena, 'src>], AdmittedParseError> {
        let params = self.parse_lambda_params_after_open()?;
        if let Some(param) = params
            .iter()
            .find(|param| param.role == ParamRole::Receiver)
        {
            return Err(AdmittedParseError::new(
                param.span,
                "a receiver parameter belongs to a lambda: `(this JsValue self, …) => …`",
            ));
        }
        Ok(params)
    }

    fn parse_lambda_params_after_open(
        &mut self,
    ) -> Result<&'arena [Param<'arena, 'src>], AdmittedParseError> {
        let mut params = BumpVec::new_in(self.arena, self.admission);
        let mut saw_default = false;
        if !self.check(|kind| matches!(kind, TokenKind::RParen)) {
            loop {
                // `this T name` names the receiver (R7): the word, then a
                // parameter, first in the list.
                let receiver = params.is_empty()
                    && matches!(self.peek_kind(), Some(TokenKind::Ident("this")))
                    && !self.check_next(|kind| {
                        matches!(kind, TokenKind::Comma | TokenKind::RParen | TokenKind::Eq)
                    });
                let marker = receiver.then(|| self.advance().expect("peeked `this`").span);
                let parameter = self.parse_parameter_type(true)?;
                let rest = self.match_kind(|kind| matches!(kind, TokenKind::Ellipsis));
                let role = match (receiver, rest) {
                    (true, true) => {
                        return Err(AdmittedParseError::new(
                            parameter.span,
                            "a parameter is the receiver or the rest, not both",
                        ))
                    }
                    (true, false) => ParamRole::Receiver,
                    (false, true) => ParamRole::Rest,
                    (false, false) => ParamRole::Value,
                };
                let name = self.expect_ident("expected parameter name")?;
                if rest && self.check(|kind| matches!(kind, TokenKind::Comma | TokenKind::Eq)) {
                    return Err(AdmittedParseError::new(
                        name.span,
                        "a rest parameter is the last and has no default",
                    ));
                }
                let default = if self.match_kind(|kind| matches!(kind, TokenKind::Eq)) {
                    saw_default = true;
                    Some(self.parse_expression()?)
                } else {
                    // A rest parameter is not a required one: the checker says
                    // why a function with one takes no defaults.
                    if saw_default && !rest {
                        return Err(AdmittedParseError::new(
                            name.span,
                            "required parameters cannot follow defaulted parameters",
                        ));
                    }
                    None
                };
                let start = marker.unwrap_or(parameter.span);
                let span = default
                    .as_ref()
                    .map_or(start.merge(name.span), |value| start.merge(value.span()));
                params.push(Param {
                    parameter,
                    name,
                    default,
                    role,
                    span,
                })?;
                if !self.match_kind(|kind| matches!(kind, TokenKind::Comma)) {
                    break;
                }
            }
        }
        self.expect(|kind| matches!(kind, TokenKind::RParen), "expected `)`")?;
        Ok(params.into_bump_slice())
    }

    fn parse_args_after_open(
        &mut self,
    ) -> Result<(&'arena [Argument<'arena, 'src>], Span), AdmittedParseError> {
        let mut args = BumpVec::new_in(self.arena, self.admission);
        if !self.check(|kind| matches!(kind, TokenKind::RParen)) {
            loop {
                let spread = self
                    .match_kind(|kind| matches!(kind, TokenKind::Ellipsis))
                    .then(|| self.previous_span());
                let modifier = if spread.is_none()
                    && matches!(self.peek_kind(), Some(TokenKind::Ident("ref")))
                    && self.check_next(|kind| matches!(kind, TokenKind::Ident(_) | TokenKind::From))
                {
                    Some(self.advance().expect("checked reference modifier").span)
                } else {
                    None
                };
                let expression = self.parse_expression()?;
                let span = modifier
                    .or(spread)
                    .map_or(expression.span(), |span| span.merge(expression.span()));
                args.push(Argument {
                    expression,
                    passing: if modifier.is_some() {
                        ParameterPassing::MutableReference
                    } else {
                        ParameterPassing::Value
                    },
                    spread: spread.is_some(),
                    span,
                })?;
                if !self.match_kind(|kind| matches!(kind, TokenKind::Comma)) {
                    break;
                }
                if self.check(|kind| matches!(kind, TokenKind::RParen)) {
                    break;
                }
            }
        }
        let close = self.expect(|kind| matches!(kind, TokenKind::RParen), "expected `)`")?;
        Ok((args.into_bump_slice(), close.span))
    }

    // `ref` remains an identifier. A declaration needs a complete following
    // type/name pair; a function type needs a complete following type. The
    // lookahead borrows tokens and never constructs a speculative syntax tree.
    fn reference_parameter_at(
        &self,
        start: usize,
        named: bool,
    ) -> Result<bool, AdmittedParseError> {
        if !matches!(self.lookahead_kind(start)?, Some(TokenKind::Ident("ref"))) {
            return Ok(false);
        }
        let Some(end) = self.scan_type_end(start + 1)? else {
            return Ok(false);
        };
        Ok(if named {
            matches!(
                self.lookahead_kind(end)?,
                Some(TokenKind::Ident(_) | TokenKind::From)
            )
        } else {
            matches!(
                self.lookahead_kind(end)?,
                Some(TokenKind::Comma | TokenKind::RParen)
            )
        })
    }

    fn parse_parameter_type(
        &mut self,
        named: bool,
    ) -> Result<ParameterType<'arena, 'src>, AdmittedParseError> {
        let receiver = !named && self.match_kind(|kind| matches!(kind, TokenKind::Ident("this")));
        if receiver {
            self.match_kind(|kind| matches!(kind, TokenKind::Colon));
        }
        let modifier = self
            .reference_parameter_at(self.cursor, named)?
            .then(|| self.advance().expect("checked reference parameter").span);
        let ty = self.parse_type()?;
        let rest = !named && self.match_kind(|kind| matches!(kind, TokenKind::Ellipsis));
        Ok(ParameterType {
            receiver,
            ty,
            rest,
            passing: if modifier.is_some() {
                ParameterPassing::MutableReference
            } else {
                ParameterPassing::Value
            },
            span: modifier.map_or(ty.span, |span| span.merge(ty.span)),
        })
    }

    fn looks_like_object_declaration(&self) -> bool {
        matches!(self.peek_kind(), Some(TokenKind::Ident("object")))
            && self.check_next(|kind| matches!(kind, TokenKind::Ident(_) | TokenKind::From))
            && matches!(
                self.tokens.get(self.cursor + 2).map(|token| &token.kind),
                Some(TokenKind::LBrace | TokenKind::Extends | TokenKind::Less)
            )
    }

    fn lookahead_kind(&self, index: usize) -> Result<Option<&TokenKind<'src>>, AdmittedParseError> {
        if let Some(admission) = self.admission {
            admission.work(1)?;
        }
        Ok(self.tokens.get(index).map(|token| &token.kind))
    }

    /// Whether a type and then a name start at token `index`.
    fn looks_like_typed_binding_at(&self, index: usize) -> Result<bool, AdmittedParseError> {
        let Some(type_end) = self.scan_type_end(index)? else {
            return Ok(false);
        };
        Ok(matches!(
            self.lookahead_kind(type_end)?,
            Some(TokenKind::Ident(_) | TokenKind::From)
        ))
    }

    /// Data modifiers are contextual; existing functions, values and types may
    /// still be named `define` or `const`.
    fn data_modifier(&self, name: &str) -> Result<bool, AdmittedParseError> {
        Ok(
            matches!(self.peek_kind(), Some(TokenKind::Ident(word)) if *word == name)
                && self.looks_like_typed_binding_at(self.cursor + 1)?,
        )
    }

    /// A local `T name` declaration. When `T` ends in `?`, the name must be
    /// followed by what a declaration has (`=`, `;`, `,`, `in`, `of`): otherwise
    /// `ready ? start() : stop();` is a conditional, not `ready? start`.
    fn looks_like_local_binding(&self) -> Result<bool, AdmittedParseError> {
        if !self.looks_like_typed_binding()? {
            return Ok(false);
        }
        let Some(type_end) = self.scan_type_end(self.cursor)? else {
            return Ok(false);
        };
        if type_end == 0
            || !matches!(
                self.lookahead_kind(type_end - 1)?,
                Some(TokenKind::Question | TokenKind::QuestionQuestion)
            )
        {
            return Ok(true);
        }
        Ok(matches!(
            self.lookahead_kind(type_end + 1)?,
            Some(
                TokenKind::Eq
                    | TokenKind::Semicolon
                    | TokenKind::Comma
                    | TokenKind::In
                    | TokenKind::Of
            )
        ))
    }

    fn looks_like_typed_binding(&self) -> Result<bool, AdmittedParseError> {
        // `delete v.k;` is an operator applied to an operand, not a binding
        // of type `delete`.
        if self.peek_dynamic_unary_op()?.is_some() {
            return Ok(false);
        }
        let Some(type_end) = self.scan_type_end(self.cursor)? else {
            return Ok(false);
        };
        Ok(matches!(
            self.lookahead_kind(type_end)?,
            Some(TokenKind::Ident(_) | TokenKind::From)
        ))
    }

    fn scan_type_end(&self, start: usize) -> Result<Option<usize>, AdmittedParseError> {
        let mut closing = 0;
        let end = self.scan_type_end_inner(start, &mut closing)?;
        Ok(if closing == 0 { end } else { None })
    }

    fn scan_type_end_inner(
        &self,
        start: usize,
        closing: &mut u8,
    ) -> Result<Option<usize>, AdmittedParseError> {
        let mut index = start;
        match self.lookahead_kind(index)? {
            Some(
                TokenKind::Int
                | TokenKind::Float
                | TokenKind::Number
                | TokenKind::String
                | TokenKind::Bool
                | TokenKind::Void
                | TokenKind::Null
                | TokenKind::Auto,
            ) => index += 1,
            Some(TokenKind::Ident(_) | TokenKind::From) => {
                index += 1;
                if matches!(self.lookahead_kind(index)?, Some(TokenKind::Less)) {
                    index += 1;
                    loop {
                        let Some(end) = self.scan_type_end_inner(index, closing)? else {
                            return Ok(None);
                        };
                        index = end;
                        if *closing == 0
                            && matches!(self.lookahead_kind(index)?, Some(TokenKind::Comma))
                        {
                            index += 1;
                            continue;
                        }
                        break;
                    }
                    if *closing != 0 {
                        *closing -= 1;
                    } else {
                        *closing = match self.lookahead_kind(index)? {
                            Some(TokenKind::Greater) => 0,
                            Some(TokenKind::ShiftRight) => 1,
                            Some(TokenKind::UnsignedShiftRight) => 2,
                            _ => return Ok(None),
                        };
                        index += 1;
                    }
                }
            }
            Some(TokenKind::Func) => {
                index += 1;
                if !matches!(self.lookahead_kind(index)?, Some(TokenKind::LParen)) {
                    return Ok(None);
                }
                index += 1;
                let Some(kind) = self.lookahead_kind(index)? else {
                    return Ok(None);
                };
                if !matches!(kind, TokenKind::RParen) {
                    loop {
                        if matches!(self.lookahead_kind(index)?, Some(TokenKind::Ident("this"))) {
                            index += 1;
                            if matches!(self.lookahead_kind(index)?, Some(TokenKind::Colon)) {
                                index += 1;
                            }
                        }
                        if self.reference_parameter_at(index, false)? {
                            index += 1;
                        }
                        let Some(end) = self.scan_type_end_inner(index, closing)? else {
                            return Ok(None);
                        };
                        index = end;
                        if *closing != 0 {
                            return Ok(None);
                        }
                        if matches!(self.lookahead_kind(index)?, Some(TokenKind::Ellipsis)) {
                            index += 1;
                        }
                        let Some(kind) = self.lookahead_kind(index)? else {
                            return Ok(None);
                        };
                        if matches!(kind, TokenKind::Comma) {
                            index += 1;
                            continue;
                        }
                        break;
                    }
                }
                if *closing != 0 || !matches!(self.lookahead_kind(index)?, Some(TokenKind::RParen))
                {
                    return Ok(None);
                }
                index += 1;
                if !matches!(self.lookahead_kind(index)?, Some(TokenKind::ThinArrow)) {
                    return Ok(None);
                }
                let Some(end) = self.scan_type_end_inner(index + 1, closing)? else {
                    return Ok(None);
                };
                index = end;
            }
            Some(TokenKind::LParen) => {
                let Some(end) = self.scan_type_end_inner(index + 1, closing)? else {
                    return Ok(None);
                };
                index = end;
                if *closing != 0 || !matches!(self.lookahead_kind(index)?, Some(TokenKind::RParen))
                {
                    return Ok(None);
                }
                index += 1;
            }
            _ => return Ok(None),
        }

        while *closing == 0 {
            if matches!(
                (self.lookahead_kind(index)?, self.lookahead_kind(index + 1)?),
                (Some(TokenKind::LBracket), Some(TokenKind::RBracket))
            ) {
                index += 2;
            } else if matches!(
                self.lookahead_kind(index)?,
                Some(TokenKind::Question | TokenKind::QuestionQuestion)
            ) {
                index += 1;
            } else {
                break;
            }
        }

        if *closing == 0
            && matches!(
                self.lookahead_kind(index)?,
                Some(TokenKind::Pipe | TokenKind::Ampersand)
            )
        {
            let Some(end) = self.scan_type_end_inner(index + 1, closing)? else {
                return Ok(None);
            };
            index = end;
        }

        Ok(Some(index))
    }

    fn is_arrow_function_start(&self) -> Result<bool, AdmittedParseError> {
        let mut depth = 0usize;
        for index in self.cursor..self.tokens.len() {
            match self.lookahead_kind(index)? {
                Some(TokenKind::LParen) => depth += 1,
                Some(TokenKind::RParen) => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return Ok(matches!(
                            self.lookahead_kind(index + 1)?,
                            Some(TokenKind::FatArrow)
                        ));
                    }
                }
                _ => {}
            }
        }
        Ok(false)
    }

    /// The operators only a `JsValue` has (R12), at the precedences
    /// JavaScript gives them. `instanceof` is contextual: after an operand an
    /// identifier cannot otherwise follow.
    fn peek_dynamic_binary_op(&self) -> Option<(DynamicBinaryOp, u8)> {
        let op = match self.peek_kind()? {
            TokenKind::EqEqEq => DynamicBinaryOp::StrictEq,
            TokenKind::BangEqEq => DynamicBinaryOp::StrictNotEq,
            TokenKind::In => DynamicBinaryOp::In,
            TokenKind::Ident("instanceof") => DynamicBinaryOp::InstanceOf,
            _ => return None,
        };
        Some((op, op.precedence()))
    }

    /// `typeof` and `delete` are contextual prefix operators: the word
    /// followed by the start of an operand.
    fn peek_dynamic_unary_op(&self) -> Result<Option<DynamicUnaryOp>, AdmittedParseError> {
        let op = match self.peek_kind() {
            Some(TokenKind::Ident("typeof")) => DynamicUnaryOp::TypeOf,
            Some(TokenKind::Ident("delete")) => DynamicUnaryOp::Delete,
            _ => return Ok(None),
        };
        let next = self.lookahead_kind(self.cursor + 1)?;
        Ok(next.is_some_and(starts_operand).then_some(op))
    }

    /// After `new`: a constructor given as a value, either a member chain
    /// (`new a.B(x)`) or a parenthesized expression (`new (f())(x)`) (R12).
    /// A lone class name, with or without type arguments, is a class
    /// construction and gives `None`.
    fn parse_constructor_value(
        &mut self,
    ) -> Result<Option<Expr<'arena, 'src>>, AdmittedParseError> {
        if self.match_kind(|kind| matches!(kind, TokenKind::LParen)) {
            let expr = self.parse_expression()?;
            self.expect(|kind| matches!(kind, TokenKind::RParen), "expected `)`")?;
            return Ok(Some(expr));
        }
        let chain = matches!(
            self.peek_kind(),
            Some(TokenKind::Ident(_) | TokenKind::From)
        ) && matches!(self.lookahead_kind(self.cursor + 1)?, Some(TokenKind::Dot));
        if !chain {
            return Ok(None);
        }
        let first = self.expect_ident("expected a constructor after `new`")?;
        let mut expr = self.source.expression(ExprKind::Ident(first));
        while self.match_kind(|kind| matches!(kind, TokenKind::Dot)) {
            let property = self.expect_property_ident("expected property name after `.`")?;
            let object = admission::alloc(self.arena, self.admission, expr)?;
            expr = self.source.expression(ExprKind::Member {
                object,
                property,
                span: object.span().merge(property.span),
            });
        }
        Ok(Some(expr))
    }

    fn peek_binary_op(&self) -> Option<(BinaryOp, u8)> {
        let op = match self.peek_kind()? {
            TokenKind::QuestionQuestion => BinaryOp::Nullish,
            TokenKind::OrOr => BinaryOp::Or,
            TokenKind::AndAnd => BinaryOp::And,
            TokenKind::Pipe => BinaryOp::BitOr,
            TokenKind::Caret => BinaryOp::Xor,
            TokenKind::Ampersand => BinaryOp::BitAnd,
            TokenKind::EqEq => BinaryOp::Eq,
            TokenKind::BangEq => BinaryOp::NotEq,
            TokenKind::Less => BinaryOp::Less,
            TokenKind::LessEq => BinaryOp::LessEq,
            TokenKind::Greater => BinaryOp::Greater,
            TokenKind::GreaterEq => BinaryOp::GreaterEq,
            TokenKind::ShiftLeft => BinaryOp::ShiftLeft,
            TokenKind::ShiftRight => BinaryOp::ShiftRight,
            TokenKind::UnsignedShiftRight => BinaryOp::UnsignedShiftRight,
            TokenKind::Plus => BinaryOp::Add,
            TokenKind::Minus => BinaryOp::Sub,
            TokenKind::Star => BinaryOp::Mul,
            TokenKind::Slash => BinaryOp::Div,
            TokenKind::Percent => BinaryOp::Mod,
            _ => return None,
        };
        Some((op, op.precedence()))
    }

    fn expect_ident(&mut self, message: &'static str) -> Result<Ident<'src>, AdmittedParseError> {
        let token = self.advance().ok_or_else(|| self.error_here(message))?;
        match token.kind {
            TokenKind::Ident(name) => Ok(self.source.ident(name, token.span)),
            TokenKind::From => Ok(self.source.ident("from", token.span)),
            _ => Err(AdmittedParseError::new(token.span, message)),
        }
    }

    fn expect_property_ident(
        &mut self,
        message: &'static str,
    ) -> Result<Ident<'src>, AdmittedParseError> {
        let token = self.advance().ok_or_else(|| self.error_here(message))?;
        let name = property_identifier_name(token.kind)
            .ok_or_else(|| AdmittedParseError::new(token.span, message))?;
        Ok(self.source.ident(name, token.span))
    }

    fn expect_semicolon(&mut self) -> Result<Token<'src>, AdmittedParseError> {
        self.expect(
            |kind| matches!(kind, TokenKind::Semicolon),
            "expected `;` after statement",
        )
    }

    fn expect(
        &mut self,
        predicate: impl FnOnce(&TokenKind<'src>) -> bool,
        message: &'static str,
    ) -> Result<Token<'src>, AdmittedParseError> {
        let token = self.advance().ok_or_else(|| self.error_here(message))?;
        if predicate(&token.kind) {
            Ok(token)
        } else {
            Err(AdmittedParseError::new(token.span, message))
        }
    }

    fn match_kind(&mut self, predicate: impl FnOnce(&TokenKind<'src>) -> bool) -> bool {
        if self.check(predicate) {
            self.cursor += 1;
            self.last_split_span = None;
            true
        } else {
            false
        }
    }

    fn check(&self, predicate: impl FnOnce(&TokenKind<'src>) -> bool) -> bool {
        self.peek_kind().is_some_and(predicate)
    }

    fn check_next(&self, predicate: impl FnOnce(&TokenKind<'src>) -> bool) -> bool {
        self.tokens
            .get(self.cursor + 1)
            .map(|token| &token.kind)
            .is_some_and(predicate)
    }

    fn advance(&mut self) -> Option<Token<'src>> {
        let token = self.tokens.get(self.cursor).cloned()?;
        self.cursor += 1;
        self.last_split_span = None;
        Some(token)
    }

    fn previous_span(&self) -> Span {
        if let Some(span) = self.last_split_span {
            return span;
        }
        self.tokens
            .get(self.cursor.saturating_sub(1))
            .map(|token| token.span)
            .unwrap_or_else(|| Span::empty(0))
    }

    fn peek_kind(&self) -> Option<&TokenKind<'src>> {
        self.tokens.get(self.cursor).map(|token| &token.kind)
    }

    fn peek_span(&self) -> Option<Span> {
        self.tokens.get(self.cursor).map(|token| token.span)
    }

    fn is_at_end(&self) -> bool {
        self.cursor >= self.tokens.len()
    }

    fn error_here(&self, message: impl Into<String>) -> AdmittedParseError {
        AdmittedParseError::new(
            self.peek_span()
                .unwrap_or_else(|| Span::empty(self.source_len)),
            message,
        )
    }
}

fn property_identifier_name<'src>(kind: TokenKind<'src>) -> Option<&'src str> {
    Some(match kind {
        TokenKind::Ident(name) => name,
        TokenKind::Int => "int",
        TokenKind::Float => "float",
        TokenKind::Number => "number",
        TokenKind::String => "string",
        TokenKind::Bool => "bool",
        TokenKind::Void => "void",
        TokenKind::Auto => "auto",
        TokenKind::Func => "func",
        TokenKind::Struct => "struct",
        TokenKind::Record => "record",
        TokenKind::Enum => "enum",
        TokenKind::Class => "class",
        TokenKind::Extends => "extends",
        TokenKind::Super => "super",
        TokenKind::Return => "return",
        TokenKind::Init => "init",
        TokenKind::If => "if",
        TokenKind::Else => "else",
        TokenKind::While => "while",
        TokenKind::For => "for",
        TokenKind::In => "in",
        TokenKind::Of => "of",
        TokenKind::Break => "break",
        TokenKind::Continue => "continue",
        TokenKind::Extern => "extern",
        TokenKind::Import => "import",
        TokenKind::Export => "export",
        TokenKind::From => "from",
        TokenKind::As => "as",
        TokenKind::Pure => "pure",
        TokenKind::True => "true",
        TokenKind::False => "false",
        TokenKind::Null => "null",
        TokenKind::New => "new",
        TokenKind::Is => "is",
        TokenKind::Match => "match",
        TokenKind::Async => "async",
        TokenKind::Generator => "generator",
        TokenKind::Yield => "yield",
        TokenKind::Await => "await",
        TokenKind::Throw => "throw",
        TokenKind::Try => "try",
        TokenKind::Catch => "catch",
        TokenKind::Finally => "finally",
        _ => return None,
    })
}

/// Whether a token can begin an operand, as after a prefix operator.
fn starts_operand(kind: &TokenKind<'_>) -> bool {
    matches!(
        kind,
        TokenKind::Ident(_)
            | TokenKind::From
            | TokenKind::IntLiteral(_)
            | TokenKind::FloatLiteral(_)
            | TokenKind::StringLiteral(_)
            | TokenKind::TemplateLiteral(_)
            | TokenKind::True
            | TokenKind::False
            | TokenKind::Null
            | TokenKind::LParen
            | TokenKind::LBracket
            | TokenKind::Bang
            | TokenKind::Minus
            | TokenKind::PlusPlus
            | TokenKind::MinusMinus
            | TokenKind::Await
            | TokenKind::New
            | TokenKind::If
            | TokenKind::Match
            | TokenKind::Record
            | TokenKind::Import
            | TokenKind::String
            | TokenKind::Float
            | TokenKind::Number
            | TokenKind::Bool
    )
}

fn exported_item_name<'src>(item: &Item<'_, 'src>) -> Option<Ident<'src>> {
    match item {
        Item::Enum(decl) => Some(decl.name),
        Item::Struct(decl) => Some(decl.name),
        Item::Class(decl) => Some(decl.name),
        Item::ExternClass(decl) => Some(decl.name),
        Item::Function(decl) => Some(decl.name),
        Item::Extern(decl) => Some(decl.name),
        Item::ExternGlobal(decl) => Some(decl.name),
        Item::Stmt(Stmt::VarDecl(decl, ..)) => Some(decl.name),
        Item::Stmt(_) => None,
    }
}

fn strip_quotes(raw: &str) -> &str {
    raw.strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .unwrap_or(raw)
}

#[cfg(test)]
mod tests {
    /// R12's syntax on a `JsValue`: the operators only it has, at
    /// JavaScript's precedences, and `as`, the conversions and `new` of a
    /// value.
    #[test]
    fn parses_the_dynamic_types_syntax() {
        use crate::ast::{DynamicBinaryOp, DynamicUnaryOp};
        let arena = Bump::new();
        let initializer = |source: &'static str| {
            let program =
                parse_source(&arena, source).unwrap_or_else(|error| panic!("{source}: {error:?}"));
            let Item::Stmt(Stmt::VarDecl(declaration, ..)) = &program.items[0] else {
                panic!("{source}: expected a declaration");
            };
            declaration.initializer.clone().expect("an initializer")
        };
        // `===` binds like `==`, below `+`; `in` and `instanceof` like `<`.
        let Expr {
            kind: ExprKind::DynamicBinary { op, rhs, .. },
            ..
        } = initializer("bool b = a === c + 1;")
        else {
            panic!("strict equality");
        };
        assert_eq!(op, DynamicBinaryOp::StrictEq);
        assert!(matches!(
            rhs.kind,
            ExprKind::Binary {
                op: BinaryOp::Add,
                ..
            }
        ));
        for (source, expected) in [
            ("bool b = a !== c;", DynamicBinaryOp::StrictNotEq),
            ("bool b = \"k\" in o;", DynamicBinaryOp::In),
            ("bool b = e instanceof Error;", DynamicBinaryOp::InstanceOf),
        ] {
            assert!(
                matches!(initializer(source).kind, ExprKind::DynamicBinary { op, .. } if op == expected),
                "{source}"
            );
        }
        // `a && b instanceof C` groups the relation first.
        assert!(matches!(
            initializer("bool b = a && e instanceof C;").kind,
            ExprKind::Binary {
                op: BinaryOp::And,
                rhs: Expr {
                    kind: ExprKind::DynamicBinary { .. },
                    ..
                },
                ..
            }
        ));
        // `as` views the whole additive expression.
        assert!(matches!(
            initializer("int n = a + b as int;").kind,
            ExprKind::Cast {
                value: Expr {
                    kind: ExprKind::Binary { .. },
                    ..
                },
                ..
            }
        ));
        assert!(matches!(
            initializer("string s = typeof v;").kind,
            ExprKind::DynamicUnary {
                op: DynamicUnaryOp::TypeOf,
                ..
            }
        ));
        assert!(matches!(
            initializer("string s = string(v);").kind,
            ExprKind::Convert {
                target: TypeRef {
                    kind: TypeKind::String,
                    ..
                },
                ..
            }
        ));
        assert!(matches!(
            initializer("float f = number(v);").kind,
            ExprKind::Convert {
                target: TypeRef {
                    kind: TypeKind::Float,
                    ..
                },
                ..
            }
        ));
        assert!(matches!(
            initializer("JsValue v = new a.b.C(1);").kind,
            ExprKind::Construct {
                callee: Expr {
                    kind: ExprKind::Member { .. },
                    ..
                },
                ..
            }
        ));
        assert!(matches!(
            initializer("JsValue v = new (f())(1);").kind,
            ExprKind::Construct {
                callee: Expr {
                    kind: ExprKind::Call { .. },
                    ..
                },
                ..
            }
        ));
        assert!(matches!(
            initializer("JsValue v = new C(1);").kind,
            ExprKind::New { .. }
        ));
        // `delete` starts an expression statement, not a declaration, and
        // the words stay identifiers where no operand follows.
        let program = parse_source(&arena, "delete o.k; typeof = 1; delete = typeof;").unwrap();
        assert!(matches!(
            &program.items[0],
            Item::Stmt(Stmt::Expr(
                Expr {
                    kind: ExprKind::DynamicUnary {
                        op: DynamicUnaryOp::Delete,
                        ..
                    },
                    ..
                },
                ..
            ))
        ));
        assert!(matches!(
            &program.items[2],
            Item::Stmt(Stmt::Expr(
                Expr {
                    kind: ExprKind::Assignment {
                        value: Expr {
                            kind: ExprKind::Ident(_),
                            ..
                        },
                        ..
                    },
                    ..
                },
                ..
            ))
        ));
        // A lambda names its receiver first and its rest last (R7);
        // declarations take neither.
        let Expr {
            kind: ExprKind::ArrowFunction { params, .. },
            ..
        } = initializer("JsValue m = (this JsValue self, JsValue a, JsValue... rest) => a;")
        else {
            panic!("method lambda");
        };
        assert_eq!(
            params.iter().map(|param| param.role).collect::<Vec<_>>(),
            [ParamRole::Receiver, ParamRole::Value, ParamRole::Rest]
        );
        assert!(parse_source(&arena, "JsValue f(this JsValue self) { return self; }").is_err());
        assert!(parse_source(&arena, "JsValue m = (JsValue... rest, JsValue a) => a;").is_err());
        // `for (T k in o)` keeps its head.
        let program = parse_source(&arena, "for (string k in o) { print(k); }").unwrap();
        assert!(matches!(&program.items[0], Item::Stmt(Stmt::ForIn { .. })));
    }

    #[test]
    fn contextual_reference_arguments_preserve_ref_identifier_expressions() {
        let arena = Bump::new();
        let source = "f(ref x.field,ref ref,ref,ref(a),ref (a),ref[a],ref.field);";
        let program = parse_source(&arena, source).unwrap();
        let Item::Stmt(Stmt::Expr(
            Expr {
                kind: ExprKind::Call { args, .. },
                ..
            },
            ..,
        )) = &program.items[0]
        else {
            panic!("call statement")
        };
        assert_eq!(args.len(), 7);
        assert_eq!(
            args.iter().map(|arg| arg.passing).collect::<Vec<_>>(),
            vec![
                ParameterPassing::MutableReference,
                ParameterPassing::MutableReference,
                ParameterPassing::Value,
                ParameterPassing::Value,
                ParameterPassing::Value,
                ParameterPassing::Value,
                ParameterPassing::Value,
            ]
        );
        assert!(matches!(args[0].expression.kind, ExprKind::Member { .. }));
        assert!(matches!(
            args[1].expression.kind,
            ExprKind::Ident(Ident { name: "ref", .. })
        ));
        assert!(matches!(
            args[2].expression.kind,
            ExprKind::Ident(Ident { name: "ref", .. })
        ));
        for index in [3, 4] {
            assert!(matches!(args[index].expression.kind, ExprKind::Call { .. }));
        }
        assert!(matches!(args[5].expression.kind, ExprKind::Index { .. }));
        assert!(matches!(args[6].expression.kind, ExprKind::Member { .. }));
        assert_eq!(&source[args[0].span.start..args[0].span.end], "ref x.field");
        assert_eq!(
            &source[args[0].expression.span().start..args[0].expression.span().end],
            "x.field"
        );
    }

    #[test]
    fn contextual_reference_parameters_preserve_types_named_ref() {
        let arena = Bump::new();
        let program = parse_source(&arena, "void f(ref p,ref ref,ref int n,ref ref alias,ref<Point> generic,ref[] array,ref? maybe){} func(ref,ref int,ref ref)->void callback;").unwrap();
        let Item::Function(function) = &program.items[0] else {
            panic!("function")
        };
        assert_eq!(
            function
                .params
                .iter()
                .map(|param| param.parameter.passing)
                .collect::<Vec<_>>(),
            vec![
                ParameterPassing::Value,
                ParameterPassing::Value,
                ParameterPassing::MutableReference,
                ParameterPassing::MutableReference,
                ParameterPassing::Value,
                ParameterPassing::Value,
                ParameterPassing::Value,
            ]
        );
        assert!(matches!(
            function.params[0].parameter.ty.kind,
            TypeKind::Named { name: "ref", .. }
        ));
        assert!(matches!(
            function.params[3].parameter.ty.kind,
            TypeKind::Named { name: "ref", .. }
        ));
        let Item::Stmt(Stmt::VarDecl(declaration, ..)) = &program.items[1] else {
            panic!("function type")
        };
        let TypeKind::Function { params, .. } = declaration.ty.kind else {
            panic!("function type")
        };
        assert_eq!(
            params.iter().map(|param| param.passing).collect::<Vec<_>>(),
            vec![
                ParameterPassing::Value,
                ParameterPassing::MutableReference,
                ParameterPassing::MutableReference
            ]
        );
        assert!(matches!(
            params[0].ty.kind,
            TypeKind::Named { name: "ref", .. }
        ));
        assert!(matches!(
            params[2].ty.kind,
            TypeKind::Named { name: "ref", .. }
        ));
    }

    #[test]
    fn contextual_reference_records_cover_arrows_constructors_and_super() {
        let arena = Bump::new();
        let program = parse_source(&arena, "auto callback=(ref int value)=>value;auto x=new Box(ref value);class Box{init(int x){super(ref x);}}").unwrap();
        let Item::Stmt(Stmt::VarDecl(declaration, ..)) = &program.items[0] else {
            panic!("arrow")
        };
        let ExprKind::ArrowFunction { params, .. } = declaration.initializer.as_ref().unwrap().kind
        else {
            panic!("arrow")
        };
        assert_eq!(
            params[0].parameter.passing,
            ParameterPassing::MutableReference
        );
        let Item::Stmt(Stmt::VarDecl(declaration, ..)) = &program.items[1] else {
            panic!("new")
        };
        let ExprKind::New { args, .. } = declaration.initializer.as_ref().unwrap().kind else {
            panic!("new")
        };
        assert_eq!(args[0].passing, ParameterPassing::MutableReference);
        let Item::Class(class) = &program.items[2] else {
            panic!("class")
        };
        let ClassMember::Constructor(constructor) = &class.members[0] else {
            panic!("constructor")
        };
        let Stmt::SuperCall { args, .. } = &constructor.body[0] else {
            panic!("super")
        };
        assert_eq!(args[0].passing, ParameterPassing::MutableReference);
    }

    use super::*;

    #[test]
    fn parses_enum_and_match_expression() {
        let arena = Bump::new();
        let program = parse_source(
            &arena,
            "enum Status{Draft,Active,Sold}string label(Status value){return match(value){Status.Draft=>\"draft\",Status.Active=>\"active\",Status.Sold=>\"sold\"};}",
        )
        .unwrap();

        let Item::Enum(declaration) = &program.items[0] else {
            panic!("expected enum declaration");
        };
        assert_eq!(declaration.name.name, "Status");
        assert_eq!(declaration.variants.len(), 3);
        let Item::Function(function) = &program.items[1] else {
            panic!("expected function");
        };
        let Stmt::Return {
            value:
                Some(Expr {
                    kind: ExprKind::Match { arms, .. },
                    ..
                }),
            ..
        } = &function.body[0]
        else {
            panic!("expected match return value");
        };
        assert_eq!(arms.len(), 3);
    }

    #[test]
    fn parses_expression_if_with_a_required_else() {
        let arena = Bump::new();
        let program = parse_source(
            &arena,
            "int choose(bool flag){return if(flag){1}else{if(false){2}else{3}};}",
        )
        .unwrap();
        let Item::Function(function) = &program.items[0] else {
            panic!("expected function");
        };
        assert!(matches!(
            &function.body[0],
            Stmt::Return {
                value: Some(Expr { kind: ExprKind::If { else_value, .. }, .. }),
                ..
            } if matches!(else_value, Expr { kind: ExprKind::If { .. }, .. })
        ));

        let error = parse_source(&arena, "int choose(bool flag){return if(flag){1};}").unwrap_err();
        assert!(error.message.contains("requires `else`"), "{error}");
    }

    #[test]
    fn parses_conditional_expressions_as_expression_if() {
        let arena = Bump::new();
        let program = parse_source(
            &arena,
            "int choose(bool a,bool b){return a||b?1:b?2:3;}",
        )
        .unwrap();
        let Item::Function(function) = &program.items[0] else {
            panic!("expected function");
        };
        // Right-associative, below `||`.
        assert!(matches!(
            &function.body[0],
            Stmt::Return {
                value: Some(Expr {
                    kind: ExprKind::If { condition, else_value, .. },
                    ..
                }),
                ..
            } if matches!(condition, Expr { kind: ExprKind::Binary { op: BinaryOp::Or, .. }, .. })
                && matches!(else_value, Expr { kind: ExprKind::If { .. }, .. })
        ));

        // After `is T`, a `?` that an operand follows is the conditional's.
        let program =
            parse_source(&arena, "int t(JsValue v){return v is string ? 1 : 2;}").unwrap();
        let Item::Function(function) = &program.items[0] else {
            panic!("expected function");
        };
        assert!(matches!(
            &function.body[0],
            Stmt::Return {
                value: Some(Expr {
                    kind: ExprKind::If { condition, .. },
                    ..
                }),
                ..
            } if matches!(condition, Expr { kind: ExprKind::TypeCheck { .. }, .. })
        ));

        // A statement `c ? f() : g();` is an expression, while `T? x = …`
        // stays a declaration.
        let program = parse_source(
            &arena,
            "void s(bool ready){ready ? start() : stop(); int? x = ready ? 1 : null;}",
        )
        .unwrap();
        let Item::Function(function) = &program.items[0] else {
            panic!("expected function");
        };
        assert!(matches!(
            &function.body[0],
            Stmt::Expr(Expr { kind: ExprKind::If { .. }, .. }, _)
        ));
        assert!(matches!(&function.body[1], Stmt::VarDecl(..)));

        let error = parse_source(&arena, "int t(bool c){return c ? 1;}").unwrap_err();
        assert!(error.message.contains("expected `:`"), "{error}");
    }

    #[test]
    fn parses_complement_as_xor_with_all_ones() {
        let arena = Bump::new();
        let program = parse_source(&arena, "int c(int m,int b){return m&~(1<<b);}").unwrap();
        let Item::Function(function) = &program.items[0] else {
            panic!("expected function");
        };
        assert!(matches!(
            &function.body[0],
            Stmt::Return {
                value: Some(Expr {
                    kind: ExprKind::Binary { op: BinaryOp::BitAnd, rhs, .. },
                    ..
                }),
                ..
            } if matches!(
                rhs,
                Expr {
                    kind: ExprKind::Binary {
                        op: BinaryOp::Xor,
                        rhs: Expr { kind: ExprKind::Int(-1, _), .. },
                        ..
                    },
                    ..
                }
            )
        ));
    }

    #[test]
    fn parses_scalar_literal_match_patterns() {
        let arena = Bump::new();
        let program = parse_source(
            &arena,
            "string label(int value){return match(value){-1=>\"negative\",0=>\"zero\",_=>\"positive\"};}",
        )
        .unwrap();
        let Item::Function(function) = &program.items[0] else {
            panic!("expected function");
        };
        let Stmt::Return {
            value:
                Some(Expr {
                    kind: ExprKind::Match { arms, .. },
                    ..
                }),
            ..
        } = &function.body[0]
        else {
            panic!("expected match");
        };
        assert!(matches!(arms[0].pattern, MatchPattern::Int(-1, _)));
        assert!(matches!(arms[1].pattern, MatchPattern::Int(0, _)));
        assert!(matches!(arms[2].pattern, MatchPattern::Wildcard(_)));
    }

    #[test]
    fn parses_typed_for_of_statement() {
        let arena = Bump::new();
        let program = parse_source(
            &arena,
            "int[] values=[1,2];for(int value of values){print(value);}",
        )
        .unwrap();
        assert!(matches!(
            &program.items[1],
            Item::Stmt(Stmt::ForOf { inline: false, .. })
        ));
    }

    #[test]
    fn parses_inline_for_over_const_list() {
        let arena = Bump::new();
        let program = parse_source(
            &arena,
            "int total=0;inline for(int value of [1,2,3]){total+=value;}print(total);",
        )
        .unwrap();
        assert!(matches!(
            &program.items[1],
            Item::Stmt(Stmt::ForOf { inline: true, .. })
        ));
    }

    #[test]
    fn rejects_inline_for_in() {
        let arena = Bump::new();
        let error = parse_source(&arena, "inline for(string key in value){}").unwrap_err();
        assert!(error.message.contains("`inline for` requires"), "{error:?}");
    }

    #[test]
    fn parses_structural_record_literals() {
        let arena = Bump::new();
        let program = parse_source(
            &arena,
            "Record<int> values=record{alpha:1,\"beta-key\":2,};",
        )
        .unwrap();
        let Item::Stmt(Stmt::VarDecl(declaration, ..)) = &program.items[0] else {
            panic!("expected record declaration");
        };
        let Some(Expr {
            kind: ExprKind::RecordLiteral { entries, .. },
            ..
        }) = &declaration.initializer
        else {
            panic!("expected record literal");
        };
        assert_eq!(entries.len(), 2);
        let RecordElement::Entry(second) = &entries[1] else {
            panic!("expected record entry");
        };
        assert_eq!(second.key.name, "beta-key");
    }

    #[test]
    fn parses_array_and_record_spreads_without_confusing_ranges() {
        let arena = Bump::new();
        let program = parse_source(
            &arena,
            "int[] base=[1,2];int[] values=[0,...base,3];Record<int> source=record{a:1};Record<int> merged=record{...source,b:2};",
        )
        .unwrap();

        let Item::Stmt(Stmt::VarDecl(array, ..)) = &program.items[1] else {
            panic!("expected array declaration");
        };
        let Some(Expr {
            kind: ExprKind::ArrayLiteral { elements, .. },
            ..
        }) = &array.initializer
        else {
            panic!("expected array literal");
        };
        assert!(matches!(elements[1], ArrayElement::Spread { .. }));

        let Item::Stmt(Stmt::VarDecl(record, ..)) = &program.items[3] else {
            panic!("expected record declaration");
        };
        let Some(Expr {
            kind: ExprKind::RecordLiteral { entries, .. },
            ..
        }) = &record.initializer
        else {
            panic!("expected record literal");
        };
        assert!(matches!(entries[0], RecordElement::Spread { .. }));
    }

    #[test]
    fn parses_nullable_destructuring_bindings_and_array_rest() {
        let arena = Bump::new();
        let program = parse_source(
            &arena,
            "int[] values=[1,2,3];auto [first,,third,...rest]=values;Record<int> source=record{a:1};auto {a,\"b-c\":bee,...remaining}=source;",
        )
        .unwrap();
        let Item::Stmt(Stmt::ArrayDestructure { bindings, .. }) = &program.items[1] else {
            panic!("expected array destructuring");
        };
        assert!(matches!(bindings[0], ArrayBinding::Name(_)));
        assert!(matches!(bindings[1], ArrayBinding::Hole(_)));
        assert!(matches!(bindings[3], ArrayBinding::Rest(_)));
        let Item::Stmt(Stmt::RecordDestructure { bindings, rest, .. }) = &program.items[3] else {
            panic!("expected record destructuring");
        };
        assert_eq!(bindings[1].key.name, "b-c");
        assert_eq!(bindings[1].name.name, "bee");
        assert_eq!(rest.as_ref().map(|name| name.name), Some("remaining"));

        let error = parse_source(&arena, "auto [first,...rest,last]=[1,2,3];").unwrap_err();
        assert!(
            error.message.contains("rest binding must be last"),
            "{error}"
        );
        let error = parse_source(&arena, "auto {a,...rest,b}=record{a:1,b:2};").unwrap_err();
        assert!(
            error.message.contains("rest binding must be last"),
            "{error}"
        );
    }

    #[test]
    fn parses_struct_and_struct_literal_decl() {
        let arena = Bump::new();
        let program = parse_source(
            &arena,
            "struct Point { int x; int y; } Point p = Point{10, 20};",
        )
        .unwrap();

        assert_eq!(program.items.len(), 2);
        assert!(matches!(&program.items[0], Item::Struct(_)));
        assert!(matches!(
            &program.items[1],
            Item::Stmt(Stmt::VarDecl(_, ..))
        ));
    }

    #[test]
    fn parses_array_method_with_typed_arrow() {
        let arena = Bump::new();
        let program = parse_source(
            &arena,
            "int[] numbers = [1, 2, 3]; auto doubled = numbers.map((int x) => x * 2);",
        )
        .unwrap();

        assert_eq!(program.items.len(), 2);
    }

    #[test]
    fn parses_class_construction() {
        let arena = Bump::new();
        let program = parse_source(
            &arena,
            "class Vector { float x; float length() { return this.x; } } Vector v = new Vector();",
        )
        .unwrap();

        assert_eq!(program.items.len(), 2);
        assert!(matches!(&program.items[0], Item::Class(_)));
    }

    #[test]
    fn s4_retires_object_singletons_with_a_migration_diagnostic() {
        let arena = Bump::new();
        for source in [
            "object Api{int add(int left,int right){return left+right;}}",
            "object Api{int value;}",
            "object Api{init(){}}",
            "object Box<T>{int id(){return 1;}}",
        ] {
            let error = parse_source(&arena, source).unwrap_err();
            assert!(
                error.message.contains("`object` singletons were removed"),
                "{error}"
            );
            assert!(error.message.contains("module exports"));
            assert_eq!(&source[error.span.start..error.span.end], "object");
        }
        parse_source(&arena, "JsValue data=object{value:3};").unwrap();
    }

    #[test]
    fn parses_control_flow_assignment_and_templates() {
        let arena = Bump::new();
        let source = "int sum=0; for(int i=0;i<3;i++){sum+=i;} if(sum==3){print(`sum=${sum}`);}";
        let program = parse_source(&arena, source).unwrap();
        assert_eq!(program.items.len(), 3);
        assert!(matches!(&program.items[1], Item::Stmt(Stmt::For { .. })));
        assert!(matches!(&program.items[2], Item::Stmt(Stmt::If { .. })));
    }

    #[test]
    fn parses_prefix_and_postfix_updates_at_unary_precedence() {
        let arena = Bump::new();
        let program = parse_source(
            &arena,
            "int value=1;int first=++value*2;int second=value--; ",
        )
        .unwrap();
        let Item::Stmt(Stmt::VarDecl(first, ..)) = &program.items[1] else {
            panic!("expected first declaration");
        };
        assert!(matches!(
            first.initializer,
            Some(Expr { kind: ExprKind::Binary {
                lhs,
                op: BinaryOp::Mul,
                ..
            }, .. }) if matches!(lhs, Expr { kind: ExprKind::Update { prefix: true, op: UpdateOp::Increment, .. }, .. })
        ));
        let Item::Stmt(Stmt::VarDecl(second, ..)) = &program.items[2] else {
            panic!("expected second declaration");
        };
        assert!(matches!(
            second.initializer,
            Some(Expr {
                kind: ExprKind::Update {
                    prefix: false,
                    op: UpdateOp::Decrement,
                    ..
                },
                ..
            })
        ));
    }

    #[test]
    fn parses_first_class_function_types() {
        let arena = Bump::new();
        let program = parse_source(&arena, "func(int)->int twice=(int x)=>x*2;").unwrap();
        assert!(matches!(
            &program.items[0],
            Item::Stmt(Stmt::VarDecl(_, ..))
        ));
    }

    #[test]
    fn parses_arrays_of_parenthesized_function_types() {
        let arena = Bump::new();
        let program = parse_source(
            &arena,
            "(func(int)->int)[] transforms=[];func(int)->int first=transforms[0];",
        )
        .unwrap();

        let Item::Stmt(Stmt::VarDecl(transforms, ..)) = &program.items[0] else {
            panic!("expected callback array declaration");
        };
        assert!(matches!(
            transforms.ty.kind,
            TypeKind::Array(element) if matches!(element.kind, TypeKind::Function { .. })
        ));
        let Item::Stmt(Stmt::VarDecl(first, ..)) = &program.items[1] else {
            panic!("expected callback declaration");
        };
        assert!(matches!(first.ty.kind, TypeKind::Function { .. }));
    }

    #[test]
    fn parses_trailing_defaulted_parameters() {
        let arena = Bump::new();
        let program = parse_source(
            &arena,
            r#"string greet(string name, string punctuation="!"){return name+punctuation;}"#,
        )
        .unwrap();

        let Item::Function(function) = &program.items[0] else {
            panic!("expected function");
        };
        assert!(function.params[0].default.is_none());
        assert!(matches!(
            function.params[1].default,
            Some(Expr {
                kind: ExprKind::String("!", _),
                ..
            })
        ));

        let error = parse_source(
            &arena,
            "int invalid(int first=1,int second){return second;}",
        )
        .unwrap_err();
        assert!(error
            .message
            .contains("required parameters cannot follow defaulted parameters"));
    }

    #[test]
    fn parses_typed_extern_declarations() {
        let arena = Bump::new();
        let program = parse_source(&arena, "extern int hostAdd(int left,int right);").unwrap();
        let Item::Extern(extern_decl) = &program.items[0] else {
            panic!("expected extern declaration");
        };
        assert_eq!(extern_decl.name.name, "hostAdd");
        assert_eq!(extern_decl.params.len(), 2);
    }

    #[test]
    fn parses_typed_foreign_module_imports() {
        let arena = Bump::new();
        let program = parse_source(
            &arena,
            r#"import extern { add as hostAdd, version } from "./host.ts";
extern int hostAdd(int left,int right);
extern string version;"#,
        )
        .unwrap();

        assert!(program.imports.is_empty());
        assert_eq!(program.foreign_imports.len(), 1);
        let import = &program.foreign_imports[0];
        assert_eq!(import.source, "./host.ts");
        assert_eq!(import.specifiers[0].imported.name, "add");
        assert_eq!(import.specifiers[0].local.name, "hostAdd");
        assert_eq!(import.specifiers[1].local.name, "version");
    }

    #[test]
    fn parses_side_effect_foreign_imports() {
        let arena = Bump::new();
        let program = parse_source(&arena, r#"import extern "./setup.ts";"#).unwrap();
        assert_eq!(program.foreign_imports.len(), 1);
        assert!(program.foreign_imports[0].specifiers.is_empty());
        assert_eq!(program.foreign_imports[0].source, "./setup.ts");
    }

    #[test]
    fn parses_extern_classes_methods_and_globals() {
        let arena = Bump::new();
        let program = parse_source(
            &arena,
            "extern class Document{string title;pure Element? querySelector(string selector);}\
             extern Document document;",
        )
        .unwrap();

        let Item::ExternClass(class) = &program.items[0] else {
            panic!("expected extern class declaration");
        };
        assert_eq!(class.name.name, "Document");
        assert!(matches!(class.members[0], ExternClassMember::Field(_)));
        assert!(matches!(
            &class.members[1],
            ExternClassMember::Method(method)
                if method.name.name == "querySelector" && method.declared_pure
        ));
        assert!(matches!(
            &program.items[1],
            Item::ExternGlobal(global) if global.name.name == "document"
        ));
    }

    #[test]
    fn parses_imports_exports_aliases_and_pure_functions() {
        let arena = Bump::new();
        let program = parse_source(
            &arena,
            r#"import { square as sq, Point } from "./math";
import "./startup.lil";
export pure int squared(int value) { return sq(value); }
export { Point };"#,
        )
        .unwrap();

        assert_eq!(program.imports.len(), 2);
        assert_eq!(program.imports[0].source, "./math");
        assert_eq!(program.imports[0].specifiers[0].local.name, "sq");
        assert!(program.imports[1].specifiers.is_empty());
        assert_eq!(program.exports.len(), 2);
        assert_eq!(program.exports[0].local.name, "squared");
        assert_eq!(program.exports[0].exported.name, "squared");
        let Item::Function(function) = &program.items[0] else {
            panic!("expected exported function");
        };
        assert!(function.declared_pure);
    }

    #[test]
    fn parses_export_aliases() {
        let arena = Bump::new();
        let program = parse_source(
            &arena,
            "int internalValue=7;export {internalValue as publicValue};",
        )
        .unwrap();

        assert_eq!(program.exports.len(), 1);
        assert_eq!(program.exports[0].local.name, "internalValue");
        assert_eq!(program.exports[0].exported.name, "publicValue");
    }

    #[test]
    fn treats_from_as_a_contextual_import_keyword() {
        let arena = Bump::new();
        let program = parse_source(
            &arena,
            r#"import {from as importedFrom} from "./source";
export int from(int value){return value;}
int result=from(3);"#,
        )
        .unwrap();

        assert_eq!(program.imports[0].specifiers[0].imported.name, "from");
        assert_eq!(program.imports[0].specifiers[0].local.name, "importedFrom");
        let Item::Function(function) = &program.items[0] else {
            panic!("expected exported function");
        };
        assert_eq!(function.name.name, "from");
        let Item::Stmt(Stmt::VarDecl(binding, ..)) = &program.items[1] else {
            panic!("expected variable declaration");
        };
        assert!(matches!(
            binding.initializer,
            Some(Expr {
                kind: ExprKind::Call { .. },
                ..
            })
        ));
    }

    #[test]
    fn d3_data_modifiers_preserve_identifier_calls_and_types() {
        let arena = Bump::new();
        parse_source(
            &arena,
            r#"
            void define(int value) {}
            void const(int value) {}
            define(1); const(2);
            void run() { define(3); const(4); const int local = 5; }
            define bool FEATURE = false;
            const int VALUE = 7;
        "#,
        )
        .unwrap();
        parse_source(
            &arena,
            "class define {} define value; class const {} const other;",
        )
        .unwrap();
        assert!(parse_source(&arena, "void run(){define bool LOCAL=false;}")
            .unwrap_err()
            .to_string()
            .contains("module-level"));
        assert!(parse_source(&arena, "define int function(){return 1;}").is_err());
    }

    #[test]
    fn parses_generic_functions_and_applied_class_types() {
        let arena = Bump::new();
        let program = parse_source(
            &arena,
            "T identity<T>(T value){return value;}class Box<T>{T value;init(T value){this.value=value;}}Box<int> box=new Box<int>(7);",
        )
        .unwrap();

        let Item::Function(function) = &program.items[0] else {
            panic!("expected generic function");
        };
        assert_eq!(function.type_params[0].name, "T");
        let Item::Class(class) = &program.items[1] else {
            panic!("expected generic class");
        };
        assert_eq!(class.type_params[0].name, "T");
        let Item::Stmt(Stmt::VarDecl(binding, ..)) = &program.items[2] else {
            panic!("expected applied class binding");
        };
        assert!(matches!(
            binding.ty.kind,
            TypeKind::Named { name: "Box", args } if args.len() == 1
        ));
    }

    #[test]
    fn parses_nullable_types_and_null_literals() {
        let arena = Bump::new();
        let program = parse_source(&arena, "string? label=null;int?[] values=[null,1];").unwrap();

        let Item::Stmt(Stmt::VarDecl(label, ..)) = &program.items[0] else {
            panic!("expected nullable binding");
        };
        assert!(matches!(label.ty.kind, TypeKind::Nullable(_)));
        assert!(matches!(
            label.initializer,
            Some(Expr {
                kind: ExprKind::Null(_),
                ..
            })
        ));
        let Item::Stmt(Stmt::VarDecl(values, ..)) = &program.items[1] else {
            panic!("expected nullable array binding");
        };
        assert!(matches!(
            values.ty.kind,
            TypeKind::Array(element) if matches!(element.kind, TypeKind::Nullable(_))
        ));
    }

    #[test]
    fn parses_number_as_the_web_numeric_type() {
        let arena = Bump::new();
        let program = parse_source(
            &arena,
            "number total=1;number scale(number value){return value*2;}",
        )
        .unwrap();
        let Item::Stmt(Stmt::VarDecl(total, ..)) = &program.items[0] else {
            panic!("expected number binding");
        };
        assert!(matches!(total.ty.kind, TypeKind::Float));
        let Item::Function(scale) = &program.items[1] else {
            panic!("expected number function");
        };
        assert!(matches!(scale.return_type.kind, TypeKind::Float));
        assert!(matches!(scale.params[0].parameter.ty.kind, TypeKind::Float));
    }

    #[test]
    fn parses_nullish_coalescing_and_assignment() {
        let arena = Bump::new();
        let program = parse_source(
            &arena,
            "string? optional=null;string value=optional??\"fallback\";optional??=\"stored\";",
        )
        .unwrap();

        let Item::Stmt(Stmt::VarDecl(value, ..)) = &program.items[1] else {
            panic!("expected coalesced variable declaration");
        };
        assert!(matches!(
            value.initializer,
            Some(Expr {
                kind: ExprKind::Binary {
                    op: BinaryOp::Nullish,
                    ..
                },
                ..
            })
        ));
        let Item::Stmt(Stmt::Expr(
            Expr {
                kind: ExprKind::Assignment { op, .. },
                ..
            },
            ..,
        )) = &program.items[2]
        else {
            panic!("expected nullish assignment expression");
        };
        assert_eq!(*op, AssignmentOp::Nullish);
    }

    #[test]
    fn parses_optional_member_and_index_access() {
        let arena = Bump::new();
        let program = parse_source(
            &arena,
            "int[]? values=null;int? length=values?.length;int? first=values?.[0];",
        )
        .unwrap();
        let Item::Stmt(Stmt::VarDecl(length, ..)) = &program.items[1] else {
            panic!("expected optional member binding");
        };
        assert!(matches!(
            length.initializer,
            Some(Expr {
                kind: ExprKind::OptionalMember { .. },
                ..
            })
        ));
        let Item::Stmt(Stmt::VarDecl(first, ..)) = &program.items[2] else {
            panic!("expected optional index binding");
        };
        assert!(matches!(
            first.initializer,
            Some(Expr {
                kind: ExprKind::OptionalIndex { .. },
                ..
            })
        ));
    }

    #[test]
    fn parses_union_types_with_postfix_precedence() {
        let arena = Bump::new();
        let program =
            parse_source(&arena, "string|int value=1;(string|int)[] values=[value];").unwrap();

        let Item::Stmt(Stmt::VarDecl(value, ..)) = &program.items[0] else {
            panic!("expected union binding");
        };
        assert!(matches!(value.ty.kind, TypeKind::Union(members) if members.len() == 2));
        let Item::Stmt(Stmt::VarDecl(values, ..)) = &program.items[1] else {
            panic!("expected union array binding");
        };
        assert!(matches!(
            values.ty.kind,
            TypeKind::Array(element)
                if matches!(element.kind, TypeKind::Union(members) if members.len() == 2)
        ));
    }

    #[test]
    fn parses_union_type_guards() {
        let arena = Bump::new();
        let program = parse_source(
            &arena,
            "bool isText(string|int value){return value is string;}",
        )
        .unwrap();

        let Item::Function(function) = &program.items[0] else {
            panic!("expected function");
        };
        let Stmt::Return {
            value:
                Some(Expr {
                    kind: ExprKind::TypeCheck { target, .. },
                    ..
                }),
            ..
        } = &function.body[0]
        else {
            panic!("expected type guard return");
        };
        assert!(matches!(target.kind, TypeKind::String));
    }

    #[test]
    fn parses_only_statically_resolvable_dynamic_imports() {
        let arena = Bump::new();
        let program = parse_source(
            &arena,
            "auto task=import(\"./feature\");task.then((auto module)=>module.run());",
        )
        .unwrap();
        let Item::Stmt(Stmt::VarDecl(binding, ..)) = &program.items[0] else {
            panic!("expected dynamic import binding");
        };
        assert!(matches!(
            binding.initializer,
            Some(Expr {
                kind: ExprKind::DynamicImport {
                    source: "./feature",
                    ..
                },
                ..
            })
        ));
        assert!(
            parse_source(&arena, "string path=\"./feature\";auto task=import(path);")
                .unwrap_err()
                .message
                .contains("static string")
        );
    }

    #[test]
    fn parses_async_exceptions_and_optional_catch_bindings() {
        let arena = Bump::new();
        let program = parse_source(
            &arena,
            "async int run(){try{throw null;}catch(auto error){return await Task.resolve(1);}finally{print(\"done\");}}try{print(1);}catch{}",
        )
        .unwrap();
        let Item::Function(function) = &program.items[0] else {
            panic!("expected async function");
        };
        assert!(function.is_async);
        let Stmt::Try {
            catch: Some(clause),
            finally: Some(_),
            ..
        } = &function.body[0]
        else {
            panic!("expected try/catch/finally");
        };
        assert_eq!(clause.binding.expect("catch binding").name.name, "error");
        assert!(matches!(clause.body[0], Stmt::Return { .. }));
        let Item::Stmt(Stmt::Try {
            catch: Some(clause),
            ..
        }) = &program.items[1]
        else {
            panic!("expected binding-free catch");
        };
        assert!(clause.binding.is_none());
        assert!(parse_source(&arena, "try{print(1);}")
            .unwrap_err()
            .message
            .contains("requires a `catch` or `finally`"));
    }

    #[test]
    fn parses_class_inheritance_and_super_constructor_calls() {
        let arena = Bump::new();
        let program = parse_source(
            &arena,
            "class Base<T>{T value;init(T value){this.value=value;}}class Child extends Base<int>{init(int value){super(value);}}",
        )
        .unwrap();
        let Item::Class(child) = &program.items[1] else {
            panic!("expected derived class");
        };
        assert!(matches!(
            child.base.expect("base type").kind,
            TypeKind::Named { name: "Base", args } if args.len() == 1
        ));
        let ClassMember::Constructor(constructor) = &child.members[0] else {
            panic!("expected constructor");
        };
        assert!(matches!(constructor.body[0], Stmt::SuperCall { .. }));
    }

    #[test]
    fn parses_fixed_arity_javascript_method10_adapter() {
        let arena = Bump::new();
        let program = parse_source(
            &arena,
            "JsValue callback=JS.method10((JsValue self,JsValue a,JsValue b,JsValue c,JsValue d,JsValue e,JsValue f,JsValue g,JsValue h,JsValue i,JsValue j)=>j);",
        )
        .unwrap();
        let Item::Stmt(Stmt::VarDecl(binding, ..)) = &program.items[0] else {
            panic!("expected adapter binding");
        };
        let Some(Expr {
            kind: ExprKind::Call { callee, args, .. },
            ..
        }) = &binding.initializer
        else {
            panic!("expected adapter call");
        };
        assert!(matches!(
            callee,
            Expr { kind: ExprKind::Member {
                object,
                property,
                ..
            }, .. } if property.name == "method10"
                && matches!(object, Expr { kind: ExprKind::Ident(identifier), .. } if identifier.name == "JS")
        ));
        let [Argument {
            expression:
                Expr {
                    kind: ExprKind::ArrowFunction { params, .. },
                    ..
                },
            ..
        }] = args
        else {
            panic!("expected one callback");
        };
        assert_eq!(params.len(), 11);
    }

    #[test]
    fn parses_generators_yield_and_delegated_yield() {
        let arena = Bump::new();
        let program =
            parse_source(&arena, "generator int values(){yield 1;yield* [2,3];}").unwrap();
        let Item::Function(function) = &program.items[0] else {
            panic!("expected generator function");
        };
        assert!(function.is_generator);
        assert!(matches!(
            function.body[0],
            Stmt::Yield {
                delegate: false,
                ..
            }
        ));
        assert!(matches!(
            function.body[1],
            Stmt::Yield { delegate: true, .. }
        ));
    }

    #[test]
    fn accepts_reserved_identifier_names_for_host_properties() {
        let arena = Bump::new();
        let program = parse_source(
            &arena,
            "class Ast{bool generator;bool async;}auto a=value.default;auto b=value?.catch;auto c=value.extends;auto d=value.super;auto e=value.import;auto f=value.true;auto g=value.int;Record<int> keys=record{generator:1,async:2};",
        )
        .unwrap();
        let properties = program
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Stmt(Stmt::VarDecl(
                    VarDecl {
                        initializer:
                            Some(Expr {
                                kind: ExprKind::Member { property, .. },
                                ..
                            }),
                        ..
                    },
                    ..,
                ))
                | Item::Stmt(Stmt::VarDecl(
                    VarDecl {
                        initializer:
                            Some(Expr {
                                kind: ExprKind::OptionalMember { property, .. },
                                ..
                            }),
                        ..
                    },
                    ..,
                )) => Some(property.name),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            properties,
            ["default", "catch", "extends", "super", "import", "true", "int"]
        );
        let Item::Class(class) = &program.items[0] else {
            panic!("expected class declaration");
        };
        assert!(
            matches!(&class.members[0], ClassMember::Field(field) if field.name.name == "generator")
        );
        assert!(
            matches!(&class.members[1], ClassMember::Field(field) if field.name.name == "async")
        );
        let Item::Stmt(Stmt::VarDecl(
            VarDecl {
                initializer:
                    Some(Expr {
                        kind: ExprKind::RecordLiteral { entries, .. },
                        ..
                    }),
                ..
            },
            ..,
        )) = &program.items[8]
        else {
            panic!("expected record declaration");
        };
        assert!(
            matches!(&entries[0], RecordElement::Entry(entry) if entry.key.name == "generator")
        );
        assert!(matches!(&entries[1], RecordElement::Entry(entry) if entry.key.name == "async"));
    }
}

/// Whether `kind` can begin an operand (a conditional's branch).
fn token_starts_operand(kind: &TokenKind<'_>) -> bool {
    matches!(
        kind,
        TokenKind::Ident(_)
            | TokenKind::IntLiteral(_)
            | TokenKind::FloatLiteral(_)
            | TokenKind::StringLiteral(_)
            | TokenKind::TemplateLiteral(_)
            | TokenKind::True
            | TokenKind::False
            | TokenKind::Null
            | TokenKind::New
            | TokenKind::Super
            | TokenKind::If
            | TokenKind::Match
            | TokenKind::Await
            | TokenKind::Int
            | TokenKind::Float
            | TokenKind::Number
            | TokenKind::String
            | TokenKind::Bool
            | TokenKind::LParen
            | TokenKind::LBracket
            | TokenKind::Bang
            | TokenKind::Tilde
            | TokenKind::Minus
            | TokenKind::PlusPlus
            | TokenKind::MinusMinus
    )
}
