# Spec 20 — Game-code hot reload (`regia_dylib`, editor host)

The mechanism is dylib reload: game code in a dynamic library, state moved through reflection, the old
library never unloaded. The shape follows Fyrox's public plugin documentation (MIT) and the
`bevy_dylib` force-link pattern (MIT/Apache-2.0). Both are credited in `docs/provenance.md`. The M2
spike measured it on Linux and Windows; ADR-015 is the result and amends ADR-003.

## 1. Build topology (inside a user project)

| Crate | crate-type | Links engine | Used by |
|---|---|---|---|
| `game` | rlib, and rebuilt as a dylib on each reload | `regia` with feature `hot-reload` → `regia_dylib` | rlib: `launcher` and `android`; dylib: the editor host |
| `editor` | bin | `regia_dylib` + `regia_editor`; depends on `game` | developers |
| `launcher` | bin | `regia` static + `game` rlib | desktop dev and shipping |
| `android` | cdylib (`libmain.so`) | `regia` static + `game` rlib | Android |
| sim dylib (only if the game has an external simulation) | dylib, loaded once, never reloaded | `regia_dylib` | the game, for the life of the process (`specs/25` § 3) |

There is no `game_dylib` wrapper. Cargo cannot switch a crate's `crate-type` by feature, so the editor
builds the game crate itself:

```
cargo rustc -p game --lib --crate-type dylib --features hot-reload --message-format=json -- -C metadata=hotgen<N>
```

`N` is the reload counter of the editor session. That `-C metadata` salt gives every game type a new
`TypeId` on each reload. Without it, bevy_ecs keeps the old `ComponentId` — layout, drop and hooks —
for a `TypeId` it has already seen, and a field *type* change writes a new value into the old column.
The spike reproduced that with rustc 1.99 on both desktop OSes (a `f32` field changed to `f64` kept
its `TypeId`; adding or renaming a field did not). The salt is what makes every edit kind sound.

**Feature anchor.** The engine dylib's file name is not hashed. If an editor build and a game build
resolve different features for any shared crate, cargo relinks that dylib under the running editor and
the next load fails with an undefined symbol (reproduced in the spike). Two dependencies keep the
resolutions identical:

- the `regia` facade's `hot-reload` feature depends on `regia_dylib` and does not name `regia_editor` (ADR-15801);
- a project fixture's `hot-reload` feature may still name `regia_editor`;
- the project's `editor` crate depends on `game`.

