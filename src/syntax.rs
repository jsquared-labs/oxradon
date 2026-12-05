//! Parsing that accepts exactly what CPython 3.14's `ast.parse(str)` accepts.
//!
//! radon reports a file as an error whenever `ast.parse` raises, so the set of
//! accepted programs is part of its output. Ruff's parser differs at the edges:
//! - it accepts syntax from newer Python versions, which it reports separately
//!   as "unsupported syntax" for a target version;
//! - it skips a leading BOM and tolerates NUL bytes;
//! - it does not run the checks CPython makes while building the AST: the
//!   `__future__` features of a module's leading imports, how deeply
//!   f-/t-string fields nest through format specs, and rejecting a non-ASCII
//!   `NAME` that NFKC-normalizes to `None`, `True` or `False`
//!   (`_PyPegen_new_identifier`);
//! - its lexer reads two things differently from CPython's: `{{` in a format
//!   spec after a nested field, which CPython reads as text and Ruff as the
//!   start of another field, and tabs in indentation, which CPython measures
//!   with tab stops of 8 and 1 and Ruff with 2 and 1. On the files that could
//!   have either, a port of CPython's lexer runs first ([`rawtok::prepass`]).
//!
//! The wording of errors may differ from CPython's, but an error CPython's
//! lexer reports is worded by that port, in every file: where Ruff rejects a
//! file the port has not read, the port reads it then. An f-/t-string
//! conversion error (`f"{x!z}"`) is worded as CPython words it too.
//!
//! `from __future__ import barry_as_FLUFL` (which enables `<>`) is not
//! supported: Ruff's grammar has no `<>`.

use std::borrow::Cow;

use ruff_python_ast::helpers::body_without_leading_docstring;
use ruff_python_ast::token::{Token, TokenKind, Tokens};
use ruff_python_ast::visitor::{self, Visitor};
use ruff_python_ast::{
    Expr, InterpolatedStringElement, InterpolatedStringElements, Mod, ModModule, PythonVersion,
    Stmt,
};
use ruff_python_parser::{
    InterpolatedStringErrorType, LexicalErrorType, Mode, ParseError, ParseErrorType, ParseOptions,
    Parsed,
};
use ruff_text_size::{Ranged, TextRange, TextSize};

use crate::error::Error;
use crate::limits::{MAX_EXPR_NESTING, MAX_FSTRING_LEVEL, MAX_INDENT, MAX_LEVEL, MAX_STR_DIGITS};
use crate::pyfmt::{identifier_error, py_repr};
use crate::rawtok;
use crate::source::{Source, syntax_error};

/// The Python version whose `ast.parse` oxradon matches.
const PYTHON_VERSION: PythonVersion = PythonVersion::PY314;

/// `__future__.all_feature_names` in CPython 3.14.
const FUTURE_FEATURES: [&str; 10] = [
    "nested_scopes",
    "generators",
    "division",
    "absolute_import",
    "with_statement",
    "print_function",
    "unicode_literals",
    "barry_as_FLUFL",
    "generator_stop",
    "annotations",
];

/// Parse `text` like CPython 3.14's `ast.parse`.
///
/// # Errors
/// The syntax error, laid out as CPython's `msg (<unknown>, line N)`, or a
/// plain `ValueError` message (for a NUL byte or a non-ASCII constant name).
/// The message and line are CPython's for a leading BOM, a NUL, an error its
/// lexer reports ([`rawtok::prepass`], which adds one refusal of oxradon's
/// own), an f-/t-string conversion error and the ported checks; any other
/// error has Ruff's.
pub(crate) fn parse(text: &str, src: &Source<'_>) -> Result<Parsed<ModModule>, Error> {
    if text.starts_with('\u{feff}') {
        return Err(syntax_error("invalid non-printable character U+FEFF", 1));
    }
    if text.contains('\0') {
        return Err(Error::new("source code string cannot contain null bytes"));
    }
    // Where Ruff's lexer could read the text differently from CPython's,
    // CPython's runs first: bytes the two read differently are respelled for
    // Ruff, in a copy of the same length. Ruff never sees a byte of a guarded
    // text that the strict lexer has not accepted and repaired (if the strict
    // lexer rejects inside an interpolated string, `resolve_lexical_error` may
    // hand Ruff only the repaired prefix up to `fail_start`). Every other text
    // goes to Ruff as it is.
    let lexed = rawtok::needs_prepass(text);
    let repairs = if lexed {
        match rawtok::prepass(text) {
            Ok(repairs) => Some(repairs),
            Err(lexical) => {
                // Ruff has not read the text: where a constant name could win,
                // read the repaired prefix for a parser error before it.
                let limit = lexical
                    .constant_name
                    .as_ref()
                    .and_then(|_| prefix_parser_limit(text, &lexical));
                return Err(resolve_lexical_error(text, src, &lexical, limit));
            }
        }
    } else {
        None
    };
    let repaired = repairs.filter(|r| !r.is_empty()).map(|r| r.apply(text));
    let failure = match parse_and_check(repaired.as_deref().unwrap_or(text), text, src) {
        Ok(parsed) => {
            // CPython's lexer must accept whatever is accepted here. On the
            // texts it read above it already has; a debug build runs it on
            // the others too.
            debug_assert!(
                lexed || rawtok::prepass(text).is_ok(),
                "accepted, but CPython's lexer fails: {:?}",
                rawtok::prepass(text).err()
            );
            return Ok(parsed);
        }
        Err(error) => error,
    };
    // The text is an error. If CPython's lexer rejects it too, the error to
    // report is usually that lexer's, in CPython's words. (It has already
    // accepted a text it read above.) The exception approximates CPython's
    // (see `LexError::yields_before`): some lexer errors give way to a parser
    // error on an earlier line, for which Ruff's first error stands in only
    // when it represents a CPython parser error (`may_stand_in_for_parser`).
    // Ruff's own lexer errors (such as `IndentationError` or `Eof`, which Ruff
    // places on the line a continuation starts on rather than ends on) cannot.
    if !lexed
        && let Err(lexical) = rawtok::prepass(text)
        && lexical
            .yields_before
            .is_none_or(|first| match failure.rival {
                Rival::Lexer => true,
                Rival::Parser => failure.line >= first,
                // CPython's parser asked its lexer for the token here: the
                // lexer's error is the file's only if it failed by then.
                Rival::ParserUntil(at) => lexical.fail_start <= at,
            })
    {
        return Err(resolve_lexical_error(
            text,
            src,
            &lexical,
            failure.name_limit,
        ));
    }
    Err(failure.error)
}

/// Outcome of [`parse_and_check`] when it rejects a file.
struct ParseFailure {
    /// The error to report if Ruff's error stands (no strict-lexer override).
    error: Error,
    /// Line of Ruff's error, for `LexError::yields_before`.
    line: u32,
    /// How Ruff's error competes with a strict-lexer failure.
    rival: Rival,
    /// How far CPython's parser gets before Ruff's first error stops it
    /// ([`parser_limit`]): a constant name after it is never built.
    name_limit: Option<TextSize>,
}

/// How Ruff's first error competes with a strict-lexer failure to be the
/// file's error (see `LexError::yields_before`).
enum Rival {
    /// An error CPython's own lexer reports: the strict lexer's stands.
    Lexer,
    /// Stands in for CPython's parser error, on its line.
    Parser,
    /// As `Parser`, where CPython's parser asked for its next token at this
    /// offset (see [`demanded_token`]).
    ParserUntil(usize),
}

/// Whether Ruff's `error` represents an error CPython's parser (rather than its
/// lexer) reports, so it may stand in for CPython's parser error when competing
/// with a strict-lexer failure.
///
/// Exhaustive over every `LexicalErrorType` variant in `ruff_python_parser`
/// 0.0.22 so any new variant on upgrade must be classified explicitly.
fn may_stand_in_for_parser(error: &ParseErrorType) -> bool {
    match error {
        ParseErrorType::Lexical(lexical) => match lexical {
            // CPython's lexer accepts printable ASCII punctuation (`$`, `?`,
            // `` ` ``) and its parser rejects them; non-ASCII and non-printable
            // characters are rejected by CPython's lexer.
            LexicalErrorType::UnrecognizedToken { tok } => matches!(tok, ' '..='~'),
            // Emitted by Ruff's `string.rs` literal decoder
            // (`_PyPegen_parse_string` in CPython's parser, not its lexer).
            LexicalErrorType::UnicodeError
            | LexicalErrorType::MissingUnicodeLbrace
            | LexicalErrorType::MissingUnicodeRbrace
            | LexicalErrorType::StringError
            | LexicalErrorType::InvalidByteLiteral => true,
            // CPython's own lexer reports all of these.
            LexicalErrorType::IndentationError
            | LexicalErrorType::Eof
            | LexicalErrorType::LineContinuationError
            | LexicalErrorType::UnclosedStringError
            | LexicalErrorType::FStringError(_)
            | LexicalErrorType::TStringError(_)
            | LexicalErrorType::OtherError(_) => false,
        },
        _ => true,
    }
}

/// Turn a strict-lexer failure into its reported error: an earlier
/// interpolated-string conversion diagnostic or non-ASCII constant-name
/// `ValueError` (`_PyPegen_new_identifier`, `Parser/pegen.c`) wins when
/// CPython's parser reaches it before the lexer fails. `parser_limit` is how
/// far the parser gets before a parser error stops it ([`parser_limit`]): a
/// constant name after that is never built, and the lexer's error stands, as
/// CPython reports a lexer error later in the file over its parser's.
fn resolve_lexical_error(
    text: &str,
    src: &Source<'_>,
    lexical: &rawtok::LexError,
    parser_limit: Option<TextSize>,
) -> Error {
    let reached = lexical
        .constant_name
        .as_deref()
        .filter(|c| parser_limit.is_none_or(|limit| c.at <= limit.to_usize()));
    if let Some(repairs) = &lexical.repairs
        && let Some((conversion, conv_limit)) =
            conversion_in_prefix(text, src, lexical.fail_start, repairs)
    {
        if let Some(constant) = reached
            && constant.at <= conv_limit
        {
            return constant_name_error(constant.name);
        }
        return conversion;
    }
    if let Some(constant) = reached {
        return constant_name_error(constant.name);
    }
    syntax_error(&lexical.message, lexical.line)
}

