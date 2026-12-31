// SPDX-License-Identifier: MPL-2.0
//! `regia package --server` (`docs/specs/76-dedicated-server-package.md` § 3, ADR-1886): the game's
//! `server` feature, the filtered content, `net-manifest.ron`, the default `server.toml`, an empty
//! `bans.ron` and `README-server.txt`, staged as
//!
//! ```text
//! <out>/<slug>-server/
//!     <bin>-server(.exe)     the binary
//!     content/base.fpak      server content
//!     content/net-manifest.ron
//!     assets/                raw gameplay data (levels, prefabs, tables), read through `assets://`
//!     server.toml  bans.ron  README-server.txt  tier.ron
//!     regia-lobby-hub(.exe)  hub.toml   the lobby hub (NL-06, ADR-8891)
//!     regia-relay(.exe)  regia-relay.toml   the standalone relay, with `--with-relay` (ADR-16839)
//!     deploy/regia-server.service
//!     deploy/regia-hub.service
//!     deploy/regia-relay.service            with `--with-relay`
//! ```
//!
//! Every unit under `deploy/` starts a binary the package ships (KI-NT-043, ADR-8891). The lobby
//! hub also runs a relay in its own process when `hub.toml` sets `relay.enabled` (NL-11,
//! ADR-10397); the standalone relay is for an operator who wants one without a hub.
//!
//! and archived as `<slug>-server-linux.tar.gz` or `<slug>-server-windows.zip`.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use regia_cli::relay_loop::{RELAY_CONFIG_FILE, SAMPLE_RELAY_TOML};
use regia_net::server_host::config::DEFAULT_SERVER_TOML;
use regia_net::session::BanList;

use crate::commands::build_profile::{self, ResolvedProfile};
use crate::commands::package::{
    self, Format, PackageArgs, Platform, Profile, SymbolFormat, cargo_workspace_root, default_out_dir,
};
use crate::commands::ship_check::{self, GlibcVersion};
use crate::manifest::Manifest;
use crate::process;

/// Crates a server build never links (spec 76 § 2.1): the graph and the binary are both checked.
pub const FORBIDDEN_CRATES: &[&str] = &[
    "regia_render",
    "regia_audio",
    "regia_ui",
    "regia_vfx",
    "regia_2d",
    "winit",
    "wgpu",
    "kira",
];

/// The forbidden crates in the output of `cargo tree --prefix none`.
#[must_use]
pub fn forbidden_in_tree(tree: &str) -> Vec<String> {
    let names: BTreeSet<&str> = tree
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .collect();
    FORBIDDEN_CRATES
        .iter()
        .filter(|c| names.contains(**c))
        .map(|c| (*c).to_string())
        .collect()
}

/// Strings that mean a forbidden crate is linked: its mangled symbols, which a stripped binary
/// lacks, and its panic locations (`crates/<name>/src/...`, `.../<name>-<version>/src/...`), which
/// survive stripping. Not `<name>::`: `regia_scene` names client component types in string literals.
fn forbidden_markers() -> Vec<(String, &'static str)> {
    let mut out = Vec::new();
    for name in FORBIDDEN_CRATES {
        out.push((format!("_ZN{}{name}", name.len()), "a client crate is linked"));
        out.push((format!("{name}/src"), "a client crate is linked"));
        out.push((format!("/{name}-"), "a client crate is linked"));
    }
    out
}

/// The binary checks of spec 76 § 3: no forbidden crate in the symbol table or panic locations.
///
/// # Errors
///
/// The binary cannot be read, or it holds a marker.
pub fn check_binary_links_no_client(binary: &Path) -> Result<()> {
    let bytes = std::fs::read(binary).with_context(|| format!("reading {}", binary.display()))?;
    let found = ship_check::find_forbidden(&bytes, &forbidden_markers());
    if !found.is_empty() {
        bail!(
            "the server binary {} links client code:\n  {}",
            binary.display(),
            found.join("\n  ")
        );
    }
    Ok(())
}

/// `cargo tree` for the server build of `package` on `target`: fails when a forbidden crate is in
/// the graph (the game kept `regia`'s default features, or a dependency pulls a client crate).
///
/// # Errors
///
/// `cargo tree` fails, or the graph holds a forbidden crate.
fn check_graph(
    workspace: &Path,
    package: &str,
    resolved: &ResolvedProfile,
    target: Option<&str>,
) -> Result<()> {
    let mut cmd = regia_core::program::command("cargo");
    cmd.args(["tree", "-e", "normal", "--prefix", "none", "-p", package]);
    if let Some(triple) = target {
        cmd.args(["--target", triple]);
    }
    cmd.args(build_profile::cargo_extra_args(resolved))
        .current_dir(workspace);
    let (tree, _) = process::output(&mut cmd, "Install Rust from https://rustup.rs")?;
    let found = forbidden_in_tree(&tree);
    if !found.is_empty() {
        bail!(
            "the server build of `{package}` depends on {}: a server build has no window, render or \
             audio crate. Give the game `regia = {{ default-features = false }}` with \
             `[features] default = [\"regia/client\", ...]` and `server = [\"regia/server\"]`, and put \
             client-only dependencies behind the default feature",
            found.join(", ")
        );
    }
    Ok(())
}

/// Fails unless the game's manifest declares the `server` feature (spec 76 § 2).
///
/// # Errors
///
/// No `[features] server` entry.
pub fn check_server_feature(project_dir: &Path, package: &str) -> Result<()> {
    for path in [
        project_dir.join("Cargo.toml"),
        project_dir.join("launcher").join("Cargo.toml"),
        project_dir.join("server").join("Cargo.toml"),
    ] {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(doc) = toml::from_str::<toml::Value>(&text) else {
            continue;
        };
        let name = doc
            .get("package")
            .and_then(|p| p.get("name"))
            .and_then(toml::Value::as_str);
        if name != Some(package) {
            continue;
        }
        if doc.get("features").and_then(|f| f.get("server")).is_some() {
            return Ok(());
        }
        bail!(
            "{} has no `server` feature: add `[features] server = [\"regia/server\"]` (spec 76 § 2)",
            path.display()
        );
    }
    Ok(())
}

