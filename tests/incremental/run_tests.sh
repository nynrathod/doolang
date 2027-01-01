#!/usr/bin/env bash
# tests/incremental/run_tests.sh — cache invalidation, end to end.
#
# The incremental cache must NEVER serve a stale binary: a repeated
# build may be cached, but ANY change to the inputs — an edited source,
# an edited dependency, a DELETED source — must rebuild (or fail
# loudly), never re-run the old code.
#
#   bash tests/incremental/run_tests.sh
set -u
cd "$(dirname "$0")"
. ../lib.sh

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

cat > "$WORK/helper.doo" <<'EOF'
pub fn value() -> Int {
    return 41
}
EOF

cat > "$WORK/main.doo" <<'EOF'
use helper

fn main() -> Int {
    print("value ", value())
    return 0
}
EOF

cd "$WORK"
run_cached() {  # $1: expected value in the output
    rm -f out.txt
    if ! ("$DOO" run main.doo > out.txt 2>err.txt); then
        return 1
    fi
    grep -q "value  *$1" out.txt
}

# 1. Repeated build: first run compiles, second serves the cache —
#    and BOTH produce the same (correct) output.
run_cached 41 || { bad "repeat build: first run wrong"; exit 1; }
run_cached 41 || { bad "repeat build: cached run wrong"; exit 1; }
ok "repeated build serves the same output"

# 2. Edited entry file: the new code must run (no stale binary).
sed -i 's/value())/value() + 1)/' main.doo
run_cached 42 && ok "edited entry file rebuilds" || bad "edited entry file ran stale code"

# 3. Edited DEPENDENCY (helper.doo, not the entry): the change must
#    invalidate the cached executable. NOTE: the entry's `+ 1` from
#    step 2 persists, so helper 43 must print 44.
sed -i 's/41/43/' helper.doo
run_cached 44 && ok "edited dependency rebuilds" || bad "edited dependency ran stale code"

# 4. DELETED dependency: the import cannot resolve — the build must
#    fail, never run the stale cached binary.
rm helper.doo
rm -f out.txt
if "$DOO" run main.doo > out.txt 2>err.txt; then
    if grep -q "value" out.txt; then
        bad "deleted dependency ran the stale cached binary"
    else
        bad "deleted dependency: build succeeded unexpectedly (no output)"
    fi
else
    ok "deleted dependency fails the build (no stale binary)"
fi

# 5. Restored dependency: builds and runs again. The entry's `+ 1`
#    still applies, so helper 50 must print 51.
cat > "$WORK/helper.doo" <<'EOF'
pub fn value() -> Int {
    return 50
}
EOF
run_cached 51 && ok "restored dependency rebuilds" || bad "restored dependency wrong output"

summary