/// How far CPython's parser gets before Ruff's first error stops it: the
/// offset through which a non-ASCII constant name is still built
/// ([`first_constant_name`]). `None` when Ruff finds no error, or its first
/// error is one CPython's lexer reports, which the parser reads up to.
fn parser_limit(parsed: &Parsed<Mod>, text: &str) -> Option<TextSize> {
    if let Some(e) = parsed.errors().first() {
        if let Some((_, conv_kind)) = conversion_error_kind(&e.error) {
            return Some(conversion_constant_limit(conv_kind, e.location));
        }
        // CPython's parser asks for an `INDENT` and is given the token Ruff's
        // error is on (`if x:\nＮｏｎｅ`): it builds no name there.
        if missing_block(e) {
            let before = e.location.start().checked_sub(TextSize::from(1));
            return Some(before.unwrap_or_default());
        }
        let parser =
            demanded_token(e, parsed.tokens(), text).is_some() || may_stand_in_for_parser(&e.error);
        return parser.then(|| e.location.start());
    }
    parsed
        .unsupported_syntax_errors()
        .first()
        .map(|e| e.range.start())
}

/// [`parser_limit`] for a text Ruff has not read, from the repaired prefix up
/// to the strict lexer's failure: every byte of it the strict lexer accepted,
/// with the repairs it recorded there. Cutting the text off makes only errors
/// at the prefix's end (past the constant name) and lexer errors (a bracket
/// left open), neither of which limits the name.
fn prefix_parser_limit(text: &str, lexical: &rawtok::LexError) -> Option<TextSize> {
    let prefix = &text[..lexical.fail_start];
    let prefix_repairs = lexical
        .constant_name
        .as_ref()
        .and_then(|c| c.prefix_repairs.as_ref());
    let repairs = lexical.repairs.as_ref().or(prefix_repairs);
    parser_limit(&parse_prefix(prefix, repairs), prefix)
}

/// Ruff's parse of a prefix the strict lexer accepted, with the repairs it
/// recorded there.
fn parse_prefix(prefix: &str, repairs: Option<&rawtok::Repairs>) -> Parsed<Mod> {
    let repaired = repairs.filter(|r| !r.is_empty()).map(|r| r.apply(prefix));
    let options = ParseOptions::from(Mode::Module).with_target_version(PYTHON_VERSION);
    ruff_python_parser::parse_unchecked(repaired.as_deref().unwrap_or(prefix), options)
}

/// Check the repaired prefix `0..fail_start` for a CPython interpolated-string
/// conversion diagnostic that CPython's parser raises before reaching the
/// lexer failure (`_PyPegen_check_fstring_conversion`). Returns the error and
/// the byte offset through which a non-ASCII constant name precedes (or is)
/// the conversion token.
///
/// Safety on guarded inputs: `rawtok::prepass` accepted every byte in
/// `0..fail_start` and recorded every `{{` and used-tab repair within it;
/// nothing at or after `fail_start` reaches Ruff.
fn conversion_in_prefix(
    text: &str,
    src: &Source<'_>,
    fail_start: usize,
    repairs: &rawtok::Repairs,
) -> Option<(Error, usize)> {
    let parsed = parse_prefix(&text[..fail_start], Some(repairs));

    // Guard 1: the earliest syntax error must be a Ruff parser conversion
    // error.
    let first = parsed.errors().first()?;
    let (string_kind, conv_kind) = conversion_error_kind(&first.error)?;

    // Guard 2: the conversion token must be real and strictly before
    // `fail_start`.
    let loc = first.location;
    if loc.start().to_usize() >= fail_start {
        return None;
    }
    let tokens = parsed.tokens();
    match conv_kind {
        InterpolatedStringErrorType::InvalidConversionFlag => {
            if loc.is_empty() || token_at(tokens, loc.start())?.kind() == TokenKind::EndOfFile {
                return None;
            }
        }
        InterpolatedStringErrorType::ConversionFlagNotImmediatelyAfterExclamation => {
            if loc.end().to_usize() >= fail_start
                || token_at(tokens, loc.end())?.kind() != TokenKind::Identifier
            {
                return None;
            }
        }
        _ => return None,
    }

    // Guard 3: no earlier version or integer-digit check failed before the
    // conversion (`future_parse` runs post-AST in CPython, so it is excluded;
    // Unicode 16 identifiers and stack limits were already checked by prepass).
    if parsed
        .unsupported_syntax_errors()
        .iter()
        .any(|e| e.range.start() < loc.start())
    {
        return None;
    }
    for token in tokens {
        if token.start() >= loc.start() {
            break;
        }
        if token.kind() == TokenKind::Int
            && check_int_digits(&text[token.range()], token.start()).is_err()
        {
            return None;
        }
    }

    let (message, line) = format_conversion_error(string_kind, conv_kind, loc, tokens, text, src);
    let limit = conversion_constant_limit(conv_kind, loc).to_usize();
    Some((syntax_error(message, line), limit))
}

/// Byte offset through which a non-ASCII constant name precedes (or is) a
/// conversion diagnostic: for `ConversionFlagNotImmediatelyAfterExclamation`,
/// the conversion's `Identifier` starts at `loc.end()`; for
/// `InvalidConversionFlag`, it starts at `loc.start()`.
fn conversion_constant_limit(conv_kind: &InterpolatedStringErrorType, loc: TextRange) -> TextSize {
    match conv_kind {
        InterpolatedStringErrorType::ConversionFlagNotImmediatelyAfterExclamation => loc.end(),
        _ => loc.start(),
    }
}

/// Extract the string prefix and conversion error subtype when `error` is a
/// Ruff parser conversion diagnostic.
fn conversion_error_kind(
    error: &ParseErrorType,
) -> Option<(&'static str, &InterpolatedStringErrorType)> {
    match error {
        ParseErrorType::FStringError(
            kind @ (InterpolatedStringErrorType::InvalidConversionFlag
            | InterpolatedStringErrorType::ConversionFlagNotImmediatelyAfterExclamation),
        ) => Some(("f-string", kind)),
        ParseErrorType::TStringError(
            kind @ (InterpolatedStringErrorType::InvalidConversionFlag
            | InterpolatedStringErrorType::ConversionFlagNotImmediatelyAfterExclamation),
        ) => Some(("t-string", kind)),
        _ => None,
    }
}

/// Format an f-/t-string conversion diagnostic in CPython 3.14's exact words
/// (`_PyPegen_check_fstring_conversion`, `Parser/action_helpers.c`).
fn format_conversion_error(
    string_kind: &str,
    conv_kind: &InterpolatedStringErrorType,
    loc: TextRange,
    tokens: &Tokens,
    text: &str,
    src: &Source<'_>,
) -> (String, u32) {
    if matches!(
        conv_kind,
        InterpolatedStringErrorType::ConversionFlagNotImmediatelyAfterExclamation
    ) {
        return (
            format!("{string_kind}: conversion type must come right after the exclamation mark"),
            src.line(loc.start()),
        );
    }
    let Some(token) = token_at(tokens, loc.start()) else {
        return (
            format!("{string_kind}: invalid conversion character"),
            src.line(loc.start()),
        );
    };
    let kind = token.kind();
    if kind.is_soft_keyword() {
        // CPython lexes soft keywords (`match`, `case`, `type`, `lazy`) as
        // `NAME` and checks adjacency before validating the name; Ruff sends
        // them down its non-name branch without an adjacency check.
        if let Some(bang) = preceding_exclamation(tokens, loc.start())
            && bang.end() != loc.start()
        {
            return (
                format!(
                    "{string_kind}: conversion type must come right after the exclamation mark"
                ),
                src.line(bang.start()),
            );
        }
    }
    if kind == TokenKind::Identifier || kind.is_soft_keyword() {
        let normalized = normalize_identifier(&text[loc]);
        return (
            format!(
                "{string_kind}: invalid conversion character {}: expected 's', 'r', or 'a'",
                py_repr(normalized.as_ref())
            ),
            src.line(loc.start()),
        );
    }
    if matches!(kind, TokenKind::Colon | TokenKind::Rbrace) {
        return (
            format!("{string_kind}: missing conversion character"),
            src.line(loc.start()),
        );
    }
    (
        format!("{string_kind}: invalid conversion character"),
        src.line(loc.start()),
    )
}

/// The token starting at `offset` in `tokens`, if any.
fn token_at(tokens: &Tokens, offset: TextSize) -> Option<&Token> {
    let slice = tokens.as_ref();
    let idx = slice.partition_point(|t| t.start() < offset);
    slice.get(idx).filter(|t| t.start() == offset)
}

/// The `!` token immediately before `offset`, skipping comments and
/// non-logical newlines.
fn preceding_exclamation(tokens: &Tokens, offset: TextSize) -> Option<&Token> {
    let slice = tokens.as_ref();
    let idx = slice.partition_point(|t| t.start() < offset);
    for token in slice[..idx].iter().rev() {
        match token.kind() {
            TokenKind::Comment | TokenKind::NonLogicalNewline => {}
            TokenKind::Exclamation => return Some(token),
            _ => return None,
        }
    }
    None
}

/// NFKC-normalize a validated Python identifier using Ruff's identifier
/// normalizer (no direct `unicode-normalization` dependency). Ruff lexes a
/// name with a non-ASCII character as a name whatever it normalizes to, as
/// CPython does: no spelling of `if` here is a keyword.
fn normalize_identifier(raw: &str) -> Cow<'_, str> {
    if raw.is_ascii() {
        return Cow::Borrowed(raw);
    }
    let options = ParseOptions::from(Mode::Expression).with_target_version(PYTHON_VERSION);
    let parsed = ruff_python_parser::parse_unchecked(raw, options);
    if let ruff_python_ast::Mod::Expression(expr) = parsed.into_syntax()
        && let Expr::Name(name) = expr.body.as_ref()
    {
        return Cow::Owned(name.id.as_str().to_owned());
    }
    Cow::Borrowed(raw)
}

/// `_PyPegen_new_identifier` (`Parser/pegen.c`): a non-ASCII `NAME` token
/// whose NFKC normalization is `None`, `True` or `False` raises `ValueError`
/// when CPython builds the identifier node.
pub(crate) fn constant_name(raw: &str) -> Option<&'static str> {
    // NFKC maps each character to one or more, and no ASCII letter is a
    // composition, so a name of more than five characters cannot normalize to
    // these. This spares the parse in `normalize_identifier` for almost every
    // non-ASCII name.
    if raw.is_ascii() || raw.chars().nth(5).is_some() {
        return None;
    }
    match normalize_identifier(raw).as_ref() {
        "None" => Some("None"),
        "True" => Some("True"),
        "False" => Some("False"),
        _ => None,
    }
}

