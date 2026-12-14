#!/usr/bin/env python3
"""Summarize determinism legs (tools/det-legs, ADR-10568).

usage: summarize.py [--md out.md] [--suites suites.txt] [--suite name]... <leg-dir>...

Each <leg-dir> holds the logs of one leg (legs.sh native writes <suite>.log; run-stage.sh writes
logs/<mode>.log); the leg name is the directory name. The goldens a pass has to report are fixed
before any log is read: the committed goldens (`scenario=` of every `.detgold`) of the selected
suites, which are the `--suite` names or else every row of suites.txt with a golden directory. What
the legs report adds rows to that list and never removes one, so a golden no leg reports is a
failed row, not an absent one. Prints:
  1. every golden report line (`regia-det-golden {json}`) as scenario x leg: first 8 hex digits and the status,
     with `=` when the hash equals the x86_64-linux reference (a leg's report, else the committed golden's line);
  2. per leg: passed / failed / ignored test counts and every failed test by name;
  3. every executable or suite that exited non-zero (`regia-leg-rc <name> <rc>`).
Exit 2, before anything is printed, on an argument that cannot be summarized: no leg directory, a
leg directory that does not exist, two legs with one name, a leg with no `.log` file, a leg whose
logs hold no golden report, test result or `regia-leg-rc` line, a `--suite` that is not a row of
suites.txt or names no golden directory, a selected suite whose golden directory is missing,
or a selection with no expected golden scenario.
Exit 1, so a pass can gate on it, when:
  - a clean golden differs between legs;
  - a golden one leg reported is absent from another leg: `MISSING` when that leg ran the golden's suite (the
    stage held no executable that reports it), `not run` when it ran none of that suite;
  - an expected golden that no leg reported (`Not reported by any leg: ...`);
  - a leg failed a test;
  - an executable or suite exited non-zero (a crash under qemu prints no FAILED line).
A golden's suite is the native log's name (`<suite>.log`) or the staged executable's prefix (`<suite>__<target>`).
Golden directories are relative to the repository root, the directory two levels above suites.txt.
"""
import json
import os
import re
import sys

PREFIX = "regia-det-golden "
RESULT = re.compile(r"^test (\S+) \.\.\. (ok|FAILED|ignored)")
# The executable a result belongs to: cargo's "Running ... (deps/<exe>)" or run-stage.sh's binary marker.
BINARY = re.compile(r"^\s*(?:Running .*\((?:.*[/\\])?([^/\\)]+)\)|=== regia-leg-binary (\S+))")
# legs.sh native appends `regia-leg-rc <suite> <rc>`; run-stage.sh writes `=== regia-leg-rc <executable> <rc>`.
LEG_RC = re.compile(r"^(?:=== )?regia-leg-rc (\S+) (-?\d+)\s*$")
PLANTS = {"planted_simd_vec3a"}


def fail(message):
    """Exit 2 before any table is printed: `message` names the argument that cannot be summarized."""
    print(f"regia-det-legs-error summarize: {message}", file=sys.stderr)
    sys.exit(2)


def logs_of(d):
    """The `.log` files of the leg path `d`: the file itself, or every one under the directory, sorted."""
    if os.path.isfile(d):
        return [d]
    if not os.path.isdir(d):
        fail(f"leg `{d}` is not a directory or a log file")
    out = []
    for root, _, files in os.walk(d):
        out += [os.path.join(root, f) for f in files if f.endswith(".log")]
    if not out:
        fail(f"leg `{d}` has no `.log` file")
    return sorted(out)


def read_leg(d):
    """(goldens, golden suites, tests, suites run, non-zero rcs, usable) of one leg path.

    `usable` is false when no log holds a golden report, a test result or a `regia-leg-rc` line:
    nothing of the leg ran, or the logs are truncated."""
    goldens, gsuite, tests, ran, rcs = {}, {}, {}, set(), {}
    usable = False
    for path in logs_of(d):
        exe = os.path.basename(path)
        # legs.sh native: one <suite>.log per suite. run-stage.sh: logs/<mode>.log, suite from each binary marker.
        suite = exe[: -len(".log")] if exe.endswith(".log") else exe
        for line in open(path, encoding="utf-8", errors="replace"):
            line = line.rstrip("\n")
            b = BINARY.match(line)
            if b:
                exe = re.sub(r"-[0-9a-f]{16}(\.exe)?$", "", b.group(1) or b.group(2))
                if b.group(2):
                    suite = b.group(2).split("__", 1)[0]
                ran.add(suite)
                continue
            rc = LEG_RC.match(line)
            if rc:
                usable = True
                if rc.group(2) != "0":
                    rcs[rc.group(1)] = rc.group(2)
                continue
            i = line.find(PREFIX)
            if i >= 0:
                try:
                    r = json.loads(line[i + len(PREFIX):])
                except ValueError:
                    continue
                name = r.get("scenario", "?")
                goldens[name] = r
                gsuite[name] = suite
                ran.add(suite)
                usable = True
                continue
            m = RESULT.match(line)
            if m:
                tests[f"{exe}::{m.group(1)}"] = m.group(2)
                ran.add(suite)
                usable = True
    return goldens, gsuite, tests, ran, rcs, usable


