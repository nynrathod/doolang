use super::{ParseResult, Parser};
use crate::ast::*;
use crate::lexer::TokenKind;
use doo_core::annotations::AnnotationTarget;
use doo_core::{CompilerError, ErrorCode};
use std::collections::HashSet;

impl Parser {
    /// Parse a top-level item.
    pub fn parse_item(&mut self) -> ParseResult<Item> {
        // Skip decorators and collect them
        let decorators = self.parse_decorators()?;

        // `pub` on everything except functions (parse_function consumes
        // it itself so that `pub fn` also works inside `impl` blocks).
        let mut is_public = false;
        let mut pub_span = self.current_span();
        if self.check(TokenKind::Pub) {
            pub_span = self.current_span();
            if !matches!(self.peek_next().kind, TokenKind::Fn | TokenKind::Async) {
                self.advance();
                is_public = true;
            }
        }

        match self.current().kind {
            TokenKind::Const => {
                self.reject_decorators(&decorators, AnnotationTarget::Const)?;
                Ok(Item::Const(self.parse_const(is_public)?))
            }
            TokenKind::Static => {
                self.reject_decorators(&decorators, AnnotationTarget::Static)?;
                Ok(Item::Static(self.parse_static(is_public)?))
            }
            TokenKind::Fn | TokenKind::Async | TokenKind::Pub => {
                let func = self.parse_function(decorators)?;
                Ok(Item::Function(func))
            }
            TokenKind::Struct => {
                self.check_decorators(&decorators, AnnotationTarget::Struct)?;
                let mut s = self.parse_struct(is_public)?;
                s.decorators = decorators;
                Ok(Item::Struct(s))
            }
            TokenKind::Enum => {
                self.reject_decorators(&decorators, AnnotationTarget::Enum)?;
                Ok(Item::Enum(self.parse_enum(is_public)?))
            }
            TokenKind::Interface => {
                self.reject_decorators(&decorators, AnnotationTarget::Interface)?;
                Ok(Item::Interface(self.parse_interface(is_public)?))
            }
            TokenKind::Use | TokenKind::Import => {
                self.reject_decorators(&decorators, AnnotationTarget::Import)?;
                Ok(Item::Import(self.parse_import()?))
            }
            TokenKind::Impl => {
                self.reject_decorators(&decorators, AnnotationTarget::Impl)?;
                if is_public {
                    return Err(CompilerError::new(
                        ErrorCode::UnexpectedToken,
                        "`pub` is not allowed on an impl block; mark its methods `pub` instead",
                        pub_span,
                    )
                    .with_suggestion("usage: impl Name { pub fn method(self) { ... } }"));
                }
                let mut impl_block = self.parse_impl()?;
                impl_block.decorators = decorators;
                Ok(Item::Impl(impl_block))
            }
            _ => {
                if is_public {
                    return Err(CompilerError::new(
                        ErrorCode::UnexpectedToken,
                        "`pub` can only decorate fn, struct, enum, interface, const and static declarations",
                        pub_span,
                    )
                    .with_suggestion("usage: pub fn name(...) / pub struct Name { ... }"));
                }
                // Treat as statement - decorators not supported
                self.reject_decorators(&decorators, AnnotationTarget::Function)?;
                let stmt = self.parse_statement()?;
                Ok(Item::Statement(stmt))
            }
        }
    }

    // === Decorators ===

    pub(crate) fn parse_decorators(&mut self) -> ParseResult<Vec<Decorator>> {
        let mut decorators = Vec::new();

        while self.check(TokenKind::At) {
            decorators.push(self.parse_decorator()?);
        }

        Ok(decorators)
    }

    fn parse_decorator(&mut self) -> ParseResult<Decorator> {
        let start = self.current_span();
        self.expect(TokenKind::At)?;

        let name = self.expect_ident().map_err(|_| {
            CompilerError::new(
                ErrorCode::InvalidDecoratorSyntax,
                "expected decorator name after `@`",
                start,
            )
            .with_suggestion("usage: @decoratorName or @decoratorName(args)")
        })?;
        let mut args = Vec::new();

        if self.check(TokenKind::LParen) {
            self.advance();
            while !self.check(TokenKind::RParen) && !self.is_at_end() {
                args.push(self.parse_expression().map_err(|_| {
                    CompilerError::new(
                        ErrorCode::InvalidDecoratorSyntax,
                        format!("invalid argument in @{} decorator", name),
                        self.current_span(),
                    )
                })?);
                if !self.check(TokenKind::RParen) {
                    self.expect(TokenKind::Comma).map_err(|_| {
                        CompilerError::new(
                            ErrorCode::InvalidDecoratorSyntax,
                            format!("expected `,` or `)` in @{} arguments", name),
                            self.current_span(),
                        )
                    })?;
                }
            }
            self.expect(TokenKind::RParen).map_err(|_| {
                CompilerError::new(
                    ErrorCode::InvalidDecoratorSyntax,
                    format!("missing `)` in @{} decorator", name),
                    self.current_span(),
                )
            })?;
        }

        let end = self.prev_span();
        Ok(Decorator::with_args(name, args, start.merge(end)))
    }

