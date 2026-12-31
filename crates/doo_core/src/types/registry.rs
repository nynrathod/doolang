//! # Type Registry
//!
//! The central registry for all types in the Doo compiler.
//! Types are identified by a 4-byte `TypeId`.

use crate::symbol::Symbol;
use crate::types::composite::{EnumDef, FunctionSig, InterfaceDef, StructDef};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

// ============================================================================
// Target Data Layout
// ============================================================================

/// Platform-specific type sizes and alignment info.
#[derive(Debug, Clone, Copy)]
pub struct TargetDataLayout {
    pub pointer_size: usize,
    pub i64_size: usize,
    pub f64_size: usize,
    pub alignment: usize,
}

impl TargetDataLayout {
    pub fn x86_64() -> Self {
        Self {
            pointer_size: 8,
            i64_size: 8,
            f64_size: 8,
            alignment: 8,
        }
    }

    pub fn wasm32() -> Self {
        Self {
            pointer_size: 4,
            i64_size: 8,
            f64_size: 8,
            alignment: 4,
        }
    }
}

// ============================================================================
// Type IDs
// ============================================================================

/// Unique identifier for a type (4 bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TypeId(pub u32);

impl TypeId {
    pub const fn new(id: u32) -> Self {
        Self(id)
    }
    pub const fn raw(self) -> u32 {
        self.0
    }
}

// ============================================================================
// Type Kind
// ============================================================================

/// The kind of a type - what category it belongs to.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum TypeKind {
    // Primitives
    Bool,
    Char,
    Int8,
    Int16,
    Int32,
    Int64,
    Int,
    UInt8,
    UInt16,
    UInt32,
    UInt64,
    UInt,
    Float32,
    Float64,
    Str,
    Void,
    Never,

    // Collections
    Array { element: TypeId },
    Map { key: TypeId, value: TypeId },
    Set { element: TypeId },
    Tuple { elements: Vec<TypeId> },

    // Composites
    Struct { def: StructDef },
    Enum { def: EnumDef },
    Interface { def: InterfaceDef },
    Function { sig: FunctionSig },
    Optional { inner: TypeId },
    Result { ok: TypeId, err: TypeId },
    Box { inner: TypeId },

    // Compiler Internal
    TypeRef { name: Symbol },   // Unresolved named type
    TypeParam { name: Symbol }, // Generic placeholder <T>
    SelfType,                   // Self in impl blocks
    Any,                        // Dynamic type
    Error,                      // Error recovery type
}

// ============================================================================
// Type Info
// ============================================================================

/// Complete information about a type.
#[derive(Clone, Debug)]
pub struct TypeInfo {
    pub id: TypeId,
    pub kind: TypeKind,
    pub name: String,
}

impl TypeInfo {
    /// Check if this type is Copy (bitwise copyable).
    pub fn is_copy(&self) -> bool {
        match &self.kind {
            TypeKind::Str | TypeKind::Void | TypeKind::Never => false,
            TypeKind::Array { .. } | TypeKind::Map { .. } | TypeKind::Set { .. } => false,
            TypeKind::Struct { .. } | TypeKind::Enum { .. } | TypeKind::Box { .. } => false,
            TypeKind::Function { .. } | TypeKind::Interface { .. } => false,
            _ => true,
        }
    }

    /// Check if this type needs Drop cleanup.
    pub fn needs_drop(&self) -> bool {
        !self.is_copy()
    }

    /// Names under which inherent `impl` methods are registered.
    ///
    /// Collection types use the std type name (`Array`, `Map`, …) rather than
    /// the display name (`[Int]`), matching `library/std/*.doo` impl blocks.
    pub fn inherent_impl_names(&self) -> Vec<String> {
        match &self.kind {
            TypeKind::Array { .. } => vec!["Array".to_string()],
            TypeKind::Map { .. } => vec!["Map".to_string()],
            TypeKind::Set { .. } => vec!["Set".to_string()],
            TypeKind::Optional { .. } => vec!["Option".to_string(), "Optional".to_string()],
            TypeKind::Result { .. } => vec!["Result".to_string()],
            TypeKind::Struct { def } => vec![def.name.resolve().to_string()],
            TypeKind::Enum { def } => vec![def.name.resolve().to_string()],
            _ => {
                if self.name.is_empty() {
                    vec![self.kind.kind_name().to_string()]
                } else {
                    vec![self.name.clone()]
                }
            }
        }
    }
}

