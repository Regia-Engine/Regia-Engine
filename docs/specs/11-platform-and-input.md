# Spec 11 — Platform (`regia_platform`) and Input (`regia_input`)

## 1. Event loop and windows

- `PlatformPlugin` installs the app runner: creates a winit `EventLoop`, implements
  `ApplicationHandler`, and calls `app.update()` once per redraw (`about_to_wait` → `request_redraw`
  → `RedrawRequested`).
- `Window` component on an entity (primary window entity created at startup from `WindowSettings`):
  title, logical size, `WindowMode { Windowed, BorderlessFullscreen, ExclusiveFullscreen(VideoModeRequest) }`
  (borderless uses the monitor `monitor: Option<MonitorSelector>` resolves to, `Current` by default, at its
  desktop mode, and always names that monitor's handle, never `Borderless(None)`; ADR-14603; exclusive switches
  the requested or current monitor to the closest video mode it offers, `choose_video_mode`, and falls back to
  borderless with a recorded reason on Wayland and Android, ADR-10274; `Monitors` lists the
  monitors and their modes; `FullscreenOutputs::next_size` and `size_on` give the physical size the next
  borderless or exclusive switch will produce, per monitor, from `Startup` on, ADR-20134), `present_mode` (`Vsync`
  default, `VsyncRelaxed`, `Immediate`), resizable, decorations, `cursor_visible`,
  `cursor_grab: None|Confined|Locked`, `cursor_image: Option<CursorImage>` (a custom RGBA8 OS
  cursor up to 256×256 with its hotspot, desktop only; `None` is the system's default arrow, and
  there is no named cursor-icon set; ADR-16514), `ime_enabled`, and `app_id` (set at
  creation only). There is no position field and no minimum size. `physical_size` and
  `scale_factor` are read back from the OS; a value written on the component is replaced on the
  next create or resize and is not an override (ADR-5070).
  Changes to the component apply to the OS window in `PostUpdate` (`apply_window_changes`), which is
  pinned to the main thread with `NonSendMarker`: winit's window setters post to the event-loop
  thread and block off it, so a task-pool thread would deadlock the frame loop on Windows.
  `CursorGrab::Locked` is not supported by winit 0.30.13 on X11 (including Xwayland) and is applied as `Confined` there. On Windows (winit clips the cursor to a 1×1 rect) and Wayland, `Locked` is tried first and the plan steps to `Confined` only when `Locked` returns `NotSupported`; a transient refusal (`Os`, `Ignored`, for example an unfocused window) is returned as-is and the original mode is retried. winit 0.30.13 answers `Locked` and `Confined` alike on Wayland (both `NotSupported` without `zwp_pointer_constraints_v1`, both `Ok` with it) and returns before the compositor accepts the lock, so a compositor refusal of the lock alone is not reported: `cursor_grab_effective=locked` means the lock was requested from the compositor. `CursorGrab::Confined` is not supported on macOS and is applied as `Locked` there. The fallback seam lives behind `platform/<os>.rs` (`plan_cursor_grab`, `resolve_cursor_grab`, `apply_cursor_grab`; ADR-11565). Every grab request ends in a working mode or a typed `CursorGrabError` (`cursor_grab_not_supported`, `cursor_grab_os_error`, `cursor_grab_ignored`), never a silent no-op. `CursorGrabState` on the window entity (and `window.get` / `window.set` in the agent protocol) exposes the effective mode (`cursor_grab_effective`), backend (`cursor_grab_backend`), fallback code (`locked_fallback_confined` / `confined_fallback_locked`), typed error (`cursor_grab_error`) and release-hold flag (`cursor_grab_held`). Transient OS refusals stay pending and are retried on a later frame; final `NotSupported` refusals (such as Android) record the error without retrying every frame. These fallbacks (`locked_fallback_confined` on X11, including Xwayland, and `confined_fallback_locked` on macOS) are the limit of winit 0.30.13, not a missing engine path: X11 has no separate locked grab, and macOS has no confine. The seam's fallback table is the shipping behavior.
- `CursorRelease` (resource, ADR-7349): while true, `apply_window_changes` asks the OS for a free,
  visible cursor on every window whatever its `Window` component says — the hold is applied once and
  a game that re-writes its grab (every frame, or on focus churn) makes no OS call while it is on.
  The components keep the game's own `cursor_grab` and `cursor_visible`; when the resource turns
  false, the components' current values are re-applied on the next `PostUpdate`. The Steam overlay
  holds it while open (`SteamSettings::release_cursor_on_overlay`, spec 24 § 2).
- Multiple windows: every `Window` entity becomes an OS window on desktop (ADR-14074). The primary
  window is still the one created at startup from `WindowSettings` and marked `PrimaryWindow`. Any other
  `Window` entity is given its own visible OS window and window id on the next frame, before `PostUpdate`, so
  `apply_window_changes` and `WindowHandles` see it; `WindowReveal` applies to the primary only. A `Window`
  that does not yet have a handle is skipped by `apply_window_changes` until that frame. The renderer
  creates a surface for each new handle and drops the surface of each removed one in `PreUpdate`, so a
  window opened or closed during play, before or after a suspend and resume, is painted or released on the
  next frame. Removing the component or despawning the entity closes that OS window. A platform with one
  fixed window (Android, iOS) keeps the primary OS window only: a further `Window` gets `ExtraWindowRefused`
  (`window_extra_fixed_platform`) and one warning, and is not created. A failed desktop create gets
  `window_extra_create_failed` the same way. Neither is retried until the game removes the component.
  `window.get` lists the extra windows with their refusal (`extra_windows`). Closing a non-primary window
  does not exit (`ClosePolicy::exit_on_primary_close` applies only to the primary), and nothing closes it by
  default: the game despawns the entity on that window's `WindowCloseRequested`. Input, focus loss and
  `pause_on_focus_loss` treat the app as one window, the screen-reader adapter stays on the primary, and a
  stage change carries the primary only (ADR-14074 Consequences). Runtime games normally use one.
