//! AST to HIR Lowering
//!
//! Converts AST nodes to HIR with desugaring of complex constructs.
//!
//! ## Desugaring
//!
//! - `x += 1` → `x = x + 1`
//! - `x++` / `x--` → `x = x + 1` / `x = x - 1`
//! - `for x in iter` → while loop (basic structure)
//! - Range expressions → Range construction

mod borrow_check;
mod namespaces;
mod constraints;
mod expr;
mod for_loops;
mod helpers;
mod items;
mod stmt;
mod type_infer;
mod unify;

use doo_core::{
    infer::{BinOpKind, UnaryOpKind},
    types::{TypeId, TypeRegistry},
    Span,
};
use doo_frontend::ast::{self, Item, Program};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::types::*;

/// AST to HIR lowering context.
pub struct Lower {
    /// Collected errors during lowering.
    errors: Vec<LowerError>,
    /// Variable type tracking for typed lowering (name -> TypeId)
    var_types: FxHashMap<String, TypeId>,
    /// Scope stack for name resolution and hygiene
    scope_stack: Vec<FxHashMap<String, String>>,
    /// Counter for generating unique internal variable names
    unique_counter: u64,
    /// Track JSON stringify sources: variable name -> type of the stringified value
    /// Used to infer JSON.parse return type when parsing a variable
    json_stringify_sources: FxHashMap<String, TypeId>,
    /// Items hoisted from inside function bodies (local struct/enum declarations).
    hoisted_items: Vec<HirItem>,
    /// Known standalone function names in the program (for disambiguating Namespace::Func from EnumVariant).
    /// Only contains functions WITHOUT an associated type (i.e., not methods like Server.get).
    known_functions: FxHashSet<String>,
    /// Known qualified methods: maps (TypeName, MethodName) pairs for associated functions.
    /// e.g., Server.get -> ("Server", "get"), Database.Postgres -> ("Database", "Postgres")
    known_qualified_methods: FxHashMap<String, FxHashSet<String>>,
    /// Standalone function return-type annotations (name -> TypeExpr),
    /// collected in the pre-pass. The ownership hoisting peek resolves
    /// call results through them: a call returning an owning kind
    /// (Str/struct/collection) in an argument or discarded position is
    /// an unowned temp that never drops unless hoisted into a binding.
    pub(crate) fn_return_types: FxHashMap<String, ast::TypeExpr>,
    /// Compile-time constants declared at module level (name -> AST expression).
    /// When an identifier resolves to a known const, its expression is inlined at the use site.
    pub(crate) known_consts: FxHashMap<String, ast::Expr>,
    /// Method self-mutability: (TypeName, method) → does it declare
    /// `mut self`? The mutation rule (audit §10): a mutating method
    /// call on an immutable binding is a compile error.
    pub(crate) method_self_mut: FxHashMap<(String, String), bool>,
    /// Binding mutability by HIR name (params + lets): `let mut`
    /// and `mut` params true; plain `let`/params false.
    pub(crate) binding_muts: FxHashMap<String, bool>,
    /// Bindings currently iterated by a for-in loop (innermost
    /// last). The loop borrows the iterable read-only — mutating
    /// methods and assignments through the binding inside the body
    /// are rejected (audit §10, Rust's `iter()` borrow rule).
    pub(crate) iterated_bindings: Vec<String>,
    /// Str-binding provenance: true = the initializer produced an
    /// OWNED heap string (concat/interp, an owned-returning call).
    /// Such bindings are freed exactly once (the DropInserter's
    /// provenance-aware path); static literal bindings never free.
    pub(crate) str_binding_heap: FxHashMap<String, bool>,
    /// Str `let` bindings that this function ever reassigns. Their
    /// provenance must be uniformly heap (see heapify_static_str):
    /// a binding that starts on a static rodata literal but is later
    /// reassigned would otherwise mix static and heap pointers, and
    /// any release of the overwritten value risks freeing rodata.
    pub(crate) reassigned_str_bindings: FxHashSet<String>,
    /// Hoist counter for owned expression temporaries.
    pub(crate) hoist_counter: u64,
    /// Methods whose RESULT is a borrowed view of their receiver,
    /// declared `@borrow` in the stdlib: type name -> method names.
    /// The compiler infers borrows from calls to them (plus the
    /// index-get lang item) — users never write reference syntax.
    pub(crate) borrowing_methods: FxHashMap<String, FxHashSet<String>>,
    /// Methods whose receiver they CONSUME (`@consume`: the binding
    /// is unusable afterwards — Rust's move rule, without `mut`).
    pub(crate) consuming_methods: FxHashMap<String, FxHashSet<String>>,
    /// (type, method) → required argument count (params minus `self`):
    /// the arity check for method calls.
    pub(crate) method_arities: FxHashMap<(String, String), usize>,
    /// Borrowed bindings of the function being lowered: HIR binding
    /// name -> the HIR names of the bindings whose storage it views.
    /// Consumed by the borrow checker at the end of the function.
    pub(crate) borrowed_bindings: FxHashMap<String, Vec<String>>,
    /// The enclosing function's return type is Str (the owned-return
    /// contract applies to its returns).
    pub(crate) current_fn_returns_str: bool,
    /// Type variable table for Hindley-Milner style type inference (Phase 18/19).
    pub(crate) type_var_table: constraints::TypeVarTable,
    /// Every binding name already used in the function being lowered
    /// (params + lets + loop patterns + closure params), at ANY scope.
    /// MIR locals are function-wide by NAME: two same-name bindings in
    /// sibling/nested scopes with different types would collapse into
    /// one MIR local (one type for both). Hygienic renaming fixes the
    /// collision at the source — each rebinding gets a unique HIR name.
    pub(crate) bound_names: FxHashSet<String>,
    /// Counter for synthetic map-literal temporaries (`__map1`, ...).
    pub(crate) map_literal_counter: u64,
    pub(crate) object_literal_counter: u64,
    pub(crate) set_literal_counter: u64,

    pub(crate) array_literal_counter: usize,

    /// Counter for literal-ELEMENT owning temporaries (`$elem1`, …):
    /// a collection literal's element expressions are passed to the
    /// construction `push`/`set` calls, which only BORROW them (the
    /// call ABI) after deep-cloning into the buffer — the argument
    /// temp itself must be released at the statement's end or its
    /// own storage leaks (nested literals' buffers, struct literals'
    /// heap fields). `$elem`, NOT `$own`: the hoist-block pass
    /// double-releases `$own` names, and these release through the
    /// ordinary last-use schedule.
    pub(crate) elem_temp_counter: u64,

    // --- Namespace and visibility (lowering/namespaces.rs) ---
    /// Module of every top-level item, parallel to `program.items`
    /// (`""` = the entry file). Fed by the driver after import resolution.
    pub(crate) item_modules: Vec<String>,
    /// Declared struct/enum names (namespace names for the `.`-vs-`::` rule).
    pub(crate) known_type_names: FxHashSet<String>,
    /// Module names seen in `use` paths plus the std registry.
    pub(crate) known_modules: FxHashSet<String>,
    /// (type, method) → (is_public, declaring module).
    pub(crate) method_vis: FxHashMap<(String, String), (bool, String)>,
    /// function → (is_public, declaring module).
    pub(crate) fn_vis: FxHashMap<String, (bool, String)>,
    /// (struct, field) → (is_public, declaring module).
    pub(crate) field_vis: FxHashMap<(String, String), (bool, String)>,
    /// struct/enum → (is_public, declaring module).
    pub(crate) type_vis: FxHashMap<String, (bool, String)>,
    /// HIR function name → declaring module (set per item in the pre-pass).
    pub(crate) fn_module: FxHashMap<String, String>,
    /// Module of the function currently being lowered.
    pub(crate) current_module: String,
    /// True while lowering the receiver of a `Type::method(args)` call
    /// (synthesised as a method call on the namespace name).
    pub(crate) in_path_call: bool,
}

/// A type's source-level name as the stdlib names it in impl blocks
/// (`Array`, `Map`, `Set`, or a struct's name — the generic ORIGIN for a
/// specialization, which is where its impl methods are registered).
pub(crate) fn type_name_of(tid: TypeId, registry: &TypeRegistry) -> Option<String> {
    use doo_core::types::TypeKind;
    let info = registry.get(tid)?;
    match &info.kind {
        TypeKind::Array { .. } => Some("Array".to_string()),
        TypeKind::Map { .. } => Some("Map".to_string()),
        TypeKind::Set { .. } => Some("Set".to_string()),
        // The builtin value types are declared types too: their std
        // methods (`impl Str { … }`, `impl Int { … }`) live under these
        // names in the method tables, like a struct's do.
        TypeKind::Str => Some("Str".to_string()),
        TypeKind::Bool => Some("Bool".to_string()),
        TypeKind::Char => Some("Char".to_string()),
        TypeKind::Int => Some("Int".to_string()),
        TypeKind::Int8 => Some("Int8".to_string()),
        TypeKind::Int16 => Some("Int16".to_string()),
        TypeKind::Int32 => Some("Int32".to_string()),
        TypeKind::Int64 => Some("Int64".to_string()),
        TypeKind::UInt => Some("UInt".to_string()),
        TypeKind::UInt8 => Some("UInt8".to_string()),
        TypeKind::UInt16 => Some("UInt16".to_string()),
        TypeKind::UInt32 => Some("UInt32".to_string()),
        TypeKind::UInt64 => Some("UInt64".to_string()),
        TypeKind::Float32 => Some("Float32".to_string()),
        TypeKind::Float64 => Some("Float64".to_string()),
        TypeKind::Struct { def } => Some(
            registry
                .struct_type_args(tid)
                .map(|(origin, _)| origin)
                .unwrap_or_else(|| def.name.resolve().to_string()),
        ),
        // A named type not yet defined (an imported struct referenced
        // before its definition is lowered) still carries its name.
        TypeKind::TypeRef { name } => Some(name.resolve().to_string()),
        _ => None,
    }
}

