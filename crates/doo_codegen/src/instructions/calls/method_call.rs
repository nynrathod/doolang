//! Method Call Instruction Handler
//!
//! Handles MirInstrKind::MethodCall for language-level methods
//! on built-in types (Array, Str, Map).

use crate::context::CodegenContext;
use crate::instructions::InstructionHandler;
use crate::layout;
use crate::utils::operand_to_value;
use doo_core::constants::ffi_names;
use doo_core::types::TypeKind;
use doo_mir::sym::{resolve, Sym};
use doo_mir::{MirInstr, MirInstrKind, MirOperand};
use inkwell::types::BasicType;
use inkwell::values::BasicValueEnum;
use inkwell::AddressSpace;

pub struct MethodCallHandler;

impl<'ctx> InstructionHandler<'ctx> for MethodCallHandler {
    fn handles(&self, instr: &MirInstr) -> bool {
        matches!(&instr.kind, MirInstrKind::MethodCall { .. })
    }

    fn emit(
        &self,
        ctx: &mut CodegenContext<'ctx>,
        instr: &MirInstr,
    ) -> Option<BasicValueEnum<'ctx>> {
        match &instr.kind {
            MirInstrKind::MethodCall {
                dest,
                receiver,
                receiver_type,
                method,
                args,
                arg_types,
                return_type,
            } => {
                let method_name = resolve(*method);

                // Intrinsics first: the generic memory operations std
                // builds on (Ptr./Mem.), recognized by module + method
                // name — the same mechanism rustc uses for
                // core::intrinsics. Checked before builtin-container
                // dispatch: intrinsics are module-level calls with no
                // receiver value.
                if let Some(result) = super::intrinsics::try_emit_intrinsic(
                    ctx,
                    receiver,
                    &method_name,
                    args,
                    arg_types,
                    *return_type,
                    dest,
                ) {
                    return Some(result);
                }

                let receiver_val = operand_to_value(ctx, receiver)?;
                let type_kind = ctx.get_type_kind(*receiver_type);

                // Resolve TypeRef if needed
                let resolved_kind = match &type_kind {
                    Some(TypeKind::TypeRef { name }) => ctx
                        .type_registry
                        .lookup(name.resolve())
                        .and_then(|tid| ctx.get_type_kind(tid)),
                    _ => type_kind.clone(),
                };

                // --- Method dispatch ---
                let result = match (&resolved_kind, method_name.as_str()) {
                    (Some(TypeKind::Array { .. }), "len") => {
                        emit_array_len(ctx, receiver_val, dest)
                    }
                    // === Array.isEmpty() ===
                    (Some(TypeKind::Array { .. }), "isEmpty") => {
                        emit_array_is_empty(ctx, receiver_val, dest)
                    }
                    (Some(TypeKind::Str), "isEmpty") => emit_str_is_empty(ctx, receiver_val, dest),
                    (Some(TypeKind::Map { .. }), "isEmpty") => {
                        emit_map_is_empty(ctx, receiver_val, dest)
                    }
                    (Some(TypeKind::Array { element }), "push") => {
                        let result = emit_array_push(ctx, receiver_val, *element, args, dest);
                        write_back_new_ptr(ctx, receiver, dest);
                        result
                    }
                    (Some(TypeKind::Array { element }), "clone") => {
                        emit_array_clone(ctx, receiver_val, *element, dest)
                    }
                    (Some(TypeKind::Array { element }), "contains") => {
                        emit_array_contains(ctx, receiver_val, *element, args, dest)
                    }
                    // === Array.pop() ===
                    (Some(TypeKind::Array { element }), "pop") => {
                        emit_array_pop(ctx, receiver_val, *element, dest)
                    }

                    // === Array.first() ===
                    (Some(TypeKind::Array { element }), "first") => {
                        emit_array_first(ctx, receiver_val, *element, dest)
                    }

                    // === Array.last() ===
                    (Some(TypeKind::Array { element }), "last") => {
                        emit_array_last(ctx, receiver_val, *element, dest)
                    }

                    // === Array.indexOf(value) ===
                    (Some(TypeKind::Array { element }), "indexOf") => {
                        emit_array_index_of(ctx, receiver_val, *element, args, dest)
                    }

                    // === Array.clear() ===
                    (Some(TypeKind::Array { .. }), "clear") => {
                        emit_array_clear(ctx, receiver_val, dest)
                    }

                    // === Array.capacity() ===
                    (Some(TypeKind::Array { .. }), "capacity") => {
                        emit_array_capacity(ctx, receiver_val, dest)
                    }

                    // === Array.swap(i, j) ===
                    (Some(TypeKind::Array { element }), "swap") => {
                        emit_array_swap(ctx, receiver_val, *element, args, dest)
                    }

                    // === Array.reverse() ===
                    (Some(TypeKind::Array { element }), "reverse") => {
                        emit_array_reverse(ctx, receiver_val, *element, dest)
                    }

                    // === Array.fill(value) ===
                    (Some(TypeKind::Array { element }), "fill") => {
                        emit_array_fill(ctx, receiver_val, *element, args, dest)
                    }

                    // === Array.count(value) ===
                    (Some(TypeKind::Array { element }), "count") => {
                        emit_array_count(ctx, receiver_val, *element, args, dest)
                    }

                    // === Array.set(index, value) ===
                    (Some(TypeKind::Array { element }), "set") => {
                        emit_array_set_method(ctx, receiver_val, *element, args, dest)
                    }
                    (Some(TypeKind::Str), "len") => emit_str_len(ctx, receiver_val, dest),
                    (Some(TypeKind::Map { .. }), "len") => emit_map_len(ctx, receiver_val, dest),
                    // === Array.get(index) — bounds-checked ===
                    (Some(TypeKind::Array { element }), "get") => {
                        emit_array_get_method(ctx, receiver_val, *element, args, dest)
                    }

                    // === Array.insert(index, val) — may realloc ===
                    (Some(TypeKind::Array { element }), "insert") => {
                        let result = emit_array_insert(ctx, receiver_val, *element, args, dest);
                        write_back_new_ptr(ctx, receiver, dest);
                        result
                    }

                    // === Array.removeAt(index) — in place ===
                    (Some(TypeKind::Array { element }), "removeAt") => {
                        emit_array_remove_at(ctx, receiver_val, *element, args, dest)
                    }

                    // === Array.slice(start, end) — fresh array ===
                    (Some(TypeKind::Array { element }), "slice") => {
                        emit_array_slice_method(ctx, receiver_val, *element, args, dest)
                    }

                    // === Array.extend(other) — may realloc ===
                    (Some(TypeKind::Array { element }), "extend") => {
                        let result = emit_array_extend(ctx, receiver_val, *element, args, dest);
                        write_back_new_ptr(ctx, receiver, dest);
                        result
                    }
                    _ => {
                        // Unknown builtin method reaching codegen. This is a
                        // COMPILER GAP, never a void method — every known
                        // void method returns from its own arm above.
                        // Silence here = miscompile (Rule 4).
                        let type_name = resolved_kind
                            .as_ref()
                            .map(|k| k.kind_name())
                            .unwrap_or("<unknown>");
                        doo_core::doo_fatal!(
                            "codegen gap: no emission path for method '{}' on type {}",
                            method_name,
                            type_name
                        );
                        None
                    }
                };

                result
            }
            _ => None,
        }
    }
}

// ===========================================================================
// Array methods
// ===========================================================================

fn emit_array_len<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    receiver: BasicValueEnum<'ctx>,
    dest: &Option<Sym>,
) -> Option<BasicValueEnum<'ctx>> {
    let arr_ptr = value_to_ptr(ctx, receiver)?;
    let len = layout::get_array_length_from_data(ctx, arr_ptr)
        .or_else(|| emit_array_len_direct(ctx, arr_ptr))?;
    let result: BasicValueEnum = len.into();
    if let Some(dest_name) = dest {
        ctx.set_temp(&resolve(*dest_name), result);
    }
    Some(result)
}

// ===========================================================================
// isEmpty — Array / Str / Map
// ===========================================================================

/// Core of `isEmpty`: compare an already-computed length against zero.
/// One implementation shared by every container — each type reuses its
/// own `len` emitter, no duplicated header logic.
fn emit_len_is_zero<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    len: BasicValueEnum<'ctx>,
    dest: &Option<Sym>,
) -> Option<BasicValueEnum<'ctx>> {
    let is_zero = ctx
        .builder
        .build_int_compare(
            inkwell::IntPredicate::EQ,
            len.into_int_value(),
            ctx.context.i64_type().const_zero(),
            "is_empty",
        )
        .ok()?;
    let result: BasicValueEnum = is_zero.into();
    if let Some(dest_name) = dest {
        ctx.set_temp(&resolve(*dest_name), result);
    }
    Some(result)
}

/// Array.isEmpty() — len == 0. Empty/null arrays are covered by the
/// null-safe length path (returns 0 → true).
fn emit_array_is_empty<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    receiver: BasicValueEnum<'ctx>,
    dest: &Option<Sym>,
) -> Option<BasicValueEnum<'ctx>> {
    let len = emit_array_len(ctx, receiver, &None)?;
    emit_len_is_zero(ctx, len, dest)
}

/// Str.isEmpty() — strlen == 0.
fn emit_str_is_empty<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    receiver: BasicValueEnum<'ctx>,
    dest: &Option<Sym>,
) -> Option<BasicValueEnum<'ctx>> {
    let len = emit_str_len(ctx, receiver, &None)?;
    emit_len_is_zero(ctx, len, dest)
}

/// Map.isEmpty() — len == 0.
fn emit_map_is_empty<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    receiver: BasicValueEnum<'ctx>,
    dest: &Option<Sym>,
) -> Option<BasicValueEnum<'ctx>> {
    let len = emit_map_len(ctx, receiver, &None)?;
    emit_len_is_zero(ctx, len, dest)
}

