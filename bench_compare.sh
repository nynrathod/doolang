#!/usr/bin/env bash
# bench_compare.sh — §9 performance gate: Doo vs Rust, per core op.
#   release builds (doo -O3, rustc -O), 2 warm-up runs, 15 timed runs
#   each, MEDIAN reported; ratio = doo/rust; PASS when ratio <= 1.05.
# Prints a table and writes the raw per-run numbers to bench_raw.txt.
set -u
cd "$(dirname "$0")/../work/doo/tests/array_new" || exit 2
source ~/.cargo/env 2>/dev/null
REPS=${REPS:-15}
BENCHES=${BENCHES:-"push iter map clone map_insert map_lookup map_remove map_strkeys map_iter map_clone set set_insert set_lookup set_remove set_dup set_algebra map_userkeys map_presized map_heapvals map_collide"}

rustc -O -o bench_rust/bench_rust bench_rust/bench_array.rs 2>/dev/null || { echo "rust bench build failed"; exit 2; }
: > bench_raw.txt
printf "%-14s %8s %8s %7s  %s\n" bench doo_ms rust_ms ratio verdict
for b in $BENCHES; do
    doo build "bench_$b.doo" >/dev/null 2>&1 || { printf "%-14s BUILD FAILED\n" "$b"; continue; }
    mv output ".bench_doo_$b"
    ./".bench_doo_$b" >/dev/null 2>&1; ./".bench_doo_$b" >/dev/null 2>&1      # warm-up
    ./bench_rust/bench_rust "$b" >/dev/null 2>&1; ./bench_rust/bench_rust "$b" >/dev/null 2>&1
    D=""; R=""
    for rep in $(seq 1 $REPS); do
        S=$(date +%s%N); ./.bench_doo_$b >/dev/null 2>&1; E=$(date +%s%N); D="$D $(( (E - S) / 1000000 ))"
        S=$(date +%s%N); ./bench_rust/bench_rust "$b" >/dev/null 2>&1; E=$(date +%s%N); R="$R $(( (E - S) / 1000000 ))"
    done
    rm -f ".bench_doo_$b"
    DM=$(echo $D | tr ' ' '\n' | sort -n | sed -n $(( REPS / 2 + 1 ))p)
    RM=$(echo $R | tr ' ' '\n' | sort -n | sed -n $(( REPS / 2 + 1 ))p)
    RATIO=$(awk "BEGIN{ if ($RM > 0) printf \"%.3f\", $DM / $RM; else print \"n/a\" }")
    VERDICT=$(awk "BEGIN{ if ($RM > 0 && $DM / $RM <= 1.05) print \"PASS\"; else if ($RM > 0) print \"FAIL\"; else print \"n/a\" }")
    printf "%-14s %8s %8s %7s  %s\n" "$b" "$DM" "$RM" "$RATIO" "$VERDICT"
    echo "$b doo_runs:$D rust_runs:$R medians:$DM/$RM ratio:$RATIO $VERDICT" >> bench_raw.txt
done
