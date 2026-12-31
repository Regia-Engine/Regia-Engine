# FreeBSD port: work plan and runtime test plan

FreeBSD is a supported desktop platform under ADR-15360 (`x86_64-unknown-freebsd`, minimum FreeBSD 14 on amd64). This
page is the working plan of the port: how one Linux-only site is ported (§ 2), the follow-up lanes (§ 3), the test
plan for the FreeBSD box (§ 4) and the backend choices each local builds on (§ 5). The decisions and their reasons are
in the ADR; the `cfg` rules are in `docs/04-conventions.md` § 8; the cross-check recipe is in
`docs/06-testing-and-ci.md` § 8. The list of sites is `docs/freebsd-port-inventory.md`, written by
`cargo xtask platform-cfg --write` and never edited by hand.

## 1. State after the foundation

- `regia_core` and `regia_platform` compile for FreeBSD: `cargo check --target x86_64-unknown-freebsd -p regia_core
  -p regia_platform` and the same `cargo clippy ... -- -D warnings` pass on a Linux host with nothing installed but
  the rustup target.
- `regia doctor` accepts FreeBSD 14 or later on x86_64 and looks for Vulkan driver manifests under
  `/usr/local/share/vulkan/icd.d` first.
- The library tests of six crates have run on FreeBSD 15.2 (§ 4.1). Nothing above them has: no program of the
  engine has started there, no window, sound device or graphics card has been used. Every other runtime statement on
  this page is a plan until its step of § 4 has run.
- **What already type-checks, unchanged: 38 engine crates.** Three commands pass on a Linux host with only the
  rustup target installed (no sysroot, no C cross-compiler, no pkg-config settings):

  ```
  cargo check --target x86_64-unknown-freebsd -p regia --no-default-features --features server
  cargo check --target x86_64-unknown-freebsd -p regia_net -p regia_net_soak -p regia_detsim
  cargo check --target x86_64-unknown-freebsd -p regia_render -p regia_pt -p regia_terrain -p regia_vfx
  ```

  The first is the dedicated-server build: `regia` with the `server` feature set, `regia_ai`, `regia_animation`,
  `regia_app`, `regia_asset`, `regia_core`, `regia_detsim`, `regia_ecs`, `regia_feel`, `regia_input` without its
  `devices` feature, `regia_nav`, `regia_nav_det`, `regia_net`, `regia_physics`, `regia_rules`, `regia_scene`,
  `regia_world` and `regia_world_geom`. The other two are the acceptance commands of lanes 6 and 7 (§ 3).
- **The client build gets as far as one crate.** `cargo check --keep-going --target x86_64-unknown-freebsd -p regia`
  (the default features) was run with stand-in `alsa.pc` and `libudev.pc` files for the two pkg-config build scripts
  (`docs/06-testing-and-ci.md` § 8) and a C cross-compiler set (`clang` with the FreeBSD target and a sysroot
  unpacked from `base.txz`; whether a build script in that closure needs it was not separated out). It compiles 31
  engine crates (`regia_2d`, `regia_animation`, `regia_app`, `regia_asset`, `regia_configurator`, `regia_core`,
  `regia_crash`, `regia_detsim`, `regia_ecs`, `regia_feel`, `regia_fluid`, `regia_gen`, `regia_looks`,
  `regia_matgraph`, `regia_nav`, `regia_nav_det`, `regia_physics`, `regia_pick`, `regia_platform`, `regia_procgen`,
  `regia_rules`, `regia_scene`, `regia_terrain`, `regia_update`, `regia_vfx`, `regia_viewer`, `regia_viewer_pack`,
  `regia_viewer_view`, `regia_web`, `regia_world`, `regia_world_geom`) and the third-party crates under them, among
  them `winit`, `wgpu`, the vendored `wgpu-hal` and `naga`, `cpal`, `alsa`, `kira`, `arboard`, `x11rb`,
  `wayland-client` and `smithay-client-toolkit`.
- **Compiling is not working.** A crate in those lists can still take a fallback arm on FreeBSD where Linux takes
  the real one. The inventory lists those arms; the lanes below port them.
- **What stopped the compile, and what removed it.** One crate: `nix 0.31.3`. Its `event` feature names
  `libc::NOTE_PCTRLMASK`, which `libc` defines for FreeBSD from 0.2.191 on. Only `gilrs-core 0.6.8` asks for that feature, and it is also the crate that needs `libudev` through
  `libudev-sys`. `gilrs` is out of the FreeBSD build: `regia_input` reads evdev there (§ 5).
