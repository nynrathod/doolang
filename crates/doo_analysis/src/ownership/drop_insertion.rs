//! Drop Insertion
//!
//! Automatically inserts Drop statements at optimal points to free memory.
//!
//! ## Doo's Drop Model
//!
//! Users don't call `drop()` or `free()`. The compiler:
//! - Tracks last use of each variable
//! - Inserts Drop immediately after last use
//! - Handles control flow (if/loop) correctly
//! - **Skips dropping variables that were moved** (ownership transferred)
//!
//! ## Algorithm
//!
//! 1. Find last use of each variable in the function
//! 2. Check if the last use was a Move (ownership transferred)
//! 3. If not moved, insert `Drop { name }` after the last use statement
//! 4. For control flow, drop at earliest exit point

use crate::{Decision, OwnershipResults};
use doo_core::Span;
use doo_hir::types::Ownership;
use doo_hir::{HirExpr, HirExprKind, HirFunction, HirItem, HirProgram, HirStmt, HirStmtKind};
use rustc_hash::{FxHashMap, FxHashSet};

// ============================================================================
// THIR-Based Drop Insertion (MMM Part IV)
// ============================================================================

use crate::ownership::{is_copy, needs_drop, ThirOwnershipResults};
use doo_core::types::{TypeKind, TypeRegistry};
use doo_thir::{ThirExpr, ThirExprKind, ThirFunction, ThirStmt, ThirStmtKind};

/// Drop insertion pass.
pub struct DropInserter<'a> {
    last_use: FxHashMap<String, usize>,
    last_use_span: FxHashMap<String, Span>,
    needs_drop: FxHashSet<String>,
    /// `view ?? fallback`: (fallback binding, view binding). The
    /// fallback is consumed by the coalesce; it releases at the
    /// view's last use, not its own.
    extended_fallbacks: Vec<(String, String)>,
    /// Borrowed views: view binding -> the bindings whose storage it
    /// reads. A use of a view is a use of every source, so the owner
    /// outlives the view (its last-use drop moves past the view's).
    view_sources: FxHashMap<String, Vec<String>>,
    /// Declaration order of `let` bindings — for reverse-order drops.
    declaration_order: Vec<String>,
    current_idx: usize,
    ownership_results: Option<&'a OwnershipResults>,
    registry: &'a TypeRegistry,
    /// Str bindings whose initializer materialized an OWNED heap
    /// string (concat/interpolation, a Str-returning call — the
    /// owned-return contract). These free through an explicit
    /// Mem.Free (binding-level Str drops stay no-op for static
    /// literals, whose bytes are rodata).
    heap_str_bindings: FxHashSet<String>,
    /// Bindings declared inside nested statement bodies (loop bodies,
    /// if arms) — released at their body's end (pass 5), never by
    /// the flat top-level drop machinery (which would leak every
    /// iteration but the last and drop a stale binding later).
    body_locals: FxHashSet<String>,
    /// The function whose drops are being inserted — namespaces the
    /// ownership-decision lookups (monomorphized specializations share
    /// source spans; a specialization-blind key reads another
    /// specialization's decision and drops moved-out values).
    current_function: String,
}

impl<'a> DropInserter<'a> {
    pub fn new(registry: &'a TypeRegistry) -> Self {
        Self {
            last_use: FxHashMap::default(),
            last_use_span: FxHashMap::default(),
            needs_drop: FxHashSet::default(),
            extended_fallbacks: Vec::new(),
            view_sources: FxHashMap::default(),
            declaration_order: Vec::new(),
            current_idx: 0,
            ownership_results: None,
            registry,
            heap_str_bindings: FxHashSet::default(),
            body_locals: FxHashSet::default(),
            current_function: String::new(),
        }
    }

    pub fn with_ownership_results(
        registry: &'a TypeRegistry,
        ownership_results: &'a OwnershipResults,
    ) -> Self {
        Self {
            last_use: FxHashMap::default(),
            last_use_span: FxHashMap::default(),
            needs_drop: FxHashSet::default(),
            extended_fallbacks: Vec::new(),
            view_sources: FxHashMap::default(),
            declaration_order: Vec::new(),
            current_idx: 0,
            ownership_results: Some(ownership_results),
            registry,
            heap_str_bindings: FxHashSet::default(),
            body_locals: FxHashSet::default(),
            current_function: String::new(),
        }
    }

    /// Insert drops into a program.
    pub fn insert_drops_program(&mut self, program: &mut HirProgram) {
        for item in &mut program.items {
            if let HirItem::Function(func) = item {
                self.insert_drops_function(func);
            }
        }
    }

    /// Insert drops into a function.
    pub fn insert_drops_function(&mut self, func: &mut HirFunction) {
        // Clear state
        self.current_function = func.name.clone();
        self.last_use.clear();
        self.last_use_span.clear();
        self.needs_drop.clear();
        self.extended_fallbacks.clear();
        self.view_sources.clear();
        self.declaration_order.clear();
        self.current_idx = 0;
        self.heap_str_bindings.clear();
        self.body_locals.clear();
        self.collect_heap_str_bindings(&func.body);
        self.collect_body_locals(&mut func.body.clone());

        // NOTE: parameters are deliberately NOT registered for drops.
        // Doo's call ABI passes struct-likes as pointers to the
        // CALLER's slot (a borrow): a param arriving from a caller
        // variable must not be dropped here (the caller owns it),
        // and drop-method `self` params would recurse. Owned
        // expression arguments that a callee DISCARDS are a
        // caller-side temp problem — handled where std discards
        // values via Ptr.DropValue (the getOrSet default); a general
        // taking-ownership param annotation is future language work.
        // Pass 1: Find all variables and their last uses
        self.find_last_uses(&func.body);

        // Pass 2: Insert drops at last-use points
        let drops = self.compute_drops();
        // Keep track of which variables get dropped (not moved)
        let dropped_vars: FxHashSet<String> = drops.iter().map(|(_, name)| name.clone()).collect();
        // Locals that were never used were never moved either — they
        // are still owned at scope exit and need drops too.
        let never_used: Vec<String> = self
            .declaration_order
            .iter()
            .filter(|name| {
                self.needs_drop.contains(*name)
                    && !self.last_use.contains_key(*name)
                    && !self.body_locals.contains(*name)
            })
            .cloned()
            .collect();
        let mut all_dropped = dropped_vars;
        for name in &never_used {
            all_dropped.insert(name.clone());
        }
        self.apply_drops(&mut func.body, drops);

        // Pass 3: Insert cleanup drops before early returns in nested blocks
        // This fixes Leak 3 (early return skipping drops scheduled later)
        Self::insert_early_return_drops(&mut func.body, &all_dropped, &self.heap_str_bindings);

        // Pass 4: Scope-end drops for never-used locals (MMM Part IV:
        // reverse declaration order, like Rust's scope exit).
        self.insert_scope_end_drops(&mut func.body, &never_used);

        if std::env::var("DOO_DEBUG_TEMPS").is_ok() {
            fn show(stmts: &[HirStmt], depth: usize, out: &mut String) {
                for s in stmts {
                    let d = "  ".repeat(depth);
                    match &s.kind {
                        HirStmtKind::Let { name, ownership, value, .. } => {
                            let k: u64 = match &value.kind {
                                HirExprKind::BinOp { .. } => 1,
                                HirExprKind::Call { .. } => 2,
                                HirExprKind::MethodCall { method, .. } => { out.push_str(&format!("{}let {} {:?} <- call {}\n", d, name, ownership, method)); continue; }
                                HirExprKind::Struct { .. } => 3,
                                HirExprKind::Local { name: n } => { out.push_str(&format!("{}let {} {:?} <- local {}\n", d, name, ownership, n)); continue; }
                                _ => 0,
                            };
                            out.push_str(&format!("{}let {} {:?} <- kind {}\n", d, name, ownership, k));
                        }
                        HirStmtKind::Drop { name } => out.push_str(&format!("{}DROP {}\n", d, name)),
                        HirStmtKind::Expr(e) => {
                            let mut extra = String::new();
                            if let HirExprKind::Block { stmts, .. } = &e.kind {
                                show(stmts, depth + 1, &mut extra);
                            }
                            let k: u64 = match &e.kind { HirExprKind::Block{..} => 1, HirExprKind::MethodCall{..} => 2, HirExprKind::Call{..} => 3, _ => 0 };
                            out.push_str(&format!("{}expr {}\n{}", d, k, extra));
                        }
                        HirStmtKind::If { .. } => out.push_str(&format!("{}if\n", d)),
                        other => out.push_str(&format!("{}stmt\n", d)),
                    }
                }
            }
            let mut out = String::new();
            out.push_str(&format!("views={:?} last_use={:?}\n", self.view_sources, self.last_use));
            show(&func.body, 0, &mut out);
            eprintln!("[hir-drops] {}\n{}", func.name, out);
        }
        // Pass 5: IN-BODY bindings drop at their body's end — every
        // loop iteration and each if-arm execution (Rust's block
        // scoping). Historically a body-local leaked all but the last
        // iteration's value and dropped the stale binding at function
        // exit — the loop-body drop defect. `$own*` temps are
        // excluded (compiler-managed).
        self.insert_body_scope_drops(&mut func.body);
    }

    /// Collect bindings declared inside nested statement bodies —
    /// loop bodies and if arms, INCLUDING the desugared for-loops
    /// (Expr(Block) wrapping a While). Compiler-managed hoist blocks
    /// (containing `$own*` lets) are excluded: their temps release
    /// explicitly and the wrapped statement's bindings belong to the
    /// outer scope (MIR locals are function-flat).
    fn collect_body_locals(&mut self, stmts: &[HirStmt]) {
        for stmt in stmts {
            match &stmt.kind {
                HirStmtKind::While { body, .. } => {
                    self.collect_from_body(body);
                }
                HirStmtKind::If {
                    then_block,
                    else_block,
                    ..
                } => {
                    self.collect_from_body(then_block);
                    if let Some(e) = else_block {
                        self.collect_from_body(e);
                    }
                }
                HirStmtKind::Expr(e) => self.collect_body_locals_expr(e),
                _ => {}
            }
        }
    }