// ============================================================================
// Type Registry
// ============================================================================

/// The central type registry - SINGLE SOURCE OF TRUTH for all types.
#[derive(Clone)]
pub struct TypeRegistry {
    types: FxHashMap<TypeId, TypeInfo>,
    name_to_id: HashMap<String, TypeId>,
    next_id: TypeId,
    /// Specialized struct → (generic struct name, type args in declaration
    /// order). The SINGLE SOURCE OF TRUTH for generic instantiation —
    /// written by both annotation-driven specialization
    /// (lookup_or_specialize) and literal-driven specialization
    /// (monomorphization), read by method resolution and unification.
    struct_type_args: FxHashMap<TypeId, (String, Vec<TypeId>)>,
    /// Generic struct → declared type-parameter names in order. Needed to
    /// map positional type arguments (`Array<Int>`) to parameter names.
    generic_struct_params: FxHashMap<TypeId, Vec<String>>,
    /// Structs that declare a `drop` method (see `mark_has_drop_method`).
    drop_method_structs: FxHashSet<String>,
}

impl TypeRegistry {
    pub fn new() -> Self {
        let mut registry = Self {
            types: FxHashMap::default(),
            name_to_id: HashMap::new(),
            next_id: TypeId(100), // 0-99 reserved for builtins
            struct_type_args: FxHashMap::default(),
            generic_struct_params: FxHashMap::default(),
            drop_method_structs: FxHashSet::default(),
        };

        registry.register_builtins();
        registry
    }

    fn register_builtins(&mut self) {
        let builtins = [
            (TypeId(1), "Bool", TypeKind::Bool),
            (TypeId(2), "Char", TypeKind::Char),
            (TypeId(3), "Int8", TypeKind::Int8),
            (TypeId(4), "Int16", TypeKind::Int16),
            (TypeId(5), "Int32", TypeKind::Int32),
            (TypeId(6), "Int64", TypeKind::Int64),
            (TypeId(7), "Int", TypeKind::Int),
            (TypeId(8), "UInt8", TypeKind::UInt8),
            (TypeId(9), "UInt16", TypeKind::UInt16),
            (TypeId(10), "UInt32", TypeKind::UInt32),
            (TypeId(11), "UInt64", TypeKind::UInt64),
            (TypeId(12), "UInt", TypeKind::UInt),
            (TypeId(13), "Float32", TypeKind::Float32),
            (TypeId(14), "Float64", TypeKind::Float64),
            (TypeId(15), "Str", TypeKind::Str),
            (TypeId(16), "Void", TypeKind::Void),
            (TypeId(17), "Never", TypeKind::Never),
            (TypeId(18), "Any", TypeKind::Any),
            (TypeId(19), "Error", TypeKind::Error),
        ];

        for (id, name, kind) in builtins {
            let info = TypeInfo {
                id,
                kind,
                name: name.to_string(),
            };
            self.types.insert(id, info);
            self.name_to_id.insert(name.to_string(), id);
        }

        // Add type aliases so the registry returns the correct TypeId
        self.name_to_id
            .insert("Float".to_string(), builtin::FLOAT64);
        self.name_to_id.insert("String".to_string(), builtin::STR);
    }

    /// Register a new type and return its ID.
    pub fn register(&mut self, name: &str, kind: TypeKind) -> TypeId {
        if let Some(&id) = self.name_to_id.get(name) {
            return id;
        }
        let id = self.next_id;
        self.next_id.0 += 1;

        let info = TypeInfo {
            id,
            kind,
            name: name.to_string(),
        };
        self.types.insert(id, info);
        self.name_to_id.insert(name.to_string(), id);
        id
    }

