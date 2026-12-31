# Determinism legs

Runs every determinism golden and cross-architecture pin on one host, so each platform pass repeats the same set
(ADR-10568). The suites are in `suites.txt`: the lockstep kit (`regia_detsim`: the 15 engine goldens, the AI cadence,
roster tick chain, perception and tactics pins), navigation (`regia_nav`, `regia_nav_det`: the nav goldens and pins),
world geometry (`regia_world_geom`: `mesh_bits`, tunnel plans, blockers, lattice, the native table, the two-peer
golden), the terrain raster and tile cooks, and the lockstep driver's scripted digest (`regia_net_soak`).

`cargo xtask det-golden` is the gate's check of the `det_golden` binary alone; this tool is the full set for a
platform pass.

Every golden directory under `crates/` must be a suite's golden directory, and its crate must be on the lockstep
closure (`docs/ci/lockstep-closure.toml`). The xtask test `every_golden_dir_is_a_det_legs_suite_of_a_lockstep_crate`
checks this (ADR-14147, ADR-14269); a directory that is not lockstep code is exempt only by name, with a reason, in
the test's `NON_LOCKSTEP_GOLDEN_DIRS`. A physics
v2 Strict crate adds its goldens by the steps in `docs/06-testing-and-ci.md` § 29a. In short:
1. bless on x86_64 Linux;
2. add a suite row;
3. run the Linux and qemu legs;
4. add owed.txt entries for the targets not yet run. A qemu run never records the `aarch64-android` line.

## Native legs (x86-64 Linux, macOS, Windows)

```sh
tools/det-legs/legs.sh native out/<leg>                  # every suite; one log per suite
REGIA_BLESS=1 tools/det-legs/legs.sh native out/<leg>-bless detsim nav navdet wgeom
tools/det-legs/legs.sh accept .                          # ACCEPT/REJECT the target lines the bless added
```

`accept .` on the checkout itself compares each golden with its committed copy (`git show HEAD:<path>`), so the
lines the bless just wrote are judged; `--apply` has nothing to copy in place. On any leg, `accept` exits 1 when it
finds no golden file at all.

On the test machine run the whole leg in one build slot, `~/bin/rig-slot.sh tools/det-legs/legs.sh native out/linux`
(with `CARGO="$HOME/bin/rig-slot.sh cargo"` every suite queues for a slot again). On the Mac wrap the run in
`caffeinate -s -w <pid>`.

## Staged legs (Android, qemu-aarch64, Windows from a Linux build, the Deck)

```sh
ANDROID_NDK_HOME=~/Android/Sdk/ndk/28.0.13004108 tools/det-legs/legs.sh build android stage-android
tools/det-legs/legs.sh build windows-gnu stage-windows
ANDROID_NDK_HOME=~/Android/Sdk/ndk/27.0.12077973 tools/det-legs/legs.sh build qemu stage-qemu   # r27: static libdl
tools/det-legs/legs.sh build host stage-deck                  # after a native run on x86-64 Linux: the Deck
```

The qemu stage links every executable statically (`+crt-static`), and the NDK ships `liblog` only as a shared
library. `legs.sh build qemu` compiles `qemu-liblog-stub.rs` (no-op `__android_log_*` functions, Rust, `no_std`)
with `rustc --emit obj` for `aarch64-linux-android`, archives it as `liblog.a`, and adds its directory to the qemu
build's link search path only. Set `RUSTC` to pick the compiler. Device legs link the real `liblog`.

A build leg compiles only what a stage holds: a suite row that selects no targets (no `--lib`, `--test` or `--tests`)
is built with `--lib --tests`, so examples are skipped. A cdylib example, such as regia_detsim's
`web_lockstep_wasm`, cannot link as a `+crt-static` Android executable (ADR-14147).

Copy the stage to the device and run `sh run-stage.sh check [threads]` there (`RUNNER=qemu-aarch64` for qemu). It
writes `logs/check.log`. The Deck runs the x86-64 Linux stage of a native run's executables the same way.

- Android: hold the device lock the build machines names for the phone (11-23: `flock /tmp/regia-android-<serial>.lock`) for
  every adb step. Push to `/data/local/tmp/regia-det-legs`, run with
  `adb -s <serial> shell sh /data/local/tmp/regia-det-legs/run-stage.sh check 4`, pull `logs/`, then remove the
  directory. Check `dumpsys battery` first.
- Windows: honor `<build-dir>`; Git-Bash runs `sh run-stage.sh check 4`.

`stage-skips.txt` lists the tests a staged leg cannot run (they spawn build-host binaries or read the source tree);
they still run on the native legs. Never add a golden or pin to it. A cross-target check that only needs committed
inputs reads a staged copy instead: the world-geometry suite stages `tests/fixtures/partner` as `fixtures/partner/`
(`REGIA_WORLD_GEOM_PARTNER_FIXTURES`, read by `float_tokens`) and its vectors as `fixtures/t3-vectors/`
(`REGIA_WORLD_GEOM_FIXTURES`).

A staged test that starts its own executable (the `float_tokens` staged-fixture tests do) starts it through
`$RUNNER` as well, the words `run-stage.sh` puts before every binary: under `qemu-aarch64` the aarch64
executable cannot be exec'd directly. `$RUNNER` reaches the test through the environment, split into words.

To record a target's lines from a stage, run `sh run-stage.sh bless`, copy the stage's `goldens/` back and run
`legs.sh accept <stage>`. The goldens live in three executables: `sh run-stage.sh bless 4 "detsim__det_golden-*"`,
`"nav__det_*"` and `"wgeom__native_acceptance-*"`. `accept.py` takes only added `hash.<target>=` lines equal to the reference, never a
planted scenario, and refuses any other change.

## Summary

```sh
tools/det-legs/legs.sh summarize out/linux out/mac stage-android/logs ...
tools/det-legs/legs.sh summarize --suite detsim out/linux stage-qemu/logs   # legs that ran one suite
```

prints one table: each golden by leg (first 8 hex digits, `=` when equal to the x86-64 Linux reference, the status
and a first diverging tick), then passed / failed / ignored per leg and every failed test by name.

The goldens a pass has to report are fixed before any log is read: the committed goldens (`scenario=` of every
`.detgold`) of the selected suites. The selection is the `--suite` names, or every `suites.txt` row with a golden
directory when there is none; `--suites <file>` names another `suites.txt`. A golden no leg reports is a failed row
(`**ABSENT**`, with a `Not reported by any leg: ...` line), so two leg directories that hold nothing cannot pass.

It exits 1 when a clean golden differs between legs, a leg failed a test, a leg ran a golden's suite but reported no
line for it (`MISSING`), a leg ran none of that suite (`not run`), or a test executable or suite exited non-zero
(`run-stage.sh` and `legs.sh native` write a `regia-leg-rc` line for each). It exits 2, before printing a table, on
an argument that cannot be summarized: no leg directory, a missing or empty leg directory, a leg whose logs hold no
report, result or exit code, an unknown `--suite`, two legs with one name, or no expected golden scenario in the
selected inventory. A difference is a determinism bug:
file it with the first diverging tick.