    fn collect_body_locals_expr(&mut self, expr: &HirExpr) {
        // Desugared for-loops: Expr(Block{let __i, while{...}}).
        // Hoist wrappers contain __own lets and are skipped.
        if let HirExprKind::Block { stmts, .. } = &expr.kind {
            let is_hoist = stmts.iter().any(|s| {
                matches!(&s.kind, HirStmtKind::Let { name, .. } if name.starts_with("$own"))
            });
            if is_hoist {
                return;
            }
            for s in stmts {
                match &s.kind {
                    HirStmtKind::While { body, .. } => self.collect_from_body(body),
                    HirStmtKind::If {
                        then_block,
                        else_block,
                        ..
                    } => {
                        self.collect_from_body(then_block);
                        if let Some(e) = else_block {
                            self.collect_from_body(e);
                        }
                    }
                    HirStmtKind::Expr(e2) => self.collect_body_locals_expr(e2),
                    _ => {}
                }
            }
        }
    }

    fn collect_from_body(&mut self, body: &[HirStmt]) {
        for s in body {
            if let HirStmtKind::Let { name, .. } = &s.kind {
                if !name.starts_with("$own") {
                    self.body_locals.insert(name.clone());
                }
            }
        }
        self.collect_body_locals(body);
    }

    /// Insert drops for bindings DECLARED inside nested statement
    /// bodies at the END of that body — every loop iteration and each
    /// if-arm execution releases its own values (Rust's block
    /// scoping). Same shapes as collect_body_locals.
    fn insert_body_scope_drops(&self, stmts: &mut [HirStmt]) {
        for stmt in stmts.iter_mut() {
            match &mut stmt.kind {
                HirStmtKind::While { body, .. } => {
                    self.drop_body_locals(body);
                    self.insert_body_scope_drops(body);
                }
                HirStmtKind::If {
                    then_block,
                    else_block,
                    ..
                } => {
                    self.drop_body_locals(then_block);
                    self.insert_body_scope_drops(then_block);
                    if let Some(e) = else_block {
                        self.drop_body_locals(e);
                        self.insert_body_scope_drops(e);
                    }
                }
                HirStmtKind::Expr(e) => self.insert_body_scope_drops_expr(e),
                // A block-valued `let` (`let x = { ...; v }`) can hold
                // nested `$own` temporaries (print conversion buffers):
                // they release at the inner block's end, before the
                // binding itself ever drops.
                HirStmtKind::Let { value, .. } => {
                    if matches!(&value.kind, HirExprKind::Block { .. }) {
                        let mut v = std::mem::replace(
                            value,
                            HirExpr::new(
                                HirExprKind::Const(doo_hir::types::ConstValue::Nil),
                                value.span,
                            ),
                        );
                        self.insert_body_scope_drops_expr(&mut v);
                        *value = v;
                    }
                }
                _ => {}
            }
        }
    }

    fn insert_body_scope_drops_expr(&self, expr: &mut HirExpr) {
        if let HirExprKind::Block { stmts, .. } = &mut expr.kind {
            let is_hoist = stmts.iter().any(|s| {
                matches!(&s.kind, HirStmtKind::Let { name, .. } if name.starts_with("$own"))
            });
            if is_hoist {
                // A hoist wrapper: the `$own*` temporaries release at
                // the block's end (the statement's end — Rust's
                // temporary lifetime); the wrapped main statement's
                // bindings belong to the outer scope (MIR locals are
                // function-flat) and are NOT dropped here.
                // Inner temporaries created by the wrapped statement
                // (e.g. print conversion buffers) die first — release
                // them before the hoisted argument temps.
                for s in stmts.iter_mut() {
                    if let HirStmtKind::Expr(e) = &mut s.kind {
                        self.insert_body_scope_drops_expr(e);
                    }
                }
                self.drop_hoist_temps(stmts);
                return;
            }
            for s in stmts.iter_mut() {
                match &mut s.kind {
                    HirStmtKind::While { body, .. } => {
                        self.drop_body_locals(body);
                        self.insert_body_scope_drops(body);
                    }
                    HirStmtKind::If {
                        then_block,
                        else_block,
                        ..
                    } => {
                        self.drop_body_locals(then_block);
                        self.insert_body_scope_drops(then_block);
                        if let Some(e) = else_block {
                            self.drop_body_locals(e);
                            self.insert_body_scope_drops(e);
                        }
                    }
                    HirStmtKind::Expr(e2) => self.insert_body_scope_drops_expr(e2),
                    _ => {}
                }
            }
        }
    }

    /// Release the `$own*` hoist temporaries at the end of their
    /// hoist block (statement end — Rust's temporary lifetime),
    /// newest first. The block runs to its end unless the main
    /// statement returns early (the documented v1 gap).
    fn drop_hoist_temps(&self, stmts: &mut Vec<HirStmt>) {
        let mut temps: Vec<String> = Vec::new();
        for s in stmts.iter() {
            if let HirStmtKind::Let { name, .. } = &s.kind {
                if name.starts_with("$own") {
                    // A fallback that backs a view binding releases at
                    // that binding's last use (compute_drops), not here.
                    let extended = self
                        .extended_fallbacks
                        .iter()
                        .any(|(fb, view)| fb == name && self.extended_drop_pos(fb, view).is_some());
                    if !extended {
                        temps.push(name.clone());
                    }
                }
            }
        }
        if std::env::var("DOO_DEBUG_TEMPS").is_ok() && !temps.is_empty() {
            eprintln!("[hoist-drop] releasing {} temps", temps.len());
        }
        for name in temps.iter().rev() {
            if std::env::var("DOO_DEBUG_TEMPS").is_ok() {
                eprintln!("[hoist-drop] drop {}", name);
            }
            let drop_stmt = self.drop_stmt_for(name);
            stmts.push(drop_stmt);
        }
    }

    /// Append drops for the `let` bindings declared directly in this
    /// body (reverse declaration order, like scope exit), skipping
    /// compiler-managed `$own*` temps.
    fn drop_body_locals(&self, body: &mut Vec<HirStmt>) {
        let mut to_drop: Vec<String> = Vec::new();
        for s in body.iter() {
            if let HirStmtKind::Let { name, .. } = &s.kind {
                if name.starts_with("$own") {
                    continue;
                }
                if self.needs_drop.contains(name) {
                    to_drop.push(name.clone());
                }
            }
        }
        for name in to_drop.iter().rev() {
            let drop_stmt = self.drop_stmt_for(name);
            body.push(drop_stmt);
        }
    }

    /// Append scope-end drops for locals that were never used. A
    /// never-used local was never moved, so it is still owned here.
    /// The drops go right before a trailing `return`, or at the body
    /// end for implicit exits.
    fn insert_scope_end_drops(&self, stmts: &mut Vec<HirStmt>, never_used: &[String]) {
        if never_used.is_empty() {
            return;
        }
        let pos = match stmts.last().map(|s| &s.kind) {
            Some(HirStmtKind::Return(_)) => stmts.len() - 1,
            _ => stmts.len(),
        };
        for (off, name) in never_used.iter().rev().enumerate() {
            let drop_stmt = self.drop_stmt_for(name);
            stmts.insert(pos + off, drop_stmt);
        }
    }

    /// Find last use of each variable.
    fn find_last_uses(&mut self, stmts: &[HirStmt]) {
        for stmt in stmts {
            self.scan_stmt_for_uses(stmt);
            self.current_idx += 1;
        }
    }

    /// Scan a statement for variable uses.
    fn scan_stmt_for_uses(&mut self, stmt: &HirStmt) {
        match &stmt.kind {
            HirStmtKind::Let {
                name,
                value,
                type_id,
                ownership,
                ..
            } => {
                // Borrow bindings never own the underlying value — they
                // are compiler-synthesized aliases (for-in iterables).
                // Dropping them would double-free alongside the real
                // owner's drop. (Ownership::Borrowed is only produced by
                // desugaring today; user code has no borrow syntax.)
                let is_borrow = matches!(ownership, Ownership::Borrowed { .. });
                // Copy types have no destructor (Part IV §5). Unknown types
                // stay conservative (dropped), matching prior behavior.
                let ty_needs_drop = type_id
                    .map(|t| needs_drop(t, self.registry))
                    .unwrap_or(true);
                // `$own*` hoist temps are compiler-managed: the
                // lowerer releases them explicitly right after their
                // single use (Mem.Free for heap strings, Ptr.DropValue
                // for owning kinds) — the generic machinery would
                // double-release.
                let is_managed_temp = name.starts_with("$own");
                if ty_needs_drop && !is_borrow && !is_managed_temp {
                    self.needs_drop.insert(name.clone());
                }
                self.declaration_order.push(name.clone());
                if is_borrow {
                    let mut srcs = Self::view_sources_of(value, &self.view_sources);
                    if let Some(mut more) = Self::coalesce_fallback_source(value) {
                        srcs.append(&mut more);
                    }
                    if !srcs.is_empty() {
                        self.view_sources.insert(name.clone(), srcs);
                    }
                    if let HirExprKind::BinOp { op, rhs, .. } = &value.kind {
                        if matches!(op, doo_hir::types::HirBinOp::NullCoalesce) {
                            if let HirExprKind::Local { name: fb } = &rhs.kind {
                                self.extended_fallbacks
                                    .push((fb.clone(), name.clone()));
                            }
                        }
                    }
                }
                self.scan_expr_for_uses(value);
            }
            HirStmtKind::TupleLet {
                names,
                type_ids,
                value,
                ..
            } => {
                for (name, ty) in names.iter().zip(type_ids.iter()) {
                    let ty_needs_drop = ty.map(|t| needs_drop(t, self.registry)).unwrap_or(true);
                    if ty_needs_drop {
                        self.needs_drop.insert(name.clone());
                    }
                    self.declaration_order.push(name.clone());
                }
                self.scan_expr_for_uses(value);
            }
            HirStmtKind::ManualErrorExtract {
                ok_names,
                error_name,
                expr,
            } => {
                for name in ok_names {
                    if name != "_" {
                        self.needs_drop.insert(name.clone());
                    }
                }
                if error_name != "_" {
                    self.needs_drop.insert(error_name.clone());
                }
                self.scan_expr_for_uses(expr);
            }
            HirStmtKind::Assign { target, value } => {
                self.scan_expr_for_uses(target);
                self.scan_expr_for_uses(value);
            }
            HirStmtKind::Expr(expr) => {
                self.scan_expr_for_uses(expr);
            }
            HirStmtKind::Return(values) => {
                for v in values {
                    self.scan_expr_for_uses(v);
                }
            }
            HirStmtKind::If {
                condition,
                then_block,
                else_block,
            } => {
                self.scan_expr_for_uses(condition);
                // Recurse into blocks
                let saved_idx = self.current_idx;
                self.find_last_uses(then_block);
                self.current_idx = saved_idx;
                if let Some(else_stmts) = else_block {
                    self.find_last_uses(else_stmts);
                }
            }
            HirStmtKind::While {
                condition,
                body,
                increment,
            } => {
                self.scan_expr_for_uses(condition);
                let saved_idx = self.current_idx;
                self.find_last_uses(body);
                self.find_last_uses(increment);
                self.current_idx = saved_idx;
            }
            HirStmtKind::Break | HirStmtKind::Continue | HirStmtKind::Drop { .. } => {}
        }
    }