/// Format CPython's `ValueError` for a non-ASCII constant name
/// (`_PyPegen_new_identifier`, `Parser/pegen.c`), with no line suffix.
fn constant_name_error(name: &str) -> Error {
    Error::new(format!(
        "identifier field can't represent '{name}' constant"
    ))
}

/// The first non-ASCII `Identifier` token starting at or before `limit` whose
/// NFKC normalization is `None`, `True` or `False` (`_PyPegen_new_identifier`,
/// `Parser/pegen.c`).
///
/// shortcut: checks only tokens at or before Ruff's error start offset, so a
/// constant name after a parser error on the same line (`a b Ｎｏｎｅ`) keeps
/// Ruff's error where CPython's second parser pass sometimes builds the name
/// and raises `ValueError`; and a name Ruff's error is on is reported where
/// CPython's parser sometimes rejects the statement without building it
/// (`import a Ｎｏｎｅ`). Which one CPython does depends on its `invalid_*`
/// rules. Both are errors either way. Revisit when parser/lexer error
/// ordering is ported (see `LexError::yields_before`).
fn first_constant_name(text: &str, tokens: &Tokens, limit: TextSize) -> Option<&'static str> {
    if text.is_ascii() {
        return None;
    }
    for token in tokens {
        if token.start() > limit {
            break;
        }
        if token.kind() == TokenKind::Identifier
            && let Some(name) = constant_name(&text[token.range()])
        {
            return Some(name);
        }
    }
    None
}

/// Ruff's error for a compound statement with no indented block.
fn missing_block(e: &ParseError) -> bool {
    matches!(&e.error, ParseErrorType::OtherError(msg) if msg.starts_with("Expected an indented block"))
}

/// Where CPython's parser asked for its next token, when Ruff places
/// `"Expected an indented block..."` on the compound header's `Newline`
/// because the next token was a zero-length `Dedent` or `EndOfFile`
/// (`parser/statement.rs`): the start of the next token that is not trivia,
/// or the end of the text. `None` for any other error.
fn demanded_token(e: &ParseError, tokens: &Tokens, text: &str) -> Option<usize> {
    if !missing_block(e)
        || token_at(tokens, e.location.start()).is_none_or(|t| t.kind() != TokenKind::Newline)
    {
        return None;
    }
    let slice = tokens.as_ref();
    let start = slice.partition_point(|t| t.start() < e.location.end());
    let next = slice[start..].iter().find(|token| {
        !matches!(
            token.kind(),
            TokenKind::Newline
                | TokenKind::NonLogicalNewline
                | TokenKind::Comment
                | TokenKind::Dedent
        )
    });
    Some(next.map_or(text.len(), |token| token.start().to_usize()))
}

/// Parse with Ruff and run the ported checks. Ruff reads `source`: `text`
/// itself, or its copy with the bytes Ruff would misread respelled. The
/// checks read `text`. Positions are the same in both.
///
/// # Errors
/// The first error, its line, and how it competes with a strict-lexer failure.
fn parse_and_check(
    source: &str,
    text: &str,
    src: &Source<'_>,
) -> Result<Parsed<ModModule>, ParseFailure> {
    let options = ParseOptions::from(Mode::Module).with_target_version(PYTHON_VERSION);
    let parsed = ruff_python_parser::parse_unchecked(source, options);
    // A constant name the parser reaches before its error is the file's error.
    let name_limit = parser_limit(&parsed, text);
    let reject = |message: String, line: u32, rival: Rival| {
        let constant =
            name_limit.and_then(|limit| first_constant_name(text, parsed.tokens(), limit));
        Err(ParseFailure {
            error: constant.map_or_else(|| syntax_error(message, line), constant_name_error),
            line,
            rival,
            name_limit,
        })
    };
    if let Some(e) = parsed.errors().first() {
        if let Some((string_kind, conv_kind)) = conversion_error_kind(&e.error) {
            let (message, line) = format_conversion_error(
                string_kind,
                conv_kind,
                e.location,
                parsed.tokens(),
                text,
                src,
            );
            return reject(message, line, Rival::Parser);
        }
        let rival = match demanded_token(e, parsed.tokens(), text) {
            Some(at) => Rival::ParserUntil(at),
            None if may_stand_in_for_parser(&e.error) => Rival::Parser,
            None => Rival::Lexer,
        };
        return reject(e.error.to_string(), src.line(e.location.start()), rival);
    }
    if let Some(e) = parsed.unsupported_syntax_errors().first() {
        return reject(e.to_string(), src.line(e.range.start()), Rival::Parser);
    }
    let parsed = parsed
        .try_into_module()
        .expect("module mode yields a module");
    let tokens = parsed.tokens();
    let scan = TokenScan::new(text, tokens);
    // The scan may only ever err toward running the exact checks.
    debug_assert!(scan.suspect || check_tokens(text, tokens).is_ok());
    debug_assert!(scan.has_templates || FieldDepthCheck::run(&parsed).is_ok());
    let token_checks = if scan.suspect {
        check_tokens(text, tokens)
    } else {
        Ok(())
    };
    let checked = token_checks
        .and_then(|()| Ok(check_future_imports(parsed.syntax())?))
        .and_then(|()| {
            if scan.has_templates {
                Ok(FieldDepthCheck::run(&parsed)?)
            } else {
                Ok(())
            }
        });
    if let Err(err) = checked {
        let (error, at) = match err {
            CheckError::Syntax(message, at) => (syntax_error(message, src.line(at)), at),
            CheckError::Plain(error, at) => (error, at),
        };
        return Err(ParseFailure {
            error,
            line: src.line(at),
            rival: Rival::Parser,
            name_limit: None,
        });
    }
    Ok(parsed)
}

/// Failure from [`check_tokens`]: a syntax error (reported with a line suffix)
/// or a non-syntax `ValueError` (reported verbatim, with its offset for error
/// ordering).
enum CheckError {
    Syntax(String, TextSize),
    Plain(Error, TextSize),
}

/// The syntax-error checks report `(message, offset)`.
impl From<(String, TextSize)> for CheckError {
    fn from((message, at): (String, TextSize)) -> Self {
        Self::Syntax(message, at)
    }
}

/// What one pass over the tokens rules out, so that the exact checks run only
/// on the rare file that could fail them. Nearly every file is nowhere near a
/// limit, and [`check_tokens`] branches on each token's kind, which is slow
/// over millions of tokens; this pass keeps the same counts with a table.
///
/// It may be wrong in one direction only: `suspect` must be true whenever
/// [`check_tokens`] would fail (a debug build asserts it on every file).
struct TokenScan {
    /// Some token could fail [`check_tokens`]: nesting passed a limit (or
    /// closed more than it opened), a token is long enough to be an integer
    /// literal with too many digits, or the text is not ASCII, so a name
    /// could hold a character CPython does not know.
    suspect: bool,
    /// There is an f-string or a t-string, so a field could nest too deep.
    has_templates: bool,
}

/// What each kind of token adds to the tokenizer's three stacks: open
/// brackets, indentation levels, and f-/t-string modes.
const STACK_DELTAS: [[i8; 3]; 256] = {
    let mut table = [[0; 3]; 256];
    table[TokenKind::Lpar as usize][0] = 1;
    table[TokenKind::Lsqb as usize][0] = 1;
    table[TokenKind::Lbrace as usize][0] = 1;
    table[TokenKind::Rpar as usize][0] = -1;
    table[TokenKind::Rsqb as usize][0] = -1;
    table[TokenKind::Rbrace as usize][0] = -1;
    table[TokenKind::Indent as usize][1] = 1;
    table[TokenKind::Dedent as usize][1] = -1;
    table[TokenKind::FStringStart as usize][2] = 1;
    table[TokenKind::TStringStart as usize][2] = 1;
    table[TokenKind::FStringEnd as usize][2] = -1;
    table[TokenKind::TStringEnd as usize][2] = -1;
    table
};

/// The highest count each stack may reach without failing [`check_tokens`],
/// which compares before it counts: an opening bracket fails at `MAX_LEVEL`,
/// an indent at `MAX_INDENT - 1`, and an f-/t-string start at
/// `MAX_FSTRING_LEVEL` modes (the regular mode included). Keep the two in
/// step.
// The limits are small constants, so the casts are exact.
#[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
const STACK_LIMITS: [i32; 3] = [
    MAX_LEVEL as i32,
    MAX_INDENT as i32 - 1,
    MAX_FSTRING_LEVEL as i32,
];

impl TokenScan {
    fn new(text: &str, tokens: &Tokens) -> Self {
        // As `check_tokens` starts them: no bracket, no indent, one mode.
        let mut counts = [0_i32, 0, 1];
        // Negative once any count has passed its limit or gone below zero:
        // each term's sign bit is set in exactly those cases, and OR keeps it.
        // (Only unbalanced tokens go below zero, where `check_tokens`
        // saturates instead; it then decides.)
        let mut out_of_range = 0_i32;
        // OR never clears a bit, so this is non-zero once any f-/t-string
        // started or ended.
        let mut templates = 0_i8;
        let mut long_token = false;
        for token in tokens {
            let deltas = STACK_DELTAS[token.kind() as usize];
            for ((count, delta), limit) in counts.iter_mut().zip(deltas).zip(STACK_LIMITS) {
                *count += i32::from(delta);
                out_of_range |= (limit - *count) | *count;
            }
            templates |= deltas[2];
            // An integer literal with too many digits is at least this long.
            long_token |= token.range().len().to_usize() > MAX_STR_DIGITS;
        }
        Self {
            suspect: out_of_range < 0 || long_token || !text.is_ascii(),
            has_templates: templates != 0,
        }
    }
}

