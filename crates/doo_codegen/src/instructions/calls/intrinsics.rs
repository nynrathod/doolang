//! Memory intrinsics — the compiler-lowered operations std builds on.
//!
//! Doo's core::ptr / alloc::alloc equivalent: a small, GENERIC set of
//! raw memory operations. The compiler recognizes these calls by module
//! + method name — the same mechanism rustc uses for core::intrinsics —
//! and emits LLVM IR directly. No FFI library, no container knowledge:
//! they work for ANY type T.

use crate::context::CodegenContext;
use crate::utils::operand_to_value;
use doo_core::constants::ffi_names;
use doo_core::types::{builtin, TypeId};
use doo_mir::sym::{resolve, Sym};
use doo_mir::MirOperand;
use inkwell::types::{BasicType, BasicTypeEnum};
use inkwell::values::BasicValueEnum;

/// Try to emit an intrinsic call.
///
/// Returns `None` when the call is not an intrinsic (the caller
/// continues with normal dispatch); `Some(value)` when an intrinsic was
/// emitted (void intrinsics return the zero dummy, the same convention
/// as void function calls).
pub fn try_emit_intrinsic<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    receiver: &MirOperand,
    method: &str,
    args: &[MirOperand],
    arg_types: &[TypeId],
    return_type: Option<TypeId>,
    dest: &Option<Sym>,
) -> Option<BasicValueEnum<'ctx>> {
    // Only module receivers name intrinsics (Ptr / Mem).
    let module_name = match receiver {
        MirOperand::Global(name) => resolve(*name),
        _ => return None,
    };

    let result: BasicValueEnum<'ctx> = match (module_name.as_str(), method) {
        ("Ptr", "Read") => emit_ptr_read(ctx, args, return_type, dest)?,
        ("Ptr", "Write") => emit_ptr_write(ctx, args, arg_types)?,
        ("Ptr", "SizeOf") => emit_ptr_size_of(ctx, args, arg_types, dest)?,
        ("Ptr", "CopyBytes") => emit_ptr_copy_bytes(ctx, args)?,
        ("Ptr", "DropRange") => emit_ptr_drop_range(ctx)?,
        ("Mem", "Grow") => emit_mem_grow(ctx, args, dest)?,
        ("Mem", "Free") => emit_mem_free(ctx, args)?,
        _ => return None,
    };
    Some(result)
}

/// Coerce a value to the element type the intrinsic stores through —
/// the i64/pointer duality used across the codebase.
fn coerce_to_elem_type<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    val: BasicValueEnum<'ctx>,
    elem_ty: BasicTypeEnum<'ctx>,
) -> BasicValueEnum<'ctx> {
    if elem_ty.is_pointer_type() && val.is_int_value() {
        if let Ok(p) = ctx.builder.build_int_to_ptr(
            val.into_int_value(),
            elem_ty.into_pointer_type(),
            "intrin_i2p",
        ) {
            return p.into();
        }
    }
    if elem_ty.is_int_type() && val.is_pointer_value() {
        if let Ok(i) = ctx.builder.build_ptr_to_int(
            val.into_pointer_value(),
            elem_ty.into_int_type(),
            "intrin_p2i",
        ) {
            return i.into();
        }
    }
    val
}

fn dummy<'ctx>(ctx: &mut CodegenContext<'ctx>) -> BasicValueEnum<'ctx> {
    ctx.context.i64_type().const_zero().into()
}

/// Ptr.Read(addr, index) -> T — typed element load. T comes from the
/// call's return type.
fn emit_ptr_read<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    args: &[MirOperand],
    return_type: Option<TypeId>,
    dest: &Option<Sym>,
) -> Option<BasicValueEnum<'ctx>> {
    let addr = operand_to_value(ctx, &args[0])?.into_int_value();
    let index = operand_to_value(ctx, &args[1])?.into_int_value();
    // The call's return type carries T. Module-intrinsic calls may have
    // no inferred return type at MIR (module methods are resolved at
    // codegen) — fall back to Int, the uniform 8-byte representation
    // every Doo value uses in codegen. Pointer elements flow correctly
    // through the i64/pointer duality; precise typing (module-function
    // return resolution) tightens this later.
    let elem_ty = ctx.get_llvm_type(return_type.unwrap_or(builtin::INT));

    let base = ctx
        .builder
        .build_int_to_ptr(addr, ctx.ptr_type(), "read_base")
        .ok()?;
    let elem_ptr = unsafe { ctx.builder.build_gep(elem_ty, base, &[index], "read_elem") }.ok()?;
    let val = ctx.builder.build_load(elem_ty, elem_ptr, "read_val").ok()?;
    if let Some(d) = dest {
        ctx.set_temp(&resolve(*d), val);
    }
    Some(val)
}

/// Ptr.Write(addr, index, value: T) — typed element store. T comes from
/// the value's argument type.
fn emit_ptr_write<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    args: &[MirOperand],
    arg_types: &[TypeId],
) -> Option<BasicValueEnum<'ctx>> {
    let addr = operand_to_value(ctx, &args[0])?.into_int_value();
    let index = operand_to_value(ctx, &args[1])?.into_int_value();
    let value = operand_to_value(ctx, &args[2])?;
    let elem_ty = ctx.get_llvm_type(*arg_types.get(2)?);
    let base = ctx
        .builder
        .build_int_to_ptr(addr, ctx.ptr_type(), "write_base")
        .ok()?;
    let elem_ptr = unsafe { ctx.builder.build_gep(elem_ty, base, &[index], "write_elem") }.ok()?;
    let store_val = coerce_to_elem_type(ctx, value, elem_ty);
    ctx.builder.build_store(elem_ptr, store_val).ok()?;
    Some(dummy(ctx))
}

