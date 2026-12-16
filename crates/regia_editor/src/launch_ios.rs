// SPDX-License-Identifier: MPL-2.0
//! Launch on the iOS Simulator and on an iOS device (spec 140 § 5.4, ADR-10926,
//! `book/agents/editor-launch.md` § iOS).
//!
//! Mirrors the Android launch: the editor lists the targets with `xcrun` (`simctl list devices
//! available --json` for Simulators, `devicectl list devices --json-output <file>` for paired
//! devices), packages the `.app` with `regia package --platform ios --format app --json` (`--sim` or
//! `--device`), then runs `regia install-ios --no-build --app <app> --sim|--device <udid>
//! --dev-launch <value> --json` as the launch's long-running child: it installs and launches the
//! app, prints its JSON result line, then streams the app's console (the Android launch's logcat).
//! iOS targets need a Mac (`ios_needs_macos` elsewhere).
//!
//! The agent transport (ADR-8472's dev launch fields):
//! - **Simulator:** the app listens on the Mac's loopback at the port the launch chose (Simulator
//!   apps share the Mac's network stack), so the launch writes that endpoint into its agent directory
//!   as soon as the app runs.
//! - **Device:** the launch sets the dev launch's `h` field to this Mac's LAN address, so the app
//!   starts its LAN listener that admits only this Mac (ADR-10755). The device's own address comes
//!   from the app's console line `regia agent listening <addr>:<port>`; it is reported as the
//!   launch's `agent` URL (connect with `regia_agent::client::Client::connect_remote` and the launch
//!   token). Without that line the launch logs `ios_device_agent_unknown` once and keeps running.
//!
//! Device names can hold a person's name, so nothing here reads them: devices are shown by model and
//! UDID only.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::{
    Halt, LaunchError, LaunchState, LaunchTools, SHORT_CALL, Sink, StepResult, Worker, codes as launch_codes,
    kill_tree, parse_package_artifact, run_short,
};

/// The iOS launch's own error codes (lowercase ascii, listed on `book/agents/editor-launch.md`).
pub mod codes {
    /// An iOS target was asked for on a host that is not a Mac.
    pub const NEEDS_MACOS: &str = "ios_needs_macos";
    /// `xcrun` (Xcode) was not found or did not answer.
    pub const NO_XCRUN: &str = "ios_no_xcrun";
    /// The device app never printed its `regia agent listening` line, so the launch has no agent URL
    /// (logged once; the launch keeps running).
    pub const DEVICE_AGENT_UNKNOWN: &str = "ios_device_agent_unknown";

    /// Every code, for the book page and its test.
    pub const ALL: &[&str] = &[NEEDS_MACOS, NO_XCRUN, DEVICE_AGENT_UNKNOWN];
}

/// How long a device launch waits for the app's `regia agent listening` line before it logs
/// [`codes::DEVICE_AGENT_UNKNOWN`].
const AGENT_LINE_WAIT: Duration = Duration::from_secs(30);

/// The console line the device app prints when its LAN agent listener is up (ADR-10755).
pub const AGENT_LISTENING_PREFIX: &str = "regia agent listening ";

/// One iOS Simulator or paired iOS device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IosDevice {
    /// The UDID (`--sim` / `--device` of `regia install-ios`).
    pub udid: String,
    /// The model (`iPhone 17`, `iPad (9th generation)`); never the user's device name.
    pub model: String,
    /// The OS (`iOS 27.2`), when known.
    pub os: String,
    /// Simulator: `booted` or `shutdown`. Device: `paired`, `unpaired` or `developer_mode_off`.
    pub state: String,
    /// Whether a launch can use it.
    pub usable: bool,
    /// A Simulator (`true`) or a physical device.
    pub simulator: bool,
}

impl IosDevice {
    /// The launch bar's label: model, OS and UDID (no device name).
    #[must_use]
    pub fn label(&self) -> String {
        let state = if self.usable {
            String::new()
        } else {
            format!(" ({})", self.state)
        };
        format!("{} {} {}{state}", self.model, self.os, self.udid)
    }

    /// `editor.launch_devices`' row: `{ udid, model, os, state, usable, simulator }`.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "udid": self.udid,
            "model": self.model,
            "os": self.os,
            "state": self.state,
            "usable": self.usable,
            "simulator": self.simulator,
        })
    }
}

/// `iOS 27.2` from a Simulator runtime id (`com.apple.CoreSimulator.SimRuntime.iOS-27-2`); `None`
/// for a runtime that is not iOS (watchOS, tvOS, visionOS).
fn ios_runtime_label(runtime: &str) -> Option<String> {
    let tail = runtime.rsplit('.').next()?;
    let version = tail.strip_prefix("iOS-")?;
    Some(format!("iOS {}", version.replace('-', ".")))
}

/// The model of a Simulator from its device type id (`...SimDeviceType.iPhone-17-Pro` →
/// `iPhone 17 Pro`).
fn simulator_model(device_type: Option<&str>) -> String {
    device_type
        .and_then(|id| id.rsplit('.').next())
        .filter(|tail| !tail.is_empty())
        .map_or_else(|| "Simulator".to_owned(), |tail| tail.replace('-', " "))
}