/// The checks CPython makes token by token that Ruff's lexer does not. They
/// run in token order, so among these the first failure in the file is the
/// one reported (a file that also fails a later check in [`parse`] is an
/// error either way; only the message can differ):
/// - the tokenizer's fixed-size stacks (`Parser/lexer/lexer.c`): brackets
///   nested past [`MAX_LEVEL`], indentation past [`MAX_INDENT`] levels, and
///   f-/t-strings nested past [`MAX_FSTRING_LEVEL`];
/// - identifiers ([`check_identifier`]) and decimal integer literals
///   ([`check_int_digits`]).
///
/// [`TokenScan`] decides whether this runs at all, so a check added here
/// needs its counterpart there.
fn check_tokens(text: &str, tokens: &Tokens) -> Result<(), CheckError> {
    let mut level = 0; // `tok->level`: open brackets, f-string fields included
    let mut indent = 0; // `tok->indent`
    let mut modes = 1; // the mode stack: regular mode, plus each open f-/t-string
    // Only a name with a non-ASCII character needs checking, and most files
    // have none.
    let ascii = text.is_ascii();
    for token in tokens {
        let too_deep = |what: &str| Err((format!("too many {what}"), token.start()).into());
        match token.kind() {
            TokenKind::Lpar | TokenKind::Lsqb | TokenKind::Lbrace => {
                if level >= MAX_LEVEL {
                    return too_deep("nested parentheses");
                }
                level += 1;
            }
            TokenKind::Rpar | TokenKind::Rsqb | TokenKind::Rbrace => {
                level = level.saturating_sub(1);
            }
            TokenKind::Indent => {
                if indent + 1 >= MAX_INDENT {
                    return too_deep("levels of indentation");
                }
                indent += 1;
            }
            TokenKind::Dedent => indent = indent.saturating_sub(1),
            TokenKind::FStringStart | TokenKind::TStringStart => {
                if modes >= MAX_FSTRING_LEVEL {
                    return too_deep("nested f-strings or t-strings");
                }
                modes += 1;
            }
            TokenKind::FStringEnd | TokenKind::TStringEnd => modes = modes.saturating_sub(1),
            TokenKind::Identifier if !ascii => {
                check_identifier(&text[token.range()], token.start())?;
            }
            TokenKind::Int => check_int_digits(&text[token.range()], token.start())?,
            _ => {}
        }
    }
    Ok(())
}

/// CPython's `verify_identifier` (Unicode 16.0 character check) and
/// `_PyPegen_new_identifier` (`Parser/pegen.c`: reject non-ASCII names that
/// NFKC-normalize to `None`, `True` or `False`). Ruff's tables are newer, so
/// it also lexes names with characters assigned since Unicode 16.0, which
/// CPython 3.14 still sees as unassigned.
fn check_identifier(name: &str, at: TextSize) -> Result<(), CheckError> {
    // Most names in a file with a non-ASCII character are still ASCII, and
    // those Ruff has checked.
    if name.is_ascii() {
        return Ok(());
    }
    if let Some(message) = identifier_error(name) {
        return Err(CheckError::Syntax(message, at));
    }
    if let Some(constant) = constant_name(name) {
        return Err(CheckError::Plain(constant_name_error(constant), at));
    }
    Ok(())
}

/// CPython converts each decimal integer literal while parsing, and the
/// conversion refuses more than [`MAX_STR_DIGITS`] digits (underscores
/// aside). Hexadecimal, octal and binary literals, and literals of zeros only,
/// are exempt; float and imaginary literals have no limit.
fn check_int_digits(literal: &str, at: TextSize) -> Result<(), (String, TextSize)> {
    let radix_prefix = literal.len() > 1
        && literal.starts_with('0')
        && matches!(
            literal.as_bytes()[1],
            b'x' | b'X' | b'o' | b'O' | b'b' | b'B'
        );
    if literal.len() <= MAX_STR_DIGITS || radix_prefix {
        return Ok(());
    }
    let digits = literal.bytes().filter(u8::is_ascii_digit).count();
    if digits > MAX_STR_DIGITS && literal.bytes().any(|b| matches!(b, b'1'..=b'9')) {
        let message = format!(
            "Exceeds the limit ({MAX_STR_DIGITS} digits) for integer string conversion: \
             value has {digits} digits; use sys.set_int_max_str_digits() to increase the \
             limit - Consider hexadecimal for huge integer literals to avoid decimal \
             conversion limits."
        );
        return Err((message, at));
    }
    Ok(())
}

/// CPython's `future_parse`: after an optional docstring, every leading
/// `from __future__ import` must name a known feature. Imports after the first
/// other statement are not checked by `ast.parse`.
fn check_future_imports(module: &ModModule) -> Result<(), (String, TextSize)> {
    // A docstring is a plain `str` literal (`_PyAST_GetDocString`), the test
    // Ruff's helper also uses.
    for stmt in body_without_leading_docstring(&module.body) {
        let Stmt::ImportFrom(import) = stmt else {
            break;
        };
        if import.level != 0 || import.module.as_deref() != Some("__future__") {
            break;
        }
        for alias in &import.names {
            let name = alias.name.as_str();
            if name == "braces" {
                return Err(("not a chance".to_owned(), alias.start()));
            }
            if !FUTURE_FEATURES.contains(&name) {
                return Err((
                    format!("future feature {name} is not defined"),
                    alias.start(),
                ));
            }
        }
    }
    Ok(())
}

/// Finds an f-/t-string field nested deeper than [`MAX_EXPR_NESTING`] through
/// format specs (`f"{a:{b:{c:{d}}}}"`), counting each f-/t-string on its own.
#[derive(Default)]
struct FieldDepthCheck {
    error: Option<(String, TextSize)>,
}

impl FieldDepthCheck {
    /// Walk the tree. Only a file with f-/t-strings needs it
    /// ([`TokenScan::has_templates`]).
    fn run(parsed: &Parsed<ModModule>) -> Result<(), (String, TextSize)> {
        let mut check = Self::default();
        check.visit_body(&parsed.syntax().body);
        check.error.map_or(Ok(()), Err)
    }

    fn check(&mut self, kind: &str, elements: &InterpolatedStringElements, depth: i32) {
        for element in elements {
            let InterpolatedStringElement::Interpolation(field) = element else {
                continue;
            };
            if depth > MAX_EXPR_NESTING {
                let message = format!("{kind}: expressions nested too deeply");
                self.error.get_or_insert((message, field.start()));
                return;
            }
            if let Some(spec) = &field.format_spec {
                self.check(kind, &spec.elements, depth + 1);
            }
        }
    }
}

impl<'a> Visitor<'a> for FieldDepthCheck {
    fn visit_expr(&mut self, expr: &'a Expr) {
        if self.error.is_some() {
            return;
        }
        match expr {
            Expr::FString(node) => {
                for f in node.value.f_strings() {
                    self.check("f-string", &f.elements, 1);
                }
            }
            Expr::TString(node) => {
                for t in &node.value {
                    self.check("t-string", &t.elements, 1);
                }
            }
            _ => {}
        }
        visitor::walk_expr(self, expr);
    }
}

#[cfg(test)]
mod tests {
    use super::{Error, constant_name, parse};
    use crate::source::Source;

    fn accepts(text: &str) -> bool {
        parse(text, &Source::new(text)).is_ok()
    }

    /// `None` in fullwidth letters, which NFKC-normalizes to `None`.
    const FULLWIDTH_NONE: &str = "\u{ff2e}\u{ff4f}\u{ff4e}\u{ff45}";

    /// Five characters is the most a constant name can have; one more, and
    /// the name is not looked at.
    #[test]
    fn constant_name_length_bound() {
        let false_ = "\u{ff26}\u{ff41}\u{ff4c}\u{ff53}\u{ff45}"; // fullwidth False
        assert_eq!(constant_name(false_), Some("False"));
        assert_eq!(constant_name(&format!("{false_}_")), None);
        assert_eq!(constant_name("\u{2115}one"), Some("None"));
        assert_eq!(constant_name("None"), None);
    }

    /// The error `parse` reports for `text`, which it must reject.
    fn error_message(text: &str) -> String {
        parse(text, &Source::new(text))
            .expect_err("an error")
            .into_message()
    }

    /// `{{` in a format spec after a nested field is text to CPython, and
    /// Ruff parses it as CPython reads it.
    #[test]
    fn format_spec_braces_follow_cpython() {
        assert!(accepts("x = f'{a:{b}{{x if y else z}}}'\n"));
        assert!(accepts("x = f'{a:{b}{{x}'\n"));
        assert!(accepts("x = t'{a:{b}{{x}'\n"));
        assert!(!accepts("x = f'{a:{b}{{x}}{c or d}}'\n"));
        // What follows the braces is text, however much it looks like code:
        // 198 open brackets, and a letter CPython 3.14 does not know.
        let brackets = format!("x = f'{{a:{{b}}{{{{{}}}'\n", "(".repeat(198));
        assert!(accepts(&brackets));
        assert!(accepts("x = f'{a:{b}{{\u{1e6c0}}'\n"));
    }

    /// Text CPython reads as literal never reaches Ruff's parser as code, and
    /// every repair is found in one pass.
    #[test]
    fn literal_text_costs_no_stack_and_no_reparse() {
        let nested = format!("{}1{}", "(".repeat(200_000), ")".repeat(200_000));
        let text = format!("def f():\n    return f'{{a:{{b}}{{{{{nested}}}}}}}'\n");
        assert!(accepts(&text));
        // After an error on an earlier line, Ruff is not called at all.
        assert!(!accepts(&format!("0b2\n{text}")));
        assert!(accepts(&"x = f'{a:{b}{{}}}'\n".repeat(100_000)));
    }

    /// An error CPython's lexer reports is worded as CPython words it, in any
    /// file; an error only the parser finds keeps Ruff's wording.
    #[test]
    fn lexical_errors_have_cpythons_wording() {
        let message = |text: &str| match parse(text, &Source::new(text)) {
            Ok(_) => String::from("accepted"),
            Err(error) => error.message().to_owned(),
        };
        assert_eq!(
            message("x = 0b2\n"),
            "invalid digit '2' in binary literal (<unknown>, line 1)"
        );
        assert_eq!(
            message("x = 1\ny = 'abc\n"),
            "unterminated string literal (detected at line 2) (<unknown>, line 2)"
        );
        assert_eq!(
            message("x = (1,\ny = 2\n"),
            "'(' was never closed (<unknown>, line 1)"
        );
        // The same error where the lexer runs first.
        assert_eq!(
            message("# {{\nx = 0b2\n"),
            "invalid digit '2' in binary literal (<unknown>, line 2)"
        );
        // Only the parser objects: Ruff's wording (CPython says "invalid
        // syntax"), whether or not the lexer ran first.
        assert_eq!(
            message("x = = 1\n"),
            "Expected an expression (<unknown>, line 1)"
        );
        assert_eq!(
            message("# {{\nx = = 1\n"),
            "Expected an expression (<unknown>, line 2)"
        );
    }

