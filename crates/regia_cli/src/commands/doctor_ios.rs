// SPDX-License-Identifier: MPL-2.0
//! The `ios` section of `regia doctor` (`regia doctor --platform ios`, spec 140 § 5.3, IOS-16,
//! ADR-10926): what `regia package --platform ios` and `regia install-ios` need on the Mac, with
//! the owner action for every missing item.
//!
//! Rows: full Xcode, the iOS Simulator runtimes, rustup with both iOS targets, the code-signing
//! identities (kind and SHA-1 prefix only: an identity's name and Apple ID e-mail are never
//! printed), the development profiles (bundle id, team, expiry and device count; never the
//! profile's name), the paired devices with their Developer Mode state (model, UDID, OS; never the
//! device's name), and, with a project, whether the `env:` signing settings of `[platforms.ios]`
//! are set (never their values). Off the Mac the section is one informational row,
//! `ios_needs_macos`.
//!
//! The parsers are pure functions over the tools' text, so Linux tests cover them; the rows read
//! the machine through the doctor's `Probe`.

use std::path::{Path, PathBuf};

use serde_json::Value;

use super::{Check, CheckStatus, Probe, first_line, rustup_target};
use crate::commands::package::package_ios::{ProfileInfo, parse_profile_plist};
use crate::manifest::IosPlatform;

/// The section name.
const S: &str = "ios";

/// The device target (`aarch64-apple-ios`) and the Simulator target on Apple silicon.
pub(super) const IOS_TARGETS: [&str; 2] = ["aarch64-apple-ios", "aarch64-apple-ios-sim"];

/// The folders Xcode installs development profiles in, under the home directory (Xcode 16 and
/// later, then the older location).
pub(super) const PROFILE_DIRS: [&str; 2] = [
    "Library/Developer/Xcode/UserData/Provisioning Profiles",
    "Library/MobileDevice/Provisioning Profiles",
];

/// The placeholder `Probe::output_via_file` replaces with a temporary file path.
pub(super) const JSON_FILE: &str = "{json}";

/// At most this many profile rows; the rest are counted in one row.
const MAX_PROFILE_ROWS: usize = 12;

/// What the project says about iOS: its bundle id and `[platforms.ios]`.
#[derive(Debug, Clone, Default)]
pub(super) struct IosProject {
    /// The project directory (`profile = "<path>"` is relative to it).
    pub dir: PathBuf,
    /// `CFBundleIdentifier`: `[project] id` with `_` mapped to `-`.
    pub bundle_id: String,
    /// `[platforms.ios]`.
    pub ios: IosPlatform,
}

/// Reads `--project`'s manifest for the iOS rows; `None` without a readable `Regia.toml`.
pub(super) fn project(dir: &Path) -> Option<IosProject> {
    let manifest = crate::manifest::Manifest::load(dir).ok()?;
    let bundle_id = crate::commands::package::package_macos::bundle_identifier(&manifest.project.id)
        .unwrap_or_else(|_| manifest.project.id.clone());
    Some(IosProject {
        dir: dir.to_path_buf(),
        bundle_id,
        ios: manifest.platforms.ios,
    })
}

/// One code-signing identity, as much as the report may say about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Identity {
    /// The first 8 hex digits of the certificate's SHA-1.
    pub sha1_prefix: String,
    /// The certificate kind before the colon (`Apple Development`, `Apple Distribution`,
    /// `Developer ID Application`, ...). The name after it is dropped.
    pub kind: String,
}

impl Identity {
    /// Whether the identity signs apps for iOS devices.
    pub fn signs_ios(&self) -> bool {
        matches!(
            self.kind.as_str(),
            "Apple Development" | "Apple Distribution" | "iPhone Developer" | "iPhone Distribution"
        )
    }

    /// `Apple Development: <name> (SHA-1 1a2b3c4d…)`: the kind, never the name.
    pub fn redacted(&self) -> String {
        format!("{}: <name> (SHA-1 {}…)", self.kind, self.sha1_prefix)
    }
}

