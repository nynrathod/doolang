//! Monomorphization Pass
//!
//! Transforms generic function/struct templates into concrete instantiations.
//!
//! ## How It Works
//!
//! 1. Collect all generic function templates (functions with non-empty `type_params`)
//! 2. Walk all concrete function bodies to find calls to generic functions
//! 3. For each call site, infer the concrete types from argument types
//! 4. Create a specialized clone of the generic function with all TypeParam
//!    TypeIds replaced by the inferred concrete TypeIds
//! 5. Give it a mangled name (e.g. `identity__Int`)
//! 6. Rewrite the call to target the mangled name
//! 7. Add all specialized functions to the program
//!
//! This runs AFTER HIR lowering and BEFORE semantic analysis.

use crate::types::*;
use crate::{ConstValue, HirBinOp};
use doo_core::symbol::Symbol;
use doo_core::types::composite::{FieldDef, FunctionSig, StructDef};
use doo_core::types::{TypeId, TypeKind, TypeRegistry};
use rustc_hash::{FxHashMap, FxHashSet};
/// Monomorphization context.
pub struct Monomorphizer<'a> {
    /// Type registry for looking up and creating types.
    registry: &'a mut TypeRegistry,
    /// Generic function templates: name → HirFunction.
    generic_functions: FxHashMap<String, HirFunction>,
    /// Generic struct templates: name → HirStruct.
    generic_structs: FxHashMap<String, HirStruct>,
    /// Already-generated specializations: (generic_name, concrete_types) → mangled_name.
    /// Prevents duplicate generation of the same specialization.
    specializations: FxHashMap<(String, Vec<TypeId>), String>,
    /// New concrete functions to add to the program.
    new_functions: Vec<HirFunction>,
    /// New concrete structs to add to the program.
    new_structs: Vec<HirStruct>,
    /// Per-function binding name → concretized TypeId.
    /// Tracks each `let name = ...` so subsequent `Local { name }` references
    /// can have their abstract (TypeParam-laden) type_ids overwritten with the
    /// concrete types inferred at the binding's RHS. Cleared per function.
    binding_types: FxHashMap<String, TypeId>,
    /// Struct specialization cache: (generic_name, concrete_types) → (mangled, new_type_id).
    struct_specializations: FxHashMap<(String, Vec<TypeId>), (String, TypeId)>,

    concrete_function_names: FxHashSet<String>,
    /// Every known function's return type (generic templates map to
    /// their generic return; specializations to the substituted one).
    /// HIR inference leaves calls to user functions untyped in some
    /// shapes (`let made = makeArr(3)`), and indexing/borrowing the
    /// result then needs the callee's signature — the authority for
    /// what the call produces.
    function_return_types: FxHashMap<String, Option<TypeId>>,

    /// Eq+Hash bound violations (map key types without the hash
    /// protocol), recorded once per offending type — the driver
    /// fails the compile with these after monomorphization.
    key_errors: Vec<String>,

    /// Counter for statement-position owning-call temps ($ownM1, ...).
    /// Distinct from the lowerer's $ownN so names never collide.
    own_temp_counter: u32,
}

impl<'a> Monomorphizer<'a> {
    pub fn new(registry: &'a mut TypeRegistry) -> Self {
        Self {
            registry,
            generic_functions: FxHashMap::default(),
            generic_structs: FxHashMap::default(),
            specializations: FxHashMap::default(),
            new_functions: Vec::new(),
            new_structs: Vec::new(),
            binding_types: FxHashMap::default(),
            struct_specializations: FxHashMap::default(),
            concrete_function_names: FxHashSet::default(),
            function_return_types: FxHashMap::default(),
            key_errors: Vec::new(),
            own_temp_counter: 0,
        }
    }

    /// Deeply substitute a TypeId using a TypeParam→concrete map.
    ///
    /// - If `tid` is in the map, returns the mapped concrete TypeId.
    /// - If `tid` is a composite type (Tuple/Array/Map/Optional/Result/Function),
    ///   recursively substitutes its components and registers a new composite
    ///   TypeId via the registry. The registry interns by structural name, so
    ///   identical composites dedup automatically — no hardcoding.
    /// - Otherwise returns `tid` unchanged.
    fn substitute_type_id(&mut self, tid: TypeId, type_map: &FxHashMap<TypeId, TypeId>) -> TypeId {
        if let Some(&concrete) = type_map.get(&tid) {
            return concrete;
        }
        let kind = match self.registry.get(tid) {
            Some(info) => info.kind.clone(),
            None => return tid,
        };
        match kind {
            TypeKind::Tuple { elements } => {
                let new_elements: Vec<TypeId> = elements
                    .iter()
                    .map(|&e| self.substitute_type_id(e, type_map))
                    .collect();
                if new_elements == elements {
                    tid
                } else {
                    self.registry.register_tuple(new_elements)
                }
            }
            TypeKind::Array { element } => {
                let ne = self.substitute_type_id(element, type_map);
                if ne == element {
                    tid
                } else {
                    self.registry.register_array(ne)
                }
            }
            TypeKind::Map { key, value } => {
                let nk = self.substitute_type_id(key, type_map);
                let nv = self.substitute_type_id(value, type_map);
                if nk == key && nv == value {
                    tid
                } else {
                    self.registry.register_map(nk, nv)
                }
            }
            TypeKind::Optional { inner } => {
                let ni = self.substitute_type_id(inner, type_map);
                if ni == inner {
                    tid
                } else {
                    self.registry.register_optional(ni)
                }
            }
            TypeKind::Result { ok, err } => {
                let no = self.substitute_type_id(ok, type_map);
                let ne = self.substitute_type_id(err, type_map);
                if no == ok && ne == err {
                    tid
                } else {
                    self.registry.register_result(no, ne)
                }
            }
            TypeKind::Function { sig } => {
                let np = sig
                    .params
                    .iter()
                    .map(|&p| self.substitute_type_id(p, type_map))
                    .collect();
                let nr = self.substitute_type_id(sig.return_type, type_map);
                let ne = sig.error_type.map(|e| self.substitute_type_id(e, type_map));
                self.registry.register_function(FunctionSig {
                    params: np,
                    return_type: nr,
                    error_type: ne,
                    is_closure: sig.is_closure,
                })
            }
            TypeKind::Struct { def } => {
                // A struct instantiation with RECORDED type args
                // (including deferred ones — Array<U> inside generic
                // code): substitute each arg; when they all become
                // concrete, resolve to the matching specialization.
                if let Some((origin, args)) = self.registry.struct_type_args(tid) {
                    if !args.is_empty() {
                        let substituted: Vec<TypeId> = args
                            .iter()
                            .map(|&a| self.substitute_type_id(a, type_map))
                            .collect();
                        if substituted != args {
                            // No TypeParam may survive; ANY is allowed —
                            // it resolves to the Array__Any form (the
                            // unresolved-element instantiation), matching
                            // the pre-deferred behavior for inference-
                            // driven specializations.
                            let all_concrete = substituted.iter().all(|t| {
                                !matches!(
                                    self.registry.get(*t).map(|i| &i.kind),
                                    Some(TypeKind::TypeParam { .. })
                                )
                            });
                            if all_concrete {
                                if let Some(gs) = self.generic_structs.get(&origin).cloned() {
                                    let (_, new_tid) =
                                        self.get_or_create_struct_specialization(
                                            &gs, &substituted,
                                        );
                                    return new_tid;
                                }
                                // Fall through if the origin generic is
                                // unknown here.
                            }
                        }
                        return tid;
                    }
                }
                // A generic struct referenced from a specialized context
                // (e.g. the `self` parameter of _method_Array_push):
                // substitute its type parameters through the map and
                // resolve to the registered specialization —
                // Array<T> with T=Int becomes Array__Int.
                if let Some(params) = self.registry.generic_struct_params(tid) {
                    let mut args: Vec<TypeId> = Vec::with_capacity(params.len());
                    let mut all_bound = true;
                    for p in &params {
                        // The parameter's placeholder TypeId may be
                        // registered under the plain name or the
                        // monomorphizer's key — try both.
                        let param_tid = self
                            .registry
                            .lookup(p)
                            .or_else(|| self.registry.lookup(&format!("__typeparam_{}", p)));
                        match param_tid.and_then(|pt| type_map.get(&pt).copied()) {
                            Some(arg) => args.push(arg),
                            None => {
                                all_bound = false;
                                break;
                            }
                        }
                    }
                    if all_bound {
                        // Delegate to the struct-specialization machinery
                        // so the HirItem::Struct is created and appended to
                        // the program — MIR struct definitions and codegen
                        // layout both need it.
                        if let Some(gs) = self.generic_structs.get(def.name.resolve()).cloned() {
                            let (_mangled, spec_id) =
                                self.get_or_create_struct_specialization(&gs, &args);
                            return spec_id;
                        }
                    }
                }
                tid
            }
            _ => tid,
        }
    }

    /// Build the TypeParam→concrete substitution map for a (generic, concrete_types) pair.
    fn build_type_map(
        &self,
        generic_func: &HirFunction,
        concrete_types: &[TypeId],
    ) -> FxHashMap<TypeId, TypeId> {
        let mut type_map: FxHashMap<TypeId, TypeId> = FxHashMap::default();
        for (tp_name, &concrete_id) in generic_func.type_params.iter().zip(concrete_types.iter()) {
            let tp_key = format!("__typeparam_{}", tp_name);
            if let Some(tp_id) = self.registry.lookup(&tp_key) {
                type_map.insert(tp_id, concrete_id);
            }
        }
        type_map
    }

    /// Same as build_type_map but for a generic struct's type params.
    fn build_struct_type_map(
        &self,
        generic_struct: &HirStruct,
        concrete_types: &[TypeId],
    ) -> FxHashMap<TypeId, TypeId> {
        let mut type_map: FxHashMap<TypeId, TypeId> = FxHashMap::default();
        for (tp_name, &concrete_id) in generic_struct.type_params.iter().zip(concrete_types.iter())
        {
            let tp_key = format!("__typeparam_{}", tp_name);
            if let Some(tp_id) = self.registry.lookup(&tp_key) {
                type_map.insert(tp_id, concrete_id);
            }
        }
        type_map
    }