- Window events become ECS events: `WindowResized`, `WindowScaleFactorChanged`, `WindowFocused`,
  `WindowOccluded` (one per change of the OS occlusion report; the state is on the window's
  `WindowOcclusion`, ADR-14501), `WindowCloseRequested` (default handler exits app when primary window
  closes; games can intercept to show "quit?" dialog), `FileDropped` (desktop), `ImeEvent`.
- A game writes `FocusWindow { window }` to ask the OS to focus a window (winit `focus_window`, once per
  window per frame; the OS may refuse, ADR-14501).
- Windows: a new window takes the executable's icon group 1 (title bar, taskbar, Alt-Tab) when the exe
  has one and the window has no icon yet (ADR-14501).
- Raw window handles exposed to the renderer through the `WindowHandles` resource (entity →
  `Arc<winit::Window>`; ADR-5610: there is no `RawHandleWrapper` type).

### Runner diagnostics (v0.5.1, ADR-7965)

The runner starts unfocused until an OS focus event. Before each update it publishes
`regia_app::RunnerState`: focus, all-window occlusion/zero size, stalled redraw delivery,
repeated surface refusal, and the configured hidden/frozen/idle period. These observations
are distinct from a host's optimistic visibility policy. Winit wait-start timestamps measure
actual event sleep; `App::record_event_wait` attributes it to `FramePhases`' appended
`event_wait` phase rather than `outside_update`. Phase totals retain the wait exactly once.
Hidden deadlines are frame-start-relative, including the update's work; early event wakes
still obey the existing throttle due check. Telemetry and the existing telemetry agent methods
expose these optional diagnostics; see `book/user-guide/telemetry.md`.

After all desktop game windows lose focus, continuous updates wake at the shorter of
the configured fixed step and throttle period (1 ms minimum) while the OS reports the
surface visible. The runner publishes `surface_access` on every update. On a background
presentation deadline, `poll` permits a zero-timeout acquire for Linux Vulkan Immediate or
Mailbox. FIFO and FIFO-relaxed keep the last image because present itself may wait. Between deadlines,
`skip` services the application without acquiring an image. If a presentation update overruns
the service period, subsequent updates skip presentation for this focus loss. Regaining focus restores
`normal`. Explicit occlusion uses the hidden cadence, and a deferred first present and
mobile suspend/resume follow their existing lifecycle rules (ADR-15942). When every window is
occluded, minimized, or holding an occluded acquire, present-skip takes precedence over unfocused
polling: `surface_access` stays `skip` with no acquire calls until the window becomes visible or
focused, and `CurrentSurfaceTexture::Occluded` is not counted in `surface_errors.other` (ADR-16484).

## 2. Application lifecycle (critical for Android)

`AppLifecycle` resource + `LifecycleEvent` events: `Started`, `Suspended`, `Resumed`, `WillTerminate`,
`LowMemory`.

| winit callback | Regia Engine behaviour |
|---|---|
| `resumed` (first time) | create windows, emit `Started` + `Resumed`; renderer creates surface |
| `suspended` | emit `Suspended`; **renderer drops surfaces** (keeps device & resources); audio pauses output stream; gameplay `Time` pauses; autosave hook runs (`regia_framework::SavePlugin` saves once on the `Suspended` edge, in the `Lifecycle` schedule, while a level is played (ADR-17810); there is no `SaveGameAutosave` event, ADR-5610) |
| `resumed` (again) | recreate surfaces, resume audio, unpause time |
| `memory_warning` | emit `LowMemory`; the renderer signals GPU memory pressure (`gpu_health`, source `os_low_memory`) and world streaming trims (ADR-5610: the asset server keeps no cache of unreferenced assets to drop) |
| app exit (`exiting`) | the clean exit (ADR-188): stop background GPU work, leave fullscreen, wait for GPU idle (bounded), then `Suspended` + `WillTerminate` (surfaces drop; flush logs, save settings), then the world (renderers and every GPU object; the runtime renderer is freed on a helper thread while the world clears, ADR-196) and the device drop, then the pipeline cache is written. Each step is time-boxed and logged. The OS windows leave fullscreen and are hidden when the exit starts (ADR-11044; ADR-10973 hid them after the surfaces dropped); the world drops resource by resource, a drop past 500 ms is named in the log, and the teardown runs to its end by default (a drop may be a save). Only a host that sets `CleanExitSettings::world_drop_deadline` has a world teardown past it end the process at the end of the process, with a failure code (`watchdog_exit_code`, default 5, never 0) |

An app-requested desktop exit starts this clean teardown from `about_to_wait`, after the
turn's frame. The loop then dispatches window-destruction events for at most eight turns
before returning (ADR-10907). An OS-requested termination still uses `exiting`; iOS keeps
its platform process-exit seam (ADR-11277).

Desktop: a reported occlusion or minimize skips acquire and present and keeps the frame at the cap (or 60 Hz when uncapped) so fixed steps keep their rate (ADR-16437). A zero-sized window or a stalled redraw (missing Wayland frame callback, ADR-8170) still runs at the throttled rate. Minimizing does not suspend. *(batch v020, ADR-213 Steam Deck)*: on Linux the runner detects system
sleep (a `CLOCK_BOOTTIME` vs `CLOCK_MONOTONIC` gap of 2 s or more) and runs `Suspended` then `Resumed`, so a Deck that sleeps recreates
its surface and restarts audio like Android does. Pausing on focus loss is the project setting
`pause_on_focus_loss` (`[runtime]` of `Regia.toml`, default off, ADR-7070): `regia_platform::PauseOnFocusLoss` sets
`Time::paused` when the primary window loses focus and clears it on focus gain, lifting only a pause it set itself.
Focus loss also releases held keys and buttons and cancels live touches (`regia_input`).
The editor has its own loop and paints no hidden window at all (ADR-16811, `docs/specs/19-editor.md` § OS windows). The
vendored winit sets the X11 taskbar state and owner of a tool window before its first map
(`WindowAttributesExtX11::{with_skip_taskbar, with_transient_for}`, `vendor/winit/REGIA-PATCHES.md`).

## 3. Android specifics