/// The identities of `security find-identity -v -p codesigning` (lines like
/// `  1) <40 hex> "Apple Development: Name (ID)"`). Only the kind and the SHA-1 prefix are kept. An
/// identity in several keychains of the search list is listed once (found on the Mac: one identity
/// printed four times).
pub(super) fn parse_identities(text: &str) -> Vec<Identity> {
    let mut seen = std::collections::BTreeSet::new();
    text.lines()
        .filter_map(|line| {
            let (_, rest) = line.trim().split_once(") ")?;
            let (hash, label) = rest.trim().split_once(' ')?;
            if hash.len() != 40
                || !hash.chars().all(|c| c.is_ascii_hexdigit())
                || !seen.insert(hash.to_ascii_lowercase())
            {
                return None;
            }
            let label = label.trim().trim_matches('"');
            let kind = label.split_once(':').map_or("unknown", |(kind, _)| kind.trim());
            Some(Identity {
                sha1_prefix: hash[..8].to_ascii_lowercase(),
                kind: kind.to_owned(),
            })
        })
        .collect()
}

/// The available iOS runtimes of `xcrun simctl list runtimes --json`, by display name
/// (`iOS 27.2`). `None` when the text is not that JSON.
pub(super) fn parse_runtimes(json: &str) -> Option<Vec<String>> {
    let doc: Value = serde_json::from_str(json).ok()?;
    let runtimes = doc.get("runtimes")?.as_array()?;
    Some(
        runtimes
            .iter()
            .filter(|r| r.get("isAvailable").and_then(Value::as_bool).unwrap_or(false))
            .filter(|r| {
                r.get("platform").and_then(Value::as_str) == Some("iOS")
                    || r.get("name")
                        .and_then(Value::as_str)
                        .is_some_and(|n| n.starts_with("iOS "))
            })
            .filter_map(|r| r.get("name").and_then(Value::as_str).map(str::to_owned))
            .collect(),
    )
}

/// One device of `xcrun devicectl list devices --json-output`, without its user-given name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Device {
    /// The hardware UDID (what `--device` and the provisioning profile name).
    pub udid: String,
    /// The marketing name (`iPhone 17 Pro Max`) or product type.
    pub model: String,
    /// The OS version, `unknown` when not reported.
    pub os_version: String,
    /// `paired`, `unpaired`, ... (`unknown` when not reported).
    pub pairing: String,
    /// `enabled`, `disabled`, ... (`unknown` when not reported).
    pub developer_mode: String,
    /// `wired`, `localNetwork`, ... (`unknown` when not connected or not reported).
    pub transport: String,
}

impl Device {
    /// Paired with Developer Mode on: ready for `regia install-ios --device`.
    pub fn ready(&self) -> bool {
        self.pairing == "paired" && self.developer_mode == "enabled"
    }
}

/// The iOS and iPadOS devices of a `devicectl list devices` JSON document. `None` when the text is
/// not that document.
pub(super) fn parse_devices(json: &str) -> Option<Vec<Device>> {
    let doc: Value = serde_json::from_str(json).ok()?;
    let devices = doc.get("result")?.get("devices")?.as_array()?;
    let text =
        |v: &Value, a: &str, b: &str| -> Option<String> { v.get(a)?.get(b)?.as_str().map(str::to_owned) };
    Some(
        devices
            .iter()
            .filter(|d| {
                matches!(
                    text(d, "hardwareProperties", "platform").as_deref(),
                    Some("iOS" | "iPadOS")
                )
            })
            // devicectl also lists booted Simulators (`reality: simulated`, transport `sameMachine`):
            // they are not devices to pair or put in Developer Mode.
            .filter(|d| text(d, "hardwareProperties", "reality").as_deref() != Some("simulated"))
            .filter_map(|d| {
                let udid = text(d, "hardwareProperties", "udid")?;
                let unknown = || "unknown".to_owned();
                Some(Device {
                    udid,
                    model: text(d, "hardwareProperties", "marketingName")
                        .or_else(|| text(d, "hardwareProperties", "productType"))
                        .unwrap_or_else(unknown),
                    os_version: text(d, "deviceProperties", "osVersionNumber").unwrap_or_else(unknown),
                    pairing: text(d, "connectionProperties", "pairingState").unwrap_or_else(unknown),
                    developer_mode: text(d, "deviceProperties", "developerModeStatus")
                        .unwrap_or_else(unknown),
                    transport: text(d, "connectionProperties", "transportType").unwrap_or_else(unknown),
                })
            })
            .collect(),
    )
}

