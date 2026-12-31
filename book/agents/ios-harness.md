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

`ios-sim-pass` builds hello_window and arena, makes an iPhone/iPad test bundle of each, ad-hoc signs them, and runs
them one after the other with the existing agent protocol: `agent.hello`, `play.wait_until`, `play.expect`,
`play.pause`/`play.resume`, `play.inject_input`, `seeing.screenshot`, `lifecycle.get`, `lifecycle.drill`,
`memory.report`, `ui.soft_cursor`, `ui.query`, `ui.focus`, `ui.text_state`, `ui.keyboard`, `audio.session`,
`audio.simulate_interruption`, `render.set_profile` and `quit.request`.

On hello_window (bundle `dev.regia.sim-harness`) it waits until 120 frames, compares engine/compositor screenshots,
drills 50 cycles, and drives five real background/resume cycles, observing the `regia lifecycle: Suspended` console
record before each relaunch. For IOS-14 it reads `audio.session` (category `ambient`). It then sends
`audio.simulate_interruption` `began`, which must suspend the output and add one to `interruption_count`, and `ended`
with `should_resume`, which must restart the output.

On arena (bundle `dev.regia.sim-harness-arena`, artifacts under `arena/`) the `SIM-PROFILE` row sets `MobileLow` with
`render.set_profile` and requires `after.preset == "MobileLow"`. Arena has a renderer, which hello_window does not.
For IOS-13 (ADR-16336), after 60 frames:

- It presses the HUD stick (`ui.query {name: "move_stick"}`, type `VirtualStick`) right of its center. While the
  touch is held, the stick's `value` must read a rightward deflection; after lifting, the value must read zero.
- It focuses the `chat` text field with `ui.focus` and injects key events with text. `ui.text_state` must then read
  the typed text, and `ui.keyboard` must report `wanted` and `window_ime` (the on-screen keyboard request).
- It saves `arena-ios13-screenshot.png`, which must be non-flat.

On the Simulator, arena currently aborts at boot. Its forward pipeline layout needs 26 sampled textures per fragment
stage, and the Simulator's Metal device allows 23. So `SIM-PROFILE` and IOS-13 read red there (connection reset after
`agent.hello`), and `arena/app-stderr.log` holds the wgpu validation panic. They turn green once the renderer has a tier
for those limits; the rows themselves need no change.

App stdout/stderr are retained for each app; no fixed background delay is used. Each app is uninstalled on success
and on a failed agent check. The output includes the PNGs and one `summary.json` that lists every row and each app's
cleanup under `apps`. Without `--out`, each functional pass gets a timestamped directory
under `target/ios-sim-pass/`. `--no-build` reuses an already-built Simulator executable.

The executable keeps the SDK it was linked with. `summary.json` records it as `linked_sdk`, read back with
`xcrun vtool -show-build`, so a run shows which SDK's UIKit rules the app met. The bundle's `Info.plist` declares
the scene delegate those rules ask for ([UIKit scenes](kib-ios-lifecycle-platform.md#uikit-scenes)).

Acceptance is stricter than the earlier bring-up demo: hello_window intentionally clears to a
single color, so the harness enables the existing UI software cursor at physical pixel (96, 96).
This supplies real rendered pixel variation away from the center used for color agreement.
Both unmodified captures must pass the non-flat check; missing UI rendering remains red. IOS-13 and IOS-14 are real
checks: a stick that does not move, text that does not arrive, a keyboard that is not requested, or an output that
does not stop and restart is red. Missing methods are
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
