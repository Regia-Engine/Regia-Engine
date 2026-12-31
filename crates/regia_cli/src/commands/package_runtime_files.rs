// SPDX-License-Identifier: MPL-2.0
//! `regia runtime-files`: stages the third-party runtime files `regia package` puts next to the
//! executable, for a game that packages with its own scripts (ADR-14831). It calls the package
//! build's own staging functions, so it writes only files a `regia package` output already holds,
//! and copies every vendor file from the user's SDK folders (nothing is embedded in Regia).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::{Args, ValueEnum};
use serde_json::{Value, json};

use super::{Platform, game_cargo_manifest, package_dlss, package_dxc, package_xess};
use crate::commands::steam;

/// The desktop platform whose runtime files are staged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum RuntimePlatform {
    /// Windows: the DXC pair, the Steamworks redistributable, the DLSS and XeSS runtimes.
    Windows,
    /// Linux: the Steamworks redistributable and the DLSS runtime.
    Linux,
    /// macOS: no third-party runtime files today (the command stages nothing and succeeds).
    Macos,
}

impl RuntimePlatform {
    fn package_platform(self) -> Platform {
        match self {
            Self::Windows => Platform::Windows,
            Self::Linux => Platform::Linux,
            Self::Macos => Platform::Macos,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Windows => "windows",
            Self::Linux => "linux",
            Self::Macos => "macos",
        }
    }
}

/// Arguments of `regia runtime-files`.
#[derive(Debug, Clone, Args)]
pub struct RuntimeFilesArgs {
    /// Platform the game is packaged for.
    #[arg(long, value_enum)]
    pub platform: RuntimePlatform,
    /// Project directory (its `Cargo.toml`, or `launcher/Cargo.toml`, names the features).
    #[arg(long, default_value = ".")]
    pub project: PathBuf,
    /// Directory the files are copied into: the one that holds the game's executable.
    #[arg(long)]
    pub out: PathBuf,
    /// Print one JSON object; a failure prints `{"ok": false, "error": …}`.
    #[arg(long)]
    pub json: bool,
}

/// The engine features of the game's `Cargo.toml` that decide which runtime files ship.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct GameFeatures {
    /// `static-dxc`: the exe links DXC itself and needs no DLL pair.
    pub(crate) static_dxc: bool,
    /// `dlss`: the DLSS binding.
    pub(crate) dlss: bool,
    /// `xess`: the XeSS binding.
    pub(crate) xess: bool,
    /// `regia/steamworks` or `regia_steam/steamworks`: the real Steamworks backend, which loads the
    /// redistributable.
    pub(crate) steamworks: bool,
}

/// The `dep/feature` strings a manifest enables: each dependency's `features` list (also in
/// `[target.*.dependencies]`) and the `default` feature, expanded through the local features.
fn enabled_dep_features(manifest: &toml::Table) -> BTreeSet<String> {
    let mut enabled = BTreeSet::new();
    let mut tables: Vec<&toml::Table> = Vec::new();
    if let Some(deps) = manifest.get("dependencies").and_then(toml::Value::as_table) {
        tables.push(deps);
    }
    if let Some(targets) = manifest.get("target").and_then(toml::Value::as_table) {
        for target in targets.values() {
            if let Some(deps) = target.get("dependencies").and_then(toml::Value::as_table) {
                tables.push(deps);
            }
        }
    }
    for deps in tables {
        for (name, spec) in deps {
            // `regia = { package = "…" }` renames keep the key as the feature prefix.
            let features = spec.get("features").and_then(toml::Value::as_array);
            for feature in features.into_iter().flatten().filter_map(toml::Value::as_str) {
                enabled.insert(format!("{name}/{feature}"));
            }
        }
    }
    let local = manifest.get("features").and_then(toml::Value::as_table);
    let mut pending = vec!["default".to_string()];
    let mut seen = BTreeSet::new();
    while let Some(feature) = pending.pop() {
        if !seen.insert(feature.clone()) {
            continue;
        }
        let members = local
            .and_then(|table| table.get(&feature))
            .and_then(toml::Value::as_array);
        for member in members.into_iter().flatten().filter_map(toml::Value::as_str) {
            match member.split_once('/') {
                Some((dep, feature)) => {
                    enabled.insert(format!("{}/{feature}", dep.trim_end_matches('?')));
                }
                None => pending.push(member.trim_start_matches("dep:").to_string()),
            }
        }
    }
    enabled
}

