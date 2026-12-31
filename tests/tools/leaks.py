#!/usr/bin/env python3
"""Parse the LD_PRELOAD tracer log (tests/tools/trace_alloc.c) on stdin.

Prints: total_mallocs=N live=N live_sizes=[..] real_leaks=N real_sizes=[..]

The 1024-byte block is stdio's stdout buffer (allocated on first
printf, freed by exit) — reported but excluded from `real_leaks`.
Optionally --expect-live K asserts the real-leak count (exit 1 on
mismatch) so the test runner can fail on a leak.
"""
import re
import sys


def main():
    expect = None
    args = sys.argv[1:]
    if "--expect-live" in args:
        expect = int(args[args.index("--expect-live") + 1])
    live = {}
    total = 0
    for line in sys.stdin:
        m = re.match(r"\[m (0x[0-9a-f]+|\(nil\)) (\d+)\]", line)
        if m and m.group(1) != "(nil)":
            live[int(m.group(1), 16)] = int(m.group(2))
            total += 1
            continue
        m = re.match(r"\[r (\(nil\)|0x[0-9a-f]+) -> (0x[0-9a-f]+|\(nil\)) (\d+)\]", line)
        if m:
            if m.group(1) != "(nil)":
                live.pop(int(m.group(1), 16), None)
            if m.group(2) != "(nil)":
                live[int(m.group(2), 16)] = int(m.group(3))
            continue
        m = re.match(r"\[f (0x[0-9a-f]+|\(nil\))\]", line)
        if m and m.group(1) != "(nil)":
            live.pop(int(m.group(1), 16), None)
    sizes = sorted(live.values())
    real = [s for s in sizes if s != 1024]
    print(
        f"total_mallocs={total} live={len(sizes)} live_sizes={sizes} "
        f"real_leaks={len(real)} real_sizes={real}"
    )
    if expect is not None and len(real) != expect:
        sys.exit(1)


if __name__ == "__main__":
    main()