fn emit_array_push<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    receiver: BasicValueEnum<'ctx>,
    element_type: doo_core::types::TypeId,
    args: &[MirOperand],
    dest: &Option<Sym>,
) -> Option<BasicValueEnum<'ctx>> {
    use crate::layout::{get_array_length_from_data, realloc_array_capacity};

    let arr_ptr = value_to_ptr(ctx, receiver)?;
    let push_val = args.first().and_then(|a| operand_to_value(ctx, a))?;

    let len_i64 = get_array_length_from_data(ctx, arr_ptr)?;
    let new_len_i64 = ctx
        .builder
        .build_int_add(
            len_i64,
            ctx.context.i64_type().const_int(1, false),
            "push_new_len",
        )
        .ok()?;
    let new_len_i32 = ctx
        .builder
        .build_int_truncate(new_len_i64, ctx.i32_type(), "push_new_len_i32")
        .ok()?;

    let elem_llvm_ty = ctx.get_llvm_type(element_type);
    let elem_size = elem_llvm_ty.size_of()?;

    let new_data = realloc_array_capacity(ctx, arr_ptr, new_len_i32, elem_size)?;

    let elem_ptr_ty = ctx.ptr_type();
    let base = ctx
        .builder
        .build_pointer_cast(new_data, elem_ptr_ty, "push_base")
        .ok()?;
    let elem_ptr = unsafe {
        ctx.builder
            .build_gep(elem_llvm_ty, base, &[len_i64], "push_elem_ptr")
    }
    .ok()?;

    let store_val = if elem_llvm_ty.is_pointer_type() && push_val.is_int_value() {
        ctx.builder
            .build_int_to_ptr(
                push_val.into_int_value(),
                elem_llvm_ty.into_pointer_type(),
                "push_i2p",
            )
            .ok()
            .map(|p| p.into())
            .unwrap_or(push_val)
    } else {
        push_val
    };
    ctx.builder.build_store(elem_ptr, store_val).ok();

    if let Some(dest_name) = dest {
        ctx.set_temp(&resolve(*dest_name), new_data.into());
    }

    None // push returns void
}

fn emit_array_clone<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    receiver: BasicValueEnum<'ctx>,
    element_type: doo_core::types::TypeId,
    dest: &Option<Sym>,
) -> Option<BasicValueEnum<'ctx>> {
    let arr_ptr = value_to_ptr(ctx, receiver)?;
    let cloned = super::super::memory::clone_array(ctx, arr_ptr, element_type)?;
    let result: BasicValueEnum = cloned.into();
    if let Some(dest_name) = dest {
        ctx.set_temp(&resolve(*dest_name), result);
    }
    Some(result)
}

fn emit_array_contains<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    receiver: BasicValueEnum<'ctx>,
    element_type: doo_core::types::TypeId,
    args: &[MirOperand],
    dest: &Option<Sym>,
) -> Option<BasicValueEnum<'ctx>> {
    let arr_ptr = value_to_ptr(ctx, receiver)?;
    let needle = args.first().and_then(|a| operand_to_value(ctx, a))?;

    let offset = ctx.context.i64_type().const_int(-16i64 as u64, true);
    let header_ptr = unsafe {
        ctx.builder
            .build_gep(ctx.context.i8_type(), arr_ptr, &[offset], "c_hdr")
    }
    .ok()?;
    let i64_ptr = ctx
        .builder
        .build_pointer_cast(header_ptr, ctx.ptr_type(), "c_len_ptr")
        .ok()?;
    let len_i64 = ctx
        .builder
        .build_load(ctx.context.i64_type(), i64_ptr, "c_len")
        .ok()?
        .into_int_value();

    let i64_type = ctx.context.i64_type();
    let bool_type = ctx.context.bool_type();
    let elem_llvm_ty = ctx.get_llvm_type(element_type);
    let elem_ptr_ty = ctx.ptr_type();
    let base = ctx
        .builder
        .build_pointer_cast(arr_ptr, elem_ptr_ty, "c_base")
        .ok()?;

    let current_fn = ctx.builder.get_insert_block()?.get_parent()?;
    let loop_bb = ctx.context.append_basic_block(current_fn, "c_loop");
    let body_bb = ctx.context.append_basic_block(current_fn, "c_body");
    let found_bb = ctx.context.append_basic_block(current_fn, "c_found");
    let inc_bb = ctx.context.append_basic_block(current_fn, "c_inc");
    let end_bb = ctx.context.append_basic_block(current_fn, "c_end");

    let idx_alloca = ctx.alloca_in_entry_block(i64_type, "c_idx")?;
    ctx.builder
        .build_store(idx_alloca, i64_type.const_zero())
        .ok()?;
    let res_alloca = ctx.alloca_in_entry_block(bool_type, "c_res")?;
    ctx.builder
        .build_store(res_alloca, bool_type.const_zero())
        .ok()?;
    ctx.builder.build_unconditional_branch(loop_bb).ok()?;

    ctx.builder.position_at_end(loop_bb);
    let idx = ctx
        .builder
        .build_load(i64_type, idx_alloca, "c_idx_load")
        .ok()?
        .into_int_value();
    let cond = ctx
        .builder
        .build_int_compare(inkwell::IntPredicate::ULT, idx, len_i64, "c_cond")
        .ok()?;
    ctx.builder
        .build_conditional_branch(cond, body_bb, end_bb)
        .ok()?;

    ctx.builder.position_at_end(body_bb);
    let elem_ptr = unsafe {
        ctx.builder
            .build_gep(elem_llvm_ty, base, &[idx], "c_elem_ptr")
    }
    .ok()?;
    let elem_val = ctx
        .builder
        .build_load(elem_llvm_ty, elem_ptr, "c_elem_val")
        .ok()?;

    let type_kind = ctx.get_type_kind(element_type);
    let is_eq = match &type_kind {
        Some(TypeKind::Int) | Some(TypeKind::Bool) => {
            if elem_val.is_int_value() && needle.is_int_value() {
                ctx.builder
                    .build_int_compare(
                        inkwell::IntPredicate::EQ,
                        elem_val.into_int_value(),
                        needle.into_int_value(),
                        "c_eq_int",
                    )
                    .ok()?
            } else {
                bool_type.const_zero()
            }
        }
        Some(TypeKind::Str) => {
            let ptr_type = ctx.context.ptr_type(AddressSpace::default());
            let strcmp_fn = ctx
                .module
                .get_function(ffi_names::STRCMP)
                .unwrap_or_else(|| {
                    let fn_ty = ctx
                        .i32_type()
                        .fn_type(&[ptr_type.into(), ptr_type.into()], false);
                    ctx.module.add_function(ffi_names::STRCMP, fn_ty, None)
                });
            let ep = if elem_val.is_pointer_value() {
                elem_val.into_pointer_value()
            } else if elem_val.is_struct_value() {
                match ctx
                    .builder
                    .build_extract_value(elem_val.into_struct_value(), 0, "c_ep")
                {
                    Ok(v) if v.is_pointer_value() => v.into_pointer_value(),
                    Ok(v) if v.is_int_value() => ctx
                        .builder
                        .build_int_to_ptr(v.into_int_value(), ptr_type, "c_ep_i2p")
                        .ok()
                        .unwrap_or(ptr_type.const_null()),
                    _ => ptr_type.const_null(),
                }
            } else if elem_val.is_int_value() {
                ctx.builder
                    .build_int_to_ptr(elem_val.into_int_value(), ptr_type, "c_ep_i2p")
                    .ok()
                    .unwrap_or(ptr_type.const_null())
            } else {
                ptr_type.const_null()
            };
            let np = if needle.is_pointer_value() {
                needle.into_pointer_value()
            } else if needle.is_struct_value() {
                match ctx
                    .builder
                    .build_extract_value(needle.into_struct_value(), 0, "c_np")
                {
                    Ok(v) if v.is_pointer_value() => v.into_pointer_value(),
                    Ok(v) if v.is_int_value() => ctx
                        .builder
                        .build_int_to_ptr(v.into_int_value(), ptr_type, "c_np_i2p")
                        .ok()
                        .unwrap_or(ptr_type.const_null()),
                    _ => ptr_type.const_null(),
                }
            } else if needle.is_int_value() {
                ctx.builder
                    .build_int_to_ptr(needle.into_int_value(), ptr_type, "c_np_i2p")
                    .ok()
                    .unwrap_or(ptr_type.const_null())
            } else {
                ptr_type.const_null()
            };
            let cmp_result = ctx
                .builder
                .build_call(strcmp_fn, &[ep.into(), np.into()], "c_strcmp")
                .ok()?;
            let cmp_int = cmp_result.try_as_basic_value().basic()?.into_int_value();
            ctx.builder
                .build_int_compare(
                    inkwell::IntPredicate::EQ,
                    cmp_int,
                    ctx.i32_type().const_zero(),
                    "c_str_eq",
                )
                .ok()?
        }
        Some(TypeKind::Float32 | TypeKind::Float64) => {
            if elem_val.is_float_value() && needle.is_float_value() {
                ctx.builder
                    .build_float_compare(
                        inkwell::FloatPredicate::OEQ,
                        elem_val.into_float_value(),
                        needle.into_float_value(),
                        "c_eq_flt",
                    )
                    .ok()?
            } else {
                bool_type.const_zero()
            }
        }
        _ => bool_type.const_zero(),
    };

    ctx.builder
        .build_conditional_branch(is_eq, found_bb, inc_bb)
        .ok()?;
    ctx.builder.position_at_end(found_bb);
    ctx.builder
        .build_store(res_alloca, bool_type.const_int(1, false))
        .ok()?;
    ctx.builder.build_unconditional_branch(end_bb).ok()?;
    ctx.builder.position_at_end(inc_bb);
    let next_idx = ctx
        .builder
        .build_int_add(idx, i64_type.const_int(1, false), "c_next")
        .ok()?;
    ctx.builder.build_store(idx_alloca, next_idx).ok()?;
    ctx.builder.build_unconditional_branch(loop_bb).ok()?;
    ctx.builder.position_at_end(end_bb);
    let dest_str = dest
        .map(|s| resolve(s))
        .unwrap_or_else(|| "c_result".to_string());
    let res = ctx
        .builder
        .build_load(bool_type, res_alloca, &dest_str)
        .ok()?;
    ctx.set_temp(&dest_str, res);
    Some(res)
}