- Entry: user project's `android/` crate is a `cdylib` named `main` with
  `#[unsafe(no_mangle)] fn android_main(app: AndroidApp) { regia::run_android(app, game::plugin()) }`
  (macro `regia::android_main!(MyGame)` generates it).
- Uses **GameActivity** (`android-activity` feature `game-activity`, winit `android-game-activity`).
- `AndroidApp` stored as a resource (`AndroidAppHandle`, an ordinary `Clone` resource: `AndroidApp` is
  `Send + Sync`, ADR-5610) for JNI/asset access.
- Assets: `assets://` VFS mount reads from the APK via `AAssetManager` (`ndk::asset`). Pak files are
  stored **uncompressed** in the APK (`noCompress` in Gradle) so they can be streamed with seeks.
- Paths: `user://` → `app.internal_data_path()`; `cache://` → cache dir via JNI `getCacheDir`.
- Soft keyboard: `show_soft_input`/`hide_soft_input` via android-activity when a UI text field gains
  focus; text arrives via GameTextInput → `ImeEvent`.
- Display cutouts/safe area: query `WindowInsets` via JNI on resume and on config change; expose
  `SafeArea { left, top, right, bottom }` resource in physical pixels.
- Orientation: from `Regia.toml` (`landscape`, `portrait`, `sensor_landscape`, ...) → manifest.
- Back button: `BackPressed` event; while `ClosePolicy::back_closes_primary` is true (the default) it
  also sends `WindowCloseRequested` for the primary window; a game that handles back itself turns the
  policy off (ADR-5610: there is no per-event "handled" flag).
- Vibration (`Haptics::vibrate(duration, amplitude)`) via JNI `VibratorManager` (Tier 1, simple).
- Thermal status (Tier 2): `PowerManager.getCurrentThermalStatus` → `ThermalState` resource for
  dynamic quality scaling.
- Keep screen on while playing via window flag `FLAG_KEEP_SCREEN_ON`, set from code with the
  `KeepScreenOn` resource, or from the project with `[runtime] keep_screen_on = true` in `Regia.toml` (ADR-7070).

**iOS** (test bring-up, ADR-10442): lifecycle, safe area, touch and keyboard, game controllers, the audio session and
sandbox paths are in `specs/140-ios.md` §§ 3-7.

## 3a. Frame pacing (N12, ADR-1942)

A frame starts on a display vsync and stays on screen for a whole number of vsyncs, the swap interval,
so a phone shows even frames instead of bursts. `regia_platform::frame_pacing` holds a pure model over
nanosecond timestamps (`PacingModel`, `simulate`) and the live parts around it.

- **Ticks.** A platform with a tick source feeds `VsyncTicks`; on Android a `regia-vsync` thread with its
  own looper re-posts `AChoreographer_postFrameCallback64` (`postFrameCallback` before API 29) and stops
  posting while the app is suspended. Other platforms have no source and stay on `FramePacing`.
- **Period.** The lower quartile of the last 16 tick intervals. A skipped tick only lengthens an interval.
- **Swap interval.** The smallest that holds the software cap (a cap is never exceeded, so 45 fps on 60 Hz
  is 30). It rises when frames run over, straight to where the frame fits, and falls after 60 frames fit
  a lower interval with 12.5 % to spare, straight to the shortest slot the costliest of them fits (ADR-2320); that wait doubles, up to 960 frames, when a drop bounces. It stops at
  the fewest vsyncs whose slot holds 50 ms (20 fps), on any panel rate; only a forced interval is limited to 8. A refresh-rate change keeps the slot's duration.

- **Waiting.** After `App::update` the runner waits for the planned tick, for at most its slot plus a
  vsync (1 s at most). Three timeouts in a row (the display off) hand frames back to the software cap until a tick
  arrives. A hidden window or `LoopMode::Bench` does not wait for ticks.
- **The compositor.** While the slot is longer than one vsync of the panel's own rate,
  `ANativeWindow_setFrameRate` (API 30) suggests the slot's rate, so a 120 Hz panel can settle on a
  multiple of it. The panel may follow: the ticks slow, the interval falls to 1 and the hint stays, because
  clearing it would send the panel straight back. The model remembers the panel's own period. A hint
  clears after frames fit the next shorter slot on the panel's grid under the same rule as a lower
  interval (the cap permitting), and the slot is kept across the change. A forced `Interval(n)` counts
  vsyncs of the panel's own rate.
- **Frame cost (ADR-2320).** What `Auto` compares with a slot is the frame's work: its time from start to
  end less the time it sat blocked in the swapchain (acquire and present), which the renderer reports with
  `note_swapchain_wait`. That blocking is the display queue draining at the rate pacing chose; counting it
  made every slow slot look full, and with a compositor that follows the rate hint the interval rose until
  frames took two slots of the 20 fps limit (both test phones, 10-15 fps). A frame blocked for more than an
  eighth of a vsync is *held*: if it missed its slot's tick it starts at once on that tick, and it counts in
  `PacingStats::held`, not `late`. `FramePacingSettings::cost = PacingCost::Frame` restores the v0.2.10 model.
  `simulate` can put a stand-in swapchain (`SwapchainSim`) in front of the model.
- **Hint (ADR-2339).** `FramePacingSettings::hint` picks the rate sent to the compositor. `Double`, the
  default, asks for the slowest whole divisor of the panel's rate that still gives each frame two vsyncs or
  more on the panel's grid (a slot of `n` panel vsyncs as `n / d` vsyncs of `d`, `d` the largest divisor of
  `n` up to `n / 2`; nothing when `d` is 1). A phone's display queue holds two of the app's buffers, so a
  frame needs about two latches, and the wait for them lands inside the frame (the buffer comes back from
  acquire with a fence): the Fairphone 5 ran at half the panel's rate under every setting, so the
  ADR-1942 hint, the slot's own rate, halved the rate it chose. `Slot` keeps that hint; `Off` sends none.
