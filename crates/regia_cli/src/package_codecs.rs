// SPDX-License-Identifier: MPL-2.0
//! Whether a package links the media codecs (FI-31, O-CODEC, ADR-11474).
//!
//! The AV1, Opus and Vorbis decoders sit behind the `regia` feature `media-codecs` (`regia_media`
//! feature `video`, ADR-1593 § 4, ADR-1869) and are **off by default**: the owner's O-CODEC ruling
//! (ADR-10625) keeps them off until a licensing decision turns them on. This module reads the game's
//! manifests the way Cargo enables features (the crate the package builds, its path dependencies inside
//! the project, their `[features]` tables, the `[target.<cfg>]` tables that apply to the package's
//! platform, the profile's `--features` and `--no-default-features`) and the codec path of the engine's
//! own feature tables, and answers which codec features the build would link. The engine tables are a crate copy (`assets/engine-codec-features.toml`, ADR-1485) that a test
//! keeps equal to the engine manifests.
//! `regia package --json` reports the answer as `codecs`, and `regia package --dry-run` prints it.
//!
//! It reads declared features only. Cargo unifies features across every crate of one build, so a
//! crate outside the project (a registry dependency that itself enables `regia/media-codecs`) can
//! still turn the codecs on; the engine has none.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

/// The `regia` feature that turns the AV1, Opus and Vorbis decoders on (off by default).
pub const OPT_IN_FEATURE: &str = "media-codecs";
/// The `regia` feature that adds the x86 AV1 assembly on top of [`OPT_IN_FEATURE`] (needs `nasm`).
pub const OPT_IN_ASM_FEATURE: &str = "media-codecs-asm";
/// The default state of the codec features in a package: always `"off"` (O-CODEC, ADR-10625).
pub const DEFAULT_STATE: &str = "off";
/// The `regia_media` decoder features of the video path; all three on is `media_codecs: true`.
pub const DECODER_FEATURES: [&str; 3] = ["av1", "opus", "vorbis"];
/// Every `regia_media` feature that links a codec library (`rav1d`, `unsafe-libopus`, `lewton`,
/// `rav1e`): the three decoders, the x86 AV1 assembly, Opus voice chat and the offline encoders.
pub const CODEC_FEATURES: [&str; 6] = ["av1", "av1-nasm", "opus", "vorbis", "voice-opus", "media-encode"];

/// The engine's main crate, the crate that holds the codecs, and the hot-reload dylib crate.
const REGIA: &str = "regia";
const MEDIA: &str = "regia_media";
const DYLIB: &str = "regia_dylib";

/// The codec path of the engine's feature tables: `[regia]`, `[regia_dylib]`, `[regia_media]`.
const BUILT_IN_TABLES: &str = include_str!("../assets/engine-codec-features.toml");

/// A crate's `[features]` table: feature name to its entries (`other`, `dep:x`, `x/f`, `x?/f`).
pub type FeatureTable = BTreeMap<String, Vec<String>>;

/// What a crate asks of one dependency: whether that dependency's default features are on and
/// which of its features are named.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FeatureRequest {
    /// The dependency's `default` feature is enabled.
    pub default_features: bool,
    /// Features named explicitly (by `features = [...]` or a `dep/feature` entry).
    pub features: BTreeSet<String>,
}

impl FeatureRequest {
    /// A request with the dependency's defaults on and `features` named.
    #[must_use]
    pub fn with_defaults(features: &[&str]) -> Self {
        Self {
            default_features: true,
            features: features.iter().map(|f| (*f).to_owned()).collect(),
        }
    }

    /// A request with the dependency's defaults off (`default-features = false`) and `features` named.
    #[must_use]
    pub fn without_defaults(features: &[&str]) -> Self {
        Self {
            default_features: false,
            features: features.iter().map(|f| (*f).to_owned()).collect(),
        }
    }

    fn merge(&mut self, other: &FeatureRequest) -> bool {
        let before = (self.default_features, self.features.len());
        self.default_features |= other.default_features;
        self.features.extend(other.features.iter().cloned());
        before != (self.default_features, self.features.len())
    }
}

/// The feature tables of the engine crates on the codec path (`regia`, `regia_media`, `regia_dylib`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineFeatures {
    /// `regia`'s `[features]`.
    pub regia: FeatureTable,
    /// `regia_media`'s `[features]`.
    pub media: FeatureTable,
    /// `regia_dylib`'s `[features]`.
    pub dylib: FeatureTable,
}

impl EngineFeatures {
    /// The codec path ([`EngineFeatures::codec_path`]) of the engine this `regia` command was built
    /// from, compiled in from the crate's `assets/engine-codec-features.toml`.
    ///
    /// # Errors
    ///
    /// The compiled-in tables do not parse (a broken build of this tool).
    pub fn built_in() -> Result<Self> {
        let doc = parse(BUILT_IN_TABLES, "assets/engine-codec-features.toml")?;
        Ok(Self {
            regia: string_table(doc.get(REGIA)),
            media: string_table(doc.get(MEDIA)),
            dylib: string_table(doc.get(DYLIB)),
        })
    }

    /// The tables from the three manifests' text.
    ///
    /// # Errors
    ///
    /// A manifest does not parse as TOML.
    pub fn from_manifests(regia: &str, media: &str, dylib: &str) -> Result<Self> {
        Ok(Self {
            regia: feature_table(&parse(regia, REGIA)?),
            media: feature_table(&parse(media, MEDIA)?),
            dylib: feature_table(&parse(dylib, DYLIB)?),
        })
    }

    /// Resolves what the given requests of `regia` and of `regia_dylib` enable. `regia_dylib` is
    /// `None` when no crate of the build depends on it.
    #[must_use]
    pub fn resolve(&self, regia: &FeatureRequest, dylib: Option<&FeatureRequest>) -> CodecReport {
        let mut regia_request = regia.clone();
        if let Some(dylib) = dylib {
            // `regia` is a required dependency of `regia_dylib`: its weak entries apply too.
            let closure = expand(&self.dylib, dylib);
            if let Some(forwarded) = closure.request_of(REGIA, true) {
                regia_request.merge(&forwarded);
            }
        }
        let regia_closure = expand(&self.regia, &regia_request);
        let media_features = match regia_closure.deps.get(MEDIA) {
            Some(request) if regia_closure.activated.contains(MEDIA) => expand(&self.media, request).features,
            _ => BTreeSet::new(),
        };
        CodecReport::new(regia_closure.features, &media_features)
    }

    /// The codec path of these tables: the `regia` and `regia_dylib` features whose expansion reaches
    /// `regia_media` (a feature named in a kept list but not kept itself leads nowhere near it), and all
    /// of `regia_media`. [`EngineFeatures::resolve`] gives the same `media_codecs` and `codec_features`
    /// over the codec path as over the whole tables, for any request.
    #[must_use]
    pub fn codec_path(&self) -> Self {
        let reaches_media = |request: &FeatureRequest| {
            let closure = expand(&self.regia, request);
            closure.activated.contains(MEDIA) || closure.deps.contains_key(MEDIA)
        };
        let regia = self
            .regia
            .iter()
            .filter(|(name, _)| reaches_media(&FeatureRequest::without_defaults(&[name.as_str()])))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let dylib = self
            .dylib
            .iter()
            .filter(|(name, _)| {
                expand(&self.dylib, &FeatureRequest::without_defaults(&[name.as_str()]))
                    .request_of(REGIA, true)
                    .is_some_and(|request| reaches_media(&request))
            })
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        Self {
            regia,
            media: self.media.clone(),
            dylib,
        }
    }

