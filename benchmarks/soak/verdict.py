#!/usr/bin/env python3
"""Decide whether a soak run passed.

Usage: verdict.py samples.csv server.log
"""

import csv
import statistics
import sys


def verdict(rows, log):
    """Reasons the run failed; empty when it passed.

    `rows` are (seconds, rss_kb, fds, {kind: (ok, failed)}), with the request
    counts cumulative. Each kind of load is judged alone, so a busy one cannot
    hide another that never works.
    """
    reasons = []
    if "panicked" in log:
        reasons.append("the server log holds a panic")

    # The first hour, or a tenth of a run under two hours, is warm-up.
    end = rows[-1][0] if rows else 0
    warm_up = 3600 if end >= 7200 else end / 10
    settled = [row for row in rows if row[0] > warm_up]
    quarter = len(settled) // 4
    if quarter == 0:
        return reasons + ["the run is too short to judge"]

    early, late = settled[quarter : 2 * quarter], settled[-quarter:]

    # Median on both sides: allocator noise moves a peak, a leak moves the median.
    base = statistics.median(row[1] for row in early)
    now = statistics.median(row[1] for row in late)
    if now > 1.10 * base:
        reasons.append(f"memory grew: {now:.0f} KiB late against {base:.0f} KiB early")

    base = statistics.median(row[2] for row in early)
    peak = max(row[2] for row in late)
    if peak > base + 10:
        reasons.append(f"descriptors grew: {peak} late against {base:.0f} early")

    for kind, (ok, failed) in rows[-1][3].items():
        for before, after in zip(rows, rows[1:]):
            if after[3][kind][0] <= before[3][kind][0]:
                reasons.append(
                    f"{kind}: no successful request between {before[0]}s and {after[0]}s"
                )
                break
        if failed > 0.01 * (ok + failed):
            reasons.append(f"{kind}: {failed} of {ok + failed} requests failed")
    return reasons


def parse(lines):
    """Rows for `verdict` from the lines of samples.csv."""
    return [
        (
            int(row["seconds"]),
            int(row["rss_kb"]),
            int(row["fds"]),
            {
                name[: -len("_ok")]: (int(row[name]), int(row[name[: -len("_ok")] + "_failed"]))
                for name in row
                if name.endswith("_ok")
            },
        )
        for row in csv.DictReader(lines)
    ]


def main(samples, log):
    with open(samples, newline="", encoding="utf-8") as file:
        rows = parse(file)
    with open(log, encoding="utf-8", errors="replace") as file:
        reasons = verdict(rows, file.read())
    for reason in reasons:
        print(f"FAIL: {reason}")
    print(f"{len(rows)} samples: {'failed' if reasons else 'passed'}")
    return 1 if reasons else 0


if __name__ == "__main__":
    sys.exit(main(*sys.argv[1:3]))