/// Array.get(index) — loads the element if 0 <= index < len,
/// otherwise returns the type's default value.
/// Interim semantics: the std's `-> T?` (Option) is the real target;
/// until Option wiring exists, out-of-range yields the zero value.
fn emit_array_get_method<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    receiver: BasicValueEnum<'ctx>,
    element_type: doo_core::types::TypeId,
    args: &[MirOperand],
    dest: &Option<Sym>,
) -> Option<BasicValueEnum<'ctx>> {
    use crate::layout::get_array_length_from_data;

    let arr_ptr = value_to_ptr(ctx, receiver)?;
    let idx_val = args.first().and_then(|a| operand_to_value(ctx, a))?;
    if !idx_val.is_int_value() {
        return None;
    }
    let idx = idx_val.into_int_value();

    let len_i64 = get_array_length_from_data(ctx, arr_ptr)?;
    let i64_type = ctx.context.i64_type();

    let in_range = ctx
        .builder
        .build_int_compare(inkwell::IntPredicate::SLT, idx, len_i64, "get_in_range")
        .ok()?;
    let nonneg = ctx
        .builder
        .build_int_compare(
            inkwell::IntPredicate::SGE,
            idx,
            i64_type.const_zero(),
            "get_nonneg",
        )
        .ok()?;
    let in_bounds = ctx.builder.build_and(in_range, nonneg, "get_bounds").ok()?;

    let elem_llvm_ty = ctx.get_llvm_type(element_type);
    let current_fn = ctx.builder.get_insert_block()?.get_parent()?;
    let ok_bb = ctx.context.append_basic_block(current_fn, "get_ok");
    let oob_bb = ctx.context.append_basic_block(current_fn, "get_oob");
    let done_bb = ctx.context.append_basic_block(current_fn, "get_done");
    ctx.builder
        .build_conditional_branch(in_bounds, ok_bb, oob_bb)
        .ok()?;

    ctx.builder.position_at_end(ok_bb);
    let elem_ptr_ty = ctx.ptr_type();
    let base = ctx
        .builder
        .build_pointer_cast(arr_ptr, elem_ptr_ty, "get_base")
        .ok()?;
    let elem_ptr = unsafe {
        ctx.builder
            .build_gep(elem_llvm_ty, base, &[idx], "get_elem")
    }
    .ok()?;
    let val = ctx
        .builder
        .build_load(elem_llvm_ty, elem_ptr, "get_val")
        .ok()?;
    ctx.builder.build_unconditional_branch(done_bb).ok()?;

    ctx.builder.position_at_end(oob_bb);
    let default_val = crate::utils::default_for_type(&*ctx, elem_llvm_ty);
    ctx.builder.build_unconditional_branch(done_bb).ok()?;

    ctx.builder.position_at_end(done_bb);
    let phi = ctx.builder.build_phi(elem_llvm_ty, "get_result").ok()?;
    phi.add_incoming(&[(&val, ok_bb), (&default_val, oob_bb)]);
    let result = phi.as_basic_value();
    if let Some(dest_name) = dest {
        ctx.set_temp(&resolve(*dest_name), result);
    }
    Some(result)
}

/// Array.insert(index, val) — shift right, may reallocate.
/// Valid positions: 0..=len (len = append). Out of range: no-op.
/// Dest temp carries the NEW data pointer (push contract).
fn emit_array_insert<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    receiver: BasicValueEnum<'ctx>,
    element_type: doo_core::types::TypeId,
    args: &[MirOperand],
    dest: &Option<Sym>,
) -> Option<BasicValueEnum<'ctx>> {
    use crate::layout::{get_array_length_from_data, realloc_array_capacity};

    let arr_ptr = value_to_ptr(ctx, receiver)?;
    let idx_val = args.first().and_then(|a| operand_to_value(ctx, a))?;
    let val = args.get(1).and_then(|a| operand_to_value(ctx, a))?;
    if !idx_val.is_int_value() {
        return None;
    }
    let idx = idx_val.into_int_value();

    let len_i64 = get_array_length_from_data(ctx, arr_ptr)?;
    let i64_type = ctx.context.i64_type();
    let one = i64_type.const_int(1, false);

    let nonneg = ctx
        .builder
        .build_int_compare(
            inkwell::IntPredicate::SGE,
            idx,
            i64_type.const_zero(),
            "ins_nonneg",
        )
        .ok()?;
    let le_len = ctx
        .builder
        .build_int_compare(inkwell::IntPredicate::SLE, idx, len_i64, "ins_le_len")
        .ok()?;
    let valid = ctx.builder.build_and(nonneg, le_len, "ins_valid").ok()?;

    let elem_llvm_ty = ctx.get_llvm_type(element_type);
    let elem_size = elem_llvm_ty.size_of()?;

    let current_fn = ctx.builder.get_insert_block()?.get_parent()?;
    let do_bb = ctx.context.append_basic_block(current_fn, "ins_do");
    let skip_bb = ctx.context.append_basic_block(current_fn, "ins_skip");
    let done_bb = ctx.context.append_basic_block(current_fn, "ins_done");
    ctx.builder
        .build_conditional_branch(valid, do_bb, skip_bb)
        .ok()?;

    // ---- do path ----
    ctx.builder.position_at_end(do_bb);

    // Grow if needed. realloc_array_capacity reallocates only when
    // new_len > capacity, and sets header len = new_len (len + 1).
    let new_len = ctx
        .builder
        .build_int_add(len_i64, one, "ins_new_len")
        .ok()?;
    let new_data = realloc_array_capacity(ctx, arr_ptr, new_len, elem_size)?;

    // Shift right: for s in 0..(len - idx):
    //   to = len - s; from = len - 1 - s; storeAt(to, loadAt(from))
    let shift_count = ctx
        .builder
        .build_int_sub(len_i64, idx, "ins_shift_count")
        .ok()?;
    let elem_ptr_ty = ctx.ptr_type();
    let base = ctx
        .builder
        .build_pointer_cast(new_data, elem_ptr_ty, "ins_base")
        .ok()?;

    let shift_loop = ctx.context.append_basic_block(current_fn, "ins_shift_loop");
    let shift_body = ctx.context.append_basic_block(current_fn, "ins_shift_body");
    let shift_inc = ctx.context.append_basic_block(current_fn, "ins_shift_inc");
    let shift_after = ctx
        .context
        .append_basic_block(current_fn, "ins_shift_after");

    let s_alloca = ctx.alloca_in_entry_block(i64_type, "ins_s")?;
    ctx.builder
        .build_store(s_alloca, i64_type.const_zero())
        .ok()?;
    ctx.builder.build_unconditional_branch(shift_loop).ok()?;

    ctx.builder.position_at_end(shift_loop);
    let s = ctx
        .builder
        .build_load(i64_type, s_alloca, "ins_s_load")
        .ok()?
        .into_int_value();
    let s_cond = ctx
        .builder
        .build_int_compare(inkwell::IntPredicate::ULT, s, shift_count, "ins_s_cond")
        .ok()?;
    ctx.builder
        .build_conditional_branch(s_cond, shift_body, shift_after)
        .ok()?;

    ctx.builder.position_at_end(shift_body);
    let from = ctx
        .builder
        .build_int_sub(
            ctx.builder.build_int_sub(len_i64, one, "ins_from_a").ok()?,
            s,
            "ins_from",
        )
        .ok()?;
    let to = ctx.builder.build_int_sub(len_i64, s, "ins_to").ok()?;
    let ptr_from = unsafe { ctx.builder.build_gep(elem_llvm_ty, base, &[from], "ins_pf") }.ok()?;
    let v = ctx
        .builder
        .build_load(elem_llvm_ty, ptr_from, "ins_v")
        .ok()?;
    let ptr_to = unsafe { ctx.builder.build_gep(elem_llvm_ty, base, &[to], "ins_pt") }.ok()?;
    ctx.builder.build_store(ptr_to, v).ok()?;
    ctx.builder.build_unconditional_branch(shift_inc).ok()?;

    ctx.builder.position_at_end(shift_inc);
    let next_s = ctx.builder.build_int_add(s, one, "ins_next_s").ok()?;
    ctx.builder.build_store(s_alloca, next_s).ok()?;
    ctx.builder.build_unconditional_branch(shift_loop).ok()?;

    // Store the new element at idx
    ctx.builder.position_at_end(shift_after);
    let ptr_idx = unsafe {
        ctx.builder
            .build_gep(elem_llvm_ty, base, &[idx], "ins_new_elem")
    }
    .ok()?;
    ctx.builder.build_store(ptr_idx, val).ok()?;

    if let Some(dest_name) = dest {
        ctx.set_temp(&resolve(*dest_name), new_data.into());
    }
    ctx.builder.build_unconditional_branch(done_bb).ok()?;

    // ---- skip path (out of range): no-op ----
    ctx.builder.position_at_end(skip_bb);
    ctx.builder.build_unconditional_branch(done_bb).ok()?;

    ctx.builder.position_at_end(done_bb);
    None // insert returns void
}