    /// The report of a bare `regia` dependency with its default features (the engine's own default).
    #[must_use]
    pub fn regia_defaults(&self) -> CodecReport {
        self.resolve(&FeatureRequest::with_defaults(&[]), None)
    }
}

/// Which codec features a build links, as `regia package` reports them (`codecs` in `--json`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodecReport {
    /// AV1, Opus and Vorbis all decode (the same meaning as `video.codecs`' `media_codecs`).
    pub media_codecs: bool,
    /// The `regia_media` features of [`CODEC_FEATURES`] the build links, sorted.
    pub codec_features: Vec<String>,
    /// The `regia` features the build enables on the codec path (every feature the request names, and
    /// those that lead to `regia_media`), sorted.
    pub regia_features: Vec<String>,
}

impl CodecReport {
    fn new(regia_features: BTreeSet<String>, media_features: &BTreeSet<String>) -> Self {
        let codec_features: Vec<String> = CODEC_FEATURES
            .iter()
            .filter(|f| media_features.contains(**f))
            .map(|f| (*f).to_owned())
            .collect();
        let media_codecs = DECODER_FEATURES.iter().all(|f| media_features.contains(*f));
        Self {
            media_codecs,
            codec_features,
            regia_features: regia_features.into_iter().collect(),
        }
    }

    /// The `codecs` object of `regia package --json`: `media_codecs`, `codec_features`, the
    /// constant `default` (`"off"`), `opt_in` (`"media-codecs"`) and `opt_in_asm`.
    #[must_use]
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "media_codecs": self.media_codecs,
            "codec_features": self.codec_features,
            "default": DEFAULT_STATE,
            "opt_in": OPT_IN_FEATURE,
            "opt_in_asm": OPT_IN_ASM_FEATURE,
        })
    }

    /// One line for `regia package --dry-run`: what this build links, the default and the opt-in.
    #[must_use]
    pub fn summary_line(&self) -> String {
        let linked = if self.codec_features.is_empty() {
            "none".to_owned()
        } else {
            self.codec_features.join(", ")
        };
        format!(
            "codecs: {linked} (default {DEFAULT_STATE}; opt in with the regia feature `{OPT_IN_FEATURE}`, \
             `{OPT_IN_ASM_FEATURE}` adds the x86 AV1 assembly; ADR-1593, ADR-11474)\n"
        )
    }
}

/// What the profile adds to the package crate's `cargo build`: `--no-default-features` and `--features`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProfileFeatures {
    /// `--no-default-features` is passed.
    pub no_default_features: bool,
    /// The `--features` list (game features, or `dep/feature` entries such as `regia/media-codecs`).
    pub features: Vec<String>,
}

impl ProfileFeatures {
    /// Reads the profile's part of a cargo command line (`--no-default-features`, `--features a,b`).
    #[must_use]
    pub fn from_cargo_args(args: &[String]) -> Self {
        let mut out = Self::default();
        let mut iter = args.iter();
        while let Some(arg) = iter.next() {
            if arg == "--no-default-features" {
                out.no_default_features = true;
            } else if arg == "--features" {
                if let Some(list) = iter.next() {
                    out.features.extend(split_features(list));
                }
            } else if let Some(list) = arg.strip_prefix("--features=") {
                out.features.extend(split_features(list));
            }
        }
        out
    }
}

fn split_features(list: &str) -> impl Iterator<Item = String> + '_ {
    list.split([',', ' '])
        .filter(|f| !f.is_empty())
        .map(str::to_owned)
}

/// The target a package is built for, as the `cfg` values a `[target.'cfg(..)'.dependencies]` table
/// tests. Cargo's feature resolver (`resolver = "2"` and later) does not unify the features of a
/// target table that does not apply to the build, so the report reads only the tables that apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PackageTarget {
    /// `target_os`: `linux`, `windows`, `android`, `macos` or `ios`.
    pub os: &'static str,
    /// `target_family`: `unix` or `windows`.
    pub family: &'static str,
    /// The `target_arch` values a package of the platform can have: one for Windows, Android, macOS
    /// and iOS; `x86_64` and `aarch64` for Linux, whose package is built for the build machine.
    pub arches: &'static [&'static str],
}

impl PackageTarget {
    /// The target of `regia package --platform <name>` (`linux`, `windows`, `android`, `macos`,
    /// `ios`); `None` for any other name.
    #[must_use]
    pub fn of_platform(name: &str) -> Option<Self> {
        let (os, family, arches): (_, _, &'static [&'static str]) = match name {
            "linux" => ("linux", "unix", &["x86_64", "aarch64"]),
            "windows" => ("windows", "windows", &["x86_64"]),
            "android" => ("android", "unix", &["aarch64"]),
            "macos" => ("macos", "unix", &["aarch64"]),
            "ios" => ("ios", "unix", &["aarch64"]),
            _ => return None,
        };
        Some(Self { os, family, arches })
    }

    /// Whether the `[target.<key>]` table of a manifest applies to this target. `key` is
    /// `cfg(<predicate>)` (`all`, `any`, `not`, `unix`, `windows`, `target_os`, `target_family`,
    /// `target_arch`, `target_pointer_width`) or a target triple.
    ///
    /// # Errors
    ///
    /// The key names a cfg this target cannot answer (`target_env`, `target_vendor`, an unknown
    /// name), depends on which of the platform's architectures the build uses (`target_arch` on
    /// Linux, when the answers differ), does not parse, or is a triple of this target's own OS (the
    /// report does not know the exact triple the build uses).
    pub fn applies(&self, key: &str) -> Result<bool> {
        let key = key.trim();
        if let Some(inner) = key.strip_prefix("cfg(").and_then(|k| k.strip_suffix(')')) {
            let tokens = cfg_tokens(inner).with_context(|| format!("[target.'{key}']"))?;
            let mut answers = BTreeSet::new();
            for arch in self.arches {
                let mut pos = 0;
                let value = self
                    .predicate(&tokens, &mut pos, arch)
                    .with_context(|| format!("[target.'{key}'] for the {} package", self.os))?;
                if pos != tokens.len() {
                    bail!("[target.'{key}']: text after the cfg predicate");
                }
                answers.insert(value);
            }
            let mut answers = answers.into_iter();
            return match (answers.next(), answers.next()) {
                (Some(value), None) => Ok(value),
                _ => bail!(
                    "[target.'{key}'] depends on the {} package's architecture ({})",
                    self.os,
                    self.arches.join(" or ")
                ),
            };
        }
        if !key.contains('-') {
            bail!("[target.'{key}'] is neither `cfg(..)` nor a target triple");
        }
        if triple_os(key) != Some(self.os) {
            return Ok(false);
        }
        bail!(
            "[target.'{key}']: the {} package's exact target triple is not known to the codec report",
            self.os
        )
    }

    /// One cfg predicate at `tokens[*pos]` for a build of `arch`; moves `pos` past it.
    fn predicate(&self, tokens: &[CfgToken], pos: &mut usize, arch: &str) -> Result<bool> {
        let Some(CfgToken::Ident(name)) = tokens.get(*pos) else {
            bail!("expected a cfg predicate");
        };
        *pos += 1;
        match tokens.get(*pos) {
            Some(CfgToken::Open) => {
                *pos += 1;
                let mut values = Vec::new();
                if tokens.get(*pos) != Some(&CfgToken::Close) {
                    loop {
                        values.push(self.predicate(tokens, pos, arch)?);
                        match tokens.get(*pos) {
                            Some(CfgToken::Comma) => {
                                *pos += 1;
                                if tokens.get(*pos) == Some(&CfgToken::Close) {
                                    break;
                                }
                            }
                            Some(CfgToken::Close) => break,
                            _ => bail!("expected `,` or `)` in `{name}(..)`"),
                        }
                    }
                }
                // The closing `)`.
                *pos += 1;
                match (name.as_str(), values.as_slice()) {
                    ("all", _) => Ok(values.iter().all(|v| *v)),
                    ("any", _) => Ok(values.iter().any(|v| *v)),
                    ("not", [one]) => Ok(!one),
                    _ => bail!("`{name}(..)` is not a cfg operator"),
                }
            }
            Some(CfgToken::Eq) => {
                *pos += 1;
                let Some(CfgToken::Str(value)) = tokens.get(*pos) else {
                    bail!("expected a string after `{name} =`");
                };
                *pos += 1;
                match name.as_str() {
                    "target_os" => Ok(self.os == value),
                    "target_family" => Ok(self.family == value),
                    // Every package platform is 64-bit.
                    "target_pointer_width" => Ok(value == "64"),
                    "target_arch" => Ok(arch == value),
                    _ => bail!("`{name}` is not a cfg the codec report can answer"),
                }
            }
            _ => match name.as_str() {
                "unix" | "windows" => Ok(self.family == name),
                _ => bail!("`{name}` is not a cfg the codec report can answer"),
            },
        }
    }
}

