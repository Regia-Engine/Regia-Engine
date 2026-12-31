// SPDX-License-Identifier: MPL-2.0
//! `regia install-ios`: install and launch an iOS package on the Simulator (`xcrun simctl`) or on
//! an iPhone or iPad (`xcrun devicectl`), the iOS counterpart of `regia install-android`
//! (`docs/specs/140-ios.md` § 5.4, ADR-10926).
//!
//! Without `--app` it packages first (`regia package --platform ios --sim|--device`). Dev launch
//! options (ADR-8472) reach the app as `--regia-dev-launch <value>` (`regia_framework::dev_launch`
//! reads argv on iOS). With `--json` one result line is printed as soon as the app runs, before
//! its console streams, so a tool (the editor's Launch on iOS) can read it while the app keeps
//! running.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::{Args, Parser};

use super::package::{self, PackageArgs, package_ios};
use crate::manifest::Manifest;
use crate::process;

/// How long to wait for a Simulator app to advertise its agent server (`--attach`).
const AGENT_TIMEOUT: Duration = Duration::from_secs(60);

/// The fix hint of every `xcrun` call.
const XCODE_FIX: &str = "Install Xcode and select it (`sudo xcode-select -s /Applications/Xcode.app`); \
                         `regia doctor --platform ios` checks the setup";

/// Arguments of `regia install-ios`.
#[derive(Debug, Clone, Args)]
pub struct InstallIosArgs {
    /// Project directory (contains `Regia.toml`).
    #[arg(long, default_value = ".")]
    pub project: PathBuf,
    /// Install on the iOS Simulator (the default): a UDID from `xcrun simctl list devices`, or
    /// none for the booted iPhone Simulator, else the newest runtime's first iPhone.
    #[arg(long, value_name = "UDID", num_args = 0..=1, default_missing_value = "", conflicts_with = "device")]
    pub sim: Option<String>,
    /// Install on the iPhone or iPad with this UDID (`xcrun devicectl list devices`), paired with
    /// this Mac and in Developer Mode.
    #[arg(long, value_name = "UDID")]
    pub device: Option<String>,
    /// Install this `.app` instead of packaging (it must be built for the chosen target).
    #[arg(long, value_name = "APP")]
    pub app: Option<PathBuf>,
    /// Install the `.app` of the last `regia package --platform ios` (`dist/ios/<Name>.app`)
    /// instead of packaging.
    #[arg(long)]
    pub no_build: bool,
    /// Dev launch options (ADR-8472, `DevLaunch::encode`), passed as `--regia-dev-launch <value>`.
    #[arg(long, value_name = "VALUE")]
    pub dev_launch: Option<String>,
    /// An argument for the app (repeatable), after the dev launch option.
    #[arg(long = "arg", value_name = "ARG", allow_hyphen_values = true)]
    pub app_args: Vec<String>,
    /// Return once the app runs instead of streaming its console.
    #[arg(long)]
    pub no_console: bool,
    /// Print one JSON line when the app runs (`ok`, `target`, `udid`, `bundle_id`, `pid`, `app`),
    /// or `ok: false` with an `error` object; every other line goes to stderr.
    #[arg(long)]
    pub json: bool,
    /// Remove the project's app (`[project] id`) from the Simulator or device and stop.
    #[arg(long, conflicts_with_all = ["app", "no_build", "dev_launch", "app_args"])]
    pub uninstall: bool,
}

/// Where the app goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallTarget {
    /// A Simulator by UDID.
    Simulator(String),
    /// A device by UDID.
    Device(String),
}

impl InstallTarget {
    /// The UDID.
    #[must_use]
    pub fn udid(&self) -> &str {
        match self {
            Self::Simulator(udid) | Self::Device(udid) => udid,
        }
    }

    /// `simulator` or `device`.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Simulator(_) => "simulator",
            Self::Device(_) => "device",
        }
    }
}

/// One Simulator from `xcrun simctl list devices available --json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Simulator {
    /// Its UDID.
    pub udid: String,
    /// Its display name (`iPhone 17` unless the user renamed it).
    pub name: String,
    /// The device type it simulates (`com.apple.CoreSimulator.SimDeviceType.iPhone-17`); empty
    /// when `simctl` did not report one.
    pub device_type: String,
    /// `Booted`, `Shutdown`, ...
    pub state: String,
    /// The runtime's iOS version as numbers (`[27, 2]`).
    pub version: Vec<u32>,
}

impl Simulator {
    /// Whether it is booted.
    #[must_use]
    pub fn booted(&self) -> bool {
        self.state == "Booted"
    }

    /// Whether it simulates an iPhone: decided by its device type (names are editable), or by its
    /// name only when `simctl` reported no device type.
    #[must_use]
    pub fn is_iphone(&self) -> bool {
        if self.device_type.is_empty() {
            self.name.starts_with("iPhone")
        } else {
            self.device_type.contains(".SimDeviceType.iPhone")
        }
    }
}

/// The available iOS Simulators in `simctl list devices available --json` output (other
/// platforms' runtimes and unavailable devices are skipped).
///
/// # Errors
/// Output that is not the `simctl` JSON shape.
pub fn parse_simulators(json: &str) -> Result<Vec<Simulator>> {
    let value: serde_json::Value = serde_json::from_str(json).context("unexpected `simctl list` output")?;
    let runtimes = value["devices"]
        .as_object()
        .context("unexpected `simctl list` output: no devices object")?;
    let mut out = Vec::new();
    for (runtime, devices) in runtimes {
        let Some(version) = runtime.rsplit_once(".iOS-").map(|(_, v)| v) else {
            continue;
        };
        let version: Vec<u32> = version.split('-').filter_map(|p| p.parse().ok()).collect();
        for device in devices.as_array().into_iter().flatten() {
            if device["isAvailable"].as_bool() == Some(false) {
                continue;
            }
            let (Some(udid), Some(name)) = (device["udid"].as_str(), device["name"].as_str()) else {
                continue;
            };
            out.push(Simulator {
                udid: udid.to_owned(),
                name: name.to_owned(),
                device_type: device["deviceTypeIdentifier"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                state: device["state"].as_str().unwrap_or_default().to_owned(),
                version: version.clone(),
            });
        }
    }
    Ok(out)
}

/// The Simulator to use: the named UDID; else a booted iPhone; else the first iPhone of the newest
/// runtime; else any booted Simulator.
///
/// # Errors
/// The named UDID is not available, or there is no iOS Simulator (`ios_simulator_missing`).
pub fn pick_simulator<'a>(simulators: &'a [Simulator], udid: Option<&str>) -> Result<&'a Simulator> {
    if let Some(udid) = udid.filter(|u| !u.trim().is_empty()) {
        return simulators
            .iter()
            .find(|s| s.udid.eq_ignore_ascii_case(udid.trim()))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "ios_simulator_missing: no available iOS Simulator has the UDID {udid} (`xcrun simctl list devices available`)"
                )
            });
    }
    let iphone = |s: &&Simulator| s.is_iphone();
    simulators
        .iter()
        .filter(iphone)
        .find(|s| s.booted())
        .or_else(|| {
            let newest = simulators.iter().filter(iphone).map(|s| &s.version).max()?;
            simulators.iter().filter(iphone).find(|s| &s.version == newest)
        })
        .or_else(|| simulators.iter().find(|s| s.booted()))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "ios_simulator_missing: no iOS Simulator is installed. Add an iOS runtime in Xcode > Settings > Components"
            )
        })
}

