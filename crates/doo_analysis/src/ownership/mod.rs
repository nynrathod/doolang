//! Ownership Analysis — the single engine (Memory Model Parts III/IV).
//!
//! Runs on THIR. For every variable use, the fixed algorithm in exact
//! order, never skipped, never guessed:
//!
//!   1. Copy?    → bitwise copy, source stays valid
//!   2. Borrow?  → temporary access, source stays valid
//!   3. Move     → ownership transfers, source becomes invalid
//!   4. Drop     → owner becomes unreachable (drop insertion pass)
//!
//! Clone is NEVER inferred. `.clone()` is the only source of clones.
//! Consuming positions (let-value, assign-value, return, literal
//! elements, `go`) move non-Copy values; every other use borrows
//! unless it is the last use.
//!
//! Decisions are keyed by (name, span). THIR lowering preserves HIR
//! spans, so the MIR builder's lookups on HIR nodes hit the same keys.

pub mod drop_insertion;

pub use drop_insertion::DropInserter;

use doo_core::{
    types::{TypeId, TypeKind, TypeRegistry},
    Span,
};
use doo_thir::{ThirExpr, ThirExprKind, ThirFunction, ThirStmt, ThirStmtKind};
use rustc_hash::{FxHashMap, FxHashSet};

// ============================================================================
// Results (HIR-keyed — consumed by MIR builder and drop inserter)
// ============================================================================

/// Key for identifying a specific variable use location.
///
/// `function` namespaces the key: monomorphization runs BEFORE the
/// ownership analysis, so every specialization of one generic (e.g.
/// Map<Int, Node> and Map<Node, Unit>) shares identical source spans
/// for its locals. Keying by (name, span) alone let one
/// specialization's decision OVERWRITE another's — a Copy decision
/// from a POD instantiation replaced the Move decision of an
/// owned-value instantiation, and the drop inserter then released a
/// moved-out value (the set-remove + map-remove `??` extra
/// destructor and double free).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct UseLocation {
    pub function: String,
    pub name: String,
    pub span: Span,
}

impl UseLocation {
    pub fn new(function: impl Into<String>, name: impl Into<String>, span: Span) -> Self {
        Self {
            function: function.into(),
            name: name.into(),
            span,
        }
    }
}

/// Ownership decisions keyed by use location.
#[derive(Debug, Clone, Default)]
pub struct OwnershipResults {
    decisions: FxHashMap<UseLocation, Decision>,
    /// Bindings still MOVED at the end of their function's analysis:
    /// (function, name) -> the move's span. The moved-out value's
    /// storage belongs to whatever consumed it — a later non-consuming
    /// use (a call arg borrows by ABI) must not resurrect the binding's
    /// own drop. The drop scheduler consults this when the binding's
    /// LAST use is such a borrow (the `let b = a; println(a)` masked-
    /// move double free).
    moved: FxHashMap<(String, String), Span>,
}

impl OwnershipResults {
    pub fn new() -> Self {
        Self {
            decisions: FxHashMap::default(),
            moved: FxHashMap::default(),
        }
    }

    pub fn record(
        &mut self,
        function: impl Into<String>,
        name: impl Into<String>,
        span: Span,
        decision: Decision,
    ) {
        self.decisions
            .insert(UseLocation::new(function, name, span), decision);
    }

    pub fn get_decision(
        &self,
        function: impl AsRef<str>,
        name: &str,
        span: Span,
    ) -> Option<Decision> {
        self.decisions
            .get(&UseLocation {
                function: function.as_ref().to_string(),
                name: name.to_string(),
                span,
            })
            .copied()
    }

    pub fn get_decision_by_name(&self, name: &str) -> Option<Decision> {
        self.decisions
            .iter()
            .find(|(loc, _)| loc.name == name)
            .map(|(_, d)| *d)
    }

    pub fn all_decisions(&self) -> &FxHashMap<UseLocation, Decision> {
        &self.decisions
    }

    /// Was this binding still moved-out (un-reassigned) at the end of
    /// its function's analysis? Its storage now belongs to the
    /// consumer — the binding's own drop must not run.
    pub fn is_moved(&self, function: impl AsRef<str>, name: &str) -> bool {
        self.moved
            .contains_key(&(function.as_ref().to_string(), name.to_string()))
    }

    pub fn is_empty(&self) -> bool {
        self.decisions.is_empty()
    }

    pub fn len(&self) -> usize {
        self.decisions.len()
    }

    /// Merge THIR analysis decisions into these HIR-keyed results.
    /// Spans pass through THIR lowering unchanged, so (name, span) keys
    /// line up with HIR use sites.
    ///
    /// Note on `Borrow { mutable: false }`: codegen's Borrow handler
    /// ignores the mutable flag (verified in memory.rs), so the flag
    /// carries no codegen weight today. Real conventions land with the
    /// borrow phase.
    pub fn merge_thir(&mut self, thir: &ThirOwnershipResults) {
        for (loc, decision) in thir.all_decisions() {
            let mapped = match decision {
                OwnershipDecision::Copy => Decision::Copy,
                OwnershipDecision::Borrow => Decision::Borrow { mutable: false },
                OwnershipDecision::Move => Decision::Move,
                OwnershipDecision::Drop => Decision::Drop,
            };
            self.decisions.insert(loc.clone(), mapped);
        }
        // The end-of-analysis moved state: a binding still moved-out
        // has NO storage of its own left, regardless of what its last
        // use's decision says.
        let function = thir.current_function().to_string();
        for (name, span) in thir.moved_bindings() {
            self.moved
                .insert((function.clone(), name.to_string()), span);
        }
    }
}

/// Ownership decision for a variable use (HIR-side enum; consumed by MIR).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Move,
    Copy,
    Clone,
    Borrow { mutable: bool },
    Drop,
}

/// Ownership analysis error.
#[derive(Debug, Clone)]
pub struct OwnershipError {
    pub message: String,
    pub span: Span,
}

impl OwnershipError {
    pub fn new(message: impl Into<String>, span: Span) -> Self {
        Self {
            message: message.into(),
            span,
        }
    }
}

// ============================================================================
// Spec decision enum (THIR-side)
// ============================================================================

