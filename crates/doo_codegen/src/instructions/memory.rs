//! Memory Instruction Handler
//!
//! Handles: Move, Copy, Clone, Assign, Drop, Borrow

use doo_core::constants::ffi_names;
use doo_core::types::TypeKind;
use doo_mir::sym::resolve;
use doo_mir::{MirInstr, MirInstrKind, MirOperand};
use inkwell::values::BasicValueEnum;

use super::InstructionHandler;
use crate::context::CodegenContext;
use crate::utils::operand_to_value;
use inkwell::types::BasicType;

/// Memory instruction handler.
pub struct MemoryHandler;

impl<'ctx> InstructionHandler<'ctx> for MemoryHandler {
    fn handles(&self, instr: &MirInstr) -> bool {
        matches!(
            instr.kind,
            MirInstrKind::Move { .. }
                | MirInstrKind::Copy { .. }
                | MirInstrKind::Clone { .. }
                | MirInstrKind::Assign { .. }
                | MirInstrKind::AssignInPlace { .. }
                | MirInstrKind::Drop { .. }
                | MirInstrKind::Borrow { .. }
        )
    }

    fn emit(
        &self,
        ctx: &mut CodegenContext<'ctx>,
        instr: &MirInstr,
    ) -> Option<BasicValueEnum<'ctx>> {
        match &instr.kind {
            MirInstrKind::Move { dest, src } => {
                // Move is a simple copy at LLVM level (ownership is compile-time)
                let val = operand_to_value(ctx, src)?;
                let dest_str = resolve(*dest);
                // Propagate struct type association if present
                if let Some(src_name) = get_operand_name(src) {
                    // First try temp_struct_type
                    let struct_name = ctx.get_temp_struct_type(&src_name).cloned().or_else(|| {
                        // Fallback: try variable_type -> TypeKind::Struct
                        ctx.get_variable_type(&src_name)
                            .and_then(|tid| ctx.get_struct_name_from_type_id(tid))
                    });
                    if let Some(name) = struct_name {
                        ctx.set_temp_struct_type(&dest_str, &name);
                    }
                    // Propagate variable type from source to dest
                    if let Some(src_type) = ctx.get_variable_type(&src_name) {
                        ctx.set_variable_type(&dest_str, src_type);
                    }
                    // Propagate array element types from temp to local for map/filter/slice results
                    // Critical for correct printing of float/int arrays returned from lambda methods
                    if let Some(&elem_type) = ctx.array_element_types.get(&src_name) {
                        ctx.array_element_types.insert(dest_str.clone(), elem_type);
                    }
                }
                ctx.set_local(dest_str, val);
                Some(val)
            }
            MirInstrKind::Copy { dest, src } => {
                // Copy is also a simple copy at LLVM level
                let val = operand_to_value(ctx, src)?;
                let dest_str = resolve(*dest);
                // Propagate struct type association if present
                if let Some(src_name) = get_operand_name(src) {
                    // First try temp_struct_type (most specific)
                    let struct_name = ctx.get_temp_struct_type(&src_name).cloned().or_else(|| {
                        // Fallback: try inferring from variable_type
                        ctx.get_variable_type(&src_name)
                            .and_then(|tid| ctx.get_struct_name_from_type_id(tid))
                    });
                    if let Some(name) = struct_name {
                        ctx.set_temp_struct_type(&dest_str, &name);
                    }
                    // Propagate variable type from source to dest
                    if let Some(src_type) = ctx.get_variable_type(&src_name) {
                        ctx.set_variable_type(&dest_str, src_type);
                    }
                    // Propagate array element types from temp to local for map/filter/slice results
                    // Critical for correct printing of float/int arrays returned from lambda methods
                    if let Some(&elem_type) = ctx.array_element_types.get(&src_name) {
                        ctx.array_element_types.insert(dest_str.clone(), elem_type);
                    }
                }
                ctx.set_local(dest_str, val);
                Some(val)
            }
            MirInstrKind::Clone { dest, src } => {
                let dest_str = resolve(*dest);

                // Ownership-analysis Clone (src is a Local variable):
                // pass the pointer through as a reference. The callee
                // receives the same pointer — mutations reach the
                // original struct. Part III §4: "Clone is never part
                // of inference." The ownership analysis falling back to
                // Clone should have been Borrow.
                if let MirOperand::Local(_) = src {
                    let val = operand_to_value(ctx, src)?;
                    if val.is_pointer_value() {
                        if let Some(src_name) = get_operand_name(src) {
                            let struct_name =
                                ctx.get_temp_struct_type(&src_name).cloned().or_else(|| {
                                    ctx.get_variable_type(&src_name)
                                        .and_then(|tid| ctx.get_struct_name_from_type_id(tid))
                                });
                            if let Some(name) = struct_name {
                                ctx.set_temp_struct_type(&dest_str, &name);
                            }
                            if let Some(src_type) = ctx.get_variable_type(&src_name) {
                                ctx.set_variable_type(&dest_str, src_type);
                            }
                        }
                        ctx.set_local(dest_str, val);
                        return Some(val);
                    }
                }

                // Deep clone for field extraction / explicit clone
                emit_deep_clone(ctx, &dest_str, src)
            }

            MirInstrKind::Assign { dest, value } => {
                let val = operand_to_value(ctx, value)?;
                let dest_str = resolve(*dest);

                // Compound-name assignment: "obj.field = value" — the MIR
                // represents field assignments as compound names. Write
                // through the struct pointer so the mutation reaches the
                // heap-allocated struct. This is the direct handler —
                // no intermediate layers.
                if dest_str.contains('.') {
                    if dest_str.matches('.').count() >= 2 {
                        // A nested leaf (`other.m.len`): set_local walks
                        // the intermediate boxes and stores in place.
                        // Splitting at the first dot alone resolved the
                        // rest as "no such field" and fell back to index
                        // 0 — overwriting a different field.
                        ctx.set_local(dest_str, val);
                        return Some(val);
                    }
                    if let Some((obj_name, field_name)) = dest_str.split_once('.') {
                        let obj_name = obj_name.to_string();
                        let field_name = field_name.to_string();

                        let struct_name =
                            ctx.get_temp_struct_type(&obj_name).cloned().or_else(|| {
                                ctx.get_variable_type(&obj_name).and_then(|tid| {
                                    ctx.get_type_kind(tid).and_then(|kind| {
                                        if let TypeKind::Struct { def } = kind {
                                            Some(def.name.resolve().to_string())
                                        } else {
                                            None
                                        }
                                    })
                                })
                            });

                        if let Some(sn) = struct_name {
                            let field_idx = ctx
                                .get_field_index(&sn, &field_name)
                                .unwrap_or_else(|| field_name.parse::<u32>().unwrap_or(0));

                            if let Some(st) = ctx.get_or_build_struct_type(&sn) {
                                if let Some(obj_val) = ctx.get_value(&obj_name) {
                                    let ptr = if obj_val.is_pointer_value() {
                                        Some(obj_val.into_pointer_value())
                                    } else if obj_val.is_int_value() {
                                        ctx.builder
                                            .build_int_to_ptr(
                                                obj_val.into_int_value(),
                                                ctx.ptr_type(),
                                                "assign_field_i2p",
                                            )
                                            .ok()
                                    } else {
                                        None
                                    };

                                    if let Some(ptr) = ptr {
                                        if let Ok(field_ptr) = unsafe {
                                            ctx.builder.build_gep(
                                                st,
                                                ptr,
                                                &[
                                                    ctx.context.i32_type().const_zero(),
                                                    ctx.context
                                                        .i32_type()
                                                        .const_int(field_idx as u64, false),
                                                ],
                                                "assign_field_ptr",
                                            )
                                        } {
                                            ctx.builder.build_store(field_ptr, val).ok();
                                            return Some(val);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                // Check if assigning to a static global — directly write to OnceLock global
                if ctx.static_globals.contains_key(&dest_str) {
                    // Direct store to the OnceLock { i1 flag, ptr value } global
                    if let Some(once_lock) = ctx.module.get_global(&dest_str) {
                        let once_lock_ptr = once_lock.as_pointer_value();
                        let once_lock_type = ctx.context.struct_type(
                            &[
                                ctx.context.bool_type().into(),
                                ctx.context
                                    .ptr_type(inkwell::AddressSpace::default())
                                    .into(),
                            ],
                            false,
                        );
                        // GEP to field 1 (ptr) and store the value
                        if let Ok(ptr_field) = ctx.builder.build_struct_gep(
                            once_lock_type,
                            once_lock_ptr,
                            1,
                            "static_ptr_field",
                        ) {
                            let ptr_val = if val.is_pointer_value() {
                                val.into_pointer_value()
                            } else if val.is_int_value() {
                                ctx.builder
                                    .build_int_to_ptr(
                                        val.into_int_value(),
                                        ctx.context.ptr_type(inkwell::AddressSpace::default()),
                                        "int_to_ptr",
                                    )
                                    .ok()
                                    .unwrap_or_else(|| {
                                        ctx.context
                                            .ptr_type(inkwell::AddressSpace::default())
                                            .const_null()
                                    })
                            } else {
                                ctx.context
                                    .ptr_type(inkwell::AddressSpace::default())
                                    .const_null()
                            };
                            ctx.builder.build_store(ptr_field, ptr_val).ok();
                        }
                        // GEP to field 0 (i1 flag) and set to true
                        if let Ok(flag_field) = ctx.builder.build_struct_gep(
                            once_lock_type,
                            once_lock_ptr,
                            0,
                            "static_flag_field",
                        ) {
                            ctx.builder
                                .build_store(
                                    flag_field,
                                    ctx.context.bool_type().const_int(1, false),
                                )
                                .ok();
                        }
                    }
                    return Some(val);
                }
                // Propagate struct type association if present
                if let Some(src_name) = get_operand_name(value) {
                    // First try temp_struct_type (most specific)
                    let struct_name = ctx.get_temp_struct_type(&src_name).cloned().or_else(|| {
                        // Fallback: try inferring from variable_type
                        ctx.get_variable_type(&src_name)
                            .and_then(|tid| ctx.get_struct_name_from_type_id(tid))
                    });
                    if let Some(name) = struct_name {
                        ctx.set_temp_struct_type(&dest_str, &name);
                    }
                    // Also propagate the variable type from source to dest
                    // This ensures that when a temp with known type is assigned to a local,
                    // the local gets the correct type for subsequent Clone operations
                    if let Some(src_type) = ctx.get_variable_type(&src_name) {
                        ctx.set_variable_type(&dest_str, src_type);
                    }
                    // Propagate array element types from temp to local for map/filter/slice results
                    // Critical for correct printing of float/int arrays returned from lambda methods
                    if let Some(&elem_type) = ctx.array_element_types.get(&src_name) {
                        ctx.array_element_types.insert(dest_str.clone(), elem_type);
                    }
                }
                ctx.set_local(dest_str, val);
                Some(val)
            }
            MirInstrKind::AssignInPlace { dest, src, ty } => {
                // Whole-value reassignment, IN PLACE. Both bindings are
                // struct-like: their allocas each hold a POINTER to the
                // binding's value slot. Load both slot pointers, then
                // copy the value bytes from the source slot into the
                // destination slot. The destination binding keeps its
                // own slot (it never re-points at the source temp),
                // which is what makes loop-carried reassignment sound.
                let dest_str = resolve(*dest);
                let src_str = resolve(*src);
                let val_ty = ctx.get_llvm_memory_type(*ty);
                let slot_of = |ctx: &CodegenContext<'ctx>, name: &str| {
                    ctx.load_from_local(name).and_then(|v| {
                        if v.is_pointer_value() {
                            Some(v.into_pointer_value())
                        } else {
                            None
                        }
                    })
                };
                let dest_slot = slot_of(ctx, &dest_str);
                let src_slot = slot_of(ctx, &src_str);
                if let (Some(dest_slot), Some(src_slot)) = (dest_slot, src_slot) {
                    let val = ctx
                        .builder
                        .build_load(val_ty, src_slot, "reassign_src")
                        .ok()?;
                    ctx.builder
                        .build_store(dest_slot, val)
                        .ok()?;
                    // Keep the destination's slot pointer stable in
                    // its alloca (it already is) and cache the value.
                    return Some(val);
                }
                // Fallback: source or destination slot not materialized
                // (should not happen — the transform guarantees both
                // are Let-created locals). Fall through to nothing
                // rather than silently corrupting the binding.
                doo_core::doo_fatal!(
                    "AssignInPlace: no value slots for `{} = {}`",
                    dest_str, src_str
                );
            }

            MirInstrKind::Drop { value } => {
                // Actual cleanup based on type
                emit_drop(ctx, &resolve(*value));
                None
            }
            MirInstrKind::Borrow { dest, src, .. } => {
                // Borrow at LLVM level is just getting the value
                let src_str = resolve(*src);
                let dest_str = resolve(*dest);
                let val = ctx.get_value(&src_str)?;
                // Propagate struct type from source to borrow dest (needed for FieldGet)
                let struct_name = ctx.get_temp_struct_type(&src_str).cloned().or_else(|| {
                    ctx.get_variable_type(&src_str)
                        .and_then(|tid| ctx.get_struct_name_from_type_id(tid))
                });
                if let Some(name) = struct_name {
                    ctx.set_temp_struct_type(&dest_str, &name);
                }
                // Propagate the variable type too — the deep-clone
                // dispatch (emit_deep_clone) reads the source's type
                // through it; without the propagation a borrow temp
                // falls to the unknown-type pass-through and a
                // consuming clone would alias instead of copy.
                if let Some(src_type) = ctx.get_variable_type(&src_str) {
                    ctx.set_variable_type(&dest_str, src_type);
                }
                ctx.set_local(dest_str.clone(), val);
                // Track borrow origin so mutating operations can store back
                ctx.set_borrow_origin(&dest_str, &src_str);
                Some(val)
            }
            _ => None,
        }
    }
}

// ============================================================================
// Deep Clone Implementation
// ============================================================================

/// Get the variable name from a MirOperand.
fn get_operand_name(operand: &MirOperand) -> Option<String> {
    match operand {
        MirOperand::Local(name) | MirOperand::Temp(name) | MirOperand::Global(name) => {
            Some(resolve(*name))
        }
        MirOperand::Const(_) => None,
        MirOperand::FuncRef(name) => Some(resolve(*name)),
    }
}

/// Emit deep clone for a value based on its type.
/// Drop an owned value BY VALUE (pointer + TypeId), no name lookup —
/// the coalesce-fallback cleanup path. emit_drop's dispatch runs on
/// variable NAMES and skips internal __temps (loop copies); the
/// fallback is a real constructed value living in a __temp, so this
/// sibling dispatches on the value directly. Str needs nothing
/// (static or borrowed memory, the Doo string model).
pub(crate) fn emit_drop_fallback_value<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    val: BasicValueEnum<'ctx>,
    tid: doo_core::types::TypeId,
) {
    use doo_core::types::TypeKind;
    let Some(kind) = ctx.get_type_kind(tid) else {
        return;
    };
    let ptr = if val.is_pointer_value() {
        val.into_pointer_value()
    } else if val.is_int_value() {
        match ctx
            .builder
            .build_int_to_ptr(val.into_int_value(), ctx.ptr_type(), "drop_fb_i2p")
        {
            Ok(p) => p,
            Err(_) => return,
        }
    } else {
        return;
    };
    match &kind {
        // A Str fallback that lost the `??` race is a lowering-ized
        // heap clone (`"x" + ""` temps) — free it here or it leaks
        // (one malloc per evaluation).
        TypeKind::Str => {
            let free_fn = get_or_declare_free(ctx);
            let _ = ctx.builder.build_call(free_fn, &[ptr.into()], "drop_fb_str");
        }
        TypeKind::Array { element } => drop_array(ctx, ptr, *element),
        TypeKind::Map { key, value } => drop_map(ctx, ptr, *key, *value),
        TypeKind::Set { element } => drop_set(ctx, ptr, *element),
        TypeKind::Struct { def } => {
            // Specializations of std containers drop through their std
            // drop spec (same rule as emit_drop).
            if let Some((origin, args)) = ctx.type_registry.struct_type_args(tid) {
                if origin == doo_core::constants::STD_ARRAY_TYPE {
                    if let Some(elem) = args.first().copied() {
                        let elem_name = ctx.type_registry.display_name(elem);
                        let fn_name = doo_core::constants::mangle_specialization(
                            &doo_core::constants::mangle_method(
                                doo_core::constants::STD_ARRAY_TYPE,
                                "drop",
                            ),
                            &[elem_name],
                        );
                        if call_drop_ptr(ctx, ptr, &fn_name) {
                            return;
                        }
                    }
                } else if origin == doo_core::constants::STD_MAP_TYPE
                    && args.len() == 2
                {
                    let key_name = ctx.type_registry.display_name(args[0]);
                    let value_name = ctx.type_registry.display_name(args[1]);
                    let fn_name = doo_core::constants::mangle_specialization(
                        &doo_core::constants::mangle_method(
                            doo_core::constants::STD_MAP_TYPE,
                            "drop",
                        ),
                        &[key_name, value_name],
                    );
                    if call_drop_ptr(ctx, ptr, &fn_name) {
                        return;
                    }
                }
            }
            let struct_name = def.name.resolve().to_string();
            let field_pairs: Vec<_> = def
                .fields
                .iter()
                .map(|f| (f.name.resolve().to_string(), f.type_id))
                .collect();
            drop_struct_slot(ctx, ptr, Some(tid), &struct_name, &field_pairs);
        }
        TypeKind::Optional { inner } => drop_optional(ctx, ptr, *inner),
        _ => {}
    }
}

/// Call a std drop specialization on a concrete pointer value.
fn call_drop_ptr<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    ptr: inkwell::values::PointerValue<'ctx>,
    fn_name: &str,
) -> bool {
    let f = ctx.module.get_function(fn_name).unwrap_or_else(|| {
        let fn_ty = ctx.context.void_type().fn_type(&[ctx.ptr_type().into()], false);
        ctx.module.add_function(fn_name, fn_ty, None)
    });
    let _ = ctx.builder.build_call(f, &[ptr.into()], "drop_fb_call");
    true
}

pub(crate) fn emit_deep_clone<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    dest: &str,
    src: &MirOperand,
) -> Option<BasicValueEnum<'ctx>> {
    let val = operand_to_value(ctx, src)?;

    // Try to get the TypeId for the source variable
    let type_id = get_operand_name(src).and_then(|name| ctx.get_variable_type(&name));

    // A deep clone preserves the source's Doo type by construction —
    // propagate the variable type to the clone's dest. Downstream
    // consumers read it off the RESULT name: the ClosureCall resolves
    // its calling convention through the closure operand's type (a
    // clone without it falls to the uniform i64 ABI and typed
    // params/returns corrupt), and drop glue reads element kinds.
    if let Some(tid) = type_id {
        ctx.set_variable_type(dest, tid);
    }

    // Get the TypeKind if we have a TypeId
    // CRITICAL: Resolve TypeRef to the actual type to handle imported types correctly
    let type_kind = type_id.and_then(|tid| {
        let kind = ctx.get_type_kind(tid)?;
        // If it's a TypeRef, resolve it to the actual type
        if let TypeKind::TypeRef { name } = &kind {
            let resolved_tid = ctx.type_registry.lookup(name.resolve())?;
            ctx.get_type_kind(resolved_tid)
        } else {
            Some(kind)
        }
    });

    // Also check if source has a struct type association to propagate
    let src_struct_type =
        get_operand_name(src).and_then(|name| ctx.get_temp_struct_type(&name).cloned());

    // Dispatch based on type
    emit_deep_clone_val(ctx, dest, val, type_kind, src_struct_type)
}

/// The deep-clone dispatch with an explicit value and type kind — the
/// shared engine for the Clone MIR instruction and the Ptr.CloneValue
/// intrinsic (std get()/at() hand out owned snapshots through it).
/// Materialize an inline aggregate VALUE into a fresh stack slot and
/// return the slot pointer (the representation every consumer of a
/// struct-like value works through).
fn val_alloca<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    val: BasicValueEnum<'ctx>,
) -> inkwell::values::PointerValue<'ctx> {
    let slot = ctx
        .alloca_in_entry_block(val.get_type(), "inline_val_slot")
        .expect("alloca for inline value");
    ctx.builder.build_store(slot, val).expect("store inline value");
    slot
}