    /// Declare a named type placeholder (for recursive types).
    pub fn declare_named(&mut self, name: &str) -> TypeId {
        self.register(
            name,
            TypeKind::TypeRef {
                name: Symbol::intern(name),
            },
        )
    }

    /// Define a struct type.
    ///
    /// If `name` already identifies a language primitive (e.g. `Str`), keep
    /// that type. Methods attach through `impl Str` — same as Rust's `impl str`.
    pub fn define_struct(&mut self, def: StructDef) -> TypeId {
        let name = def.name.resolve().to_string();
        if let Some(id) = self.existing_language_type(&name) {
            return id;
        }
        let id = self.declare_named(&name);
        if let Some(info) = self.types.get_mut(&id) {
            info.kind = TypeKind::Struct { def };
        }
        id
    }

    /// Define an enum type.
    pub fn define_enum(&mut self, def: EnumDef) -> TypeId {
        let name = def.name.resolve().to_string();
        if let Some(id) = self.existing_language_type(&name) {
            return id;
        }
        let id = self.declare_named(&name);
        if let Some(info) = self.types.get_mut(&id) {
            info.kind = TypeKind::Enum { def };
        }
        id
    }

    /// True when `name` already maps to a primitive / collection kind that
    /// std must not replace with a user struct or enum.
    fn existing_language_type(&self, name: &str) -> Option<TypeId> {
        let id = self.lookup(name)?;
        let info = self.types.get(&id)?;
        match &info.kind {
            TypeKind::TypeRef { .. } | TypeKind::Struct { .. } | TypeKind::Enum { .. } => None,
            _ => Some(id),
        }
    }

    /// Define an interface type.
    pub fn define_interface(&mut self, def: InterfaceDef) -> TypeId {
        let name = def.name.resolve().to_string();
        let id = self.declare_named(&name);
        if let Some(info) = self.types.get_mut(&id) {
            info.kind = TypeKind::Interface { def };
        }
        id
    }

    /// Register an array type `[T]`.
    pub fn register_array(&mut self, element: TypeId) -> TypeId {
        let name = format!("[{}]", self.display_name(element));
        self.register(&name, TypeKind::Array { element })
    }

    /// Register a map type `{K: V}`.
    pub fn register_map(&mut self, key: TypeId, value: TypeId) -> TypeId {
        let name = format!(
            "Map<{}, {}>",
            self.display_name(key),
            self.display_name(value)
        );
        self.register(&name, TypeKind::Map { key, value })
    }

    /// Register a set type `{T}`.
    pub fn register_set(&mut self, element: TypeId) -> TypeId {
        let name = format!("Set<{}>", self.display_name(element));
        self.register(&name, TypeKind::Set { element })
    }

    /// Register a tuple type `(T1, T2, ...)`.
    pub fn register_tuple(&mut self, elements: Vec<TypeId>) -> TypeId {
        let parts: Vec<String> = elements.iter().map(|e| self.display_name(*e)).collect();
        let name = format!("({})", parts.join(", "));
        self.register(&name, TypeKind::Tuple { elements })
    }

    /// Register a function type `(Params) -> Ret`.
    pub fn register_function(&mut self, sig: FunctionSig) -> TypeId {
        let params: Vec<String> = sig.params.iter().map(|p| self.display_name(*p)).collect();
        let name = format!(
            "fn({}) -> {}",
            params.join(", "),
            self.display_name(sig.return_type)
        );
        self.register(&name, TypeKind::Function { sig })
    }

    /// Find the TypeId of Optional<inner> WITHOUT registering one.
    /// Returns None when no such optional exists yet.
    pub fn lookup_optional(&self, inner: TypeId) -> Option<TypeId> {
        let name = format!("{}?", self.display_name(inner));
        self.lookup(&name)
    }


    pub fn register_optional(&mut self, inner: TypeId) -> TypeId {
        let name = format!("{}?", self.display_name(inner));
        self.register(&name, TypeKind::Optional { inner })
    }

    /// Register a result type `T ! E`.
    pub fn register_result(&mut self, ok: TypeId, err: TypeId) -> TypeId {
        let name = format!("{} ! {}", self.display_name(ok), self.display_name(err));
        self.register(&name, TypeKind::Result { ok, err })
    }