/// A token of a `cfg(..)` predicate.
#[derive(Debug, Clone, PartialEq, Eq)]
enum CfgToken {
    Ident(String),
    Str(String),
    Eq,
    Open,
    Close,
    Comma,
}

fn cfg_tokens(text: &str) -> Result<Vec<CfgToken>> {
    let mut out = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(&c) = chars.peek() {
        let single = match c {
            '=' => Some(CfgToken::Eq),
            '(' => Some(CfgToken::Open),
            ')' => Some(CfgToken::Close),
            ',' => Some(CfgToken::Comma),
            _ => None,
        };
        if let Some(token) = single {
            chars.next();
            out.push(token);
        } else if c.is_whitespace() {
            chars.next();
        } else if c == '"' {
            chars.next();
            let mut value = String::new();
            loop {
                match chars.next() {
                    Some('"') => break,
                    Some(c) => value.push(c),
                    None => bail!("unterminated string in cfg"),
                }
            }
            out.push(CfgToken::Str(value));
        } else if c.is_alphanumeric() || c == '_' {
            let mut ident = String::new();
            while let Some(&c) = chars.peek() {
                if !(c.is_alphanumeric() || c == '_') {
                    break;
                }
                ident.push(c);
                chars.next();
            }
            out.push(CfgToken::Ident(ident));
        } else {
            bail!("unexpected `{c}` in cfg");
        }
    }
    Ok(out)
}

/// The package platform OS a target triple builds for, if it is one of the five.
fn triple_os(triple: &str) -> Option<&'static str> {
    let parts: Vec<&str> = triple.split('-').collect();
    if parts.iter().any(|p| p.starts_with("android")) {
        Some("android")
    } else if parts.contains(&"windows") {
        Some("windows")
    } else if parts.contains(&"darwin") {
        Some("macos")
    } else if parts.contains(&"ios") {
        Some("ios")
    } else if parts.contains(&"linux") {
        Some("linux")
    } else {
        None
    }
}

/// The package crate's directory of a project: the root when its `Cargo.toml` has a `[package]`,
/// else `launcher/` (the crate `regia package` builds). An unreadable or invalid root manifest
/// gives `launcher/`; [`crate_requests`] then fails on that root manifest.
#[must_use]
pub fn package_crate_dir(project_dir: &Path) -> PathBuf {
    let root_has_package = std::fs::read_to_string(project_dir.join("Cargo.toml"))
        .ok()
        .and_then(|text| toml::from_str::<toml::Value>(&text).ok())
        .is_some_and(|doc| doc.get("package").is_some());
    if root_has_package {
        project_dir.to_path_buf()
    } else {
        project_dir.join("launcher")
    }
}

/// The crate `regia package` builds: with `server`, the `server/` crate of a split project when
/// `server/Cargo.toml` is a package (the dedicated server, ADR-2440); otherwise
/// [`package_crate_dir`].
#[must_use]
pub fn build_crate_dir(project_dir: &Path, server: bool) -> PathBuf {
    let server_dir = project_dir.join("server");
    let split_server = server
        && std::fs::read_to_string(server_dir.join("Cargo.toml"))
            .ok()
            .and_then(|text| toml::from_str::<toml::Value>(&text).ok())
            .is_some_and(|doc| doc.get("package").is_some());
    if split_server {
        server_dir
    } else {
        package_crate_dir(project_dir)
    }
}

/// The codec report of the project's package build for `target` with `profile`'s features, using
/// the engine tables in `engine`. `server` is a dedicated-server package ([`build_crate_dir`]).
///
/// # Errors
///
/// A manifest of the project cannot be read or does not parse, or a target table's cfg cannot be
/// answered for `target` ([`PackageTarget::applies`]).
pub fn project_report(
    project_dir: &Path,
    profile: &ProfileFeatures,
    target: &PackageTarget,
    server: bool,
    engine: &EngineFeatures,
) -> Result<CodecReport> {
    let (regia, dylib) = project_requests(project_dir, profile, target, server)?;
    Ok(engine.resolve(&regia, dylib.as_ref()))
}

/// The requests the project's package build makes of `regia` and of `regia_dylib` (`None` when no
/// crate of the build depends on the dylib), starting at [`build_crate_dir`]. Path dependencies
/// inside the project are followed with the features their dependents enable; `workspace = true`
/// dependencies inherit their `[workspace.dependencies]` entry of the project root.
///
/// # Errors
///
/// As [`crate_requests`].
pub fn project_requests(
    project_dir: &Path,
    profile: &ProfileFeatures,
    target: &PackageTarget,
    server: bool,
) -> Result<(FeatureRequest, Option<FeatureRequest>)> {
    crate_requests(
        project_dir,
        &build_crate_dir(project_dir, server),
        profile,
        target,
    )
}