/// Array.removeAt(index) — shift left, returns the removed element.
/// Out of range: returns the type default, array unchanged.
fn emit_array_remove_at<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    receiver: BasicValueEnum<'ctx>,
    element_type: doo_core::types::TypeId,
    args: &[MirOperand],
    dest: &Option<Sym>,
) -> Option<BasicValueEnum<'ctx>> {
    use crate::layout::{get_array_length_from_data, set_array_length_from_data};

    let arr_ptr = value_to_ptr(ctx, receiver)?;
    let idx_val = args.first().and_then(|a| operand_to_value(ctx, a))?;
    if !idx_val.is_int_value() {
        return None;
    }
    let idx = idx_val.into_int_value();

    let len_i64 = get_array_length_from_data(ctx, arr_ptr)?;
    let i64_type = ctx.context.i64_type();
    let one = i64_type.const_int(1, false);

    let nonneg = ctx
        .builder
        .build_int_compare(
            inkwell::IntPredicate::SGE,
            idx,
            i64_type.const_zero(),
            "rm_nonneg",
        )
        .ok()?;
    let lt_len = ctx
        .builder
        .build_int_compare(inkwell::IntPredicate::SLT, idx, len_i64, "rm_lt_len")
        .ok()?;
    let valid = ctx.builder.build_and(nonneg, lt_len, "rm_valid").ok()?;

    let elem_llvm_ty = ctx.get_llvm_type(element_type);
    let elem_ptr_ty = ctx.ptr_type();
    let base = ctx
        .builder
        .build_pointer_cast(arr_ptr, elem_ptr_ty, "rm_base")
        .ok()?;

    let current_fn = ctx.builder.get_insert_block()?.get_parent()?;
    let ok_bb = ctx.context.append_basic_block(current_fn, "rm_ok");
    let oob_bb = ctx.context.append_basic_block(current_fn, "rm_oob");
    let done_bb = ctx.context.append_basic_block(current_fn, "rm_done");
    ctx.builder
        .build_conditional_branch(valid, ok_bb, oob_bb)
        .ok()?;

    ctx.builder.position_at_end(ok_bb);
    let val_ptr = unsafe {
        ctx.builder
            .build_gep(elem_llvm_ty, base, &[idx], "rm_val_ptr")
    }
    .ok()?;
    let val = ctx
        .builder
        .build_load(elem_llvm_ty, val_ptr, "rm_val")
        .ok()?;

    // Shift left: for i in idx..(len-1): storeAt(i, loadAt(i+1))
    let last = ctx.builder.build_int_sub(len_i64, one, "rm_last").ok()?;
    let shift_loop = ctx.context.append_basic_block(current_fn, "rm_loop");
    let shift_body = ctx.context.append_basic_block(current_fn, "rm_body");
    let shift_inc = ctx.context.append_basic_block(current_fn, "rm_inc");
    let shift_after = ctx.context.append_basic_block(current_fn, "rm_after");

    let i_alloca = ctx.alloca_in_entry_block(i64_type, "rm_i")?;
    ctx.builder.build_store(i_alloca, idx).ok()?;
    ctx.builder.build_unconditional_branch(shift_loop).ok()?;

    ctx.builder.position_at_end(shift_loop);
    let i = ctx
        .builder
        .build_load(i64_type, i_alloca, "rm_i_load")
        .ok()?
        .into_int_value();
    let i_cond = ctx
        .builder
        .build_int_compare(inkwell::IntPredicate::SLT, i, last, "rm_i_cond")
        .ok()?;
    ctx.builder
        .build_conditional_branch(i_cond, shift_body, shift_after)
        .ok()?;

    ctx.builder.position_at_end(shift_body);
    let i_plus = ctx.builder.build_int_add(i, one, "rm_i_plus").ok()?;
    let ptr_dst = unsafe { ctx.builder.build_gep(elem_llvm_ty, base, &[i], "rm_pd") }.ok()?;
    let ptr_src = unsafe {
        ctx.builder
            .build_gep(elem_llvm_ty, base, &[i_plus], "rm_ps")
    }
    .ok()?;
    let v = ctx
        .builder
        .build_load(elem_llvm_ty, ptr_src, "rm_sv")
        .ok()?;
    ctx.builder.build_store(ptr_dst, v).ok()?;
    ctx.builder.build_unconditional_branch(shift_inc).ok()?;

    ctx.builder.position_at_end(shift_inc);
    let next_i = ctx.builder.build_int_add(i, one, "rm_next_i").ok()?;
    ctx.builder.build_store(i_alloca, next_i).ok()?;
    ctx.builder.build_unconditional_branch(shift_loop).ok()?;

    ctx.builder.position_at_end(shift_after);
    let new_len = ctx.builder.build_int_sub(len_i64, one, "rm_new_len").ok()?;
    set_array_length_from_data(ctx, arr_ptr, new_len)?;
    ctx.builder.build_unconditional_branch(done_bb).ok()?;

    ctx.builder.position_at_end(oob_bb);
    let default_val = crate::utils::default_for_type(&*ctx, elem_llvm_ty);
    ctx.builder.build_unconditional_branch(done_bb).ok()?;

    ctx.builder.position_at_end(done_bb);
    let phi = ctx.builder.build_phi(elem_llvm_ty, "rm_result").ok()?;
    phi.add_incoming(&[(&val, ok_bb), (&default_val, oob_bb)]);
    let result = phi.as_basic_value();
    if let Some(dest_name) = dest {
        ctx.set_temp(&resolve(*dest_name), result);
    }
    Some(result)
}

/// Array.slice(start, end) — fresh array with clamped range [max(0,start), min(end,len)).
fn emit_array_slice_method<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    receiver: BasicValueEnum<'ctx>,
    element_type: doo_core::types::TypeId,
    args: &[MirOperand],
    dest: &Option<Sym>,
) -> Option<BasicValueEnum<'ctx>> {
    use crate::layout::{alloc_with_header, get_array_length_from_data};

    let arr_ptr = value_to_ptr(ctx, receiver)?;
    let start_val = args.first().and_then(|a| operand_to_value(ctx, a))?;
    let end_val = args.get(1).and_then(|a| operand_to_value(ctx, a))?;
    if !start_val.is_int_value() || !end_val.is_int_value() {
        return None;
    }
    let start = start_val.into_int_value();
    let end = end_val.into_int_value();

    let len_i64 = get_array_length_from_data(ctx, arr_ptr)?;
    let i64_type = ctx.context.i64_type();
    let zero = i64_type.const_zero();

    // Clamp: s = max(start, 0), e = min(end, len)
    let start_neg = ctx
        .builder
        .build_int_compare(inkwell::IntPredicate::SLT, start, zero, "sl_start_neg")
        .ok()?;
    let s = ctx
        .builder
        .build_select(start_neg, zero, start, "sl_s")
        .ok()?
        .into_int_value();
    let end_over = ctx
        .builder
        .build_int_compare(inkwell::IntPredicate::SGT, end, len_i64, "sl_end_over")
        .ok()?;
    let e = ctx
        .builder
        .build_select(end_over, len_i64, end, "sl_e")
        .ok()?
        .into_int_value();

    // count = max(0, e - s)
    let raw_count = ctx.builder.build_int_sub(e, s, "sl_raw_count").ok()?;
    let raw_neg = ctx
        .builder
        .build_int_compare(inkwell::IntPredicate::SLT, raw_count, zero, "sl_raw_neg")
        .ok()?;
    let count = ctx
        .builder
        .build_select(raw_neg, zero, raw_count, "sl_count")
        .ok()?
        .into_int_value();

    let elem_llvm_ty = ctx.get_llvm_type(element_type);
    let result = alloc_with_header(ctx, count, elem_llvm_ty, "slice_result")?;

    // Copy: for i in 0..count: result[i] = arr[s + i]
    let elem_ptr_ty = ctx.ptr_type();
    let src_base = ctx
        .builder
        .build_pointer_cast(arr_ptr, elem_ptr_ty, "sl_src")
        .ok()?;
    let dst_base = ctx
        .builder
        .build_pointer_cast(result, elem_ptr_ty, "sl_dst")
        .ok()?;

    let current_fn = ctx.builder.get_insert_block()?.get_parent()?;
    let loop_bb = ctx.context.append_basic_block(current_fn, "sl_loop");
    let body_bb = ctx.context.append_basic_block(current_fn, "sl_body");
    let inc_bb = ctx.context.append_basic_block(current_fn, "sl_inc");
    let end_bb = ctx.context.append_basic_block(current_fn, "sl_end");

    let i_alloca = ctx.alloca_in_entry_block(i64_type, "sl_i")?;
    ctx.builder.build_store(i_alloca, zero).ok()?;
    ctx.builder.build_unconditional_branch(loop_bb).ok()?;

    ctx.builder.position_at_end(loop_bb);
    let i = ctx
        .builder
        .build_load(i64_type, i_alloca, "sl_i_load")
        .ok()?
        .into_int_value();
    let cond = ctx
        .builder
        .build_int_compare(inkwell::IntPredicate::ULT, i, count, "sl_cond")
        .ok()?;
    ctx.builder
        .build_conditional_branch(cond, body_bb, end_bb)
        .ok()?;

    ctx.builder.position_at_end(body_bb);
    let src_idx = ctx.builder.build_int_add(s, i, "sl_src_idx").ok()?;
    let ptr_src = unsafe {
        ctx.builder
            .build_gep(elem_llvm_ty, src_base, &[src_idx], "sl_ps")
    }
    .ok()?;
    let v = ctx.builder.build_load(elem_llvm_ty, ptr_src, "sl_v").ok()?;
    let ptr_dst = unsafe { ctx.builder.build_gep(elem_llvm_ty, dst_base, &[i], "sl_pd") }.ok()?;
    ctx.builder.build_store(ptr_dst, v).ok()?;
    ctx.builder.build_unconditional_branch(inc_bb).ok()?;

    ctx.builder.position_at_end(inc_bb);
    let next_i = ctx
        .builder
        .build_int_add(i, i64_type.const_int(1, false), "sl_next")
        .ok()?;
    ctx.builder.build_store(i_alloca, next_i).ok()?;
    ctx.builder.build_unconditional_branch(loop_bb).ok()?;

    ctx.builder.position_at_end(end_bb);
    let result: BasicValueEnum = result.into();
    if let Some(dest_name) = dest {
        ctx.set_temp(&resolve(*dest_name), result);
    }
    Some(result)
}

/// Array.extend(other) — append all elements, may reallocate.
/// Dest temp carries the NEW data pointer (push contract).
fn emit_array_extend<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    receiver: BasicValueEnum<'ctx>,
    element_type: doo_core::types::TypeId,
    args: &[MirOperand],
    dest: &Option<Sym>,
) -> Option<BasicValueEnum<'ctx>> {
    use crate::layout::{get_array_length_from_data, realloc_array_capacity};

    let arr_ptr = value_to_ptr(ctx, receiver)?;
    let other_val = args.first().and_then(|a| operand_to_value(ctx, a))?;
    let other_ptr = value_to_ptr(ctx, other_val)?;

    let my_len = get_array_length_from_data(ctx, arr_ptr)?;
    let other_len = get_array_length_from_data(ctx, other_ptr)?;
    let i64_type = ctx.context.i64_type();

    let total = ctx
        .builder
        .build_int_add(my_len, other_len, "ext_total")
        .ok()?;
    let elem_llvm_ty = ctx.get_llvm_type(element_type);
    let elem_size = elem_llvm_ty.size_of()?;

    // Grow if needed; header len is set to total by the helper.
    let new_data = realloc_array_capacity(ctx, arr_ptr, total, elem_size)?;

    // Copy: for i in 0..other_len: new_data[my_len + i] = other[i]
    let elem_ptr_ty = ctx.ptr_type();
    let dst_base = ctx
        .builder
        .build_pointer_cast(new_data, elem_ptr_ty, "ext_dst")
        .ok()?;
    let src_base = ctx
        .builder
        .build_pointer_cast(other_ptr, elem_ptr_ty, "ext_src")
        .ok()?;

    let current_fn = ctx.builder.get_insert_block()?.get_parent()?;
    let loop_bb = ctx.context.append_basic_block(current_fn, "ext_loop");
    let body_bb = ctx.context.append_basic_block(current_fn, "ext_body");
    let inc_bb = ctx.context.append_basic_block(current_fn, "ext_inc");
    let end_bb = ctx.context.append_basic_block(current_fn, "ext_end");

    let i_alloca = ctx.alloca_in_entry_block(i64_type, "ext_i")?;
    ctx.builder
        .build_store(i_alloca, i64_type.const_zero())
        .ok()?;
    ctx.builder.build_unconditional_branch(loop_bb).ok()?;

    ctx.builder.position_at_end(loop_bb);
    let i = ctx
        .builder
        .build_load(i64_type, i_alloca, "ext_i_load")
        .ok()?
        .into_int_value();
    let cond = ctx
        .builder
        .build_int_compare(inkwell::IntPredicate::ULT, i, other_len, "ext_cond")
        .ok()?;
    ctx.builder
        .build_conditional_branch(cond, body_bb, end_bb)
        .ok()?;

    ctx.builder.position_at_end(body_bb);
    let dst_idx = ctx.builder.build_int_add(my_len, i, "ext_dst_idx").ok()?;
    let ptr_src = unsafe {
        ctx.builder
            .build_gep(elem_llvm_ty, src_base, &[i], "ext_ps")
    }
    .ok()?;
    let v = ctx
        .builder
        .build_load(elem_llvm_ty, ptr_src, "ext_v")
        .ok()?;
    let ptr_dst = unsafe {
        ctx.builder
            .build_gep(elem_llvm_ty, dst_base, &[dst_idx], "ext_pd")
    }
    .ok()?;
    ctx.builder.build_store(ptr_dst, v).ok()?;
    ctx.builder.build_unconditional_branch(inc_bb).ok()?;

    ctx.builder.position_at_end(inc_bb);
    let next_i = ctx
        .builder
        .build_int_add(i, i64_type.const_int(1, false), "ext_next")
        .ok()?;
    ctx.builder.build_store(i_alloca, next_i).ok()?;
    ctx.builder.build_unconditional_branch(loop_bb).ok()?;

    ctx.builder.position_at_end(end_bb);
    if let Some(dest_name) = dest {
        ctx.set_temp(&resolve(*dest_name), new_data.into());
    }
    None // extend returns void
}