impl GameFeatures {
    /// The features of the game manifest `text` (`None`: no manifest, nothing enabled).
    pub(crate) fn from_manifest(text: Option<&str>) -> Result<Self> {
        let Some(text) = text else {
            return Ok(Self::default());
        };
        let manifest: toml::Table =
            toml::from_str(text).context("runtime_files_manifest_invalid: the game's Cargo.toml")?;
        let enabled = enabled_dep_features(&manifest);
        let any = |names: &[&str]| names.iter().any(|name| enabled.contains(*name));
        Ok(Self {
            static_dxc: any(&["regia/static-dxc", "regia_render/static-dxc"]),
            dlss: any(&["regia/dlss", "regia_render/dlss"]),
            xess: any(&["regia/xess", "regia_render/xess"]),
            steamworks: any(&["regia/steamworks", "regia_steam/steamworks"]),
        })
    }
}

/// One runtime the command left out, and why (`--json` `skipped`).
fn skipped(kind: &str, reason: impl Into<String>) -> Value {
    json!({"kind": kind, "reason": reason.into()})
}

/// Stages the DXC pair for a Windows game, or explains why not. A pair the package would only warn
/// about stops this command with the package's `dxc_pair_missing` text and fix ([`package_dxc::MISSING_FIX`]):
/// a script asked for the files explicitly.
fn stage_dxc(
    resolution: package_dxc::Resolution,
    features: GameFeatures,
    out: &Path,
    staged: &mut Vec<Value>,
    skips: &mut Vec<Value>,
) -> Result<()> {
    if features.static_dxc {
        skips.push(skipped(
            "dxc",
            "the game enables static-dxc: the exe links DXC itself",
        ));
        return Ok(());
    }
    match resolution {
        package_dxc::Resolution::Bundle(_) => {
            let mut value = resolution.apply(out)?;
            if let Some(object) = value.as_object_mut() {
                object.insert("kind".into(), "dxc".into());
            }
            staged.push(value);
        }
        package_dxc::Resolution::Skip {
            warning: Some(warning),
            ..
        } => bail!("{warning}"),
        package_dxc::Resolution::Skip { reason, .. } => skips.push(skipped("dxc", reason)),
    }
    Ok(())
}

/// The file names under `out` a staged-runtime `value` names: the DXC object's `files[].name` and
/// `licenses[]`, a vendor record's `file` and `licence_files[]`, the Steamworks `files[]`.
fn file_names(value: &Value) -> Vec<String> {
    let mut names: Vec<String> = value["file"].as_str().map(str::to_string).into_iter().collect();
    for key in ["files", "licenses", "licence_files"] {
        for item in value[key].as_array().into_iter().flatten() {
            if let Some(name) = item.as_str().or_else(|| item["name"].as_str()) {
                names.push(name.to_string());
            }
        }
    }
    names
}