`regia_editor` is not linked into the game library: the game never names it, so the dylib does not
pull it in. A fixture that names the editor does so only so `cargo rustc -p game --features hot-reload`
sees the editor's features of shared crates. The editor, at start and before every reload, fingerprints both engine
dylibs (below) and refuses to load a game library if a build relinked either ("engine changed —
restart the editor").

**Facade split.** The engine umbrella is `regia_internal`. `regia` re-exports exactly one copy
(ADR-15801):

```rust
#[cfg(feature = "hot-reload")]
pub use regia_dylib::*;
#[cfg(all(feature = "link-static", not(feature = "hot-reload")))]
pub use regia_internal::*;
```

`link-static` (on by default, and implied by `client` and `server`) links `regia_internal`.
`hot-reload` links `regia_dylib`, which re-exports `regia_internal`, and does not also link the
static umbrella. When both features are on, the dylib is the linked copy. That is the `bevy` /
`bevy_internal` / `bevy_dylib` pattern: one copy of the engine in the process (statics, type
registry, allocator, task pools). Rust's `std` is then dynamic too. The editor launcher puts the
toolchain's `lib/rustlib/<target>/lib` on `LD_LIBRARY_PATH` (Linux) or `PATH` (Windows).
`--no-default-features --features hot-reload` alone does not enable `client` or `server`; add
`hot-reload` on top of the features the launcher already uses.

**Extra dylibs.** Any other library that stays loaded (the sim dylib above) must itself link
`regia_dylib`. A second copy of a shared crate such as `serde` makes the game library fail to link.

Same toolchain, same profile, same target directory. Rust has no stable ABI.

**Two engine dylibs (ADR-16806).** The engine is two shared libraries. `regia_dylib_platform` holds the
third-party crates the engine reaches the machine through and everything below them: `wgpu`, `winit`,
`cosmic-text`, `kira`, `symphonia`, `cpal` and (not on Android) `gilrs`. It depends on no Regia crate.
`regia_dylib` links it with its `client` feature and holds the Regia crates and the remaining
third-party ones; a headless server build links no platform library. Only `regia_dylib` names
`regia_dylib_platform`: games, extensions and the editor keep linking `regia_dylib` and get the second
library through it, and still see one copy of each crate. Cargo writes both files to the same
directories, so the search path the launcher sets for the first finds the second.

A dependency added to `regia_dylib_platform` needs a `pub use` in its `lib.rs`; rustc does not link a
crate that no code names, and the crate would then land in `regia_dylib` again.

**Export budget.** A Windows DLL holds at most 65,535 exports. CI counts each library on dependency
changes and at each milestone: warn at 50,000, fail at 60,000 (`06`). The M2 spike's single engine dylib
exported 34,479 symbols on Windows and 37,762 on Linux; the engine later grew to 71,869 on Linux
(`--release`, shipping features), which is why the platform stack is its own library. Assigning those
symbols by owning crate estimates about 46,150 for `regia_dylib` and 24,150 for `regia_dylib_platform`;
the counts of the split build are not measured yet (ADR-16806).

`02` § 1: a sample's `hot-reload` feature may name `regia_editor`. The facade's `hot-reload`
feature names `regia_dylib` and does not name the editor. Shipping builds leave the feature off,
so a shipped game still contains no editor.

## 1a. Function hot-patching is not adopted

The M2 spike also tried binary hot-patching with `subsecond`, the protocol behind bevy_ecs 0.20's
`hotpatching` feature (dx 0.7.10). On Linux it patched system bodies in about 0.4–0.6 s, including a
workspace library crate and a 146 MB binary that statically linked the whole dependency set, and it
kept ordinary state. A struct gaining a field was patched with no warning: the new code read and wrote
the old allocation with the new layout. It does not re-run registration, it would add
`dioxus-devtools` to dev builds, and `dx` has to own the build. It only patches the executable `dx`
built, so a game library loaded with `libloading` is outside it. On Windows (MSVC, VS Build Tools)
`dx serve --hot-patch` did not link, in five linker setups.

Not used for M2–M11. The earliest it may come back is an opt-in experiment on the standalone dev
launcher (`regia run --hot-patch`, desktop only) at M11, and only with a guard that refuses a patch
when the reflected layout of any game type changed — rebuild and dylib reload, or restart, instead.
`dioxus-devtools` is not an engine dependency. The budget in `03` § 6 is ≤ 10 s, with no separate
hot-patch number.

## 2. Entry point

`export_game!` generates both symbols (ADR-127: a `#[repr(C)]` table, not a trait object):

```rust
// static __REGIA_GAME_EXPORTS: GameExports = { register, on_unload, on_load } → MyGame's GamePlugin
#[unsafe(no_mangle)]
pub extern "Rust" fn regia_game_entry() -> *const regia_framework::GameExports {
    &__REGIA_GAME_EXPORTS
}
// static REGIA_ABI_HASH: u64 = abi_hash_from(option_env!("REGIA_ABI_HASH"))
```

The editor reads `REGIA_ABI_HASH` before calling the entry, and refuses a mismatch ("rebuild the
editor"). The editor's `build.rs` computes the value (FNV-1a 64 of rustc version, package version,
target and profile) and passes it to the game build; the in-framework fallback for a game built
without the pin is the version-only hash, which the editor always refuses (ADR-2237).

## 3. Reload sequence

1. The build in § 1 succeeds.
2. Copy the artifact to `.regia/hot/game-<N>-<pid>-<serial>.<ext>`. The dynamic loader caches by path, so the name
   must be unique. `N` is the same counter passed as `-C metadata=hotgen<N>`; the process id and a
   process-wide serial keep two hosts on one hot dir from overwriting a mapped copy, and the copy is
   published with a no-replace link (ADR-2396).
3. If play-in-editor is running, pause it. Map the new copy with `libloading` (eager, so the
   library's initializers run) and call `regia_game_entry`. Check `REGIA_ABI_HASH` and the
   engine-dylib fingerprint. A failure here is refused before `on_unload`, and the old plugin keeps
   running. The entry therefore runs while the old plugin is still current. Do not unload the old
   library.
4. **`on_unload`.** The plugin stops and joins threads it spawned and writes their state into reflected
   resources. This runs *before* the snapshot, so that state is saved. It runs *after* the new library
   has been mapped and its entry called.
5. **Snapshot.** For every world, using the ownership tags (`specs/10` § 2.4), serialize every component
   and resource owned by the current game plugin, plus script slots, into a `HotReloadSnapshot`. Each
   value is RON text per field, keyed by `Entity::to_bits` (the entity's index and generation, a `u64`)
   plus the type path. Restore looks that key up with `Entity::try_from_bits`. An entity that is gone,
   including one whose index was reused with a new generation, increments `dropped_values` and does not
   receive the component. `EntityGuid` is not the snapshot key. The snapshot holds no pointer into
   the old library.
6. **Teardown.** Remove owned components and resources. Remove systems with
   `Schedules::remove_systems_in_set` on the owner set — never from inside `World::resource_scope`,
   because that call may insert resources and panic. Drop owned observers, messages, asset loaders and
   script registrations. Rebuild the `TypeRegistry` without the owner's registrations (bevy_reflect has
   no unregister). Assert the owned-instance count is zero. Forget the old export table. No pointer
   into the old library remains.
7. Call `register` under the new plugin id. The library is already mapped; this step does not map it
   again and does not unload the old one.
8. **Identity check.** For every newly registered game type, if that `TypeId` already has a
   `ComponentId`, refuse the reload. The salt makes this a backstop, not the normal path.
9. **Restore** through the *new* registry. Same type path: apply field by field (new fields take
   `Default`, removed fields drop, a changed field type takes `Default` and logs a warning). A type
   that disappeared is dropped with a warning that includes the count. Scripts are constructed again
   via `ReflectScript` and their fields applied.
10. **`on_load`.** The plugin restarts threads from the restored resources. Resume play-in-editor.
    Emit `HotReloaded` and show a toast ("Reloaded in 1.3 s (12 types, 340 instances)").
11. The old library is never unloaded. Rust dylibs register TLS destructors, so `dlclose` is unsafe.
    Each reload leaks the old library, its `ComponentId`s and its archetypes (about 2.2 MB in the
    spike). The editor suggests a restart after about 50 reloads.

**As built (ADR-7206).** Script slots: a slot of the engine-owned `Scripts` component belongs to
the library when its type path was registered under the library's owner (`ScriptRegistry` records
owners; `App::register_script` uses the current owner) or its instance's `TypeId` is one of the
owner's reflected types. Step 5 keeps its entity bits, position, `started`/`enabled` and reflected
fields (read through `ReflectScript::reflect_script`, which `#[derive(Script)]` implements, so the
derive needs `Reflect`). Step 6 removes the slots and the owner's registry entries. Step 9 builds
each slot through the new registration, applies the fields, reinserts it at its old position and
keeps `started`; a type path that is no longer registered drops its slots with a warning. The
counts reach the report as `scripts_rebuilt` / `scripts_dropped`. Asset loaders: a game library has
no loader registration path; extension loaders are removed per extension id by the extension
reload. The § 1 facade split is built (ADR-15801): `regia_internal` is the umbrella, `regia`
re-exports one copy, and `regia_dylib` re-exports `regia_internal`. The facade's `hot-reload`
feature does not depend on `regia_editor`, so the package cycle ADR-7206 named does not arise.
`ReflectScript` requires `Script + PartialReflect` and defaults `reflect_script` /
`reflect_script_mut` to `downcast_reflect::<Self>` / `downcast_reflect_mut::<Self>` (ADR-15877,
closing KI-GP-037): a hand-written `ReflectScript` keeps its fields across hot reload without
forwarding the accessors, refuses instances of another concrete `TypeId`, and may still opt out
explicitly by overriding both accessors to return `None`.

The order is fixed: map the new library and call `regia_game_entry` → `on_unload` → snapshot →
teardown → `register` → identity check → restore → `on_load` → resume. Mapping and the entry stay
before `on_unload` so an ABI or fingerprint mismatch never tears the running plugin down. A static
initializer or `regia_game_entry` must not assume `on_unload` has already saved thread state.

## 4. Constraints on game code

Documented in the user guide:

- State that should survive a reload lives in reflected components, resources and scripts
  (`Reflect + Default`). Anything else (raw statics, thread-locals, closures stored in engine
  resources) is gone after teardown.
- A thread the *game* spawns is joined in `on_unload` and started again from the restored snapshot in
  `on_load`. Engine task pools are fine; tasks the plugin owned are cancelled at teardown.
- An external simulation does not live in the reloaded library. See `specs/25` § 3: its code is a
  dylib that links `regia_dylib`, and the handle sits in an engine-owned resource that teardown
  does not touch. Editing that sim means restarting the editor, the same as editing engine code.
- Changing engine code means restarting the editor (rebuild the editor and the game together).

## 5. Failure handling

- Build error: no reload. Diagnostics stay in the output log. The old code keeps running.
- Panic during restore: there is no rollback after teardown. Catch the panic, log it, leave the world
  without game types (the snapshot is still on disk at `.regia/hot/last_snapshot.bin`), and offer
  "retry reload" once the code is fixed.
- The edit world is also protected because the level can be re-read from disk or the autosave.

## 6. Acceptance (M11)

Automated test (`regia_editor/tests/hot_reload.rs`, Linux and Windows CI): build fixture game v1,
spawn entities, mutate state, rebuild v2 with the metadata salt (a field added, a field removed, a
field retyped, a system renamed), reload, assert preserved and defaulted values and that v2 systems
run. The identity check refuses an unsalted retype. Repeat 20 reloads.

## 7. Code reload into a launched game (ADR-12506)

A launched standalone game and an Android game are separate processes that link `regia` statically with the game
as an rlib (§ 1), so § 3's swap cannot reach them. Their code reload is a relaunch that carries state through the
save system. One request runs it on the launch worker: `editor.launch_reload_code`, the launch bar's
**Reload code** button, the palette command `launch.reload_code` (Ctrl+Alt+R). The request queues the reload
(`phase: "queued"`) and returns; the worker picks it up while it serves the running game. iOS launches and Android
launches with `package: false` (no APK to rebuild) refuse it with `launch_reload_unsupported`; a launch that is not
running a game answers `launch_reload_not_running`, and a second request while one is queued or running answers
`launch_reload_busy`.

1. **Rebuild while the old game runs.** Standalone: the launch's own `cargo build` of the launcher (same profile,
   same arguments). Android: the launch's `regia package --platform android` of the dev APK (same profile and ABI).
   A failed build ends the reload with `code_reload.error` set and nothing else changed; the old game keeps running.