// ===========================================================================
// Str methods
// ===========================================================================

fn emit_str_len<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    receiver: BasicValueEnum<'ctx>,
    dest: &Option<Sym>,
) -> Option<BasicValueEnum<'ctx>> {
    let str_ptr = value_to_ptr(ctx, receiver)?;
    let i64_type = ctx.context.i64_type();
    let ptr_type = ctx.context.i8_type().ptr_type(AddressSpace::default());
    let strlen_fn = ctx
        .module
        .get_function(ffi_names::STRLEN)
        .unwrap_or_else(|| {
            let fn_ty = i64_type.fn_type(&[ptr_type.into()], false);
            ctx.module.add_function(ffi_names::STRLEN, fn_ty, None)
        });
    let len = ctx
        .builder
        .build_call(strlen_fn, &[str_ptr.into()], "str_len")
        .ok()?
        .try_as_basic_value()
        .basic()?
        .into_int_value();
    let result: BasicValueEnum = len.into();
    if let Some(dest_name) = dest {
        ctx.set_temp(&resolve(*dest_name), result);
    }
    Some(result)
}

// ===========================================================================
// Map methods
// ===========================================================================

fn emit_map_len<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    receiver: BasicValueEnum<'ctx>,
    dest: &Option<Sym>,
) -> Option<BasicValueEnum<'ctx>> {
    let map_ptr = value_to_ptr(ctx, receiver)?;
    let len = layout::get_map_length_from_data(ctx, map_ptr)?;
    let result: BasicValueEnum = len.into();
    if let Some(dest_name) = dest {
        ctx.set_temp(&resolve(*dest_name), result);
    }
    Some(result)
}

// ===========================================================================
// Shared helper
// ===========================================================================

fn value_to_ptr<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    val: BasicValueEnum<'ctx>,
) -> Option<inkwell::values::PointerValue<'ctx>> {
    if val.is_pointer_value() {
        Some(val.into_pointer_value())
    } else if val.is_int_value() {
        ctx.builder
            .build_int_to_ptr(
                val.into_int_value(),
                ctx.context.i8_type().ptr_type(AddressSpace::default()),
                "val_to_ptr",
            )
            .ok()
    } else {
        None
    }
}

/// After a reallocating method (push/insert/extend), the dest temp holds the
/// NEW data pointer. Store it back to the receiver's original local slot so
/// every alias sees the new allocation. Mirrors `&mut self`.
fn write_back_new_ptr<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    receiver: &MirOperand,
    dest: &Option<Sym>,
) {
    if let MirOperand::Temp(recv_name) = receiver {
        let recv_str = resolve(*recv_name);
        if let Some(origin) = ctx.get_borrow_origin(&recv_str) {
            if let Some(local_ptr) = ctx.get_local(origin) {
                if let Some(dest_sym) = dest {
                    let dest_str = resolve(*dest_sym);
                    if let Some(new_val) = ctx.get_temp(&dest_str) {
                        if new_val.is_pointer_value() {
                            let _ = ctx.builder.build_store(local_ptr, new_val);
                        }
                    }
                }
            }
        }
    }
}

/// Extract a char* from a Str value that may arrive as pointer,
/// fat-string struct, or i64-encoded pointer.
fn str_value_to_char_ptr<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    val: BasicValueEnum<'ctx>,
) -> Option<inkwell::values::PointerValue<'ctx>> {
    let ptr_type = ctx.context.i8_type().ptr_type(AddressSpace::default());
    if val.is_pointer_value() {
        Some(val.into_pointer_value())
    } else if val.is_struct_value() {
        match ctx
            .builder
            .build_extract_value(val.into_struct_value(), 0, "str_ep")
        {
            Ok(v) if v.is_pointer_value() => Some(v.into_pointer_value()),
            Ok(v) if v.is_int_value() => ctx
                .builder
                .build_int_to_ptr(v.into_int_value(), ptr_type, "str_i2p")
                .ok(),
            _ => Some(ptr_type.const_null()),
        }
    } else if val.is_int_value() {
        ctx.builder
            .build_int_to_ptr(val.into_int_value(), ptr_type, "str_i2p")
            .ok()
    } else {
        Some(ptr_type.const_null())
    }
}

fn emit_array_len_direct<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    arr_ptr: inkwell::values::PointerValue<'ctx>,
) -> Option<inkwell::values::IntValue<'ctx>> {
    let is_null = ctx.builder.build_is_null(arr_ptr, "arr_null_check").ok()?;
    let current_block = ctx.builder.get_insert_block()?;
    let func = current_block.get_parent()?;
    let null_block = ctx.context.append_basic_block(func, "arr_len_null");
    let ok_block = ctx.context.append_basic_block(func, "arr_len_ok");
    let done_block = ctx.context.append_basic_block(func, "arr_len_done");
    ctx.builder
        .build_conditional_branch(is_null, null_block, ok_block)
        .ok()?;
    ctx.builder.position_at_end(null_block);
    let zero = ctx.context.i64_type().const_zero();
    ctx.builder.build_unconditional_branch(done_block).ok()?;
    ctx.builder.position_at_end(ok_block);
    let offset = ctx.context.i64_type().const_int(-16i64 as u64, true);
    let header_ptr = unsafe {
        ctx.builder
            .build_gep(
                ctx.context.i8_type(),
                arr_ptr,
                &[offset],
                "arr_header_direct",
            )
            .ok()
    }?;
    let i64_ptr = ctx
        .builder
        .build_pointer_cast(header_ptr, ctx.ptr_type(), "arr_len_i64_ptr")
        .ok()?;
    let len = ctx
        .builder
        .build_load(ctx.context.i64_type(), i64_ptr, "arr_len_val")
        .ok()?;
    ctx.builder.build_unconditional_branch(done_block).ok()?;
    ctx.builder.position_at_end(done_block);
    let phi = ctx
        .builder
        .build_phi(ctx.context.i64_type(), "arr_len_result")
        .ok()?;
    phi.add_incoming(&[(&zero, null_block), (&len, ok_block)]);
    Some(phi.as_basic_value().into_int_value())
}

// ===========================================================================
// Additional Array methods
// ===========================================================================

fn emit_array_pop<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    receiver: BasicValueEnum<'ctx>,
    element_type: doo_core::types::TypeId,
    dest: &Option<Sym>,
) -> Option<BasicValueEnum<'ctx>> {
    use crate::layout::get_array_length_from_data;

    let arr_ptr = value_to_ptr(ctx, receiver)?;
    let i64_type = ctx.context.i64_type();
    let elem_llvm_ty = ctx.get_llvm_type(element_type);

    // ---- Guard: empty array → default value, array unchanged ----
    let len_i64 = get_array_length_from_data(ctx, arr_ptr)?;
    let is_empty = ctx
        .builder
        .build_int_compare(
            inkwell::IntPredicate::EQ,
            len_i64,
            i64_type.const_zero(),
            "pop_empty",
        )
        .ok()?;

    let current_fn = ctx.builder.get_insert_block()?.get_parent()?;
    let empty_bb = ctx.context.append_basic_block(current_fn, "pop_empty_bb");
    let ok_bb = ctx.context.append_basic_block(current_fn, "pop_ok");
    let done_bb = ctx.context.append_basic_block(current_fn, "pop_done");
    ctx.builder
        .build_conditional_branch(is_empty, empty_bb, ok_bb)
        .ok()?;

    ctx.builder.position_at_end(empty_bb);
    let default_val = crate::utils::default_for_type(&*ctx, elem_llvm_ty);
    ctx.builder.build_unconditional_branch(done_bb).ok()?;

    // ---- ok path: original pop body ----
    ctx.builder.position_at_end(ok_bb);

    // Prevent LLVM O3 from tracking pointer provenance through the
    // header write (see original comment).
    let opaque_fn = ctx.get_or_create_doo_opaque_ptr();
    let arr_ptr = ctx
        .builder
        .build_call(opaque_fn, &[arr_ptr.into()], "pop_opaque_ptr")
        .ok()?
        .try_as_basic_value()
        .basic()?
        .into_pointer_value();

    let offset = i64_type.const_int(-16i64 as u64, true);
    let header_ptr = unsafe {
        ctx.builder
            .build_gep(ctx.context.i8_type(), arr_ptr, &[offset], "pop_hdr")
    }
    .ok()?;
    let len_ptr = ctx
        .builder
        .build_pointer_cast(
            header_ptr,
            i64_type.ptr_type(inkwell::AddressSpace::default()),
            "pop_len_ptr",
        )
        .ok()?;
    let len_i64 = ctx
        .builder
        .build_load(i64_type, len_ptr, "pop_len")
        .ok()?
        .into_int_value();
    let new_len = ctx
        .builder
        .build_int_sub(len_i64, i64_type.const_int(1, false), "pop_new_len")
        .ok()?;

    let elem_ptr_ty = ctx.ptr_type();
    let base = ctx
        .builder
        .build_pointer_cast(arr_ptr, elem_ptr_ty, "pop_base")
        .ok()?;
    let elem_ptr = unsafe {
        ctx.builder
            .build_gep(elem_llvm_ty, base, &[new_len], "pop_elem_ptr")
    }
    .ok()?;
    let val = ctx
        .builder
        .build_load(elem_llvm_ty, elem_ptr, "pop_val")
        .ok()?;
    ctx.builder.build_store(len_ptr, new_len).ok()?;
    ctx.builder.build_unconditional_branch(done_bb).ok()?;

    // ---- merge ----
    ctx.builder.position_at_end(done_bb);
    let phi = ctx.builder.build_phi(elem_llvm_ty, "pop_result").ok()?;
    phi.add_incoming(&[(&default_val, empty_bb), (&val, ok_bb)]);
    let result = phi.as_basic_value();
    if let Some(dest_name) = dest {
        ctx.set_temp(&resolve(*dest_name), result);
    }
    Some(result)
}

