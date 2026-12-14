#!/usr/bin/env python3
"""Merge a leg's recorded golden target lines into the tree (tools/det-legs, ADR-10568).

usage: accept.py <repo> <suites.txt> <leg-root> [--apply]

<leg-root> is either a native tree (its crates/*/goldens/*.detgold after a REGIA_BLESS=1 run) or a stage
(goldens/<suite>/*.detgold after `sh run-stage.sh bless`). When <leg-root> is <repo> itself (`legs.sh accept .` after a
native bless in this tree), each golden is judged against its committed version (`git show HEAD:<path>`).
A <leg-root> with no golden file at all (a native leg's log directory, a wrong path) is an error, not an empty accept. A file is accepted only when the bless run added
`hash.<target>=` lines, each equal to the file's reference line, kept every other line byte for byte, gave no
target the tree already has another value, and the file is not a planted scenario. Lines the tree has and the
leg lacks (recorded by another leg) are kept. Without --apply it only prints ACCEPT / REJECT per file.
Exit 1 if any file is rejected.
"""
import os
import subprocess
import sys


def suites(path):
    out = {}
    for line in open(path, encoding="utf-8"):
        if line.startswith("#") or line.count("|") < 4:
            continue
        f = [x.strip() for x in line.split("|", 4)]
        out[f[0]] = f[2]
    return out


def pairs(repo, suites_txt, leg):
    """(leg file, repo file, repo-relative name) for every golden in the leg."""
    if os.path.isdir(os.path.join(leg, "goldens")):
        for name, gdir in suites(suites_txt).items():
            d = os.path.join(leg, "goldens", name)
            if gdir == "-" or not os.path.isdir(d):
                continue
            for f in sorted(os.listdir(d)):
                if f.endswith(".detgold"):
                    yield os.path.join(d, f), os.path.join(repo, gdir, f), os.path.join(gdir, f)
    else:
        for dp, _, fs in os.walk(os.path.join(leg, "crates")):
            for f in sorted(fs):
                if f.endswith(".detgold"):
                    rel = os.path.relpath(os.path.join(dp, f), leg)
                    yield os.path.join(leg, rel), os.path.join(repo, rel), rel


def committed(repo, rel):
    """The lines of <rel> at HEAD, or None when it is not committed."""
    r = subprocess.run(
        ["git", "-C", repo, "show", "HEAD:" + rel.replace(os.sep, "/")],
        capture_output=True,
    )
    if r.returncode != 0:
        return None
    return r.stdout.decode("utf-8").splitlines()


def main():
    repo, suites_txt, leg = sys.argv[1:4]
    apply = "--apply" in sys.argv[4:]
    in_place = os.path.realpath(leg) == os.path.realpath(repo)
    bad = 0
    seen = 0
    for lf, rf, rel in pairs(repo, suites_txt, leg):
        seen += 1
        old = committed(repo, rel) if in_place else None
        if in_place and old is None:
            print(f"REJECT {rel}: not committed")
            bad += 1
            continue
        if not in_place and not os.path.exists(rf):
            print(f"REJECT {rel}: not in the tree")
            bad += 1
            continue
        new = open(lf, encoding="utf-8").read().splitlines()
        if old is None:
            old = open(rf, encoding="utf-8").read().splitlines()
        if new == old:
            continue
        ref_t = next((l.split("=", 1)[1] for l in old if l.startswith("trace_target=")), "x86_64-linux")
        ref_h = next((l.split("=", 1)[1] for l in old if l.startswith(f"hash.{ref_t}=")), None)
        # Hash lines merge across legs: the tree may already hold lines another leg recorded. Everything
        # else (header, trace) must be byte-identical, and a target the tree already has must keep its value.
        have = dict(l.split("=", 1) for l in old if l.startswith("hash."))
        body_old = [l for l in old if not l.startswith("hash.")]
        body_new = [l for l in new if not l.startswith("hash.")]
        added, conflict = [], []
        for l in new:
            if not l.startswith("hash."):
                continue
            k, v = l.split("=", 1)
            if k not in have:
                added.append(l)
            elif have[k] != v:
                conflict.append(l)
        ok = (
            ref_h is not None
            and body_old == body_new
            and not conflict
            and "planted" not in rel
            and all(l.split("=", 1)[1] == ref_h for l in added)
        )
        if not added and ok:
            continue
        why = ("" if body_old == body_new else " body-changed") + (f" conflict={conflict}" if conflict else "")
        print(("ACCEPT " if ok else "REJECT ") + rel + " " + " ".join(added) + why)
        if not ok:
            bad += 1
            continue
        if apply and not in_place:
            idx = [i for i, l in enumerate(old) if l.startswith("hash.")]
            hashes = sorted(set([old[i] for i in idx] + added), key=lambda l: l.split("=", 1)[0])
            out = old[: idx[0]] + hashes + old[idx[-1] + 1 :]
            with open(rf + ".tmp", "w", encoding="utf-8") as f:
                f.write("\n".join(out) + "\n")
            os.replace(rf + ".tmp", rf)
    if seen == 0:
        print(
            f"regia-det-accept: no golden file under {leg}: pass a stage (goldens/<suite>/) or a tree "
            "(crates/*/goldens/); a native bless writes into its own tree, so run `legs.sh accept .` there"
        )
        return 1
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
