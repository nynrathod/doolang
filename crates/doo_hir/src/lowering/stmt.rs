//! Statement lowering and desugaring.

use super::Lower;
use crate::types::*;
use doo_core::constants::ffi_names;
use doo_core::types::{builtin, TypeId, TypeKind, TypeRegistry};
use doo_frontend::ast::{self, ElseBranch, ExprKind, IncDecOp, PatternKind, Stmt, StmtKind};

impl Lower {
    /// Print one value. Non-Str values convert through a runtime cast
    /// whose result is a fresh heap buffer (doo_int_to_str & friends):
    /// bind it to an `$own` temporary so DropInserter's hoist-temp
    /// release frees it at the end of the print statement — Rust's
    /// temporary lifetime. Str values print directly (no binding, no
    /// allocation).
    pub(crate) fn push_print_call(
        &mut self,
        calls: &mut Vec<HirStmt>,
        arg: HirExpr,
        span: doo_core::Span,
    ) {
        let print_arg = if arg.type_id == Some(builtin::STR) {
            arg
        } else {
            let casted = HirExpr::with_type(
                HirExprKind::Cast {
                    value: Box::new(arg),
                    to_type: builtin::STR,
                },
                builtin::STR,
                span,
            );
            self.hoist_counter += 1;
            let name = format!("$own{}", self.hoist_counter);
            calls.push(HirStmt::new(
                HirStmtKind::Let {
                    name: name.clone(),
                    type_id: Some(builtin::STR),
                    value: casted,
                    mutable: true,
                    ownership: crate::types::Ownership::Owned,
                },
                span,
            ));
            HirExpr::with_type(HirExprKind::Local { name }, builtin::STR, span)
        };
        calls.push(runtime_call(ffi_names::DOO_PRINT_STR, vec![print_arg], span));
    }
}


fn runtime_call(name: &str, args: Vec<HirExpr>, span: doo_core::Span) -> HirStmt {
    HirStmt::new(
        HirStmtKind::Expr(HirExpr::new(
            HirExprKind::Call {
                func: Box::new(HirExpr::new(
                    HirExprKind::Global {
                        name: name.to_string(),
                    },
                    span,
                )),
                args,
            },
            span,
        )),
        span,
    )
}