/// Stages the runtime files of `args` and returns the JSON result.
pub fn stage(args: &RuntimeFilesArgs) -> Result<Value> {
    let project_dir = args.project.canonicalize().with_context(|| {
        format!(
            "runtime_files_project_missing: project directory {} not found",
            args.project.display()
        )
    })?;
    let features = GameFeatures::from_manifest(game_cargo_manifest(&project_dir).as_deref())?;
    // Resolve every input before the first copy: a bad variable leaves `out` untouched.
    let platform = args.platform.package_platform();
    let dxc = (args.platform == RuntimePlatform::Windows)
        .then(package_dxc::Resolution::from_env)
        .transpose()?;
    let dlss = package_dlss::Plan::from_env(platform, false)?;
    let xess = package_xess::Plan::from_env(platform, false)?;
    let steam_sdk = regia_core::brand::env_var_os("STEAM_SDK_LOCATION").map(PathBuf::from);
    let steam_file = steam::redistributable(args.platform.as_str());
    if features.steamworks
        && let Some((_, file)) = steam_file
        && steam_sdk.is_none()
    {
        bail!("steam_sdk_missing: {}", steam::sdk_missing_text(file));
    }

    std::fs::create_dir_all(&args.out)
        .with_context(|| format!("runtime_files_out_invalid: creating {}", args.out.display()))?;
    let mut staged = Vec::new();
    let mut skips = Vec::new();
    if let Some(resolution) = dxc {
        stage_dxc(resolution, features, &args.out, &mut staged, &mut skips)?;
    }
    for (vendor, enabled, record) in [
        (
            "dlss",
            features.dlss,
            dlss.as_ref().map(|plan| plan.stage(&args.out)),
        ),
        (
            "xess",
            features.xess,
            xess.as_ref().map(|plan| plan.stage(&args.out)),
        ),
    ] {
        match record {
            Some(record) => {
                let mut value = record?.to_json();
                if let Some(object) = value.as_object_mut() {
                    object.insert("kind".into(), vendor.into());
                }
                staged.push(value);
            }
            None if enabled => skips.push(skipped(
                vendor,
                format!(
                    "the game enables {vendor}, but REGIA_PACKAGE_{} is not 1: `regia package` ships no {vendor} \
                     runtime either",
                    vendor.to_ascii_uppercase()
                ),
            )),
            None => {}
        }
    }
    match (features.steamworks, steam_file, steam_sdk) {
        (true, Some(_), Some(sdk)) => {
            let name = steam::copy_redistributable(&sdk, args.platform.as_str(), &args.out)?;
            staged.push(json!({"kind": "steamworks", "files": [name]}));
        }
        (true, None, _) => skips.push(skipped(
            "steamworks",
            format!(
                "`regia package` ships no Steamworks redistributable for {}",
                args.platform.as_str()
            ),
        )),
        _ => {}
    }
    let files: Vec<String> = staged.iter().flat_map(file_names).collect();
    Ok(json!({
        "ok": true,
        "platform": args.platform.as_str(),
        "out": args.out.display().to_string(),
        "files": files,
        "staged": staged,
        "skipped": skips,
    }))
}

/// `regia runtime-files` without `--json`: stages and prints one line per file.
pub fn run(args: &RuntimeFilesArgs) -> Result<()> {
    let result = stage(args)?;
    for file in result["files"].as_array().into_iter().flatten() {
        println!("staged {}", file.as_str().unwrap_or_default());
    }
    for skip in result["skipped"].as_array().into_iter().flatten() {
        eprintln!(
            "skipped {}: {}",
            skip["kind"].as_str().unwrap_or_default(),
            skip["reason"].as_str().unwrap_or_default()
        );
    }
    Ok(())
}