    /// Validate annotations against the central registry
    /// (`doo_core::annotations`). Unknown names, misplaced annotations
    /// and malformed argument lists are hard errors — nothing is
    /// silently dropped.
    pub(crate) fn check_decorators(
        &self,
        decorators: &[Decorator],
        target: AnnotationTarget,
    ) -> ParseResult<()> {
        for d in decorators {
            let arg_is_string: Vec<bool> = d
                .args
                .iter()
                .map(|a| matches!(a.kind, ExprKind::StrLit(_)))
                .collect();
            if let Err(e) = doo_core::annotations::validate(&d.name, &arg_is_string, target) {
                let mut err = CompilerError::new(ErrorCode::InvalidDecoratorSyntax, e.message(), d.span);
                if !e.suggestion().is_empty() {
                    err = err.with_suggestion(e.suggestion());
                }
                return Err(err);
            }
        }
        Ok(())
    }

    /// Declarations that support no annotation at all.
    pub(crate) fn reject_decorators(
        &self,
        decorators: &[Decorator],
        target: AnnotationTarget,
    ) -> ParseResult<()> {
        self.check_decorators(decorators, target)
    }

    // === Declarations ===

    /// Parse `const Name = expr` — compile-time constant declaration.
    ///
    /// Syntax:
    ///   const MaxItems = 10
    ///   const FreePlan = "free"
    ///   const Regions = { "us": "us-west1" }
    pub(crate) fn parse_const(&mut self, is_public: bool) -> ParseResult<ConstDecl> {
        let start = self.current_span();
        self.expect(TokenKind::Const)?;

        let name = self.expect_ident().map_err(|_| {
            CompilerError::new(
                ErrorCode::ExpectedIdentifier,
                "expected constant name after `const`",
                self.current_span(),
            )
            .with_suggestion("usage: const MaxRetries = 3  or  const AppName = \"doo\"")
        })?;

        self.expect(TokenKind::Eq).map_err(|_| {
            CompilerError::new(
                ErrorCode::UnexpectedToken,
                format!("expected `=` after const name `{}`", name),
                self.current_span(),
            )
            .with_suggestion("usage: const Name = <value>")
        })?;

        let value = self.parse_expression().map_err(|_| {
            CompilerError::new(
                ErrorCode::InvalidConstExpr,
                format!(
                    "expected a compile-time constant expression for `const {}`",
                    name
                ),
                self.current_span(),
            )
            .with_suggestion(
                "const values must be literals, arrays/maps of literals, or const arithmetic",
            )
        })?;

        let end = self.prev_span();
        Ok(ConstDecl::with_visibility(name, value, start.merge(end), is_public))
    }

    /// Parse `static Name: Type` — runtime global variable declaration.
    ///
    /// Syntax:
    ///   static DB: Database
    ///   static Cache: Redis
    ///
    /// Rules:
    ///   - Declared at top-level only
    ///   - Type annotation is required
    ///   - Set exactly once in main(), immutable after
    ///   - `pub` exposes it; otherwise it is private to its module
    pub(crate) fn parse_static(&mut self, is_public: bool) -> ParseResult<StaticDecl> {
        let start = self.current_span();
        self.expect(TokenKind::Static)?;

        let name = self.expect_ident().map_err(|_| {
            CompilerError::new(
                ErrorCode::ExpectedIdentifier,
                "expected static variable name after `static`",
                self.current_span(),
            )
            .with_suggestion("usage: static DB: Database  or  static Cache: Redis")
        })?;

        self.expect(TokenKind::Colon).map_err(|_| {
            CompilerError::new(
                ErrorCode::UnexpectedToken,
                format!("expected `:` after static name `{}`", name),
                self.current_span(),
            )
            .with_suggestion("usage: static Name: Type  — type annotation is required")
        })?;

        let type_expr = self.parse_type_expr()?;

        let end = self.prev_span();
        Ok(StaticDecl::with_visibility(name, type_expr, start.merge(end), is_public))
    }