/// The Copy classification the borrow rules need: a value whose bits ARE
/// its value (integers, floats, bools, chars) copies for free and never
/// borrows; everything that owns heap storage (Str, collections, structs
/// with owned fields, Optionals of owned values) does. Mirrors the
/// ownership analyzer's `is_copy`, kept here because the HIR crate
/// cannot depend on the analysis crate.
pub(crate) fn is_copy_type(tid: TypeId, registry: &TypeRegistry) -> bool {
    use doo_core::types::TypeKind;
    fn go(tid: TypeId, registry: &TypeRegistry, seen: &mut Vec<TypeId>) -> bool {
        if seen.contains(&tid) {
            return false;
        }
        let Some(info) = registry.get(tid) else { return false };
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
            TypeKind::Optional { inner } => go(*inner, registry, seen),
            TypeKind::Struct { def } => {
                if registry.has_drop_method(def.name.resolve()) {
                    return false;
                }
                seen.push(tid);
                let r = def.fields.iter().all(|f| go(f.type_id, registry, seen));
                seen.pop();
                r
            }
            _ => false,
        }
    }
    go(tid, registry, &mut Vec::new())
}

/// Lowering error.
#[derive(Debug, Clone)]
pub struct LowerError {
    pub message: String,
    pub span: Span,
}

impl LowerError {
    pub fn new(message: impl Into<String>, span: Span) -> Self {
        Self {
            message: message.into(),
            span,
        }
    }
}

impl Lower {
    /// Create a new lowering context.
    pub fn new() -> Self {
        Self {
            errors: Vec::new(),
            var_types: FxHashMap::default(),
            scope_stack: Vec::new(),
            unique_counter: 0,
            json_stringify_sources: FxHashMap::default(),
            hoisted_items: Vec::new(),
            known_functions: FxHashSet::default(),
            known_qualified_methods: FxHashMap::default(),
            /// Standalone function return annotations (name -> TypeExpr)
            fn_return_types: FxHashMap::default(),
            known_consts: FxHashMap::default(),
            method_self_mut: FxHashMap::default(),
            binding_muts: FxHashMap::default(),
            iterated_bindings: Vec::new(),
            str_binding_heap: FxHashMap::default(),
            reassigned_str_bindings: FxHashSet::default(),
            hoist_counter: 0,
            borrowing_methods: FxHashMap::default(),
            consuming_methods: FxHashMap::default(),
            method_arities: FxHashMap::default(),
            borrowed_bindings: FxHashMap::default(),
            current_fn_returns_str: false,
            type_var_table: constraints::TypeVarTable::new(),
            array_literal_counter: 0,
            item_modules: Vec::new(),
            known_type_names: FxHashSet::default(),
            known_modules: FxHashSet::default(),
            method_vis: FxHashMap::default(),
            fn_vis: FxHashMap::default(),
            field_vis: FxHashMap::default(),
            type_vis: FxHashMap::default(),
            fn_module: FxHashMap::default(),
            current_module: String::new(),
            in_path_call: false,
            bound_names: FxHashSet::default(),
            map_literal_counter: 0,
            object_literal_counter: 0,
            set_literal_counter: 0,
            elem_temp_counter: 0,
        }
    }

    /// Str provenance of an AST expression: does it materialize an
    /// OWNED heap string? Literals are static (rodata, never freed);
    /// concat/interpolation and calls (the owned-return contract)
    /// produce heap strings; identifiers resolve through the binding
    /// map; everything else is UNKNOWN (mixed if-exprs, ?? — handled
    /// conservatively: never freed, see the ownership report).
    pub(crate) fn str_expr_is_heap(&self, expr: &ast::Expr) -> bool {
        match &expr.kind {
            ast::ExprKind::StrLit(_) => false,
            ast::ExprKind::Binary { left, op, right } => {
                let _ = (left, right);
                if matches!(op, ast::BinaryOp::NullCoalesce) {
                    // The lowering heap-ifies the fallback of every
                    // Str-typed coalesce, so the result is always an
                    // owned heap value.
                    return self.expr_type_is_strish(expr);
                };
                // Str + Str (or Str + primitive interpolation) is the
                // concat/interpolation path — a fresh heap string.
                matches!(op, ast::BinaryOp::Add)
                    && self.expr_type_is_strish(expr)
            }
            ast::ExprKind::Call { .. } | ast::ExprKind::MethodCall { .. } => {
                self.expr_type_is_strish(expr)
            }
            ast::ExprKind::Ident(name) => self
                .str_binding_heap
                .get(&self.resolve_name(name))
                .copied()
                .unwrap_or(false),
            _ => false,
        }
    }

    /// HIR-level Str provenance (post-lowering): does this expression
    /// materialize an owned HEAP string? Mirrors the ownership
    /// analysis's `hir_str_expr_is_heap` — the two MUST agree, or a
    /// binding one side classifies static gets a heap free (freeing
    /// rodata) or a heap binding never frees (leak). Used where the
    /// decision needs the lowered form (Return, ??, Some payloads) —
    /// the AST-level `str_expr_is_heap` cannot see through calls.
    pub(crate) fn hir_str_is_heap(&self, expr: &HirExpr, registry: &TypeRegistry) -> bool {
        use doo_core::types::{builtin, TypeKind};
        if let HirExprKind::MethodCall { .. } = &expr.kind {
            // A declared `@borrow` method returns a VIEW of its
            // receiver's storage — not an owned heap buffer. Treating
            // it as owned passed the aliased pointer through (the
            // map.get double free: the Optional payload aliased the
            // table's stored string and the temp's drop freed it
            // under the table).
            if self.method_result_is_view(expr, registry) {
                return false;
            }
        }
        match &expr.kind {
            HirExprKind::Const(ConstValue::Str(_)) => false,
            // Str + Str (or Str + primitive interpolation) is the
            // concat path — a fresh heap buffer.
            HirExprKind::BinOp { op, .. }
                if matches!(op, HirBinOp::Add) =>
            {
                true
            }
            // `a ?? b`: both arms were heap-ified at lowering when
            // Str-typed, so the result is uniformly heap exactly when
            // the fallback is.
            HirExprKind::BinOp { op, rhs, .. }
                if matches!(op, HirBinOp::NullCoalesce) =>
            {
                self.hir_str_is_heap(rhs, registry)
            }
            // Calls own their results (the owned-return contract: a
            // Str-returning function returns an owned heap buffer).
            HirExprKind::Call { .. } | HirExprKind::MethodCall { .. } => true,
            // A cast TO Str from a word-like primitive runs a runtime
            // conversion (doo_int_to_str & friends) — a fresh heap
            // buffer. Pointer-represented sources format as a rodata
            // type-name constant — static.
            HirExprKind::Cast { value, to_type } => {
                if *to_type != builtin::STR {
                    return false;
                }
                matches!(
                    value
                        .type_id
                        .and_then(|t| registry.get(t).map(|i| i.kind.clone())),
                    Some(TypeKind::Int)
                        | Some(TypeKind::Int8)
                        | Some(TypeKind::Int16)
                        | Some(TypeKind::Int32)
                        | Some(TypeKind::Int64)
                        | Some(TypeKind::UInt8)
                        | Some(TypeKind::UInt16)
                        | Some(TypeKind::UInt32)
                        | Some(TypeKind::UInt64)
                        | Some(TypeKind::UInt)
                        | Some(TypeKind::Float32)
                        | Some(TypeKind::Float64)
                        | Some(TypeKind::Bool)
                        | Some(TypeKind::Char)
                )
            }
            HirExprKind::Local { name } => self
                .str_binding_heap
                .get(name)
                .copied()
                .unwrap_or(false),
            _ => false,
        }
    }

    /// A Str value an assignment target can take OVER without a
    /// clone: a freshly materialized heap buffer (a concat, a
    /// Str-returning call, a runtime primitive→Str cast) or a
    /// heap-provenance binding (assign-value consumes — the analysis
    /// suppresses the source's drop). Everything else — rodata
    /// literals, static bindings, unknown mixed forms — must be
    /// cloned on store (two owners, or a rodata free).
    pub(crate) fn hir_str_assign_is_owned(
        &self,
        expr: &HirExpr,
        registry: &TypeRegistry,
    ) -> bool {
        use doo_core::types::{builtin, TypeKind};
        if let HirExprKind::MethodCall { .. } = &expr.kind {
            // A `@borrow` view result must be cloned on store — two
            // owners would otherwise free the receiver's storage.
            if self.method_result_is_view(expr, registry) {
                return false;
            }
        }
        match &expr.kind {
            // Str + Str (or Str + primitive interpolation): a fresh
            // heap buffer per evaluation.
            HirExprKind::BinOp { op, .. } if matches!(op, HirBinOp::Add) => true,
            // A call owns its result (the owned-return contract).
            HirExprKind::Call { .. } | HirExprKind::MethodCall { .. } => true,
            // A cast TO Str from a word-like primitive runs a runtime
            // conversion — a fresh heap buffer.
            HirExprKind::Cast { value, to_type } => {
                *to_type == builtin::STR
                    && matches!(
                        value.type_id.and_then(|t| registry.get(t).map(|i| i.kind.clone())),
                        Some(TypeKind::Int)
                            | Some(TypeKind::Int8)
                            | Some(TypeKind::Int16)
                            | Some(TypeKind::Int32)
                            | Some(TypeKind::Int64)
                            | Some(TypeKind::UInt8)
                            | Some(TypeKind::UInt16)
                            | Some(TypeKind::UInt32)
                            | Some(TypeKind::UInt64)
                            | Some(TypeKind::UInt)
                            | Some(TypeKind::Float32)
                            | Some(TypeKind::Float64)
                            | Some(TypeKind::Bool)
                            | Some(TypeKind::Char)
                    )
            }
            // A heap-provenance binding: the store moves it (the
            // analysis suppresses the source's drop at its last use).
            HirExprKind::Local { name } => self
                .str_binding_heap
                .get(name)
                .copied()
                .unwrap_or(false),
            _ => false,
        }
    }