    /// Scan an expression for variable uses.
    fn scan_expr_for_uses(&mut self, expr: &HirExpr) {
        match &expr.kind {
            HirExprKind::Local { name } => {
                // Record this as a use, along with its span for ownership decision lookup
                self.last_use.insert(name.clone(), self.current_idx);
                self.last_use_span.insert(name.clone(), expr.span);
                // A view reads its sources' storage: the owner's own
                // last use moves to the view's (it must outlive the view).
                if let Some(srcs) = self.view_sources.get(name).cloned() {
                    for src in srcs {
                        self.scan_expr_for_uses(&HirExpr::new(
                            HirExprKind::Local { name: src },
                            expr.span,
                        ));
                    }
                }
            }
            HirExprKind::BinOp { lhs, rhs, .. } => {
                self.scan_expr_for_uses(lhs);
                self.scan_expr_for_uses(rhs);
            }
            HirExprKind::UnaryOp { operand, .. } => {
                self.scan_expr_for_uses(operand);
            }
            HirExprKind::Call { func, args } => {
                self.scan_expr_for_uses(func);
                for arg in args {
                    self.scan_expr_for_uses(arg);
                }
            }
            HirExprKind::MethodCall { receiver, args, .. } => {
                self.scan_expr_for_uses(receiver);
                for arg in args {
                    self.scan_expr_for_uses(arg);
                }
            }
            HirExprKind::Field { object, .. } => {
                self.scan_expr_for_uses(object);
            }
            HirExprKind::Index { object, index } => {
                self.scan_expr_for_uses(object);
                self.scan_expr_for_uses(index);
            }
            HirExprKind::Array(elements) | HirExprKind::Tuple(elements) => {
                for elem in elements {
                    self.scan_expr_for_uses(elem);
                }
            }
            HirExprKind::Map(entries) => {
                for (k, v) in entries {
                    self.scan_expr_for_uses(k);
                    self.scan_expr_for_uses(v);
                }
            }
            HirExprKind::Struct { fields, .. } => {
                for (_, value) in fields {
                    self.scan_expr_for_uses(value);
                }
            }
            HirExprKind::EnumVariant { payload, .. } => {
                for e in payload {
                    self.scan_expr_for_uses(e);
                }
            }
            HirExprKind::If {
                condition,
                then_expr,
                else_expr,
            } => {
                self.scan_expr_for_uses(condition);
                self.scan_expr_for_uses(then_expr);
                if let Some(e) = else_expr {
                    self.scan_expr_for_uses(e);
                }
            }

            HirExprKind::Match { values, arms } => {
                for v in values {
                    self.scan_expr_for_uses(v);
                }
                for arm in arms {
                    self.scan_match_pattern_for_uses(&arm.pattern);
                    if let Some(g) = &arm.guard {
                        self.scan_expr_for_uses(g);
                    }
                    self.scan_expr_for_uses(&arm.body);
                }
            }
            HirExprKind::Block { stmts, expr } => {
                for s in stmts {
                    self.scan_stmt_for_uses(s);
                }
                if let Some(e) = expr {
                    self.scan_expr_for_uses(e);
                }
            }
            HirExprKind::Range { start, end, .. } => {
                self.scan_expr_for_uses(start);
                self.scan_expr_for_uses(end);
            }
            HirExprKind::Ok(inner)
            | HirExprKind::Err(inner)
            | HirExprKind::Try(inner)
            | HirExprKind::Move(inner)
            | HirExprKind::Clone(inner) => {
                self.scan_expr_for_uses(inner);
            }
            HirExprKind::UnwrapOrPanic {
                expr: inner,
                message,
            } => {
                self.scan_expr_for_uses(inner);
                self.scan_expr_for_uses(message);
            }
            HirExprKind::Borrow { expr: inner, .. } => {
                self.scan_expr_for_uses(inner);
            }
            HirExprKind::Closure { params, body } => {
                // Closures are built as separate MIR functions with their own scope.
                // Do NOT add closure params/locals to needs_drop in the outer function.
                // BUT we MUST scan for outer-scope variable references so that
                // captured variables aren't dropped before the closure is created.
                // This is the same pattern used for Spawn bodies (Leak 5 fix).
                let param_names: FxHashSet<String> =
                    params.iter().map(|(name, _)| name.clone()).collect();
                self.scan_closure_body_for_outer_uses(body, &param_names);
            }
            HirExprKind::Spread(inner) => {
                self.scan_expr_for_uses(inner);
            }
            HirExprKind::Cast { value, .. } => {
                self.scan_expr_for_uses(value);
            }

            // Async & concurrency
            HirExprKind::Await(inner) => {
                self.scan_expr_for_uses(inner);
            }
            HirExprKind::Spawn { body } => {
                // Do NOT fully recurse into spawn bodies — they have their own scope.
                // BUT we MUST scan for outer-scope variable references so that
                // captured variables aren't dropped before the Spawn instruction.
                // Without this, the drop inserter frees captured structs (e.g., db)
                // before the go block starts, causing use-after-free.
                self.scan_spawn_body_for_outer_uses(body);
            }
            HirExprKind::ScopeBlock { stmts } => {
                for s in stmts {
                    self.scan_stmt_for_uses(s);
                }
            }

            HirExprKind::Const(_) | HirExprKind::Global { .. } => {}
        }
    }

    /// Scan a Spawn body for outer-scope Local references to extend last_use.
    /// Only updates `last_use` — does NOT add to `needs_drop` (spawn-local
    /// variables have their own scope and should not be dropped in the outer function).
    fn scan_spawn_body_for_outer_uses(&mut self, expr: &HirExpr) {
        match &expr.kind {
            HirExprKind::Local { name } => {
                // Only update if already known (outer-scope variable).
                // This avoids adding spawn-internal variables to last_use.
                if self.needs_drop.contains(name) || self.last_use.contains_key(name) {
                    self.last_use.insert(name.clone(), self.current_idx);
                    self.last_use_span.insert(name.clone(), expr.span);
                }
            }
            HirExprKind::BinOp { lhs, rhs, .. } => {
                self.scan_spawn_body_for_outer_uses(lhs);
                self.scan_spawn_body_for_outer_uses(rhs);
            }
            HirExprKind::UnaryOp { operand, .. } => {
                self.scan_spawn_body_for_outer_uses(operand);
            }
            HirExprKind::Call { func, args } => {
                self.scan_spawn_body_for_outer_uses(func);
                for a in args {
                    self.scan_spawn_body_for_outer_uses(a);
                }
            }
            HirExprKind::MethodCall { receiver, args, .. } => {
                self.scan_spawn_body_for_outer_uses(receiver);
                for a in args {
                    self.scan_spawn_body_for_outer_uses(a);
                }
            }
            HirExprKind::Field { object, .. } => {
                self.scan_spawn_body_for_outer_uses(object);
            }
            HirExprKind::Index { object, index } => {
                self.scan_spawn_body_for_outer_uses(object);
                self.scan_spawn_body_for_outer_uses(index);
            }
            HirExprKind::Array(elems) | HirExprKind::Tuple(elems) => {
                for e in elems {
                    self.scan_spawn_body_for_outer_uses(e);
                }
            }
            HirExprKind::Map(entries) => {
                for (k, v) in entries {
                    self.scan_spawn_body_for_outer_uses(k);
                    self.scan_spawn_body_for_outer_uses(v);
                }
            }
            HirExprKind::Struct { fields, .. } => {
                for (_, v) in fields {
                    self.scan_spawn_body_for_outer_uses(v);
                }
            }
            HirExprKind::EnumVariant { payload, .. } => {
                for p in payload {
                    self.scan_spawn_body_for_outer_uses(p);
                }
            }
            HirExprKind::If {
                condition,
                then_expr,
                else_expr,
            } => {
                self.scan_spawn_body_for_outer_uses(condition);
                self.scan_spawn_body_for_outer_uses(then_expr);
                if let Some(e) = else_expr {
                    self.scan_spawn_body_for_outer_uses(e);
                }
            }
            HirExprKind::Block { stmts, expr } => {
                for s in stmts {
                    self.scan_spawn_stmt_for_outer_uses(s);
                }
                if let Some(e) = expr {
                    self.scan_spawn_body_for_outer_uses(e);
                }
            }
            HirExprKind::Match { values, arms } => {
                for v in values {
                    self.scan_spawn_body_for_outer_uses(v);
                }
                for arm in arms {
                    if let Some(g) = &arm.guard {
                        self.scan_spawn_body_for_outer_uses(g);
                    }
                    self.scan_spawn_body_for_outer_uses(&arm.body);
                }
            }
            HirExprKind::Range { start, end, .. } => {
                self.scan_spawn_body_for_outer_uses(start);
                self.scan_spawn_body_for_outer_uses(end);
            }
            HirExprKind::Ok(inner)
            | HirExprKind::Err(inner)
            | HirExprKind::Try(inner)
            | HirExprKind::Move(inner)
            | HirExprKind::Clone(inner)
            | HirExprKind::Borrow { expr: inner, .. }
            | HirExprKind::Await(inner)
            | HirExprKind::Spread(inner) => {
                self.scan_spawn_body_for_outer_uses(inner);
            }
            HirExprKind::UnwrapOrPanic {
                expr: inner,
                message,
            } => {
                self.scan_spawn_body_for_outer_uses(inner);
                self.scan_spawn_body_for_outer_uses(message);
            }
            HirExprKind::Cast { value, .. } => {
                self.scan_spawn_body_for_outer_uses(value);
            }
            HirExprKind::ScopeBlock { stmts } => {
                for s in stmts {
                    self.scan_spawn_stmt_for_outer_uses(s);
                }
            }
            // Don't recurse into nested spawns/closures
            HirExprKind::Spawn { .. } | HirExprKind::Closure { .. } => {}
            HirExprKind::Const(_) | HirExprKind::Global { .. } => {}
        }
    }

