//! Compile-time borrow checking for compiler-inferred borrows.
//!
//! Doo has no reference syntax. A collection read that would alias
//! owned storage (`a[i]`, `m[k]`, `a.first() ?? d`, a loop element)
//! is inferred as a BORROWED VIEW of its source binding: the view is
//! never dropped, and this pass proves, per function, that
//!
//!   1. the viewed storage is not mutated (mut-`self` method, index
//!      or field store, whole-value reassignment) while the view is
//!      live — live meaning from the view's `let` to its last use,
//!      where a use inside a loop body keeps it live to the loop's
//!      end (the body may run again);
//!   2. the view never ESCAPES into an owning position — a `return`,
//!      a struct/collection literal element, `Some(x)`, or a store
//!      into an already-owned binding — because that owner's drop
//!      would free storage the collection still owns;
//!   3. within one statement, no mutation of a collection follows a
//!      borrow of it (argument evaluation order);
//!   4. `borrowed ?? fallback` only falls back to something that is
//!      not newly owned (a binding or a Copy value): a fresh owned
//!      fallback could not be released by a view that never drops.
//!
//! Violations are compile errors. Users write `.clone()` where they
//! need an owned copy; nothing is cloned implicitly.

use super::{type_name_of, Lower};
use crate::types::*;
use doo_core::types::TypeRegistry;

/// A use of a binding in a mutating position.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum UseKind {
    Read,
    Mutate,
}

struct Event {
    /// Binding used.
    name: String,
    kind: UseKind,
    span: doo_core::Span,
}

struct BorrowError {
    message: String,
    span: doo_core::Span,
}

pub(crate) struct BorrowCheck {
    pub errors: Vec<(String, doo_core::Span)>,
}

struct Collector<'a> {
    lower: &'a Lower,
    registry: &'a TypeRegistry,
    events: Vec<Event>,
    /// (binding, declaration event index).
    decl: Vec<(String, usize)>,
    errors: Vec<BorrowError>,
    /// Borrow-producing expressions seen earlier in the current statement.
    stmt_borrows: Vec<String>,
    /// Loop-nesting depth: a use inside a loop is also recorded at the loop's end.
    loop_depth: usize,
    /// Internal consistency: a view (a `@borrow`/index read) bound as
    /// Owned would be dropped as if it owned the collection's storage.
    owned_views: Vec<doo_core::Span>,
    /// Bindings consumed as the fallback of `view ?? fb` (event index
    /// of the consumption): the fallback backs the view until the
    /// view's last use, so the binding itself is no longer usable.
    consumed: Vec<(String, usize, bool)>,
    /// Set inside a `@borrow` method (its result is a view by contract).
    in_borrow_fn: bool,
}

impl<'a> Collector<'a> {
    fn new(lower: &'a Lower, registry: &'a TypeRegistry) -> Self {
        Self {
            lower,
            registry,
            events: Vec::new(),
            decl: Vec::new(),
            errors: Vec::new(),
            owned_views: Vec::new(),
            consumed: Vec::new(),
            in_borrow_fn: false,
            stmt_borrows: Vec::new(),
            loop_depth: 0,
        }
    }

    fn is_borrowed(&self, name: &str) -> bool {
        self.lower.borrowed_bindings.contains_key(name)
    }

    fn type_name_of_binding(&self, name: &str) -> Option<String> {
        self.lower
            .var_types
            .get(name)
            .and_then(|t| type_name_of(*t, self.registry))
    }

    fn is_mutating_method(&self, recv: &HirExpr, method: &str) -> bool {
        match &recv.kind {
            HirExprKind::Local { name } => self
                .type_name_of_binding(name)
                .and_then(|tn| {
                    self.lower
                        .method_self_mut
                        .get(&(tn, method.to_string()))
                        .copied()
                })
                .unwrap_or(false),
            _ => false,
        }
    }

    /// Is `receiver.method` a `@consume` method (receiver type →
    /// method name through the lowerer's table)?
    fn is_consuming_method(&self, receiver: &HirExpr, method: &str) -> bool {
        let ty = receiver.type_id.or_else(|| match &receiver.kind {
            HirExprKind::Local { name } => self.lower.var_types.get(name).copied(),
            _ => None,
        });
        ty.and_then(|t| super::type_name_of(t, self.registry))
            .and_then(|tn| {
                self.lower
                    .consuming_methods
                    .get(&tn)
                    .map(|ms| ms.contains(method))
            })
            .unwrap_or(false)
    }