/// The available iOS Simulators of `xcrun simctl list devices available --json`. Unavailable
/// entries and non-iOS runtimes are skipped; the Simulator's (user-editable) name is not read.
#[must_use]
pub fn parse_simctl_devices(text: &str) -> Vec<IosDevice> {
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return Vec::new();
    };
    let Some(runtimes) = value["devices"].as_object() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (runtime, list) in runtimes {
        let Some(os) = ios_runtime_label(runtime) else {
            continue;
        };
        for device in list.as_array().into_iter().flatten() {
            if device["isAvailable"].as_bool() == Some(false) {
                continue;
            }
            let Some(udid) = device["udid"].as_str().filter(|u| !u.is_empty()) else {
                continue;
            };
            out.push(IosDevice {
                udid: udid.to_owned(),
                model: simulator_model(device["deviceTypeIdentifier"].as_str()),
                os: os.clone(),
                state: device["state"].as_str().unwrap_or("unknown").to_ascii_lowercase(),
                usable: true,
                simulator: true,
            });
        }
    }
    out
}

/// The paired iOS (and iPadOS) devices of `xcrun devicectl list devices --json-output <file>`.
/// The device's name is not read; a device that is not paired, or has Developer Mode off, is listed
/// but not usable.
#[must_use]
pub fn parse_devicectl_devices(text: &str) -> Vec<IosDevice> {
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for device in value["result"]["devices"].as_array().into_iter().flatten() {
        let hardware = &device["hardwareProperties"];
        // devicectl also lists booted Simulators (`reality: simulated`); the Simulator target has
        // its own list.
        if !matches!(hardware["platform"].as_str(), Some("iOS" | "iPadOS"))
            || hardware["reality"].as_str() == Some("simulated")
        {
            continue;
        }
        let Some(udid) = hardware["udid"].as_str().filter(|u| !u.is_empty()) else {
            continue;
        };
        let model = ["marketingName", "productType", "deviceType"]
            .iter()
            .find_map(|key| hardware[*key].as_str().filter(|s| !s.is_empty()))
            .unwrap_or("iOS device")
            .to_owned();
        let os = device["deviceProperties"]["osVersionNumber"]
            .as_str()
            .map(|v| format!("iOS {v}"))
            .unwrap_or_default();
        let paired = device["connectionProperties"]["pairingState"].as_str() == Some("paired");
        let developer_mode_off =
            device["deviceProperties"]["developerModeStatus"].as_str() == Some("disabled");
        let state = if !paired {
            "unpaired"
        } else if developer_mode_off {
            "developer_mode_off"
        } else {
            "paired"
        };
        out.push(IosDevice {
            udid: udid.to_owned(),
            model,
            os,
            state: state.to_owned(),
            usable: paired && !developer_mode_off,
            simulator: false,
        });
    }
    out
}

/// The numeric parts of an OS label (`iOS 27.2` → `[27, 2]`), for "newest runtime first".
fn os_key(os: &str) -> Vec<u32> {
    os.split(|c: char| !c.is_ascii_digit())
        .filter(|part| !part.is_empty())
        .filter_map(|part| part.parse().ok())
        .collect()
}

/// The Simulator a launch uses: `wanted` (a UDID) when it is listed; else the booted iPhone; else
/// the first iPhone of the newest iOS runtime; else the first Simulator listed.
///
/// # Errors
///
/// `launch_no_device` when nothing (or not `wanted`) is listed.
pub fn choose_simulator(devices: &[IosDevice], wanted: Option<&str>) -> Result<String, LaunchError> {
    if let Some(udid) = wanted {
        return devices
            .iter()
            .find(|d| d.udid.eq_ignore_ascii_case(udid))
            .map(|d| d.udid.clone())
            .ok_or_else(|| {
                LaunchError::new(
                    launch_codes::NO_DEVICE,
                    format!("Simulator {udid} is not available (`xcrun simctl list devices available`)"),
                )
            });
    }
    let iphones = || devices.iter().filter(|d| d.model.starts_with("iPhone"));
    if let Some(booted) = iphones().find(|d| d.state == "booted") {
        return Ok(booted.udid.clone());
    }
    let newest = iphones().map(|d| os_key(&d.os)).max();
    iphones()
        .find(|d| Some(os_key(&d.os)) == newest)
        .or_else(|| devices.first())
        .map(|d| d.udid.clone())
        .ok_or_else(|| {
            LaunchError::new(
                launch_codes::NO_DEVICE,
                "no iOS Simulator is available (Xcode → Settings → Components installs a runtime)",
            )
        })
}