    /// A method-call expression whose result is a declared BORROWED
    /// VIEW (`@borrow`): the returned bytes alias the receiver's
    /// storage — never an owned heap buffer. Ownership rules must
    /// clone such a value before taking it over.
    fn method_result_is_view(&self, expr: &HirExpr, registry: &TypeRegistry) -> bool {
        let HirExprKind::MethodCall {
            receiver, method, ..
        } = &expr.kind
        else {
            return false;
        };
        // Resolve the receiver's type name — its own type annotation,
        // or the binding's recorded type.
        let ty_name = receiver
            .type_id
            .or_else(|| match &receiver.kind {
                HirExprKind::Local { name } => self.var_types.get(name).copied(),
                _ => None,
            })
            .and_then(|t| crate::lowering::type_name_of(t, registry));
        match ty_name {
            Some(tn) => self
                .borrowing_methods
                .get(&tn)
                .is_some_and(|ms| ms.contains(method)),
            // Type unknown: any type declaring this method `@borrow` —
            // conservative (a needless clone beats an aliased free).
            None => self
                .borrowing_methods
                .values()
                .any(|ms| ms.contains(method)),
        }
    }

    /// Best-effort static check that an expression is Str-typed: a
    /// literal, a Str binding (through var_types), a concat of
    /// Str-typed operands, or a call annotated Str. Used ONLY to
    /// decide provenance (heap vs static) — never for correctness of
    /// anything else.
    fn expr_type_is_strish(&self, expr: &ast::Expr) -> bool {
        match &expr.kind {
            ast::ExprKind::StrLit(_) => true,
            ast::ExprKind::Ident(name) => {
                match self.var_types.get(&self.resolve_name(name)) {
                    Some(_) => {
                        // var_types stores TypeId; compare via the
                        // registry in the caller when available — here
                        // approximate: bindings of Str provenance only
                        // exist for Str values.
                        self.str_binding_heap
                            .contains_key(&self.resolve_name(name))
                    }
                    None => false,
                }
            }
            ast::ExprKind::Binary { left, right, .. } => {
                self.expr_type_is_strish(left) || self.expr_type_is_strish(right)
            }
            _ => false,
        }
    }

    /// Does this AST expression materialize an OWNED value that needs
    /// caller-side ownership when passed as a call argument?
    /// Structs/collections/Optionals always (their drop glue runs);
    /// Str only with heap provenance (it needs an explicit free —
    /// binding-level Str drops stay no-op for statics).
    pub(crate) fn arg_needs_hoisting(&mut self, expr: &ast::Expr, registry: &mut TypeRegistry) -> bool {
        match &expr.kind {
            ast::ExprKind::Ident(_) => false, // bindings own themselves
            ast::ExprKind::IntLit(_)
            | ast::ExprKind::FloatLit(_)
            | ast::ExprKind::BoolLit(_)
            | ast::ExprKind::Nil
            | ast::ExprKind::StrLit(_) => false, // PODs / static rodata
            _ => {
                // A coalesce whose LEFT is a borrowed view is itself a
                // VIEW — never an owned temp. Hoisting it (the
                // receiver of `(m.get(k) ?? "x").len()`) freed the
                // view's aliased payload — the collection's stored
                // value — at the statement's end, and the collection's
                // own drop freed it again (the map.get double free).
                // The `$own_ext` fallback still releases, at the
                // hoist block's end.
                if let ast::ExprKind::Binary {
                    op: ast::BinaryOp::NullCoalesce,
                    left,
                    ..
                } = &expr.kind
                {
                    if self.left_is_borrow_view(left, registry) {
                        return false;
                    }
                }
                if self.str_expr_is_heap(expr) {
                    return true;
                }
                // Any other expression: decide by the type we can
                // lower-peek — approximate via a typed probe of the
                // expression's syntactic form.
                matches!(
                    expr.kind,
                    ast::ExprKind::ArrayLit(_)
                        | ast::ExprKind::MapLit(_)
                        | ast::ExprKind::SetLit(_)
                        | ast::ExprKind::StructLit { .. }
                        | ast::ExprKind::Closure { .. }
                        | ast::ExprKind::Call { .. }
                        | ast::ExprKind::MethodCall { .. }
                        | ast::ExprKind::Binary { .. }
                ) && self.expr_owning_kind(expr, registry)
            }
        }
    }

    /// Struct/collection/Str-typed expression probe. Ints/floats/
    /// bools never hoist (no drop, zero cost).
    fn expr_owning_kind(&mut self, expr: &ast::Expr, registry: &mut TypeRegistry) -> bool {
        use doo_core::types::TypeKind;
        // The expression's own shape tells the type for literals;
        // identifiers resolve through var_types.
        match &expr.kind {
            ast::ExprKind::ArrayLit(_) | ast::ExprKind::MapLit(_) | ast::ExprKind::SetLit(_) => {
                true
            }
            // A zero-field struct literal is a zero-sized value: no
            // heap, no drop (hoisting it added a per-call drop to
            // every Set.add — `insertIfAbsent(value, Unit {})`).
            ast::ExprKind::StructLit { fields, .. } if fields.is_empty() => false,
            ast::ExprKind::StructLit { .. } => true,
            // A closure literal is a heap object ({fn, env}); in an
            // argument or discarded position it is a temporary that
            // releases at the statement's end.
            ast::ExprKind::Closure { .. } => true,
            ast::ExprKind::Binary { op, left, right } => {
                // Concat materializes an owned Str temporary (the
                // heap-ified concat result).
                if matches!(op, ast::BinaryOp::Add) && self.expr_type_is_strish(expr) {
                    return true;
                }
                // A coalesce's result type IS its fallback's type.
                // Owned-kind results (Str fallbacks, struct/collection
                // literals, or an Optional<owned> identifier lhs)
                // must hoist: the unbound coalesce result is a temp
                // whose drop never runs otherwise (the missing
                // coalesce-receiver destructor).
                if matches!(op, ast::BinaryOp::NullCoalesce) {
                    // A coalesce whose LEFT is a borrowed view (an
                    // index read or an `@borrow` method on a
                    // collection binding) is itself a view (or aliases
                    // the fallback binding): it must NOT become an
                    // owned `$own` temp — that temp's drop would free
                    // the collection's storage. The borrow checker
                    // rejects a freshly-owned fallback in this form.
                    if self.left_is_borrow_view(left, registry) {
                        return false;
                    }
                    if self.expr_type_is_strish(expr) {
                        return true;
                    }
                    if self.expr_owning_kind(right, registry) {
                        return true;
                    }
                    if let ast::ExprKind::Ident(_) = left.kind {
                        if let Some(t) = self.peek_expr_type(left, registry) {
                            if let Some(TypeKind::Optional { inner }) =
                                registry.get(t).map(|i| i.kind.clone())
                            {
                                return matches!(
                                    registry.get(inner).map(|i| i.kind.clone()),
                                    Some(TypeKind::Str)
                                        | Some(TypeKind::Struct { .. })
                                        | Some(TypeKind::Array { .. })
                                        | Some(TypeKind::Map { .. })
                                        | Some(TypeKind::Set { .. })
                                );
                            }
                        }
                    }
                }
                false
            }
            _ => {
                // Calls (resolved through their return annotations)
                // and field reads: the light peek decides. A result of
                // an owning kind in an argument or discarded position
                // is an unowned temp — hoisting gives it exactly one
                // owner, the binding, whose drop runs at the
                // statement's end.
                let ty = self.peek_expr_type(expr, registry);
                if let Some(t) = ty {
                    return matches!(
                        registry.get(t).map(|i| i.kind.clone()),
                        Some(TypeKind::Str)
                            | Some(TypeKind::Struct { .. })
                            | Some(TypeKind::Array { .. })
                            | Some(TypeKind::Map { .. })
                            | Some(TypeKind::Set { .. })
                            | Some(TypeKind::Optional { .. })
                    );
                }
                // Unresolved method result (`a.map(f).len()`: the
                // element type depends on the closure). No std method
                // returns its receiver, and views are `@borrow`, so a
                // method result on a binding receiver that is not a
                // view is an owning temporary (its drop is a no-op
                // when the resolved type turns out to be a primitive).
                if let ast::ExprKind::MethodCall { object, method, .. } = &expr.kind {
                    if let ast::ExprKind::Ident(recv) = &object.kind {
                        // Only a real binding's methods: module calls
                        // (`Ptr.Read`, `Mem.Grow`, `Math.Abs`) have
                        // their own contracts — Ptr.Read is a raw view.
                        // Hoist temps (`$own*`) are bindings created by
                        // this pass — not yet in var_types.
                        let is_binding = recv.starts_with("$own")
                            || self
                                .var_types
                                .contains_key(&self.resolve_name(&recv.clone()));
                        if is_binding {
                            return !self.left_is_borrow_view(expr, registry);
                        }
                    }
                }
                false
            }
        }
    }

    /// AST-level test: is this expression a borrowed view (an index
    /// read or an `@borrow` method call on a binding of collection
    /// type)? Used by the hoister to keep views out of owned temps.
    fn left_is_borrow_view(&mut self, expr: &ast::Expr, registry: &mut TypeRegistry) -> bool {
        match &expr.kind {
            ast::ExprKind::Index { object, .. } => {
                matches!(object.kind, ast::ExprKind::Ident(_))
            }
            // A binding that is itself a view (`let got = m.get(1);
            // got ?? fallback`).
            ast::ExprKind::Ident(name) => self
                .borrowed_bindings
                .contains_key(&self.resolve_name(&name.clone())),
            ast::ExprKind::MethodCall { object, method, .. } => {
                let ast::ExprKind::Ident(name) = &object.kind else {
                    return false;
                };
                let Some(tid) = self.peek_expr_type(object, registry) else {
                    return false;
                };
                let _ = name;
                type_name_of(tid, registry)
                    .and_then(|tn| self.borrowing_methods.get(&tn).map(|ms| ms.contains(method)))
                    .unwrap_or(false)
            }
            _ => false,
        }
    }