/// `YYYY-MM-DD` (UTC) of a Unix time; times before 1970 print as `1970-01-01`.
pub(super) fn utc_date(unix: i64) -> String {
    let (y, m, d, ..) = regia_core::log::civil_date_time(u64::try_from(unix).unwrap_or(0));
    format!("{y:04}-{m:02}-{d:02}")
}

/// Whether a profile's bundle id (`com.example.game`, `com.example.*` or `*`) covers `bundle_id`.
pub(super) fn profile_covers(profile_bundle: &str, bundle_id: &str) -> bool {
    match profile_bundle.strip_suffix('*') {
        Some(prefix) => bundle_id.starts_with(prefix),
        None => profile_bundle == bundle_id,
    }
}

/// The name-free facts of one profile: bundle id, team, expiry, device count, `get-task-allow`.
pub(super) fn profile_detail(profile: &ProfileInfo, now_unix: i64) -> String {
    format!(
        "bundle id {}, team {}, {} {}, {} device(s), get-task-allow {}",
        profile.bundle_id,
        profile.team_id,
        if profile.expires_unix <= now_unix {
            "expired"
        } else {
            "expires"
        },
        utc_date(profile.expires_unix),
        profile.devices.len(),
        profile.get_task_allow
    )
}

/// What the owner does to get a development profile for `bundle_id` (spec 140 § 5.3).
fn profile_fix(bundle_id: &str) -> String {
    format!(
        "make a development profile for {bundle_id}: in Xcode create a throwaway iOS App project OUTSIDE \
         the game folder with bundle identifier {bundle_id} and your team (Signing & Capabilities; a free \
         personal team works for testing), pick your connected device and press Run once; Xcode makes and \
         installs the profile (personal-team profiles expire after 7 days: repeat to renew)"
    )
}

/// The `ios` section's rows; `now_unix` dates the profile expiry. The devices come from `xcrun
/// devicectl list devices --json-output <file>`, read through the probe.
pub(super) fn check_ios(probe: &dyn Probe, project: Option<&IosProject>, now_unix: i64) -> Vec<Check> {
    if probe.host_os() != "macos" {
        return vec![Check::info(
            S,
            "host",
            "ios_needs_macos",
            "iOS apps build, sign and install on a Mac with Xcode (spec 140 § 2): run \
             `regia doctor --platform ios` there",
        )];
    }
    let mut out = vec![check_xcode(probe)];
    out.push(check_runtimes(probe));
    out.extend(check_rust_targets(probe));
    out.push(check_identities(probe));
    let devices = probe
        .output_via_file(
            "xcrun",
            &["devicectl", "list", "devices", "--json-output", JSON_FILE],
        )
        .and_then(|json| parse_devices(&json));
    out.extend(check_profiles(probe, project, devices.as_deref(), now_unix));
    out.extend(check_devices(devices.as_deref()));
    if let Some(project) = project {
        out.extend(check_signing_settings(probe, project));
    }
    out
}

/// Full Xcode (not only the command-line tools) selected with `xcode-select`.
fn check_xcode(probe: &dyn Probe) -> Check {
    let fix = "install Xcode from the App Store, then `sudo xcode-select -s /Applications/Xcode.app` and \
               open Xcode once to accept the licence and install its components";
    let selected = probe.output("xcode-select", &["-p"]);
    let full = selected
        .as_deref()
        .is_some_and(|p| p.contains(".app/Contents/Developer"));
    match (full, probe.output("xcodebuild", &["-version"])) {
        (true, Some(version)) => {
            let build = version.lines().nth(1).map(str::trim).unwrap_or_default();
            Check::ok(
                S,
                "xcode",
                format!("{} {build}", first_line(&version)).trim_end().to_owned(),
            )
        }
        _ => Check::problem(
            S,
            "xcode",
            CheckStatus::Fail,
            "xcode_missing",
            match selected {
                Some(path) => format!(
                    "`xcode-select -p` is {}: the iOS SDK, the Simulator and devicectl come with the full Xcode",
                    first_line(&path)
                ),
                None => "no Xcode: the iOS SDK, the Simulator and devicectl come with it".to_owned(),
            },
            fix,
        ),
    }
}