impl Lower {
    pub(crate) fn lower_stmt(&mut self, stmt: &Stmt) -> HirStmt {
        let kind = match &stmt.kind {
            StmtKind::Let {
                mutable,
                pattern,
                type_ann: _,
                value,
            } => {
                // Check if this is a tuple pattern - if so, use TupleLet
                if let PatternKind::Tuple(patterns) = &pattern.kind {
                    let names: Vec<String> = patterns
                        .iter()
                        .map(|p| self.define_binding(&self.pattern_to_name(p)))
                        .collect();
                    let type_ids: Vec<Option<TypeId>> = vec![None; names.len()];
                    HirStmtKind::TupleLet {
                        names,
                        type_ids,
                        value: self.lower_expr(value),
                        mutable: *mutable,
                    }
                } else {
                    let ast_name = self.pattern_to_name(pattern);
                    let name = self.define_binding(&ast_name);
                    HirStmtKind::Let {
                        name,
                        type_id: None,
                        value: self.lower_expr(value),
                        mutable: *mutable,
                        ownership: Ownership::Owned,
                    }
                }
            }

            StmtKind::Assign { target, value } => {
                let target_expr = self.pattern_to_expr(target);
                HirStmtKind::Assign {
                    target: target_expr,
                    value: self.lower_expr(value),
                }
            }

            // === Desugaring: Compound Assignment ===
            // `x += 1` → `x = x + 1`
            StmtKind::CompoundAssign { target, op, value } => {
                let target_expr = self.pattern_to_expr(target);
                let target_read = self.pattern_to_expr(target);
                let hir_op = self.compound_op_to_binop(*op);

                let binop_expr = HirExpr::new(
                    HirExprKind::BinOp {
                        op: hir_op,
                        lhs: Box::new(target_read),
                        rhs: Box::new(self.lower_expr(value)),
                    },
                    stmt.span,
                );

                HirStmtKind::Assign {
                    target: target_expr,
                    value: binop_expr,
                }
            }

            // === Desugaring: Increment/Decrement ===
            // `x++` → `x = x + 1`
            // `x--` → `x = x - 1`
            StmtKind::IncDec { variable, op } => {
                let target = HirExpr::new(
                    HirExprKind::Local {
                        name: variable.clone(),
                    },
                    stmt.span,
                );
                let target_read = HirExpr::new(
                    HirExprKind::Local {
                        name: variable.clone(),
                    },
                    stmt.span,
                );
                let one = HirExpr::new(HirExprKind::Const(ConstValue::Int(1)), stmt.span);
                let hir_op = match op {
                    IncDecOp::Inc => HirBinOp::Add,
                    IncDecOp::Dec => HirBinOp::Sub,
                };

                let binop_expr = HirExpr::new(
                    HirExprKind::BinOp {
                        op: hir_op,
                        lhs: Box::new(target_read),
                        rhs: Box::new(one),
                    },
                    stmt.span,
                );

                HirStmtKind::Assign {
                    target,
                    value: binop_expr,
                }
            }

            StmtKind::Expr(expr) => HirStmtKind::Expr(self.lower_expr(expr)),

            StmtKind::Return(values) => {
                HirStmtKind::Return(values.iter().map(|e| self.lower_expr(e)).collect())
            }

            StmtKind::Break => HirStmtKind::Break,
            StmtKind::Continue => HirStmtKind::Continue,

            StmtKind::If {
                condition,
                then_block,
                else_branch,
            } => {
                // Each branch is its own scope.
                self.push_scope();
                let then_stmts = then_block.iter().map(|s| self.lower_stmt(s)).collect();
                self.pop_scope();
                let else_stmts = else_branch.as_ref().map(|eb| match eb {
                    ElseBranch::Block(stmts) => {
                        self.push_scope();
                        let lowered = stmts.iter().map(|s| self.lower_stmt(s)).collect();
                        self.pop_scope();
                        lowered
                    }
                    ElseBranch::ElseIf(if_stmt) => {
                        vec![self.lower_stmt(if_stmt)]
                    }
                });

                HirStmtKind::If {
                    condition: self.lower_expr(condition),
                    then_block: then_stmts,
                    else_block: else_stmts,
                }
            }

            // === Desugaring: For Loop ===
            // Three cases:
            // 1. `for i in start..end` → range-based index loop
            // 2. `for x in array` → index-based array iteration
            // 3. `for i, x in array` → index + element iteration
            // 4. `for { ... }` → infinite loop
            StmtKind::For {
                pattern,
                iterable,
                body,
            } => self.lower_for_loop(pattern, iterable.as_ref(), body, stmt.span),

            StmtKind::Block(stmts) => {
                // Lower block as expression statement — in its own scope,
                // so bindings inside shadow and disappear at the end.
                self.push_scope();
                let lowered: Vec<_> = stmts.iter().map(|s| self.lower_stmt(s)).collect();
                self.pop_scope();
                // Always wrap in Block to preserve scope boundaries
                HirStmtKind::Expr(HirExpr::new(
                    HirExprKind::Block {
                        stmts: lowered,
                        expr: None,
                    },
                    stmt.span,
                ))
            }

            StmtKind::Print(exprs) => {
                // `print` is surface syntax (like Rust's `println!`).
                // Desugar to Tier A runtime calls from ffi_names — not a codegen builtin.
                let mut calls = Vec::new();
                // print(a, b) renders "a b" — one space between values.
                let mut first_value = true;

                for e in exprs {
                    if !first_value {
                        calls.push(runtime_call(
                            ffi_names::DOO_PRINT_STR,
                            vec![HirExpr::new(
                                HirExprKind::Const(ConstValue::Str(" ".to_string())),
                                stmt.span,
                            )],
                            stmt.span,
                        ));
                    }
                    first_value = false;
                    if let ExprKind::StringInterpolation(parts) = &e.kind {
                        for part in parts {
                            let lowered = self.lower_string_part(part);
                            let casted = HirExpr::new(
                                HirExprKind::Cast {
                                    value: Box::new(lowered),
                                    to_type: builtin::STR,
                                },
                                stmt.span,
                            );
                            calls.push(runtime_call(
                                ffi_names::DOO_PRINT_STR,
                                vec![casted],
                                stmt.span,
                            ));
                        }
                    } else {
                        let lowered = self.lower_expr(e);
                        let casted = HirExpr::new(
                            HirExprKind::Cast {
                                value: Box::new(lowered),
                                to_type: builtin::STR,
                            },
                            stmt.span,
                        );
                        calls.push(runtime_call(
                            ffi_names::DOO_PRINT_STR,
                            vec![casted],
                            stmt.span,
                        ));
                    }
                }

                calls.push(runtime_call(ffi_names::DOO_PRINTLN, vec![], stmt.span));

                HirStmtKind::Expr(HirExpr::new(
                    HirExprKind::Block {
                        stmts: calls,
                        expr: None,
                    },
                    stmt.span,
                ))
            }

            StmtKind::ElementAssign {
                array,
                index,
                value,
            } => {
                // array[idx] = value → __array_set(array, idx, value)
                // For now, lower as method call
                HirStmtKind::Expr(HirExpr::new(
                    HirExprKind::MethodCall {
                        receiver: Box::new(self.lower_expr(array)),
                        method: "__set".to_string(),
                        args: vec![self.lower_expr(index), self.lower_expr(value)],
                    },
                    stmt.span,
                ))
            }

            StmtKind::FieldAssign {
                object,
                field,
                value,
            } => {
                // obj.field = value → direct assignment
                let target = HirExpr::new(
                    HirExprKind::Field {
                        object: Box::new(self.lower_expr(object)),
                        field: field.clone(),
                    },
                    stmt.span,
                );
                HirStmtKind::Assign {
                    target,
                    value: self.lower_expr(value),
                }
            }

            StmtKind::ManualErrorExtract {
                expr,
                ok_pattern,
                error_var,
            } => {
                let ok_names = self
                    .pattern_to_names(ok_pattern)
                    .into_iter()
                    .map(|n| self.define_binding(&n))
                    .collect::<Vec<_>>();
                let error_name = self.define_binding(error_var);
                HirStmtKind::ManualErrorExtract {
                    ok_names,
                    error_name,
                    expr: self.lower_expr(expr),
                }
            }

            // Local struct/enum declarations: hoist to top-level items, emit no-op in body
            StmtKind::StructDecl(s) => {
                let hir_struct = self.lower_struct(s);
                self.hoisted_items.push(HirItem::Struct(hir_struct));
                HirStmtKind::Expr(HirExpr::new(HirExprKind::Const(ConstValue::Nil), stmt.span))
            }
            StmtKind::EnumDecl(e) => {
                let hir_enum = self.lower_enum(e);
                self.hoisted_items.push(HirItem::Enum(hir_enum));
                HirStmtKind::Expr(HirExpr::new(HirExprKind::Const(ConstValue::Nil), stmt.span))
            }
        };

        HirStmt::new(kind, stmt.span)
    }

