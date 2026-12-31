#!/usr/bin/env bash
# Doo 0.5.0 — language rules suite: visibility (`pub`, `#field`), imports
# (`use`, legacy `import`, missing/duplicate), the `::` namespace separator,
# annotations, `while`, semicolons and the naming policy.
#
#   bash tests/lang/run_tests.sh
#
# Positive programs carry their exact expected output in an EXPECT header;
# every fail_*.doo must be REJECTED at compile time with the diagnostic
# named in its REJECT header (a program that compiles is a FAIL).
set -u
cd "$(dirname "$0")"
. ../lib.sh
export DOO_NAMING_CHECK=1   # every program here must also follow the naming policy

say "== visibility, namespace, imports, while, semicolons, annotations (exact output) =="
check_expect test_visibility.doo
check_expect test_namespace.doo
check_expect test_use_forms.doo
check_expect test_while_loop.doo
check_expect test_semicolons.doo
check_expect test_annotations.doo
check_expect test_str.doo
check_expect test_math.doo
check_expect test_conditional_move.doo

say "== private access inside the declaring module =="
# helpers.doo's public functions call its private ones; their results
# prove the private items are reachable where they are declared.
if doo_run test_visibility.doo && echo "$OUT" | grep -q "via private  13"; then
    ok "helpers.doo (private items usable inside their module)"
else
    bad "helpers.doo (private items usable inside their module)"
fi

say "== must be rejected (expected diagnostic in each REJECT header) =="
for f in fail_*.doo; do
    want=$(grep -m1 "^// REJECT:" "$f" | sed 's/^\/\/ REJECT: //; s/ (.*//')
    if [ "$f" = "fail_naming.doo" ]; then
        ERR=$("$DOO" check --naming "$f" 2>&1)
    else
        ERR=$("$DOO" run "$f" 2>&1)
    fi
    if echo "$ERR" | grep -q -- "$want"; then
        ok "$f (rejected: $want)"
    elif echo "$ERR" | grep -q "Compiled in\|Build successful"; then
        bad "$f (compiled — must be rejected with: $want)"
    else
        bad "$f (wrong diagnostic; wanted: $want)"
        say "    got: $(echo "$ERR" | grep -v "hint:" | head -3 | tail -1 | cut -c1-120)"
    fi
done

summary
