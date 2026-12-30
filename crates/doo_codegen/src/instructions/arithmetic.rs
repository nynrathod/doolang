//! Arithmetic Instruction Handler
//!
//! Handles: BinaryOp, UnaryOp

use super::InstructionHandler;
use crate::context::CodegenContext;
use crate::utils::null_coerce_str;
use doo_core::constants::ffi_names;
use doo_core::doo_debug;
use doo_mir::sym::resolve;
use doo_mir::{BinaryOp, MirConst, MirInstr, MirInstrKind, MirOperand, UnaryOp};
use inkwell::values::BasicValueEnum;
use inkwell::FloatPredicate;
use inkwell::IntPredicate;

/// Arithmetic instruction handler.
pub struct ArithmeticHandler;

impl<'ctx> InstructionHandler<'ctx> for ArithmeticHandler {
    fn handles(&self, instr: &MirInstr) -> bool {
        matches!(
            instr.kind,
            MirInstrKind::BinaryOp { .. } | MirInstrKind::UnaryOp { .. }
        )
    }

    fn emit(
        &self,
        ctx: &mut CodegenContext<'ctx>,
        instr: &MirInstr,
    ) -> Option<BasicValueEnum<'ctx>> {
        match &instr.kind {
            MirInstrKind::BinaryOp { dest, op, lhs, rhs } => {
                if std::env::var(doo_core::constants::env_vars::DOO_DEBUG).is_ok() {}
                let lhs_val = operand_to_value(ctx, lhs);
                if lhs_val.is_none()
                    && std::env::var(doo_core::constants::env_vars::DOO_DEBUG).is_ok()
                {
                    return None;
                }
                let lhs_val = lhs_val?;

                let rhs_val = operand_to_value(ctx, rhs);
                if rhs_val.is_none()
                    && std::env::var(doo_core::constants::env_vars::DOO_DEBUG).is_ok()
                {
                    return None;
                }
                let rhs_val = rhs_val?;

                let result = if *op == BinaryOp::NullCoalesce {
                    // NullCoalesce needs the operand's static type to
                    // recognize a tagged Option pair behind a pointer.
                    // The result temp carries the UNWRAPPED payload
                    // type (set inside) so later field access, drops
                    // and clones on the temp resolve correctly.
                    emit_null_coalesce(ctx, dest, lhs, lhs_val, rhs_val, rhs)
                } else {
                    emit_binop(ctx, *op, lhs_val, rhs_val, Some(lhs), Some(rhs))
                };
                if result.is_none()
                    && std::env::var(doo_core::constants::env_vars::DOO_DEBUG).is_ok()
                {
                    return None;
                }
                let result = result?;
                ctx.set_temp(&resolve(*dest), result);
                Some(result)
            }

            MirInstrKind::UnaryOp { dest, op, operand } => {
                let val = operand_to_value(ctx, operand)?;
                let result = emit_unaryop(ctx, *op, val)?;
                ctx.set_temp(&resolve(*dest), result);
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
        MirOperand::Const(c) => Some(const_to_value(ctx, c)),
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

/// Convert MirConst to LLVM value.
fn const_to_value<'ctx>(ctx: &CodegenContext<'ctx>, c: &MirConst) -> BasicValueEnum<'ctx> {
    match c {
        MirConst::Int(v) => ctx.const_i64(*v).into(),
        MirConst::Float(v) => ctx.const_f64(*v).into(),
        MirConst::Bool(v) => ctx.const_bool(*v).into(),
        MirConst::Nil => ctx.const_i64(0).into(),
        MirConst::Str(s) => ctx.const_string(s).into(),
    }
}

/// Emit binary operation.
fn emit_binop<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    op: BinaryOp,
    lhs: BasicValueEnum<'ctx>,
    rhs: BasicValueEnum<'ctx>,
    lhs_op: Option<&MirOperand>,
    rhs_op: Option<&MirOperand>,
) -> Option<BasicValueEnum<'ctx>> {    // Handle string concatenation
    // Case 1: Both operands are pointers (strings)
    if matches!(op, BinaryOp::Concat)
        || (matches!(op, BinaryOp::Add) && lhs.is_pointer_value() && rhs.is_pointer_value())
    {
        return emit_string_concat(ctx, lhs, rhs);
    }

    // Case 2: String + Non-String (interpolation type conversion)
    if matches!(op, BinaryOp::Add | BinaryOp::Concat)
        && lhs.is_pointer_value()
        && !rhs.is_pointer_value()
    {
        let rhs_str = value_to_string_typed(ctx, rhs, rhs_op)?;
        let result = emit_string_concat(ctx, lhs, rhs_str);
        // The conversion buffer is TRANSIENT: the concat copied its
        // bytes — free it exactly once (it leaked historically).
        if rhs_str.is_pointer_value() {
            free_heap_pointer(ctx, rhs_str.into_pointer_value());
        }
        return result;
    }

    // Case 3: Non-String + String (interpolation type conversion)
    if matches!(op, BinaryOp::Add | BinaryOp::Concat)
        && !lhs.is_pointer_value()
        && rhs.is_pointer_value()
    {
        let lhs_str = value_to_string_typed(ctx, lhs, lhs_op)?;
        let result = emit_string_concat(ctx, lhs_str, rhs);
        // Same transient conversion buffer.
        if lhs_str.is_pointer_value() {
            free_heap_pointer(ctx, lhs_str.into_pointer_value());
        }
        return result;
    }

    // Handle pointer comparison with nil (null check)
    // Pointer == nil or Pointer != nil
    if matches!(op, BinaryOp::Eq | BinaryOp::Ne) && lhs.is_pointer_value() && rhs.is_int_value() {
        // rhs is probably nil (represented as i64 0)
        let lhs_ptr = lhs.into_pointer_value();
        let result = if matches!(op, BinaryOp::Eq) {
            ctx.builder.build_is_null(lhs_ptr, "ptr_eq_nil").ok()?
        } else {
            ctx.builder.build_is_not_null(lhs_ptr, "ptr_ne_nil").ok()?
        };
        return Some(result.into());
    }

    // Handle pointer comparison with nil (reversed operands)
    // nil == Pointer or nil != Pointer
    if matches!(op, BinaryOp::Eq | BinaryOp::Ne) && lhs.is_int_value() && rhs.is_pointer_value() {
        let rhs_ptr = rhs.into_pointer_value();
        let result = if matches!(op, BinaryOp::Eq) {
            ctx.builder.build_is_null(rhs_ptr, "nil_eq_ptr").ok()?
        } else {
            ctx.builder.build_is_not_null(rhs_ptr, "nil_ne_ptr").ok()?
        };
        return Some(result.into());
    }

    // Handle string comparison (both pointers) using strcmp
    // This is CRITICAL for error handling functions that compare strings
    if matches!(op, BinaryOp::Eq | BinaryOp::Ne) && lhs.is_pointer_value() && rhs.is_pointer_value()
    {
        let lhs_ptr = lhs.into_pointer_value();
        let rhs_ptr = rhs.into_pointer_value();

        // Debug: show which block we're emitting to
        if std::env::var(doo_core::constants::env_vars::DOO_DEBUG).is_ok() {
            if let Some(bb) = ctx.builder.get_insert_block() {}
        }

        // Get or declare strcmp
        let strcmp = ctx
            .module
            .get_function(ffi_names::STRCMP)
            .unwrap_or_else(|| {
                let i32_ty = ctx.context.i32_type();
                let ptr_ty = ctx.context.ptr_type(inkwell::AddressSpace::default());
                let fn_ty = i32_ty.fn_type(&[ptr_ty.into(), ptr_ty.into()], false);
                ctx.module.add_function(ffi_names::STRCMP, fn_ty, None)
            });

        // Null-coerce both operands: LLVM infers nonnull+dereferenceable(1) on
        // strcmp args because it recognizes the function name. If either operand
        // is null (e.g., from a try-expression error path or uninitialized var),
        // coerce it to the empty string before the call.
        let s1 = null_coerce_str(ctx, lhs_ptr);
        let s2 = null_coerce_str(ctx, rhs_ptr);

        let cmp_result = ctx
            .builder
            .build_call(strcmp, &[s1.into(), s2.into()], "strcmp_res")
            .ok()?
            .try_as_basic_value()
            .basic()?
            .into_int_value();

        let zero = cmp_result.get_type().const_zero();
        let predicate = if matches!(op, BinaryOp::Eq) {
            IntPredicate::EQ
        } else {
            IntPredicate::NE
        };
        let result = ctx
            .builder
            .build_int_compare(predicate, cmp_result, zero, "strcmp_cmp")
            .ok()?;
        return Some(result.into());
    }

    // Handle float operations (both operands are floats)
    if lhs.is_float_value() && rhs.is_float_value() {
        return emit_float_binop(ctx, op, lhs.into_float_value(), rhs.into_float_value());
    }

    // Handle integer operations (Int and Bool)
    if lhs.is_int_value() && rhs.is_int_value() {
        let lhs_int = lhs.into_int_value();
        let rhs_int = rhs.into_int_value();

        // Widths can differ (Bool is i1, Int is i64): widen the
        // narrower operand so every instruction below is type-exact.
        let lhs_width = lhs_int.get_type().get_bit_width();
        let rhs_width = rhs_int.get_type().get_bit_width();
        let (lhs_int, rhs_int) = if lhs_width == rhs_width {
            (lhs_int, rhs_int)
        } else if lhs_width < rhs_width {
            (
                ctx.builder
                    .build_int_z_extend(lhs_int, rhs_int.get_type(), "zext_lhs")
                    .ok()?,
                rhs_int,
            )
        } else {
            (
                lhs_int,
                ctx.builder
                    .build_int_z_extend(rhs_int, lhs_int.get_type(), "zext_rhs")
                    .ok()?,
            )
        };

        let result = match op {
            BinaryOp::Add => {
                emit_overflow_guard(ctx, lhs_int, rhs_int, "add");
                ctx.builder
                    .build_int_add(lhs_int, rhs_int, "add")
                    .ok()?
                    .into()
            }
            BinaryOp::Sub => {
                emit_overflow_guard(ctx, lhs_int, rhs_int, "sub");
                ctx.builder
                    .build_int_sub(lhs_int, rhs_int, "sub")
                    .ok()?
                    .into()
            }
            BinaryOp::Mul => {
                emit_overflow_guard(ctx, lhs_int, rhs_int, "mul");
                ctx.builder
                    .build_int_mul(lhs_int, rhs_int, "mul")
                    .ok()?
                    .into()
            }
            BinaryOp::Div => {
                emit_div_zero_guard(ctx, rhs_int, "division");
                ctx.builder
                    .build_int_signed_div(lhs_int, rhs_int, "sdiv")
                    .ok()?
                    .into()
            }
            BinaryOp::Mod => {
                emit_div_zero_guard(ctx, rhs_int, "modulo");
                ctx.builder
                    .build_int_signed_rem(lhs_int, rhs_int, "srem")
                    .ok()?
                    .into()
            }
            BinaryOp::Eq => ctx
                .builder
                .build_int_compare(IntPredicate::EQ, lhs_int, rhs_int, "eq")
                .ok()?
                .into(),
            BinaryOp::Ne => ctx
                .builder
                .build_int_compare(IntPredicate::NE, lhs_int, rhs_int, "ne")
                .ok()?
                .into(),
            BinaryOp::Lt => ctx
                .builder
                .build_int_compare(IntPredicate::SLT, lhs_int, rhs_int, "lt")
                .ok()?
                .into(),
            BinaryOp::Le => ctx
                .builder
                .build_int_compare(IntPredicate::SLE, lhs_int, rhs_int, "le")
                .ok()?
                .into(),
            BinaryOp::Gt => ctx
                .builder
                .build_int_compare(IntPredicate::SGT, lhs_int, rhs_int, "gt")
                .ok()?
                .into(),
            BinaryOp::Ge => ctx
                .builder
                .build_int_compare(IntPredicate::SGE, lhs_int, rhs_int, "ge")
                .ok()?
                .into(),
            BinaryOp::And => ctx
                .builder
                .build_and(lhs_int, rhs_int, "and")
                .ok()?
                .into(),
            BinaryOp::Or => ctx
                .builder
                .build_or(lhs_int, rhs_int, "or")
                .ok()?
                .into(),
            BinaryOp::BitXor => ctx
                .builder
                .build_xor(lhs_int, rhs_int, "xor")
                .ok()?
                .into(),
            _ => return None,
        };
        return Some(result);
    }

    // Mixed: int op float → convert int to float, perform float op
    if lhs.is_int_value() && rhs.is_float_value() {
        let lhs_float = ctx
            .builder
            .build_signed_int_to_float(lhs.into_int_value(), ctx.context.f64_type(), "int_to_f64")
            .ok()?;
        let rhs_float = rhs.into_float_value();

        return emit_float_binop(ctx, op, lhs_float, rhs_float);
    }

    // Mixed: float op int → convert int to float, perform float op
    if lhs.is_float_value() && rhs.is_int_value() {
        let lhs_float = lhs.into_float_value();
        let rhs_float = ctx
            .builder
            .build_signed_int_to_float(rhs.into_int_value(), ctx.context.f64_type(), "int_to_f64")
            .ok()?;

        return emit_float_binop(ctx, op, lhs_float, rhs_float);
    }

    None
}