    pub(crate) fn parse_function(
        &mut self,
        decorators: Vec<Decorator>,
    ) -> ParseResult<FunctionDecl> {
        let start = self.current_span();

        // `pub fn` — the single source of visibility (no name-casing rules).
        let is_public = if self.check(TokenKind::Pub) {
            self.advance();
            true
        } else {
            false
        };

        // Handle `async fn` — consume `async` if present
        let is_async = if self.check(TokenKind::Async) {
            self.advance();
            true
        } else {
            false
        };

        self.expect(TokenKind::Fn)?;

        // Check for associated type: fn TypeName.methodName
        let (name, associated_type, receiver) = self.parse_function_name()?;

        // Generic type parameters: fn name<T, U: Constraint>(...)
        let type_params = self.parse_type_params()?;

        // Parameters
        self.expect(TokenKind::LParen)?;
        let (params, param_muts) = self.parse_param_list_with_muts()?;
        self.expect(TokenKind::RParen)?;

        // Return type and error type
        // Syntax forms:
        //   -> T           -- returns T, no error
        //   -> T ! E       -- returns T, may error with E
        //   -> ! E         -- returns void (no value), may error with E
        //   ! E            -- no arrow, just error (shorthand for -> ! E)
        //   (nothing)      -- returns void, no error
        let (return_type, error_type) = if self.check(TokenKind::Arrow) {
            self.advance();

            // Check for "-> ! E" (void return with error)
            if self.check(TokenKind::Bang) {
                self.advance();
                let err_type = self.parse_type_expr()?;
                (None, Some(err_type))
            } else {
                // Parse return type(s): -> A, B, ...
                let mut types = Vec::new();
                types.push(self.parse_type_expr()?);

                while self.check(TokenKind::Comma) {
                    self.advance();
                    types.push(self.parse_type_expr()?);
                }

                let ret_type = if types.len() == 1 {
                    Some(types.remove(0))
                } else {
                    let end = self.prev_span();
                    Some(TypeExpr::new(TypeExprKind::Tuple(types), start.merge(end)))
                };

                // Check for error type after return type
                let err_type = if self.check(TokenKind::Bang) {
                    self.advance();
                    Some(self.parse_type_expr()?)
                } else {
                    None
                };

                (ret_type, err_type)
            }
        } else if self.check(TokenKind::Bang) {
            // Shorthand: ! E without arrow (same as -> ! E)
            self.advance();
            let err_type = self.parse_type_expr()?;
            (None, Some(err_type))
        } else {
            (None, None)
        };

        // Bodyless declarations: @extern (FFI) and @intrinsic
        // (compiler-lowered, like Rust's #[rustc_intrinsic]).
        let is_extern = decorators
            .iter()
            .any(|d| d.name == "extern" || d.name == "intrinsic");

        // Body - either block or expression function
        self.fn_depth += 1;
        let (body, is_expr_fn) = if is_extern {
            // @extern (and @intrinsic) functions are DECLARATIONS: the
            // implementation is the foreign function (or the compiler).
            // A body here would be silently dead text — it is a hard
            // error, never discarded.
            if self.check(TokenKind::FatArrow) {
                return Err(CompilerError::new(
                    ErrorCode::InvalidDecorator,
                    format!(
                        "function '{}' is `@extern`/`@intrinsic`: it is a declaration and cannot have a default body",
                        name
                    ),
                    self.current_span(),
                )
                .with_suggestion(format!("declare it with `;`: `pub fn {}(…) -> …;`", name)));
            } else if self.check(TokenKind::LBrace) {
                return Err(CompilerError::new(
                    ErrorCode::InvalidDecorator,
                    format!(
                        "function '{}' is `@extern`/`@intrinsic`: it is a declaration and cannot have a body",
                        name
                    ),
                    self.current_span(),
                )
                .with_suggestion(format!("declare it with `;`: `pub fn {}(…) -> …;`", name)));
            } else {
                if self.check(TokenKind::Semi) {
                    self.advance();
                }
                (Vec::new(), false)
            }
        } else if self.check(TokenKind::FatArrow) {
            // ... rest of the function remains exactly as it is
            // ... rest of the function remains the same
            self.advance();
            let mut values = Vec::new();
            values.push(self.parse_expression()?);
            while self.check(TokenKind::Comma) {
                self.advance();
                values.push(self.parse_expression()?);
            }
            let stmt = Stmt::new(StmtKind::Return(values), self.prev_span());
            (vec![stmt], true)
        } else if self.check(TokenKind::LBrace) {
            (self.parse_block()?, false)
        } else {
            self.fn_depth -= 1;
            return Err(CompilerError::new(
                ErrorCode::MissingFunctionBody,
                format!("function '{}' is missing a body", name),
                self.current_span(),
            )
            .with_suggestion("add a body with `{ ... }` or `=> expr`"));
        };
        self.fn_depth -= 1;

        let end = self.prev_span();
        self.check_decorators(&decorators, if associated_type.is_some() {
            AnnotationTarget::Method
        } else {
            AnnotationTarget::Function
        })?;

        Ok(FunctionDecl {
            name,
            is_public,
            type_params,
            params,
            param_muts,
            return_type,
            error_type,
            body,
            decorators, // Use the decorators passed into the function
            receiver,
            associated_type,
            is_expr_fn,
            is_async,
            span: start.merge(end),
        })
    }