    /// Where the parser fails on an earlier line than the lexer, CPython
    /// reports the lexer's error if the lexer raised it, and the parser's if
    /// the lexer only returned a status (or was inside an f-string).
    #[test]
    fn a_parser_error_before_a_lexer_error_follows_cpython() {
        let line = |text: &str| {
            let error = parse(text, &Source::new(text)).expect_err("an error");
            let message = error.message();
            message[message.rfind("line ").expect("a line") + 5..message.len() - 1].to_owned()
        };
        // Raised: the lexer's error wins, on its own line.
        assert_eq!(line("1 = x\ny = 0b2\n"), "2");
        assert_eq!(line("x = = 1\ny = 'abc\n"), "2");
        assert_eq!(line("x = = 1\ny = )\n"), "2");
        // A status, or inside an f-string: the parser's error stays.
        assert_eq!(line("x = = 1\nif a:\n        y = 1\n    z = 2\n"), "1");
        assert_eq!(line("x = = 1\ny = 1 \\ 2\n"), "1");
        assert_eq!(line("x = = 1\ny = (1,\n"), "1");
        assert_eq!(line("x = = 1\ny = f'}'\n"), "1");
        // With no parser error before it, a status is the lexer's error.
        assert_eq!(line("x = (1,\ny = = 2\n"), "1");
        assert_eq!(line("if a:\n        y = 1\n    z = 2\nx = = 1\n"), "3");
        // Ruff's own lexer reports the same unindent on the line the continuation starts on
        // (4); CPython reports it where the line ends (6), and that is not a parser error.
        let continued = "def f():\n\\\n    y = x or z\n\\\n\\\n  with d:\n  \\\n  y = x or z\n";
        assert_eq!(line(continued), "6");
        // Ruff's lexer rejects `$`, `?` and `` ` ``; CPython's parser does, on
        // that line.
        assert_eq!(line("a = $\nb = 1\nif x:\n        y\n    z\n"), "1");
        assert_eq!(line("a = ?\nif x:\n        y\n    z\n"), "1");
        assert_eq!(line("a = `\nif x:\n        y\n    z\n"), "1");
        // Ruff's literal decoder rejects invalid escapes and non-ASCII bytes;
        // CPython's parser does, on that line.
        assert_eq!(line("a = \"\\u12\"\n\\\n\\\n"), "1");
        assert_eq!(line("a = \"\\Nx\"\n\\\n\\\n"), "1");
        assert_eq!(line("a = \"\\N{x\"\n\\\n\\\n"), "1");
        assert_eq!(line("a = b\"é\"\n\\\n\\\n"), "1");
        // Outermost open bracket stays in `yields_before`: once `{` opens on
        // line 1, newlines are `NL` and CPython's parser reads through to EOF,
        // reporting the inner `[` opened on line 2.
        assert_eq!(line("x = a{\n[\n"), "2");
        assert_eq!(line("x = {'}'a\nf'{\n"), "2");
        // Ruff attaches "Expected an indented block" to the header's newline
        // when the next token is a zero-length Dedent/EOF; CPython reports the
        // lexer error when nothing sits between the header and the bad indent.
        assert_eq!(line("def f():\n    if a:\n  pass\n"), "3");
        assert_eq!(line("def f():\n    if a:\n    # c\n  pass\n"), "4");
        assert_eq!(line("def f():\n    if a:\n\\\n\\\n  pass\n"), "5");
        assert_eq!(line("def f():\n    if a:\n\\\n\\\n"), "4");
        assert_eq!(
            line("def f():\n    if a:\nx = 1\nif b:\n        y = 1\n    z = 2\n"),
            "2"
        );
        // The lexer's error is the file's only if the lexer failed before it
        // could hand over the token after the header. Where it fails later
        // on that token's line, CPython reports the missing block (on line
        // 3; Ruff names the header's line).
        for text in [
            "def f():\n    if a:\nx = (\n",
            "def f():\n    if a:\nx = 1 \\ 2\n",
            "def f():\n    if a:\nx = f'}'\n",
            "def f():\n    if a:\n\n# c\nx = [\n",
        ] {
            let error = parse(text, &Source::new(text)).expect_err("an error");
            assert_eq!(
                error.message(),
                "Expected an indented block after `if` statement (<unknown>, line 2)",
                "{text:?}"
            );
        }
        // It did fail before that token here: a continuation that the file
        // ends in, and a backslash where the token would start.
        assert_eq!(line("def f():\n    if a:\n\\\n"), "3");
        assert_eq!(line("def f():\n    if a:\n\\ x\n"), "3");
    }

    /// Every `LexicalErrorType` variant in `ruff_python_parser` 0.0.22 is
    /// classified explicitly against whether CPython's parser or lexer owns it.
    #[test]
    fn lexical_error_disposition_is_exhaustive() {
        use super::may_stand_in_for_parser;
        use ruff_python_parser::{InterpolatedStringErrorType, LexicalErrorType, ParseErrorType};

        let stands_in = |lex| may_stand_in_for_parser(&ParseErrorType::Lexical(lex));
        assert!(stands_in(LexicalErrorType::UnrecognizedToken { tok: '$' }));
        assert!(stands_in(LexicalErrorType::UnrecognizedToken { tok: '?' }));
        assert!(stands_in(LexicalErrorType::UnrecognizedToken { tok: '`' }));
        assert!(stands_in(LexicalErrorType::UnicodeError));
        assert!(stands_in(LexicalErrorType::MissingUnicodeLbrace));
        assert!(stands_in(LexicalErrorType::MissingUnicodeRbrace));
        assert!(stands_in(LexicalErrorType::StringError));
        assert!(stands_in(LexicalErrorType::InvalidByteLiteral));

        assert!(!stands_in(LexicalErrorType::UnrecognizedToken {
            tok: '©'
        }));
        assert!(!stands_in(LexicalErrorType::UnrecognizedToken {
            tok: '\x01'
        }));
        assert!(!stands_in(LexicalErrorType::IndentationError));
        assert!(!stands_in(LexicalErrorType::Eof));
        assert!(!stands_in(LexicalErrorType::LineContinuationError));
        assert!(!stands_in(LexicalErrorType::UnclosedStringError));
        assert!(!stands_in(LexicalErrorType::FStringError(
            InterpolatedStringErrorType::SingleRbrace
        )));
        assert!(!stands_in(LexicalErrorType::TStringError(
            InterpolatedStringErrorType::UnterminatedString
        )));
        assert!(!stands_in(LexicalErrorType::OtherError("0x".into())));
    }

    /// Continuation lines reaching EOF report CPython's final continuation
    /// line on both routes and across line endings.
    #[test]
    fn continuation_to_eof_reports_cpythons_line() {
        let message = |text: &str| {
            parse(text, &Source::new(text))
                .expect_err("an error")
                .into_message()
        };
        for ending in ["\n", "\r\n", "\r"] {
            let two_bs = format!("\\{ending}\\{ending}");
            assert_eq!(
                message(&two_bs),
                "unexpected EOF while parsing (<unknown>, line 2)",
                "{ending:?}"
            );
            let forced = format!("# {{{{{ending}{two_bs}");
            assert_eq!(
                message(&forced),
                "unexpected EOF while parsing (<unknown>, line 3)",
                "{ending:?}"
            );
            let expr = format!("x = 1 \\{ending}\\{ending}");
            assert_eq!(
                message(&expr),
                "unexpected EOF while parsing (<unknown>, line 2)",
                "{ending:?}"
            );
        }
        assert_eq!(
            message("\\\n\\"),
            "unexpected EOF while parsing (<unknown>, line 2)"
        );
        assert_eq!(
            message("    \\\n\\\n"),
            "unexpected EOF while parsing (<unknown>, line 2)"
        );
    }