/// The four ownership decisions evaluated in exact priority order.
/// Clone is never inferred — always explicit via `.clone()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OwnershipDecision {
    Copy,
    Borrow,
    Move,
    Drop,
}

impl OwnershipDecision {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Copy => "copy",
            Self::Borrow => "borrow",
            Self::Move => "move",
            Self::Drop => "drop",
        }
    }
}

// ============================================================================
// Copy / needs_drop — the recursive registry truth (Part II §4)
// ============================================================================

pub fn is_copy(ty: TypeId, registry: &TypeRegistry) -> bool {
    let mut visited = FxHashSet::default();
    is_copy_recursive(ty, registry, &mut visited)
}

fn is_copy_recursive(ty: TypeId, registry: &TypeRegistry, visited: &mut FxHashSet<TypeId>) -> bool {
    if visited.contains(&ty) {
        return false;
    }

    let info = match registry.get(ty) {
        Some(i) => i,
        None => return false,
    };

    match &info.kind {
        TypeKind::Bool
        | TypeKind::Char
        | TypeKind::Int8
        | TypeKind::Int16
        | TypeKind::Int32
        | TypeKind::Int64
        | TypeKind::Int
        | TypeKind::UInt8
        | TypeKind::UInt16
        | TypeKind::UInt32
        | TypeKind::UInt64
        | TypeKind::UInt
        | TypeKind::Float32
        | TypeKind::Float64 => true,

        TypeKind::Str => false,
        TypeKind::Array { .. } => false,
        TypeKind::Map { .. } => false,
        TypeKind::Set { .. } => false,
        TypeKind::Box { .. } => false,
        TypeKind::Function { .. } => false,
        TypeKind::Interface { .. } => false,
        TypeKind::Void | TypeKind::Never => false,

        TypeKind::Optional { inner } => is_copy_recursive(*inner, registry, visited),
        TypeKind::Result { ok, err } => {
            is_copy_recursive(*ok, registry, visited) && is_copy_recursive(*err, registry, visited)
        }
        TypeKind::Tuple { elements } => elements
            .iter()
            .all(|e| is_copy_recursive(*e, registry, visited)),

        TypeKind::Struct { def } => {
            // Specializations of the std Array generic struct are the
            // [T] collection — heap-owning even though every field is a
            // plain Int (the buffer address hides in `data: Int`). The
            // registry records the generic origin; arrays are never
            // Copy, matching TypeKind::Array.
            if let Some((origin, _)) = registry.struct_type_args(ty) {
                if origin == doo_core::constants::STD_ARRAY_TYPE {
                    return false;
                }
                // A generic struct whose template declares `drop` is
                // !Copy in every specialization.
                if registry.has_drop_method(&origin) {
                    return false;
                }
            }
            // A struct that declares a `drop` method is never Copy —
            // Rust's rule: Drop and Copy are mutually exclusive.
            if registry.has_drop_method(def.name.resolve()) {
                return false;
            }
            visited.insert(ty);
            let result = def
                .fields
                .iter()
                .all(|f| is_copy_recursive(f.type_id, registry, visited));
            visited.remove(&ty);
            result
        }

        TypeKind::Enum { def } => {
            visited.insert(ty);
            let result = def.variants.iter().all(|v| match v.payload {
                Some(payload_ty) => is_copy_recursive(payload_ty, registry, visited),
                None => true,
            });
            visited.remove(&ty);
            result
        }

        TypeKind::TypeRef { .. }
        | TypeKind::TypeParam { .. }
        | TypeKind::SelfType
        | TypeKind::Any
        | TypeKind::Error => false,
    }
}

/// A type needs Drop cleanup iff it is not Copy (Part IV).
pub fn needs_drop(ty: TypeId, registry: &TypeRegistry) -> bool {
    !is_copy(ty, registry)
}

// ============================================================================
// Signature Stability (6.1) — wired in a later phase
// ============================================================================

#[derive(Debug, Clone, Default)]
pub struct SignatureStability {
    locked: FxHashMap<String, Vec<OwnershipDecision>>,
}

#[derive(Debug, Clone)]
pub struct SignatureDriftError {
    pub func_name: String,
    pub param_idx: usize,
    pub was: OwnershipDecision,
    pub now: OwnershipDecision,
}

impl std::fmt::Display for SignatureDriftError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "signature drift in '{}': parameter {} was locked as {}, now requires {}",
            self.func_name,
            self.param_idx,
            self.was.as_str(),
            self.now.as_str()
        )
    }
}

impl SignatureStability {
    pub fn new() -> Self {
        Self {
            locked: FxHashMap::default(),
        }
    }

    pub fn lock_or_validate(
        &mut self,
        func_name: &str,
        conventions: &[OwnershipDecision],
    ) -> Result<(), SignatureDriftError> {
        match self.locked.get(func_name) {
            Some(existing) => {
                for (i, (existing_conv, new_conv)) in
                    existing.iter().zip(conventions.iter()).enumerate()
                {
                    if existing_conv != new_conv {
                        return Err(SignatureDriftError {
                            func_name: func_name.to_string(),
                            param_idx: i,
                            was: *existing_conv,
                            now: *new_conv,
                        });
                    }
                }
                Ok(())
            }
            None => {
                self.locked
                    .insert(func_name.to_string(), conventions.to_vec());
                Ok(())
            }
        }
    }

    pub fn convention_of(&self, func_name: &str, param_idx: usize) -> Option<OwnershipDecision> {
        self.locked.get(func_name)?.get(param_idx).copied()
    }

    pub fn conventions_for(&self, func_name: &str) -> Option<&[OwnershipDecision]> {
        self.locked.get(func_name).map(|v| v.as_slice())
    }

    pub fn is_locked(&self, func_name: &str) -> bool {
        self.locked.contains_key(func_name)
    }
}

// ============================================================================
// Closure Capture Inference (6.6) — wired in a later phase
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureMode {
    Copy,
    Borrow,
    Move,
}

#[derive(Debug, Clone)]
pub struct CaptureInfo {
    pub name: String,
    pub ty: TypeId,
    pub mode: CaptureMode,
    pub escapes: bool,
}

#[derive(Default)]
pub struct ClosureCaptureAnalyzer {
    captures: FxHashMap<u32, Vec<CaptureInfo>>,
}