/// The paired device a launch uses: `wanted` (a UDID) when it is listed and usable, else the only
/// usable one.
///
/// # Errors
///
/// `launch_no_device` or `launch_device_ambiguous`.
pub fn choose_ios_device(devices: &[IosDevice], wanted: Option<&str>) -> Result<String, LaunchError> {
    if let Some(udid) = wanted {
        return match devices.iter().find(|d| d.udid.eq_ignore_ascii_case(udid)) {
            Some(d) if d.usable => Ok(d.udid.clone()),
            Some(d) => Err(LaunchError::new(
                launch_codes::NO_DEVICE,
                format!("device {udid} is {}, not ready", d.state),
            )),
            None => Err(LaunchError::new(
                launch_codes::NO_DEVICE,
                format!("device {udid} is not paired with this Mac"),
            )),
        };
    }
    let usable: Vec<&IosDevice> = devices.iter().filter(|d| d.usable).collect();
    match usable.as_slice() {
        [] => Err(LaunchError::new(
            launch_codes::NO_DEVICE,
            "no paired iOS device with Developer Mode on (Xcode → Window → Devices and Simulators)",
        )),
        [one] => Ok(one.udid.clone()),
        several => Err(LaunchError::new(
            launch_codes::DEVICE_AMBIGUOUS,
            format!(
                "{} iOS devices are paired ({}); name one",
                several.len(),
                several
                    .iter()
                    .map(|d| d.udid.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        )),
    }
}

/// Refuses an iOS launch on a host that is not a Mac (`os` is `std::env::consts::OS`).
///
/// # Errors
///
/// [`codes::NEEDS_MACOS`] off macOS.
pub fn require_macos(os: &str) -> Result<(), LaunchError> {
    if os == "macos" {
        Ok(())
    } else {
        Err(LaunchError::new(
            codes::NEEDS_MACOS,
            format!("iOS launches need a Mac with Xcode; this host is {os}"),
        ))
    }
}

/// The `regia package` arguments of an iOS launch: the `.app` for the Simulator (`--sim`) or for the
/// chosen device `udid` (`--device <udid>`, so the CLI signs with a profile that lists that device),
/// with the cargo profile `profile`.
#[must_use]
pub fn package_args(project: &Path, simulator: bool, udid: &str, profile: &str) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "package".into(),
        "--project".into(),
        project.display().to_string(),
        "--platform".into(),
        "ios".into(),
        "--format".into(),
        "app".into(),
        "--profile".into(),
        profile.into(),
        "--json".into(),
    ];
    if simulator {
        args.push("--sim".into());
    } else {
        args.extend(["--device".into(), udid.into()]);
    }
    args
}

/// The `regia install-ios` arguments of an iOS launch: install `app` on `udid` and launch it with
/// the dev launch `value` (none when the launch carries no option). `console` keeps the call running
/// with the app's console streamed (the launch's long-running child); without it the call returns
/// after the launch (`--no-console`).
#[must_use]
pub fn install_args(
    project: &Path,
    app: &Path,
    simulator: bool,
    udid: &str,
    dev_launch: Option<&str>,
    console: bool,
) -> Vec<String> {
    let mut args = vec![
        "install-ios".into(),
        "--project".into(),
        project.display().to_string(),
        "--no-build".into(),
        "--app".into(),
        app.display().to_string(),
        if simulator { "--sim" } else { "--device" }.into(),
        udid.into(),
    ];
    if let Some(value) = dev_launch {
        args.extend(["--dev-launch".into(), value.into()]);
    }
    if !console {
        args.push("--no-console".into());
    }
    args.push("--json".into());
    args
}

/// The `xcrun` arguments that end the launched app: `simctl terminate <udid> <bundle id>` on the
/// Simulator; `devicectl device process terminate --device <udid> --pid <pid>` on a device (`None`
/// without its pid).
#[must_use]
pub fn terminate_args(simulator: bool, udid: &str, app: &IosApp) -> Option<Vec<String>> {
    if simulator {
        return Some(vec![
            "simctl".into(),
            "terminate".into(),
            udid.into(),
            app.bundle_id.clone(),
        ]);
    }
    app.pid.map(|pid| {
        vec![
            "devicectl".into(),
            "device".into(),
            "process".into(),
            "terminate".into(),
            "--device".into(),
            udid.into(),
            "--pid".into(),
            pid.to_string(),
        ]
    })
}

/// The app a launch started (from `regia install-ios`'s JSON result line).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IosApp {
    /// The bundle identifier.
    pub bundle_id: String,
    /// The app's pid, when `install-ios` reported one.
    pub pid: Option<u32>,
}

/// The iOS facts of a launch, beside the shared launch state.
#[derive(Debug, Clone, Default)]
pub(crate) struct IosState {
    /// The app this launch started.
    pub(crate) app: Option<IosApp>,
    /// Device: the app's agent URL (`ws://<device address>:<port>`), from its console.
    pub(crate) agent: Option<String>,
}

/// One `regia install-ios --json` result line: `Ok` with the started app, `Err((code, message))`
/// for `{"ok": false, "error": {...}}`; `None` for any other line (the app's console).
#[must_use]
pub fn parse_install_result(line: &str) -> Option<Result<IosApp, (String, String)>> {
    let value: Value = serde_json::from_str(line.trim()).ok()?;
    match value.get("ok")?.as_bool()? {
        true => {
            let bundle_id = value["bundle_id"].as_str()?.to_owned();
            let pid = value["pid"].as_u64().and_then(|pid| u32::try_from(pid).ok());
            Some(Ok(IosApp { bundle_id, pid }))
        }
        false => {
            let error = &value["error"];
            let code = error["code"].as_str().unwrap_or("install_ios_failed").to_owned();
            let message = error["message"]
                .as_str()
                .or_else(|| error.as_str())
                .unwrap_or("regia install-ios failed")
                .to_owned();
            Some(Err((code, message)))
        }
    }
}