    /// Infer the concrete types for a generic struct's type params from a literal's
    /// field values. Each generic field whose declared type is (or contains) a
    /// TypeParam is matched against the corresponding value's type to deduce T.
    fn infer_types_from_struct_fields(
        &self,
        generic_struct: &HirStruct,
        fields: &[(String, HirExpr)],
    ) -> Option<Vec<TypeId>> {
        let type_params = &generic_struct.type_params;
        if type_params.is_empty() {
            return None;
        }

        let mut substitution: FxHashMap<String, TypeId> = FxHashMap::default();

        for (field_name, value_expr) in fields {
            let Some(field_def) = generic_struct.fields.iter().find(|f| &f.name == field_name)
            else {
                continue;
            };
            let Some(field_tid) = field_def.type_id else {
                continue;
            };
            let Some(value_tid) = value_expr.type_id else {
                continue;
            };
            self.unify_type_param(field_tid, value_tid, &mut substitution);
        }

        let mut result = Vec::with_capacity(type_params.len());
        for tp in type_params {
            if let Some(&concrete) = substitution.get(tp) {
                result.push(concrete);
            } else {
                result.push(doo_core::types::builtin::ANY);
            }
        }
        Some(result)
    }

    /// Walk paired (declared, actual) types to discover TypeParam→concrete bindings.
    /// Recurses into composites so `[T]` matched with `[Int]` yields T=Int.
    fn unify_type_param(&self, decl: TypeId, actual: TypeId, out: &mut FxHashMap<String, TypeId>) {
        let mut is_type_param_name = None;
        if let Some(info) = self.registry.get(decl) {
            if let TypeKind::TypeParam { name } = &info.kind {
                is_type_param_name = Some(name.resolve().to_string());
            }
        }
        if let Some(name) = is_type_param_name {
            let is_actual_type_param = self
                .registry
                .get(actual)
                .map(|i| matches!(i.kind, TypeKind::TypeParam { .. }))
                .unwrap_or(false);
            if !is_actual_type_param && actual != doo_core::types::builtin::ANY {
                out.entry(name.to_string()).or_insert(actual);
            }
            return;
        }
        let Some(decl_kind) = self.registry.get(decl).map(|i| i.kind.clone()) else {
            return;
        };
        let Some(actual_kind) = self.registry.get(actual).map(|i| i.kind.clone()) else {
            return;
        };
        match (decl_kind, actual_kind) {
            (TypeKind::Array { element: a }, TypeKind::Array { element: b }) => {
                self.unify_type_param(a, b, out);
            }
            // Function vs function: unify params AND the return — this
            // is how `map<U>(self, f: (T) -> U)` binds U from the
            // closure's declared return type. Without it, U falls back
            // to Any and the result array is specialized for the wrong
            // element type.
            (
                TypeKind::Function { sig: decl_sig },
                TypeKind::Function { sig: actual_sig },
            ) if decl_sig.params.len() == actual_sig.params.len() => {
                for (x, y) in decl_sig.params.iter().zip(actual_sig.params.iter()) {
                    self.unify_type_param(*x, *y, out);
                }
                self.unify_type_param(decl_sig.return_type, actual_sig.return_type, out);
            }
            (TypeKind::Map { key: k1, value: v1 }, TypeKind::Map { key: k2, value: v2 }) => {
                self.unify_type_param(k1, k2, out);
                self.unify_type_param(v1, v2, out);
            }
            // Map kind vs Map-struct specialization: `{K: V}` and
            // Map__Int_Str are the same collection (the `[T]` ↔
            // Array__T rule, map side). The struct's recorded type
            // arguments bind the key/value params.
            (
                TypeKind::Map { key, value },
                TypeKind::Struct { .. },
            ) => {
                if let Some((origin, args)) = self.registry.struct_type_args(actual) {
                    if origin == doo_core::constants::STD_MAP_TYPE && args.len() == 2 {
                        self.unify_type_param(key, args[0], out);
                        self.unify_type_param(value, args[1], out);
                    }
                }
            }
            (
                TypeKind::Struct { def: decl_def },
                TypeKind::Map { key, value },
            ) => {
                // Methods declare their receiver as the raw generic
                // struct (`self: Map`) — bind the generic's type
                // params to the map kind's key/value (the `[T]`-kind
                // ↔ generic-Array-struct rule, map side).
                if decl_def.name.resolve() == doo_core::constants::STD_MAP_TYPE {
                    if let Some(gs) = self.generic_structs.get(doo_core::constants::STD_MAP_TYPE)
                    {
                        let actuals = [key, value];
                        for (tp, &arg) in gs.type_params.iter().zip(actuals.iter()) {
                            if arg != doo_core::types::builtin::ANY {
                                out.entry(tp.clone()).or_insert(arg);
                            }
                        }
                    }
                }
                // A recorded Map specialization as the declared type:
                // unify its recorded args pairwise.
                if let Some((origin, args)) = self.registry.struct_type_args(decl) {
                    if origin == doo_core::constants::STD_MAP_TYPE && args.len() == 2 {
                        self.unify_type_param(args[0], key, out);
                        self.unify_type_param(args[1], value, out);
                    }
                }
            }
            (TypeKind::Tuple { elements: a }, TypeKind::Tuple { elements: b })
                if a.len() == b.len() =>
            {
                for (x, y) in a.iter().zip(b.iter()) {
                    self.unify_type_param(*x, *y, out);
                }
            }
            (TypeKind::Optional { inner: a }, TypeKind::Optional { inner: b }) => {
                self.unify_type_param(a, b, out);
            }
            (TypeKind::Result { ok: o1, err: e1 }, TypeKind::Result { ok: o2, err: e2 }) => {
                self.unify_type_param(o1, o2, out);
                self.unify_type_param(e1, e2, out);
            }
            // Struct vs struct: if `actual` is a specialization of decl's
            // generic struct, bind decl's type parameters to the recorded
            // type arguments — push(self: Array<T>) called with
            // self: Array__Int binds T=Int. Reads the registry — the
            // single source of truth for generic instantiation.
            (
                TypeKind::Struct { def: decl_def },
                TypeKind::Struct { .. },
            ) => {
                // Two recorded instantiations of the SAME origin (a
                // deferred Array__T decl vs an Array__Int actual, or
                // two deferred forms) unify pairwise on their args —
                // the param flows through the args.
                if let (Some((decl_origin, decl_args)), Some((act_origin, act_args))) = (
                    self.registry.struct_type_args(decl),
                    self.registry.struct_type_args(actual),
                ) {
                    if decl_origin == act_origin
                        && decl_args.len() == act_args.len()
                        && !decl_args.is_empty()
                    {
                        for (x, y) in decl_args.iter().zip(act_args.iter()) {
                            self.unify_type_param(*x, *y, out);
                        }
                        return;
                    }
                }
                if let Some((generic_name, type_args)) = self.registry.struct_type_args(actual) {
                    if generic_name == decl_def.name.resolve() {
                        if let Some(gs) = self.generic_structs.get(&generic_name) {
                            // First binding wins: a receiver specialized
                            // with ANY args must not be overwritten by a
                            // later, differently-typed binder — genuine
                            // conflicts surface at the type check, like
                            // Rust.
                            for (tp, &arg) in gs.type_params.iter().zip(type_args.iter()) {
                                if arg != doo_core::types::builtin::ANY {
                                    out.entry(tp.clone()).or_insert(arg);
                                }
                            }
                        }
                    }
                }
            }

            (TypeKind::Struct { def: decl_def }, TypeKind::Array { element }) => {
                // A recorded Array instantiation — including DEFERRED
                // ones from generic-code annotations (`a: Array<T>` in
                // the std templates resolves to a deferred Array__T
                // instantiation) — bridges with the `[T]` kind by
                // unifying its element arg with the actual element.
                if let Some((origin, args)) = self.registry.struct_type_args(decl) {
                    if origin == doo_core::constants::STD_ARRAY_TYPE {
                        if let Some(&arg0) = args.first() {
                            if element != doo_core::types::builtin::ANY {
                                self.unify_type_param(arg0, element, out);
                            }
                            return;
                        }
                    }
                }
                if decl_def.name.resolve() == doo_core::constants::STD_ARRAY_TYPE {
                    if let Some(gs) = self
                        .generic_structs
                        .get(doo_core::constants::STD_ARRAY_TYPE)
                    {
                        if let Some(first) = gs.type_params.first() {
                            if element != doo_core::types::builtin::ANY {
                                out.entry(first.clone()).or_insert(element);
                            }
                        }
                    }
                }
            }
            // Set kind vs Set kind: unify elements.
            (TypeKind::Set { element: a }, TypeKind::Set { element: b }) => {
                self.unify_type_param(a, b, out);
            }
            // Set kind vs Set-struct specialization: `#{T}` and
            // Set__Int are the same collection. The struct's recorded
            // type arguments bind the element param.
            (TypeKind::Set { element }, TypeKind::Struct { .. }) => {
                if let Some((origin, args)) = self.registry.struct_type_args(actual) {
                    if origin == "Set" && args.len() == 1 {
                        self.unify_type_param(element, args[0], out);
                    }
                }
            }
            // Set methods declare their receiver as the raw generic
            // Set struct (`self: Set`) — bind the generic's element
            // param to the set kind's element.
            (TypeKind::Struct { def: decl_def }, TypeKind::Set { element }) => {
                if decl_def.name.resolve() == "Set" {
                    if let Some(gs) = self.generic_structs.get("Set") {
                        let actuals = [element];
                        for (tp, &arg) in gs.type_params.iter().zip(actuals.iter()) {
                            if arg != doo_core::types::builtin::ANY {
                                out.entry(tp.clone()).or_insert(arg);
                            }
                        }
                    }
                }
                if let Some((origin, args)) = self.registry.struct_type_args(decl) {
                    if origin == "Set" && args.len() == 1 {
                        self.unify_type_param(args[0], element, out);
                    }
                }
            }
            _ => {}
        }
    }

