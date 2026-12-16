# Ship self-updates

A game built on Regia can check a signed manifest, download its own archive, and swap the new version in place. If
the new version does not start, the game puts the old one back. `regia_update` supplies the parts and the game
supplies every name: the product, the executables, the manifest URL, the keys, and the folders. The engine
supplies none of these. To get it, turn on the `update` feature of `regia` (`regia::update`) or depend on
`regia_update`. ADR-14442, ADR-14791 and ADR-14850 hold the design.

## 1. Make a signing key

```sh
regia update keygen --out ~/keys/partner-game-update.key
```

This writes the private seed to a new file that only its owner can read, and prints the public key as
`ed25519:<64 hex digits>`. The command never overwrites a file. Keep the private key out of the repository. A CI
job can hold it as an environment variable that contains the 64 hex digits instead.

The game builds a `Trust` from the public key and a signing context:

<!-- ignore-reason: the public key is the game's own, and `?` needs the game's error type -->
```rust,ignore
let trust = regia_update::Trust::from_key_texts(
    &["ed25519:..."],
    regia_update::DEFAULT_CONTEXT,
)?;
```

When you rotate keys, ship a build that trusts both the old key and the new key. Sign with the new key once that
build is out.

## 2. Write and sign a release's manifest

```sh
regia update manifest --version 0.3.0 --protocol 17 \
  --asset linux-x86_64 https://downloads.example.com/partner-game-0.3.0-linux.tar.zst dist/linux.tar.zst \
  --asset windows-x86_64 https://downloads.example.com/partner-game-0.3.0-windows.zip dist/windows.zip \
  --key-file ~/keys/partner-game-update.key --out dist/update.manifest
regia update verify dist/update.manifest --public-key ed25519:...
```

The command reads each archive and records its size and SHA-256, and the game refuses an archive that does not
match both. Archive URLs must be `https`. A local test channel can use `--local-test`, which also accepts
`http://127.0.0.1:PORT/` URLs.

The other options:

- `--min-launcher VERSION`: the oldest launcher that may install this release by itself.
- `--halt --message TEXT`: stops every player and server from downloading or installing. The message is shown to
  them.
- `--key-env NAME`: reads the private key from an environment variable instead of `--key-file`.
- `--context TEXT`: a signing context of the game's own. The game must trust the same context.
- `--json`: JSON output, for CI.

## 3. Host it

Put the signed manifest at a stable URL and the archives at the URLs it names. `regia_update::StaticUrl::new(url)`
reads a manifest from one URL. With the `github` feature, `regia_update::GitHubReleases` reads a GitHub-style release
list; the game names the API base, the repository, the asset and the credential. A manifest that is not published
yet means "nothing to install", and the game treats it as up to date.

## 4. Check from the game

<!-- ignore-reason: `trust`, `install_root` and the two versions are values the game already holds -->
```rust,ignore
use std::sync::Arc;
use regia_update::{Checker, InstallLayout, UpdatePlugin, UpdateSettings};

let settings = UpdateSettings {
    source: Arc::new(regia_update::StaticUrl::new("https://downloads.example.com/update.manifest")?),
    trust,
    checker: Checker::new(std::time::Duration::from_secs(20)),
    layout: InstallLayout::new("Partner Game", "partner-game", "partner-game-bin"),
    root: install_root,
    current: running_version,
    launcher: launcher_version,
    check_on_start: true,
};
app.add_plugins(UpdatePlugin::new(settings));
```

`UpdatePlugin` inserts the `Updates` resource. The check runs on a thread of its own, and the `Update` schedule
polls it once per frame without blocking. `Updates::decision()` gives the answer:

- `Install(version, artifact)`: a newer version for this platform. The game offers it.
- `UpToDate`: nothing newer.
- `Halted(message)`: the halt switch is set. Show the message and install nothing.
- `NoBuild(version)`: no archive for this platform.
- `LauncherTooOld(version)`: the player must reinstall the launcher.
- `KnownBad(version)`: the version that was rolled back last. It is not offered again.

