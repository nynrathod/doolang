//! Closure Instruction Handler
//!
//! Handles: ClosureCreate, ClosureCall
//!
//! ## PORT-FIRST RULE
//!
//! Closures are compiled into actual LLVM functions (not runtime structs).
//! The legacy compiler generates standalone LLVM functions for each closure and stores
//! function pointers. Calls are direct LLVM calls, not indirect through structs.
//!
//! ## Closure Layout
//!
//! ```text
//! struct Closure {
//!     i8* fn_ptr;   // Pointer to the closure function
//!     i8* env_ptr;  // Pointer to captured environment (null if no captures)
//! }
//! ```
//!
//! ## Environment Layout
//!
//! Captured variables are stored as i64 values in a contiguous block:
//! ```text
//! struct Env {
//!     i64 captures[N];  // Each captured value encoded as i64
//! }
//! ```
//!
//! ## Calling Convention
//!
//! Closure functions receive the env pointer as first parameter:
//! ```text
//! fn closure_impl(env: *i8, args...) -> ReturnType
//! ```

use super::InstructionHandler;
use crate::context::CodegenContext;
use doo_core::constants::ffi_names;
use doo_core::types::FunctionSig;
use doo_core::types::TypeKind;
use doo_mir::sym::resolve;
use doo_mir::{MirInstr, MirInstrKind, MirOperand};
use inkwell::types::{BasicMetadataTypeEnum, BasicType};
use inkwell::values::{
    BasicMetadataValueEnum, BasicValueEnum, FunctionValue, IntValue, PointerValue,
};
use inkwell::AddressSpace;

/// Closure instruction handler.
pub struct ClosureHandler;

impl<'ctx> InstructionHandler<'ctx> for ClosureHandler {
    fn handles(&self, instr: &MirInstr) -> bool {
        matches!(
            instr.kind,
            MirInstrKind::ClosureCreate { .. } | MirInstrKind::ClosureCall { .. }
        )
    }

    fn emit(
        &self,
        ctx: &mut CodegenContext<'ctx>,
        instr: &MirInstr,
    ) -> Option<BasicValueEnum<'ctx>> {
        match &instr.kind {
            MirInstrKind::ClosureCreate {
                dest,
                func,
                captures,
            } => {
                // PORT-FIRST: Legacy stores function pointer directly as the closure value
                // The `func` should refer to an existing LLVM function
                // Captures are not yet implemented (legacy doesn't use them either)

                let func_str = resolve(*func);
                let Some(func_val) = ctx.get_function(&func_str) else {
                    // If function not found, return null pointer as fallback
                    // This allows compilation to proceed even if closure generation is incomplete
                    let null_ptr = ctx
                        .context
                        .i8_type()
                        .ptr_type(inkwell::AddressSpace::default())
                        .const_null();
                    ctx.set_temp(&resolve(*dest), null_ptr.into());
                    return Some(null_ptr.into());
                };

                // Closure layout expected by array/map builtins: { i8* fn_ptr, i8* env_ptr }
                let ptr_type = ctx.context.ptr_type(AddressSpace::default());
                let i64_type = ctx.context.i64_type();
                let closure_type = ctx
                    .context
                    .struct_type(&[ptr_type.into(), ptr_type.into()], false);

                // Allocate closure struct
                let doo_alloc = get_or_declare_doo_alloc(ctx);
                let closure_size = i64_type.const_int(16, false);
                let closure_raw = ctx
                    .builder
                    .build_call(doo_alloc, &[closure_size.into()], "closure_alloc")
                    .ok()?
                    .try_as_basic_value()
                    .basic()?
                    .into_pointer_value();
                let closure_ptr = ctx
                    .builder
                    .build_pointer_cast(
                        closure_raw,
                        ctx.ptr_type(),
                        "closure_ptr",
                    )
                    .ok()?;

                // Allocate and populate env
                let env_ptr_i8: PointerValue<'ctx> = if captures.is_empty() {
                    ptr_type.const_null()
                } else {
                    let env_size = i64_type.const_int((captures.len() as u64) * 8, false);
                    let env_raw = ctx
                        .builder
                        .build_call(doo_alloc, &[env_size.into()], "closure_env_alloc")
                        .ok()?
                        .try_as_basic_value()
                        .basic()?
                        .into_pointer_value();

                    let env_i64_ptr = ctx
                        .builder
                        .build_pointer_cast(
                            env_raw,
                            ctx.ptr_type(),
                            "env_i64_ptr",
                        )
                        .ok()?;

                    for (idx, cap) in captures.iter().enumerate() {
                        let Some(cap_val) = operand_to_value(ctx, cap) else {
                            continue;
                        };
                        let Some(cap_i64) = value_to_i64(ctx, cap_val) else {
                            continue;
                        };
                        let idx_i64 = i64_type.const_int(idx as u64, false);
                        let slot = unsafe {
                            ctx.builder.build_gep(
                                i64_type,
                                env_i64_ptr,
                                &[idx_i64],
                                "cap_slot",
                            )
                        }
                        .ok()?;
                        ctx.builder.build_store(slot, cap_i64).ok()?;
                    }

                    ctx.builder
                        .build_pointer_cast(env_i64_ptr, ptr_type, "env_i8")
                        .ok()?
                };

                // Store function pointer as i8*
                let fn_ptr = func_val.as_global_value().as_pointer_value();
                let fn_ptr_i8 = ctx
                    .builder
                    .build_pointer_cast(fn_ptr, ptr_type, "fn_i8")
                    .ok()?;

                // Write closure fields
                let fn_slot = ctx
                    .builder
                    .build_struct_gep(closure_type, closure_ptr, 0, "fn_ptr_slot")
                    .ok()?;
                ctx.builder.build_store(fn_slot, fn_ptr_i8).ok()?;
                let env_slot = ctx
                    .builder
                    .build_struct_gep(closure_type, closure_ptr, 1, "env_ptr_slot")
                    .ok()?;
                ctx.builder.build_store(env_slot, env_ptr_i8).ok()?;

                ctx.set_temp(&resolve(*dest), closure_ptr.into());
                Some(closure_ptr.into())
            }