- **No bash, no GNU tools.** What Regia runs is POSIX `sh` with flags the BSD tools have
  (`docs/04-conventions.md` § 8.3; `xtask/tests/shell_portability.rs` checks it). That includes
  `.cargo/remap-rustc`, the compiler wrapper cargo starts for every crate of the workspace: while it was a bash
  script, nothing built on a machine without bash.

## 2. Porting one site

1. Find the site's class in `docs/freebsd-port-inventory.md`. Each class has a recipe there; the recipe is the whole
   job for most sites.
2. Write the predicate exactly as its row in `docs/04-conventions.md` § 8.1. A Linux and FreeBSD arm is
   `any(target_os = "linux", target_os = "freebsd")`; a FreeBSD-only reader goes in the crate's
   `platform/freebsd.rs`.
3. An arm that cannot do the work on FreeBSD returns the typed unavailable value the function already has (`None`,
   `ServiceError::Unsupported`, `io::ErrorKind::Unsupported`, an empty list), never a made-up number
   (`docs/04-conventions.md` § 8.2).
4. Run the lane's cross-check (§ 3), `cargo xtask platform-cfg -p <crate>` and, when the site list moved,
   `cargo xtask platform-cfg --write`; commit the regenerated inventory with the code.
5. Add the FreeBSD runtime check of the new code to § 4 if no step there covers it.

A lane does not need the FreeBSD box, a sysroot or a C cross-compiler to finish: the cross-check type-checks the
FreeBSD arms. A lane does owe the box run of what it added, listed in its report under § 4's step numbers.

## 3. Follow-up lanes

Every change's acceptance is its FreeBSD command below plus the checks that must not move:

```
cargo clippy -p <crates> --all-targets -- -D warnings          # Linux host
cargo ndk -t arm64-v8a check -p regia                          # Android
cargo check --target x86_64-pc-windows-gnu -p <crates>         # Windows
cargo xtask platform-cfg -p <crates>                           # the spelling lint and the ratchet
cargo xtask platform-cfg --check-inventory                     # the checked-in inventory matches the tree
```

A change that changes a predicate naming macOS, iOS or `unix` lists a `cargo check` on the Mac as owed (`AGENTS.md`
rule 10). `FB` below stands for `cargo check --target x86_64-unknown-freebsd`. Sizes are work hours of one agent
lane, including the checks above. The site counts are the inventory's at ADR-15360; the inventory is the live number.

