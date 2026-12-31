//! Call Instruction Handlers

pub mod call_ffi;
pub mod call_utils;
pub mod intrinsics;
pub mod method_call;

pub use method_call::MethodCallHandler;

use crate::context::CodegenContext;
use crate::instructions::InstructionHandler;
use crate::utils::operand_to_value;
use doo_core::constants::ffi_names;
use doo_mir::sym::resolve;
use doo_mir::{MirInstr, MirInstrKind, MirOperand};
use inkwell::types::BasicMetadataTypeEnum;
use inkwell::values::{BasicMetadataValueEnum, BasicValueEnum, FunctionValue};
use inkwell::AddressSpace;

pub struct CallHandler;

impl<'ctx> InstructionHandler<'ctx> for CallHandler {
    fn handles(&self, instr: &MirInstr) -> bool {
        matches!(&instr.kind, MirInstrKind::Call { .. })
    }

    fn emit(
        &self,
        ctx: &mut CodegenContext<'ctx>,
        instr: &MirInstr,
    ) -> Option<BasicValueEnum<'ctx>> {
        match &instr.kind {
            MirInstrKind::Call { dest, func, args } => {
                let func_name = resolve(*func);

                let func_val = get_or_declare_function(ctx, &func_name, args)?;

                // Get param types from the function type
                let fn_type = func_val.get_type();
                let param_types: &[BasicMetadataTypeEnum<'ctx>] = &fn_type.get_param_types();

                let mut arg_values: Vec<BasicMetadataValueEnum<'ctx>> = Vec::new();
                for (i, arg) in args.iter().enumerate() {
                    let arg_val = operand_to_value(ctx, arg)?;
                    let casted = cast_arg(ctx, arg_val, param_types.get(i), i);
                    arg_values.push(casted);
                }

                let call_site =
                    ctx.builder
                        .build_call(func_val, &arg_values, &format!("call_{}", func_name));

                match call_site {
                    Ok(cs) => {
                        let result = cs.try_as_basic_value().basic();
                        match result {
                            Some(val) => {
                                // Struct returns arrive as LLVM aggregates.
                                // Materialize into a stack slot immediately:
                                // every consumer of a struct value works
                                // through a slot pointer (field access,
                                // receivers, args, drops). Never a heap box.
                                let val = materialize_struct_result(ctx, val);
                                if let Some(dest_name) = dest {
                                    let dest_str = resolve(*dest_name);
                                    ctx.set_temp(&dest_str, val);
                                    register_call_result_type(ctx, &dest_str, &func_name);
                                }
                                Some(val)
                            }
                            None => {
                                // Void function — store dummy for dest
                                if let Some(dest_name) = dest {
                                    let zero = ctx.context.i64_type().const_zero();
                                    ctx.set_temp(&resolve(*dest_name), zero.into());
                                }
                                None
                            }
                        }
                    }
                    Err(e) => None,
                }
            }
            _ => None,
        }
    }
}

/// An aggregate call result (struct returned by value) is stored into
/// a fresh stack slot; the value flowing onward is the slot pointer —
/// the same representation a struct literal or a struct local has.
fn materialize_struct_result<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    val: BasicValueEnum<'ctx>,
) -> BasicValueEnum<'ctx> {
    if !val.is_struct_value() {
        return val;
    }
    let struct_ty = val.into_struct_value().get_type();
    match ctx.alloca_in_entry_block(struct_ty, "struct_ret_slot") {
        Some(slot) => {
            ctx.builder.build_store(slot, val).ok();
            slot.into()
        }
        None => val,
    }
}

/// MirInstrKind::FfiCall — @extern call sites.
///
/// Every @extern function is called by name through the generic FFI
/// path in `call_ffi`: the symbol is declared from the signature
/// registry, the library is resolved by the linker later. There is no
/// package-specific dispatch at this level.
pub struct FfiCallHandler;