fn check_runtimes(probe: &dyn Probe) -> Check {
    let fix = "Xcode > Settings > Components: install an iOS Simulator runtime";
    match probe
        .output("xcrun", &["simctl", "list", "runtimes", "--json"])
        .and_then(|json| parse_runtimes(&json))
    {
        Some(names) if !names.is_empty() => Check::ok(S, "simulator-runtimes", names.join(", ")),
        Some(_) => Check::problem(
            S,
            "simulator-runtimes",
            CheckStatus::Warn,
            "ios_runtime_missing",
            "no iOS Simulator runtime: `regia package --platform ios --sim` builds, nothing runs it",
            fix,
        ),
        None => Check::problem(
            S,
            "simulator-runtimes",
            CheckStatus::Warn,
            "ios_runtime_missing",
            "`xcrun simctl list runtimes` did not run",
            fix,
        ),
    }
}

/// rustup (the iOS standard library comes from rustup, not Homebrew's rustc) and both targets.
fn check_rust_targets(probe: &dyn Probe) -> Vec<Check> {
    if probe.output("rustup", &["--version"]).is_none() {
        let found = probe
            .output("rustc", &["--version"])
            .map_or_else(|| "no rustc".to_owned(), |v| first_line(&v));
        return vec![Check::problem(
            S,
            "rustup",
            CheckStatus::Fail,
            "ios_rustup_missing",
            format!("{found} without rustup: the iOS standard library is installed through rustup"),
            format!(
                "install rustup (https://rustup.rs; put ~/.cargo/bin before Homebrew on PATH), then \
                 `rustup target add {} {}`",
                IOS_TARGETS[0], IOS_TARGETS[1]
            ),
        )];
    }
    IOS_TARGETS
        .iter()
        .map(|triple| rustup_target(S, probe, triple, "ios_target_missing"))
        .collect()
}

fn check_identities(probe: &dyn Probe) -> Check {
    let fix = "Xcode > Settings > Accounts: add your Apple ID (a free personal team works for testing; \
               a paid team for TestFlight and the App Store), then Manage Certificates > + > Apple Development. \
               Device builds use your own team: Regia Engine ships none";
    let Some(text) = probe.output("security", &["find-identity", "-v", "-p", "codesigning"]) else {
        return Check::problem(
            S,
            "signing-identity",
            CheckStatus::Warn,
            "ios_identity_missing",
            "`security find-identity` did not run; device builds need an Apple Development identity \
             (Simulator builds sign ad-hoc)",
            fix,
        );
    };
    let ios: Vec<Identity> = parse_identities(&text)
        .into_iter()
        .filter(Identity::signs_ios)
        .collect();
    if ios.is_empty() {
        return Check::problem(
            S,
            "signing-identity",
            CheckStatus::Warn,
            "ios_identity_missing",
            "no Apple Development identity in the keychain: device builds cannot be signed (Simulator \
             builds sign ad-hoc)",
            fix,
        );
    }
    let list: Vec<String> = ios.iter().map(Identity::redacted).collect();
    Check::ok(
        S,
        "signing-identity",
        format!(
            "{} {}: {}",
            ios.len(),
            if ios.len() == 1 { "identity" } else { "identities" },
            list.join("; ")
        ),
    )
}