/// The stable `error.code` of a `build-env` or `runtime-files` failure: the documented code that
/// starts a message in the error's chain (`dxc_pair_missing: …`), else `fallback`.
pub(crate) fn error_code(err: &anyhow::Error, fallback: &'static str) -> String {
    const CODES: [&str; 13] = [
        "build_env_project_missing",
        "build_env_manifest_invalid",
        "build_env_profile_unknown",
        "build_env_config_not_env",
        "runtime_files_project_missing",
        "runtime_files_manifest_invalid",
        "runtime_files_out_invalid",
        "dxc_pair_missing",
        "dxc_package_invalid",
        "dlss_package_invalid",
        "xess_package_invalid",
        "vendor_sdk_licence_missing",
        "steam_sdk_missing",
    ];
    err.chain()
        .find_map(|cause| {
            let text = cause.to_string();
            CODES
                .iter()
                .find(|code| text.starts_with(&format!("{code}:")))
                .map(|code| (*code).to_string())
        })
        .unwrap_or_else(|| fallback.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_test_utils::unique_temp_dir;

    /// `regia/steamworks` turns on the Steamworks backend as `regia_steam/steamworks` does.
    #[test]
    fn the_facade_steamworks_feature_needs_the_redistributable() -> Result<()> {
        for text in [
            "[dependencies]\nregia = { path = \"x\", features = [\"steamworks\"] }\n",
            "[dependencies]\nregia = { path = \"x\" }\n[features]\ndefault = [\"shop\"]\nshop = [\"regia/steamworks\"]\n",
            "[dependencies]\nregia_steam = { path = \"x\", features = [\"steamworks\"] }\n",
        ] {
            assert!(GameFeatures::from_manifest(Some(text))?.steamworks, "{text}");
        }
        let plain = "[dependencies]\nregia = { path = \"x\", features = [\"steam\"] }\n";
        assert!(!GameFeatures::from_manifest(Some(plain))?.steamworks);
        Ok(())
    }

    /// A minimal x64 PE image: `MZ`, `e_lfanew` = 0x40, `PE\0\0`, machine 0x8664.
    fn x64_pe(tag: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0u8; 0x40];
        bytes[..2].copy_from_slice(b"MZ");
        bytes[0x3c..0x40].copy_from_slice(&0x40u32.to_le_bytes());
        bytes.extend_from_slice(b"PE\0\0");
        bytes.extend_from_slice(&0x8664u16.to_le_bytes());
        bytes.extend_from_slice(tag);
        bytes
    }

    /// A stand-in DXC release `bin/x64` with both DLLs and a licence text.
    fn fake_dxc_dir(name: &str) -> PathBuf {
        let dir = unique_temp_dir(name);
        for dll in package_dxc::PAIR {
            std::fs::write(dir.join(dll), x64_pe(dll.as_bytes())).expect("write dll");
        }
        std::fs::write(dir.join("LICENSE-MIT.txt"), "stand-in licence text").expect("write licence");
        dir
    }

    #[test]
    fn features_come_from_the_dependency_and_the_default_feature() {
        let none = GameFeatures::from_manifest(Some("[package]\nname = \"g\"\n")).expect("parses");
        assert_eq!(none, GameFeatures::default());
        let text = r#"
[package]
name = "partner-game"
[dependencies]
regia = { version = "0.8", features = ["dlss"] }
regia_steam = { version = "0.8", optional = true }
[features]
default = ["online"]
online = ["dep:regia_steam", "regia_steam?/steamworks", "regia/static-dxc"]
"#;
        let features = GameFeatures::from_manifest(Some(text)).expect("parses");
        assert_eq!(
            features,
            GameFeatures {
                static_dxc: true,
                dlss: true,
                xess: false,
                steamworks: true,
            }
        );
        assert!(GameFeatures::from_manifest(Some("not toml [")).is_err());
    }

    #[test]
    fn dxc_pair_stages_both_dlls_and_licences() {
        let dxc = fake_dxc_dir("rtf_dxc_src");
        let out = unique_temp_dir("rtf_dxc_out");
        let resolution = package_dxc::Resolution::resolve(false, Some(&dxc), false).expect("resolves");
        let (mut staged, mut skips) = (Vec::new(), Vec::new());
        stage_dxc(resolution, GameFeatures::default(), &out, &mut staged, &mut skips).expect("stages");
        for dll in package_dxc::PAIR {
            assert_eq!(
                std::fs::read(out.join(dll)).expect("staged dll"),
                std::fs::read(dxc.join(dll)).expect("source dll"),
                "{dll} copied unchanged"
            );
        }
        assert!(out.join("DXC-LICENSE-MIT.txt").is_file());
        assert!(skips.is_empty());
        let names = file_names(&staged[0]);
        assert!(names.contains(&"dxcompiler.dll".to_string()), "{names:?}");
        assert!(names.contains(&"DXC-LICENSE-MIT.txt".to_string()), "{names:?}");
    }

    #[test]
    fn missing_pair_fails_with_the_package_fix() {
        let out = unique_temp_dir("rtf_dxc_missing");
        let resolution = package_dxc::Resolution::resolve(false, None, false).expect("resolves");
        let (mut staged, mut skips) = (Vec::new(), Vec::new());
        let err = stage_dxc(resolution, GameFeatures::default(), &out, &mut staged, &mut skips)
            .expect_err("a missing pair fails");
        let text = format!("{err:#}");
        assert!(text.starts_with("dxc_pair_missing:"), "{text}");
        assert!(text.contains(package_dxc::MISSING_FIX), "{text}");
        assert_eq!(error_code(&err, "runtime_files_failed"), "dxc_pair_missing");
        assert!(!out.join("dxcompiler.dll").exists());
    }

    #[test]
    fn opt_out_and_static_dxc_stage_nothing() {
        let out = unique_temp_dir("rtf_dxc_skip");
        let (mut staged, mut skips) = (Vec::new(), Vec::new());
        let opt_out = package_dxc::Resolution::resolve(true, None, false).expect("resolves");
        stage_dxc(opt_out, GameFeatures::default(), &out, &mut staged, &mut skips).expect("opt out");
        let missing = package_dxc::Resolution::resolve(false, None, false).expect("resolves");
        let static_dxc = GameFeatures {
            static_dxc: true,
            ..GameFeatures::default()
        };
        stage_dxc(missing, static_dxc, &out, &mut staged, &mut skips).expect("static-dxc");
        assert!(staged.is_empty());
        assert_eq!(skips.len(), 2);
        assert_eq!(std::fs::read_dir(&out).expect("out").count(), 0);
    }
}