    fn parse_function_name(&mut self) -> ParseResult<(String, Option<String>, Option<String>)> {
        let first = self.expect_ident()?;

        // Support both `.` and `::` for method definitions
        if self.check(TokenKind::Dot) || self.check(TokenKind::ColonColon) {
            self.advance();
            let method_name = self.expect_ident()?;

            // Check if this is an instance method (has 'self' param)
            // We'll determine this later when parsing params
            Ok((method_name, Some(first.clone()), Some(first)))
        } else {
            Ok((first, None, None))
        }
    }

    /// Parse generic type parameters: `<T>`, `<T: Constraint>`, `<A, B>`.
    ///
    /// Called after function/struct name. If no `<` is present, returns empty vec.
    /// Contextually unambiguous: after `fn name` or `struct Name`, `<` can only
    /// mean type parameters, never a comparison operator.
    fn parse_type_params(&mut self) -> ParseResult<Vec<TypeParam>> {
        if !self.check(TokenKind::Lt) {
            return Ok(Vec::new());
        }
        self.advance(); // consume `<`

        let mut params = Vec::new();
        let mut seen_names: HashSet<String> = HashSet::new();

        while !self.check(TokenKind::Gt) && !self.is_at_end() {
            let param_span = self.current_span();
            let name = self.expect_ident().map_err(|_| {
                CompilerError::new(
                    ErrorCode::ExpectedIdentifier,
                    "expected type parameter name (e.g. T, A, B)",
                    self.current_span(),
                )
                .with_suggestion("usage: fn name<T>(...) or struct Name<T> { ... }")
            })?;

            // Check for duplicate type parameter names
            if !seen_names.insert(name.clone()) {
                return Err(CompilerError::new(
                    ErrorCode::DuplicateParameter,
                    format!("duplicate type parameter '{}'", name),
                    param_span,
                )
                .with_suggestion(format!("rename one of the '{}' type parameters", name)));
            }

            // Optional interface constraint: <T: Displayable>
            let constraint = if self.check(TokenKind::Colon) {
                self.advance();
                Some(self.expect_ident().map_err(|_| {
                    CompilerError::new(
                        ErrorCode::ExpectedIdentifier,
                        format!(
                            "expected interface name after ':' in type parameter '{}'",
                            name
                        ),
                        self.current_span(),
                    )
                    .with_suggestion("usage: <T: SomeInterface>")
                })?)
            } else {
                None
            };

            let end = self.prev_span();
            params.push(TypeParam {
                name,
                constraint,
                span: param_span.merge(end),
            });

            if !self.check(TokenKind::Gt) {
                self.expect(TokenKind::Comma)?;
            }
        }

        self.expect(TokenKind::Gt).map_err(|_| {
            CompilerError::new(
                ErrorCode::UnexpectedToken,
                "expected `>` to close type parameter list",
                self.current_span(),
            )
            .with_suggestion("usage: fn name<T>(...) or struct Name<T, U> { ... }")
        })?;

        Ok(params)
    }

    fn parse_param_list(&mut self) -> ParseResult<Vec<(String, Option<TypeExpr>)>> {
        let (params, _muts) = self.parse_param_list_with_muts()?;
        Ok(params)
    }