    /// Get or create a concrete specialization of a generic struct.
    /// Returns the mangled name and the new TypeId registered in the type registry.
    fn get_or_create_struct_specialization(
        &mut self,
        generic_struct: &HirStruct,
        concrete_types: &[TypeId],
    ) -> (String, TypeId) {
        let key = (generic_struct.name.clone(), concrete_types.to_vec());
        if let Some(entry) = self.struct_specializations.get(&key) {
            return entry.clone();
        }

        let type_names: Vec<String> = concrete_types
            .iter()
            .map(|tid| self.registry.display_name(*tid))
            .collect();

        let mangled = doo_core::constants::mangle_specialization(&generic_struct.name, &type_names);

        let type_map = self.build_struct_type_map(generic_struct, concrete_types);

        // Clone the generic struct, substitute field types, retire the type_params.
        let mut specialized = generic_struct.clone();
        specialized.name = mangled.clone();
        specialized.type_params = vec![];
        for field in &mut specialized.fields {
            if let Some(ref mut tid) = field.type_id {
                *tid = self.substitute_type_id(*tid, &type_map);
            }
            if let Some(ref mut def) = field.default {
                self.substitute_expr(def, &type_map);
            }
        }

        // Register the concretized struct in the type registry as a single source
        // of truth. Codegen and the type system look it up via this TypeId.
        let registry_fields: Vec<(String, TypeId, bool)> = specialized
            .fields
            .iter()
            .map(|f| {
                (
                    f.name.clone(),
                    f.type_id.unwrap_or(doo_core::types::builtin::ANY),
                    f.is_public,
                )
            })
            .collect();
        let struct_def = StructDef {
            name: Symbol::intern(&mangled),
            fields: registry_fields
                .iter()
                .map(|(n, t, p)| FieldDef {
                    name: Symbol::intern(n),
                    type_id: *t,
                    is_public: *p,
                    is_optional: false,
                    default_value: None,
                    decorators: vec![],
                })
                .collect(),
            is_public: true,
            decorators: vec![],
        };
        let new_type_id = self.registry.define_struct(struct_def);

        // Register the specialization's generic origin and type arguments
        // in the registry — the single source of truth shared with
        // annotation-driven specialization, read by method resolution
        // and unification.
        self.registry.set_struct_type_args(
            new_type_id,
            &generic_struct.name,
            concrete_types.to_vec(),
        );

        self.struct_specializations
            .insert(key, (mangled.clone(), new_type_id));
        self.new_structs.push(specialized);

        (mangled, new_type_id)
    }

    /// Run monomorphization on the entire HIR program.
    ///
    /// - Generic templates are removed from the item list
    /// - Concrete specializations are generated and appended
    /// - Call sites are rewritten to target the mangled names
    pub fn monomorphize(&mut self, program: &mut HirProgram) {
        // Phase 1: Extract generic templates from the program
        let mut concrete_items = Vec::new();
        for item in program.items.drain(..) {
            match item {
                HirItem::Function(ref f) if !f.type_params.is_empty() => {
                    self.function_return_types
                        .insert(f.name.clone(), f.return_type);
                    self.generic_functions.insert(f.name.clone(), f.clone());
                }
                HirItem::Struct(ref s) if !s.type_params.is_empty() => {
                    self.generic_structs.insert(s.name.clone(), s.clone());
                }
                other => {
                    if let HirItem::Function(f) = &other {
                        self.function_return_types
                            .insert(f.name.clone(), f.return_type);
                        self.concrete_function_names.insert(f.name.clone());
                    }
                    concrete_items.push(other);
                }
            }
        }
        program.items = concrete_items;

        // Phase 2: Walk all concrete function bodies and rewrite calls
        for item in &mut program.items {
            if let HirItem::Function(f) = item {
                self.process_function_body(f);
            }
        }

        // Phase 3: Iteratively process newly generated specializations.
        // A specialized function may itself call another generic function
        // (e.g., wrap<T> calls identity<T>), so we must keep processing
        // until no new specializations are created.
        self.drain_new_functions(program);

        // Every array element type visible in the final program needs the
        // drop/clone specializations: drops are inserted by codegen for
        // owned [T] bindings and may never have a user call site
        // (dropping is automatic). Scan AFTER all specializations exist.
        self.ensure_container_runtime_fns(program);
        self.drain_new_functions(program);

        // Phase 4: Append any remaining structs
        for strct in self.new_structs.drain(..) {
            program.items.push(HirItem::Struct(strct));
        }
    }

    /// Process and append all pending specializations until none remain.
    fn drain_new_functions(&mut self, program: &mut HirProgram) {
        loop {
            let batch: Vec<HirFunction> = self.new_functions.drain(..).collect();
            if batch.is_empty() {
                break;
            }
            let mut processed_batch = Vec::with_capacity(batch.len());
            for mut func in batch {
                self.process_function_body(&mut func);
                processed_batch.push(func);
            }
            // Append processed functions to the program
            for func in processed_batch {
                program.items.push(HirItem::Function(func));
            }
        }
    }

    /// Walk a function body, find calls to generic functions, and rewrite them.
    fn process_function_body(&mut self, func: &mut HirFunction) {
        // Reset binding scope and seed with the function's parameters so Local
        // references to params resolve to the (possibly substituted) param types.
        self.binding_types.clear();
        for param in &func.params {
            if let Some(tid) = param.type_id {
                self.binding_types.insert(param.name.clone(), tid);
            }
        }
        for stmt in &mut func.body {
            self.process_stmt(stmt);
        }
    }

    /// Process a statement, looking for calls to generic functions.
    fn process_stmt(&mut self, stmt: &mut HirStmt) {
        match &mut stmt.kind {
            HirStmtKind::Expr(expr) => {
                self.process_expr(expr);
                // A discarded statement-position call whose result
                // OWNS heap data (`src.map(f);`) must not leak: at
                // HIR-lowering time the generic method's return type
                // was unknown (the peek missed), so the lowerer's own
                // hoist could not fire. NOW the specialized type is
                // known — bind the result in a `$own` temp so the
                // drop machinery owns and releases it at the
                // statement's end.
                if self.expr_is_owning_discard(expr) {
                    let span = expr.span;
                    let old = std::mem::replace(
                        expr,
                        HirExpr::new(HirExprKind::Const(ConstValue::Nil), span),
                    );
                    let tid = old.type_id;
                    self.own_temp_counter += 1;
                    let temp = format!("$ownM{}", self.own_temp_counter);
                    if let Some(t) = tid {
                        self.binding_types.insert(temp.clone(), t);
                    }
                    *expr = HirExpr::new(
                        HirExprKind::Block {
                            stmts: vec![HirStmt::new(
                                HirStmtKind::Let {
                                    name: temp,
                                    type_id: tid,
                                    value: old,
                                    mutable: false,
                                    ownership: Ownership::Owned,
                                },
                                span,
                            )],
                            expr: None,
                        },
                        span,
                    );
                }
            }
            HirStmtKind::Let {
                name,
                value,
                type_id,
                ..
            } => {
                self.process_expr(value);
                // A compiler-hoisted `$own`/`$own_ext` temp's
                // DECLARED type came from the pre-specialization HIR
                // (often a builtin fallback like `[Any]`/element-type
                // echo). Refresh it from the now-concrete value — the
                // drop glue resolves through the binding's type, and
                // a stale one either drops the wrong shape or skips
                // the drop entirely.
                let is_own_temp = name.starts_with("$own");
                if type_id.is_none() || is_own_temp {
                    if let Some(value_tid) = value.type_id {
                        if value_tid != doo_core::types::builtin::ANY {
                            *type_id = Some(value_tid);
                        }
                    }
                }
                if let Some(tid) = *type_id {
                    self.binding_types.insert(name.clone(), tid);
                }
            }
            HirStmtKind::TupleLet {
                names,
                value,
                type_ids,
                ..
            } => {
                self.process_expr(value);
                // If the value's type_id is a concrete Tuple, propagate per-element
                // types into the individual bindings — purely via registry lookup,
                // no hardcoded shapes.
                if let Some(value_tid) = value.type_id {
                    if let Some(info) = self.registry.get(value_tid) {
                        if let TypeKind::Tuple { elements } = &info.kind {
                            for (i, elem) in elements.iter().enumerate() {
                                if let Some(slot) = type_ids.get_mut(i) {
                                    *slot = Some(*elem);
                                }
                                if let Some(name) = names.get(i) {
                                    self.binding_types.insert(name.clone(), *elem);
                                }
                            }
                        }
                    }
                }
            }
            HirStmtKind::Assign { target, value, .. } => {
                // Index targets are stores, not reads: a[i] = v rewrites
                // to an IndexSet lang-item call before generic processing,
                // so the target is never lowered as an IndexGet read.
                if matches!(target.kind, HirExprKind::Index { .. }) {
                    // Process the stored value FIRST — it may contain
                    // index reads of its own (`a[i] = a[i] * 10`) that
                    // must specialize to IndexGet calls before the
                    // store is built, or they reach MIR as raw Index
                    // nodes and fail with an unresolved generic.
                    self.process_expr(value);
                    if let HirExprKind::Index { object, index } = &mut target.kind {
                        // Concretize the object too: for nested targets
                        // (`a[i][j] = v`) it is itself an Index read that
                        // must become an IndexGet call — its array-typed
                        // result is what IndexSet receives. Skipping this
                        // leaves the target as a read of a read and the
                        // store silently lands in a dead temp.
                        self.process_expr(&mut **object);
                        self.process_expr(&mut **index);
                        // Map targets: m[key] = value → MapIndexSet.
                        if self.receiver_map_pair(object).is_some() {
                            let call_args = vec![(**object).clone(), (**index).clone(), value.clone()];
                            let span = target.span;
                            if let Some(call) = self.spec_call(
                                doo_core::lang_items::MAP_INDEX_SET,
                                call_args,
                                span,
                                Some(doo_core::types::builtin::VOID),
                            ) {
                                let stmt_span = target.span;
                                *stmt = HirStmt::new(HirStmtKind::Expr(call), stmt_span);
                                return;
                            }
                        }
                        if self.receiver_array_elem(object).is_some() {
                            let call_args = vec![(**object).clone(), (**index).clone(), value.clone()];
                            let span = target.span;
                            if let Some(call) = self.spec_call(
                                doo_core::lang_items::INDEX_SET,
                                call_args,
                                span,
                                Some(doo_core::types::builtin::VOID),
                            ) {
                                let stmt_span = target.span;
                                *stmt = HirStmt::new(HirStmtKind::Expr(call), stmt_span);
                                return;
                            }
                        }
                    }
                }
                self.process_expr(target);
                self.process_expr(value);
            }
            HirStmtKind::If {
                condition,
                then_block,
                else_block,
                ..
            } => {
                self.process_expr(condition);
                for s in then_block {
                    self.process_stmt(s);
                }
                if let Some(else_stmts) = else_block {
                    for s in else_stmts {
                        self.process_stmt(s);
                    }
                }
            }
            HirStmtKind::While {
                condition,
                body,
                increment,
            } => {
                self.process_expr(condition);
                for s in body {
                    self.process_stmt(s);
                }
                for s in increment {
                    self.process_stmt(s);
                }
            }
            HirStmtKind::Return(exprs) => {
                for e in exprs {
                    self.process_expr(e);
                }
            }
            HirStmtKind::ManualErrorExtract { expr, .. } => {
                self.process_expr(expr);
            }
            HirStmtKind::Break | HirStmtKind::Continue | HirStmtKind::Drop { .. } => {}
        }
    }