pub(crate) fn emit_deep_clone_val<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    dest: &str,
    val: BasicValueEnum<'ctx>,
    type_kind: Option<TypeKind>,
    src_struct_type: Option<String>,
) -> Option<BasicValueEnum<'ctx>> {
    // Also check if source has a struct type association to propagate
    let src_struct_type = src_struct_type.or_else(|| {
        // Struct-valued operands carry their struct association in
        // temp_struct_types; keep it available for clone_struct.
        None
    });

    // Dispatch based on type
    let cloned = match &type_kind {
        // Primitives: simple copy (no heap allocation)
        Some(TypeKind::Int)
        | Some(TypeKind::Float32 | TypeKind::Float64)
        | Some(TypeKind::Bool)
        | Some(TypeKind::Void) => val,

        // String: allocate new buffer and copy
        Some(TypeKind::Str) => {
            if val.is_pointer_value() {
                clone_string(ctx, val.into_pointer_value())
                    .map(|p| p.into())
                    .unwrap_or(val)
            } else {
                val
            }
        }

        // Struct: allocate new struct and clone fields
        Some(TypeKind::Struct { def }) => {
            // Propagate struct type association
            ctx.set_temp_struct_type(dest, def.name.resolve());
            let src = if val.is_pointer_value() {
                Some(val.into_pointer_value())
            } else if val.is_int_value() {
                // An i64-coerced struct value is the slot pointer as
                // a word — clone through it, never bitwise.
                ctx.builder
                    .build_int_to_ptr(val.into_int_value(), ctx.ptr_type(), "clone_struct_i2p")
                    .ok()
            } else {
                None
            };
            if let Some(src_ptr) = src {
                // Extract just name and type for clone_struct (visibility not needed)
                let struct_name = def.name.resolve().to_string();
                let field_pairs: Vec<_> = def
                    .fields
                    .iter()
                    .map(|f| (f.name.resolve().to_string(), f.type_id))
                    .collect();
                clone_struct(ctx, src_ptr, &struct_name, &field_pairs)
                    .map(|p| p.into())
                    .unwrap_or(val)
            } else {
                val
            }
        }

        // Array: allocate new array and clone elements
        Some(TypeKind::Array { element }) => {
            let src = if val.is_pointer_value() {
                Some(val.into_pointer_value())
            } else if val.is_int_value() {
                ctx.builder
                    .build_int_to_ptr(val.into_int_value(), ctx.ptr_type(), "clone_arr_i2p")
                    .ok()
            } else {
                None
            };
            if let Some(src_ptr) = src {
                clone_array(ctx, src_ptr, *element)
                    .map(|p| p.into())
                    .unwrap_or(val)
            } else {
                val
            }
        }

        // Map: allocate new map and clone pairs
        Some(TypeKind::Map { key, value }) => {
            if val.is_pointer_value() {
                clone_map(ctx, val.into_pointer_value(), *key, *value)
                    .map(|p| p.into())
                    .unwrap_or(val)
            } else if val.is_struct_value() {
                let slot = val_alloca(ctx, val);
                clone_map(ctx, slot, *key, *value)
                    .map(|p| p.into())
                    .unwrap_or(val)
            } else if val.is_int_value() {
                // A map value coerced to i64 (the slot pointer as a
                // word): recover the pointer and clone — returning it
                // bitwise would alias the source's buffers.
                let slot = ctx
                    .builder
                    .build_int_to_ptr(val.into_int_value(), ctx.ptr_type(), "clone_map_i2p")
                    .ok();
                slot.and_then(|p| clone_map(ctx, p, *key, *value))
                    .map(|p| p.into())
                    .unwrap_or(val)
            } else {
                val
            }
        }

        // Set: clone through the std Set spec (which clones the inner
        // map — one algorithm, one place). An INLINE aggregate (the
        // form stored in entry/array buffers) materializes into a
        // slot first — returning it bitwise would alias the buffer's
        // own set (the get()-snapshot defect).
        Some(TypeKind::Set { element }) => {
            if val.is_pointer_value() {
                clone_set(ctx, val.into_pointer_value(), *element)
                    .map(|p| p.into())
                    .unwrap_or(val)
            } else if val.is_struct_value() {
                let slot = val_alloca(ctx, val);
                clone_set(ctx, slot, *element)
                    .map(|p| p.into())
                    .unwrap_or(val)
            } else if val.is_int_value() {
                // Same recovery as maps: an i64-coerced set value is
                // the slot pointer as a word.
                let slot = ctx
                    .builder
                    .build_int_to_ptr(val.into_int_value(), ctx.ptr_type(), "clone_set_i2p")
                    .ok();
                slot.and_then(|p| clone_set(ctx, p, *element))
                    .map(|p| p.into())
                    .unwrap_or(val)
            } else {
                val
            }
        }

        // Unknown type: do NOT assume string — that can cause strlen on binary
        // array/struct data leading to garbage allocations and crashes.
        // Just return the value as-is (the caller already has the pointer).
        None => {
            if let Some(ref struct_name) = src_struct_type {
                ctx.set_temp_struct_type(dest, struct_name);
            }
            val
        }

        // Other complex types: shallow copy for now
        _ => {
            // Propagate struct type association if present
            if let Some(ref struct_name) = src_struct_type {
                ctx.set_temp_struct_type(dest, struct_name);
            }
            val
        }
    };

    ctx.set_local(dest.to_string(), cloned);
    Some(cloned)
}

// ============================================================================
// Type-Specific Clone Functions
// ============================================================================