    /// Is this HIR expression a BORROWED VIEW of some binding's storage?
    /// Returns the HIR names of the bindings it views when it is:
    ///   - the index-get lang item (`a[i]`, `m[k]`) — views its receiver;
    ///   - a raw index on a binding (the map index before monomorphization);
    ///   - a call to an `@borrow` method on a binding (`a.first()`);
    ///   - a binding that is itself borrowed (`let y = x` propagates);
    ///   - `lhs ?? rhs` where lhs borrows — and rhs, when a binding,
    ///     is viewed too (the result aliases whichever side won).
    /// `None` means the expression owns its value (or is a plain copy).
    pub(crate) fn borrow_sources_of(
        &self,
        expr: &HirExpr,
        registry: &TypeRegistry,
    ) -> Option<Vec<String>> {
        match &expr.kind {
            HirExprKind::Index { object, .. } => self.base_binding(object).map(|n| vec![n]),
            HirExprKind::Call { func, args } => {
                // The index-get lang item: `IndexGet(a, i)` (and the
                // map form after monomorphization) views its receiver.
                let is_index_get = matches!(&func.kind, HirExprKind::Local { name }
                    | HirExprKind::Global { name } if name == doo_core::lang_items::INDEX_GET || name == doo_core::lang_items::MAP_INDEX_GET);
                if is_index_get {
                    return args.first().and_then(|a| self.base_binding(a)).map(|n| vec![n]);
                }
                None
            }
            HirExprKind::MethodCall { receiver, method, .. } => {
                let recv = self.base_binding(receiver)?;
                // `var_types` only knows bindings that went through
                // lower_stmt; loop lowering emits its hidden iterable
                // (`__k_m_N`) as ready-made HIR, so fall back to the
                // type carried on the receiver expression itself.
                let recv_ty = self
                    .var_types
                    .get(&recv)
                    .copied()
                    .or(receiver.type_id)
                    .filter(|t| *t != doo_core::types::builtin::ANY);
                let ty_name = recv_ty.and_then(|t| type_name_of(t, registry))?;
                let is_borrow = self
                    .borrowing_methods
                    .get(&ty_name)
                    .map(|ms| ms.contains(method))
                    .unwrap_or(false);
                if is_borrow {
                    Some(vec![recv])
                } else {
                    None
                }
            }
            HirExprKind::Local { name } => self.borrowed_bindings.get(name).cloned(),
            HirExprKind::BinOp { op, lhs, rhs } if *op == HirBinOp::NullCoalesce => {
                let mut srcs = self.borrow_sources_of(lhs, registry)?;
                if let Some(r) = self.base_binding(rhs) {
                    if !srcs.contains(&r) {
                        srcs.push(r);
                    }
                }
                Some(srcs)
            }
            _ => None,
        }
    }

    /// Ownership for a loop's element binding (`for x in a`, `for k, v
    /// in m`): a borrowed view of the hidden iterable binding when the
    /// element type owns heap storage; a plain copy otherwise.
    pub(crate) fn loop_element_ownership(
        &mut self,
        var: &str,
        value: &HirExpr,
        elem_type: Option<TypeId>,
        registry: &TypeRegistry,
    ) -> Ownership {
        let owns_heap = elem_type
            .map(|t| !is_copy_type(t, registry))
            .unwrap_or(false);
        if std::env::var("DOO_DEBUG_TEMPS").is_ok() {
            eprintln!(
                "[loop-elem] {} elem_type={:?} owns_heap={} sources={:?}",
                var,
                elem_type.map(|t| registry.display_name(t)),
                owns_heap,
                self.borrow_sources_of(value, registry)
            );
        }
        if owns_heap {
            if let Some(srcs) = self.borrow_sources_of(value, registry) {
                self.borrowed_bindings.insert(var.to_string(), srcs);
                return Ownership::Borrowed { mutable: false };
            }
        }
        Ownership::Owned
    }

    /// The binding an expression reads its storage from, when that is a
    /// plain local (the index/method receiver forms that can borrow).
    fn base_binding(&self, expr: &HirExpr) -> Option<String> {
        match &expr.kind {
            HirExprKind::Local { name } => Some(name.clone()),
            _ => None,
        }
    }


    /// A type peek WITHOUT lowering: identifiers through var_types;
    /// standalone function calls resolve through the pre-collected
    /// return annotations (methods stay unresolved — their return
    /// depends on the receiver's instantiation, which the syntactic
    /// peek cannot know).
    fn peek_expr_type(&mut self, expr: &ast::Expr, registry: &mut TypeRegistry) -> Option<TypeId> {
        match &expr.kind {
            ast::ExprKind::Ident(name) => {
                self.var_types.get(&self.resolve_name(name)).copied()
            }
            // A method call's return type through the method tables
            // (the receiver's type decides the instantiation).
            ast::ExprKind::MethodCall { object, method, .. } => {
                // `Type::method(args)`: the receiver names a type, the
                // method's declared return type types the result.
                if let ast::ExprKind::Ident(name) = &object.kind {
                    if !self.is_binding_name(name) {
                        let mangled = doo_core::constants::mangle_method(name, method);
                        if let Some(rt) = self.fn_return_types.get(&mangled).cloned() {
                            return Some(self.resolve_type_expr(&rt, registry));
                        }
                    }
                }
                let recv_ty = self.peek_expr_type(object, registry)?;
                return self.infer_method_call_type(
                    recv_ty,
                    method,
                    &mut Vec::new(),
                    registry,
                );
            }
            ast::ExprKind::Path { object, name } => {
                if let ast::ExprKind::Ident(base) = &object.kind {
                    let mangled = doo_core::constants::mangle_method(base, name);
                    if let Some(rt) = self.fn_return_types.get(&mangled).cloned() {
                        return Some(self.resolve_type_expr(&rt, registry));
                    }
                }
                None
            }
            // `view ?? fallback` has the payload's type.
            ast::ExprKind::Binary { left, op, .. }
                if matches!(op, ast::BinaryOp::NullCoalesce) =>
            {
                let t = self.peek_expr_type(left, registry)?;
                match registry.get(t).map(|i| i.kind.clone()) {
                    Some(doo_core::types::TypeKind::Optional { inner }) => Some(inner),
                    Some(doo_core::types::TypeKind::Result { ok, .. }) => Some(ok),
                    _ => Some(t),
                }
            }
            // A standalone call's declared return annotation, resolved
            // through the registry. A call result of an owning kind in
            // an argument or discarded position is an unowned temp —
            // without the hoist it never drops (the discarded-call and
            // call-argument leak class).
            ast::ExprKind::Call { func, .. } => {
                match &func.kind {
                    ast::ExprKind::Ident(name) => {
                        if let Some(rt) = self.fn_return_types.get(name).cloned() {
                            return Some(self.resolve_type_expr(&rt, registry));
                        }
                        // A call through a LOCAL closure binding
                        // (`let f = () -> Str => …; f()`): the binding's
                        // Function signature — registered when the
                        // closure literal lowered — types the result.
                        // Without it the call result was untyped: an
                        // owning kind in argument or discarded position
                        // became an unowned temp whose owned heap result
                        // leaked, one allocation per call.
                        let key = self.resolve_name(name);
                        if let Some(tid) = self.var_types.get(&key).copied() {
                            if let Some(doo_core::types::TypeKind::Function { sig }) =
                                registry.get(tid).map(|i| i.kind.clone())
                            {
                                return Some(sig.return_type);
                            }
                        }
                    }
                    // `Type::method(args)` / `module::function(args)`.
                    ast::ExprKind::Path { object, name } => {
                        if let ast::ExprKind::Ident(base) = &object.kind {
                            let mangled = doo_core::constants::mangle_method(base, name);
                            if let Some(rt) = self.fn_return_types.get(&mangled).cloned() {
                                return Some(self.resolve_type_expr(&rt, registry));
                            }
                            if let Some(rt) = self.fn_return_types.get(name).cloned() {
                                return Some(self.resolve_type_expr(&rt, registry));
                            }
                        }
                    }
                    _ => {}
                }
                None
            }
            _ => None,
        }
    }

    /// Hoist owned expression-temporary call arguments into fresh
    /// bindings so the existing drop machinery owns them (the general
    /// caller-side fix for the temp-leak defect). Returns the hoist
    /// lets and a modified copy of the statement.
    pub(crate) fn hoist_owned_temps(
        &mut self,
        stmt: &ast::Stmt,
        registry: &mut TypeRegistry,
    ) -> Vec<ast::Stmt> {
        // For v1: hoist top-level call statements and call-valued
        // expressions (Expr/Let/Assign/Return/Print) — the temp-arg
        // shapes named by the audit.
        let mut hoists: Vec<ast::Stmt> = Vec::new();
        let mut stmt = stmt.clone();
        self.hoist_in_stmt(&mut stmt, &mut hoists, registry);
        if hoists.is_empty() {
            return vec![stmt];
        }
        let mut out = hoists;
        out.push(stmt);
        out
    }

    fn hoist_in_stmt(
        &mut self,
        stmt: &mut ast::Stmt,
        hoists: &mut Vec<ast::Stmt>,
        registry: &mut TypeRegistry,
    ) {
        match &mut stmt.kind {
            ast::StmtKind::Expr(e) => {
                self.hoist_in_expr(e, hoists, registry);
                // A discarded standalone-call statement whose result
                // OWNS heap data (`makeRec(50);`) must not leak: bind
                // the temp so it drops at the statement's end (Rust:
                // expression temporaries drop at the statement's end).
                // This includes METHOD calls whose result is a fresh
                // owned collection (`src.map(f);`,
                // `src.clone();`): the MIR temp has no owner, so
                // without a binding the allocation leaks (the
                // discarded-map defect). Results of borrowing
                // methods (@borrow views) and primitive returns are
                // rejected by arg_needs_hoisting — only genuinely
                // owning kinds (struct/collection/Optional/heap Str)
                // become temps, so the borrow-unit methods the old
                // exclusion worried about never hoist.
                if matches!(e.kind, ast::ExprKind::Call { .. } | ast::ExprKind::MethodCall { .. }) {
                    self.hoist_one_arg(e, hoists, registry);
                }
            }
            ast::StmtKind::Let { value, .. } => self.hoist_in_expr(value, hoists, registry),
            ast::StmtKind::Assign { value, .. } => self.hoist_in_expr(value, hoists, registry),
            // `if cond(args) { ... }`: the condition evaluates once;
            // its owned temporaries release at the end of the whole if
            // statement (Rust-2021 temporary lifetime). Without this,
            // `if s.remove(Node { id: 2 })` leaked the incoming node.
            ast::StmtKind::If { condition, .. } => {
                self.hoist_in_expr(condition, hoists, registry);
            }
            // `for x in build() { ... }`: the iterable evaluates once,
            // before the loop — hoisting to the statement start is the
            // correct placement.
            ast::StmtKind::For { iterable, .. } => {
                if let Some(it) = iterable.as_mut() {
                    self.hoist_in_expr(it, hoists, registry);
                }
            }
            ast::StmtKind::Return(values) => {
                for v in values.iter_mut() {
                    self.hoist_in_expr(v, hoists, registry);
                }
            }
            // `print(a, (r ?? d).x, ...)`: the statement's owned
            // temporaries live to the statement's end — hoist the
            // owned-kind args so their drops run (an unbound nested
            // temp otherwise never drops — the missing
            // coalesce-receiver destructor).
            ast::StmtKind::Print(exprs) => {
                for e in exprs.iter_mut() {
                    self.hoist_one_arg(e, hoists, registry);
                }
            }
            _ => {}
        }
    }