| # | Lane | Crates | Classes (sites) | FreeBSD acceptance | Size | After |
|---|---|---|---|---|---|---|
| 1 | `v095-freebsd-test-utils` | new leaf crate holding `regia_test_utils::temp`; dev-dependency lines of `regia_core`, `regia_platform` | no site: a dependency change | `FB -p regia_core -p regia_platform --tests` | 2 | - |
| 2 | `v095-freebsd-input-evdev` | `regia_platform` (`evdev.rs` reader, `hid/`), `regia_input` | desktop 20, procfs 1, test 2 (23); the new reader is not a site | `FB -p regia_input`, then `FB -p regia` | 5 | - |
| 3 | `v095-freebsd-core` | `regia_core` | procfs 10, widen 3, fast-path 3, cgroup 2, test 14 (32) | `FB -p regia_core` and, after lane 1, `--tests` | 3 | - |
| 4 | `v095-freebsd-platform-services` | `regia_platform` (`services/`, `sleep.rs`, `process.rs`, `process_memory.rs`, `child_bind.rs`, `background.rs`, `platform/`) | procfs 21, syscall 7, fast-path 7, cgroup 6, test 21 (62) | `FB -p regia_platform` | 4 | - |
| 5 | `v095-freebsd-crash` | `regia_platform` (`native_crash.rs`, `stack_sampling.rs`), `regia_crash`, `regia_net` (`server_host/platform/`), `regia_framework` (`feedback/native.rs`) | crash 39 (the whole class), widen 3, test 9 (51) | `FB -p regia_platform -p regia_crash -p regia_net`, then `FB -p regia_framework` | 5 | 2, 4 |
| 6 | `v095-freebsd-net` | `regia_net`, `regia_net_soak`, `regia_detsim` | syscall 11, procfs 9, fast-path 5, widen 3, tooling 1, test 40 (69) | `FB -p regia_net -p regia_net_soak -p regia_detsim` | 5 | - |
| 7 | `v095-freebsd-render` | `regia_render`, `regia_pt`, `regia_terrain`, `regia_vfx`; the decision rows of `regia_dlss` and `regia_xess`; vendored `wgpu-hal` read only | gpu 47 (the whole class), linux-only 12, desktop 8, widen 6, procfs 1, test 51 (125) | `FB -p regia_render -p regia_pt -p regia_terrain -p regia_vfx` | 6 | - |
| 8 | `v095-freebsd-asset-watch` | `regia_asset`, `regia_asset_pipeline` | procfs 9, test 6 (15); the watcher question has no cfg site | `FB -p regia_asset`, then `FB -p regia_asset_pipeline` after lanes 2 and 9 | 4 | 2, 9 |
| 9 | `v095-freebsd-audio` | `regia_audio` | test 2 (2); the work is the ALSA dependency and thread priority | `FB -p regia_audio` with an `alsa.pc` in the sysroot (§ 5) | 3 | 2 |
| 10 | `v095-freebsd-platform-desktop` | `regia_platform` (`keymap.rs`, `os_drop.rs`, `window_backend.rs`, the desktop arms of `platform/`), `regia_ui` | desktop 32, test 2 (34) | `FB -p regia_platform -p regia_ui` | 4 | 2, 4 |
| 11 | `v095-freebsd-agent-framework` | `regia_agent`, `regia_framework`, `regia_app`, `regia`, `regia_physics`, `regia_script_lua`, `regia_templates`, `regia_viewer`; the decision row of `regia_steam` | widen 11, procfs 6, desktop 1, linux-only 1, test 74 (93) | `FB -p regia -p regia_agent` | 5 | 2, 7, 9 |
| 12 | `v095-freebsd-editor` | `regia_editor` | procfs 10, desktop 3, test 25 (38) | `FB -p regia_editor` | 5 | 8, 10, 11 |
| 13 | `v095-freebsd-cli-doctor` | `regia_cli`; `book/` and `docs/specs/125` doctor wording | tooling 6, procfs 2, test 18 (26) | `FB -p regia_cli` | 4 | 9, 11 |
| 14 | `v095-freebsd-samples` | `samples/*`, `spikes/hot_reload`, `regia_test_utils`, the test rows of `regia_procgen` and `regia_rules` | tooling 20, test 8 (28) | `FB --workspace --exclude xtask` | 3 | 12, 13 |
| 15 | `v095-freebsd-link` | no engine crate: a sysroot, the linker settings and one linked binary | no site | `cargo build --target x86_64-unknown-freebsd -p regia_cli` links on the Linux host | 2 | 13 |
| 16 | `v095-freebsd-box-bringup` | fixes found on the box, in whichever crate | no site | § 4 passes on the box, results in `docs/progress.md` | 6 | 1, then each lane as it lands |

The lanes hold 598 of the inventory's 722 table rows. The other 124 need no lane: 38 are `xtask`'s own (tooling 15,
test 23; ported when the tools are wanted on a FreeBSD host), and 86 have nothing to port (mention 34, ported 29,
vendored 14, android 5, and four `cfg(unix)` dependency tables). The 735 plain `unix` predicates are not rows: the
cross-check of each crate proves them.

A lane is done with a class when its rows in the regenerated inventory are gone or carry a FreeBSD arm: a widened
predicate in `crates/` names FreeBSD and moves to `ported` (rows under `samples/`, `spikes/` and `xtask/` keep their
`tooling` or `test` class whatever they name, and so do the decision rows); a site that keeps its Linux arm keeps
its row, and the work item's report says why (a fast path with a fallback, a Linux-only test, a decision). `FB` passing
is necessary, not sufficient:
lanes 3, 4, 6 and 7 and the first command of lane 5 pass `FB` today, because their Linux arms already have a
fallback; the work there is the fallback arms the inventory lists.

**Order and what runs in parallel.**

- **Wave 1, six lanes at once, no dependency between them:** 1, 2, 3, 4, 6, 7. Lanes 2 and 4 both edit
  `regia_platform`, in different files (`evdev.rs` against `services/`, `sleep.rs`, `lifeline.rs`); lane 3 stays in
  `regia_core`.