    /// A non-Copy expression that reads a binding's storage through a
    /// `@borrow` method or an index read.
    fn is_view_expr(&self, e: &HirExpr) -> bool {
        let non_copy = e
            .type_id
            .map(|t| !super::is_copy_type(t, self.registry))
            .unwrap_or(false);
        non_copy && self.lower.borrow_sources_of(e, self.registry).is_some()
    }

    fn err(&mut self, message: String, span: doo_core::Span) {
        self.errors.push(BorrowError { message, span });
    }

    // ------------------------------------------------------------ statements

    fn stmts(&mut self, body: &[HirStmt]) {
        for s in body {
            self.stmt(s);
        }
    }

    fn stmt(&mut self, s: &HirStmt) {
        self.stmt_borrows.clear();
        match &s.kind {
            HirStmtKind::Let { name, value, ownership, .. } => {
                self.expr(value, false);
                if matches!(ownership, Ownership::Owned)
                    && !name.starts_with("$own")
                    && self.lower.borrow_sources_of(value, self.registry).is_some()
                    && value
                        .type_id
                        .map(|t| !crate::lowering::is_copy_type(t, self.registry))
                        .unwrap_or(false)
                {
                    self.owned_views.push(s.span);
                }
                if matches!(ownership, Ownership::Borrowed { .. }) {
                    if let HirExprKind::BinOp { op, rhs, .. } = &value.kind {
                        if matches!(op, HirBinOp::NullCoalesce) {
                            if let HirExprKind::Local { name: fb } = &rhs.kind {
                                self.consumed.push((fb.clone(), self.events.len(), false));
                            }
                        }
                    }
                    self.decl.push((name.clone(), self.events.len()));
                } else {
                    self.decl.push((name.clone(), self.events.len()));
                }
            }
            HirStmtKind::TupleLet { value, names, .. } => {
                self.expr(value, false);
                for n in names {
                    self.decl.push((n.clone(), self.events.len()));
                }
            }
            HirStmtKind::Assign { target, value } => {
                // RHS first (evaluation order), then the store.
                self.expr(value, false);
                self.assign_target(target, s.span);
            }
            HirStmtKind::Expr(e) => {
                self.expr(e, false);
            }
            HirStmtKind::Return(values) => {
                for v in values {
                    self.expr(v, true);
                }
            }
            HirStmtKind::Drop { name } => {
                // A compiler-inserted drop of a borrowed view must never
                // exist; the drop inserter exempts them. Nothing to check.
                let _ = name;
            }
            HirStmtKind::If { condition, then_block, else_block } => {
                self.expr(condition, false);
                self.stmts(then_block);
                if let Some(eb) = else_block {
                    self.stmts(eb);
                }
            }
            HirStmtKind::While { condition, body, increment } => {
                self.expr(condition, false);
                self.loop_depth += 1;
                let start = self.events.len();
                self.stmts(body);
                self.stmts(increment);
                let end = self.events.len();
                self.loop_depth -= 1;
                // Any borrow declared OUTSIDE the loop that is used inside
                // stays live to the loop's end (the body repeats).
                self.extend_uses_to_loop_end(start, end);
            }
            HirStmtKind::Break | HirStmtKind::Continue => {}
            HirStmtKind::ManualErrorExtract { .. } => {}
            _ => {}
        }
    }

    /// Mark every read of a binding inside the loop range [start, end)
    /// as also occurring at `end` (the loop's exit point).
    fn extend_uses_to_loop_end(&mut self, start: usize, end: usize) {
        let names: Vec<String> = self.events[start..end]
            .iter()
            .filter(|e| e.kind == UseKind::Read)
            .map(|e| e.name.clone())
            .collect();
        for n in names {
            if let Some((_, d)) = self.decl.iter().find(|(x, _)| *x == n) {
                if *d < start {
                    // Declared before the loop: live through the loop.
                    if let Some(e) = self.events[start..end].iter().find(|e| e.name == n) {
                        let span = e.span;
                        self.events.push(Event {
                            name: n,
                            kind: UseKind::Read,
                            span,
                        });
                    }
                }
            }
        }
    }