/// `lhs ?? rhs` — tagged Option semantics (Some(0) is Some).
///
/// An Option value is the pair {tag: i64, payload: T}: `Some(v)` is
/// {1, v}, `None` is {0, zero}. The tag alone decides; the payload
/// bits never do (that is what keeps Some(0) distinct from None).
/// The pair reaches this instruction either as a first-class struct
/// value (an aggregate return / rebuilt pair) or as a pointer to its
/// slot (a let binding); both forms load to the same two fields.
///
/// The operand's static Optional type names the payload type for the
/// pointer-load. Without it (or for legacy nilable words — raw null
/// pointers, Const(Nil)), the null-check behavior below stands.
fn emit_null_coalesce<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    dest: &doo_mir::sym::Sym,
    lhs_op: &MirOperand,
    lhs: BasicValueEnum<'ctx>,
    rhs: BasicValueEnum<'ctx>,
    rhs_op: &MirOperand,
) -> Option<BasicValueEnum<'ctx>> {
    use doo_core::types::TypeKind;

    let inner_tid: Option<doo_core::types::TypeId> = match lhs_op {
        MirOperand::Local(name) | MirOperand::Temp(name) => ctx
            .get_variable_type(&resolve(*name))
            .and_then(|tid| match ctx.get_type_kind(tid) {
                Some(TypeKind::Optional { inner }) => Some(inner),
                _ => None,
            }),
        _ => None,
    };
    // The lhs binding often carries no codegen type (a let of a pair
    // temp); the fallback operand is the same type as the payload by
    // typechecking, and call results ARE typed — use it as the inner
    // type source when the lhs is unknown.
    let inner_tid = inner_tid.or_else(|| match rhs_op {
        MirOperand::Local(name) | MirOperand::Temp(name) => {
            ctx.get_variable_type(&resolve(*name))
        }
        _ => None,
    });
    let payload_ty: Option<inkwell::types::BasicTypeEnum<'ctx>> =
        inner_tid.map(|t| ctx.get_llvm_type(t));
    // The result temp IS the unwrapped payload — register its type so
    // FieldGet/FieldSet, drops and clones on this temp resolve (the
    // same contract call results get in calls/mod.rs): the variable
    // type AND the struct-name association. Without the association a
    // struct-valued FIELD of the result lost its own type — `q.value.id`
    // read the field's box pointer as the Int (garbage), and the drop
    // ran on the wrong layout.
    if let Some(t) = inner_tid {
        ctx.set_variable_type(&resolve(*dest), t);
        if let Some(name) = ctx.get_struct_name_from_type_id(t) {
            ctx.set_temp_struct_type(&resolve(*dest), &name);
        }
    }

    // A pair VALUE (an aggregate return / rebuilt pair) materializes
    // into a fresh slot, and the source TEMP retargets to the slot:
    // the owned-payload move below zeroes the slot's tag, so the
    // temp's own statement-end drop reads a consumed pair instead of
    // re-dropping the moved payload (the `m.remove(k) ?? d` stray
    // destructor on freed bytes + the double free after it).
    let lhs = if lhs.is_struct_value() {
        let s = lhs.into_struct_value();
        let fields = s.get_type().get_field_types();
        if fields.len() == 2 && fields[0].is_int_type() {
            let slot = ctx.alloca_in_entry_block(s.get_type(), "coalesce_pair_slot")?;
            ctx.builder.build_store(slot, s).ok()?;
            if let MirOperand::Temp(name) = lhs_op {
                ctx.set_temp(&resolve(*name), slot.into());
            }
            slot.into()
        } else {
            lhs
        }
    } else {
        lhs
    };

    // The pair {tag, payload}, in whichever form it arrived.
    let pair = if lhs.is_pointer_value() {
        let elem = payload_ty?;
        let pair_ty = ctx
            .context
            .struct_type(&[ctx.context.i64_type().into(), elem.into()], false);
        ctx.builder
            .build_load(pair_ty, lhs.into_pointer_value(), "coalesce_pair")
            .ok()
            .map(|p| p.into_struct_value())
    } else {
        None
    };

    if let Some(pair) = pair {
        let tag = ctx
            .builder
            .build_extract_value(pair, 0, "coalesce_tag")
            .ok()?;
        let mut payload = ctx
            .builder
            .build_extract_value(pair, 1, "coalesce_payload")
            .ok()?;
        // The payload's memory form can differ from the fallback's
        // operand form (Bool: i8 in the pair vs i1 literals) — match
        // the fallback so the select is type-exact.
        if payload.is_int_value() && rhs.is_int_value() && payload.get_type() != rhs.get_type() {
            let pv = payload.into_int_value();
            let rt = rhs.into_int_value().get_type();
            let converted = if pv.get_type().get_bit_width() > rt.get_bit_width() {
                ctx.builder.build_int_truncate(pv, rt, "coalesce_narrow")
            } else {
                ctx.builder.build_int_z_extend(pv, rt, "coalesce_widen")
            }
            .ok()?;
            payload = converted.into();
        }
        let is_some = ctx
            .builder
            .build_int_compare(
                IntPredicate::NE,
                tag.into_int_value(),
                tag.into_int_value().get_type().const_zero(),
                "coalesce_is_some",
            )
            .ok()?;
        if payload.get_type() == rhs.get_type() {
            // Owned payloads (struct/array/map inner) arrive as a
            // pointer to a WrapSome heap BOX; picking the payload
            // MOVES the value out — the box must be freed and the
            // eagerly-evaluated fallback (never the result on this
            // path) must be dropped, or both leak. A plain select
            // cannot express either cleanup, so branch.
            let owned_inner = inner_tid.is_some_and(|t| {
                matches!(
                    ctx.get_type_kind(t),
                    Some(TypeKind::Struct { .. })
                        | Some(TypeKind::Array { .. })
                        | Some(TypeKind::Map { .. })
                        | Some(TypeKind::Str)
                )
            });
            if !owned_inner {
                return Some(
                    ctx.builder
                        .build_select(is_some, payload, rhs, "coalesce_result")
                        .ok()?,
                );
            }
            // The source pair's SLOT (when the lhs is a pointer to a
            // named binding's storage). The Some-branch MOVES the
            // payload out — the slot must read back as None so the
            // source binding's own drop never re-drops the moved
            // payload (the `let v = r ?? d` double free).
            let src_slot = if lhs.is_pointer_value() {
                Some(lhs.into_pointer_value())
            } else {
                None
            };
            return emit_null_coalesce_owned(
                ctx, is_some, payload, rhs, rhs_op, inner_tid, src_slot,
            );
        }
        // Payload and fallback differ in form (e.g. an aggregate
        // payload behind a pointer): branch and convert.
        return emit_null_coalesce_tagged_phi(ctx, is_some, payload, rhs);
    }

    // Legacy nilable word: null pointer or zero integer. Some(0) can
    // never occur here — those are the tagged pairs handled above.
    let is_nil = if lhs.is_pointer_value() {
        let ptr = lhs.into_pointer_value();
        let is_null = ctx.builder.build_is_null(ptr, "coalesce_nullptr").ok()?;
        // Boxed nil: a valid pointer whose first word is 0.
        let loaded = ctx
            .builder
            .build_load(ctx.i64_type(), ptr, "coalesce_load_chk")
            .ok()?;
        let is_boxed_nil = ctx
            .builder
            .build_int_compare(
                IntPredicate::EQ,
                loaded.into_int_value(),
                ctx.i64_type().const_zero(),
                "coalesce_boxed_nil",
            )
            .ok()?;
        ctx.builder.build_or(is_null, is_boxed_nil, "coalesce_is_nil").ok()?
    } else if lhs.is_int_value() {
        let lhs_int = lhs.into_int_value();
        let zero = lhs_int.get_type().const_zero();
        ctx.builder
            .build_int_compare(IntPredicate::EQ, lhs_int, zero, "coalesce_nil")
            .ok()?
    } else {
        return Some(lhs);
    };

    Some(ctx.builder.build_select(is_nil, rhs, lhs, "coalesce_result").ok()?)
}