- **Wave 2, after lane 2 (the gamepad reader) has landed:** 5, 9, 10. Lane 2 is the one that unblocks the compile of
  every crate above `regia_input`, so it goes first when lanes are short. Lane 5 edits `regia_net` and
  `regia_framework` in files lanes 6 and 11 do not touch (`server_host/platform/`, `feedback/native.rs`).
- **Wave 3:** 8 and 11 in parallel, then 12 and 13 in parallel, then 14 and 15.
- **Lane 16** starts with step 0 of § 4 as soon as the box exists and lane 1 has landed, and runs each later step
  when the package in its command builds on the box.

That is about 66 work hours. With six lanes in parallel the code is three waves deep: about one calendar day when
build slots are free, driven by lanes 2, 11 and 12, which sit on the longest chain. The box run is separate and
needs the owner's FreeBSD machine.

**What each lane decides or changes.**

1. **test-utils.** `regia_core` and `regia_platform` use only the temp-directory helpers of `regia_test_utils`, a
   crate that depends on the whole engine. Moving `regia_test_utils::temp` into a leaf crate (re-exported from
   `regia_test_utils`, so no test changes its imports) lets `--tests` cross-check for FreeBSD from the first day,
   and shortens every seam-crate test build on every platform.
2. **input-evdev.** Implements `regia_platform::evdev::EvdevGamepads` (open `/dev/input/event*`, `EVIOCGID`,
   `EVIOCGNAME`, `EVIOCGBIT`, `EVIOCGABS`, non-blocking reads of `input_event`; rumble is typed unavailable, because
   FreeBSD's evdev accepts the force-feedback ioctls and does nothing with them), maps devices and buttons to
   `regia_input`'s gamepad events, and takes `gilrs` out of the FreeBSD build (`regia_input`'s target table and the
   `devices` feature's code). That part is in the tree; the raw-HID rows below are open. The layout comes from the
   SDL controller database the vendored `gilrs` already carries (`vendor/gilrs/SDL_GameControllerDB`): it keys a
   device by the evdev `input_id`, so its Linux rows are the candidates for FreeBSD's evdev devices; the box run
   confirms that per controller. Hot-plug by rescanning the directory on a timer until a `devd(8)` listener is worth
   having. Acceptance adds unit tests that feed recorded `input_event` bytes through the reader on every platform.
   The lane's inventory rows are the raw-HID seam (`regia_platform/src/hid/`, which lists devices from
   `/sys/class/hidraw` on Linux) and the SpaceMouse backend above it: FreeBSD has `hidraw(4)`, so the lane either
   gives the seam a FreeBSD arm or leaves the typed unavailable arm and says so.