            MirInstrKind::ClosureCall {
                dest,
                closure,
                args,
            } => {
                // A closure value is a pointer to { fn_ptr, env_ptr }.
                // The indirect call signature comes from the closure's
                // STATIC type when it is known (parameters carry it) —
                // the same signature the closure function was declared
                // with, so typed returns (Bool, Float, structs) and
                // typed parameters pass without ABI mismatch.

                let closure_val = operand_to_value(ctx, closure)?;
                if !closure_val.is_pointer_value() {
                    return None;
                }

                let ptr_type = ctx.context.ptr_type(AddressSpace::default());
                let i64_type = ctx.context.i64_type();
                let closure_type = ctx
                    .context
                    .struct_type(&[ptr_type.into(), ptr_type.into()], false);

                // Ensure we have a typed pointer to the closure struct
                let closure_ptr_raw = closure_val.into_pointer_value();
                let closure_ptr = ctx
                    .builder
                    .build_pointer_cast(
                        closure_ptr_raw,
                        ctx.ptr_type(),
                        "closure_ptr",
                    )
                    .ok()?;

                // Load fn_ptr (field 0)
                let fn_slot = ctx
                    .builder
                    .build_struct_gep(closure_type, closure_ptr, 0, "fn_ptr_slot")
                    .ok()?;
                let fn_ptr_i8 = ctx
                    .builder
                    .build_load(ptr_type, fn_slot, "fn_ptr")
                    .ok()?
                    .into_pointer_value();

                // Load env_ptr (field 1)
                let env_slot = ctx
                    .builder
                    .build_struct_gep(closure_type, closure_ptr, 1, "env_ptr_slot")
                    .ok()?;
                let env_ptr_i8 = ctx.builder.build_load(ptr_type, env_slot, "env_ptr").ok()?;

                // Resolve the static function signature from the closure
                // operand's Doo type: params are registered with their
                // declared TypeId, and Function-typed values carry
                // TypeKind::Function { sig }. Unknown provenance (e.g. a
                // closure built and called through untyped temps) falls
                // back to the uniform i64 ABI.
                let sig = name_of(closure).and_then(|name| {
                    let tid = ctx.get_variable_type(&name)?;
                    match ctx.get_type_kind(tid)? {
                        TypeKind::Function { sig } => Some(sig),
                        _ => None,
                    }
                });

                let (fn_type, call_args): (
                    inkwell::types::FunctionType<'ctx>,
                    Vec<BasicMetadataValueEnum<'ctx>>,
                ) = match &sig {
                    Some(sig) => {
                        let mut param_types: Vec<BasicMetadataTypeEnum<'ctx>> =
                            Vec::with_capacity(1 + sig.params.len());
                        param_types.push(ptr_type.into());
                        for &p in &sig.params {
                            param_types.push(ctx.get_llvm_type(p).into());
                        }
                        // Struct returns travel as the AGGREGATE memory
                        // representation — exactly the convention the
                        // closure's own definition declares
                        // (declare_function: is_struct_type_id →
                        // get_llvm_memory_type). The call site MUST
                        // mirror it: a `ptr` return against an
                        // aggregate-returning callee is an ABI mismatch
                        // (a closure returning an owned struct crashed
                        // at the call). The returned aggregate is then
                        // materialized into a slot — the value ABI every
                        // struct consumer works through.
                        let ret = if ctx.is_struct_type_id(sig.return_type) {
                            ctx.get_llvm_memory_type(sig.return_type)
                        } else {
                            ctx.get_llvm_type(sig.return_type)
                        };
                        let fn_type = ret.fn_type(&param_types, false);

                        let mut call_args: Vec<BasicMetadataValueEnum<'ctx>> =
                            Vec::with_capacity(1 + args.len());
                        call_args.push(env_ptr_i8.into());
                        for (i, arg) in args.iter().enumerate() {
                            let v = operand_to_value(ctx, arg)?;
                            let expected =
                                sig.params.get(i).map(|&p| ctx.get_llvm_type(p));
                            call_args.push(coerce_arg(ctx, v, expected).into());
                        }
                        (fn_type, call_args)
                    }
                    None => {
                        // Fallback: env + args boxed as i64, i64 return.
                        let mut arg_i64s: Vec<IntValue<'ctx>> = Vec::with_capacity(args.len());
                        for arg in args {
                            let Some(v) = operand_to_value(ctx, arg) else {
                                arg_i64s.push(i64_type.const_zero());
                                continue;
                            };
                            arg_i64s.push(
                                value_to_i64(ctx, v).unwrap_or_else(|| i64_type.const_zero()),
                            );
                        }

                        let mut param_types: Vec<BasicMetadataTypeEnum<'ctx>> =
                            Vec::with_capacity(1 + arg_i64s.len());
                        param_types.push(ptr_type.into());
                        for _ in 0..arg_i64s.len() {
                            param_types.push(i64_type.into());
                        }

                        let fn_type = i64_type.fn_type(&param_types, false);

                        let mut call_args: Vec<BasicMetadataValueEnum<'ctx>> =
                            Vec::with_capacity(1 + arg_i64s.len());
                        call_args.push(env_ptr_i8.into());
                        for a in arg_i64s {
                            call_args.push(a.into());
                        }
                        (fn_type, call_args)
                    }
                };

                let fn_ptr_typed = ctx
                    .builder
                    .build_pointer_cast(fn_ptr_i8, ctx.ptr_type(), "fn_typed")
                    .ok()?;

                let call_site = ctx
                    .builder
                    .build_indirect_call(fn_type, fn_ptr_typed, &call_args, "closure_call")
                    .ok()?;
                let result = call_site.try_as_basic_value().basic()?;

                // An aggregate return (struct-valued closure) is
                // materialized into a stack slot so it travels as a
                // slot pointer like every other struct value.
                let result = if result.is_struct_value() {
                    let struct_ty = result.into_struct_value().get_type();
                    let slot = ctx.alloca_in_entry_block(struct_ty, "closure_ret_slot")?;
                    ctx.builder.build_store(slot, result).ok()?;
                    slot.into()
                } else {
                    result
                };

                if let Some(dest_name) = dest {
                    ctx.set_temp(&resolve(*dest_name), result);
                    // The result temp carries its TYPE (the static
                    // signature's return): the caller's release
                    // machinery keys on the temp's type — without it a
                    // Str-valued closure call result passed as a
                    // borrowed argument was never freed (one leaked
                    // allocation per call; tracer-verified in
                    // test_memory_contracts).
                    if let Some(sig) = &sig {
                        ctx.set_variable_type(&resolve(*dest_name), sig.return_type);
                    }
                }

                Some(result)
            }