/// Array.first() — first element, or the type default when empty.
fn emit_array_first<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    receiver: BasicValueEnum<'ctx>,
    element_type: doo_core::types::TypeId,
    dest: &Option<Sym>,
) -> Option<BasicValueEnum<'ctx>> {
    use crate::layout::get_array_length_from_data;

    let arr_ptr = value_to_ptr(ctx, receiver)?;
    let i64_type = ctx.context.i64_type();
    let elem_llvm_ty = ctx.get_llvm_type(element_type);

    let len_i64 = get_array_length_from_data(ctx, arr_ptr)?;
    let is_empty = ctx
        .builder
        .build_int_compare(
            inkwell::IntPredicate::EQ,
            len_i64,
            i64_type.const_zero(),
            "first_empty",
        )
        .ok()?;

    let current_fn = ctx.builder.get_insert_block()?.get_parent()?;
    let empty_bb = ctx.context.append_basic_block(current_fn, "first_empty_bb");
    let ok_bb = ctx.context.append_basic_block(current_fn, "first_ok");
    let done_bb = ctx.context.append_basic_block(current_fn, "first_done");
    ctx.builder
        .build_conditional_branch(is_empty, empty_bb, ok_bb)
        .ok()?;

    ctx.builder.position_at_end(empty_bb);
    let default_val = crate::utils::default_for_type(&*ctx, elem_llvm_ty);
    ctx.builder.build_unconditional_branch(done_bb).ok()?;

    ctx.builder.position_at_end(ok_bb);
    let elem_ptr_ty = ctx.ptr_type();
    let base = ctx
        .builder
        .build_pointer_cast(arr_ptr, elem_ptr_ty, "first_base")
        .ok()?;
    let zero = i64_type.const_zero();
    let elem_ptr = unsafe {
        ctx.builder
            .build_gep(elem_llvm_ty, base, &[zero], "first_elem")
    }
    .ok()?;
    let val = ctx
        .builder
        .build_load(elem_llvm_ty, elem_ptr, "first_val")
        .ok()?;
    ctx.builder.build_unconditional_branch(done_bb).ok()?;

    ctx.builder.position_at_end(done_bb);
    let phi = ctx.builder.build_phi(elem_llvm_ty, "first_result").ok()?;
    phi.add_incoming(&[(&default_val, empty_bb), (&val, ok_bb)]);
    let result = phi.as_basic_value();
    if let Some(dest_name) = dest {
        ctx.set_temp(&resolve(*dest_name), result);
    }
    Some(result)
}

/// Array.last() — last element, or the type default when empty.
fn emit_array_last<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    receiver: BasicValueEnum<'ctx>,
    element_type: doo_core::types::TypeId,
    dest: &Option<Sym>,
) -> Option<BasicValueEnum<'ctx>> {
    use crate::layout::get_array_length_from_data;

    let arr_ptr = value_to_ptr(ctx, receiver)?;
    let i64_type = ctx.context.i64_type();
    let elem_llvm_ty = ctx.get_llvm_type(element_type);

    let len_i64 = get_array_length_from_data(ctx, arr_ptr)?;
    let is_empty = ctx
        .builder
        .build_int_compare(
            inkwell::IntPredicate::EQ,
            len_i64,
            i64_type.const_zero(),
            "last_empty",
        )
        .ok()?;

    let current_fn = ctx.builder.get_insert_block()?.get_parent()?;
    let empty_bb = ctx.context.append_basic_block(current_fn, "last_empty_bb");
    let ok_bb = ctx.context.append_basic_block(current_fn, "last_ok");
    let done_bb = ctx.context.append_basic_block(current_fn, "last_done");
    ctx.builder
        .build_conditional_branch(is_empty, empty_bb, ok_bb)
        .ok()?;

    ctx.builder.position_at_end(empty_bb);
    let default_val = crate::utils::default_for_type(&*ctx, elem_llvm_ty);
    ctx.builder.build_unconditional_branch(done_bb).ok()?;

    ctx.builder.position_at_end(ok_bb);
    let last_idx = ctx
        .builder
        .build_int_sub(len_i64, i64_type.const_int(1, false), "last_idx")
        .ok()?;
    let elem_ptr_ty = ctx.ptr_type();
    let base = ctx
        .builder
        .build_pointer_cast(arr_ptr, elem_ptr_ty, "last_base")
        .ok()?;
    let elem_ptr = unsafe {
        ctx.builder
            .build_gep(elem_llvm_ty, base, &[last_idx], "last_elem")
    }
    .ok()?;
    let val = ctx
        .builder
        .build_load(elem_llvm_ty, elem_ptr, "last_val")
        .ok()?;
    ctx.builder.build_unconditional_branch(done_bb).ok()?;

    ctx.builder.position_at_end(done_bb);
    let phi = ctx.builder.build_phi(elem_llvm_ty, "last_result").ok()?;
    phi.add_incoming(&[(&default_val, empty_bb), (&val, ok_bb)]);
    let result = phi.as_basic_value();
    if let Some(dest_name) = dest {
        ctx.set_temp(&resolve(*dest_name), result);
    }
    Some(result)
}

/// Array.indexOf(value) — find index of first matching element, -1 if not found.
fn emit_array_index_of<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    receiver: BasicValueEnum<'ctx>,
    element_type: doo_core::types::TypeId,
    args: &[MirOperand],
    dest: &Option<Sym>,
) -> Option<BasicValueEnum<'ctx>> {
    let arr_ptr = value_to_ptr(ctx, receiver)?;
    let needle = args.first().and_then(|a| operand_to_value(ctx, a))?;

    // Inline array length access
    let offset = ctx.context.i64_type().const_int(-16i64 as u64, true);
    let header_ptr = unsafe {
        ctx.builder
            .build_gep(ctx.context.i8_type(), arr_ptr, &[offset], "idxof_hdr")
    }
    .ok()?;
    let i64_ptr = ctx
        .builder
        .build_pointer_cast(header_ptr, ctx.ptr_type(), "idxof_len_ptr")
        .ok()?;
    let len_i64 = ctx
        .builder
        .build_load(ctx.context.i64_type(), i64_ptr, "idxof_len")
        .ok()?
        .into_int_value();

    let i64_type = ctx.context.i64_type();
    let bool_type = ctx.context.bool_type();
    let elem_llvm_ty = ctx.get_llvm_type(element_type);
    let elem_ptr_ty = ctx.ptr_type();
    let base = ctx
        .builder
        .build_pointer_cast(arr_ptr, elem_ptr_ty, "idxof_base")
        .ok()?;

    let current_fn = ctx.builder.get_insert_block()?.get_parent()?;
    let loop_bb = ctx.context.append_basic_block(current_fn, "idxof_loop");
    let body_bb = ctx.context.append_basic_block(current_fn, "idxof_body");
    let found_bb = ctx.context.append_basic_block(current_fn, "idxof_found");
    let inc_bb = ctx.context.append_basic_block(current_fn, "idxof_inc");
    let end_bb = ctx.context.append_basic_block(current_fn, "idxof_end");

    let idx_alloca = ctx.alloca_in_entry_block(i64_type, "idxof_idx")?;
    ctx.builder
        .build_store(idx_alloca, i64_type.const_zero())
        .ok()?;
    let res_alloca = ctx.alloca_in_entry_block(i64_type, "idxof_res")?;
    ctx.builder
        .build_store(res_alloca, i64_type.const_int(-1i64 as u64, true))
        .ok()?;

    ctx.builder.build_unconditional_branch(loop_bb).ok()?;

    ctx.builder.position_at_end(loop_bb);
    let idx = ctx
        .builder
        .build_load(i64_type, idx_alloca, "idxof_idx_load")
        .ok()?
        .into_int_value();
    let cond = ctx
        .builder
        .build_int_compare(inkwell::IntPredicate::ULT, idx, len_i64, "idxof_cond")
        .ok()?;
    ctx.builder
        .build_conditional_branch(cond, body_bb, end_bb)
        .ok()?;

    ctx.builder.position_at_end(body_bb);
    let elem_ptr = unsafe {
        ctx.builder
            .build_gep(elem_llvm_ty, base, &[idx], "idxof_elem_ptr")
    }
    .ok()?;
    let elem_val = ctx
        .builder
        .build_load(elem_llvm_ty, elem_ptr, "idxof_elem_val")
        .ok()?;

    // Type-based comparison
    let type_kind = ctx.get_type_kind(element_type);
    let is_eq = match &type_kind {
        Some(TypeKind::Int) | Some(TypeKind::Bool) => {
            if elem_val.is_int_value() && needle.is_int_value() {
                ctx.builder
                    .build_int_compare(
                        inkwell::IntPredicate::EQ,
                        elem_val.into_int_value(),
                        needle.into_int_value(),
                        "idxof_eq_int",
                    )
                    .ok()?
            } else {
                bool_type.const_zero()
            }
        }
        Some(TypeKind::Str) => {
            let ptr_type = ctx.context.ptr_type(AddressSpace::default());
            let strcmp_fn = ctx
                .module
                .get_function(ffi_names::STRCMP)
                .unwrap_or_else(|| {
                    let fn_ty = ctx
                        .i32_type()
                        .fn_type(&[ptr_type.into(), ptr_type.into()], false);
                    ctx.module.add_function(ffi_names::STRCMP, fn_ty, None)
                });
            let ep = if elem_val.is_pointer_value() {
                elem_val.into_pointer_value()
            } else if elem_val.is_struct_value() {
                match ctx
                    .builder
                    .build_extract_value(elem_val.into_struct_value(), 0, "idxof_ep")
                {
                    Ok(v) if v.is_pointer_value() => v.into_pointer_value(),
                    Ok(v) if v.is_int_value() => ctx
                        .builder
                        .build_int_to_ptr(v.into_int_value(), ptr_type, "idxof_i2p")
                        .ok()
                        .unwrap_or(ptr_type.const_null()),
                    _ => ptr_type.const_null(),
                }
            } else if elem_val.is_int_value() {
                ctx.builder
                    .build_int_to_ptr(elem_val.into_int_value(), ptr_type, "idxof_i2p")
                    .ok()
                    .unwrap_or(ptr_type.const_null())
            } else {
                ptr_type.const_null()
            };
            let np = if needle.is_pointer_value() {
                needle.into_pointer_value()
            } else if needle.is_struct_value() {
                match ctx
                    .builder
                    .build_extract_value(needle.into_struct_value(), 0, "idxof_np")
                {
                    Ok(v) if v.is_pointer_value() => v.into_pointer_value(),
                    Ok(v) if v.is_int_value() => ctx
                        .builder
                        .build_int_to_ptr(v.into_int_value(), ptr_type, "idxof_ni2p")
                        .ok()
                        .unwrap_or(ptr_type.const_null()),
                    _ => ptr_type.const_null(),
                }
            } else if needle.is_int_value() {
                ctx.builder
                    .build_int_to_ptr(needle.into_int_value(), ptr_type, "idxof_ni2p")
                    .ok()
                    .unwrap_or(ptr_type.const_null())
            } else {
                ptr_type.const_null()
            };
            let cmp_result = ctx
                .builder
                .build_call(strcmp_fn, &[ep.into(), np.into()], "idxof_strcmp")
                .ok()?;
            let cmp_int = cmp_result.try_as_basic_value().basic()?.into_int_value();
            ctx.builder
                .build_int_compare(
                    inkwell::IntPredicate::EQ,
                    cmp_int,
                    ctx.i32_type().const_zero(),
                    "idxof_str_eq",
                )
                .ok()?
        }
        Some(TypeKind::Float32 | TypeKind::Float64) => {
            if elem_val.is_float_value() && needle.is_float_value() {
                ctx.builder
                    .build_float_compare(
                        inkwell::FloatPredicate::OEQ,
                        elem_val.into_float_value(),
                        needle.into_float_value(),
                        "idxof_eq_flt",
                    )
                    .ok()?
            } else {
                bool_type.const_zero()
            }
        }
        _ => bool_type.const_zero(),
    };

    ctx.builder
        .build_conditional_branch(is_eq, found_bb, inc_bb)
        .ok()?;

    ctx.builder.position_at_end(found_bb);
    ctx.builder.build_store(res_alloca, idx).ok()?;
    ctx.builder.build_unconditional_branch(end_bb).ok()?;

    ctx.builder.position_at_end(inc_bb);
    let next_idx = ctx
        .builder
        .build_int_add(idx, i64_type.const_int(1, false), "idxof_next")
        .ok()?;
    ctx.builder.build_store(idx_alloca, next_idx).ok()?;
    ctx.builder.build_unconditional_branch(loop_bb).ok()?;

    ctx.builder.position_at_end(end_bb);
    let dest_str = dest
        .map(|s| resolve(s))
        .unwrap_or_else(|| "idxof_result".to_string());
    let res = ctx
        .builder
        .build_load(i64_type, res_alloca, &dest_str)
        .ok()?;
    ctx.set_temp(&dest_str, res);
    Some(res)
}