    /// Register a box type `Box<T>`.
    pub fn register_box(&mut self, inner: TypeId) -> TypeId {
        let name = format!("Box<{}>", self.display_name(inner));
        self.register(&name, TypeKind::Box { inner })
    }

    /// Register a generic type parameter `<T>`.
    ///
    /// The TypeId is indexed under BOTH the plain name and the
    /// monomorphizer's lookup key — one TypeId, two keys. This is the
    /// single source of truth that keeps generic substitution maps and
    /// direct lookups resolving to the same parameter identity.
    pub fn register_type_param(&mut self, name: &str) -> TypeId {
        let sym = Symbol::intern(name);
        let id = self.register(name, TypeKind::TypeParam { name: sym });
        let mangled_key = format!("__typeparam_{}", name);
        self.name_to_id.insert(mangled_key, id);
        id
    }

    /// Define a generic struct and record its type-parameter declaration
    /// order, so positional type arguments (`Array<Int>`) can be mapped to
    /// parameter names during specialization.
    pub fn define_generic_struct(&mut self, def: StructDef, type_params: Vec<String>) -> TypeId {
        let id = self.define_struct(def);
        self.generic_struct_params.insert(id, type_params);
        id
    }

    /// Record the generic origin and type arguments of a specialized
    /// struct. Every specialization created anywhere registers here —
    /// this map is the single source of truth for generic instantiation.
    pub fn set_struct_type_args(&mut self, id: TypeId, generic_name: &str, args: Vec<TypeId>) {
        self.struct_type_args
            .insert(id, (generic_name.to_string(), args));
    }

    /// The generic origin and type arguments of a specialized struct:
    /// `Some(("Array", [Int]))` for `Array__Int`. Returns a clone so
    /// callers never hold a borrow of the registry.
    pub fn struct_type_args(&self, id: TypeId) -> Option<(String, Vec<TypeId>)> {
        self.struct_type_args.get(&id).cloned()
    }

    /// Declared type-parameter names of a generic struct, in order.
    pub fn generic_struct_params(&self, id: TypeId) -> Option<Vec<String>> {
        self.generic_struct_params.get(&id).cloned()
    }