/// Branching coalesce for OWNED payloads (struct/array/map/Str inner
/// types). A plain select cannot express the two cleanups the taken
/// path owes:
///   * Some: the payload is a WrapSome heap BOX — move the value into
///     a fresh slot, free the box, and drop the eagerly-evaluated
///     fallback (it lost the race and nothing else will drop it).
///   * None: the fallback IS the result; its ownership continues
///     through the phi.
#[allow(clippy::too_many_arguments)]
fn emit_null_coalesce_owned<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    is_some: inkwell::values::IntValue<'ctx>,
    payload: BasicValueEnum<'ctx>,
    rhs: BasicValueEnum<'ctx>,
    rhs_op: &MirOperand,
    inner_tid: Option<doo_core::types::TypeId>,
    src_slot: Option<inkwell::values::PointerValue<'ctx>>,
) -> Option<BasicValueEnum<'ctx>> {
    use doo_core::types::TypeKind;

    let current_fn = ctx.current_function()?;
    let then_bb = ctx.context.append_basic_block(current_fn, "coalesce_some");
    let else_bb = ctx.context.append_basic_block(current_fn, "coalesce_none");
    let merge_bb = ctx.context.append_basic_block(current_fn, "coalesce_merge");

    ctx.builder
        .build_conditional_branch(is_some, then_bb, else_bb)
        .ok()?;

    // Some: unbox the payload, free the box, drop the fallback.
    ctx.builder.position_at_end(then_bb);
    let inner_kind = inner_tid.and_then(|t| ctx.get_type_kind(t));
    let boxed_kind = matches!(
        inner_kind,
        Some(TypeKind::Struct { .. }) | Some(TypeKind::Array { .. }) | Some(TypeKind::Map { .. })
    );
    let some_val = if boxed_kind {
        // payload: the box pointer (word- or pointer-form).
        let box_ptr = if payload.is_pointer_value() {
            payload.into_pointer_value()
        } else if payload.is_int_value() {
            ctx.builder
                .build_int_to_ptr(
                    payload.into_int_value(),
                    ctx.ptr_type(),
                    "coalesce_box_i2p",
                )
                .ok()?
        } else {
            return None;
        };
        let inner_tid = inner_tid?;
        let mem_ty = ctx.get_llvm_memory_type(inner_tid);
        let loaded = ctx
            .builder
            .build_load(mem_ty, box_ptr, "coalesce_unbox")
            .ok()?;
        // A fresh stack slot — the result value's own slot (structs
        // travel as pointers to slots; the box is transient).
        let slot = ctx.alloca_in_entry_block(mem_ty, "coalesce_payload_slot")?;
        ctx.builder.build_store(slot, loaded).ok()?;
        // The box's ownership moved into the slot — release the box.
        let free_fn = ctx
            .module
            .get_function(doo_core::constants::ffi_names::FREE)
            .unwrap_or_else(|| {
                let fn_ty = ctx.context.void_type().fn_type(&[ctx.ptr_type().into()], false);
                ctx.module
                    .add_function(doo_core::constants::ffi_names::FREE, fn_ty, None)
            });
        let _ = ctx.builder.build_call(free_fn, &[box_ptr.into()], "coalesce_free_box");
        drop_owned_operand_typed(ctx, rhs_op, rhs, Some(inner_tid));
        slot.into()
    } else {
        // Str payload: the char* itself, no box around it.
        drop_owned_operand_typed(ctx, rhs_op, rhs, inner_tid);
        payload
    };
    // The payload MOVED out of the source pair: mark the source slot
    // None/zero so the source binding's later drop is a no-op —
    // without this, `let v = r ?? d` freed the payload twice (the
    // coalesce result's own drop and r's flat drop).
    if let Some(slot) = src_slot {
        let _ = ctx
            .builder
            .build_store(slot, ctx.context.i64_type().const_zero());
    }
    ctx.builder.build_unconditional_branch(merge_bb).ok()?;
    // The some-path's LAST block: the fallback drop and box releases
    // inside this branch SPLIT basic blocks (null-checked frees,
    // clone phis) — the merge phi's predecessor is whatever block
    // the builder sits in NOW, not the branch's entry block.
    let then_end = ctx.builder.get_insert_block()?;

    // None: the fallback is the result — ownership flows through the
    // phi, dropped wherever the result's lifetime ends.
    ctx.builder.position_at_end(else_bb);
    ctx.builder.build_unconditional_branch(merge_bb).ok()?;

    ctx.builder.position_at_end(merge_bb);
    let phi = ctx
        .builder
        .build_phi(rhs.get_type(), "coalesce_owned_phi")
        .ok()?;
    phi.add_incoming(&[(&some_val, then_end), (&rhs, else_bb)]);
    Some(phi.as_basic_value())
}