3. **core.** `regia_core` sits below `regia_platform` and cannot call it, so its FreeBSD arms go in the crate's own
   `platform/` modules: page residency (`residency/` reads `/proc/self/maps`; FreeBSD has `mincore` and the
   `kern.proc.vmmap` sysctl), the per-thread CPU clock (`profiling/thread_clock.rs`: `CLOCK_THREAD_CPUTIME_ID` has
   the same name, so the arm widens), the executable's directory in `project_path.rs`. `memory/release.rs` keeps
   its glibc fast path (FreeBSD's allocator has no `malloc_trim`) and `residency/squeeze.rs` its cgroup read; both
   already fall back.
4. **platform-services.** The arms the foundation left typed unavailable where FreeBSD has an equivalent: battery and
   AC state (`hw.acpi` sysctls), `shutdown_listener` (FreeBSD's `shutdown(2)` refuses an unconnected socket, so the
   wake needs another mechanism), timer coalescing and the high-resolution sleep path (`clock_nanosleep`), CPU
   topology. The cgroup memory limit stays `None` unless the lane finds a per-process limit worth reading
   (`RLIMIT_AS`, `rctl`).
5. **crash.** One decision for all 39 `crash` rows: the in-process handler in `regia_platform::native_crash`
   (`crash-handler` has no FreeBSD backend), stack sampling for the hang reporter (`stack_sampling.rs` reads the
   signal context), the out-of-process minidump monitor in `regia_framework::feedback::native` (`minidumper`, a
   Linux and Windows dependency table) and the dedicated server's crash exit in `regia_net`. Choose between a
   signal handler of our own that writes a minimal report and going without native crash capture on FreeBSD; panic
   reports do not use this path. The crash relay's paths in `regia_crash` widen.
6. **net.** Socket options (`IP_DONTFRAG` against `IP_MTU_DISCOVER`, receive-timestamp and ECN control messages),
   the batched-I/O fast paths (`recvmmsg`/`sendmmsg` exist on FreeBSD; segmentation offload does not have the same
   interface, so the portable path stays), the route table reader (a routing socket or `sysctl` in place of
   netlink), interface statistics, the recorder sink's file flags.
7. **render.** GPU identification and driver probing (`gpu_select/uuid.rs` reads sysfs on Linux; on FreeBSD the
   Vulkan device properties are the only source until the lane finds a `sysctl` worth reading), present timing, the
   pipeline cache's paths, XR (stays unavailable, ADR-15360), DLSS and XeSS (stay off, ADR-15360). The vendored
   `wgpu-hal` is read, not edited; a needed change there is a vendor patch with its own ADR.
8. **asset-watch.** `notify` uses kqueue on FreeBSD: one open descriptor per watched file, and it loses changes.
   Regia watches project trees on FreeBSD by comparing listings instead (`regia_asset::hot_reload::ProjectWatcher`,
   ADR-16025). A scan of 10,501 paths takes 26 ms on the box (median; the slowest took 30 ms), and the watcher then
   waits 528 ms, which is 5 % of one core (the ignored test `perf_micro_file_scan`). Its inventory rows are the asset database's lock-owner and descriptor reads
   (`regia_asset_pipeline/src/db.rs`: `/proc/locks`, `/proc/self/fdinfo`), which need a FreeBSD arm or the typed
   unavailable value.
9. **audio.** `cpal`'s ALSA host through `alsa-lib` (§ 5); thread priority (`audio_thread_priority` has no FreeBSD
   path: `rtprio` or a typed unavailable arm); device names; the doctor rows it wants, handed to work item 13.
   `regia_audio` has no Linux-gated product code (two test rows): the lane is the dependency, the cross-check and
   the box run.
10. **platform-desktop.** Keymap (`xkbcommon` works the same), the AccessKit AT-SPI adapter, the virtual keyboard,
    file dialogs and portals, window icon and class. Most sites widen to the Linux or FreeBSD desktop row.
11. **agent-framework.** The agent's local transport (peer credentials: `LOCAL_PEERCRED` in place of `SO_PEERCRED`;
    no abstract socket names on FreeBSD), the agent's start-up idle probe and the framework's procfs reads,
    Linux-only tests in `regia_physics` (17 rows) and `regia_agent` (31 rows) that mostly need a wider predicate.
    The framework's native crash capture belongs to lane 5.
12. **editor.** Hot reload (shared-object naming and loading are the same ELF rules), play-in-editor child
    processes (parent-death binding is in the seam since the foundation), the package job, the application icon.
13. **cli-doctor.** A FreeBSD section title, the audio and `/dev/input` checks, the Vulkan loader check, the fix
    commands for FreeBSD's package manager, and the wording in the book: the `os_unsupported`,
    `os_arch_unsupported` and `os_too_old` rows of `book/agents/doctor.md` and the supported-host text of
    `book/user-guide/doctor.md` still describe the hosts from before ADR-15360 (the `os` row of
    `docs/specs/125-agent-onboarding.md` is already updated; the spec's FreeBSD rows for the new checks are this
    lane's). Packaging commands stay Linux-only until a FreeBSD export target is decided (ADR-15360, questions for
    the owner).
14. **samples.** The samples' own procfs reads (`lookdev` has most of them) move to `regia_platform` calls.
15. **link.** The foundation's cross-check stops before linking. This change unpacks a FreeBSD `base.txz` as a
    sysroot on the build host, sets the linker (`clang` with `--target=x86_64-unknown-freebsd14`, `--sysroot` and
    `-fuse-ld=lld`), links `regia_cli`, and records the settings in `docs/06-testing-and-ci.md` § 8.
16. **box-bringup.** Runs § 4 in order, files what fails against the owning change, and records the box (hostname,
    GPU, driver, desktop) in `docs/06-testing-and-ci.md` § 8.

**What is in the tree, and what is open.** A lane not listed has not started. "In the tree" means written.
Only what the library tests of § 4.1 reach has run on a FreeBSD machine.