/// Clone a string (null-terminated C string).
/// Allocates new buffer with strlen + 1, copies bytes including null terminator.
pub(crate) fn clone_string<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    src_ptr: inkwell::values::PointerValue<'ctx>,
) -> Option<inkwell::values::PointerValue<'ctx>> {
    let ptr_type = ctx.ptr_type();
    let i64_type = ctx.context.i64_type();

    // Get or declare strlen
    let strlen_fn = ctx
        .module
        .get_function(ffi_names::STRLEN)
        .unwrap_or_else(|| {
            let fn_ty = i64_type.fn_type(&[ptr_type.into()], false);
            ctx.module.add_function(ffi_names::STRLEN, fn_ty, None)
        });

    // Get or declare malloc
    let malloc_fn = ctx
        .module
        .get_function(ffi_names::MALLOC)
        .unwrap_or_else(|| {
            let fn_ty = ptr_type.fn_type(&[i64_type.into()], false);
            ctx.module.add_function(ffi_names::MALLOC, fn_ty, None)
        });

    // Get or declare memcpy
    let memcpy_fn = ctx
        .module
        .get_function(ffi_names::MEMCPY)
        .unwrap_or_else(|| {
            let fn_ty =
                ptr_type.fn_type(&[ptr_type.into(), ptr_type.into(), i64_type.into()], false);
            ctx.module.add_function(ffi_names::MEMCPY, fn_ty, None)
        });

    // Handle null AND invalid pointer case.
    // CRITICAL: Check for pointers below page boundary (< 4096).
    // This catches cases where an integer value was incorrectly stored as a ptr
    // (e.g., DB id=1 became ptr 0x1 via inttoptr). Dereferencing such a pointer
    // in strlen would cause an access violation crash.
    let ptr_as_int = ctx
        .builder
        .build_ptr_to_int(src_ptr, i64_type, "ptr_int")
        .ok()?;
    let min_valid_addr = i64_type.const_int(4096, false);
    let is_invalid = ctx
        .builder
        .build_int_compare(
            inkwell::IntPredicate::ULT,
            ptr_as_int,
            min_valid_addr,
            "str_ptr_invalid",
        )
        .ok()?;

    let current_block = ctx.builder.get_insert_block()?;
    let func = current_block.get_parent()?;
    let clone_block = ctx.context.append_basic_block(func, "clone_str");
    let merge_block = ctx.context.append_basic_block(func, "clone_merge");

    ctx.builder
        .build_conditional_branch(is_invalid, merge_block, clone_block)
        .ok()?;

    // Clone block: do the actual cloning
    ctx.builder.position_at_end(clone_block);

    // len = strlen(src)
    let len = ctx
        .builder
        .build_call(strlen_fn, &[src_ptr.into()], "len")
        .ok()?
        .try_as_basic_value()
        .basic()?
        .into_int_value();

    // size = len + 1 (for null terminator)
    let size = ctx
        .builder
        .build_int_add(len, i64_type.const_int(1, false), "size")
        .ok()?;

    // dst = malloc(size)
    let dst_ptr = ctx
        .builder
        .build_call(malloc_fn, &[size.into()], "dst")
        .ok()?
        .try_as_basic_value()
        .basic()?
        .into_pointer_value();

    // memcpy(dst, src, size)
    ctx.builder
        .build_call(
            memcpy_fn,
            &[dst_ptr.into(), src_ptr.into(), size.into()],
            "",
        )
        .ok()?;

    ctx.builder.build_unconditional_branch(merge_block).ok()?;

    // Merge block: phi between null and cloned string.
    // Return null for null/invalid input to preserve nil semantics.
    // This is CRITICAL for result error variables: when a Result is Ok,
    // the error variable is null. If clone_string coerces null to "",
    // then `err != nil` evaluates to true (breaking error checking).
    // Safety: All string builtins dispatch through null_coerce_str which
    // inserts a select before strlen/strcmp, preventing null-deref UB.
    // String comparison (==, !=) in arithmetic.rs also null-coerces.
    // Print path null-coerces before printf.
    ctx.builder.position_at_end(merge_block);
    let phi = ctx.builder.build_phi(ptr_type, "cloned_str").ok()?;
    phi.add_incoming(&[
        (&ptr_type.const_null(), current_block),
        (&dst_ptr, clone_block),
    ]);

    // Pass through opaque identity function — prevents LLVM O3 from
    // seeing the null PHI value and exploiting it to break the null
    // check in drop_pointer/drop_string. Same pattern as clone_struct
    // and clone_array already use.
    let opaque_fn = ctx.get_or_create_doo_opaque_ptr();
    let safe_result = ctx
        .builder
        .build_call(opaque_fn, &[phi.as_basic_value().into()], "safe_str")
        .ok()?
        .try_as_basic_value()
        .basic()?
        .into_pointer_value();

    Some(safe_result)
}

/// Box an aggregate value: copy the bytes living at `slot` (an
/// aggregate's stack slot) into a fresh heap box and return the box
/// pointer. This is the store convention for struct fields and
/// container boundaries — the box owns bytes that survive the
/// creating frame (a stack slot would dangle once it returns).
pub(crate) fn box_aggregate<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    slot: inkwell::values::PointerValue<'ctx>,
    ty: doo_core::types::TypeId,
) -> Option<inkwell::values::PointerValue<'ctx>> {
    let mem_ty = ctx.get_llvm_memory_type(ty);
    let agg = ctx.builder.build_load(mem_ty, slot, "box_agg_load").ok()?;
    let size = mem_ty.size_of()?;
    let malloc_fn = ctx
        .module
        .get_function(ffi_names::MALLOC)
        .unwrap_or_else(|| {
            let fn_ty = ctx.ptr_type().fn_type(&[ctx.context.i64_type().into()], false);
            ctx.module.add_function(ffi_names::MALLOC, fn_ty, None)
        });
    let box_ptr = ctx
        .builder
        .build_call(malloc_fn, &[size.into()], "field_box")
        .ok()?
        .try_as_basic_value()
        .basic()?
        .into_pointer_value();
    ctx.builder.build_store(box_ptr, agg).ok()?;
    Some(box_ptr)
}

/// Clone a struct by allocating new memory and copying/cloning fields.
///
/// IMPORTANT: Handles null pointers safely - if src_ptr is null, returns null.
/// This is critical for error handling where error values may be null when
/// the operation succeeded.
pub(crate) fn clone_struct<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    src_ptr: inkwell::values::PointerValue<'ctx>,
    struct_name: &str,
    fields: &[(String, doo_core::types::TypeId)],
) -> Option<inkwell::values::PointerValue<'ctx>> {
    let ptr_type = ctx.ptr_type();
    let i64_type = ctx.context.i64_type();

    // Get or create struct type
    let struct_type = ctx.lookup_struct_type(struct_name)?;

    // The clone's size — used to zero the fresh slot.
    let struct_size_val = struct_type.size_of()?;

    // Handle null pointer case — needed for optional/error fields that can be null.
    // Returns const_null on null path (preserving original semantics), then passes
    // the PHI result through __doo_opaque_ptr (noinline optnone) to prevent LLVM
    // from seeing the null value and exploiting UB from subsequent field accesses.
    let is_null = ctx.builder.build_is_null(src_ptr, "struct_is_null").ok()?;

    let current_block = ctx.builder.get_insert_block()?;
    let func = current_block.get_parent()?;
    let clone_block = ctx.context.append_basic_block(func, "clone_struct_do");
    let merge_block = ctx.context.append_basic_block(func, "clone_struct_merge");

    ctx.builder
        .build_conditional_branch(is_null, merge_block, clone_block)
        .ok()?;

    // Clone block: do the actual cloning
    ctx.builder.position_at_end(clone_block);

    // The clone lives in a fresh STACK slot — struct values are never
    // heap-boxed (the value ABI). After LLVM's SROA this disappears
    // entirely; no malloc, no free.
    let dst_ptr = ctx.alloca_in_entry_block(struct_type, "clone_struct")?;

    // Zero-initialize to prevent garbage in unset struct fields
    let memset_fn = ctx
        .module
        .get_function(ffi_names::MEMSET)
        .unwrap_or_else(|| {
            let fn_ty = ptr_type.fn_type(
                &[
                    ptr_type.into(),
                    ctx.context.i32_type().into(),
                    i64_type.into(),
                ],
                false,
            );
            ctx.module.add_function(ffi_names::MEMSET, fn_ty, None)
        });
    let _ = ctx.builder.build_call(
        memset_fn,
        &[
            dst_ptr.into(),
            ctx.context.i32_type().const_zero().into(),
            struct_size_val.into(),
        ],
        "",
    );

    // Copy each field
    for (idx, (field_name, field_type_id)) in fields.iter().enumerate() {
        let field_kind = ctx.get_type_kind(*field_type_id);
        // Apply P06 logical→physical field remapping
        let physical_idx = ctx.physical_field_index(struct_name, idx);

        // Get source field pointer
        let src_field_ptr = unsafe {
            ctx.builder
                .build_gep(
                    struct_type,
                    src_ptr,
                    &[
                        ctx.context.i32_type().const_zero(),
                        ctx.context.i32_type().const_int(physical_idx as u64, false),
                    ],
                    &format!("src_{}", field_name),
                )
                .ok()?
        };

        // Get dest field pointer
        let dst_field_ptr = unsafe {
            ctx.builder
                .build_gep(
                    struct_type,
                    dst_ptr,
                    &[
                        ctx.context.i32_type().const_zero(),
                        ctx.context.i32_type().const_int(physical_idx as u64, false),
                    ],
                    &format!("dst_{}", field_name),
                )
                .ok()?
        };

        // Load source field value
        let field_llvm_type = ctx.get_llvm_type(*field_type_id);
        let src_val = ctx
            .builder
            .build_load(field_llvm_type, src_field_ptr, "field_val")
            .ok()?;

        // Clone or copy the field based on its type
        let cloned_val = match field_kind {
            Some(TypeKind::Str) if src_val.is_pointer_value() => {
                clone_string(ctx, src_val.into_pointer_value())
                    .map(|p| p.into())
                    .unwrap_or(src_val)
            }
            Some(TypeKind::Struct { def }) if src_val.is_pointer_value() => {
                // Deep-clone nested struct fields. The clone lives in
                // a stack slot — BOX it (the same convention as
                // struct-literal stores) so the field owns heap bytes
                // that survive the cloning frame.
                let sn = def.name.resolve().to_string();
                let fp: Vec<_> = def
                    .fields
                    .iter()
                    .map(|f| (f.name.resolve().to_string(), f.type_id))
                    .collect();
                clone_struct(ctx, src_val.into_pointer_value(), &sn, &fp)
                    .and_then(|slot| box_aggregate(ctx, slot, *field_type_id))
                    .map(|p| p.into())
                    .unwrap_or(src_val)
            }
            Some(TypeKind::Array { element }) if src_val.is_pointer_value() => {
                // Deep-clone nested array fields, then box the clone.
                clone_array(ctx, src_val.into_pointer_value(), element)
                    .and_then(|slot| box_aggregate(ctx, slot, *field_type_id))
                    .map(|p| p.into())
                    .unwrap_or(src_val)
            }
            Some(TypeKind::Map { key, value }) if src_val.is_pointer_value() => {
                // Deep-clone nested map fields, then box the clone.
                clone_map(ctx, src_val.into_pointer_value(), key, value)
                    .and_then(|slot| box_aggregate(ctx, slot, *field_type_id))
                    .map(|p| p.into())
                    .unwrap_or(src_val)
            }
            Some(TypeKind::Set { element }) if src_val.is_pointer_value() => {
                // Deep-clone nested set fields through the std Set
                // clone (fresh inner map + fresh m box), then box it.
                clone_set(ctx, src_val.into_pointer_value(), element)
                    .and_then(|slot| box_aggregate(ctx, slot, *field_type_id))
                    .map(|p| p.into())
                    .unwrap_or(src_val)
            }
            // Primitives and unknowns: direct copy
            _ => src_val,
        };

        // Store to dest
        ctx.builder.build_store(dst_field_ptr, cloned_val).ok()?;
    }

    // IMPORTANT: Get the current block after all field operations, because
    // clone_string may have created additional blocks (clone_str/clone_merge)
    // and we need the actual final block as our phi predecessor
    let final_clone_block = ctx.builder.get_insert_block()?;
    ctx.builder.build_unconditional_branch(merge_block).ok()?;

    // Merge: PHI between null (null path) and deep clone (non-null path)
    ctx.builder.position_at_end(merge_block);
    let phi = ctx.builder.build_phi(ptr_type, "cloned_struct").ok()?;
    phi.add_incoming(&[
        (&ptr_type.const_null(), current_block),
        (&dst_ptr, final_clone_block),
    ]);

    // Pass through opaque identity function to prevent LLVM from exploiting
    // the null value in the PHI for UB-based optimizations
    let opaque_fn = ctx.get_or_create_doo_opaque_ptr();
    let safe_result = ctx
        .builder
        .build_call(opaque_fn, &[phi.as_basic_value().into()], "safe_struct")
        .ok()?
        .try_as_basic_value()
        .basic()?
        .into_pointer_value();

    Some(safe_result)
}

/// Clone an array by allocating new memory and copying elements.
///
/// IMPORTANT: Handles null pointers safely - if src_ptr is null, returns null.
/// This is critical for error handling where error values may be null when
/// the operation succeeded.
///
/// For primitive types (Int, Float, Bool), uses memcpy for efficiency.
/// For pointer types (Str), clones each element individually.
pub(crate) fn clone_array<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    src_ptr: inkwell::values::PointerValue<'ctx>,
    element_type: doo_core::types::TypeId,
) -> Option<inkwell::values::PointerValue<'ctx>> {
    let elem_name = ctx.type_registry.display_name(element_type);
    let fn_name = doo_core::constants::mangle_specialization(
        &doo_core::constants::mangle_method(doo_core::constants::STD_ARRAY_TYPE, "clone"),
        &[elem_name],
    );
    let fn_val = ctx.module.get_function(&fn_name).unwrap_or_else(|| {
        let ptr_ty = ctx.ptr_type();
        let fn_ty = ptr_ty.fn_type(&[ptr_ty.into()], false);
        ctx.module.add_function(&fn_name, fn_ty, None)
    });
    let out = ctx
        .builder
        .build_call(fn_val, &[src_ptr.into()], "std_clone_arr")
        .ok()?
        .try_as_basic_value()
        .basic()?;
    // The std clone returns the Array by value (aggregate); put it in
    // a fresh stack slot and hand out the slot pointer.
    if out.is_struct_value() {
        let struct_ty = out.into_struct_value().get_type();
        let slot = ctx.alloca_in_entry_block(struct_ty, "std_clone_slot")?;
        ctx.builder.build_store(slot, out).ok();
        Some(slot)
    } else {
        Some(out.into_pointer_value())
    }
}

/// Clone a Map value: the std specialization
/// `_method_Map_clone__<K>_<V>` implements the deep copy (hash table
/// rebuild + per-entry value clone). The compiler only dispatches.
/// Drop a Set value COMPLETELY: the std Set drop specialization runs
/// the contents teardown (set.doo's drop → self.m.drop() releases the
/// inner map's key/value drops and buffers), then the set's own heap
/// box for that map — the `m` field box every Set struct create
/// allocates — is released. One owner, exactly once.
fn drop_set<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    ptr: inkwell::values::PointerValue<'ctx>,
    element: doo_core::types::TypeId,
) {
    drop_std_set_at(ctx, ptr, element);
}