/// Drop a fallback value that lost the coalesce race — its evaluation
/// already happened (?? is eager), so this is the only drop it can
/// get. Only owned kinds need it; primitives are plain values.
/// Dispatches by VALUE + TypeId (emit_drop's name path skips __temps).
fn drop_owned_operand<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    op: &MirOperand,
    fallback_val: BasicValueEnum<'ctx>,
) {
    drop_owned_operand_typed(ctx, op, fallback_val, None)
}

/// Drop the losing `??` fallback. `forced` supplies the payload type
/// when the fallback operand is an untyped TEMP (a lowering-heapified
/// `"x" + ""` concat) — codegen never registered a variable type for
/// it, and the leak shows up one malloc per iteration.
fn drop_owned_operand_typed<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    op: &MirOperand,
    fallback_val: BasicValueEnum<'ctx>,
    forced: Option<doo_core::types::TypeId>,
) {
    use doo_core::types::TypeKind;
    // Only TEMPS dispose here: a named local's own binding drop (the
    // flat machinery or the body-scope pass) is its exactly-once
    // release — freeing it here too would double-free. Temps have no
    // other cleanup, so this is their only drop.
    let name = match op {
        MirOperand::Temp(n) => resolve(*n),
        _ => return,
    };
    let ty = ctx.get_variable_type(&name).or(forced);
    let owned = ty
        .and_then(|t| ctx.get_type_kind(t))
        .is_some_and(|k| {
            matches!(
                k,
                TypeKind::Str
                    | TypeKind::Struct { .. }
                    | TypeKind::Array { .. }
                    | TypeKind::Map { .. }
                    | TypeKind::Optional { .. }
            )
        });
    if owned {
        if let Some(tid) = ty {
            super::memory::emit_drop_fallback_value(ctx, fallback_val, tid);
        }
    }
}

