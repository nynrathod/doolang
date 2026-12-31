//! Composite/Aggregate Instruction Handler
//!
//! Handles: TupleCreate, TupleGet, StructCreate, FieldGet, FieldSet

use super::InstructionHandler;
use crate::context::CodegenContext;
use crate::utils::operand_to_value;
use doo_core::constants::ffi_names;
use doo_core::types::{builtin, TypeKind};
use doo_mir::sym::resolve;
use doo_mir::{MirInstr, MirInstrKind, MirOperand};
use inkwell::values::BasicValueEnum;

/// Box a struct-typed field value for inline storage in a container
/// that outlives the value's frame (a struct field, tuple element,
/// enum payload, or Option word).
///
/// Struct VALUES travel as slot pointers (stack allocas); a container
/// storing one must own bytes that survive the source frame, so the
/// aggregate is copied into a heap box. The owning drop path frees
/// the box. Non-struct values pass through untouched.
pub(crate) fn box_struct_field_value<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    val: BasicValueEnum<'ctx>,
    field_ty_id: Option<doo_core::types::TypeId>,
) -> BasicValueEnum<'ctx> {
    let Some(tid) = field_ty_id else {
        return val;
    };
    if !ctx.is_struct_type_id(tid) {
        return val;
    }
    // The value must be a slot pointer; an i64-coerced form (set_local's
    // storage classes) is the slot pointer as a word — recover it.
    // Storing the raw word would put a STACK address in the field,
    // and the field's drop glue would free it (free(): invalid size).
    let val_ptr: inkwell::values::PointerValue<'ctx> = if val.is_pointer_value() {
        val.into_pointer_value()
    } else if val.is_int_value() {
        match ctx.builder.build_int_to_ptr(
            val.into_int_value(),
            ctx.ptr_type(),
            "field_val_i2p",
        ) {
            Ok(p) => p,
            Err(_) => return val,
        }
    } else {
        return val;
    };
    let Some(name) = ctx.get_struct_name_from_type_id(tid) else {
        return val;
    };
    let Some(struct_ty) = ctx.get_or_build_struct_type(&name) else {
        return val;
    };
    // Struct-literal fields are MOVES: the ownership analysis marks a
    // local consumed by a struct literal (its drop never runs), so
    // the box takes the source's bytes BITWISE and becomes their
    // single owner. The drop glue then frees the field boxes and the
    // contents (drop_struct's field arms). Cloning here instead
    // would orphan the consumed source's heap data — its bytes would
    // never be freed by anyone (the set/map-field leak).
    let boxed_source: inkwell::values::PointerValue<'ctx> = val_ptr;
    let Ok(agg) = ctx
        .builder
        .build_load(struct_ty, boxed_source, "field_load")
    else {
        return val;
    };
    let Some(size) = struct_ty.size_of() else {
        return val;
    };
    let ptr_type = ctx.ptr_type();
    let malloc_fn = ctx
        .module
        .get_function(ffi_names::MALLOC)
        .unwrap_or_else(|| {
            let fn_ty = ptr_type.fn_type(&[ctx.context.i64_type().into()], false);
            ctx.module.add_function(ffi_names::MALLOC, fn_ty, None)
        });
    if let Some(call) = ctx.builder.build_call(malloc_fn, &[size.into()], "field_box").ok() {
        if let Some(BasicValueEnum::PointerValue(box_ptr)) =
            call.try_as_basic_value().basic()
        {
            ctx.builder.build_store(box_ptr, agg).ok();
            return box_ptr.into();
        }
    }
    val
}

/// Composite instruction handler.
pub struct CompositeHandler;

impl CompositeHandler {
    /// Extract variable name from MirOperand for struct type lookup.
    fn get_operand_name(operand: &MirOperand) -> Option<String> {
        match operand {
            MirOperand::Local(name) | MirOperand::Temp(name) | MirOperand::Global(name) => {
                Some(resolve(*name))
            }
            _ => None,
        }
    }
}

impl<'ctx> InstructionHandler<'ctx> for CompositeHandler {
    fn handles(&self, instr: &MirInstr) -> bool {
        matches!(
            instr.kind,
            MirInstrKind::TupleCreate { .. }
                | MirInstrKind::TupleGet { .. }
                | MirInstrKind::StructCreate { .. }
                | MirInstrKind::FieldGet { .. }
                | MirInstrKind::FieldSet { .. }
                | MirInstrKind::WrapSome { .. }
                | MirInstrKind::WrapNone { .. }
        )
    }