When a check fails (offline, timed out, or a bad signature), `Updates::error()` holds one sentence for the player.
Agents read the same state with [`update.status`](../agents/update.md).

## 5. Install

`InstallLayout` names what a release holds:

- the launcher and the game executable, without the platform suffix, and `bin_dir` for the game executable;
- the version file (`VERSION`), whose first line is the installed version;
- the managed marker (`UPDATES-MANAGED`): another program owns updates;
- the work folder (`.update`) that holds the staging folder, the downloads, the journal and `previous/`;
- `keep`: names the game writes at run time (saves, logs, settings). The swap never moves them.

`Install::new(root, &layout)` does the work. The steps:

1. **Download.** `Http::download` resumes a partial file and checks its size and SHA-256 (`checker.http()`). Run it
   on a thread of its own, into `Install::downloads()`.
2. **Stage.** `Install::stage(kind, archive, version)` unpacks the archive into the staging folder. It refuses an
   archive that is not a complete release of that version.
3. **Swap.** `Install::swap(from, to)` writes a journal, then moves each top-level entry. If a move fails, the old
   version is put back. Run it from the launcher before the game starts. `Install::lock` keeps two launchers apart.
4. **Probation.** The new version calls `Install::report_started()` once it is up. When the launcher sees
   `Install::started()`, it calls `Install::confirm()`. If the new version exits without reporting,
   `Install::roll_back()` puts the old version back and remembers the bad version.
5. **Recover.** At start, `Install::recover()` puts the old version back after a swap that was cut off by a power
   cut or a crash. `Install::tidy` removes leftovers.

Each `InstallError` has `message()`, one sentence for the player, and `detail()` for the log.

## 6. Installs that never update themselves

`regia_update::mode(root, &layout, env)` returns `Mode::Apply` or `Mode::CheckOnly(sentence)`. The sentence tells
the player how to update instead. Self-update is refused:

- on Android and iOS: the store installs;
- inside a macOS `.app` bundle, signed or not: replacing files breaks its signature;
- in a Steam library or a Steam compatibility tool, including through a link;
- under Flatpak, Snap or an AppImage;
- under a system prefix (`/usr`, `/opt`, `/nix`, `/gnu`, `/snap`);
- next to the layout's managed marker;
- in a folder that is not a complete release (no version file, no launcher);
- in a folder the game cannot write.

A check-only install still checks, so the game can say that an update exists. `UpdatePlugin` reads the mode once at
start.

## 7. Dedicated servers

A server can update itself at start, before it opens a port. This is opt-in:

<!-- ignore-reason: `layout`, `checker`, `source`, `trust` and `version` are values the server already holds -->
```rust,ignore
use regia_update::server::{self, Next, Start};

let root = server::install_root(&std::env::current_exe()?, &layout);
// With a root:
let next = server::at_start(&Start { http: &checker.http(), source: &*source, trust: &trust,
    layout: &layout, server: "partner-game-server", current: &version, root: &root,
    fresh_env: "PARTNER_GAME_FRESH_START", env: &|name| std::env::var_os(name) }, &mut |line, detail| {
    tracing::info!(detail, "{line}");
});
```

`at_start` returns one of these:

- `Next::Serve`: run as usual.
- `Next::ServeOnProbation`: run, and call `server::confirm_later(&root, &layout, server::CONFIRM_AFTER)`. The update
  is kept once the server has run for that long.
- `Next::Restart { fresh }`: start the same executable again. Set the `fresh_env` variable when `fresh` is true.

`at_start` holds `Install::lock` while it runs, so a second server started from the same install waits for the
first one's update and says so. Give each server its own release install all the same: a server that starts
without `fresh_env` while another one runs the new version on probation puts the old version back.

A server that crashes during probation finds the update still on probation at its next start. A supervisor such as
systemd restarts it. At that start, the server puts the old version back and starts it. The rolled-back version is
not installed again. Every line goes to `say` as one sentence that names the product, with the diagnostic detail
beside it.