    /// A discarded statement-position call whose result OWNS heap
    /// data: bind it in a `$ownM` temp so the drop machinery releases
    /// it at the statement's end. Only Call/MethodCall shapes with a
    /// KNOWN owning result type qualify — the print/println intrinsic
    /// calls are excluded (the MIR builder expands them by NAME;
    /// hoisting would hide the pattern) and void/primitive returns
    /// own nothing.
    fn expr_is_owning_discard(&self, expr: &HirExpr) -> bool {
        let callee_ok = match &expr.kind {
            HirExprKind::Call { func, .. } => {
                // print/println/__print_interp are intrinsics expanded
                // by name in the MIR builder — never hoist them.
                match &func.kind {
                    HirExprKind::Local { name } | HirExprKind::Global { name } => {
                        !doo_core::constants::ffi_names::is_print_intrinsic(name)
                    }
                    _ => true,
                }
            }
            HirExprKind::MethodCall { .. } => true,
            _ => false,
        };
        callee_ok
            && expr
                .type_id
                .is_some_and(|tid| self.type_is_owning_discard(tid))
    }

    /// The heap-owning result kinds: pointer-shaped values whose
    /// buffers must be released. Plain primitives and Void own
    /// nothing; unknown types (None) stay unhoisted. An Optional owns
    /// only when its payload does (`s.remove(i)` → Optional<Int> is
    /// POD — wrapping it in a temp/drop pair per loop iteration is
    /// pure overhead).
    fn type_is_owning_discard(&self, tid: TypeId) -> bool {
        match self.registry.get(tid).map(|i| i.kind.clone()) {
            Some(TypeKind::Str)
            | Some(TypeKind::Array { .. })
            | Some(TypeKind::Map { .. })
            | Some(TypeKind::Set { .. })
            | Some(TypeKind::Struct { .. })
            | Some(TypeKind::Box { .. }) => true,
            Some(TypeKind::Optional { inner }) => {
                self.registry.needs_drop(inner)
            }
            _ => false,
        }
    }

    /// Process an expression. If it's a call to a generic function, rewrite it.
    fn process_expr(&mut self, expr: &mut HirExpr) {
        // Set by the MethodCall arm when a struct-method call should be
        // rewritten into an ordinary function call. The rewrite is performed
        // AFTER the match, once the pattern borrows on expr.kind are released.
        let mut rewrite_request: Option<(String, bool)> = None;

        match &mut expr.kind {
            HirExprKind::Call { func, args } => {
                // Process arguments first (they may themselves contain generic calls)
                for arg in args.iter_mut() {
                    self.process_expr(arg);
                }
                self.process_expr(func);

                // Check if func is a call to a generic function
                if let HirExprKind::Local { name } = &func.kind {
                    if let Some(generic_func) = self.generic_functions.get(name).cloned() {
                        // Infer concrete types from argument types
                        if let Some(concrete_types) =
                            self.infer_types_from_args(&generic_func, args)
                        {
                            let mangled =
                                self.get_or_create_specialization(&generic_func, &concrete_types);
                            // Rewrite the call target to the mangled name
                            *func = Box::new(HirExpr {
                                kind: HirExprKind::Local { name: mangled },
                                span: func.span,
                                type_id: func.type_id,
                            });

                            let type_map = self.build_type_map(&generic_func, &concrete_types);
                            // The specialized function's return type is the
                            // AUTHORITY — the monomorphizer knows the exact
                            // instantiated type. HIR's inferred type is
                            // often a builtin fallback (e.g. [Any]) that
                            // doesn't match the actual instantiation.
                            // Always adopt the specialization's return
                            // type, overriding whatever HIR inferred.
                            if let Some(ret) = generic_func.return_type {
                                expr.type_id = Some(self.substitute_type_id(ret, &type_map));
                            }

                            for arg in args.iter_mut() {
                                if let Some(tid) = arg.type_id {
                                    arg.type_id = Some(self.substitute_type_id(tid, &type_map));
                                }
                            }
                        }
                    } else if expr.type_id.is_none()
                        || expr.type_id == Some(doo_core::types::builtin::ANY)
                    {
                        // Non-generic call: the callee's declared return
                        // type is the authority when HIR inference left
                        // the call untyped. Without this, `let made =
                        // makeArr(3); made[2]` loses the element type
                        // and the index never specializes.
                        if let Some(ret) = self.function_return_types.get(name).copied().flatten()
                        {
                            if ret != doo_core::types::builtin::ANY {
                                expr.type_id = Some(ret);
                            }
                        }
                    }
                }
            }
            HirExprKind::BinOp { op, lhs, rhs, .. } => {
                self.process_expr(lhs);
                self.process_expr(rhs);
                if *op == HirBinOp::In {
                    if self.receiver_array_elem(rhs).is_some() {
                        let mangled = doo_core::constants::mangle_method(
                            doo_core::constants::STD_ARRAY_TYPE,
                            "contains",
                        );
                        let call_args = vec![(**rhs).clone(), (**lhs).clone()];
                        if let Some(call) = self.spec_call(
                            &mangled,
                            call_args,
                            expr.span,
                            Some(doo_core::types::builtin::BOOL),
                        ) {
                            *expr = call;
                            return;
                        }
                    } else if self.receiver_map_pair(rhs).is_some() {
                        // `key in map` — Map.has, the map side of the
                        // `in` operator (arrays use contains).
                        let mangled = doo_core::constants::mangle_method(
                            doo_core::constants::STD_MAP_TYPE,
                            "has",
                        );
                        let call_args = vec![(**rhs).clone(), (**lhs).clone()];
                        if let Some(call) = self.spec_call(
                            &mangled,
                            call_args,
                            expr.span,
                            Some(doo_core::types::builtin::BOOL),
                        ) {
                            *expr = call;
                            return;
                        }
                    }
                }
            }
            HirExprKind::UnaryOp { operand, .. } => {
                self.process_expr(operand);
            }
            HirExprKind::MethodCall {
                receiver,
                method,
                args,
            } => {
                if method == "__set" && args.len() == 2 {
                    if self.receiver_map_pair(receiver).is_some() {
                        // m[key] = value — the map_index_set lang item
                        // (missing-key and bounds policy live in std).
                        self.process_expr(receiver);
                        for arg in args.iter_mut() {
                            self.process_expr(arg);
                        }
                        let mut call_args = vec![(**receiver).clone()];
                        call_args.extend(args.iter().cloned());
                        if let Some(call) = self.spec_call(
                            doo_core::lang_items::MAP_INDEX_SET,
                            call_args,
                            expr.span,
                            Some(doo_core::types::builtin::VOID),
                        ) {
                            *expr = call;
                            return;
                        }
                    }
                    if self.receiver_array_elem(receiver).is_some() {
                        // Process children first so receiver/arg type_ids
                        // are concretized — the stored value may itself
                        // contain index reads (`a[i] = a[i] * 10`) that
                        // must specialize before the store is built.
                        self.process_expr(receiver);
                        for arg in args.iter_mut() {
                            self.process_expr(arg);
                        }
                        let mut call_args = vec![(**receiver).clone()];
                        call_args.extend(args.iter().cloned());
                        if let Some(call) = self.spec_call(
                            doo_core::lang_items::INDEX_SET,
                            call_args,
                            expr.span,
                            Some(doo_core::types::builtin::VOID),
                        ) {
                            *expr = call;
                            return;
                        }
                    }
                }

                // Process children first so receiver/arg type_ids are concretized.
                self.process_expr(receiver);
                for arg in args {
                    self.process_expr(arg);
                }

                // Struct method: rewrite to a plain function call of the mangled
                // name (_method_{Type}_{method}), receiver as first argument.
                // This is the Rust shape — method resolution yields an ordinary
                // call; monomorphization and codegen then treat it exactly like
                // any user function. Builtin container receivers (Array/Str/Map
                // value types) resolve to None here and keep their existing
                // path — dispatch is TYPE-driven, no method names.
                if let Some((mangled, with_receiver)) = self.resolve_struct_method(receiver, method)
                {
                    rewrite_request = Some((mangled, with_receiver));
                } else if method == "is_empty"
                    || method == "push"
                    || method == "len"
                    || method == "capacity"
                {
                }
            }
            HirExprKind::Field { object, field } => {
                self.process_expr(object);
                // After the receiver is concretized, refresh this field expr's
                // type_id from the concrete struct definition. Otherwise it stays
                // pinned to the generic-struct's TypeParam-typed field.
                if let Some(obj_tid) = object.type_id {
                    if let Some(info) = self.registry.get(obj_tid) {
                        if let TypeKind::Struct { def } = &info.kind {
                            let fields = &def.fields;
                            if let Some(field_def) =
                                fields.iter().find(|f| f.name.resolve() == field)
                            {
                                expr.type_id = Some(field_def.type_id);
                            }
                        }
                    }
                }
            }
            HirExprKind::Index { object, index } => {
                self.process_expr(object);
                self.process_expr(index);
                if self.receiver_map_pair(object).is_some() {
                    // m[key] — the map_index_get lang item (the
                    // missing-key panic lives in std, at()).
                    let call_args = vec![(**object).clone(), (**index).clone()];
                    if let Some(call) =
                        self.spec_call(doo_core::lang_items::MAP_INDEX_GET, call_args, expr.span, expr.type_id)
                    {
                        *expr = call;
                    }
                } else if let Some(_elem) = self.receiver_array_elem(object) {
                    if let HirExprKind::Range {
                        start,
                        end,
                        inclusive,
                    } = &index.kind
                    {
                        let mut end_expr = (**end).clone();
                        if *inclusive {
                            end_expr = HirExpr::new(
                                HirExprKind::BinOp {
                                    op: HirBinOp::Add,
                                    lhs: Box::new(end_expr),
                                    rhs: Box::new(HirExpr::new(
                                        HirExprKind::Const(ConstValue::Int(1)),
                                        index.span,
                                    )),
                                },
                                index.span,
                            );
                        }
                        let mangled = doo_core::constants::mangle_method(
                            doo_core::constants::STD_ARRAY_TYPE,
                            "slice",
                        );
                        let call_args = vec![(**object).clone(), (**start).clone(), end_expr];
                        if let Some(call) =
                            self.spec_call(&mangled, call_args, expr.span, expr.type_id)
                        {
                            *expr = call;
                        }
                    } else {
                        let call_args = vec![(**object).clone(), (**index).clone()];
                        if let Some(call) =
                            self.spec_call(doo_core::lang_items::INDEX_GET, call_args, expr.span, expr.type_id)
                        {
                            *expr = call;
                        }
                    }
                }
            }
            HirExprKind::Array(elements) => {
                for el in elements {
                    self.process_expr(el);
                }
            }
            HirExprKind::Map(entries) => {
                for (k, v) in entries {
                    self.process_expr(k);
                    self.process_expr(v);
                }
            }
            HirExprKind::Tuple(elements) => {
                for el in elements {
                    self.process_expr(el);
                }
            }
            HirExprKind::Struct { name, fields } => {
                // Process child values first so their type_ids are concretized.
                for (_, val) in fields.iter_mut() {
                    self.process_expr(val);
                }

                // If this is a generic struct, infer the type-param substitution
                // from the field values' types and rewrite to a specialized name.
                if let Some(generic_struct) = self.generic_structs.get(name).cloned() {
                    if let Some(concrete_types) =
                        self.infer_types_from_struct_fields(&generic_struct, fields)
                    {
                        let (mangled, new_type_id) = self
                            .get_or_create_struct_specialization(&generic_struct, &concrete_types);
                        *name = mangled;
                        expr.type_id = Some(new_type_id);
                    }
                }
            }
            HirExprKind::EnumVariant { payload, .. } => {
                for p in payload {
                    self.process_expr(p);
                }
            }
            HirExprKind::Spread(inner) => {
                self.process_expr(inner);
            }
            HirExprKind::If {
                condition,
                then_expr,
                else_expr,
                ..
            } => {
                self.process_expr(condition);
                self.process_expr(then_expr);
                if let Some(el) = else_expr {
                    self.process_expr(el);
                }
            }
            HirExprKind::Block { stmts, expr, .. } => {
                for s in stmts {
                    self.process_stmt(s);
                }
                if let Some(e) = expr {
                    self.process_expr(e);
                }
            }
            HirExprKind::Match { values, arms, .. } => {
                for v in values {
                    self.process_expr(v);
                }
                for arm in arms {
                    if let Some(guard) = &mut arm.guard {
                        self.process_expr(guard);
                    }
                    self.process_expr(&mut arm.body);
                }
            }
            HirExprKind::Range { start, end, .. } => {
                self.process_expr(start);
                self.process_expr(end);
            }
            HirExprKind::Closure { body, .. } => {
                self.process_expr(body);
            }
            HirExprKind::Ok(inner)
            | HirExprKind::Err(inner)
            | HirExprKind::Try(inner)
            | HirExprKind::Move(inner)
            | HirExprKind::Clone(inner) => {
                self.process_expr(inner);
            }
            HirExprKind::UnwrapOrPanic {
                expr: inner,
                message,
            } => {
                self.process_expr(inner);
                self.process_expr(message);
            }
            HirExprKind::Borrow { expr: inner, .. } => {
                self.process_expr(inner);
                // A borrow's type IS the borrowed value's type. The
                // for-loop desugar builds `let __x_arrN = <Borrow>`
                // with no type of its own; without the propagation
                // the binding stays untyped and its index (the loop's
                // element read) reaches MIR unconverted when the
                // iterable's own type only materialized here (a
                // map/filter result binding).
                if expr.type_id.is_none() {
                    expr.type_id = inner.type_id;
                }
            }
            HirExprKind::Cast { value, to_type } => {
                self.process_expr(value);
                // print(map) lowers to Cast(map → Str). A Map formats
                // through its std toStr method (insertion-ordered,
                // Str quoting) — never a raw pointer or type name.
                if *to_type == doo_core::types::builtin::STR && self.receiver_map_pair(value).is_some() {
                    let mangled = doo_core::constants::mangle_method(
                        doo_core::constants::STD_MAP_TYPE,
                        "to_str",
                    );
                    let call_args = vec![(**value).clone()];
                    if let Some(call) = self.spec_call(
                        &mangled,
                        call_args,
                        expr.span,
                        Some(doo_core::types::builtin::STR),
                    ) {
                        *expr = call;
                    }
                }
            }
            HirExprKind::Await(inner) | HirExprKind::Spawn { body: inner } => {
                self.process_expr(inner);
            }
            HirExprKind::ScopeBlock { stmts } => {
                for s in stmts {
                    self.process_stmt(s);
                }
            }
            // For Local references, refresh the type_id from the current
            // binding scope. Type inference may have stamped the Local with
            // an abstract (TypeParam-laden) type that became concrete after
            // the binding's RHS was processed.
            HirExprKind::Local { name } => {
                if let Some(&tid) = self.binding_types.get(name) {
                    expr.type_id = Some(tid);
                }
            }
            // Literals and globals — nothing to process here.
            HirExprKind::Const(_) | HirExprKind::Global { .. } => {}
        }

        // Perform the method-call → function-call rewrite after the match,
        // when the pattern borrows on expr.kind have been released.
        if let Some((mangled, with_receiver)) = rewrite_request {
            let old = std::mem::replace(
                expr,
                HirExpr {
                    kind: HirExprKind::Local {
                        name: String::new(),
                    },
                    span: doo_core::Span::dummy(),
                    type_id: None,
                },
            );
            let span = old.span;
            let type_id = old.type_id;
            if let HirExprKind::MethodCall {
                receiver, mut args, ..
            } = old.kind
            {
                let mut call_args = Vec::with_capacity(args.len() + 1);
                if with_receiver {
                    call_args.push(*receiver);
                }
                call_args.append(&mut args);
                *expr = HirExpr {
                    kind: HirExprKind::Call {
                        func: Box::new(HirExpr {
                            kind: HirExprKind::Local { name: mangled },
                            span,
                            type_id: None,
                        }),
                        args: call_args,
                    },
                    span,
                    type_id,
                };
                // Re-dispatch: the rewritten Call now flows through the
                // ordinary call path (generic specialization, call-site
                // rewrite). Terminates: Call never rewrites to MethodCall.
                return self.process_expr(expr);
            }
        }
    }

