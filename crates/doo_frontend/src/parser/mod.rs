//! # Parser Module
//!
//! Hand-written recursive descent parser with Pratt parsing (precedence climbing)
//! for expressions. Pre-tokenizes the entire input for O(1) lookahead.

pub mod expr;
pub mod helpers;
pub mod items;
pub mod stmt;
pub mod types;

use crate::ast::*;
use crate::lexer::{Lexer, Token, TokenKind};
use doo_core::{CompilerError, Span};

pub type ParseResult<T> = Result<T, CompilerError>;

/// The Doo parser.
pub struct Parser {
    tokens: Vec<Token>,
    pos: usize,
    errors: Vec<CompilerError>,
    file_id: u32,
    loop_depth: usize,
    fn_depth: usize,
    /// Byte offset (in this parser's source) of the first character of
    /// every line — line 1 starts at 0. The statement-boundary rule of the
    /// language is newline-based, so the parser needs line information.
    line_starts: Vec<u32>,
    /// All token spans carry this base (global program span space); it is
    /// subtracted before looking a span up in `line_starts`.
    span_base: u32,
}

impl Parser {
    /// Create a new parser from a lexer. Pre-tokenizes the entire input.
    pub fn new(source: &str, file_id: u32) -> Self {
        Self::new_with_span_offset(source, file_id, 0)
    }

    /// Create a parser whose token spans are offset by `span_base` —
    /// see `Lexer::new_with_span_offset` (global program span space).
    pub fn new_with_span_offset(source: &str, file_id: u32, span_base: u32) -> Self {
        let lexer = Lexer::new_with_span_offset(source, file_id, span_base);
        let mut tokens: Vec<Token> = lexer.collect();

        // Architectural Invariant: The parser requires a trailing `Eof` token
        // as a sentinel to safely bound all lookahead operations (e.g., `current()`).
        // The `Iterator` implementation of `Lexer` drops the `Eof` token,
        // so we enforce the invariant here at the parser boundary.
        if tokens.last().map_or(true, |t| t.kind != TokenKind::Eof) {
            let eof_span = tokens.last().map_or(Span::dummy(), |t| t.span);
            tokens.push(Token::new(TokenKind::Eof, "", eof_span));
        }

        // Line index for the newline-based statement boundary (§7 of the
        // language specification): the offset of the first byte of each line.
        let mut line_starts = vec![0u32];
        for (i, b) in source.bytes().enumerate() {
            if b == b'\n' {
                line_starts.push(i as u32 + 1);
            }
        }

        Self {
            tokens,
            pos: 0,
            errors: Vec::new(),
            file_id,
            loop_depth: 0,
            fn_depth: 0,
            line_starts,
            span_base,
        }
    }

    /// Get any non-fatal errors collected during parsing.
    pub fn errors(&self) -> &[CompilerError] {
        &self.errors
    }

    /// Parse a complete program.
    pub fn parse_program(&mut self) -> Result<Program, Vec<CompilerError>> {
        let start_span = self.current().span;
        let mut items = Vec::new();

        while !self.is_at_end() {
            // Top-level recovery: skip stray closing delimiters to prevent infinite loops
            if matches!(
                self.current().kind,
                TokenKind::RBrace | TokenKind::RParen | TokenKind::RBracket
            ) {
                self.errors.push(CompilerError::new(
                    doo_core::ErrorCode::UnexpectedToken,
                    format!(
                        "unexpected `{}` at top level",
                        self.current().kind.description()
                    ),
                    self.current().span,
                ));
                self.advance();
                continue;
            }

            let pos_before = self.pos;
            match self.parse_item() {
                Ok(item) => items.push(item),
                Err(e) => {
                    self.errors.push(e);
                    self.synchronize();

                    // GUARANTEE PROGRESS: if synchronize didn't advance, force advance
                    // This is the ultimate safeguard against infinite loops.
                    if self.pos == pos_before && !self.is_at_end() {
                        self.advance();
                    }
                }
            }
        }

        if !self.errors.is_empty() {
            return Err(self.errors.clone());
        }

        let end_span = self.prev_span();
        Ok(Program::new(items, start_span.merge(end_span)))
    }

    // === Token Navigation ===

    #[inline]
    pub fn current(&self) -> &Token {
        // Safety net: pos should never exceed bounds if advance/is_at_end are correct,
        // but we return the last token (guaranteed to be Eof) to absolutely prevent
        // index-out-of-bounds panics.
        if self.pos >= self.tokens.len() {
            return self
                .tokens
                .last()
                .expect("tokens must contain at least Eof");
        }
        &self.tokens[self.pos]
    }

    #[inline]
    pub fn peek_next(&self) -> &Token {
        if self.pos + 1 < self.tokens.len() {
            &self.tokens[self.pos + 1]
        } else {
            &self.tokens[self.tokens.len() - 1]
        }
    }

