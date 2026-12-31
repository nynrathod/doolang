#!/usr/bin/env bash
# tests/lib.sh — shared harness for every Doo test suite.
#
# A suite runner does:
#   cd "$(dirname "$0")"; . "$(dirname "$0")/../lib.sh"
# and then uses the helpers below. Every check counts exactly once and
# a check that cannot run (missing tool, build failure) is a FAIL, never
# a silent pass.
#
#   ok  LABEL                 record a pass
#   bad LABEL                 record a fail
#   doo_run FILE [grep]       `doo run FILE`; output (minus compiler chatter) in $OUT, rc returned
#   check_marker FILE MARKER  pass when the output contains MARKER
#   check_expect FILE         pass when the output equals the file's `//   ` EXPECT lines exactly
#   check_panic FILE SUBSTR   pass when the program aborts with `panic: …SUBSTR…`
#   check_fail FILE SUBSTR    pass when the program is REJECTED at compile time with SUBSTR
#   check_trace FILE          pass when the allocation tracer reports 0 leaks and no double free
#   summary                   prints `passed: N, failed: M` and exits 1 on any failure
#
# Environment: DOO (compiler command, default `doo` on PATH or the
# repository's target/release/doo), DOO_TRACE (tracer script).

# Locate the repository root (the directory containing tests/).
TESTS_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$TESTS_DIR/.." && pwd)"

# ALWAYS point the compiler at THIS checkout's stdlib, whichever
# binary ends up being used (a repo build, a separate build directory
# on PATH, a wrapper). Without this, a binary built into a separate
# location cannot find the stdlib from the tests' /tmp workdirs.
export DOO_STDLIB_PATH="$REPO_ROOT/library/std"

if [ -z "${DOO:-}" ]; then
    if [ -x "$REPO_ROOT/target/release/doo" ]; then
        # This checkout's own freshly built compiler, when present.
        if [ -n "${LLVM_LIB_DIR:-}" ]; then
            export LD_LIBRARY_PATH="$LLVM_LIB_DIR:${LD_LIBRARY_PATH:-}"
        fi
        DOO="$REPO_ROOT/target/release/doo"
    elif command -v doo >/dev/null 2>&1; then
        # Otherwise whatever `doo` the user has on PATH (e.g. a
        # separate build directory) — it still gets THIS checkout's
        # stdlib through DOO_STDLIB_PATH above.
        DOO=doo
    else
        echo "doo compiler not found: build it (cargo build --release), or set DOO=/path/to/doo" >&2
        exit 2
    fi
fi
export DOO
# If DOO is a path, put its directory first on PATH so any tool that
# shells out to plain `doo` (the tracer) resolves to the same binary —
# without removing or replacing the user's own PATH entries.
case "$DOO" in */*) [ -x "$DOO" ] && export PATH="${DOO%/*}:$PATH" ;; esac
TRACE="${DOO_TRACE:-$TESTS_DIR/tools/doo_trace.sh}"

PASS=0
FAIL=0
say()  { printf '%s\n' "$*"; }
norm() { tr '\n' ' ' < /dev/stdin | sed 's/  */ /g; s/ $//'; }
ok()   { PASS=$((PASS+1)); say "  ok   $1"; }
bad()  { FAIL=$((FAIL+1)); say "  FAIL $1"; }

# `doo run FILE` — output without compiler chatter in $OUT; returns the program's rc.
doo_run() {
    OUT=$("$DOO" run "$1" 2>/dev/null | grep -v "Compiled\|hint:")
    return ${PIPESTATUS[0]}
}

check_marker() { # file, marker
    if doo_run "$1" && echo "$OUT" | grep -q "$2"; then
        ok "$1"
    else
        bad "$1 (missing success marker)"
        say "    got: $(echo "$OUT" | tail -2 | tr '\n' '|')"
    fi
}

check_expect() { # file — exact output comparison against the EXPECT header
    GOT=$("$DOO" run "$1" 2>/dev/null | grep -v "Compiled\|hint:")
    WANT=$(grep "^//   " "$1" | sed 's/^\/\/   //')
    if [ "$GOT" = "$WANT" ]; then
        ok "$1 (exact output)"
    else
        bad "$1"
        say "    got:  $(echo "$GOT" | head -2 | tr '\n' '|')"
        say "    want: $(echo "$WANT" | head -2 | tr '\n' '|')"
    fi
}

check_panic() { # file, expected-message-substring
    # The program aborts on purpose: keep the kernel from writing a core
    # dump into the test directory (ulimit applies to this run only).
    MSG=$( (ulimit -c 0; "$DOO" run "$1" 2>&1) | grep "^panic:" | head -1)
    if echo "$MSG" | grep -q "$2"; then
        ok "$1"
    elif [ -n "$MSG" ]; then
        bad "$1 (wrong message: $MSG)"
    else
        bad "$1 (did not abort)"
    fi
}

check_fail() { # file, expected-error-substring — must be rejected at compile time
    if ERR=$("$DOO" run "$1" 2>&1); then
        bad "$1 (compiled but must be rejected)"
    elif echo "$ERR" | grep -q "$2"; then
        ok "$1"
    else
        bad "$1 (wrong diagnostic)"
        say "    got: $(echo "$ERR" | grep -v "hint:" | head -2 | tail -1)"
    fi
}

check_trace() { # file — allocation tracer: 0 leaks, no double free
    if ! command -v cc >/dev/null 2>&1; then
        bad "$1 (allocation trace: no cc for the tracer)"
        return
    fi
    FULL=$(bash "$TRACE" "$1" 2>&1)
    TR=$(echo "$FULL" | grep "TRACE" | tail -1)
    if [ -n "$TR" ] && echo "$TR" | grep -q "real_leaks=0" && echo "$TR" | grep -q "dfree=ok"; then
        ok "$1 (allocation trace: 0 leaks, no double free)"
    else
        bad "$1 (allocation trace)"
        # Show why: the trace line, or the tracer's own failure output.
        if [ -n "$TR" ]; then say "    $TR"; else echo "$FULL" | grep -v "hint:" | tail -6 | sed 's/^/    /'; fi
    fi
}

# Every `borrow_fail/*.doo` must be rejected at compile time with one
# of the borrowing diagnostics.
check_borrow_fail_dir() { # dir
    for f in "$1"/*.doo; do
        ERR=$(cd "$(dirname "$f")" && "$DOO" build "$(basename "$f")" 2>&1)
        if echo "$ERR" | grep -q "BORROW\|borrowed view\|USE AFTER MOVE\|Eq+Hash" && ! echo "$ERR" | grep -q "Compiled in"; then
            ok "$f (rejected: $(echo "$ERR" | grep -o "BORROW[A-Z ]*\|USE AFTER MOVE" | head -1))"
        else
            bad "$f (compiled — a borrowing violation was accepted)"
        fi
    done
}

summary() {
    say ""
    say "passed: $PASS, failed: $FAIL"
    [ "$FAIL" -eq 0 ]
}
