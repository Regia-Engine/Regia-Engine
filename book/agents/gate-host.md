# Merge-gate host selection

The gate is repository and farm tooling, outside a running Regia process. Its automation
surface is environment switches, script flags, exit status and phase/verdict lines; it adds
no engine agent method or content format (ADR-10633).

Set `GATE_HOST=the test machine` when the integration lead launches `the gate script` or
`start-gate-fast.sh`. The rig owns both the CPU/lavapipe checks and the following RTX 5080
pass. The GPU host can be omitted. An explicit conflicting `GATE_GPU_HOST=the build server`
refuses a whole-rig GPU gate. `--no-gpu` skips that phase. Unknown host values refuse the run.
`GATE_HOST=the build server`, or leaving it unset, retains the build machines fallback;
`GATE_GPU_HOST=the test machine` alone retains the earlier split gate.

The deployed tools come from `tools/gaterig/deploy.sh`. It installs checked patches for the
live gate, fast launcher and rig scheduler; drift refuses deployment and keeps the old file.
Stale sibling gates refuse the whole-host switch before doing any work. The whole-rig tree
is `<build-dir>` (`GATE_RIG_ROOT` may select another path below `/models`).

One exclusive reservation drains all normal and both priority build slots. Local builds
wait; the gate uses eight Cargo jobs, sequential build groups, four CPU test binaries with
four Rust threads each, and two GPU test binaries after the CPU phase. The GPU phase reuses
the CPU binaries and spool, with run-id checks, strict UUID selection, card-use proof and
plate floors. All existing retries, solo handling and HANG/FLAKY/FAILED reporting remain.

Read `logs/gate/rig.out`, `lvp.out`, `gpu.out` on the workstation and
`<build-dir>` on the rig. A full GPU gate needs exit 0, `LVP-OK`,
`GPU-OK` and `GATE OK`; a missing phase marker or nonzero phase status produces `GATE FAIL`.
A CPU failure never starts the GPU phase. No tag or verdict from a rehearsal establishes
the owner's separate platform/golden acceptance checks.

For a plan, the driver's `--rev <commit> --dry-run` resolves the exact commit and validates
assets/runner files without SSH, builds or slot acquisition. It reports the host, tree,
reservation and phase order. `bash tools/gaterig/selftest.sh` tests dispatch, locks,
deployment, retries' arguments and phase failures with private fixtures and mocked tools.
Run local builds and test batches through a normal `~/bin/rig-slot.sh` slot, never by taking
all slots for a rehearsal. Only the integration lead runs the actual merge gate.

The disk check runs before upload and after exclusive admission (ADR-10691). It prunes
idle gate caches under their own locks: incremental below 1200 GiB free, full build
caches below 800 GiB, preserving phase logs. The old `<build-dir>` cache is
checked first. A busy cache stays intact. Below 500 GiB after pruning, or on an unreadable
disk, the request refuses before staging/building. These checks do not reserve space.
Exclusive admission/draining has a 3600-second total limit; `GATE_RIG_SLOT_WAIT_S`
accepts 1..86400 seconds. Expiry reports lock holders with process details, releases
the gate's partial reservation and leaves slot holders running. Retry after their
owners resolve the work holding the slots.

On a build host, `GATERIG_SELFTEST_CARGO=/absolute/path/to/cargo bash tools/gaterig/selftest.sh`
also tests a real local `file://` dependency fetch from the archive's published commit.
Default selftests use mocked Cargo so deployment requires no the workstation build command.

See testing and CI § 22
for exact steps, memory settings, deployment options and log locations.

CPU parity (ADR-10726): a rig gate checks the private reference ICD at
`<build-dir>` before Cargo, requiring driverInfo
`Mesa 26.1.6-1~bpo13+1 (LLVM 19.1.7)` with that directory's `lib` as
`LD_LIBRARY_PATH`. Driver drift refuses with a `host: reference lavapipe ...` reason.
A missing Xvfb refuses before tests and appears in the final verdict as
`host: Xvfb missing (package_e2e --ignored not run)`. Neither missing prerequisite
can earn `LVP-OK` or start the GPU pass. The owner installs Xvfb.

The CPU guard is 2400 seconds on the rig, 1200 seconds by default on the build server.
Radiance-cache and render-lib run solo after the pool; CPU solos and retries remove
`LP_NUM_THREADS`. Warm-up builds the hot host and fixture in the test's actual target
with its ABI pin before pooling. Optional extension assets may skip on CPU; GPU
replay still requires them and clears CPU ICD/library overrides.

`deploy.sh` checks/installs the private reference from the build server's pinned package
binaries (`GATERIG_REFERENCE_HOST` overrides the package host). It holds exclusive
rig admission through all updates and refuses a real gate reservation before writes,
including `--main-only`. `parity-selftest.sh` and `deploy-selftest.sh` exercise these
paths with private mocks; the full `selftest.sh` includes both. No new runtime method
or protocol error code is added; script exits, host reasons and logs are the surface.