- **Probes (ADR-2339).** A frame's cost can grow with the slot it is given: the Fairphone 5's frames cost
  29 ms unpaced and 51 ms at a 15 Hz slot, outside acquire and present (clocks that fall when paced frames
  leave the phone idle, or GPU waits tied to the display's rate). Such a cost never fits a shorter slot on
  paper, so the slot cannot come down after a start-up stall. With `PacingCost::Work`, when the slot was
  raised by a frame at least a third costlier than the current frames and those still do not fit the next
  shorter slot, the model tries that slot after a hold anyway: one step down the interval or the panel's grid.
  For up to 120 frames, or until 8 in a row fit, a frame that misses its tick starts at once on it (an idle
  wait would keep the clocks down) and over-budget frames do not count towards a raise. If the frames then
  fit, the slot stays; otherwise the raise goes back to the slot the probe left (asking the compositor
  again when that is off the current ticks' grid), counts as a bounce (the hold doubles) and the raising
  frame becomes the new reference, so a cost that does not grow is probed once. `PacingStats::probes`
  counts them; `PacingCost::Frame` never probes. `PacingSim::stretch` makes a simulated frame's work grow
  into that fraction of the idle time of recent frames. The "frame that raised the slot" is never below a slow
  mean of the cost at the raised slot (ADR-10907), so work that grew at the longer slot is still probed, and a
  raise needs eight over-budget frames in a row or more than half of the frames over (it was four, or a
  third): a burst of hitches never raises the interval.
- **Start (ADR-5946).** A paced frame is released when its tick is due on the grid of the real ticks (the tick's
  time plus a slowly following delivery delay), whether the tick's callback has run or not, and never before
  (`FrameSteadyStart::grid`, default on; off is ADR-5461's release when the callback is seen). A tick is predicted
  only one slot past the newest real tick. A tick that is not a whole number of periods after the last one moves the
  frame's slot onto the new grid (`PacingModel::set_grid_follow`: a 120 Hz panel that gives the app 60 Hz ticks moves
  them by half a period). The runner drains a full display queue after 2 held late starts in a row
  (`FrameSteadyStart::drain_run`; ADR-5564's 8 for a new model). `FrameSteadyStart::start_offset_ns` (default 0)
  moves the start against the tick's due time. A change of refresh rate keeps the slot; where that would round it
  up to a longer one (25 ms of 120 Hz ticks is 33 ms at 60 Hz), the model takes the shorter slot as an ADR-2339 probe
  and goes back only if the frames do not fit.
- **Control.** `FramePacingSettings { mode, cost }` (`Auto`, `Off`, `Interval(n)`; `Work`, `Frame`),
  `pacing.get`, `pacing.set`, `pacing.simulate`, `pacing.trace` (the last 1024 frames as the pacer saw them);
  `FramePacingReport` holds the numbers.

## 4. Virtual file system

`Vfs` resource with mount points. The table is where content lives; cooked assets are read by
`regia_asset::AssetServer` (dev cooked cache and shipping paks), not through `Vfs`. The `Vfs`
`assets://` mount on desktop is `$REGIA_ASSETS`, else `<exe dir>/assets`, else
`$CARGO_MANIFEST_DIR/assets`; `config://` is its `config` folder. `Vfs::mount_pak(point, pak)` mounts a `.fpak`
read-only: each manifest path of the pak is a file (its stored bytes, decompressed; a leading `assets/` segment is
dropped, so a game pak mounted at `assets://` serves `assets://textures/rock.ktx2`), path prefixes are directories.
The reader lives in `regia_asset`, which installs it as `regia_platform`'s pak opener (`AssetPlugin`, or
`regia_asset::install_vfs_pak_mounts`); without it `mount_pak` returns `Unsupported`, and a file that is not a pak is
`VfsError::PakOpen` (ADR-7232). Agent methods: `window.get`/`window.set` and `vfs.mounts`/`exists`/`list`/`read`/
`mount_pak` (`book/agents/window-and-vfs.md`).

| Mount | Desktop dev | Desktop shipping | Android |
|---|---|---|---|
| `assets://` | `<project>/.regia/cooked/<platform>/` | `<exe dir>/content/*.fpak` | APK `assets/content/*.fpak` |
| `config://` | `<project>/config/` (cooked copy) | inside pak | inside pak |
| `user://` | `dirs::data_dir()/RegiaEngine/<exe stem>/` (ADR-2252) | same | internal storage |
| `cache://` | `dirs::cache_dir()/...` | same | cache dir |
| `logs://` | `user://logs` | same | same |

API: `Vfs::read(path) -> impl Future<Output = Result<Arc<[u8]>>>`, `read_sync`, `open_stream` (seekable
reader), `write_atomic` (temp file + rename; `user://` and `cache://` only), `exists`, `list_dir`.
`Vfs::read` calls `read_sync` before it returns, so the future is already complete and the read
runs on the caller, including a frame that only constructed the future. `open_stream`,
`write_atomic`, `exists` and `list_dir` run on the caller as well. This crate does not schedule
VFS IO on an `IoPool` (ADR-5070). Path type `VfsPath` validates mount + normalised relative path (no `..`).
Symbolic links (audit v0.2.12): `user://`, `cache://` and `logs://` refuse any path through a symbolic link
(on Windows, any reparse point) below their root with `PermissionDenied`, and `write_atomic` creates its temp
file exclusively, so a link planted in a save or cache folder cannot move reads or writes outside it. The root
itself may be a link. Packaged `assets://` and `config://` follow links (`DirMount::without_symlinks` opts a
read-only mount in).

## 5. Misc platform services

`Clipboard` (desktop: arboard; Android: JNI ClipboardManager, Tier 2), `open_url`, `system_locale()`,
`OsInfo` (os, version, device model, total RAM, CPU count), `PowerState` (Tier 2, not implemented), the
title (`Window::title`, applied by `apply_window_changes`; there is no separate `set_title`) and
`request_user_attention` (a `WindowHandles` method) (ADR-5610).

Installed ICC color profiles (`regia_platform::icc`, ADR-16019): `installed_icc_profiles()` scans the OS's profile
folders (`platform/<os>.rs`), bounded in depth, files and entries. A profile is listed only when its `acsp` signature,
size field, device class and any stored profile ID agree with the file; others are returned with a reason. Android, iOS and
the web list none. The engine does not apply a profile. Agent method: `platform.icc_profiles`.

Start-up services (ADR-16006):

- **Open-files limit** (`regia_platform::open_files`, behind `platform/unix/open_files.rs`): at start
  `PlatformPlugin` and the editor raise the soft `RLIMIT_NOFILE` to `min(hard, 8192)` (macOS also caps it at
  `OPEN_MAX`, 10240) on Linux, macOS and FreeBSD; a no-op elsewhere. A soft limit below 256 after the raise
  refuses the launch.
- **Launch refusals** (`regia_platform::launch_refusal`): a launch that cannot start prints one line naming the
  reason to stderr and logs it at `ERROR` under target `regia_platform::launch` with its code
  (`instance_locked`, `no_usable_gpu`, `picked_backend_failed` (ADR-16870), `too_few_file_handles`,
  `safe_mode`), then exits with status 3. No panic, no blank window.
- **Panic log folder**: `crash::default_crash_dir()` is the settings folder's `logs` (`logs://`), never the working
  directory; the panic hook falls back to it when no folder was configured, and the `regia` CLI installs the hook.
- **`--no-update-check`** (`regia_core::update_check`): the flag (game launch arguments, `regia-editor`, `regia`)
  or `REGIA_NO_UPDATE_CHECK=1` turns off every network update check for the run.

`OsAccessibility` (ADR-16831): the OS high contrast, text size and reduced motion, each `None` when the platform does not
report it, plus an optional simulated value that wins. `OsAccessibilityWatcher` follows them for a window without
blocking the event loop: the desktop portal on Linux, `SystemParametersInfoW` and `WM_SETTINGCHANGE` on Windows, the
`NSWorkspace` display options on macOS. Android reads its configuration at the resume, focus and configuration hooks.
iOS and the web report nothing yet. A headless app never asks the OS.

## 6. Input — raw devices (`regia_input`)

Resources updated in `PreUpdate`:
- `Keyboard`: three sets of physical `KeyCode` names (`held`, `just_pressed`, `just_released`), filled
  from `KeyboardInput.physical_key`. Logical keys stay on that message (`logical_key`) and are not stored
  on the resource. `pressed`, `just_pressed` and `just_released` take the physical name.
- `Mouse`: buttons, position (window, physical px as the platform reports; divide by the window scale for logical), delta (raw device motion, accumulated whether or not the cursor is locked),
  wheel (lines/pixels normalised). `InputSource::MouseWheel` is one button press per whole notch, with a released fixed step between pulses of the same direction. `InputSource::MouseWheelAxis` reads this frame's wheel in lines, once, on the frame's last fixed step (ADR-16514).
- `Touches`: active touches with id, start/current/previous position, phase, pressure (always 1.0 for now: the platform event carries none); gesture
  recogniser (tap, double tap, long press, swipe, pinch, two-finger pan) emitting `GestureEvent`.
- `Gamepads`: per-pad `GamepadId`, name, standard layout buttons/axes (`South/East/West/North, L1/R1,
  L2/R2 analog, sticks, dpad, Start/Select/Mode`), connection events, rumble.
  Elements the standard layout does not name arrive as `GamepadAxis::Raw(code)` and
  `GamepadButton::Raw(code)`. Android, iOS and the web report only the standard layout (ADR-16514).
  - Desktop backend: gilrs; on FreeBSD the evdev reader of `regia_platform::evdev` (ADR-15360, states `evdev*` in
    `InputDeviceStatus`, ADR-16823), without rumble and without raw elements.
  - Android backend (`poll_android_gamepads`, winit 0.30): device discovery polls `InputManager`.
    Buttons arrive as winit key events whose physical key is `Unidentified(Android(<akeycode>))`; the
    runner writes the numeric code as a `NativeKeyInput` message next to the `KeyboardInput`, and the
    backend maps the `AKEYCODE_BUTTON_*` family (96–110) from that number. Parsing the key text
    (`android_keycode`, hex `0x0060` as winit prints it, or decimal) is only a fallback for hosts that
    inject `KeyboardInput` alone. Buttons are applied to the first connected pad, because winit does not
    expose the Android device id. Axes (ADR-16084): the GameActivity native glue forwards only
    touchscreen motion events, so joystick motion never reaches winit. The generated `RegiaActivity`
    records joystick `ACTION_MOVE` events in `dispatchGenericMotionEvent` (then passes them on, so the
    framework still turns the hat into D-pad keys), keeps the latest value and `MotionRange.getFlat()`
    of each axis per device, and `regia_platform::native_pad_axes` polls the snapshot over JNI (every
    frame while a pad is connected, every 30 frames otherwise). `regia_input::pad_axes_from_native`
    maps `AXIS_X`/`AXIS_Y` to the left stick, `AXIS_Z`/`AXIS_RZ` (or `AXIS_RX`/`AXIS_RY` on a device
    without the Z/RZ pair) to the right stick, the larger of `AXIS_LTRIGGER`/`AXIS_BRAKE` and of
    `AXIS_RTRIGGER`/`AXIS_GAS` to the analog triggers, and `AXIS_HAT_X`/`AXIS_HAT_Y` to the D-pad axes,
    with every Y flipped up-positive. Readings inside the device's flat are 0 (the device dead zone,
    as gilrs applies on desktop); the action layer's dead zones apply on top. Axes are attributed to
    their own device id. A shim without `regiaPadAxes` (a project generated before the change) falls
    back to joystick-shaped touch reports for the left stick. akeycode 104/105 still give the digital
    `LeftTrigger`/`RightTrigger` buttons. The D-pad is not mapped to pad buttons (it arrives as arrow
    keys; the hat is the `DPadX`/`DPadY` axes). Rumble uses `InputDevice.getVibrator()`
    (`regia_platform::gamepad_rumble`). Desktop gilrs still has the full layout.
  - The generated activity turns off the default focus highlight (theme
    `android:defaultFocusHighlightEnabled=false` and `View.setDefaultFocusHighlightEnabled(false)` on
    every view of the window), so a key or D-pad press before launch no longer leaves a grey highlight
    over the surface. Focus itself is unchanged: key events still reach the activity.
- Mouse emulation from touch is **off** by default (games opt in).
- A finger the runtime UI took (it went down on an interactable node; `UiPointerGate::ui_touches`, ADR-9450) stays in
  `Touches` but is `Touches::ui_owned`: gestures come only from the other fingers (`Touches::gameplay()`).

## 7. Input — action mapping

Data-driven, edited in the editor (Project Settings → Input), stored in `config/input.ron`.

```ron
InputConfig(
    actions: {
        "Move": Axis2D,
        "Look": Axis2D,
        "Jump": Button,
        "Fire": Button,
    },
    contexts: {
        "Gameplay": (
            priority: 0,
            consume_lower: false,
            bindings: [
                (action: "Move", input: Keys2D(up: "KeyW", down: "KeyS", left: "KeyA", right: "KeyD")),
                (action: "Move", input: GamepadStick(Left), modifiers: [DeadZone((mode: Radial, lo: 0.15, hi: 0.95))]),
                (action: "Look", input: MouseDelta, modifiers: [Scale((0.1, 0.1, 0.0))]),
                (action: "Jump", input: Key("Space")),
                (action: "Fire", input: MouseButton(Left), triggers: [Pressed]),
            ],
        ),
        "Menu": (priority: 10, consume_lower: true, bindings: []),
    },
)
```

`InputConfig::from_ron` accepts this text. Action values are unit variants. Keys are quoted strings.
`DeadZone` is a struct and `Scale` is a `Vec3`.

- Action value types: `Button(bool)`, `Axis1D(f32)`, `Axis2D(Vec2)`, `Axis3D(Vec3)`.
- Modifiers (applied in order): `DeadZone` (`mode`, `lo`, `hi`), `Scale` (a `Vec3`), `Negate { x, y, z }`,
  `Swizzle`, `InvertY(bool)`, `Smooth(t)`, `ResponseCurve`, `ScaleByDelta` (for per-second inputs).
  The fenced sample above is the RON shape `InputConfig::from_ron` accepts.
- Triggers are per binding (ADR-5517, recording the input-correctness fix 28ce61ef7 that ADR-5456 kept).
  Each binding runs its own trigger list against its own post-modifier value, with its own previous
  actuation as the edge; an empty list is `Down`. The action's phase is the strongest of its bindings'
  phases (`Triggered`, then `Started`, `Ongoing`, `Completed`, `Canceled`, `Idle`), so one binding ending
  does not end a sibling that is still held; an action that was already active reports `Ongoing`, not a
  second `Started`. The action's value still combines the bindings (a button keeps
  the last non-zero value, axes add; a zero value contributes nothing). A `Pressed` on one binding and an
  empty list on a sibling means the sibling is a `Down` binding: holding it holds the action, and a press
  of the `Pressed` binding still fires while the sibling is down. A `Hold` or `Tap` on one binding sees only
  that binding's source and times that binding's own press (ADR-5599). An injected value, or an assist
  that changes whether the action is down, is one value for the whole action, and every binding's
  triggers see it.
  The kinds are `Down`, `Pressed`, `Released`, `Hold(secs)`, `Tap(max_secs)`, `Pulse(interval)` and
  `Chord(other_action)`. Each action reports
  `ActionState { value, phase: Started|Ongoing|Triggered|Completed|Canceled|Idle, elapsed }`.
  `Chord` reads the partner's previous-frame `actuated` flag, which is set only when that phase was
  `Started`, `Ongoing` or `Triggered` and the value was non-zero. A partner bound with `Pressed` is
  actuated for one frame, so a chord on a later frame stays `Idle`. Losing the partner ends the chord
  as `Idle`, not `Completed`.