/// One row per profile (the project's bundle id only, when a project is given), at most
/// `MAX_PROFILE_ROWS`, plus a summary row when none matches.
fn check_profiles(
    probe: &dyn Probe,
    project: Option<&IosProject>,
    devices: Option<&[Device]>,
    now_unix: i64,
) -> Vec<Check> {
    let ready: Vec<&str> = devices
        .unwrap_or_default()
        .iter()
        .filter(|d| d.ready())
        .map(|d| d.udid.as_str())
        .collect();
    if let Some(project) = project
        && let Some(raw) = project
            .ios
            .profile
            .as_deref()
            .map(str::trim)
            .filter(|r| !r.is_empty())
    {
        // `regia package` signs with the configured profile and never looks at Xcode's folders,
        // so that profile is the one to check (an unset variable or a missing file is reported
        // by the signing-settings rows).
        return configured_profile_path(probe, project, raw)
            .filter(|path| probe.is_file(path))
            .map(|path| vec![check_configured_profile(probe, project, &path, &ready, now_unix)])
            .unwrap_or_default();
    }
    let home = probe.env("HOME").map(PathBuf::from);
    let mut files: Vec<PathBuf> = home
        .iter()
        .flat_map(|home| PROFILE_DIRS.iter().map(move |dir| home.join(dir)))
        .flat_map(|dir| probe.list_dir(&dir))
        .filter(|path| path.extension().is_some_and(|e| e == "mobileprovision"))
        .collect();
    files.sort();
    files.dedup();
    let mut out = Vec::new();
    let mut shown = 0usize;
    let mut matching = 0usize;
    let mut hidden = 0usize;
    for file in &files {
        let file_name = file
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        let path = file.to_string_lossy();
        let decoded = probe
            .output("security", &["cms", "-D", "-i", &path])
            .ok_or_else(|| anyhow::anyhow!("`security cms -D` did not decode it"))
            .and_then(|xml| parse_profile_plist(&xml));
        let profile = match decoded {
            Ok(profile) => profile,
            Err(error) => {
                if project.is_none() {
                    out.push(Check::problem(
                        S,
                        &format!("profile {file_name}"),
                        CheckStatus::Warn,
                        "ios_profile_unreadable",
                        format!("not a readable provisioning profile: {error}"),
                        "delete it from the profiles folder; Xcode makes a new one when it signs",
                    ));
                }
                continue;
            }
        };
        if let Some(project) = project {
            if !profile_covers(&profile.bundle_id, &project.bundle_id) {
                continue;
            }
            matching += 1;
        }
        if shown == MAX_PROFILE_ROWS {
            hidden += 1;
            continue;
        }
        shown += 1;
        let detail = profile_detail(&profile, now_unix);
        let name = format!("profile {}", profile.bundle_id);
        let fix_for = project.map_or(profile.bundle_id.as_str(), |p| p.bundle_id.as_str());
        if profile.expires_unix <= now_unix {
            out.push(Check::problem(
                S,
                &name,
                CheckStatus::Warn,
                "ios_profile_expired",
                detail,
                profile_fix(fix_for),
            ));
            continue;
        }
        let missing: Vec<&str> = ready
            .iter()
            .copied()
            .filter(|udid| !profile.all_devices && !profile.devices.iter().any(|d| d == udid))
            .collect();
        if project.is_some() && !missing.is_empty() {
            out.push(Check::problem(
                S,
                &name,
                CheckStatus::Warn,
                "ios_profile_missing_device",
                format!("{detail}; not in it: {}", missing.join(", ")),
                profile_fix(fix_for),
            ));
        } else {
            out.push(Check::ok(S, &name, detail));
        }
    }
    if hidden > 0 {
        out.push(Check::info(
            S,
            "profiles",
            "ok",
            format!("{hidden} more profile(s) not listed"),
        ));
    }
    let none = match project {
        Some(_) => matching == 0,
        None => files.is_empty(),
    };
    if none {
        let bundle = project.map_or("your game's bundle id ([project] id)", |p| p.bundle_id.as_str());
        out.push(Check::problem(
            S,
            "profiles",
            CheckStatus::Warn,
            "ios_profile_missing",
            match project {
                Some(p) => format!(
                    "no development profile for {} in ~/{} or ~/{}: device builds cannot be signed",
                    p.bundle_id, PROFILE_DIRS[0], PROFILE_DIRS[1]
                ),
                None => "no development profile installed: device builds cannot be signed".to_owned(),
            },
            profile_fix(bundle),
        ));
    }
    out
}

