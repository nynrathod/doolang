#!/usr/bin/env bash
# tests/verify_all.sh — the ONE command that verifies everything.
#
#   bash tests/verify_all.sh               # build + all suites
#   SKIP_BENCH=1 bash tests/verify_all.sh  # skip the timing gate
#
# What it does, in order:
#   1. builds this checkout's compiler   (cargo build --release)
#   2. builds the FFI static libraries   (the benchmarks link these)
#   3. runs the complete Doo test suite   (exact outputs, allocation
#      traces, compile-fail, benchmarks — tests/run_all.sh)
#   4. runs the Rust workspace tests      (cargo test --release)
#   5. runs the Doo-vs-Rust perf gate     (tests/bench_compare.sh)
#
# Everything runs against THIS checkout's target/release/doo — never
# whatever `doo` happens to be first on PATH. If your shell needs
# LLVM_SYS_221_PREFIX / LLVM_LIB_DIR to build, they are passed
# through from your environment untouched.
set -u
cd "$(dirname "$0")/.." || exit 2
ROOT="$(pwd)"

say() { printf '\n================ %s ================\n' "$1"; }

say "1/5 build the compiler (cargo build --release)"
if ! cargo build --release; then
    echo "COMPILER BUILD FAILED — fix the errors above, then re-run."
    exit 1
fi
# The binary is wherever CARGO puts it — the target directory can be
# customized (CARGO_TARGET_DIR env var or .cargo/config.toml, e.g. a
# separate build directory on the fast Linux filesystem while the
# repo sits on /mnt/…), and a configured build triple nests one level
# deeper (<target>/<triple>/release). Ask cargo itself where output
# goes; never assume ./target/release.
TARGET_DIR="$(cargo metadata --format-version 1 --no-deps 2>/dev/null | python3 -I -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])' 2>/dev/null || true)"
[ -n "$TARGET_DIR" ] || TARGET_DIR="$ROOT/target"
DOO="$TARGET_DIR/release/doo"
if [ ! -x "$DOO" ]; then
    for cand in "$TARGET_DIR"/*/release/doo; do
        [ -x "$cand" ] && DOO="$cand" && break
    done
fi
[ -x "$DOO" ] || { echo "compiler binary not found under $TARGET_DIR (release/doo, */release/doo)"; exit 1; }
echo "compiler: $DOO"

say "2/5 build the FFI static libraries"
if cargo build -p doo_ffi_core -p doo_ffi_json -p doo_ffi_runtime --release; then
    echo "FFI libs ok"
else
    echo "WARNING: FFI libs failed to build — FFI-dependent tests will fail"
fi

say "3/5 Doo test suite (tests/run_all.sh)"
export DOO="$DOO"
export DOO_STDLIB_PATH="$ROOT/library/std"
export DOO_TRACE="$ROOT/tests/tools/doo_trace.sh"
# The tracer shells out to plain `doo` — make it resolve to the binary
# built above (wherever cargo put it), not a stale install.
export PATH="${DOO%/*}:$PATH"
bash tests/run_all.sh
DOO_RC=$?

say "4/5 Rust workspace tests (cargo test --release)"
RUST_LOG_T=$(mktemp)
cargo test --workspace --release >"$RUST_LOG_T" 2>&1
RUST_RC=$?
grep -E "^test result" "$RUST_LOG_T" | awk -F'[ ;]' '{p+=$4; f+=$7} END {printf "rust tests — passed: %d, failed: %d\n", p, f}'
rm -f "$RUST_LOG_T"

say "5/5 performance gate (Doo vs Rust, ratio <= 1.05)"
if [ "${SKIP_BENCH:-0}" = "1" ]; then
    echo "skipped (SKIP_BENCH=1)"
    BENCH_RC=0
else
    bash tests/bench_compare.sh
    BENCH_RC=$?
fi

say "summary"
echo "doo suite:    $([ "$DOO_RC" -eq 0 ] && echo PASS || echo "FAIL ($DOO_RC)")"
echo "rust tests:    $([ "$RUST_RC" -eq 0 ] && echo PASS || echo "FAIL ($RUST_RC)")"
echo "bench gate:    informational (see the gate line above)"
if [ "$DOO_RC" -eq 0 ] && [ "$RUST_RC" -eq 0 ]; then
    echo "ALL SUITES GREEN"
    exit 0
fi
echo "SOME FAILURES — see above"
exit 1