2. **Save.** Over the launch's agent transport (the game's own `REGIA_AGENT_DIR` endpoint; on Android the
   forwarded endpoint, ADR-8472): `save.save { slot: "code-reload" }`. A game without `SavePlugin`, without the
   agent feature, or whose save fails carries nothing (`code_reload.carried: false` and the reason); the reload
   goes on and step 5 is skipped.
3. **Stop the old process.** Standalone: kill its process tree and reap it. Android: stop the logcat reader,
   `am force-stop`, remove the old forward, `adb install -r` the new APK (the app's data directory, and so the slot,
   survives `-r`). A failed install is a launch failure: the old app is already stopped.
4. **Start the new build** with the same environment: standalone the same `REGIA_AGENT_DIR`, `REGIA_START_LEVEL`
   and arguments (the old endpoint file is removed first, so step 5 never reaches the old process); Android the
   intent options and the launch's agent token with a new device port probe and a new forward.
5. **Restore.** Wait (at most 60 s) for the new game's agent endpoint, `save.load { slot: "code-reload" }`, then
   `save.delete` the slot. A restore error is reported in `code_reload.error`; the new game keeps running.
6. **On-reload hook.** `SavePlugin` writes the message `regia_framework::save_game::CodeReloaded { slot }` on the
   update after a load of the `code-reload` slot. Game code that restarts threads or rebuilds caches after a
   reload reads it, as it uses `on_load` in the editor host (§ 3 step 10).