    /// Parse a parameter list, also reporting each parameter's
    /// declared mutability (`mut self` / `mut x: T`).
    fn parse_param_list_with_muts(
        &mut self,
    ) -> ParseResult<(Vec<(String, Option<TypeExpr>)>, Vec<bool>)> {
        let mut params = Vec::new();
        let mut muts: Vec<bool> = Vec::new();
        let mut seen_names: HashSet<String> = HashSet::new();

        while !self.check(TokenKind::RParen) && !self.is_at_end() {
            let param_span = self.current_span();

            // Handle `mut` keyword for mutable parameters (e.g., `mut self`, `mut x: Int`)
            let is_mut = self.check(TokenKind::Mut);
            if is_mut {
                self.advance();
            }

            let name = self.expect_ident()?;

            // Check for duplicate parameter names
            if !seen_names.insert(name.clone()) {
                return Err(CompilerError::new(
                    ErrorCode::DuplicateParameter,
                    format!("duplicate parameter '{}'", name),
                    param_span,
                )
                .with_suggestion(format!("rename one of the '{}' parameters", name)));
            }

            let type_ann = if self.check(TokenKind::Colon) {
                self.advance();
                Some(self.parse_type_expr()?)
            } else {
                None
            };

            params.push((name, type_ann));
            muts.push(is_mut);

            if !self.check(TokenKind::RParen) {
                self.expect(TokenKind::Comma)?;
            }
        }

        Ok((params, muts))
    }

    pub(crate) fn parse_struct(&mut self, is_public: bool) -> ParseResult<StructDecl> {
        let start = self.current_span();
        self.expect(TokenKind::Struct)?;

        let name = self.expect_ident()?;

        // Generic type parameters: struct Name<T, U>(...)
        let type_params = self.parse_type_params()?;

        self.expect(TokenKind::LBrace)?;

        let mut fields = Vec::new();
        let mut seen_fields: HashSet<String> = HashSet::new();
        while !self.check(TokenKind::RBrace) && !self.is_at_end() {
            let field = self.parse_field_decl()?;
            // Check for duplicate field names
            if !seen_fields.insert(field.name.clone()) {
                return Err(CompilerError::new(
                    ErrorCode::DuplicateField,
                    format!("duplicate field '{}' in struct '{}'", field.name, name),
                    field.span,
                )
                .with_suggestion(format!("rename one of the '{}' fields", field.name)));
            }
            fields.push(field);
            // Optional comma separator
            if self.check(TokenKind::Comma) {
                self.advance();
            }
        }

        self.expect(TokenKind::RBrace)?;
        let end = self.prev_span();

        // Field visibility (language spec §Visibility): a `pub struct`
        // exposes its fields unless a field is marked `#name`; a private
        // struct keeps every field private to its module.
        for field in &mut fields {
            field.is_public = is_public && field.is_public;
        }

        Ok(StructDecl {
            name,
            is_public,
            type_params,
            fields,
            decorators: Vec::new(),
            span: start.merge(end),
        })
    }

    fn parse_field_decl(&mut self) -> ParseResult<FieldDecl> {
        let start = self.current_span();

        // `#name: T` marks a field private (the only `#` form here: a
        // struct body holds field declarations only, never a set literal).
        let is_private = if self.check(TokenKind::Hash) {
            self.advance();
            true
        } else {
            false
        };

        let name = self.expect_ident()?;

        // Optional marker
        let is_optional = if self.check(TokenKind::Question) {
            self.advance();
            true
        } else {
            false
        };

        self.expect(TokenKind::Colon)?;
        let type_expr = self.parse_type_expr()?;

        // Parse decorators AFTER type expression (e.g., `Email: Str @email`)
        let decorators = self.parse_decorators()?;
        self.check_decorators(&decorators, AnnotationTarget::Field)?;

        // Default value
        let default = if self.check(TokenKind::Eq) {
            self.advance();
            Some(self.parse_expression()?)
        } else {
            None
        };

        let end = self.prev_span();

        Ok(FieldDecl {
            name,
            type_expr,
            is_public: !is_private,
            is_optional,
            default,
            decorators,
            span: start.merge(end),
        })
    }