/// The file `[platforms.ios] profile` names (`raw`, an `env:VAR` or a path relative to the
/// project folder), resolved as `regia package` resolves it; `None` when the variable is unset.
fn configured_profile_path(probe: &dyn Probe, project: &IosProject, raw: &str) -> Option<PathBuf> {
    let value = match raw.strip_prefix("env:") {
        Some(var) => probe
            .env(var)
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())?,
        None => raw.to_owned(),
    };
    Some(project.dir.join(value))
}

/// The configured profile's row, with the refusals `regia package` would stop on: not a profile
/// (`ios_profile_unreadable`), another bundle id (`ios_profile_bundle_mismatch`), expired
/// (`ios_profile_expired`), or a paired, ready device it does not list (`ios_profile_missing_device`).
fn check_configured_profile(
    probe: &dyn Probe,
    project: &IosProject,
    path: &Path,
    ready: &[&str],
    now_unix: i64,
) -> Check {
    const NAME: &str = "profile ([platforms.ios] profile)";
    let fix = profile_fix(&project.bundle_id);
    let decoded = probe
        .output("security", &["cms", "-D", "-i", &path.to_string_lossy()])
        .ok_or_else(|| anyhow::anyhow!("`security cms -D` did not decode it"))
        .and_then(|xml| parse_profile_plist(&xml));
    let profile = match decoded {
        Ok(profile) => profile,
        Err(error) => {
            return Check::problem(
                S,
                NAME,
                CheckStatus::Warn,
                "ios_profile_unreadable",
                format!(
                    "{} is not a readable provisioning profile: {error}",
                    path.display()
                ),
                fix,
            );
        }
    };
    let detail = profile_detail(&profile, now_unix);
    if !profile_covers(&profile.bundle_id, &project.bundle_id) {
        return Check::problem(
            S,
            NAME,
            CheckStatus::Warn,
            "ios_profile_bundle_mismatch",
            format!(
                "{detail}; it is for {}, not {}",
                profile.bundle_id, project.bundle_id
            ),
            fix,
        );
    }
    if profile.expires_unix <= now_unix {
        return Check::problem(S, NAME, CheckStatus::Warn, "ios_profile_expired", detail, fix);
    }
    let missing: Vec<&str> = ready
        .iter()
        .copied()
        .filter(|udid| !profile.all_devices && !profile.devices.iter().any(|d| d.eq_ignore_ascii_case(udid)))
        .collect();
    if missing.is_empty() {
        Check::ok(S, NAME, detail)
    } else {
        Check::problem(
            S,
            NAME,
            CheckStatus::Warn,
            "ios_profile_missing_device",
            format!("{detail}; not in it: {}", missing.join(", ")),
            fix,
        )
    }
}

fn check_devices(devices: Option<&[Device]>) -> Vec<Check> {
    let pair_fix = "connect the iPhone or iPad by cable, unlock it and tap Trust; open Xcode > Window > \
                    Devices and Simulators once; on the device turn on Settings > Privacy & Security > \
                    Developer Mode and restart it";
    let Some(devices) = devices else {
        return vec![Check::problem(
            S,
            "devices",
            CheckStatus::Warn,
            "ios_devicectl_failed",
            "`xcrun devicectl list devices` did not run (it needs Xcode 15 or newer)",
            "install a current Xcode and select it with `sudo xcode-select -s /Applications/Xcode.app`",
        )];
    };
    if devices.is_empty() {
        return vec![Check::problem(
            S,
            "devices",
            CheckStatus::Warn,
            "ios_device_missing",
            "no iPhone or iPad is paired with this Mac (the Simulator still works)",
            pair_fix,
        )];
    }
    devices
        .iter()
        .map(|d| {
            let detail = format!(
                "{}, iOS {}, {}, Developer Mode {}, connection {}",
                d.model, d.os_version, d.pairing, d.developer_mode, d.transport
            );
            let name = format!("device {}", d.udid);
            if d.ready() {
                Check::ok(S, &name, detail)
            } else {
                Check::problem(
                    S,
                    &name,
                    CheckStatus::Warn,
                    "ios_device_not_ready",
                    detail,
                    pair_fix,
                )
            }
        })
        .collect()
}