    #[inline]
    pub fn advance(&mut self) -> &Token {
        if !self.is_at_end() {
            self.pos += 1;
        }

        // If pos is 0 (empty input, already at EOF), return the EOF token itself
        // to prevent usize underflow on `self.pos - 1`.
        if self.pos == 0 {
            return self.current();
        }

        &self.tokens[self.pos - 1]
    }

    #[inline]
    pub fn is_at_end(&self) -> bool {
        self.current().kind == TokenKind::Eof
    }

    #[inline]
    pub fn check(&self, kind: TokenKind) -> bool {
        self.current().kind == kind
    }

    #[inline]
    pub fn match_token(&mut self, kind: TokenKind) -> bool {
        if self.check(kind) {
            self.advance();
            true
        } else {
            false
        }
    }

    #[inline]
    pub fn expect(&mut self, kind: TokenKind) -> ParseResult<Span> {
        if self.check(kind) {
            let span = self.current().span;
            self.advance();
            Ok(span)
        } else {
            Err(CompilerError::new(
                doo_core::ErrorCode::UnexpectedToken,
                format!(
                    "expected `{}`, got `{}`",
                    kind.description(),
                    self.current().kind.description()
                ),
                self.current().span,
            ))
        }
    }

    #[inline]
    pub fn expect_ident(&mut self) -> ParseResult<String> {
        if self.check(TokenKind::Ident) {
            let text = self.current().text.clone();
            self.advance();
            Ok(text)
        } else {
            Err(CompilerError::new(
                doo_core::ErrorCode::ExpectedIdentifier,
                format!(
                    "expected identifier, got `{}`",
                    self.current().kind.description()
                ),
                self.current().span,
            ))
        }
    }

    #[inline]
    pub fn prev_span(&self) -> Span {
        if self.pos > 0 {
            self.tokens[self.pos - 1].span
        } else {
            Span::dummy()
        }
    }

    #[inline]
    pub fn current_span(&self) -> Span {
        self.current().span
    }

    /// Error recovery: skip tokens until we hit a statement boundary.
    ///
    /// PROGRESS GUARANTEE: synchronize may be re-entered at the very
    /// token an error occurred on (e.g. `let f = fn ...` — `fn` in
    /// expression position errors, and it is also a stop token below).
    /// Without consuming at least one token per call, the block parse
    /// loop re-parses the same statement forever, pushing an error
    /// each pass — an unbounded memory/infinite loop. So: item-start
    /// keywords only stop the scan once something has been consumed.
    pub fn synchronize(&mut self) {
        let mut consumed = false;
        while !self.is_at_end() {
            match self.current().kind {
                TokenKind::Semi => {
                    self.advance(); // Consume the semicolon and continue
                    return;
                }
                TokenKind::RBrace => {
                    // Do NOT consume the closing brace here!
                    // Let the block parser consume it so blocks close correctly.
                    return;
                }
                TokenKind::Fn
                | TokenKind::Struct
                | TokenKind::Enum
                | TokenKind::Interface
                | TokenKind::Const
                | TokenKind::Static
                | TokenKind::Impl => {
                    if consumed {
                        return;
                    }
                    // No progress yet — consume this token so the
                    // caller's parse loop cannot spin forever.
                    self.advance();
                    consumed = true;
                }
                _ => {
                    self.advance();
                    consumed = true;
                }
            }
        }
    }

    #[inline]
    pub fn is_at_stmt_end(&self) -> bool {
        self.check(TokenKind::Semi)
            || self.check(TokenKind::RBrace)
            || self.is_at_end()
            || self.at_line_break()
    }

    // === Newline-based statement boundaries (spec §7) ===
    //
    // Newlines and block boundaries separate statements; a `;` is only
    // needed to put several statements on one line. Two properties follow:
    //
    //  1. after a complete simple statement, a token on a NEW line starts
    //     the next statement (no `;` required);
    //  2. an expression continues onto the next line only through a token
    //     on the SAME line as what precedes it — an operator at the end of
    //     a line (`a +` ⏎ `b`) or an opening delimiter. A binary operator
    //     or a `.`/`(`/`[` at the START of a line is a statement boundary.

    /// The 1-based source line containing byte `offset` (a global span
    /// offset; `span_base` is subtracted first).
    fn line_of(&self, offset: u32) -> u32 {
        let local = offset.saturating_sub(self.span_base) as usize;
        // Number of line starts at or before `local` = the line number.
        let idx = match self.line_starts.binary_search(&(local as u32)) {
            Ok(i) => i + 1,
            Err(i) => i,
        };
        idx as u32
    }

    /// True when a line break separates the last consumed token from the
    /// current one — the token stream crossed a statement boundary.
    pub(crate) fn at_line_break(&self) -> bool {
        if self.pos == 0 || self.tokens.is_empty() {
            return false;
        }
        let prev_end = self.tokens[self.pos - 1].span.end;
        let cur_start = self.current().span.start;
        // EOF shares the last token's span: no boundary there.
        self.line_of(prev_end) < self.line_of(cur_start)
    }
}
