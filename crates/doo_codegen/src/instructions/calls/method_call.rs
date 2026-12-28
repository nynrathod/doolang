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

                let result = match (&resolved_kind, method_name.as_str()) {
                    (Some(TypeKind::Str), "isEmpty") => emit_str_is_empty(ctx, receiver_val, dest),
                    (Some(TypeKind::Str), "len") => emit_str_len(ctx, receiver_val, dest),
                    (Some(TypeKind::Map { .. }), "isEmpty") => {
                        emit_map_is_empty(ctx, receiver_val, dest)
                    }
                    (Some(TypeKind::Map { .. }), "len") => emit_map_len(ctx, receiver_val, dest),
                    _ => {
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