/// Full drop of a Set value at `set_ptr` (its `{ m: *mapbox }`
/// storage — a binding slot, an inline buffer element, or a heap
/// box; the storage itself is never freed here). Contents through
/// the std Set drop spec, then the inner map's field box.
pub(crate) fn drop_std_set_at<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    set_ptr: inkwell::values::PointerValue<'ctx>,
    element: doo_core::types::TypeId,
) {
    let elem_name = ctx.type_registry.display_name(element);
    let set_fn_name = doo_core::constants::mangle_specialization(
        &doo_core::constants::mangle_method("Set", "drop"),
        &[elem_name.clone()],
    );
    // The set struct type: { m: *mapbox } — the specialization the
    // `#{T}` TypeId names (the same set_spec_name formula).
    let set_struct_name = crate::context::set_spec_name(elem_name);
    let set_struct_ty = ctx.get_or_build_struct_type(&set_struct_name);

    // Load the m box pointer: field 0 of the set struct.
    let load_m =
        |ctx: &mut CodegenContext<'ctx>| -> Option<inkwell::values::PointerValue<'ctx>> {
            let ty = set_struct_ty?;
            let field = unsafe {
                ctx.builder
                    .build_gep(
                        ty,
                        set_ptr,
                        &[
                            ctx.context.i32_type().const_zero(),
                            ctx.context.i32_type().const_zero(),
                        ],
                        "set_m_field",
                    )
                    .ok()?
            };
            let m = ctx.builder.build_load(ctx.ptr_type(), field, "set_m_box").ok()?;
            if m.is_pointer_value() {
                Some(m.into_pointer_value())
            } else if m.is_int_value() {
                ctx.builder
                    .build_int_to_ptr(m.into_int_value(), ctx.ptr_type(), "set_m_i2p")
                    .ok()
            } else {
                None
            }
        };

    // Null-check the set pointer itself.
    let is_null = match ctx.builder.build_is_null(set_ptr, "set_drop_is_null") {
        Ok(v) => v,
        Err(_) => return,
    };
    let current_block = match ctx.builder.get_insert_block() {
        Some(b) => b,
        None => return,
    };
    let func = match current_block.get_parent() {
        Some(f) => f,
        None => return,
    };
    let do_block = ctx.context.append_basic_block(func, "set_drop_do");
    let end_block = ctx.context.append_basic_block(func, "set_drop_end");
    if ctx
        .builder
        .build_conditional_branch(is_null, end_block, do_block)
        .is_err()
    {
        return;
    }
    ctx.builder.position_at_end(do_block);

    // Contents: the std Set drop spec when stamped (always, for any
    // Set__T the program instantiated); else the inner Map drop spec
    // on the m box directly (the same teardown set.doo would run).
    if let Some(f) = ctx.module.get_function(&set_fn_name) {
        let _ = ctx.builder.build_call(f, &[set_ptr.into()], "drop_std_set");
    } else if let Some(m_box) = load_m(ctx) {
        if let Ok(m_is_null) = ctx.builder.build_is_null(m_box, "set_m_null") {
            let m_do = ctx.context.append_basic_block(func, "set_m_do");
            let m_end = ctx.context.append_basic_block(func, "set_m_end");
            // Skip (branch to m_end) when the box is null.
            if ctx
                .builder
                .build_conditional_branch(m_is_null, m_end, m_do)
                .is_ok()
            {
                ctx.builder.position_at_end(m_do);
                if let Some(unit) = ctx.type_registry.lookup("Unit") {
                    drop_map(ctx, m_box, element, unit);
                }
                ctx.builder.build_unconditional_branch(m_end).ok();
                ctx.builder.position_at_end(m_end);
            }
        }
    }

    // The m field box: exactly-once release.
    if let Some(m_box) = load_m(ctx) {
        drop_pointer(ctx, m_box);
    }
    ctx.builder.build_unconditional_branch(end_block).ok();
    ctx.builder.position_at_end(end_block);
}

/// Clone a Set value through the std Set clone specialization.
pub(crate) fn clone_set<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    slot: inkwell::values::PointerValue<'ctx>,
    element: doo_core::types::TypeId,
) -> Option<inkwell::values::PointerValue<'ctx>> {
    let elem_name = ctx.type_registry.display_name(element);
    let fn_name = doo_core::constants::mangle_specialization(
        &doo_core::constants::mangle_method("Set", "clone"),
        &[elem_name],
    );
    let f = ctx.module.get_function(&fn_name).unwrap_or_else(|| {
        let ptr_ty = ctx.ptr_type();
        let fn_ty = ptr_ty.fn_type(&[ptr_ty.into()], false);
        ctx.module.add_function(&fn_name, fn_ty, None)
    });
    let cloned = ctx
        .builder
        .build_call(f, &[slot.into()], "clone_std_set")
        .ok()?
        .try_as_basic_value()
        .basic()?;
    // The clone returns the Set aggregate by value (a fresh { m }
    // struct whose m is a fresh heap box) — materialize it into a
    // slot and hand out the slot pointer, the value every consumer
    // of a set value works through.
    if cloned.is_struct_value() {
        let struct_ty = cloned.into_struct_value().get_type();
        let slot = ctx.alloca_in_entry_block(struct_ty, "std_clone_set_slot")?;
        ctx.builder.build_store(slot, cloned).ok()?;
        Some(slot)
    } else if cloned.is_pointer_value() {
        Some(cloned.into_pointer_value())
    } else {
        ctx.builder
            .build_int_to_ptr(cloned.into_int_value(), ctx.ptr_type(), "set_clone_i2p")
            .ok()
    }
}

pub(crate) fn clone_map<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    slot: inkwell::values::PointerValue<'ctx>,
    key_type: doo_core::types::TypeId,
    value_type: doo_core::types::TypeId,
) -> Option<inkwell::values::PointerValue<'ctx>> {
    let key_name = ctx.type_registry.display_name(key_type);
    let value_name = ctx.type_registry.display_name(value_type);
    let fn_name = doo_core::constants::mangle_specialization(
        &doo_core::constants::mangle_method(doo_core::constants::STD_MAP_TYPE, "clone"),
        &[key_name, value_name],
    );
    let f = ctx.module.get_function(&fn_name).unwrap_or_else(|| {
        let ptr_ty = ctx.ptr_type();
        let fn_ty = ptr_ty.fn_type(&[ptr_ty.into()], false);
        ctx.module.add_function(&fn_name, fn_ty, None)
    });
    // The clone returns the Map struct by value — materialize it into
    // a slot and hand out the slot pointer.
    let out = ctx
        .builder
        .build_call(f, &[slot.into()], "std_clone_map")
        .ok()?
        .try_as_basic_value()
        .basic()?;
    if out.is_struct_value() {
        let struct_ty = out.into_struct_value().get_type();
        let slot = ctx.alloca_in_entry_block(struct_ty, "std_clone_map_slot")?;
        ctx.builder.build_store(slot, out).ok()?;
        Some(slot)
    } else {
        Some(out.into_pointer_value())
    }
}

/// Emit drop (cleanup) for a variable based on its type.
/// Emit drop (cleanup) for a variable based on its type.
pub(crate) fn emit_drop_legacy<'ctx>(ctx: &mut CodegenContext<'ctx>, var_name: &str) {
    // Skip internal loop variables - they are just copies of array pointers
    if var_name.starts_with("__") {
        return;
    }

    // Try to get the value - if it doesn't exist, nothing to drop
    let val = match ctx.get_value(var_name) {
        Some(v) => v,
        None => return,
    };

    // Try to get the TypeId for the variable
    let type_id = ctx.get_variable_type(var_name);
    let type_kind = type_id.and_then(|tid| ctx.get_type_kind(tid));

    // Determine if this type is heap-allocated (needs drop)
    let is_heap_type = matches!(
        &type_kind,
        Some(TypeKind::Str)
            | Some(TypeKind::Array { .. })
            | Some(TypeKind::Map { .. })
            | Some(TypeKind::Struct { .. })
            | Some(TypeKind::Optional { .. })
    );

    // Get the pointer, handling i64 values from type coercion
    let ptr = if val.is_pointer_value() {
        val.into_pointer_value()
    } else if val.is_int_value() && is_heap_type {
        // Array/Map/Str stored as i64 due to type coercion in set_local.
        // Convert back to pointer so we can free the memory.
        match ctx.builder.build_int_to_ptr(
            val.into_int_value(),
            ctx.context
                .i8_type()
                .ptr_type(inkwell::AddressSpace::default()),
            "drop_inttoptr",
        ) {
            Ok(p) => p,
            Err(_) => return,
        }
    } else {
        // Primitive (Int, Float, Bool) or unknown — no heap cleanup needed
        return;
    };

    // Null check before any drop operation
    let is_null = match ctx.builder.build_is_null(ptr, "drop_is_null") {
        Ok(v) => v,
        Err(_) => return,
    };

    let current_block = match ctx.builder.get_insert_block() {
        Some(b) => b,
        None => return,
    };
    let func = match current_block.get_parent() {
        Some(f) => f,
        None => return,
    };

    let drop_block = ctx.context.append_basic_block(func, "drop_do");
    let skip_block = ctx.context.append_basic_block(func, "drop_skip");

    if ctx
        .builder
        .build_conditional_branch(is_null, skip_block, drop_block)
        .is_err()
    {
        return;
    }

    ctx.builder.position_at_end(drop_block);

    // Dispatch based on type
    match &type_kind {
        Some(TypeKind::Int)
        | Some(TypeKind::Float32 | TypeKind::Float64)
        | Some(TypeKind::Bool)
        | Some(TypeKind::Void) => {
            // No cleanup needed
        }

        Some(TypeKind::Str) => {
            // No cleanup - strings point to static or borrowed memory
        }

        Some(TypeKind::Struct { def }) => {
            let struct_name = def.name.resolve().to_string();
            let field_pairs: Vec<_> = def
                .fields
                .iter()
                .map(|f| (f.name.resolve().to_string(), f.type_id))
                .collect();
            // A named struct value travels as a pointer to its STACK
            // slot — drop the fields and run the user drop, never free
            // the slot itself.
            drop_struct_slot(ctx, ptr, type_id, &struct_name, &field_pairs);
        }

        Some(TypeKind::Array { element }) => {
            drop_array(ctx, ptr, *element);
        }

        Some(TypeKind::Map { key, value }) => {
            drop_map(ctx, ptr, *key, *value);
        }

        Some(TypeKind::Optional { inner }) => {
            drop_optional(ctx, ptr, *inner);
        }

        _ => {
            // Unknown type — don't free to be safe
        }
    }

    ctx.builder.build_unconditional_branch(skip_block).ok();
    ctx.builder.position_at_end(skip_block);
}

pub fn emit_drop<'ctx>(ctx: &mut CodegenContext<'ctx>, name: &str) {
    if let Some(ty) = ctx.get_variable_type(name) {
        if let Some(kind) = ctx.get_type_kind(ty) {
            // A closure value is a heap object `{ fn_ptr, env_ptr }`
            // (ClosureCreate). Its owner releases the environment block
            // (the captured values inside are shallow copies — the
            // outer bindings keep their own ownership) and the object.
            // Without this every closure literal leaked 16 bytes per
            // evaluation (one per map/filter/retain call).
            if matches!(kind, TypeKind::Function { .. }) {
                if let Some(val) = ctx.get_value(name) {
                    let ptr = if val.is_pointer_value() {
                        Some(val.into_pointer_value())
                    } else if val.is_int_value() {
                        ctx.builder
                            .build_int_to_ptr(val.into_int_value(), ctx.ptr_type(), "closure_i2p")
                            .ok()
                    } else {
                        None
                    };
                    if let (Some(ptr), Some(current_fn)) = (ptr, ctx.current_function()) {
                        let Some(is_null) = ctx.builder.build_is_null(ptr, "closure_null").ok() else {
                            return;
                        };
                        let env_bb = ctx.context.append_basic_block(current_fn, "closure_drop_env");
                        let merge_bb = ctx.context.append_basic_block(current_fn, "closure_drop_merge");
                        if ctx
                            .builder
                            .build_conditional_branch(is_null, merge_bb, env_bb)
                            .is_err()
                        {
                            return;
                        }
                        ctx.builder.position_at_end(env_bb);
                        let i64_ty = ctx.context.i64_type();
                        if let Some(env_field) = ctx
                            .builder
                            .build_struct_gep(
                                ctx.context.struct_type(&[i64_ty.into(), i64_ty.into()], false),
                                ptr,
                                1,
                                "closure_env_field",
                            )
                            .ok()
                        {
                            if let Some(env) =
                                ctx.builder.build_load(i64_ty, env_field, "closure_env").ok()
                            {
                                if let Some(env_ptr) = ctx
                                    .builder
                                    .build_int_to_ptr(
                                        env.into_int_value(),
                                        ctx.ptr_type(),
                                        "closure_env_ptr",
                                    )
                                    .ok()
                                {
                                    drop_pointer(ctx, env_ptr);
                                }
                            }
                        }
                        let _ = ctx.builder.build_unconditional_branch(merge_bb);
                        ctx.builder.position_at_end(merge_bb);
                        drop_pointer(ctx, ptr);
                    }
                }
                return;
            }
            // Both representations of each std collection — the
            // builtin [T] / {K: V} kinds and specializations of the
            // Array<T> / Map<K, V> generic structs (method-return
            // bindings) — drop through the std drop specialization.
            // The Array spec takes the element type; the Map spec
            // takes the key and value types.
            let array_element = match &kind {
                TypeKind::Array { element } => Some(*element),
                TypeKind::Struct { .. } => match ctx.type_registry.struct_type_args(ty) {
                    Some((origin, args)) if origin == doo_core::constants::STD_ARRAY_TYPE => {
                        args.first().copied()
                    }
                    _ => None,
                },
                _ => None,
            };
            if let Some(element) = array_element {
                let elem_name = ctx.type_registry.display_name(element);
                let fn_name = doo_core::constants::mangle_specialization(
                    &doo_core::constants::mangle_method(
                        doo_core::constants::STD_ARRAY_TYPE,
                        "drop",
                    ),
                    &[elem_name],
                );
                if call_drop_fn(ctx, name, &fn_name) {
                    return;
                }
            }
            let map_args: Option<(doo_core::types::TypeId, doo_core::types::TypeId)> = match &kind
            {
                TypeKind::Map { key, value } => Some((*key, *value)),
                TypeKind::Struct { .. } => match ctx.type_registry.struct_type_args(ty) {
                    Some((origin, args))
                        if origin == doo_core::constants::STD_MAP_TYPE && args.len() == 2 =>
                    {
                        Some((args[0], args[1]))
                    }
                    _ => None,
                },
                _ => None,
            };
            if let Some((key_type, value_type)) = map_args {
                let key_name = ctx.type_registry.display_name(key_type);
                let value_name = ctx.type_registry.display_name(value_type);
                let fn_name = doo_core::constants::mangle_specialization(
                    &doo_core::constants::mangle_method(doo_core::constants::STD_MAP_TYPE, "drop"),
                    &[key_name, value_name],
                );
                if call_drop_fn(ctx, name, &fn_name) {
                    return;
                }
            }
            // Set values (the #{T} kind, or Set__T struct
            // specializations) drop COMPLETELY: the std Set spec runs
            // the contents (inner map teardown), then the set's own
            // m field box is released — one owner, exactly once.
            let set_element = match &kind {
                TypeKind::Set { element } => Some(*element),
                TypeKind::Struct { .. } => match ctx.type_registry.struct_type_args(ty) {
                    Some((origin, args)) if origin == "Set" => args.first().copied(),
                    _ => None,
                },
                _ => None,
            };
            if let Some(element) = set_element {
                if let Some(val) = ctx.get_value(name) {
                    let ptr = if val.is_pointer_value() {
                        Some(val.into_pointer_value())
                    } else if val.is_int_value() {
                        ctx.builder
                            .build_int_to_ptr(val.into_int_value(), ctx.ptr_type(), "set_drop_i2p")
                            .ok()
                    } else {
                        None
                    };
                    if let Some(ptr) = ptr {
                        drop_std_set_at(ctx, ptr, element);
                        return;
                    }
                }
                // Value unavailable (never-used binding): the std Set
                // spec alone, best effort.
                let elem_name = ctx.type_registry.display_name(element);
                let fn_name = doo_core::constants::mangle_specialization(
                    &doo_core::constants::mangle_method("Set", "drop"),
                    &[elem_name],
                );
                if call_drop_fn(ctx, name, &fn_name) {
                    return;
                }
            }
        }
    }
    emit_drop_legacy(ctx, name);
}

