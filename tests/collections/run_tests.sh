#!/usr/bin/env bash
# Doo 0.5.0 — cross-collection suite: the inferred-borrow model (views),
# the public API matrix of Array/Map/Set, ownership regressions, the
# randomized reference model, zero-sized types and the compile-time
# borrowing checks.
#
#   bash tests/collections/run_tests.sh
#
# Array tests: tests/array_new · Map: tests/map_new · Set: tests/set_new ·
# everything: tests/run_all.sh
set -u
cd "$(dirname "$0")"
. ../lib.sh

say "== ownership regressions (R1–R4 + expression re-audit, exact drop sequences) =="
# Every known repro from the 0.5.0 ownership audit, as permanent
# regression tests. Each carries its EXACT expected output (destructor
# sequence) in an EXPECT header; every live value drops exactly once.
check_expect test_own_regression_field_boxes.doo  # R1: aggregate-return/box leaks
check_expect test_own_regression_churn.doo        # R2: swap-removal double-drop
check_expect test_own_regression_coalesce.doo     # R3: cross-function ?? destruction
check_expect test_own_regression_nested.doo       # R4: nested collection teardown
check_expect test_own_regression_expr.doo          # §7: expression re-audit shapes
check_expect test_own_matrix.doo
check_expect test_public_surface.doo
check_expect test_model_random.doo

say '== inferred-borrow model (views, `??` fallbacks, loop elements; exact drop sequence + tracer) =='
check_expect test_views.doo
check_trace test_views.doo

# An owned binding last used INSIDE a loop body releases after the loop
# (the drop schedule used to discard that drop — a leak of the collection).
check_expect test_drop_last_use_in_loop.doo
check_trace test_drop_last_use_in_loop.doo

# Whole-value reassignment releases the overwritten storage: the
# mention form (x = f(x)) through the in-place store, the plain form
# through a pre-store drop. Zero leaks, exactly-once drops.
check_expect test_reassign_leaks.doo
check_trace test_reassign_leaks.doo

# Str ownership regressions: the owned-return contract (return
# <local>/<call> passes the buffer through), uniform heap
# provenance on assignment (no wild free of rodata), move-on-store
# for heap bindings (no aliasing double free), let-copy moves.
check_expect test_own_str_return.doo
check_trace test_own_str_return.doo

# Construction-temporary ownership: bare-generic annotations drop
# (no no-op drop shell), literal receivers release, literal element
# temps release (nested buffers, heap fields, element destructors
# exactly once per materialization), discarded owning calls drop,
# view coalesces stay views (no aliased double free), map results
# are specialization-typed.
check_expect test_own_literals.doo
check_trace test_own_literals.doo

say "== zero-sized element types; randomized reference model (Map/Set/Array) =="
check_expect test_zst.doo
check_expect test_model_collections.doo

say "== memory contracts (align_of, fill/fill_with, exactly-once, tombstones, nested keys) =="
check_expect test_memory_contracts.doo
check_trace test_memory_contracts.doo
check_expect test_align_of.doo

say "== public API matrix (every Array/Map/Set method's value contract) =="
check_expect test_collections_api.doo
check_trace test_collections_api.doo

say "== compile-fail (ownership / mutability / Optional) =="
check_fail fail_immutable_assign.doo       "ASSIGN TO IMMUTABLE"
check_fail fail_use_after_move.doo         "USE AFTER MOVE"
check_fail fail_null_coalesce_non_optional.doo "needs an Optional or Result"
check_fail fail_mut_method_immutable.doo   "ASSIGN TO IMMUTABLE"
check_fail fail_mutate_during_iteration.doo "ASSIGN TO IMMUTABLE"

say ""
say "== compile-time borrowing (must be rejected) =="
# Programs that MUST be rejected: the inferred-borrow model tracks
# views (element reads, `@borrow` lookups, loop elements) without
# `&`/`&mut` syntax. Each file must fail with a BORROW diagnostic.
check_borrow_fail_dir borrow_fail

summary