    /// Resolve a struct-method call to its mangled function name.
    /// Returns (mangled, receiver_is_first_arg). None ⇒ not a struct
    /// method (builtin container / unresolved) — left as MethodCall.
    fn resolve_struct_method(&self, receiver: &HirExpr, method: &str) -> Option<(String, bool)> {
        // Instance call: receiver is a value whose type is a struct.
        if let Some(tid) = receiver.type_id {
            if let Some(name) = self.struct_type_name_of(tid) {
                if std::env::var("DOO_TRACE_METHODS").is_ok() {
                    eprintln!(
                        "[mono] resolve_struct_method: tid={} name={} method={}",
                        tid.raw(),
                        name,
                        method
                    );
                }
                let mangled = doo_core::constants::mangle_method(&name, method);
                if self.generic_functions.contains_key(&mangled)
                    || self.concrete_function_names.contains(&mangled)
                {
                    return Some((mangled, true));
                }
            }
        }
        // Static call: receiver IS the type (PascalCase — the naming
        // policy for types): Array::new() like Vec::new, and the same
        // for every declared struct/enum (`Point::make(3)`).
        if let HirExprKind::Local { name } = &receiver.kind {
            let names_a_type = self.generic_structs.contains_key(name)
                || self.registry.lookup(name).is_some_and(|tid| {
                    matches!(
                        self.registry.get(tid).map(|i| &i.kind),
                        Some(TypeKind::Struct { .. }) | Some(TypeKind::Enum { .. }) | Some(TypeKind::TypeRef { .. })
                    )
                });
            if name.chars().next().map_or(false, |c| c.is_uppercase()) && names_a_type
            {
                let mangled = doo_core::constants::mangle_method(name, method);
                if self.generic_functions.contains_key(&mangled)
                    || self.concrete_function_names.contains(&mangled)
                {
                    return Some((mangled, false));
                }
            }
        }
        None
    }

    /// Compile-time Eq+Hash bound on Map key types — Doo's form of
    /// Rust's `K: Eq + Hash`. std/hash.doo provides hashInto/eq for
    /// Int, Float, Bool and Str; any other key type (a user struct)
    /// must implement the same two methods on its own impl block.
    /// Array/Map/Optional keys are rejected outright: Rust rejects
    /// them too (no Hash for containers without wrapping).
    fn validate_map_key(&mut self, key_tid: TypeId) {
        let Some(info) = self.registry.get(key_tid) else {
            return;
        };
        // Any = the inference placeholder (Map.new() / literals before
        // unification with an annotation) — never a real key type.
        if matches!(info.kind, TypeKind::Any) {
            return;
        }
        // Primitive kinds: std/hash.doo implements the protocol.
        if matches!(
            info.kind,
            TypeKind::Int
                | TypeKind::Int8
                | TypeKind::Int16
                | TypeKind::Int32
                | TypeKind::Int64
                | TypeKind::UInt
                | TypeKind::UInt8
                | TypeKind::UInt16
                | TypeKind::UInt32
                | TypeKind::UInt64
                | TypeKind::Float32
                | TypeKind::Float64
                | TypeKind::Bool
                | TypeKind::Str
        ) {
            return;
        }
        // Structs (including std container origins used as keys —
        // Array/Map): the impl must exist under the same mangled name
        // resolve_struct_method looks up.
        if let Some(name) = self.struct_type_name_of(key_tid) {
            let hash_m = doo_core::constants::mangle_method(&name, "hash_into");
            let eq_m = doo_core::constants::mangle_method(&name, "eq");
            let has_hash = self.generic_functions.contains_key(&hash_m)
                || self.concrete_function_names.contains(&hash_m);
            let has_eq = self.generic_functions.contains_key(&eq_m)
                || self.concrete_function_names.contains(&eq_m);
            if !has_hash || !has_eq {
                let msg = format!(
                    "map key type '{}' does not satisfy the Eq+Hash requirements: add `impl {} {{ fn hashInto(self, seed0: Int, seed1: Int) -> Int {{ ... }} fn eq(self, other: {}) -> Bool {{ ... }} }}` (see std/hash.doo for the primitive examples)",
                    name, name, name
                );
                if !self.key_errors.iter().any(|e| e == &msg) {
                    self.key_errors.push(msg);
                }
            }
            return;
        }
        // Everything else (Optional, closures, ...) — not a key type.
        let msg = format!(
            "map key type '{}' cannot be hashed — use Int, Float, Bool, Str, or a struct implementing hashInto/eq",
            self.registry.display_name(key_tid)
        );
        if !self.key_errors.iter().any(|e| e == &msg) {
            self.key_errors.push(msg);
        }
    }