Windows: cargo cannot replace a running `.exe`, so steps 2 and 3 run before step 1. A failed build then starts the
previous binary again and restores the slot into it; `code_reload.error` names the build failure.

`editor.launch_status.code_reload` reports `{ phase, reloads, failed, carried, ms, error }`; `phase` is `idle`,
`queued`, `building`, `saving`, `restarting` or `restoring`. Stop during a reload stops the launch as at any other time.
The same constraints as § 4 apply, with "reflected" read as "saved": state the save system does not write is
built again by the new process as on a normal start. The in-process swap of § 3 into a launched game still
needs a dynamic `std` beside the launcher and in the APK. The facade split is built (ADR-15801); the
in-process swap is not.

### 7.1 IDE watch, trigger file, coalescing and structured failure diagnostics (ADR-14453)

While a reloadable launched game is `running` and launched-game code watching is enabled (`LaunchCodeWatch`,
configured through `editor.launch_code_watch`):

1. **Source watch.** A recursive file watcher on the launched project root observes `.rs` files and `Cargo.toml`
   manifests, ignoring `target/`, `.git/`, `.regia/`, `.ferrite/`, `assets/`, `build/`, `node_modules/` and
   editor swap/backup files (`*.tmp`, `*~`, `.#*`, `*.swp`, `*.swo`, `*.bak`) at any depth (a `launcher/target/`
   too). Each editor frame drains a bounded batch of events (`MAX_EVENTS_PER_FRAME`); the rest stay queued, so
   a rebuild writing thousands of files under `target/` is filtered, not counted as an edit. Only an OS
   report of lost events (a watcher error or a rescan flag) counts as a change without a path. Event paths
   under the resolved project root (macOS reports `/private/var/...`, a symlinked project resolves) are mapped
   back under the root before filtering. Changes arm a trailing-edge debounce
   (default 500 ms, configurable `0..=30000` ms) and queue a § 7 reload once quiet.
