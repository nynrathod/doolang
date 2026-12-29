//! Memory intrinsics — generic raw memory operations std builds on.

use crate::context::CodegenContext;
use crate::utils::operand_to_value;
use doo_core::types::TypeId;
use doo_mir::sym::{resolve, Sym};
use doo_mir::MirOperand;
use inkwell::types::{BasicType, BasicTypeEnum};
use inkwell::values::BasicValueEnum;

pub fn try_emit_intrinsic<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    receiver: &MirOperand,
    method: &str,
    args: &[MirOperand],
    arg_types: &[TypeId],
    return_type: Option<TypeId>,
    dest: &Option<Sym>,
) -> Option<BasicValueEnum<'ctx>> {
    let _ = (arg_types, return_type);
    let module_name = match receiver {
        MirOperand::Global(name) => resolve(*name),
        _ => return None,
    };
    let result: BasicValueEnum<'ctx> = match (module_name.as_str(), method) {
        ("Ptr", "Read") => emit_read(ctx, args, dest)?,
        ("Ptr", "Take") => emit_read(ctx, args, dest)?,
        ("Ptr", "Write") => emit_write(ctx, args)?,
        ("Ptr", "Swap") => emit_swap(ctx, args)?,
        ("Ptr", "Shift") => emit_shift(ctx, args)?,
        ("Ptr", "Transfer") => emit_transfer(ctx, args)?,
        ("Ptr", "CopyBytes") => emit_copy_bytes(ctx, args)?,
        ("Ptr", "MoveBytes") => emit_move_bytes(ctx, args)?,
        ("Ptr", "Rotl") => emit_rotl(ctx, args, dest)?,
        ("Ptr", "WrapAdd") => emit_wrap_add(ctx, args, dest)?,
        ("Ptr", "CloneValue") => emit_clone_value(ctx, args, dest)?,
        ("Ptr", "KindCode") => emit_kind_code(ctx, args, dest)?,
        ("Ptr", "DropRange") => emit_drop_range(ctx, args)?,
        ("Ptr", "CloneRange") => emit_clone_range(ctx, args, dest)?,
        ("Ptr", "SizeOf") => emit_size_of(ctx, args, dest)?,
        ("Mem", "Grow") => emit_grow(ctx, args, dest)?,
        ("Mem", "Free") => emit_free(ctx, args)?,
        _ => return None,
    };
    Some(result)
}

fn witness_type(ctx: &CodegenContext<'_>, args: &[MirOperand], idx: usize) -> Option<TypeId> {
    let name = match args.get(idx)? {
        MirOperand::Const(doo_mir::MirConst::Str(s)) => s.clone(),
        _ => return None,
    };
    ctx.type_registry.lookup(&name)
}

fn elem_llvm<'ctx>(ctx: &CodegenContext<'ctx>, ty: TypeId) -> Option<BasicTypeEnum<'ctx>> {
    // The element's MEMORY representation: struct elements live inline
    // in the buffer (24-byte Array descriptors, 16-byte Points), so
    // gep math and sizeof must use the aggregate type, not the pointer
    // value representation.
    Some(ctx.get_llvm_memory_type(ty))
}

fn int_val<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    args: &[MirOperand],
    i: usize,
) -> Option<inkwell::values::IntValue<'ctx>> {
    let v = operand_to_value(ctx, args.get(i)?)?;
    // An address may arrive as a raw word or as a typed pointer
    // (locals' storage classes depend on inference); accept both.
    if v.is_int_value() {
        Some(v.into_int_value())
    } else if v.is_pointer_value() {
        ctx.builder
            .build_ptr_to_int(v.into_pointer_value(), ctx.i64_type(), "iv_addr")
            .ok()
    } else {
        None
    }
}

fn dummy<'ctx>(ctx: &mut CodegenContext<'ctx>) -> BasicValueEnum<'ctx> {
    ctx.context.i64_type().const_zero().into()
}

fn to_ptr<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    v: BasicValueEnum<'ctx>,
    name: &str,
) -> Option<inkwell::values::PointerValue<'ctx>> {
    if v.is_pointer_value() {
        Some(v.into_pointer_value())
    } else if v.is_int_value() {
        ctx.builder
            .build_int_to_ptr(v.into_int_value(), ctx.ptr_type(), name)
            .ok()
    } else {
        None
    }
}

