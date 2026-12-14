#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""One summary line per owed-run artifact for deck-v08.sh (stdlib only, runs on the Deck).

deck_v08_summ.py broadphase LOG   -> "p50 <ms> p99 <ms>" of the query_index pass (the KI-PL-005 index total)
deck_v08_summ.py tunnels REPORT   -> "<view> gpu <ms> masked <json> | <view> ... | ratio <r>"
Prints nothing (exit 1) when the artifact is missing or has no such row; it never judges a number.
"""
import json
import sys


def broadphase(path):
    with open(path) as f:
        for line in f:
            line = line.strip()
            if line.startswith("{") and '"query_index"' in line:
                row = json.loads(line)
                return "p50 %.6f p99 %.6f" % (row["p50_ms"], row["p99_ms"])
    return None


def tunnels(path):
    with open(path) as f:
        report = json.load(f)

    def view(v):
        masked = json.dumps(v.get("masked_occlusion"), separators=(",", ":"))
        return "%s gpu %.2f masked %s" % (v["view"], v["gpu_frame_ms_p50"], masked)

    return "%s | %s | ratio %.3f" % (
        view(report["tube"]),
        view(report["outdoor"]),
        report["interior_over_outdoor"],
    )


def main():
    kind, path = sys.argv[1], sys.argv[2]
    try:
        line = {"broadphase": broadphase, "tunnels": tunnels}[kind](path)
    except (OSError, KeyError, ValueError, TypeError):
        line = None
    if line is None:
        return 1
    print(line)
    return 0


if __name__ == "__main__":
    sys.exit(main())
