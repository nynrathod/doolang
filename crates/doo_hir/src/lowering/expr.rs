//! Expression lowering.

use super::type_infer::unwrap_optional_type;
use super::{hir_binop_to_kind, hir_unaryop_to_kind};
use super::{Lower, LowerError};
use crate::types::*;
use doo_core::types::composite::FunctionSig;
use doo_core::{
    constants::ffi_names,
    infer::{infer_binop_result_type, infer_unaryop_result_type, BinOpKind},
    types::{builtin, TypeId, TypeKind, TypeRegistry},
};
use doo_frontend::ast::{BinaryOp, Expr, ExprKind};

impl Lower {
    pub(crate) fn lower_expr(&mut self, expr: &Expr) -> HirExpr {
        let kind = match &expr.kind {
            ExprKind::IntLit(v) => HirExprKind::Const(ConstValue::Int(*v)),
            ExprKind::FloatLit(v) => HirExprKind::Const(ConstValue::Float(*v)),
            ExprKind::BoolLit(v) => HirExprKind::Const(ConstValue::Bool(*v)),
            ExprKind::StrLit(v) => HirExprKind::Const(ConstValue::Str(v.clone())),
            ExprKind::Nil => HirExprKind::Const(ConstValue::Nil),

            ExprKind::Ident(name) => {
                // Inline const at use site (untyped path)
                if let Some(const_expr) = self.known_consts.get(name).cloned() {
                    return self.lower_expr(&const_expr);
                }
                // Hygienic reference: the scope stack maps source names
                // to the (possibly renamed) HIR binding names.
                HirExprKind::Local {
                    name: self.resolve_name(name),
                }
            }

            ExprKind::Binary { left, op, right } => HirExprKind::BinOp {
                op: self.lower_binop(*op),
                lhs: Box::new(self.lower_expr(left)),
                rhs: Box::new(self.lower_expr(right)),
            },

            ExprKind::Unary { op, expr: inner } => HirExprKind::UnaryOp {
                op: self.lower_unaryop(*op),
                operand: Box::new(self.lower_expr(inner)),
            },

            ExprKind::Call { func, args } => {
                // `Type::method(args)` / `module::function(args)` — a
                // qualified call is the associated-function form.
                if let ExprKind::Path { object, name } = &func.kind {
                    // Lowered exactly like `obj.method(args)`.
                    let call = Expr::new(
                        ExprKind::MethodCall {
                            object: object.clone(),
                            method: name.clone(),
                            args: args.clone(),
                        },
                        expr.span,
                    );
                    return self.lower_expr(&call);
                }
                HirExprKind::Call {
                    func: Box::new(self.lower_expr(func)),
                    args: args.iter().map(|a| self.lower_expr(a)).collect(),
                }
            }

            ExprKind::MethodCall {
                object,
                method,
                args,
            } => HirExprKind::MethodCall {
                receiver: Box::new(self.lower_expr(object)),
                method: method.clone(),
                args: args.iter().map(|a| self.lower_expr(a)).collect(),
            },

            ExprKind::Field { object, field } => HirExprKind::Field {
                object: Box::new(self.lower_expr(object)),
                field: field.clone(),
            },

            // `Type::name` / `module::name`: a namespace path keeps the
            // HIR shape the MIR builder resolves for qualified names.
            ExprKind::Path { object, name } => HirExprKind::Field {
                object: Box::new(self.lower_expr(object)),
                field: name.clone(),
            },

            ExprKind::Index { object, index } => HirExprKind::Index {
                object: Box::new(self.lower_expr(object)),
                index: Box::new(self.lower_expr(index)),
            },

            ExprKind::ArrayLit(elements) => {
                HirExprKind::Array(elements.iter().map(|e| self.lower_expr(e)).collect())
            }

            ExprKind::MapLit(entries) => HirExprKind::Map(
                entries
                    .iter()
                    .map(|(k, v)| (self.lower_expr(k), self.lower_expr(v)))
                    .collect(),
            ),

            // Set literal (untyped pass): the same std construction
            // desugar as the typed pass, without type annotations.
            ExprKind::SetLit(elements) => {
                let span = expr.span;
                let mut seq: u32 = 0;
                let synth = |seq: &mut u32| {
                    let start = span.start.saturating_add(*seq);
                    *seq += 1;
                    doo_core::Span {
                        start,
                        end: start.saturating_add(1),
                    }
                };
                self.set_literal_counter += 1;
                let set_name = format!("__set{}", self.set_literal_counter);
                let new_span = synth(&mut seq);
                let new_call = HirExpr::new(
                    HirExprKind::MethodCall {
                        receiver: Box::new(HirExpr::new(
                            HirExprKind::Local {
                                name: "Set".to_string(),
                            },
                            new_span,
                        )),
                        method: "new".to_string(),
                        args: Vec::new(),
                    },
                    new_span,
                );
                let let_span = synth(&mut seq);
                let mut stmts = vec![HirStmt::new(
                    HirStmtKind::Let {
                        name: set_name.clone(),
                        type_id: None,
                        value: new_call,
                        mutable: true,
                        ownership: crate::Ownership::Owned,
                    },
                    let_span,
                )];
                for el in elements {
                    let add_span = synth(&mut seq);
                    let lowered = self.lower_expr(el);
                    stmts.push(HirStmt::new(
                        HirStmtKind::Expr(HirExpr::new(
                            HirExprKind::MethodCall {
                                receiver: Box::new(HirExpr::new(
                                    HirExprKind::Local {
                                        name: set_name.clone(),
                                    },
                                    add_span,
                                )),
                                method: "add".to_string(),
                                args: vec![lowered],
                            },
                            add_span,
                        )),
                        add_span,
                    ));
                }
                let tail_span = synth(&mut seq);
                let tail = HirExpr::new(HirExprKind::Local { name: set_name }, tail_span);
                HirExprKind::Block {
                    stmts,
                    expr: Some(Box::new(tail)),
                }
            }

            ExprKind::TupleLit(elements) => {
                HirExprKind::Tuple(elements.iter().map(|e| self.lower_expr(e)).collect())
            }

            ExprKind::StructLit { fields, .. } => {
                let name = if let ExprKind::StructLit { name, .. } = &expr.kind {
                    name.clone()
                } else {
                    ffi_names::OBJECT_LIT_NAME.to_string()
                };
                HirExprKind::Struct {
                    name,
                    fields: fields
                        .iter()
                        .map(|(k, v)| (k.clone(), self.lower_expr(v)))
                        .collect(),
                }
            }
            ExprKind::ObjectLit(fields) => {
                // The dynamic string map, same as a map literal with
                // Str keys (the typed lowerer stringifies the values).
                HirExprKind::Map(
                    fields
                        .iter()
                        .map(|(k, v)| {
                            (
                                HirExpr::new(
                                    HirExprKind::Const(ConstValue::Str(k.clone())),
                                    expr.span,
                                ),
                                self.lower_expr(v),
                            )
                        })
                        .collect(),
                )
            }

            ExprKind::EnumVariant {
                enum_name,
                variant,
                payload,
            } => {
                // Check if this is a qualified method call: Type::method(args)
                // e.g., Database::get() should resolve to the Database.get associated method
                let is_qualified_method = self
                    .known_qualified_methods
                    .get(enum_name)
                    .map(|methods| methods.contains(variant))
                    .unwrap_or(false);

                if is_qualified_method || self.known_functions.contains(variant) {
                    // Namespace-qualified function call: Namespace::Func(args) -> Func(args)
                    let func_expr = HirExpr::new(
                        HirExprKind::Global {
                            name: variant.clone(),
                        },
                        expr.span,
                    );
                    HirExprKind::Call {
                        func: Box::new(func_expr),
                        args: payload.iter().map(|e| self.lower_expr(e)).collect(),
                    }
                } else {
                    HirExprKind::EnumVariant {
                        enum_name: enum_name.clone(),
                        variant: variant.clone(),
                        payload: payload.iter().map(|e| self.lower_expr(e)).collect(),
                    }
                }
            }

            ExprKind::Range {
                start,
                end,
                inclusive,
            } => HirExprKind::Range {
                start: Box::new(self.lower_expr(start)),
                end: Box::new(self.lower_expr(end)),
                inclusive: *inclusive,
            },

            ExprKind::IfExpr {
                condition,
                then_branch,
                else_branch,
            } => HirExprKind::If {
                condition: Box::new(self.lower_expr(condition)),
                then_expr: Box::new(self.lower_expr(then_branch)),
                else_expr: else_branch.as_ref().map(|e| Box::new(self.lower_expr(e))),
            },

            ExprKind::Block(stmts, final_expr) => HirExprKind::Block {
                stmts: stmts.iter().map(|s| self.lower_stmt(s)).collect(),
                expr: final_expr.as_ref().map(|e| Box::new(self.lower_expr(e))),
            },

            ExprKind::Ok(values) => {
                let inner = if values.len() == 1 {
                    self.lower_expr(&values[0])
                } else {
                    HirExpr::new(
                        HirExprKind::Tuple(values.iter().map(|e| self.lower_expr(e)).collect()),
                        expr.span,
                    )
                };
                HirExprKind::Ok(Box::new(inner))
            }

            ExprKind::Err(inner) => HirExprKind::Err(Box::new(self.lower_expr(inner))),

            ExprKind::Try(inner) => HirExprKind::Try(Box::new(self.lower_expr(inner))),

            ExprKind::UnwrapOrPanic {
                expr: inner,
                message,
            } => HirExprKind::UnwrapOrPanic {
                expr: Box::new(self.lower_expr(inner)),
                message: Box::new(self.lower_expr(message)),
            },

            ExprKind::Closure { params, body, .. } => {
                // The closure body is its own scope; its params bind inside.
                self.push_scope();
                let hir_params = params
                    .iter()
                    .map(|(n, _)| (self.define_binding(n), None))
                    .collect();
                let lowered = self.lower_expr(body);
                self.pop_scope();
                HirExprKind::Closure {
                    params: hir_params,
                    body: Box::new(lowered),
                }
            }

            ExprKind::Match { values, arms } => {
                let lowered_values: Vec<HirExpr> =
                    values.iter().map(|v| self.lower_expr(v)).collect();
                let lowered_arms: Vec<HirMatchArm> = arms
                    .iter()
                    .map(|a| {
                        let mut pattern = self.lower_match_pattern(&a.pattern);
                        // Convert struct literal patterns to field-by-field comparisons
                        if let HirMatchPattern::Condition(ref cond_expr) = pattern {
                            if let HirExprKind::Struct { fields, .. } = &cond_expr.kind {
                                if let Some(matched_val) = lowered_values.first() {
                                    pattern = self.struct_pattern_to_condition(
                                        matched_val,
                                        fields,
                                        cond_expr.span,
                                    );
                                }
                            }
                        }
                        HirMatchArm {
                            pattern,
                            guard: a.guard.as_ref().map(|g| self.lower_expr(g)),
                            body: self.lower_expr(&a.body),
                            span: a.span,
                        }
                    })
                    .collect();
                HirExprKind::Match {
                    values: lowered_values,
                    arms: lowered_arms,
                }
            }

            ExprKind::Spread(inner) => HirExprKind::Spread(Box::new(self.lower_expr(inner))),

            // === Async & Concurrency ===
            ExprKind::Await(inner) => HirExprKind::Await(Box::new(self.lower_expr(inner))),
            ExprKind::GoSpawn { body } => HirExprKind::Spawn {
                body: Box::new(self.lower_expr(body)),
            },
            ExprKind::ScopeBlock { body } => HirExprKind::ScopeBlock {
                stmts: body.iter().map(|s| self.lower_stmt(s)).collect(),
            },

            ExprKind::StringInterpolation(parts) => {
                // Desugar: "a ${b} c" -> "a" + (b as Str) + "c"
                if parts.is_empty() {
                    HirExprKind::Const(ConstValue::Str(String::new()))
                } else {
                    let mut current = self.lower_string_part(&parts[0]);
                    for part in &parts[1..] {
                        let next = self.lower_string_part(part);
                        current = HirExpr::new(
                            HirExprKind::BinOp {
                                op: HirBinOp::Add,
                                lhs: Box::new(current),
                                rhs: Box::new(next),
                            },
                            expr.span,
                        );
                    }
                    current.kind
                }
            }

            ExprKind::Ternary { .. } | ExprKind::Cast { .. } => {
                // Defer complex constructs
                self.errors.push(LowerError::new(
                    "Complex expression not yet lowered",
                    expr.span,
                ));
                HirExprKind::Const(ConstValue::Nil)
            }
        };

        let mut out = HirExpr::new(kind, expr.span);
        if let HirExprKind::Const(c) = &out.kind {
            out.type_id = Some(c.type_id());
        }
        out
    }