/// Ptr.SizeOf(value: T) -> Int — the element type's size as a constant.
fn emit_ptr_size_of<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    args: &[MirOperand],
    arg_types: &[TypeId],
    dest: &Option<Sym>,
) -> Option<BasicValueEnum<'ctx>> {
    // The value's type carries the answer; the value itself is unused.
    let _ = operand_to_value(ctx, &args[0]);
    let elem_ty = ctx.get_llvm_type(*arg_types.get(0)?);
    let size = elem_ty.size_of()?;
    if let Some(d) = dest {
        ctx.set_temp(&resolve(*d), size.into());
    }
    Some(size.into())
}

/// Ptr.CopyBytes(srcAddr, dstAddr, byteCount) — raw byte copy (memcpy).
fn emit_ptr_copy_bytes<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    args: &[MirOperand],
) -> Option<BasicValueEnum<'ctx>> {
    let src_addr = operand_to_value(ctx, &args[0])?.into_int_value();
    let dst_addr = operand_to_value(ctx, &args[1])?.into_int_value();
    let bytes = operand_to_value(ctx, &args[2])?.into_int_value();

    let src = ctx
        .builder
        .build_int_to_ptr(src_addr, ctx.ptr_type(), "copy_src")
        .ok()?;
    let dst = ctx
        .builder
        .build_int_to_ptr(dst_addr, ctx.ptr_type(), "copy_dst")
        .ok()?;

    let memcpy_fn = ctx
        .module
        .get_function(ffi_names::MEMCPY)
        .unwrap_or_else(|| {
            let ptr_type = ctx.ptr_type();
            let fn_ty = ctx.context.void_type().fn_type(
                &[ptr_type.into(), ptr_type.into(), ctx.i64_type().into()],
                false,
            );
            ctx.module.add_function(ffi_names::MEMCPY, fn_ty, None)
        });
    // C memcpy(dst, src, n) — argument order matters.
    ctx.builder
        .build_call(
            memcpy_fn,
            &[dst.into(), src.into(), bytes.into()],
            "copy_bytes",
        )
        .ok()?;
    Some(dummy(ctx))
}

/// Ptr.DropRange(addr, start, end) — per-element drop glue
/// (ptr::drop_in_place equivalent). Element drop arrives with the
/// ownership integration; until then std array elements are Copy, and
/// the call is a typed no-op so the API is stable.
fn emit_ptr_drop_range<'ctx>(ctx: &mut CodegenContext<'ctx>) -> Option<BasicValueEnum<'ctx>> {
    Some(dummy(ctx))
}

/// Mem.Grow(addr, oldCount, newCount, elemSize) -> Int — grow a T-element
/// buffer to newCount elements. Backed by the Tier A realloc ABI; a null
/// address is a fresh allocation (C realloc semantics).
fn emit_mem_grow<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    args: &[MirOperand],
    dest: &Option<Sym>,
) -> Option<BasicValueEnum<'ctx>> {
    let addr = operand_to_value(ctx, &args[0])?.into_int_value();
    let new_count = operand_to_value(ctx, &args[2])?.into_int_value();
    let elem_size = operand_to_value(ctx, &args[3])?.into_int_value();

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
        .get_function(ffi_names::DOO_REALLOC)
        .or_else(|| ctx.module.get_function(ffi_names::REALLOC))
        .unwrap_or_else(|| {
            let ptr_type = ctx.ptr_type();
            let fn_ty = ptr_type.fn_type(&[ptr_type.into(), ctx.i64_type().into()], false);
            ctx.module.add_function(ffi_names::DOO_REALLOC, fn_ty, None)
        });

    let new_ptr = ctx
        .builder
        .build_call(realloc_fn, &[ptr.into(), bytes.into()], "grow_new")
        .ok()?
        .try_as_basic_value()
        .basic()?
        .into_pointer_value();

    // Return the new address as Int (Array.data is Int).
    let result = ctx
        .builder
        .build_ptr_to_int(new_ptr, ctx.i64_type(), "grow_result")
        .ok()?;
    if let Some(d) = dest {
        ctx.set_temp(&resolve(*d), result.into());
    }
    Some(result.into())
}

/// Mem.Free(addr) — release a buffer through the Tier A free ABI.
fn emit_mem_free<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    args: &[MirOperand],
) -> Option<BasicValueEnum<'ctx>> {
    let addr = operand_to_value(ctx, &args[0])?.into_int_value();
    let ptr = ctx
        .builder
        .build_int_to_ptr(addr, ctx.ptr_type(), "free_ptr")
        .ok()?;
    let free_fn = ctx
        .module
        .get_function(ffi_names::DOO_FREE)
        .or_else(|| ctx.module.get_function(ffi_names::FREE))
        .unwrap_or_else(|| {
            let fn_ty = ctx
                .context
                .void_type()
                .fn_type(&[ctx.ptr_type().into()], false);
            ctx.module.add_function(ffi_names::DOO_FREE, fn_ty, None)
        });
    ctx.builder
        .build_call(free_fn, &[ptr.into()], "free_call")
        .ok()?;
    Some(dummy(ctx))
}