/// `[platforms.ios] team_id`, `sign_identity` and `profile`: an `env:VAR` value must be set (its
/// value is never printed), a profile path must exist.
fn check_signing_settings(probe: &dyn Probe, project: &IosProject) -> Vec<Check> {
    let ios = &project.ios;
    let mut out = Vec::new();
    for (key, value) in [
        ("team_id", &ios.team_id),
        ("sign_identity", &ios.sign_identity),
        ("profile", &ios.profile),
    ] {
        let Some(value) = value.as_deref().map(str::trim) else {
            continue;
        };
        let name = format!("[platforms.ios] {key}");
        if let Some(var) = value.strip_prefix("env:") {
            let profile_file = (key == "profile")
                .then(|| configured_profile_path(probe, project, value))
                .flatten();
            out.push(
                if let Some(path) = profile_file.filter(|path| !probe.is_file(path)) {
                    // The variable is set (its value, a path, is not secret) but names no file.
                    Check::problem(
                        S,
                        &name,
                        CheckStatus::Warn,
                        "ios_profile_path_missing",
                        format!("env:{var} is set, but {} is not a file", path.display()),
                        format!("point {var} at the .mobileprovision Xcode made"),
                    )
                } else if probe.env(var).is_some() {
                    Check::ok(S, &name, format!("env:{var} is set"))
                } else {
                    Check::problem(
                        S,
                        &name,
                        CheckStatus::Warn,
                        "ios_signing_env_unset",
                        format!("env:{var} is not set: device builds cannot read {key}"),
                        format!(
                            "export {var}=... in the shell that runs `regia package --platform ios --device`"
                        ),
                    )
                },
            );
        } else if key == "profile" {
            let path = project.dir.join(value);
            out.push(if probe.is_file(&path) {
                Check::ok(S, &name, path.display().to_string())
            } else {
                Check::problem(
                    S,
                    &name,
                    CheckStatus::Warn,
                    "ios_profile_path_missing",
                    format!("{} is not a file", path.display()),
                    "point [platforms.ios] profile at the .mobileprovision Xcode made (or remove the key: \
                     the CLI then looks in Xcode's profile folders)",
                )
            });
        } else {
            // A literal identity can hold a person's name: say only that it is set.
            out.push(Check::ok(S, &name, "set in Regia.toml"));
        }
    }
    out
}

/// A `devicectl list devices` document: a ready iPhone, an iPad with Developer Mode off, a watch
/// and a booted Simulator (the tests of this module and of the doctor).
#[cfg(test)]
pub(super) const DEVICES_JSON: &str = r#"{"info": {"outcome": "success"}, "result": {"devices": [
        {"identifier": "6A1B2C3D-0000-0000-0000-000000000001",
         "connectionProperties": {"pairingState": "paired", "transportType": "wired"},
         "deviceProperties": {"name": "Jane's iPhone", "osVersionNumber": "27.2.1", "developerModeStatus": "enabled"},
         "hardwareProperties": {"platform": "iOS", "udid": "00008150-000000000000A001",
                                "marketingName": "iPhone 17 Pro Max", "productType": "iPhone18,2"}},
        {"connectionProperties": {"pairingState": "paired", "transportType": "localNetwork"},
         "deviceProperties": {"name": "Jane's iPad", "osVersionNumber": "18.3.1", "developerModeStatus": "disabled"},
         "hardwareProperties": {"platform": "iOS", "udid": "00008030-000000000000A002", "productType": "iPad12,1"}},
        {"deviceProperties": {"name": "Jane's Watch"},
         "hardwareProperties": {"platform": "watchOS", "udid": "WATCH-1"}},
        {"connectionProperties": {"pairingState": "paired", "transportType": "sameMachine"},
         "deviceProperties": {"name": "iPhone 17", "osVersionNumber": "27.2"},
         "hardwareProperties": {"platform": "iOS", "reality": "simulated", "udid": "SIM-1", "productType": "iPhone18,3"}}
    ]}}"#;

#[cfg(test)]
mod tests {
    use super::*;