    /// Eq+Hash violations recorded during monomorphization — the
    /// driver reports these as compile errors and fails the build.
    pub fn key_errors(&self) -> &[String] {
        &self.key_errors
    }

    fn spec_call(
        &mut self,
        generic_name: &str,
        args: Vec<HirExpr>,
        span: doo_core::Span,
        type_id: Option<TypeId>,
    ) -> Option<HirExpr> {
        let generic = self.generic_functions.get(generic_name)?.clone();
        let concrete = self.infer_types_from_args(&generic, &args)?;
        let mangled = self.get_or_create_specialization(&generic, &concrete);
        let ret = generic
            .return_type
            .map(|r| self.substitute_type_id(r, &self.build_type_map(&generic, &concrete)));
        Some(HirExpr {
            kind: HirExprKind::Call {
                func: Box::new(HirExpr {
                    kind: HirExprKind::Local { name: mangled },
                    span,
                    type_id: None,
                }),
                args,
            },
            span,
            type_id: ret.or(type_id),
        })
    }

    fn array_elem_of(&self, ty: Option<TypeId>) -> Option<TypeId> {
        let ty = ty?;
        match &self.registry.get(ty)?.kind {
            TypeKind::Array { element } => Some(*element),
            // Specializations of the std Array generic struct are the
            // same collection (method-return bindings): index them
            // through the IndexGet lang item too.
            TypeKind::Struct { .. } => self
                .registry
                .struct_type_args(ty)
                .and_then(|(origin, args)| {
                    if origin == doo_core::constants::STD_ARRAY_TYPE {
                        args.first().copied()
                    } else {
                        None
                    }
                }),
            _ => None,
        }
    }

    fn map_pair_of(&self, ty: Option<TypeId>) -> Option<(TypeId, TypeId)> {
        let ty = ty?;
        match &self.registry.get(ty)?.kind {
            TypeKind::Map { key, value } => Some((*key, *value)),
            TypeKind::Struct { .. } => self
                .registry
                .struct_type_args(ty)
                .and_then(|(origin, args)| {
                    if origin == doo_core::constants::STD_MAP_TYPE && args.len() == 2 {
                        Some((args[0], args[1]))
                    } else {
                        None
                    }
                }),
            _ => None,
        }
    }

    fn receiver_map_pair(&self, receiver: &HirExpr) -> Option<(TypeId, TypeId)> {
        let ty = receiver.type_id.or_else(|| {
            if let HirExprKind::Local { name } = &receiver.kind {
                self.binding_types.get(name).copied()
            } else {
                None
            }
        });
        self.map_pair_of(ty)
    }

    fn receiver_array_elem(&self, receiver: &HirExpr) -> Option<TypeId> {
        let ty = receiver.type_id.or_else(|| {
            if let HirExprKind::Local { name } = &receiver.kind {
                self.binding_types.get(name).copied()
            } else {
                None
            }
        });
        self.array_elem_of(ty)
    }

    /// Struct/TypeRef type name of a TypeId, resolved to its GENERIC
    /// origin when the type is a specialization: Array__Int → "Array".
    /// Method templates are named after the generic struct
    /// (_method_Array_push), so calls on specialized receivers resolve
    /// against the generic name and specialize through the ordinary
    /// call path. Checks BOTH origin sources: the registry's recorded
    /// type arguments AND the monomorphizer's specialization cache.
    fn struct_type_name_of(&self, tid: TypeId) -> Option<String> {
        let info = self.registry.get(tid)?;
        match &info.kind {
            TypeKind::Struct { def, .. } => {
                // Source 1: registry-recorded type args.
                if let Some((generic_name, _)) = self.registry.struct_type_args(tid) {
                    return Some(generic_name);
                }
                // Source 2: the monomorphizer's specialization cache —
                // the (generic_name, args) → (mangled, TypeId) entries
                // created by get_or_create_struct_specialization.
                for ((generic_name, _), (_, spec_tid)) in self.struct_specializations.iter() {
                    if *spec_tid == tid {
                        return Some(generic_name.clone());
                    }
                }
                // Not a specialization — use its own name.
                Some(def.name.resolve().to_string())
            }
            TypeKind::Array { .. } => Some(doo_core::constants::STD_ARRAY_TYPE.to_string()),
            // `{K: V}` literals and Map-typed bindings resolve their
            // methods through the std Map struct origin — same rule as
            // `[T]` → Array.
            TypeKind::Map { .. } => Some(doo_core::constants::STD_MAP_TYPE.to_string()),
            // `#{T}` values resolve their methods through the std Set
            // struct origin — same rule as `{K: V}` → Map.
            TypeKind::Set { .. } => Some("Set".to_string()),
            // Primitive types: std impl blocks (`impl Int { ... }`) give
            // them methods too (the key hashing protocol lives there).
            // resolve_struct_method only rewrites when the mangled
            // _method_{Type}_{method} exists, so compiler builtins keep
            // their existing path.
            TypeKind::Int
            | TypeKind::Int8
            | TypeKind::Int16
            | TypeKind::Int32
            | TypeKind::Int64
            | TypeKind::UInt
            | TypeKind::UInt8
            | TypeKind::UInt16
            | TypeKind::UInt32
            | TypeKind::UInt64
            | TypeKind::Float32
            | TypeKind::Float64
            | TypeKind::Bool
            | TypeKind::Str
            | TypeKind::Char => Some(info.name.clone()),
            TypeKind::TypeRef { name } => Some(name.resolve().to_string()),
            _ => None,
        }
    }

    /// Infer concrete type substitutions from the arguments at a call site.
    ///
    /// For `fn identity<T>(x: T) -> T` called as `identity(42)`:
    ///   - x has type_id = TypeParam("T")
    ///   - arg[0] has type_id = Some(INT)
    ///   → T maps to INT
    ///
    /// Handles composite param types via `unify_type_param`, so e.g. `items: [T]`
    /// matched against `[Int]` infers T=Int.
    fn infer_types_from_args(
        &self,
        generic_func: &HirFunction,
        args: &[HirExpr],
    ) -> Option<Vec<TypeId>> {
        let type_params = &generic_func.type_params;
        if type_params.is_empty() {
            return None;
        }

        let mut substitution: FxHashMap<String, TypeId> = FxHashMap::default();

        for (param, arg) in generic_func.params.iter().zip(args.iter()) {
            if let (Some(param_tid), Some(arg_tid)) = (param.type_id, arg.type_id) {
                self.unify_type_param(param_tid, arg_tid, &mut substitution);
            }
        }

        let mut result = Vec::with_capacity(type_params.len());
        for tp in type_params {
            if let Some(&concrete) = substitution.get(tp) {
                result.push(concrete);
            } else {
                result.push(doo_core::types::builtin::ANY);
            }
        }

        Some(result)
    }

    /// Get or create a concrete specialization of a generic function.
    /// Returns the mangled name of the specialization.
    fn get_or_create_specialization(
        &mut self,
        generic_func: &HirFunction,
        concrete_types: &[TypeId],
    ) -> String {
        let key = (generic_func.name.clone(), concrete_types.to_vec());
        if let Some(mangled) = self.specializations.get(&key) {
            return mangled.clone();
        }

        // Eq+Hash bound: every std Map method specialization carries
        // (K, V), so validating K here catches every path that can
        // instantiate a map — set/get/index/for-in/literals/clone/drop.
        let map_method_prefix = format!(
            "{}{}_",
            doo_core::constants::METHOD_NAME_PREFIX,
            doo_core::constants::STD_MAP_TYPE
        );
        if generic_func.name.starts_with(&map_method_prefix) && !concrete_types.is_empty() {
            self.validate_map_key(concrete_types[0]);
        }

        // Generate mangled name: funcName__Type1_Type2
        let type_names: Vec<String> = concrete_types
            .iter()
            .map(|tid| self.registry.display_name(*tid))
            .collect();

        let mangled = doo_core::constants::mangle_specialization(&generic_func.name, &type_names);

        let type_map = self.build_type_map(generic_func, concrete_types);

        // Clone the generic function and substitute types
        let mut specialized = generic_func.clone();
        specialized.name = mangled.clone();
        specialized.type_params = vec![]; // No longer generic

        // Substitute param types (deeply, so composites with TypeParams resolve too)
        for param in &mut specialized.params {
            if let Some(ref mut tid) = param.type_id {
                *tid = self.substitute_type_id(*tid, &type_map);
            }
        }

        // Substitute return type
        if let Some(ref mut ret) = specialized.return_type {
            *ret = self.substitute_type_id(*ret, &type_map);
        }

        // Record the specialization's concrete return type so any call
        // that later targets the mangled name resolves types from it.
        self.function_return_types
            .insert(mangled.clone(), specialized.return_type);

        // Substitute error type
        if let Some(ref mut err) = specialized.error_type {
            *err = self.substitute_type_id(*err, &type_map);
        }

        // Substitute types in the body. The (already substituted)
        // return type rides along: a generic-struct literal whose
        // declared type is still the GENERIC (`let r: Array<U> =
        // Array { ... }` — U is a type param, so the annotation
        // resolves to the generic) takes its element type from the
        // function's return — the result IS the returned value.
        self.substitute_stmts_ret(&mut specialized.body, &type_map, specialized.return_type);

        // Cache and store
        self.specializations.insert(key, mangled.clone());
        self.new_functions.push(specialized);

        mangled
    }

    /// True when the TypeId names a TypeParam (generic template
    /// position), distinguishing witnesses-to-substitute from concrete
    /// type-name witnesses.
    fn type_registry_kind_is_typeparam(&self, tid: TypeId) -> bool {
        self.registry
            .get(tid)
            .map(|i| matches!(i.kind, TypeKind::TypeParam { .. }))
            .unwrap_or(false)
    }

    /// Substitute TypeParam TypeIds with concrete TypeIds in a list of statements.
    fn substitute_stmts(&mut self, stmts: &mut [HirStmt], type_map: &FxHashMap<TypeId, TypeId>) {
        for stmt in stmts {
            self.substitute_stmt(stmt, type_map);
        }
    }

    /// Body substitution that also knows the function's substituted
    /// return type (see the call site for why a result literal needs
    /// it).
    fn substitute_stmts_ret(
        &mut self,
        stmts: &mut [HirStmt],
        type_map: &FxHashMap<TypeId, TypeId>,
        return_type: Option<TypeId>,
    ) {
        for stmt in stmts {
            self.substitute_stmt_with_ret(stmt, type_map, return_type);
        }
    }