fn call_drop_fn<'ctx>(ctx: &mut CodegenContext<'ctx>, var: &str, fn_name: &str) -> bool {
    let f = ctx.module.get_function(fn_name).unwrap_or_else(|| {
        let ptr_ty = ctx.ptr_type();
        let fn_ty = ctx.context.void_type().fn_type(&[ptr_ty.into()], false);
        ctx.module.add_function(fn_name, fn_ty, None)
    });
    let Some(val) = ctx.get_value(var) else {
        return false;
    };
    let ptr = if val.is_pointer_value() {
        Some(val.into_pointer_value())
    } else if val.is_int_value() {
        ctx.builder
            .build_int_to_ptr(val.into_int_value(), ctx.ptr_type(), "drop_i2p")
            .ok()
    } else {
        None
    };
    let Some(ptr) = ptr else {
        return false;
    };
    let _ = ctx.builder.build_call(f, &[ptr.into()], "drop_call");
    true
}

// ============================================================================
// Type-Specific Drop Functions
// ============================================================================

/// Get or declare the free function.
fn get_or_declare_free<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
) -> inkwell::values::FunctionValue<'ctx> {
    let ptr_type = ctx.ptr_type();
    let void_type = ctx.context.void_type();

    ctx.module.get_function(ffi_names::FREE).unwrap_or_else(|| {
        let fn_ty = void_type.fn_type(&[ptr_type.into()], false);
        ctx.module.add_function(ffi_names::FREE, fn_ty, None)
    })
}

/// Drop a pointer by calling free (with null check).
pub(crate) fn drop_pointer<'ctx>(ctx: &mut CodegenContext<'ctx>, ptr: inkwell::values::PointerValue<'ctx>) {
    // Null check before freeing
    let is_null = match ctx.builder.build_is_null(ptr, "is_null") {
        Ok(v) => v,
        Err(_) => return,
    };

    let current_block = match ctx.builder.get_insert_block() {
        Some(b) => b,
        None => return,
    };
    let func = match current_block.get_parent() {
        Some(f) => f,
        None => return,
    };

    let free_block = ctx.context.append_basic_block(func, "drop_free");
    let continue_block = ctx.context.append_basic_block(func, "drop_continue");

    if ctx
        .builder
        .build_conditional_branch(is_null, continue_block, free_block)
        .is_err()
    {
        return;
    }

    // Free block: call free
    ctx.builder.position_at_end(free_block);
    let free_fn = get_or_declare_free(ctx);
    let _ = ctx.builder.build_call(free_fn, &[ptr.into()], "");
    let _ = ctx.builder.build_unconditional_branch(continue_block);

    // Continue block
    ctx.builder.position_at_end(continue_block);
}

/// Drop a string (null-terminated C string).
/// Simply frees the buffer after null check.
fn drop_string<'ctx>(ctx: &mut CodegenContext<'ctx>, ptr: inkwell::values::PointerValue<'ctx>) {
    drop_pointer(ctx, ptr);
}

/// Release the heap BOXES of a struct's aggregate fields — after a
/// user `drop` method ran. The convention: the user drop owns field
/// CONTENTS (std Set's drop tears down its inner map; user drops
/// release what they own); the glue owns the BOXES — mallocs made by
/// box_struct_field_value that no user-visible pointer can name.
/// Without this pass every struct with a user `drop` and a Map/Set/
/// Array/struct field would leak its field boxes.
fn release_struct_field_boxes<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    ptr: inkwell::values::PointerValue<'ctx>,
    struct_name: &str,
    fields: &[(String, doo_core::types::TypeId)],
) {
    let Some(struct_type) = ctx.lookup_struct_type(struct_name) else {
        return;
    };
    for (idx, (_field_name, field_type_id)) in fields.iter().enumerate() {
        let physical_idx = ctx.physical_field_index(struct_name, idx);
        let field_kind = ctx.get_type_kind(*field_type_id);
        // Str fields are plain char* pointers the user drop has no way
        // to release (no user-visible free intrinsic) — the glue owns
        // them, exactly like the field boxes.
        if matches!(field_kind, Some(TypeKind::Str)) {
            if let Ok(field_ptr) = (unsafe {
                ctx.builder.build_gep(
                    struct_type,
                    ptr,
                    &[
                        ctx.context.i32_type().const_zero(),
                        ctx.context.i32_type().const_int(physical_idx as u64, false),
                    ],
                    "relbox_str",
                )
            }) {
                if let Ok(s) = ctx.builder.build_load(ctx.ptr_type(), field_ptr, "relstr_val") {
                    if s.is_pointer_value() {
                        drop_pointer(ctx, s.into_pointer_value());
                    }
                }
            }
            continue;
        }
        // Only the boxed aggregate kinds. Std container struct
        // specializations hold raw words (Array/Map: all Int fields —
        // skipped); a Set's `m` field IS a Map-kind box (freed here);
        // std Array specializations' `data` is an Int word, not a box.
        let is_boxed_aggregate = match &field_kind {
            Some(TypeKind::Map { .. }) | Some(TypeKind::Set { .. }) => true,
            Some(TypeKind::Array { .. }) => true,
            Some(TypeKind::Struct { .. }) => {
                // Struct fields are boxed — except std container
                // specializations (their drop owns the whole layout).
                match ctx.type_registry.struct_type_args(*field_type_id) {
                    Some((origin, _)) if origin == doo_core::constants::STD_ARRAY_TYPE => false,
                    Some((origin, _)) if origin == doo_core::constants::STD_MAP_TYPE => false,
                    Some((origin, _)) if origin == "Set" => false,
                    _ => true,
                }
            }
            _ => false,
        };
        if !is_boxed_aggregate {
            continue;
        }
        let Ok(field_ptr) = (unsafe {
            ctx.builder.build_gep(
                struct_type,
                ptr,
                &[
                    ctx.context.i32_type().const_zero(),
                    ctx.context.i32_type().const_int(physical_idx as u64, false),
                ],
                "relbox_field",
            )
        }) else {
            continue;
        };
        let Ok(field_val) = ctx.builder.build_load(ctx.ptr_type(), field_ptr, "relbox_val") else {
            continue;
        };
        let as_ptr = |ctx: &mut CodegenContext<'ctx>,
                      v: BasicValueEnum<'ctx>|
         -> Option<inkwell::values::PointerValue<'ctx>> {
            if v.is_pointer_value() {
                Some(v.into_pointer_value())
            } else if v.is_int_value() {
                ctx.builder
                    .build_int_to_ptr(v.into_int_value(), ctx.ptr_type(), "relbox_i2p")
                    .ok()
            } else {
                None
            }
        };
        // A Set-kind field's box contains a set { m: *mapbox } — the
        // inner m box is also glue-owned (the user drop ran the
        // contents). Release both, contents untouched.
        if let Some(TypeKind::Set { element }) = &field_kind {
            let elem_name = ctx.type_registry.display_name(*element);
            let set_struct_name = crate::context::set_spec_name(elem_name);
            let set_ty = ctx.get_or_build_struct_type(&set_struct_name);
            if let (Some(box_ptr), Some(set_ty)) = (as_ptr(ctx, field_val), set_ty) {
                let m_field = unsafe {
                    ctx.builder.build_gep(
                        set_ty,
                        box_ptr,
                        &[
                            ctx.context.i32_type().const_zero(),
                            ctx.context.i32_type().const_zero(),
                        ],
                        "relbox_set_m",
                    )
                };
                if let Ok(m_field) = m_field {
                    if let Ok(m) = ctx.builder.build_load(ctx.ptr_type(), m_field, "relbox_m") {
                        if let Some(m_ptr) = as_ptr(ctx, m) {
                            drop_pointer(ctx, m_ptr);
                        }
                    }
                }
                drop_pointer(ctx, box_ptr);
            }
            continue;
        }
        // A struct-valued field's box holds a WHOLE nested value: run
        // its own drop glue (user drop, then its fields' boxes and
        // strings) and release the box. A bare drop_pointer here freed
        // only the box and leaked everything the nested struct owned
        // (the `??` fallback loser's nested Str tag).
        if let Some(TypeKind::Struct { def }) = &field_kind {
            let nested_name = def.name.resolve().to_string();
            let nested_fields: Vec<(String, doo_core::types::TypeId)> = def
                .fields
                .iter()
                .map(|f| (f.name.resolve().to_string(), f.type_id))
                .collect();
            if let Some(p) = as_ptr(ctx, field_val) {
                drop_struct_box(ctx, p, Some(*field_type_id), &nested_name, &nested_fields);
            }
            continue;
        }
        if let Some(p) = as_ptr(ctx, field_val) {
            drop_pointer(ctx, p);
        }
    }
}

/// Drop one struct box: the user `drop` method when the type
/// declares one (which replaces the generic field glue — the std
/// convention), else the compiler-generated field drops — then the
/// box release in both cases. One malloc, one free.
pub(crate) fn drop_struct_box<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    box_ptr: inkwell::values::PointerValue<'ctx>,
    ty: Option<doo_core::types::TypeId>,
    struct_name: &str,
    fields: &[(String, doo_core::types::TypeId)],
) {
    // BOX semantics: the bytes were heap-allocated by a container
    // boundary (struct field, enum payload, tuple element) — release
    // the box after the drops.
    if let Some(ty) = ty {
        if let Some(fn_name) = struct_drop_fn_name(ctx, ty, struct_name) {
            if let Some(f) = ctx.module.get_function(&fn_name) {
                let _ = ctx.builder.build_call(f, &[box_ptr.into()], "drop_struct_user");
                // The user drop owns field CONTENTS; the glue releases
                // the field BOXES it allocated, then this box.
                release_struct_field_boxes(ctx, box_ptr, struct_name, fields);
                drop_pointer(ctx, box_ptr);
                return;
            }
        }
    }
    drop_struct(ctx, box_ptr, struct_name, fields, true);
}

/// Drop a struct VALUE in its stack slot: the user `drop` method when
/// declared, else the generic field drops. The slot itself is an
/// alloca — never freed. (Struct values live in stack slots since the
/// value ABI change; only container boundaries box them, and those
/// go through `drop_struct_box`.)
fn drop_struct_slot<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    slot_ptr: inkwell::values::PointerValue<'ctx>,
    ty: Option<doo_core::types::TypeId>,
    struct_name: &str,
    fields: &[(String, doo_core::types::TypeId)],
) {
    if let Some(ty) = ty {
        if let Some(fn_name) = struct_drop_fn_name(ctx, ty, struct_name) {
            if let Some(f) = ctx.module.get_function(&fn_name) {
                let _ = ctx.builder.build_call(f, &[slot_ptr.into()], "drop_struct_user");
                // The user drop owns field CONTENTS; the glue releases
                // the field BOXES it allocated.
                release_struct_field_boxes(ctx, slot_ptr, struct_name, fields);
                return;
            }
        }
    }
    drop_struct(ctx, slot_ptr, struct_name, fields, false);
}

