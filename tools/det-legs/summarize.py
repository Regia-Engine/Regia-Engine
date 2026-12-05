#!/usr/bin/env python3
"""Summarize determinism legs (tools/det-legs, ADR-10568).

usage: summarize.py [--md out.md] <leg-dir>...

Each <leg-dir> holds the logs of one leg (legs.sh native writes <suite>.log; run-stage.sh writes
logs/<mode>.log); the leg name is the directory name. Prints:
  1. every golden report line (`regia-det-golden {json}`) as scenario x leg: first 8 hex digits and the status,
     with `=` when the hash equals the x86_64-linux reference (a leg's report, else the committed golden's line);
  2. per leg: passed / failed / ignored test counts and every failed test by name.
Exit 1 when a clean golden differs between legs or any leg failed a test, so a pass can gate on it.
"""
import json
import os
import re
import sys

PREFIX = "regia-det-golden "
RESULT = re.compile(r"^test (\S+) \.\.\. (ok|FAILED|ignored)")
# The executable a result belongs to: cargo's "Running ... (deps/<exe>)" or run-stage.sh's binary marker.
BINARY = re.compile(r"^\s*(?:Running .*\((?:.*[/\\])?([^/\\)]+)\)|=== regia-leg-binary (\S+))")
PLANTS = {"planted_simd_vec3a"}


def logs_of(d):
    if os.path.isfile(d):
        return [d]
    out = []
    for root, _, files in os.walk(d):
        out += [os.path.join(root, f) for f in files if f.endswith(".log")]
    return sorted(out)


def read_leg(d):
    goldens, tests = {}, {}
    for path in logs_of(d):
        exe = os.path.basename(path)
        for line in open(path, encoding="utf-8", errors="replace"):
            line = line.rstrip("\n")
            b = BINARY.match(line)
            if b:
                exe = re.sub(r"-[0-9a-f]{16}(\.exe)?$", "", b.group(1) or b.group(2))
                continue
            i = line.find(PREFIX)
            if i >= 0:
                try:
                    r = json.loads(line[i + len(PREFIX):])
                except ValueError:
                    continue
                goldens[r.get("scenario", "?")] = r
                continue
            m = RESULT.match(line)
            if m:
                tests[f"{exe}::{m.group(1)}"] = m.group(2)
    return goldens, tests


def committed_refs():
    """Scenario -> reference hash from the committed goldens of every suite (tools/det-legs/suites.txt)."""
    here = os.path.dirname(os.path.abspath(__file__))
    repo = os.path.normpath(os.path.join(here, "..", ".."))
    out = {}
    for line in open(os.path.join(here, "suites.txt"), encoding="utf-8"):
        if line.startswith("#") or line.count("|") < 4:
            continue
        gdir = line.split("|")[2].strip()
        d = os.path.join(repo, gdir)
        if gdir == "-" or not os.path.isdir(d):
            continue
        for f in os.listdir(d):
            if not f.endswith(".detgold"):
                continue
            text = open(os.path.join(d, f), encoding="utf-8").read().splitlines()
            kv = dict(l.split("=", 1) for l in text if "=" in l and not l.startswith("#"))
            name, target = kv.get("scenario"), kv.get("trace_target", "x86_64-linux")
            if name and f"hash.{target}" in kv:
                out[name] = kv[f"hash.{target}"]
    return out


def main(argv):
    md = None
    if argv[:1] == ["--md"]:
        md, argv = argv[1], argv[2:]
    legs = [(os.path.basename(os.path.normpath(d)), *read_leg(d)) for d in argv]
    # The reference: an x86_64-linux leg's report, else the committed golden's reference line.
    ref = {}
    for _, g, _ in legs:
        for s, r in g.items():
            if r.get("target") == "x86_64-linux":
                ref.setdefault(s, r.get("hash"))
    for s, h in committed_refs().items():
        ref.setdefault(s, h)
    scen = sorted({s for _, g, _ in legs for s in g})
    out = []
    out.append("| golden | " + " | ".join(f"{n} ({next(iter(g.values()), {}).get('target', '-')})" for n, g, _ in legs) + " |")
    out.append("|---" * (len(legs) + 1) + "|")
    bad = 0
    for s in scen:
        cells, hashes = [], set()
        for _, g, _ in legs:
            r = g.get(s)
            if r is None:
                cells.append("-")
                continue
            h = r.get("hash", "")
            hashes.add(h)
            eq = "= " if ref.get(s) == h else ""
            tick = r.get("first_diverging_tick")
            cells.append(f"{eq}{h[:8]} {r.get('status')}" + (f" @{tick}" if tick is not None else ""))
        if s not in PLANTS and len(hashes) > 1:
            bad += 1
            cells.append("**DIFFERS**")
        out.append(f"| {s} | " + " | ".join(cells) + " |")
    out.append("")
    out.append("| leg | passed | failed | ignored |")
    out.append("|---|---|---|---|")
    for n, _, t in legs:
        v = list(t.values())
        out.append(f"| {n} | {v.count('ok')} | {v.count('FAILED')} | {v.count('ignored')} |")
    for n, _, t in legs:
        failed = sorted(k for k, v in t.items() if v == "FAILED")
        if failed:
            bad += 1
            out.append(f"\nFailed on {n}: " + ", ".join(f"`{f}`" for f in failed))
    text = "\n".join(out) + "\n"
    print(text, end="")
    if md:
        with open(md, "w", encoding="utf-8") as f:
            f.write(text)
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