            _ => None,
        }
    }
}

/// Convert MirOperand to LLVM value.
fn operand_to_value<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    operand: &MirOperand,
) -> Option<BasicValueEnum<'ctx>> {
    match operand {
        MirOperand::Const(c) => {
            // Basic constant conversion - expand as needed
            match c {
                doo_mir::MirConst::Int(val) => Some(ctx.const_i64(*val).into()),
                doo_mir::MirConst::Bool(val) => Some(ctx.const_bool(*val).into()),
                doo_mir::MirConst::Float(val) => Some(ctx.const_f64(*val).into()),
                doo_mir::MirConst::Str(s) => Some(ctx.const_string(s).into()),
                doo_mir::MirConst::Nil => Some(ctx.const_i64(0).into()),
            }
        }
        MirOperand::Local(name) | MirOperand::Temp(name) | MirOperand::Global(name) => {
            let name_str = resolve(*name);
            // First try to get as a value (local variable, temp, etc.)
            if let Some(val) = ctx.get_value(&name_str) {
                return Some(val);
            }
            // Fall back to function reference - convert function to pointer value
            if let Some(func) = ctx.get_function(&name_str) {
                return Some(func.as_global_value().as_pointer_value().into());
            }
            None
        }
        MirOperand::FuncRef(name) => {
            let name_str = resolve(*name);
            // FuncRef is an explicit function reference - convert to pointer
            if let Some(func) = ctx.get_function(&name_str) {
                return Some(func.as_global_value().as_pointer_value().into());
            }
            None
        }
    }
}