- Contexts: a stack of enabled contexts per player; higher priority evaluates first;
  `consume_lower` blocks lower contexts from seeing inputs it bound.
- Per-player device assignment: the `PlayerInputs` resource maps a player index (`u8`) to a
  `DeviceAssignment` (`Any` (player 0's default) | `KeyboardMouse` | `Gamepad(id)` | `Touch`; touch
  sources arrive through injection) (ADR-5610).
- API: `actions.pressed("Jump")`, `actions.axis2d("Move")`, typed alternative with
  a typed `#[derive(InputAction)]` enum (ADR-7070): a fieldless enum, one action per variant, `#[action(name = "..",
  kind = Axis2D)]` to rename or change the kind; `InputConfig::declare::<A>()` declares them and
  `actions.pressed_action(A::Jump)` reads them.
- Evaluation cadence (ADR-4768): actions are evaluated in `FixedUpdate`, once per fixed step with that step's
  delta, so triggers, holds, taps, pulses, smoothing and assists advance in simulation time and an edge is true
  for exactly one fixed step. `FixedUpdate` systems reading actions order `after(InputSet::Evaluation)`. On a
  frame whose fixed loop runs no step (a fast display banking less than one step, a paused app), a `PreUpdate`
  fallback evaluates once with a zero delta, so `Update` readers and one-frame injections still see the frame.
  Edge views: `just_pressed` is the per-fixed-step view (simulation); `just_pressed_this_frame` is the
  frame-level view for once-per-frame readers (UI, quicksave, agents) — on a multi-step frame the step-level
  phase is consumed by the first step, but the frame-level flag survives until the end of the frame. Each edge
  marks one frame only: an edge the zero-step fallback reported is not reported again by the fixed step that
  later sees the same press (ADR-11183). A device press edge (key, mouse button, pad button crossing the press
  threshold; not OS auto-repeat) on a Button binding whose triggers are `Down`/`Pressed` is a press for the next
  fixed step even when the key was also down at the previous step's sample (released and pressed again between two
  steps, or inside one frame's batch); timed triggers (`Hold`, `Tap`, `Released`, `Pulse`, `Chord`) keep reading the
  level, so such a re-press never restarts their timers. A pad button that crossed the threshold and settled back
  under it inside one frame reads fully pressed for that frame. `triggered_this_frame` is true when any evaluation of
  the frame reported `Triggered` (a `Hold` firing on the first of two fixed steps), one frame per firing
  (ADR-14497).
- Rebinding: `InputRebinder` helper (listen for next input, conflict detection), persisted to
  `user://input_overrides.ron`, merged over the project config. A capture can be limited to one
  device slot, axes take a dead zone and invert, and named profiles live in
  `user://input_profiles/` (ADR-2129).
- `LastUsedDevice` resource for showing correct button prompts. The `InputGlyph` table asset
  (`assets://input/project.glyphs.ron`, `docs/formats/input-glyphs-ron.md`, ADR-7070) gives the glyph per action per
  device family; lookups fall back to the built-in `regia_ui::hints::HintDevice::glyph` families (keyboard/mouse,
  Xbox, PlayStation, Steam Deck) for the hint actions, then to the action's binding named per family. Agent:
  `input.glyph {action, device?}`.
- UI routing (ADR-7070): while the runtime UI holds the pointer, `UiPointerGate` hides mouse-button bindings from
  every context but `Menu`; the `Menu` context (`InputConfig::with_menu_context`) drives UI navigation while enabled.
- Touch controls: virtual joystick and buttons are `regia_ui` widgets that write to actions
  (`VirtualStick { action: "Move" }`, `VirtualButton { action: "Jump" }`): while a finger is on the
  stick it holds its action at the deflection (x right, y up), and a pressed button holds its action
  at `1.0`, through `InputInjection::hold`; lifting the finger releases it (ADR-5610).

## 8. Acceptance (M1 platform, M7 input)
- M1: `samples/hello_window` clears the screen with a color driven by elapsed time on all 3 platforms
  (Linux, Windows, Android);
  logs every input event; Android survives 50 home/resume cycles and 10 rotation changes (if sensor
  orientation) with no crash or leak (`adb shell dumpsys meminfo` stable within 5%).
- M7: `samples/input_lab` shows live action values for keyboard/mouse, two gamepads, and touch;
  rebinding UI persists across restarts; Android gamepad (any Bluetooth controller) works.

## 9. Keyboard layout presets (v0.6 P-15, ADR-8034)

`KeyboardLayout` provides explicit QWERTY, original Colemak and classic French
AZERTY labels for the 30 physical letter-block keys. `physical_key` resolves a
label and `key_label` supplies its inverse; unknown values return `None`. `keys`
enumerates rows in physical order. `movement_keys` returns the same physical
W/S/A/D up/down/left/right source on every layout (labels W/R/A/S on Colemak,
Z/S/Q/D on AZERTY). Hosts choose actions and preserve user overrides as before.
No event translation, auto-detection, global setting or serialized format is added.
Backspace/CapsLock remaps, modifiers, digit rows, shifted characters and national
layout variants remain explicit host bindings. `input.keyboard_layout {layout}`
exposes the presets read-only; see `book/agents/keyboard-layout-presets.md`.

Acceptance: Colemak and AZERTY label-to-physical mappings; bijection over each
letter block; invalid labels refused; physical press/release drives actions even
when logical labels change; agent dispatcher parity and invalid-parameter errors.

## 10. Stage scratch reclamation (R95, ADR-11304)

A stage replacement keeps the OS window and device while destroying the old world. After
its resource destructors, Linux/glibc can return whole free allocator pages. The renderer
also releases CPU composer scratch and dead material identities once its replacement world
has drawn an ordinary frame and its startup warm/deferred work is idle; submitted GPU work
is drained before requesting page return. A recreated surface is cleaned once after its own
rendered frame, including a real Android HOME/resume. Live material identities and GPU pipeline caches
remain valid. Ordinary frames retain reusable scratch.

`regia_platform::reclaim_stage_memory()` exposes the same best-effort request to custom
stage runners. It is infallible, returns no status, and uses the normal allocator policy on
other platforms. It frees no live allocation or diagnostic history. Stage memory acceptance
continues to use the existing fifty-change RSS/GPU limits; the agent guide is
[stages](../../book/agents/stages.md).

### v0.9 user-cache and Hyprland policy (ADR-11296)

On Linux, before event-loop creation, a Hyprland XDG_CURRENT_DESKTOP and a nonempty DISPLAY
prefer X11 (XWayland). `REGIA_WINDOW_BACKEND=native` or `wayland` disables the preference;
`x11` requests X11 when DISPLAY exists. No environment is modified. `platform.paths` reports
`xwayland_preferred` as policy, not proof of the active backend.

P-20's existing user-cache cap (ADR-8011) now records successful VFS whole-file/stream reads
and validated local pipeline hits as recent. Shipped/corrupt pipeline blobs are not touched.
The DXIL directory's existing LRU uses the resolved user cap when a DX12 device is created.
Pins can exceed the soft user-root cap; project caches and outside-root directory overrides
are not silently walked. No content format or dependency changes.

## Planned conflicts and group controls (ADR-11295)

`plan_bind` previews an edit; `apply_planned_bind` applies Swap, Replace or Cancel against the same context snapshot. `BindPolicy` holds symmetric overlap exceptions. Runtime panel captures wait on conflicting proposals; direct API captures opt in with `InputRebinder::confirm_conflicts`. `reset_group` restores explicit actions atomically and `shift_home_row` moves physical letter-block bindings one column (WASD to ESDF or inverse), refusing row edges, and keys that would land on a key still bound to an action outside the group (`rebind_shift_clash`, ADR-12381), before changing anything. Agent/UI contracts: `book/agents/input-conflict-choices.md`. Existing v2 override slots store whole-action vectors, including empty vectors; no schema/version changes.

## 10. Live hang diagnostics (ADR-11292)

`regia_platform::lifeline::LifelinePlugin` is opt-in, separate from `PlatformPlugin`. A frame/host
heartbeat and an independent watchdog detect a live stall after 3 seconds, with a 45-second loading
allowance and a deeper dump at 30 seconds of the same stall (loading suppresses both until 45).
Progress rearms each stage. Intentional OS suspension and lazy/frozen event waits pause stall
reporting; transition work itself remains watched. With lifeline installed, idle event sleeps
poll signal quits within 100 ms without forcing ordinary render frames.

A separate bounded diagnostic worker uses `stack_sampling` and the standard scrubbed hang-report
store; it cannot block the quit watch. On Linux GNU/Android, watchdog threads mask the installed
sampling signal so unwinding cannot stop their deadline. Install the sampler before watchdogs.
One sticky atomic quit flag serves signals and host requests. SIGINT/SIGTERM installation is
opt-in on Linux, Android and macOS; Windows console hosts share the flag through `ConsoleFlags`.
Accepted window-close/quit requests retain `ClosePolicy`. Fast/clean exit entry points supply their
existing configured budgets; clean exit has no implicit destructive deadline, and the v0.8
world-drop deadline remains with the teardown watch. Custom hosts explicitly mark loading and
intentional pauses. `diagnostics.lifeline` reads status; `diagnostics.crash_reports` reads saved
reports. Contract and platform limits: `book/agents/lifeline.md`.

Acceptance: injected monotonic durations cover stall/loading/deep/recovery/pause and quit decisions;
channel-synchronized subprocess tests cover signal wiring, crash-store publication, sampling
protection and hard exit while the diagnostic worker is blocked. No sleeps or elapsed-time
performance assertions are used. The agent dispatcher exercises the status surface.

## 11. Input route trace (ADR-16385)

Status: proposed, not built. Lane INPUTTRACE.

**Problem.** When a button "does nothing", the question is who took it: a UI widget, an input layer, a higher-priority
context with `consume_lower`, the pointer gate, or no binding at all. `ui.pointer_gate` answers for the pointer in the
current frame, `input.pointer_claims` counts claimed pointer frames, and `ui.focus` / `ui.layers` show UI state. None of
them record keyboard or gamepad routing, and none of them keep history, so the frame where Jump was swallowed is gone
by the time an agent asks.

**Trace.** `regia_input` keeps a ring buffer of routing records, off by default and enabled per session:

- `input.route_trace { enable: bool, frames?: 600, devices?: ["keyboard", "gamepad", "pointer", "touch"] }` (edit
  permission) turns recording on or off and sets the window (at most 3,600 frames).
- `input.route_query { since_frame?, until_frame?, action?, physical?, limit?: 200 }` (read) returns records:

```json
{"frame": 4380, "step": 0, "device": "gamepad", "physical": "pad0:South", "edge": "pressed",
 "route": [
   {"stage": "ui_layer", "name": "PauseMenu", "result": "consumed"},
   {"stage": "context", "name": "Gameplay", "priority": 0, "result": "not_reached"}
 ],
 "action": null, "consumer": {"stage": "ui_layer", "name": "PauseMenu", "widget": 4294967301}}
```

Stages, in evaluation order: `pointer_gate` (ADR-7070 claims), `ui_layer` (the top input layer, `game_only` or not),
`ui_focus` (the focused widget that took a navigation or confirm edge), `context` (one entry per enabled context,
highest priority first, `result: matched | unbound | blocked_by_consume_lower | not_reached`), then `action` (the action
the edge produced, with its trigger state). `consumer` is the stage that stopped the edge, or null when the edge reached
no binding. Only edges (pressed and released) and axis threshold crossings are recorded, never per-frame held state,
so a minute of play stays within a few thousand records.

- `input.route_why { action, frames?: 120 }` (read) is the short form: for the most recent edge of any physical input
  bound to `action` in the last `frames`, it returns the record and a one-line `text` ("pad0:South pressed at frame
  4380 was consumed by UI layer PauseMenu; context Gameplay did not see it"). With no such edge it returns
  `{"seen": false, "bindings": [...]}` so an agent knows whether the input never arrived or was never bound.

**Where it is written.** The trace is filled in the same `PreUpdate` sets the routing runs in (after
`InputSet::Devices`, during `InputSet::Evaluation`), from the decisions the router already makes, so it adds no second
evaluation path that could disagree with the real one. With recording off the cost is one branch per edge.

**Interaction with the detectors.** The dead-control detector (spec 41 § 14.1) attaches the matching route record to
its finding when the trace is on, which separates "routed to gameplay, no effect" from "swallowed by UI".

**Error codes.** `input_trace_off` (query while recording is off), `input_trace_bad_params`, `unknown_action`.

**Frozen format impact.** None. Input recordings and replays do not store routing records (they are derived, like
pointer claims); the trace is memory only.

**Agent-guide page.** New section "Who took my input" in `book/agents/ui-input.md` for the three methods, with COVERAGE
rows.

**Tests and acceptance.**

1. Unit: a two-context fixture (`Menu` priority 10 with `consume_lower: true` binding Confirm, `Gameplay` binding Jump
   to the same key) records `context Menu matched` and `Gameplay blocked_by_consume_lower` for that key, and
   `Gameplay matched` once `Menu` is disabled.
2. Unit: gamepad South with a `game_only` layer on top routes to gameplay; with a modal UI layer it is consumed by
   `ui_layer`.
3. Agent protocol: on the UI sample, open a pause menu, inject Jump through `play.inject_input`, and `input.route_why
   {action: "jump"}` names the menu layer; close the menu, inject again, and it reports the `Gameplay` context and the
   action.
4. Off by default: with recording off, a frame-cost bench of 1,000 edges shows no measurable change (within the
   bench's noise band on the test machine).
5. Determinism: the same injected input sequence gives the same records twice.

**Effort.** One lane, 5–7 h calendar on one work sessions with mini-pc or the test machine builds: ring buffer and hooks in the
router 2–3 h, agent methods 1 h, tests and the guide section 2 h, build waits.

## Fixed-step press queue (ADR-16432)

A button trigger whose triggers are all `Down` or `Pressed` appends each device down-edge frame to
a per-binding queue. The next full fixed step reports that queue from `Actions::fixed_press_frames`
and raises the frame-level press when any queued frame was not already shown by a stepless
evaluation. The queue is cleared on that step. A release does not drop a frame still waiting, so
two full down edges inside one step are both presses. Hold, tap, release, pulse and chord triggers
do not enter the queue. `input.assists` exposes player 0's lists as `fixed_press_frames`.
