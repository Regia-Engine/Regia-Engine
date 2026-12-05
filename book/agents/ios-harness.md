# iOS Simulator harness

Run these repository commands on an Apple Silicon Mac with full Xcode, a Simulator runtime,
and both Rust iOS targets. The editor remains desktop-only. Hold the shared Mac build lock
`/tmp/regia-mac-build.lock` and use `caffeinate -i` around the entire command, including its
nested Cargo builds. No Apple account or device signing is used.

```sh
cargo xtask ios-check --out target/ios-check/candidate
cargo xtask ios-test-runner --sim --udid <booted-simulator-udid> --out target/ios-tests/candidate
cargo xtask ios-sim-pass --udid <booted-simulator-udid> --out target/ios-sim-pass/candidate
```

Create and boot a dedicated Simulator before the last two commands, then shut it down and delete
it afterwards. The commands require an explicit UDID and never choose a physical device.
Require `complete: true` before consuming a summary as a finished run; commands atomically
replace an initial incomplete checkpoint and retain red results. A failed or missing Metal probe
also makes the CPU sweep fail. Use a fresh output directory for every candidate. The Simulator shares the Mac filesystem;
artifacts and test executables must remain accessible there throughout the run.

`ios-check` derives the runtime package list from the architecture layers, excluding unsupported
SDK/dynamic-code crates and the deferred media crate. It checks both `aarch64-apple-ios` and
`aarch64-apple-ios-sim`, then runs warnings-denied clippy on platform, input, audio, render,
agent and the umbrella crate. `--dry-run` prints the package selection on any host and records
unmeasured results, never passing results.

`ios-test-runner` compiles core CPU crate tests, reads executable paths and fixture directories
from Cargo JSON, and runs each binary serially through `simctl spawn`. Each test receives
its crate working directory and `CARGO_MANIFEST_DIR`, as it does under Cargo. `--package regia_core,regia_platform`
selects a subset. Each binary has a 1500-second deadline (`--timeout`); failed tests retry once
alone with a 120-second deadline. Timed-out binaries are listed and rerun test by test. Crashes without a summary also get
test-by-test triage, but the original missing summary keeps that binary red. The JSON
keeps original counts, ignored tests, retry outcomes, and the original timeout. Timeout cleanup
records the exact lane executable’s Simulator-owned process group in a sidecar JSON file;
Simulator launchd owns that process separately from simctl. Missing summaries,
build failures, assertion failures that persist on retry and exit-only failures stay red.
The sweep also compiles a minimal native Metal device-factory probe and runs it under
`simctl spawn`, without a UIKit application, recording `metal_probe` in the summary.
The `Host` trait separates transport from the sweep so a future device app runner can reuse it.

`ios-sim-pass` builds hello_window, makes an iPhone/iPad test bundle, ad-hoc signs it, and uses the existing
agent protocol: `agent.hello`, `play.wait_until`, `play.expect`, `play.pause`/`play.resume`, `seeing.screenshot`, `lifecycle.get`,
`lifecycle.drill`, `memory.report`, `ui.soft_cursor`, `audio.session` and `quit.request`. It probes `render.set_profile` with `MobileLow` under the separate `SIM-PROFILE` diagnostic
(the clear-only fixture has no RenderSettings; this failed probe still makes the command fail), waits until 120 frames,
compares engine/compositor screenshots, drills 50 cycles, and drives five real background/resume
cycles, observing the `regia lifecycle: Suspended` console record before each relaunch.
App stdout/stderr are retained; no fixed background delay is used. The app is uninstalled on success and on a failed agent check. The output includes both
PNGs and `summary.json`. Without `--out`, each functional pass gets a timestamped directory
under `target/ios-sim-pass/`. `--no-build` reuses an already-built Simulator executable.

The default `--legacy-sdk-stamp 26.0` is the **test-only** UIKit compatibility workaround from
ADR-10753. The runner applies it solely to its copied Simulator executable. It cannot produce
a device or distribution package. L3's production packaging command is still independent.

Acceptance is stricter than the earlier bring-up demo: hello_window intentionally clears to a
single color, so the harness enables the existing UI software cursor at physical pixel (96, 96).
This supplies real rendered pixel variation away from the center used for color agreement.
Both unmodified captures must pass the non-flat check; missing UI rendering remains red. IOS-13 remains red until L2 provides an interactive input_lab fixture
with VirtualStick and a focused text field. IOS-14 remains red until audio session configuration
and an interruption hook can demonstrate output stopping and restarting. Missing methods are
recorded as errors, never substituted with successful values. The harness does not add engine
agent methods; it drives the protocol methods listed above.

Error codes: `ios_artifact_clock` (system clock predates the Unix epoch), `ios_needs_macos` (wrong host), `ios_metadata_failed` (Cargo metadata failed),
`ios_no_packages` (empty runtime selection), `ios_check_failed` (check/lint red),
`ios_simulator_invalid` (missing/malformed UUID or implicit device alias),
`ios_test_transport_required` (missing `--sim` selection),
`ios_test_package_unknown` (package outside the CPU list),
`ios_test_cleanup_failed` (cannot inspect or stop a timed-out test process), `ios_tests_failed` (sweep red),
`ios_build_failed` (sample build red), `ios_tool_failed` (Apple tool failed),
`ios_bundle_template_invalid` (seed plist missing its family array),
`ios_sim_pass_failed` (functional row or cleanup red). CLI argument errors exit nonzero;
all errors remain visible in logs or the command's stderr. Generated artifacts are evidence,
not a versioned game-content format.