/// The address of a `regia agent listening <addr>:<port>` console line (the device app's LAN agent
/// listener, ADR-10755); `None` for any other line.
#[must_use]
pub fn parse_agent_listening(line: &str) -> Option<SocketAddr> {
    let at = line.find(AGENT_LISTENING_PREFIX)?;
    line[at + AGENT_LISTENING_PREFIX.len()..]
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

/// The first private LAN address among `candidates` (RFC 1918, IPv4 link-local, IPv6 ULA or
/// link-local; `regia_framework::dev_launch::is_private_lan_address`): the address a device app's
/// LAN listener admits.
#[must_use]
pub fn pick_lan_address(candidates: &[IpAddr]) -> Option<IpAddr> {
    candidates
        .iter()
        .copied()
        .find(|ip| regia_framework::dev_launch::is_private_lan_address(*ip))
}

/// This Mac's LAN addresses: the local address of an unconnected-then-connected UDP socket toward a
/// few routable addresses (a UDP `connect` sends no packet; it only picks the route).
fn local_addresses() -> Vec<IpAddr> {
    let probes = [
        SocketAddr::from((Ipv4Addr::new(192, 168, 1, 1), 9)),
        SocketAddr::from((Ipv4Addr::new(10, 0, 0, 1), 9)),
        SocketAddr::from((Ipv4Addr::new(172, 16, 0, 1), 9)),
        SocketAddr::from((Ipv4Addr::new(192, 0, 2, 1), 9)),
    ];
    probes
        .iter()
        .filter_map(|probe| {
            let socket = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
            socket.connect(probe).ok()?;
            socket.local_addr().ok().map(|addr| addr.ip())
        })
        .collect()
}

/// This Mac's LAN address for a device launch's `h` dev launch field, when it has one.
#[must_use]
pub fn lan_address() -> Option<IpAddr> {
    pick_lan_address(&local_addresses())
}

/// A free port on the Mac's loopback for a Simulator app's agent listener (Simulator apps share the
/// Mac's network stack), or `None` when none can be bound.
#[must_use]
pub fn free_loopback_port() -> Option<u16> {
    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).ok()?;
    listener
        .local_addr()
        .ok()
        .map(|addr| addr.port())
        .filter(|port| *port >= regia_framework::dev_launch::MIN_PORT)
}

/// Distinguishes the temp files of concurrent `devicectl --json-output` calls of one process.
static JSON_OUTPUT_COUNTER: AtomicU64 = AtomicU64::new(0);

impl LaunchTools {
    /// `xcrun`: the override, else `xcrun` on `PATH`, else plain `xcrun`.
    #[must_use]
    pub fn xcrun_program(&self) -> PathBuf {
        self.xcrun
            .clone()
            .or_else(|| self.find_on_path("xcrun"))
            .unwrap_or_else(|| PathBuf::from("xcrun"))
    }

