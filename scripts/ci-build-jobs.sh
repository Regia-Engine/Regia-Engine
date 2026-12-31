#!/bin/sh
# Prints `CARGO_BUILD_JOBS=<n>` sized to the memory this runner can really use (ADR-11215), for a workflow step to
# append to "$GITHUB_ENV" before its first cargo command: `sh scripts/ci-build-jobs.sh >> "$GITHUB_ENV"`.
#
# Why: from 2026-11-21 every nightly fuzz job on the dev repository's runners died with rustc killed by SIGKILL
# (the kernel's out-of-memory kill) while cargo built `regia_render` and `regia_asset` with one job per core; no
# target was ever fuzzed there. A job count from the core count alone ignores the memory limit of a container.
#
# n = the usable GiB divided by REGIA_GB_PER_JOB (default 3), at least 1 and at most the core count. The usable
# memory is the smaller of MemAvailable in /proc/meminfo and the cgroup's limit minus its current use (cgroup v2
# memory.max/memory.current, or v1 memory.limit_in_bytes/memory.usage_in_bytes). A CARGO_BUILD_JOBS already set
# is kept. What it read goes to stderr, so the job log says why the number is what it is.
#
# Test inputs (xtask/tests/ci_workflows.rs): REGIA_MEMINFO, REGIA_CGROUP_DIR, REGIA_NPROC.
set -u

if [ -n "${CARGO_BUILD_JOBS:-}" ]; then
    echo "ci-build-jobs: CARGO_BUILD_JOBS=$CARGO_BUILD_JOBS is already set; kept" >&2
    echo "CARGO_BUILD_JOBS=$CARGO_BUILD_JOBS"
    exit 0
fi

MEMINFO=${REGIA_MEMINFO:-/proc/meminfo}
CGROUP=${REGIA_CGROUP_DIR:-/sys/fs/cgroup}
CORES=${REGIA_NPROC:-$(nproc 2>/dev/null || getconf _NPROCESSORS_ONLN 2>/dev/null || echo 1)}
PER_JOB_GB=${REGIA_GB_PER_JOB:-3}
GIB=$((1024 * 1024 * 1024))

# MemAvailable is in kB.
avail_kb=$(awk '/^MemAvailable:/ { print $2; exit }' "$MEMINFO" 2>/dev/null)
avail=$(( ${avail_kb:-0} * 1024 ))
source="MemAvailable"

read_number() {
    [ -r "$1" ] || return 1
    value=$(tr -d '[:space:]' <"$1") || return 1
    case "$value" in
        '' | *[!0-9]*) return 1 ;;
    esac
    echo "$value"
}

limit=""
used=0
if limit=$(read_number "$CGROUP/memory.max"); then
    used=$(read_number "$CGROUP/memory.current") || used=0
    cg="cgroup v2 memory.max"
elif limit=$(read_number "$CGROUP/memory/memory.limit_in_bytes"); then
    used=$(read_number "$CGROUP/memory/memory.usage_in_bytes") || used=0
    cg="cgroup v1 memory.limit_in_bytes"
else
    limit=""
fi
# cgroup v1 reports "no limit" as a number near 2^63; anything over 1 PiB is no limit.
if [ -n "$limit" ] && [ "$limit" -lt $((1024 * 1024 * GIB)) ]; then
    room=$((limit > used ? limit - used : 0))
    # A measured zero means the host has no room. Fall back to the cgroup only when the host reading is absent.
    if [ -z "${avail_kb:-}" ] || [ "$room" -lt "$avail" ]; then
        avail=$room
        source="$cg"
    fi
fi

jobs=$((avail / (PER_JOB_GB * GIB)))
[ "$jobs" -lt 1 ] && jobs=1
[ "$jobs" -gt "$CORES" ] && jobs=$CORES
echo "ci-build-jobs: $((avail / GIB)) GiB usable ($source), $CORES cores, $PER_JOB_GB GiB per job: CARGO_BUILD_JOBS=$jobs" >&2
echo "CARGO_BUILD_JOBS=$jobs"