/// Branching form for a tagged pair whose payload and fallback values
/// differ in LLVM form: `payload` may be behind a pointer while `rhs`
/// is an aggregate (or vice versa).
fn emit_null_coalesce_tagged_phi<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    is_some: inkwell::values::IntValue<'ctx>,
    payload: BasicValueEnum<'ctx>,
    rhs: BasicValueEnum<'ctx>,
) -> Option<BasicValueEnum<'ctx>> {
    let current_fn = ctx.current_function()?;
    let then_bb = ctx.context.append_basic_block(current_fn, "coalesce_some");
    let else_bb = ctx.context.append_basic_block(current_fn, "coalesce_none");
    let merge_bb = ctx.context.append_basic_block(current_fn, "coalesce_merge");

    ctx.builder
        .build_conditional_branch(is_some, then_bb, else_bb)
        .ok()?;

    // Some: yield the payload, converted to the fallback's form.
    ctx.builder.position_at_end(then_bb);
    let some_val = if payload.get_type() == rhs.get_type() {
        payload
    } else if payload.is_pointer_value() && rhs.is_struct_value() {
        if let inkwell::types::BasicTypeEnum::StructType(st) = rhs.get_type() {
            ctx.builder
                .build_load(st, payload.into_pointer_value(), "coalesce_payload_val")
                .ok()?
        } else {
            payload
        }
    } else if payload.is_struct_value() && rhs.is_pointer_value() {
        let alloca = ctx
            .builder
            .build_alloca(payload.into_struct_value().get_type(), "coalesce_slot")
            .ok()?;
        ctx.builder.build_store(alloca, payload).ok()?;
        alloca.into()
    } else {
        rhs
    };
    ctx.builder.build_unconditional_branch(merge_bb).ok()?;
    // The some-path's LAST block (block-splitting helpers above —
    // payload loads through pointer conversions — may have split
    // then_bb; the phi's predecessor must be the actual final block).
    let then_end = ctx.builder.get_insert_block()?;

    // None: yield the fallback.
    ctx.builder.position_at_end(else_bb);
    ctx.builder.build_unconditional_branch(merge_bb).ok()?;

    ctx.builder.position_at_end(merge_bb);
    let phi = ctx.builder.build_phi(rhs.get_type(), "coalesce_phi").ok()?;
    phi.add_incoming(&[(&some_val, then_end), (&rhs, else_bb)]);
    Some(phi.as_basic_value())
}


/// Emit float binary operation (extracted for reuse).
fn emit_float_binop<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    op: BinaryOp,
    lhs_float: inkwell::values::FloatValue<'ctx>,
    rhs_float: inkwell::values::FloatValue<'ctx>,
) -> Option<BasicValueEnum<'ctx>> {
    let result = match op {
        BinaryOp::Add => ctx
            .builder
            .build_float_add(lhs_float, rhs_float, "fadd")
            .ok()?
            .into(),
        BinaryOp::Sub => ctx
            .builder
            .build_float_sub(lhs_float, rhs_float, "fsub")
            .ok()?
            .into(),
        BinaryOp::Mul => ctx
            .builder
            .build_float_mul(lhs_float, rhs_float, "fmul")
            .ok()?
            .into(),
        BinaryOp::Div => ctx
            .builder
            .build_float_div(lhs_float, rhs_float, "fdiv")
            .ok()?
            .into(),
        BinaryOp::Mod => {
            // Floating-point modulo using LLVM's frem instruction
            ctx.builder
                .build_float_rem(lhs_float, rhs_float, "fmod")
                .ok()?
                .into()
        }
        BinaryOp::Eq => ctx
            .builder
            .build_float_compare(FloatPredicate::OEQ, lhs_float, rhs_float, "feq")
            .ok()?
            .into(),
        BinaryOp::Ne => ctx
            .builder
            .build_float_compare(FloatPredicate::UNE, lhs_float, rhs_float, "fne")
            .ok()?
            .into(),
        BinaryOp::Lt => ctx
            .builder
            .build_float_compare(FloatPredicate::OLT, lhs_float, rhs_float, "flt")
            .ok()?
            .into(),
        BinaryOp::Le => ctx
            .builder
            .build_float_compare(FloatPredicate::OLE, lhs_float, rhs_float, "fle")
            .ok()?
            .into(),
        BinaryOp::Gt => ctx
            .builder
            .build_float_compare(FloatPredicate::OGT, lhs_float, rhs_float, "fgt")
            .ok()?
            .into(),
        BinaryOp::Ge => ctx
            .builder
            .build_float_compare(FloatPredicate::OGE, lhs_float, rhs_float, "fge")
            .ok()?
            .into(),
        _ => return None,
    };
    Some(result)
}