    fn assign_target(&mut self, target: &HirExpr, span: doo_core::Span) {
        match &target.kind {
            HirExprKind::Local { name } => {
                if self.is_borrowed(name) {
                    self.err(
                        format!(
                            "cannot assign through `{name}` — it is a borrowed view of another value's storage; bind an owned `.clone()` to store into it"
                        ),
                        span,
                    );
                }
                self.use_(name, UseKind::Mutate, span);
            }
            HirExprKind::Index { object, index } => {
                self.expr(index, false);
                if let HirExprKind::Local { name } = &object.kind {
                    self.use_(name, UseKind::Mutate, span);
                } else {
                    self.expr(object, false);
                }
            }
            HirExprKind::Field { object, .. } => {
                if let HirExprKind::Local { name } = &object.kind {
                    if self.is_borrowed(name) {
                        self.err(
                            format!(
                                "cannot assign through a field of `{name}` — it is a borrowed view; bind an owned `.clone()` first"
                            ),
                            span,
                        );
                    }
                    self.use_(name, UseKind::Mutate, span);
                } else {
                    self.expr(object, false);
                }
            }
            _ => self.expr(target, false),
        }
    }

    // ----------------------------------------------------------- expressions

    fn use_(&mut self, name: &str, kind: UseKind, span: doo_core::Span) {
        // Rule 5: a binding consumed as a `??` fallback of a borrowed
        // view backs that view until the view's last use.
        // Reads stay legal (the storage is alive until the view's
        // last use); a mutation would change the view's contents
        // behind its back.
        // A `@consume`d binding is dead for reads too; a `??` fallback
        // only forbids mutation.
        let consumed_strictly = self
            .consumed
            .iter()
            .any(|(n, at, strict)| n == name && *at <= self.events.len() && *strict);
        if (kind == UseKind::Mutate
            && self
                .consumed
                .iter()
                .any(|(n, at, _)| n == name && *at <= self.events.len()))
            || consumed_strictly
        {
            self.err(
                format!(
                    "`{name}` was consumed (as a `??` fallback of a borrowed view, or by a `@consume` method) and cannot be mutated afterwards"
                ),
                span,
            );
        }
        // Rule 3: a mutation of a collection in the same statement AFTER a
        // borrow of it was produced (argument evaluation order).
        if kind == UseKind::Mutate && self.stmt_borrows.iter().any(|b| b == name) {
            self.err(
                format!(
                    "cannot mutate `{name}` while a borrow of it is in use in the same statement — the borrowed value would point into storage being changed; take an explicit `.clone()` first"
                ),
                span,
            );
        }
        self.events.push(Event {
            name: name.to_string(),
            kind,
            span,
        });
    }