    /// Scan a statement inside a Spawn body for outer-scope uses.
    /// Does NOT add to needs_drop — spawn-local variables are the spawn's responsibility.
    fn scan_spawn_stmt_for_outer_uses(&mut self, stmt: &HirStmt) {
        match &stmt.kind {
            HirStmtKind::Let { value, .. } => {
                self.scan_spawn_body_for_outer_uses(value);
            }
            HirStmtKind::TupleLet { value, .. } => {
                self.scan_spawn_body_for_outer_uses(value);
            }
            HirStmtKind::Assign { target, value } => {
                self.scan_spawn_body_for_outer_uses(target);
                self.scan_spawn_body_for_outer_uses(value);
            }
            HirStmtKind::Expr(e) => {
                self.scan_spawn_body_for_outer_uses(e);
            }
            HirStmtKind::Return(exprs) => {
                for e in exprs {
                    self.scan_spawn_body_for_outer_uses(e);
                }
            }
            HirStmtKind::If {
                condition,
                then_block,
                else_block,
            } => {
                self.scan_spawn_body_for_outer_uses(condition);
                for s in then_block {
                    self.scan_spawn_stmt_for_outer_uses(s);
                }
                if let Some(stmts) = else_block {
                    for s in stmts {
                        self.scan_spawn_stmt_for_outer_uses(s);
                    }
                }
            }
            HirStmtKind::While {
                condition,
                body,
                increment,
            } => {
                self.scan_spawn_body_for_outer_uses(condition);
                for s in body {
                    self.scan_spawn_stmt_for_outer_uses(s);
                }
                for s in increment {
                    self.scan_spawn_stmt_for_outer_uses(s);
                }
            }
            HirStmtKind::ManualErrorExtract { expr, .. } => {
                self.scan_spawn_body_for_outer_uses(expr);
            }
            HirStmtKind::Break | HirStmtKind::Continue | HirStmtKind::Drop { .. } => {}
        }
    }

    /// Scan a closure body for outer-scope variable references.
    /// Extends `last_use` for captured variables so they aren't dropped
    /// before the closure is created (Leak 5 fix).
    /// `closure_params` are the closure's own parameters — should NOT be treated as captures.
    fn scan_closure_body_for_outer_uses(
        &mut self,
        expr: &HirExpr,
        closure_params: &FxHashSet<String>,
    ) {
        match &expr.kind {
            HirExprKind::Local { name } => {
                // Skip closure parameters — they're local to the closure
                if closure_params.contains(name) {
                    return;
                }
                // Only update if this variable is known from the outer scope
                if self.needs_drop.contains(name) || self.last_use.contains_key(name) {
                    self.last_use.insert(name.clone(), self.current_idx);
                    self.last_use_span.insert(name.clone(), expr.span);
                }
            }
            HirExprKind::BinOp { lhs, rhs, .. } => {
                self.scan_closure_body_for_outer_uses(lhs, closure_params);
                self.scan_closure_body_for_outer_uses(rhs, closure_params);
            }
            HirExprKind::UnaryOp { operand, .. } => {
                self.scan_closure_body_for_outer_uses(operand, closure_params);
            }
            HirExprKind::Call { func, args } => {
                self.scan_closure_body_for_outer_uses(func, closure_params);
                for a in args {
                    self.scan_closure_body_for_outer_uses(a, closure_params);
                }
            }
            HirExprKind::MethodCall { receiver, args, .. } => {
                self.scan_closure_body_for_outer_uses(receiver, closure_params);
                for a in args {
                    self.scan_closure_body_for_outer_uses(a, closure_params);
                }
            }
            HirExprKind::Field { object, .. } => {
                self.scan_closure_body_for_outer_uses(object, closure_params);
            }
            HirExprKind::Index { object, index } => {
                self.scan_closure_body_for_outer_uses(object, closure_params);
                self.scan_closure_body_for_outer_uses(index, closure_params);
            }
            HirExprKind::Array(elems) | HirExprKind::Tuple(elems) => {
                for e in elems {
                    self.scan_closure_body_for_outer_uses(e, closure_params);
                }
            }
            HirExprKind::Map(entries) => {
                for (k, v) in entries {
                    self.scan_closure_body_for_outer_uses(k, closure_params);
                    self.scan_closure_body_for_outer_uses(v, closure_params);
                }
            }
            HirExprKind::Struct { fields, .. } => {
                for (_, v) in fields {
                    self.scan_closure_body_for_outer_uses(v, closure_params);
                }
            }
            HirExprKind::EnumVariant { payload, .. } => {
                for p in payload {
                    self.scan_closure_body_for_outer_uses(p, closure_params);
                }
            }
            HirExprKind::If {
                condition,
                then_expr,
                else_expr,
            } => {
                self.scan_closure_body_for_outer_uses(condition, closure_params);
                self.scan_closure_body_for_outer_uses(then_expr, closure_params);
                if let Some(e) = else_expr {
                    self.scan_closure_body_for_outer_uses(e, closure_params);
                }
            }
            HirExprKind::Block { stmts, expr } => {
                for s in stmts {
                    self.scan_closure_stmt_for_outer_uses(s, closure_params);
                }
                if let Some(e) = expr {
                    self.scan_closure_body_for_outer_uses(e, closure_params);
                }
            }
            HirExprKind::Match { values, arms } => {
                for v in values {
                    self.scan_closure_body_for_outer_uses(v, closure_params);
                }
                for arm in arms {
                    if let Some(g) = &arm.guard {
                        self.scan_closure_body_for_outer_uses(g, closure_params);
                    }
                    self.scan_closure_body_for_outer_uses(&arm.body, closure_params);
                }
            }
            HirExprKind::Range { start, end, .. } => {
                self.scan_closure_body_for_outer_uses(start, closure_params);
                self.scan_closure_body_for_outer_uses(end, closure_params);
            }
            HirExprKind::Ok(inner)
            | HirExprKind::Err(inner)
            | HirExprKind::Try(inner)
            | HirExprKind::Move(inner)
            | HirExprKind::Clone(inner)
            | HirExprKind::Borrow { expr: inner, .. }
            | HirExprKind::Await(inner)
            | HirExprKind::Spread(inner) => {
                self.scan_closure_body_for_outer_uses(inner, closure_params);
            }
            HirExprKind::UnwrapOrPanic {
                expr: inner,
                message,
            } => {
                self.scan_closure_body_for_outer_uses(inner, closure_params);
                self.scan_closure_body_for_outer_uses(message, closure_params);
            }
            HirExprKind::Cast { value, .. } => {
                self.scan_closure_body_for_outer_uses(value, closure_params);
            }
            HirExprKind::ScopeBlock { stmts } => {
                for s in stmts {
                    self.scan_closure_stmt_for_outer_uses(s, closure_params);
                }
            }
            // Don't recurse into nested closures/spawns
            HirExprKind::Spawn { .. } | HirExprKind::Closure { .. } => {}
            HirExprKind::Const(_) | HirExprKind::Global { .. } => {}
        }
    }

    /// Scan a statement inside a closure body for outer-scope uses.
    fn scan_closure_stmt_for_outer_uses(
        &mut self,
        stmt: &HirStmt,
        closure_params: &FxHashSet<String>,
    ) {
        match &stmt.kind {
            HirStmtKind::Let { value, .. } => {
                self.scan_closure_body_for_outer_uses(value, closure_params);
            }
            HirStmtKind::TupleLet { value, .. } => {
                self.scan_closure_body_for_outer_uses(value, closure_params);
            }
            HirStmtKind::Assign { target, value } => {
                self.scan_closure_body_for_outer_uses(target, closure_params);
                self.scan_closure_body_for_outer_uses(value, closure_params);
            }
            HirStmtKind::Expr(e) => {
                self.scan_closure_body_for_outer_uses(e, closure_params);
            }
            HirStmtKind::Return(exprs) => {
                for e in exprs {
                    self.scan_closure_body_for_outer_uses(e, closure_params);
                }
            }
            HirStmtKind::If {
                condition,
                then_block,
                else_block,
            } => {
                self.scan_closure_body_for_outer_uses(condition, closure_params);
                for s in then_block {
                    self.scan_closure_stmt_for_outer_uses(s, closure_params);
                }
                if let Some(stmts) = else_block {
                    for s in stmts {
                        self.scan_closure_stmt_for_outer_uses(s, closure_params);
                    }
                }
            }
            HirStmtKind::While {
                condition,
                body,
                increment,
            } => {
                self.scan_closure_body_for_outer_uses(condition, closure_params);
                for s in body {
                    self.scan_closure_stmt_for_outer_uses(s, closure_params);
                }
                for s in increment {
                    self.scan_closure_stmt_for_outer_uses(s, closure_params);
                }
            }
            HirStmtKind::ManualErrorExtract { expr, .. } => {
                self.scan_closure_body_for_outer_uses(expr, closure_params);
            }
            HirStmtKind::Break | HirStmtKind::Continue | HirStmtKind::Drop { .. } => {}
        }
    }