/// Array.clear() — set length to 0.
fn emit_array_clear<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    receiver: BasicValueEnum<'ctx>,
    dest: &Option<Sym>,
) -> Option<BasicValueEnum<'ctx>> {
    use crate::layout::set_array_length_from_data;

    let arr_ptr = value_to_ptr(ctx, receiver)?;
    let zero = ctx.context.i64_type().const_zero();
    set_array_length_from_data(ctx, arr_ptr, zero)?;
    None // clear returns void
}

/// Array.capacity() — get capacity from header.
fn emit_array_capacity<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    receiver: BasicValueEnum<'ctx>,
    dest: &Option<Sym>,
) -> Option<BasicValueEnum<'ctx>> {
    use crate::layout::get_array_capacity_from_data;

    let arr_ptr = value_to_ptr(ctx, receiver)?;
    let cap = get_array_capacity_from_data(ctx, arr_ptr)?;
    let result: BasicValueEnum = cap.into();
    if let Some(dest_name) = dest {
        ctx.set_temp(&resolve(*dest_name), result);
    }
    Some(result)
}

/// Array.swap(i, j) — swap two elements.
fn emit_array_swap<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    receiver: BasicValueEnum<'ctx>,
    element_type: doo_core::types::TypeId,
    args: &[MirOperand],
    dest: &Option<Sym>,
) -> Option<BasicValueEnum<'ctx>> {
    let arr_ptr = value_to_ptr(ctx, receiver)?;
    let i_val = args.first().and_then(|a| operand_to_value(ctx, a))?;
    let j_val = args.get(1).and_then(|a| operand_to_value(ctx, a))?;

    let i64_type = ctx.context.i64_type();
    let i = if i_val.is_int_value() {
        i_val.into_int_value()
    } else {
        return None;
    };
    let j = if j_val.is_int_value() {
        j_val.into_int_value()
    } else {
        return None;
    };

    let elem_llvm_ty = ctx.get_llvm_type(element_type);
    let elem_ptr_ty = ctx.ptr_type();
    let base = ctx
        .builder
        .build_pointer_cast(arr_ptr, elem_ptr_ty, "swap_base")
        .ok()?;

    // Load element at i
    let ptr_i = unsafe {
        ctx.builder
            .build_gep(elem_llvm_ty, base, &[i], "swap_i_ptr")
    }
    .ok()?;
    let val_i = ctx
        .builder
        .build_load(elem_llvm_ty, ptr_i, "swap_val_i")
        .ok()?;

    // Load element at j
    let ptr_j = unsafe {
        ctx.builder
            .build_gep(elem_llvm_ty, base, &[j], "swap_j_ptr")
    }
    .ok()?;
    let val_j = ctx
        .builder
        .build_load(elem_llvm_ty, ptr_j, "swap_val_j")
        .ok()?;

    // Swap
    ctx.builder.build_store(ptr_i, val_j).ok()?;
    ctx.builder.build_store(ptr_j, val_i).ok()?;

    None // swap returns void
}

/// Array.reverse() — reverse elements in place.
fn emit_array_reverse<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    receiver: BasicValueEnum<'ctx>,
    element_type: doo_core::types::TypeId,
    dest: &Option<Sym>,
) -> Option<BasicValueEnum<'ctx>> {
    use crate::layout::get_array_length_from_data;

    let arr_ptr = value_to_ptr(ctx, receiver)?;
    let len_i64 = get_array_length_from_data(ctx, arr_ptr)?;

    let i64_type = ctx.context.i64_type();
    let elem_llvm_ty = ctx.get_llvm_type(element_type);
    let elem_ptr_ty = ctx.ptr_type();
    let base = ctx
        .builder
        .build_pointer_cast(arr_ptr, elem_ptr_ty, "rev_base")
        .ok()?;

    let current_fn = ctx.builder.get_insert_block()?.get_parent()?;
    let loop_bb = ctx.context.append_basic_block(current_fn, "rev_loop");
    let body_bb = ctx.context.append_basic_block(current_fn, "rev_body");
    let inc_bb = ctx.context.append_basic_block(current_fn, "rev_inc");
    let end_bb = ctx.context.append_basic_block(current_fn, "rev_end");

    let i_alloca = ctx.alloca_in_entry_block(i64_type, "rev_i")?;
    ctx.builder
        .build_store(i_alloca, i64_type.const_zero())
        .ok()?;

    ctx.builder.build_unconditional_branch(loop_bb).ok()?;

    ctx.builder.position_at_end(loop_bb);
    let i = ctx
        .builder
        .build_load(i64_type, i_alloca, "rev_i_load")
        .ok()?
        .into_int_value();
    // Condition: i < len/2
    let half_len = ctx
        .builder
        .build_int_signed_div(len_i64, i64_type.const_int(2, false), "rev_half")
        .ok()?;
    let cond = ctx
        .builder
        .build_int_compare(inkwell::IntPredicate::SLT, i, half_len, "rev_cond")
        .ok()?;
    ctx.builder
        .build_conditional_branch(cond, body_bb, end_bb)
        .ok()?;

    ctx.builder.position_at_end(body_bb);
    // j = len - 1 - i
    let j = ctx
        .builder
        .build_int_sub(
            ctx.builder
                .build_int_sub(len_i64, i64_type.const_int(1, false), "rev_j1")
                .ok()?,
            i,
            "rev_j",
        )
        .ok()?;

    // Swap i and j
    let ptr_i = unsafe { ctx.builder.build_gep(elem_llvm_ty, base, &[i], "rev_pi") }.ok()?;
    let val_i = ctx.builder.build_load(elem_llvm_ty, ptr_i, "rev_vi").ok()?;
    let ptr_j = unsafe { ctx.builder.build_gep(elem_llvm_ty, base, &[j], "rev_pj") }.ok()?;
    let val_j = ctx.builder.build_load(elem_llvm_ty, ptr_j, "rev_vj").ok()?;
    ctx.builder.build_store(ptr_i, val_j).ok()?;
    ctx.builder.build_store(ptr_j, val_i).ok()?;

    ctx.builder.build_unconditional_branch(inc_bb).ok()?;

    ctx.builder.position_at_end(inc_bb);
    let next_i = ctx
        .builder
        .build_int_add(i, i64_type.const_int(1, false), "rev_next_i")
        .ok()?;
    ctx.builder.build_store(i_alloca, next_i).ok()?;
    ctx.builder.build_unconditional_branch(loop_bb).ok()?;

    ctx.builder.position_at_end(end_bb);
    None // reverse returns void
}

