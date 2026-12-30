//! Type Compatibility Checking
//!
//! Determines whether two types are assignment-compatible.
//! Enforces strict type rules: no implicit numeric conversion,
//! no mixed-type collections, contravariant function parameters.

use doo_core::types::{builtin, TypeId, TypeKind, TypeRegistry};

/// Wrapper type for compatibility checking operations.
pub struct TypeCompat<'a> {
    registry: &'a TypeRegistry,
}

impl<'a> TypeCompat<'a> {
    pub fn new(registry: &'a TypeRegistry) -> Self {
        Self { registry }
    }

    /// Check if type `a` is assignable to type `b`.
    pub fn assignable(&self, a: TypeId, b: TypeId) -> bool {
        types_compatible(a, b, self.registry)
    }
}

/// Element type of a std Array family member: the builtin [T] kind,
/// a specialization of the Array generic struct (Array__Int), or the
/// unspecialized generic itself (None — any element). Non-members
/// return Option::None at the outer level.
fn std_array_family_element(tid: TypeId, registry: &TypeRegistry) -> Option<Option<TypeId>> {
    let info = registry.get(tid)?;
    match &info.kind {
        TypeKind::Array { element } => Some(Some(*element)),
        TypeKind::Struct { def } => {
            if let Some((origin, args)) = registry.struct_type_args(tid) {
                if origin == doo_core::constants::STD_ARRAY_TYPE {
                    return Some(args.first().copied());
                }
                return None;
            }
            if def.name.resolve() == doo_core::constants::STD_ARRAY_TYPE {
                return Some(None);
            }
            None
        }
        _ => None,
    }
}

/// Key and value types of a std Map family member: the builtin
/// `{K: V}` kind or a specialization of the Map generic struct
/// (Map__Int_Str). Non-members return Option::None at the outer
/// level. `None` inner means "the generic, element type unknown".
fn std_map_family_args(
    tid: TypeId,
    registry: &TypeRegistry,
) -> Option<Option<(TypeId, TypeId)>> {
    let info = registry.get(tid)?;
    match &info.kind {
        TypeKind::Map { key, value } => Some(Some((*key, *value))),
        TypeKind::Struct { def } => {
            if let Some((origin, args)) = registry.struct_type_args(tid) {
                if origin == doo_core::constants::STD_MAP_TYPE && args.len() == 2 {
                    return Some(Some((args[0], args[1])));
                }
                return None;
            }
            if def.name.resolve() == doo_core::constants::STD_MAP_TYPE {
                return Some(None);
            }
            None
        }
        _ => None,
    }
}

/// Element type of a std Set family member: the builtin `#{T}` kind,
/// a specialization of the Set generic struct (Set__Int), or the
/// unspecialized generic itself (None — any element). Non-members
/// return Option::None at the outer level.
fn std_set_family_element(tid: TypeId, registry: &TypeRegistry) -> Option<Option<TypeId>> {
    let info = registry.get(tid)?;
    match &info.kind {
        TypeKind::Set { element } => Some(Some(*element)),
        TypeKind::Struct { def } => {
            if let Some((origin, args)) = registry.struct_type_args(tid) {
                if origin == "Set" {
                    return Some(args.first().copied());
                }
                return None;
            }
            if def.name.resolve() == "Set" {
                return Some(None);
            }
            None
        }
        _ => None,
    }
}