impl<'ctx> InstructionHandler<'ctx> for FfiCallHandler {
    fn handles(&self, instr: &MirInstr) -> bool {
        matches!(&instr.kind, MirInstrKind::FfiCall { .. })
    }

    fn emit(
        &self,
        ctx: &mut CodegenContext<'ctx>,
        instr: &MirInstr,
    ) -> Option<BasicValueEnum<'ctx>> {
        match &instr.kind {
            MirInstrKind::FfiCall {
                dest,
                lib: _,
                symbol,
                args,
            } => {
                let symbol_name = resolve(*symbol);
                let dest_name = dest.map(|d| resolve(d));
                call_ffi::emit_ffi_call(ctx, dest_name.as_deref(), &symbol_name, args)
            }
            _ => None,
        }
    }
}

/// MirInstrKind::Print — the print/println builtins.
///
/// Each value renders through the Tier A print runtime (doo_print_str
/// plus the per-type to-string entry points). `println` carries its
/// trailing newline as a final value; `separator` puts a space between
/// multiple values of one call.
pub struct PrintHandler;

impl<'ctx> InstructionHandler<'ctx> for PrintHandler {
    fn handles(&self, instr: &MirInstr) -> bool {
        matches!(&instr.kind, MirInstrKind::Print { .. })
    }

    fn emit(
        &self,
        ctx: &mut CodegenContext<'ctx>,
        instr: &MirInstr,
    ) -> Option<BasicValueEnum<'ctx>> {
        match &instr.kind {
            MirInstrKind::Print {
                values,
                value_types,
                separator,
                newline,
            } => {
                for (i, (value, ty)) in values.iter().zip(value_types.iter()).enumerate() {
                    let val = operand_to_value(ctx, value)?;
                    let s = print_value_to_string(ctx, val, *ty)?;
                    let print_fn =
                        call_ffi::declare_ffi_function(ctx, ffi_names::DOO_PRINT_STR, 1);
                    ctx.builder
                        .build_call(print_fn, &[s.into()], &format!("print_{}", i))
                        .ok()?;
                    // Non-Str values printed through a runtime conversion
                    // (doo_int_to_str & friends) own a heap buffer — free
                    // it right after printing. Str values point at caller
                    // or rodata memory and are NOT freed here.
                    if !matches!(
                        ctx.get_type_kind(*ty),
                        Some(doo_core::types::TypeKind::Str)
                    ) {
                        let free_fn =
                            call_ffi::declare_ffi_function(ctx, ffi_names::DOO_STR_FREE, 1);
                        let _ = ctx.builder.build_call(free_fn, &[s.into()], "print_free");
                    }
                    if *separator && i + 1 < values.len() {
                        let space = ctx.const_string(" ");
                        let print_fn =
                            call_ffi::declare_ffi_function(ctx, ffi_names::DOO_PRINT_STR, 1);
                        ctx.builder
                            .build_call(print_fn, &[space.into()], "print_sep")
                            .ok()?;
                    }
                }
                if *newline {
                    let nl_fn = call_ffi::declare_ffi_function(ctx, ffi_names::DOO_PRINTLN, 0);
                    ctx.builder.build_call(nl_fn, &[], "print_nl").ok()?;
                }
                None
            }
            _ => None,
        }
    }
}