/// Array.fill(value) — set all elements to value.
fn emit_array_fill<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    receiver: BasicValueEnum<'ctx>,
    element_type: doo_core::types::TypeId,
    args: &[MirOperand],
    dest: &Option<Sym>,
) -> Option<BasicValueEnum<'ctx>> {
    use crate::layout::get_array_length_from_data;

    let arr_ptr = value_to_ptr(ctx, receiver)?;
    let fill_val = args.first().and_then(|a| operand_to_value(ctx, a))?;
    let len_i64 = get_array_length_from_data(ctx, arr_ptr)?;

    let i64_type = ctx.context.i64_type();
    let elem_llvm_ty = ctx.get_llvm_type(element_type);
    let elem_ptr_ty = ctx.ptr_type();
    let base = ctx
        .builder
        .build_pointer_cast(arr_ptr, elem_ptr_ty, "fill_base")
        .ok()?;

    let current_fn = ctx.builder.get_insert_block()?.get_parent()?;
    let loop_bb = ctx.context.append_basic_block(current_fn, "fill_loop");
    let body_bb = ctx.context.append_basic_block(current_fn, "fill_body");
    let inc_bb = ctx.context.append_basic_block(current_fn, "fill_inc");
    let end_bb = ctx.context.append_basic_block(current_fn, "fill_end");

    let idx_alloca = ctx.alloca_in_entry_block(i64_type, "fill_idx")?;
    ctx.builder
        .build_store(idx_alloca, i64_type.const_zero())
        .ok()?;

    ctx.builder.build_unconditional_branch(loop_bb).ok()?;

    ctx.builder.position_at_end(loop_bb);
    let idx = ctx
        .builder
        .build_load(i64_type, idx_alloca, "fill_idx_load")
        .ok()?
        .into_int_value();
    let cond = ctx
        .builder
        .build_int_compare(inkwell::IntPredicate::ULT, idx, len_i64, "fill_cond")
        .ok()?;
    ctx.builder
        .build_conditional_branch(cond, body_bb, end_bb)
        .ok()?;

    ctx.builder.position_at_end(body_bb);
    let elem_ptr = unsafe {
        ctx.builder
            .build_gep(elem_llvm_ty, base, &[idx], "fill_elem_ptr")
    }
    .ok()?;
    ctx.builder.build_store(elem_ptr, fill_val).ok()?;
    ctx.builder.build_unconditional_branch(inc_bb).ok()?;

    ctx.builder.position_at_end(inc_bb);
    let next_idx = ctx
        .builder
        .build_int_add(idx, i64_type.const_int(1, false), "fill_next")
        .ok()?;
    ctx.builder.build_store(idx_alloca, next_idx).ok()?;
    ctx.builder.build_unconditional_branch(loop_bb).ok()?;

    ctx.builder.position_at_end(end_bb);
    None // fill returns void
}

/// Array.count(value) — count occurrences of value.
fn emit_array_count<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    receiver: BasicValueEnum<'ctx>,
    element_type: doo_core::types::TypeId,
    args: &[MirOperand],
    dest: &Option<Sym>,
) -> Option<BasicValueEnum<'ctx>> {
    use crate::layout::get_array_length_from_data;

    let arr_ptr = value_to_ptr(ctx, receiver)?;
    let needle = args.first().and_then(|a| operand_to_value(ctx, a))?;
    let len_i64 = get_array_length_from_data(ctx, arr_ptr)?;

    let i64_type = ctx.context.i64_type();
    let bool_type = ctx.context.bool_type();
    let elem_llvm_ty = ctx.get_llvm_type(element_type);
    let elem_ptr_ty = ctx.ptr_type();
    let base = ctx
        .builder
        .build_pointer_cast(arr_ptr, elem_ptr_ty, "cnt_base")
        .ok()?;

    let current_fn = ctx.builder.get_insert_block()?.get_parent()?;
    let loop_bb = ctx.context.append_basic_block(current_fn, "cnt_loop");
    let body_bb = ctx.context.append_basic_block(current_fn, "cnt_body");
    let match_bb = ctx.context.append_basic_block(current_fn, "cnt_match");
    let inc_bb = ctx.context.append_basic_block(current_fn, "cnt_inc");
    let end_bb = ctx.context.append_basic_block(current_fn, "cnt_end");

    let idx_alloca = ctx.alloca_in_entry_block(i64_type, "cnt_idx")?;
    ctx.builder
        .build_store(idx_alloca, i64_type.const_zero())
        .ok()?;
    let res_alloca = ctx.alloca_in_entry_block(i64_type, "cnt_res")?;
    ctx.builder
        .build_store(res_alloca, i64_type.const_zero())
        .ok()?;

    ctx.builder.build_unconditional_branch(loop_bb).ok()?;

    ctx.builder.position_at_end(loop_bb);
    let idx = ctx
        .builder
        .build_load(i64_type, idx_alloca, "cnt_idx_load")
        .ok()?
        .into_int_value();
    let cond = ctx
        .builder
        .build_int_compare(inkwell::IntPredicate::ULT, idx, len_i64, "cnt_cond")
        .ok()?;
    ctx.builder
        .build_conditional_branch(cond, body_bb, end_bb)
        .ok()?;

    ctx.builder.position_at_end(body_bb);
    let elem_ptr = unsafe {
        ctx.builder
            .build_gep(elem_llvm_ty, base, &[idx], "cnt_elem_ptr")
    }
    .ok()?;
    let elem_val = ctx
        .builder
        .build_load(elem_llvm_ty, elem_ptr, "cnt_elem_val")
        .ok()?;

    // Simple int comparison
    let type_kind = ctx.get_type_kind(element_type);

    let type_kind = ctx.get_type_kind(element_type);
    let is_eq = match &type_kind {
        Some(TypeKind::Int) | Some(TypeKind::Bool) => {
            if elem_val.is_int_value() && needle.is_int_value() {
                ctx.builder
                    .build_int_compare(
                        inkwell::IntPredicate::EQ,
                        elem_val.into_int_value(),
                        needle.into_int_value(),
                        "cnt_eq",
                    )
                    .ok()?
            } else {
                bool_type.const_zero()
            }
        }
        Some(TypeKind::Str) => {
            let ep = str_value_to_char_ptr(ctx, elem_val)?;
            let np = str_value_to_char_ptr(ctx, needle)?;
            let ptr_type = ctx.context.i8_type().ptr_type(AddressSpace::default());
            let strcmp_fn = ctx
                .module
                .get_function(ffi_names::STRCMP)
                .unwrap_or_else(|| {
                    let fn_ty = ctx
                        .i32_type()
                        .fn_type(&[ptr_type.into(), ptr_type.into()], false);
                    ctx.module.add_function(ffi_names::STRCMP, fn_ty, None)
                });
            let cmp_result = ctx
                .builder
                .build_call(strcmp_fn, &[ep.into(), np.into()], "cnt_strcmp")
                .ok()?;
            let cmp_int = cmp_result.try_as_basic_value().basic()?.into_int_value();
            ctx.builder
                .build_int_compare(
                    inkwell::IntPredicate::EQ,
                    cmp_int,
                    ctx.i32_type().const_zero(),
                    "cnt_str_eq",
                )
                .ok()?
        }
        Some(TypeKind::Float32 | TypeKind::Float64) => {
            if elem_val.is_float_value() && needle.is_float_value() {
                ctx.builder
                    .build_float_compare(
                        inkwell::FloatPredicate::OEQ,
                        elem_val.into_float_value(),
                        needle.into_float_value(),
                        "cnt_eq_flt",
                    )
                    .ok()?
            } else {
                bool_type.const_zero()
            }
        }
        _ => bool_type.const_zero(),
    };

    ctx.builder
        .build_conditional_branch(is_eq, match_bb, inc_bb)
        .ok()?;

    ctx.builder.position_at_end(match_bb);
    let cur_count = ctx
        .builder
        .build_load(i64_type, res_alloca, "cnt_cur")
        .ok()?
        .into_int_value();
    let new_count = ctx
        .builder
        .build_int_add(cur_count, i64_type.const_int(1, false), "cnt_new")
        .ok()?;
    ctx.builder.build_store(res_alloca, new_count).ok()?;
    ctx.builder.build_unconditional_branch(inc_bb).ok()?;

    ctx.builder.position_at_end(inc_bb);
    let next_idx = ctx
        .builder
        .build_int_add(idx, i64_type.const_int(1, false), "cnt_next")
        .ok()?;
    ctx.builder.build_store(idx_alloca, next_idx).ok()?;
    ctx.builder.build_unconditional_branch(loop_bb).ok()?;

    ctx.builder.position_at_end(end_bb);
    let dest_str = dest
        .map(|s| resolve(s))
        .unwrap_or_else(|| "cnt_result".to_string());
    let res = ctx
        .builder
        .build_load(i64_type, res_alloca, &dest_str)
        .ok()?;
    ctx.set_temp(&dest_str, res);
    Some(res)
}

/// Array.set(index, value) — set element at index.
fn emit_array_set_method<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    receiver: BasicValueEnum<'ctx>,
    element_type: doo_core::types::TypeId,
    args: &[MirOperand],
    dest: &Option<Sym>,
) -> Option<BasicValueEnum<'ctx>> {
    let arr_ptr = value_to_ptr(ctx, receiver)?;
    let idx_val = args.first().and_then(|a| operand_to_value(ctx, a))?;
    let val = args.get(1).and_then(|a| operand_to_value(ctx, a))?;

    if !idx_val.is_int_value() {
        return None;
    }
    let idx = idx_val.into_int_value();

    let elem_llvm_ty = ctx.get_llvm_type(element_type);
    let elem_ptr_ty = ctx.ptr_type();
    let base = ctx
        .builder
        .build_pointer_cast(arr_ptr, elem_ptr_ty, "setm_base")
        .ok()?;
    let elem_ptr = unsafe {
        ctx.builder
            .build_gep(elem_llvm_ty, base, &[idx], "setm_elem_ptr")
    }
    .ok()?;

    let store_val = if elem_llvm_ty.is_pointer_type() && val.is_int_value() {
        ctx.builder
            .build_int_to_ptr(
                val.into_int_value(),
                elem_llvm_ty.into_pointer_type(),
                "setm_i2p",
            )
            .ok()
            .map(|p| p.into())
            .unwrap_or(val)
    } else {
        val
    };
    ctx.builder.build_store(elem_ptr, store_val).ok()?;
    None // set returns void
}