2. **IDE trigger file.** When `watch_trigger` is enabled (the default), the pump also polls
   `<project>/.regia/launch/reload-trigger`. Creating that file from an IDE build task or script removes it and
   queues a reload immediately without waiting for the debounce window.
3. **Coalescing mid-reload edits.** A watched edit or trigger arriving while `code_reload.phase != idle` sets
   `reload_owed = true` instead of failing with `launch_reload_busy`. As soon as `code_reload.phase` returns to
   `idle` (and the launch is still `running`), one follow-up reload is queued automatically. Stopping the launch
   or disabling the watch drops any pending `reload_owed` state.
4. **Structured failure diagnostics in the log.** Cargo builds run with `--message-format=json-render-diagnostics`.
   Compiler `error` and `warning` JSON records (and fallback stderr lines for packaging tools) are parsed into
   bounded `CodeReloadDiagnostic { level, code, message, file, line, column }` entries (cap 32) on
   `editor.launch_status.code_reload.diagnostics` alongside `code_reload.log_tail`. Errors and reload failure
   summaries are logged to `regia_editor::launch` at `ERROR` level (warnings at `WARN` level) formatted as
   `file:line:col: level[code]: message` so the Output Log's link parser opens the failing line in the user's IDE.
5. **Editor preferences (ADR-14892).** `launch.auto_reload_code` (bool, default `false`, Basic tier) and
   `launch.code_reload_debounce_ms` (integer `0..=30000`, default `500`, Advanced tier) are stored in
   `<user config>/regia/editor_prefs.ron` (off the undo stack) and synced into `LaunchCodeWatch` on startup and
   whenever preferences change (`apply_prefs`).
6. **Launch bar UI, keyboard path and command palette.** The Output Log's launch bar provides an
   **Auto-reload code** toggle (`LAUNCH_AUTO_RELOAD_CODE` → `editor.launch_code_watch`) alongside **Reload code**;
   both are keyboard-reachable (Tab + Space/Enter), localized with `tr!` keys, theme-tokenized, scaled with
   `ui_scale`, and carry accessible names. The command palette exposes `launch.toggle_auto_reload_code` (category
   `Launch`), whose agent alias (`editor.command`) forwards through `editor.launch_code_watch` so `Permission::Build`,
   tool scope, rate limits, and audit are preserved. When a reload fails (`code_reload.phase == idle` and
   `code_reload.error` is set), the launch bar displays a theme-colored error badge (`Code reload failed (N)`)
   showing the first diagnostic on hover; when that diagnostic includes `file:line`, activating the badge
   (`LAUNCH_OPEN_RELOAD_ERROR` → `editor.log_open_link`) opens the failing location in the configured code editor.
   Watcher startup or trigger-removal errors surface as an accessible warning indicator.
7. **Notification center.** Each completed or failed launched-game code reload posts once (`Info` or `Error`,
   source `"launch"`) to `Notifications` (`editor.notifications`), tracked by `(launch_id, reloads + failed)`.

## Noticing a changed file (ADR-16777)

Watched project files (theme, spatial queries, render layer names, flag names, the asset registry) and the editor's
file caches do not rely on size and modification time. A replace can keep both: two saves inside the file system's
time resolution, or a tool that restores the time. `regia_core::file_stamp` has two keys:

- `FileIdentity`: size and modification time, and on Unix the device, inode and change time. A replace moves the inode
  or the change time, and no tool sets the change time back. For caches of large files.
- `FileStamp`: the identity and a digest of the contents (files up to 16 MiB). It reads the contents again while the last
  change is younger than 3 s, the coarsest common time resolution plus a margin, and then costs one `metadata` call.
  For the text files hot reload watches.

Windows offers no stable file id through the standard library. There a `FileStamp` reads the file at each check, and a
`FileIdentity` misses a replace that keeps both size and modification time.
