#!/usr/bin/env bash
# doo_trace.sh FILE.doo [--expect-live N]
# Compile a Doo program with the current compiler and run it under the
# allocation tracer (leak report) and the double-free detector.
# Prints: the program's stdout, then `TRACE rc=N LEAKS=<line> DFREE=<ok|FAIL>`.
set -u
SCRIPTS="$(cd "$(dirname "$0")" && pwd)"
# Always compile with THIS checkout's freshly built compiler. A stale
# `doo` install first on PATH silently traced the wrong binary: from
# this script's /tmp workdir it could not even find the std library
# (E0903) and rejected programs the current compiler accepts.
REPO_ROOT="$(cd "$SCRIPTS/../.." && pwd)"
# ALWAYS point the compiler at THIS checkout's stdlib, whichever binary
# runs (repo build, separate build dir on PATH, wrapper). The build
# happens in a /tmp workdir, so cwd-based discovery cannot work, and an
# old stdlib sitting next to a separately-installed binary produced
# wrong diagnostics (E0100 expected Array, found [[Int]]).
export DOO_STDLIB_PATH="$REPO_ROOT/library/std"
if [ -n "${DOO:-}" ] && [ -x "${DOO}" ]; then
  DOO_BIN="$DOO"
elif [ -x "$REPO_ROOT/target/release/doo" ]; then
  DOO_BIN="$REPO_ROOT/target/release/doo"
elif command -v doo >/dev/null 2>&1; then
  DOO_BIN=doo
else
  echo "doo compiler not found: build it with 'cargo build --release' (or set DOO=/path/to/doo)" >&2
  exit 2
fi
LIB=/tmp/doo_trace_lib
mkdir -p "$LIB"
if [ ! -x "$LIB/ptr5.so" ]; then
  cc -O2 -fPIC -shared -o "$LIB/ptr5.so" "$SCRIPTS/trace_alloc.c" -ldl || { echo "cc failed"; exit 2; }
fi
if [ ! -x "$LIB/ptr8.so" ]; then
  cc -O2 -fPIC -shared -DDOUBLE_FREE_CHECK -o "$LIB/ptr8.so" "$SCRIPTS/trace_alloc.c" -ldl || { echo "cc failed"; exit 2; }
fi
WORK=$(mktemp -d /tmp/doo_trace.XXXXXX)
cp "$1" "$WORK/prog.doo"
SRC_DIR=$(cd "$(dirname "$1")" && pwd)
# Tests may include sibling files; copy the whole directory's .doo sources.
cp "$SRC_DIR"/*.doo "$WORK/" 2>/dev/null
cd "$WORK" || exit 2
if ! "$DOO_BIN" build -O1 prog.doo > build.log 2>&1; then
  echo "BUILD FAILED:"; grep -v "hint:" build.log | tail -15; rm -rf "$WORK"; exit 2
fi
./output > out.txt 2> err.txt; RC=$?
cat out.txt
if [ -s err.txt ]; then echo "--- stderr:"; head -20 err.txt; fi
LD_PRELOAD="$LIB/ptr5.so" ./output > /dev/null 2> trace.txt
LEAKS=$(python3 -I "$SCRIPTS/leaks.py" < trace.txt)
EXP=""
if [ "${2:-}" = "--expect-live" ]; then EXP=" $2 $3"; fi
python3 -I "$SCRIPTS/leaks.py" $EXP < trace.txt > /dev/null 2>&1; LRC=$?
LD_PRELOAD="$LIB/ptr8.so" ./output > /dev/null 2> df.txt; DRC=$?
if [ $DRC -eq 99 ] || grep -q "free()" df.txt; then DF="FAIL: $(head -c 120 df.txt | tr '\n' ' ')"; else DF="ok"; fi
echo "TRACE rc=$RC leakcheck=$([ $LRC -eq 0 ] && echo ok || echo FAIL) dfree=$DF $LEAKS"
rm -rf "$WORK"