/// Emit string concatenation.
/// Calls strlen, malloc, memcpy to build a new concatenated string.
/// SAFETY: Both operands are null-coerced to empty strings before use,
/// preventing undefined behavior when LLVM infers nonnull on strlen args.
/// Free a heap pointer (null-tolerant).
fn free_heap_pointer<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    ptr: inkwell::values::PointerValue<'ctx>,
) {
    let free_fn = ctx
        .module
        .get_function(ffi_names::FREE)
        .unwrap_or_else(|| {
            let fn_ty = ctx.context.void_type().fn_type(&[ctx.ptr_type().into()], false);
            ctx.module.add_function(ffi_names::FREE, fn_ty, None)
        });
    let _ = ctx.builder.build_call(free_fn, &[ptr.into()], "free_conv");
}

fn emit_string_concat<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    lhs: BasicValueEnum<'ctx>,
    rhs: BasicValueEnum<'ctx>,
) -> Option<BasicValueEnum<'ctx>> {
    // Null-coerce both string pointers to prevent UB: if a string pointer
    // is null (e.g., from MapGet not-found default), replace with empty string.
    // This is critical because LLVM infers nonnull+dereferenceable(1) on strlen
    // arguments, and a null input would be UB that the optimizer can exploit.
    let str1_ptr = null_coerce_str(ctx, lhs.into_pointer_value());
    let str2_ptr = null_coerce_str(ctx, rhs.into_pointer_value());

    // Declare external functions if needed
    let strlen = ctx
        .module
        .get_function(ffi_names::STRLEN)
        .unwrap_or_else(|| {
            let i64_ty = ctx.context.i64_type();
            let ptr_ty = ctx
                .context
                .i8_type()
                .ptr_type(inkwell::AddressSpace::default());
            let fn_ty = i64_ty.fn_type(&[ptr_ty.into()], false);
            ctx.module.add_function(ffi_names::STRLEN, fn_ty, None)
        });

    let malloc = ctx
        .module
        .get_function(ffi_names::MALLOC)
        .unwrap_or_else(|| {
            let i64_ty = ctx.context.i64_type();
            let ptr_ty = ctx
                .context
                .i8_type()
                .ptr_type(inkwell::AddressSpace::default());
            let fn_ty = ptr_ty.fn_type(&[i64_ty.into()], false);
            ctx.module.add_function(ffi_names::MALLOC, fn_ty, None)
        });

    let memcpy = ctx
        .module
        .get_function(ffi_names::MEMCPY)
        .unwrap_or_else(|| {
            let ptr_ty = ctx
                .context
                .i8_type()
                .ptr_type(inkwell::AddressSpace::default());
            let i64_ty = ctx.context.i64_type();
            let fn_ty = ptr_ty.fn_type(&[ptr_ty.into(), ptr_ty.into(), i64_ty.into()], false);
            ctx.module.add_function(ffi_names::MEMCPY, fn_ty, None)
        });

    // Get lengths of both strings
    let len1 = ctx
        .builder
        .build_call(strlen, &[str1_ptr.into()], "len1")
        .ok()?
        .try_as_basic_value()
        .basic()?
        .into_int_value();
    let len2 = ctx
        .builder
        .build_call(strlen, &[str2_ptr.into()], "len2")
        .ok()?
        .try_as_basic_value()
        .basic()?
        .into_int_value();

    // Allocate len1 + len2 + 1 bytes
    let total_len = ctx.builder.build_int_add(len1, len2, "total").ok()?;
    let size = ctx
        .builder
        .build_int_add(
            total_len,
            ctx.context.i64_type().const_int(1, false),
            "size",
        )
        .ok()?;

    let result_ptr = ctx
        .builder
        .build_call(malloc, &[size.into()], "concat")
        .ok()?
        .try_as_basic_value()
        .basic()?
        .into_pointer_value();

    // Copy first string
    ctx.builder
        .build_call(
            memcpy,
            &[result_ptr.into(), str1_ptr.into(), len1.into()],
            "",
        )
        .ok()?;

    // Copy second string (including null terminator)
    let dest2 = unsafe {
        ctx.builder
            .build_gep(ctx.context.i8_type(), result_ptr, &[len1], "dest2")
            .ok()?
    };
    let len2_plus_null = ctx
        .builder
        .build_int_add(len2, ctx.context.i64_type().const_int(1, false), "len2p1")
        .ok()?;
    ctx.builder
        .build_call(
            memcpy,
            &[dest2.into(), str2_ptr.into(), len2_plus_null.into()],
            "",
        )
        .ok()?;

    Some(result_ptr.into())
}

/// Emit unary operation.
fn emit_unaryop<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    op: UnaryOp,
    val: BasicValueEnum<'ctx>,
) -> Option<BasicValueEnum<'ctx>> {
    match op {
        UnaryOp::Neg => {
            if val.is_int_value() {
                Some(
                    ctx.builder
                        .build_int_neg(val.into_int_value(), "neg")
                        .ok()?
                        .into(),
                )
            } else if val.is_float_value() {
                Some(
                    ctx.builder
                        .build_float_neg(val.into_float_value(), "fneg")
                        .ok()?
                        .into(),
                )
            } else {
                None
            }
        }
        UnaryOp::Not => {
            if val.is_int_value() {
                let int_val = val.into_int_value();
                let int_type = int_val.get_type();
                // Logical NOT for all integer widths: value == 0
                // Works correctly for Bool (i8) and any method returning
                // bool-like values in wider types (e.g. isEmpty returning i32)
                let zero = int_type.const_zero();
                let cmp = ctx
                    .builder
                    .build_int_compare(inkwell::IntPredicate::EQ, int_val, zero, "lnot")
                    .ok()?;
                // Extend i1 result back to original type
                Some(
                    ctx.builder
                        .build_int_z_extend(cmp, int_type, "lnot_ext")
                        .ok()?
                        .into(),
                )
            } else {
                None
            }
        }
    }
}
/// Convert a value to a string for interpolation.
/// Uses snprintf for ints, doo_format_float (ryu) for floats.
/// String conversion for interpolation that respects the operand's
/// STATIC type: a Bool stored as a wider integer (Ptr.Read loads it
/// as its 1-byte memory form) still formats as true/false, matching
/// print's behavior for Bool values.
fn value_to_string_typed<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    val: BasicValueEnum<'ctx>,
    op: Option<&MirOperand>,
) -> Option<BasicValueEnum<'ctx>> {
    use doo_core::types::TypeKind;

    let is_bool = op
        .and_then(|o| match o {
            MirOperand::Local(name) | MirOperand::Temp(name) => {
                ctx.get_variable_type(&resolve(*name))
            }
            _ => None,
        })
        .map_or(false, |tid| {
            matches!(ctx.get_type_kind(tid), Some(TypeKind::Bool))
        });
    if is_bool && val.is_int_value() {
        let int_val = val.into_int_value();
        let zero = int_val.get_type().const_zero();
        let as_bool = ctx
            .builder
            .build_int_compare(IntPredicate::NE, int_val, zero, "str_bool")
            .ok()?;
        let bool_fn = ctx
            .module
            .get_function(ffi_names::DOO_BOOL_TO_STR)
            .unwrap_or_else(|| {
                let ptr_type = ctx.ptr_type();
                let i32_type = ctx.i32_type();
                let fn_type = ptr_type.fn_type(&[i32_type.into()], false);
                ctx.module
                    .add_function(ffi_names::DOO_BOOL_TO_STR, fn_type, None)
            });
        let extended = ctx
            .builder
            .build_int_z_extend(as_bool, ctx.i32_type(), "str_bool_ext")
            .ok()?;
        return ctx
            .builder
            .build_call(bool_fn, &[extended.into()], "str_bool_fmt")
            .ok()?
            .try_as_basic_value()
            .basic();
    }
    value_to_string(ctx, val)
}

