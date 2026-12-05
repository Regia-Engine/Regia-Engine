# Determinism legs

Runs every determinism golden and cross-architecture pin on one host, so each platform pass repeats the same set
(ADR-10568). The suites are in `suites.txt`: the lockstep kit (`regia_detsim`: the 15 engine goldens, the AI cadence,
roster tick chain, perception and tactics pins), navigation (`regia_nav`, `regia_nav_det`: the nav goldens and pins),
world geometry (`regia_world_geom`: `mesh_bits`, tunnel plans, blockers, lattice, the native table, the two-peer
golden), the terrain raster and tile cooks, and the lockstep driver's scripted digest (`regia_net_soak`).

`cargo xtask det-golden` is the gate's check of the `det_golden` binary alone; this tool is the full set for a
platform pass.

## Native legs (x86-64 Linux, macOS, Windows)

```sh
tools/det-legs/legs.sh native out/<leg>                  # every suite; one log per suite
REGIA_BLESS=1 tools/det-legs/legs.sh native out/<leg>-bless detsim nav navdet wgeom
tools/det-legs/legs.sh accept .                          # ACCEPT/REJECT the target lines the bless added
```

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

Copy the stage to the device and run `sh run-stage.sh check [threads]` there (`RUNNER=qemu-aarch64` for qemu). It
writes `logs/check.log`. The Deck runs the x86-64 Linux stage of a native run's executables the same way.

- Android: hold the device lock the build machines names for the phone (11-23: `flock /tmp/regia-android-<serial>.lock`) for
  every adb step. Push to `/data/local/tmp/regia-det-legs`, run with
  `adb -s <serial> shell sh /data/local/tmp/regia-det-legs/run-stage.sh check 4`, pull `logs/`, then remove the
  directory. Check `dumpsys battery` first.
- Windows: honor `<build-dir>`; Git-Bash runs `sh run-stage.sh check 4`.

`stage-skips.txt` lists the tests a staged leg cannot run (they spawn build-host binaries or read the source tree);
they still run on the native legs. Never add a golden or pin to it. A cross-target check that only needs committed
inputs reads a staged copy instead: the world-geometry suite stages `tests/fixtures/do27` as `fixtures/do27/`
(`REGIA_WORLD_GEOM_DO27_FIXTURES`, read by `float_tokens`) and its vectors as `fixtures/t3-vectors/`
(`REGIA_WORLD_GEOM_FIXTURES`).

To record a target's lines from a stage, run `sh run-stage.sh bless`, copy the stage's `goldens/` back and run
`legs.sh accept <stage>`. The goldens live in three executables: `sh run-stage.sh bless 4 "detsim__det_golden-*"`,
`"nav__det_*"` and `"wgeom__native_acceptance-*"`. `accept.py` takes only added `hash.<target>=` lines equal to the reference, never a
planted scenario, and refuses any other change.

## Summary

```sh
tools/det-legs/legs.sh summarize out/linux out/mac stage-android/logs ...
```

prints one table: each golden by leg (first 8 hex digits, `=` when equal to the x86-64 Linux reference, the status
and a first diverging tick), then passed / failed / ignored per leg and every failed test by name. It exits 1 when a
clean golden differs between legs or a test failed. A difference is a determinism bug: file it with the first
diverging tick.