| Lane | In the tree | Open |
|---|---|---|
| 2 input-evdev | the evdev reader, the pad mapping, `gilrs` off | raw HID and the SpaceMouse (typed unavailable) |
| 3 core | the thread CPU clock, refused symlinks (`is_nofollow_refusal`) | page residency |
| 4 platform-services | battery and AC state | `shutdown_listener`, timer coalescing, CPU topology |
| 6 net | socket options, receive buffers, the routing-table reader, resident memory | batched receive (the portable path runs) |
| 7 render | the `platform/freebsd.rs` seam, driver present times, pipeline-cache identity, the exit hook | sysfs-based GPU identification, the buffer cap of § 5 |
| 8 asset-watch | the listing scan | the asset database's lock-owner reads |
| 10, 12 desktop, editor | window identity, floating windows, the dynamic `std` check, process-tree tests | the AT-SPI adapter, file dialogs, the package job |
| 11 agent-framework | the local transport, the CPU name in reports | the start-up idle probe |
| 13 cli-doctor | doctor and `regia setup` name FreeBSD packages and the driver | export and packaging (undecided) |

## 4. Runtime test plan for the FreeBSD box

Run in this order. Record every result in `docs/progress.md` with the FreeBSD release, the GPU and driver, and the
desktop (X11 or Wayland). A step can run once the package in its command builds on the box; "Proves" names the lanes
whose FreeBSD code the step exercises. Run the steps with a `PATH` that holds no bash and no GNU tool
(`docs/04-conventions.md` § 8.3): a step that passes only with them installed has not passed.