impl ClosureCaptureAnalyzer {
    pub fn new() -> Self {
        Self {
            captures: FxHashMap::default(),
        }
    }

    pub fn record_capture(&mut self, closure_span_start: u32, info: CaptureInfo) {
        self.captures
            .entry(closure_span_start)
            .or_default()
            .push(info);
    }

    pub fn captures_for(&self, closure_span_start: u32) -> Option<&[CaptureInfo]> {
        self.captures.get(&closure_span_start).map(|v| v.as_slice())
    }

    pub fn determine_mode(is_copy_type: bool, is_consumed: bool, _mutable: bool) -> CaptureMode {
        if is_copy_type {
            CaptureMode::Copy
        } else if is_consumed {
            CaptureMode::Move
        } else {
            CaptureMode::Borrow
        }
    }

    pub fn closure_escapes(
        is_returned: bool,
        is_stored_in_heap: bool,
        is_passed_to_go: bool,
        is_passed_to_async: bool,
    ) -> bool {
        is_returned || is_stored_in_heap || is_passed_to_go || is_passed_to_async
    }

    pub fn all_captures(&self) -> &FxHashMap<u32, Vec<CaptureInfo>> {
        &self.captures
    }
}

// ============================================================================
// THIR Ownership Results
// ============================================================================

#[derive(Debug, Clone, Default)]
pub struct ThirOwnershipResults {
    /// The function the decisions belong to — set by the analyzer
    /// before each function's pass (monomorphized specializations of
    /// one generic share source spans; without this namespace one
    /// specialization's decision overwrites another's at the same
    /// (name, span) key).
    current_function: String,
    decisions: FxHashMap<UseLocation, OwnershipDecision>,
    moved: FxHashMap<String, Span>,
    needs_drop_set: FxHashSet<String>,
    var_types: FxHashMap<String, TypeId>,
}

impl ThirOwnershipResults {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_current_function(&mut self, function: impl Into<String>) {
        self.current_function = function.into();
    }

    pub fn current_function(&self) -> &str {
        &self.current_function
    }

    pub fn record(&mut self, name: &str, span: Span, decision: OwnershipDecision) {
        self.decisions.insert(
            UseLocation::new(self.current_function.clone(), name, span),
            decision,
        );
        if decision == OwnershipDecision::Move {
            self.moved.insert(name.to_string(), span);
        }
    }

    pub fn get_decision(
        &self,
        function: impl AsRef<str>,
        name: &str,
        span: Span,
    ) -> Option<OwnershipDecision> {
        self.decisions
            .get(&UseLocation::new(function.as_ref(), name, span))
            .copied()
    }

    pub fn is_moved(&self, name: &str) -> bool {
        self.moved.contains_key(name)
    }

    pub fn move_span(&self, name: &str) -> Option<Span> {
        self.moved.get(name).copied()
    }

    /// Bindings still moved at the end of this function's analysis
    /// (name, move span) — merged into the HIR-keyed results so the
    /// drop scheduler can see through later borrow-uses.
    pub fn moved_bindings(&self) -> impl Iterator<Item = (&str, Span)> {
        self.moved.iter().map(|(n, s)| (n.as_str(), *s))
    }

    /// Reassignment re-initializes the binding — a previous move is undone.
    pub fn clear_moved(&mut self, name: &str) {
        self.moved.remove(name);
    }

    pub fn needs_drop(&self, name: &str) -> bool {
        self.needs_drop_set.contains(name)
    }

    pub fn mark_needs_drop(&mut self, name: &str) {
        self.needs_drop_set.insert(name.to_string());
    }

    /// Stores the type ONLY. Drop classification happens in the analyzer,
    /// which owns the real registry (the old version called needs_drop
    /// with an EMPTY registry here — the N1 bug — marking everything
    /// needs-drop).
    pub fn set_var_type(&mut self, name: &str, ty: TypeId) {
        self.var_types.insert(name.to_string(), ty);
    }

    pub fn var_type(&self, name: &str) -> Option<TypeId> {
        self.var_types.get(name).copied()
    }

    pub fn all_decisions(&self) -> &FxHashMap<UseLocation, OwnershipDecision> {
        &self.decisions
    }

    pub fn moved_vars(&self) -> impl Iterator<Item = (&String, &Span)> {
        self.moved.iter()
    }
}

// ============================================================================
// THE ENGINE — THIR Ownership Analyzer
// ============================================================================

pub struct ThirOwnershipAnalyzer<'a> {
    registry: &'a TypeRegistry,
    results: ThirOwnershipResults,
    use_counts: FxHashMap<String, Vec<Span>>,
    mutable_vars: FxHashSet<String>,
    /// Functions, statics, consts, globals: program-level names that are
    /// never move-tracked (they are not owned local values).
    non_movable: FxHashSet<String>,
    /// The current function's parameter names. A param's storage is the
    /// CALLER's slot (the call ABI borrows); a last READ of a param is
    /// still a read — the liveness fallback must not Move it (a Move
    /// would suppress the caller's drop and alias the bytes).
    current_params: std::collections::BTreeSet<String>,
    errors: Vec<OwnershipError>,
}

impl<'a> ThirOwnershipAnalyzer<'a> {
    pub fn new(registry: &'a TypeRegistry) -> Self {
        Self {
            registry,
            results: ThirOwnershipResults::new(),
            use_counts: FxHashMap::default(),
            mutable_vars: FxHashSet::default(),
            non_movable: FxHashSet::default(),
            current_params: std::collections::BTreeSet::new(),
            errors: Vec::new(),
        }
    }

    /// Mark a program-level name (function, static, const) as never moved.
    /// Call BEFORE analyze_function, once per program.
    pub fn mark_non_movable(&mut self, name: &str) {
        self.non_movable.insert(name.to_string());
    }