    fn hoist_in_expr(&mut self, expr: &mut ast::Expr, hoists: &mut Vec<ast::Stmt>, registry: &mut TypeRegistry) {
        let expr_is_strish = self.expr_type_is_strish(expr);
        match &mut expr.kind {
            ast::ExprKind::Call { func, args } => {
                self.hoist_in_expr(func, hoists, registry);
                // The payload-wrapping constructors (`Some(x)`, `Ok(x)`,
                // `Err(x)`) MOVE their argument into the result. A
                // hoisted owned temp would drop the moved bytes at the
                // statement's end — the result's nested field boxes
                // then dangled (`Some(Q { value: n })` dropped `n`
                // early and the unwrapped value read freed memory).
                let consumes_payload = matches!(&func.kind, ast::ExprKind::Ident(n)
                    if matches!(n.as_str(), "Some" | "Ok" | "Err"));
                for a in args.iter_mut() {
                    if consumes_payload {
                        self.hoist_in_expr(a, hoists, registry);
                    } else {
                        self.hoist_one_arg(a, hoists, registry);
                    }
                }
            }
            ast::ExprKind::MethodCall { object, method, args, .. } => {
                // The receiver materializes an owned value too
                // (`expr.method()`): hoist it so its snapshot drops at
                // the statement's end — the unbound
                // `(m.get(i) ?? "x").len()` leak. LITERAL receivers
                // hoist as well, EXCEPT when the callee TAKES OVER the
                // receiver's storage: an `@consume` method (map,
                // filter) releases the receiver inside the callee, and
                // an `@borrow` view method's result views the receiver
                // (the view's borrow rules govern its lifetime — the
                // hoisted temp would drop under the view). Every other
                // literal receiver (`["a","b"].join("-")` — the temp's
                // buffer and elements) LEAKED unhoisted: the literal
                // desugars to a Block-scoped `__arrN` temp inside the
                // statement's value, which no drop pass ever descends
                // into.
                let literal_type_name = match &object.kind {
                    ast::ExprKind::ArrayLit(_) => Some("Array".to_string()),
                    ast::ExprKind::MapLit(_) => Some("Map".to_string()),
                    ast::ExprKind::SetLit(_) => Some("Set".to_string()),
                    ast::ExprKind::StructLit { name, .. } => Some(name.clone()),
                    _ => None,
                };
                let callee_takes_over = literal_type_name.is_some_and(|tn| {
                    self.consuming_methods
                        .get(&tn)
                        .is_some_and(|ms| ms.contains(method))
                        || self
                            .borrowing_methods
                            .get(&tn)
                            .is_some_and(|ms| ms.contains(method))
                });
                if !callee_takes_over {
                    self.hoist_one_arg(object, hoists, registry);
                };
                for a in args.iter_mut() {
                    self.hoist_one_arg(a, hoists, registry);
                }
            }
            ast::ExprKind::Binary { left, right, op } => {
                // `view ?? fallback` (a borrowed read on the left): the
                // whole coalesce is a view and must never become an
                // owned temp. The fallback, when it is an owning
                // expression, becomes an `$own_ext` temp instead — the
                // drop inserter releases it at the view binding's last
                // use (Rust's temporary lifetime extension), so it is
                // dropped exactly once whether or not it wins.
                if matches!(op, ast::BinaryOp::NullCoalesce)
                    && self.left_is_borrow_view(left, registry)
                {
                    self.hoist_in_expr(left, hoists, registry);
                    self.hoist_in_expr(right, hoists, registry);
                    if !matches!(right.kind, ast::ExprKind::Ident(_))
                        && (expr_is_strish
                            || self.expr_type_is_strish(right)
                            || self.expr_owning_kind(right, registry))
                    {
                        let heapify = (expr_is_strish || self.expr_type_is_strish(right))
                            && !self.str_expr_is_heap(right);
                        self.hoist_one_as(right, hoists, registry, "$own_ext", heapify);
                    }
                    return;
                }
                self.hoist_in_expr(left, hoists, registry);
                self.hoist_in_expr(right, hoists, registry);
            }
            ast::ExprKind::Path { .. } => {
                // A namespace path (`Type::method`) owns nothing.
            }
            ast::ExprKind::Field { object, .. } => {
                // The object of a field access may be an owned
                // temporary (`(r ?? fallback).id`, `makeNode().id`):
                // hoist it so its release runs at the statement's end
                // — an unbound nested temp's drop never runs (the
                // missing coalesce-receiver destructor). Ident
                // objects (bindings) own themselves and never hoist.
                self.hoist_one_arg(object, hoists, registry);
            }
            ast::ExprKind::Index { object, index } => {
                self.hoist_in_expr(object, hoists, registry);
                self.hoist_in_expr(index, hoists, registry);
            }
            // Wrapper expressions: recurse so `!s.remove(temp)`,
            // `cond ? f(a) : b`, `(x as T).method(temp)` and friends
            // still hoist their owned temporaries.
            ast::ExprKind::Unary { expr, .. } => {
                self.hoist_in_expr(expr, hoists, registry);
            }
            ast::ExprKind::Cast { expr, .. } => {
                self.hoist_in_expr(expr, hoists, registry);
            }
            ast::ExprKind::Ternary {
                condition,
                then_expr,
                else_expr,
            } => {
                self.hoist_in_expr(condition, hoists, registry);
                self.hoist_in_expr(then_expr, hoists, registry);
                self.hoist_in_expr(else_expr, hoists, registry);
            }
            ast::ExprKind::IfExpr {
                condition,
                then_branch,
                else_branch,
            } => {
                self.hoist_in_expr(condition, hoists, registry);
                self.hoist_in_expr(then_branch, hoists, registry);
                if let Some(e) = else_branch.as_mut() {
                    self.hoist_in_expr(e, hoists, registry);
                }
            }
            ast::ExprKind::Range { start, end, .. } => {
                self.hoist_in_expr(start, hoists, registry);
                self.hoist_in_expr(end, hoists, registry);
            }
            ast::ExprKind::UnwrapOrPanic { expr, message } => {
                self.hoist_in_expr(expr, hoists, registry);
                self.hoist_in_expr(message, hoists, registry);
            }
            ast::ExprKind::Try(e) | ast::ExprKind::Spread(e) | ast::ExprKind::Err(e) => {
                self.hoist_in_expr(e, hoists, registry);
            }
            ast::ExprKind::Ok(vs) => {
                for v in vs.iter_mut() {
                    self.hoist_in_expr(v, hoists, registry);
                }
            }
            ast::ExprKind::Match { values, .. } => {
                for v in values.iter_mut() {
                    self.hoist_in_expr(v, hoists, registry);
                }
            }
            ast::ExprKind::TupleLit(elems) => {
                for e in elems.iter_mut() {
                    self.hoist_in_expr(e, hoists, registry);
                }
            }
            // Set literals: the desugared per-element add() calls are
            // SYNTHETIC statements — the source-level hoisting pass
            // must hoist the owned element temporaries itself, or
            // their ownership leaks (the set-literal element leak:
            // add stores a CLONE, but the incoming literal never
            // dropped). Array/map literals are NOT here: their
            // elements MOVE into the buffer bitwise (no incoming
            // temp drop is owed — hoisting them would drop moved
            // bytes twice).
            ast::ExprKind::SetLit(els) => {
                for e in els.iter_mut() {
                    self.hoist_one_arg(e, hoists, registry);
                }
            }
            _ => {}
        }
    }

    /// Hoist ONE argument if it is an owning temporary.
    fn hoist_one_arg(
        &mut self,
        arg: &mut ast::Expr,
        hoists: &mut Vec<ast::Stmt>,
        registry: &mut TypeRegistry,
    ) {
        self.hoist_in_expr(arg, hoists, registry);
        if !self.arg_needs_hoisting(arg, registry) {
            return;
        }
        self.hoist_one_as(arg, hoists, registry, "$own", false);
    }

    /// Bind `arg` to a fresh compiler temp (`$own` / `$own_ext`) and
    /// replace it with the temp's name. `heapify` wraps a static Str
    /// value as `value + ""` so the temp owns a heap string (a
    /// coalesce result must be uniformly heap or uniformly static).
    fn hoist_one_as(
        &mut self,
        arg: &mut ast::Expr,
        hoists: &mut Vec<ast::Stmt>,
        _registry: &mut TypeRegistry,
        prefix: &str,
        heapify: bool,
    ) {
        self.hoist_counter += 1;
        let name = format!("{}{}", prefix, self.hoist_counter);
        let value = std::mem::replace(
            arg,
            ast::Expr::new(ast::ExprKind::IntLit(0), doo_core::Span::dummy()),
        );
        let value = if heapify {
            ast::Expr::new(
                ast::ExprKind::Binary {
                    left: Box::new(value),
                    op: ast::BinaryOp::Add,
                    right: Box::new(ast::Expr::new(
                        ast::ExprKind::StrLit(String::new()),
                        doo_core::Span::dummy(),
                    )),
                },
                doo_core::Span::dummy(),
            )
        } else {
            value
        };
        hoists.push(ast::Stmt::new(
            ast::StmtKind::Let {
                // Mutable: hoisted temps may receive `mut self` method
                // calls (`[1, 2].concat(...)` — the receiver is a temp
                // after receiver-hoisting).
                mutable: true,
                pattern: ast::Pattern::new(
                    ast::PatternKind::Ident(name.clone()),
                    value.span,
                ),
                type_ann: None,
                value,
            },
            doo_core::Span::dummy(),
        ));
        *arg = ast::Expr::new(
            ast::ExprKind::Ident(name),
            doo_core::Span::dummy(),
        );
    }