    /// Lists the iOS Simulators (`simulator`) or the paired iOS devices.
    ///
    /// # Errors
    ///
    /// [`codes::NEEDS_MACOS`] off macOS; [`codes::NO_XCRUN`] when `xcrun` cannot run or fails.
    pub fn list_ios_devices(&self, simulator: bool) -> Result<Vec<IosDevice>, LaunchError> {
        require_macos(std::env::consts::OS)?;
        let xcrun = self.xcrun_program();
        let failed = |what: &str, detail: String| {
            LaunchError::new(
                codes::NO_XCRUN,
                format!(
                    "`xcrun {what}` failed ({detail}); install Xcode and run `regia doctor --platform ios`"
                ),
            )
        };
        if simulator {
            let mut cmd = self.command(&xcrun);
            cmd.args(["simctl", "list", "devices", "available", "--json"]);
            return match run_short(cmd, SHORT_CALL) {
                Ok((Some(status), out, _)) if status.success() => Ok(parse_simctl_devices(&out)),
                Ok((status, _, _)) => Err(failed(
                    "simctl list devices",
                    status.map_or_else(|| "timed out".to_owned(), |s| s.to_string()),
                )),
                Err(e) => Err(failed("simctl list devices", e.to_string())),
            };
        }
        let file = std::env::temp_dir().join(format!(
            "regia-devicectl-{}-{}.json",
            std::process::id(),
            JSON_OUTPUT_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let mut cmd = self.command(&xcrun);
        cmd.args(["devicectl", "list", "devices", "--json-output"])
            .arg(&file);
        let ran = run_short(cmd, SHORT_CALL);
        let text = std::fs::read_to_string(&file);
        let _ = std::fs::remove_file(&file);
        match ran {
            Ok((Some(status), _, _)) if status.success() => text
                .map(|text| parse_devicectl_devices(&text))
                .map_err(|e| failed("devicectl list devices", e.to_string())),
            Ok((status, _, _)) => Err(failed(
                "devicectl list devices",
                status.map_or_else(|| "timed out".to_owned(), |s| s.to_string()),
            )),
            Err(e) => Err(failed("devicectl list devices", e.to_string())),
        }
    }

    /// Ends the app a launch started (Stop); a failure is logged.
    pub(crate) fn terminate_ios_app(&self, simulator: bool, udid: &str, app: &IosApp) {
        let Some(args) = terminate_args(simulator, udid, app) else {
            tracing::warn!(target: super::LOG_TARGET, "launch: {} has no pid to terminate on {udid}", app.bundle_id);
            return;
        };
        let mut cmd = self.command(self.xcrun_program());
        cmd.args(&args);
        if let Err(e) = run_short(cmd, SHORT_CALL) {
            tracing::warn!(target: super::LOG_TARGET, "launch: terminate {}: {e}", app.bundle_id);
        }
    }
}

impl Worker {
    /// The iOS launch: package the `.app`, then run `regia install-ios` with the console as the
    /// launch's long-running child, watching its lines for the result and the agent address.
    pub(super) fn run_ios(&self, simulator: bool) -> StepResult<()> {
        let Some(udid) = self.device.clone() else {
            return Err(Halt::Failed(LaunchError::new(
                launch_codes::NO_DEVICE,
                "no iOS Simulator or device was chosen",
            )));
        };
        self.enter(LaunchState::Building, "package")?;
        let profile = self.profile.as_ref().map_or("dev", |p| p.build_profile.as_str());
        let mut cmd = self.tools.command(self.tools.cli_program());
        cmd.args(package_args(&self.project, simulator, &udid, profile))
            .current_dir(&self.project);
        let packaged = self.run("package", cmd, Sink::Collect)?;
        let app = match parse_package_artifact(&packaged.stdout.join("\n")) {
            Some(app) if packaged.status.success() => app,
            _ => {
                for line in &packaged.stdout {
                    self.note(line);
                }
                return Err(self.fail(
                    launch_codes::BUILD_FAILED,
                    format!("regia package --platform ios failed ({})", packaged.status),
                ));
            }
        };
        self.shared().lock().artifact = Some(app.clone());

        self.enter(LaunchState::Installing, "install")?;
        let options = regia_framework::dev_launch::DevLaunch {
            start_level: self.profile.as_ref().and_then(|p| p.start_level.clone()),
            args: self.app_arguments(),
            agent: self.transport.clone(),
            remote_assets: None,
        };
        let value = if options.is_empty() {
            None
        } else {
            Some(
                options
                    .encode()
                    .map_err(|e| self.fail(launch_codes::PROFILE_INVALID, format!("launch options: {e}")))?,
            )
        };
        if !simulator && self.transport.is_none() {
            self.note("no private LAN address on this Mac: the device app starts without its agent listener");
        }
        let mut cmd = self.tools.command(self.tools.cli_program());
        cmd.args(install_args(
            &self.project,
            &app,
            simulator,
            &udid,
            value.as_deref(),
            true,
        ))
        .current_dir(&self.project);
        let seen = self.shared().lock().lines;
        self.shared().lock().app_started = true;
        let spawned = self.spawn("install-ios", cmd, Sink::Log)?;
        self.watch(spawned.token, seen, simulator)
    }

    /// Follows `regia install-ios` until it exits: its JSON result line starts the run (and, on the
    /// Simulator, the agent transport); a device app's `regia agent listening` line gives the agent
    /// URL.
    fn watch(&self, token: u64, mut seen: u64, simulator: bool) -> StepResult<()> {
        let mut started: Option<Instant> = None;
        let mut agent_known = simulator;
        let mut agent_note = false;
        loop {
            let (fresh, exited) = {
                let mut inner = self.shared().lock();
                if inner.stop {
                    return Err(Halt::Stopped);
                }
                let new = usize::try_from(inner.lines - seen).unwrap_or(usize::MAX);
                let take = new.min(inner.tail.len());
                let skip = inner.tail.len() - take;
                let fresh: Vec<String> = inner.tail.iter().skip(skip).cloned().collect();
                seen = inner.lines;
                let Some(pos) = inner.children.iter().position(|t| t.token == token) else {
                    return Err(Halt::Stopped);
                };
                let exited = match inner.children[pos].child.try_wait() {
                    Ok(Some(status)) => {
                        inner.children.remove(pos);
                        Some(Some(status))
                    }
                    Ok(None) => None,
                    Err(_) => {
                        let mut tracked = inner.children.remove(pos);
                        kill_tree(&mut tracked.child);
                        let _ = tracked.child.wait();
                        Some(None)
                    }
                };
                (fresh, exited)
            };
            for line in &fresh {
                match parse_install_result(line) {
                    Some(Ok(app)) if started.is_none() => {
                        started = Some(Instant::now());
                        self.app_running(app, simulator)?;
                    }
                    Some(Err((code, message))) => {
                        self.end_child(token);
                        let launch_code = if code.contains("install") {
                            launch_codes::INSTALL_FAILED
                        } else {
                            launch_codes::START_FAILED
                        };
                        return Err(self.fail(launch_code, format!("regia install-ios: {code}: {message}")));
                    }
                    _ => {}
                }
                if !simulator && let Some(addr) = parse_agent_listening(line) {
                    agent_known = true;
                    self.shared().lock().ios.agent = Some(format!("ws://{addr}"));
                    self.note(format!(
                        "agent: ws://{addr} (regia_agent Client::connect_remote with the launch token)"
                    ));
                }
            }
            if let Some(status) = exited {
                let status = status.map_or_else(|| "an unknown status".to_owned(), |s| s.to_string());
                if started.is_none() {
                    return Err(self.fail(
                        launch_codes::START_FAILED,
                        format!("regia install-ios exited with {status} before the app started"),
                    ));
                }
                self.note(format!("the app's console ended ({status})"));
                let mut inner = self.shared().lock();
                if !inner.stop {
                    inner.state = LaunchState::Exited;
                }
                drop(inner);
                self.shared().changed.notify_all();
                return Ok(());
            }
            if !agent_known && !agent_note && started.is_some_and(|at| at.elapsed() >= AGENT_LINE_WAIT) {
                agent_note = true;
                self.note(format!(
                    "{}: the device app printed no `{}<addr>:<port>` line in {} s (agent build? Local Network allowed?); the launch keeps running",
                    codes::DEVICE_AGENT_UNKNOWN,
                    AGENT_LISTENING_PREFIX.trim_end(),
                    AGENT_LINE_WAIT.as_secs()
                ));
            }
            let inner = self.shared().lock();
            if inner.lines == seen {
                drop(self.shared().changed.wait_timeout(inner, super::POLL * 4));
            }
        }
    }

    /// The app runs: record it, open the Simulator's agent transport, enter Running.
    fn app_running(&self, app: IosApp, simulator: bool) -> StepResult<()> {
        self.note(format!(
            "{} running{}",
            app.bundle_id,
            app.pid.map(|pid| format!(" as pid {pid}")).unwrap_or_default()
        ));
        {
            let mut inner = self.shared().lock();
            inner.pid = app.pid;
            inner.ios.app = Some(app.clone());
        }
        if simulator && let (Some(transport), Some(dir)) = (&self.transport, &self.agent_dir) {
            match crate::device_transport::write_host_endpoint(
                dir,
                transport.port,
                app.pid.unwrap_or(0),
                &app.bundle_id,
                &transport.token,
            ) {
                Ok(()) => {
                    self.shared().lock().forward = Some(transport.port);
                    self.note(format!(
                        "agent transport: 127.0.0.1:{} (the Simulator shares the Mac's loopback)",
                        transport.port
                    ));
                }
                Err(e) => self.note(format!(
                    "agent transport not advertised in {}: {e}",
                    dir.display()
                )),
            }
        }
        let mut inner = self.shared().lock();
        if inner.stop {
            return Err(Halt::Stopped);
        }
        Self::running(&mut inner, "console");
        drop(inner);
        self.shared().changed.notify_all();
        Ok(())
    }

    /// Kills and reaps the child `token` (a failed `install-ios`).
    fn end_child(&self, token: u64) {
        let mut inner = self.shared().lock();
        if let Some(pos) = inner.children.iter().position(|t| t.token == token) {
            let mut tracked = inner.children.remove(pos);
            drop(inner);
            kill_tree(&mut tracked.child);
            let _ = tracked.child.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIMCTL: &str = r#"{
      "devices": {
        "com.apple.CoreSimulator.SimRuntime.iOS-26-0": [
          { "udid": "AAAA-OLD", "name": "Jane's iPhone", "state": "Shutdown", "isAvailable": true,
            "deviceTypeIdentifier": "com.apple.CoreSimulator.SimDeviceType.iPhone-16" }
        ],
        "com.apple.CoreSimulator.SimRuntime.iOS-27-2": [
          { "udid": "BBBB-PAD", "name": "iPad Air", "state": "Shutdown", "isAvailable": true,
            "deviceTypeIdentifier": "com.apple.CoreSimulator.SimDeviceType.iPad-Air-11-inch-M3" },
          { "udid": "CCCC-NEW", "name": "iPhone 17", "state": "Shutdown", "isAvailable": true,
            "deviceTypeIdentifier": "com.apple.CoreSimulator.SimDeviceType.iPhone-17" },
          { "udid": "DDDD-GONE", "name": "iPhone 15", "state": "Shutdown", "isAvailable": false,
            "deviceTypeIdentifier": "com.apple.CoreSimulator.SimDeviceType.iPhone-15" }
        ],
        "com.apple.CoreSimulator.SimRuntime.watchOS-12-0": [
          { "udid": "EEEE-WATCH", "name": "Watch", "state": "Booted", "isAvailable": true,
            "deviceTypeIdentifier": "com.apple.CoreSimulator.SimDeviceType.Apple-Watch-Series-11-46mm" }
        ]
      }
    }"#;

    const DEVICECTL: &str = r#"{
      "info": { "outcome": "success" },
      "result": { "devices": [
        { "identifier": "11111111-2222",
          "deviceProperties": { "name": "Jane Doe's iPhone", "osVersionNumber": "27.2.1", "developerModeStatus": "enabled" },
          "hardwareProperties": { "udid": "00008150-000000000000A001", "marketingName": "iPhone 17 Pro Max",
            "productType": "iPhone18,2", "platform": "iOS", "deviceType": "iPhone" },
          "connectionProperties": { "pairingState": "paired", "transportType": "localNetwork" } },
        { "identifier": "33333333-4444",
          "deviceProperties": { "name": "Jane Doe's iPad", "osVersionNumber": "18.3.1", "developerModeStatus": "disabled" },
          "hardwareProperties": { "udid": "00008030-000000000000A002", "productType": "iPad12,1", "platform": "iOS" },
          "connectionProperties": { "pairingState": "paired" } },
        { "identifier": "55555555-6666",
          "deviceProperties": { "name": "Jane's Watch" },
          "hardwareProperties": { "udid": "WATCH-UDID", "platform": "watchOS" },
          "connectionProperties": { "pairingState": "paired" } },
        { "identifier": "77777777-8888",
          "deviceProperties": { "name": "iPhone 17", "osVersionNumber": "27.2" },
          "hardwareProperties": { "udid": "SIM-UDID", "productType": "iPhone18,3", "platform": "iOS", "reality": "simulated" },
          "connectionProperties": { "pairingState": "paired", "transportType": "sameMachine" } }
      ] }
    }"#;

    #[test]
    fn targets_parse_and_print_as_their_protocol_names() {
        use super::super::LaunchTarget;
        for (name, target) in [
            ("ios-simulator", LaunchTarget::IosSimulator),
            ("ios-device", LaunchTarget::IosDevice),
        ] {
            assert_eq!(LaunchTarget::parse(name), Some(target));
            assert_eq!(target.as_str(), name);
            assert!(target.is_ios());
        }
        assert!(!LaunchTarget::Android.is_ios() && !LaunchTarget::Standalone.is_ios());
        assert_eq!(LaunchTarget::parse("ios"), None);
    }

    #[test]
    fn simctl_lists_available_ios_simulators_by_model_and_picks_the_newest_iphone() {
        let devices = parse_simctl_devices(SIMCTL);
        let udids: Vec<&str> = devices.iter().map(|d| d.udid.as_str()).collect();
        // Unavailable and watchOS entries are skipped.
        assert_eq!(udids, ["AAAA-OLD", "BBBB-PAD", "CCCC-NEW"]);
        assert_eq!(devices[2].model, "iPhone 17");
        assert_eq!(devices[2].os, "iOS 27.2");
        assert!(devices.iter().all(|d| d.simulator && d.usable));
        // No booted iPhone: the first iPhone of the newest runtime, not the older runtime's.
        assert_eq!(choose_simulator(&devices, None).expect("pick"), "CCCC-NEW");
        // A booted iPhone wins.
        let mut booted = devices.clone();
        booted[0].state = "booted".into();
        assert_eq!(choose_simulator(&booted, None).expect("pick"), "AAAA-OLD");
        // A named UDID (any case) is taken; an unknown one is refused.
        assert_eq!(
            choose_simulator(&devices, Some("bbbb-pad")).expect("named"),
            "BBBB-PAD"
        );
        let err = choose_simulator(&devices, Some("ZZZZ")).expect_err("unknown");
        assert_eq!(err.code, launch_codes::NO_DEVICE);
        assert_eq!(
            choose_simulator(&[], None).expect_err("none").code,
            launch_codes::NO_DEVICE
        );
        assert!(parse_simctl_devices("not json").is_empty());
    }

    #[test]
    fn devicectl_lists_ios_devices_by_model_and_udid_without_their_names() {
        let devices = parse_devicectl_devices(DEVICECTL);
        assert_eq!(
            devices.len(),
            2,
            "the watch is not an iOS device, the Simulator not a device"
        );
        assert_eq!(devices[0].udid, "00008150-000000000000A001");
        assert_eq!(devices[0].model, "iPhone 17 Pro Max");
        assert_eq!(devices[0].os, "iOS 27.2.1");
        assert!(devices[0].usable && !devices[0].simulator);
        // Developer Mode off: listed, not usable.
        assert_eq!(devices[1].model, "iPad12,1");
        assert_eq!(devices[1].state, "developer_mode_off");
        assert!(!devices[1].usable);
        // Nothing rendered carries a device name.
        let rendered: String = devices
            .iter()
            .map(|d| format!("{} {}", d.label(), d.to_json()))
            .collect();
        assert!(!rendered.contains("Jane"), "{rendered}");
        let rendered: String = parse_simctl_devices(SIMCTL)
            .iter()
            .map(|d| format!("{} {}", d.label(), d.to_json()))
            .collect();
        assert!(!rendered.contains("Jane"), "{rendered}");
        // The only usable device is picked; a named unusable one is refused.
        assert_eq!(
            choose_ios_device(&devices, None).expect("one"),
            "00008150-000000000000A001"
        );
        let err = choose_ios_device(&devices, Some("00008030-000000000000A002")).expect_err("dev mode off");
        assert_eq!(err.code, launch_codes::NO_DEVICE);
        let mut two = devices.clone();
        two[1].usable = true;
        assert_eq!(
            choose_ios_device(&two, None).expect_err("two").code,
            launch_codes::DEVICE_AMBIGUOUS
        );
        assert_eq!(
            choose_ios_device(&[], None).expect_err("none").code,
            launch_codes::NO_DEVICE
        );
    }

    #[test]
    fn package_and_install_argv_are_exact() {
        let project = Path::new("/p");
        assert_eq!(
            package_args(project, true, "SIM-UDID", "dev"),
            [
                "package",
                "--project",
                "/p",
                "--platform",
                "ios",
                "--format",
                "app",
                "--profile",
                "dev",
                "--json",
                "--sim"
            ]
        );
        assert_eq!(
            package_args(project, false, "UDID", "dev")[10..],
            ["--device", "UDID"],
            "the device build checks its profile against the chosen device"
        );
        assert_eq!(
            install_args(
                project,
                Path::new("/p/dist/ios/Hello.app"),
                false,
                "UDID",
                Some("v1.p47801"),
                false
            ),
            [
                "install-ios",
                "--project",
                "/p",
                "--no-build",
                "--app",
                "/p/dist/ios/Hello.app",
                "--device",
                "UDID",
                "--dev-launch",
                "v1.p47801",
                "--no-console",
                "--json"
            ]
        );
        // The launch's own call keeps the console (its long-running child) and may carry no options.
        assert_eq!(
            install_args(project, Path::new("/a.app"), true, "SIM", None, true),
            [
                "install-ios",
                "--project",
                "/p",
                "--no-build",
                "--app",
                "/a.app",
                "--sim",
                "SIM",
                "--json"
            ]
        );
        let app = IosApp {
            bundle_id: "com.example.hello".into(),
            pid: Some(42),
        };
        assert_eq!(
            terminate_args(true, "SIM", &app).expect("sim"),
            ["simctl", "terminate", "SIM", "com.example.hello"]
        );
        assert_eq!(
            terminate_args(false, "UDID", &app).expect("device"),
            [
                "devicectl",
                "device",
                "process",
                "terminate",
                "--device",
                "UDID",
                "--pid",
                "42"
            ]
        );
        let no_pid = IosApp { pid: None, ..app };
        assert_eq!(terminate_args(false, "UDID", &no_pid), None);
    }

    #[test]
    fn ios_targets_are_refused_off_the_mac() {
        for os in ["linux", "windows", "android", "ios"] {
            assert_eq!(require_macos(os).expect_err(os).code, codes::NEEDS_MACOS);
        }
        assert!(require_macos("macos").is_ok());
        for code in codes::ALL {
            assert!(code.starts_with("ios_"), "{code}");
            assert!(
                code.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'),
                "{code}"
            );
        }
        // The hint of an iOS code points at the book page.
        let rpc = require_macos("linux").expect_err("linux").rpc();
        assert_eq!(rpc.data.expect("data")["code"], codes::NEEDS_MACOS);
    }

    #[test]
    fn the_result_line_and_the_listening_line_parse() {
        assert_eq!(
            parse_install_result(
                r#"{"ok":true,"target":"device","udid":"U","bundle_id":"com.example.hello","pid":812}"#
            ),
            Some(Ok(IosApp {
                bundle_id: "com.example.hello".into(),
                pid: Some(812)
            }))
        );
        assert_eq!(
            parse_install_result(
                r#"{"ok":true,"target":"simulator","udid":"U","bundle_id":"a.b","pid":null}"#
            ),
            Some(Ok(IosApp {
                bundle_id: "a.b".into(),
                pid: None
            }))
        );
        assert_eq!(
            parse_install_result(
                r#"{"ok":false,"error":{"code":"ios_profile_expired","message":"renew it"}}"#
            ),
            Some(Err(("ios_profile_expired".into(), "renew it".into())))
        );
        assert_eq!(parse_install_result("2026-11-25 frame 120"), None);
        assert_eq!(parse_install_result(r#"{"frame":1}"#), None);

        assert_eq!(
            parse_agent_listening("INFO regia agent listening 192.168.1.57:47812"),
            Some("192.168.1.57:47812".parse().expect("addr"))
        );
        assert_eq!(
            parse_agent_listening("regia agent listening [fe80::1]:47812 (lan)"),
            Some("[fe80::1]:47812".parse().expect("addr"))
        );
        assert_eq!(parse_agent_listening("regia agent listening soon"), None);
        assert_eq!(parse_agent_listening("agent ready"), None);
    }

    #[test]
    fn the_lan_address_is_the_first_private_one() {
        let ip = |s: &str| s.parse::<IpAddr>().expect("ip");
        assert_eq!(
            pick_lan_address(&[ip("127.0.0.1"), ip("8.8.8.8"), ip("192.168.1.57"), ip("10.0.0.2")]),
            Some(ip("192.168.1.57"))
        );
        assert_eq!(pick_lan_address(&[ip("127.0.0.1"), ip("203.0.113.5")]), None);
        assert_eq!(pick_lan_address(&[]), None);
    }
}

#[cfg(all(test, unix))]
mod review_tests {
    use super::super::{Inner, LineLog, Shared};
    use super::*;
    use std::collections::VecDeque;
    use std::os::unix::fs::PermissionsExt as _;
    use std::sync::{Arc, Condvar, Mutex, atomic::AtomicBool};

    #[test]
    fn review_ios_device_package_checks_the_selected_devices_profile() {
        let dir = regia_test_utils::TempDir::new("ios-review-selected-device");
        let cli = dir.path().join("regia");
        // The fake exits at the package step, before any install or device operation. Record
        // one argument per line, preserving the boundary after --device.
        let body = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nexit 1\n",
            dir.path().join("package-args").display()
        );
        let tmp = cli.with_extension("tmp");
        std::fs::write(&tmp, body).expect("fake CLI");
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).expect("executable");
        std::fs::rename(&tmp, &cli).expect("publish fake CLI");
        let shared = Arc::new(Shared {
            inner: Mutex::new(Inner {
                state: LaunchState::Building,
                step: String::new(),
                steps: Vec::new(),
                error: None,
                tail: VecDeque::new(),
                step_tail: VecDeque::new(),
                lines: 0,
                pid: None,
                exit_code: None,
                artifact: None,
                children: Vec::new(),
                next_token: 0,
                stop: false,
                app_started: false,
                group: None,
                forward: None,
                ios: IosState::default(),
                remote_cache: None,
                code_reload: super::super::CodeReloadStatus::default(),
                step_diagnostics: Vec::new(),
            }),
            changed: Condvar::new(),
            cache_teardown: Mutex::new(()),
            cancel: AtomicBool::new(false),
        });
        let worker = Worker {
            profile: None,
            log: LineLog { id: 1, shared },
            tools: LaunchTools {
                cli: Some(cli),
                ..LaunchTools::default()
            },
            project: dir.path().to_path_buf(),
            level: None,
            device: Some("SELECTED-DEVICE-UDID".into()),
            app_id: None,
            adb: None,
            agent_dir: None,
            transport: None,
            connector: None,
            overlay_args: Vec::new(),
            profiling: None,
        };
        assert!(worker.run_ios(false).is_err(), "the fake stops at packaging");
        let recorded = std::fs::read_to_string(dir.path().join("package-args")).expect("argv");
        let args: Vec<&str> = recorded.lines().collect();
        assert!(
            args.windows(2)
                .any(|pair| pair == ["--device", "SELECTED-DEVICE-UDID"]),
            "profile selection must validate the launch's chosen device before building, got {args:?}"
        );
    }
}
