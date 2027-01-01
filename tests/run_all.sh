#!/usr/bin/env bash
# Run every Doo test suite: tests/array_new, tests/map_new, tests/set_new,
# the cross-collection suite tests/collections and the language-rules
# suite tests/lang.
#
#   bash tests/run_all.sh            # all suites
#   bash tests/array_new/run_tests.sh --bench   # timing comparison (Array)
#   bash tests/bench_compare.sh      # timing gate, every Array/Map/Set benchmark vs Rust
set -u
cd "$(dirname "$0")"
ROOT=0
for suite in array_new map_new set_new collections lang incremental; do
    echo "================================================================"
    echo "== tests/$suite"
    bash "$suite/run_tests.sh" "$@"
    rc=$?
    [ $rc -ne 0 ] && ROOT=1
done
exit $ROOT