/// Render one Doo value as a C string through the print runtime.
fn print_value_to_string<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    val: BasicValueEnum<'ctx>,
    ty: doo_core::types::TypeId,
) -> Option<inkwell::values::PointerValue<'ctx>> {
    use doo_core::types::TypeKind;
    let kind = ctx.get_type_kind(ty);
    let ptr_ty = ctx
        .context
        .i8_type()
        .ptr_type(inkwell::AddressSpace::default());
    match kind {
        Some(TypeKind::Str) => {
            // Strings arrive as pointers, fat-string structs { ptr, len },
            // or raw words.
            if val.is_pointer_value() {
                Some(val.into_pointer_value())
            } else if val.is_struct_value() {
                let sv = val.into_struct_value();
                let field = ctx.builder.build_extract_value(sv, 0, "print_str_f").ok()?;
                if field.is_pointer_value() {
                    Some(field.into_pointer_value())
                } else {
                    ctx.builder
                        .build_int_to_ptr(field.into_int_value(), ptr_ty, "print_str_i")
                        .ok()
                }
            } else {
                ctx.builder
                    .build_int_to_ptr(val.into_int_value(), ptr_ty, "print_str_w")
                    .ok()
            }
        }
        Some(TypeKind::Float32 | TypeKind::Float64) => {
            let f = call_ffi::declare_ffi_function(ctx, ffi_names::DOO_FLOAT_TO_STR, 1);
            let str_val = ctx
                .builder
                .build_call(f, &[val.into()], "print_f")
                .ok()?
                .try_as_basic_value()
                .basic()?;
            Some(str_val.into_pointer_value())
        }
        Some(TypeKind::Bool) => {
            let b = if val.is_int_value() {
                ctx.builder
                    .build_int_z_extend(val.into_int_value(), ctx.i32_type(), "print_bext")
                    .ok()?
            } else {
                ctx.i32_type().const_zero()
            };
            let f = call_ffi::declare_ffi_function(ctx, ffi_names::DOO_BOOL_TO_STR, 1);
            let str_val = ctx
                .builder
                .build_call(f, &[b.into()], "print_b")
                .ok()?
                .try_as_basic_value()
                .basic()?;
            Some(str_val.into_pointer_value())
        }
        Some(TypeKind::Void | TypeKind::Never) => {
            let f = call_ffi::declare_ffi_function(ctx, ffi_names::DOO_NULL_TO_STR, 0);
            let str_val = ctx
                .builder
                .build_call(f, &[], "print_null")
                .ok()?
                .try_as_basic_value()
                .basic()?;
            Some(str_val.into_pointer_value())
        }
        _ => {
            // Int and everything word-like prints as its integer value.
            let v = if val.is_int_value() {
                val.into_int_value()
            } else if val.is_pointer_value() {
                ctx.builder
                    .build_ptr_to_int(val.into_pointer_value(), ctx.i64_type(), "print_p2i")
                    .ok()?
            } else {
                ctx.i64_type().const_zero()
            };
            let f = call_ffi::declare_ffi_function(ctx, ffi_names::DOO_INT_TO_STR, 1);
            let str_val = ctx
                .builder
                .build_call(f, &[v.into()], "print_i")
                .ok()?
                .try_as_basic_value()
                .basic()?;
            Some(str_val.into_pointer_value())
        }
    }
}

/// Register a call result's Doo type so downstream consumers
/// (FieldGet, Assign propagation, ownership glue) see the same type a
/// local binding would carry. The function registry is the single
/// source of truth — declare_function records every signature.
fn register_call_result_type<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    dest: &str,
    func_name: &str,
) {
    use doo_core::types::TypeKind;
    let Some(ret_tid) = ctx.get_function_return_type(func_name) else {
        return;
    };
    if matches!(ctx.get_type_kind(ret_tid), Some(TypeKind::Void)) {
        return;
    }
    ctx.set_variable_type(dest, ret_tid);
    if let Some(name) = ctx.get_struct_name_from_type_id(ret_tid) {
        ctx.set_temp_struct_type(dest, &name);
    }
}