/// Check if two types are compatible.
///
/// Same primitive → compatible. Same named type → compatible.
/// Function types: contravariant params, covariant return.
/// Option/Result: compatible if inner types compatible.
/// No implicit numeric conversion.
pub fn types_compatible(a: TypeId, b: TypeId, registry: &TypeRegistry) -> bool {
    if a == b {
        return true;
    }

    // Any accepts everything (used for type inference recovery)
    if a == builtin::ANY || b == builtin::ANY {
        return true;
    }

    let a_info = match registry.get(a) {
        Some(i) => i,
        None => return false,
    };
    let b_info = match registry.get(b) {
        Some(i) => i,
        None => return false,
    };

    // Optional: T assignable to T?
    match (&a_info.kind, &b_info.kind) {
        (TypeKind::Optional { inner }, _) => return types_compatible(*inner, b, registry),
        (_, TypeKind::Optional { inner }) => return types_compatible(a, *inner, registry),
        _ => {}
    }

    // Result
    if let (
        TypeKind::Result {
            ok: ok_a,
            err: err_a,
        },
        TypeKind::Result {
            ok: ok_b,
            err: err_b,
        },
    ) = (&a_info.kind, &b_info.kind)
    {
        return types_compatible(*ok_a, *ok_b, registry)
            && types_compatible(*err_a, *err_b, registry);
    }

    // Array
    if let (TypeKind::Array { element: elem_a }, TypeKind::Array { element: elem_b }) =
        (&a_info.kind, &b_info.kind)
    {
        return types_compatible(*elem_a, *elem_b, registry);
    }

    // The std Array collection appears as the builtin [T] kind, the
    // generic Array struct (static constructors), and its
    // specializations (Array__Int). Monomorphization bridges them
    // for inference; compatibility bridges them here.
    // The std Map collection appears as the builtin {K: V} kind and
    // as Map<K, V> specializations (Map.new() returns, method-return
    // bindings). One type, one compatibility bridge.
    if let (Some(args_a), Some(args_b)) = (
        std_map_family_args(a, registry),
        std_map_family_args(b, registry),
    ) {
        let is_typeparam = |t: TypeId| {
            registry
                .get(t)
                .map(|i| matches!(i.kind, TypeKind::TypeParam { .. }))
                .unwrap_or(false)
        };
        return match (args_a, args_b) {
            (Some((ka, va)), Some((kb, vb))) => {
                // Deferred (type-param) components are polymorphic.
                (is_typeparam(ka) || is_typeparam(kb) || types_compatible(ka, kb, registry))
                    && (is_typeparam(va) || is_typeparam(vb) || types_compatible(va, vb, registry))
            }
            // The unspecialized generic side accepts any args.
            _ => true,
        };
    }
    // The std Set collection appears as the #{T} kind and as Set<T>
    // specializations — one bridge, same as Array/Map.
    if let (Some(elem_a), Some(elem_b)) = (
        std_set_family_element(a, registry),
        std_set_family_element(b, registry),
    ) {
        let is_typeparam = |t: Option<TypeId>| match t {
            Some(tid) => matches!(
                registry.get(tid).map(|i| &i.kind),
                Some(TypeKind::TypeParam { .. })
            ),
            None => false,
        };
        return match (elem_a, elem_b) {
            (ea, eb) if is_typeparam(ea) || is_typeparam(eb) => true,
            (Some(ea), Some(eb)) => types_compatible(ea, eb, registry),
            _ => true,
        };
    }
    if let (Some(elem_a), Some(elem_b)) = (
        std_array_family_element(a, registry),
        std_array_family_element(b, registry),
    ) {
        let is_typeparam = |t: Option<TypeId>| match t {
            Some(tid) => matches!(
                registry.get(tid).map(|i| &i.kind),
                Some(TypeKind::TypeParam { .. })
            ),
            None => false,
        };
        return match (elem_a, elem_b) {
            // A deferred element (still a type param — generic code,
            // e.g. Array<U> inside Array.doo) is polymorphic: it
            // accepts any concrete element.
            (ea, eb) if is_typeparam(ea) || is_typeparam(eb) => true,
            (Some(ea), Some(eb)) => types_compatible(ea, eb, registry),
            // The unspecialized generic side accepts any element type.
            _ => true,
        };
    }

    // Map
    if let (
        TypeKind::Map {
            key: k_a,
            value: v_a,
        },
        TypeKind::Map {
            key: k_b,
            value: v_b,
        },
    ) = (&a_info.kind, &b_info.kind)
    {
        return types_compatible(*k_a, *k_b, registry) && types_compatible(*v_a, *v_b, registry);
    }

    // Tuple
    if let (TypeKind::Tuple { elements: elems_a }, TypeKind::Tuple { elements: elems_b }) =
        (&a_info.kind, &b_info.kind)
    {
        if elems_a.len() != elems_b.len() {
            return false;
        }
        return elems_a
            .iter()
            .zip(elems_b.iter())
            .all(|(a, b)| types_compatible(*a, *b, registry));
    }

    // Function: contravariant params, covariant return
    if let (TypeKind::Function { sig: sig_a }, TypeKind::Function { sig: sig_b }) =
        (&a_info.kind, &b_info.kind)
    {
        if sig_a.params.len() != sig_b.params.len() {
            return false;
        }
        let params_ok = sig_a
            .params
            .iter()
            .zip(sig_b.params.iter())
            .all(|(pa, pb)| types_compatible(*pb, *pa, registry));
        let ret_ok = types_compatible(sig_a.return_type, sig_b.return_type, registry);
        return params_ok && ret_ok;
    }

    // Struct/Enum: same name, or a generic struct and one of its
    // specializations (Box vs Box__Int — same origin).
    if let (TypeKind::Struct { def: def_a }, TypeKind::Struct { def: def_b }) =
        (&a_info.kind, &b_info.kind)
    {
        if def_a.name == def_b.name {
            return true;
        }
        let origin_a = registry.struct_type_args(a).map(|(o, _)| o);
        let origin_b = registry.struct_type_args(b).map(|(o, _)| o);
        let name_a = def_a.name.resolve().to_string();
        let name_b = def_b.name.resolve().to_string();
        if origin_a.as_deref() == Some(name_b.as_str())
            || origin_b.as_deref() == Some(name_a.as_str())
        {
            return true;
        }
        if let (Some(oa), Some(ob)) = (origin_a, origin_b) {
            if oa == ob {
                // Two specializations of one generic: compare the type
                // arguments (ANY matches anything).
                let args_a = registry.struct_type_args(a).map(|(_, v)| v);
                let args_b = registry.struct_type_args(b).map(|(_, v)| v);
                if let (Some(va), Some(vb)) = (args_a, args_b) {
                    if va.len() == vb.len() {
                        return va
                            .iter()
                            .zip(vb.iter())
                            .all(|(x, y)| types_compatible(*x, *y, registry));
                    }
                }
                return true;
            }
        }
        return false;
    }
    if let (TypeKind::Enum { def: def_a }, TypeKind::Enum { def: def_b }) =
        (&a_info.kind, &b_info.kind)
    {
        return def_a.name == def_b.name;
    }

    if !a_info.name.is_empty() && a_info.name == b_info.name {
        return true;
    }

    false
}

/// Check if a type is recursive without a Box indirection.
///
/// Recursive types must use `Box<T>` to break the infinite size cycle.
/// Returns the name of the offending field type if the recursion is direct.
pub fn check_recursive_type(
    type_id: TypeId,
    registry: &TypeRegistry,
) -> Result<(), RecursiveTypeError> {
    let info = match registry.get(type_id) {
        Some(i) => i,
        None => return Ok(()),
    };

    if let TypeKind::Struct { def } = &info.kind {
        for field in &def.fields {
            if field.type_id == type_id {
                return Err(RecursiveTypeError {
                    type_name: def.name.resolve().to_string(),
                    field_name: field.name.resolve().to_string(),
                });
            }
        }
    }

    Ok(())
}

/// Error when a recursive type lacks a Box indirection.
#[derive(Debug, Clone)]
pub struct RecursiveTypeError {
    pub type_name: String,
    pub field_name: String,
}

impl std::fmt::Display for RecursiveTypeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "recursive type '{}' has field '{}' of same type — use Box<{}> to break the cycle",
            self.type_name, self.field_name, self.type_name
        )
    }
}