    const IDENTITIES: &str = r#"  1) 3F2A9C10D4E5F60718293A4B5C6D7E8F90A1B2C3 "Apple Development: Jane Q Doe (AB12CD34EF)"
  2) 0011223344556677889900AABBCCDDEEFF001122 "Apple Development: jane.doe@example.com (ZZ99YY88XX)"
  3) AABBCCDDEEFF00112233445566778899AABBCCDD "Developer ID Application: Example Studio (TEAM123456)"
     3 valid identities found"#;

    #[test]
    fn identities_keep_only_the_kind_and_a_hash_prefix() {
        let ids = parse_identities(IDENTITIES);
        assert_eq!(ids.len(), 3);
        assert_eq!(ids[0].sha1_prefix, "3f2a9c10");
        assert_eq!(ids[0].kind, "Apple Development");
        assert!(ids[0].signs_ios() && ids[1].signs_ios());
        assert!(!ids[2].signs_ios(), "Developer ID signs macOS apps, not iOS");
        let shown: String = ids.iter().map(Identity::redacted).collect();
        for secret in [
            "Jane",
            "Doe",
            "jane.doe@example.com",
            "@",
            "AB12CD34EF",
            "Example Studio",
        ] {
            assert!(!shown.contains(secret), "{secret} leaked into {shown}");
        }
        assert!(parse_identities("     0 valid identities found").is_empty());
        // The same identity in several keychains is one identity.
        let twice = format!(
            "{IDENTITIES}\n  4) 3f2a9c10d4e5f60718293a4b5c6d7e8f90a1b2c3 \"Apple Development: Jane Q Doe (AB12CD34EF)\""
        );
        assert_eq!(parse_identities(&twice).len(), 3);
    }

    #[test]
    fn runtimes_lists_available_ios_runtimes_only() {
        let json = r#"{"runtimes": [
            {"name": "iOS 27.2", "platform": "iOS", "isAvailable": true, "version": "27.2"},
            {"name": "iOS 26.0", "platform": "iOS", "isAvailable": false},
            {"name": "watchOS 12.0", "platform": "watchOS", "isAvailable": true},
            {"name": "iOS 18.3", "isAvailable": true}
        ]}"#;
        assert_eq!(
            parse_runtimes(json),
            Some(vec!["iOS 27.2".to_owned(), "iOS 18.3".to_owned()])
        );
        assert_eq!(parse_runtimes(r#"{"runtimes": []}"#), Some(Vec::new()));
        assert_eq!(parse_runtimes("not json"), None);
    }

    #[test]
    fn devices_drop_their_names_and_report_developer_mode() {
        let devices = parse_devices(DEVICES_JSON).expect("devicectl document");
        assert_eq!(
            devices.len(),
            2,
            "the watch is not an iOS device, the Simulator not a device"
        );
        assert_eq!(devices[0].model, "iPhone 17 Pro Max");
        assert_eq!(devices[0].transport, "wired");
        assert!(devices[0].ready());
        assert_eq!(
            devices[1].model, "iPad12,1",
            "no marketing name: the product type"
        );
        assert!(!devices[1].ready(), "Developer Mode off");
        let rows = check_devices(Some(&devices));
        assert_eq!(
            rows.iter().map(|c| c.code).collect::<Vec<_>>(),
            ["ok", "ios_device_not_ready"]
        );
        assert!(rows.iter().all(|c| !c.detail.contains("Jane")), "{rows:?}");
        assert_eq!(check_devices(Some(&[]))[0].code, "ios_device_missing");
        assert_eq!(check_devices(None)[0].code, "ios_devicectl_failed");
        assert_eq!(parse_devices("{}"), None);
    }

    #[test]
    fn dates_and_bundle_coverage() {
        assert_eq!(utc_date(0), "1970-01-01");
        assert_eq!(utc_date(1_796_083_200), "2026-12-01");
        assert_eq!(utc_date(-5), "1970-01-01");
        assert!(profile_covers("com.example.game", "com.example.game"));
        assert!(!profile_covers("com.example.game", "com.example.game2"));
        assert!(profile_covers("com.example.*", "com.example.game"));
        assert!(profile_covers("*", "anything.at.all"));
        assert!(!profile_covers("org.other.*", "com.example.game"));
    }
}