    /// Generate a unique suffix for internal variable names.
    pub(crate) fn unique_suffix(&mut self) -> u64 {
        let id = self.unique_counter;
        self.unique_counter += 1;
        id
    }

    /// Push a new scope onto the scope stack.
    /// One owned heap clone of a static Str expression: `v + ""` —
    /// the established heap-ification idiom (the concat result is a
    /// fresh malloc'd C string). Used to give an ever-reassigned Str
    /// binding uniform heap provenance: every drop of it — a
    /// reassignment release or the scope-end free — is then a heap
    /// free, never a rodata free.
    /// Bind a literal-ELEMENT expression to a compiler temp before it
    /// is passed to the construction call (`__arrN.push(el)`): the
    /// call only borrows its argument (pointer to the caller's slot)
    /// after deep-cloning the value into the buffer — without a
    /// binding, the argument temp has no owner and its own storage
    /// leaks. The temp is a plain `$elemN` Let, so the ordinary
    /// last-use drop schedule releases it at the statement's end
    /// (Rust's expression-end temporary lifetime).
    pub(crate) fn elem_temp(
        &mut self,
        lowered: HirExpr,
        span: doo_core::Span,
        stmts: &mut Vec<HirStmt>,
    ) -> HirExpr {
        self.elem_temp_counter += 1;
        let temp = format!("$elem{}", self.elem_temp_counter);
        let ty = lowered.type_id;
        stmts.push(HirStmt::new(
            HirStmtKind::Let {
                name: temp.clone(),
                type_id: ty,
                value: lowered,
                mutable: false,
                ownership: crate::Ownership::Owned,
            },
            span,
        ));
        let mut out = HirExpr::new(HirExprKind::Local { name: temp }, span);
        // The temp's reference carries the type so downstream type
        // inference flows through (the literal's common element type
        // reads the elements' type_ids — an untyped temp collapsed
        // `[[1,2],[3,4]]` to [Any] and the nested loop's index
        // reached MIR unconverted).
        out.type_id = ty;
        out
    }

    pub(crate) fn heapify_static_str(v: ast::Expr) -> ast::Expr {
        let span = v.span;
        ast::Expr::new(
            ast::ExprKind::Binary {
                left: Box::new(v),
                op: ast::BinaryOp::Add,
                right: Box::new(ast::Expr::new(
                    ast::ExprKind::StrLit(String::new()),
                    span,
                )),
            },
            span,
        )
    }

    pub fn push_scope(&mut self) {
        self.scope_stack.push(FxHashMap::default());
    }

    /// Pop the current scope from the scope stack.
    pub fn pop_scope(&mut self) {
        self.scope_stack.pop();
    }

    /// Begin a function: reset binding tracking and seed with the
    /// parameter names (params are never renamed — they are the
    /// function's ABI).
    pub(crate) fn begin_function_scope(&mut self, param_names: &[String]) {
        self.bound_names.clear();
        self.borrowed_bindings.clear();
        self.scope_stack.clear();
        self.push_scope();
        for p in param_names {
            self.bound_names.insert(p.clone());
        }
    }

    /// End the function's binding scope.
    pub(crate) fn end_function_scope(&mut self) {
        self.scope_stack.clear();
        self.bound_names.clear();
        self.binding_muts.clear();
        self.iterated_bindings.clear();
        self.str_binding_heap.clear();
        self.reassigned_str_bindings.clear();
        self.current_fn_returns_str = false;
    }

    /// Register parameter mutability for the function being lowered
    /// (`mut self`, `mut x`).
    pub(crate) fn register_param_muts(
        &mut self,
        params: &[(String, Option<ast::TypeExpr>)],
        param_muts: &[bool],
    ) {
        for (i, (name, _)) in params.iter().enumerate() {
            let is_mut = param_muts.get(i).copied().unwrap_or(false);
            self.binding_muts.insert(name.clone(), is_mut);
        }
    }

    /// Register a binding hygienically and return its HIR name.
    ///
    /// MIR locals are function-wide by NAME, so a rebinding of an
    /// already-bound name (anywhere in the function — sibling scope,
    /// later statement, loop pattern) MUST get a unique HIR name, or
    /// the two bindings collapse into one MIR local and the later
    /// type overwrites the earlier. The rename is recorded in the
    /// current scope so references within it resolve correctly.
    pub(crate) fn define_binding(&mut self, ast_name: &str) -> String {
        let hir_name = if self.bound_names.contains(ast_name) {
            format!("{}__{}", ast_name, self.unique_suffix())
        } else {
            ast_name.to_string()
        };
        self.bound_names.insert(hir_name.clone());
        self.define_name(ast_name, hir_name.clone());
        hir_name
    }

    /// Define a name in the current scope.
    pub fn define_name(&mut self, ast_name: &str, hir_name: String) {
        if let Some(scope) = self.scope_stack.last_mut() {
            scope.insert(ast_name.to_string(), hir_name);
        }
    }

    /// Resolve a name from the scope stack.
    pub fn resolve_name(&self, ast_name: &str) -> String {
        for scope in self.scope_stack.iter().rev() {
            if let Some(hir_name) = scope.get(ast_name) {
                return hir_name.clone();
            }
        }
        ast_name.to_string()
    }

    /// Emit a lowering error.
    pub fn emit_error(&mut self, message: impl Into<String>, span: Span) {
        self.errors.push(LowerError::new(message, span));
    }

    /// Recursively substitute a local variable name in a statement.
    fn substitute_local_in_stmt(&self, stmt: &mut HirStmt, old_name: &str, new_name: &str) {
        self.substitute_local_in_stmt_kind(&mut stmt.kind, old_name, new_name);
    }

    fn substitute_local_in_stmt_kind(
        &self,
        kind: &mut HirStmtKind,
        old_name: &str,
        new_name: &str,
    ) {
        match kind {
            HirStmtKind::Let { value, .. } => {
                self.substitute_local_in_expr(value, old_name, new_name);
            }
            HirStmtKind::TupleLet { value, .. } => {
                self.substitute_local_in_expr(value, old_name, new_name);
            }
            HirStmtKind::Expr(expr) => {
                self.substitute_local_in_expr(expr, old_name, new_name);
            }
            HirStmtKind::Assign { target, value, .. } => {
                self.substitute_local_in_expr(target, old_name, new_name);
                self.substitute_local_in_expr(value, old_name, new_name);
            }
            HirStmtKind::If {
                condition,
                then_block,
                else_block,
                ..
            } => {
                self.substitute_local_in_expr(condition, old_name, new_name);
                for s in then_block {
                    self.substitute_local_in_stmt(s, old_name, new_name);
                }
                if let Some(else_stmts) = else_block {
                    for s in else_stmts {
                        self.substitute_local_in_stmt(s, old_name, new_name);
                    }
                }
            }
            HirStmtKind::While {
                condition,
                body,
                increment,
            } => {
                self.substitute_local_in_expr(condition, old_name, new_name);
                for s in body {
                    self.substitute_local_in_stmt(s, old_name, new_name);
                }
                for s in increment {
                    self.substitute_local_in_stmt(s, old_name, new_name);
                }
            }
            HirStmtKind::Return(exprs) => {
                for expr in exprs {
                    self.substitute_local_in_expr(expr, old_name, new_name);
                }
            }
            HirStmtKind::ManualErrorExtract { expr, .. } => {
                self.substitute_local_in_expr(expr, old_name, new_name);
            }
            HirStmtKind::Break | HirStmtKind::Continue | HirStmtKind::Drop { .. } => {}
        }
    }

    fn substitute_local_in_expr(&self, expr: &mut HirExpr, old_name: &str, new_name: &str) {
        match &mut expr.kind {
            HirExprKind::Local { name, .. } => {
                if name == old_name {
                    *name = new_name.to_string();
                }
            }
            HirExprKind::BinOp { lhs, rhs, .. } => {
                self.substitute_local_in_expr(lhs, old_name, new_name);
                self.substitute_local_in_expr(rhs, old_name, new_name);
            }
            HirExprKind::UnaryOp { operand, .. } => {
                self.substitute_local_in_expr(operand, old_name, new_name);
            }
            HirExprKind::Call { func, args, .. } => {
                self.substitute_local_in_expr(func, old_name, new_name);
                for arg in args {
                    self.substitute_local_in_expr(arg, old_name, new_name);
                }
            }
            HirExprKind::MethodCall { receiver, args, .. } => {
                self.substitute_local_in_expr(receiver, old_name, new_name);
                for arg in args {
                    self.substitute_local_in_expr(arg, old_name, new_name);
                }
            }
            HirExprKind::Field { object, .. } => {
                self.substitute_local_in_expr(object, old_name, new_name);
            }
            HirExprKind::Index { object, index, .. } => {
                self.substitute_local_in_expr(object, old_name, new_name);
                self.substitute_local_in_expr(index, old_name, new_name);
            }
            HirExprKind::Array(elements) => {
                for el in elements {
                    self.substitute_local_in_expr(el, old_name, new_name);
                }
            }
            HirExprKind::Map(entries) => {
                for (k, v) in entries {
                    self.substitute_local_in_expr(k, old_name, new_name);
                    self.substitute_local_in_expr(v, old_name, new_name);
                }
            }
            HirExprKind::Tuple(elements) => {
                for el in elements {
                    self.substitute_local_in_expr(el, old_name, new_name);
                }
            }
            HirExprKind::Struct { fields, .. } => {
                for (_, val) in fields {
                    self.substitute_local_in_expr(val, old_name, new_name);
                }
            }
            HirExprKind::EnumVariant { payload, .. } => {
                for p in payload {
                    self.substitute_local_in_expr(p, old_name, new_name);
                }
            }
            HirExprKind::Spread(inner) => {
                self.substitute_local_in_expr(inner, old_name, new_name);
            }
            HirExprKind::If {
                condition,
                then_expr,
                else_expr,
                ..
            } => {
                self.substitute_local_in_expr(condition, old_name, new_name);
                self.substitute_local_in_expr(then_expr, old_name, new_name);
                if let Some(el) = else_expr {
                    self.substitute_local_in_expr(el, old_name, new_name);
                }
            }
            HirExprKind::Block { stmts, expr, .. } => {
                for s in stmts {
                    self.substitute_local_in_stmt(s, old_name, new_name);
                }
                if let Some(e) = expr {
                    self.substitute_local_in_expr(e, old_name, new_name);
                }
            }
            HirExprKind::Match { values, arms, .. } => {
                for v in values {
                    self.substitute_local_in_expr(v, old_name, new_name);
                }
                for arm in arms {
                    if let Some(guard) = &mut arm.guard {
                        self.substitute_local_in_expr(guard, old_name, new_name);
                    }
                    self.substitute_local_in_expr(&mut arm.body, old_name, new_name);
                }
            }
            HirExprKind::Range { start, end, .. } => {
                self.substitute_local_in_expr(start, old_name, new_name);
                self.substitute_local_in_expr(end, old_name, new_name);
            }
            HirExprKind::Closure { body, .. } => {
                self.substitute_local_in_expr(body, old_name, new_name);
            }
            HirExprKind::Ok(inner)
            | HirExprKind::Err(inner)
            | HirExprKind::Try(inner)
            | HirExprKind::Move(inner)
            | HirExprKind::Clone(inner) => {
                self.substitute_local_in_expr(inner, old_name, new_name);
            }
            HirExprKind::UnwrapOrPanic {
                expr: inner,
                message,
            } => {
                self.substitute_local_in_expr(inner, old_name, new_name);
                self.substitute_local_in_expr(message, old_name, new_name);
            }
            HirExprKind::Borrow { expr: inner, .. } => {
                self.substitute_local_in_expr(inner, old_name, new_name);
            }
            HirExprKind::Cast { value, .. } => {
                self.substitute_local_in_expr(value, old_name, new_name);
            }
            HirExprKind::Await(inner) | HirExprKind::Spawn { body: inner } => {
                self.substitute_local_in_expr(inner, old_name, new_name);
            }
            HirExprKind::ScopeBlock { stmts } => {
                for s in stmts {
                    self.substitute_local_in_stmt(s, old_name, new_name);
                }
            }
            // Literals and constants don't have local references
            HirExprKind::Const(_) | HirExprKind::Global { .. } => {}
        }
    }