    fn scan_match_pattern_for_uses(&mut self, p: &doo_hir::HirMatchPattern) {
        match p {
            doo_hir::HirMatchPattern::Literal(e) | doo_hir::HirMatchPattern::Condition(e) => {
                self.scan_expr_for_uses(e)
            }
            doo_hir::HirMatchPattern::Wildcard
            | doo_hir::HirMatchPattern::EnumVariant { .. }
            | doo_hir::HirMatchPattern::EnumVariantPayload { .. }
            | doo_hir::HirMatchPattern::Rest(_) => {}
            doo_hir::HirMatchPattern::Tuple(parts) | doo_hir::HirMatchPattern::Array(parts) => {
                for x in parts {
                    self.scan_match_pattern_for_uses(x);
                }
            }
            doo_hir::HirMatchPattern::Struct { fields, .. } => {
                for (_, p) in fields {
                    self.scan_match_pattern_for_uses(p);
                }
            }
        }
    }

    /// Compute which drops to insert and where.
    fn compute_drops(&self) -> Vec<(usize, String)> {
        let mut drops = Vec::new();

        for (name, &last_idx) in &self.last_use {
            // Only insert drops for non-primitive variables
            if !self.needs_drop.contains(name) {
                continue;
            }
            // Body-declared bindings release at their body's end
            // (pass 5) — the flat top-level index would land the drop
            // outside the loop (the loop-body drop defect).
            if self.body_locals.contains(name) {
                continue;
            }
            // A fallback consumed by `??` releases with its view below.
            if self
                .extended_fallbacks
                .iter()
                .any(|(fb, view)| fb == name && self.extended_drop_pos(fb, view).is_some())
            {
                continue;
            }

            // CRITICAL: Don't drop variables whose last use was a Move
            // When a variable is moved, ownership is transferred - no drop needed
            if let Some(ownership_results) = self.ownership_results {
                if let Some(span) = self.last_use_span.get(name) {
                    if let Some(decision) =
                        ownership_results.get_decision(&self.current_function, name, *span)
                    {
                        if matches!(decision, Decision::Move) {
                            // Variable was moved at its last use - skip drop
                            continue;
                        }
                    }
                }
            }

            drops.push((last_idx + 1, name.clone()));
        }

        // Consumed `??` fallbacks of view bindings release at the
        // view's last use (Rust's temporary lifetime extension).
        for (fb, view) in &self.extended_fallbacks {
            if std::env::var("DOO_DEBUG_TEMPS").is_ok() {
                eprintln!("[ext] fb={} view={} pos={:?}", fb, view, self.extended_drop_pos(fb, view));
            }
            if let Some(pos) = self.extended_drop_pos(fb, view) {
                drops.push((pos + 1, fb.clone()));
            }
        }

        // Sort by position (descending) for safe insertion
        drops.sort_by(|a, b| b.0.cmp(&a.0));
        drops
    }