/// [`project_requests`] for a build of `crate_dir` (a crate inside `project_dir`, such as a template's
/// `server/` or `game/` crate). Path dependencies are followed while they stay inside `project_dir`.
///
/// # Errors
///
/// A manifest of the project (the root `Cargo.toml` too, when it exists) cannot be read or does not
/// parse, a `[workspace.dependencies]` entry is `optional` (Cargo refuses that), or a target table's
/// cfg cannot be answered for `target`.
pub fn crate_requests(
    project_dir: &Path,
    crate_dir: &Path,
    profile: &ProfileFeatures,
    target: &PackageTarget,
) -> Result<(FeatureRequest, Option<FeatureRequest>)> {
    let root_manifest = project_dir.join("Cargo.toml");
    let workspace_deps = if root_manifest.exists() {
        let text = std::fs::read_to_string(&root_manifest)
            .with_context(|| format!("reading {}", root_manifest.display()))?;
        parse(&text, &root_manifest.display().to_string())?
            .get("workspace")
            .and_then(|w| w.get("dependencies"))
            .and_then(toml::Value::as_table)
            .cloned()
            .unwrap_or_default()
    } else {
        toml::map::Map::new()
    };
    if let Some((name, _)) = workspace_deps
        .iter()
        .find(|(_, dep)| dep.get("optional").and_then(toml::Value::as_bool) == Some(true))
    {
        bail!("[workspace.dependencies] {name} is optional, and workspace dependencies cannot be optional");
    }
    let project_root = normalize(project_dir);
    let start = normalize(crate_dir);
    let mut crates: BTreeMap<PathBuf, FeatureRequest> = BTreeMap::new();
    crates.insert(
        start.clone(),
        FeatureRequest {
            default_features: !profile.no_default_features,
            features: profile.features.iter().cloned().collect(),
        },
    );
    let mut regia = FeatureRequest::default();
    let mut dylib: Option<FeatureRequest> = None;
    let mut parsed: BTreeMap<PathBuf, toml::Value> = BTreeMap::new();
    // Fixed point: each pass expands every known crate with its current request; a pass that adds
    // a crate or widens a request runs again. Requests only grow, so this ends.
    loop {
        let mut changed = false;
        let snapshot: Vec<(PathBuf, FeatureRequest)> =
            crates.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        for (dir, request) in snapshot {
            if !parsed.contains_key(&dir) {
                let path = dir.join("Cargo.toml");
                let text =
                    std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
                parsed.insert(dir.clone(), parse(&text, &path.display().to_string())?);
            }
            let Some(doc) = parsed.get(&dir) else { continue };
            let table = feature_table(doc);
            let closure = expand(&table, &request);
            for (name, dep) in dependencies(doc, target)? {
                let inherited = dep
                    .get("workspace")
                    .and_then(toml::Value::as_bool)
                    .unwrap_or(false)
                    .then(|| workspace_deps.get(&name))
                    .flatten();
                // `optional` stays on the member's entry; `package` and `path` come from the workspace
                // entry (a `path` there is relative to the workspace root).
                let optional = dep
                    .get("optional")
                    .and_then(toml::Value::as_bool)
                    .unwrap_or(false);
                if optional && !closure.activated.contains(name.as_str()) {
                    continue;
                }
                let package = dep
                    .get("package")
                    .or_else(|| inherited.and_then(|w| w.get("package")))
                    .and_then(toml::Value::as_str)
                    .unwrap_or(&name)
                    .to_owned();
                let path = match (dep.get("path"), inherited.and_then(|w| w.get("path"))) {
                    (Some(own), _) => own.as_str().map(|p| dir.join(p)),
                    (None, Some(ws)) => ws.as_str().map(|p| project_root.join(p)),
                    (None, None) => None,
                };
                let mut asked = declared_request(&dep, inherited);
                if let Some(extra) = closure.request_of(&name, true) {
                    asked.merge(&extra);
                }
                if package == REGIA {
                    changed |= regia.merge(&asked);
                } else if package == DYLIB {
                    match dylib.as_mut() {
                        Some(d) => changed |= d.merge(&asked),
                        None => {
                            dylib = Some(asked);
                            changed = true;
                        }
                    }
                } else if let Some(path) = path {
                    let path = normalize(&path);
                    if path.starts_with(&project_root) {
                        match crates.get_mut(&path) {
                            Some(existing) => changed |= existing.merge(&asked),
                            None => {
                                crates.insert(path, asked);
                                changed = true;
                            }
                        }
                    }
                }
            }
        }
        if !changed {
            break;
        }
    }
    Ok((regia, dylib))
}

/// A dependency entry's own request (`default-features`, `features`), merged with `ws`, the
/// project's `[workspace.dependencies]` entry it inherits (`workspace = true`).
fn declared_request(dep: &toml::Value, ws: Option<&toml::Value>) -> FeatureRequest {
    let own_default = dep
        .get("default-features")
        .or_else(|| dep.get("default_features"))
        .and_then(toml::Value::as_bool);
    let ws_default = ws
        .and_then(|w| w.get("default-features").or_else(|| w.get("default_features")))
        .and_then(toml::Value::as_bool);
    let mut features: BTreeSet<String> = string_list(dep.get("features"));
    if let Some(w) = ws {
        features.extend(string_list(w.get("features")));
    }
    FeatureRequest {
        default_features: own_default.or(ws_default).unwrap_or(true),
        features,
    }
}