/// Get existing function from module, or declare it with correct signature.
fn get_or_declare_function<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    name: &str,
    args: &[MirOperand],
) -> Option<FunctionValue<'ctx>> {
    if let Some(f) = ctx.module.get_function(name) {
        return Some(f);
    }

    let ptr_type = ctx.context.i8_type().ptr_type(AddressSpace::default());
    let i64_type = ctx.context.i64_type();
    let i32_type = ctx.context.i32_type();
    let void_type = ctx.context.void_type();

    // Use string literals to avoid missing constant issues
    let fn_type = match name {
        // Print functions (language level)

        // Memory
        "malloc" | "doo_alloc" => ptr_type.fn_type(&[i64_type.into()], false),
        "free" | "doo_free" => void_type.fn_type(&[ptr_type.into()], false),
        "realloc" | "doo_realloc" => ptr_type.fn_type(&[ptr_type.into(), i64_type.into()], false),

        // String
        "strlen" => i64_type.fn_type(&[ptr_type.into()], false),
        "memcpy" => void_type.fn_type(&[ptr_type.into(), ptr_type.into(), i64_type.into()], false),
        "memset" => void_type.fn_type(&[ptr_type.into(), i32_type.into(), i64_type.into()], false),
        "strcmp" => i32_type.fn_type(&[ptr_type.into(), ptr_type.into()], false),

        // I/O
        "printf" => i32_type.fn_type(&[ptr_type.into()], true),
        "fflush" => i32_type.fn_type(&[ptr_type.into()], false),
        "puts" => i32_type.fn_type(&[ptr_type.into()], false),
        "exit" => void_type.fn_type(&[i32_type.into()], false),

        // Default: generic i64(i64, i64, ...)
        _ => {
            let param_types: Vec<_> = (0..args.len()).map(|_| i64_type.into()).collect();
            i64_type.fn_type(&param_types, false)
        }
    };

    let func = ctx.module.add_function(name, fn_type, None);

    Some(func)
}

/// Cast an argument value to match the expected parameter type.
/// Handles: i64→ptr, ptr→i64, fat-string→ptr, int widening/narrowing.
fn cast_arg<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    val: BasicValueEnum<'ctx>,
    ptype: Option<&BasicMetadataTypeEnum<'ctx>>,
    idx: usize,
) -> BasicMetadataValueEnum<'ctx> {
    let Some(ptype) = ptype else {
        return val.into();
    };

    // i64 → pointer (arrays stored as i64, functions expect pointer)
    if ptype.is_pointer_type() && val.is_int_value() {
        let result = ctx.builder.build_int_to_ptr(
            val.into_int_value(),
            ptype.into_pointer_type(),
            &format!("arg{}_i2p", idx),
        );
        if let Ok(p) = result {
            return p.into();
        }
    }

    // Fat string ({ ptr, len } literal struct) → char pointer. Str
    // values are bare pointers at ABI boundaries; string constants
    // are built as fat structs internally, so unwrap before the call.
    if ptype.is_pointer_type() && val.is_struct_value() {
        let sv = val.into_struct_value();
        if sv.get_type().get_field_types().len() == 2 {
            if let Ok(p) = ctx.builder.build_extract_value(sv, 0, &format!("arg{}_str", idx)) {
                if p.is_pointer_value() {
                    return p.into();
                }
            }
        }
    }

    // pointer → i64
    if ptype.is_int_type() && val.is_pointer_value() {
        let result = ctx.builder.build_ptr_to_int(
            val.into_pointer_value(),
            ptype.into_int_type(),
            &format!("arg{}_p2i", idx),
        );
        if let Ok(i) = result {
            return i.into();
        }
    }

    // Integer widening (i8/i32 → i64)
    if ptype.is_int_type() && val.is_int_value() {
        let src_bw = val.get_type().into_int_type().get_bit_width();
        let dst_bw = ptype.into_int_type().get_bit_width();
        if src_bw < dst_bw {
            if let Ok(e) = ctx.builder.build_int_z_extend(
                val.into_int_value(),
                ptype.into_int_type(),
                &format!("arg{}_zext", idx),
            ) {
                return e.into();
            }
        } else if src_bw > dst_bw {
            if let Ok(t) = ctx.builder.build_int_truncate(
                val.into_int_value(),
                ptype.into_int_type(),
                &format!("arg{}_trunc", idx),
            ) {
                return t.into();
            }
        }
    }

    val.into()
}
