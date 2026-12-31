#!/usr/bin/env python3
"""Stage one suite's cross-built test executables for a device leg (tools/det-legs, ADR-10568).

usage: stage.py <repo> <suites.txt> <deps-dir> <stage-dir> <suite>

Picks the newest executable `<target>-<16 hex>[.exe]` per test target of the suite from the deps dir
(cargo-ndk does not pass --message-format through), copies it to <stage>/bin/<suite>__<file>, the suite's
goldens to <stage>/goldens/<suite>/ and, for the world-geometry suite, the committed vectors to
<stage>/fixtures/t3-vectors/ and the committed a partner game inputs (tests/fixtures/partner, the `float_tokens` cross-target bit
check reads them through REGIA_WORLD_GEOM_PARTNER_FIXTURES) to <stage>/fixtures/partner/.
"""
import os
import re
import shutil
import stat
import sys


def suites(path):
    out = {}
    for line in open(path, encoding="utf-8"):
        if line.startswith("#") or line.count("|") < 4:
            continue
        name, where, goldens, args, targets = [f.strip() for f in line.split("|", 4)]
        out[name] = {"where": where, "goldens": goldens, "args": args, "targets": targets}
    return out


def crate_of(args):
    words = args.split()
    return words[words.index("-p") + 1]


def main():
    repo, suites_txt, deps, stage, name = sys.argv[1:6]
    s = suites(suites_txt)[name]
    crate = crate_of(s["args"])
    targets = []
    for t in s["targets"].split(","):
        if t == "lib":
            targets.append(crate)
        elif t == "tests":
            tdir = os.path.join(repo, "crates", crate, "tests")
            targets += sorted(f[:-3] for f in os.listdir(tdir) if f.endswith(".rs"))
        else:
            targets.append(t)
    # Staging a suite again replaces it: an executable with another hash left from the last build would run too, and
    # its results would count under the same name.
    bin_dir = os.path.join(stage, "bin")
    os.makedirs(bin_dir, exist_ok=True)
    for old in os.listdir(bin_dir):
        if old.startswith(f"{name}__"):
            os.remove(os.path.join(bin_dir, old))
    files = os.listdir(deps)
    missing = 0
    for t in targets:
        pat = re.compile(re.escape(t) + r"-[0-9a-f]{16}(\.exe)?$")
        cands = [
            f
            for f in files
            if pat.match(f) and (f.endswith(".exe") or os.stat(os.path.join(deps, f)).st_mode & stat.S_IXUSR)
        ]
        if not cands:
            print(f"missing {name} {t}")
            missing += 1
            continue
        best = max(cands, key=lambda f: os.stat(os.path.join(deps, f)).st_mtime)
        shutil.copy2(os.path.join(deps, best), os.path.join(bin_dir, f"{name}__{best}"))
    if s["goldens"] != "-":
        d = os.path.join(stage, "goldens", name)
        shutil.rmtree(d, ignore_errors=True)
        shutil.copytree(os.path.join(repo, s["goldens"]), d)
    if crate == "regia_world_geom":
        d = os.path.join(stage, "fixtures", "t3-vectors")
        shutil.rmtree(d, ignore_errors=True)
        shutil.copytree(os.path.join(repo, "crates/regia_world_geom/tests/fixtures/partner/t3-vectors"), d)
        d = os.path.join(stage, "fixtures", "partner")
        shutil.rmtree(d, ignore_errors=True)
        shutil.copytree(os.path.join(repo, "crates/regia_world_geom/tests/fixtures/partner"), d)
    print(f"staged {name}: {len(targets) - missing} of {len(targets)} test executables")
    return 1 if missing else 0


if __name__ == "__main__":
    sys.exit(main())