/// The pid in `simctl launch` output (`com.example.mygame: 41234`).
#[must_use]
pub fn parse_simctl_pid(line: &str) -> Option<u32> {
    line.trim().rsplit_once(": ")?.1.trim().parse().ok()
}

/// The launched process's pid in a `devicectl … --json-output` file (the first
/// `processIdentifier` number anywhere in it).
#[must_use]
pub fn parse_devicectl_pid(json: &str) -> Option<u32> {
    fn find(value: &serde_json::Value) -> Option<u64> {
        match value {
            serde_json::Value::Object(map) => map
                .get("processIdentifier")
                .and_then(serde_json::Value::as_u64)
                .or_else(|| map.values().find_map(find)),
            serde_json::Value::Array(items) => items.iter().find_map(find),
            _ => None,
        }
    }
    find(&serde_json::from_str(json).ok()?).and_then(|pid| u32::try_from(pid).ok())
}

/// The `xcrun` arguments that write the device's running processes to `json_output`.
#[must_use]
pub fn processes_command(udid: &str, json_output: &Path) -> Vec<String> {
    vec![
        "devicectl".into(),
        "device".into(),
        "info".into(),
        "processes".into(),
        "--device".into(),
        udid.into(),
        "--timeout".into(),
        PROCESS_LIST_TIMEOUT_SECS.to_string(),
        "--json-output".into(),
        json_output.display().to_string(),
    ]
}

/// The pid of the one process in a `devicectl device info processes` file whose executable URL ends
/// in `executable` (`<Name>.app/<executable>`). None when no process or more than one matches: a
/// wrong pid would aim a later terminate at another app.
#[must_use]
pub fn parse_process_list_pid(json: &str, executable: &str) -> Option<u32> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    let suffix = format!("/{executable}");
    let mut found = value["result"]["runningProcesses"]
        .as_array()?
        .iter()
        .filter(|process| {
            process["executable"]
                .as_str()
                .is_some_and(|url| percent_decoded(url).ends_with(suffix.as_bytes()))
        })
        .map(|process| process["processIdentifier"].as_u64());
    match (found.next(), found.next()) {
        (Some(pid), None) => pid.and_then(|pid| u32::try_from(pid).ok()),
        _ => None,
    }
}

/// `text` with its `%XX` escapes replaced by their bytes; a malformed escape stays as it is.
fn percent_decoded(text: &str) -> Vec<u8> {
    let hex = |byte: Option<&u8>| {
        byte.and_then(|b| char::from(*b).to_digit(16))
            .and_then(|d| u8::try_from(d).ok())
    };
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while let Some(&byte) = bytes.get(at) {
        match (byte, hex(bytes.get(at + 1)), hex(bytes.get(at + 2))) {
            (b'%', Some(high), Some(low)) => {
                out.push(high * 16 + low);
                at += 3;
            }
            _ => {
                out.push(byte);
                at += 1;
            }
        }
    }
    out
}

/// A file in the temp directory that `devicectl` writes a result to, removed when dropped.
struct ResultFile(PathBuf);

impl ResultFile {
    fn new(kind: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "regia-install-ios-{kind}-{}-{n}.json",
            std::process::id()
        ));
        // A file left by an earlier process with this pid would name another launch.
        let _ = std::fs::remove_file(&path);
        Self(path)
    }

    fn read(&self) -> Option<String> {
        std::fs::read_to_string(&self.0).ok()
    }
}

impl Drop for ResultFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// How long one process list call waits for the device.
const PROCESS_LIST_TIMEOUT_SECS: u32 = 10;
/// How often a console launch looks for its pid, and the pause between two looks: the app's first
/// console line can come before `devicectl` has written the launch result.
const PID_ATTEMPTS: u32 = 3;
const PID_RETRY: Duration = Duration::from_millis(250);

/// The pid of an app launched with its console attached: from the launch's own result file, else
/// from the device's process list. None after [`PID_ATTEMPTS`] looks; the launch itself succeeded.
fn console_pid(udid: &str, launch: &ResultFile, executable: Option<&str>) -> Option<u32> {
    for attempt in 0..PID_ATTEMPTS {
        if attempt > 0 {
            std::thread::sleep(PID_RETRY);
        }
        if let Some(pid) = launch.read().as_deref().and_then(parse_devicectl_pid) {
            return Some(pid);
        }
        let Some(executable) = executable else { continue };
        let list = ResultFile::new("processes");
        if let Err(e) = process::output(&mut xcrun(&processes_command(udid, &list.0)), XCODE_FIX) {
            tracing::debug!("the device's process list: {e:#}");
        } else if let Some(pid) = list
            .read()
            .as_deref()
            .and_then(|text| parse_process_list_pid(text, executable))
        {
            return Some(pid);
        }
    }
    None
}

/// The app's own arguments: the dev launch option first, then `--arg` values.
#[must_use]
pub fn app_arguments(dev_launch: Option<&str>, extra: &[String]) -> Vec<String> {
    let mut args = Vec::new();
    if let Some(value) = dev_launch.filter(|v| !v.is_empty()) {
        args.push(regia_framework::dev_launch::ARG.to_owned());
        args.push(value.to_owned());
    }
    args.extend(extra.iter().cloned());
    args
}

/// The `xcrun` arguments that install `app` on `target`.
#[must_use]
pub fn install_command(target: &InstallTarget, app: &Path) -> Vec<String> {
    let app = app.display().to_string();
    match target {
        InstallTarget::Simulator(udid) => vec!["simctl".into(), "install".into(), udid.clone(), app],
        InstallTarget::Device(udid) => vec![
            "devicectl".into(),
            "device".into(),
            "install".into(),
            "app".into(),
            "--device".into(),
            udid.clone(),
            app,
        ],
    }
}