    /// Analyze one THIR function. Per-function state resets; errors
    /// accumulate across functions (take_errors at the end).
    pub fn analyze_function(&mut self, func: &ThirFunction) -> ThirOwnershipResults {
        self.use_counts.clear();
        self.mutable_vars.clear();
        self.current_params = func.params.iter().map(|p| p.name.clone()).collect();
        // Namespace this function's decisions — specializations of
        // one generic share source spans (see UseLocation).
        self.results.set_current_function(&func.name);

        for param in &func.params {
            if let Some(ty) = param.ty {
                self.results.set_var_type(&param.name, ty);
                if needs_drop(ty, self.registry) {
                    self.results.mark_needs_drop(&param.name);
                }
            }
            // Convention: `self` is a mutable receiver binding.
            if param.name == "self" {
                self.mutable_vars.insert(param.name.clone());
            }
        }

        // Pass 1: count uses, collect types + mutability.
        for stmt in &func.body {
            self.count_uses_stmt(stmt);
        }

        // Pass 2: decide.
        for stmt in &func.body {
            self.analyze_stmt(stmt);
        }

        std::mem::take(&mut self.results)
    }

    pub fn take_errors(&mut self) -> Vec<OwnershipError> {
        std::mem::take(&mut self.errors)
    }

    // ================= Pass 1: use counting =================

    fn count_uses_stmt(&mut self, stmt: &ThirStmt) {
        match &stmt.kind {
            ThirStmtKind::Let {
                name,
                ty,
                value,
                mutable,
            } => {
                self.results.set_var_type(name, *ty);
                if needs_drop(*ty, self.registry) {
                    self.results.mark_needs_drop(name);
                }
                if *mutable {
                    self.mutable_vars.insert(name.clone());
                }
                self.count_uses_expr(value);
            }
            ThirStmtKind::Const { name, ty, value } => {
                self.results.set_var_type(name, *ty);
                self.count_uses_expr(value);
            }
            ThirStmtKind::TupleLet {
                names,
                type_ids,
                value,
                mutable,
            } => {
                for (n, t) in names.iter().zip(type_ids.iter()) {
                    self.results.set_var_type(n, *t);
                    if needs_drop(*t, self.registry) {
                        self.results.mark_needs_drop(n);
                    }
                    if *mutable {
                        self.mutable_vars.insert(n.clone());
                    }
                }
                self.count_uses_expr(value);
            }
            ThirStmtKind::ManualErrorExtract { expr, .. } => {
                self.count_uses_expr(expr);
            }
            ThirStmtKind::Assign { target, value } => {
                self.count_uses_expr(target);
                self.count_uses_expr(value);
            }
            ThirStmtKind::Expr(expr) => self.count_uses_expr(expr),
            ThirStmtKind::Return(opt_expr) => {
                if let Some(e) = opt_expr {
                    self.count_uses_expr(e);
                }
            }
            ThirStmtKind::Break(opt_expr) => {
                if let Some(e) = opt_expr {
                    self.count_uses_expr(e);
                }
            }
            ThirStmtKind::Continue | ThirStmtKind::Drop { .. } => {}
            ThirStmtKind::While {
                cond,
                body,
                increment,
            } => {
                self.count_uses_expr(cond);
                for s in body {
                    self.count_uses_stmt(s);
                }
                for s in increment {
                    self.count_uses_stmt(s);
                }
            }
            ThirStmtKind::Loop { body } => {
                for s in body {
                    self.count_uses_stmt(s);
                }
            }
            ThirStmtKind::Go { expr } => self.count_uses_expr(expr),
            ThirStmtKind::Scope { stmts } => {
                for s in stmts {
                    self.count_uses_stmt(s);
                }
            }
        }
    }

    fn count_uses_expr(&mut self, expr: &ThirExpr) {
        match &expr.kind {
            ThirExprKind::Var(name) => {
                self.use_counts
                    .entry(name.clone())
                    .or_default()
                    .push(expr.span);
            }
            ThirExprKind::Literal(_) => {}
            ThirExprKind::Binary { lhs, rhs, .. } => {
                self.count_uses_expr(lhs);
                self.count_uses_expr(rhs);
            }
            ThirExprKind::Unary { expr, .. } => self.count_uses_expr(expr),
            ThirExprKind::Call { func, args } => {
                self.count_uses_expr(func);
                for a in args {
                    self.count_uses_expr(a);
                }
            }
            ThirExprKind::MethodCall { receiver, args, .. } => {
                self.count_uses_expr(receiver);
                for a in args {
                    self.count_uses_expr(a);
                }
            }
            ThirExprKind::FieldAccess { object, .. } => self.count_uses_expr(object),
            ThirExprKind::Index { object, index } => {
                self.count_uses_expr(object);
                self.count_uses_expr(index);
            }
            ThirExprKind::ArrayLiteral(elements) | ThirExprKind::Tuple(elements) => {
                for e in elements {
                    self.count_uses_expr(e);
                }
            }
            ThirExprKind::MapLiteral(entries) => {
                for (k, v) in entries {
                    self.count_uses_expr(k);
                    self.count_uses_expr(v);
                }
            }
            ThirExprKind::StructLiteral { fields, .. } => {
                for (_, v) in fields {
                    self.count_uses_expr(v);
                }
            }
            ThirExprKind::EnumVariant { payload, .. } => {
                for p in payload {
                    self.count_uses_expr(p);
                }
            }
            ThirExprKind::Spread(inner) => self.count_uses_expr(inner),
            ThirExprKind::If { cond, then, else_ } => {
                self.count_uses_expr(cond);
                self.count_uses_expr(then);
                if let Some(e) = else_ {
                    self.count_uses_expr(e);
                }
            }
            ThirExprKind::Match { expr, arms } => {
                self.count_uses_expr(expr);
                for arm in arms {
                    if let Some(g) = &arm.guard {
                        self.count_uses_expr(g);
                    }
                    self.count_uses_expr(&arm.body);
                }
            }
            ThirExprKind::Block(stmts, tail) => {
                for s in stmts {
                    self.count_uses_stmt(s);
                }
                if let Some(e) = tail {
                    self.count_uses_expr(e);
                }
            }
            ThirExprKind::Range { start, end, .. } => {
                if let Some(s) = start {
                    self.count_uses_expr(s);
                }
                if let Some(e) = end {
                    self.count_uses_expr(e);
                }
            }
            ThirExprKind::Ok(inner)
            | ThirExprKind::Err(inner)
            | ThirExprKind::Try(inner)
            | ThirExprKind::Await(inner)
            | ThirExprKind::Async(inner)
            | ThirExprKind::Spawn(inner)
            | ThirExprKind::Move(inner)
            | ThirExprKind::Clone(inner) => self.count_uses_expr(inner),
            ThirExprKind::Borrow { expr, .. } => self.count_uses_expr(expr),
            ThirExprKind::UnwrapOrPanic { expr, message } => {
                self.count_uses_expr(expr);
                self.count_uses_expr(message);
            }
            ThirExprKind::Cast { value, .. } => self.count_uses_expr(value),
            ThirExprKind::Closure { .. } => {
                // Closure bodies are separate functions with their own
                // scope. Capture analysis (6.6) lands in a later phase —
                // matching the previous engine's behavior.
            }
            ThirExprKind::ScopeBlock { stmts } => {
                for s in stmts {
                    self.count_uses_stmt(s);
                }
            }
        }
    }

