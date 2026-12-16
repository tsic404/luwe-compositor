#!/usr/bin/env python3
"""Gate unit-test line coverage of production sources from an LCOV report.

Usage: check-production-coverage.py <lcov.info> <threshold-percent>

The report comes from `cargo llvm-cov --lib --bins --workspace`, so only unit
tests in library and binary targets contribute hits. Files are counted when
they are production sources (`crates/*/src/**`) and are not unit-test modules
(`*_tests.rs`). The raw LCOV report is kept as the CI artifact so the
numerator, denominator and exclusion list stay auditable.
"""

import os
import sys
from collections import defaultdict


def main(argv):
    if len(argv) != 3:
        print("usage: check-production-coverage.py <lcov.info> <threshold>", file=sys.stderr)
        return 2
    lcov_path = argv[1]
    threshold = float(argv[2])

    per_file = defaultdict(lambda: [0, 0])
    current = None
    with open(lcov_path, "r", encoding="utf-8") as report:
        for raw in report:
            line = raw.rstrip("\n")
            if line.startswith("SF:"):
                current = line[3:]
            elif line.startswith("LH:") and current:
                per_file[current][0] += int(line[3:])
            elif line.startswith("LF:") and current:
                per_file[current][1] += int(line[3:])

    production = []
    for path, (hit, found) in sorted(per_file.items()):
        normalized = os.path.normpath(path)
        parts = normalized.split(os.sep)
        if "src" not in parts:
            continue
        if os.path.basename(normalized).endswith("_tests.rs"):
            continue
        production.append((normalized, hit, found))

    if not production:
        print("FAIL: no production source files found in the LCOV report", file=sys.stderr)
        return 1

    total_hit = sum(hit for _, hit, _ in production)
    total_found = sum(found for _, _, found in production)
    percent = (100.0 * total_hit / total_found) if total_found else 0.0

    for path, hit, found in production:
        share = (100.0 * hit / found) if found else 0.0
        print(f"{hit:5d}/{found:<5d} {share:6.2f}%  {path}")
    print(
        f"production unit-test coverage: {total_hit}/{total_found} lines "
        f"= {percent:.2f}% (threshold {threshold:.2f}%)"
    )
    if percent < threshold:
        print("FAIL: production unit-test coverage is below the threshold", file=sys.stderr)
        return 1
    print("PASS: production unit-test coverage meets the threshold")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