/// The `xcrun` arguments that launch `bundle_id` with `app_args` (ending any running copy).
/// `console` streams the app's stdout and stderr until it exits; `json_output` (device) is the file
/// `devicectl` writes the launched pid to (with `--console` it takes a file, not stdout).
#[must_use]
pub fn launch_command(
    target: &InstallTarget,
    bundle_id: &str,
    app_args: &[String],
    console: bool,
    json_output: Option<&Path>,
) -> Vec<String> {
    let mut command: Vec<String> = match target {
        InstallTarget::Simulator(udid) => {
            let mut c = vec![
                "simctl".into(),
                "launch".into(),
                "--terminate-running-process".into(),
            ];
            if console {
                c.push("--console-pty".into());
            }
            c.extend([udid.clone(), bundle_id.to_owned()]);
            c
        }
        InstallTarget::Device(udid) => {
            let mut c = vec![
                "devicectl".into(),
                "device".into(),
                "process".into(),
                "launch".into(),
                "--device".into(),
                udid.clone(),
                "--terminate-existing".into(),
            ];
            if console {
                c.push("--console".into());
            }
            if let Some(path) = json_output {
                c.extend(["--json-output".into(), path.display().to_string()]);
            }
            c.push(bundle_id.to_owned());
            c
        }
    };
    command.extend(app_args.iter().cloned());
    command
}

/// The `xcrun` arguments that remove `bundle_id` from `target`.
#[must_use]
pub fn uninstall_command(target: &InstallTarget, bundle_id: &str) -> Vec<String> {
    match target {
        InstallTarget::Simulator(udid) => {
            vec![
                "simctl".into(),
                "uninstall".into(),
                udid.clone(),
                bundle_id.to_owned(),
            ]
        }
        InstallTarget::Device(udid) => vec![
            "devicectl".into(),
            "device".into(),
            "uninstall".into(),
            "app".into(),
            "--device".into(),
            udid.clone(),
            bundle_id.to_owned(),
        ],
    }
}

/// The stable code at the start of an error's message chain (`ios_profile_expired: …` →
/// `ios_profile_expired`), else `install_ios_failed`.
#[must_use]
pub fn error_code(err: &anyhow::Error) -> String {
    err.chain()
        .find_map(|cause| {
            let text = cause.to_string();
            let (code, _) = text.split_once(':')?;
            let valid = code.contains('_')
                && code.starts_with(|c: char| c.is_ascii_lowercase())
                && code
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
            valid.then(|| code.to_owned())
        })
        .unwrap_or_else(|| "install_ios_failed".to_owned())
}

/// The bundle id in a built bundle's `Info.plist`.
///
/// # Errors
/// No readable `Info.plist`, or no `CFBundleIdentifier` in it.
pub fn bundle_id_of(app: &Path) -> Result<String> {
    info_plist_string(app, "CFBundleIdentifier")
}

/// The string value of `key` in a built bundle's `Info.plist`.
fn info_plist_string(app: &Path, key: &str) -> Result<String> {
    let text = std::fs::read_to_string(app.join("Info.plist"))
        .with_context(|| format!("{} has no Info.plist (is it an .app bundle?)", app.display()))?;
    package_ios::parse_plist(&text)?
        .as_dict()
        .and_then(|keys| keys.get(key))
        .and_then(package_ios::PlistValue::as_str)
        .map(str::to_owned)
        .with_context(|| format!("{}/Info.plist names no {key}", app.display()))
}

/// `<Name>.app/<executable>`: how the installed app's executable path ends on the device.
fn installed_executable(app: &Path) -> Option<String> {
    let bundle = app.file_name()?.to_str()?;
    let executable = info_plist_string(app, "CFBundleExecutable").ok()?;
    Some(format!("{bundle}/{executable}"))
}

fn xcrun(args: &[String]) -> Command {
    let mut command = regia_core::program::command("xcrun");
    command.args(args);
    command
}

/// The target of `args`: `--device`, else `--sim` (resolved through `simctl`, booted if needed).
fn resolve_target(args: &InstallIosArgs) -> Result<InstallTarget> {
    if let Some(udid) = args.device.as_deref().map(str::trim).filter(|u| !u.is_empty()) {
        return Ok(InstallTarget::Device(udid.to_owned()));
    }
    let (json, _) = process::output(
        &mut xcrun(&[
            "simctl".into(),
            "list".into(),
            "devices".into(),
            "available".into(),
            "--json".into(),
        ]),
        XCODE_FIX,
    )?;
    let simulators = parse_simulators(&json)?;
    let chosen = pick_simulator(&simulators, args.sim.as_deref())?;
    if !chosen.booted() {
        outln!("booting the {} Simulator ({})", chosen.name, chosen.udid);
        process::run(
            &mut xcrun(&["simctl".into(), "boot".into(), chosen.udid.clone()]),
            XCODE_FIX,
        )?;
    }
    Ok(InstallTarget::Simulator(chosen.udid.clone()))
}

/// The `.app` to install: `--app`, the last package (`--no-build`), or a fresh package.
fn resolve_app(
    args: &InstallIosArgs,
    project_dir: &Path,
    manifest: &Manifest,
    target: &InstallTarget,
) -> Result<PathBuf> {
    if let Some(app) = &args.app {
        return Ok(app.clone());
    }
    let last = package::default_out_dir(project_dir, "ios").join(package_macos_app_name(manifest)?);
    if args.no_build {
        if !last.join("Info.plist").is_file() {
            bail!(
                "{} does not exist; run without --no-build to build it",
                last.display()
            );
        }
        return Ok(last);
    }
    #[derive(Parser)]
    struct Wrap {
        #[command(flatten)]
        args: PackageArgs,
    }
    let project = project_dir.display().to_string();
    let mut argv = vec![
        "package",
        "--platform",
        "ios",
        "--format",
        "app",
        "--project",
        project.as_str(),
    ];
    match target {
        InstallTarget::Simulator(_) => argv.push("--sim"),
        InstallTarget::Device(udid) => argv.extend(["--device", udid.as_str()]),
    }
    let package_args = Wrap::try_parse_from(argv)
        .context("building the package arguments")?
        .args;
    package::run(&package_args)
}

fn package_macos_app_name(manifest: &Manifest) -> Result<String> {
    package::package_macos::app_dir_name(&manifest.project.name)
}

/// Runs `regia install-ios` (the `--json` caller prints the error object on failure).
///
/// # Errors
/// Not a Mac (`ios_needs_macos`), no Simulator or device, a packaging failure, or an `xcrun` call
/// that fails.
pub fn run(args: &InstallIosArgs) -> Result<()> {
    package_ios::require_macos_host(std::env::consts::OS)?;
    install_and_launch(args)
}