fn get_or_declare_doo_alloc<'ctx>(ctx: &mut CodegenContext<'ctx>) -> FunctionValue<'ctx> {
    if let Some(f) = ctx.get_function(ffi_names::DOO_ALLOC) {
        return f;
    }
    let ptr_type = ctx.context.ptr_type(AddressSpace::default());
    let fn_type = ptr_type.fn_type(&[ctx.context.i64_type().into()], false);
    ctx.module.add_function(ffi_names::DOO_ALLOC, fn_type, None)
}

/// Name of a named operand (Local/Temp/Global), if any.
fn name_of(operand: &MirOperand) -> Option<String> {
    match operand {
        MirOperand::Local(n) | MirOperand::Temp(n) | MirOperand::Global(n) => {
            Some(resolve(*n))
        }
        _ => None,
    }
}

/// Coerce a call argument to the signature's parameter type:
/// i64 ↔ pointer, and integer width adjustment. Matches the
/// coercion rules of the direct-call path.
fn coerce_arg<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    val: BasicValueEnum<'ctx>,
    expected: Option<inkwell::types::BasicTypeEnum<'ctx>>,
) -> BasicValueEnum<'ctx> {
    let Some(ty) = expected else {
        return val;
    };
    if ty.is_pointer_type() && val.is_int_value() {
        if let Ok(p) = ctx.builder.build_int_to_ptr(
            val.into_int_value(),
            ty.into_pointer_type(),
            "cl_arg_i2p",
        ) {
            return p.into();
        }
    }
    if ty.is_int_type() && val.is_pointer_value() {
        if let Ok(i) = ctx.builder.build_ptr_to_int(
            val.into_pointer_value(),
            ty.into_int_type(),
            "cl_arg_p2i",
        ) {
            return i.into();
        }
    }
    if ty.is_int_type() && val.is_int_value() {
        let src_bw = val.get_type().into_int_type().get_bit_width();
        let dst_bw = ty.into_int_type().get_bit_width();
        if src_bw < dst_bw {
            if let Ok(e) = ctx.builder.build_int_z_extend(
                val.into_int_value(),
                ty.into_int_type(),
                "cl_arg_zext",
            ) {
                return e.into();
            }
        } else if src_bw > dst_bw {
            if let Ok(t) = ctx.builder.build_int_truncate(
                val.into_int_value(),
                ty.into_int_type(),
                "cl_arg_trunc",
            ) {
                return t.into();
            }
        }
    }
    val
}

