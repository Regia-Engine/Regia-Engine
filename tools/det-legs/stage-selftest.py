#!/usr/bin/env python3
"""stage-selftest.py: checks stage.py on a fixture repository. No cargo, no device.
Run: python3 -I tools/det-legs/stage-selftest.py   (exit 0 and `stage selftest: all ok`)."""
import os
import subprocess
import sys
import tempfile

TOOL = os.path.join(os.path.dirname(os.path.abspath(__file__)), "stage.py")
OLD, NEW = "0" * 16, "f" * 16


def check(cond, what):
    print(("ok   " if cond else "FAIL ") + what)
    if not cond:
        sys.exit(1)


with tempfile.TemporaryDirectory() as tmp:
    repo, deps, stage = (os.path.join(tmp, d) for d in ("repo", "deps", "stage"))
    os.makedirs(os.path.join(repo, "goldens"))
    os.makedirs(deps)
    suites = os.path.join(tmp, "suites.txt")
    with open(suites, "w") as f:
        f.write("sim | all | goldens | -p sim | lib,golden\nsimdet | all | - | -p simdet | lib\n")

    def build(target, digest):
        path = os.path.join(deps, f"{target}-{digest}")
        with open(path, "w") as f:
            f.write("#!/bin/sh\n")
        os.chmod(path, 0o755)

    def run(suite):
        p = subprocess.run([sys.executable, "-I", TOOL, repo, suites, deps, stage, suite], capture_output=True, text=True)
        return p.returncode, sorted(os.listdir(os.path.join(stage, "bin")))

    for target in ("sim", "golden", "simdet"):
        build(target, OLD)
    run("simdet")
    first = run("sim")
    check(first == (0, [f"sim__golden-{OLD}", f"sim__sim-{OLD}", f"simdet__simdet-{OLD}"]), f"first stage: {first}")
    for name in os.listdir(deps):
        os.remove(os.path.join(deps, name))
    build("sim", NEW)
    build("golden", NEW)
    again = run("sim")
    check(again == (0, [f"sim__golden-{NEW}", f"sim__sim-{NEW}", f"simdet__simdet-{OLD}"]),
          f"a second stage of a suite replaces its executables and leaves the other suites': {again}")
    os.remove(os.path.join(deps, f"golden-{NEW}"))
    gone = run("sim")
    check(gone == (1, [f"sim__sim-{NEW}", f"simdet__simdet-{OLD}"]),
          f"a missing executable is reported and its old copy does not run in its place: {gone}")
print("stage selftest: all ok")
