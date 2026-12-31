#!/usr/bin/env bash
# Doo 0.5.0 — Array (`[T]`) test suite.
#
#   bash tests/array_new/run_tests.sh           # full suite
#   bash tests/array_new/run_tests.sh --bench   # plus the Rust timing comparison
#
# Map tests: tests/map_new · Set tests: tests/set_new · cross-collection
# (views, API matrix, ownership regressions, compile-time borrowing):
# tests/collections · everything: tests/run_all.sh
set -u
cd "$(dirname "$0")"
. ../lib.sh

say "== array functional =="
check_marker test_array.doo "ALL ARRAY TESTS PASSED"
check_marker dev_test.doo "ALL TESTS COMPLETE"

say "== construction ([v; n], with_capacity) =="
if OUT=$("$DOO" run repeat_test.doo 2>/dev/null | norm) && [ "$OUT" = "len: 10 cap: 10 v0: 0 v9: 0 blen: 4 b3: 8 elen: 0 flen: 2 f1: 1.5 flags1: true biglen: 1000 biglast: 0" ]; then
    ok "repeat_test.doo ([v; n])"
else
    bad "repeat_test.doo"
    say "    got: $OUT"
fi

say "== drop-glue sequence (every destructor exactly once) =="
# The expected exact sequence. Every element value drops EXACTLY ONCE
# per materialization: construction temps (the literal's argument
# temporaries, released at the construction statement's end — Rust's
# expression-end temporary lifetime) AND the stored clones (dropped at
# the owner binding's last use). `arr.push(v)` deep-clones into the
# buffer and only BORROWS its argument, so `let t = T{..}; arr.push(t)`
# and `arr.push(T{..})` must print the same D-lines — the literal
# form used to skip the construction-temp destructor and leak its
# storage (the nested-literal 2×32 buffer leak).
EXPECTED_DROP="D 1 D 3 D 2 E 3 D 1 D 2 D 3 D 6 D 5 D 4 E 3 D 5 D 6 D 4 D 8 D 9 D 7 E 3 D 7 D 8 D 9 D 10 D 11 E 2 D 10 D 11 D 13 D 15 D 12 D 14 E 4 D 12 D 15 E 2 D 13 D 14 D 17 D 16 D 18 E 3 D 16 E 2 D 17 D 18 D 19 D 19 D 20 D 20 E 2 D 19 D 20 D 21 D 22 E 2 D 21 D 22 mapped END"
OUT=$("$DOO" run test_array_drop.doo 2>/dev/null | norm)
if [ "$OUT" = "$EXPECTED_DROP" ]; then
    ok "test_array_drop.doo (exact sequence)"
else
    bad "test_array_drop.doo"
    say "    got:      $OUT"
    say "    expected: $EXPECTED_DROP"
fi

say "== allocation counts (growth buffers only) =="
build_and_run() { # file -> output in $OUT
    if "$DOO" build "$1" >/dev/null 2>&1 && [ -x ./output ]; then
        OUT=$(./output 2>/dev/null | norm)
        rm -f ./output
        return 0
    fi
    rm -f ./output
    return 1
}
if build_and_run alloc_len.doo && [ "$OUT" = "499500 500" ]; then
    ok "alloc_len.doo (values)"
else
    bad "alloc_len.doo"
    say "    got: $OUT"
fi
if build_and_run alloc_wc.doo && [ "$OUT" = "100 100" ]; then
    ok "alloc_wc.doo (with_capacity: one buffer, no growth on push)"
else
    bad "alloc_wc.doo"
    say "    got: $OUT"
fi

say "== runtime panics (abort with message) =="
check_panic panic_index_oob.doo         "index out of bounds: the len is 3 but the index is 5"
check_panic panic_slice_range.doo       "slice index starts at 3 but ends at 1"
check_panic panic_capacity_negative.doo "capacity overflow"
check_panic panic_capacity_overflow.doo "capacity overflow"
check_panic panic_self_extend.doo       "cannot extend an array with itself"

say "== compile-fail (Copy rules) =="
check_fail fail_repeat_str.doo       "TYPE MISMATCH"
check_fail fail_repeat_noncopy.doo   "TYPE MISMATCH"

say "== benchmark programs (values must match Rust) =="
if OUT=$("$DOO" run bench_array.doo 2>/dev/null | norm) && [ "$OUT" = "1000000 499999500000 1999998 999999" ]; then
    ok "bench_array.doo (values match Rust)"
else
    bad "bench_array.doo"
    say "    got: $OUT"
fi
if [ "${1:-}" = "--bench" ] || [ "${1:-}" = "bench" ]; then
    # Median of 5: single runs jitter with scheduler noise.
    rustc -O -o bench_rust/bench_rust bench_rust/bench_array.rs 2>/dev/null || bad "bench_rust (build)"
    for b in push iter map clone; do
        "$DOO" build "bench_$b.doo" >/dev/null 2>&1 || { bad "bench_$b.doo (build)"; continue; }
        mv output ".bench_doo_$b"
        D=""; R=""
        for rep in 1 2 3 4 5; do
            S=$(date +%s%N); ./.bench_doo_$b >/dev/null 2>&1; E=$(date +%s%N); D="$D $(( (E - S) / 1000000 ))"
            S=$(date +%s%N); ./bench_rust/bench_rust "$b" >/dev/null 2>&1; E=$(date +%s%N); R="$R $(( (E - S) / 1000000 ))"
        done
        rm -f ".bench_doo_$b"
        DM=$(echo $D | tr ' ' '\n' | sort -n | sed -n 3p); RM=$(echo $R | tr ' ' '\n' | sort -n | sed -n 3p)
        say "  $b: doo ${DM}ms  rust ${RM}ms  ratio $(awk "BEGIN{ if ($RM > 0) printf \"%.2f\", $DM / $RM; else print \"n/a\" }")x"
    done
else
    say "  (run with --bench for the timing comparison against Rust)"
fi

summary