    /// Find or create the concrete specialization of a generic struct for
    /// the given type arguments: `Array<Int>` → `Array__Int`.
    ///
    /// Substitution matches type parameters BY NAME (a parameter's TypeId
    /// may be registered under more than one key) and recurses through
    /// composite field types. Reuses an existing specialization registered
    /// under the same mangled name.
    pub fn lookup_or_specialize(
        &mut self,
        generic_name: &str,
        arg_tids: &[TypeId],
    ) -> Option<TypeId> {
        let generic_id = self.lookup(generic_name)?;
        let params: Vec<String> = self.generic_struct_params.get(&generic_id)?.clone();
        if params.len() != arg_tids.len() {
            // Arity mismatch — the caller reports a precise diagnostic;
            // here it means no specialization is possible.
            return None;
        }

        // Inside generic code the arguments may themselves be type
        // parameters (e.g. `Array<T>` in array.doo's own methods, or
        // `Array<U>` for a method's U-param result). Collapsing to the
        // generic loses WHICH param the instantiation names — and with
        // it, return-type substitution (map<U>'s Array<U> result would
        // re-specialize against the wrong ambient param). Instead the
        // instantiation is registered as a DEFERRED specialization
        // whose recorded args still name the type params, so a later
        // substitute with {U → Int} resolves it to Array__Int.
        if arg_tids.iter().any(|&a| {
            matches!(
                self.types.get(&a).map(|i| &i.kind),
                Some(TypeKind::TypeParam { .. })
            )
        }) {
            let deferred_name = format!(
                "{}__{}",
                generic_name,
                arg_tids
                    .iter()
                    .map(|&t| self.display_name(t))
                    .collect::<Vec<_>>()
                    .join("_")
            );
            if let Some(existing) = self.lookup(&deferred_name) {
                return Some(existing);
            }
            let generic_info = match self.types.get(&generic_id) {
                Some(i) => i,
                None => return Some(generic_id),
            };
            let mut new_def = match &generic_info.kind {
                TypeKind::Struct { def } => def.clone(),
                _ => return Some(generic_id),
            };
            new_def.name = Symbol::intern(&deferred_name);
            // Fields substitute by param name — a TypeParam arg maps to
            // itself, so the fields keep the generic shape.
            let mut subst: FxHashMap<String, TypeId> = FxHashMap::default();
            for (p, &a) in params.iter().zip(arg_tids.iter()) {
                subst.insert(p.clone(), a);
            }
            for field in &mut new_def.fields {
                field.type_id = self.substitute_params_by_name(field.type_id, &subst);
            }
            let spec_id = self.define_struct(new_def);
            self.struct_type_args
                .insert(spec_id, (generic_name.to_string(), arg_tids.to_vec()));
            return Some(spec_id);
        }

        let mut subst: FxHashMap<String, TypeId> = FxHashMap::default();
        for (p, &a) in params.iter().zip(arg_tids.iter()) {
            subst.insert(p.clone(), a);
        }

        // Same mangled-name convention as literal-driven specialization —
        // one convention, both paths meet in the registry.
        let type_names: Vec<String> = arg_tids.iter().map(|&t| self.display_name(t)).collect();
        let mangled = format!("{}__{}", generic_name, type_names.join("_"));
        if let Some(existing) = self.lookup(&mangled) {
            return Some(existing);
        }

        // Build the specialized struct: clone the generic definition and
        // substitute TypeParam-typed fields.
        let generic_info = self.types.get(&generic_id)?;
        let mut new_def = match &generic_info.kind {
            TypeKind::Struct { def } => def.clone(),
            _ => return None,
        };
        new_def.name = Symbol::intern(&mangled);
        for field in &mut new_def.fields {
            field.type_id = self.substitute_params_by_name(field.type_id, &subst);
        }

        let spec_id = self.define_struct(new_def);
        self.struct_type_args
            .insert(spec_id, (generic_name.to_string(), arg_tids.to_vec()));
        Some(spec_id)
    }

    /// Substitute TypeParam-typed (and composite-nested) type ids by
    /// parameter NAME. Private helper of lookup_or_specialize.
    fn substitute_params_by_name(
        &mut self,
        tid: TypeId,
        subst: &FxHashMap<String, TypeId>,
    ) -> TypeId {
        let kind = match self.types.get(&tid) {
            Some(info) => info.kind.clone(),
            None => return tid,
        };
        match kind {
            TypeKind::TypeParam { name } => match subst.get(name.resolve()) {
                Some(&replacement) => replacement,
                None => tid,
            },
            TypeKind::Array { element } => {
                let ne = self.substitute_params_by_name(element, subst);
                if ne == element {
                    tid
                } else {
                    self.register_array(ne)
                }
            }
            TypeKind::Map { key, value } => {
                let nk = self.substitute_params_by_name(key, subst);
                let nv = self.substitute_params_by_name(value, subst);
                if nk == key && nv == value {
                    tid
                } else {
                    self.register_map(nk, nv)
                }
            }
            TypeKind::Set { element } => {
                let ne = self.substitute_params_by_name(element, subst);
                if ne == element {
                    tid
                } else {
                    self.register_set(ne)
                }
            }
            TypeKind::Tuple { elements } => {
                let new_elems: Vec<TypeId> = elements
                    .iter()
                    .map(|&e| self.substitute_params_by_name(e, subst))
                    .collect();
                if new_elems == elements {
                    tid
                } else {
                    self.register_tuple(new_elems)
                }
            }
            TypeKind::Optional { inner } => {
                let ni = self.substitute_params_by_name(inner, subst);
                if ni == inner {
                    tid
                } else {
                    self.register_optional(ni)
                }
            }
            TypeKind::Result { ok, err } => {
                let no = self.substitute_params_by_name(ok, subst);
                let ne = self.substitute_params_by_name(err, subst);
                if no == ok && ne == err {
                    tid
                } else {
                    self.register_result(no, ne)
                }
            }
            TypeKind::Box { inner } => {
                let ni = self.substitute_params_by_name(inner, subst);
                if ni == inner {
                    tid
                } else {
                    self.register_box(ni)
                }
            }
            // Structs and enums own their own type parameters — not
            // substituted from this scope.
            _ => tid,
        }
    }