/// [`run`] after the host check: every Apple tool call goes through `xcrun` on `PATH`.
fn install_and_launch(args: &InstallIosArgs) -> Result<()> {
    let project_dir = args
        .project
        .canonicalize()
        .with_context(|| format!("project directory {} not found", args.project.display()))?;
    let manifest = Manifest::load(&project_dir)?;
    let target = resolve_target(args)?;
    if args.uninstall {
        let bundle_id = package::package_macos::bundle_identifier(&manifest.project.id)?;
        process::run(&mut xcrun(&uninstall_command(&target, &bundle_id)), XCODE_FIX).with_context(|| {
            format!(
                "removing {bundle_id} from the {} {}",
                target.kind(),
                target.udid()
            )
        })?;
        if args.json {
            crate::json_out::emit(&serde_json::json!({
                "ok": true, "target": target.kind(), "udid": target.udid(), "bundle_id": bundle_id,
                "uninstalled": true,
            }));
        }
        return Ok(());
    }
    let app = resolve_app(args, &project_dir, &manifest, &target)?;
    let bundle_id = bundle_id_of(&app)?;
    process::run(&mut xcrun(&install_command(&target, &app)), XCODE_FIX).with_context(|| {
        format!(
            "installing {} on the {} {} (a device must be paired, unlocked and in Developer Mode)",
            app.display(),
            target.kind(),
            target.udid()
        )
    })?;
    let app_args = app_arguments(args.dev_launch.as_deref(), &args.app_args);
    let console = !args.no_console;
    let result = |pid: Option<u32>| {
        serde_json::json!({
            "ok": true,
            "target": target.kind(),
            "udid": target.udid(),
            "bundle_id": bundle_id,
            "pid": pid,
            "app": app.display().to_string(),
        })
    };
    let announce = |pid: Option<u32>| {
        if args.json {
            crate::json_out::emit(&result(pid));
        } else {
            let shown = pid.map_or_else(|| "running".to_owned(), |pid| format!("running as pid {pid}"));
            outln!("{bundle_id} {shown} on the {} {}", target.kind(), target.udid());
        }
    };
    match (&target, console) {
        (InstallTarget::Device(_), false) => {
            let launch_result = ResultFile::new("launch");
            let launched = process::output(
                &mut xcrun(&launch_command(
                    &target,
                    &bundle_id,
                    &app_args,
                    false,
                    Some(&launch_result.0),
                )),
                XCODE_FIX,
            );
            let pid = launch_result.read().as_deref().and_then(parse_devicectl_pid);
            launched.context(
                "launching the app failed (an untrusted developer? Settings > General > VPN & Device Management > Trust)",
            )?;
            announce(pid);
            Ok(())
        }
        (InstallTarget::Simulator(_), false) => {
            let (out, _) = process::output(
                &mut xcrun(&launch_command(&target, &bundle_id, &app_args, false, None)),
                XCODE_FIX,
            )
            .context("launching the app failed")?;
            announce(out.lines().find_map(parse_simctl_pid));
            if args.dev_launch.is_none() {
                attach_simulator_agent(&target, &bundle_id, &project_dir);
            }
            Ok(())
        }
        (_, true) => stream_console(
            &target,
            &bundle_id,
            &app_args,
            args,
            &announce,
            &project_dir,
            installed_executable(&app).as_deref(),
        ),
    }
}

/// Launches with the console attached: the result line comes first (the Simulator's pid is the
/// first line `simctl` prints, a device's comes from [`console_pid`]), then every console line
/// goes to stdout (stderr under `--json`) until the app exits.
fn stream_console(
    target: &InstallTarget,
    bundle_id: &str,
    app_args: &[String],
    args: &InstallIosArgs,
    announce: &dyn Fn(Option<u32>),
    project_dir: &Path,
    executable: Option<&str>,
) -> Result<()> {
    let launch_result = matches!(target, InstallTarget::Device(_)).then(|| ResultFile::new("launch"));
    let result_path = launch_result.as_ref().map(|file| file.0.as_path());
    let mut child = xcrun(&launch_command(target, bundle_id, app_args, true, result_path))
        .stdout(Stdio::piped())
        .stdin(Stdio::null())
        .spawn()
        .context("cannot start xcrun (install Xcode)")?;
    let stdout = child.stdout.take().context("no console pipe")?;
    let mut lines = BufReader::new(stdout).lines();
    match target {
        InstallTarget::Simulator(_) => {
            let Some(first) = lines.next().transpose()? else {
                // simctl prints the pid once the app is started, so no line means no launch yet.
                let status = child.wait()?;
                if !status.success() {
                    bail!("the simulator launch failed: xcrun simctl ended with {status}");
                }
                announce(None);
                return Ok(());
            };
            let pid = parse_simctl_pid(&first);
            announce(pid);
            if pid.is_none() && !first.is_empty() {
                outln!("{first}");
            }
            if args.dev_launch.is_none() {
                attach_simulator_agent(target, bundle_id, project_dir);
            }
        }
        InstallTarget::Device(udid) => {
            let pid = || {
                launch_result
                    .as_ref()
                    .and_then(|file| console_pid(udid, file, executable))
            };
            // Success is published only once the launch is confirmed (ADR-11011 (3)): the first
            // console line means devicectl started the app
            // and streams it. A devicectl that ends before printing anything has either refused
            // the launch (failure only, never a success first) or launched and exited at once.
            match lines.next().transpose()? {
                Some(first) => {
                    announce(pid());
                    outln!("{first}");
                }
                None => {
                    let status = child.wait()?;
                    if !status.success() {
                        bail!("the device launch failed: xcrun devicectl ended with {status}");
                    }
                    // The app has ended: only the launch result can name its pid.
                    announce(
                        launch_result
                            .as_ref()
                            .and_then(ResultFile::read)
                            .as_deref()
                            .and_then(parse_devicectl_pid),
                    );
                    return Ok(());
                }
            }
        }
    }
    for line in lines {
        outln!("{}", line?);
    }
    let status = child.wait()?;
    if !status.success() {
        bail!("the app's console ended with {status}");
    }
    Ok(())
}