    /// `owning` is true when the expression's value is retained by an
    /// owner (a return value, a literal element, a payload wrapper).
    fn expr(&mut self, e: &HirExpr, owning: bool) {
        match &e.kind {
            HirExprKind::Local { name } => {
                if owning
                    && self
                        .consumed
                        .iter()
                        .any(|(n, at, _)| n == name && *at <= self.events.len())
                {
                    self.err(
                        format!(
                            "USE_AFTER_MOVE: `{name}` was consumed (a `??` fallback of a borrowed view, or a `@consume` method such as `map`/`filter`) and cannot be used afterwards — work on a `.clone()` to keep it"
                        ),
                        e.span,
                    );
                }
                if owning && self.is_borrowed(name) {
                    self.err(
                        format!(
                            "a borrowed view (`{name}`) cannot be stored or returned — its owner would drop storage the collection still owns; use an explicit `.clone()`"
                        ),
                        e.span,
                    );
                }
                self.use_(name, UseKind::Read, e.span);
            }
            HirExprKind::Const(_) | HirExprKind::Global { .. } => {}
            HirExprKind::Index { object, index } => {
                self.expr(object, false);
                self.expr(index, false);
                if owning && !self.in_borrow_fn && self.is_view_expr(e) {
                    self.err(
                        "a borrowed view (an element read) cannot be returned or stored — its owner would drop storage the collection still owns; use an explicit `.clone()`".to_string(),
                        e.span,
                    );
                }
                if let HirExprKind::Local { name } = &object.kind {
                    // Rule 3 bookkeeping: this expression borrows `name`.
                    if self.borrow_producing(e) {
                        self.stmt_borrows.push(name.clone());
                    }
                }
            }
            HirExprKind::MethodCall { receiver, method, args } => {
                let mutating = self.is_mutating_method(receiver, method);
                if let HirExprKind::Local { name } = &receiver.kind {
                    if self.is_borrowed(name) && mutating {
                        self.err(
                            format!(
                                "cannot call the mutating method `{method}` through `{name}` — it is a borrowed view; bind an owned `.clone()` to mutate it"
                            ),
                            e.span,
                        );
                    }
                    // Receiver evaluated first.
                    self.use_(name, if mutating { UseKind::Mutate } else { UseKind::Read }, e.span);
                } else {
                    self.expr(receiver, false);
                }
                for a in args {
                    self.expr(a, false);
                }
                // `@consume`: the receiver binding is moved into the
                // call (its elements now belong to the result) — any
                // later use is a use-after-move.
                if let HirExprKind::Local { name } = &receiver.kind {
                    if self.is_consuming_method(receiver, method) {
                        if self.is_borrowed(name) {
                            self.err(
                                format!("cannot consume `{name}` through `{method}` — it is a borrowed view; an explicit `.clone()` is an owned value you can consume"),
                                e.span,
                            );
                        }
                        self.consumed.push((name.clone(), self.events.len(), true));
                    }
                }
                if owning && !self.in_borrow_fn && self.is_view_expr(e) {
                    self.err(
                        format!("a borrowed view (the result of `{method}`) cannot be returned or stored — its owner would drop storage the collection still owns; use an explicit `.clone()`"),
                        e.span,
                    );
                }
                if let HirExprKind::Local { name } = &receiver.kind {
                    if self.borrow_producing(e) {
                        self.stmt_borrows.push(name.clone());
                    }
                }
            }
            HirExprKind::Call { func, args } => {
                self.expr(func, false);
                let wraps = matches!(&func.kind, HirExprKind::Local { name } | HirExprKind::Global { name }
                    if matches!(name.as_str(), "Some" | "__Some" | "Ok" | "__Ok" | "Err" | "__Err"));
                for a in args {
                    self.expr(a, wraps);
                }
            }
            HirExprKind::Field { object, .. } => self.expr(object, false),
            HirExprKind::BinOp { lhs, rhs, op } => {
                self.expr(lhs, false);
                self.expr(rhs, false);
                if *op == HirBinOp::NullCoalesce {
                    self.check_coalesce(lhs, rhs, e.span);
                }
                // `return m.get(k) ?? d` / `[a[0] ?? d]`: the coalesce
                // of a view IS the view on the Some path.
                if owning && !self.in_borrow_fn && self.is_view_expr(e) {
                    self.err(
                        "a borrowed view (the `??` of a borrowed read) cannot be returned or stored — its owner would drop storage the collection still owns; use an explicit `.clone()`".to_string(),
                        e.span,
                    );
                }
            }
            HirExprKind::UnaryOp { operand: inner, .. } => self.expr(inner, false),
            HirExprKind::Cast { value, .. } => self.expr(value, false),
            HirExprKind::Array(els) | HirExprKind::Tuple(els) => {
                for el in els {
                    self.expr(el, true);
                }
            }
            HirExprKind::Map(entries) => {
                for (k, v) in entries {
                    self.expr(k, true);
                    self.expr(v, true);
                }
            }
            HirExprKind::Struct { fields, .. } => {
                for (_, v) in fields {
                    self.expr(v, true);
                }
            }
            HirExprKind::EnumVariant { payload, .. } => {
                for p in payload {
                    self.expr(p, true);
                }
            }
            HirExprKind::Spread(inner) | HirExprKind::Try(inner) | HirExprKind::Move(inner)
            | HirExprKind::Clone(inner) | HirExprKind::Await(inner) => self.expr(inner, false),
            HirExprKind::Ok(inner) | HirExprKind::Err(inner) => self.expr(inner, true),
            HirExprKind::UnwrapOrPanic { expr: inner, message } => {
                self.expr(inner, false);
                self.expr(message, false);
            }
            HirExprKind::Borrow { expr: inner, .. } => self.expr(inner, false),
            HirExprKind::If { condition, then_expr, else_expr } => {
                self.expr(condition, false);
                self.expr(then_expr, owning);
                if let Some(el) = else_expr {
                    self.expr(el, owning);
                }
            }
            HirExprKind::Block { stmts, expr } => {
                // A block expression's own lets are scoped to it; treat
                // its statements as a loop-free region.
                self.stmts(stmts);
                if let Some(ex) = expr {
                    self.expr(ex, owning);
                }
            }
            HirExprKind::Range { start, end, .. } => {
                self.expr(start, false);
                self.expr(end, false);
            }
            HirExprKind::Match { values, arms } => {
                for v in values {
                    self.expr(v, false);
                }
                for arm in arms {
                    self.expr(&arm.body, owning);
                }
            }
            HirExprKind::Spawn { body } => {
                // A spawned block runs later: a borrowed view it reads
                // must stay live past the statement. Its reads count
                // as uses here (statement-scoped — a documented limit).
                let mut names = Vec::new();
                collect_locals(body, &mut names);
                for n in names {
                    if self.is_borrowed(&n) {
                        self.use_(&n, UseKind::Read, e.span);
                    }
                }
            }
            HirExprKind::ScopeBlock { stmts } => self.stmts(stmts),
            HirExprKind::Closure { body, .. } => {
                // A closure may capture a borrowed view; the view must
                // outlive the closure's use, which the enclosing
                // statement's liveness covers when the closure is a
                // callback. Capturing is a READ of the binding.
                let mut names = Vec::new();
                collect_locals(body, &mut names);
                for n in names {
                    if self.is_borrowed(&n) {
                        self.use_(&n, UseKind::Read, e.span);
                    }
                }
            }
        }
    }