    fn substitute_stmt(&mut self, stmt: &mut HirStmt, type_map: &FxHashMap<TypeId, TypeId>) {
        self.substitute_stmt_with_ret(stmt, type_map, None)
    }

    fn substitute_stmt_with_ret(
        &mut self,
        stmt: &mut HirStmt,
        type_map: &FxHashMap<TypeId, TypeId>,
        return_type: Option<TypeId>,
    ) {
        match &mut stmt.kind {
            HirStmtKind::Let { value, type_id, .. } => {
                if let Some(ref mut tid) = type_id {
                    *tid = self.substitute_type_id(*tid, type_map);
                }
                // Annotation is the authority for a generic-struct
                // literal. `let r: Array<U> = Array { ... }` inside a
                // method specialized with T→Track, U→Int must rewrite
                // the literal to Array__Int — the declared element
                // type, not the ambient first param (which produced
                // Array__Track and a corrupt result buffer). Runs
                // BEFORE the ambient expr walk so the literal's name
                // is still the generic name here.
                let binding_tid = *type_id;
                if let HirExprKind::Struct { name, .. } = &value.kind {
                    let generic_name = name.clone();
                    if let (Some(binding), Some(generic_struct)) = (
                        binding_tid,
                        self.generic_structs.get(&generic_name).cloned(),
                    ) {
                        if !generic_struct.type_params.is_empty() {
                            // The annotation is (or substitutes to) an
                            // instantiation of this generic — its recorded
                            // type args, substituted through the ambient
                            // map, give the literal's specialization.
                            // Source 1: the annotation's recorded type
                            // arguments (an instantiation like
                            // Array<Int>).
                            // Source 2: the function's return type —
                            // the generic annotation (`Array<U>` with U
                            // a type param resolves to the GENERIC) and
                            // the result is what the function returns.
                            let recorded = self.registry.struct_type_args(binding);
                            let return_origin = return_type
                                .and_then(|r| self.registry.struct_type_args(r));
                            let effective: Option<(String, Vec<TypeId>)> =
                                match (&recorded, &return_origin) {
                                    (Some((o, a)), _) if o == &generic_name => {
                                        Some((o.clone(), a.clone()))
                                    }
                                    (None, Some((o, a))) if o == &generic_name => {
                                        Some((o.clone(), a.clone()))
                                    }
                                    _ => None,
                                };
                            if let Some((_origin, args)) = effective {
                                {
                                    let substituted: Vec<TypeId> = args
                                        .iter()
                                        .map(|a| self.substitute_type_id(*a, type_map))
                                        .collect();
                                    let is_unbound = |t: &TypeId| {
                                        *t == doo_core::types::builtin::ANY
                                            || self
                                                .registry
                                                .get(*t)
                                                .map(|i| {
                                                    matches!(
                                                        &i.kind,
                                                        TypeKind::TypeParam { .. }
                                                    )
                                                })
                                                .unwrap_or(false)
                                    };
                                    if substituted.iter().all(|t| !is_unbound(t)) {
                                        let (mangled, new_tid) = self
                                            .get_or_create_struct_specialization(
                                                &generic_struct,
                                                &substituted,
                                            );
                                        if let HirExprKind::Struct { name, .. } =
                                            &mut value.kind
                                        {
                                            *name = mangled;
                                        }
                                        value.type_id = Some(new_tid);
                                    }
                                }
                            }
                        }
                    }
                }
                self.substitute_expr(value, type_map);
            }
            HirStmtKind::TupleLet {
                value, type_ids, ..
            } => {
                for tid in type_ids.iter_mut().flatten() {
                    *tid = self.substitute_type_id(*tid, type_map);
                }
                self.substitute_expr(value, type_map);
            }
            HirStmtKind::Expr(expr) => {
                self.substitute_expr(expr, type_map);
            }
            HirStmtKind::Assign { target, value, .. } => {
                self.substitute_expr(target, type_map);
                self.substitute_expr(value, type_map);
            }
            HirStmtKind::If {
                condition,
                then_block,
                else_block,
                ..
            } => {
                self.substitute_expr(condition, type_map);
                self.substitute_stmts_ret(then_block, type_map, return_type);
                if let Some(else_stmts) = else_block {
                    self.substitute_stmts_ret(else_stmts, type_map, return_type);
                }
            }
            HirStmtKind::While {
                condition,
                body,
                increment,
            } => {
                self.substitute_expr(condition, type_map);
                self.substitute_stmts_ret(body, type_map, return_type);
                self.substitute_stmts_ret(increment, type_map, return_type);
            }
            HirStmtKind::Return(exprs) => {
                for e in exprs {
                    self.substitute_expr(e, type_map);
                }
            }
            HirStmtKind::ManualErrorExtract { expr, .. } => {
                self.substitute_expr(expr, type_map);
            }
            HirStmtKind::Break | HirStmtKind::Continue | HirStmtKind::Drop { .. } => {}
        }
    }

    fn substitute_expr(&mut self, expr: &mut HirExpr, type_map: &FxHashMap<TypeId, TypeId>) {
        // Substitute the expr's own type_id (deep — handles composites)
        if let Some(ref mut tid) = expr.type_id {
            *tid = self.substitute_type_id(*tid, type_map);
        }

        match &mut expr.kind {
            HirExprKind::Call { func, args } => {
                self.substitute_expr(func, type_map);
                for arg in args {
                    self.substitute_expr(arg, type_map);
                }
            }
            HirExprKind::BinOp { lhs, rhs, .. } => {
                self.substitute_expr(lhs, type_map);
                self.substitute_expr(rhs, type_map);
            }
            HirExprKind::UnaryOp { operand, .. } => {
                self.substitute_expr(operand, type_map);
            }
            HirExprKind::MethodCall {
                receiver,
                method,
                args,
            } => {
                self.substitute_expr(receiver, type_map);
                for arg in args.iter_mut() {
                    self.substitute_expr(arg, type_map);
                }
                if let HirExprKind::Local { name: module } = &receiver.kind {
                    if doo_core::constants::is_std_module(module) {
                        // The witness type of this intrinsic call —
                        // set below for the T-returning intrinsics.
                        let mut witness_concrete: Option<TypeId> = None;
                        for (arg_idx, arg) in args.iter_mut().enumerate() {
                            if let HirExprKind::Local { name } = &arg.kind {
                                let tp_id = self.registry.lookup(name).or_else(|| {
                                    self.registry.lookup(&format!("__typeparam_{}", name))
                                });
                                if let Some(tp) = tp_id {
                                    if let Some(&concrete) = type_map.get(&tp) {
                                        // A TYPE PARAM witness: substitute the
                                        // concrete instantiation's name.
                                        *arg = HirExpr::new(
                                            HirExprKind::Const(ConstValue::Str(
                                                self.registry.display_name(concrete),
                                            )),
                                            arg.span,
                                        );
                                        if arg_idx == 0 {
                                            witness_concrete = Some(concrete);
                                        }
                                    } else if !self.type_registry_kind_is_typeparam(tp) {
                                        // A CONCRETE type-name witness
                                        // (Ptr.Read(Int, ...) inside std):
                                        // type names in Ptr/Mem call
                                        // position are compile-time
                                        // witnesses, never variables —
                                        // constant-fold the name so the
                                        // MIR never materializes it as a
                                        // local.
                                        *arg = HirExpr::new(
                                            HirExprKind::Const(ConstValue::Str(
                                                self.registry.display_name(tp),
                                            )),
                                            arg.span,
                                        );
                                        if arg_idx == 0 {
                                            witness_concrete = Some(tp);
                                        }
                                    }
                                }
                            }
                        }
                        // The T-returning intrinsics (witness is arg 0):
                        // stamp the concrete result type so downstream
                        // type-dependent codegen sees it. This is what
                        // lets Some(Ptr.CloneValue(V, ...)) inside std
                        // generic code carry its payload type — the
                        // WrapSome boxing needs the inner TypeId.
                        if matches!(method.as_str(), "read" | "take" | "clone_value") {
                            if let Some(concrete) = witness_concrete {
                                expr.type_id = Some(concrete);
                            }
                        }
                    }
                }
            }
            HirExprKind::Field { object, .. } => {
                self.substitute_expr(object, type_map);
            }
            HirExprKind::Index { object, index, .. } => {
                self.substitute_expr(object, type_map);
                self.substitute_expr(index, type_map);
            }
            HirExprKind::Array(elements) => {
                for el in elements {
                    self.substitute_expr(el, type_map);
                }
            }
            HirExprKind::Map(entries) => {
                for (k, v) in entries {
                    self.substitute_expr(k, type_map);
                    self.substitute_expr(v, type_map);
                }
            }
            HirExprKind::Tuple(elements) => {
                for el in elements {
                    self.substitute_expr(el, type_map);
                }
            }
            HirExprKind::Struct { name, fields } => {
                for (_, val) in fields {
                    self.substitute_expr(val, type_map);
                }
                // A literal of a generic struct resolves to the concrete
                // specialization of the enclosing function: inside
                // _method_Array_clone__Int, `Array { data: 0, ... }` is an
                // Array__Int value. Field types alone cannot bind the
                // params (Array's fields never mention T), so the ambient
                // specialization map drives the rewrite.
                if let Some(generic_struct) = self.generic_structs.get(name).cloned() {
                    if !generic_struct.type_params.is_empty() {
                        let mut concrete: Vec<TypeId> =
                            Vec::with_capacity(generic_struct.type_params.len());
                        let mut all_bound = true;
                        for p in &generic_struct.type_params {
                            let param_tid = self
                                .registry
                                .lookup(p)
                                .or_else(|| self.registry.lookup(&format!("__typeparam_{}", p)));
                            match param_tid.and_then(|pt| type_map.get(&pt).copied()) {
                                Some(arg) => concrete.push(arg),
                                None => {
                                    all_bound = false;
                                    break;
                                }
                            }
                        }
                        if all_bound {
                            let (mangled, new_type_id) =
                                self.get_or_create_struct_specialization(&generic_struct, &concrete);
                            *name = mangled;
                            expr.type_id = Some(new_type_id);
                        }
                    }
                }
            }
            HirExprKind::EnumVariant { payload, .. } => {
                for p in payload {
                    self.substitute_expr(p, type_map);
                }
            }
            HirExprKind::Spread(inner) => {
                self.substitute_expr(inner, type_map);
            }
            HirExprKind::If {
                condition,
                then_expr,
                else_expr,
                ..
            } => {
                self.substitute_expr(condition, type_map);
                self.substitute_expr(then_expr, type_map);
                if let Some(el) = else_expr {
                    self.substitute_expr(el, type_map);
                }
            }
            HirExprKind::Block { stmts, expr, .. } => {
                self.substitute_stmts(stmts, type_map);
                if let Some(e) = expr {
                    self.substitute_expr(e, type_map);
                }
            }
            HirExprKind::Match { values, arms, .. } => {
                for v in values {
                    self.substitute_expr(v, type_map);
                }
                for arm in arms {
                    if let Some(guard) = &mut arm.guard {
                        self.substitute_expr(guard, type_map);
                    }
                    self.substitute_expr(&mut arm.body, type_map);
                }
            }
            HirExprKind::Range { start, end, .. } => {
                self.substitute_expr(start, type_map);
                self.substitute_expr(end, type_map);
            }
            HirExprKind::Closure { body, .. } => {
                self.substitute_expr(body, type_map);
            }
            HirExprKind::Ok(inner)
            | HirExprKind::Err(inner)
            | HirExprKind::Try(inner)
            | HirExprKind::Move(inner)
            | HirExprKind::Clone(inner) => {
                self.substitute_expr(inner, type_map);
            }
            HirExprKind::UnwrapOrPanic {
                expr: inner,
                message,
            } => {
                self.substitute_expr(inner, type_map);
                self.substitute_expr(message, type_map);
            }
            HirExprKind::Borrow { expr: inner, .. } => {
                self.substitute_expr(inner, type_map);
            }
            HirExprKind::Cast { value, .. } => {
                self.substitute_expr(value, type_map);
            }
            HirExprKind::Await(inner) | HirExprKind::Spawn { body: inner } => {
                self.substitute_expr(inner, type_map);
            }
            HirExprKind::ScopeBlock { stmts } => {
                self.substitute_stmts(stmts, type_map);
            }
            // Literals, locals, globals — no types to substitute
            HirExprKind::Const(_) | HirExprKind::Local { .. } | HirExprKind::Global { .. } => {}
        }
    }