    fn emit(
        &self,
        ctx: &mut CodegenContext<'ctx>,
        instr: &MirInstr,
    ) -> Option<BasicValueEnum<'ctx>> {
        match &instr.kind {
            // Some(x): the tagged Option pair {tag: 1, payload: x}.
            // Some(0) is Some — the tag decides, never the payload.
            MirInstrKind::WrapSome {
                dest,
                value,
                inner_type,
            } => {
                let val = operand_to_value(ctx, value)?;
                // The payload is the inner type's VALUE representation
                // (Bool is i1) — the same shape every consumer loads,
                // regardless of how the operand was produced (a
                // Ptr.Read of a Bool yields its wider memory form).
                let payload_ty = inner_type
                    .map(|t| ctx.get_llvm_type(t))
                    .unwrap_or_else(|| val.get_type());
                // Box BEFORE the representation coercion: struct and
                // collection payloads arrive as pointers to slots
                // (possibly a clone living in a callee's frame alloca),
                // and coerce_payload would turn the pointer into a
                // bare word — after which box_escaping_payload can no
                // longer recognize (and heap-box) the escaping slot.
                let val = box_escaping_payload(ctx, val, *inner_type);
                let val = coerce_payload(ctx, val, payload_ty);
                let pair_ty = ctx.context.struct_type(
                    &[ctx.context.i64_type().into(), payload_ty.into()],
                    false,
                );
                let mut pair = pair_ty.get_undef();
                if let Ok(p) = ctx.builder.build_insert_value(
                    pair,
                    ctx.context.i64_type().const_int(1, false),
                    0,
                    "some_tag",
                ) {
                    pair = p.into_struct_value();
                }
                if let Ok(p) = ctx.builder.build_insert_value(pair, val, 1, "some_val") {
                    pair = p.into_struct_value();
                }
                let result: BasicValueEnum<'ctx> = pair.into();
                ctx.set_temp(&resolve(*dest), result);
                Some(result)
            }

            // None: {tag: 0, zeroed payload of the inner type}.
            MirInstrKind::WrapNone {
                dest,
                inner_type,
            } => {
                let payload_ty = inner_type
                    .map(|t| ctx.get_llvm_type(t))
                    .unwrap_or_else(|| ctx.context.i64_type().into());
                let pair_ty = ctx.context.struct_type(
                    &[ctx.context.i64_type().into(), payload_ty.into()],
                    false,
                );
                let result: BasicValueEnum<'ctx> = pair_ty.const_zero().into();
                ctx.set_temp(&resolve(*dest), result);
                Some(result)
            }

            MirInstrKind::TupleCreate { dest, elements } => {
                let types: Vec<_> = elements.iter().map(|_| ctx.i64_type().into()).collect();
                let tuple_type = ctx.context.struct_type(&types, false);

                // CRITICAL: Use heap allocation (malloc) instead of stack allocation (alloca).
                // When a tuple is wrapped in WrapOk and returned from a function, the stack
                // frame is deallocated before the caller reads the tuple → dangling pointer.
                // Heap allocation ensures the tuple survives the function return.
                let ptr_type = ctx.ptr_type();
                let i64_type = ctx.context.i64_type();
                let malloc_fn = ctx
                    .module
                    .get_function(doo_core::constants::ffi_names::MALLOC)
                    .unwrap_or_else(|| {
                        let fn_ty = ptr_type.fn_type(&[i64_type.into()], false);
                        ctx.module
                            .add_function(doo_core::constants::ffi_names::MALLOC, fn_ty, None)
                    });
                let tuple_size_val = tuple_type.size_of().unwrap_or_else(|| {
                    // Fallback: tuples are simpler — sum of 8-byte fields
                    let size = ((elements.len() as u64) * 8).max(16);
                    i64_type.const_int(size, false)
                });
                let heap_ptr = ctx
                    .builder
                    .build_call(malloc_fn, &[tuple_size_val.into()], "tuple_alloc")
                    .ok()?
                    .try_as_basic_value()
                    .basic()?
                    .into_pointer_value();

                // Zero-initialize to prevent garbage in unset tuple fields
                {
                    let memset_fn = ctx
                        .module
                        .get_function(doo_core::constants::ffi_names::MEMSET)
                        .unwrap_or_else(|| {
                            let fn_ty = ptr_type.fn_type(
                                &[
                                    ptr_type.into(),
                                    ctx.context.i32_type().into(),
                                    i64_type.into(),
                                ],
                                false,
                            );
                            ctx.module.add_function(
                                doo_core::constants::ffi_names::MEMSET,
                                fn_ty,
                                None,
                            )
                        });
                    let _ = ctx.builder.build_call(
                        memset_fn,
                        &[
                            heap_ptr.into(),
                            ctx.context.i32_type().const_zero().into(),
                            tuple_size_val.into(),
                        ],
                        "",
                    );
                }

                for (i, elem) in elements.iter().enumerate() {
                    if let Some(val) = operand_to_value(ctx, elem) {
                        if let Ok(ptr) = ctx.builder.build_struct_gep(
                            tuple_type,
                            heap_ptr,
                            i as u32,
                            "field_ptr",
                        ) {
                            ctx.builder.build_store(ptr, val).ok();
                        }
                    }
                }

                ctx.set_temp(&resolve(*dest), heap_ptr.into());
                Some(heap_ptr.into())
            }

            MirInstrKind::TupleGet {
                dest,
                tuple,
                index,
                tuple_type,
            } => {
                let dest_str = resolve(*dest);
                if let Some(tup) = operand_to_value(ctx, tuple) {
                    let tup: inkwell::values::BasicValueEnum = tup;
                    if tup.is_pointer_value() {
                        let ptr = tup.into_pointer_value();

                        // Build the tuple type from registry if we have the type info
                        // First, extract element TypeIds to avoid borrowing issues
                        let elem_type_ids: Option<Vec<doo_core::types::TypeId>> =
                            if let Some(type_id) = tuple_type {
                                if let Some(type_info) = ctx.type_registry.get(*type_id) {
                                    if let TypeKind::Tuple { elements } = &type_info.kind {
                                        Some(elements.clone())
                                    } else {
                                        None
                                    }
                                } else {
                                    None
                                }
                            } else {
                                None
                            };

                        let (tuple_ty, elem_type) = if let Some(elem_ids) = elem_type_ids {
                            // Build LLVM types for all elements
                            let element_types: Vec<inkwell::types::BasicTypeEnum> =
                                elem_ids.iter().map(|tid| ctx.get_llvm_type(*tid)).collect();
                            let tuple_struct = ctx.context.struct_type(&element_types, false);
                            let elem_llvm = ctx.get_llvm_type(elem_ids[*index]);
                            (tuple_struct, elem_llvm)
                        } else {
                            let dest_type_id = ctx.get_variable_type(&dest_str);
                            let elem_llvm = match dest_type_id {
                                Some(tid) => ctx.get_llvm_type(tid),
                                None => ctx.i64_type().into(),
                            };
                            let num_elements = (*index + 1).max(2);
                            let element_types: Vec<inkwell::types::BasicTypeEnum> = (0
                                ..num_elements)
                                .map(|i| {
                                    if i == *index {
                                        elem_llvm
                                    } else {
                                        ctx.ptr_type().into()
                                    }
                                })
                                .collect();
                            let tuple_struct = ctx.context.struct_type(&element_types, false);
                            (tuple_struct, elem_llvm)
                        };

                        if let Ok(field_ptr) = unsafe {
                            ctx.builder.build_gep(
                                tuple_ty,
                                ptr,
                                &[
                                    ctx.context.i32_type().const_zero(),
                                    ctx.context.i32_type().const_int(*index as u64, false),
                                ],
                                "field",
                            )
                        } {
                            if let Ok(val) = ctx.builder.build_load(elem_type, field_ptr, &dest_str)
                            {
                                ctx.set_temp(&dest_str, val);

                                if let Some(tid) = ctx.get_variable_type(&dest_str) {
                                    if let Some(kind) = ctx.get_type_kind(tid) {
                                        match kind {
                                            TypeKind::Struct { def } => {
                                                ctx.set_temp_struct_type(
                                                    &dest_str,
                                                    def.name.resolve(),
                                                );
                                            }
                                            TypeKind::TypeRef { name: ref_name } => {
                                                if let Some(resolved_tid) =
                                                    ctx.type_registry.lookup(ref_name.resolve())
                                                {
                                                    if let Some(TypeKind::Struct { def }) =
                                                        ctx.get_type_kind(resolved_tid)
                                                    {
                                                        ctx.set_temp_struct_type(
                                                            &dest_str,
                                                            def.name.resolve(),
                                                        );
                                                    }
                                                }
                                            }
                                            TypeKind::Optional { inner } => {
                                                if let Some(inner_kind) = ctx.get_type_kind(inner) {
                                                    match inner_kind {
                                                        TypeKind::Struct { def } => {
                                                            ctx.set_temp_struct_type(
                                                                &dest_str,
                                                                def.name.resolve(),
                                                            );
                                                        }
                                                        TypeKind::TypeRef { name: ref_name } => {
                                                            if let Some(resolved_tid) = ctx
                                                                .type_registry
                                                                .lookup(ref_name.resolve())
                                                            {
                                                                if let Some(TypeKind::Struct {
                                                                    def,
                                                                }) =
                                                                    ctx.get_type_kind(resolved_tid)
                                                                {
                                                                    ctx.set_temp_struct_type(
                                                                        &dest_str,
                                                                        def.name.resolve(),
                                                                    );
                                                                }
                                                            }
                                                        }
                                                        _ => {}
                                                    }
                                                }
                                            }
                                            _ => {}
                                        }
                                    }
                                }

                                return Some(val);
                            }
                        }
                    }
                }
                None
            }

            MirInstrKind::StructCreate {
                dest,
                struct_name,
                fields,
            } => {
                // Named struct: normal struct creation path
                // Collect field names in order for metadata
                let dest_str = resolve(*dest);
                let sname = resolve(*struct_name);
                let field_names: Vec<String> =
                    fields.iter().map(|(name, _)| resolve(*name)).collect();

                // Register struct metadata for field lookups (in declaration order)
                ctx.register_struct_metadata(&sname, field_names);
                // Bridge the MIR-side type to codegen's variable table:
                // downstream ownership glue (the coalesce fallback
                // drop) reads temp types through get_variable_type.
                if let Some(tid) = ctx.type_registry.lookup(&sname) {
                    ctx.set_variable_type(&dest_str, tid);
                }

                // Build LLVM struct type with correct field types from type registry.
                // P06 field reordering is handled inside get_struct_type() — all callers
                // pass logical (declaration) order and the type cache sorts by alignment.
                let field_types: Vec<inkwell::types::BasicTypeEnum> =
                    if let Some(field_type_ids) = ctx.get_struct_field_types(&sname) {
                        field_type_ids
                            .iter()
                            .map(|type_id| ctx.get_llvm_type(*type_id))
                            .collect()
                    } else {
                        fields.iter().map(|_| ctx.i64_type().into()).collect()
                    };
                let struct_type = ctx.get_struct_type(&sname, &field_types);

                // Build the aggregate value directly — no allocation yet.
                // Field values are assembled in declaration order using
                // P06-remapped physical indices so the literal and
                // get_struct_type's layout always agree.
                let field_type_ids = ctx.get_struct_field_types(&sname).unwrap_or_default();
                let mut struct_val = struct_type.get_undef();
                for (logical_i, (_, value)) in fields.iter().enumerate() {
                    let physical_i = ctx.physical_field_index(&sname, logical_i) as u32;
                    let field_ty_id = field_type_ids.get(logical_i).copied();
                    if let Some(val) = operand_to_value(ctx, value) {
                        // Struct-typed fields store a BOXED copy: the
                        // field's lifetime is the struct's (it can
                        // outlive the frame the value came from), and
                        // the owning drop path frees the box. Scalar
                        // fields store inline as before. Str fields
                        // store an OWNED CLONE — every string held by
                        // a struct is heap-owned and freed by the
                        // struct's drop (uniform field ownership).
                        let stored = match field_ty_id
                            .and_then(|t| ctx.get_type_kind(t))
                        {
                            Some(TypeKind::Str) if val.is_pointer_value() => {
                                super::memory::clone_string(
                                    ctx,
                                    val.into_pointer_value(),
                                )
                                .map(|p| p.into())
                                .unwrap_or(val)
                            }
                            _ => box_struct_field_value(ctx, val, field_ty_id),
                        };
                        if let Ok(s) =
                            ctx.builder
                                .build_insert_value(struct_val, stored, physical_i, "sf")
                        {
                            struct_val = s.into_struct_value();
                        }
                    }
                }

                // The struct's SLOT: a stack alloca in the entry block.
                // Struct values travel as slot pointers (the value ABI);
                // the bytes live here — never on the heap. After LLVM's
                // SROA + inlining, non-escaping slots are promoted to
                // SSA registers — Rust's codegen for aggregates.
                let Some(struct_ptr) = ctx.alloca_in_entry_block(struct_type, &dest_str) else {
                    return None;
                };
                let stored_val: BasicValueEnum<'ctx> = struct_val.into();
                ctx.builder.build_store(struct_ptr, stored_val).ok();

                // Track that this dest variable holds a struct of this type
                ctx.set_temp_struct_type(&dest_str, &sname);
                ctx.set_temp(&dest_str, struct_ptr.into());
                Some(struct_ptr.into())
            }

            MirInstrKind::FieldGet {
                dest,
                object,
                field,
            } => {
                let dest_str = resolve(*dest);
                let field_str = resolve(*field);
                let debug = std::env::var(doo_core::constants::env_vars::DOO_DEBUG).is_ok();
                if debug {
                    let blk = ctx
                        .builder
                        .get_insert_block()
                        .map(|b| b.get_name().to_string_lossy().to_string());
                }
                if let Some(obj_ptr) = operand_to_value(ctx, object) {
                    if obj_ptr.is_pointer_value() {
                        let ptr = obj_ptr.into_pointer_value();

                        let var_name = Self::get_operand_name(object);
                        // Save a copy for later use (var_name is consumed by and_then below)
                        let var_name_for_clone = var_name.clone();
                        let struct_name = var_name.and_then(|name| {
                            if let Some(st) = ctx.get_temp_struct_type(&name).cloned() {
                                return Some(st);
                            }
                            if let Some(type_id) = ctx.get_variable_type(&name) {
                                if let Some(kind) = ctx.get_type_kind(type_id) {
                                    match kind {
                                        TypeKind::Struct { def } => {
                                            return Some(def.name.resolve().to_string())
                                        }
                                        TypeKind::TypeRef { name: ref_name } => {
                                            if let Some(resolved_tid) =
                                                ctx.type_registry.lookup(ref_name.resolve())
                                            {
                                                if let Some(TypeKind::Struct { def }) =
                                                    ctx.get_type_kind(resolved_tid)
                                                {
                                                    return Some(def.name.resolve().to_string());
                                                }
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            // Static globals store their TypeId at registration time but are
                            // never written to variable_types or temp_struct_types.  Without
                            // this fallback, FieldGet on a static (e.g. `DB.Connected`) cannot
                            // resolve the struct layout, emits nothing, and the branch
                            // condition stays unset — causing the "ensure terminators" pass to
                            // insert `ret i32 0` immediately after the static assignment.
                            let type_id_opt =
                                ctx.static_globals.get(name.as_str()).copied().or_else(|| {
                                    let lowered = name.to_lowercase();
                                    ctx.static_globals
                                        .iter()
                                        .find(|(k, _)| k.to_lowercase() == lowered)
                                        .map(|(_, &v)| v)
                                });
                            if let Some(type_id) = type_id_opt {
                                if let Some(kind) = ctx.get_type_kind(type_id) {
                                    match kind {
                                        TypeKind::Struct { def } => {
                                            return Some(def.name.resolve().to_string());
                                        }
                                        TypeKind::TypeRef { name: ref_name } => {
                                            if let Some(resolved_tid) =
                                                ctx.type_registry.lookup(ref_name.resolve())
                                            {
                                                if let Some(TypeKind::Struct { def }) =
                                                    ctx.get_type_kind(resolved_tid)
                                                {
                                                    return Some(def.name.resolve().to_string());
                                                }
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            None
                        });

                        if debug {
                            if struct_name.is_none() {
                            } else {
                            }
                        }

                        if let Some(struct_name) = struct_name {
                            let field_index = ctx
                                .get_field_index(&struct_name, &field_str)
                                .unwrap_or_else(|| field_str.parse::<u32>().unwrap_or(0));
                            if debug {}

                            if let Some(struct_type) = ctx.get_or_build_struct_type(&struct_name) {
                                // Use non-inbounds GEP to avoid UB when ptr comes from
                                // a clone PHI that may be null. build_struct_gep always
                                // emits inbounds which lets LLVM O3 exploit the UB.
                                if let Ok(field_ptr) = unsafe {
                                    ctx.builder.build_gep(
                                        struct_type,
                                        ptr,
                                        &[
                                            ctx.context.i32_type().const_zero(),
                                            ctx.context
                                                .i32_type()
                                                .const_int(field_index as u64, false),
                                        ],
                                        "field_ptr",
                                    )
                                } {
                                    let field_type_id =
                                        ctx.get_struct_field_type(&struct_name, &field_str);

                                    let nested_struct_name = field_type_id.and_then(|tid| {
                                        if let Some(name) = ctx.get_struct_name_from_type_id(tid) {
                                            return Some(name);
                                        }
                                        if let Some(TypeKind::TypeRef { name: ref_name }) =
                                            ctx.get_type_kind(tid)
                                        {
                                            if let Some(resolved_tid) =
                                                ctx.type_registry.lookup(ref_name.resolve())
                                            {
                                                return ctx
                                                    .get_struct_name_from_type_id(resolved_tid);
                                            }
                                        }
                                        None
                                    });

                                    let load_type: inkwell::types::BasicTypeEnum =
                                        match field_type_id {
                                            Some(t) if t == builtin::STR => ctx.ptr_type().into(),
                                            Some(t) if t == builtin::FLOAT => ctx.f64_type().into(),
                                            Some(t) if t == builtin::BOOL => ctx.bool_type().into(),
                                            Some(t)
                                                if ctx
                                                    .get_struct_name_from_type_id(t)
                                                    .is_some() =>
                                            {
                                                ctx.ptr_type().into()
                                            }
                                            Some(t)
                                                if matches!(
                                                    ctx.get_type_kind(t),
                                                    Some(TypeKind::TypeRef { .. })
                                                ) && nested_struct_name.is_some() =>
                                            {
                                                ctx.ptr_type().into()
                                            }
                                            Some(t)
                                                if matches!(
                                                    ctx.get_type_kind(t),
                                                    Some(TypeKind::Enum { .. })
                                                ) =>
                                            {
                                                ctx.get_llvm_type(t)
                                            }
                                            Some(t)
                                                if matches!(
                                                    ctx.get_type_kind(t),
                                                    Some(TypeKind::Array { .. })
                                                ) =>
                                            {
                                                ctx.ptr_type().into()
                                            }
                                            Some(t)
                                                if matches!(
                                                    ctx.get_type_kind(t),
                                                    Some(TypeKind::Map { .. })
                                                ) =>
                                            {
                                                ctx.ptr_type().into()
                                            }
                                            _ => ctx.i64_type().into(),
                                        };

                                    if let Ok(val) =
                                        ctx.builder.build_load(load_type, field_ptr, &dest_str)
                                    {
                                        // CRITICAL: Deep-clone non-Copy fields (arrays, structs)
                                        // extracted from local variables. Without this, the field
                                        // value is a pointer into the struct's memory. When the
                                        // struct is dropped, the field data is freed and anyone
                                        // holding the pointer gets a use-after-free crash.
                                        // This is the root cause of crashes on schema save
                                        // (e.g., `let schemas = body.Schemas` where body is
                                        // later dropped, freeing the Schemas array).
                                        let val = if val.is_pointer_value() {
                                            let is_local =
                                                var_name_for_clone.as_ref().map_or(false, |n| {
                                                    // Check if the source is a named local variable
                                                    // (not a temp like _t0, _t1, or internal __var)
                                                    !n.starts_with("_t")
                                                        && !n.starts_with("__")
                                                        && !n.starts_with('%')
                                                        && ctx.get_value(n).is_some()
                                                });
                                            if is_local {
                                                if let Some(ft_id) = field_type_id {
                                                    let kind = ctx.get_type_kind(ft_id);
                                                    match kind {
                                                        Some(TypeKind::Array { element }) => {
                                                            super::memory::clone_array(
                                                                ctx,
                                                                val.into_pointer_value(),
                                                                element,
                                                            )
                                                            .map(|p| p.into())
                                                            .unwrap_or(val)
                                                        }
                                                        Some(TypeKind::Struct { def }) => {
                                                            let struct_name =
                                                                def.name.resolve().to_string();
                                                            let field_pairs: Vec<_> = def
                                                                .fields
                                                                .iter()
                                                                .map(|f| {
                                                                    (
                                                                        f.name
                                                                            .resolve()
                                                                            .to_string(),
                                                                        f.type_id,
                                                                    )
                                                                })
                                                                .collect();
                                                            super::memory::clone_struct(
                                                                ctx,
                                                                val.into_pointer_value(),
                                                                &struct_name,
                                                                &field_pairs,
                                                            )
                                                            .map(|p| p.into())
                                                            .unwrap_or(val)
                                                        }
                                                        _ => val,
                                                    }
                                                } else {
                                                    val
                                                }
                                            } else {
                                                val
                                            }
                                        } else {
                                            val
                                        };

                                        ctx.set_temp(&dest_str, val);

                                        if let Some(nested_name) = nested_struct_name {
                                            if debug {}
                                            ctx.set_temp_struct_type(&dest_str, &nested_name);
                                        }

                                        // CRITICAL: Propagate field_type_id to variable_type.
                                        // Without this, Clone instructions that use this temp
                                        // as source will get None from get_variable_type() and
                                        // fall back to clone_string, causing strlen on binary
                                        // array data → garbage allocation → crash.
                                        if let Some(ft_id) = field_type_id {
                                            ctx.set_variable_type(&dest_str, ft_id);
                                        }

                                        return Some(val);
                                    }
                                }
                            }
                        } else {
                            let idx = field_str.parse::<u32>().unwrap_or(0);
                            if let Some(struct_type) = ctx.lookup_struct_type("_default") {
                                if let Ok(field_ptr) = unsafe {
                                    ctx.builder.build_gep(
                                        struct_type,
                                        ptr,
                                        &[
                                            ctx.context.i32_type().const_zero(),
                                            ctx.context.i32_type().const_int(idx as u64, false),
                                        ],
                                        "field_ptr",
                                    )
                                } {
                                    if let Ok(val) =
                                        ctx.builder.build_load(ctx.i64_type(), field_ptr, &dest_str)
                                    {
                                        ctx.set_temp(&dest_str, val);
                                        return Some(val);
                                    }
                                }
                            }
                        }
                    }
                }
                None
            }

            MirInstrKind::FieldSet {
                object,
                field,
                value,
            } => {
                let field_str = resolve(*field);
                if let (Some(obj_val), Some(val)) =
                    (operand_to_value(ctx, object), operand_to_value(ctx, value))
                {
                    // The object may arrive as a ptr (from a ptr alloca)
                    // or as an i64 (from an i64 alloca or Borrow temp) —
                    // both carry the same struct pointer in the pointer-world
                    // ABI. Handle both.
                    let ptr = if obj_val.is_pointer_value() {
                        obj_val.into_pointer_value()
                    } else if obj_val.is_int_value() {
                        match ctx.builder.build_int_to_ptr(
                            obj_val.into_int_value(),
                            ctx.ptr_type(),
                            "fieldset_i2p",
                        ) {
                            Ok(p) => p,
                            Err(_) => return None,
                        }
                    } else {
                        return None;
                    };

                    // Resolve the struct name through ALL sources —
                    // the SAME resolution FieldGet uses.
                    let struct_name = Self::get_operand_name(object).and_then(|var_name| {
                        // Source 1: temp_struct_types
                        if let Some(st) = ctx.get_temp_struct_type(&var_name).cloned() {
                            return Some(st);
                        }
                        // Source 2: variable_types → TypeKind → Struct
                        if let Some(type_id) = ctx.get_variable_type(&var_name) {
                            if let Some(kind) = ctx.get_type_kind(type_id) {
                                match kind {
                                    TypeKind::Struct { def } => {
                                        return Some(def.name.resolve().to_string());
                                    }
                                    TypeKind::TypeRef { name: ref_name } => {
                                        if let Some(resolved_tid) =
                                            ctx.type_registry.lookup(ref_name.resolve())
                                        {
                                            if let Some(TypeKind::Struct { def }) =
                                                ctx.get_type_kind(resolved_tid)
                                            {
                                                return Some(def.name.resolve().to_string());
                                            }
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                        // Source 3: borrow origin (for Borrow temps)
                        if let Some(origin) = ctx.get_borrow_origin(&var_name) {
                            if let Some(st) = ctx.get_temp_struct_type(origin).cloned() {
                                return Some(st);
                            }
                            if let Some(type_id) = ctx.get_variable_type(origin) {
                                if let Some(kind) = ctx.get_type_kind(type_id) {
                                    if let TypeKind::Struct { def } = kind {
                                        return Some(def.name.resolve().to_string());
                                    }
                                }
                            }
                        }
                        None
                    });

                    if let Some(struct_name) = struct_name {
                        let field_index = ctx
                            .get_field_index(&struct_name, &field_str)
                            .unwrap_or_else(|| field_str.parse::<u32>().unwrap_or(0));

                        if let Some(struct_type) = ctx.get_or_build_struct_type(&struct_name) {
                            if let Ok(field_ptr) = unsafe {
                                ctx.builder.build_gep(
                                    struct_type,
                                    ptr,
                                    &[
                                        ctx.context.i32_type().const_zero(),
                                        ctx.context.i32_type().const_int(field_index as u64, false),
                                    ],
                                    "fieldset_ptr",
                                )
                            } {
                                // Owned fields store OWNED values, with
                                // the SAME ownership rules as struct
                                // literals: a Str field stores a fresh
                                // clone; a Map/Set/Array/struct field
                                // stores a boxed deep clone
                                // (box_struct_field_value — the field's
                                // lifetime is the struct's, and the box
                                // owns bytes that survive this frame);
                                // POD fields store bitwise as before.
                                let field_tid = ctx
                                    .get_struct_field_types(&struct_name)
                                    .and_then(|fs| {
                                        fs.get(field_index as usize).copied()
                                    });
                                let field_kind = field_tid
                                    .and_then(|t| ctx.get_type_kind(t));
                                // Owned fields store OWNED values, with
                                // the SAME ownership rules as struct
                                // literals: a Str field stores a fresh
                                // clone; a Map/Set/Array/struct field
                                // stores a boxed deep clone
                                // (box_struct_field_value — the field's
                                // lifetime is the struct's, and the box
                                // owns bytes that survive this frame);
                                // POD fields store bitwise as before.
                                let field_tid = ctx
                                    .get_struct_field_types(&struct_name)
                                    .and_then(|fs| {
                                        fs.get(field_index as usize).copied()
                                    });
                                let field_kind = field_tid
                                    .and_then(|t| ctx.get_type_kind(t));
                                // Compute the NEW owned value FIRST
                                // (deep clone) — then release the OLD
                                // field value (contents + box), then
                                // store. Structs are fully initialized
                                // at creation so there is always an old
                                // value; taken (zeroed) slots drop as
                                // no-ops (std drops null-guard,
                                // free(NULL) is a no-op). Clone-before-
                                // drop keeps `obj.m = obj.m` safe.
                                let stored = match &field_kind {
                                    Some(TypeKind::Str) if val.is_pointer_value() => {
                                        super::memory::clone_string(
                                            ctx,
                                            val.into_pointer_value(),
                                        )
                                        .map(|p| p.into())
                                        .unwrap_or(val)
                                    }
                                    Some(TypeKind::Struct { .. })
                                    | Some(TypeKind::Map { .. })
                                    | Some(TypeKind::Set { .. })
                                    | Some(TypeKind::Array { .. }) => {
                                        box_struct_field_value(ctx, val, field_tid)
                                    }
                                    _ => val,
                                };
                                if let Some(old_kind) = &field_kind {
                                    if let Ok(old_val) = ctx.builder.build_load(
                                        ctx.ptr_type(),
                                        field_ptr,
                                        "fieldset_old",
                                    ) {
                                        let old_ptr = if old_val.is_pointer_value() {
                                            Some(old_val.into_pointer_value())
                                        } else if old_val.is_int_value() {
                                            ctx.builder.build_int_to_ptr(
                                                old_val.into_int_value(),
                                                ctx.ptr_type(),
                                                "fieldset_old_i2p",
                                            ).ok()
                                        } else {
                                            None
                                        };
                                        if let Some(old) = old_ptr {
                                            match old_kind {
                                                TypeKind::Str => {
                                                    super::memory::drop_pointer(ctx, old);
                                                }
                                                TypeKind::Map { key, value } => {
                                                    super::memory::drop_map(
                                                        ctx, old, *key, *value,
                                                    );
                                                    super::memory::drop_pointer(ctx, old);
                                                }
                                                TypeKind::Set { element } => {
                                                    super::memory::drop_std_set_at(
                                                        ctx, old, *element,
                                                    );
                                                    super::memory::drop_pointer(ctx, old);
                                                }
                                                TypeKind::Array { element } => {
                                                    super::memory::drop_std_array_at(
                                                        ctx, old, *element,
                                                    );
                                                    super::memory::drop_pointer(ctx, old);
                                                }
                                                TypeKind::Struct { def } => {
                                                    let std_array_elem = field_tid
                                                        .and_then(|ftid| {
                                                            ctx.type_registry
                                                                .struct_type_args(ftid)
                                                                .and_then(
                                                                    |(origin, args)| {
                                                                        if origin == doo_core::constants::STD_ARRAY_TYPE {
                                                                            args.first().copied()
                                                                        } else {
                                                                            None
                                                                        }
                                                                    },
                                                                )
                                                        });
                                                    if let Some(elem) = std_array_elem {
                                                        super::memory::drop_std_array_at(
                                                            ctx, old, elem,
                                                        );
                                                        super::memory::drop_pointer(ctx, old);
                                                    } else {
                                                        let nname =
                                                            def.name.resolve().to_string();
                                                        let npairs: Vec<_> = def
                                                            .fields
                                                            .iter()
                                                            .map(|f| {
                                                                (
                                                                    f.name
                                                                        .resolve()
                                                                        .to_string(),
                                                                    f.type_id,
                                                                )
                                                            })
                                                            .collect();
                                                        super::memory::drop_struct_box(
                                                            ctx,
                                                            old,
                                                            field_tid,
                                                            &nname,
                                                            &npairs,
                                                        );
                                                    }
                                                }
                                                _ => {}
                                            }
                                        }
                                    }
                                }
                                ctx.builder.build_store(field_ptr, stored).ok();
                            }
                        }
                    }
                }
                None
            }

            _ => None,
        }
    }
}


/// Convert an operand to the Option payload's canonical LLVM shape.
/// Ptr.Read yields memory representations (Bool as i8); the pair
/// stores the value representation (Bool as i1), the shape every
/// consumer (coalesce, drop, print) loads.

/// A struct/collection Option payload arrives as a pointer to a stack
/// slot inside the producing function; once the pair escapes (a return
/// value, a long-lived binding), that slot is dead. Copy the value
/// into a heap box and store the box pointer — Str payloads are heap
/// pointers already and scalars are inline, so only aggregates box.
fn box_escaping_payload<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    val: BasicValueEnum<'ctx>,
    inner_type: Option<doo_core::types::TypeId>,
) -> BasicValueEnum<'ctx> {
    use doo_core::types::TypeKind;
    let Some(tid) = inner_type else {
        return val;
    };
    let boxed_kind = matches!(
        ctx.get_type_kind(tid),
        Some(TypeKind::Struct { .. })
            | Some(TypeKind::Array { .. })
            | Some(TypeKind::Map { .. })
            | Some(TypeKind::Set { .. })
    );
    if !boxed_kind || !val.is_pointer_value() {
        return val;
    }
    let mem_ty = ctx.get_llvm_memory_type(tid);
    let size: Option<inkwell::values::IntValue<'ctx>> = match &mem_ty {
        inkwell::types::BasicTypeEnum::StructType(st) => st.size_of(),
        inkwell::types::BasicTypeEnum::ArrayType(at) => at.size_of(),
        inkwell::types::BasicTypeEnum::IntType(it) => Some(it.size_of()),
        inkwell::types::BasicTypeEnum::FloatType(_) => Some(ctx.context.i64_type().size_of()),
        inkwell::types::BasicTypeEnum::PointerType(pt) => Some(pt.size_of()),
        inkwell::types::BasicTypeEnum::VectorType(vt) => vt.size_of(),
        _ => None,
    };
    let Some(size) = size else {
        return val;
    };
    let malloc_fn = ctx
        .module
        .get_function(doo_core::constants::ffi_names::MALLOC)
        .unwrap_or_else(|| {
            let ptr_ty = ctx.ptr_type();
            let i64_ty = ctx.i64_type();
            let fn_ty = ptr_ty.fn_type(&[i64_ty.into()], false);
            ctx.module
                .add_function(doo_core::constants::ffi_names::MALLOC, fn_ty, None)
        });
    let Ok(boxed) = ctx
        .builder
        .build_call(malloc_fn, &[size.into()], "opt_payload_box")
    else {
        return val;
    };
    let Some(boxed) = boxed.try_as_basic_value().basic() else {
        return val;
    };
    // Copy the slot's aggregate into the box.
    let src_slot = val.into_pointer_value();
    let Ok(loaded) = ctx.builder.build_load(mem_ty, src_slot, "opt_box_src") else {
        return val;
    };
    if ctx.builder.build_store(boxed.into_pointer_value(), loaded).is_err() {
        return val;
    }
    boxed
}

fn coerce_payload<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    val: BasicValueEnum<'ctx>,
    payload_ty: inkwell::types::BasicTypeEnum<'ctx>,
) -> BasicValueEnum<'ctx> {
    use inkwell::IntPredicate;
    if val.get_type() == payload_ty {
        return val;
    }
    match (&payload_ty, &val) {
        (inkwell::types::BasicTypeEnum::IntType(pt), v) if v.is_int_value() => {
            let iv = v.into_int_value();
            if pt.get_bit_width() == 1 {
                // Any nonzero word is true.
                let zero = iv.get_type().const_zero();
                if let Ok(b) = ctx.builder.build_int_compare(IntPredicate::NE, iv, zero, "to_bool") {
                    return b.into();
                }
            } else if iv.get_type().get_bit_width() < pt.get_bit_width() {
                if let Ok(e) = ctx.builder.build_int_z_extend(iv, *pt, "to_wide") {
                    return e.into();
                }
            } else if let Ok(t) = ctx.builder.build_int_truncate(iv, *pt, "to_narrow") {
                return t.into();
            }
            val
        }
        (inkwell::types::BasicTypeEnum::IntType(pt), v) if v.is_pointer_value() => {
            // A raw word arrived as a pointer (e.g. Str behind an Int
            // payload view): recover the integer form.
            let it = *pt;
            if let Ok(p) = ctx.builder.build_ptr_to_int(v.into_pointer_value(), it, "ptr_word") {
                return p.into();
            }
            val
        }
        (inkwell::types::BasicTypeEnum::PointerType(_), v) if v.is_int_value() => {
            let ptr_ty = ctx.ptr_type();
            if let Ok(p) = ctx.builder.build_int_to_ptr(v.into_int_value(), ptr_ty, "word_ptr") {
                return p.into();
            }
            val
        }
        _ => val,
    }
}