    // ================= Pass 2: decisions =================

    fn analyze_stmt(&mut self, stmt: &ThirStmt) {
        match &stmt.kind {
            ThirStmtKind::Let { value, .. } => {
                // let-value CONSUMES: the new binding takes ownership.
                self.analyze_expr(value, true);
            }
            ThirStmtKind::Const { value, .. } => {
                self.analyze_expr(value, true);
            }
            ThirStmtKind::TupleLet { value, .. } => {
                self.analyze_expr(value, true);
            }
            ThirStmtKind::ManualErrorExtract { expr, .. } => {
                self.analyze_expr(expr, false);
            }
            ThirStmtKind::Assign { target, value } => {
                // Mutability assertion (DOO_LET): binding must be `let mut`.
                if let ThirExprKind::Var(name) = &target.kind {
                    if !self.mutable_vars.contains(name) {
                        self.errors.push(OwnershipError::new(
                            format!(
                                "cannot assign to immutable variable '{}' — declare it with `let mut`",
                                name
                            ),
                            stmt.span,
                        ));
                    }
                    // Reassignment re-initializes: previous move is undone.
                    self.results.clear_moved(name);
                }
                self.analyze_expr(value, true); // assign-value CONSUMES
            }
            ThirStmtKind::Expr(expr) => self.analyze_expr(expr, false),
            ThirStmtKind::Return(opt_expr) => {
                if let Some(e) = opt_expr {
                    // return CONSUMES: ownership transfers to the caller.
                    self.analyze_expr(e, true);
                }
            }
            ThirStmtKind::Break(opt_expr) => {
                if let Some(e) = opt_expr {
                    self.analyze_expr(e, true);
                }
            }
            ThirStmtKind::Continue | ThirStmtKind::Drop { .. } => {}
            ThirStmtKind::While {
                cond,
                body,
                increment,
            } => {
                self.analyze_expr(cond, false);
                for s in body {
                    self.analyze_stmt(s);
                }
                for s in increment {
                    self.analyze_stmt(s);
                }
            }
            ThirStmtKind::Loop { body } => {
                for s in body {
                    self.analyze_stmt(s);
                }
            }
            ThirStmtKind::Go { expr } => {
                // Part III §11: move or copy in, never borrow.
                self.analyze_expr(expr, true);
            }
            ThirStmtKind::Scope { stmts } => {
                for s in stmts {
                    self.analyze_stmt(s);
                }
            }
        }
    }