    fn ensure_container_runtime_fns(&mut self, program: &HirProgram) {
        let mut elems: Vec<TypeId> = Vec::new();
        let mut pairs: Vec<(TypeId, TypeId)> = Vec::new();
        let mut set_elems: Vec<TypeId> = Vec::new();
        for item in &program.items {
            if let HirItem::Function(f) = item {
                for p in &f.params {
                    if let Some(t) = p.type_id {
                        self.collect_runtime_types(t, &mut elems, &mut pairs, &mut set_elems);
                    }
                }
                if let Some(t) = f.return_type {
                    self.collect_runtime_types(t, &mut elems, &mut pairs, &mut set_elems);
                }
                for s in &f.body {
                    self.collect_runtime_stmt(s, &mut elems, &mut pairs, &mut set_elems);
                }
            }
        }
        for e in elems {
            for method in ["drop", "clone"] {
                let name =
                    doo_core::constants::mangle_method(doo_core::constants::STD_ARRAY_TYPE, method);
                if self.generic_functions.contains_key(&name) {
                    let g = self.generic_functions.get(&name).unwrap().clone();
                    self.get_or_create_specialization(&g, &[e]);
                }
            }
        }
        for (k, v) in pairs {
            for method in ["drop", "clone"] {
                let name =
                    doo_core::constants::mangle_method(doo_core::constants::STD_MAP_TYPE, method);
                if self.generic_functions.contains_key(&name) {
                    let g = self.generic_functions.get(&name).unwrap().clone();
                    self.get_or_create_specialization(&g, &[k, v]);
                }
            }
        }
        for e in set_elems {
            for method in ["drop", "clone"] {
                let name = doo_core::constants::mangle_method("Set", method);
                if self.generic_functions.contains_key(&name) {
                    let g = self.generic_functions.get(&name).unwrap().clone();
                    self.get_or_create_specialization(&g, &[e]);
                }
            }
        }
    }

    fn collect_runtime_types(
        &self,
        ty: TypeId,
        elems: &mut Vec<TypeId>,
        pairs: &mut Vec<(TypeId, TypeId)>,
        set_elems: &mut Vec<TypeId>,
    ) {
        let mut visited = FxHashSet::default();
        self.collect_runtime_types_visited(ty, elems, pairs, set_elems, &mut visited);
    }

    fn collect_runtime_types_visited(
        &self,
        ty: TypeId,
        elems: &mut Vec<TypeId>,
        pairs: &mut Vec<(TypeId, TypeId)>,
        set_elems: &mut Vec<TypeId>,
        visited: &mut FxHashSet<TypeId>,
    ) {
        if !visited.insert(ty) {
            return;
        }
        if let Some(info) = self.registry.get(ty) {
            match &info.kind {
                TypeKind::Array { element } => {
                    if !elems.contains(element) {
                        elems.push(*element);
                    }
                    self.collect_runtime_types_visited(*element, elems, pairs, set_elems, visited);
                }
                TypeKind::Map { key, value } => {
                    let pair = (*key, *value);
                    if !pairs.contains(&pair) {
                        pairs.push(pair);
                    }
                    self.collect_runtime_types_visited(*key, elems, pairs, set_elems, visited);
                    self.collect_runtime_types_visited(*value, elems, pairs, set_elems, visited);
                }
                TypeKind::Set { element } => {
                    // A set value is the std Set struct — its drop and
                    // clone specializations must exist, and the inner
                    // {T, Bool} map's specs come along through the Set
                    // struct's field.
                    if !set_elems.contains(element) {
                        set_elems.push(*element);
                    }
                    self.collect_runtime_types_visited(*element, elems, pairs, set_elems, visited);
                }
                TypeKind::Optional { inner } => {
                    // get()/remove() return V? — the Option payload can
                    // itself be a container.
                    self.collect_runtime_types_visited(*inner, elems, pairs, set_elems, visited);
                }
                TypeKind::Struct { def } => {
                    // Specializations of the std Array generic struct
                    // carry the element type in their type args — a
                    // `Array.withCapacity(n)` result binds as Array__Any
                    // and its drop specialization must exist for that
                    // element too.
                    if let Some((origin, args)) = self.registry.struct_type_args(ty) {
                        if origin == doo_core::constants::STD_ARRAY_TYPE {
                            for arg in &args {
                                if !elems.contains(arg) {
                                    elems.push(*arg);
                                }
                                self.collect_runtime_types_visited(*arg, elems, pairs, set_elems, visited);
                            }
                            return;
                        }
                        // Map-struct specializations are the same
                        // collection: Map__Int_Str needs the Map drop
                        // and clone glue for (Int, Str).
                        if origin == doo_core::constants::STD_MAP_TYPE && args.len() == 2 {
                            let pair = (args[0], args[1]);
                            if !pairs.contains(&pair) {
                                pairs.push(pair);
                            }
                            self.collect_runtime_types_visited(args[0], elems, pairs, set_elems, visited);
                            self.collect_runtime_types_visited(args[1], elems, pairs, set_elems, visited);
                            return;
                        }
                    }
                    // Struct fields own containers too — dropping the
                    // struct reaches them through the field drop
                    // recursion.
                    for f in &def.fields {
                        self.collect_runtime_types_visited(f.type_id, elems, pairs, set_elems, visited);
                    }
                }
                _ => {}
            }
        }
    }

    fn collect_runtime_stmt(
        &self,
        stmt: &HirStmt,
        elems: &mut Vec<TypeId>,
        pairs: &mut Vec<(TypeId, TypeId)>,
        set_elems: &mut Vec<TypeId>,
    ) {
        match &stmt.kind {
            HirStmtKind::Let { type_id, .. } => {
                if let Some(t) = type_id {
                    self.collect_runtime_types(*t, elems, pairs, set_elems);
                }
            }
            HirStmtKind::TupleLet { type_ids, .. } => {
                for t in type_ids.iter().flatten() {
                    self.collect_runtime_types(*t, elems, pairs, set_elems);
                }
            }
            HirStmtKind::Expr(e) => self.collect_runtime_expr(e, elems, pairs, set_elems),
            HirStmtKind::Assign { target, value } => {
                self.collect_runtime_expr(target, elems, pairs, set_elems);
                self.collect_runtime_expr(value, elems, pairs, set_elems);
            }
            HirStmtKind::Return(vs) => {
                for v in vs {
                    self.collect_runtime_expr(v, elems, pairs, set_elems);
                }
            }
            HirStmtKind::If {
                then_block,
                else_block,
                ..
            } => {
                for s in then_block {
                    self.collect_runtime_stmt(s, elems, pairs, set_elems);
                }
                if let Some(es) = else_block {
                    for s in es {
                        self.collect_runtime_stmt(s, elems, pairs, set_elems);
                    }
                }
            }
            HirStmtKind::While { body, .. } => {
                for s in body {
                    self.collect_runtime_stmt(s, elems, pairs, set_elems);
                }
            }
            _ => {}
        }
    }

    fn collect_runtime_expr(
        &self,
        expr: &HirExpr,
        elems: &mut Vec<TypeId>,
        pairs: &mut Vec<(TypeId, TypeId)>,
        set_elems: &mut Vec<TypeId>,
    ) {
        if let Some(t) = expr.type_id {
            self.collect_runtime_types(t, elems, pairs, set_elems);
        }
        match &expr.kind {
            HirExprKind::Block { stmts, expr: tail } => {
                for s in stmts {
                    self.collect_runtime_stmt(s, elems, pairs, set_elems);
                }
                if let Some(t) = tail {
                    self.collect_runtime_expr(t, elems, pairs, set_elems);
                }
            }
            HirExprKind::Call { func, args } => {
                self.collect_runtime_expr(func, elems, pairs, set_elems);
                for a in args {
                    self.collect_runtime_expr(a, elems, pairs, set_elems);
                }
            }
            HirExprKind::MethodCall { receiver, args, .. } => {
                self.collect_runtime_expr(receiver, elems, pairs, set_elems);
                for a in args {
                    self.collect_runtime_expr(a, elems, pairs, set_elems);
                }
            }
            HirExprKind::Index { object, index } => {
                self.collect_runtime_expr(object, elems, pairs, set_elems);
                self.collect_runtime_expr(index, elems, pairs, set_elems);
            }
            HirExprKind::BinOp { lhs, rhs, .. } => {
                self.collect_runtime_expr(lhs, elems, pairs, set_elems);
                self.collect_runtime_expr(rhs, elems, pairs, set_elems);
            }
            _ => {}
        }
    }
}