    /// The bindings whose storage a borrowed binding's initializer
    /// reads: a `@borrow` method's receiver, an index-get's receiver,
    /// an explicit borrow, a coalesce's left side, or another view.
    fn view_sources_of(
        value: &HirExpr,
        known: &FxHashMap<String, Vec<String>>,
    ) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let mut push = |n: &str, out: &mut Vec<String>| {
            if !out.iter().any(|x| x == n) {
                out.push(n.to_string());
            }
        };
        match &value.kind {
            HirExprKind::MethodCall { receiver, .. } => {
                if let HirExprKind::Local { name } = &receiver.kind {
                    push(name, &mut out);
                }
            }
            // After monomorphization a method call is a plain call to
            // `_method_<Type>_<name>_<..>` with the receiver as the
            // first argument; the index-get lang items have the same
            // shape. A borrowed binding's initializer views its receiver.
            HirExprKind::Call { func, args } => {
                let callee = match &func.kind {
                    HirExprKind::Local { name } | HirExprKind::Global { name } => {
                        Some(name.as_str())
                    }
                    _ => None,
                };
                let is_receiver_call = callee.is_some_and(|n| {
                    n.starts_with("_method_") || n == "IndexGet" || n == "MapIndexGet"
                });
                if is_receiver_call {
                    if let Some(HirExprKind::Local { name }) = args.first().map(|a| &a.kind) {
                        push(name, &mut out);
                    }
                }
            }
            HirExprKind::Index { object, .. } => {
                if let HirExprKind::Local { name } = &object.kind {
                    push(name, &mut out);
                }
            }
            HirExprKind::Borrow { expr, .. } => {
                if let HirExprKind::Local { name } = &expr.kind {
                    push(name, &mut out);
                    if let Some(srcs) = known.get(name) {
                        for s in srcs {
                            push(s, &mut out);
                        }
                    }
                }
            }
            HirExprKind::Local { name } => {
                if let Some(srcs) = known.get(name) {
                    for s in srcs {
                        push(s, &mut out);
                    }
                }
            }
            HirExprKind::BinOp { op, lhs, .. }
                if matches!(op, doo_hir::types::HirBinOp::NullCoalesce) =>
            {
                for s in Self::view_sources_of(lhs, known) {
                    push(&s, &mut out);
                }
            }
            _ => {}
        }
        out
    }

    /// The fallback binding of a `view ?? fb` initializer.
    fn coalesce_fallback_source(value: &HirExpr) -> Option<Vec<String>> {
        if let HirExprKind::BinOp { op, rhs, .. } = &value.kind {
            if matches!(op, doo_hir::types::HirBinOp::NullCoalesce) {
                if let HirExprKind::Local { name } = &rhs.kind {
                    return Some(vec![name.clone()]);
                }
            }
        }
        None
    }

    /// Where a consumed coalesce fallback releases: after the last
    /// use of the view it backs (and after its own last use). `None`
    /// when the view is never used — the fallback then keeps its
    /// ordinary drop (own last use / hoist-block end).
    fn extended_drop_pos(&self, fb: &str, view: &str) -> Option<usize> {
        let view_last = *self.last_use.get(view)?;
        if self.body_locals.contains(fb) {
            return None;
        }
        let own = self.last_use.get(fb).copied().unwrap_or(0);
        Some(view_last.max(own))
    }

    /// The statement that releases `name`: a normal Drop for every
    /// type, EXCEPT heap-Str bindings — those free explicitly (their
    /// generic Drop is a no-op by the static/borrowed string rule).
    fn drop_stmt_for(&self, name: &str) -> HirStmt {
        if self.heap_str_bindings.contains(name) {
            return HirStmt::new(
                HirStmtKind::Expr(HirExpr::new(
                    HirExprKind::MethodCall {
                        receiver: Box::new(HirExpr::new(
                            HirExprKind::Local {
                                name: "Mem".to_string(),
                            },
                            Span::dummy(),
                        )),
                        method: "Free".to_string(),
                        args: vec![HirExpr::new(
                            HirExprKind::Local {
                                name: name.to_string(),
                            },
                            Span::dummy(),
                        )],
                    },
                    Span::dummy(),
                )),
                Span::dummy(),
            );
        }
        HirStmt::new(HirStmtKind::Drop { name: name.to_string() }, Span::dummy())
    }

    /// Collect bindings initialized with OWNED heap strings: concat/
    /// interpolation results and Str-returning calls (the owned-return
    /// contract). Literals stay static; identifiers propagate their
    /// source's provenance (moves transfer ownership).
    fn collect_heap_str_bindings(&mut self, stmts: &[HirStmt]) {
        for stmt in stmts {
            if let HirStmtKind::Let { name, value, type_id, .. } = &stmt.kind {
                let ty_str = type_id
                    .or(value.type_id)
                    .and_then(|t| self.registry.get(t))
                    .map(|i| matches!(i.kind, TypeKind::Str));
                if ty_str == Some(true) {
                    if self.hir_str_expr_is_heap(value, &mut FxHashSet::default()) {
                        self.heap_str_bindings.insert(name.clone());
                    }
                }
                // Nested statements (the hoist blocks, if/while bodies)
                // hold more lets.
                self.collect_heap_str_bindings_in_expr(value);
            }
            // If / While / Block bodies recurse.
            match &stmt.kind {
                HirStmtKind::If {
                    then_block,
                    else_block,
                    ..
                } => {
                    self.collect_heap_str_bindings(then_block);
                    if let Some(e) = else_block {
                        self.collect_heap_str_bindings(e);
                    }
                }
                HirStmtKind::While { body, .. } => self.collect_heap_str_bindings(body),
                HirStmtKind::Expr(e) => self.collect_heap_str_bindings_in_expr(e),
                _ => {}
            }
        }
    }

    /// Recurse into expression blocks (`HirExprKind::Block`) for
    /// nested let statements (the hoist wrapper produces these).
    fn collect_heap_str_bindings_in_expr(&mut self, expr: &HirExpr) {
        if let HirExprKind::Block { stmts, .. } = &expr.kind {
            self.collect_heap_str_bindings(stmts);
        }
    }

    /// HIR-level Str provenance: does this expression materialize an
    /// owned heap string?
    fn hir_str_expr_is_heap(&self, expr: &HirExpr, visited: &mut FxHashSet<String>) -> bool {
        match &expr.kind {
            HirExprKind::Const(doo_hir::types::ConstValue::Str(_)) => false,
            HirExprKind::BinOp { op, .. }
                if matches!(op, doo_hir::types::HirBinOp::Add) =>
            {
                true
            }
            // `a ?? b`: the result is either the payload or the
            // fallback. Both are heap-ified at lowering when Str-typed
            // (Some(static) payloads and static fallbacks get a + ""
            // owned clone), so the coalesce result is uniformly heap
            // exactly when the fallback is.
            HirExprKind::BinOp {
                op,
                rhs,
                ..
            } if matches!(op, doo_hir::types::HirBinOp::NullCoalesce) => {
                self.hir_str_expr_is_heap(rhs, visited)
            }
            HirExprKind::Call { .. } | HirExprKind::MethodCall { .. } => true,
            // A cast TO Str from a word-like primitive runs a runtime
            // conversion (doo_int_to_str & friends) whose result is a
            // fresh heap buffer. A same-type Str cast is a no-op, and
            // pointer-represented sources (structs, collections,
            // optionals) format as a rodata type-name constant — both
            // stay static.
            HirExprKind::Cast { value, to_type } => {
                let str_ty = doo_core::types::builtin::STR;
                if *to_type != str_ty {
                    return false;
                }
                match value.type_id.and_then(|t| self.registry.get(t)) {
                    Some(info) => matches!(
                        info.kind,
                        TypeKind::Int
                            | TypeKind::Int8
                            | TypeKind::Int16
                            | TypeKind::Int32
                            | TypeKind::Int64
                            | TypeKind::UInt8
                            | TypeKind::UInt16
                            | TypeKind::UInt32
                            | TypeKind::UInt64
                            | TypeKind::UInt
                            | TypeKind::Float32
                            | TypeKind::Float64
                            | TypeKind::Bool
                            | TypeKind::Char
                    ),
                    None => false,
                }
            }
            HirExprKind::Local { name } => {
                if !visited.insert(name.clone()) {
                    return false;
                }
                // Identifier: the binding's own provenance, resolved
                // from the collected set (declarations precede uses in
                // a function body for this purpose).
                self.heap_str_bindings.contains(name)
            }
            _ => false,
        }
    }

    /// Apply drop insertions to statement list.
    fn apply_drops(&self, stmts: &mut Vec<HirStmt>, drops: Vec<(usize, String)>) {
        for (idx, name) in drops {
            if idx <= stmts.len() {
                let drop_stmt = self.drop_stmt_for(&name);
                stmts.insert(idx, drop_stmt);
            }
        }
    }

    /// Insert cleanup drops before return statements in nested blocks.
    ///
    /// When a function has:
    /// ```text
    /// let arr = [1, 2, 3]
    /// if condition {
    ///     return 0   // arr not dropped here!
    /// }
    /// // drop(arr) is here, but early return skips it
    /// ```
    ///
    /// This pass scans the entire statement tree and inserts drops for all
    /// `dropped_vars` before each Return statement, skipping variables that
    /// appear in the return expression or have already been dropped on this path.
    fn insert_early_return_drops(
        stmts: &mut Vec<HirStmt>,
        dropped_vars: &FxHashSet<String>,
        heap_str: &FxHashSet<String>,
    ) {
        // Collect which variables have already been dropped at the top level
        // (from the Pass 2 `apply_drops`). We only need to insert extra drops
        // for returns that appear INSIDE nested blocks (if/while), because
        // top-level returns are already after their scheduled drops.
        let mut already_dropped_at_top: FxHashSet<String> = FxHashSet::default();

        let mut i = 0;
        while i < stmts.len() {
            match &stmts[i].kind {
                HirStmtKind::Drop { name } => {
                    already_dropped_at_top.insert(name.clone());
                    i += 1;
                }
                HirStmtKind::If {
                    then_block: _,
                    else_block: _,
                    ..
                } => {
                    // Variables NOT yet dropped at this point in the top-level flow
                    let still_alive: FxHashSet<String> = dropped_vars
                        .difference(&already_dropped_at_top)
                        .cloned()
                        .collect();

                    // Recurse into both branches to insert drops before returns
                    if let HirStmtKind::If {
                        then_block,
                        else_block,
                        ..
                    } = &mut stmts[i].kind
                    {
                        Self::insert_drops_before_returns_recursive(then_block, &still_alive, heap_str);
                        if let Some(else_stmts) = else_block {
                            Self::insert_drops_before_returns_recursive(else_stmts, &still_alive, heap_str);
                        }
                    }
                    i += 1;
                }
                HirStmtKind::While { .. } => {
                    let still_alive: FxHashSet<String> = dropped_vars
                        .difference(&already_dropped_at_top)
                        .cloned()
                        .collect();

                    if let HirStmtKind::While { body, .. } = &mut stmts[i].kind {
                        Self::insert_drops_before_returns_recursive(body, &still_alive, heap_str);
                    }
                    i += 1;
                }
                _ => {
                    i += 1;
                }
            }
        }
    }

    /// Recursively scan nested blocks for Return statements and insert drops before them.
    fn insert_drops_before_returns_recursive(
        stmts: &mut Vec<HirStmt>,
        live_vars: &FxHashSet<String>,
        heap_str: &FxHashSet<String>,
    ) {
        let mut i = 0;
        while i < stmts.len() {
            match &stmts[i].kind {
                HirStmtKind::Return(values) => {
                    // Collect variable names used in the return expression
                    let mut returned_names = FxHashSet::default();
                    for v in values {
                        Self::collect_local_names(v, &mut returned_names);
                    }

                    // Insert drops for all live variables NOT in the return expression
                    let mut drop_count = 0;
                    for name in live_vars {
                        if !returned_names.contains(name) {
                            let drop_stmt = if heap_str.contains(name) {
                                HirStmt::new(
                                    HirStmtKind::Expr(HirExpr::new(
                                        HirExprKind::MethodCall {
                                            receiver: Box::new(HirExpr::new(
                                                HirExprKind::Local {
                                                    name: "Mem".to_string(),
                                                },
                                                Span::dummy(),
                                            )),
                                            method: "Free".to_string(),
                                            args: vec![HirExpr::new(
                                                HirExprKind::Local {
                                                    name: name.clone(),
                                                },
                                                Span::dummy(),
                                            )],
                                        },
                                        Span::dummy(),
                                    )),
                                    Span::dummy(),
                                )
                            } else {
                                HirStmt::new(
                                    HirStmtKind::Drop { name: name.clone() },
                                    Span::dummy(),
                                )
                            };
                            stmts.insert(i + drop_count, drop_stmt);
                            drop_count += 1;
                        }
                    }
                    i += drop_count + 1; // Skip past inserted drops + the return
                }
                HirStmtKind::If {
                    then_block: _,
                    else_block: _,
                    ..
                } => {
                    // Recurse deeper
                    if let HirStmtKind::If {
                        then_block,
                        else_block,
                        ..
                    } = &mut stmts[i].kind
                    {
                        Self::insert_drops_before_returns_recursive(then_block, live_vars, heap_str);
                        if let Some(else_stmts) = else_block {
                            Self::insert_drops_before_returns_recursive(else_stmts, live_vars, heap_str);
                        }
                    }
                    i += 1;
                }
                HirStmtKind::While { .. } => {
                    if let HirStmtKind::While { body, .. } = &mut stmts[i].kind {
                        Self::insert_drops_before_returns_recursive(body, live_vars, heap_str);
                    }
                    i += 1;
                }
                _ => {
                    i += 1;
                }
            }
        }
    }

    /// Collect all `Local` variable names referenced in an expression.
    fn collect_local_names(expr: &HirExpr, names: &mut FxHashSet<String>) {
        match &expr.kind {
            HirExprKind::Local { name } => {
                names.insert(name.clone());
            }
            HirExprKind::BinOp { lhs, rhs, .. } => {
                Self::collect_local_names(lhs, names);
                Self::collect_local_names(rhs, names);
            }
            HirExprKind::UnaryOp { operand, .. } => {
                Self::collect_local_names(operand, names);
            }
            HirExprKind::Call { func, args } => {
                Self::collect_local_names(func, names);
                for a in args {
                    Self::collect_local_names(a, names);
                }
            }
            HirExprKind::MethodCall { receiver, args, .. } => {
                Self::collect_local_names(receiver, names);
                for a in args {
                    Self::collect_local_names(a, names);
                }
            }
            HirExprKind::Field { object, .. } => {
                Self::collect_local_names(object, names);
            }
            HirExprKind::Index { object, index } => {
                Self::collect_local_names(object, names);
                Self::collect_local_names(index, names);
            }
            HirExprKind::If {
                condition,
                then_expr,
                else_expr,
            } => {
                Self::collect_local_names(condition, names);
                Self::collect_local_names(then_expr, names);
                if let Some(e) = else_expr {
                    Self::collect_local_names(e, names);
                }
            }
            HirExprKind::Ok(inner)
            | HirExprKind::Err(inner)
            | HirExprKind::Try(inner)
            | HirExprKind::Move(inner)
            | HirExprKind::Clone(inner)
            | HirExprKind::Await(inner)
            | HirExprKind::Spread(inner) => {
                Self::collect_local_names(inner, names);
            }
            HirExprKind::Borrow { expr: inner, .. } => {
                Self::collect_local_names(inner, names);
            }
            HirExprKind::Cast { value, .. } => {
                Self::collect_local_names(value, names);
            }
            HirExprKind::Array(elems) | HirExprKind::Tuple(elems) => {
                for e in elems {
                    Self::collect_local_names(e, names);
                }
            }
            HirExprKind::Struct { fields, .. } => {
                for (_, v) in fields {
                    Self::collect_local_names(v, names);
                }
            }
            _ => {}
        }
    }
}

/// Drop insertion for THIR functions.
///
/// Inserts explicit `Drop { name, ty }` statements at ownership end points.
///
/// 1. Find last use of each variable (liveness analysis)
/// 2. Check if last use was a Move (ownership transferred)
/// 3. If NOT moved AND type needs Drop → insert Drop after last use
/// 4. For control flow, drop at earliest exit point on each path
/// 5. At scope end, drop all remaining owned variables in reverse declaration order
pub struct ThirDropInserter<'a> {
    registry: &'a TypeRegistry,
    /// Last use index for each variable.
    last_use: rustc_hash::FxHashMap<String, usize>,
    /// Declaration order (for reverse-order drops).
    declaration_order: Vec<(String, doo_core::types::TypeId)>,
    /// Variables that need Drop (non-Copy types).
    needs_drop_set: rustc_hash::FxHashSet<String>,
    /// Current statement index.
    current_idx: usize,
    /// Ownership results to check for Move decisions.
    ownership_results: &'a ThirOwnershipResults,
    /// Whether a type has a custom drop() implementation.
    custom_drop_types: rustc_hash::FxHashSet<String>,
}