def parse_suites(path):
    """name -> golden directory (repository-relative, or `-`) of the rows of a suites.txt."""
    rows = {}
    for line in open(path, encoding="utf-8"):
        if line.startswith("#") or line.count("|") < 4:
            continue
        name, _, goldens = [f.strip() for f in line.split("|", 4)[:3]]
        rows[name] = goldens
    return rows


def committed(suites_path, names):
    """(expected scenarios, reference hashes) of the committed goldens of the selected suites.

    `expected` maps a scenario to its suite and holds every committed golden of the selected
    suites; `ref` maps a scenario to its committed reference hash when the golden has one."""
    here = os.path.dirname(os.path.abspath(suites_path))
    repo = os.path.normpath(os.path.join(here, "..", ".."))
    rows = parse_suites(suites_path)
    if names:
        unknown = [n for n in names if n not in rows]
        if unknown:
            fail("not a row of suites.txt: " + ", ".join(f"`{n}`" for n in unknown))
        chosen = names
    else:
        chosen = sorted(n for n, goldens in rows.items() if goldens != "-")
    expected, ref = {}, {}
    for suite in chosen:
        goldens = rows[suite]
        if goldens == "-":
            fail(f"suite `{suite}` has no golden directory: no golden is expected of it")
        d = os.path.join(repo, goldens)
        if not os.path.isdir(d):
            fail(f"suite `{suite}`: golden directory `{goldens}` is missing under `{repo}`")
        for f in sorted(os.listdir(d)):
            if not f.endswith(".detgold"):
                continue
            text = open(os.path.join(d, f), encoding="utf-8").read().splitlines()
            kv = dict(l.split("=", 1) for l in text if "=" in l and not l.startswith("#"))
            scenario, target = kv.get("scenario"), kv.get("trace_target", "x86_64-linux")
            if scenario:
                expected[scenario] = suite
                if f"hash.{target}" in kv:
                    ref[scenario] = kv[f"hash.{target}"]
    return expected, ref


def main(argv):
    md, suites_path, names, legs_given = None, None, [], []
    args = argv[:]
    while args:
        a = args.pop(0)
        if a in ("--md", "--suites", "--suite"):
            if not args:
                fail(f"{a} needs a {'name' if a == '--suite' else 'file'}")
            value = args.pop(0)
            if a == "--md":
                md = value
            elif a == "--suites":
                suites_path = value
            else:
                names += [n.strip() for n in value.split(",") if n.strip()]
        elif a.startswith("--"):
            fail(f"unknown option `{a}`")
        else:
            legs_given.append(a)
    if not legs_given:
        fail("no leg directory given")
    if suites_path is None:
        suites_path = os.path.join(os.path.dirname(os.path.abspath(__file__)), "suites.txt")
    expected, committed_ref = committed(suites_path, names)
    if not expected:
        fail("selected suites have no expected golden scenario")

    full, seen = [], {}
    for d in legs_given:
        n = os.path.basename(os.path.normpath(d))
        if n in seen:
            fail(f"two legs named `{n}`: `{seen[n]}` and `{d}`")
        seen[n] = d
        leg = (n, *read_leg(d))
        if not leg[-1]:
            fail(f"leg `{d}` has no golden report, test result or `regia-leg-rc` line in its log(s)")
        full.append(leg)
    legs = [(n, g, t) for n, g, _, t, _, _, _ in full]
    suite_of = dict(expected)
    for _, _, gs, _, _, _, _ in full:
        for s, suite in gs.items():
            suite_of.setdefault(s, suite)
    # The reference: an x86_64-linux leg's report, else the committed golden's reference line.
    ref = {}
    for _, g, _ in legs:
        for s, r in g.items():
            if r.get("target") == "x86_64-linux":
                ref.setdefault(s, r.get("hash"))
    for s, h in committed_ref.items():
        ref.setdefault(s, h)
    scen = sorted(set(expected) | {s for _, g, _ in legs for s in g})
    out = []
    out.append("| golden | " + " | ".join(f"{n} ({next(iter(g.values()), {}).get('target', '-')})" for n, g, _ in legs) + " |")
    out.append("|---" * (len(legs) + 1) + "|")
    bad, never = 0, []
    for s in scen:
        cells, hashes, absent = [], set(), False
        for _, g, _, _, ran, _, _ in full:
            r = g.get(s)
            if r is None:
                absent = True
                cells.append("MISSING" if suite_of.get(s) in ran else "not run")
                continue
            h = r.get("hash", "")
            hashes.add(h)
            eq = "= " if ref.get(s) == h else ""
            tick = r.get("first_diverging_tick")
            cells.append(f"{eq}{h[:8]} {r.get('status')}" + (f" @{tick}" if tick is not None else ""))
        if s not in PLANTS and len(hashes) > 1:
            bad += 1
            cells.append("**DIFFERS**")
        elif absent:
            bad += 1
            cells.append("**ABSENT**")
            if not hashes:
                never.append(s)
        out.append(f"| {s} | " + " | ".join(cells) + " |")
    if never:
        out.append("\nNot reported by any leg: " + ", ".join(f"`{s}`" for s in never))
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
    for n, _, _, _, _, rcs, _ in full:
        if rcs:
            bad += 1
            out.append(f"\nNon-zero exit on {n}: " + ", ".join(f"`{k}` rc {v}" for k, v in sorted(rcs.items())))
    text = "\n".join(out) + "\n"
    print(text, end="")
    if md:
        with open(md, "w", encoding="utf-8") as f:
            f.write(text)
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