    fn borrow_producing(&self, e: &HirExpr) -> bool {
        self.lower.borrow_sources_of(e, self.registry).is_some()
    }

    /// Rule 4.
    fn check_coalesce(&mut self, lhs: &HirExpr, rhs: &HirExpr, span: doo_core::Span) {
        if !self.borrow_producing(lhs) {
            return;
        }
        let rhs_is_view_or_copy = match &rhs.kind {
            HirExprKind::Local { .. } | HirExprKind::Const(_) => true,
            HirExprKind::BinOp { op, .. } if *op == HirBinOp::NullCoalesce => true,
            _ => rhs
                .type_id
                .map(|t| super::is_copy_type(t, self.registry))
                .unwrap_or(false),
        };
        if !rhs_is_view_or_copy {
            self.err(
                "the fallback of `??` on a borrowed value must be a binding or a Copy value — a freshly built fallback could not be released by a view that never drops; bind the fallback to a variable first (`let d = ...; a.first() ?? d`)".to_string(),
                span,
            );
        }
    }
}

fn collect_locals(e: &HirExpr, out: &mut Vec<String>) {
    match &e.kind {
        HirExprKind::Local { name } => {
            if !out.contains(name) {
                out.push(name.clone());
            }
        }
        HirExprKind::Index { object, index } => {
            collect_locals(object, out);
            collect_locals(index, out);
        }
        HirExprKind::MethodCall { receiver, args, .. } => {
            collect_locals(receiver, out);
            for a in args {
                collect_locals(a, out);
            }
        }
        HirExprKind::Call { func, args } => {
            collect_locals(func, out);
            for a in args {
                collect_locals(a, out);
            }
        }
        HirExprKind::Field { object, .. } => collect_locals(object, out),
        HirExprKind::BinOp { lhs, rhs, .. } => {
            collect_locals(lhs, out);
            collect_locals(rhs, out);
        }
        HirExprKind::UnaryOp { operand: expr, .. } | HirExprKind::Cast { value: expr, .. } => {
            collect_locals(expr, out)
        }
        HirExprKind::Array(els) | HirExprKind::Tuple(els) => {
            for el in els {
                collect_locals(el, out);
            }
        }
        HirExprKind::Map(entries) => {
            for (k, v) in entries {
                collect_locals(k, out);
                collect_locals(v, out);
            }
        }
        HirExprKind::Struct { fields, .. } => {
            for (_, v) in fields {
                collect_locals(v, out);
            }
        }
        HirExprKind::Block { stmts, expr } => {
            for s in stmts {
                collect_locals_stmt(s, out);
            }
            if let Some(ex) = expr {
                collect_locals(ex, out);
            }
        }
        HirExprKind::If { condition, then_expr, else_expr } => {
            collect_locals(condition, out);
            collect_locals(then_expr, out);
            if let Some(el) = else_expr {
                collect_locals(el, out);
            }
        }
        _ => {}
    }
}