fn coerce<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    val: BasicValueEnum<'ctx>,
    ty: BasicTypeEnum<'ctx>,
) -> BasicValueEnum<'ctx> {
    if ty.is_pointer_type() && val.is_int_value() {
        if let Ok(p) =
            ctx.builder
                .build_int_to_ptr(val.into_int_value(), ty.into_pointer_type(), "intrin_i2p")
        {
            return p.into();
        }
    }
    if ty.is_int_type() && val.is_pointer_value() {
        if let Ok(i) =
            ctx.builder
                .build_ptr_to_int(val.into_pointer_value(), ty.into_int_type(), "intrin_p2i")
        {
            return i.into();
        }
    }
    val
}

fn emit_read<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    args: &[MirOperand],
    dest: &Option<Sym>,
) -> Option<BasicValueEnum<'ctx>> {
    let ty = witness_type(ctx, args, 0)?;
    let elem = elem_llvm(ctx, ty)?;
    let addr = int_val(ctx, args, 1)?;
    let index = int_val(ctx, args, 2)?;
    let base = ctx
        .builder
        .build_int_to_ptr(addr, ctx.ptr_type(), "read_base")
        .ok()?;
    let elem_ptr = unsafe { ctx.builder.build_gep(elem, base, &[index], "read_elem") }.ok()?;
    let val = ctx.builder.build_load(elem, elem_ptr, "read_val").ok()?;
    // A struct element loads as an aggregate — materialize it into a
    // stack slot so the value travels as a slot pointer like every
    // other struct value.
    let val = if val.is_struct_value() {
        let struct_ty = val.into_struct_value().get_type();
        let slot = ctx.alloca_in_entry_block(struct_ty, "read_slot")?;
        ctx.builder.build_store(slot, val).ok();
        slot.into()
    } else {
        val
    };
    if let Some(d) = dest {
        ctx.set_temp(&resolve(*d), val);
        ctx.set_variable_type(&resolve(*d), ty);
    }
    Some(val)
}

fn emit_write<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    args: &[MirOperand],
) -> Option<BasicValueEnum<'ctx>> {
    let ty = witness_type(ctx, args, 0)?;
    let elem = elem_llvm(ctx, ty)?;
    let addr = int_val(ctx, args, 1)?;
    let index = int_val(ctx, args, 2)?;
    let value = operand_to_value(ctx, args.get(3)?)?;
    let base = ctx
        .builder
        .build_int_to_ptr(addr, ctx.ptr_type(), "write_base")
        .ok()?;
    let elem_ptr = unsafe { ctx.builder.build_gep(elem, base, &[index], "write_elem") }.ok()?;
    // Struct elements store inline: the value operand is a slot
    // pointer — load the aggregate out of it first.
    let store_val = if elem.is_struct_type() && value.is_pointer_value() {
        ctx.builder
            .build_load(
                elem.into_struct_type(),
                value.into_pointer_value(),
                "write_agg",
            )
            .unwrap_or(value)
    } else {
        coerce(ctx, value, elem)
    };
    ctx.builder.build_store(elem_ptr, store_val).ok()?;
    Some(dummy(ctx))
}

fn emit_swap<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    args: &[MirOperand],
) -> Option<BasicValueEnum<'ctx>> {
    let ty = witness_type(ctx, args, 0)?;
    let elem = elem_llvm(ctx, ty)?;
    let addr = int_val(ctx, args, 1)?;
    let i = int_val(ctx, args, 2)?;
    let j = int_val(ctx, args, 3)?;
    let base = ctx
        .builder
        .build_int_to_ptr(addr, ctx.ptr_type(), "swap_base")
        .ok()?;
    let pi = unsafe { ctx.builder.build_gep(elem, base, &[i], "swap_i") }.ok()?;
    let pj = unsafe { ctx.builder.build_gep(elem, base, &[j], "swap_j") }.ok()?;
    let vi = ctx.builder.build_load(elem, pi, "swap_vi").ok()?;
    let vj = ctx.builder.build_load(elem, pj, "swap_vj").ok()?;
    ctx.builder.build_store(pi, vj).ok()?;
    ctx.builder.build_store(pj, vi).ok()?;
    Some(dummy(ctx))
}

fn memcpy_fn<'ctx>(ctx: &mut CodegenContext<'ctx>) -> inkwell::values::FunctionValue<'ctx> {
    ctx.module
        .get_function(doo_core::constants::ffi_names::MEMCPY)
        .unwrap_or_else(|| {
            let ptr = ctx.ptr_type();
            let fn_ty = ctx
                .context
                .void_type()
                .fn_type(&[ptr.into(), ptr.into(), ctx.i64_type().into()], false);
            ctx.module
                .add_function(doo_core::constants::ffi_names::MEMCPY, fn_ty, None)
        })
}