/// The default `server.toml` with the project's name and rotation in place of the examples.
#[must_use]
pub fn server_toml_text(project_name: &str, levels: &[String]) -> String {
    let quoted = |text: &str| text.replace('\\', "\\\\").replace('"', "\\\"");
    let rotation = levels
        .iter()
        .map(|l| format!("\"{}\"", quoted(l)))
        .collect::<Vec<_>>()
        .join(", ");
    let mut out = String::with_capacity(DEFAULT_SERVER_TOML.len());
    for line in DEFAULT_SERVER_TOML.lines() {
        if line.starts_with("name = ") {
            let comment = line.split_once('#').map_or("", |(_, c)| c);
            out.push_str(&format!(
                "name = \"{} Server\"           #{comment}\n",
                quoted(project_name)
            ));
        } else if line.starts_with("rotation = ") && !levels.is_empty() {
            let comment = line.split_once('#').map_or("", |(_, c)| c);
            out.push_str(&format!("rotation = [{rotation}]  #{comment}\n"));
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// The levels a server rotates by default: the profile's entry levels, else every kept level.
fn default_rotation(resolved: &ResolvedProfile, kept_raw: &BTreeSet<String>) -> Vec<String> {
    if let Some(spec) = &resolved.spec
        && !spec.entry_levels.is_empty()
    {
        return spec
            .entry_levels
            .iter()
            .map(|level| {
                let level = level.strip_prefix("assets://").unwrap_or(level);
                level.strip_prefix("assets/").unwrap_or(level).to_owned()
            })
            .collect();
    }
    kept_raw
        .iter()
        .filter(|p| p.ends_with(".level.ron"))
        .cloned()
        .collect()
}

/// The README section the server package appends. One heading, so a second stage does not repeat
/// it.
const LOBBY_HUB_README: &str = "
Lobby hub
================================================================

This package also contains regia-lobby-hub and hub.toml.

    ./regia-lobby-hub
    ./regia-lobby-hub --config hub.toml --port 7810 --bind 0.0.0.0 --key-file PATH

hub.toml sets the listen port, the server key path, the caps and the per-address and
per-identity rate limits. A bad value prints one line per field (`field: expected ...`) and
exits 2. The key file is created on first run and is refused when an ancestor directory holds
Regia.toml, so the key is never placed inside a project.

format_version 2 also sets the relay, the ban file and the log directory. A fresh package
writes relay.enabled = true on port 7812. A v1 file that regia upgrade-project migrates writes
relay.enabled = false, so an existing hub does not open that port until an operator turns it
on. The relay port is not an argument of the systemd unit: it lives in hub.toml. Bans are
player keys in hub-bans.txt, one 64-digit hex key per line. The process creates log.dir and
appends logs/hub.log. format_version 3 adds limits.per_address_ceiling_per_sec (default 1000:
each proven player key behind one address adds per_identity_per_sec up to this ceiling) and
limits.peers_per_address (default 64 connections per IPv4 address or IPv6 /64); regia
upgrade-project rewrites a v1 or v2 file to v3.

GET /health on status.bind:status.port returns JSON (sessions, lobbies, state_bytes, draining,
refused, relay_allocations, servers_online); 503 while draining. SIGTERM or SIGINT stops new
sessions and new relay allocations. Refresh of an allocation already issued continues until
none remain or 30 seconds of the process clock have passed, then the process exits 0. A second
signal exits at once. SIGHUP does not reload hub.toml: restart the process to change it.

The agent method lobby.hub_status reads the same report the process publishes, including
relay_allocations and servers_online.

Key rotation is two processes, not two keys in one handshake. The process holds one Noise
static key, the file at key_path. Bring the new key up on a new port, ship a game config whose
pin list tries the new hex key and then the old one, wait out the adoption window, stop the
old process, and drop the old hex key from the next game config. The private key stays outside
any project. The hex public key is what a game ships; it is not a secret. Overlap longer than
7 days is an operator choice, not a field in hub.toml. A client that pins a key this process
does not hold ends the link with hub_key_mismatch and gets no session.
";

/// The README section `--with-relay` appends. One heading, as for the hub.
const RELAY_README: &str = "
Standalone relay
================================================================

This package also contains regia-relay and regia-relay.toml. Players whose routers refuse a
direct link reach their host through it. It needs no lobby hub and no game files.

    ./regia-relay --config regia-relay.toml
    ./regia-relay --config regia-relay.toml --bind 0.0.0.0:7813 --status-every 60 --status-json

regia-relay.toml has the [relay] section of hub.toml: bind, port, allocation_cap and
per_address_per_sec. The sample listens on UDP 7813, because the relay inside regia-lobby-hub
uses 7812. Run one of the two, or both on their own ports. regia upgrade-project rewrites an older
file to the current version.

Firewall: open the relay port, and the UDP ports the system hands out for allocations (on Linux
net.ipv4.ip_local_port_range). Each allocation is one port and one open file.

Access: there is no operator password. Anyone who can reach the relay port can register a lobby
on it, inside the per-address and total limits. Restrict the port in the firewall when the relay
is for one group.

Stdout gets one status line at the start, every --status-every seconds and at the end; with
--status-json each one is a JSON object. Errors go to stderr. SIGTERM, SIGINT or Ctrl+C stops new
allocations and waits up to 30 seconds for the open ones; a second signal exits at once.

Exit codes: 0 clean stop, 2 command-line or config error, 3 the port could not be bound.
";

/// Copies `binary` into `staging` under its own file name, writes its config file atomically, and
/// appends `readme` to `README-server.txt` when `heading` is not already there.
fn stage_service(
    staging: &Path,
    binary: &Path,
    (config_name, config): (&str, &str),
    (heading, readme): (&str, &str),
) -> Result<()> {
    let name = binary
        .file_name()
        .with_context(|| format!("{} has no file name", binary.display()))?;
    std::fs::copy(binary, staging.join(name))
        .with_context(|| format!("copying {} into the server package", binary.display()))?;
    let toml_tmp = staging.join(format!(".{config_name}.tmp"));
    std::fs::write(&toml_tmp, config).with_context(|| format!("writing {config_name}"))?;
    std::fs::rename(&toml_tmp, staging.join(config_name))
        .with_context(|| format!("renaming {config_name}"))?;
    let readme_path = staging.join("README-server.txt");
    let mut text = if readme_path.is_file() {
        std::fs::read_to_string(&readme_path).context("reading README-server.txt")?
    } else {
        String::new()
    };
    if !text.contains(heading) {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(readme);
        std::fs::write(&readme_path, text).context("writing README-server.txt")?;
    }
    Ok(())
}

/// Stages the lobby hub: the binary, `hub.toml` and the README section.
///
/// # Errors
///
/// The binary could not be copied, or a staged file could not be written.
pub fn stage_lobby_hub_into(staging: &Path, binary: &Path) -> Result<()> {
    stage_service(
        staging,
        binary,
        ("hub.toml", regia_net::lobby::hub::DEFAULT_HUB_TOML),
        ("Lobby hub", LOBBY_HUB_README),
    )
}

/// Stages the standalone relay: the binary, the sample `regia-relay.toml` and the README section.
fn stage_relay_into(staging: &Path, binary: &Path) -> Result<()> {
    stage_service(
        staging,
        binary,
        (RELAY_CONFIG_FILE, SAMPLE_RELAY_TOML),
        ("Standalone relay", RELAY_README),
    )
}

/// Stages the lobby hub, the relay when there is one, and a unit for each binary.
fn stage_services(staging: &Path, units: &UnitSettings, hub: &Path, relay: Option<&Path>) -> Result<()> {
    stage_lobby_hub_into(staging, hub)?;
    if let Some(relay) = relay {
        stage_relay_into(staging, relay)?;
    }
    write_deploy_units(staging, units)
}

/// File name of the lobby hub binary in a Linux (`windows == false`) or Windows server package.
#[must_use]
pub(crate) fn lobby_hub_file_name(windows: bool) -> &'static str {
    if windows {
        "regia-lobby-hub.exe"
    } else {
        "regia-lobby-hub"
    }
}

/// File name of the standalone relay binary in a Linux or Windows server package.
#[must_use]
pub(crate) fn relay_file_name(windows: bool) -> &'static str {
    if windows { "regia-relay.exe" } else { "regia-relay" }
}

/// The server-package binary `name` for the package's platform, next to this `regia` binary
/// (`cargo install` and `cargo build -p regia_cli` put it there).
///
/// # Errors
///
/// The binary is not there. `regia package --server` builds it only for a Linux package at a glibc
/// floor with an engine checkout ([`service_for_package`]).
fn service_binary_beside_regia(name: &str) -> Result<PathBuf> {
    let exe = std::env::current_exe().context("the running regia binary")?;
    let dir = exe.parent().context("regia has no directory")?;
    let path = dir.join(name);
    if path.is_file() {
        Ok(path)
    } else {
        bail!(
            "{name} was not found next to this regia binary ({path}); this server package ships \
             it. Build it for the package's platform (`cargo build -p regia_cli --bin {bin}`, with \
             `--target` for a cross package) and place it beside regia",
            path = path.display(),
            bin = name.trim_end_matches(".exe")
        )
    }
}

/// The binary `file_name` ([`lobby_hub_file_name`] or [`relay_file_name`]) a server package stages.
/// A Linux package at a glibc floor builds it
/// in the engine checkout for the game binary's `target` and `profile`
/// ([`package::build_engine_binary`]), so it loads wherever the server does. Without a
/// checkout (a downloaded `regia`), and for a Windows or host-glibc package, it is the build beside
/// `regia`; [`check_staged_service`] then holds it to the floor.
///
/// # Errors
///
/// The floor build failed, or there is no checkout and no such binary beside `regia`.
fn service_for_package(
    file_name: fn(bool) -> &'static str,
    windows: bool,
    at_glibc_floor: bool,
    profile: Profile,
    target: Option<&str>,
) -> Result<PathBuf> {
    if !windows && at_glibc_floor {
        if let Some(checkout) = regia_cli::new_project::engine_checkout() {
            let name = file_name(false);
            return package::build_engine_binary(&checkout, "regia_cli", name, profile, target).with_context(
                || {
                    format!(
                        "building {name} at the package's glibc floor in {}",
                        checkout.display()
                    )
                },
            );
        }
        tracing::warn!(
            "no engine checkout (set REGIA_ENGINE_DIR to build {name} at the package's glibc floor); \
             staging the {name} beside regia",
            name = file_name(false)
        );
    }
    service_binary_beside_regia(file_name(windows))
}

/// Holds the staged Linux binary `name` (the hub or the relay) to the package's glibc floor
/// ([`ship_check::check_linux_binary`]). A
/// newer requirement fails a Shipping package: it would not start where the game server does
/// (ADR-8891, ADR-14246). A dev package logs it and goes on.
///
/// # Errors
///
/// The binary needs a newer glibc than `floor` and `profile` is Shipping, or its ELF tables cannot be
/// read.
fn check_staged_service(staging: &Path, name: &str, floor: GlibcVersion, profile: Profile) -> Result<()> {
    match ship_check::check_linux_binary(&staging.join(name), floor) {
        Ok(_) => Ok(()),
        Err(err) if profile == Profile::Shipping => Err(err.context(format!(
            "{name} does not meet the server package's glibc floor; build it at the floor \
             (REGIA_ENGINE_DIR names an engine checkout) or package with `--glibc host`"
        ))),
        Err(err) => {
            tracing::warn!("{name}: {err:#}");
            Ok(())
        }
    }
}

/// `README-server.txt`: how to run the server (spec 76 § 4-§ 8).
#[must_use]
pub fn readme_text(project_name: &str, binary: &str) -> String {
    format!(
        "{project_name} dedicated server
================================================================

Run it:

    ./{binary}

It reads server.toml next to the binary. Everything below is in that file; the environment
(REGIA_SERVER_PORT, REGIA_SERVER_MAX_PLAYERS, REGIA_SERVER_LEVEL, REGIA_SERVER_PASSWORD) overrides
it, and the command line overrides both:

    --config PATH  --port N  --bind ADDR  --max-players N  --level PATH
    --name TEXT  --log-dir DIR  --console

After an engine update, ./{binary} --upgrade-config rewrites an older server.toml to the current
format (comments kept) and exits.

Configuration: server.toml
    [server] name, bind, port (UDP), max_players, password, tick_hz, motd, idle_tick_hz
    [levels] rotation, start_index, match_end_delay_s
    [net] client_rate_bytes, server_rate_bytes, send_every_ticks (absent: config/net.ron decides)
    [admin] token_file
    [status] enabled, bind, port
    [logs] dir, keep_files
A bad value prints one line per field and exits with code 2. Unknown keys warn and are ignored.

Stopping and reloading
    Linux: SIGTERM or SIGINT drains (players get `server_shutting_down`, up to 5 s) and exits 0; a
    second one exits at once. SIGHUP reloads name, motd, max_players, password, the rotation, the
    [net] rates and bans.ron; other fields need a restart.
    Windows: Ctrl+C, Ctrl+Break and closing the console drain; reload is the console command.

Console (a terminal, or --console): status, players, kick, ban, unban, bans, level, next, say,
reload, quit, serverkey, joincode, help. `help` lists their arguments.

Remote admin: a token in the [admin] token_file lets a connected client send console commands. The
file must be readable by its owner only (mode 0600 on Linux: no group or other access). It needs
the encrypted transport, so it is off on plain UDP.

Health endpoint: with [status] enabled = true, GET /health on status.bind:status.port returns JSON
with the state, tick, players, level, tick time and overruns; 503 while draining. Read-only.

Logs: under [logs] dir. One line per join, leave, kick, ban, travel and reload, and a stats line
per minute. A crash writes a report there too.

Exit codes
    0   normal shutdown
    2   configuration or command-line error
    3   a port could not be bound
    4   content error (pak, manifest or level)
    70  crash

Running under systemd (restarting is the supervisor's job):

    [Unit]
    Description={project_name} server
    After=network-online.target

    [Service]
    WorkingDirectory=/opt/{binary}
    ExecStart=/opt/{binary}/{binary}
    Restart=on-failure
    RestartSec=5
    KillSignal=SIGTERM
    TimeoutStopSec=10

    [Install]
    WantedBy=multi-user.target

The package also writes those units under deploy/ (regia-server.service and regia-hub.service,
which starts the packaged regia-lobby-hub with hub.toml) and tier.ron, the low residency cap.
A package made with --with-relay adds regia-relay.service. Every unit starts a binary in this
package. UDP ports above 1024 need no extra capability.
"
    )
}

/// Settings the unit files are filled from. Every field is a setting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UnitSettings {
    /// Account the process runs as.
    pub user: String,
    /// Group the process runs as.
    pub group: String,
    /// Install prefix. The working directory and the binary paths sit under it.
    pub prefix: String,
    /// File name of the packaged dedicated-server binary.
    pub server_binary: String,
    /// File name of the packaged lobby hub binary (`regia-lobby-hub`).
    pub hub_binary: String,
    /// File name of the packaged relay binary (`regia-relay`), when the package has one.
    pub relay_binary: Option<String>,
    /// Dedicated-server UDP port (`REGIA_SERVER_PORT`).
    pub server_port: u16,
    /// Hub key path (`--key-file`). A path setting, not a key. The hub's port, caps and limits
    /// are in the packaged `hub.toml`.
    pub hub_key: String,
}

impl UnitSettings {
    /// Defaults: user and group `regia`, prefix `/opt/regia`, server port 7777, the Linux hub
    /// binary, no relay, and the hub key at `/opt/regia/hub.key`.
    #[must_use]
    pub(crate) fn for_server_binary(binary: &str) -> Self {
        let prefix = "/opt/regia";
        Self {
            user: "regia".to_owned(),
            group: "regia".to_owned(),
            prefix: prefix.to_owned(),
            server_binary: binary.to_owned(),
            hub_binary: lobby_hub_file_name(false).to_owned(),
            relay_binary: None,
            server_port: 7777,
            hub_key: format!("{prefix}/hub.key"),
        }
    }
}

/// The dedicated server unit's stop timeout in seconds.
const SERVER_STOP_TIMEOUT_S: u64 = 10;

/// The stop timeout of the hub and relay units in seconds: the relay drain window
/// ([`regia_net::lobby::hub::HUB_RELAY_DRAIN_MS`]) plus 15 s, so systemd does not send SIGKILL
/// while the process can still exit 0 at the end of the window.
const RELAY_STOP_TIMEOUT_S: u64 = regia_net::lobby::hub::HUB_RELAY_DRAIN_MS / 1000 + 15;

/// The unit files: `(file name, unit text)`. Each one's ExecStart starts a packaged binary
/// (KI-NT-043, ADR-8891).
#[must_use]
pub(crate) fn systemd_units(settings: &UnitSettings) -> Vec<(&'static str, String)> {
    let server = unit_text(
        "Regia dedicated server",
        settings,
        SERVER_STOP_TIMEOUT_S,
        Some(&format!("REGIA_SERVER_PORT={}", settings.server_port)),
        &format!("{}/{}", settings.prefix, settings.server_binary),
        "Generated by regia package --server. The ExecStart path is the packaged binary.",
    );
    let hub = unit_text(
        "Regia lobby hub",
        settings,
        RELAY_STOP_TIMEOUT_S,
        None,
        &format!(
            "{prefix}/{bin} --config {prefix}/hub.toml --key-file {key}",
            prefix = settings.prefix,
            bin = settings.hub_binary,
            key = settings.hub_key
        ),
        "Generated by regia package --server. The ExecStart path is the packaged regia-lobby-hub; \
         its port, caps and limits are in hub.toml. The key file is created on first run.",
    );
    let mut units = vec![("regia-server.service", server), ("regia-hub.service", hub)];
    if let Some(bin) = &settings.relay_binary {
        let relay = unit_text(
            "Regia relay",
            settings,
            RELAY_STOP_TIMEOUT_S,
            None,
            &format!(
                "{prefix}/{bin} --config {prefix}/{RELAY_CONFIG_FILE}",
                prefix = settings.prefix
            ),
            "Generated by regia package --server --with-relay. The ExecStart path is the packaged \
             regia-relay; its port and limits are in regia-relay.toml.",
        );
        units.push(("regia-relay.service", relay));
    }
    units
}

fn unit_text(
    description: &str,
    settings: &UnitSettings,
    stop_timeout_s: u64,
    environment: Option<&str>,
    exec_start: &str,
    header: &str,
) -> String {
    let environment = environment.map_or_else(String::new, |env| format!("Environment={env}\n"));
    let (user, group, prefix) = (&settings.user, &settings.group, &settings.prefix);
    format!(
        "\
# {header}
# UDP ports above 1024 need no extra capability.
[Unit]
Description={description}
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User={user}
Group={group}
WorkingDirectory={prefix}
{environment}ExecStart={exec_start}
Restart=on-failure
RestartSec=5
NoNewPrivileges=true
KillSignal=SIGTERM
TimeoutStopSec={stop_timeout_s}

[Install]
WantedBy=multi-user.target
"
    )
}

/// Write `deploy/*.service` under `staging`.
///
/// # Errors
///
/// A directory or a file could not be written.
pub(crate) fn write_deploy_units(staging: &Path, settings: &UnitSettings) -> Result<()> {
    let deploy = staging.join("deploy");
    std::fs::create_dir_all(&deploy)?;
    for (name, text) in systemd_units(settings) {
        std::fs::write(deploy.join(name), text)?;
    }
    Ok(())
}

fn write_tier_ron(staging: &Path) -> Result<()> {
    let text = regia_framework::install_tier::InstallTier::low()
        .to_ron()
        .map_err(|err| anyhow!("tier.ron: {err}"))?;
    std::fs::write(staging.join("tier.ron"), text)?;
    Ok(())
}

/// Builds the package (spec 76 § 3). `resolved.server` is set.
///
/// # Errors
///
/// The build, a check or a copy failed.
pub fn package(
    project_dir: &Path,
    manifest: &Manifest,
    args: &PackageArgs,
    resolved: &ResolvedProfile,
) -> Result<PathBuf> {
    let platform = args.platform;
    let platform_name = package::platform_dir_name(platform);
    let windows = platform == Platform::Windows;
    let fmt = args
        .format
        .unwrap_or(if windows { Format::Zip } else { Format::Tar });
    match (windows, fmt) {
        (_, Format::Dir) | (false, Format::Tar) | (true, Format::Zip) => {}
        _ => bail!("--server packages are `dir`, `tar` (Linux) or `zip` (Windows)"),
    }
    let slug = format!("{}-server", package::staging_slug(manifest));
    // A split project's `server/` crate (ADR-2440), else the root or `launcher/` package.
    let target_pkg = crate::commands::server::server_cargo_target(project_dir)?;
    let cargo_pkg = target_pkg.package.as_str();
    check_server_feature(project_dir, cargo_pkg)?;
    let workspace = cargo_workspace_root(project_dir)?;

    let out_dir = args
        .out
        .clone()
        .unwrap_or_else(|| default_out_dir(project_dir, &format!("server-{platform_name}")));
    let staging = out_dir.join(&slug);
    if staging.exists() {
        std::fs::remove_dir_all(&staging)?;
    }
    std::fs::create_dir_all(staging.join("content"))?;

    // The build, on the floor glibc of a Linux server (spec 21) or cargo-xwin for Windows.
    let glibc = if windows {
        None
    } else {
        package::linux_glibc_floor(args)?
    };
    let linux_target = glibc.map(package::linux_glibc_target);
    let target = if windows {
        package::cross_target(Platform::Windows).map(str::to_owned)
    } else {
        linux_target
    };
    let target = target.as_deref();
    let allow_agent = resolved.allow_agent();
    // An agent server pulls the client crates in: a playtest profile says it wants that (ADR-1886).
    if allow_agent {
        tracing::warn!("profile allows the agent server: this server build links the client crates");
    } else {
        check_graph(
            &workspace,
            cargo_pkg,
            resolved,
            target.map(package::cargo_target_dir_name),
        )?;
    }
    package::build_cargo(project_dir, cargo_pkg, resolved, target)?;
    let built = package::find_binary(project_dir, &target_pkg.bin, args.profile, windows, target)?;
    let bin_name = format!("{}-server{}", target_pkg.bin, if windows { ".exe" } else { "" });
    let staged_bin = staging.join(&bin_name);
    std::fs::copy(&built, &staged_bin)?;
    package::keep_shipping_symbols(
        &built,
        &staged_bin,
        &out_dir,
        args.profile,
        if windows {
            SymbolFormat::Pdb
        } else {
            SymbolFormat::Dwarf
        },
    )?;
    if windows {
        if args.profile == Profile::Shipping {
            ship_check::check_no_build_machine_strings(&staged_bin, &workspace)?;
            ship_check::check_binary_features(&staged_bin, allow_agent, true)?;
        }
    } else {
        package::check_staged_linux_binary(&staged_bin, project_dir, args.profile, glibc, resolved)?;
    }
    if !allow_agent {
        check_binary_links_no_client(&staged_bin)?;
    }

    let content = build_profile::stage_server_content(
        project_dir,
        platform_name,
        resolved,
        &staging,
        &manifest.project.version,
    )?;
    if !staging.join("content/net-manifest.ron").is_file() {
        bail!("the server package has no content/net-manifest.ron");
    }

    let rotation = default_rotation(resolved, &content.kept.raw_set());
    if rotation.is_empty() {
        bail!(
            "the server package has no level: add a `.level.ron` under assets/, or `entry_levels` to the \
             `target = \"server\"` profile"
        );
    }
    std::fs::write(
        staging.join("server.toml"),
        server_toml_text(&manifest.project.name, &rotation),
    )?;
    let bans = BanList::default()
        .to_ron()
        .map_err(|e| anyhow::anyhow!("bans.ron: {e}"))?;
    std::fs::write(staging.join("bans.ron"), bans)?;
    std::fs::write(
        staging.join("README-server.txt"),
        readme_text(&manifest.project.name, &bin_name),
    )?;
    // The lobby hub ships with every server package, and its unit starts it (KI-NT-043).
    // The standalone relay ships on request.
    let at_floor = glibc.is_some();
    let hub = service_for_package(lobby_hub_file_name, windows, at_floor, args.profile, target)?;
    let relay = args
        .with_relay
        .then(|| service_for_package(relay_file_name, windows, at_floor, args.profile, target))
        .transpose()?;
    let mut units = UnitSettings::for_server_binary(&bin_name);
    units.hub_binary = lobby_hub_file_name(windows).to_owned();
    units.relay_binary = relay.is_some().then(|| relay_file_name(windows).to_owned());
    stage_services(&staging, &units, &hub, relay.as_deref())?;
    let service_names: Vec<&str> = std::iter::once(units.hub_binary.as_str())
        .chain(units.relay_binary.as_deref())
        .collect();
    if let Some(floor) = glibc {
        for name in &service_names {
            check_staged_service(&staging, name, floor, args.profile)?;
        }
    }
    write_tier_ron(&staging)?;
    package::copy_notices(
        &staging,
        project_dir,
        &package::sbom_triples(target),
        args.no_engine_credit,
    )?;
    let mut extra = serde_json::Map::new();
    if windows && args.sign {
        let mut exes = vec![staged_bin.clone()];
        exes.extend(service_names.iter().map(|name| staging.join(name)));
        extra.extend(package::sign_windows_exes(manifest, &exes)?);
    }
    extra.insert("target".into(), "server".into());
    if !windows {
        extra.insert(
            "glibc_floor".into(),
            glibc.map_or(serde_json::Value::from("host"), |v| v.to_string().into()),
        );
    }
    package::write_build_info(&staging, project_dir, manifest, extra)?;

    package::check_package_hygiene(project_dir, &staging, args.profile, None)?;

    if fmt == Format::Dir {
        package::final_artifact_hook(project_dir, &staging, args.profile, &[], None)?;
        outln!("{}", staging.display());
        return Ok(staging);
    }
    let archive = if windows {
        let zip = out_dir.join(format!("{slug}-windows.zip"));
        package::write_zip(&zip, &out_dir, &staging, &slug)?;
        zip
    } else {
        let tarball = out_dir.join(format!("{slug}-linux.tar.gz"));
        package::write_tarball(&tarball, &out_dir, &slug)?;
        tarball
    };
    package::final_artifact_hook(project_dir, &archive, args.profile, &[format!("{slug}/")], None)?;
    outln!("{}", archive.display());
    Ok(archive)
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_net::server_host::config::{CliOverrides, resolve_config};

    #[test]
    fn a_shipping_server_package_refuses_a_lobby_hub_past_the_glibc_floor() {
        use crate::commands::elf_versions::fixture::elf_with_needs;
        let dir = regia_test_utils::unique_temp_dir("server-hub-glibc");
        std::fs::create_dir_all(&dir).expect("dir");
        let newer = dir.join("regia-lobby-hub-newer");
        std::fs::write(
            &newer,
            elf_with_needs(&[("libc.so.6", &["GLIBC_2.2.5", "GLIBC_2.34"])]),
        )
        .expect("write fixture");
        let at_floor = dir.join("regia-lobby-hub-at-floor");
        std::fs::write(
            &at_floor,
            elf_with_needs(&[("libc.so.6", &["GLIBC_2.2.5", "GLIBC_2.31"])]),
        )
        .expect("write fixture");
        let floor = ship_check::STEAM_RUNTIME_GLIBC;
        let err = check_staged_service(&dir, "regia-lobby-hub-newer", floor, Profile::Shipping)
            .expect_err("a shipping package refuses a hub that needs glibc 2.34");
        let text = format!("{err:#}");
        assert!(
            text.contains("GLIBC_2.34") && text.contains("glibc floor"),
            "{text}"
        );
        check_staged_service(&dir, "regia-lobby-hub-newer", floor, Profile::Dev)
            .expect("a dev package logs the newer need");
        check_staged_service(&dir, "regia-lobby-hub-at-floor", floor, Profile::Shipping)
            .expect("a hub at the floor ships");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_lobby_hub_builds_in_the_engine_checkout_at_the_packages_glibc_floor() {
        let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let floor_target = package::linux_glibc_target(ship_check::STEAM_RUNTIME_GLIBC);
        let call = package::engine_binary_call(
            &checkout,
            "regia_cli",
            lobby_hub_file_name(false),
            Profile::Shipping,
            Some(&floor_target),
        )
        .expect("the engine checkout is a cargo workspace");
        let args = call.args.join(" ");
        assert!(args.starts_with("zigbuild --profile shipping"), "{args}");
        assert!(
            args.contains(&format!("--target {floor_target} -p regia_cli")),
            "{args}"
        );
        assert!(args.ends_with("--bin regia-lobby-hub"), "{args}");
        assert!(
            call.args.iter().any(|a| a.contains("--remap-path-prefix")),
            "a shipping hub keeps build paths out: {args}"
        );
        let workspace = regia_core::project_path::canonicalize_plain(&checkout).expect("checkout");
        assert_eq!(
            regia_core::project_path::canonicalize_plain(&call.workspace).expect("workspace"),
            workspace
        );
    }

    #[test]
    fn the_graph_check_names_forbidden_crates_only() {
        let clean = "regia v0.2.2 (/x)\nregia_net v0.2.2 (/x)\nregia_render_helpers v1.0.0\n";
        assert!(forbidden_in_tree(clean).is_empty());
        let dirty = "regia v0.2.2 (/x)\nregia_render v0.2.2 (/x) (*)\nwgpu v30.0.0\nwinit v0.30.13\n";
        assert_eq!(forbidden_in_tree(dirty), ["regia_render", "winit", "wgpu"]);
    }

    #[test]
    fn the_generated_server_toml_parses_and_keeps_the_rotation() {
        let dir = regia_test_utils::unique_temp_dir("server-toml");
        std::fs::create_dir_all(&dir).expect("dir");
        let text = server_toml_text(
            "My \"Game\"",
            &["levels/a.level.ron".to_string(), "levels/b.level.ron".to_string()],
        );
        std::fs::write(dir.join("server.toml"), &text).expect("write");
        let resolved = resolve_config(&dir, &CliOverrides::default(), &|_| None).expect("valid");
        assert_eq!(resolved.settings.name, "My \"Game\" Server");
        assert_eq!(
            resolved.settings.rotation,
            ["levels/a.level.ron", "levels/b.level.ron"]
        );
        assert!(resolved.warnings.is_empty(), "{:?}", resolved.warnings);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_rotation_is_named_as_the_server_looks_levels_up() {
        let mut profile = ResolvedProfile {
            name: "server".into(),
            cargo: Profile::Shipping,
            spec: None,
            server: true,
        };
        let kept: BTreeSet<String> = ["levels/a.level.ron", "data/t.ron"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(default_rotation(&profile, &kept), ["levels/a.level.ron"]);
        profile.spec = Some(crate::manifest::BuildProfile {
            entry_levels: vec![
                "assets/levels/b.level.ron".into(),
                "assets://levels/c.level.ron".into(),
            ],
            ..crate::manifest::BuildProfile::default()
        });
        assert_eq!(
            default_rotation(&profile, &kept),
            ["levels/b.level.ron", "levels/c.level.ron"]
        );
    }

    #[test]
    fn a_game_without_the_server_feature_is_told_how_to_add_it() {
        let dir = regia_test_utils::unique_temp_dir("server-feature");
        std::fs::create_dir_all(&dir).expect("dir");
        std::fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
        )
        .expect("write");
        let err = check_server_feature(&dir, "demo").expect_err("refused");
        assert!(err.to_string().contains("regia/server"), "{err}");
        std::fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n[features]\nserver = [\"regia/server\"]\n",
        )
        .expect("write");
        check_server_feature(&dir, "demo").expect("declared");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// ADR-2440: a split project (the `net-game` template) packages its `server/` crate, whose
    /// `server` feature is a marker the server build's `--features server` names.
    #[test]
    fn a_split_project_packages_its_server_crate() {
        let dir = regia_test_utils::unique_temp_dir("server-split-package");
        std::fs::create_dir_all(dir.join("server")).expect("dir");
        std::fs::write(dir.join("Cargo.toml"), "[workspace]\nmembers = [\"server\"]\n").expect("write");
        let template = regia_templates::template_files("net-game")
            .and_then(|files| files.iter().find(|(p, _)| *p == "server/Cargo.toml"))
            .map(|(_, text)| {
                text.replace("{{crate_name}}", "arena")
                    .replace("{{engine}}", "../engine")
            })
            .expect("the template's server manifest");
        std::fs::write(dir.join("server/Cargo.toml"), &template).expect("write");
        let target = crate::commands::server::server_cargo_target(&dir).expect("target");
        assert_eq!(
            (target.package.as_str(), target.bin.as_str()),
            ("arena_server", "arena_server")
        );
        check_server_feature(&dir, "arena_server").expect("the template declares the marker");
        std::fs::write(
            dir.join("server/Cargo.toml"),
            "[package]\nname = \"arena_server\"\nversion = \"0.1.0\"\n",
        )
        .expect("write");
        assert!(check_server_feature(&dir, "arena_server").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_binary_with_a_client_type_path_fails() {
        let dir = regia_test_utils::unique_temp_dir("server-bin");
        std::fs::create_dir_all(&dir).expect("dir");
        let bin = dir.join("server");
        // A string literal that names a client type is not a link: `regia_scene` has some.
        std::fs::write(&bin, b"\0\0regia_net::session\0regia_audio::AudioEmitter\0").expect("write");
        check_binary_links_no_client(&bin).expect("clean");
        for linked in [
            &b"\0\0crates/regia_render/src/lib.rs\0"[..],
            b"\0\0_ZN4wgpu6device\0",
            b"\0\0/cargo/registry/src/x/winit-0.30.13/src/window.rs\0",
        ] {
            std::fs::write(&bin, linked).expect("write");
            assert!(check_binary_links_no_client(&bin).is_err());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_readme_lists_the_exit_codes_and_a_supervisor_example() {
        let text = readme_text("Arena", "arena-server");
        for needle in [
            "./arena-server",
            "Restart=on-failure",
            "SIGHUP",
            "70  crash",
            "/health",
            "mode 0600",
            "serverkey, joincode",
        ] {
            assert!(text.contains(needle), "{needle}");
        }
        assert!(text.contains("deploy/"));
        assert!(text.contains("tier.ron"));
    }

    #[test]
    fn server_package_writes_systemd_units() {
        let settings = UnitSettings::for_server_binary("arena-server");
        let units = systemd_units(&settings);
        assert_eq!(
            [units[0].0, units[1].0],
            ["regia-server.service", "regia-hub.service"]
        );
        for (name, text) in &units {
            let lower = text.to_ascii_lowercase();
            assert!(!lower.contains("ironreach"), "{name}");
            for needle in [
                "After=network-online.target",
                "Wants=network-online.target",
                "Type=simple",
                "User=regia",
                "Group=regia",
                "WorkingDirectory=/opt/regia",
                "Restart=on-failure",
                "RestartSec=5",
                "NoNewPrivileges=true",
                "WantedBy=multi-user.target",
                "UDP ports above 1024",
            ] {
                assert!(text.contains(needle), "{name} missing {needle}");
            }
        }
        let server = &units[0].1;
        assert!(server.contains("ExecStart=/opt/regia/arena-server"));
        assert!(server.contains("REGIA_SERVER_PORT=7777"));
        assert!(units[1].1.contains(
            "ExecStart=/opt/regia/regia-lobby-hub --config /opt/regia/hub.toml --key-file /opt/regia/hub.key"
        ));
        assert!(units[1].1.contains("hub.toml"));
        assert!(
            !units[1].1.contains("Environment="),
            "the hub reads hub.toml, not the environment"
        );

        let dir = regia_test_utils::unique_temp_dir("server-units");
        std::fs::create_dir_all(&dir).expect("dir");
        write_deploy_units(&dir, &settings).expect("units");
        write_tier_ron(&dir).expect("tier");
        for name in ["regia-server.service", "regia-hub.service"] {
            assert!(dir.join("deploy").join(name).is_file(), "{name}");
        }
        assert!(
            !dir.join("deploy/regia-relay.service").exists(),
            "no relay unit without --with-relay"
        );
        let tier = regia_framework::install_tier::read_tier(&dir.join("tier.ron")).expect("tier");
        assert_eq!(tier.tier, "low");
        assert_eq!(tier.texture_max_px, 1024);
        assert_eq!(tier.preset_max, "Medium");
    }

    /// The server package stages the hub binary, a default `hub.toml` and one README section.
    #[test]
    fn server_package_with_lobby_hub_stages_the_binary() {
        let dir = regia_test_utils::unique_temp_dir("lobby-hub-stage");
        let staging = dir.join("game-server");
        std::fs::create_dir_all(&staging).expect("staging");
        std::fs::write(
            staging.join("README-server.txt"),
            readme_text("Arena", "arena-server"),
        )
        .expect("readme");
        let stub = dir.join("regia-lobby-hub");
        std::fs::write(&stub, b"stub-binary").expect("stub");
        stage_lobby_hub_into(&staging, &stub).expect("stage");
        assert_eq!(
            std::fs::read(staging.join("regia-lobby-hub")).expect("binary"),
            b"stub-binary"
        );
        let toml = std::fs::read_to_string(staging.join("hub.toml")).expect("hub.toml");
        // The staged default is the current hub.toml version (v2 since ADR-10900), not a pinned number.
        let current = format!(
            "format_version = {}",
            regia_net::lobby::hub::HUB_TOML_FORMAT_VERSION
        );
        assert!(toml.contains(&current), "{toml}");
        assert!(toml.contains("port = 7810"), "{toml}");
        assert!(toml.contains("enabled = true"), "{toml}");
        assert!(toml.contains("port = 7812"), "{toml}");
        let readme = std::fs::read_to_string(staging.join("README-server.txt")).expect("readme");
        assert!(readme.contains("Lobby hub"), "{readme}");
        assert!(readme.contains("hub.toml"), "{readme}");
        assert!(readme.contains("hub_key_mismatch"), "{readme}");
        assert!(readme.contains("two processes"), "{readme}");
        stage_lobby_hub_into(&staging, &stub).expect("stage again");
        let again = std::fs::read_to_string(staging.join("README-server.txt")).expect("readme");
        assert_eq!(again.matches("Lobby hub").count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// KI-NT-043 (ADR-8891): every unit under `deploy/` starts a binary that is in the package,
    /// and the hub unit's arguments parse with `regia-lobby-hub`'s own command line. It failed on
    /// the merge base: the relay unit started `/opt/regia/relay` and the hub unit
    /// `/opt/regia/hub --listen ...`, neither of which the package ships.
    #[test]
    fn every_deploy_unit_starts_a_binary_the_package_ships() {
        use clap::Parser as _;
        let dir = regia_test_utils::unique_temp_dir("server-units-shipped");
        let staging = dir.join("arena-server");
        std::fs::create_dir_all(&staging).expect("staging");
        std::fs::write(staging.join("arena-server"), b"server").expect("server");
        let stub = dir.join(lobby_hub_file_name(false));
        std::fs::write(&stub, b"hub").expect("stub");
        stage_lobby_hub_into(&staging, &stub).expect("stage");
        let settings = UnitSettings::for_server_binary("arena-server");
        write_deploy_units(&staging, &settings).expect("units");
        let mut units = 0;
        for entry in std::fs::read_dir(staging.join("deploy")).expect("deploy") {
            let path = entry.expect("entry").path();
            let text = std::fs::read_to_string(&path).expect("unit");
            let exec = text
                .lines()
                .find_map(|line| line.strip_prefix("ExecStart="))
                .expect("an ExecStart line");
            let argv: Vec<&str> = exec.split_whitespace().collect();
            let installed = argv[0]
                .strip_prefix(&format!("{}/", settings.prefix))
                .expect("under the install prefix");
            assert!(
                staging.join(installed).is_file(),
                "{} starts {installed}, which the package does not ship",
                path.display()
            );
            if installed == lobby_hub_file_name(false) {
                let args = regia_cli::lobby_hub_args::LobbyHubArgs::try_parse_from(argv.iter().copied())
                    .unwrap_or_else(|e| panic!("regia-lobby-hub refuses {exec}: {e}"));
                assert_eq!(args.config, std::path::Path::new("/opt/regia/hub.toml"));
                let config = args.config.file_name().expect("file name");
                assert!(staging.join(config).is_file(), "hub.toml is staged");
                assert_eq!(
                    args.key_file.as_deref(),
                    Some(std::path::Path::new("/opt/regia/hub.key"))
                );
                assert_eq!(args.port, None, "the port comes from hub.toml");
            }
            units += 1;
        }
        assert_eq!(units, 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `--with-relay` adds the binary, a config the relay reads and a unit that starts it with
    /// both. Without the flag the package has none of them.
    #[test]
    fn server_package_with_relay_contains_the_binary_and_config() {
        use clap::Parser as _;
        #[derive(clap::Parser)]
        struct Cli {
            #[command(flatten)]
            package: PackageArgs,
        }
        let flags = |argv: &[&str]| Cli::try_parse_from(argv).map(|cli| cli.package.with_relay);
        assert!(
            matches!(flags(&["package", "--platform", "linux", "--server"]), Ok(false)),
            "off by default"
        );
        assert!(matches!(
            flags(&["package", "--platform", "linux", "--server", "--with-relay"]),
            Ok(true)
        ));

        let dir = regia_test_utils::unique_temp_dir("server-with-relay");
        let hub = dir.join(lobby_hub_file_name(false));
        let relay = dir.join(relay_file_name(false));
        std::fs::write(&hub, b"hub").expect("hub stub");
        std::fs::write(&relay, b"relay").expect("relay stub");

        let without = dir.join("without");
        std::fs::create_dir_all(&without).expect("staging");
        let mut units = UnitSettings::for_server_binary("arena-server");
        stage_services(&without, &units, &hub, None).expect("stage");
        for name in ["regia-relay", RELAY_CONFIG_FILE, "deploy/regia-relay.service"] {
            assert!(!without.join(name).exists(), "{name} needs --with-relay");
        }

        let staging = dir.join("with");
        std::fs::create_dir_all(&staging).expect("staging");
        units.relay_binary = Some(relay_file_name(false).to_owned());
        stage_services(&staging, &units, &hub, Some(&relay)).expect("stage");
        assert_eq!(
            std::fs::read(staging.join("regia-relay")).expect("binary"),
            b"relay"
        );
        let config = std::fs::read_to_string(staging.join(RELAY_CONFIG_FILE)).expect("config");
        let section = regia_cli::relay_loop::parse_relay_config(&config)
            .expect("the sample config is valid")
            .relay;
        let hub_toml = std::fs::read_to_string(staging.join("hub.toml")).expect("hub.toml");
        let hub_doc = regia_net::lobby::hub::HubDocument::from_toml(&hub_toml).expect("valid hub.toml");
        assert_ne!(
            section.port, hub_doc.relay.port,
            "both units can run on one machine"
        );
        let readme = std::fs::read_to_string(staging.join("README-server.txt")).expect("readme");
        assert_eq!(readme.matches("Standalone relay").count(), 1, "{readme}");

        let unit = std::fs::read_to_string(staging.join("deploy/regia-relay.service")).expect("unit");
        let line = |key: &str| {
            unit.lines()
                .find_map(|line| line.strip_prefix(key))
                .unwrap_or_else(|| panic!("no {key} in {unit}"))
        };
        let argv: Vec<&str> = line("ExecStart=").split_whitespace().collect();
        assert_eq!(argv[0], "/opt/regia/regia-relay");
        let args = regia_cli::relay_args::RelayArgs::try_parse_from(argv).expect("regia-relay's arguments");
        assert_eq!(
            args.config.as_deref(),
            Some(Path::new("/opt/regia/regia-relay.toml"))
        );
        let stop_s: u64 = line("TimeoutStopSec=").parse().expect("seconds");
        assert!(stop_s > regia_net::lobby::hub::HUB_RELAY_DRAIN_MS / 1000);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Spec 89 § 16.8 and the packaged README: the hub exits 0 after the relay drain window
    /// (30 s of the process clock). The generated unit uses the dedicated server's
    /// `TimeoutStopSec=10`, so systemd sends SIGKILL while an issued allocation is still
    /// inside that window. The relay port stays in `hub.toml`; this is the stop timeout.
    #[test]
    fn hub_unit_stop_timeout_covers_the_relay_drain() {
        let settings = UnitSettings::for_server_binary("arena-server");
        let units = systemd_units(&settings);
        let hub = units
            .iter()
            .find(|(name, _)| *name == "regia-hub.service")
            .map(|(_, text)| text.as_str())
            .expect("regia-hub.service");
        let timeout = hub
            .lines()
            .find_map(|line| line.strip_prefix("TimeoutStopSec="))
            .expect("TimeoutStopSec");
        let secs: u64 = timeout.trim().parse().expect("an integer number of seconds");
        let drain_s = regia_net::lobby::hub::HUB_RELAY_DRAIN_MS / 1000;
        assert!(
            secs > drain_s,
            "regia-hub.service TimeoutStopSec={secs}s kills the process before the {drain_s}s relay drain can exit 0"
        );
    }

    #[test]
    fn kib_net_nat_config_server_package_writes_v5_port_mapping() {
        let text = server_toml_text("Arena", &["levels/a.level.ron".to_owned()]);
        assert!(text.starts_with("format_version = 5\n"), "{text}");
        assert!(text.contains("port_mapping = true"), "{text}");
        let parsed = regia_net::server_host::config::ServerSettings::from_toml(&text)
            .expect("generated v5 server.toml parses");
        assert_eq!(parsed.format_version, 5);
    }

    #[test]
    fn kib_setup_install_automation_server_manifests_and_service_units() {
        use clap::Parser as _;

        for windows in [false, true] {
            let dir = regia_test_utils::unique_temp_dir("kib_server_manifests");
            let staging = dir.join("arena-server");
            std::fs::create_dir_all(&staging).expect("staging");
            let bin_name = if windows {
                "arena-server.exe"
            } else {
                "arena-server"
            };
            let hub_name = lobby_hub_file_name(windows);
            std::fs::write(staging.join(bin_name), b"server-bin").expect("server bin");
            let hub_stub = dir.join(hub_name);
            std::fs::write(&hub_stub, b"hub-bin").expect("hub bin");

            std::fs::write(
                staging.join("server.toml"),
                server_toml_text("Arena", &["levels/a.level.ron".to_string()]),
            )
            .expect("server.toml");
            let bans = BanList::default().to_ron().expect("bans");
            std::fs::write(staging.join("bans.ron"), bans).expect("bans.ron");
            std::fs::write(staging.join("README-server.txt"), readme_text("Arena", bin_name))
                .expect("readme");
            stage_lobby_hub_into(&staging, &hub_stub).expect("stage hub");
            let mut units = UnitSettings::for_server_binary(bin_name);
            units.hub_binary = hub_name.to_owned();
            write_deploy_units(&staging, &units).expect("deploy units");
            write_tier_ron(&staging).expect("tier.ron");

            // No standalone relay service unit: relay runs inside regia-lobby-hub via hub.toml.
            assert!(!staging.join("deploy/regia-relay.service").exists());
            for unit_file in ["regia-server.service", "regia-hub.service"] {
                let text =
                    std::fs::read_to_string(staging.join("deploy").join(unit_file)).expect("read unit");
                let exec = text
                    .lines()
                    .find_map(|l| l.strip_prefix("ExecStart="))
                    .expect("ExecStart");
                let argv: Vec<&str> = exec.split_whitespace().collect();
                let rel_bin = argv[0]
                    .strip_prefix(&format!("{}/", units.prefix))
                    .expect("under prefix");
                assert!(
                    staging.join(rel_bin).is_file(),
                    "{unit_file} references `{rel_bin}` which is absent from staging"
                );
                if unit_file == "regia-hub.service" {
                    let parsed =
                        regia_cli::lobby_hub_args::LobbyHubArgs::try_parse_from(argv.iter().copied())
                            .expect("hub CLI args parse");
                    let cfg_name = parsed.config.file_name().expect("hub.toml name");
                    assert!(staging.join(cfg_name).is_file(), "hub.toml staged");
                    let hub_toml = std::fs::read_to_string(staging.join(cfg_name)).expect("hub.toml");
                    assert!(
                        hub_toml.contains("enabled = true"),
                        "in-process relay enabled: {hub_toml}"
                    );
                }
            }
            let resolved =
                resolve_config(&staging, &CliOverrides::default(), &|_| None).expect("server.toml valid");
            assert_eq!(resolved.settings.rotation, ["levels/a.level.ron"]);
            let tier = regia_framework::install_tier::read_tier(&staging.join("tier.ron")).expect("tier");
            assert_eq!(tier.tier, "low");

            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