    /// Interpolated-string conversion diagnostics match CPython's wording and
    /// precedence on both routes, including soft keywords, NFKC names,
    /// adjacency, guards, controls and guarded-prefix safety.
    #[test]
    fn conversion_diagnostics_follow_cpython() {
        let message = |text: &str| {
            parse(text, &Source::new(text))
                .expect_err("an error")
                .into_message()
        };
        let z_line1 = "f-string: invalid conversion character 'z': expected 's', 'r', or 'a' (<unknown>, line 1)";
        let adj_line1 = "f-string: conversion type must come right after the exclamation mark (<unknown>, line 1)";

        // Reported conversion cases (plain, forced, same-line, t-string, NFKC).
        assert_eq!(message("f\"\"\"{x!z\n0b2\n}\"\"\"\n"), z_line1);
        assert_eq!(
            message("# {{\nf\"\"\"{x!z\n0b2\n}\"\"\"\n"),
            "f-string: invalid conversion character 'z': expected 's', 'r', or 'a' (<unknown>, line 2)"
        );
        assert_eq!(message("f\"\"\"{x!z 0b2}\"\"\"\n"), z_line1);
        assert_eq!(message("f\"\"\"{x! z\n0b2\n}\"\"\"\n"), adj_line1);
        assert_eq!(
            message("t\"\"\"{x!z\n0b2\n}\"\"\"\n"),
            "t-string: invalid conversion character 'z': expected 's', 'r', or 'a' (<unknown>, line 1)"
        );
        assert_eq!(
            message("f\"\"\"{x!\u{212a}\n0b2\n}\"\"\"\n"),
            "f-string: invalid conversion character 'K': expected 's', 'r', or 'a' (<unknown>, line 1)"
        );
        // Non-ASCII spelling of a hard keyword (`if` in mathematical bold).
        assert_eq!(
            message("f\"{x!\u{1d422}\u{1d41f}\"\n"),
            "f-string: invalid conversion character 'if': expected 's', 'r', or 'a' (<unknown>, line 1)"
        );
        // Soft keywords (`match`, `case`, `type`, `lazy`) adjacent and
        // separated.
        for kw in ["match", "case", "type", "lazy", "_"] {
            assert_eq!(
                message(&format!("f\"{{x!{kw}}}\"\n")),
                format!(
                    "f-string: invalid conversion character '{kw}': expected 's', 'r', or 'a' (<unknown>, line 1)"
                )
            );
            assert_eq!(message(&format!("f\"{{x! {kw}}}\"\n")), adj_line1);
            assert_eq!(
                message(&format!("f\"\"\"{{x! {kw}\n0b2\n}}\"\"\"\n")),
                adj_line1
            );
        }
        // Hard keywords, non-names, missing conversion, multi-char, adjacency
        // variants.
        assert_eq!(
            message("f\"\"\"{x!if\n0b2\n}\"\"\"\n"),
            "f-string: invalid conversion character (<unknown>, line 1)"
        );
        assert_eq!(
            message("f\"\"\"{x!None\n0b2\n}\"\"\"\n"),
            "f-string: invalid conversion character (<unknown>, line 1)"
        );
        assert_eq!(
            message("f\"\"\"{x!1\n0b2\n}\"\"\"\n"),
            "f-string: invalid conversion character (<unknown>, line 1)"
        );
        assert_eq!(
            message("f\"\"\"{x!:\n0b2\n}\"\"\"\n"),
            "f-string: missing conversion character (<unknown>, line 1)"
        );
        assert_eq!(
            message("f\"\"\"{x!}\n0b2\n}\"\"\"\n"),
            "f-string: missing conversion character (<unknown>, line 1)"
        );
        assert_eq!(
            message("f\"\"\"{x!za\n0b2\n}\"\"\"\n"),
            "f-string: invalid conversion character 'za': expected 's', 'r', or 'a' (<unknown>, line 1)"
        );
        for sep in [
            "f\"\"\"{x! s\n0b2\n}\"\"\"\n",
            "f\"\"\"{x!\nz\n0b2\n}\"\"\"\n",
            "f\"\"\"{x! # c\nz\n0b2\n}\"\"\"\n",
            "f\"\"\"{x!\\\nz\n0b2\n}\"\"\"\n",
        ] {
            assert_eq!(message(sep), adj_line1, "{sep:?}");
        }
        // Separate strings, nested f/t, non-0b2 lexer errors, real repairs
        // before error.
        assert_eq!(message("f\"{x!z}\"\nf\"{0b2}\"\n"), z_line1);
        assert_eq!(message("f\"{x!z}\" + f\"{0b2}\"\n"), z_line1);
        assert_eq!(message("f\"\"\"{x!z\n'abc\n}\"\"\"\n"), z_line1);
        assert_eq!(message("f\"\"\"{x!z}\n}\"\"\"\n"), z_line1);
        assert_eq!(message("f\"\"\"{x!z\n)\n}\"\"\"\n"), z_line1);
        assert_eq!(message("f\"\"\"{x!z\n"), z_line1);
        assert_eq!(
            message("f\"\"\"{t'{x!z}'\n0b2}\"\"\"\n"),
            "t-string: invalid conversion character 'z': expected 's', 'r', or 'a' (<unknown>, line 1)"
        );
        assert_eq!(message("t\"\"\"{f'{x!z}'\n0b2}\"\"\"\n"), z_line1);
        assert_eq!(
            message("if x:\n\ty = 1\n\tf\"\"\"{x!z\n0b2\n}\"\"\"\n"),
            "f-string: invalid conversion character 'z': expected 's', 'r', or 'a' (<unknown>, line 3)"
        );
        assert_eq!(
            message("f'{a:{b}{{x}'\nf\"\"\"{x!z\n0b2\n}\"\"\"\n"),
            "f-string: invalid conversion character 'z': expected 's', 'r', or 'a' (<unknown>, line 2)"
        );
        // `from __future__` runs post-AST in CPython, so `!z` still wins.
        assert_eq!(
            message("from __future__ import nope\nf\"\"\"{x!z\n0b2\n}\"\"\"\n"),
            "f-string: invalid conversion character 'z': expected 's', 'r', or 'a' (<unknown>, line 2)"
        );
    }

    /// Controls and soundness guards for the repaired-prefix conversion check.
    #[test]
    fn conversion_controls_and_guards_follow_cpython() {
        let message = |text: &str| {
            parse(text, &Source::new(text))
                .expect_err("an error")
                .into_message()
        };
        let z_line1 = "f-string: invalid conversion character 'z': expected 's', 'r', or 'a' (<unknown>, line 1)";
        // Controls: outside-string, reversed order, missing name, valid NFKC,
        // literal text, raw-string prefix, guard 3 fail-closed on 4301 digits
        // / 3.15 syntax.
        assert_eq!(
            message("f\"{x!z}\"\n0b2\n"),
            "invalid digit '2' in binary literal (<unknown>, line 2)"
        );
        assert_eq!(
            message("f\"{0b2!z}\"\n"),
            "invalid digit '2' in binary literal (<unknown>, line 1)"
        );
        assert_eq!(
            message("f\"\"\"{x!\n0b2\n}\"\"\"\n"),
            "invalid digit '2' in binary literal (<unknown>, line 2)"
        );
        assert_eq!(
            message("f\"\"\"{x!\n"),
            "'{' was never closed (<unknown>, line 1)"
        );
        assert_eq!(
            message("f\"\"\"{x!\u{017f}\n0b2\n}\"\"\"\n"),
            "invalid digit '2' in binary literal (<unknown>, line 2)"
        );
        assert_eq!(
            message("f\"\"\"x!z\n{0b2}\n\"\"\"\n"),
            "invalid digit '2' in binary literal (<unknown>, line 2)"
        );
        assert_eq!(
            message("f\"\"\"{x:!z\n{0b2}}\"\"\"\n"),
            "invalid digit '2' in binary literal (<unknown>, line 2)"
        );
        assert_eq!(
            message("f\"\"\"{x != z\n0b2\n}\"\"\"\n"),
            "invalid digit '2' in binary literal (<unknown>, line 2)"
        );
        assert_eq!(
            message("f\"{x!r'abc\n}\"\n"),
            "unterminated string literal (detected at line 1) (<unknown>, line 1)"
        );
        // Guard 3 fails closed when a 4301-digit literal or unsupported syntax
        // precedes the conversion.
        let big = "1".repeat(4301);
        assert_eq!(
            message(&format!("f\"\"\"{{{big}!z\n0b2\n}}\"\"\"\n")),
            "invalid digit '2' in binary literal (<unknown>, line 2)"
        );
        assert_eq!(
            message("lazy import x\nf\"\"\"{x!z\n0b2\n}\"\"\"\n"),
            "invalid digit '2' in binary literal (<unknown>, line 3)"
        );
        // Guarded-prefix safety: a 200,000-paren `{{` bomb AFTER `0b2` never
        // reaches Ruff's parser.
        let bomb = format!("{}1{}", "(".repeat(200_000), ")".repeat(200_000));
        let guarded = format!("f\"\"\"{{x!z\n0b2\n}}\"\"\"\ny = f'{{a:{{b}}{{{{{bomb}}}}}}}'\n");
        assert_eq!(message(&guarded), z_line1);
    }

    /// Inputs hitting distinct failure sites inside interpolated strings for
    /// [`repaired_prefix_safety_premises_hold_across_failure_sites`].
    const FSTRING_FAILURE_BASES: &[&str] = &[
        "f\"{0x}\"\n",
        "f\"{0o8}\"\n",
        "f\"{0o}\"\n",
        "f\"{0b2}\"\n",
        "f\"{0b}\"\n",
        "f\"{012}\"\n",
        "f\"{0_}\"\n",
        "f\"{1__0}\"\n",
        "f\"{1e+}\"\n",
        "f\"{1abc}\"\n",
        "f\"{1jx}\"\n",
        "f\"{0x1g}\"\n",
        "f\"}\"\n",
        "f\"{)}\"\n",
        "f\"{(]}\"\n",
        "f\"{\x01}\"\n",
        "f\"{a©}\"\n",
        "f\"{uf'a'}\"\n",
        "f\"{'abc\n}\"\n",
        "f\"{\"abc\n}\"\n",
        "f\"\"\"{'abc\n}\"\"\"\n",
        "f\"\"\"{'''abc\n\"\"\"\n",
        "f\"{1 \\ 2}\"\n",
        "f\"\"\"{x \\\n",
        "f\"\"\"{x\n",
        "f\"{a:{b:{c:{d}}}}\"\n",
        "f'{x:a\n}'\n",
        "f'{x\n",
        "t\"{0b2}\"\n",
    ];

    /// Property test for the premises the repaired-prefix check relies on:
    /// whenever `rawtok::prepass` fails inside an interpolated string (and not
    /// via oxradon's tab-continuation refusal), (a) `fail_start` is a UTF-8
    /// char boundary within the text, (b) every recorded repair ends at or
    /// before `fail_start`, (c) `rawtok::prepass(&text[..fail_start])` either
    /// succeeds or fails at `fail_start == prefix.len()` (never earlier), and
    /// (d) parsing the repaired prefix with Ruff returns.
    #[test]
    fn repaired_prefix_safety_premises_hold_across_failure_sites() {
        use crate::rawtok;
        use ruff_python_parser::{Mode, ParseOptions, parse_unchecked};
        use std::collections::BTreeSet;

        let golden_path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/golden/strict-lexer.json"
        );
        let golden_text = std::fs::read_to_string(golden_path).expect("strict-lexer.json");
        let golden: Vec<(String, Option<(String, u32)>)> =
            serde_json::from_str(&golden_text).expect("JSON");

        let mut inputs: Vec<String> = golden.into_iter().map(|(text, _)| text).collect();
        inputs.push(format!("f\"{{{}}}\"\n", "(".repeat(201)));
        inputs.push(format!("{}1{}\n", "f\"{".repeat(150), "}\"".repeat(150)));
        for base in FSTRING_FAILURE_BASES {
            for ending in ["\n", "\r\n", "\r"] {
                let s = base.replace('\n', ending);
                inputs.push(s.clone());
                // With a prior `{{` repair.
                inputs.push(format!("x = f'{{a:{{b}}{{{{c}}}}'{ending}{s}"));
                // With prior tab indentation repairs.
                inputs.push(format!("if a:{ending}\tx = 1{ending}\ty = {s}"));
                // With both `{{` and tab repairs before the failure.
                inputs.push(format!(
                    "if a:{ending}\tx = f'{{a:{{b}}{{{{c}}}}'{ending}\ty = {s}"
                ));
            }
        }

