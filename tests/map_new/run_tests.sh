#!/usr/bin/env bash
# Doo 0.5.0 — Map (`{K, V}`) test suite.
#
#   bash tests/map_new/run_tests.sh
#
# Array tests: tests/array_new · Set tests: tests/set_new · cross-collection:
# tests/collections · everything: tests/run_all.sh
set -u
cd "$(dirname "$0")"
. ../lib.sh

say "== map functional =="
check_marker test_map.doo "ALL MAP TESTS PASSED"

# The types/iteration/drop suites carry their exact expected output in
# the EXPECT header comments — compared against the file itself.
check_expect test_map_types.doo
check_expect test_map_iter.doo
check_expect test_map_drop.doo
check_marker test_map_tombstones.doo "ALL TOMBSTONE TESTS PASSED"

say "== allocation counts (LD_PRELOAD malloc counter) =="
# Build the counting shim once (needs cc; a FAIL, never a silent skip).
if [ ! -x ./libmalloccount.so ] && command -v cc >/dev/null 2>&1; then
    cc -O2 -fPIC -shared -o libmalloccount.so alloc_map.c -ldl 2>/dev/null
fi
if [ -x ./libmalloccount.so ]; then
    if "$DOO" build alloc_map.doo >/dev/null 2>&1 && [ -x ./output ]; then
        MC=$(LD_PRELOAD=./libmalloccount.so ./output 2>&1 | grep -o 'MALLOC_COUNT=[0-9]*' | cut -d= -f2)
        if [ -n "$MC" ] && [ "$MC" -le 15 ]; then
            ok "alloc_map.doo (${MC} allocations for 3500 pre-sized ops — no per-op allocation)"
        elif [ -n "$MC" ]; then
            bad "alloc_map.doo (${MC} allocations — per-op allocation regression)"
        else
            bad "alloc_map.doo (counter produced no report)"
        fi
        rm -f ./output
    else
        bad "alloc_map.doo (build)"
    fi
else
    bad "alloc_map.doo (no cc for the malloc-count shim)"
fi

say "== runtime panics (abort with message) =="
check_panic panic_map_missing_key.doo "map: key not found"
check_panic panic_map_capacity.doo   "capacity overflow"
check_panic panic_map_nan_key.doo    "NaN keys are not supported"

say "== compile-fail (key protocol, empty literals) =="
check_fail fail_map_key_no_protocol.doo "Eq+Hash requirements"
check_fail fail_map_key_no_eq.doo        "Eq+Hash requirements"
check_fail fail_empty_map_no_type.doo    'empty .* needs the key and value types'

say "== benchmark programs (values must match Rust) =="
if OUT=$("$DOO" run ../array_new/bench_map.doo 2>/dev/null | norm) && [ "$OUT" = "3999997 1499997500000 1499998500000 3999997 3499997 199999 ALL MAP BENCH DONE" ]; then
    ok "bench_map.doo (values match Rust)"
else
    bad "bench_map.doo"
    say "    got: $OUT"
fi
for b in bench_map_insert bench_map_lookup bench_map_remove bench_map_strkeys bench_map_iter bench_map_clone bench_map_userkeys bench_map_presized bench_map_heapvals bench_map_collide; do
    if "$DOO" build "$b.doo" >/dev/null 2>&1 && [ -x ./output ]; then
        ok "$b.doo (builds)"
        rm -f ./output
    else
        bad "$b.doo (build)"
    fi
done

summary