/// Copies a Simulator app's agent endpoint and token (in its data container) to the project's
/// `.regia/agent/`, so `regia agent call` and `regia mcp --attach` reach it. Simulator apps share
/// the Mac's loopback, so the URL is used as advertised (spec 140 § 6.5). Best effort: a failure
/// is a warning.
fn attach_simulator_agent(target: &InstallTarget, bundle_id: &str, project_dir: &Path) {
    let container = process::try_output(&mut xcrun(&[
        "simctl".into(),
        "get_app_container".into(),
        target.udid().to_owned(),
        bundle_id.to_owned(),
        "data".into(),
    ]));
    let Some(container) = container.map(|c| PathBuf::from(c.trim())) else {
        tracing::warn!("agent not attached: no data container for {bundle_id}");
        return;
    };
    let started = Instant::now();
    loop {
        if let Some((endpoint, token)) =
            find_agent_files(&container.join("Library").join("Application Support"))
        {
            let dir = regia_agent::endpoint::agent_dir(project_dir);
            match regia_agent::endpoint::write(&dir, &endpoint, &token) {
                Ok(()) => outln!("agent attached: {}", endpoint.url),
                Err(error) => tracing::warn!("agent not attached: writing {}: {error}", dir.display()),
            }
            return;
        }
        if started.elapsed() > AGENT_TIMEOUT {
            tracing::warn!(
                "agent not attached: {bundle_id} advertised no agent server within {} s (a shipping build?)",
                AGENT_TIMEOUT.as_secs()
            );
            return;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// The newest `agent/endpoint.json` (with its `token`) under `root`, depth-limited.
fn find_agent_files(root: &Path) -> Option<(regia_agent::protocol::Endpoint, String)> {
    walkdir::WalkDir::new(root)
        .max_depth(5)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| {
            e.file_name() == "endpoint.json" && e.path().parent().is_some_and(|p| p.ends_with("agent"))
        })
        .filter_map(|e| {
            let endpoint = serde_json::from_str(&std::fs::read_to_string(e.path()).ok()?).ok()?;
            let token = std::fs::read_to_string(e.path().with_file_name("token")).ok()?;
            let modified = e.metadata().ok()?.modified().ok()?;
            Some((modified, endpoint, token.trim().to_owned()))
        })
        .filter(|(_, _, token)| !token.is_empty())
        .max_by_key(|(modified, _, _)| *modified)
        .map(|(_, endpoint, token)| (endpoint, token))
}

/// `regia install-ios --json`: runs and, on failure, prints the `ok: false` object with the error's
/// stable code. Returns whether it succeeded.
pub fn run_json(args: &InstallIosArgs) -> bool {
    crate::json_out::set(true);
    match run(args) {
        Ok(()) => true,
        Err(err) => {
            eprintln!("error: {err:#}");
            crate::json_out::emit(&serde_json::json!({
                "ok": false,
                "error": { "code": error_code(&err), "message": format!("{err:#}") },
            }));
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Parser)]
    struct Wrapper {
        #[command(flatten)]
        args: InstallIosArgs,
    }

    const SIMCTL: &str = r#"{"devices": {
      "com.apple.CoreSimulator.SimRuntime.watchOS-12-0": [
        {"udid": "W1", "name": "Apple Watch", "state": "Booted", "isAvailable": true}],
      "com.apple.CoreSimulator.SimRuntime.iOS-26-1": [
        {"udid": "A1", "name": "iPhone 16", "state": "Shutdown", "isAvailable": true}],
      "com.apple.CoreSimulator.SimRuntime.iOS-27-2": [
        {"udid": "B1", "name": "iPad Pro 13-inch", "state": "Shutdown", "isAvailable": true},
        {"udid": "B2", "name": "iPhone 17", "state": "Shutdown", "isAvailable": true},
        {"udid": "B3", "name": "iPhone 17 Pro", "state": "Shutdown", "isAvailable": false}]
    }}"#;

    #[test]
    fn args_parse_like_the_editor_calls_them() -> Result<()> {
        let args = Wrapper::try_parse_from(["x"])?.args;
        assert_eq!(
            (args.sim, args.device, args.json, args.no_console),
            (None, None, false, false)
        );
        let args = Wrapper::try_parse_from([
            "x",
            "--project",
            "/p",
            "--no-build",
            "--app",
            "/o/My Game.app",
            "--sim",
            "B2",
            "--dev-launch",
            "v1.p47000.tabc",
            "--no-console",
            "--json",
            "--arg",
            "--level",
            "--arg",
            "main",
        ])?
        .args;
        assert_eq!(args.sim.as_deref(), Some("B2"));
        assert_eq!(args.app.as_deref(), Some(Path::new("/o/My Game.app")));
        assert_eq!(args.app_args, ["--level", "main"]);
        assert!(args.no_build && args.no_console && args.json);
        assert_eq!(
            Wrapper::try_parse_from(["x", "--sim"])?.args.sim.as_deref(),
            Some("")
        );
        assert!(Wrapper::try_parse_from(["x", "--sim", "A", "--device", "B"]).is_err());
        assert!(Wrapper::try_parse_from(["x", "--uninstall", "--app", "/a.app"]).is_err());
        Ok(())
    }

    #[test]
    fn the_simulator_is_the_named_one_a_booted_iphone_or_the_newest_iphone() -> Result<()> {
        let mut sims = parse_simulators(SIMCTL)?;
        // watchOS and unavailable devices are not candidates.
        let udids: Vec<&str> = sims.iter().map(|s| s.udid.as_str()).collect();
        assert_eq!(udids, ["A1", "B1", "B2"]);
        assert_eq!(sims[2].version, [27, 2]);
        assert_eq!(pick_simulator(&sims, None)?.udid, "B2", "newest runtime's iPhone");
        assert_eq!(pick_simulator(&sims, Some(""))?.udid, "B2");
        assert_eq!(pick_simulator(&sims, Some("a1"))?.udid, "A1", "named, any case");
        sims[0].state = "Booted".into();
        assert_eq!(pick_simulator(&sims, None)?.udid, "A1", "a booted iPhone wins");
        let missing = pick_simulator(&sims, Some("ZZ")).expect_err("unknown udid");
        assert!(format!("{missing}").starts_with("ios_simulator_missing:"));
        assert!(pick_simulator(&[], None).is_err());
        assert!(parse_simulators("not json").is_err());
        Ok(())
    }

    #[test]
    fn an_ipad_named_like_an_iphone_is_not_the_default_simulator() -> Result<()> {
        let sims = parse_simulators(
            r#"{"devices":{"com.apple.CoreSimulator.SimRuntime.iOS-27-2":[
                {"udid":"IPAD", "name":"iPhone (really an iPad)", "state":"Booted", "isAvailable":true,
                 "deviceTypeIdentifier":"com.apple.CoreSimulator.SimDeviceType.iPad-Air-11-inch-M3"},
                {"udid":"PHONE", "name":"Work", "state":"Shutdown", "isAvailable":true,
                 "deviceTypeIdentifier":"com.apple.CoreSimulator.SimDeviceType.iPhone-17-Pro"}
            ]}}"#,
        )?;
        assert!(!sims[0].is_iphone() && sims[1].is_iphone());
        assert_eq!(pick_simulator(&sims, None)?.udid, "PHONE");
        Ok(())
    }

    /// Review ios-packaging-review-x: Simulator names are editable. The device type,
    /// rather than the name, identifies an iPhone eligible for the default launch.
    #[test]
    fn review_ios_default_install_accepts_a_renamed_iphone_simulator() -> Result<()> {
        let sims = parse_simulators(
            r#"{"devices":{"com.apple.CoreSimulator.SimRuntime.iOS-27-2":[{
                "udid":"RENAMED-IPHONE", "name":"Packaging Review", "state":"Shutdown",
                "isAvailable":true,
                "deviceTypeIdentifier":"com.apple.CoreSimulator.SimDeviceType.iPhone-17"
            }]}}"#,
        )?;
        assert_eq!(sims.len(), 1, "the installed simulator is available");
        assert_eq!(
            pick_simulator(&sims, None)?.udid,
            "RENAMED-IPHONE",
            "renaming a simulator must not make install-ios report that no runtime is installed"
        );
        Ok(())
    }

    /// A Simulator launch that `simctl` refuses (it ends without printing a pid) is a failure: no
    /// success is announced and no agent is awaited.
    #[cfg(unix)]
    #[test]
    fn a_failed_simulator_console_launch_does_not_announce_success() -> Result<()> {
        use std::cell::Cell;
        use std::os::unix::fs::PermissionsExt as _;
        const CHILD: &str = "REGIA_IOS_FAILED_SIMULATOR_LAUNCH_CHILD";
        if let Some(root) = std::env::var_os(CHILD) {
            let root = PathBuf::from(root);
            let args = Wrapper::try_parse_from(["install", "--json"])?.args;
            let announcements = Cell::new(0usize);
            let outcome = stream_console(
                &InstallTarget::Simulator("FIXTURE".into()),
                "com.example.game",
                &[],
                &args,
                &|_| announcements.set(announcements.get() + 1),
                &root,
                None,
            );
            assert!(outcome.is_err(), "the fake refuses the launch");
            assert_eq!(announcements.get(), 0, "a failed launch emits only failure");
            let calls = std::fs::read_to_string(root.join("calls"))?;
            assert!(
                !calls.contains("get_app_container"),
                "no agent is awaited: {calls}"
            );
            regia_test_utils::write_atomic(&root.join("checked"), b"ok")?;
            return Ok(());
        }
        let root = regia_test_utils::TempDir::new("ios-failed-simulator-console");
        let bin = root.path().join("bin");
        std::fs::create_dir_all(&bin)?;
        let script = bin.join("xcrun");
        std::fs::write(
            &script,
            "#!/bin/sh\necho \"$@\" >> \"$REGIA_IOS_FAILED_SIMULATOR_LAUNCH_CHILD/calls\"\nexit 4\n",
        )?;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
        let output = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "commands::install_ios::tests::a_failed_simulator_console_launch_does_not_announce_success",
                "--nocapture",
            ])
            .env(CHILD, root.path())
            .env("PATH", bin)
            .current_dir(root.path())
            .output()?;
        assert!(
            output.status.success() && root.path().join("checked").is_file(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    /// A failed device-console startup must not first publish ok:true to the editor/agent.
    #[cfg(unix)]
    #[test]
    fn review_ios_failed_console_launch_does_not_announce_success() -> Result<()> {
        use std::cell::Cell;
        use std::os::unix::fs::PermissionsExt as _;
        const CHILD: &str = "REGIA_IOS_REVIEW_FAILED_LAUNCH_CHILD";
        if let Some(root) = std::env::var_os(CHILD) {
            let root = PathBuf::from(root);
            let args = Wrapper::try_parse_from(["install", "--device", "FIXTURE", "--json"])?.args;
            let announcements = Cell::new(0usize);
            let outcome = stream_console(
                &InstallTarget::Device("FIXTURE".into()),
                "com.example.game",
                &[],
                &args,
                &|_| announcements.set(announcements.get() + 1),
                &root,
                None,
            );
            assert!(root.join("invoked").is_file(), "the fake xcrun must actually run");
            assert!(outcome.is_err(), "the fake refuses the launch before startup");
            assert_eq!(
                announcements.get(),
                0,
                "a failed launch must emit only failure, never a preceding success result"
            );
            regia_test_utils::write_atomic(&root.join("checked"), b"ok")?;
            return Ok(());
        }
        let root = regia_test_utils::TempDir::new("ios-review-failed-console");
        let bin = root.path().join("bin");
        std::fs::create_dir_all(&bin)?;
        let script = bin.join("xcrun");
        let tmp = script.with_extension("tmp");
        std::fs::write(
            &tmp,
            "#!/bin/sh\n: > \"$REGIA_IOS_REVIEW_FAILED_LAUNCH_CHILD/invoked\"\nprintf '%s\\n' 'mock startup refused' >&2\nexit 1\n",
        )?;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
        std::fs::rename(&tmp, &script)?;
        let output = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "commands::install_ios::tests::review_ios_failed_console_launch_does_not_announce_success",
                "--nocapture",
            ])
            .env(CHILD, root.path())
            .env("PATH", bin)
            .current_dir(root.path())
            .output()?;
        assert!(
            output.status.success() && root.path().join("checked").is_file(),
            "failed device launch must not announce success: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    /// What the fake `xcrun` of [`console_launch`] does when it launches the app.
    #[cfg(unix)]
    #[derive(Clone, Copy, Default)]
    struct FakeLaunch {
        /// Written to `--json-output` before the first console line.
        json: Option<&'static str>,
        /// Written to `--json-output` by `devicectl device info processes`.
        processes: Option<&'static str>,
        /// The app's console lines (none: it exits at once).
        console: &'static [&'static str],
        /// The exit status of the launch.
        exit: u8,
    }

    /// Runs `install-ios --device FIXTURE --json` with a fake `xcrun` in a child process and returns
    /// the result lines on its stdout, whether it succeeded, and the `xcrun` calls it made.
    #[cfg(unix)]
    fn console_launch(test: &str, fake: FakeLaunch) -> Result<(Vec<serde_json::Value>, bool, String)> {
        use std::os::unix::fs::PermissionsExt as _;
        let root = regia_test_utils::TempDir::new("kib-ios-console-pid");
        let bin = root.path().join("bin");
        std::fs::create_dir_all(&bin)?;
        let app = root.path().join("My Game.app");
        std::fs::create_dir_all(&app)?;
        std::fs::write(
            app.join("Info.plist"),
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\">\n<dict>\n\
             <key>CFBundleExecutable</key><string>my_game</string>\n\
             <key>CFBundleIdentifier</key><string>com.example.my-game</string>\n</dict>\n</plist>\n",
        )?;
        std::fs::write(
            root.path().join("Regia.toml"),
            "[project]\nname = \"My Game\"\nid = \"com.example.my_game\"\nversion = \"0.1.0\"\n",
        )?;
        for (name, text) in [("launch.json", fake.json), ("processes.json", fake.processes)] {
            if let Some(text) = text {
                std::fs::write(root.path().join(name), text)?;
            }
        }
        let console: String = fake.console.iter().map(|line| format!("{line}\n")).collect();
        std::fs::write(root.path().join("console.txt"), console)?;
        // Shell builtins only: PATH holds nothing but this script.
        let script = format!(
            r#"#!/bin/sh
root="$REGIA_KIB_IOS_CONSOLE_CHILD"
printf '%s\n' "$*" >> "$root/calls"
out=
previous=
for argument in "$@"; do
  [ "$previous" = --json-output ] && out="$argument"
  previous="$argument"
done
copy() {{
  [ -f "$1" ] || return 0
  while IFS= read -r line || [ -n "$line" ]; do printf '%s\n' "$line"; done < "$1"
}}
case "$*" in
  *"process launch"*)
    if [ -n "$out" ] && [ -f "$root/launch.json" ]; then copy "$root/launch.json" > "$out"; fi
    copy "$root/console.txt"
    exit {exit} ;;
  *"info processes"*)
    [ -f "$root/processes.json" ] || exit 1
    [ -n "$out" ] && copy "$root/processes.json" > "$out"
    exit 0 ;;
esac
exit 0
"#,
            exit = fake.exit
        );
        let xcrun = bin.join("xcrun");
        let tmp = xcrun.with_extension("tmp");
        std::fs::write(&tmp, script)?;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
        std::fs::rename(&tmp, &xcrun)?;
        let temp = root.path().join("tmp");
        std::fs::create_dir_all(&temp)?;
        let output = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                &format!("commands::install_ios::tests::{test}"),
                "--nocapture",
            ])
            .env(CONSOLE_CHILD, root.path())
            .env("PATH", &bin)
            .env("TMPDIR", &temp)
            .current_dir(root.path())
            .output()?;
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(
            output.status.success() && root.path().join("outcome").is_file(),
            "the child ran the command: {stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            std::fs::read_dir(&temp)?.count(),
            0,
            "no temporary result file is left behind"
        );
        // libtest prints `test <name> ... ` on the same line, before the first result.
        let results = stdout
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(&line[line.find('{')?..]).ok())
            .filter(|value| value.get("ok").is_some())
            .collect();
        Ok((
            results,
            std::fs::read_to_string(root.path().join("outcome"))? == "ok",
            std::fs::read_to_string(root.path().join("calls"))?,
        ))
    }

    /// Set to the fixture root in the child process of [`console_launch`].
    #[cfg(unix)]
    const CONSOLE_CHILD: &str = "REGIA_KIB_IOS_CONSOLE_CHILD";

    /// The child half of [`console_launch`]: the real command after its host check. False in the
    /// parent.
    #[cfg(unix)]
    fn console_child() -> Result<bool> {
        let Some(root) = std::env::var_os(CONSOLE_CHILD).map(PathBuf::from) else {
            return Ok(false);
        };
        let project = root.display().to_string();
        let app = root.join("My Game.app").display().to_string();
        let args = Wrapper::try_parse_from([
            "install",
            "--device",
            "FIXTURE",
            "--json",
            "--project",
            &project,
            "--app",
            &app,
        ])?
        .args;
        crate::json_out::set(true);
        let outcome = install_and_launch(&args);
        crate::json_out::set(false);
        if let Err(error) = &outcome {
            eprintln!("{error:#}");
        }
        let text: &[u8] = if outcome.is_ok() { b"ok" } else { b"failed" };
        regia_test_utils::write_atomic(&root.join("outcome"), text)?;
        Ok(true)
    }

    #[cfg(unix)]
    const LAUNCHED: &str = r#"{"info":{"outcome":"success"},"result":{"process":{"processIdentifier":812}}}"#;

    /// The app's process between a helper of the same bundle and another app with the same
    /// executable name.
    #[cfg(unix)]
    const PROCESSES: &str = r#"{"result":{"runningProcesses":[{"processIdentifier":1},{"executable":"file:///private/var/containers/Bundle/Application/A/Other.app/my_game","processIdentifier":400},{"executable":"file:///private/var/containers/Bundle/Application/B/My%20Game.app/PlugIns/W.appex/my_game","processIdentifier":401},{"executable":"file:///private/var/containers/Bundle/Application/B/My%20Game.app/my_game","processIdentifier":9134}]}}"#;

    /// A device launch with its console attached reports the pid `devicectl` wrote for it, once,
    /// and still streams the console.
    #[cfg(unix)]
    #[test]
    fn kib_ios_package_metadata_console_launch_reports_the_device_pid() -> Result<()> {
        if console_child()? {
            return Ok(());
        }
        let (results, ok, calls) = console_launch(
            "kib_ios_package_metadata_console_launch_reports_the_device_pid",
            FakeLaunch {
                json: Some(LAUNCHED),
                console: &["Launched application", "hello from the game"],
                ..FakeLaunch::default()
            },
        )?;
        assert!(ok, "{calls}");
        assert_eq!(results.len(), 1, "one result line: {results:?}");
        assert_eq!(results[0]["ok"], true);
        assert_eq!(results[0]["target"], "device");
        assert_eq!(results[0]["udid"], "FIXTURE");
        assert_eq!(results[0]["bundle_id"], "com.example.my-game");
        assert_eq!(results[0]["pid"], 812, "{}", results[0]);
        let launch = calls
            .lines()
            .find(|call| call.contains("process launch"))
            .context("a launch call")?;
        assert!(
            launch.contains("--console"),
            "the console stays attached: {launch}"
        );
        assert!(
            !calls.contains("info processes"),
            "no second query is needed: {calls}"
        );
        Ok(())
    }

    /// A `devicectl` that writes its result only when the console ends leaves the device's process
    /// list, matched by the bundle's own executable and nothing else.
    #[cfg(unix)]
    #[test]
    fn kib_ios_package_metadata_console_launch_finds_the_pid_in_the_process_list() -> Result<()> {
        if console_child()? {
            return Ok(());
        }
        let (results, ok, calls) = console_launch(
            "kib_ios_package_metadata_console_launch_finds_the_pid_in_the_process_list",
            FakeLaunch {
                processes: Some(PROCESSES),
                console: &["Launched application"],
                ..FakeLaunch::default()
            },
        )?;
        assert!(ok, "{calls}");
        assert_eq!(results.len(), 1, "one result line: {results:?}");
        assert_eq!(results[0]["pid"], 9134, "{} {calls}", results[0]);
        Ok(())
    }

    /// An app that ran and exited before printing a line still reports its pid.
    #[cfg(unix)]
    #[test]
    fn kib_ios_package_metadata_console_launch_that_exits_at_once_reports_the_pid() -> Result<()> {
        if console_child()? {
            return Ok(());
        }
        let (results, ok, calls) = console_launch(
            "kib_ios_package_metadata_console_launch_that_exits_at_once_reports_the_pid",
            FakeLaunch {
                json: Some(LAUNCHED),
                ..FakeLaunch::default()
            },
        )?;
        assert!(ok, "{calls}");
        assert_eq!(results.len(), 1, "{results:?}");
        assert_eq!(results[0]["pid"], 812, "{}", results[0]);
        Ok(())
    }

    /// No pid anywhere: the confirmed launch still succeeds with `pid: null`. A refused launch
    /// publishes no success, even when `devicectl` left a pid in its result file.
    #[cfg(unix)]
    #[test]
    fn kib_ios_package_metadata_console_launch_without_a_pid_or_refused() -> Result<()> {
        if console_child()? {
            return Ok(());
        }
        const TEST: &str = "kib_ios_package_metadata_console_launch_without_a_pid_or_refused";
        let (results, ok, calls) = console_launch(
            TEST,
            FakeLaunch {
                console: &["Launched application"],
                ..FakeLaunch::default()
            },
        )?;
        assert!(ok, "an unknown pid never fails a confirmed launch: {calls}");
        assert_eq!(results.len(), 1, "{results:?}");
        assert!(results[0]["pid"].is_null(), "{}", results[0]);
        let (results, ok, calls) = console_launch(
            TEST,
            FakeLaunch {
                json: Some(LAUNCHED),
                exit: 1,
                ..FakeLaunch::default()
            },
        )?;
        assert!(!ok, "{calls}");
        assert!(
            results.is_empty(),
            "a refused launch publishes no success: {results:?}"
        );
        Ok(())
    }

    #[test]
    fn launch_install_and_uninstall_argv_are_exact() {
        let sim = InstallTarget::Simulator("B2".into());
        let dev = InstallTarget::Device("00008150-0001".into());
        let args = app_arguments(Some("v1.p47000.tabc"), &["--x".to_owned()]);
        assert_eq!(args, ["--regia-dev-launch", "v1.p47000.tabc", "--x"]);
        assert!(app_arguments(None, &[]).is_empty());
        assert_eq!(
            install_command(&sim, Path::new("/o/G.app")),
            ["simctl", "install", "B2", "/o/G.app"]
        );
        assert_eq!(
            install_command(&dev, Path::new("/o/G.app")),
            [
                "devicectl",
                "device",
                "install",
                "app",
                "--device",
                "00008150-0001",
                "/o/G.app"
            ]
        );
        assert_eq!(
            launch_command(&sim, "com.example.g", &args, true, None),
            [
                "simctl",
                "launch",
                "--terminate-running-process",
                "--console-pty",
                "B2",
                "com.example.g",
                "--regia-dev-launch",
                "v1.p47000.tabc",
                "--x"
            ]
        );
        assert_eq!(
            launch_command(&dev, "com.example.g", &[], false, Some(Path::new("/t/l.json"))),
            [
                "devicectl",
                "device",
                "process",
                "launch",
                "--device",
                "00008150-0001",
                "--terminate-existing",
                "--json-output",
                "/t/l.json",
                "com.example.g"
            ]
        );
        assert_eq!(
            launch_command(&dev, "com.example.g", &[], true, None)[7],
            "--console"
        );
        assert_eq!(
            uninstall_command(&sim, "com.example.g"),
            ["simctl", "uninstall", "B2", "com.example.g"]
        );
        assert_eq!(
            uninstall_command(&dev, "com.example.g"),
            [
                "devicectl",
                "device",
                "uninstall",
                "app",
                "--device",
                "00008150-0001",
                "com.example.g"
            ]
        );
        assert_eq!(
            (sim.kind(), dev.kind(), dev.udid()),
            ("simulator", "device", "00008150-0001")
        );
    }

    #[test]
    fn pids_parse_from_simctl_and_devicectl() {
        assert_eq!(parse_simctl_pid("com.example.g: 41234\n"), Some(41234));
        assert_eq!(parse_simctl_pid("An error was encountered"), None);
        let json = r#"{"info":{"outcome":"success"},"result":{"process":{"executableURL":{},"processIdentifier":812}}}"#;
        assert_eq!(parse_devicectl_pid(json), Some(812));
        assert_eq!(parse_devicectl_pid(r#"{"result":{}}"#), None);
        assert_eq!(parse_devicectl_pid("garbage"), None);
    }

    #[test]
    fn error_codes_come_from_the_message_chain() {
        let err = anyhow::anyhow!("ios_profile_expired: renew it").context("packaging");
        assert_eq!(error_code(&err), "ios_profile_expired");
        assert_eq!(
            error_code(&anyhow::anyhow!("Something: else")),
            "install_ios_failed"
        );
        assert_eq!(
            error_code(&anyhow::anyhow!("no colon here")),
            "install_ios_failed"
        );
    }

    #[test]
    fn the_bundle_id_comes_from_the_info_plist_and_a_missing_app_fails_clearly() -> Result<()> {
        let dir = regia_test_utils::TempDir::new("install-ios-bundle-id");
        let app = dir.path().join("G.app");
        std::fs::create_dir_all(&app)?;
        std::fs::write(
            app.join("Info.plist"),
            "<plist version=\"1.0\"><dict><key>CFBundleIdentifier</key><string>com.example.g</string></dict></plist>",
        )?;
        assert_eq!(bundle_id_of(&app)?, "com.example.g");
        assert!(bundle_id_of(&dir.path().join("none.app")).is_err());
        Ok(())
    }

    #[test]
    fn off_the_mac_it_refuses_with_ios_needs_macos() {
        if std::env::consts::OS == "macos" {
            return;
        }
        let args = Wrapper::try_parse_from(["x", "--project", "/nonexistent"])
            .expect("args")
            .args;
        let err = run(&args).expect_err("refused");
        assert_eq!(error_code(&err), "ios_needs_macos");
    }
}