    pub(crate) fn parse_impl(&mut self) -> ParseResult<ImplDecl> {
        let start = self.current_span();
        self.expect(TokenKind::Impl)?;

        let mut struct_name = self.expect_ident().map_err(|_| {
            CompilerError::new(
                ErrorCode::ExpectedIdentifier,
                "expected struct name after `impl`",
                self.current_span(),
            )
            .with_suggestion("usage: impl StructName { fn method(self) -> ... }")
        })?;

        // Support module paths: impl Module::Struct { ... }
        while self.check(TokenKind::ColonColon) {
            self.advance();
            let next = self.expect_ident()?;
            struct_name = format!("{}::{}", struct_name, next);
        }

        // Generic impl: impl Array<T> { ... }
        // The impl's type parameters are in scope for EVERY method —
        // exactly like Rust (impl<T> Vec<T>: methods see T without
        // redeclaring it). They are merged into each method's
        // type_params after parsing, deduplicated by name.
        let impl_type_params = self.parse_type_params()?;

        self.expect(TokenKind::LBrace).map_err(|_| {
            CompilerError::new(
                ErrorCode::UnexpectedToken,
                format!("expected `{{` after `impl {}`", struct_name),
                self.current_span(),
            )
        })?;

        let mut methods = Vec::new();
        let mut seen_methods: HashSet<String> = HashSet::new();

        while !self.check(TokenKind::RBrace) && !self.is_at_end() {
            // Parse decorators before method (supports @extern inside impl blocks)
            let method_decorators = self.parse_decorators()?;

            let mut func = self.parse_function(method_decorators).map_err(|e| {
                CompilerError::new(
                    ErrorCode::UnexpectedToken,
                    format!("invalid method in impl {}: {}", struct_name, e.message),
                    e.span,
                )
            })?;

            // Set the associated type for the method
            func.associated_type = Some(struct_name.clone());

            // Merge impl-level type parameters into the method's scope.
            // Method-declared params (fn map<U>) come after, dedup by name.
            if !impl_type_params.is_empty() {
                let mut merged = impl_type_params.clone();
                for tp in func.type_params.drain(..) {
                    if !merged.iter().any(|m| m.name == tp.name) {
                        merged.push(tp);
                    }
                }
                func.type_params = merged;
            }

            // Methods MAY take `self` (instance method, called on a value)
            // or omit it (associated function, called on the type — like
            // Rust's Vec::new). The distinction is resolved at call sites
            // by the receiver: lowercase value = instance, PascalCase
            // type name = associated (Core Decision §1 makes this
            // deterministic, never a heuristic).

            // Check for duplicate method names
            if !seen_methods.insert(func.name.clone()) {
                return Err(CompilerError::new(
                    ErrorCode::DuplicateMethod,
                    format!("duplicate method '{}' in impl {}", func.name, struct_name),
                    func.span,
                )
                .with_suggestion(format!("rename one of the '{}' methods", func.name)));
            }

            methods.push(func);
        }

        self.expect(TokenKind::RBrace).map_err(|_| {
            CompilerError::new(
                ErrorCode::UnexpectedToken,
                format!("expected `}}` to close impl {}", struct_name),
                self.current_span(),
            )
        })?;

        let end = self.prev_span();

        let mut impl_type_params: Vec<TypeParam> = Vec::new();
        if self.check(TokenKind::Lt) {
            self.advance();
            loop {
                let tok = self.current().clone();
                let tp_span = tok.span;
                let tp_name = tok.text.clone();
                impl_type_params.push(TypeParam {
                    name: tp_name,
                    constraint: None,
                    span: tp_span,
                });
                self.advance();
                if self.check(TokenKind::Comma) {
                    self.advance();
                } else {
                    break;
                }
            }
            if self.check(TokenKind::Gt) {
                self.advance();
            }
        }

        Ok(ImplDecl {
            struct_name,
            type_params: impl_type_params,
            methods,
            decorators: Vec::new(),
            span: start.merge(end),
        })
    }