fn memmove_fn<'ctx>(ctx: &mut CodegenContext<'ctx>) -> inkwell::values::FunctionValue<'ctx> {
    ctx.module.get_function("memmove").unwrap_or_else(|| {
        let ptr = ctx.ptr_type();
        let fn_ty = ctx
            .context
            .void_type()
            .fn_type(&[ptr.into(), ptr.into(), ctx.i64_type().into()], false);
        ctx.module.add_function("memmove", fn_ty, None)
    })
}

fn emit_shift<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    args: &[MirOperand],
) -> Option<BasicValueEnum<'ctx>> {
    let ty = witness_type(ctx, args, 0)?;
    let elem = elem_llvm(ctx, ty)?;
    let sz = elem.size_of()?;
    let addr = int_val(ctx, args, 1)?;
    let from = int_val(ctx, args, 2)?;
    let to = int_val(ctx, args, 3)?;
    let count = int_val(ctx, args, 4)?;
    let base = ctx
        .builder
        .build_int_to_ptr(addr, ctx.ptr_type(), "shift_base")
        .ok()?;
    let src_off = ctx.builder.build_int_mul(from, sz, "shift_src").ok()?;
    let dst_off = ctx.builder.build_int_mul(to, sz, "shift_dst").ok()?;
    let bytes = ctx.builder.build_int_mul(count, sz, "shift_bytes").ok()?;
    let src = unsafe {
        ctx.builder
            .build_gep(ctx.context.i8_type(), base, &[src_off], "shift_src_p")
    }
    .ok()?;
    let dst = unsafe {
        ctx.builder
            .build_gep(ctx.context.i8_type(), base, &[dst_off], "shift_dst_p")
    }
    .ok()?;
    let mv = memmove_fn(ctx);
    ctx.builder
        .build_call(mv, &[dst.into(), src.into(), bytes.into()], "shift_call")
        .ok()?;
    Some(dummy(ctx))
}

fn emit_transfer<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    args: &[MirOperand],
) -> Option<BasicValueEnum<'ctx>> {
    let ty = witness_type(ctx, args, 0)?;
    let elem = elem_llvm(ctx, ty)?;
    let sz = elem.size_of()?;
    let src_addr = int_val(ctx, args, 1)?;
    let dst_addr = int_val(ctx, args, 2)?;
    let count = int_val(ctx, args, 3)?;
    let src = ctx
        .builder
        .build_int_to_ptr(src_addr, ctx.ptr_type(), "xfer_src")
        .ok()?;
    let dst = ctx
        .builder
        .build_int_to_ptr(dst_addr, ctx.ptr_type(), "xfer_dst")
        .ok()?;
    let bytes = ctx.builder.build_int_mul(count, sz, "xfer_bytes").ok()?;
    let mc = memcpy_fn(ctx);
    ctx.builder
        .build_call(mc, &[dst.into(), src.into(), bytes.into()], "xfer_call")
        .ok()?;
    Some(dummy(ctx))
}

/// memmove of raw bytes — the overlapping-safe shift primitive.
fn emit_move_bytes<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    args: &[MirOperand],
) -> Option<BasicValueEnum<'ctx>> {
    let src_val = operand_to_value(ctx, args.get(0)?)?;
    let dst_val = operand_to_value(ctx, args.get(1)?)?;
    let src = to_ptr(ctx, src_val, "mv_src")?;
    let dst = to_ptr(ctx, dst_val, "mv_dst")?;

    let bytes = int_val(ctx, args, 2)?;
    let mv = ctx.module.get_function("memmove").unwrap_or_else(|| {
        let ptr = ctx.ptr_type();
        let fn_ty = ctx
            .context
            .void_type()
            .fn_type(&[ptr.into(), ptr.into(), ctx.i64_type().into()], false);
        ctx.module.add_function("memmove", fn_ty, None)
    });
    ctx.builder
        .build_call(mv, &[dst.into(), src.into(), bytes.into()], "mv_call")
        .ok()?;
    Some(dummy(ctx))
}