/// Drop a struct by dropping each field. `free_self` releases the
/// struct's own memory — only when that memory is a heap box; a stack
/// slot is never freed.
fn drop_struct<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    ptr: inkwell::values::PointerValue<'ctx>,
    struct_name: &str,
    fields: &[(String, doo_core::types::TypeId)],
    free_self: bool,
) {
    // Null check
    let is_null = match ctx.builder.build_is_null(ptr, "struct_is_null") {
        Ok(v) => v,
        Err(_) => return,
    };

    let current_block = match ctx.builder.get_insert_block() {
        Some(b) => b,
        None => return,
    };
    let func = match current_block.get_parent() {
        Some(f) => f,
        None => return,
    };

    let drop_block = ctx.context.append_basic_block(func, "drop_struct");
    let continue_block = ctx.context.append_basic_block(func, "drop_struct_continue");

    if ctx
        .builder
        .build_conditional_branch(is_null, continue_block, drop_block)
        .is_err()
    {
        return;
    }

    // Drop block: drop each field, then free struct
    ctx.builder.position_at_end(drop_block);

    // Get struct type if available
    if let Some(struct_type) = ctx.lookup_struct_type(struct_name) {
        // Clone fields to avoid borrow issues
        let fields_copy: Vec<_> = fields.to_vec();

        // Drop each field that needs cleanup
        for (idx, (field_name, field_type_id)) in fields_copy.iter().enumerate() {
            // Apply P06 logical→physical field remapping
            let physical_idx = ctx.physical_field_index(struct_name, idx);
            let field_kind = ctx.get_type_kind(*field_type_id);

            // Only drop pointer/heap-allocated fields
            let needs_drop = matches!(
                field_kind,
                Some(TypeKind::Str)
                    | Some(TypeKind::Array { .. })
                    | Some(TypeKind::Map { .. })
                    | Some(TypeKind::Set { .. })
                    | Some(TypeKind::Struct { .. })
                    | Some(TypeKind::Optional { .. })
            );

            if needs_drop {
                // Get field pointer using physical index (P06 remapped)
                let field_ptr = unsafe {
                    match ctx.builder.build_gep(
                        struct_type,
                        ptr,
                        &[
                            ctx.context.i32_type().const_zero(),
                            ctx.context.i32_type().const_int(physical_idx as u64, false),
                        ],
                        &format!("field_{}", field_name),
                    ) {
                        Ok(p) => p,
                        Err(_) => continue,
                    }
                };

                // Optional fields are INLINE tagged pairs — the drop
                // takes the pair's address (field_ptr) directly; the
                // loaded value is a struct, never a pointer, and the
                // payload would leak if skipped.
                if let Some(TypeKind::Optional { inner }) = field_kind {
                    drop_optional(ctx, field_ptr, inner);
                    continue;
                }

                // Load field value
                let field_llvm_type = ctx.get_llvm_type(*field_type_id);
                let field_val =
                    match ctx
                        .builder
                        .build_load(field_llvm_type, field_ptr, "field_val")
                    {
                        Ok(v) => v,
                        Err(_) => continue,
                    };

                if field_val.is_pointer_value() {
                    let field_ptr_val = field_val.into_pointer_value();

                    // Recursively drop based on field type.
                    //
                    // Aggregate struct fields (Map/Set/Array/struct)
                    // are stored as HEAP BOXES (box_struct_field_value
                    // at every store path) — after the contents drop,
                    // the box itself is released: one malloc, one free.
                    match field_kind {
                        Some(TypeKind::Str) => {
                            // Struct-held strings are OWNED: every
                            // construction path (literal, field set,
                            // clone) stores a fresh clone. Free it.
                            free_ptr(ctx, field_ptr_val);
                        }
                        Some(TypeKind::Struct { def }) => {
                            // Specializations of the std Array generic
                            // struct are the [T] collection: drop through
                            // the std specialization, not the generic
                            // field recursion.
                            let std_array_elem = ctx
                                .type_registry
                                .struct_type_args(*field_type_id)
                                .and_then(|(origin, args)| {
                                    if origin == doo_core::constants::STD_ARRAY_TYPE {
                                        args.first().copied()
                                    } else {
                                        None
                                    }
                                });
                            if let Some(elem) = std_array_elem {
                                drop_std_array_at(ctx, field_ptr_val, elem);
                                // The Array struct itself was boxed into
                                // the field — release the box.
                                drop_pointer(ctx, field_ptr_val);
                            } else {
                                let nested_name = def.name.resolve().to_string();
                                // Extract just name and type for nested drop_struct
                                let nested_pairs: Vec<_> = def
                                    .fields
                                    .iter()
                                    .map(|f| (f.name.resolve().to_string(), f.type_id))
                                    .collect();
                                drop_struct_box(
                                    ctx,
                                    field_ptr_val,
                                    Some(*field_type_id),
                                    &nested_name,
                                    &nested_pairs,
                                );
                            }
                        }
                        Some(TypeKind::Array { element }) => {
                            // std [T] field: run the std drop specialization
                            // (the builtin layout differs from std Array),
                            // then release the field box.
                            drop_std_array_at(ctx, field_ptr_val, element);
                            drop_pointer(ctx, field_ptr_val);
                        }
                        Some(TypeKind::Map { key, value }) => {
                            drop_map(ctx, field_ptr_val, key, value);
                            // The map struct was boxed into the field —
                            // release the box (the R1 field-box leak).
                            drop_pointer(ctx, field_ptr_val);
                        }
                        Some(TypeKind::Set { element }) => {
                            // A set field: contents + its inner m box
                            // through the full set drop, then the set's
                            // own field box.
                            drop_std_set_at(ctx, field_ptr_val, element);
                            drop_pointer(ctx, field_ptr_val);
                        }
                        _ => drop_pointer(ctx, field_ptr_val),
                    }
                }
            }
        }
    }

    // Free the struct itself — box allocations only, never slots.
    if free_self {
        let free_fn = get_or_declare_free(ctx);
        let _ = ctx.builder.build_call(free_fn, &[ptr.into()], "");
    }
    let _ = ctx.builder.build_unconditional_branch(continue_block);

    // Continue block
    ctx.builder.position_at_end(continue_block);
}

/// Drop an array by dropping each element (if element type needs cleanup), then freeing.
/// Array layout: [length: i64][capacity: i64][data...]
/// We store the DATA pointer, so we need to go back 16 bytes to get the header.
fn drop_array<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    ptr: inkwell::values::PointerValue<'ctx>,
    element_type: doo_core::types::TypeId,
) {
    use crate::layout::get_array_length_from_data;

    // CRITICAL: Check if data pointer is null BEFORE calculating header pointer!
    let is_null = match ctx.builder.build_is_null(ptr, "arr_data_is_null") {
        Ok(v) => v,
        Err(_) => return,
    };

    let current_block = match ctx.builder.get_insert_block() {
        Some(b) => b,
        None => return,
    };
    let func = match current_block.get_parent() {
        Some(f) => f,
        None => return,
    };

    let free_block = ctx.context.append_basic_block(func, "drop_arr_free");
    let continue_block = ctx.context.append_basic_block(func, "drop_arr_continue");

    if ctx
        .builder
        .build_conditional_branch(is_null, continue_block, free_block)
        .is_err()
    {
        return;
    }

    ctx.builder.position_at_end(free_block);

    // Check if elements need dropping (non-primitive pointer types)
    let type_kind = ctx.get_type_kind(element_type);
    let needs_element_drop = matches!(
        type_kind,
        Some(TypeKind::Str)
            | Some(TypeKind::Array { .. })
            | Some(TypeKind::Map { .. })
            | Some(TypeKind::Struct { .. })
            | Some(TypeKind::Optional { .. })
    );

    if needs_element_drop {
        // Get array length and iterate elements
        let i64_type = ctx.context.i64_type();
        let ptr_type = ctx.ptr_type();

        // Use ACTUAL element size from the type registry — fat strings are 16 bytes,
        // primitives are 8 bytes. Hardcoding 8 causes the loop to read the i64
        // length field of a fat string as a pointer → crash on free().
        let elem_llvm_ty = ctx.get_llvm_type(element_type);
        let elem_size = elem_llvm_ty
            .size_of()
            .unwrap_or_else(|| i64_type.const_int(8, false));

        if let Some(arr_len) = get_array_length_from_data(ctx, ptr) {
            // Create element drop loop
            let loop_body = ctx.context.append_basic_block(func, "arr_drop_loop");
            let loop_end = ctx.context.append_basic_block(func, "arr_drop_done");

            let has_elements = ctx
                .builder
                .build_int_compare(
                    inkwell::IntPredicate::SGT,
                    arr_len,
                    i64_type.const_zero(),
                    "has_elems",
                )
                .unwrap_or_else(|_| ctx.context.bool_type().const_zero());

            let loop_preheader = ctx.builder.get_insert_block().unwrap_or(free_block);
            let _ = ctx
                .builder
                .build_conditional_branch(has_elements, loop_body, loop_end);

            // Loop body
            ctx.builder.position_at_end(loop_body);
            let idx_phi = match ctx.builder.build_phi(i64_type, "drop_idx") {
                Ok(p) => p,
                Err(_) => {
                    ctx.builder.position_at_end(loop_end);
                    // Fall through to free
                    let i8_type = ctx.context.i8_type();
                    let i32_type = ctx.context.i32_type();
                    let header_ptr = unsafe {
                        ctx.builder
                            .build_gep(
                                i8_type,
                                ptr,
                                &[i32_type.const_int((-16i64) as u64, true)],
                                "arr_header_ptr",
                            )
                            .ok()
                    };
                    if let Some(hp) = header_ptr {
                        let free_fn = get_or_declare_free(ctx);
                        let _ = ctx.builder.build_call(free_fn, &[hp.into()], "");
                    }
                    let _ = ctx.builder.build_unconditional_branch(continue_block);
                    ctx.builder.position_at_end(continue_block);
                    return;
                }
            };
            idx_phi.add_incoming(&[(&i64_type.const_zero(), loop_preheader)]);
            let idx = idx_phi.as_basic_value().into_int_value();

            // Load element at ptr + idx * 8
            let offset = ctx
                .builder
                .build_int_mul(idx, elem_size, "elem_offset")
                .unwrap_or(i64_type.const_zero());
            let elem_ptr = unsafe {
                match ctx
                    .builder
                    .build_gep(ctx.context.i8_type(), ptr, &[offset], "elem_ptr")
                {
                    Ok(p) => p,
                    Err(_) => {
                        let _ = ctx.builder.build_unconditional_branch(loop_end);
                        ctx.builder.position_at_end(loop_end);
                        // Fall through to header free below
                        let i8_type = ctx.context.i8_type();
                        let i32_type = ctx.context.i32_type();
                        let header_ptr = unsafe {
                            ctx.builder
                                .build_gep(
                                    i8_type,
                                    ptr,
                                    &[i32_type.const_int((-16i64) as u64, true)],
                                    "arr_header_ptr",
                                )
                                .ok()
                        };
                        if let Some(hp) = header_ptr {
                            let free_fn = get_or_declare_free(ctx);
                            let _ = ctx.builder.build_call(free_fn, &[hp.into()], "");
                        }
                        let _ = ctx.builder.build_unconditional_branch(continue_block);
                        ctx.builder.position_at_end(continue_block);
                        return;
                    }
                }
            };
            // Load element using its ACTUAL LLVM type (handles fat strings { ptr, i64 })
            let elem_llvm_ty = ctx.get_llvm_type(element_type);
            if let Ok(elem_val) = ctx.builder.build_load(elem_llvm_ty, elem_ptr, "elem_val") {
                // Extract pointer — handles plain pointer, fat string, and i64
                let elem_ptr_val = if elem_val.is_pointer_value() {
                    elem_val.into_pointer_value()
                } else if elem_val.is_struct_value() {
                    // Fat string { ptr, i64 } — extract ptr field (index 0)
                    match ctx.builder.build_extract_value(
                        elem_val.into_struct_value(),
                        0,
                        "drop_str_ptr",
                    ) {
                        Ok(v) if v.is_pointer_value() => v.into_pointer_value(),
                        Ok(v) if v.is_int_value() => ctx
                            .builder
                            .build_int_to_ptr(v.into_int_value(), ptr_type, "drop_i2p")
                            .ok()
                            .unwrap_or(ptr_type.const_null()),
                        _ => ptr_type.const_null(),
                    }
                } else if elem_val.is_int_value() {
                    ctx.builder
                        .build_int_to_ptr(elem_val.into_int_value(), ptr_type, "drop_i2p")
                        .ok()
                        .unwrap_or(ptr_type.const_null())
                } else {
                    ptr_type.const_null()
                };
                // Drop based on element type
                match &type_kind {
                    Some(TypeKind::Str) => drop_string(ctx, elem_ptr_val),
                    Some(TypeKind::Struct { def }) => {
                        let sname = def.name.resolve().to_string();
                        let pairs: Vec<_> = def
                            .fields
                            .iter()
                            .map(|f| (f.name.resolve().to_string(), f.type_id))
                            .collect();
                        // Buffer elements are stored inline — the
                        // element pointer addresses the buffer, never
                        // a heap box to free.
                        drop_struct(ctx, elem_ptr_val, &sname, &pairs, false);
                    }
                    Some(TypeKind::Array { element }) => {
                        drop_array(ctx, elem_ptr_val, *element);
                    }
                    Some(TypeKind::Map { key, value }) => {
                        drop_map(ctx, elem_ptr_val, *key, *value);
                    }
                    Some(TypeKind::Optional { inner }) => {
                        drop_optional(ctx, elem_ptr_val, *inner);
                    }
                    _ => drop_pointer(ctx, elem_ptr_val),
                }
            }

            // Get the current block (may have changed due to recursive drops)
            let loop_back = ctx.builder.get_insert_block().unwrap_or(loop_body);

            // Increment index
            let next_idx = ctx
                .builder
                .build_int_add(idx, i64_type.const_int(1, false), "next_idx")
                .unwrap_or(i64_type.const_zero());
            idx_phi.add_incoming(&[(&next_idx, loop_back)]);

            let continue_loop = ctx
                .builder
                .build_int_compare(inkwell::IntPredicate::SLT, next_idx, arr_len, "cont_loop")
                .unwrap_or_else(|_| ctx.context.bool_type().const_zero());
            let _ = ctx
                .builder
                .build_conditional_branch(continue_loop, loop_body, loop_end);

            // After loop: free
            ctx.builder.position_at_end(loop_end);
        }
    }

    // Free the header allocation (data_ptr - 16)
    let i8_type = ctx.context.i8_type();
    let i32_type = ctx.context.i32_type();

    let header_ptr = match unsafe {
        ctx.builder.build_gep(
            i8_type,
            ptr,
            &[i32_type.const_int((-16i64) as u64, true)],
            "arr_header_ptr",
        )
    } {
        Ok(p) => p,
        Err(_) => {
            ctx.builder.position_at_end(continue_block);
            return;
        }
    };

    let free_fn = get_or_declare_free(ctx);
    let _ = ctx.builder.build_call(free_fn, &[header_ptr.into()], "");
    let _ = ctx.builder.build_unconditional_branch(continue_block);

    ctx.builder.position_at_end(continue_block);
}