    /// Structs that declare a `drop` method. A destructor opts a type
    /// out of Copy (Rust: `Drop` and `Copy` are mutually exclusive) —
    /// the ownership analysis reads this set through `has_drop_method`.
    pub fn mark_has_drop_method(&mut self, struct_name: &str) {
        self.drop_method_structs.insert(struct_name.to_string());
    }

    pub fn has_drop_method(&self, struct_name: &str) -> bool {
        self.drop_method_structs.contains(struct_name)
    }

    /// Get type info by ID.
    pub fn get(&self, id: TypeId) -> Option<&TypeInfo> {
        self.types.get(&id)
    }

    /// Lookup type by name.
    pub fn lookup(&self, name: &str) -> Option<TypeId> {
        self.name_to_id.get(name).copied()
    }

    /// Get a human-readable display name for a TypeId.
    pub fn display_name(&self, id: TypeId) -> String {
        self.types
            .get(&id)
            .map(|t| t.name.clone())
            .unwrap_or_else(|| format!("T{}", id.0))
    }

    /// Check if a type is Copy.
    pub fn is_copy(&self, id: TypeId) -> bool {
        self.types.get(&id).map(|t| t.is_copy()).unwrap_or(false)
    }

    /// Check if a type needs Drop.
    pub fn needs_drop(&self, id: TypeId) -> bool {
        self.types.get(&id).map(|t| t.needs_drop()).unwrap_or(true)
    }

    /// Iterate over all registered type IDs.
    pub fn all_type_ids(&self) -> impl Iterator<Item = TypeId> + '_ {
        self.types.keys().copied()
    }

    /// Check type compatibility (structural).
    pub fn is_compatible(&self, actual: TypeId, expected: TypeId) -> bool {
        if actual == expected {
            return true;
        }

        // Any accepts everything
        if actual == TypeId(18) || expected == TypeId(18) {
            return true;
        }

        // TypeRef resolution
        if let Some(info) = self.get(actual) {
            if let TypeKind::TypeRef { name } = &info.kind {
                if let Some(&resolved_id) = self.name_to_id.get(name.resolve()) {
                    if resolved_id != actual {
                        return self.is_compatible(resolved_id, expected);
                    }
                }
            }
        }

        // Optional compatibility: T is assignable to T?
        if let Some(info) = self.get(expected) {
            if let TypeKind::Optional { inner } = &info.kind {
                return self.is_compatible(actual, *inner);
            }
        }

        false
    }
}

impl Default for TypeRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// Reserved TypeIds for built-in types
pub mod builtin {
    use super::TypeId;

    pub const VOID: TypeId = TypeId(16);
    pub const BOOL: TypeId = TypeId(1);
    pub const CHAR: TypeId = TypeId(2);
    pub const INT8: TypeId = TypeId(3);
    pub const INT16: TypeId = TypeId(4);
    pub const INT32: TypeId = TypeId(5);
    pub const INT64: TypeId = TypeId(6);
    pub const INT: TypeId = TypeId(7);
    pub const UINT8: TypeId = TypeId(8);
    pub const UINT16: TypeId = TypeId(9);
    pub const UINT32: TypeId = TypeId(10);
    pub const UINT64: TypeId = TypeId(11);
    pub const UINT: TypeId = TypeId(12);
    pub const FLOAT32: TypeId = TypeId(13);
    pub const FLOAT64: TypeId = TypeId(14);
    pub const FLOAT: TypeId = TypeId(14);
    pub const STR: TypeId = TypeId(15);
    pub const ANY: TypeId = TypeId(18);
    pub const ERROR: TypeId = TypeId(19);
    pub const PRIMITIVE_END: TypeId = TypeId(19);
}