    /// Lower an entire program.
    pub fn lower_program(&mut self, program: &Program) -> HirProgram {
        // Pre-collect const names and values for inline substitution at use sites
        for item in &program.items {
            if let Item::Const(c) = item {
                self.known_consts.insert(c.name.clone(), c.value.clone());
            }
        }

        // Pre-collect function names for namespace-qualified call disambiguation
        for item in &program.items {
            if let Item::Function(f) = item {
                if let Some(ref assoc_type) = f.associated_type {
                    // Associated method: track under its type namespace
                    self.known_qualified_methods
                        .entry(assoc_type.clone())
                        .or_default()
                        .insert(f.name.clone());
                } else {
                    // Standalone function only
                    self.known_functions.insert(f.name.clone());
                    if let Some(ref rt) = f.return_type {
                        self.fn_return_types.insert(f.name.clone(), rt.clone());
                    }
                }
            }
        }

        let mut items: Vec<HirItem> = program
            .items
            .iter()
            .filter_map(|item| self.lower_item(item))
            .collect();

        // Append any struct/enum declarations hoisted from inside function bodies
        items.append(&mut self.hoisted_items);

        HirProgram {
            items,
            span: program.span,
        }
    }

    pub fn lower_program_typed(
        &mut self,
        program: &Program,
        registry: &mut TypeRegistry,
    ) -> HirProgram {
        // Pre-collect const names and values for inline substitution at use sites
        for item in &program.items {
            if let Item::Const(c) = item {
                self.known_consts.insert(c.name.clone(), c.value.clone());
            }
        }

        // FIRST PASS — register every type declaration before any body
        // is lowered. The merged program lists the entry file's items
        // first and the imported modules' items after; without this
        // pass, a body lowered early resolves `Array<Str>` against a
        // not-yet-declared name (an unresolved TypeRef) and every use
        // of the generic form degrades. The full definitions are
        // lowered again below; registration is idempotent.
        for item in &program.items {
            match item {
                Item::Struct(s) => {
                    let _ = self.lower_struct_typed(s, registry);
                }
                Item::Enum(e) => {
                    let _ = self.lower_enum_typed(e, registry);
                }
                _ => {}
            }
        }

        // Module origin of every item (visibility is enforced across
        // module boundaries only — see lowering/namespaces.rs).
        for (idx, item) in program.items.iter().enumerate() {
            let module = self.item_modules.get(idx).cloned().unwrap_or_default();
            match item {
                Item::Function(f) => {
                    if let Some(ref assoc_type) = f.associated_type {
                        let hir_name = doo_core::constants::mangle_method(assoc_type, &f.name);
                        self.fn_module.insert(hir_name, module.clone());
                        self.method_vis.insert((assoc_type.clone(), f.name.clone()), (f.is_public, module.clone()));
                    } else {
                        self.fn_module.insert(f.name.clone(), module.clone());
                        self.fn_vis.insert(f.name.clone(), (f.is_public, module));
                    }
                }
                Item::Impl(impl_decl) => {
                    for method in &impl_decl.methods {
                        let hir_name = doo_core::constants::mangle_method(&impl_decl.struct_name, &method.name);
                        self.fn_module.insert(hir_name, module.clone());
                        self.method_vis.insert(
                            (impl_decl.struct_name.clone(), method.name.clone()),
                            (method.is_public, module.clone()),
                        );
                    }
                }
                Item::Struct(s) => {
                    self.type_vis.insert(s.name.clone(), (s.is_public, module.clone()));
                    for field in &s.fields {
                        self.field_vis.insert((s.name.clone(), field.name.clone()), (field.is_public, module.clone()));
                    }
                }
                Item::Enum(e) => {
                    self.type_vis.insert(e.name.clone(), (e.is_public, module));
                }
                Item::Import(i) => {
                    for seg in &i.path {
                        self.known_modules.insert(seg.clone());
                    }
                }
                _ => {}
            }
        }

        // Pre-collect all function names so we can disambiguate
        // Namespace::Func(args) from EnumVariant during expression lowering.
        for item in &program.items {
            match item {
                Item::Function(f) => {
                    if let Some(ref assoc_type) = f.associated_type {
                        self.known_type_names.insert(assoc_type.clone());
                        // Associated method: track under its type namespace
                        self.known_qualified_methods
                            .entry(assoc_type.clone())
                            .or_default()
                            .insert(f.name.clone());
                        // `mut self` decides the mutation rule for
                        // receiver bindings (audit §10).
                        self.method_self_mut.insert(
                            (assoc_type.clone(), f.name.clone()),
                            f.param_muts.first().copied().unwrap_or(false),
                        );
                        if f.decorators.iter().any(|d| d.name == "borrow") {
                            self.borrowing_methods
                                .entry(assoc_type.clone())
                                .or_default()
                                .insert(f.name.clone());
                        }
                        if f.decorators.iter().any(|d| d.name == "consume") {
                            self.consuming_methods
                                .entry(assoc_type.clone())
                                .or_default()
                                .insert(f.name.clone());
                        }
                        self.method_arities.insert(
                            (assoc_type.clone(), f.name.clone()),
                            f.params.len().saturating_sub(1),
                        );
                        // A method of a non-generic type: its declared
                        // return type types the call result
                        // (`let p = Point::new()`), so the binding's type
                        // is known for the visibility and view rules.
                        if f.type_params.is_empty() {
                            if let Some(rt) = &f.return_type {
                                self.fn_return_types.entry(doo_core::constants::mangle_method(assoc_type, &f.name)).or_insert_with(|| rt.clone());
                            }
                        }
                        // A destructor opts the type out of Copy for
                        // every decision made DURING lowering (loop
                        // elements, view bindings) — not only for the
                        // post-monorphization ownership analysis.
                        if f.name == "drop" {
                            registry.mark_has_drop_method(&assoc_type);
                        }
                    } else {
                        // Standalone function only
                        self.known_functions.insert(f.name.clone());
                        if let Some(ref rt) = f.return_type {
                            self.fn_return_types.insert(f.name.clone(), rt.clone());
                        }
                    }
                }
                Item::Impl(impl_decl) => {
                    // Impl block methods are associated methods
                    for method in &impl_decl.methods {
                        self.known_qualified_methods
                            .entry(impl_decl.struct_name.clone())
                            .or_default()
                            .insert(method.name.clone());
                        self.known_functions.insert(method.name.clone());
                        self.method_self_mut.insert(
                            (impl_decl.struct_name.clone(), method.name.clone()),
                            method.param_muts.first().copied().unwrap_or(false),
                        );
                        if method.decorators.iter().any(|d| d.name == "borrow") {
                            self.borrowing_methods
                                .entry(impl_decl.struct_name.clone())
                                .or_default()
                                .insert(method.name.clone());
                        }
                        if method.decorators.iter().any(|d| d.name == "consume") {
                            self.consuming_methods
                                .entry(impl_decl.struct_name.clone())
                                .or_default()
                                .insert(method.name.clone());
                        }
                        self.method_arities.insert(
                            (impl_decl.struct_name.clone(), method.name.clone()),
                            method.params.len().saturating_sub(1),
                        );
                        if impl_decl.type_params.is_empty() && method.type_params.is_empty() {
                            if let Some(rt) = &method.return_type {
                                let hir_name = doo_core::constants::mangle_method(&impl_decl.struct_name, &method.name);
                                self.fn_return_types.entry(hir_name).or_insert_with(|| rt.clone());
                            }
                        }
                        if method.name == "drop" {
                            registry.mark_has_drop_method(&impl_decl.struct_name);
                        }
                    }
                }
                _ => {}
            }
        }

        for item in &program.items {
            match item {
                Item::Struct(s) => {
                    registry.declare_named(&s.name);
                    self.known_type_names.insert(s.name.clone());
                }
                Item::Enum(e) => {
                    registry.declare_named(&e.name);
                    self.known_type_names.insert(e.name.clone());
                }
                Item::Impl(i) => {
                    self.known_type_names.insert(i.struct_name.clone());
                }
                _ => {}
            }
        }

        let mut items: Vec<HirItem> = program
            .items
            .iter()
            .filter_map(|item| self.lower_item_typed(item, registry))
            .collect();

        // Register hoisted items (local struct/enum) in type registry
        for hoisted in &self.hoisted_items {
            match hoisted {
                HirItem::Struct(s) => {
                    registry.declare_named(&s.name);
                }
                HirItem::Enum(e) => {
                    registry.declare_named(&e.name);
                }
                _ => {}
            }
        }

        // Append hoisted items from inside function bodies
        items.append(&mut self.hoisted_items);

        HirProgram {
            items,
            span: program.span,
        }
    }