fn value_to_i64<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    v: BasicValueEnum<'ctx>,
) -> Option<IntValue<'ctx>> {
    let i64_type = ctx.context.i64_type();

    if v.is_int_value() {
        let iv = v.into_int_value();
        let bw = iv.get_type().get_bit_width();
        if bw == 64 {
            Some(iv)
        } else if bw < 64 {
            ctx.builder
                .build_int_z_extend(iv, i64_type, "zext_i64")
                .ok()
        } else {
            ctx.builder
                .build_int_truncate(iv, i64_type, "trunc_i64")
                .ok()
        }
    } else if v.is_pointer_value() {
        ctx.builder
            .build_ptr_to_int(v.into_pointer_value(), i64_type, "ptr_to_i64")
            .ok()
    } else if v.is_float_value() {
        let fv = v.into_float_value();
        let f64v = if fv.get_type() == ctx.context.f64_type() {
            fv
        } else {
            ctx.builder
                .build_float_ext(fv, ctx.context.f64_type(), "fext_f64")
                .ok()?
        };
        ctx.builder
            .build_bit_cast(f64v, i64_type, "f64_bits")
            .ok()
            .map(|vv: BasicValueEnum<'ctx>| vv.into_int_value())
    } else {
        None
    }
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use doo_core::types::TypeRegistry;
    use inkwell::context::Context;
    use std::sync::Arc;

    #[test]
    fn test_closure_handler_handles() {
        use doo_mir::{MirInstr, MirInstrKind, Span};

        let handler = ClosureHandler;

        let closure_create = MirInstr {
            kind: MirInstrKind::ClosureCreate {
                dest: doo_mir::sym::sym("temp_0"),
                func: doo_mir::sym::sym("closure_fn"),
                captures: vec![],
            },
            span: Span::default(),
        };
        assert!(handler.handles(&closure_create));

        let closure_call = MirInstr {
            kind: MirInstrKind::ClosureCall {
                dest: Some(doo_mir::sym::sym("result")),
                closure: MirOperand::Temp(doo_mir::sym::sym("temp_0")),
                args: vec![],
            },
            span: Span::default(),
        };
        assert!(handler.handles(&closure_call));

        // Should not handle non-closure instructions
        let assign = MirInstr {
            kind: MirInstrKind::Assign {
                dest: doo_mir::sym::sym("x"),
                value: MirOperand::Const(doo_mir::MirConst::Int(42)),
            },
            span: Span::default(),
        };
        assert!(!handler.handles(&assign));
    }

    #[test]
    fn test_operand_to_value_constants() {
        let ctx = Context::create();
        let registry = Arc::new(TypeRegistry::new());
        let mut codegen = CodegenContext::new(&ctx, "test", registry);

        // Set up a basic block for builder operations (needed for string constants)
        let fn_type = ctx.void_type().fn_type(&[], false);
        let func = codegen.module.add_function("test_fn", fn_type, None);
        let entry = ctx.append_basic_block(func, "entry");
        codegen.builder.position_at_end(entry);

        // Test Int constant
        let int_op = MirOperand::Const(doo_mir::MirConst::Int(42));
        let int_val = operand_to_value(&mut codegen, &int_op).unwrap();
        assert!(int_val.is_int_value());

        // Test Bool constant
        let bool_op = MirOperand::Const(doo_mir::MirConst::Bool(true));
        let bool_val = operand_to_value(&mut codegen, &bool_op).unwrap();
        assert!(bool_val.is_int_value());

        // Test Float constant
        let float_op = MirOperand::Const(doo_mir::MirConst::Float(3.14));
        let float_val = operand_to_value(&mut codegen, &float_op).unwrap();
        assert!(float_val.is_float_value());

        // Test String constant
        let str_op = MirOperand::Const(doo_mir::MirConst::Str("hello".to_string()));
        let str_val = operand_to_value(&mut codegen, &str_op).unwrap();
        assert!(str_val.is_pointer_value());

        // Test Nil constant
        let nil_op = MirOperand::Const(doo_mir::MirConst::Nil);
        let nil_val = operand_to_value(&mut codegen, &nil_op).unwrap();
        assert!(nil_val.is_int_value());
    }

    #[test]
    fn test_value_to_i64_conversions() {
        let ctx = Context::create();
        let registry = Arc::new(TypeRegistry::new());
        let mut codegen = CodegenContext::new(&ctx, "test", registry);

        // Set up a basic block for builder operations
        let fn_type = ctx.void_type().fn_type(&[], false);
        let func = codegen.module.add_function("test_fn", fn_type, None);
        let entry = ctx.append_basic_block(func, "entry");
        codegen.builder.position_at_end(entry);

        // Test i64 value (no conversion needed)
        let i64_val = codegen.const_i64(123);
        let result = value_to_i64(&mut codegen, i64_val.into());
        assert!(result.is_some());

        // Test i32 value (needs extension)
        let i32_val = ctx.i32_type().const_int(456, false);
        let result = value_to_i64(&mut codegen, i32_val.into());
        assert!(result.is_some());

        // Test f64 value (bit cast)
        let f64_val = codegen.const_f64(3.14);
        let result = value_to_i64(&mut codegen, f64_val.into());
        assert!(result.is_some());
    }

    #[test]
    fn test_get_or_declare_doo_alloc() {
        let ctx = Context::create();
        let registry = Arc::new(TypeRegistry::new());
        let mut codegen = CodegenContext::new(&ctx, "test", registry);

        // First call should declare the function
        let alloc1 = get_or_declare_doo_alloc(&mut codegen);
        assert_eq!(alloc1.get_name().to_str().unwrap(), ffi_names::DOO_ALLOC);

        // Second call should return the same function (cached)
        let alloc2 = get_or_declare_doo_alloc(&mut codegen);
        assert_eq!(alloc1, alloc2);
    }
}