    pub(crate) fn lower_expr_typed(&mut self, expr: &Expr, registry: &mut TypeRegistry) -> HirExpr {
        let kind = match &expr.kind {
            ExprKind::IntLit(v) => HirExprKind::Const(ConstValue::Int(*v)),
            ExprKind::FloatLit(v) => HirExprKind::Const(ConstValue::Float(*v)),
            ExprKind::BoolLit(v) => HirExprKind::Const(ConstValue::Bool(*v)),
            ExprKind::StrLit(v) => HirExprKind::Const(ConstValue::Str(v.clone())),
            ExprKind::Nil => HirExprKind::Const(ConstValue::Nil),

            ExprKind::Ident(name) => {
                // Inline compile-time constant if the name is a known const
                if let Some(const_expr) = self.known_consts.get(name).cloned() {
                    return self.lower_expr_typed(&const_expr, registry);
                }
                // `None` is the empty Optional literal. Option<T> is a
                // tagged pair {tag, payload}: None = tag 0. Lowered to
                // a compiler-reserved constructor the MIR builder turns
                // into a WrapNone — Some(0) stays distinct from None.
                if name == "None" && !self.var_types.contains_key(&self.resolve_name(name)) {
                    return HirExpr::new(
                        HirExprKind::Call {
                            func: Box::new(HirExpr::new(
                                HirExprKind::Global {
                                    name: "__None".to_string(),
                                },
                                expr.span,
                            )),
                            args: vec![],
                        },
                        expr.span,
                    );
                }
                // Hygienic reference: the scope stack maps source names
                // to the (possibly renamed) HIR binding names.
                let hir_name = self.resolve_name(name);
                let kind = HirExprKind::Local { name: hir_name.clone() };
                if let Some(&type_id) = self.var_types.get(&hir_name) {
                    return HirExpr::with_type(kind, type_id, expr.span);
                }
                kind
            }

            ExprKind::Binary { left, op, right } => {
                // `??` requires an Optional/Result on the left; a
                // plain value is a type error (and would otherwise
                // fall into codegen's tagged-pair reader on garbage).
                if matches!(op, BinaryOp::NullCoalesce) {
                    let lhs_hir = self.lower_expr_typed(left, registry);
                    if let Some(lt) = lhs_hir.type_id {
                        if let Some(info) = registry.get(lt) {
                            let optional = matches!(
                                info.kind,
                                TypeKind::Optional { .. } | TypeKind::Result { .. }
                            );
                            let unresolved = matches!(
                                info.kind,
                                TypeKind::Any | TypeKind::TypeParam { .. }
                            );
                            if !optional && !unresolved {
                                self.emit_error(
                                    format!(
                                        "`??` needs an Optional or Result on the left, found `{}`",
                                        registry.display_name(lt)
                                    ),
                                    expr.span,
                                );
                                return HirExpr::new(
                                    HirExprKind::Const(ConstValue::Nil),
                                    expr.span,
                                );
                            }
                        }
                    }
                    let mut rhs_hir = self.lower_expr_typed(right, registry);
                    // Uniform fallback provenance: the ?? result is
                    // either the payload or this fallback. Heap-ify a
                    // static Str fallback so the result is UNIFORMLY
                    // heap — freed exactly once wherever it is bound
                    // (a static fallback result would never be freed,
                    // a mixed result cannot be classified at all).
                    // A hoisted `$own_ext` fallback was heap-ified by
                    // the hoister (`"x" + ""`); wrapping it again would
                    // turn the binding into a fresh unowned temporary.
                    // The heap check runs on the LOWERED fallback — the
                    // AST probe cannot see through calls, so `x ?? f()`
                    // re-cloned and leaked f()'s owned result.
                    let is_hoisted_fallback = matches!(&right.kind, ExprKind::Ident(n) if n.starts_with("$own_ext"));
                    if rhs_hir.type_id == Some(builtin::STR)
                        && !is_hoisted_fallback
                        && !self.hir_str_is_heap(&rhs_hir, registry)
                    {
                        rhs_hir = HirExpr::with_type(
                            HirExprKind::BinOp {
                                op: HirBinOp::Add,
                                lhs: Box::new(rhs_hir),
                                rhs: Box::new(HirExpr::with_type(
                                    HirExprKind::Const(ConstValue::Str(String::new())),
                                    builtin::STR,
                                    expr.span,
                                )),
                            },
                            builtin::STR,
                            expr.span,
                        );
                    };
                    // Type the node as the UNWRAPPED payload so the
                    // ownership analysis (Str provenance) and codegen
                    // see through the optional.
                    let payload_ty = lhs_hir
                        .type_id
                        .map(|t| unwrap_optional_type(registry, t))
                        .or(rhs_hir.type_id);
                    let mut out = HirExpr::new(
                        HirExprKind::BinOp {
                            op: self.lower_binop(*op),
                            lhs: Box::new(lhs_hir),
                            rhs: Box::new(rhs_hir),
                        },
                        expr.span,
                    );
                    if let Some(t) = payload_ty {
                        out.type_id = Some(t);
                    };
                    return out;
                }
                let lhs_hir = self.lower_expr_typed(left, registry);
                let rhs_hir = self.lower_expr_typed(right, registry);
                // `opt == plain` is a type error (Rust: mismatched
                // types). It otherwise compared the Optional's pair
                // pointer with the value — silently always false.
                if matches!(op, BinaryOp::Eq | BinaryOp::NotEq) {
                    if let (Some(lt), Some(rt)) = (lhs_hir.type_id, rhs_hir.type_id) {
                        let is_opt = |t: TypeId| {
                            matches!(
                                registry.get(t).map(|i| &i.kind),
                                Some(TypeKind::Optional { .. }) | Some(TypeKind::Result { .. })
                            )
                        };
                        let is_any = |t: TypeId| {
                            matches!(registry.get(t).map(|i| &i.kind), Some(TypeKind::Any))
                        };
                        if is_opt(lt) != is_opt(rt) && !is_any(lt) && !is_any(rt) {
                            self.emit_error(
                                format!(
                                    "`==`/`!=` between an Optional (`{}`) and a plain value (`{}`): unwrap with `??` or compare against None/Some",
                                    registry.display_name(lt),
                                    registry.display_name(rt)
                                ),
                                expr.span,
                            );
                        }
                    }
                }
                HirExprKind::BinOp {
                    op: self.lower_binop(*op),
                    lhs: Box::new(lhs_hir),
                    rhs: Box::new(rhs_hir),
                }
            }

            ExprKind::Unary { op, expr: inner } => HirExprKind::UnaryOp {
                op: self.lower_unaryop(*op),
                operand: Box::new(self.lower_expr_typed(inner, registry)),
            },

            ExprKind::Call { func, args } => {
                // `Type::method(args)` / `module::function(args)` — a
                // qualified call is the associated-function form (the
                // same HIR as `obj.method(args)`, with a namespace
                // receiver the MIR builder recognises).
                if let ExprKind::Path { object, name } = &func.kind {
                    // Lowered exactly like `obj.method(args)`: the same
                    // arity check, type inference and clone handling apply
                    // with a namespace receiver.
                    self.check_path_visible(object, name, expr.span);
                    let call = Expr::new(
                        ExprKind::MethodCall {
                            object: object.clone(),
                            method: name.clone(),
                            args: args.clone(),
                        },
                        expr.span,
                    );
                    self.in_path_call = true;
                    return self.lower_expr_typed(&call, registry);
                }
                // `Some(x)` wraps x into an Optional: the tagged pair
                // {tag: 1, payload: x}. Lowered to a compiler-reserved
                // constructor the MIR builder turns into WrapSome —
                // the payload is never the nil test (Some(0) is Some).
                if let ExprKind::Ident(fname) = &func.kind {
                    if fname == "Some" && args.len() == 1 {
                        let mut payload = self.lower_expr_typed(&args[0], registry);
                        // Uniform payload provenance: a static Str
                        // literal payload would surface from a winning
                        // `??` as an unowned rodata pointer whose
                        // binding-level drop frees rodata. Heap-ify
                        // static payloads (concat with "" — one owned
                        // clone) so EVERY Optional<Str> payload is
                        // heap, and the ?? result is uniformly freed.
                        // The check runs on the LOWERED payload —
                        // calls own their results; the AST probe
                        // classified them static and re-cloned
                        // (leaking the call's buffer).
                        if payload.type_id == Some(builtin::STR)
                            && !self.hir_str_is_heap(&payload, registry)
                        {
                            payload = HirExpr::with_type(
                                HirExprKind::BinOp {
                                    op: HirBinOp::Add,
                                    lhs: Box::new(payload),
                                    rhs: Box::new(HirExpr::with_type(
                                        HirExprKind::Const(ConstValue::Str(String::new())),
                                        builtin::STR,
                                        expr.span,
                                    )),
                                },
                                builtin::STR,
                                expr.span,
                            );
                        };
                        return HirExpr::new(
                            HirExprKind::Call {
                                func: Box::new(HirExpr::new(
                                    HirExprKind::Global {
                                        name: "__Some".to_string(),
                                    },
                                    expr.span,
                                )),
                                args: vec![payload],
                            },
                            expr.span,
                        );
                    }
                }
                // A standalone call carries its declared return type
                // (the binding `let a = mk()` then knows `a`'s type —
                // iterating or indexing it resolves like a literal's).
                if let ExprKind::Ident(fname) = &func.kind {
                    self.check_function_visible(fname, expr.span);
                }
                if let ExprKind::Ident(fname) = &func.kind {
                    if let Some(rt) = self.fn_return_types.get(fname).cloned() {
                        let mut out = HirExpr::new(
                            HirExprKind::Call {
                                func: Box::new(self.lower_expr_typed(func, registry)),
                                args: args
                                    .iter()
                                    .map(|a| self.lower_expr_typed(a, registry))
                                    .collect(),
                            },
                            expr.span,
                        );
                        out.type_id = Some(self.resolve_type_expr(&rt, registry));
                        return out;
                    }
                    // A call through a LOCAL binding whose type is a
                    // function signature — a closure: `let f = () -> Str =>
                    // …; let v = f()`. The binding's declared signature
                    // types the call result exactly like fn_return_types
                    // does for named functions. Without this the result
                    // was untyped: the binding left the drop machinery
                    // (an owned Str result leaked one allocation per
                    // call, tracer-verified) and downstream type checks
                    // degraded to ANY.
                    if let Some(ret) = self
                        .var_types
                        .get(fname)
                        .and_then(|&tid| registry.get(tid).map(|i| (i.kind.clone())))
                        .and_then(|kind| match kind {
                            doo_core::types::TypeKind::Function { sig } => {
                                Some(sig.return_type)
                            }
                            _ => None,
                        })
                    {
                        let mut out = HirExpr::new(
                            HirExprKind::Call {
                                func: Box::new(self.lower_expr_typed(func, registry)),
                                args: args
                                    .iter()
                                    .map(|a| self.lower_expr_typed(a, registry))
                                    .collect(),
                            },
                            expr.span,
                        );
                        out.type_id = Some(ret);
                        return out;
                    }
                }
                HirExprKind::Call {
                    func: Box::new(self.lower_expr_typed(func, registry)),
                    args: args
                        .iter()
                        .map(|a| self.lower_expr_typed(a, registry))
                        .collect(),
                }
            }

            ExprKind::MethodCall {
                object,
                method,
                args,
            } => {
                // `Map.new()`, `Ptr.Read(..)`: a namespace written with a
                // dot is not an instance member access — the separator
                // is `::`. (A local that shadows a type name keeps the
                // instance meaning.)
                let via_path = std::mem::take(&mut self.in_path_call);
                if let ExprKind::Ident(recv_name) = &object.kind {
                    if !via_path && !self.is_binding_name(recv_name) && self.is_namespace_name(recv_name) {
                        self.emit_error(
                            format!(
                                "`{recv_name}.{method}` is not valid: `.` is for instance members; write `{recv_name}::{method}` for a type or module path"
                            ),
                            expr.span,
                        );
                    }
                }
                // Arity: a method called with the wrong number of
                // arguments otherwise compiled and read garbage
                // (`m.set(1)` stored an uninitialized value).
                if let ExprKind::Ident(recv_name) = &object.kind {
                    let hir_recv = self.resolve_name(recv_name);
                    if let Some(ty_name) = self
                        .var_types
                        .get(&hir_recv)
                        .and_then(|t| crate::lowering::type_name_of(*t, registry))
                    {
                        if let Some(&want) = self.method_arities.get(&(ty_name.clone(), method.clone()))
                        {
                            if want != args.len() {
                                self.emit_error(
                                    format!(
                                        "`{}.{}` expects {} argument{}, but {} {} supplied",
                                        ty_name,
                                        method,
                                        want,
                                        if want == 1 { "" } else { "s" },
                                        args.len(),
                                        if args.len() == 1 { "was" } else { "were" }
                                    ),
                                    expr.span,
                                );
                            }
                        }
                    }
                }
                // Visibility: a non-`pub` method is callable only inside
                // its declaring module.
                if let Some(recv_tid) = self.peek_expr_type(object, registry) {
                    if let Some(ty_name) = crate::lowering::type_name_of(recv_tid, registry) {
                        self.check_method_visible(&ty_name, method, expr.span);
                    }
                }
                // `x.clone()` on a user struct (no user-defined clone
                // method): the compiler's deep-clone node — the same
                // one arrays/maps/sets use. Without this the call
                // lowered to a missing `_method_X_clone`.
                if method == "clone" && args.is_empty() {
                    if let Some(tid) = self.peek_expr_type(object, registry) {
                        let is_user_struct = matches!(
                            registry.get(tid).map(|i| &i.kind),
                            Some(TypeKind::Struct { def })
                                if !matches!(def.name.resolve(), "Array" | "Map" | "Set")
                        );
                        let has_own_clone = registry
                            .get(tid)
                            .and_then(|i| match &i.kind {
                                TypeKind::Struct { def } => Some(def.name.resolve().to_string()),
                                _ => None,
                            })
                            .map(|n| {
                                self.known_qualified_methods
                                    .get(&n)
                                    .map(|ms| ms.contains("clone"))
                                    .unwrap_or(false)
                            })
                            .unwrap_or(false);
                        if is_user_struct && !has_own_clone {
                            let recv = self.lower_expr_typed(object, registry);
                            let mut out = HirExpr::new(
                                HirExprKind::Clone(Box::new(recv)),
                                expr.span,
                            );
                            out.type_id = Some(tid);
                            return out;
                        }
                    }
                }
                // The mutation rule (audit §10, general for all
                // types): calling a `mut self` method through an
                // immutable binding would write through the borrow
                // pointer into the caller's value — reject it.
                if let ExprKind::Ident(recv_name) = &object.kind {
                    let hir_name = self.resolve_name(recv_name);
                    let binding_mut =
                        self.binding_muts.get(&hir_name).copied().unwrap_or(false);
                    // A for-in loop borrows its iterable read-only —
                    // the body may not mutate through the binding.
                    let iterated = self.iterated_bindings.contains(&hir_name);
                    if iterated {
                        if let Some(&tid) = self.var_types.get(&hir_name) {
                            if let Some(info) = registry.get(tid) {
                                let ty_name = match &info.kind {
                                    TypeKind::Struct { def } => {
                                        Some(def.name.resolve().to_string())
                                    }
                                    TypeKind::TypeRef { name } => {
                                        Some(name.resolve().to_string())
                                    }
                                    TypeKind::Map { .. } => Some("Map".to_string()),
                                    TypeKind::Set { .. } => Some("Set".to_string()),
                                    TypeKind::Array { .. } => {
                                        Some("Array".to_string())
                                    }
                                    _ => None,
                                };
                                if let Some(ty_name) = ty_name {
                                    let method_mut = self
                                        .method_self_mut
                                        .get(&(ty_name.clone(), method.clone()))
                                        .copied()
                                        .unwrap_or(false);
                                    if method_mut {
                                        self.emit_error(
                                            format!(
                                                "cannot mutate `{}` via `{}.{}` while iterating it — the loop borrows it read-only",
                                                recv_name, ty_name, method
                                            ),
                                            expr.span,
                                        );
                                    }
                                }
                            }
                        }
                    }
                    if !binding_mut {
                        // Which type is the receiver? Its method
                        // decides mutability.
                        if let Some(&tid) = self.var_types.get(&hir_name) {
                            if let Some(info) = registry.get(tid) {
                                let ty_name = match &info.kind {
                                    TypeKind::Struct { def } => {
                                        Some(def.name.resolve().to_string())
                                    }
                                    TypeKind::TypeRef { name } => {
                                        Some(name.resolve().to_string())
                                    }
                                    TypeKind::Map { .. } => Some("Map".to_string()),
                                    TypeKind::Set { .. } => Some("Set".to_string()),
                                    TypeKind::Array { .. } => {
                                        Some("Array".to_string())
                                    }
                                    _ => None,
                                };
                                if let Some(ty_name) = ty_name {
                                    let method_mut = self
                                        .method_self_mut
                                        .get(&(ty_name.clone(), method.clone()))
                                        .copied()
                                        .unwrap_or(false);
                                    if method_mut {
                                        self.emit_error(
                                            format!(
                                                "cannot call mutating method `{}.{}` on the immutable binding `{}` — declare it with `let mut`",
                                                ty_name, method, recv_name
                                            ),
                                            expr.span,
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
                let recv_hir = self.lower_expr_typed(object, registry);
                let recv_ty = recv_hir.type_id;
                let args_hir: Vec<HirExpr> = args
                    .iter()
                    .map(|a| self.lower_expr_typed(a, registry))
                    .collect();
                // The method's declared return type rides on the call
                // (resolved through the method tables), so a binding of
                // it is typed — `??` on a non-Optional result, indexing
                // and iteration of a method result all resolve.
                HirExprKind::MethodCall {
                    receiver: Box::new(recv_hir),
                    method: method.clone(),
                    args: args_hir,
                }
            }

            ExprKind::Field { object, field } => {
                // `.` is for instance members only. A type or module name
                // written with `.` (`Map.new()`, `Ptr.Read(...)`) is a
                // namespace access — the separator is `::`.
                self.reject_dot_on_namespace(object, field, expr.span, registry);
                if let Some(obj_tid) = self.peek_expr_type(object, registry) {
                    if let Some(ty_name) = crate::lowering::type_name_of(obj_tid, registry) {
                        self.check_field_visible(&ty_name, field, expr.span);
                    }
                }
                HirExprKind::Field {
                    object: Box::new(self.lower_expr_typed(object, registry)),
                    field: field.clone(),
                }
            }

            // `Type::name` / `module::name` / `Enum::Variant`: a namespace
            // path keeps the HIR shape the MIR builder resolves for
            // qualified names (`Field` on a non-binding object).
            ExprKind::Path { object, name } => {
                self.check_path_visible(object, name, expr.span);
                HirExprKind::Field {
                    object: Box::new(self.lower_expr_typed(object, registry)),
                    field: name.clone(),
                }
            }

            ExprKind::Index { object, index } => {
                let recv = self.lower_expr_typed(object, registry);
                let idx = self.lower_expr_typed(index, registry);
                let elem = recv.type_id.and_then(|t| {
                    registry.get(t).and_then(|info| {
                        if let TypeKind::Array { element } = &info.kind {
                            Some(*element)
                        } else {
                            None
                        }
                    })
                });
                if let Some(elem) = elem {
                    let mut out = HirExpr::new(
                        HirExprKind::Call {
                            func: Box::new(HirExpr::new(
                                HirExprKind::Local {
                                    name: doo_core::lang_items::INDEX_GET.to_string(),
                                },
                                expr.span,
                            )),
                            args: vec![recv, idx],
                        },
                        expr.span,
                    );
                    out.type_id = Some(elem);
                    return out;
                }
                HirExprKind::Index {
                    object: Box::new(recv),
                    index: Box::new(idx),
                }
            }
            ExprKind::ArrayLit(elements) => {
                if elements.is_empty() {
                    let mut out = HirExpr::new(
                        HirExprKind::MethodCall {
                            receiver: Box::new(HirExpr::new(
                                HirExprKind::Local {
                                    name: doo_core::constants::STD_ARRAY_TYPE.to_string(),
                                },
                                expr.span,
                            )),
                            method: "new".to_string(),
                            args: Vec::new(),
                        },
                        expr.span,
                    );
                    out.type_id = Some(registry.register_array(builtin::ANY));
                    return out;
                }
                // An element expression that MATERIALIZES an owned
                // value (a nested literal, a struct literal, a call,
                // a concat) must be bound to a temp before it is
                // passed to `push` — the construction call only
                // borrows its argument (deep-cloning into the buffer),
                // so an unbound argument temp's own storage leaks.
                let owns: Vec<bool> = elements
                    .iter()
                    .map(|e| self.arg_needs_hoisting(e, registry))
                    .collect();
                let lowered: Vec<HirExpr> = elements
                    .iter()
                    .map(|e| self.lower_expr_typed(e, registry))
                    .collect();
                let elem = self.common_array_elem_type(&lowered, registry);
                let arr_type = registry.register_array(elem);
                self.array_literal_counter += 1;
                let arr_name = format!("__arr{}", self.array_literal_counter);
                let span = expr.span;
                // Synthetic nodes need monotonically increasing spans:
                // liveness orders uses by span, so identical spans would
                // make every use a "last use" (move) and turn later
                // uses into use-after-move errors.
                let mut seq: u32 = 0;
                let synth = |seq: &mut u32| {
                    let start = span.start.saturating_add(*seq);
                    *seq += 1;
                    doo_core::Span {
                        start,
                        end: start.saturating_add(1),
                    }
                };
                let new_call_span = synth(&mut seq);
                let new_call = HirExpr::new(
                    HirExprKind::MethodCall {
                        receiver: Box::new(HirExpr::new(
                            HirExprKind::Local {
                                name: doo_core::constants::STD_ARRAY_TYPE.to_string(),
                            },
                            new_call_span,
                        )),
                        method: "new".to_string(),
                        args: Vec::new(),
                    },
                    new_call_span,
                );
                let let_span = synth(&mut seq);
                let mut stmts = vec![HirStmt::new(
                    HirStmtKind::Let {
                        name: arr_name.clone(),
                        type_id: Some(arr_type),
                        value: new_call,
                        mutable: true,
                        ownership: crate::Ownership::Owned,
                    },
                    let_span,
                )];
                for (i, el) in lowered.into_iter().enumerate() {
                    let push_span = synth(&mut seq);
                    let el = if owns[i] {
                        let tmp_span = synth(&mut seq);
                        self.elem_temp(el, tmp_span, &mut stmts)
                    } else {
                        el
                    };
                    let receiver = Box::new(HirExpr::new(
                        HirExprKind::Local {
                            name: arr_name.clone(),
                        },
                        push_span,
                    ));
                    let call = if let HirExprKind::Spread(inner) = el.kind {
                        HirExpr::new(
                            HirExprKind::MethodCall {
                                receiver,
                                method: "extend".to_string(),
                                args: vec![*inner],
                            },
                            push_span,
                        )
                    } else {
                        HirExpr::new(
                            HirExprKind::MethodCall {
                                receiver,
                                method: "push".to_string(),
                                args: vec![el],
                            },
                            push_span,
                        )
                    };
                    stmts.push(HirStmt::new(HirStmtKind::Expr(call), push_span));
                }
                let tail_span = synth(&mut seq);
                let tail = HirExpr::new(HirExprKind::Local { name: arr_name }, tail_span);
                let mut out = HirExpr::new(
                    HirExprKind::Block {
                        stmts,
                        expr: Some(Box::new(tail)),
                    },
                    span,
                );
                out.type_id = Some(arr_type);
                return out;
            }
            ExprKind::MapLit(entries) => {
                // `{k1: v1, k2: v2}` desugars to the ordinary std
                // construction (the Rust `vec![]` → Vec::new + push
                // lowering, applied to maps):
                //   { let __mapN = Map.new(); __mapN.set(k1, v1); ...;
                //     __mapN }
                // The compiler implements NONE of the map — hashing,
                // probing, and insertion are library code.
                // As with array literals: an owning key/value
                // expression must be bound to a temp before `set`
                // borrows it (an unbound argument temp's storage
                // leaks).
                let owns: Vec<(bool, bool)> = entries
                    .iter()
                    .map(|(k, v)| {
                        (
                            self.arg_needs_hoisting(k, registry),
                            self.arg_needs_hoisting(v, registry),
                        )
                    })
                    .collect();
                let lowered: Vec<(HirExpr, HirExpr)> = entries
                    .iter()
                    .map(|(k, v)| {
                        (
                            self.lower_expr_typed(k, registry),
                            self.lower_expr_typed(v, registry),
                        )
                    })
                    .collect();
                let key_type =
                    self.common_array_elem_type(&lowered.iter().map(|(k, _)| k.clone()).collect::<Vec<_>>(), registry);
                let val_type =
                    self.common_array_elem_type(&lowered.iter().map(|(_, v)| v.clone()).collect::<Vec<_>>(), registry);
                let map_type = registry.register_map(key_type, val_type);
                self.map_literal_counter += 1;
                let map_name = format!("__map{}", self.map_literal_counter);
                let span = expr.span;
                // Synthetic nodes need monotonically increasing spans
                // (liveness orders uses by span — identical spans would
                // make every use a last-use move).
                let mut seq: u32 = 0;
                let synth = |seq: &mut u32| {
                    let start = span.start.saturating_add(*seq);
                    *seq += 1;
                    doo_core::Span {
                        start,
                        end: start.saturating_add(1),
                    }
                };
                let new_call_span = synth(&mut seq);
                let new_call = HirExpr::new(
                    HirExprKind::MethodCall {
                        receiver: Box::new(HirExpr::new(
                            HirExprKind::Local {
                                name: doo_core::constants::STD_MAP_TYPE.to_string(),
                            },
                            new_call_span,
                        )),
                        method: "new".to_string(),
                        args: Vec::new(),
                    },
                    new_call_span,
                );
                let let_span = synth(&mut seq);
                let mut stmts = vec![HirStmt::new(
                    HirStmtKind::Let {
                        name: map_name.clone(),
                        type_id: Some(map_type),
                        value: new_call,
                        mutable: true,
                        ownership: crate::Ownership::Owned,
                    },
                    let_span,
                )];
                for (i, (k, v)) in lowered.into_iter().enumerate() {
                    let set_span = synth(&mut seq);
                    let k = if owns[i].0 {
                        let tmp_span = synth(&mut seq);
                        self.elem_temp(k, tmp_span, &mut stmts)
                    } else {
                        k
                    };
                    let v = if owns[i].1 {
                        let tmp_span = synth(&mut seq);
                        self.elem_temp(v, tmp_span, &mut stmts)
                    } else {
                        v
                    };
                    stmts.push(HirStmt::new(
                        HirStmtKind::Expr(HirExpr::new(
                            HirExprKind::MethodCall {
                                receiver: Box::new(HirExpr::new(
                                    HirExprKind::Local {
                                        name: map_name.clone(),
                                    },
                                    set_span,
                                )),
                                method: "set".to_string(),
                                args: vec![k, v],
                            },
                            set_span,
                        )),
                        set_span,
                    ));
                }
                let tail_span = synth(&mut seq);
                let tail = HirExpr::new(HirExprKind::Local { name: map_name }, tail_span);
                let mut out = HirExpr::new(
                    HirExprKind::Block {
                        stmts,
                        expr: Some(Box::new(tail)),
                    },
                    span,
                );
                out.type_id = Some(map_type);
                return out;
            }

            // Set literal (typed pass): the Rust `vec![]` →
            // Vec::new + push lowering, applied to sets:
            //   { let __setN = Set.new(); __setN.add(e1); ...;
            //     __setN }
            // Element type inferred as the elements' common type (the
            // same rule as array literals). The compiler implements
            // NONE of the set — set.doo delegates to the Map table.
            ExprKind::SetLit(elements) => {
                // As with array literals: an owning element expression
                // must be bound to a temp before `add` borrows it (the
                // unbound argument temp's storage leaks).
                let owns: Vec<bool> = elements
                    .iter()
                    .map(|e| self.arg_needs_hoisting(e, registry))
                    .collect();
                let lowered: Vec<HirExpr> = elements
                    .iter()
                    .map(|e| self.lower_expr_typed(e, registry))
                    .collect();
                let elem_type = self.common_array_elem_type(&lowered, registry);
                let set_type = registry.register_set(elem_type);
                self.set_literal_counter += 1;
                let set_name = format!("__set{}", self.set_literal_counter);
                let span = expr.span;
                // Synthetic nodes need monotonically increasing spans
                // (liveness orders uses by span — identical spans would
                // make every use a last-use move).
                let mut seq: u32 = 0;
                let synth = |seq: &mut u32| {
                    let start = span.start.saturating_add(*seq);
                    *seq += 1;
                    doo_core::Span {
                        start,
                        end: start.saturating_add(1),
                    }
                };
                let new_span = synth(&mut seq);
                let new_call = HirExpr::new(
                    HirExprKind::MethodCall {
                        receiver: Box::new(HirExpr::new(
                            HirExprKind::Local {
                                name: "Set".to_string(),
                            },
                            new_span,
                        )),
                        method: "new".to_string(),
                        args: Vec::new(),
                    },
                    new_span,
                );
                let let_span = synth(&mut seq);
                let mut stmts = vec![HirStmt::new(
                    HirStmtKind::Let {
                        name: set_name.clone(),
                        type_id: Some(set_type),
                        value: new_call,
                        mutable: true,
                        ownership: crate::Ownership::Owned,
                    },
                    let_span,
                )];
                for (i, el) in lowered.into_iter().enumerate() {
                    let add_span = synth(&mut seq);
                    let el = if owns[i] {
                        let tmp_span = synth(&mut seq);
                        self.elem_temp(el, tmp_span, &mut stmts)
                    } else {
                        el
                    };
                    stmts.push(HirStmt::new(
                        HirStmtKind::Expr(HirExpr::new(
                            HirExprKind::MethodCall {
                                receiver: Box::new(HirExpr::new(
                                    HirExprKind::Local {
                                        name: set_name.clone(),
                                    },
                                    add_span,
                                )),
                                method: "add".to_string(),
                                args: vec![el],
                            },
                            add_span,
                        )),
                        add_span,
                    ));
                }
                let tail_span = synth(&mut seq);
                let tail = HirExpr::new(HirExprKind::Local { name: set_name }, tail_span);
                let mut out = HirExpr::new(
                    HirExprKind::Block {
                        stmts,
                        expr: Some(Box::new(tail)),
                    },
                    span,
                );
                out.type_id = Some(set_type);
                return out;
            }

            ExprKind::TupleLit(elements) => HirExprKind::Tuple(
                elements
                    .iter()
                    .map(|e| self.lower_expr_typed(e, registry))
                    .collect(),
            ),

            ExprKind::StructLit { fields, .. } => {
                let name = if let ExprKind::StructLit { name, .. } = &expr.kind {
                    name.clone()
                } else {
                    ffi_names::OBJECT_LIT_NAME.to_string()
                };
                // `Type { field: .. }` from another module needs a `pub`
                // type, and only its public fields may be initialised.
                self.check_type_visible(&name, expr.span);
                let mut hir_fields = Vec::with_capacity(fields.len());
                for (k, v) in fields {
                    self.check_field_visible(&name, k, expr.span);
                    hir_fields.push((k.clone(), self.lower_expr_typed(v, registry)));
                }
                HirExprKind::Struct {
                    name,
                    fields: hir_fields,
                }
            }
            ExprKind::ObjectLit(fields) => {
                // An anonymous object literal is the same collection
                // as a map literal with Str keys — Doo's dynamic
                // string map. It desugars to the ordinary std Map
                // construction (one canonical Map, no hidden FFI
                // implementation): values stringify — Str passes
                // through, arrays join with ",", everything else
                // formats through Cast-to-Str.
                let lowered: Vec<(HirExpr, HirExpr)> = fields
                    .iter()
                    .map(|(k, v)| {
                        let key = HirExpr::with_type(
                            HirExprKind::Const(ConstValue::Str(k.clone())),
                            builtin::STR,
                            expr.span,
                        );
                        // A Bool literal stringifies here, at lowering
                        // time — the constant folder canonicalizes Bool
                        // constants to Int words before Cast runs, and
                        // the dynamic map keeps the true/false text.
                        let val = match &v.kind {
                            ExprKind::BoolLit(b) => HirExpr::with_type(
                                HirExprKind::Const(ConstValue::Str(if *b {
                                    "true".to_string()
                                } else {
                                    "false".to_string()
                                })),
                                builtin::STR,
                                expr.span,
                            ),
                            _ => self.lower_expr_typed(v, registry),
                        };
                        let val = match val.type_id
                            .and_then(|t| registry.get(t).map(|i| i.kind.clone()))
                        {
                            Some(TypeKind::Str) => val,
                            Some(TypeKind::Array { .. }) => {
                                let mut join = HirExpr::new(
                                    HirExprKind::MethodCall {
                                        receiver: Box::new(val),
                                        method: "join".to_string(),
                                        args: vec![HirExpr::with_type(
                                            HirExprKind::Const(ConstValue::Str(",".to_string())),
                                            builtin::STR,
                                            expr.span,
                                        )],
                                    },
                                    expr.span,
                                );
                                join.type_id = Some(builtin::STR);
                                join
                            }
                            _ => {
                                let mut cast = HirExpr::new(
                                    HirExprKind::Cast {
                                        value: Box::new(val),
                                        to_type: builtin::STR,
                                    },
                                    expr.span,
                                );
                                cast.type_id = Some(builtin::STR);
                                cast
                            }
                        };
                        (key, val)
                    })
                    .collect();
                let val_type = lowered
                    .iter()
                    .map(|(_, v)| v.clone())
                    .collect::<Vec<_>>();
                let map_type = registry.register_map(
                    builtin::STR,
                    self.common_array_elem_type(&val_type, registry),
                );
                self.object_literal_counter += 1;
                let map_name = format!("__obj{}", self.object_literal_counter);
                let span = expr.span;
                let mut seq: u32 = 0;
                let synth = |seq: &mut u32| {
                    let start = span.start.saturating_add(*seq);
                    *seq += 1;
                    doo_core::Span {
                        start,
                        end: start.saturating_add(1),
                    }
                };
                let new_call_span = synth(&mut seq);
                let new_call = HirExpr::new(
                    HirExprKind::MethodCall {
                        receiver: Box::new(HirExpr::new(
                            HirExprKind::Local {
                                name: doo_core::constants::STD_MAP_TYPE.to_string(),
                            },
                            new_call_span,
                        )),
                        method: "new".to_string(),
                        args: Vec::new(),
                    },
                    new_call_span,
                );
                let let_span = synth(&mut seq);
                let mut stmts = vec![HirStmt::new(
                    HirStmtKind::Let {
                        name: map_name.clone(),
                        type_id: Some(map_type),
                        value: new_call,
                        mutable: true,
                        ownership: crate::Ownership::Owned,
                    },
                    let_span,
                )];
                for (k, v) in lowered {
                    let set_span = synth(&mut seq);
                    // The object-literal value materializes as a Str
                    // (a join result, a wordlike cast) — an owning
                    // form that must be bound to a temp before `set`
                    // borrows it, or the argument temp's buffer leaks.
                    let v = if v.type_id == Some(builtin::STR)
                        && self.hir_str_is_heap(&v, registry)
                    {
                        let tmp_span = synth(&mut seq);
                        self.elem_temp(v, tmp_span, &mut stmts)
                    } else {
                        v
                    };
                    stmts.push(HirStmt::new(
                        HirStmtKind::Expr(HirExpr::new(
                            HirExprKind::MethodCall {
                                receiver: Box::new(HirExpr::new(
                                    HirExprKind::Local {
                                        name: map_name.clone(),
                                    },
                                    set_span,
                                )),
                                method: "set".to_string(),
                                args: vec![k, v],
                            },
                            set_span,
                        )),
                        set_span,
                    ));
                }
                let tail_span = synth(&mut seq);
                let tail = HirExpr::new(HirExprKind::Local { name: map_name }, tail_span);
                let mut out = HirExpr::new(
                    HirExprKind::Block {
                        stmts,
                        expr: Some(Box::new(tail)),
                    },
                    span,
                );
                out.type_id = Some(map_type);
                return out;
            }

            ExprKind::EnumVariant {
                enum_name,
                variant,
                payload,
            } => {
                // Check if this is actually a static method call on a struct
                // e.g., Database::Postgres() should be MethodCall, not EnumVariant
                let type_id = registry.lookup(enum_name);
                let is_struct = type_id
                    .and_then(|tid| registry.get(tid))
                    .map(|info| matches!(info.kind, TypeKind::Struct { .. }))
                    .unwrap_or(false);
                let _is_enum = type_id
                    .and_then(|tid| registry.get(tid))
                    .map(|info| matches!(info.kind, TypeKind::Enum { .. }))
                    .unwrap_or(false);

                if is_struct {
                    // Convert to MethodCall: Type::method(args) -> Type.method(args)
                    let receiver = HirExpr::with_type(
                        HirExprKind::Local {
                            name: enum_name.clone(),
                        },
                        type_id.unwrap(),
                        expr.span,
                    );
                    HirExprKind::MethodCall {
                        receiver: Box::new(receiver),
                        method: variant.clone(),
                        args: payload
                            .iter()
                            .map(|e| self.lower_expr_typed(e, registry))
                            .collect(),
                    }
                } else if self
                    .known_qualified_methods
                    .get(enum_name)
                    .map(|methods| methods.contains(variant))
                    .unwrap_or(false)
                    || self.known_functions.contains(variant)
                {
                    // Namespace-qualified function call: Array::Sum(args) -> Sum(args)
                    // or Type::method(args) -> method(args) for associated functions
                    // The parser treats Name::Name(args) as EnumVariant, but when
                    // the "variant" name matches a known function and the "enum_name"
                    // is not a real enum, this is a qualified call through a namespace
                    // import (e.g., `import std::Array` then `Array::Sum(...)`).
                    let func_expr = HirExpr::new(
                        HirExprKind::Global {
                            name: variant.clone(),
                        },
                        expr.span,
                    );
                    HirExprKind::Call {
                        func: Box::new(func_expr),
                        args: payload
                            .iter()
                            .map(|e| self.lower_expr_typed(e, registry))
                            .collect(),
                    }
                } else {
                    // It's a real enum variant
                    HirExprKind::EnumVariant {
                        enum_name: enum_name.clone(),
                        variant: variant.clone(),
                        payload: payload
                            .iter()
                            .map(|e| self.lower_expr_typed(e, registry))
                            .collect(),
                    }
                }
            }

            ExprKind::Range {
                start,
                end,
                inclusive,
            } => HirExprKind::Range {
                start: Box::new(self.lower_expr_typed(start, registry)),
                end: Box::new(self.lower_expr_typed(end, registry)),
                inclusive: *inclusive,
            },

            ExprKind::IfExpr {
                condition,
                then_branch,
                else_branch,
            } => HirExprKind::If {
                condition: Box::new(self.lower_expr_typed(condition, registry)),
                then_expr: Box::new(self.lower_expr_typed(then_branch, registry)),
                else_expr: else_branch
                    .as_ref()
                    .map(|e| Box::new(self.lower_expr_typed(e, registry))),
            },

            ExprKind::Block(stmts, final_expr) => HirExprKind::Block {
                stmts: stmts
                    .iter()
                    .map(|s| self.lower_stmt_typed(s, registry))
                    .collect(),
                expr: final_expr
                    .as_ref()
                    .map(|e| Box::new(self.lower_expr_typed(e, registry))),
            },

            ExprKind::Ok(values) => {
                let inner = if values.len() == 1 {
                    self.lower_expr_typed(&values[0], registry)
                } else {
                    HirExpr::new(
                        HirExprKind::Tuple(
                            values
                                .iter()
                                .map(|e| self.lower_expr_typed(e, registry))
                                .collect(),
                        ),
                        expr.span,
                    )
                };
                HirExprKind::Ok(Box::new(inner))
            }

            ExprKind::Err(inner) => {
                HirExprKind::Err(Box::new(self.lower_expr_typed(inner, registry)))
            }
            ExprKind::Try(inner) => {
                HirExprKind::Try(Box::new(self.lower_expr_typed(inner, registry)))
            }

            ExprKind::UnwrapOrPanic {
                expr: inner,
                message,
            } => HirExprKind::UnwrapOrPanic {
                expr: Box::new(self.lower_expr_typed(inner, registry)),
                message: Box::new(self.lower_expr_typed(message, registry)),
            },

            ExprKind::Closure {
                params,
                body,
                return_type,
                ..
            } => {
                // Save var_types before lowering closure body.
                // Closure-local variables (e.g., `let s = a + b;`) must NOT leak into
                // subsequent closures that reuse the same name (e.g., `(s) => s.len()`).
                // The body is its own scope; its params bind inside it.
                let saved_var_types = self.var_types.clone();
                self.push_scope();
                let hir_params: Vec<(String, Option<TypeId>)> = params
                    .iter()
                    .map(|(n, t)| {
                        (
                            self.define_binding(n),
                            t.as_ref().map(|tt| self.resolve_type_expr(tt, registry)),
                        )
                    })
                    .collect();
                let mut body_hir = self.lower_expr_typed(body, registry);
                self.pop_scope();
                // Restore var_types — closure-scoped bindings are discarded
                self.var_types = saved_var_types;
                if let Some(ret_type) = return_type {
                    body_hir.type_id = Some(self.resolve_type_expr(ret_type, registry));
                }
                // The owned-return contract, enforced for closure BODIES
                // exactly as the Return arm enforces it for functions: a
                // Str-typed closure body that materializes a non-heap
                // value (`() -> Str => "literal"`, a static binding) must
                // be wrapped as an owned heap buffer. Calls own their
                // results — every caller of a Str-returning closure frees
                // the result — so a rodata body handed back as-is was a
                // wild free / double free at the caller (rc=134 in the
                // memory-contracts trace).
                if body_hir.type_id == Some(builtin::STR)
                    && !self.hir_str_is_heap(&body_hir, registry)
                {
                    let span = body_hir.span;
                    body_hir = HirExpr::with_type(
                        HirExprKind::BinOp {
                            op: HirBinOp::Add,
                            lhs: Box::new(body_hir),
                            rhs: Box::new(HirExpr::with_type(
                                HirExprKind::Const(ConstValue::Str(String::new())),
                                builtin::STR,
                                span,
                            )),
                        },
                        builtin::STR,
                        span,
                    );
                }
                let closure_sig = FunctionSig {
                    params: hir_params
                        .iter()
                        .map(|(_, t)| t.unwrap_or(doo_core::types::builtin::ANY))
                        .collect::<Vec<_>>(),
                    return_type: body_hir
                        .type_id
                        .unwrap_or(doo_core::types::builtin::ANY),
                    error_type: None,
                    is_closure: true,
                };
                let closure_type_id = registry.register_function(closure_sig);
                // Early return: the closure's own type is its function
                // signature, so generic call inference can unify type
                // params against the declared return.
                return HirExpr::with_type(
                    HirExprKind::Closure {
                        params: hir_params,
                        body: Box::new(body_hir),
                    },
                    closure_type_id,
                    expr.span,
                );
            }

            ExprKind::Match { values, arms } => {
                let lowered_values: Vec<HirExpr> = values
                    .iter()
                    .map(|v| self.lower_expr_typed(v, registry))
                    .collect();
                let lowered_arms: Vec<HirMatchArm> = arms
                    .iter()
                    .map(|a| {
                        let mut pattern = self.lower_match_pattern_typed(&a.pattern, registry);
                        // Convert struct literal patterns to field-by-field comparisons
                        if let HirMatchPattern::Condition(ref cond_expr) = pattern {
                            if let HirExprKind::Struct { fields, .. } = &cond_expr.kind {
                                if let Some(matched_val) = lowered_values.first() {
                                    pattern = self.struct_pattern_to_condition(
                                        matched_val,
                                        fields,
                                        cond_expr.span,
                                    );
                                }
                            }
                        }
                        HirMatchArm {
                            pattern,
                            guard: a.guard.as_ref().map(|g| self.lower_expr_typed(g, registry)),
                            body: self.lower_expr_typed(&a.body, registry),
                            span: a.span,
                        }
                    })
                    .collect();
                HirExprKind::Match {
                    values: lowered_values,
                    arms: lowered_arms,
                }
            }

            ExprKind::Spread(inner) => {
                HirExprKind::Spread(Box::new(self.lower_expr_typed(inner, registry)))
            }

            // === Async & Concurrency ===
            ExprKind::Await(inner) => {
                HirExprKind::Await(Box::new(self.lower_expr_typed(inner, registry)))
            }
            ExprKind::GoSpawn { body } => HirExprKind::Spawn {
                body: Box::new(self.lower_expr_typed(body, registry)),
            },
            ExprKind::ScopeBlock { body } => HirExprKind::ScopeBlock {
                stmts: body
                    .iter()
                    .map(|s| self.lower_stmt_typed(s, registry))
                    .collect(),
            },

            ExprKind::StringInterpolation(parts) => {
                if parts.is_empty() {
                    HirExprKind::Const(ConstValue::Str(String::new()))
                } else {
                    let mut current = self.lower_string_part_typed(&parts[0], registry);
                    for part in &parts[1..] {
                        let next = self.lower_string_part_typed(part, registry);
                        current = HirExpr::new(
                            HirExprKind::BinOp {
                                op: HirBinOp::Add,
                                lhs: Box::new(current),
                                rhs: Box::new(next),
                            },
                            expr.span,
                        );
                        current.type_id = Some(builtin::STR);
                    }
                    current.kind
                }
            }

            ExprKind::Cast {
                expr: inner,
                target,
            } => {
                let inner_hir = self.lower_expr_typed(inner, registry);
                let target_type = self.resolve_type_expr(target, registry);
                HirExprKind::Cast {
                    value: Box::new(inner_hir),
                    to_type: target_type,
                }
            }

            ExprKind::Ternary { .. } => {
                self.errors.push(LowerError::new(
                    "Complex expression not yet lowered",
                    expr.span,
                ));
                HirExprKind::Const(ConstValue::Nil)
            }
        };

        let mut out = HirExpr::new(kind, expr.span);
        if let HirExprKind::Const(c) = &out.kind {
            out.type_id = Some(c.type_id());
        }

        match &mut out.kind {
            HirExprKind::Struct { name, .. } => {
                // A struct literal's type: its own name — downstream
                // ownership glue (coalesce fallback drops, method
                // dispatch) reads the expression's type.
                if let Some(tid) = registry.lookup(name) {
                    out.type_id = Some(tid);
                }
            }
            HirExprKind::Array(elements) => {
                // Get element type, handling Spread elements specially
                let elem_type = self.common_array_elem_type(elements, registry);
                out.type_id = Some(registry.register_array(elem_type));
            }
            HirExprKind::Map(entries) => {
                let keys: Vec<HirExpr> = entries.iter().map(|(k, _)| k.clone()).collect();
                let vals: Vec<HirExpr> = entries.iter().map(|(_, v)| v.clone()).collect();
                let key_type = self.common_type_or_any(&keys);
                let val_type = self.common_type_or_any(&vals);
                out.type_id = Some(registry.register_map(key_type, val_type));
            }
            HirExprKind::Tuple(elements) => {
                let element_types: Vec<TypeId> = elements
                    .iter()
                    .map(|e| e.type_id.unwrap_or(builtin::ANY))
                    .collect();
                out.type_id = Some(registry.register_tuple(element_types));
            }
            HirExprKind::Struct { name, .. } => {
                // ObjectLit is a dynamic map — use ANY to avoid
                // creating a self-referential TypeRef that hangs is_compatible
                out.type_id = Some(if ffi_names::is_object_lit(name) {
                    builtin::ANY
                } else {
                    registry
                        .lookup(name)
                        .unwrap_or_else(|| registry.declare_named(name))
                });
            }
            HirExprKind::EnumVariant { enum_name, .. } => {
                out.type_id = Some(
                    registry
                        .lookup(enum_name)
                        .unwrap_or_else(|| registry.declare_named(enum_name)),
                );
            }
            HirExprKind::Closure { params, body } => {
                let param_types: Vec<TypeId> = params
                    .iter()
                    .map(|(_, t)| t.unwrap_or(builtin::ANY))
                    .collect();
                let return_type = body.type_id.unwrap_or(builtin::ANY);
                out.type_id = Some(registry.register_function(FunctionSig {
                    params: param_types,
                    return_type: return_type,
                    error_type: None,
                    is_closure: true,
                }));
            }
            HirExprKind::MethodCall {
                receiver,
                method,
                args,
            } => {
                // Check if this is a module method call (e.g., JSON.parse, JSON.stringify)
                if let Some(return_type) =
                    self.infer_module_method_type(receiver, method, args, registry)
                {
                    out.type_id = Some(return_type);
                } else {
                    let receiver_type = receiver.type_id.unwrap_or(builtin::ANY);
                    if let Some(return_type) =
                        self.infer_method_call_type(receiver_type, method, args, registry)
                    {
                        out.type_id = Some(return_type);
                    }
                }
                // `Type::method(args)` on a declared type: the method's
                // declared return type types the result when nothing
                // else did (`let p = Point::new()`).
                if out.type_id.is_none() {
                    if let HirExprKind::Local { name } = &receiver.kind {
                        if !self.is_binding_name(name) {
                            let mangled = doo_core::constants::mangle_method(name, method);
                            if let Some(rt) = self.fn_return_types.get(&mangled).cloned() {
                                out.type_id = Some(self.resolve_type_expr(&rt, registry));
                            }
                        }
                    }
                }
            }
            HirExprKind::Cast { to_type, .. } => {
                out.type_id = Some(*to_type);
            }
            HirExprKind::UnaryOp { op, operand } => {
                // Infer type for unary operations (e.g., -7 should be Int)
                let operand_type = operand.type_id.unwrap_or(builtin::ANY);
                let op_kind = hir_unaryop_to_kind(*op);
                out.type_id = Some(infer_unaryop_result_type(op_kind, operand_type));
            }
            HirExprKind::BinOp { op, lhs, rhs } => {
                // Infer type for binary operations
                let lhs_type = lhs.type_id.unwrap_or(builtin::ANY);
                let rhs_type = rhs.type_id.unwrap_or(builtin::ANY);
                let op_kind = hir_binop_to_kind(*op);
                let mut inferred = infer_binop_result_type(op_kind, lhs_type, rhs_type);
                // NullCoalesce (??): unwrap Optional/Result from the inferred type
                if op_kind == BinOpKind::NullCoalesce {
                    inferred = unwrap_optional_type(registry, inferred);
                }
                out.type_id = Some(inferred);
            }
            HirExprKind::Field { object, field } => {
                // Infer field access type from struct type, resolving TypeRef chains
                if let Some(obj_type) = object.type_id {
                    let mut current_type = obj_type;
                    // Follow TypeRef chains (max 10 to prevent infinite loops)
                    for _ in 0..10 {
                        if let Some(info) = registry.get(current_type) {
                            match &info.kind {
                                TypeKind::Struct { def } => {
                                    let fields = &def.fields;
                                    if let Some(field_def) =
                                        fields.iter().find(|f| f.name.resolve() == field)
                                    {
                                        out.type_id = Some(field_def.type_id);
                                    }
                                    break;
                                }
                                TypeKind::TypeRef { name } => {
                                    if let Some(resolved) = registry.lookup(name.resolve()) {
                                        current_type = resolved;
                                    } else {
                                        break;
                                    }
                                }
                                _ => break,
                            }
                        } else {
                            break;
                        }
                    }
                }
            }
            _ => {}
        }

        out
    }

    /// A type with no unresolved component (no Any, no type
    /// parameter, and — for collections — concrete element types).
    pub(crate) fn type_is_concrete(tid: TypeId, registry: &TypeRegistry) -> bool {
        use doo_core::types::TypeKind;
        let Some(kind) = registry.get(tid).map(|i| i.kind.clone()) else {
            return false;
        };
        match kind {
            TypeKind::Any | TypeKind::TypeParam { .. } => false,
            // A struct is concrete only when every field is (a generic
            // struct without substitutions still has parameter fields).
            TypeKind::Struct { def } => def
                .fields
                .iter()
                .all(|f| Self::type_is_concrete(f.type_id, registry)),
            TypeKind::Array { element } | TypeKind::Set { element } => {
                Self::type_is_concrete(element, registry)
            }
            TypeKind::Optional { inner } => Self::type_is_concrete(inner, registry),
            TypeKind::Result { ok, err } => {
                Self::type_is_concrete(ok, registry) && Self::type_is_concrete(err, registry)
            }
            TypeKind::Map { key, value } => {
                Self::type_is_concrete(key, registry) && Self::type_is_concrete(value, registry)
            }
            _ => true,
        }
    }

    /// Lower a match expression to HIR.
    ///
    /// Desugars scrutinee-less matches to if/else chains, and OR patterns
    /// to duplicated arms.
    pub(crate) fn lower_match(&mut self, expr: &Expr) -> HirExpr {
        if let ExprKind::Match { values, arms } = &expr.kind {
            // Scrutinee-less match: `match { cond => body }`
            if values.is_empty() {
                let mut else_expr = HirExpr::new(HirExprKind::Const(ConstValue::Nil), expr.span);
                for arm in arms.iter().rev() {
                    if let Some(guard) = &arm.guard {
                        let cond = self.lower_expr(guard);
                        let body = self.lower_expr(&arm.body);
                        else_expr = HirExpr::new(
                            HirExprKind::If {
                                condition: Box::new(cond),
                                then_expr: Box::new(body),
                                else_expr: Some(Box::new(else_expr)),
                            },
                            expr.span,
                        );
                    } else {
                        // Wildcard arm `_ => body`
                        else_expr = self.lower_expr(&arm.body);
                    }
                }
                return else_expr;
            }

            // Standard match with scrutinees
            let hir_values: Vec<HirExpr> = values.iter().map(|v| self.lower_expr(v)).collect();
            let mut hir_arms = Vec::new();

            for arm in arms {
                let pattern = self.lower_match_pattern(&arm.pattern);
                let guard = arm.guard.as_ref().map(|g| self.lower_expr(g));
                let body = self.lower_expr(&arm.body);
                hir_arms.push(HirMatchArm {
                    pattern,
                    guard,
                    body,
                    span: arm.span,
                });
            }

            HirExpr::new(
                HirExprKind::Match {
                    values: hir_values,
                    arms: hir_arms,
                },
                expr.span,
            )
        } else {
            unreachable!("lower_match called on non-match expression")
        }
    }
}