    /// Get collected errors.
    pub fn errors(&self) -> &[LowerError] {
        &self.errors
    }

    /// Check if lowering had errors.
    pub fn has_errors(&self) -> bool {
        !self.errors.is_empty()
    }
}

impl Default for Lower {
    fn default() -> Self {
        Self::new()
    }
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use doo_frontend::Parser;

    fn parse_and_lower(source: &str) -> HirProgram {
        let mut parser = Parser::new(source, 0);
        let program = parser.parse_program().unwrap();
        let mut lower = Lower::new();
        lower.lower_program(&program)
    }

    #[test]
    fn test_lower_int_literal() {
        let hir = parse_and_lower("let x = 42");
        assert_eq!(hir.items.len(), 0); // Top-level statements not supported in HIR items
    }

    #[test]
    fn test_lower_function() {
        let hir = parse_and_lower("fn add(a: Int, b: Int) -> Int { return a + b; }");
        assert_eq!(hir.items.len(), 1);
        if let HirItem::Function(f) = &hir.items[0] {
            assert_eq!(f.name, "add");
            assert_eq!(f.params.len(), 2);
        } else {
            panic!("Expected function");
        }
    }

    #[test]
    fn test_lower_struct() {
        let hir = parse_and_lower("struct User { name: Str, age: Int }");
        assert_eq!(hir.items.len(), 1);
        if let HirItem::Struct(s) = &hir.items[0] {
            assert_eq!(s.name, "User");
            assert_eq!(s.fields.len(), 2);
        } else {
            panic!("Expected struct");
        }
    }

    #[test]
    fn test_desugar_compound_assign() {
        let hir = parse_and_lower("fn test() { let mut x = 1;\n x += 2; }");
        if let HirItem::Function(f) = &hir.items[0] {
            // Second statement should be desugared assignment
            assert_eq!(f.body.len(), 2);
            if let HirStmtKind::Assign { value, .. } = &f.body[1].kind {
                assert!(matches!(
                    value.kind,
                    HirExprKind::BinOp {
                        op: HirBinOp::Add,
                        ..
                    }
                ));
            } else {
                panic!("Expected assign");
            }
        }
    }

    #[test]
    fn test_desugar_increment() {
        let hir = parse_and_lower("fn test() { let mut x = 0;\n x++; }");
        if let HirItem::Function(f) = &hir.items[0] {
            assert_eq!(f.body.len(), 2);
            if let HirStmtKind::Assign { value, .. } = &f.body[1].kind {
                assert!(matches!(
                    value.kind,
                    HirExprKind::BinOp {
                        op: HirBinOp::Add,
                        ..
                    }
                ));
            } else {
                panic!("Expected assign from increment");
            }
        }
    }

    #[test]
    fn test_desugar_infinite_for_loop() {
        // Note: New parser requires pattern; infinite loop uses wildcard or ident + no iterable
        let hir = parse_and_lower("fn test() { for _ { break; } }");
        if let HirItem::Function(f) = &hir.items[0] {
            assert_eq!(f.body.len(), 1);
            if let HirStmtKind::While {
                condition, body, ..
            } = &f.body[0].kind
            {
                // Infinite loop has condition = true
                assert!(matches!(
                    condition.kind,
                    HirExprKind::Const(ConstValue::Bool(true))
                ));
                // Body contains break
                assert_eq!(body.len(), 1);
                assert!(matches!(body[0].kind, HirStmtKind::Break));
            } else {
                panic!("Expected while loop for desugared for loop");
            }
        }
    }

    #[test]
    fn test_desugar_range_for_loop() {
        let hir = parse_and_lower("fn test() { for i in 0..10 { print(i); } }");
        if let HirItem::Function(f) = &hir.items[0] {
            assert_eq!(f.body.len(), 1);
            // Desugared to block expression containing: let __idx = 0; while __idx < 10 { ... }
            if let HirStmtKind::Expr(expr) = &f.body[0].kind {
                if let HirExprKind::Block { stmts, .. } = &expr.kind {
                    // First stmt: let __i_idx = 0
                    assert_eq!(stmts.len(), 2);
                    if let HirStmtKind::Let { name, mutable, .. } = &stmts[0].kind {
                        assert!(name.contains("_idx"));
                        assert!(*mutable); // Index is mutable
                    } else {
                        panic!("Expected let statement for index initialization");
                    }
                    // Second stmt: while loop
                    assert!(matches!(stmts[1].kind, HirStmtKind::While { .. }));
                } else {
                    panic!("Expected block expression");
                }
            } else {
                panic!("Expected expression statement");
            }
        }
    }

    #[test]
    fn test_desugar_inclusive_range_for_loop() {
        let hir = parse_and_lower("fn test() { for i in 0..=5 { print(i); } }");
        if let HirItem::Function(f) = &hir.items[0] {
            if let HirStmtKind::Expr(expr) = &f.body[0].kind {
                if let HirExprKind::Block { stmts, .. } = &expr.kind {
                    // Check while condition uses LtEq for inclusive range
                    if let HirStmtKind::While { condition, .. } = &stmts[1].kind {
                        if let HirExprKind::BinOp { op, .. } = &condition.kind {
                            assert_eq!(*op, HirBinOp::LtEq);
                        } else {
                            panic!("Expected BinOp condition");
                        }
                    } else {
                        panic!("Expected while loop");
                    }
                }
            }
        }
    }

    #[test]
    fn test_desugar_array_for_loop() {
        let hir = parse_and_lower("fn test() { let arr = [1, 2, 3];\n for x in arr { print(x); } }");
        if let HirItem::Function(f) = &hir.items[0] {
            assert_eq!(f.body.len(), 2); // let arr; for x in arr
                                         // Second statement is desugared for loop
            if let HirStmtKind::Expr(expr) = &f.body[1].kind {
                if let HirExprKind::Block { stmts, .. } = &expr.kind {
                    // Should have: let __arr = arr; let __len = __arr.len(); let __idx = 0; while __idx < __len { ... }
                    assert_eq!(stmts.len(), 4);
                    // First: let __arr = arr
                    if let HirStmtKind::Let { name, mutable, .. } = &stmts[0].kind {
                        assert!(name.contains("_arr"));
                        assert!(!*mutable);
                    }
                    // Second: let __len = __arr.len()
                    if let HirStmtKind::Let { name, mutable, .. } = &stmts[1].kind {
                        assert!(name.contains("_len"));
                        assert!(!*mutable);
                    }
                    // Third: let __idx = 0
                    if let HirStmtKind::Let { name, mutable, .. } = &stmts[2].kind {
                        assert!(name.contains("_idx"));
                        assert!(*mutable);
                    }
                    // Fourth: while loop
                    if let HirStmtKind::While {
                        condition, body, ..
                    } = &stmts[3].kind
                    {
                        // Condition should be __idx < __len
                        if let HirExprKind::BinOp { op, .. } = &condition.kind {
                            assert_eq!(*op, HirBinOp::Lt);
                        }
                        // Body should have: let x = __arr[__idx]; print(x); __idx++
                        assert!(body.len() >= 2);
                    }
                }
            }
        }
    }

    #[test]
    fn test_desugar_indexed_array_for_loop() {
        let hir = parse_and_lower(
            "fn test() { let arr = [10, 20, 30];\n for i, x in arr { print(i, x); } }",
        );
        if let HirItem::Function(f) = &hir.items[0] {
            if let HirStmtKind::Expr(expr) = &f.body[1].kind {
                if let HirExprKind::Block { stmts, .. } = &expr.kind {
                    if let HirStmtKind::While { body, .. } = &stmts[2].kind {
                        // Body should have:
                        // 1. let i = __idx
                        // 2. let x = __arr[__idx]
                        // 3. print(i, x)
                        // 4. __idx++
                        assert!(body.len() >= 3);

                        // First should be index assignment
                        if let HirStmtKind::Let { name, .. } = &body[0].kind {
                            assert_eq!(name, "i");
                        } else {
                            panic!("Expected let statement for index");
                        }

                        // Second should be element extraction
                        if let HirStmtKind::Let { name, value, .. } = &body[1].kind {
                            assert_eq!(name, "x");
                            assert!(matches!(value.kind, HirExprKind::Index { .. }));
                        } else {
                            panic!("Expected let statement for element");
                        }
                    }
                }
            }
        }
    }
}

/// Convert HirBinOp to BinOpKind for centralized type inference.
fn hir_binop_to_kind(op: HirBinOp) -> BinOpKind {
    match op {
        HirBinOp::Add => BinOpKind::Add,
        HirBinOp::Sub => BinOpKind::Sub,
        HirBinOp::Mul => BinOpKind::Mul,
        HirBinOp::Div => BinOpKind::Div,
        HirBinOp::Mod => BinOpKind::Mod,
        HirBinOp::Eq => BinOpKind::Eq,
        HirBinOp::NotEq => BinOpKind::NotEq,
        HirBinOp::Lt => BinOpKind::Lt,
        HirBinOp::Gt => BinOpKind::Gt,
        HirBinOp::LtEq => BinOpKind::LtEq,
        HirBinOp::GtEq => BinOpKind::GtEq,
        HirBinOp::And => BinOpKind::And,
        HirBinOp::Or => BinOpKind::Or,
        HirBinOp::BitAnd => BinOpKind::BitAnd,
        HirBinOp::BitOr => BinOpKind::BitOr,
        HirBinOp::BitXor => BinOpKind::BitXor,
        HirBinOp::In => BinOpKind::In,
        HirBinOp::NullCoalesce => BinOpKind::NullCoalesce,
    }
}
/// Convert HirUnaryOp to UnaryOpKind for centralized type inference.
fn hir_unaryop_to_kind(op: HirUnaryOp) -> UnaryOpKind {
    match op {
        HirUnaryOp::Neg => UnaryOpKind::Neg,
        HirUnaryOp::Not => UnaryOpKind::Not,
    }
}