/// A compile-time constant classifying the witness type: 1 = integer
/// family, 2 = float, 3 = bool, 4 = string, 0 = other. Computed from
/// the registry — the same source of truth as every other type
/// decision. LLVM folds the branch away.
fn emit_kind_code<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    args: &[MirOperand],
    dest: &Option<Sym>,
) -> Option<BasicValueEnum<'ctx>> {
    use doo_core::types::TypeKind;
    let ty = witness_type(ctx, args, 0)?;
    let code: i64 = match &ctx.get_type_kind(ty)? {
        TypeKind::Int
        | TypeKind::Int8
        | TypeKind::Int16
        | TypeKind::Int32
        | TypeKind::Int64
        | TypeKind::UInt8
        | TypeKind::UInt16
        | TypeKind::UInt32
        | TypeKind::UInt64
        | TypeKind::UInt => 1,
        TypeKind::Float32 | TypeKind::Float64 => 2,
        TypeKind::Bool => 3,
        TypeKind::Str => 4,
        _ => 0,
    };
    let result = ctx.context.i64_type().const_int(code as u64, false);
    if let Some(d) = dest {
        ctx.set_temp(&resolve(*d), result.into());
    }
    Some(result.into())
}

/// Rotate-left on the 64-bit word (Ptr.Rotl) — a hashing primitive.
fn emit_rotl<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    args: &[MirOperand],
    dest: &Option<Sym>,
) -> Option<BasicValueEnum<'ctx>> {
    let x = operand_to_value(ctx, args.get(0)?)?;
    let b = operand_to_value(ctx, args.get(1)?)?;
    let (x, b) = (x.into_int_value(), b.into_int_value());
    let i64_ty = ctx.i64_type();
    // Mask the rotation amount to [0, 64) so any input word is sound.
    let sixty_four = i64_ty.const_int(64, false);
    let b = ctx
        .builder
        .build_and(b, i64_ty.const_int(63, false), "rotl_mask")
        .ok()?;
    // x << b | x >> (64 - b) — plain shifts, no poison flags.
    let sh = ctx.builder.build_left_shift(x, b, "rotl_shl").ok()?;
    let amt = ctx.builder.build_int_sub(sixty_four, b, "rotl_amt").ok()?;
    let sr = ctx.builder.build_right_shift(x, amt, false, "rotl_shr").ok()?;
    let result = ctx.builder.build_or(sh, sr, "rotl").ok()?;
    if let Some(d) = dest {
        ctx.set_temp(&resolve(*d), result.into());
    }
    Some(result.into())
}

/// Wrapping 64-bit addition (Ptr.WrapAdd) — hashing arithmetic needs
/// wrap-around, not the checked/nsw default.
fn emit_wrap_add<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    args: &[MirOperand],
    dest: &Option<Sym>,
) -> Option<BasicValueEnum<'ctx>> {
    let a = operand_to_value(ctx, args.get(0)?)?;
    let b = operand_to_value(ctx, args.get(1)?)?;
    let (a, b) = (a.into_int_value(), b.into_int_value());
    let result = ctx.builder.build_int_add(a, b, "wrap_add").ok()?;
    if let Some(d) = dest {
        ctx.set_temp(&resolve(*d), result.into());
    }
    Some(result.into())
}

/// Deep-clone ONE value through its type's clone glue
/// (Ptr.CloneValue<T>(witness, value) -> T) — the primitive std's
/// get()/at() use to hand out owned snapshots.
fn emit_clone_value<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    args: &[MirOperand],
    dest: &Option<Sym>,
) -> Option<BasicValueEnum<'ctx>> {
    let ty = witness_type(ctx, args, 0)?;
    let dest_name = dest
        .map(|d| resolve(d).to_string())
        .unwrap_or_else(|| "__clone_value".to_string());
    let kind = ctx.get_type_kind(ty);
    let value = operand_to_value(ctx, args.get(1)?)?;
    let cloned =
        super::super::memory::emit_deep_clone_val(ctx, &dest_name, value, kind, None)?;
    if let Some(d) = dest {
        ctx.set_temp(&resolve(*d), cloned);
        ctx.set_variable_type(&resolve(*d), ty);
    }
    Some(cloned)
}

fn emit_copy_bytes<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    args: &[MirOperand],
) -> Option<BasicValueEnum<'ctx>> {
    let src_val = operand_to_value(ctx, args.get(0)?)?;
    let dst_val = operand_to_value(ctx, args.get(1)?)?;
    let src = to_ptr(ctx, src_val, "cb_src")?;
    let dst = to_ptr(ctx, dst_val, "cb_dst")?;

    let bytes = int_val(ctx, args, 2)?;
    let mc = memcpy_fn(ctx);
    ctx.builder
        .build_call(mc, &[dst.into(), src.into(), bytes.into()], "cb_call")
        .ok()?;
    Some(dummy(ctx))
}