        let mut checked = 0usize;
        let mut distinct_messages = BTreeSet::new();
        let options = ParseOptions::from(Mode::Module).with_target_version(super::PYTHON_VERSION);
        for text in &inputs {
            let Err(err) = rawtok::prepass(text) else {
                continue;
            };
            let Some(repairs) = &err.repairs else {
                continue;
            };
            checked += 1;
            distinct_messages.insert(err.message.clone());

            // (a) `fail_start` is a UTF-8 char boundary within `text`.
            assert!(
                err.fail_start <= text.len() && text.is_char_boundary(err.fail_start),
                "bad fail_start {} for {text:?}",
                err.fail_start
            );
            // (b) Every recorded repair ends at or before `fail_start`.
            for &at in &repairs.braces {
                assert!(
                    at + 2 <= err.fail_start,
                    "brace repair at {at} past fail_start {} in {text:?}",
                    err.fail_start
                );
            }
            for &at in &repairs.tabs {
                assert!(
                    at < err.fail_start,
                    "tab repair at {at} past fail_start {} in {text:?}",
                    err.fail_start
                );
            }
            // (c) `prepass(&text[..fail_start])` never fails earlier than EOF.
            let prefix = &text[..err.fail_start];
            if let Err(prefix_err) = rawtok::prepass(prefix) {
                assert_eq!(
                    prefix_err.fail_start,
                    prefix.len(),
                    "prefix failed early at {} < {} ({:?}) for {text:?} (orig err: {:?})",
                    prefix_err.fail_start,
                    prefix.len(),
                    prefix_err.message,
                    err.message
                );
            }
            // (d) Parsing the repaired prefix with Ruff returns cleanly.
            let repaired = (!repairs.is_empty()).then(|| repairs.apply(prefix));
            let _ = parse_unchecked(repaired.as_deref().unwrap_or(prefix), options.clone());
        }
        assert!(checked >= 200, "too few inside-fstring errors: {checked}");
        assert!(
            distinct_messages.len() >= 18,
            "too few distinct failure messages reached ({}): {distinct_messages:?}",
            distinct_messages.len()
        );
    }

    /// CPython measures a tab in indentation with tab stops of 8 and of 1.
    #[test]
    fn tab_indentation_follows_cpython() {
        assert!(accepts("if a:\n\tx = 1\n\ty = 2\n"));
        // One level, spelled two ways.
        assert!(accepts("def f():\n    \t\tpass\n \t   \tpass\n"));
        assert!(!accepts("def f():\n\tif a:\n   return 1\n"));
        assert!(!accepts("if a:\n\tx = 1\n        y = 2\n"));
        assert!(!accepts("def f():\n\t\x0c\tdef g():\n    x = 1\n"));
        // The COMPATIBILITY.md row.
        assert!(!accepts("def f():\n \\\n        def g():\n\t\\\nx = 1\n"));
    }

    #[test]
    fn newer_syntax_is_rejected() {
        assert!(!accepts("def f(): return [*x for x in y]\n"));
        assert!(!accepts("lazy import x\n"));
    }

    #[test]
    fn bom_and_nul_are_rejected() {
        assert!(!accepts("\u{feff}x = 1\n"));
        assert!(!accepts("s = 'a\0b'\n"));
    }

    #[test]
    fn future_features_follow_cpython() {
        assert!(accepts("from __future__ import annotations\n"));
        assert!(!accepts("from __future__ import braces\n"));
        assert!(!accepts("from __future__ import annotations, nope\n"));
        assert!(!accepts("from __future__ import *\n"));
        assert!(!accepts("\"\"\"doc\"\"\"\nfrom __future__ import nope\n"));
        // Only the leading block is checked by `ast.parse`.
        assert!(accepts("x = 1\nfrom __future__ import nope\n"));
        assert!(accepts("b'doc'\nfrom __future__ import nope\n"));
        assert!(accepts("def f():\n    from __future__ import nope\n"));
        assert!(accepts("from .__future__ import nope\n"));
    }

    #[test]
    fn decimal_int_digits_are_limited() {
        let assign = |digits: &str| format!("x = {digits}\n");
        assert!(accepts(&assign(&"1".repeat(4300))));
        assert!(!accepts(&assign(&"1".repeat(4301))));
        // Underscores don't count, but the digits around them do.
        assert!(!accepts(&assign(&vec!["1"; 4301].join("_"))));
        assert!(accepts(&assign(&"0".repeat(4301))));
        assert!(accepts(&assign(&format!("0x{}", "f".repeat(4301)))));
        assert!(accepts(&assign(&format!("{}j", "1".repeat(4301)))));
        // Never visited by `cc` or `hal`, but parsed all the same.
        assert!(!accepts(&format!("def f(a={}): pass\n", "1".repeat(4301))));
    }

    /// One past each of the tokenizer's stack sizes, as CPython 3.14 rejects
    /// them (`scripts/check_acceptance.py` checks the same boundaries against
    /// it).
    #[test]
    fn tokenizer_limits_follow_cpython() {
        let brackets = |n: usize| format!("x = {}1{}\n", "(".repeat(n), ")".repeat(n));
        assert!(accepts(&brackets(200)));
        assert!(!accepts(&brackets(201)));
        // Every kind of bracket counts, and so does an f-string field's brace.
        let mixed = |n: usize| format!("x = {}{}\n", "[{".repeat(n), "}]".repeat(n));
        assert!(accepts(&mixed(100)));
        assert!(!accepts(&format!(
            "x = [{}{}]\n",
            "[{".repeat(100),
            "}]".repeat(100)
        )));
        let in_field = |n: usize| format!("f'{{{}1{}}}'\n", "(".repeat(n), ")".repeat(n));
        assert!(accepts(&in_field(199)));
        assert!(!accepts(&in_field(200)));

        let blocks = |n: usize| {
            let mut code = String::new();
            for depth in 0..n {
                code.push_str(&" ".repeat(depth));
                code.push_str("if x:\n");
            }
            code.push_str(&" ".repeat(n));
            code.push_str("pass\n");
            code
        };
        assert!(accepts(&blocks(99)));
        assert!(!accepts(&blocks(100)));
        // A dedent frees a level.
        assert!(accepts(&format!("{}{}", blocks(99), blocks(99))));

        let strings = |n: usize| format!("x = {}1{}\n", "f\"{".repeat(n), "}\"".repeat(n));
        assert!(accepts(&strings(149)));
        assert!(!accepts(&strings(150)));
    }

    /// The one thing the scan must never do is clear a token stream that the
    /// exact checks reject. `parse` asserts it on every file it accepts; this
    /// also covers what Ruff rejects first, where brackets close more than
    /// they open and the two ways of counting part.
    #[test]
    fn the_scan_never_clears_what_the_exact_checks_reject() {
        use super::{TokenScan, check_tokens};
        use ruff_python_parser::{Mode, ParseOptions, parse_unchecked};

        let brackets = |n: usize| format!("x = {}1{}\n", "(".repeat(n), ")".repeat(n));
        let strings = |n: usize| format!("x = {}1{}\n", "f\"{".repeat(n), "}\"".repeat(n));
        let blocks = |n: usize| {
            let mut code = String::new();
            for depth in 0..=n {
                code.push_str(&" ".repeat(depth));
                code.push_str(if depth < n { "if x:\n" } else { "pass\n" });
            }
            code
        };
        let mut sources = vec![
            ")))\nx = (\n".to_owned(),
            "]\n".to_owned(),
            format!(")))){}", brackets(201)),
            format!("}}\"{}", strings(150)),
            format!("x = {}\n", "1".repeat(4301)),
            format!("x = '{}'\n", "a".repeat(5000)),
            format!(
                "x{} = 1\n",
                char::from_u32(0x1_e6c0).expect("a scalar value")
            ),
            "\u{ff2e}\u{ff4f}\u{ff4e}\u{ff45}\n".to_owned(),
            "caf\u{e9} = 1\n".to_owned(),
        ];
        for n in [199, 200, 201, 202] {
            sources.push(brackets(n));
            sources.push(format!("f'{{{}}}'\n", brackets(n).trim()));
        }
        for n in [98, 99, 100, 101] {
            sources.push(blocks(n));
            sources.push(format!("{}{}", blocks(n), blocks(99)));
        }
        for n in [148, 149, 150, 151] {
            sources.push(strings(n));
        }
        let mut rejected = 0;
        for text in &sources {
            let parsed = parse_unchecked(text, ParseOptions::from(Mode::Module));
            let scan = TokenScan::new(text, parsed.tokens());
            let exact = check_tokens(text, parsed.tokens());
            assert!(scan.suspect || exact.is_ok(), "{text:.60}");
            rejected += usize::from(exact.is_err());
        }
        // The list really does hold streams the exact checks reject.
        assert!(rejected >= 8, "{rejected}");
        // And ordinary code skips them.
        let plain = "def f(a, b):\n    return [a, {b: f'{a}'}]\n";
        let parsed = parse_unchecked(plain, ParseOptions::from(Mode::Module));
        let scan = TokenScan::new(plain, parsed.tokens());
        assert!(!scan.suspect && scan.has_templates);
    }

    #[test]
    fn tokenizer_limit_messages() {
        let message = |text: &str| {
            parse(text, &Source::new(text))
                .err()
                .map(Error::into_message)
        };
        let deep = format!("x = 1\ny = {}1{}\n", "(".repeat(201), ")".repeat(201));
        let expected = "too many nested parentheses (<unknown>, line 2)";
        assert_eq!(message(&deep).as_deref(), Some(expected));

        // The line of the statement indented too far, as radon reports it.
        let mut blocks = String::new();
        for depth in 0..100 {
            blocks.push_str(&" ".repeat(depth));
            blocks.push_str("if x:\n");
        }
        blocks.push_str(&" ".repeat(100));
        blocks.push_str("pass\n");
        let expected = "too many levels of indentation (<unknown>, line 101)";
        assert_eq!(message(&blocks).as_deref(), Some(expected));

        let strings = format!(
            "x = 1\n\ny = {}1{}\n",
            "f\"{".repeat(150),
            "}\"".repeat(150)
        );
        let expected = "too many nested f-strings or t-strings (<unknown>, line 3)";
        assert_eq!(message(&strings).as_deref(), Some(expected));
    }

    /// U+1E6C0 was assigned in Unicode 17.0: CPython 3.14 (Unicode 16.0)
    /// rejects it in a name, though not in a string or a comment.
    #[test]
    fn identifiers_use_unicode_16() {
        let message = |text: &str| {
            parse(text, &Source::new(text))
                .err()
                .map(Error::into_message)
        };
        let new_letter = char::from_u32(0x1_e6c0).expect("a scalar value");
        let expected = "invalid non-printable character U+1E6C0 (<unknown>, line 2)";
        let named = format!("y = 1\nx{new_letter} = 1\n");
        assert_eq!(message(&named).as_deref(), Some(expected));
        assert!(accepts(&format!("x = '{new_letter}'  # {new_letter}\n")));
        assert!(accepts("caf\u{e9} = 1\n"));
    }

    #[test]
    fn field_depth_follows_cpython() {
        assert!(accepts("f'{x:{y:{z}}}'\n"));
        assert!(!accepts("f'{x:{y:{z:{w}}}}'\n"));
        assert!(!accepts("t'{x:{y:{z:{w}}}}'\n"));
        // Each f-string counts on its own.
        assert!(accepts("f'{x:{f\"{y:{z:{w}}}\"}}'\n"));
        assert!(!accepts("f'{f\"{x:{y:{z:{w}}}}\"}'\n"));
    }

    /// `_PyPegen_new_identifier` (`Parser/pegen.c`): a non-ASCII `NAME` whose
    /// NFKC normalization is `None`, `True` or `False` raises `ValueError`
    /// with no line suffix, including in f-/t-string conversions.
    #[test]
    fn non_ascii_constant_names_are_rejected() {
        let n = FULLWIDTH_NONE;
        let t = "\u{ff34}\u{ff52}\u{ff55}\u{ff45}"; // fullwidth True
        let f = "\u{ff26}\u{ff41}\u{ff4c}\u{ff53}\u{ff45}"; // fullwidth False
        let ident_none = "identifier field can't represent 'None' constant";
        let ident_true = "identifier field can't represent 'True' constant";
        let ident_false = "identifier field can't represent 'False' constant";

        // Files with no other error, on both routes (the `{{` one through
        // the prepass).
        for src in [
            format!("{n}\n"),
            format!("class C:\n    {n}: int\n"),
            format!("match x:\n    case {n}: pass\n"),
            format!("def f({n}): pass\n"),
            format!("global {n}\n"),
            format!("x = 1 +\\\n{n}\n"),
            format!("f\"{{x!r:{{{n}}}}}\"\n"),
            format!("f\"{{x:{{y}}{{{{}}}}}}\"\n{n}\n"),
            "\u{2115}one\n".to_owned(),
        ] {
            assert_eq!(error_message(&src), ident_none, "{src:?}");
        }
        assert_eq!(error_message(&format!("x = 1 if {t} else 2\n")), ident_true);
        assert_eq!(error_message("\u{1d40}rue\n"), ident_true);
        assert_eq!(error_message(&format!("x.{f}\n")), ident_false);
        assert_eq!(error_message("Fal\u{017f}e\n"), ident_false);

        // The conversion's own name (with and without space, with and
        // without a later f-string lexer error), plus control where `!z`
        // precedes the constant name.
        for src in [
            format!("f\"{{x!{n}}}\"\n"),
            format!("t\"{{x!{n}}}\"\n"),
            format!("f\"{{x! {n}}}\"\n"),
            format!("f\"\"\"{{x!{n}\n0b2\n}}\"\"\"\n"),
            format!("f\"\"\"{{x! {n}\n0b2\n}}\"\"\"\n"),
            format!("f\"\"\"{{{n}!z\n0b2\n}}\"\"\"\n"),
        ] {
            assert_eq!(error_message(&src), ident_none, "{src:?}");
        }
        assert_eq!(
            error_message(&format!("f\"\"\"{{x!z\n{n}\n0b2\n}}\"\"\"\n")),
            "f-string: invalid conversion character 'z': expected 's', 'r', or 'a' (<unknown>, line 1)"
        );

        // Other spellings, comments, strings,
        // literal format-spec text, and non-ASCII keywords stay accepted.
        assert!(accepts(&format!("{n}_ = 1\n")));
        assert!(accepts(&format!("# {n}\nx = \"{n}\"\n")));
        assert!(accepts(&format!("f\"{{x:{{y}}{{{{{n}}}}}}}\"\n")));
        assert!(accepts("\u{ff49}\u{ff46} = 1\n"));
        assert_eq!(
            error_message(&format!("x = \"\"\"\n{n}\n")),
            "unterminated triple-quoted string literal (detected at line 2) (<unknown>, line 1)"
        );
    }

    /// Ordering of a non-ASCII constant-name `ValueError` against parser
    /// errors, lexer errors, tokenizer limits and future imports.
    #[test]
    fn non_ascii_constant_name_error_ordering() {
        let n = FULLWIDTH_NONE;
        let ident_none = "identifier field can't represent 'None' constant";

        // A constant name before a parser error (including
        // unsupported syntax and missing indented block).
        for src in [
            format!("{n} b\n"),
            format!("{n}\na b\n"),
            format!("{n}\nlazy import x\n"),
            format!("def f():\n    if {n}:\nx = 1\n"),
            format!("{n} = $\n"),
        ] {
            assert_eq!(error_message(&src), ident_none, "{src:?}");
        }
        assert!(
            !error_message(&format!("lazy import x\n{n}\n")).starts_with("identifier field"),
            "unsupported syntax on line 1 should stand"
        );
        assert_eq!(
            error_message(&format!("def f():\n    if a:\n{n} = 1\n")),
            "Expected an indented block after `if` statement (<unknown>, line 2)"
        );

        // Against strict-lexer errors, on both routes.
        assert_eq!(error_message(&format!("{n}\n0b2\n")), ident_none);
        assert_eq!(
            error_message(&format!("if x:\n\tpass\n{n}\n0b2\n")),
            ident_none
        );
        assert_eq!(
            error_message(&format!("if x:\n\tpass\n0b2\n{n}\n")),
            "invalid digit '2' in binary literal (<unknown>, line 3)"
        );
        assert_eq!(
            error_message(&format!("x = 0b2 + {n}\n")),
            "invalid digit '2' in binary literal (<unknown>, line 1)"
        );

        // The token check runs before `check_future_imports`.
        assert_eq!(
            error_message(&format!("from __future__ import nope\n{n}\n")),
            ident_none
        );
        assert_eq!(
            error_message(&format!("from __future__ import {n}\n")),
            ident_none
        );

        // Token order against the bracket limit (balanced and
        // unbalanced) and Unicode 16 identifier check.
        let deep_open = "(".repeat(201);
        let deep_close = ")".repeat(201);
        assert_eq!(error_message(&format!("{n}\n{deep_open}\n")), ident_none);
        assert_eq!(
            error_message(&format!("{n}\nx = {deep_open}1{deep_close}\n")),
            ident_none
        );
        assert_eq!(
            error_message(&format!("x = {deep_open}1{deep_close}\n{n}\n")),
            "too many nested parentheses (<unknown>, line 1)"
        );
        let new_letter = char::from_u32(0x1_e6c0).expect("a scalar value");
        assert_eq!(
            error_message(&format!("{n}\nx{new_letter} = 1\n")),
            ident_none
        );
        assert_eq!(
            error_message(&format!("x{new_letter} = 1\n{n}\n")),
            "invalid non-printable character U+1E6C0 (<unknown>, line 1)"
        );

        // An unclosed bracket fails at EOF, after the constant name.
        assert_eq!(error_message(&format!("x = (\n{n}\n")), ident_none);
        assert_eq!(error_message(&format!("print({n} if\n")), ident_none);

        // An earlier parser error keeps Ruff's line-1 error.
        for src in [
            format!("a b\n{n}\n"),
            format!("a = 1 +\n{n}\n"),
            format!("if a b:\n    {n}\n"),
            format!("x = (1 2\n     {n})\n"),
            format!("a b; {n}\n"),
            format!("print(1 2, {n})\n"),
            format!("a = 1 2 3 4 {n}\n"),
            format!("for x in y z:\n    pass\n{n}\n"),
            format!("x = $ {n}\n"),
        ] {
            let err = error_message(&src);
            assert!(
                !err.starts_with("identifier field") && err.ends_with("(<unknown>, line 1)"),
                "{src:?} => {err}"
            );
        }
    }

    /// A parser error before a constant name stops CPython's parser before it
    /// builds the name, so the error competes with the lexer's as before: a
    /// lexer error later in the file is reported over the parser's.
    #[test]
    fn non_ascii_constant_name_after_parser_error() {
        let n = FULLWIDTH_NONE;

        // Both routes (the tab sends the second through the prepass), an
        // unclosed bracket, and an unterminated string.
        for (src, expected) in [
            (
                format!("a b\n{n}\n0b2\n"),
                "invalid digit '2' in binary literal (<unknown>, line 3)",
            ),
            (
                format!("if x:\n\tpass\na b\n{n}\n0b2\n"),
                "invalid digit '2' in binary literal (<unknown>, line 5)",
            ),
            (
                format!("def f(:\n    pass\n{n}\n0b2\n"),
                "invalid digit '2' in binary literal (<unknown>, line 4)",
            ),
            (
                format!("x = 1 +\n{n}\n\"abc\n"),
                "unterminated string literal (detected at line 3) (<unknown>, line 3)",
            ),
            // CPython's parser wants an indented block, gets the name and
            // builds nothing.
            (
                format!("if x:\n{n}\n0b2\n"),
                "invalid digit '2' in binary literal (<unknown>, line 3)",
            ),
        ] {
            assert_eq!(error_message(&src), expected, "{src:?}");
        }
        for src in [format!("if x:\n{n}\n"), format!("def f():\n{n}\n")] {
            let err = error_message(&src);
            assert!(
                err.starts_with("Expected an indented block") && err.ends_with("line 2)"),
                "{src:?} => {err}"
            );
        }

        // Documented limits: CPython's second pass builds the name after
        // `a b`, but not in the import, where Ruff's error is on the name.
        let after_error = error_message(&format!("a b {n}\n"));
        assert!(
            !after_error.starts_with("identifier field")
                && after_error.ends_with("(<unknown>, line 1)"),
            "{after_error}"
        );
        assert_eq!(
            error_message(&format!("import a {n}\n")),
            "identifier field can't represent 'None' constant"
        );
        // CPython reports the line-1 syntax error; oxradon the unclosed
        // bracket, as before this check (the "Error message wording" row).
        assert_eq!(
            error_message(&format!("def f(:\n    {n}\n")),
            "'(' was never closed (<unknown>, line 1)"
        );
    }
}