Before step 0: install the toolchain pinned in `rust-toolchain.toml` with rustup, pkg-config, the Vulkan loader, a
Vulkan driver for the GPU and Mesa's software Vulkan driver, the ALSA library, and the X11 and Wayland client
libraries (the base system's `cc` is the C compiler); clone the repository.

| # | What | Command | Passes when | Proves |
|---|---|---|---|---|
| 0 | Seam unit tests | `cargo test -p regia_core -p regia_platform` | all pass, among them the six tests of `platform/freebsd.rs` (process record, process group, resident memory, sleep clocks, OS info, text cut at a NUL) and the lifeline tests (parent-death binding) | the foundation; needs lane 1, because until then these test targets pull the whole engine in through `regia_test_utils` |
| 1 | Doctor | `cargo run -p regia_cli -- doctor`, then `cargo run -p regia_cli -- doctor --json > doctor.json` | the OS row is ok and names the FreeBSD release; the CPU row shows a core count and a model; the Vulkan rows list the GPU and the software driver; no row fails with Linux-only wording or a Linux-only fix command | the foundation's doctor rows, work item 13 |
| 2 | Headless GPU tests on the software driver | `VK_ICD_FILENAMES=<the lavapipe manifest under /usr/local/share/vulkan/icd.d> cargo test -p regia_render --test clear --test headless_instance_reuse` | pass, on a CPU adapter | lane 7 |
| 3 | The same on the card | `REGIA_REQUIRE_ADAPTER=1 cargo test -p regia_render --test clear --test headless_instance_reuse` | pass; a test that cannot open the device fails instead of skipping (`docs/06-testing-and-ci.md` § 27) | lane 7 |
| 4 | A sample in a window | `cargo run -p hello_window -- --exit-after-frames 600`, then `cargo run -p hello_window -- --exit-after-frames 600 --simulate-suspend-every 120`, once in an X11 session and once in a Wayland session | a window opens, draws and exits with status 0; the surface comes back after each simulated suspend | lanes 2, 4, 7, 10, 11 |
| 5 | Boot timeline | `cargo run -p boot_probe -- --exit` | prints one `BOOT_PROBE {json}` line and exits 0 | lane 7 |
| 6 | System sleep | `cargo run -p hello_window`, suspend the box for a minute (`acpiconf -s 3`), wake it | the log has one `system woke after ... s asleep: recreating surfaces and audio` line with about the time slept, and the window draws again | the foundation's sleep clocks (`CLOCK_UPTIME` against the wall clock) |
| 7 | Audio device opens | `cargo run -p audio_lab -- --headless --exit-after-frames 600`, then `cargo run -p audio_lab -- --exit-after-frames 1200` | the headless tour exits 0; the windowed tour is heard on the default output and the log has no underrun or device error | lane 9 |
| 8 | Gamepad | plug in a controller, `cargo run -p input_lab -- --list-gamepads 20`, press every button and move both sticks | the controller is listed by name; every button and axis prints with the right label; unplugging and plugging it in again is reported | lane 2 |
| 9 | Editor starts | `cargo run -p regia_editor --bin regia-editor`, then `cargo test -p regia_editor --test editor_launch` | the editor window opens with its panels drawn; a file dialog opens and returns a path; the test passes | work items 10, 12 |
| 10 | Hot reload | `cargo test -p regia_editor --test hot_reload` | `hot_fixture_edits_keep_reflected_state`, `hot_fixture_removes_a_field_renames_a_system_and_survives_twenty_reloads` and `hot_fixture_reload_rebuilds_game_scripts` pass | work item 12 |
| 11 | Play in editor and parent death | start a play-in-editor session, then `kill -9` the editor process | the game process exits within a second and `ps` shows no orphan | the foundation's `procctl` binding, work item 12 |
| 12 | Asset watching at project size | `cargo test -p regia_asset -p regia_asset_pipeline`, then open a large project in the editor and save a source asset | the tests pass; the edit is picked up within about two seconds; an idle editor's `regia-file-scan` thread stays near 5 % of one core (`top -H -p <pid>`) | lane 8 |
| 13 | Netcode | `cargo test -p regia_net --lib -- socket port_map` (the FreeBSD socket and route-table tests; `--test dont_fragment` needs Linux namespaces and checks nothing here), then `cargo run -p net_game` as host and as client on the box | the tests pass; the client connects and plays | lane 6 |
| 14 | Whole workspace | `cargo test --workspace` | every failure is filed against a lane or accepted in an ADR | all |

Steps 6, 7, 8 and 9 need a person at the box (sleep, sound, a controller, a dialog); the others run over SSH. Steps 2
and 3 need no desktop session; step 4 onward does.

### 4.1 Results so far

FreeBSD 15.2 on amd64, 16 threads, 22 GB of memory, Radeon 680M without the `drm-kmod` driver (no `/dev/dri`), a
`PATH` without bash and without the GNU versions of the base tools (coreutils, grep, sed, make), Rust 1.99.0. Copies of the Linux BC texture kernels stood in for the missing ones
(§ 5); the tests below do not encode a texture.

| Crate, library tests | Passed | Failed | Ignored | Note |
|---|---|---|---|---|
| `regia_asset` | 784 | 2 | 2 | both failures fixed since (a resumed download, a Linux-only assertion); the 22 tests of the two modules pass in a second run |
| `regia_core` | 444 | 0 | 2 | |
| `regia_detsim` | 431 | 0 | 2 | one test left out, see below |
| `regia_input` | 196 | 0 | 0 | |
| `regia_platform` | 474 | 2 | 0 | both failures fixed since (the handle seal); a second run of the library and every integration test passes |
| `regia_test_utils` | 126 | 0 | 0 | |

In the first run `regia_net` stopped at a memory limit set for the test run.

A second run used the vendored encoder instead of copied kernels:

| Step | Result |
|---|---|
| `regia_platform`, library and integration tests | pass |
| `regia_asset`, `dev_source` and `content::http` modules | 22 pass |
| `regia_core`, library | 444 pass, 2 ignored |
| `regia_cli` build (the `regia` command, with the encoder) | builds and links |
| `regia doctor` and `regia doctor --json` | all checks pass, 8 warnings (software rasterizer, no display, no Android tools) |
| `regia_agent`, library | 3459 pass, 2 fail, 12 ignored; both failures fixed since (two log-sharing tests assumed a platform where log sharing is offered) |
| `regia_agent`, `protocol_transport` | 24 pass |
| `regia_net`, library (3 test threads) | 1685 pass, 2 ignored |
| `regia_render`, `clear` and `headless_instance_reuse` on lavapipe | pass |
| `hello_window`, `boot_probe`, `dedicated_server` build | build and link |
| `hello_window` and `boot_probe` without a display | stop when they create the event loop: neither `WAYLAND_DISPLAY` nor `DISPLAY` is set (step 4 of § 4 needs a desktop session) |
| `regia_editor` build | not run: the box had no network and the crates were not downloaded yet |

The rest of the workspace's tests and the steps of § 4 that need a desktop session have not run on the box.

The timing test of the file watcher's listing scan read 10,501 paths in 26 ms (median; slowest 30 ms), which makes the
pause before the next scan 0.53 s.

What the run found beyond that:

- **The compiler wrapper `.cargo/remap-rustc` needed bash,** so nothing compiled. It is a POSIX `sh` script now.
- **`/dev/fd` always holds 0, 1 and 2 and nothing else** unless `fdescfs(5)` is mounted, so the handle seal
  (`regia_platform::process`) saw no descriptor and child processes inherited the engine's. The list comes from
  `kern.proc.nfds` and `fcntl(2)` now.
- **Loopback socket buffers are small.** A 300 kB answer does not fit in them as it does on Linux, so a host that serves
  one connection at a time stays in its write while the client holds the connection. A content download that was
  refused a range now closes that answer before it asks again.
- **Building needs memory.** One `rustc` takes up to 3 GB, and the kernel stops processes once the swap partition (1 GB
  on this box) is full. Use `CARGO_BUILD_JOBS=3` with 22 GB.
- **`regia_detsim`'s `a_u32_cap_far_above_the_ids_used_stays_small` filled about 21 GB** on every system, because it
  reserves id `u32::MAX` and the tables were dense up to the highest reserved id. The kernel stopped it and cargo here.
  Reserved ids above 2^20 are map entries now (ADR-16069), so the test needs no more memory than its neighbors.

Packages to install for a build and a run: `pkgconf`, `alsa-lib`, `libxkbcommon`, `wayland`, `vulkan-loader`,
`mesa-dri` and `curl`. A graphics card needs `drm-kmod` on top, and a controller a `devfs.rules(5)` entry that opens
`/dev/input/event*`.

## 5. Backends (decided in ADR-15360)

- **Gamepads: evdev.** FreeBSD exposes game controllers as evdev devices under `/dev/input` (`hgame(4)`,
  `xb360gp(4)`, `ps4dshock(4)`), with the same `input_event` layout and ioctl set as Linux
  (`/usr/include/dev/evdev/input.h`). The reader lives in `regia_platform::evdev`; `regia_input` maps devices and
  buttons. `gilrs` is not used on FreeBSD: its FreeBSD backend reports no devices, and it brings `libudev` and the
  `nix` feature that does not compile (§ 1).
- **Audio: ALSA through `alsa-lib`.** `cpal 0.18` builds its ALSA host for FreeBSD and has no OSS or sndio host.
  FreeBSD's own sound system is OSS (`sound(4)`), so `alsa-lib` is a library the user installs, and whether its
  default device reaches the sound card without configuration is step 7 of § 4. `alsa-sys` finds the library with
  pkg-config, so a FreeBSD build needs `alsa.pc`: on the box from the installed library, on a cross-check host from
  a sysroot that has it (`PKG_CONFIG_ALLOW_CROSS=1 PKG_CONFIG_SYSROOT_DIR=<sysroot>
  PKG_CONFIG_LIBDIR=<the sysroot directory holding alsa.pc>`).
- **Windowing and GPU: no Regia change for the base path.** `winit 0.30` builds its X11 and Wayland backends for
  FreeBSD and `wgpu 30` its Vulkan and GLES backends; `regia_platform`'s Linux desktop module is the Linux and
  FreeBSD desktop module since the foundation.
- **The largest buffer on Mesa: capped as on Linux** (ADR-16069). The vendored `wgpu-hal` caps `max_buffer_size` at
  `i32::MAX` for every GPU but NVIDIA's on Linux, Android and FreeBSD, because of Mesa (`src/vulkan/adapter.rs`).
- **BC texture encoder: the x86_64 Linux kernels** (ADR-16069). `intel_tex_2 0.5` links prebuilt ISPC kernels from its
  own package and publishes none for FreeBSD. The vendored copy (`vendor/intel_tex_2`) maps `x86_64-unknown-freebsd` to
  the x86_64 Linux archive, whose objects import only `abort`, `memcpy` and `puts`;
  `cargo test -p regia_asset_pipeline --test bc_kernel_symbols` checks that on every host. A cross-check does not show
  a missing archive: `cargo check` does not read native libraries. The crate's ASTC module is not built on FreeBSD;
  Regia encodes ASTC with `ctt-astcenc`.
  The `regia` command links on FreeBSD with this mapping; the editor has not been built there yet.
- **File watching: a listing scan behind the `notify` trait,** not kqueue (ADR-16025).
- **Not on FreeBSD:** the Steam client integration, DLSS and XeSS (owner's order); XR and store packaging
  (proposed in the ADR).