    pub(crate) fn parse_enum(&mut self, is_public: bool) -> ParseResult<EnumDecl> {
        let start = self.current_span();
        self.expect(TokenKind::Enum)?;

        let name = self.expect_ident()?;

        // Support generic enums: enum Option<T> { ... }
        let _ = self.parse_type_params()?;

        let mut seen_variants: HashSet<String> = HashSet::new();

        let variants = if self.check(TokenKind::Colon) {
            self.advance();
            let mut v = Vec::new();
            if !self.check(TokenKind::Semi) && !self.is_at_end() {
                let variant = self.parse_variant_decl()?;
                if !seen_variants.insert(variant.name.clone()) {
                    return Err(CompilerError::new(
                        ErrorCode::DuplicateVariant,
                        format!("duplicate variant '{}' in enum '{}'", variant.name, name),
                        variant.span,
                    )
                    .with_suggestion(format!("rename one of the '{}' variants", variant.name)));
                }
                v.push(variant);
                while self.check(TokenKind::Comma) || self.check(TokenKind::Or) {
                    self.advance();
                    let variant = self.parse_variant_decl()?;
                    if !seen_variants.insert(variant.name.clone()) {
                        return Err(CompilerError::new(
                            ErrorCode::DuplicateVariant,
                            format!("duplicate variant '{}' in enum '{}'", variant.name, name),
                            variant.span,
                        )
                        .with_suggestion(format!(
                            "rename one of the '{}' variants",
                            variant.name
                        )));
                    }
                    v.push(variant);
                }
            }
            if self.check(TokenKind::Semi) {
                self.advance();
            }
            v
        } else {
            self.expect(TokenKind::LBrace)?;
            let mut v = Vec::new();
            while !self.check(TokenKind::RBrace) && !self.is_at_end() {
                let variant = self.parse_variant_decl()?;
                if !seen_variants.insert(variant.name.clone()) {
                    return Err(CompilerError::new(
                        ErrorCode::DuplicateVariant,
                        format!("duplicate variant '{}' in enum '{}'", variant.name, name),
                        variant.span,
                    )
                    .with_suggestion(format!("rename one of the '{}' variants", variant.name)));
                }
                v.push(variant);
                if self.check(TokenKind::Comma) {
                    self.advance();
                }
            }
            self.expect(TokenKind::RBrace)?;
            v
        };

        let end = self.prev_span();

        Ok(EnumDecl {
            name,
            is_public,
            variants,
            span: start.merge(end),
        })
    }

    fn parse_variant_decl(&mut self) -> ParseResult<VariantDecl> {
        let start = self.current_span();
        let name = self.expect_ident()?;

        let payload = if self.check(TokenKind::LParen) {
            self.advance();
            let mut types = Vec::new();
            while !self.check(TokenKind::RParen) && !self.is_at_end() {
                types.push(self.parse_type_expr()?);
                if !self.check(TokenKind::RParen) {
                    self.expect(TokenKind::Comma)?;
                }
            }
            self.expect(TokenKind::RParen)?;

            if types.len() == 1 {
                Some(types.remove(0))
            } else {
                let end = self.prev_span();
                Some(TypeExpr::new(TypeExprKind::Tuple(types), start.merge(end)))
            }
        } else {
            None
        };

        // Parse decorators on variants — none is registered for variants
        // yet, so the registry rejects every one of them.
        let decorators = self.parse_decorators()?;
        self.check_decorators(&decorators, AnnotationTarget::Variant)?;

        let end = self.prev_span();
        Ok(VariantDecl {
            name,
            payload,
            decorators,
            span: start.merge(end),
        })
    }

    pub(crate) fn parse_interface(&mut self, is_public: bool) -> ParseResult<InterfaceDecl> {
        let start = self.current_span();
        self.expect(TokenKind::Interface)?;

        let name = self.expect_ident()?;

        // Interfaces are not generic yet (`interface Box<T>`).
        if self.check(TokenKind::Lt) {
            return Err(CompilerError::new(
                ErrorCode::InvalidDecorator,
                format!(
                    "generic interfaces are not supported yet: `interface {}<T>` — \
                     write one interface per instantiation or use concrete types",
                    name
                ),
                self.current_span(),
            ));
        }
        self.expect(TokenKind::LBrace)?;

        let mut methods = Vec::new();
        let mut seen_methods: HashSet<String> = HashSet::new();
        while !self.check(TokenKind::RBrace) && !self.is_at_end() {
            let method = self.parse_interface_method()?;
            if !seen_methods.insert(method.name.clone()) {
                return Err(CompilerError::new(
                    ErrorCode::DuplicateMethod,
                    format!("duplicate method '{}' in interface '{}'", method.name, name),
                    method.span,
                )
                .with_suggestion(format!("rename one of the '{}' methods", method.name)));
            }
            methods.push(method);
        }

        self.expect(TokenKind::RBrace)?;
        let end = self.prev_span();

        Ok(InterfaceDecl {
            name,
            is_public,
            methods,
            span: start.merge(end),
        })
    }