fn emit_size_of<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    args: &[MirOperand],
    dest: &Option<Sym>,
) -> Option<BasicValueEnum<'ctx>> {
    let ty = witness_type(ctx, args, 0)?;
    let elem = elem_llvm(ctx, ty)?;
    let size = elem.size_of()?;
    if let Some(d) = dest {
        ctx.set_temp(&resolve(*d), size.into());
    }
    Some(size.into())
}

fn emit_grow<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    args: &[MirOperand],
    dest: &Option<Sym>,
) -> Option<BasicValueEnum<'ctx>> {
    let addr = int_val(ctx, args, 0)?;
    let new_count = int_val(ctx, args, 2)?;
    let elem_size = int_val(ctx, args, 3)?;
    let bytes = ctx
        .builder
        .build_int_mul(new_count, elem_size, "grow_bytes")
        .ok()?;
    let ptr = ctx
        .builder
        .build_int_to_ptr(addr, ctx.ptr_type(), "grow_ptr")
        .ok()?;
    let realloc_fn = ctx
        .module
        .get_function(doo_core::constants::ffi_names::DOO_REALLOC)
        .or_else(|| {
            ctx.module
                .get_function(doo_core::constants::ffi_names::REALLOC)
        })
        .unwrap_or_else(|| {
            let ptr_type = ctx.ptr_type();
            let fn_ty = ptr_type.fn_type(&[ptr_type.into(), ctx.i64_type().into()], false);
            ctx.module
                .add_function(doo_core::constants::ffi_names::DOO_REALLOC, fn_ty, None)
        });
    let new_ptr = ctx
        .builder
        .build_call(realloc_fn, &[ptr.into(), bytes.into()], "grow_new")
        .ok()?
        .try_as_basic_value()
        .basic()?
        .into_pointer_value();
    let result = ctx
        .builder
        .build_ptr_to_int(new_ptr, ctx.i64_type(), "grow_result")
        .ok()?;
    if let Some(d) = dest {
        ctx.set_temp(&resolve(*d), result.into());
    }
    Some(result.into())
}

fn emit_free<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    args: &[MirOperand],
) -> Option<BasicValueEnum<'ctx>> {
    let addr = int_val(ctx, args, 0)?;
    let ptr = ctx
        .builder
        .build_int_to_ptr(addr, ctx.ptr_type(), "free_ptr")
        .ok()?;
    let free_fn = ctx
        .module
        .get_function(doo_core::constants::ffi_names::DOO_FREE)
        .or_else(|| {
            ctx.module
                .get_function(doo_core::constants::ffi_names::FREE)
        })
        .unwrap_or_else(|| {
            let fn_ty = ctx
                .context
                .void_type()
                .fn_type(&[ctx.ptr_type().into()], false);
            ctx.module
                .add_function(doo_core::constants::ffi_names::DOO_FREE, fn_ty, None)
        });
    ctx.builder
        .build_call(free_fn, &[ptr.into()], "free_call")
        .ok()?;
    Some(dummy(ctx))
}

fn emit_drop_range<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    args: &[MirOperand],
) -> Option<BasicValueEnum<'ctx>> {
    let ty = witness_type(ctx, args, 0)?;
    let addr = int_val(ctx, args, 1)?;
    let start = int_val(ctx, args, 2)?;
    let end = int_val(ctx, args, 3)?;
    crate::instructions::memory::emit_drop_range_glue(ctx, ty, addr, start, end)?;
    Some(dummy(ctx))
}

fn emit_clone_range<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    args: &[MirOperand],
    dest: &Option<Sym>,
) -> Option<BasicValueEnum<'ctx>> {
    let ty = witness_type(ctx, args, 0)?;
    let src = int_val(ctx, args, 1)?;
    let dst = int_val(ctx, args, 2)?;
    let count = int_val(ctx, args, 3)?;
    crate::instructions::memory::emit_clone_range_glue(ctx, ty, src, dst, count)?;
    if let Some(d) = dest {
        let val = dummy(ctx);
        ctx.set_temp(&resolve(*d), val);
    }
    Some(dummy(ctx))
}