    fn analyze_expr(&mut self, expr: &ThirExpr, consuming: bool) {
        match &expr.kind {
            ThirExprKind::Var(name) => {
                self.decide_use(name, expr.span, consuming);
            }
            ThirExprKind::Literal(_) => {}
            ThirExprKind::Binary { lhs, rhs, .. } => {
                self.analyze_expr(lhs, false);
                self.analyze_expr(rhs, false);
            }
            ThirExprKind::Unary { expr, .. } => self.analyze_expr(expr, false),
            ThirExprKind::Call { func, args } => {
                self.analyze_expr(func, false);
                // Method spec-calls carry the receiver as the first
                // argument. The receiver is ALWAYS a borrow — mutating
                // methods must reach the original (push/insert/extend
                // write-back depends on it), and the CALLER keeps
                // ownership so its drop glue can run. Without this,
                // liveness would move the receiver at its last use and
                // the value would leak (the callee never drops params).
                let receiver_is_arg = match &func.kind {
                    ThirExprKind::Var(fname) => {
                        fname.starts_with(doo_core::constants::METHOD_NAME_PREFIX)
                    }
                    _ => false,
                };
                // The payload-wrapping constructors consume their arg.
                let consuming_call = match &func.kind {
                    ThirExprKind::Var(fname) => {
                        matches!(fname.as_str(), "__Some" | "__Ok" | "__Err")
                    }
                    _ => false,
                };
                // Read-only runtime calls (the print family the
                // surface syntax desugars to) READ their arguments —
                // they never free them. A liveness Move at the
                // binding's last use would suppress its drop and the
                // value would leak through the runtime call (the
                // print-leak defect: `println(s)` moved `s`,
                // doo_print_str read it, nobody freed it).
                let read_only_call = match &func.kind {
                    ThirExprKind::Var(fname) => {
                        doo_core::constants::ffi_names::is_read_only_runtime_symbol(fname)
                            || doo_core::constants::ffi_names::is_print_intrinsic(fname)
                    }
                    _ => false,
                };
                for (i, a) in args.iter().enumerate() {
                    if i == 0 && receiver_is_arg {
                        if let ThirExprKind::Var(name) = &a.kind {
                            if !self.non_movable.contains(name) {
                                self.receiver_use(name, a.span);
                                continue;
                            }
                        }
                    }
                    if read_only_call {
                        if let ThirExprKind::Var(name) = &a.kind {
                            self.results
                                .record(name, a.span, OwnershipDecision::Borrow);
                            continue;
                        }
                    }
                    self.analyze_arg(a, consuming_call);
                }
            }
            ThirExprKind::MethodCall { receiver, args, .. } => {
                // Receiver: always a borrow — mutating methods must reach
                // the original (push/insert/extend write-back depends on it).
                if let ThirExprKind::Var(name) = &receiver.kind {
                    self.results
                        .record(name, receiver.span, OwnershipDecision::Borrow);
                } else {
                    self.analyze_expr(receiver, false);
                }
                for a in args {
                    self.analyze_arg(a, false);
                }
            }
            ThirExprKind::FieldAccess { object, .. } => {
                // Field read borrows the whole owner (6.5).
                if let ThirExprKind::Var(name) = &object.kind {
                    self.results
                        .record(name, object.span, OwnershipDecision::Borrow);
                } else {
                    self.analyze_expr(object, false);
                }
            }
            ThirExprKind::Index { object, index } => {
                if let ThirExprKind::Var(name) = &object.kind {
                    self.results
                        .record(name, object.span, OwnershipDecision::Borrow);
                } else {
                    self.analyze_expr(object, false);
                }
                self.analyze_expr(index, false);
            }
            // Literal elements CONSUME: the container takes ownership.
            ThirExprKind::ArrayLiteral(elements) | ThirExprKind::Tuple(elements) => {
                for e in elements {
                    self.analyze_expr(e, true);
                }
            }
            ThirExprKind::MapLiteral(entries) => {
                for (k, v) in entries {
                    self.analyze_expr(k, true);
                    self.analyze_expr(v, true);
                }
            }
            ThirExprKind::StructLiteral { fields, .. } => {
                for (_, v) in fields {
                    self.analyze_expr(v, true);
                }
            }
            ThirExprKind::EnumVariant { payload, .. } => {
                for p in payload {
                    self.analyze_expr(p, true);
                }
            }
            ThirExprKind::Spread(inner) => self.analyze_expr(inner, true),
            ThirExprKind::If { cond, then, else_ } => {
                self.analyze_expr(cond, false);
                // Branch-sensitive moves: a use AFTER the `if` is a
                // use-after-move only when a path that can actually
                // reach it moved the binding. Analyze each branch from
                // its own snapshot; branches that always exit
                // (return/break/continue) cannot reach the join, so
                // their moves do not poison the continuation.
                let snapshot = self.results.moved.clone();
                self.analyze_expr(then, false);
                let then_moved = std::mem::replace(&mut self.results.moved, snapshot.clone());
                let then_exits = expr_always_exits(then);

                // Each branch's set includes the snapshot (moves before
                // the `if`); the join is the union over the branches
                // that can fall through.
                let mut joined: FxHashMap<String, Span> = if then_exits {
                    FxHashMap::default()
                } else {
                    then_moved
                };
                if let Some(e) = else_ {
                    self.analyze_expr(e, false);
                    if !expr_always_exits(e) {
                        joined.extend(self.results.moved.clone());
                    }
                } else {
                    // The implicit else branch falls through with the
                    // pre-if moves.
                    joined.extend(snapshot);
                }
                self.results.moved = joined;
            }
            ThirExprKind::Match { expr, arms } => {
                // Scrutinee is read (borrowed).
                self.analyze_expr(expr, false);
                // Same branch-sensitivity as `if`: arms that always
                // exit cannot reach the code after the match.
                let snapshot = self.results.moved.clone();
                let mut joined: FxHashMap<String, Span> = FxHashMap::default();
                let mut any_falls_through = false;
                for arm in arms {
                    self.results.moved = snapshot.clone();
                    if let Some(g) = &arm.guard {
                        self.analyze_expr(g, false);
                    }
                    self.analyze_expr(&arm.body, false);
                    if !expr_always_exits(&arm.body) {
                        any_falls_through = true;
                        joined.extend(self.results.moved.clone());
                    }
                }
                // A binding is moved after the match only when some
                // arm that falls through moved it.
                self.results.moved = if any_falls_through { joined } else { snapshot };
            }
            ThirExprKind::Block(stmts, tail) => {
                for s in stmts {
                    self.analyze_stmt(s);
                }
                if let Some(e) = tail {
                    self.analyze_expr(e, false);
                }
            }
            ThirExprKind::Range { start, end, .. } => {
                if let Some(s) = start {
                    self.analyze_expr(s, false);
                }
                if let Some(e) = end {
                    self.analyze_expr(e, false);
                }
            }
            // Wrapping transfers ownership into the container.
            ThirExprKind::Ok(inner) | ThirExprKind::Err(inner) | ThirExprKind::Try(inner) => {
                self.analyze_expr(inner, true);
            }
            ThirExprKind::Await(inner) => self.analyze_expr(inner, false),
            ThirExprKind::Async(inner) | ThirExprKind::Spawn(inner) => {
                // Part III §11: move or copy into the block.
                self.analyze_expr(inner, true);
            }
            ThirExprKind::Move(inner) => self.analyze_expr(inner, true),
            ThirExprKind::Clone(inner) => self.analyze_expr(inner, false),
            ThirExprKind::Borrow { expr, .. } => {
                // Explicit borrow: a read, never a move.
                if let ThirExprKind::Var(name) = &expr.kind {
                    self.results
                        .record(name, expr.span, OwnershipDecision::Borrow);
                } else {
                    self.analyze_expr(expr, false);
                }
            }
            ThirExprKind::UnwrapOrPanic { expr, message } => {
                self.analyze_expr(expr, false);
                self.analyze_expr(message, false);
            }
            ThirExprKind::Cast { value, .. } => self.analyze_expr(value, false),
            ThirExprKind::Closure { .. } => {}
            ThirExprKind::ScopeBlock { stmts } => {
                for s in stmts {
                    self.analyze_stmt(s);
                }
            }
        }
    }

    // ================= The algorithm (Part III §4) =================