    pub(crate) fn lower_stmt_typed(&mut self, stmt: &Stmt, registry: &mut TypeRegistry) -> HirStmt {
        // Owned expression-temporary call arguments are hoisted into
        // fresh bindings FIRST (the general caller-side ownership
        // fix): the hoisted lets lower through the normal path, so
        // the existing drop machinery owns the temporaries. Heap-Str
        // temporaries additionally get an explicit Mem.Free right
        // after the statement (statement-end temp lifetime — Rust's
        // rule).
        let stmts_in = self.hoist_owned_temps(stmt, registry);
        if stmts_in.len() > 1 {
            // The hoisted lets lower through the normal path; the
            // DropInserter releases them (last use / scope exit /
            // early return), with heap-Str temps freed through its
            // provenance-aware Mem.Free. No duplicate release here.
            let mut lowered_stmts: Vec<HirStmt> = Vec::new();
            for s in &stmts_in[..stmts_in.len() - 1] {
                lowered_stmts.push(self.lower_stmt_typed(s, registry));
            }
            lowered_stmts.push(self.lower_stmt_typed(&stmts_in[stmts_in.len() - 1], registry));
            return HirStmt::new(
                HirStmtKind::Expr(HirExpr::new(
                    HirExprKind::Block {
                        stmts: lowered_stmts,
                        expr: None,
                    },
                    doo_core::Span::dummy(),
                )),
                doo_core::Span::dummy(),
            );
        }
        let stmt = &stmts_in[0];
        let kind = match &stmt.kind {
            StmtKind::Let {
                mutable,
                pattern,
                type_ann,
                value,
            } => {
                // Check if this is a tuple pattern
                if let PatternKind::Tuple(patterns) = &pattern.kind {
                    let names: Vec<String> = patterns
                        .iter()
                        .map(|p| self.define_binding(&self.pattern_to_name(p)))
                        .collect();
                    let value_hir = self.lower_expr_typed(value, registry);

                    // Try to get element types from the value's tuple type
                    let mut type_ids: Vec<Option<TypeId>> = vec![None; names.len()];
                    if let Some(val_type_id) = value_hir.type_id {
                        if let Some(info) = registry.get(val_type_id) {
                            if let TypeKind::Tuple { elements } = &info.kind {
                                for (i, elem_type) in elements.iter().enumerate() {
                                    if i < type_ids.len() {
                                        type_ids[i] = Some(*elem_type);
                                        // Track each element's type
                                        self.var_types.insert(names[i].clone(), *elem_type);
                                    }
                                }
                            }
                        }
                    }

                    HirStmtKind::TupleLet {
                        names,
                        type_ids,
                        value: value_hir,
                        mutable: *mutable,
                    }
                } else {
                    // `{}` / `#{}` without context cannot infer the
                    // element types — an actionable error beats a
                    // silently untyped Map<Any, Any> / Set<Any>.
                    if type_ann.is_none() {
                        match &value.kind {
                            ExprKind::MapLit(entries) if entries.is_empty() => {
                                self.emit_error(
                                    "empty `{}` needs the key and value types — write `let name: {Key, Value} = {}`",
                                    stmt.span,
                                );
                            }
                            ExprKind::SetLit(elements) if elements.is_empty() => {
                                self.emit_error(
                                    "empty `#{}` needs the element type — write `let name: #{T} = #{}`",
                                    stmt.span,
                                );
                            }
                            _ => {}
                        }
                    }
                    // Hygienic binding: a rebinding of an already-bound
                    // name gets a unique HIR name (MIR locals are
                    // function-wide by name).
                    let ast_name = self.pattern_to_name(pattern);
                    // An ever-reassigned Str binding must be uniformly
                    // heap: a static literal initializer gets one owned
                    // clone, so every later release of the binding is a
                    // heap free (reassignment releases, the scope-end
                    // free) — never a rodata free.
                    let heapified_init;
                    let value = if self.reassigned_str_bindings.contains(&ast_name)
                        && matches!(&value.kind, ast::ExprKind::StrLit(_))
                    {
                        heapified_init = Self::heapify_static_str(value.clone());
                        &heapified_init
                    } else {
                        value
                    };
                    let name = self.define_binding(&ast_name);
                    // Binding mutability drives the mutating-method
                    // rule (audit §10).
                    self.binding_muts.insert(name.clone(), *mutable);
                    let value_hir = self.lower_expr_typed(value, registry);
                    let annotated_type_id = type_ann
                        .as_ref()
                        .map(|t| self.resolve_type_expr(t, registry));
                    // A bare generic annotation (`let a: Array = [1,2]`)
                    // is satisfied by the value's SPECIALIZATION — but
                    // the binding must carry the concrete type, not the
                    // unspecialized template. The drop glue resolves
                    // through the binding's type: a template-typed
                    // binding looks up the un-suffixed `_method_Array_drop`
                    // (which never exists — only `__Int`/`__Any`
                    // specializations are emitted) and silently lowers
                    // to a no-op drop, leaking the buffer and elements.
                    // The value's concrete form is either the matching
                    // generic-struct SPECIALIZATION (`Array__Int`) or
                    // the value-kind collection itself
                    // (`TypeKind::Array { Int }` — the literal's kind).
                    let inferred_type_id = match (annotated_type_id, value_hir.type_id) {
                        (Some(ann), Some(val_tid)) => {
                            let ann_is_template = registry.struct_type_args(ann).is_none()
                                && registry
                                    .generic_struct_params(ann)
                                    .is_some_and(|ps| !ps.is_empty());
                            let adopt_specialization = ann_is_template
                                && (registry
                                    .struct_type_args(val_tid)
                                    .is_some_and(|(origin, _)| {
                                        registry.display_name(ann) == origin
                                    })
                                    || {
                                        let val_kind =
                                            registry.get(val_tid).map(|i| i.kind.clone());
                                        matches!(
                                            (val_kind, registry.display_name(ann).as_str()),
                                            (Some(TypeKind::Array { .. }), "Array")
                                                | (Some(TypeKind::Map { .. }), "Map")
                                                | (Some(TypeKind::Set { .. }), "Set")
                                        )
                                    });
                            if adopt_specialization {
                                Some(val_tid)
                            } else {
                                Some(ann)
                            }
                        }
                        (Some(ann), None) => Some(ann),
                        (None, v) => v,
                    };
                    // Str provenance registry: record heap-initialized
                    // Str bindings so `return s`/`??`/`Some(s)` sites can
                    // pass the buffer through instead of cloning (the
                    // clone's original has no other owner and leaks).
                    // Must mirror the ownership analysis's
                    // heap_str_bindings — both read the same initializer.
                    if inferred_type_id == Some(builtin::STR)
                        && self.hir_str_is_heap(&value_hir, registry)
                    {
                        self.str_binding_heap.insert(name.clone(), true);
                    }
                    // NOTE: Do NOT overwrite value_hir.type_id with annotated type.
                    // The value expression must keep its original type so the type checker
                    // can compare it against the annotation and detect mismatches.
                    // The Let statement's own type_id field carries the annotation.
                    // Track variable type for later lookups
                    if let Some(tid) = inferred_type_id {
                        self.var_types.insert(name.clone(), tid);
                    }

                    // Track JSON.stringify sources for later JSON.parse type inference
                    // If the value is JSON.stringify(x), remember that this variable contains JSON of type x
                    if let Some(stringify_arg_type) = self.extract_stringify_arg_type(&value_hir) {
                        self.json_stringify_sources
                            .insert(name.clone(), stringify_arg_type);
                    }

                    // Compiler-inferred borrowing: a `let` whose value is
                    // a borrowed view of a collection (`a[i]`, `m[k]`,
                    // `a.first() ?? d`, a loop element) does NOT own its
                    // value when the element type owns heap storage. The
                    // binding becomes a read-only view: it is never
                    // dropped, and the borrow checker (borrow_check.rs)
                    // proves the viewed storage is not mutated or moved
                    // while the view lives. Copy element types copy
                    // bitwise and borrow nothing.
                    let mut ownership = Ownership::Owned;
                    if let Some(srcs) = self.borrow_sources_of(&value_hir, registry) {
                        let owns_heap = inferred_type_id
                            .map(|t| !crate::lowering::is_copy_type(t, registry))
                            .unwrap_or(true);
                        if owns_heap {
                            // A hoisted `$own` temp is compiler-made;
                            // if it holds a view the hoister's own
                            // rule (or the borrow checker's `??` rule)
                            // reports it — not this diagnostic.
                            if *mutable && !name.starts_with("$own") {
                                self.emit_error(
                                    format!("cannot make a borrowed view mutable: `let mut {name}` would bind a view of a collection's storage as mutable; bind an explicit `.clone()` for an owned, mutable copy"),
                                    stmt.span,
                                );
                            } else {
                                self.borrowed_bindings.insert(name.clone(), srcs);
                                ownership = Ownership::Borrowed { mutable: false };
                            }
                        }
                    }

                    HirStmtKind::Let {
                        name,
                        type_id: inferred_type_id,
                        value: value_hir,
                        mutable: *mutable,
                        ownership,
                    }
                }
            }

            StmtKind::Assign { target, value } => {
                // A for-in loop borrows its iterable read-only — a
                // whole-value reassignment inside the body is a
                // mutation of the borrowed value.
                if let PatternKind::Ident(name) = &target.kind {
                    let hir_name = self.resolve_name(name);
                    if self.iterated_bindings.contains(&hir_name) {
                        self.emit_error(
                            format!(
                                "cannot assign to `{}` while iterating it — the loop borrows it read-only",
                                name
                            ),
                            stmt.span,
                        );
                    }
                }
                let target_expr = self.pattern_to_expr(target);
                let mut value_hir = self.lower_expr_typed(value, registry);
                // Uniform heap provenance for Str assignments: a
                // heap-classified Str binding (heap initializer, or
                // ever-reassigned and thus uniformly heapified) must
                // never be handed a value it does not OWN:
                //   - a static literal / static binding (rodata) —
                //     the binding's later heap free would free rodata;
                //   - an unknown mixed form — unclassifiable.
                // Those become one owned clone on store. A FRESH
                // heap rhs (concat, a Str-returning call, a runtime
                // primitive→Str cast) and a heap binding rhs pass
                // through: the fresh buffer has no other owner, and a
                // moved binding's drop is suppressed by the ownership
                // analysis (assign-value consumes).
                if let PatternKind::Ident(tname) = &target.kind {
                    let hir_target = self.resolve_name(tname);
                    let target_is_str = self
                        .var_types
                        .get(&hir_target)
                        .map(|t| *t == builtin::STR)
                        .unwrap_or(false);
                    let target_heap = self
                        .str_binding_heap
                        .get(&hir_target)
                        .copied()
                        .unwrap_or(false)
                        || self.reassigned_str_bindings.contains(tname);
                    if target_is_str
                        && target_heap
                        && !self.hir_str_assign_is_owned(&value_hir, registry)
                    {
                        let span = value_hir.span;
                        value_hir = HirExpr::with_type(
                            HirExprKind::BinOp {
                                op: HirBinOp::Add,
                                lhs: Box::new(value_hir),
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
                }
                HirStmtKind::Assign {
                    target: target_expr,
                    value: value_hir,
                }
            }

            StmtKind::CompoundAssign { target, op, value } => {
                let target_expr = self.pattern_to_expr(target);
                let target_read = self.pattern_to_expr(target);
                let hir_op = self.compound_op_to_binop(*op);

                let binop_expr = HirExpr::new(
                    HirExprKind::BinOp {
                        op: hir_op,
                        lhs: Box::new(target_read),
                        rhs: Box::new(self.lower_expr_typed(value, registry)),
                    },
                    stmt.span,
                );

                HirStmtKind::Assign {
                    target: target_expr,
                    value: binop_expr,
                }
            }

            StmtKind::IncDec { variable, op } => {
                let target = HirExpr::new(
                    HirExprKind::Local {
                        name: variable.clone(),
                    },
                    stmt.span,
                );
                let target_read = HirExpr::new(
                    HirExprKind::Local {
                        name: variable.clone(),
                    },
                    stmt.span,
                );
                let one = HirExpr::with_type(
                    HirExprKind::Const(ConstValue::Int(1)),
                    builtin::INT,
                    stmt.span,
                );
                let hir_op = match op {
                    IncDecOp::Inc => HirBinOp::Add,
                    IncDecOp::Dec => HirBinOp::Sub,
                };

                let binop_expr = HirExpr::new(
                    HirExprKind::BinOp {
                        op: hir_op,
                        lhs: Box::new(target_read),
                        rhs: Box::new(one),
                    },
                    stmt.span,
                );

                HirStmtKind::Assign {
                    target,
                    value: binop_expr,
                }
            }

            StmtKind::Expr(expr) => {
                let lowered = self.lower_expr_typed(expr, registry);
                // A DISCARDED call result that owns heap must bind and
                // release: `m.remove(i);` returns Optional<Str> whose
                // payload was TAKEN out of the entry — an unbound
                // temp's drop never runs and the payload leaks. Bind
                // it to a `$own` temp inside a hoist block so the
                // DropInserter releases it at the statement's end.
                let owned_kind = lowered.type_id.is_some_and(|t| {
                    matches!(
                        registry.get(t).map(|i| i.kind.clone()),
                        Some(TypeKind::Optional { .. })
                            | Some(TypeKind::Struct { .. })
                            | Some(TypeKind::Array { .. })
                            | Some(TypeKind::Map { .. })
                            | Some(TypeKind::Set { .. })
                    )
                }) || (lowered.type_id == Some(builtin::STR)
                    && self.str_expr_is_heap(expr));
                if matches!(
                    &lowered.kind,
                    HirExprKind::Call { .. } | HirExprKind::MethodCall { .. }
                ) && owned_kind
                {
                    self.hoist_counter += 1;
                    let name = format!("$own{}", self.hoist_counter);
                    HirStmtKind::Expr(HirExpr::new(
                        HirExprKind::Block {
                            stmts: vec![HirStmt::new(
                                HirStmtKind::Let {
                                    name,
                                    type_id: lowered.type_id,
                                    value: lowered,
                                    mutable: true,
                                    ownership: crate::types::Ownership::Owned,
                                },
                                stmt.span,
                            )],
                            expr: None,
                        },
                        stmt.span,
                    ))
                } else {
                    HirStmtKind::Expr(lowered)
                }
            }

            StmtKind::Return(values) => {
                // The owned-return contract for Str-returning
                // functions: callers assume every returned string is
                // heap-owned. A static/unknown-provenance return is
                // heap-ified by concat with "" (a fresh clone); heap
                // returns pass through untouched. The decision is made
                // on the LOWERED value — the AST-level provenance
                // probe cannot see through calls (every call was
                // "static"), so `return f()` / `return local` cloned
                // and leaked the original buffer.
                let lowered: Vec<HirExpr> = values
                    .iter()
                    .map(|e| self.lower_expr_typed(e, registry))
                    .collect();
                HirStmtKind::Return(
                    lowered
                        .into_iter()
                        .map(|l| {
                            if !self.current_fn_returns_str
                                || l.type_id != Some(builtin::STR)
                                || self.hir_str_is_heap(&l, registry)
                            {
                                return l;
                            }
                            let span = l.span;
                            HirExpr::with_type(
                                HirExprKind::BinOp {
                                    op: HirBinOp::Add,
                                    lhs: Box::new(l),
                                    rhs: Box::new(HirExpr::with_type(
                                        HirExprKind::Const(ConstValue::Str(String::new())),
                                        builtin::STR,
                                        span,
                                    )),
                                },
                                builtin::STR,
                                span,
                            )
                        })
                        .collect(),
                )
            }

            StmtKind::Break => HirStmtKind::Break,
            StmtKind::Continue => HirStmtKind::Continue,

            StmtKind::If {
                condition,
                then_block,
                else_branch,
            } => {
                // Each branch is its own scope.
                self.push_scope();
                let then_stmts = then_block
                    .iter()
                    .map(|s| self.lower_stmt_typed(s, registry))
                    .collect();
                self.pop_scope();
                let else_stmts = else_branch.as_ref().map(|eb| match eb {
                    ElseBranch::Block(stmts) => {
                        self.push_scope();
                        let lowered = stmts
                            .iter()
                            .map(|s| self.lower_stmt_typed(s, registry))
                            .collect();
                        self.pop_scope();
                        lowered
                    }
                    ElseBranch::ElseIf(if_stmt) => vec![self.lower_stmt_typed(if_stmt, registry)],
                });

                HirStmtKind::If {
                    condition: self.lower_expr_typed(condition, registry),
                    then_block: then_stmts,
                    else_block: else_stmts,
                }
            }

            StmtKind::For {
                pattern,
                iterable,
                body,
            } => {
                // The loop borrows the iterable read-only for the
                // body's duration: a Var iterable joins the
                // iterated-bindings set so the mutation rule fires
                // on mutating calls/assignments inside (audit §10).
                let iterated_var = match &iterable.as_ref().map(|e| &e.kind) {
                    Some(ExprKind::Ident(name)) => Some(self.resolve_name(name)),
                    _ => None,
                };
                if let Some(n) = &iterated_var {
                    self.iterated_bindings.push(n.clone());
                }
                let result =
                    self.lower_for_loop_typed(pattern, iterable.as_ref(), body, stmt.span, registry);
                if iterated_var.is_some() {
                    self.iterated_bindings.pop();
                }
                result
            }

            StmtKind::Block(stmts) => {
                // The block is its own scope: bindings inside shadow and
                // disappear at the end.
                self.push_scope();
                let lowered: Vec<_> = stmts
                    .iter()
                    .map(|s| self.lower_stmt_typed(s, registry))
                    .collect();
                self.pop_scope();
                // Always wrap in Block to preserve scope boundaries
                HirStmtKind::Expr(HirExpr::new(
                    HirExprKind::Block {
                        stmts: lowered,
                        expr: None,
                    },
                    stmt.span,
                ))
            }

            StmtKind::Print(exprs) => {
                doo_core::doo_debug!(
                    "hir-lower",
                    "desugaring print ({} value(s)) to {} / {}",
                    exprs.len(),
                    ffi_names::DOO_PRINT_STR,
                    ffi_names::DOO_PRINTLN
                );

                let mut calls = Vec::new();
                // print(a, b) renders "a b" — one space between values
                // (println! with multiple arguments in Rust).
                let mut first_value = true;
                for e in exprs {
                    if !first_value {
                        calls.push(runtime_call(
                            ffi_names::DOO_PRINT_STR,
                            vec![HirExpr::with_type(
                                HirExprKind::Const(ConstValue::Str(" ".to_string())),
                                builtin::STR,
                                stmt.span,
                            )],
                            stmt.span,
                        ));
                    }
                    first_value = false;
                    if let ExprKind::StringInterpolation(parts) = &e.kind {
                        for part in parts {
                            let arg = match part {
                                ast::StringPart::Literal(s) => HirExpr::with_type(
                                    HirExprKind::Const(ConstValue::Str(s.clone())),
                                    builtin::STR,
                                    stmt.span,
                                ),
                                ast::StringPart::Expr(expr) => {
                                    self.lower_expr_typed(expr, registry)
                                }
                            };
                            self.push_print_call(&mut calls, arg, stmt.span);
                        }
                    } else {
                        let lowered = self.lower_expr_typed(e, registry);
                        self.push_print_call(&mut calls, lowered, stmt.span);
                    }
                }
                calls.push(runtime_call(ffi_names::DOO_PRINTLN, vec![], stmt.span));
                HirStmtKind::Expr(HirExpr::new(
                    HirExprKind::Block {
                        stmts: calls,
                        expr: None,
                    },
                    stmt.span,
                ))
            }

            StmtKind::ElementAssign {
                array,
                index,
                value,
            } => HirStmtKind::Expr(HirExpr::new(
                HirExprKind::MethodCall {
                    receiver: Box::new(self.lower_expr_typed(array, registry)),
                    method: "__set".to_string(),
                    args: vec![
                        self.lower_expr_typed(index, registry),
                        self.lower_expr_typed(value, registry),
                    ],
                },
                stmt.span,
            )),

            StmtKind::FieldAssign {
                object,
                field,
                value,
            } => {
                let target = HirExpr::new(
                    HirExprKind::Field {
                        object: Box::new(self.lower_expr_typed(object, registry)),
                        field: field.clone(),
                    },
                    stmt.span,
                );
                HirStmtKind::Assign {
                    target,
                    value: self.lower_expr_typed(value, registry),
                }
            }

            StmtKind::ManualErrorExtract {
                expr,
                ok_pattern,
                error_var,
            } => {
                let ok_names = self
                    .pattern_to_names(ok_pattern)
                    .into_iter()
                    .map(|n| self.define_binding(&n))
                    .collect::<Vec<_>>();
                let error_name = self.define_binding(error_var);
                HirStmtKind::ManualErrorExtract {
                    ok_names,
                    error_name,
                    expr: self.lower_expr_typed(expr, registry),
                }
            }

            // Local struct/enum declarations: hoist to top-level items, emit no-op in body
            StmtKind::StructDecl(s) => {
                let hir_struct = self.lower_struct_typed(s, registry);
                self.hoisted_items.push(HirItem::Struct(hir_struct));
                HirStmtKind::Expr(HirExpr::new(HirExprKind::Const(ConstValue::Nil), stmt.span))
            }
            StmtKind::EnumDecl(e) => {
                let hir_enum = self.lower_enum_typed(e, registry);
                self.hoisted_items.push(HirItem::Enum(hir_enum));
                HirStmtKind::Expr(HirExpr::new(HirExprKind::Const(ConstValue::Nil), stmt.span))
            }
        };

        HirStmt::new(kind, stmt.span)
    }
}