    fn parse_interface_method(&mut self) -> ParseResult<InterfaceMethodDecl> {
        let start = self.current_span();
        self.expect(TokenKind::Fn)?;

        let name = self.expect_ident()?;

        // Generic interface methods are not part of the language yet.
        // Point at the construct instead of failing on the next token.
        if self.check(TokenKind::Lt) {
            return Err(CompilerError::new(
                ErrorCode::InvalidDecorator,
                format!(
                    "generic interface methods are not supported yet: `fn {}<T>(...)` — \
                     write the interface per instantiation or use concrete types",
                    name
                ),
                self.current_span(),
            ));
        }

        // Parameters
        self.expect(TokenKind::LParen)?;
        let (params, _param_muts) = self.parse_param_list_with_muts()?;
        self.expect(TokenKind::RParen)?;

        // Return type and error type (same as function parsing)
        let (return_type, error_type) = if self.check(TokenKind::Arrow) {
            self.advance();
            if self.check(TokenKind::Bang) {
                self.advance();
                let err_type = self.parse_type_expr()?;
                (None, Some(err_type))
            } else {
                let mut types = Vec::new();
                types.push(self.parse_type_expr()?);
                while self.check(TokenKind::Comma) {
                    self.advance();
                    types.push(self.parse_type_expr()?);
                }
                let ret_type = if types.len() == 1 {
                    Some(types.remove(0))
                } else {
                    let end = self.prev_span();
                    Some(TypeExpr::new(TypeExprKind::Tuple(types), start.merge(end)))
                };
                let err_type = if self.check(TokenKind::Bang) {
                    self.advance();
                    Some(self.parse_type_expr()?)
                } else {
                    None
                };
                (ret_type, err_type)
            }
        } else if self.check(TokenKind::Bang) {
            self.advance();
            let err_type = self.parse_type_expr()?;
            (None, Some(err_type))
        } else {
            (None, None)
        };

        // Optional semicolon terminator for interface methods
        if self.check(TokenKind::Semi) {
            self.advance();
        }

        let end = self.prev_span();
        Ok(InterfaceMethodDecl {
            name,
            params,
            return_type,
            error_type,
            span: start.merge(end),
        })
    }

    /// Parse `use path` (the authoritative keyword) and the legacy
    /// spelling `import path` — one grammar, two keywords.
    pub(crate) fn parse_import(&mut self) -> ParseResult<ImportDecl> {
        let start = self.current_span();
        if !self.check(TokenKind::Use) && !self.check(TokenKind::Import) {
            return Err(CompilerError::new(
                ErrorCode::UnexpectedToken,
                "expected `use`",
                start,
            ));
        }
        self.advance();

        // Parse path: std::io::File or std::Math::{Abs, Pow}
        let mut path = vec![self.expect_ident()?];
        while self.check(TokenKind::ColonColon) {
            // Check for wildcard `::*`
            if self.peek_next().kind == TokenKind::Star {
                self.advance(); // consume ::
                self.advance(); // consume *
                let end = self.prev_span();
                return Ok(ImportDecl {
                    path,
                    items: Vec::new(),
                    alias: None,
                    wildcard: true,
                    span: start.merge(end),
                });
            }

            // Check for items `::{Foo, Bar}` - stop path parsing here
            if self.peek_next().kind == TokenKind::LBrace {
                self.advance(); // consume ::
                break;
            }

            self.advance();
            path.push(self.expect_ident()?);
        }

        // Check for module alias: `import std::io as io`
        if self.check(TokenKind::As) {
            self.advance();
            let alias = Some(self.expect_ident()?);
            // Alias means we are done (treating it as module object)
            let end = self.prev_span();
            return Ok(ImportDecl {
                path,
                items: Vec::new(),
                alias,
                wildcard: false,
                span: start.merge(end),
            });
        }

        // Parse items: { Foo, Bar as Baz }
        let mut items = Vec::new();
        if self.check(TokenKind::LBrace) {
            self.advance();
            while !self.check(TokenKind::RBrace) && !self.is_at_end() {
                if self.check(TokenKind::Star) {
                    self.advance();
                    items.push(ImportItem::Wildcard);
                } else {
                    let name = self.expect_ident()?;
                    if self.check(TokenKind::As) {
                        self.advance();
                        let alias_name = self.expect_ident()?;
                        items.push(ImportItem::Alias {
                            name,
                            alias: alias_name,
                        });
                    } else {
                        items.push(ImportItem::Symbol(name));
                    }
                }
                if !self.check(TokenKind::RBrace) {
                    self.expect(TokenKind::Comma)?;
                }
            }
            self.expect(TokenKind::RBrace)?;
        }

        let end = self.prev_span();
        Ok(ImportDecl {
            path,
            items,
            alias: None,
            wildcard: false,
            span: start.merge(end),
        })
    }
}
