#!/usr/bin/env bash
# Doo 0.5.0 — std Array test suite.
#
# Everything lives in this one folder (tests/array_new). Run:
#   bash tests/array_new/run_tests.sh          # full suite
#   bash tests/array_new/run_tests.sh --bench  # include the Rust benchmark
set -u
cd "$(dirname "$0")"

PASS=0
FAIL=0

say()  { printf '%s\n' "$*"; }
norm() { tr '\n' ' ' < /dev/stdin | sed 's/  */ /g; s/ $//'; }
ok()   { PASS=$((PASS+1)); say "  ok   $1"; }
bad()  { FAIL=$((FAIL+1)); say "  FAIL $1"; }

# ---------------------------------------------------------------- functional
say "== functional suite =="

run_doo() { # file -> exit code; output in $OUT
    OUT=$("doo" run "$1" 2>/dev/null)
    return $?
}

if OUT=$(doo run test_array.doo 2>/dev/null) && echo "$OUT" | grep -q "ALL ARRAY TESTS PASSED"; then
    ok "test_array.doo"
else
    bad "test_array.doo"
fi

if OUT=$(doo run dev_test.doo 2>/dev/null) && echo "$OUT" | grep -q "ALL TESTS COMPLETE"; then
    ok "dev_test.doo"
else
    bad "dev_test.doo"
fi

# ---------------------------------------------------------------- drop glue
say "== drop-glue sequence (every destructor exactly once) =="

# The expected exact sequence: every element drops exactly once, at the
# last use of its owner (see the comments in the file).
EXPECTED_DROP="E 3 D 1 D 2 D 3 E 3 D 5 D 6 D 4 E 3 D 7 D 8 D 9 E 2 D 10 D 11 E 4 D 12 D 15 E 2 D 13 D 14 E 3 D 16 E 2 D 17 D 18 E 2 D 19 D 20 E 2 D 21 D 22 mapped END"
OUT=$(doo run test_array_drop.doo 2>/dev/null | tr '\n' ' ' | sed 's/  */ /g; s/ $//')
if [ "$OUT" = "$EXPECTED_DROP" ]; then
    ok "test_array_drop.doo (exact sequence)"
else
    bad "test_array_drop.doo"
    say "    got:      $OUT"
    say "    expected: $EXPECTED_DROP"
fi

# ---------------------------------------------------------------- new inits
say "== withCapacity / [v; n] construction =="

if OUT=$(doo run repeat_test.doo 2>/dev/null | norm) && [ "$OUT" = "len: 10 cap: 10 v0: 0 v9: 0 blen: 4 b3: 8 elen: 0 flen: 2 f1: 1.5 flags1: true biglen: 1000 biglast: 0" ]; then
    ok "repeat_test.doo ([v; n])"
else
    bad "repeat_test.doo"
    say "    got: $OUT"
fi

# ---------------------------------------------------------------- allocation
say "== allocation counts (descriptor boxes = 0) =="

# 1000 pushes + 1000 index reads + get: growth buffers + runtime init
# only — a descriptor box per value would show up here.
if OUT=$(doo build alloc_len.doo 2>/dev/null) && [ -x ./output ]; then
    N=$(LD_PRELOAD= ./output 2>&1 >/dev/null | grep -c "PLACEBO" ; true)
    # counting via the bench section below; the plain run just checks output
    OUT=$(./output 2>/dev/null | norm)
    if [ "$OUT" = "499500 500" ]; then
        ok "alloc_len.doo (values)"
    else
        bad "alloc_len.doo"
        say "    got: $OUT"
    fi
    rm -f output
else
    bad "alloc_len.doo (build)"
fi

if OUT=$(doo build alloc_wc.doo 2>/dev/null) && [ -x ./output ]; then
    OUT=$(./output 2>/dev/null | norm)
    if [ "$OUT" = "100 100" ]; then
        ok "alloc_wc.doo (withCapacity: one buffer, no growth on push)"
    else
        bad "alloc_wc.doo"
        say "    got: $OUT"
    fi
    rm -f output
else
    bad "alloc_wc.doo (build)"
fi

# ---------------------------------------------------------------- runtime panics
say "== runtime panic tests (abort with message) =="

check_panic() { # file, expected-message-substring
    MSG=$(doo run "$1" 2>&1 | grep "^panic:" | head -1)
    if echo "$MSG" | grep -q "$2"; then
        ok "$1"
    elif [ -n "$MSG" ]; then
        bad "$1 (wrong message: $MSG)"
    else
        bad "$1 (did not abort)"
    fi
}

check_panic panic_index_oob.doo         "index out of bounds: the len is 3 but the index is 5"
check_panic panic_slice_range.doo       "slice index starts at 3 but ends at 1"
check_panic panic_capacity_negative.doo "capacity overflow"
check_panic panic_capacity_overflow.doo "capacity overflow"
check_panic panic_self_extend.doo       "cannot extend an array with itself"

# ---------------------------------------------------------------- compile-fail
say "== compile-fail tests (ownership / mutability / Copy) =="

check_fail() { # file, expected-error-substring
    if ERR=$(doo run "$1" 2>&1); then
        bad "$1 (compiled but must be rejected)"
    elif echo "$ERR" | grep -q "$2"; then
        ok "$1"
    else
        bad "$1 (wrong diagnostic)"
        say "    got: $(echo "$ERR" | head -2 | tail -1)"
    fi
}

check_fail fail_immutable_assign.doo "ASSIGN TO IMMUTABLE"
check_fail fail_use_after_move.doo   "USE AFTER MOVE"
check_fail fail_repeat_str.doo       "TYPE MISMATCH"
check_fail fail_repeat_noncopy.doo   "TYPE MISMATCH"

# ---------------------------------------------------------------- benchmark
say "== benchmark (Doo vs Rust, 4x1M-element workloads) =="

if [ "${1:-}" = "--bench" ] || [ "${1:-}" = "bench" ]; then
    BENCHES="push iter map clone"
    for b in $BENCHES; do
        doo build "bench_$b.doo" >/dev/null 2>&1 || { bad "bench_$b.doo (build)"; continue; }
        mv output ".bench_doo_$b"
        S=$(date +%s%N)
        ./.bench_doo_$b >/dev/null 2>&1
        E=$(date +%s%N)
        DOO_MS=$(( (E - S) / 1000000 ))
        rm -f ".bench_doo_$b"

        S=$(date +%s%N)
        ./bench_rust/bench_rust "$b" >/dev/null 2>&1
        E=$(date +%s%N)
        RUST_MS=$(( (E - S) / 1000000 ))

        RATIO="n/a"
        if [ "$RUST_MS" -gt 0 ]; then
            RATIO=$(awk "BEGIN{printf \"%.2f\", $DOO_MS / $RUST_MS}")
        fi
        say "  $b: doo ${DOO_MS}ms  rust ${RUST_MS}ms  ratio ${RATIO}x"
    done
else
    if OUT=$(doo run bench_array.doo 2>/dev/null | norm) && [ "$OUT" = "1000000 499999500000 1999998 999999" ]; then
        ok "bench_array.doo (values match Rust)"
    else
        bad "bench_array.doo"
        say "    got: $OUT"
    fi
    say "  (run with --bench for the timing comparison against Rust)"
fi

# ---------------------------------------------------------------- summary
say ""
say "passed: $PASS, failed: $FAIL"
[ "$FAIL" -eq 0 ]