fn value_to_string<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    val: BasicValueEnum<'ctx>,
) -> Option<BasicValueEnum<'ctx>> {
    // If it's already a pointer (string), just return it
    if val.is_pointer_value() {
        return Some(val);
    }

    // For floats, use doo_format_float (ryu) for clean shortest representation
    if val.is_float_value() {
        let ptr_ty = ctx
            .context
            .i8_type()
            .ptr_type(inkwell::AddressSpace::default());
        let f64_ty = ctx.f64_type();
        let format_fn = ctx
            .module
            .get_function("doo_format_float")
            .unwrap_or_else(|| {
                let fn_ty = ptr_ty.fn_type(&[f64_ty.into()], false);
                ctx.module
                    .add_function("doo_format_float", fn_ty, None)
            });
        let result = ctx
            .builder
            .build_call(format_fn, &[val.into()], "fmt_float")
            .ok()?
            .try_as_basic_value()
            .basic()?;
        return Some(result);
    }

    let snprintf = ctx
        .module
        .get_function(ffi_names::SNPRINTF)
        .unwrap_or_else(|| {
            let i32_ty = ctx.context.i32_type();
            let i64_ty = ctx.context.i64_type();
            let ptr_ty = ctx
                .context
                .i8_type()
                .ptr_type(inkwell::AddressSpace::default());
            let fn_ty = i32_ty.fn_type(&[ptr_ty.into(), i64_ty.into(), ptr_ty.into()], true);
            ctx.module.add_function(ffi_names::SNPRINTF, fn_ty, None)
        });

    let malloc = ctx
        .module
        .get_function(ffi_names::MALLOC)
        .unwrap_or_else(|| {
            let i64_ty = ctx.context.i64_type();
            let ptr_ty = ctx
                .context
                .i8_type()
                .ptr_type(inkwell::AddressSpace::default());
            let fn_ty = ptr_ty.fn_type(&[i64_ty.into()], false);
            ctx.module.add_function(ffi_names::MALLOC, fn_ty, None)
        });

    // Determine format string and value based on type (floats handled above via ryu)
    let (fmt_str, args): (&str, Vec<BasicValueEnum>) = if val.is_int_value() {
        let int_val = val.into_int_value();
        // Check if it's a boolean (i1 or i8) or integer
        if int_val.get_type().get_bit_width() <= 8 {
            // Boolean (i8 for C ABI, or i1 from comparison) - output 0 or 1
            ("%d", vec![val])
        } else {
            ("%lld", vec![val])
        }
    } else {
        // Unknown type, try as integer
        ("%lld", vec![val])
    };

    let fmt = ctx.const_string(fmt_str);
    let null_buf = ctx
        .context
        .i8_type()
        .ptr_type(inkwell::AddressSpace::default())
        .const_null();
    let zero_len = ctx.context.i64_type().const_zero();

    // Call snprintf(null, 0, fmt, val) to get required length
    use inkwell::values::BasicMetadataValueEnum;
    let mut call_args: Vec<BasicMetadataValueEnum> =
        vec![null_buf.into(), zero_len.into(), fmt.into()];
    call_args.extend(args.iter().map(|v| BasicMetadataValueEnum::from(*v)));

    let len_i32 = ctx
        .builder
        .build_call(snprintf, &call_args, "len")
        .ok()?
        .try_as_basic_value()
        .basic()?
        .into_int_value();

    let len_i64 = ctx
        .builder
        .build_int_z_extend(len_i32, ctx.context.i64_type(), "len64")
        .ok()?;
    let size = ctx
        .builder
        .build_int_add(len_i64, ctx.context.i64_type().const_int(1, false), "size")
        .ok()?;

    // Allocate buffer
    let buf = ctx
        .builder
        .build_call(malloc, &[size.into()], "str_buf")
        .ok()?
        .try_as_basic_value()
        .basic()?
        .into_pointer_value();

    // Format the value into the buffer
    let mut print_args: Vec<BasicMetadataValueEnum> = vec![buf.into(), size.into(), fmt.into()];
    print_args.extend(args.iter().map(|v| BasicMetadataValueEnum::from(*v)));

    ctx.builder.build_call(snprintf, &print_args, "fmt").ok()?;

    Some(buf.into())
}