impl<'a> ThirDropInserter<'a> {
    /// Create a new THIR drop inserter.
    pub fn new(registry: &'a TypeRegistry, ownership_results: &'a ThirOwnershipResults) -> Self {
        Self {
            registry,
            last_use: rustc_hash::FxHashMap::default(),
            declaration_order: Vec::new(),
            needs_drop_set: rustc_hash::FxHashSet::default(),
            current_idx: 0,
            ownership_results,
            custom_drop_types: rustc_hash::FxHashSet::default(),
        }
    }

    /// Insert drops into a THIR function.
    pub fn insert_drops(&mut self, func: &mut ThirFunction) {
        self.last_use.clear();
        self.declaration_order.clear();
        self.needs_drop_set.clear();
        self.current_idx = 0;

        // (Parameters are not drop-registered: the call ABI borrows
        // caller slots; see the note in the HIR inserter.)
        // Pass 1: Find last uses and declaration order
        for stmt in &func.body {
            self.scan_stmt(stmt);
            self.current_idx += 1;
        }

        // Pass 2: Compute which variables need drops
        let drops = self.compute_drops();

        // Pass 3: Insert drops
        self.apply_drops(&mut func.body, drops);

        // Pass 4: Insert scope-end drops in reverse declaration order
        self.insert_scope_end_drops(&mut func.body);

        // Pass 5: Insert drops before early returns in nested blocks
        let dropped: rustc_hash::FxHashSet<String> = self.needs_drop_set.clone();
        self.insert_early_return_drops_thir(&mut func.body, &dropped);
    }

    fn scan_stmt(&mut self, stmt: &ThirStmt) {
        match &stmt.kind {
            ThirStmtKind::Let {
                name, ty, value, ..
            } => {
                if needs_drop(*ty, self.registry) {
                    self.needs_drop_set.insert(name.clone());
                }
                self.declaration_order.push((name.clone(), *ty));
                self.scan_expr(value);
            }
            ThirStmtKind::Const { name, ty, value } => {
                self.declaration_order.push((name.clone(), *ty));
                self.scan_expr(value);
            }
            ThirStmtKind::Expr(expr) => self.scan_expr(expr),
            ThirStmtKind::Assign { target, value } => {
                self.scan_expr(target);
                self.scan_expr(value);
            }
            ThirStmtKind::Return(opt_expr) => {
                if let Some(e) = opt_expr {
                    self.scan_expr(e);
                }
            }
            ThirStmtKind::While {
                cond,
                body,
                increment,
            } => {
                self.scan_expr(cond);
                for s in body {
                    self.scan_stmt(s);
                }
                for s in increment {
                    self.scan_stmt(s);
                }
            }
            ThirStmtKind::Loop { body } => {
                for s in body {
                    self.scan_stmt(s);
                }
            }
            ThirStmtKind::Go { expr } => self.scan_expr(expr),
            ThirStmtKind::Scope { stmts } => {
                for s in stmts {
                    self.scan_stmt(s);
                }
            }
            ThirStmtKind::TupleLet {
                names,
                type_ids,
                value,
                ..
            } => {
                for (n, t) in names.iter().zip(type_ids.iter()) {
                    if needs_drop(*t, self.registry) {
                        self.needs_drop_set.insert(n.clone());
                    }
                    self.declaration_order.push((n.clone(), *t));
                }
                self.scan_expr(value);
            }
            ThirStmtKind::ManualErrorExtract { expr, .. } => {
                self.scan_expr(expr);
            }
            ThirStmtKind::Break(opt_expr) => {
                if let Some(e) = opt_expr {
                    self.scan_expr(e);
                }
            }
            ThirStmtKind::Continue | ThirStmtKind::Drop { .. } => {}
        }
    }

    fn scan_expr(&mut self, expr: &ThirExpr) {
        match &expr.kind {
            ThirExprKind::Var(name) => {
                self.last_use.insert(name.clone(), self.current_idx);
            }
            ThirExprKind::Binary { lhs, rhs, .. } => {
                self.scan_expr(lhs);
                self.scan_expr(rhs);
            }
            ThirExprKind::Unary { expr, .. } => self.scan_expr(expr),
            ThirExprKind::Call { func, args } => {
                self.scan_expr(func);
                for a in args {
                    self.scan_expr(a);
                }
            }
            ThirExprKind::MethodCall { receiver, args, .. } => {
                self.scan_expr(receiver);
                for a in args {
                    self.scan_expr(a);
                }
            }
            ThirExprKind::FieldAccess { object, .. } => self.scan_expr(object),
            ThirExprKind::Index { object, index } => {
                self.scan_expr(object);
                self.scan_expr(index);
            }
            ThirExprKind::ArrayLiteral(elements) => {
                for e in elements {
                    self.scan_expr(e);
                }
            }
            ThirExprKind::MapLiteral(entries) => {
                for (k, v) in entries {
                    self.scan_expr(k);
                    self.scan_expr(v);
                }
            }
            ThirExprKind::StructLiteral { fields, .. } => {
                for (_, v) in fields {
                    self.scan_expr(v);
                }
            }
            ThirExprKind::EnumVariant { payload, .. } => {
                for p in payload {
                    self.scan_expr(p);
                }
            }
            ThirExprKind::Tuple(elements) => {
                for e in elements {
                    self.scan_expr(e);
                }
            }
            ThirExprKind::Spread(inner) => self.scan_expr(inner),
            ThirExprKind::If { cond, then, else_ } => {
                self.scan_expr(cond);
                self.scan_expr(then);
                if let Some(e) = else_ {
                    self.scan_expr(e);
                }
            }
            ThirExprKind::Match { expr, arms } => {
                self.scan_expr(expr);
                for arm in arms {
                    if let Some(g) = &arm.guard {
                        self.scan_expr(g);
                    }
                    self.scan_expr(&arm.body);
                }
            }
            ThirExprKind::Block(stmts, tail) => {
                for s in stmts {
                    self.scan_stmt(s);
                }
                if let Some(e) = tail {
                    self.scan_expr(e);
                }
            }
            ThirExprKind::Range { start, end, .. } => {
                if let Some(s) = start {
                    self.scan_expr(s);
                }
                if let Some(e) = end {
                    self.scan_expr(e);
                }
            }
            ThirExprKind::Ok(inner)
            | ThirExprKind::Err(inner)
            | ThirExprKind::Try(inner)
            | ThirExprKind::Move(inner)
            | ThirExprKind::Clone(inner)
            | ThirExprKind::Async(inner)
            | ThirExprKind::Await(inner)
            | ThirExprKind::Spawn(inner) => {
                self.scan_expr(inner);
            }
            ThirExprKind::Borrow { expr, .. } => self.scan_expr(expr),
            ThirExprKind::Closure { body, .. } => self.scan_expr(body),
            ThirExprKind::Cast { value, .. } => self.scan_expr(value),
            ThirExprKind::UnwrapOrPanic { expr, message } => {
                self.scan_expr(expr);
                self.scan_expr(message);
            }
            ThirExprKind::ScopeBlock { stmts } => {
                for s in stmts {
                    self.scan_stmt(s);
                }
            }
            ThirExprKind::Literal(_) => {}
        }
    }

    /// Compute which drops to insert and where.
    ///
    /// Rules:
    /// - Skip variables whose last use was a Move (ownership transferred)
    /// - Skip Copy types (no Drop needed)
    /// - Insert Drop after last use for non-Copy, non-moved variables
    fn compute_drops(&self) -> Vec<(usize, String, doo_core::types::TypeId)> {
        let mut drops = Vec::new();

        for (name, ty) in &self.declaration_order {
            if !self.needs_drop_set.contains(name) {
                continue;
            }

            // Skip moved values — old owner doesn't drop (MMM Part IV §4)
            if self.ownership_results.is_moved(name) {
                continue;
            }

            if let Some(&last_idx) = self.last_use.get(name) {
                drops.push((last_idx + 1, name.clone(), *ty));
            }
        }

        // Sort by position (descending) for safe insertion
        drops.sort_by(|a, b| b.0.cmp(&a.0));
        drops
    }

    fn apply_drops(
        &self,
        stmts: &mut Vec<ThirStmt>,
        drops: Vec<(usize, String, doo_core::types::TypeId)>,
    ) {
        for (idx, name, ty) in drops {
            if idx <= stmts.len() {
                let drop_stmt = ThirStmt {
                    kind: ThirStmtKind::Drop { name, ty },
                    span: Span::dummy(),
                };
                stmts.insert(idx, drop_stmt);
            }
        }
    }

    /// Insert drops for all remaining owned variables at scope end,
    /// in REVERSE declaration order (MMM Part IV §3).
    fn insert_scope_end_drops(&self, stmts: &mut Vec<ThirStmt>) {
        let mut end_drops: Vec<(String, doo_core::types::TypeId)> = self
            .declaration_order
            .iter()
            .filter(|(name, ty)| {
                self.needs_drop_set.contains(name)
                    && !self.ownership_results.is_moved(name)
                    && !self.last_use.contains_key(name)
            })
            .map(|(n, t)| (n.clone(), *t))
            .collect();

        // Reverse declaration order: drop b, then a (MMM Part IV §3)
        end_drops.reverse();

        for (name, ty) in end_drops {
            let drop_stmt = ThirStmt {
                kind: ThirStmtKind::Drop { name, ty },
                span: Span::dummy(),
            };
            stmts.push(drop_stmt);
        }
    }