fn string_list(value: Option<&toml::Value>) -> BTreeSet<String> {
    value
        .and_then(toml::Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(toml::Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Every `[dependencies]` entry of a manifest and every `[target.<cfg>.dependencies]` entry whose
/// cfg applies to `target`, by key. A plain version string (`foo = "1"`) has no features and becomes
/// an empty table.
fn dependencies(doc: &toml::Value, target: &PackageTarget) -> Result<Vec<(String, toml::Value)>> {
    let mut tables: Vec<&toml::Value> = doc.get("dependencies").into_iter().collect();
    if let Some(targets) = doc.get("target").and_then(toml::Value::as_table) {
        for (key, table) in targets {
            if let Some(deps) = table.get("dependencies")
                && target.applies(key)?
            {
                tables.push(deps);
            }
        }
    }
    Ok(tables
        .into_iter()
        .filter_map(toml::Value::as_table)
        .flat_map(|t| t.iter())
        .map(|(k, v)| {
            let v = if v.is_table() {
                v.clone()
            } else {
                toml::Value::Table(toml::map::Map::new())
            };
            (k.clone(), v)
        })
        .collect())
}

fn parse(text: &str, what: &str) -> Result<toml::Value> {
    toml::from_str(text).with_context(|| format!("invalid manifest {what}"))
}

fn feature_table(doc: &toml::Value) -> FeatureTable {
    string_table(doc.get("features"))
}

/// A TOML table of string lists (a `[features]` table) as a [`FeatureTable`].
fn string_table(value: Option<&toml::Value>) -> FeatureTable {
    value
        .and_then(toml::Value::as_table)
        .map(|t| {
            t.iter()
                .map(|(k, v)| (k.clone(), string_list(Some(v)).into_iter().collect()))
                .collect()
        })
        .unwrap_or_default()
}

/// Lexical normalization (no symlink resolution): drops `.` and folds `..`.
fn normalize(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut out = PathBuf::new();
    for part in absolute.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// One crate's enabled features and what they ask of its dependencies.
#[derive(Debug, Default)]
struct Closure {
    /// The crate's enabled features.
    features: BTreeSet<String>,
    /// Optional dependencies switched on (`dep:x`, a strong `x/f`, or a feature named `x`).
    activated: BTreeSet<String>,
    /// Features asked of each dependency (`x/f` and, when `x` is active, `x?/f`).
    deps: BTreeMap<String, FeatureRequest>,
    /// Every weak `x?/f` entry: feature `f` of `x` once `x` is part of the build.
    weak: BTreeMap<String, BTreeSet<String>>,
}

impl Closure {
    /// What this crate asks of dependency `dep`: its strong `dep/f` features, and its weak `dep?/f`
    /// ones when `dep` is part of the build (`required`, or an optional dependency switched on).
    fn request_of(&self, dep: &str, required: bool) -> Option<FeatureRequest> {
        let mut out = self.deps.get(dep).cloned();
        if required && let Some(weak) = self.weak.get(dep) {
            out.get_or_insert_with(FeatureRequest::default)
                .features
                .extend(weak.iter().cloned());
        }
        out
    }
}

/// Expands `request` over `table` the way Cargo does: `default` when defaults are on, each named
/// feature and everything it lists. A requested `x/f` that is not a feature of this crate asks
/// feature `f` of dependency `x` (the command-line `--features regia/media-codecs` form).
fn expand(table: &FeatureTable, request: &FeatureRequest) -> Closure {
    let mut closure = Closure::default();
    let mut weak: Vec<(String, String)> = Vec::new();
    let mut stack: Vec<String> = request.features.iter().cloned().collect();
    if request.default_features && table.contains_key("default") {
        stack.push("default".to_owned());
    }
    while let Some(entry) = stack.pop() {
        if let Some(dep) = entry.strip_prefix("dep:") {
            closure.activated.insert(dep.to_owned());
        } else if let Some((dep, feature)) = entry.split_once('/') {
            if let Some(dep) = dep.strip_suffix('?') {
                weak.push((dep.to_owned(), feature.to_owned()));
            } else {
                closure.activated.insert(dep.to_owned());
                closure
                    .deps
                    .entry(dep.to_owned())
                    .or_default()
                    .features
                    .insert(feature.to_owned());
            }
        } else if closure.features.insert(entry.clone()) {
            match table.get(&entry) {
                Some(listed) => stack.extend(listed.iter().cloned()),
                // A name that is not a feature is an optional dependency's implicit feature.
                None => {
                    closure.activated.insert(entry);
                }
            }
        }
    }
    for (dep, feature) in weak {
        if closure.activated.contains(&dep) {
            closure
                .deps
                .entry(dep.clone())
                .or_default()
                .features
                .insert(feature.clone());
        }
        closure.weak.entry(dep).or_default().insert(feature);
    }
    // The requests in `deps` carry `default_features: false`: they hold only what this crate's
    // features ask for. A project crate's own dependency entry adds its defaults
    // (`declared_request`); inside the engine, `regia_media`'s `default` is empty, so leaving it
    // out cannot hide a codec (`default_package_has_codecs_off` checks that list).
    closure
}

#[cfg(test)]
mod tests {
    use super::*;

    fn engine() -> EngineFeatures {
        EngineFeatures::built_in().expect("the built-in tables parse")
    }

    /// The five `regia package` platforms.
    const PLATFORMS: [&str; 5] = ["linux", "windows", "android", "macos", "ios"];

    fn target(platform: &str) -> PackageTarget {
        PackageTarget::of_platform(platform).expect("a package platform")
    }

    fn linux() -> PackageTarget {
        target("linux")
    }

    /// The whole feature tables of the engine checkout this crate sits in (tests may read outside the
    /// crate; the compiled tool reads only its crate copy).
    fn real_engine() -> EngineFeatures {
        let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let read = |name: &str| {
            std::fs::read_to_string(crates.join(name).join("Cargo.toml")).expect("an engine manifest")
        };
        EngineFeatures::from_manifests(&read(REGIA), &read(MEDIA), &read(DYLIB))
            .expect("the engine manifests parse")
    }

    /// The crate copy in the asset's own layout, for the drift message.
    fn render(engine: &EngineFeatures) -> String {
        let mut out = String::new();
        for (name, table) in [
            (REGIA, &engine.regia),
            (DYLIB, &engine.dylib),
            (MEDIA, &engine.media),
        ] {
            out.push_str(&format!("\n[{name}]\n"));
            for (feature, entries) in table {
                let list: Vec<String> = entries.iter().map(|e| format!("{e:?}")).collect();
                out.push_str(&format!("{feature:?} = [{}]\n", list.join(", ")));
            }
        }
        out
    }

    /// ADR-1485 / ADR-11474: the compiled-in codec path equals the one computed from the engine's
    /// manifests, and resolving over the codec path answers as the whole tables do, for every single
    /// feature of `regia` and `regia_dylib` and for their defaults.
    #[test]
    fn the_built_in_tables_match_the_engine_manifests() {
        let real = real_engine();
        let path = real.codec_path();
        assert_eq!(
            engine(),
            path,
            "crates/regia_cli/assets/engine-codec-features.toml is stale; its tables should read:\n{}",
            render(&path)
        );
        let same = |regia: &FeatureRequest, dylib: Option<&FeatureRequest>, what: &str| {
            let (whole, cut) = (real.resolve(regia, dylib), path.resolve(regia, dylib));
            assert_eq!(
                (whole.media_codecs, &whole.codec_features),
                (cut.media_codecs, &cut.codec_features),
                "{what}"
            );
        };
        same(&FeatureRequest::with_defaults(&[]), None, "regia defaults");
        same(
            &FeatureRequest::without_defaults(&[]),
            Some(&FeatureRequest::with_defaults(&[])),
            "regia_dylib defaults",
        );
        for name in real.regia.keys() {
            same(
                &FeatureRequest::without_defaults(&[name.as_str()]),
                None,
                name.as_str(),
            );
        }
        for name in real.dylib.keys() {
            same(
                &FeatureRequest::without_defaults(&[]),
                Some(&FeatureRequest::without_defaults(&[name.as_str()])),
                name.as_str(),
            );
        }
        // The codec path is not empty: the opt-in and `media` are on it.
        for feature in ["media", OPT_IN_FEATURE, OPT_IN_ASM_FEATURE] {
            assert!(path.regia.contains_key(feature), "{feature}");
            assert!(path.dylib.contains_key(feature), "{feature}");
        }
    }

    /// Writes `files` (relative path, text) under a fresh temp project and returns its root.
    fn project(tag: &str, files: &[(&str, &str)]) -> PathBuf {
        let root = regia_test_utils::unique_temp_dir(tag);
        for (rel, text) in files {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
            std::fs::write(&path, text).expect("write");
        }
        root
    }

    /// The `regia new` template `id`, written with `engine` as the engine checkout path.
    fn template_project(id: &str, engine_dir: &str) -> PathBuf {
        let files = regia_templates::template_files(id).expect("a template");
        let root = regia_test_utils::unique_temp_dir(&format!("codecs_tpl_{id}"));
        for (rel, text) in files {
            let rel = rel.replace("{{crate_name}}", "demo");
            let text = text
                .replace("{{engine_line}}", "0.0")
                .replace("{{engine}}", engine_dir)
                .replace("{{crate_name}}", "demo")
                .replace("{{name}}", "demo")
                .replace("{{id}}", "demo");
            let path = root.join(&rel);
            std::fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
            std::fs::write(&path, text).expect("write");
        }
        root
    }

    fn assert_off(report: &CodecReport, what: &str) {
        assert!(!report.media_codecs, "{what}: media_codecs on: {report:?}");
        assert!(
            report.codec_features.is_empty(),
            "{what}: codec features linked: {report:?}"
        );
        assert!(
            !report
                .regia_features
                .iter()
                .any(|f| f == OPT_IN_FEATURE || f == OPT_IN_ASM_FEATURE),
            "{what}: the opt-in is on: {report:?}"
        );
    }

    /// FI-31 / O-CODEC: every default package feature set leaves the codecs out. Covers the engine's
    /// own `regia` defaults, the `regia_dylib` defaults (hot-reload builds), the documented shipping
    /// recipe (`default-features = false, features = ["ui"]`), every `regia new` template's package
    /// build (built-in `shipping` profile: no profile features), and the dedicated-server build.
    #[test]
    fn default_package_has_codecs_off() {
        let engine = engine();
        // The engine's default feature lists (whole manifests) name neither the opt-in nor `media`.
        let real = real_engine();
        for (krate, table) in [
            ("regia", &real.regia),
            ("regia_media", &real.media),
            ("regia_dylib", &real.dylib),
        ] {
            let defaults = table.get("default").cloned().unwrap_or_default();
            assert!(
                !defaults.is_empty() || krate == "regia_media",
                "{krate} has a default list"
            );
            assert!(
                !defaults
                    .iter()
                    .any(|f| f.contains("media") || CODEC_FEATURES.contains(&f.as_str()) || f == "video"),
                "{krate} default = {defaults:?}"
            );
        }
        assert_off(&engine.regia_defaults(), "regia defaults");
        assert_off(
            &engine.resolve(
                &FeatureRequest::without_defaults(&[]),
                Some(&FeatureRequest::with_defaults(&[])),
            ),
            "regia_dylib defaults",
        );
        assert_off(
            &engine.resolve(&FeatureRequest::without_defaults(&["ui"]), None),
            "shipping recipe",
        );
        assert_off(
            &engine.resolve(&FeatureRequest::without_defaults(&["server"]), None),
            "server",
        );
        // `media` alone (playback of the raw reference codecs) still links no codec library.
        assert_off(
            &engine.resolve(&FeatureRequest::with_defaults(&["media"]), None),
            "media without codecs",
        );
        for id in regia_templates::TEMPLATE_IDS {
            let root = template_project(id, "/engine");
            // `regia package`'s crate (the root package or `launcher/`, or `server/` for a server
            // package), when the template has one, for every platform.
            for server in [false, true] {
                if !build_crate_dir(&root, server).join("Cargo.toml").is_file() {
                    continue;
                }
                for platform in PLATFORMS {
                    let report = project_report(
                        &root,
                        &ProfileFeatures::default(),
                        &target(platform),
                        server,
                        &engine,
                    )
                    .expect("template report");
                    assert_off(
                        &report,
                        &format!("template {id} package (server {server}) for {platform}"),
                    );
                }
            }
            // Every crate of the template built on its defaults (`net_game`'s `client` and `server`
            // too), and the editor's hot-reload build (`--features hot-reload`) of a crate that has it.
            let mut crates = 0;
            for dir in std::iter::once(root.clone()).chain(
                std::fs::read_dir(&root)
                    .expect("template dir")
                    .filter_map(|e| e.ok().map(|e| e.path()))
                    .filter(|p| p.is_dir()),
            ) {
                let Ok(text) = std::fs::read_to_string(dir.join("Cargo.toml")) else {
                    continue;
                };
                let doc: toml::Value = toml::from_str(&text).expect("template manifest");
                if doc.get("package").is_none() {
                    continue;
                }
                crates += 1;
                let what = format!("template {id} crate {}", dir.display());
                let (regia, dylib) =
                    crate_requests(&root, &dir, &ProfileFeatures::default(), &linux()).expect("requests");
                assert_off(&engine.resolve(&regia, dylib.as_ref()), &what);
                if feature_table(&doc).contains_key("hot-reload") {
                    let hot = ProfileFeatures {
                        no_default_features: false,
                        features: vec!["hot-reload".into()],
                    };
                    let (regia, dylib) = crate_requests(&root, &dir, &hot, &linux()).expect("hot requests");
                    assert!(dylib.is_some(), "{what}: hot-reload links regia_dylib");
                    assert_off(
                        &engine.resolve(&regia, dylib.as_ref()),
                        &format!("{what} hot-reload"),
                    );
                }
            }
            assert!(crates > 0, "template {id} has no crate");
            let _ = std::fs::remove_dir_all(&root);
        }
        // The report states the default and names the opt-in flag.
        let json = engine.regia_defaults().to_json();
        assert_eq!(json["default"], "off");
        assert_eq!(json["opt_in"], "media-codecs");
        assert_eq!(json["opt_in_asm"], "media-codecs-asm");
        assert_eq!(json["media_codecs"], false);
        assert_eq!(json["codec_features"], serde_json::json!([]));
        let line = engine.regia_defaults().summary_line();
        assert!(line.starts_with("codecs: none (default off;"), "{line}");
        assert!(line.contains("`media-codecs`"), "{line}");
    }

    /// FI-31: the opt-in exists and turns the codecs on, whichever way a game asks for it.
    #[test]
    fn opt_in_enables_codecs() {
        let engine = engine();
        let all = ["av1", "opus", "vorbis"];
        // The engine table: `media-codecs` reaches `regia_media/video`, which lists the three decoders.
        assert!(
            engine
                .regia
                .get(OPT_IN_FEATURE)
                .is_some_and(|e| e.iter().any(|f| f == "regia_media/video"))
        );
        let on = engine.resolve(&FeatureRequest::with_defaults(&[OPT_IN_FEATURE]), None);
        assert!(on.media_codecs, "{on:?}");
        assert_eq!(on.codec_features, all);
        assert!(
            on.regia_features.iter().any(|f| f == "media"),
            "media-codecs implies media: {on:?}"
        );
        // A shipping recipe plus the opt-in.
        let ship = engine.resolve(&FeatureRequest::without_defaults(&["ui", OPT_IN_FEATURE]), None);
        assert!(ship.media_codecs && ship.codec_features == all, "{ship:?}");
        // The assembly opt-in adds `av1-nasm`.
        let asm = engine.resolve(&FeatureRequest::without_defaults(&[OPT_IN_ASM_FEATURE]), None);
        assert!(asm.media_codecs, "{asm:?}");
        assert_eq!(asm.codec_features, ["av1", "av1-nasm", "opus", "vorbis"]);
        // Through the hot-reload dylib's forwarded feature.
        let dylib = engine.resolve(
            &FeatureRequest::without_defaults(&[]),
            Some(&FeatureRequest::without_defaults(&[OPT_IN_FEATURE])),
        );
        assert!(dylib.media_codecs, "{dylib:?}");
        // The JSON and the dry-run line say so.
        assert_eq!(on.to_json()["media_codecs"], true);
        assert_eq!(on.to_json()["codec_features"], serde_json::json!(all));
        assert_eq!(
            on.to_json()["default"],
            "off",
            "the default stays off even when a build opts in"
        );
        assert!(
            on.summary_line()
                .starts_with("codecs: av1, opus, vorbis (default off;"),
            "{}",
            on.summary_line()
        );

        // Project manifests: the game crate's own `regia` features ...
        let root = project(
            "codecs_opt_in_dep",
            &[(
                "Cargo.toml",
                "[package]\nname = \"g\"\n\n[dependencies]\nregia = { path = \"/e/crates/regia\", default-features = false, features = [\"ui\", \"media-codecs\"] }\n",
            )],
        );
        let report =
            project_report(&root, &ProfileFeatures::default(), &linux(), false, &engine).expect("report");
        assert!(report.media_codecs, "{report:?}");
        // ... a named profile's `features = ["video"]` through a game feature, in a launcher/game workspace ...
        let ws = project(
            "codecs_opt_in_profile",
            &[
                ("Cargo.toml", "[workspace]\nmembers = [\"game\", \"launcher\"]\n"),
                (
                    "launcher/Cargo.toml",
                    "[package]\nname = \"l\"\n\n[features]\nvideo = [\"g/video\"]\n\n[dependencies]\nregia = { path = \"/e/crates/regia\" }\ng = { path = \"../game\" }\n",
                ),
                (
                    "game/Cargo.toml",
                    "[package]\nname = \"g\"\n\n[features]\nvideo = [\"regia/media-codecs\"]\n\n[dependencies]\nregia = { path = \"/e/crates/regia\" }\n",
                ),
            ],
        );
        let plain =
            project_report(&ws, &ProfileFeatures::default(), &linux(), false, &engine).expect("plain");
        assert_off(&plain, "workspace without the profile feature");
        let profile = ProfileFeatures::from_cargo_args(&["--features".into(), "video".into()]);
        let video = project_report(&ws, &profile, &linux(), false, &engine).expect("video");
        assert!(video.media_codecs, "{video:?}");
        // ... or `regia/media-codecs` on the profile directly, with `--no-default-features`.
        let direct = ProfileFeatures::from_cargo_args(&[
            "--no-default-features".into(),
            "--features=regia/media-codecs".into(),
        ]);
        assert!(direct.no_default_features);
        let report = project_report(&ws, &direct, &linux(), false, &engine).expect("direct");
        assert!(report.media_codecs, "{report:?}");
        // A `[workspace.dependencies]` entry that opts in reaches `workspace = true` members.
        let inherited = project(
            "codecs_opt_in_workspace_dep",
            &[
                (
                    "Cargo.toml",
                    "[workspace]\nmembers = [\"launcher\"]\n\n[workspace.dependencies]\nregia = { path = \"/e/crates/regia\", features = [\"media-codecs\"] }\n",
                ),
                (
                    "launcher/Cargo.toml",
                    "[package]\nname = \"l\"\n\n[dependencies]\nregia = { workspace = true }\n",
                ),
            ],
        );
        let report = project_report(&inherited, &ProfileFeatures::default(), &linux(), false, &engine)
            .expect("inherited");
        assert!(report.media_codecs, "{report:?}");
        for dir in [root, ws, inherited] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// An optional dependency that nothing activates does not count; `x?/f` counts only when `x` is on.
    #[test]
    fn optional_and_weak_entries_follow_activation() {
        let engine = engine();
        let root = project(
            "codecs_optional",
            &[(
                "Cargo.toml",
                "[package]\nname = \"g\"\n\n[features]\nweak = [\"regia_dylib?/media-codecs\"]\nhot = [\"dep:regia_dylib\"]\n\n\
                 [dependencies]\nregia = { path = \"/e/crates/regia\", default-features = false, features = [\"ui\"] }\n\
                 regia_dylib = { path = \"/e/crates/regia_dylib\", optional = true, default-features = false }\n",
            )],
        );
        let weak_only = ProfileFeatures::from_cargo_args(&["--features".into(), "weak".into()]);
        assert_off(
            &project_report(&root, &weak_only, &linux(), false, &engine).expect("weak"),
            "weak without the dylib",
        );
        let both = ProfileFeatures::from_cargo_args(&["--features".into(), "weak,hot".into()]);
        assert!(
            project_report(&root, &both, &linux(), false, &engine)
                .expect("both")
                .media_codecs
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// A missing project manifest is an error, never a silent "off".
    #[test]
    fn a_missing_manifest_is_an_error() {
        let root = regia_test_utils::unique_temp_dir("codecs_missing");
        assert!(project_report(&root, &ProfileFeatures::default(), &linux(), false, &engine()).is_err());
        let _ = std::fs::remove_dir_all(root);
    }
    /// An invalid root manifest is an error even when the launcher's manifest parses: its
    /// `[workspace.dependencies]` can change what the launcher asks for.
    #[test]
    fn an_invalid_root_manifest_is_an_error() {
        let root = project(
            "codecs_bad_root",
            &[
                ("Cargo.toml", "[workspace\nmembers = [\"launcher\"]\n"),
                (
                    "launcher/Cargo.toml",
                    "[package]\nname = \"l\"\n\n[dependencies]\nregia = { workspace = true }\n",
                ),
            ],
        );
        let err = project_report(&root, &ProfileFeatures::default(), &linux(), false, &engine())
            .expect_err("an invalid root manifest");
        assert!(format!("{err:#}").contains("Cargo.toml"), "{err:#}");
        let _ = std::fs::remove_dir_all(root);
    }

    /// A server package reads the split project's `server/` crate, a client package the launcher; a
    /// project without a `server/` package reads its package crate for both.
    #[test]
    fn a_server_package_reads_the_server_crate() {
        let engine = engine();
        let split = project(
            "codecs_server_split",
            &[
                (
                    "Cargo.toml",
                    "[workspace]\nmembers = [\"launcher\", \"server\"]\n",
                ),
                (
                    "launcher/Cargo.toml",
                    "[package]\nname = \"l\"\n\n[dependencies]\nregia = { path = \"/e/crates/regia\" }\n",
                ),
                (
                    "server/Cargo.toml",
                    "[package]\nname = \"s\"\n\n[dependencies]\nregia = { path = \"/e/crates/regia\", features = [\"media-codecs\"] }\n",
                ),
            ],
        );
        assert_eq!(build_crate_dir(&split, true), split.join("server"));
        assert_eq!(build_crate_dir(&split, false), split.join("launcher"));
        let client =
            project_report(&split, &ProfileFeatures::default(), &linux(), false, &engine).expect("client");
        assert_off(&client, "the launcher");
        let server =
            project_report(&split, &ProfileFeatures::default(), &linux(), true, &engine).expect("server");
        assert!(server.media_codecs, "{server:?}");

        let single = project(
            "codecs_server_single",
            &[
                (
                    "Cargo.toml",
                    "[package]\nname = \"g\"\n\n[dependencies]\nregia = { path = \"/e/crates/regia\" }\n",
                ),
                // A `server/` directory whose manifest is not a package is not the server crate.
                ("server/Cargo.toml", "[workspace]\n"),
            ],
        );
        assert_eq!(build_crate_dir(&single, true), single.clone());
        let report = project_report(&single, &ProfileFeatures::default(), &linux(), true, &engine)
            .expect("single-crate server");
        assert_off(&report, "a single-crate server");
        for dir in [split, single] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// `workspace = true` inherits the workspace entry's `path` (relative to the workspace root) and
    /// `package`; a workspace entry cannot be `optional`.
    #[test]
    fn workspace_dependencies_inherit_path_and_package() {
        let engine = engine();
        let ws = project(
            "codecs_workspace_path",
            &[
                (
                    "Cargo.toml",
                    "[workspace]\nmembers = [\"launcher\", \"game\"]\n\n[workspace.dependencies]\n\
                     game = { path = \"game\" }\nengine = { package = \"regia\", path = \"/e/crates/regia\" }\n",
                ),
                (
                    "launcher/Cargo.toml",
                    "[package]\nname = \"l\"\n\n[features]\nvideo = [\"game/video\"]\ncodecs = [\"engine/media-codecs\"]\n\n\
                     [dependencies]\ngame = { workspace = true }\nengine = { workspace = true }\n",
                ),
                (
                    "game/Cargo.toml",
                    "[package]\nname = \"g\"\n\n[features]\nvideo = [\"regia/media-codecs\"]\n\n\
                     [dependencies]\nregia = { path = \"/e/crates/regia\" }\n",
                ),
            ],
        );
        assert_off(
            &project_report(&ws, &ProfileFeatures::default(), &linux(), false, &engine).expect("plain"),
            "the workspace on its defaults",
        );
        for feature in ["video", "codecs"] {
            let profile = ProfileFeatures::from_cargo_args(&["--features".into(), feature.into()]);
            let report = project_report(&ws, &profile, &linux(), false, &engine).expect(feature);
            assert!(report.media_codecs, "--features {feature}: {report:?}");
        }
        let optional = project(
            "codecs_workspace_optional",
            &[
                (
                    "Cargo.toml",
                    "[workspace]\nmembers = [\"launcher\"]\n\n[workspace.dependencies]\n\
                     regia = { path = \"/e/crates/regia\", optional = true, features = [\"media-codecs\"] }\n",
                ),
                (
                    "launcher/Cargo.toml",
                    "[package]\nname = \"l\"\n\n[dependencies]\nregia = { workspace = true }\n",
                ),
            ],
        );
        let err = project_report(&optional, &ProfileFeatures::default(), &linux(), false, &engine)
            .expect_err("an optional workspace dependency");
        assert!(format!("{err:#}").contains("optional"), "{err:#}");
        for dir in [ws, optional] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// A weak `x?/f` applies when `x` is a required dependency, in a game crate and in the dylib's
    /// table.
    #[test]
    fn weak_entries_apply_to_required_dependencies() {
        let engine = engine();
        let root = project(
            "codecs_weak_required",
            &[(
                "Cargo.toml",
                "[package]\nname = \"g\"\n\n[features]\nvideo = [\"regia?/media-codecs\"]\n\n\
                 [dependencies]\nregia = { path = \"/e/crates/regia\" }\n",
            )],
        );
        let profile = ProfileFeatures::from_cargo_args(&["--features".into(), "video".into()]);
        let report = project_report(&root, &profile, &linux(), false, &engine).expect("weak");
        assert!(report.media_codecs, "{report:?}");
        let _ = std::fs::remove_dir_all(root);

        let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let read = |name: &str| {
            std::fs::read_to_string(crates.join(name).join("Cargo.toml")).expect("an engine manifest")
        };
        let dylib = read(DYLIB).replace(
            "media-codecs = [\"regia/media-codecs\"]",
            "media-codecs = [\"regia?/media-codecs\"]",
        );
        assert!(
            dylib.contains("regia?/media-codecs"),
            "the dylib table changed shape"
        );
        let weak = EngineFeatures::from_manifests(&read(REGIA), &read(MEDIA), &dylib).expect("tables");
        let report = weak.resolve(
            &FeatureRequest::without_defaults(&[]),
            Some(&FeatureRequest::without_defaults(&[OPT_IN_FEATURE])),
        );
        assert!(report.media_codecs, "{report:?}");
        assert!(
            weak.codec_path().dylib.contains_key(OPT_IN_FEATURE),
            "the dylib's weak opt-in is on the codec path"
        );
    }

    /// A `[target.<cfg>.dependencies]` table counts only for the platforms it applies to; a cfg the
    /// report cannot answer is an error, never a guess.
    #[test]
    fn target_tables_follow_the_package_platform() {
        let engine = engine();
        let with_target = |tag: &str, key: &str| {
            project(
                tag,
                &[(
                    "Cargo.toml",
                    &format!(
                        "[package]\nname = \"g\"\n\n[dependencies]\nregia = {{ path = \"/e/crates/regia\" }}\n\n\
                         [target.'{key}'.dependencies]\nregia = {{ path = \"/e/crates/regia\", features = [\"media-codecs\"] }}\n"
                    ),
                )],
            )
        };
        let on = |root: &Path, platform: &str| {
            project_report(
                root,
                &ProfileFeatures::default(),
                &target(platform),
                false,
                &engine,
            )
            .map(|r| r.media_codecs)
        };
        let cases: [(&str, [bool; 5]); 6] = [
            ("cfg(windows)", [false, true, false, false, false]),
            ("cfg(unix)", [true, false, true, true, true]),
            (
                "cfg(all(unix, not(target_os = \"android\")))",
                [true, false, false, true, true],
            ),
            (
                "cfg(any(target_os = \"macos\", target_os = \"ios\"))",
                [false, false, false, true, true],
            ),
            (
                "cfg(target_family = \"windows\")",
                [false, true, false, false, false],
            ),
            ("cfg(not(target_arch = \"wasm32\"))", [true; 5]),
        ];
        for (i, (key, expected)) in cases.iter().enumerate() {
            let root = with_target(&format!("codecs_target_{i}"), key);
            for (platform, want) in PLATFORMS.iter().zip(expected) {
                assert_eq!(on(&root, platform).expect(key), *want, "{key} on {platform}");
            }
            let _ = std::fs::remove_dir_all(root);
        }
        // A triple of another OS is skipped; one of the package's own OS is not known exactly.
        let triple = with_target("codecs_target_triple", "x86_64-pc-windows-msvc");
        assert!(!on(&triple, "linux").expect("another OS's triple"));
        assert!(on(&triple, "windows").is_err());
        let _ = std::fs::remove_dir_all(triple);
        // Cfgs the report cannot answer.
        for (i, (key, platform)) in [
            ("cfg(target_env = \"gnu\")", "linux"),
            ("cfg(target_arch = \"x86_64\")", "linux"),
            ("cfg(feature = \"video\")", "windows"),
            ("cfg(all(unix)", "linux"),
        ]
        .into_iter()
        .enumerate()
        {
            let root = with_target(&format!("codecs_target_err_{i}"), key);
            assert!(on(&root, platform).is_err(), "{key} on {platform}");
            let _ = std::fs::remove_dir_all(root);
        }
        // `target_arch` has one answer on a single-architecture platform.
        let arch = with_target("codecs_target_arch", "cfg(target_arch = \"aarch64\")");
        assert!(on(&arch, "android").expect("android arch"));
        assert!(!on(&arch, "windows").expect("windows arch"));
        let _ = std::fs::remove_dir_all(arch);
    }
}