/// Emit integer overflow detection guard (debug mode only).
/// Uses LLVM's signed overflow intrinsics (llvm.sadd.with.overflow, etc.)
/// to detect overflow at runtime and abort with a diagnostic message.
/// Only active when DOO_OVERFLOW_CHECKS=1 or DOO_DEBUG is set.
fn emit_overflow_guard<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    lhs: inkwell::values::IntValue<'ctx>,
    rhs: inkwell::values::IntValue<'ctx>,
    op_name: &str,
) {
    // Only emit overflow checks if enabled via env var
    let checks_enabled = std::env::var("DOO_OVERFLOW_CHECKS").is_ok()
        || std::env::var(doo_core::constants::env_vars::DOO_DEBUG).is_ok();
    if !checks_enabled {
        return;
    }

    // Only check i64 operations (skip i1/i8/i32 comparisons)
    if lhs.get_type().get_bit_width() != 64 {
        return;
    }

    let current_fn = match ctx.builder.get_insert_block().and_then(|b| b.get_parent()) {
        Some(f) => f,
        None => return,
    };

    // Build the overflow intrinsic name based on operation
    let intrinsic_name = match op_name {
        "add" => "llvm.sadd.with.overflow.i64",
        "sub" => "llvm.ssub.with.overflow.i64",
        "mul" => "llvm.smul.with.overflow.i64",
        _ => return,
    };

    // Declare the intrinsic if not already declared
    let i64_type = ctx.context.i64_type();
    let i1_type = ctx.context.bool_type();
    let overflow_result_type = ctx
        .context
        .struct_type(&[i64_type.into(), i1_type.into()], false);
    let intrinsic_fn_type =
        overflow_result_type.fn_type(&[i64_type.into(), i64_type.into()], false);

    let intrinsic_fn = ctx.module.get_function(intrinsic_name).unwrap_or_else(|| {
        ctx.module
            .add_function(intrinsic_name, intrinsic_fn_type, None)
    });

    // Call the intrinsic
    let result =
        match ctx
            .builder
            .build_call(intrinsic_fn, &[lhs.into(), rhs.into()], "overflow_check")
        {
            Ok(r) => r,
            Err(_) => return,
        };

    let result_val = match result.try_as_basic_value().basic() {
        Some(v) => v.into_struct_value(),
        None => return,
    };

    // Extract the overflow flag (index 1)
    let overflow_flag = match ctx
        .builder
        .build_extract_value(result_val, 1, "overflow_flag")
    {
        Ok(v) => v.into_int_value(),
        Err(_) => return,
    };

    let abort_bb = ctx.context.append_basic_block(current_fn, "overflow_abort");
    let cont_bb = ctx.context.append_basic_block(current_fn, "overflow_ok");

    let _ = ctx
        .builder
        .build_conditional_branch(overflow_flag, abort_bb, cont_bb);

    // Abort block: print error and exit(1)
    ctx.builder.position_at_end(abort_bb);
    let printf_type = ctx.context.i32_type().fn_type(
        &[ctx
            .context
            .i8_type()
            .ptr_type(inkwell::AddressSpace::default())
            .into()],
        true,
    );
    let printf = ctx
        .module
        .get_function(ffi_names::PRINTF)
        .unwrap_or_else(|| {
            ctx.module
                .add_function(ffi_names::PRINTF, printf_type, None)
        });

    let error_msg = ctx.const_string(&format!(
        "fatal: integer overflow in {} operation\n",
        op_name
    ));
    let _ = ctx
        .builder
        .build_call(printf, &[error_msg.into()], "print_overflow_err");

    let fflush_type = ctx.context.i32_type().fn_type(
        &[ctx
            .context
            .i8_type()
            .ptr_type(inkwell::AddressSpace::default())
            .into()],
        false,
    );
    let fflush = ctx
        .module
        .get_function(ffi_names::FFLUSH)
        .unwrap_or_else(|| {
            ctx.module
                .add_function(ffi_names::FFLUSH, fflush_type, None)
        });
    let null_ptr = ctx
        .context
        .i8_type()
        .ptr_type(inkwell::AddressSpace::default())
        .const_null();
    let _ = ctx.builder.build_call(fflush, &[null_ptr.into()], "flush");

    let exit_type = ctx
        .context
        .void_type()
        .fn_type(&[ctx.context.i32_type().into()], false);
    let exit_fn = ctx
        .module
        .get_function(ffi_names::EXIT)
        .unwrap_or_else(|| ctx.module.add_function(ffi_names::EXIT, exit_type, None));
    let exit_code = ctx.context.i32_type().const_int(1, false);
    let _ = ctx
        .builder
        .build_call(exit_fn, &[exit_code.into()], "exit_overflow");
    let _ = ctx.builder.build_unreachable();

    ctx.builder.position_at_end(cont_bb);
}

/// Emit a runtime guard that aborts with an error message if `divisor` is zero.
/// Inserts a conditional branch: if divisor == 0 → print error + exit(1), else continue.
fn emit_div_zero_guard<'ctx>(
    ctx: &mut CodegenContext<'ctx>,
    divisor: inkwell::values::IntValue<'ctx>,
    op_name: &str,
) {
    let current_fn = match ctx.builder.get_insert_block().and_then(|b| b.get_parent()) {
        Some(f) => f,
        None => return,
    };

    let zero = divisor.get_type().const_zero();
    let is_zero = ctx
        .builder
        .build_int_compare(IntPredicate::EQ, divisor, zero, "div_zero_check")
        .unwrap_or_else(|_| return ctx.context.bool_type().const_zero());

    let abort_bb = ctx.context.append_basic_block(current_fn, "div_zero_abort");
    let cont_bb = ctx.context.append_basic_block(current_fn, "div_zero_ok");

    let _ = ctx
        .builder
        .build_conditional_branch(is_zero, abort_bb, cont_bb);

    // Abort block: print error and exit
    ctx.builder.position_at_end(abort_bb);
    let printf_type = ctx.context.i32_type().fn_type(
        &[ctx
            .context
            .i8_type()
            .ptr_type(inkwell::AddressSpace::default())
            .into()],
        true,
    );
    let printf = ctx
        .module
        .get_function(ffi_names::PRINTF)
        .unwrap_or_else(|| {
            ctx.module
                .add_function(ffi_names::PRINTF, printf_type, None)
        });

    let error_msg = ctx.const_string(&format!("fatal: {} by zero\n", op_name));
    let _ = ctx
        .builder
        .build_call(printf, &[error_msg.into()], "print_div_zero_err");

    // Flush
    let fflush_type = ctx.context.i32_type().fn_type(
        &[ctx
            .context
            .i8_type()
            .ptr_type(inkwell::AddressSpace::default())
            .into()],
        false,
    );
    let fflush = ctx
        .module
        .get_function(ffi_names::FFLUSH)
        .unwrap_or_else(|| {
            ctx.module
                .add_function(ffi_names::FFLUSH, fflush_type, None)
        });
    let null_ptr = ctx
        .context
        .i8_type()
        .ptr_type(inkwell::AddressSpace::default())
        .const_null();
    let _ = ctx.builder.build_call(fflush, &[null_ptr.into()], "flush");

    // Exit(1)
    let exit_type = ctx
        .context
        .void_type()
        .fn_type(&[ctx.context.i32_type().into()], false);
    let exit_fn = ctx
        .module
        .get_function(ffi_names::EXIT)
        .unwrap_or_else(|| ctx.module.add_function(ffi_names::EXIT, exit_type, None));
    let exit_code = ctx.context.i32_type().const_int(1, false);
    let _ = ctx
        .builder
        .build_call(exit_fn, &[exit_code.into()], "exit_div_zero");
    let _ = ctx.builder.build_unreachable();

    // Continue block: safe to proceed
    ctx.builder.position_at_end(cont_bb);
}