fn collect_locals_stmt(s: &HirStmt, out: &mut Vec<String>) {
    match &s.kind {
        HirStmtKind::Let { value, .. } => collect_locals(value, out),
        HirStmtKind::Assign { target, value } => {
            collect_locals(target, out);
            collect_locals(value, out);
        }
        HirStmtKind::Expr(e) => collect_locals(e, out),
        HirStmtKind::Return(vs) => {
            for v in vs {
                collect_locals(v, out);
            }
        }
        HirStmtKind::If { condition, then_block, else_block } => {
            collect_locals(condition, out);
            for st in then_block {
                collect_locals_stmt(st, out);
            }
            if let Some(eb) = else_block {
                for st in eb {
                    collect_locals_stmt(st, out);
                }
            }
        }
        HirStmtKind::While { condition, body, increment } => {
            collect_locals(condition, out);
            for st in body.iter().chain(increment.iter()) {
                collect_locals_stmt(st, out);
            }
        }
        _ => {}
    }
}

/// Resolve a view's sources through chains of views (`y` views `x`
/// views `a` → `y` views `a`).
fn resolve_sources(lower: &Lower, name: &str, out: &mut Vec<String>, seen: &mut Vec<String>) {
    if seen.contains(&name.to_string()) {
        return;
    }
    seen.push(name.to_string());
    match lower.borrowed_bindings.get(name) {
        Some(srcs) => {
            for s in srcs {
                resolve_sources(lower, s, out, seen);
            }
        }
        None => {
            if !out.contains(&name.to_string()) {
                out.push(name.to_string());
            }
        }
    }
}

/// Run the borrow check over one lowered function body.
pub(crate) fn check_function_borrows(
    lower: &Lower,
    body: &[HirStmt],
    registry: &TypeRegistry,
) -> Vec<(String, doo_core::Span)> {
    check_function_borrows_in(lower, body, registry, false)
}

/// `in_borrow_fn`: the body belongs to a `@borrow` method, whose
/// contract IS to return a view of its receiver — the escape rules
/// do not apply to its own result.
pub(crate) fn check_function_borrows_in(
    lower: &Lower,
    body: &[HirStmt],
    registry: &TypeRegistry,
    in_borrow_fn: bool,
) -> Vec<(String, doo_core::Span)> {
    let mut c = Collector::new(lower, registry);
    c.in_borrow_fn = in_borrow_fn;
    c.stmts(body);
    let mut errors: Vec<(String, doo_core::Span)> = c
        .errors
        .drain(..)
        .map(|e| {
            // Consumed bindings report under their own headline.
            if let Some(rest) = e.message.strip_prefix("USE_AFTER_MOVE: ") {
                (format!("USE AFTER MOVE: {}", rest), e.span)
            } else {
                (format!("BORROWED VALUE ESCAPES: {}", e.message), e.span)
            }
        })
        .collect();
    for span in c.owned_views.iter().copied() {
        errors.push((
            "INTERNAL: a borrowed view was bound as an owned value (it would be dropped, freeing the collection's storage)".to_string(),
            span,
        ));
    }
    // Rule 1: liveness.
    let decls: Vec<(String, usize)> = c.decl.clone();
    let events = &c.events;
    let borrowed: Vec<String> = lower.borrowed_bindings.keys().cloned().collect();
    for b in borrowed {
        let Some((_, d)) = decls.iter().find(|(n, _)| *n == b) else {
            continue;
        };
        let d = *d;
        let last = events
            .iter()
            .enumerate()
            .filter(|(i, e)| *i >= d && e.name == b)
            .map(|(i, _)| i)
            .max();
        let Some(last) = last else { continue };
        let mut srcs = Vec::new();
        resolve_sources(lower, &b, &mut srcs, &mut Vec::new());
        for s in &srcs {
            for (i, e) in events.iter().enumerate() {
                if e.name == *s && e.kind == UseKind::Mutate && i >= d && i <= last {
                    errors.push((
                        format!(
                            "BORROW CONFLICT: cannot mutate `{s}` while `{b}` borrows from it (the view would point into storage being changed or freed) — use an explicit `.clone()` for an independent copy"
                        ),
                        e.span,
                    ));
                }
            }
        }
    }
    errors
}