/// Drop a Map value through the std specialization
/// `_method_Map_drop__<K>_<V>` — every key and value drops exactly
/// once inside library code; the compiler only dispatches.
pub(crate) fn drop_map<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    ptr: inkwell::values::PointerValue<'ctx>,
    key_type: doo_core::types::TypeId,
    value_type: doo_core::types::TypeId,
) {
    let key_name = ctx.type_registry.display_name(key_type);
    let value_name = ctx.type_registry.display_name(value_type);
    let fn_name = doo_core::constants::mangle_specialization(
        &doo_core::constants::mangle_method(doo_core::constants::STD_MAP_TYPE, "drop"),
        &[key_name, value_name],
    );
    let f = ctx.module.get_function(&fn_name).unwrap_or_else(|| {
        let ptr_ty = ctx.ptr_type();
        let fn_ty = ctx.context.void_type().fn_type(&[ptr_ty.into()], false);
        ctx.module.add_function(&fn_name, fn_ty, None)
    });
    let _ = ctx.builder.build_call(f, &[ptr.into()], "drop_std_map");
}

/// Drop a pointer value based on its TypeKind (used by map/array element iteration).
fn drop_by_type_kind<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    ptr: inkwell::values::PointerValue<'ctx>,
    kind: &Option<TypeKind>,
    ty: Option<doo_core::types::TypeId>,
) {
    match kind {
        Some(TypeKind::Str) => drop_string(ctx, ptr),
        Some(TypeKind::Struct { def }) => {
            let sname = def.name.resolve().to_string();
            let pairs: Vec<_> = def
                .fields
                .iter()
                .map(|f| (f.name.resolve().to_string(), f.type_id))
                .collect();
            drop_struct_box(ctx, ptr, ty, &sname, &pairs);
        }
        Some(TypeKind::Array { element }) => drop_array(ctx, ptr, *element),
        Some(TypeKind::Map { key, value }) => drop_map(ctx, ptr, *key, *value),
        Some(TypeKind::Set { element }) => drop_std_set_at(ctx, ptr, *element),
        Some(TypeKind::Optional { inner }) => drop_optional(ctx, ptr, *inner),
        _ => drop_pointer(ctx, ptr),
    }
}

/// Drop an Optional: the tagged pair {tag: Int, payload: T} lives in
/// the slot `ptr`. When the tag is 1 the payload drops exactly once
/// through its own glue (the pair itself is inline — never freed here).
fn drop_optional<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    ptr: inkwell::values::PointerValue<'ctx>,
    inner_type: doo_core::types::TypeId,
) {
    let i64_type = ctx.context.i64_type();
    let payload_ty = ctx.get_llvm_type(inner_type);
    let pair_ty = ctx
        .context
        .struct_type(&[i64_type.into(), payload_ty.into()], false);

    let Ok(tag_ptr) = ctx.builder.build_struct_gep(pair_ty, ptr, 0, "opt_tag_ptr") else {
        return;
    };
    let Ok(tag) = ctx.builder.build_load(i64_type, tag_ptr, "opt_tag") else {
        return;
    };
    let tag = tag.into_int_value();
    // `tag` is loaded from the pair's first field as i64.
    let is_some = match ctx.builder.build_int_compare(
        inkwell::IntPredicate::NE,
        tag,
        tag.get_type().const_zero(),
        "opt_is_some",
    ) {
        Ok(v) => v,
        Err(_) => return,
    };

    let current_block = match ctx.builder.get_insert_block() {
        Some(b) => b,
        None => return,
    };
    let func = match current_block.get_parent() {
        Some(f) => f,
        None => return,
    };
    let drop_block = ctx.context.append_basic_block(func, "opt_drop_payload");
    let skip_block = ctx.context.append_basic_block(func, "opt_drop_end");

    if ctx
        .builder
        .build_conditional_branch(is_some, drop_block, skip_block)
        .is_err()
    {
        return;
    }

    ctx.builder.position_at_end(drop_block);
    if let Ok(payload_ptr) = ctx.builder.build_struct_gep(pair_ty, ptr, 1, "opt_payload_ptr") {
        // A ptr-like payload (Str/struct/collection) stores the value
        // as a POINTER in the pair — load it and drop at the address
        // it names. Only a scalar payload lives inline at the field.
        if payload_ty.is_pointer_type() {
            let Ok(inner) = ctx.builder.build_load(
                payload_ty.into_pointer_type(),
                payload_ptr,
                "opt_payload_slot",
            ) else {
                return;
            };
            let inner_ptr = inner.into_pointer_value();
            if matches!(
                ctx.get_type_kind(inner_type),
                Some(doo_core::types::TypeKind::Str)
            ) {
                // A Str payload's pointer value IS the owned string —
                // free it directly. (emit_drop_at expects an address
                // OF a slot; feeding it the char* dereferenced the
                // string's own bytes and freed garbage.)
                free_ptr(ctx, inner_ptr);
            } else {
                emit_drop_at(ctx, inner_ptr, inner_type);
            }
            // Struct/collection payloads were boxed when the Option
            // was built (an escaping stack slot would dangle) — the
            // pair is the owner; release the box after the drop glue.
            if matches!(
                ctx.get_type_kind(inner_type),
                Some(doo_core::types::TypeKind::Struct { .. })
                    | Some(doo_core::types::TypeKind::Array { .. })
                    | Some(doo_core::types::TypeKind::Map { .. })
                    | Some(doo_core::types::TypeKind::Set { .. })
            ) {
                let free_fn = ctx
                    .module
                    .get_function(doo_core::constants::ffi_names::FREE)
                    .unwrap_or_else(|| {
                        let ptr_ty = ctx.ptr_type();
                        let fn_ty = ctx.context.void_type().fn_type(&[ptr_ty.into()], false);
                        ctx.module
                            .add_function(doo_core::constants::ffi_names::FREE, fn_ty, None)
                    });
                let _ = ctx.builder.build_call(free_fn, &[inner_ptr.into()], "opt_box_free");
            }
        } else {
            emit_drop_at(ctx, payload_ptr, inner_type);
        }
    }
    ctx.builder.build_unconditional_branch(skip_block).ok();

    ctx.builder.position_at_end(skip_block);
}

/// Free a heap pointer (null-tolerant): the one deallocation path.
pub(crate) fn free_ptr<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    ptr: inkwell::values::PointerValue<'ctx>,
) {
    let free_fn = ctx
        .module
        .get_function(doo_core::constants::ffi_names::FREE)
        .unwrap_or_else(|| {
            let fn_ty = ctx.context.void_type().fn_type(&[ctx.ptr_type().into()], false);
            ctx.module
                .add_function(doo_core::constants::ffi_names::FREE, fn_ty, None)
        });
    let _ = ctx.builder.build_call(free_fn, &[ptr.into()], "free_str");
}

pub(crate) fn emit_drop_range_glue<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    ty: doo_core::types::TypeId,
    addr: inkwell::values::IntValue<'ctx>,
    start: inkwell::values::IntValue<'ctx>,
    end: inkwell::values::IntValue<'ctx>,
) -> Option<()> {
    // The element's MEMORY representation: struct elements are inline
    // aggregates — the stride must be the aggregate size, not the
    // pointer value representation (8 bytes).
    let elem = ctx.get_llvm_memory_type(ty);
    let sz = elem.size_of()?;
    let base = ctx
        .builder
        .build_int_to_ptr(addr, ctx.ptr_type(), "dr_base")
        .ok()?;
    let current_fn = ctx.builder.get_insert_block()?.get_parent()?;
    let loop_bb = ctx.context.append_basic_block(current_fn, "dr_loop");
    let body_bb = ctx.context.append_basic_block(current_fn, "dr_body");
    let end_bb = ctx.context.append_basic_block(current_fn, "dr_end");

    let i_alloca = ctx.alloca_in_entry_block(ctx.i64_type(), "dr_i")?;
    ctx.builder.build_store(i_alloca, start).ok()?;
    ctx.builder.build_unconditional_branch(loop_bb).ok()?;

    ctx.builder.position_at_end(loop_bb);
    let i = ctx
        .builder
        .build_load(ctx.i64_type(), i_alloca, "dr_i")
        .ok()?
        .into_int_value();
    let cond = ctx
        .builder
        .build_int_compare(inkwell::IntPredicate::SLT, i, end, "dr_cond")
        .ok()?;
    ctx.builder
        .build_conditional_branch(cond, body_bb, end_bb)
        .ok()?;

    ctx.builder.position_at_end(body_bb);
    let elem_ptr = unsafe { ctx.builder.build_gep(elem, base, &[i], "dr_elem") }.ok()?;
    emit_drop_at(ctx, elem_ptr, ty);
    let next = ctx
        .builder
        .build_int_add(i, ctx.i64_type().const_int(1, false), "dr_next")
        .ok()?;
    ctx.builder.build_store(i_alloca, next).ok()?;
    ctx.builder.build_unconditional_branch(loop_bb).ok()?;

    ctx.builder.position_at_end(end_bb);
    Some(())
}

/// Run the std Array drop specialization on a raw Array box pointer.
/// No-op when the specialization is not in the module (the element type
/// never appeared in the program).
pub(crate) fn drop_std_array_at<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    arr: inkwell::values::PointerValue<'ctx>,
    element: doo_core::types::TypeId,
) {
    let elem_name = ctx.type_registry.display_name(element);
    let fn_name = doo_core::constants::mangle_specialization(
        &doo_core::constants::mangle_method(doo_core::constants::STD_ARRAY_TYPE, "drop"),
        &[elem_name],
    );
    if let Some(f) = ctx.module.get_function(&fn_name) {
        let _ = ctx.builder.build_call(f, &[arr.into()], "drop_std_array");
    }
}

/// Mangled drop-method name for a struct type. Generic-struct
/// specializations (e.g. Array__Int) resolve to the specialized method
/// name (_method_Origin_drop__Args), plain structs to _method_{Name}_drop.
fn struct_drop_fn_name(
    ctx: &CodegenContext<'_>,
    ty: doo_core::types::TypeId,
    struct_name: &str,
) -> Option<String> {
    if let Some((origin, args)) = ctx.type_registry.struct_type_args(ty) {
        let arg_names: Vec<String> = args
            .iter()
            .map(|a| ctx.type_registry.display_name(*a))
            .collect();
        return Some(doo_core::constants::mangle_specialization(
            &doo_core::constants::mangle_method(&origin, "drop"),
            &arg_names,
        ));
    }
    // A bare generic TEMPLATE type (`let a: Array = f()` — a function
    // whose bare `-> Array` return erases the element type): only the
    // mangled SPECIALIZATIONS exist in the module, never the plain
    // name, so the lookup silently failed and the drop glue lowered
    // to an empty no-op shell — the buffer (and its elements)
    // leaked. The unparameterized runtime form is the __Any
    // specialization (std literals construct via new__Any); fall
    // back to its drop so the storage is still released.
    let plain = doo_core::constants::mangle_method(struct_name, "drop");
    if ctx.module.get_function(&plain).is_some() {
        return Some(plain);
    }
    let any_spec = doo_core::constants::mangle_specialization(
        &plain,
        &["Any".to_string()],
    );
    if ctx.module.get_function(&any_spec).is_some() {
        return Some(any_spec);
    }
    Some(plain)
}

