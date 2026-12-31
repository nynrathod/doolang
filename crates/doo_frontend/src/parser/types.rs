//! Type expression parsing: `[T]`, `{K: V}`, `(T1, T2) -> Ret`, `Name<Args>`, `T?`.

use super::{ParseResult, Parser};
use crate::ast::*;
use crate::lexer::TokenKind;
use doo_core::{CompilerError, ErrorCode};

impl Parser {
    // === Types ===

    pub fn parse_type_expr(&mut self) -> ParseResult<TypeExpr> {
        let start = self.current_span();

        // Set shorthand: #{T}
        if self.check(TokenKind::Hash) {
            self.advance();
            self.expect(TokenKind::LBrace)?;
            let elem = self.parse_type_expr()?;
            self.expect(TokenKind::RBrace)?;
            return Ok(TypeExpr::new(
                TypeExprKind::Set(Box::new(elem)),
                start,
            ));
        }

        // Array shorthand: [T]
        if self.check(TokenKind::LBracket) {
            self.advance();
            let elem = self.parse_type_expr()?;
            self.expect(TokenKind::RBracket)?;
            return Ok(TypeExpr::new(TypeExprKind::Array(Box::new(elem)), start));
        }

        // Map shorthand: {K: V} (mirrors the {k: v} literal syntax) or
        // {K, V} (the pair spelling).
        if self.check(TokenKind::LBrace) {
            self.advance();
            let key = self.parse_type_expr()?;
            if self.check(TokenKind::Colon) {
                self.advance();
            } else {
                // {K, V}: the comma pair spelling.
                self.expect(TokenKind::Comma)?;
            }
            let val = self.parse_type_expr()?;
            self.expect(TokenKind::RBrace)?;
            return Ok(TypeExpr::new(
                TypeExprKind::Map(Box::new(key), Box::new(val)),
                start,
            ));
        }

        // Parenthesized types: function type `(T1, T2) -> Ret` and tuple
        // type `(T1, T2)`. After the element list, `->` selects the
        // function type; a single element is just that type.
        if self.check(TokenKind::LParen) {
            self.advance(); // consume (
            let mut elements = Vec::new();
            while !self.check(TokenKind::RParen) && !self.is_at_end() {
                elements.push(self.parse_type_expr()?);
                if !self.check(TokenKind::RParen) {
                    self.expect(TokenKind::Comma)?;
                }
            }
            self.expect(TokenKind::RParen)?;

            // Function type: (T1, T2) -> Ret
            if self.check(TokenKind::Arrow) {
                self.advance();
                let returns = Box::new(self.parse_type_expr()?);
                let end = self.prev_span();
                return Ok(TypeExpr::new(
                    TypeExprKind::Function {
                        params: elements,
                        returns,
                    },
                    start.merge(end),
                ));
            }

            // Single parenthesized element: (T) is just T
            if elements.len() == 1 {
                return Ok(elements.remove(0));
            }

            // Tuple type: (T1, T2)
            let end = self.prev_span();
            return Ok(TypeExpr::new(
                TypeExprKind::Tuple(elements),
                start.merge(end),
            ));
        }

        let name = self.expect_ident()?;

        //  Check for generic type arguments: Name<T, U>
        if self.check(TokenKind::Lt) {
            self.advance(); // consume <
            let mut args = Vec::new();
            while !self.check(TokenKind::Gt) && !self.is_at_end() {
                args.push(self.parse_type_expr()?);
                if !self.check(TokenKind::Gt) {
                    self.expect(TokenKind::Comma)?;
                }
            }
            self.expect(TokenKind::Gt)?; // consume >

            // Map specific generic types to their AST kinds.
            // `Array<T>` is deliberately NOT mapped to the builtin array
            // kind: with Array<T> as a std struct, `Array<Int>` must
            // resolve to the registered specialization (Array__Int).
            // The `[T]` shorthand keeps the builtin kind.
            match name.as_str() {
                "Map" if args.len() == 2 => {
                    let val = args.remove(1);
                    let key = args.remove(0);
                    return Ok(TypeExpr::new(
                        TypeExprKind::Map(Box::new(key), Box::new(val)),
                        start,
                    ));
                }
                "Option" if args.len() == 1 => {
                    return Ok(TypeExpr::new(
                        TypeExprKind::Optional(Box::new(args.remove(0))),
                        start,
                    ));
                }
                "Result" if args.len() == 2 => {
                    let err = args.remove(1);
                    let ok = args.remove(0);
                    return Ok(TypeExpr::new(
                        TypeExprKind::Result(Box::new(ok), Box::new(err)),
                        start,
                    ));
                }
                _ => {
                    // Generic instantiation of a named type — std structs
                    // (Array<T>) and user generics. The args are kept and
                    // resolve to a registered specialization.
                    let generic = TypeExpr::new(TypeExprKind::Generic { name, args }, start);
                    // `Name<T, U>?` is the Optional of the specialization,
                    // the same postfix marker the plain `T?` form accepts
                    // below (returning here skipped it, so `Pair<K, V>?`
                    // parsed as a bare Pair and the signature lost its
                    // body).
                    if self.check(TokenKind::Question) {
                        self.advance();
                        return Ok(TypeExpr::new(
                            TypeExprKind::Optional(Box::new(generic)),
                            start,
                        ));
                    }
                    return Ok(generic);
                }
            }
        }

        // Optional marker: T?
        if self.check(TokenKind::Question) {
            self.advance();
            return Ok(TypeExpr::new(
                TypeExprKind::Optional(Box::new(TypeExpr::new(TypeExprKind::Named(name), start))),
                start,
            ));
        }

        Ok(TypeExpr::new(TypeExprKind::Named(name), start))
    }

    // === Patterns ===

    pub(crate) fn parse_pattern(&mut self) -> ParseResult<Pattern> {
        let start = self.current_span();

        if self.check(TokenKind::Underscore) {
            self.advance();
            return Ok(Pattern::wildcard(start));
        }

        if self.check(TokenKind::LParen) {
            self.advance();
            let mut patterns = Vec::new();
            while !self.check(TokenKind::RParen) && !self.is_at_end() {
                patterns.push(self.parse_pattern()?);
                if !self.check(TokenKind::RParen) {
                    self.expect(TokenKind::Comma)?;
                }
            }
            self.expect(TokenKind::RParen)?;
            let end = self.prev_span();
            return Ok(Pattern::new(PatternKind::Tuple(patterns), start.merge(end)));
        }

        let name = self.expect_ident()?;
        let end = self.prev_span();
        Ok(Pattern::ident(name, start.merge(end)))
    }
}