    /// Receiver use of a method spec-call: ALWAYS a borrow (the
    /// caller keeps ownership so its drop glue runs), with the same
    /// Copy and use-after-move checks `decide_use` applies — a moved
    /// receiver is still an error.
    /// A by-value CALL ARGUMENT. Doo's call ABI borrows: params travel
    /// as pointers to CALLER slots, ordinary callees never drop them,
    /// and clone-on-store handles any ownership a collection keeps.
    /// An arg at its last use must therefore stay a BORROW — the
    /// liveness fallback (last use moves) suppressed the caller's drop
    /// and the value leaked (the `a.union(b)` set-arg defect).
    ///
    /// EXCEPTION — the payload-wrapping constructors (`Some`/`Ok`/
    /// `Err`): they MOVE their argument into the returned value; a
    /// borrow decision would also drop the payload at the binding's
    /// last use — a double free (`let val = Ptr.Take(...);
    /// return Some(val)` inside remove()).
    fn analyze_arg(&mut self, arg: &ThirExpr, consuming: bool) {
        if consuming {
            self.analyze_expr(arg, true);
            return;
        }
        if let ThirExprKind::Var(name) = &arg.kind {
            if !self.non_movable.contains(name) {
                self.results.record(name, arg.span, OwnershipDecision::Borrow);
                return;
            }
        }
        // A BLOCK-valued argument — every collection/struct literal
        // lowers to `Block { let __arrN = …; …; __arrN }`. The tail IS
        // the argument value, so it must take the SAME borrow path as
        // a plain Var argument: analyze_expr's liveness would Move it
        // at its last use, suppressing the construction temp's drop —
        // the value only flows into a borrowed call ABI slot, so
        // nobody would release the temp's own buffer (the
        // nested-literal leak: `[[T{}], [T{}]]` leaked both inner
        // buffers). The binding form (`let i = [T{}]; [i]`) already
        // drops twice — construction temp plus stored clone — and the
        // literal form must match.
        if let ThirExprKind::Block(stmts, tail) = &arg.kind {
            for s in stmts {
                self.analyze_stmt(s);
            }
            if let Some(e) = tail {
                if let ThirExprKind::Var(name) = &e.kind {
                    if !self.non_movable.contains(name) {
                        self.results
                            .record(name, e.span, OwnershipDecision::Borrow);
                        return;
                    }
                }
                self.analyze_expr(e, false);
            }
            return;
        }
        self.analyze_expr(arg, false);
    }

    fn receiver_use(&mut self, name: &str, use_span: Span) {
        // Copy receivers: bitwise copy, source stays valid.
        let ty = self.results.var_type(name);
        if ty.map(|t| is_copy(t, self.registry)).unwrap_or(false) {
            self.results.record(name, use_span, OwnershipDecision::Copy);
            return;
        }

        // Use-after-move: the source was already consumed elsewhere.
        if let Some(move_span) = self.results.move_span(name) {
            self.errors.push(OwnershipError::new(
                format!(
                    "use after move: '{}' was moved (span {}..{}) and is no longer valid — clone it explicitly, or restructure so the move is the last use",
                    name, move_span.start, move_span.end
                ),
                use_span,
            ));
            self.results.record(name, use_span, OwnershipDecision::Borrow);
            return;
        }

        self.results.record(name, use_span, OwnershipDecision::Borrow);
    }

    fn decide_use(&mut self, name: &str, use_span: Span, consuming: bool) {
        // Program-level names (functions, statics, consts) never move.
        if self.non_movable.contains(name) {
            self.results
                .record(name, use_span, OwnershipDecision::Borrow);
            return;
        }

        // Tier A runtime symbols (doo_print_str, doo_int_to_str, ...)
        // are program-level names too: surface syntax desugars into
        // calls to them, and one statement (e.g. `print(a, b)`) can
        // contain several such calls. They are never owned locals —
        // never move-track them.
        if doo_core::constants::ffi_names::is_tier_a_runtime_symbol(name) {
            self.results
                .record(name, use_span, OwnershipDecision::Borrow);
            return;
        }

        // Rule 1 — Copy: bitwise copy, source stays valid. Always.
        let ty = self.results.var_type(name);
        let copy = ty.map(|t| is_copy(t, self.registry)).unwrap_or(false);
        if copy {
            self.results.record(name, use_span, OwnershipDecision::Copy);
            return;
        }

        // Rule 1b — a closure value is READ by its call, never taken
        // over: the callee loads the fn pointer from the
        // {fn_ptr, env_ptr} object and calls through it. A liveness
        // Move at the binding's last use suppressed the drop and the
        // 16-byte closure object leaked per evaluation (the call's
        // ClosureCall consumes nothing). The binding keeps ownership;
        // emit_drop's Function arm releases the object and the
        // environment at the binding's last use.
        if let Some(t) = ty {
            if matches!(
                self.registry.get(t).map(|i| &i.kind),
                Some(doo_core::types::TypeKind::Function { .. })
            ) {
                self.results
                    .record(name, use_span, OwnershipDecision::Borrow);
                return;
            }
        }

        // Use-after-move: the source was already consumed.
        if let Some(move_span) = self.results.move_span(name) {
            self.errors.push(OwnershipError::new(
                format!(
                    "use after move: '{}' was moved (span {}..{}) and is no longer valid — clone it explicitly, or restructure so the move is the last use",
                    name, move_span.start, move_span.end
                ),
                use_span,
            ));
            // Recover with a borrow so compilation continues and reports
            // more errors in the same run.
            self.results
                .record(name, use_span, OwnershipDecision::Borrow);
            return;
        }

        if consuming {
            // Consuming position (let/assign/return/literal element/go):
            // full ownership transfers (Part III §5). For a PARAM the
            // "transfer" is realized as a deep clone downstream (the
            // MIR builder turns a param Move into a clone) — the
            // caller's storage is borrowed by the call ABI and stays
            // the caller's to drop.
            self.results.record(name, use_span, OwnershipDecision::Move);
            return;
        }

        // Borrow-or-move by liveness: last use moves (zero cost),
        // otherwise borrow (Part III §4 rules 2–3).
        let future_uses = self
            .use_counts
            .get(name)
            .map(|uses| uses.iter().filter(|s| s.start > use_span.start).count())
            .unwrap_or(0);

        // A non-Copy PARAM's last read is still a READ: params travel
        // as pointers to caller slots, so a liveness Move would (a)
        // suppress the caller's drop of the same bytes and (b) emit a
        // bitwise alias into whatever consumed the value — a double
        // free (struct-literal fields of params, the wrap() defect) or
        // a leaked defensive clone (the Str.eq last-read). The caller
        // owns the storage; reads borrow.
        if future_uses == 0 {
            let is_param = self.current_params.contains(name);
            let param_owned = is_param
                && self
                    .results
                    .var_type(name)
                    .map(|t| !is_copy(t, self.registry))
                    .unwrap_or(false);
            if param_owned {
                self.results
                    .record(name, use_span, OwnershipDecision::Borrow);
            } else {
                self.results.record(name, use_span, OwnershipDecision::Move);
            }
        } else {
            self.results
                .record(name, use_span, OwnershipDecision::Borrow);
        }
    }
}