    /// Insert cleanup drops before Return statements in nested blocks.
    ///
    /// When a function has an early return inside a nested block (if/while),
    /// all owned locals must be dropped before the return executes.
    fn insert_early_return_drops_thir(
        &self,
        stmts: &mut Vec<ThirStmt>,
        live_vars: &rustc_hash::FxHashSet<String>,
    ) {
        let mut i = 0;
        while i < stmts.len() {
            match &stmts[i].kind {
                ThirStmtKind::Return(values) => {
                    // Collect variable names used in the return expression
                    let mut returned = rustc_hash::FxHashSet::default();
                    for v in values {
                        Self::collect_var_names_thir(v, &mut returned);
                    }

                    // Insert drops for all live variables not in the return
                    let mut drop_count = 0;
                    for (name, ty) in self.declaration_order.iter().rev() {
                        if live_vars.contains(name)
                            && !returned.contains(name)
                            && self.needs_drop_set.contains(name)
                            && !self.ownership_results.is_moved(name)
                        {
                            let drop_stmt = ThirStmt {
                                kind: ThirStmtKind::Drop {
                                    name: name.clone(),
                                    ty: *ty,
                                },
                                span: Span::dummy(),
                            };
                            stmts.insert(i + drop_count, drop_stmt);
                            drop_count += 1;
                        }
                    }
                    i += drop_count + 1;
                }
                ThirStmtKind::While { .. } => {
                    if let ThirStmtKind::While { body, .. } = &mut stmts[i].kind {
                        self.insert_early_return_drops_thir(body, live_vars);
                    }
                    i += 1;
                }
                ThirStmtKind::Scope { .. } => {
                    if let ThirStmtKind::Scope { stmts: inner } = &mut stmts[i].kind {
                        self.insert_early_return_drops_thir(inner, live_vars);
                    }
                    i += 1;
                }
                _ => {
                    i += 1;
                }
            }
        }
    }

    /// Collect all variable names referenced in a THIR expression.
    fn collect_var_names_thir(expr: &ThirExpr, names: &mut rustc_hash::FxHashSet<String>) {
        match &expr.kind {
            ThirExprKind::Var(name) => {
                names.insert(name.clone());
            }
            ThirExprKind::Binary { lhs, rhs, .. } => {
                Self::collect_var_names_thir(lhs, names);
                Self::collect_var_names_thir(rhs, names);
            }
            ThirExprKind::Unary { expr, .. } => {
                Self::collect_var_names_thir(expr, names);
            }
            ThirExprKind::Call { func, args } => {
                Self::collect_var_names_thir(func, names);
                for a in args {
                    Self::collect_var_names_thir(a, names);
                }
            }
            ThirExprKind::MethodCall { receiver, args, .. } => {
                Self::collect_var_names_thir(receiver, names);
                for a in args {
                    Self::collect_var_names_thir(a, names);
                }
            }
            ThirExprKind::FieldAccess { object, .. } => {
                Self::collect_var_names_thir(object, names);
            }
            ThirExprKind::Index { object, index } => {
                Self::collect_var_names_thir(object, names);
                Self::collect_var_names_thir(index, names);
            }
            ThirExprKind::If { cond, then, else_ } => {
                Self::collect_var_names_thir(cond, names);
                Self::collect_var_names_thir(then, names);
                if let Some(e) = else_ {
                    Self::collect_var_names_thir(e, names);
                }
            }
            ThirExprKind::Match { expr, arms } => {
                Self::collect_var_names_thir(expr, names);
                for arm in arms {
                    if let Some(g) = &arm.guard {
                        Self::collect_var_names_thir(g, names);
                    }
                    Self::collect_var_names_thir(&arm.body, names);
                }
            }
            ThirExprKind::Block(stmts, tail) => {
                for _s in stmts {
                    // Blocks can contain Let statements that introduce new vars
                }
                if let Some(e) = tail {
                    Self::collect_var_names_thir(e, names);
                }
            }
            ThirExprKind::Ok(inner)
            | ThirExprKind::Err(inner)
            | ThirExprKind::Try(inner)
            | ThirExprKind::Move(inner)
            | ThirExprKind::Clone(inner)
            | ThirExprKind::Async(inner)
            | ThirExprKind::Await(inner)
            | ThirExprKind::Spawn(inner)
            | ThirExprKind::Spread(inner) => {
                Self::collect_var_names_thir(inner, names);
            }
            ThirExprKind::Borrow { expr, .. } => {
                Self::collect_var_names_thir(expr, names);
            }
            ThirExprKind::Cast { value, .. } => {
                Self::collect_var_names_thir(value, names);
            }
            ThirExprKind::ArrayLiteral(elements) => {
                for e in elements {
                    Self::collect_var_names_thir(e, names);
                }
            }
            ThirExprKind::StructLiteral { fields, .. } => {
                for (_, v) in fields {
                    Self::collect_var_names_thir(v, names);
                }
            }
            ThirExprKind::Tuple(elements) => {
                for e in elements {
                    Self::collect_var_names_thir(e, names);
                }
            }
            ThirExprKind::UnwrapOrPanic { expr, message } => {
                Self::collect_var_names_thir(expr, names);
                Self::collect_var_names_thir(message, names);
            }
            _ => {}
        }
    }

    /// Register a type as having a custom drop() implementation.
    ///
    /// Custom drop is called automatically, exactly once, and cannot be
    /// called manually (MMM Part IV §11).
    pub fn register_custom_drop(&mut self, type_name: &str) {
        self.custom_drop_types.insert(type_name.to_string());
    }

    /// Verify that no explicit drop calls exist in the code.
    ///
    /// Custom drop() is called automatically by the compiler — manual
    /// calls are an error (MMM Part IV §11).
    pub fn verify_no_explicit_drops(&self, stmts: &[ThirStmt]) -> Vec<String> {
        let mut errors = Vec::new();
        for stmt in stmts {
            self.check_explicit_drop_stmt(stmt, &mut errors);
        }
        errors
    }

    fn check_explicit_drop_stmt(&self, stmt: &ThirStmt, errors: &mut Vec<String>) {
        match &stmt.kind {
            ThirStmtKind::Expr(expr) => {
                self.check_explicit_drop_expr(expr, errors);
            }
            ThirStmtKind::While { body, .. } => {
                for s in body {
                    self.check_explicit_drop_stmt(s, errors);
                }
            }
            ThirStmtKind::Scope { stmts } => {
                for s in stmts {
                    self.check_explicit_drop_stmt(s, errors);
                }
            }
            _ => {}
        }
    }

    fn check_explicit_drop_expr(&self, expr: &ThirExpr, errors: &mut Vec<String>) {
        match &expr.kind {
            ThirExprKind::Call { func, .. } => {
                if let ThirExprKind::Var(name) = &func.kind {
                    if name == "drop" || name == "free" {
                        errors.push(format!(
                            "explicit drop call is not allowed — drop is automatic"
                        ));
                    }
                }
            }
            ThirExprKind::MethodCall { method, .. } => {
                if method == "drop" || method == "free" {
                    errors.push(format!(
                        "explicit drop call is not allowed — drop is automatic"
                    ));
                }
            }
            _ => {}
        }
    }

    /// Check if dropping an owner should recursively drop everything it owns.
    ///
    /// Heap objects: dropping owner drops everything it owns (recursive).
    /// - struct User { name: Str } → dropping User drops name
    /// - Collections: drop all elements
    /// - Box: drop inner value, then free heap memory
    pub fn needs_recursive_drop(&self, ty: doo_core::types::TypeId) -> bool {
        if let Some(info) = self.registry.get(ty) {
            match &info.kind {
                TypeKind::Struct { def } => {
                    // Struct: check if any field needs Drop
                    def.fields
                        .iter()
                        .any(|f| needs_drop(f.type_id, self.registry))
                }
                TypeKind::Enum { def } => {
                    // Enum: check if any variant payload needs Drop
                    def.variants
                        .iter()
                        .any(|v| v.payload.map_or(false, |p| needs_drop(p, self.registry)))
                }
                TypeKind::Array { .. } | TypeKind::Map { .. } | TypeKind::Set { .. } => {
                    // Collections: elements may need Drop
                    true
                }
                TypeKind::Box { .. } => {
                    // Box: inner value needs Drop, then free heap
                    true
                }
                _ => false,
            }
        } else {
            false
        }
    }
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_drop_inserter_creation() {
        let registry = TypeRegistry::new();
        let inserter = DropInserter::new(&registry);
        assert!(inserter.last_use.is_empty());
        assert!(inserter.needs_drop.is_empty());
    }

    #[test]
    fn test_compute_drops_ordering() {
        let registry = TypeRegistry::new();
        let mut inserter = DropInserter::new(&registry);
        inserter.last_use.insert("a".to_string(), 5);
        inserter.last_use.insert("b".to_string(), 2);
        inserter.last_use.insert("c".to_string(), 8);
        inserter.needs_drop.insert("a".to_string());
        inserter.needs_drop.insert("b".to_string());
        inserter.needs_drop.insert("c".to_string());

        let drops = inserter.compute_drops();

        // Should be sorted descending by index
        assert_eq!(drops.len(), 3);
        assert!(drops[0].0 > drops[1].0);
        assert!(drops[1].0 > drops[2].0);
    }
}

#[cfg(test)]
mod thir_drop_tests {
    use super::*;

    #[test]
    fn test_thir_drop_inserter_creation() {
        let registry = TypeRegistry::new();
        let results = ThirOwnershipResults::new();
        let inserter = ThirDropInserter::new(&registry, &results);
        assert!(inserter.last_use.is_empty());
        assert!(inserter.needs_drop_set.is_empty());
    }

    #[test]
    fn test_needs_recursive_drop_for_struct() {
        let mut registry = TypeRegistry::new();
        let str_id = registry.lookup("Str").unwrap();
        let _int_id = registry.lookup("Int").unwrap();

        // A struct with a Str field should need recursive drop
        let def = doo_core::types::composite::StructDef {
            name: doo_core::symbol::Symbol::intern("User"),
            fields: vec![doo_core::types::composite::FieldDef {
                name: doo_core::symbol::Symbol::intern("name"),
                type_id: str_id,
                is_public: true,
                is_optional: false,
                default_value: None,
                decorators: vec![],
            }],
            is_public: true,
            decorators: vec![],
        };
        let struct_id = registry.define_struct(def);

        let results = ThirOwnershipResults::new();
        let inserter = ThirDropInserter::new(&registry, &results);
        assert!(inserter.needs_recursive_drop(struct_id));
    }

    #[test]
    fn test_no_recursive_drop_for_primitive() {
        let registry = TypeRegistry::new();
        let int_id = registry.lookup("Int").unwrap();

        let results = ThirOwnershipResults::new();
        let inserter = ThirDropInserter::new(&registry, &results);
        assert!(!inserter.needs_recursive_drop(int_id));
    }
}
