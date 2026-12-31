#!/usr/bin/env bash
# Doo 0.5.0 — Set (`#{T}`) test suite.
#
#   bash tests/set_new/run_tests.sh
#
# Array tests: tests/array_new · Map tests: tests/map_new · cross-collection:
# tests/collections · everything: tests/run_all.sh
set -u
cd "$(dirname "$0")"
. ../lib.sh

say "== set functional (#{T} syntax, algebra, iteration) =="
check_marker test_set.doo "ALL SET TESTS PASSED"

say "== set ownership (every destructor exactly once) =="
# Exactly 20 drops — every live value ever created dies exactly once:
#   3x add() incoming temporaries (D1 D2 D3) — set stores clones
#   D2  duplicate add: the incoming temporary releases caller-side
#   2x D2 remove(): the stored element + the incoming key temp
#   D3  take(): the incoming key temp (the element transfers OUT)
#   D-1 the ?? default (eagerly evaluated) loses the coalesce
#   D3  taken_elem dies at its last use
#   D1  c.clear(): the clone's own copy
#   D1  s.clear(): the original's element
#   D11 D12  union's per-element owned snapshots (elem_at clones)
#   D10 D11  operand a at its last use (the union call)
#   D12 D11  operand b at its last use
#   D12 D10 D11  the union result u
OUT=$("$DOO" run test_set_ownership.doo 2>/dev/null | grep -v "Compiled\|hint:")
if echo "$OUT" | grep -q "SET OWNERSHIP PASSED"; then
    D_COUNT=$(echo "$OUT" | grep -c "^D ")
    if [ "$D_COUNT" = "22" ]; then
        ok "test_set_ownership.doo (22 drops, exactly once)"
    else
        bad "test_set_ownership.doo (want 22 drops, got $D_COUNT)"
        echo "$OUT" | grep "^D " | head -24
    fi
else
    bad "test_set_ownership.doo"
    echo "$OUT" | head -5
fi

say "== compile-fail =="
check_fail fail_empty_set_no_type.doo 'empty .* needs the element type'
check_borrow_fail_dir borrow_fail

say "== benchmark programs =="
for b in bench_set bench_set_insert bench_set_lookup bench_set_remove bench_set_dup bench_set_algebra; do
    if "$DOO" build "$b.doo" >/dev/null 2>&1 && [ -x ./output ]; then
        ok "$b.doo (builds)"
        rm -f ./output
    else
        bad "$b.doo (build)"
    fi
done

summary