// ============================================================================
// Tests
// ============================================================================


// ---------------------------------------------------------------------------
// Control-flow exit detection for branch-sensitive move analysis
// ---------------------------------------------------------------------------

/// True when evaluating `e` ALWAYS transfers control (return, break,
/// continue) — it cannot fall through to the code after it.
fn expr_always_exits(e: &ThirExpr) -> bool {
    match &e.kind {
        ThirExprKind::Block(stmts, tail) => {
            stmts.iter().any(stmt_always_exits)
                || tail.as_deref().is_some_and(expr_always_exits)
        }
        ThirExprKind::If { then, else_, .. } => {
            // Both branches must exit for the whole `if` to exit.
            expr_always_exits(then) && else_.as_deref().is_some_and(expr_always_exits)
        }
        _ => false,
    }
}

/// Statement-level counterpart of `expr_always_exits`.
fn stmt_always_exits(s: &ThirStmt) -> bool {
    match &s.kind {
        ThirStmtKind::Return(_) | ThirStmtKind::Break(_) | ThirStmtKind::Continue => true,
        ThirStmtKind::Expr(e) => expr_always_exits(e),
        ThirStmtKind::Scope { stmts } => stmts.iter().any(stmt_always_exits),
        ThirStmtKind::While { body, .. } | ThirStmtKind::Loop { body } => {
            body.iter().any(stmt_always_exits)
        }
        ThirStmtKind::Go { expr } => expr_always_exits(expr),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use doo_core::types::builtin;
    use doo_thir::{ThirLiteral, ThirParam};

    fn var(name: &str, start: u32) -> ThirExpr {
        ThirExpr::new(
            ThirExprKind::Var(name.to_string()),
            builtin::ANY,
            Span::new(start, start + 1),
        )
    }

    fn let_str(name: &str, value: ThirExpr) -> ThirStmt {
        ThirStmt {
            kind: ThirStmtKind::Let {
                name: name.to_string(),
                ty: builtin::STR,
                value,
                mutable: false,
            },
            span: Span::dummy(),
        }
    }

    fn expr_stmt(e: ThirExpr) -> ThirStmt {
        ThirStmt {
            kind: ThirStmtKind::Expr(e),
            span: Span::dummy(),
        }
    }

    fn function(body: Vec<ThirStmt>) -> ThirFunction {
        ThirFunction {
            name: "test".to_string(),
            type_params: vec![],
            params: vec![ThirParam {
                name: String::new(),
                ty: None,
                span: Span::dummy(),
            }],
            return_type: None,
            error_type: None,
            body,
            is_async: false,
            span: Span::dummy(),
        }
    }

    #[test]
    fn double_use_is_borrow_then_move() {
        let registry = TypeRegistry::new();
        let mut a = ThirOwnershipAnalyzer::new(&registry);
        let body = vec![
            let_str(
                "s",
                ThirExpr::new(
                    ThirExprKind::Literal(ThirLiteral::String("a".into())),
                    builtin::STR,
                    Span::new(0, 3),
                ),
            ),
            expr_stmt(var("s", 10)),
            expr_stmt(var("s", 20)),
        ];
        let results = a.analyze_function(&function(body));
        assert!(matches!(
            results.get_decision("test", "s", Span::new(10, 11)),
            Some(OwnershipDecision::Borrow)
        ));
        assert!(matches!(
            results.get_decision("test", "s", Span::new(20, 21)),
            Some(OwnershipDecision::Move)
        ));
        assert!(a.take_errors().is_empty());
    }

    #[test]
    fn use_after_move_errors() {
        let registry = TypeRegistry::new();
        let mut a = ThirOwnershipAnalyzer::new(&registry);
        let body = vec![
            let_str("t", var("s", 10)), // consuming: s moves
            expr_stmt(var("s", 30)),    // use after move
        ];
        let results = a.analyze_function(&function(body));
        assert!(matches!(
            results.get_decision("test", "s", Span::new(10, 11)),
            Some(OwnershipDecision::Move)
        ));
        let errors = a.take_errors();
        assert_eq!(errors.len(), 1);
        assert!(errors[0].message.contains("use after move"));
    }

    #[test]
    fn assign_to_immutable_errors() {
        let registry = TypeRegistry::new();
        let mut a = ThirOwnershipAnalyzer::new(&registry);
        let body = vec![
            ThirStmt {
                kind: ThirStmtKind::Let {
                    name: "x".to_string(),
                    ty: builtin::INT,
                    value: ThirExpr::new(
                        ThirExprKind::Literal(ThirLiteral::Int(1)),
                        builtin::INT,
                        Span::new(0, 1),
                    ),
                    mutable: false,
                },
                span: Span::dummy(),
            },
            ThirStmt {
                kind: ThirStmtKind::Assign {
                    target: var("x", 10),
                    value: ThirExpr::new(
                        ThirExprKind::Literal(ThirLiteral::Int(2)),
                        builtin::INT,
                        Span::new(14, 15),
                    ),
                },
                span: Span::dummy(),
            },
        ];
        let _ = a.analyze_function(&function(body));
        assert!(a
            .take_errors()
            .iter()
            .any(|e| e.message.contains("immutable")));
    }

    #[test]
    fn non_movable_never_moves() {
        let registry = TypeRegistry::new();
        let mut a = ThirOwnershipAnalyzer::new(&registry);
        a.mark_non_movable("DB");
        let body = vec![
            let_str("t", var("DB", 10)), // consuming position...
            expr_stmt(var("DB", 30)),    // ...but DB is a static: no error
        ];
        let _ = a.analyze_function(&function(body));
        assert!(a.take_errors().is_empty());
    }

    #[test]
    fn int_is_copy() {
        // If this fails, TypeRegistry::new() does not pre-register the
        // primitive builtins — check doo_core/src/types/registry.rs.
        let registry = TypeRegistry::new();
        assert!(is_copy(builtin::INT, &registry));
    }
}