pub(crate) fn emit_drop_at<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    ptr: inkwell::values::PointerValue<'ctx>,
    ty: doo_core::types::TypeId,
) {
    let Some(kind) = ctx.get_type_kind(ty) else {
        return;
    };
    match &kind {
        TypeKind::Int
        | TypeKind::Bool
        | TypeKind::Char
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
        | TypeKind::Void
        | TypeKind::Never => {}

        TypeKind::Str => {
            // BUFFER-stored strings are OWNED: Ptr.Write deep-clones
            // on store (map keys/values, array elements), so this
            // slot's bytes are a private heap copy. Free it. (Local
            // BINDINGS keep the provenance rule — see emit_drop.)
            let s = match ctx.builder.build_load(ctx.ptr_type(), ptr, "drop_str") {
                Ok(v) => v.into_pointer_value(),
                Err(_) => return,
            };
            free_ptr(ctx, s);
        }

        TypeKind::Array { element } => {
            // Elements are stored INLINE in the buffer: `ptr` already
            // addresses the nested Array's slot — run the std drop
            // specialization on it directly.
            drop_std_array_at(ctx, ptr, *element);
        }

        TypeKind::Map { key, value } => {
            // Map values travel as pointers to their struct slot —
            // the std drop specialization runs the table teardown.
            drop_map(ctx, ptr, *key, *value);
        }

        TypeKind::Set { element } => {
            // A set stored INLINE in a buffer (map value, array
            // element): the { m: *mapbox } struct — the std Set drop
            // spec runs the contents, then the m box is released.
            drop_std_set_at(ctx, ptr, *element);
        }

        TypeKind::Optional { inner } => {
            // The tagged pair {tag, payload} — `ptr` addresses the
            // pair; payload drops only when the tag is set.
            drop_optional(ctx, ptr, *inner);
        }

        TypeKind::Struct { def } => {
            // Elements are stored INLINE in the buffer: `ptr` addresses
            // the element itself. Run the user drop method if present
            // (which replaces the generic field glue), else the generic
            // field drop. The element slot is never freed.
            let fields: Vec<(String, doo_core::types::TypeId)> = def
                .fields
                .iter()
                .map(|f| (f.name.resolve().to_string(), f.type_id))
                .collect();
            drop_struct_slot(ctx, ptr, Some(ty), def.name.resolve(), &fields);
        }
        _ => {}
    }
}

pub(crate) fn emit_clone_range_glue<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    ty: doo_core::types::TypeId,
    src: inkwell::values::IntValue<'ctx>,
    dst: inkwell::values::IntValue<'ctx>,
    count: inkwell::values::IntValue<'ctx>,
) -> Option<()> {
    // The element's MEMORY representation: struct/collection
    // elements are inline aggregates — the stride must be the
    // aggregate size.
    let elem = ctx.get_llvm_memory_type(ty);
    let sz = elem.size_of()?;
    let kind = ctx.get_type_kind(ty);

    let is_copy = kind
        .as_ref()
        .map(|k| {
            matches!(
                k,
                TypeKind::Int
                    | TypeKind::Bool
                    | TypeKind::Char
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
            )
        })
        .unwrap_or(true);

    let src_ptr = ctx
        .builder
        .build_int_to_ptr(src, ctx.ptr_type(), "cr_src")
        .ok()?;
    let dst_ptr = ctx
        .builder
        .build_int_to_ptr(dst, ctx.ptr_type(), "cr_dst")
        .ok()?;

    if is_copy {
        let bytes = ctx.builder.build_int_mul(count, sz, "cr_bytes").ok()?;
        let memcpy = ctx
            .module
            .get_function(doo_core::constants::ffi_names::MEMCPY)
            .unwrap_or_else(|| {
                let p = ctx.ptr_type();
                let fn_ty = ctx
                    .context
                    .void_type()
                    .fn_type(&[p.into(), p.into(), ctx.i64_type().into()], false);
                ctx.module
                    .add_function(doo_core::constants::ffi_names::MEMCPY, fn_ty, None)
            });
        ctx.builder
            .build_call(
                memcpy,
                &[dst_ptr.into(), src_ptr.into(), bytes.into()],
                "cr_copy",
            )
            .ok()?;
        return Some(());
    }

    let current_fn = ctx.builder.get_insert_block()?.get_parent()?;
    let loop_bb = ctx.context.append_basic_block(current_fn, "cr_loop");
    let body_bb = ctx.context.append_basic_block(current_fn, "cr_body");
    let end_bb = ctx.context.append_basic_block(current_fn, "cr_end");

    let i_alloca = ctx.alloca_in_entry_block(ctx.i64_type(), "cr_i")?;
    ctx.builder
        .build_store(i_alloca, ctx.i64_type().const_zero())
        .ok()?;
    ctx.builder.build_unconditional_branch(loop_bb).ok()?;

    ctx.builder.position_at_end(loop_bb);
    let i = ctx
        .builder
        .build_load(ctx.i64_type(), i_alloca, "cr_i")
        .ok()?
        .into_int_value();
    let cond = ctx
        .builder
        .build_int_compare(inkwell::IntPredicate::SLT, i, count, "cr_cond")
        .ok()?;
    ctx.builder
        .build_conditional_branch(cond, body_bb, end_bb)
        .ok()?;

    ctx.builder.position_at_end(body_bb);
    let src_elem = unsafe { ctx.builder.build_gep(elem, src_ptr, &[i], "cr_se") }.ok()?;
    let dst_elem = unsafe { ctx.builder.build_gep(elem, dst_ptr, &[i], "cr_de") }.ok()?;
    let cloned: BasicValueEnum<'ctx> = match &kind {
        Some(TypeKind::Str) => {
            let v = ctx
                .builder
                .build_load(ctx.ptr_type(), src_elem, "cr_str")
                .ok()?;
            clone_string(ctx, v.into_pointer_value())
                .map(|p| p.into())
                .unwrap_or(v)
        }
        // Struct and `[T]` elements are stored INLINE: `src_elem`
        // addresses the value itself. Clone it into a fresh slot, then
        // load the aggregate back out and store it inline at the
        // destination.
        Some(TypeKind::Struct { def }) => {
            let struct_ty = elem.into_struct_type();
            let fields: Vec<(String, doo_core::types::TypeId)> = def
                .fields
                .iter()
                .map(|f| (f.name.resolve().to_string(), f.type_id))
                .collect();
            let cloned_slot =
                clone_struct(ctx, src_elem, def.name.resolve(), &fields)?;
            ctx.builder
                .build_load(struct_ty, cloned_slot, "cr_st_load")
                .ok()?
        }
        Some(TypeKind::Array { element }) => {
            let struct_ty = elem.into_struct_type();
            let cloned_slot = clone_array(ctx, src_elem, *element)?;
            ctx.builder
                .build_load(struct_ty, cloned_slot, "cr_ar_load")
                .ok()?
        }
        // Map-valued elements: a bitwise copy would alias the source
        // map's buffers — both drops would free them (the nested-map
        // clone/clear double free). Deep-clone through the std Map
        // clone and store the fresh descriptor inline.
        Some(TypeKind::Map { key, value }) => {
            let struct_ty = elem.into_struct_type();
            let cloned_slot = clone_map(ctx, src_elem, *key, *value)?;
            ctx.builder
                .build_load(struct_ty, cloned_slot, "cr_map_load")
                .ok()?
        }
        // Set-valued elements: same rule through the std Set clone
        // (which clones the inner map and its element boxes).
        Some(TypeKind::Set { element }) => {
            let struct_ty = elem.into_struct_type();
            let cloned_slot = clone_set(ctx, src_elem, *element)?;
            ctx.builder
                .build_load(struct_ty, cloned_slot, "cr_set_load")
                .ok()?
        }
        _ => ctx.builder.build_load(elem, src_elem, "cr_v").ok()?,
    };
    ctx.builder.build_store(dst_elem, cloned).ok()?;
    let next = ctx
        .builder
        .build_int_add(i, ctx.i64_type().const_int(1, false), "cr_next")
        .ok()?;
    ctx.builder.build_store(i_alloca, next).ok()?;
    ctx.builder.build_unconditional_branch(loop_bb).ok()?;

    ctx.builder.position_at_end(end_bb);
    Some(())
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use doo_core::types::TypeRegistry;
    use doo_mir::sym::sym;
    use doo_mir::Span;
    use inkwell::context::Context;
    use std::sync::Arc;

    #[test]
    fn test_memory_handler_handles() {
        let handler = MemoryHandler;

        // Should handle Move
        let move_instr = MirInstr {
            kind: MirInstrKind::Move {
                dest: sym("x"),
                src: MirOperand::Const(doo_mir::MirConst::Int(42)),
            },
            span: Span::default(),
        };
        assert!(handler.handles(&move_instr));

        // Should handle Copy
        let copy_instr = MirInstr {
            kind: MirInstrKind::Copy {
                dest: sym("x"),
                src: MirOperand::Const(doo_mir::MirConst::Int(42)),
            },
            span: Span::default(),
        };
        assert!(handler.handles(&copy_instr));

        // Should handle Clone
        let clone_instr = MirInstr {
            kind: MirInstrKind::Clone {
                dest: sym("x"),
                src: MirOperand::Const(doo_mir::MirConst::Int(42)),
            },
            span: Span::default(),
        };
        assert!(handler.handles(&clone_instr));

        // Should handle Drop
        let drop_instr = MirInstr {
            kind: MirInstrKind::Drop { value: sym("x") },
            span: Span::default(),
        };
        assert!(handler.handles(&drop_instr));

        // Should handle Assign
        let assign_instr = MirInstr {
            kind: MirInstrKind::Assign {
                dest: sym("x"),
                value: MirOperand::Const(doo_mir::MirConst::Int(42)),
            },
            span: Span::default(),
        };
        assert!(handler.handles(&assign_instr));

        // Should handle Borrow
        let borrow_instr = MirInstr {
            kind: MirInstrKind::Borrow {
                dest: sym("ref_x"),
                src: sym("x"),
                mutable: false,
            },
            span: Span::default(),
        };
        assert!(handler.handles(&borrow_instr));

        // Should NOT handle other instructions (e.g., BinaryOp)
        let binary_op = MirInstr {
            kind: MirInstrKind::BinaryOp {
                dest: sym("y"),
                op: doo_mir::BinaryOp::Add,
                lhs: MirOperand::Const(doo_mir::MirConst::Int(1)),
                rhs: MirOperand::Const(doo_mir::MirConst::Int(2)),
            },
            span: Span::default(),
        };
        assert!(!handler.handles(&binary_op));
    }

    #[test]
    fn test_emit_move_with_constant() {
        let ctx = Context::create();
        let registry = Arc::new(TypeRegistry::new());
        let mut codegen = CodegenContext::new(&ctx, "test", registry);

        let handler = MemoryHandler;

        // Set up a basic block for builder operations
        let fn_type = ctx.void_type().fn_type(&[], false);
        let func = codegen.module.add_function("test_fn", fn_type, None);
        let entry = ctx.append_basic_block(func, "entry");
        codegen.builder.position_at_end(entry);

        // Test Move with integer constant
        let move_instr = MirInstr {
            kind: MirInstrKind::Move {
                dest: sym("x"),
                src: MirOperand::Const(doo_mir::MirConst::Int(42)),
            },
            span: Span::default(),
        };

        let result = handler.emit(&mut codegen, &move_instr);
        assert!(result.is_some());
        assert!(result.unwrap().is_int_value());
    }

    #[test]
    fn test_emit_copy_with_constant() {
        let ctx = Context::create();
        let registry = Arc::new(TypeRegistry::new());
        let mut codegen = CodegenContext::new(&ctx, "test", registry);

        let handler = MemoryHandler;

        // Set up a basic block
        let fn_type = ctx.void_type().fn_type(&[], false);
        let func = codegen.module.add_function("test_fn", fn_type, None);
        let entry = ctx.append_basic_block(func, "entry");
        codegen.builder.position_at_end(entry);

        // Test Copy with float constant
        let copy_instr = MirInstr {
            kind: MirInstrKind::Copy {
                dest: sym("y"),
                src: MirOperand::Const(doo_mir::MirConst::Float(3.14)),
            },
            span: Span::default(),
        };

        let result = handler.emit(&mut codegen, &copy_instr);
        assert!(result.is_some());
        assert!(result.unwrap().is_float_value());
    }

    #[test]
    fn test_emit_clone_with_string() {
        let ctx = Context::create();
        let registry = Arc::new(TypeRegistry::new());
        let mut codegen = CodegenContext::new(&ctx, "test", registry);

        let handler = MemoryHandler;

        // Set up a basic block
        let fn_type = ctx.void_type().fn_type(&[], false);
        let func = codegen.module.add_function("test_fn", fn_type, None);
        let entry = ctx.append_basic_block(func, "entry");
        codegen.builder.position_at_end(entry);

        // Test Clone with string constant - should generate clone code
        let clone_instr = MirInstr {
            kind: MirInstrKind::Clone {
                dest: sym("cloned_str"),
                src: MirOperand::Const(doo_mir::MirConst::Str("hello".to_string())),
            },
            span: Span::default(),
        };

        let result = handler.emit(&mut codegen, &clone_instr);
        assert!(result.is_some());
        // Result should be a pointer (string)
        assert!(result.unwrap().is_pointer_value());
    }

    #[test]
    fn test_emit_drop_nonexistent_var() {
        let ctx = Context::create();
        let registry = Arc::new(TypeRegistry::new());
        let mut codegen = CodegenContext::new(&ctx, "test", registry);

        let handler = MemoryHandler;

        // Set up a basic block
        let fn_type = ctx.void_type().fn_type(&[], false);
        let func = codegen.module.add_function("test_fn", fn_type, None);
        let entry = ctx.append_basic_block(func, "entry");
        codegen.builder.position_at_end(entry);

        // Test Drop on non-existent variable - should not panic
        let drop_instr = MirInstr {
            kind: MirInstrKind::Drop {
                value: sym("nonexistent"),
            },
            span: Span::default(),
        };

        let result = handler.emit(&mut codegen, &drop_instr);
        assert!(result.is_none()); // Drop returns None
    }

    #[test]
    fn test_get_operand_name() {
        // Test Local
        let local = MirOperand::Local(sym("local_var"));
        assert_eq!(get_operand_name(&local), Some("local_var".to_string()));

        // Test Temp
        let temp = MirOperand::Temp(sym("temp_0"));
        assert_eq!(get_operand_name(&temp), Some("temp_0".to_string()));

        // Test Global
        let global = MirOperand::Global(sym("global_var"));
        assert_eq!(get_operand_name(&global), Some("global_var".to_string()));

        // Test Const - should return None
        let const_val = MirOperand::Const(doo_mir::MirConst::Int(42));
        assert_eq!(get_operand_name(&const_val), None);
    }
}
