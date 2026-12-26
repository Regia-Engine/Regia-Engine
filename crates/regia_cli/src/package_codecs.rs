// SPDX-License-Identifier: MPL-2.0
//! Whether a package links the media codecs (FI-31, O-CODEC, ADR-11474).
//!
//! The AV1, Opus and Vorbis decoders sit behind the `regia` feature `media-codecs` (`regia_media`
//! feature `video`, ADR-1593 § 4, ADR-1869) and are **off by default** (O-CODEC, ADR-10625). This
//! module evaluates the package build's unified Cargo feature graph (`cargo tree` over normal,
//! non-proc-macro edges for the target triple(s)) when the project is a Cargo-resolvable workspace
//! or package on disk, so external path, git and registry dependencies and direct `regia_media`
//! dependencies unify identically to `cargo build` and agree with `video.codecs` on the built
//! binary. For synthetic manifest fixtures without source targets or with placeholder engine paths,
//! it evaluates the project manifests statically with Kleene three-valued logic for `cfg(..)`
//! target tables (`all`/`any` short-circuit when a deciding operand determines the table even
//! beside an unknown key such as `target_env` or `target_vendor`) and the compiled-in engine codec
//! tables (`assets/engine-codec-features.toml`, ADR-1485) that a test keeps equal to the engine
//! manifests. `regia package --json` reports the answer as `codecs`, and `regia package --dry-run`
//! prints it.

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

/// The public facade, the engine umbrella it re-exports, the crate that holds the codecs, and the
/// hot-reload dylib crate.
const REGIA: &str = "regia";
const INTERNAL: &str = "regia_internal";
const MEDIA: &str = "regia_media";
const DYLIB: &str = "regia_dylib";

/// The codec path of the engine's feature tables: `[regia]`, `[regia_dylib]`, `[regia_internal]`,
/// `[regia_media]`.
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

/// The feature tables of the engine crates on the codec path: the `regia` facade and `regia_dylib`
/// both forward to `regia_internal`, which reaches `regia_media`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineFeatures {
    /// `regia`'s `[features]`.
    pub regia: FeatureTable,
    /// `regia_internal`'s `[features]`.
    pub internal: FeatureTable,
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
            internal: string_table(doc.get(INTERNAL)),
            media: string_table(doc.get(MEDIA)),
            dylib: string_table(doc.get(DYLIB)),
        })
    }

    /// The tables from the four manifests' text.
    ///
    /// # Errors
    ///
    /// A manifest does not parse as TOML.
    pub fn from_manifests(regia: &str, internal: &str, media: &str, dylib: &str) -> Result<Self> {
        Ok(Self {
            regia: feature_table(&parse(regia, REGIA)?),
            internal: feature_table(&parse(internal, INTERNAL)?),
            media: feature_table(&parse(media, MEDIA)?),
            dylib: feature_table(&parse(dylib, DYLIB)?),
        })
    }

    /// Resolves what the given requests of `regia` and of `regia_dylib` enable. `regia_dylib` is
    /// `None` when no crate of the build depends on it.
    ///
    /// `regia_internal` counts as part of every build, so weak entries for it apply: the facade does
    /// not compile without `link-static` or `hot-reload`, and `regia_dylib` requires it.
    #[must_use]
    pub fn resolve(&self, regia: &FeatureRequest, dylib: Option<&FeatureRequest>) -> CodecReport {
        self.resolve_with_media(regia, dylib, None)
    }

    /// Resolves requests of `regia`, optional `regia_dylib`, and optional direct `regia_media`.
    #[must_use]
    fn resolve_with_media(
        &self,
        regia: &FeatureRequest,
        dylib: Option<&FeatureRequest>,
        direct_media: Option<&FeatureRequest>,
    ) -> CodecReport {
        let facade = expand(&self.regia, regia);
        let mut internal_request = facade.request_of(INTERNAL, true).unwrap_or_default();
        // The facade's own `hot-reload` links the dylib; a crate of the project can also name it.
        let mut dylib_request = dylib.cloned();
        if facade.activated.contains(DYLIB)
            && let Some(forwarded) = facade.request_of(DYLIB, true)
        {
            dylib_request
                .get_or_insert_with(FeatureRequest::default)
                .merge(&forwarded);
        }
        if let Some(request) = dylib_request
            && let Some(forwarded) = expand(&self.dylib, &request).request_of(INTERNAL, true)
        {
            internal_request.merge(&forwarded);
        }
        let internal = expand(&self.internal, &internal_request);
        let mut media_request = match internal.deps.get(MEDIA) {
            Some(request) if internal.activated.contains(MEDIA) => Some(request.clone()),
            _ => None,
        };
        if let Some(direct) = direct_media {
            match media_request.as_mut() {
                Some(existing) => {
                    existing.merge(direct);
                }
                None => media_request = Some(direct.clone()),
            }
        }
        let media_features = media_request
            .as_ref()
            .map(|request| expand(&self.media, request).features)
            .unwrap_or_default();
        let mut regia_features = facade.features;
        regia_features.extend(internal.features);
        CodecReport::new(regia_features, &media_features)
    }

    /// The codec path of these tables: the `regia`, `regia_dylib` and `regia_internal` features whose
    /// expansion reaches `regia_media` (a feature named in a kept list but not kept itself leads nowhere
    /// near it), and all of `regia_media`. [`EngineFeatures::resolve`] gives the same `media_codecs` and
    /// `codec_features` over the codec path as over the whole tables, for any request.
    #[must_use]
    pub fn codec_path(&self) -> Self {
        let internal_reaches_media = |request: &FeatureRequest| {
            let closure = expand(&self.internal, request);
            closure.activated.contains(MEDIA) || closure.deps.contains_key(MEDIA)
        };
        // The features of `table` (`regia` or `regia_dylib`) whose forwarded request reaches it.
        let forwarding = |table: &FeatureTable| -> FeatureTable {
            table
                .iter()
                .filter(|(name, _)| {
                    expand(table, &FeatureRequest::without_defaults(&[name.as_str()]))
                        .request_of(INTERNAL, true)
                        .is_some_and(|request| internal_reaches_media(&request))
                })
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        };
        let internal = self
            .internal
            .iter()
            .filter(|(name, _)| internal_reaches_media(&FeatureRequest::without_defaults(&[name.as_str()])))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        Self {
            regia: forwarding(&self.regia),
            internal,
            media: self.media.clone(),
            dylib: forwarding(&self.dylib),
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
    /// `all(..)` and `any(..)` follow Kleene strong three-valued logic: when another operand
    /// already decides the conjunction (`false`) or disjunction (`true`), an unsupported key such
    /// as `target_env` or `target_vendor` does not fail the table. Malformed cfg syntax always
    /// returns an error regardless of operand order.
    ///
    /// # Errors
    ///
    /// The key depends on a cfg this target cannot answer (`target_env`, `target_vendor`, an
    /// unknown name) with no decisive operand, depends on which of the platform's architectures
    /// the build uses (`target_arch` on Linux, when the answers differ), does not parse, or is a
    /// triple of this target's own OS (the report does not know the exact triple the build uses).
    pub fn applies(&self, key: &str) -> Result<bool> {
        CfgEval {
            os: self.os,
            family: self.family,
            arches: self.arches,
            env: None,
            vendor: None,
            exact_triple: None,
        }
        .applies(key)
    }

    /// Candidate Rust target triples represented by this platform target for Cargo unified
    /// feature resolution.
    fn candidate_triples(&self) -> Vec<String> {
        let mut out = Vec::new();
        for &arch in self.arches {
            match self.os {
                "linux" => out.push(format!("{arch}-unknown-linux-gnu")),
                "windows" => {
                    out.push(format!("{arch}-pc-windows-msvc"));
                    out.push(format!("{arch}-pc-windows-gnu"));
                }
                "android" => out.push(format!("{arch}-linux-android")),
                "macos" => out.push(format!("{arch}-apple-darwin")),
                "ios" => out.push(format!("{arch}-apple-ios")),
                _ => {}
            }
        }
        out
    }
}

/// Three-valued truth value for `cfg(..)` evaluation (Kleene strong three-valued logic, K3).
/// Syntax errors bypass this type via `Err` so short-circuiting never masks malformed cfg syntax.
#[derive(Debug, Clone, PartialEq, Eq)]
enum CfgValue {
    True,
    False,
    Unknown(String),
}

impl CfgValue {
    fn from_bool(value: bool) -> Self {
        if value { Self::True } else { Self::False }
    }
}

/// Evaluator over `cfg(..)` predicates and target triples, parameterized by optional exact-triple
/// fields (`env`, `vendor`, `exact_triple`).
#[derive(Debug, Clone, Copy)]
struct CfgEval<'a> {
    os: &'a str,
    family: &'a str,
    arches: &'a [&'a str],
    env: Option<&'a str>,
    vendor: Option<&'a str>,
    exact_triple: Option<&'a str>,
}

impl<'a> CfgEval<'a> {
    fn applies(&self, key: &str) -> Result<bool> {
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
                match value {
                    CfgValue::True => {
                        answers.insert(true);
                    }
                    CfgValue::False => {
                        answers.insert(false);
                    }
                    CfgValue::Unknown(reason) => {
                        bail!("[target.'{key}'] for the {} package: {reason}", self.os);
                    }
                }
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
        if let Some(exact) = self.exact_triple {
            return Ok(key == exact);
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
    fn predicate(&self, tokens: &[CfgToken], pos: &mut usize, arch: &str) -> Result<CfgValue> {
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
                    ("all", _) => {
                        let mut first_unknown: Option<String> = None;
                        for val in values {
                            match val {
                                CfgValue::False => return Ok(CfgValue::False),
                                CfgValue::Unknown(reason) if first_unknown.is_none() => {
                                    first_unknown = Some(reason);
                                }
                                CfgValue::True | CfgValue::Unknown(_) => {}
                            }
                        }
                        Ok(match first_unknown {
                            Some(reason) => CfgValue::Unknown(reason),
                            None => CfgValue::True,
                        })
                    }
                    ("any", _) => {
                        let mut first_unknown: Option<String> = None;
                        for val in values {
                            match val {
                                CfgValue::True => return Ok(CfgValue::True),
                                CfgValue::Unknown(reason) if first_unknown.is_none() => {
                                    first_unknown = Some(reason);
                                }
                                CfgValue::False | CfgValue::Unknown(_) => {}
                            }
                        }
                        Ok(match first_unknown {
                            Some(reason) => CfgValue::Unknown(reason),
                            None => CfgValue::False,
                        })
                    }
                    ("not", [one]) => Ok(match one {
                        CfgValue::True => CfgValue::False,
                        CfgValue::False => CfgValue::True,
                        CfgValue::Unknown(reason) => CfgValue::Unknown(reason.clone()),
                    }),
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
                    "target_os" => Ok(CfgValue::from_bool(self.os == value)),
                    "target_family" => Ok(CfgValue::from_bool(self.family == value)),
                    // Every package platform is 64-bit.
                    "target_pointer_width" => Ok(CfgValue::from_bool(value == "64")),
                    "target_arch" => Ok(CfgValue::from_bool(arch == value)),
                    "target_env" => match self.env {
                        Some(env) => Ok(CfgValue::from_bool(env == value)),
                        None => Ok(CfgValue::Unknown(
                            "`target_env` is not a cfg the codec report can answer".to_owned(),
                        )),
                    },
                    "target_vendor" => match self.vendor {
                        Some(vendor) => Ok(CfgValue::from_bool(vendor == value)),
                        None => Ok(CfgValue::Unknown(
                            "`target_vendor` is not a cfg the codec report can answer".to_owned(),
                        )),
                    },
                    _ => Ok(CfgValue::Unknown(format!(
                        "`{name}` is not a cfg the codec report can answer"
                    ))),
                }
            }
            _ => match name.as_str() {
                "unix" | "windows" => Ok(CfgValue::from_bool(self.family == name)),
                _ => Ok(CfgValue::Unknown(format!(
                    "`{name}` is not a cfg the codec report can answer"
                ))),
            },
        }
    }
}

/// Parsed fields of a Rust target triple (`<arch>-<vendor>-<os>[-<env>]` or Android shorthand).
struct ParsedTriple<'a> {
    arch: &'a str,
    vendor: &'a str,
    os: &'static str,
    family: &'static str,
    env: &'a str,
}

fn parse_triple(triple: &str) -> Result<ParsedTriple<'_>> {
    let os = triple_os(triple)
        .with_context(|| format!("target triple `{triple}` is not a supported package platform"))?;
    let family = if os == "windows" { "windows" } else { "unix" };
    let parts: Vec<&str> = triple.split('-').collect();
    let arch = parts
        .first()
        .copied()
        .filter(|p| !p.is_empty())
        .with_context(|| format!("invalid target triple `{triple}`"))?;
    let (vendor, env) = match os {
        "android" => ("unknown", ""),
        "macos" => ("apple", ""),
        "ios" => {
            let env = if parts.last().copied() == Some("sim") {
                "sim"
            } else {
                ""
            };
            ("apple", env)
        }
        "windows" => {
            let vendor = parts.get(1).copied().unwrap_or("pc");
            let env = parts.get(3).copied().unwrap_or("");
            (vendor, env)
        }
        _ => {
            let vendor = parts.get(1).copied().unwrap_or("unknown");
            let env = parts.get(3).copied().unwrap_or("");
            (vendor, env)
        }
    };
    Ok(ParsedTriple {
        arch,
        vendor,
        os,
        family,
        env,
    })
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
/// For a real Cargo project on disk (a built crate with Rust source targets and reachable engine
/// path dependencies), Cargo resolves the unified normal dependency graph (`cargo tree --edges
/// no-dev,no-build,no-proc-macro`) across external path, git and registry crates for each
/// candidate triple of `target` and verifies they agree. For synthetic manifest fixtures without
/// source targets or with placeholder engine paths, static manifest resolution with `engine` is
/// used instead.
///
/// # Errors
///
/// A manifest of the project cannot be read or does not parse, Cargo fails to resolve a real
/// project (for example an unavailable registry dependency), candidate triples disagree on the
/// linked codecs, or a target table's cfg cannot be answered for `target`
/// ([`PackageTarget::applies`]).
pub fn project_report(
    project_dir: &Path,
    profile: &ProfileFeatures,
    target: &PackageTarget,
    server: bool,
    engine: &EngineFeatures,
) -> Result<CodecReport> {
    let crate_dir = build_crate_dir(project_dir, server);
    let eval = CfgEval {
        os: target.os,
        family: target.family,
        arches: target.arches,
        env: None,
        vendor: None,
        exact_triple: None,
    };
    let triples = target.candidate_triples();
    resolve_project_report(project_dir, &crate_dir, profile, &eval, &triples, engine)
}

/// [`project_report`] for an exact Rust target triple (for example `x86_64-unknown-linux-gnu` or
/// `x86_64-pc-windows-msvc`), so `target_arch`, `target_env`, `target_vendor` and target-triple
/// dependency tables resolve to the exact triple the package build compiles.
///
/// # Errors
///
/// As [`project_report`], or when `triple` is not a supported package platform triple.
pub fn project_report_for_triple(
    project_dir: &Path,
    profile: &ProfileFeatures,
    triple: &str,
    server: bool,
    engine: &EngineFeatures,
) -> Result<CodecReport> {
    let parsed = parse_triple(triple)?;
    let arches = [parsed.arch];
    let eval = CfgEval {
        os: parsed.os,
        family: parsed.family,
        arches: &arches,
        env: Some(parsed.env),
        vendor: Some(parsed.vendor),
        exact_triple: Some(triple),
    };
    let crate_dir = build_crate_dir(project_dir, server);
    let triples = [triple.to_owned()];
    resolve_project_report(project_dir, &crate_dir, profile, &eval, &triples, engine)
}

fn resolve_project_report(
    project_dir: &Path,
    crate_dir: &Path,
    profile: &ProfileFeatures,
    eval: &CfgEval<'_>,
    triples: &[String],
    engine: &EngineFeatures,
) -> Result<CodecReport> {
    let (root_doc, workspace_deps) = load_root_workspace(project_dir)?;
    let crate_manifest = crate_dir.join("Cargo.toml");
    let crate_text = std::fs::read_to_string(&crate_manifest)
        .with_context(|| format!("reading {}", crate_manifest.display()))?;
    let crate_doc = parse(&crate_text, &crate_manifest.display().to_string())?;

    if !triples.is_empty()
        && is_cargo_resolvable(
            project_dir,
            crate_dir,
            root_doc.as_ref(),
            &crate_doc,
            &workspace_deps,
        )
    {
        return resolve_with_cargo_tree(project_dir, crate_dir, profile, triples, eval.os);
    }

    let (regia, dylib, media) =
        crate_requests_with_eval(project_dir, crate_dir, profile, eval, &workspace_deps)?;
    Ok(engine.resolve_with_media(&regia, dylib.as_ref(), media.as_ref()))
}

fn load_root_workspace(
    project_dir: &Path,
) -> Result<(Option<toml::Value>, toml::map::Map<String, toml::Value>)> {
    let root_manifest = project_dir.join("Cargo.toml");
    let root_doc = if root_manifest.exists() {
        let text = std::fs::read_to_string(&root_manifest)
            .with_context(|| format!("reading {}", root_manifest.display()))?;
        Some(parse(&text, &root_manifest.display().to_string())?)
    } else {
        None
    };
    let workspace_deps = root_doc
        .as_ref()
        .and_then(|d| d.get("workspace"))
        .and_then(|w| w.get("dependencies"))
        .and_then(toml::Value::as_table)
        .cloned()
        .unwrap_or_default();
    if let Some((name, _)) = workspace_deps
        .iter()
        .find(|(_, dep)| dep.get("optional").and_then(toml::Value::as_bool) == Some(true))
    {
        bail!("[workspace.dependencies] {name} is optional, and workspace dependencies cannot be optional");
    }
    Ok((root_doc, workspace_deps))
}

/// True when `crate_dir` has at least one Rust target file on disk (so Cargo can load the crate).
fn has_cargo_target(crate_dir: &Path, crate_doc: &toml::Value) -> bool {
    if crate_dir.join("src/lib.rs").is_file() || crate_dir.join("src/main.rs").is_file() {
        return true;
    }
    if let Some(lib) = crate_doc.get("lib").and_then(toml::Value::as_table) {
        let rel = lib
            .get("path")
            .and_then(toml::Value::as_str)
            .unwrap_or("src/lib.rs");
        if crate_dir.join(rel).is_file() {
            return true;
        }
    }
    if let Some(bins) = crate_doc.get("bin").and_then(toml::Value::as_array) {
        for bin in bins {
            if let Some(path) = bin.get("path").and_then(toml::Value::as_str) {
                if crate_dir.join(path).is_file() {
                    return true;
                }
            } else if let Some(name) = bin.get("name").and_then(toml::Value::as_str)
                && crate_dir.join("src/bin").join(format!("{name}.rs")).is_file()
            {
                return true;
            }
        }
    }
    if let Ok(entries) = std::fs::read_dir(crate_dir.join("src/bin")) {
        for entry in entries.flatten() {
            if entry.path().extension().and_then(|e| e.to_str()) == Some("rs") {
                return true;
            }
        }
    }
    false
}

/// True when the project is a real Cargo workspace/crate on disk rather than a synthetic manifest
/// fixture with placeholder engine paths or missing source targets.
fn is_cargo_resolvable(
    project_dir: &Path,
    crate_dir: &Path,
    root_doc: Option<&toml::Value>,
    crate_doc: &toml::Value,
    workspace_deps: &toml::map::Map<String, toml::Value>,
) -> bool {
    if !has_cargo_target(crate_dir, crate_doc) {
        return false;
    }
    let project_root = normalize(project_dir);
    if let Some(root) = root_doc {
        if let Some(patches) = root.get("patch").and_then(toml::Value::as_table) {
            for source_table in patches.values().filter_map(toml::Value::as_table) {
                for (name, dep) in source_table {
                    if let Some(rel) = dep.get("path").and_then(toml::Value::as_str) {
                        let pkg = dep.get("package").and_then(toml::Value::as_str).unwrap_or(name);
                        let p = normalize(&project_root.join(rel));
                        if is_engine_package(pkg) && !p.join("Cargo.toml").is_file() {
                            return false;
                        }
                        if !p.join("Cargo.toml").is_file()
                            && matches!(pkg, "egui" | "egui-wgpu" | "naga" | "wgpu-hal" | "winit")
                        {
                            return false;
                        }
                    }
                }
            }
        }
        for (name, dep) in workspace_deps {
            if let Some(rel) = dep.get("path").and_then(toml::Value::as_str) {
                let pkg = dep.get("package").and_then(toml::Value::as_str).unwrap_or(name);
                if is_engine_package(pkg) && !normalize(&project_root.join(rel)).join("Cargo.toml").is_file()
                {
                    return false;
                }
            }
        }
    }
    // Walk in-project manifests reachable from `crate_dir` and check whether any declared engine
    // path dependency points to a placeholder directory that does not exist on disk.
    let mut visited = BTreeSet::new();
    let mut queue = vec![normalize(crate_dir)];
    while let Some(dir) = queue.pop() {
        if !visited.insert(dir.clone()) {
            continue;
        }
        let doc_owned;
        let doc = if dir == normalize(crate_dir) {
            crate_doc
        } else {
            let Ok(text) = std::fs::read_to_string(dir.join("Cargo.toml")) else {
                continue;
            };
            let Ok(parsed) = parse(&text, &dir.display().to_string()) else {
                continue;
            };
            doc_owned = parsed;
            &doc_owned
        };
        for (name, dep) in all_declared_dependencies(doc) {
            let inherited = dep
                .get("workspace")
                .and_then(toml::Value::as_bool)
                .unwrap_or(false)
                .then(|| workspace_deps.get(&name))
                .flatten();
            let pkg = dep
                .get("package")
                .or_else(|| inherited.and_then(|w| w.get("package")))
                .and_then(toml::Value::as_str)
                .unwrap_or(&name);
            let path = match (dep.get("path"), inherited.and_then(|w| w.get("path"))) {
                (Some(own), _) => own.as_str().map(|p| normalize(&dir.join(p))),
                (None, Some(ws)) => ws.as_str().map(|p| normalize(&project_root.join(p))),
                (None, None) => None,
            };
            if let Some(path) = path {
                if is_engine_package(pkg) {
                    if !path.join("Cargo.toml").is_file() {
                        return false;
                    }
                } else if path.starts_with(&project_root) && path.join("Cargo.toml").is_file() {
                    queue.push(path);
                }
            }
        }
    }
    true
}

fn is_engine_package(pkg: &str) -> bool {
    matches!(pkg, REGIA | DYLIB | MEDIA) || pkg.starts_with("regia_")
}

/// Every `[dependencies]` and `[target.*.dependencies]` entry in `doc`, ignoring cfg filtering
/// (used only to detect placeholder engine paths in synthetic fixtures).
fn all_declared_dependencies(doc: &toml::Value) -> Vec<(String, toml::Value)> {
    let mut tables: Vec<&toml::Value> = doc.get("dependencies").into_iter().collect();
    if let Some(targets) = doc.get("target").and_then(toml::Value::as_table) {
        for table in targets.values() {
            if let Some(deps) = table.get("dependencies") {
                tables.push(deps);
            }
        }
    }
    tables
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
        .collect()
}

/// Finds the workspace root Cargo would place `Cargo.lock` in for `crate_dir`.
fn cargo_lock_root(project_dir: &Path, crate_dir: &Path) -> PathBuf {
    let mut cur = normalize(crate_dir);
    let mut found_ws: Option<PathBuf> = None;
    loop {
        let manifest = cur.join("Cargo.toml");
        if manifest.is_file()
            && let Ok(text) = std::fs::read_to_string(&manifest)
            && let Ok(doc) = toml::from_str::<toml::Value>(&text)
            && doc.get("workspace").is_some()
        {
            found_ws = Some(cur.clone());
        }
        if !cur.pop() {
            break;
        }
    }
    found_ws.unwrap_or_else(|| {
        if project_dir.join("Cargo.toml").is_file() {
            normalize(project_dir)
        } else {
            normalize(crate_dir)
        }
    })
}

/// Removes a `Cargo.lock` created during an offline dry-run probe when none existed beforehand.
struct LockfileGuard {
    path: PathBuf,
    existed_before: bool,
}

impl Drop for LockfileGuard {
    fn drop(&mut self) {
        if !self.existed_before {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn cargo_command() -> std::process::Command {
    let bin = std::env::var_os("CARGO").unwrap_or_else(|| std::ffi::OsString::from("cargo"));
    std::process::Command::new(bin)
}

#[derive(Clone, Copy)]
enum CargoTreeMode {
    Frozen,
    Offline,
}

fn run_cargo_tree_once(
    crate_dir: &Path,
    crate_manifest: &Path,
    profile: &ProfileFeatures,
    triple: &str,
    mode: CargoTreeMode,
) -> Result<std::process::Output> {
    let mut cmd = cargo_command();
    cmd.current_dir(crate_dir)
        .args(["tree", "--manifest-path"])
        .arg(crate_manifest)
        .args([
            "--edges",
            "no-dev,no-build,no-proc-macro",
            "--target",
            triple,
            "--format",
            "{p}\t{f}",
            "--prefix",
            "none",
            "--quiet",
        ]);
    match mode {
        CargoTreeMode::Frozen => {
            cmd.arg("--frozen");
        }
        CargoTreeMode::Offline => {
            cmd.arg("--offline");
        }
    }
    if profile.no_default_features {
        cmd.arg("--no-default-features");
    }
    if !profile.features.is_empty() {
        cmd.arg("--features");
        cmd.arg(profile.features.join(","));
    }
    cmd.output()
        .with_context(|| format!("running cargo tree for {}", crate_manifest.display()))
}

fn resolve_with_cargo_tree(
    project_dir: &Path,
    crate_dir: &Path,
    profile: &ProfileFeatures,
    triples: &[String],
    platform_os: &str,
) -> Result<CodecReport> {
    let crate_manifest = crate_dir.join("Cargo.toml");
    let lock_path = cargo_lock_root(project_dir, crate_dir).join("Cargo.lock");
    let lock_guard = LockfileGuard {
        existed_before: lock_path.exists(),
        path: lock_path,
    };

    let mut first_report: Option<(String, CodecReport)> = None;
    for triple in triples {
        let out = if lock_guard.existed_before {
            let frozen =
                run_cargo_tree_once(crate_dir, &crate_manifest, profile, triple, CargoTreeMode::Frozen)?;
            if frozen.status.success() {
                frozen
            } else {
                run_cargo_tree_once(
                    crate_dir,
                    &crate_manifest,
                    profile,
                    triple,
                    CargoTreeMode::Offline,
                )?
            }
        } else {
            run_cargo_tree_once(
                crate_dir,
                &crate_manifest,
                profile,
                triple,
                CargoTreeMode::Offline,
            )?
        };
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            bail!(
                "cargo tree failed for {} (target {triple}): {}",
                crate_manifest.display(),
                stderr.trim()
            );
        }
        let stdout = String::from_utf8(out.stdout).context("cargo tree output was not valid UTF-8")?;
        let report = parse_cargo_tree_output(&stdout);
        match &first_report {
            None => first_report = Some((triple.clone(), report)),
            Some((first_triple, first)) => {
                if (first.media_codecs, &first.codec_features)
                    != (report.media_codecs, &report.codec_features)
                {
                    bail!(
                        "resolved codec features depend on the {platform_os} target triple \
                         ({first_triple} vs {triple})"
                    );
                }
            }
        }
    }
    drop(lock_guard);
    first_report
        .map(|(_, report)| report)
        .context("no target triple available for cargo feature evaluation")
}

/// Parses `cargo tree --format "{p}\t{f}" --prefix none` output into a [`CodecReport`].
fn parse_cargo_tree_output(stdout: &str) -> CodecReport {
    let mut regia_features = BTreeSet::new();
    let mut media_features = BTreeSet::new();
    for line in stdout.lines() {
        let Some((pkg_part, feat_part)) = line.split_once('\t') else {
            continue;
        };
        let Some(pkg_name) = pkg_part.split_whitespace().next() else {
            continue;
        };
        let feat_part = feat_part.trim();
        let feat_part = feat_part.strip_suffix("(*)").unwrap_or(feat_part).trim();
        let feats = feat_part.split(',').map(str::trim).filter(|f| !f.is_empty());
        if pkg_name == REGIA {
            regia_features.extend(feats.map(str::to_owned));
        } else if pkg_name == MEDIA {
            media_features.extend(feats.map(str::to_owned));
        }
    }
    CodecReport::new(regia_features, &media_features)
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
    let (_, workspace_deps) = load_root_workspace(project_dir)?;
    let eval = CfgEval {
        os: target.os,
        family: target.family,
        arches: target.arches,
        env: None,
        vendor: None,
        exact_triple: None,
    };
    let (regia, dylib, _) =
        crate_requests_with_eval(project_dir, crate_dir, profile, &eval, &workspace_deps)?;
    Ok((regia, dylib))
}

fn crate_requests_with_eval(
    project_dir: &Path,
    crate_dir: &Path,
    profile: &ProfileFeatures,
    eval: &CfgEval<'_>,
    workspace_deps: &toml::map::Map<String, toml::Value>,
) -> Result<(FeatureRequest, Option<FeatureRequest>, Option<FeatureRequest>)> {
    let project_root = normalize(project_dir);
    let start = normalize(crate_dir);
    let mut crates: BTreeMap<PathBuf, FeatureRequest> = BTreeMap::new();
    crates.insert(
        start,
        FeatureRequest {
            default_features: !profile.no_default_features,
            features: profile.features.iter().cloned().collect(),
        },
    );
    let mut regia = FeatureRequest::default();
    let mut dylib: Option<FeatureRequest> = None;
    let mut media: Option<FeatureRequest> = None;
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
            for (name, dep) in dependencies_with_eval(doc, eval)? {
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
                } else if package == MEDIA {
                    match media.as_mut() {
                        Some(m) => changed |= m.merge(&asked),
                        None => {
                            media = Some(asked);
                            changed = true;
                        }
                    }
                } else if let Some(path) = path {
                    let path = normalize(&path);
                    let follow = path.starts_with(&project_root)
                        || (!is_engine_package(&package) && path.join("Cargo.toml").is_file());
                    if follow {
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
    Ok((regia, dylib, media))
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
/// cfg applies to `eval`, by key. A plain version string (`foo = "1"`) has no features and becomes
/// an empty table.
fn dependencies_with_eval(doc: &toml::Value, eval: &CfgEval<'_>) -> Result<Vec<(String, toml::Value)>> {
    let mut tables: Vec<&toml::Value> = doc.get("dependencies").into_iter().collect();
    if let Some(targets) = doc.get("target").and_then(toml::Value::as_table) {
        for (key, table) in targets {
            if let Some(deps) = table.get("dependencies")
                && eval.applies(key)?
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
        EngineFeatures::from_manifests(&read(REGIA), &read(INTERNAL), &read(MEDIA), &read(DYLIB))
            .expect("the engine manifests parse")
    }

    /// The crate copy in the asset's own layout, for the drift message.
    fn render(engine: &EngineFeatures) -> String {
        let mut out = String::new();
        for (name, table) in [
            (REGIA, &engine.regia),
            (DYLIB, &engine.dylib),
            (INTERNAL, &engine.internal),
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
            assert!(path.internal.contains_key(feature), "{feature}");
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
            ("regia_internal", &real.internal),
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
                .internal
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
            "media-codecs = [\"regia_internal/media-codecs\"]",
            "media-codecs = [\"regia_internal?/media-codecs\"]",
        );
        assert!(
            dylib.contains("regia_internal?/media-codecs"),
            "the dylib table changed shape"
        );
        let weak = EngineFeatures::from_manifests(&read(REGIA), &read(INTERNAL), &read(MEDIA), &dylib)
            .expect("tables");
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

    fn host_platform_name() -> &'static str {
        if cfg!(target_os = "windows") {
            "windows"
        } else if cfg!(target_os = "macos") {
            "macos"
        } else {
            "linux"
        }
    }

    /// Formats a path with forward slashes for TOML strings on every OS.
    fn toml_path(path: &Path) -> String {
        path.to_string_lossy().replace('\\', "/")
    }

    /// Writes minimal offline `regia_media` and `regia` crates mirroring the engine's codec
    /// feature graph and `regia_media::codec::codecs()` feature flags, plus a helper to compile
    /// and execute a binary whose stdout reports `media_codecs=<bool> features=<csv>`.
    fn write_stub_engine_crates(root: &Path) -> (PathBuf, PathBuf) {
        let media_dir = root.join("stub_regia_media");
        let regia_dir = root.join("stub_regia");
        std::fs::create_dir_all(media_dir.join("src")).expect("media src");
        std::fs::create_dir_all(regia_dir.join("src")).expect("regia src");
        std::fs::write(
            media_dir.join("Cargo.toml"),
            r#"[package]
name = "regia_media"
version = "0.1.0"
edition = "2024"

[features]
default = []
av1 = []
av1-nasm = ["av1"]
opus = []
vorbis = []
video = ["av1", "opus", "vorbis"]
voice-opus = []
media-encode = []
"#,
        )
        .expect("media manifest");
        std::fs::write(
            media_dir.join("src/lib.rs"),
            r#"pub fn built_video_codecs() -> (bool, Vec<&'static str>) {
    let mut features = Vec::new();
    if cfg!(feature = "av1") { features.push("av1"); }
    if cfg!(feature = "av1-nasm") { features.push("av1-nasm"); }
    if cfg!(feature = "opus") { features.push("opus"); }
    if cfg!(feature = "vorbis") { features.push("vorbis"); }
    if cfg!(feature = "voice-opus") { features.push("voice-opus"); }
    if cfg!(feature = "media-encode") { features.push("media-encode"); }
    let media_codecs = cfg!(feature = "av1") && cfg!(feature = "opus") && cfg!(feature = "vorbis");
    (media_codecs, features)
}
"#,
        )
        .expect("media lib");
        let media_toml = toml_path(&media_dir);
        std::fs::write(
            regia_dir.join("Cargo.toml"),
            format!(
                r#"[package]
name = "regia"
version = "0.1.0"
edition = "2024"

[dependencies]
regia_media = {{ path = "{media_toml}", optional = true }}

[features]
default = []
media = ["dep:regia_media"]
media-codecs = ["media", "regia_media/video"]
media-codecs-asm = ["media-codecs", "regia_media/av1-nasm"]
media-encode = ["media", "regia_media/media-encode"]
voice-opus = ["media", "regia_media/voice-opus"]
"#
            ),
        )
        .expect("regia manifest");
        std::fs::write(
            regia_dir.join("src/lib.rs"),
            r#"#[cfg(feature = "media")]
pub use regia_media;

pub fn built_video_codecs() -> (bool, Vec<&'static str>) {
    #[cfg(feature = "media")]
    {
        regia_media::built_video_codecs()
    }
    #[cfg(not(feature = "media"))]
    {
        (false, Vec::new())
    }
}
"#,
        )
        .expect("regia lib");
        (regia_dir, media_dir)
    }

    /// Builds and runs a binary crate offline in its own target dir and parses its
    /// `media_codecs=<bool> features=<csv>` line (matching `video.codecs`).
    fn run_built_video_codecs(manifest_path: &Path, target_dir: &Path) -> (bool, Vec<String>) {
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| std::ffi::OsString::from("cargo"));
        let crate_dir = manifest_path.parent().expect("manifest parent");
        let out = std::process::Command::new(cargo)
            .current_dir(crate_dir)
            .args(["run", "--quiet", "--offline", "--manifest-path"])
            .arg(manifest_path)
            .arg("--target-dir")
            .arg(target_dir)
            .output()
            .expect("cargo run stub binary");
        assert!(
            out.status.success(),
            "stub binary failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8(out.stdout).expect("utf8 stdout");
        let line = stdout.lines().last().expect("output line").trim();
        let (mc_part, feat_part) = line.split_once(' ').expect("two fields");
        let media_codecs = mc_part
            .strip_prefix("media_codecs=")
            .expect("media_codecs=")
            .parse::<bool>()
            .expect("bool");
        let feats_raw = feat_part.strip_prefix("features=").expect("features=");
        let features = if feats_raw.is_empty() {
            Vec::new()
        } else {
            feats_raw.split(',').map(str::to_owned).collect()
        };
        (media_codecs, features)
    }

    /// KIF-0307: `cfg(all(..))` and `cfg(any(..))` short-circuit over unsupported keys such as
    /// `target_env` and `target_vendor` when another operand already decides the table, while
    /// non-decisive branches and malformed cfg syntax still return errors.
    #[test]
    fn kib_codec_feature_evaluation_cfg_short_circuit_decisive_target_env_and_vendor() {
        let engine = engine();
        // Decisive short-circuit cases across all five platforms.
        let decisive_cases: [(&str, [Option<bool>; 5]); 8] = [
            (
                "cfg(all(target_os = \"windows\", target_env = \"msvc\"))",
                [Some(false), None, Some(false), Some(false), Some(false)],
            ),
            (
                "cfg(all(target_env = \"msvc\", target_os = \"windows\"))",
                [Some(false), None, Some(false), Some(false), Some(false)],
            ),
            (
                "cfg(any(target_os = \"linux\", target_env = \"msvc\"))",
                [Some(true), None, None, None, None],
            ),
            (
                "cfg(any(target_env = \"msvc\", target_os = \"linux\"))",
                [Some(true), None, None, None, None],
            ),
            (
                "cfg(all(target_os = \"macos\", target_vendor = \"apple\"))",
                [Some(false), Some(false), Some(false), None, Some(false)],
            ),
            (
                "cfg(any(target_vendor = \"apple\", unix))",
                [Some(true), None, Some(true), Some(true), Some(true)],
            ),
            (
                "cfg(not(all(target_os = \"windows\", target_env = \"msvc\")))",
                [Some(true), None, Some(true), Some(true), Some(true)],
            ),
            (
                "cfg(not(any(unix, target_vendor = \"apple\")))",
                [Some(false), None, Some(false), Some(false), Some(false)],
            ),
        ];
        for (i, (key, expected)) in decisive_cases.iter().enumerate() {
            let root = project(
                &format!("kib_cfg_sc_{i}"),
                &[(
                    "Cargo.toml",
                    &format!(
                        "[package]\nname = \"g\"\n\n[dependencies]\nregia = {{ path = \"/e/crates/regia\" }}\n\n\
                         [target.'{key}'.dependencies]\nregia = {{ path = \"/e/crates/regia\", features = [\"media-codecs\"] }}\n"
                    ),
                )],
            );
            for (platform, want) in PLATFORMS.iter().zip(expected) {
                let t = target(platform);
                let applies = t.applies(key);
                let report = project_report(&root, &ProfileFeatures::default(), &t, false, &engine);
                match want {
                    Some(want_bool) => {
                        assert_eq!(
                            applies.unwrap_or_else(|e| panic!("{key} on {platform}: {e:#}")),
                            *want_bool,
                            "applies({key}) on {platform}"
                        );
                        assert_eq!(
                            report
                                .unwrap_or_else(|e| panic!("report {key} on {platform}: {e:#}"))
                                .media_codecs,
                            *want_bool,
                            "report({key}) on {platform}"
                        );
                    }
                    None => {
                        assert!(applies.is_err(), "{key} on {platform} should remain undecidable");
                        assert!(report.is_err(), "report {key} on {platform} should error");
                    }
                }
            }
            let _ = std::fs::remove_dir_all(root);
        }

        // Non-decisive `target_env`/`target_vendor` and syntax errors after a decisive operand
        // must still return errors.
        for (key, platform) in [
            ("cfg(all(target_os = \"linux\", target_env = \"gnu\"))", "linux"),
            ("cfg(target_vendor = \"apple\")", "macos"),
            ("cfg(target_vendor = \"apple\")", "linux"),
            ("cfg(all(windows, not(unix, windows)))", "linux"),
            ("cfg(any(unix, bad_op(windows)))", "linux"),
            ("cfg(all(windows, target_os = ))", "linux"),
            ("cfg(all(windows, \"unterminated))", "linux"),
        ] {
            assert!(
                target(platform).applies(key).is_err(),
                "{key} on {platform} must be rejected"
            );
        }
    }

    /// KIF-2163 & KIF-2187: external crates (outside `project_dir` via path, via a local
    /// directory registry with no `path` key, or split directly across `regia_media` features)
    /// unify features through Cargo, and `project_report` agrees with `video.codecs` on the
    /// built binary while keeping dev/build deps and split workspace members isolated.
    #[test]
    fn kib_codec_feature_evaluation_external_crate_unification_matches_built_video_codecs() {
        let engine = engine();
        let host_target = target(host_platform_name());
        let sandbox = regia_test_utils::unique_temp_dir("kib_codec_unified");
        let (regia_dir, media_dir) = write_stub_engine_crates(&sandbox);
        let regia_toml = toml_path(&regia_dir);
        let media_toml = toml_path(&media_dir);
        let target_dir = sandbox.join("target");

        // Case A: external path dependency outside `project_dir` turns on `regia/media-codecs`.
        let ext_path_dir = sandbox.join("external_path_plugin");
        std::fs::create_dir_all(ext_path_dir.join("src")).expect("ext src");
        std::fs::write(
            ext_path_dir.join("Cargo.toml"),
            format!(
                "[package]\nname = \"ext_path_plugin\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
                 [dependencies]\nregia = {{ path = \"{regia_toml}\", features = [\"media-codecs\"] }}\n"
            ),
        )
        .expect("ext manifest");
        std::fs::write(ext_path_dir.join("src/lib.rs"), "").expect("ext lib");

        let game_a = sandbox.join("game_external_path");
        std::fs::create_dir_all(game_a.join("src")).expect("game_a src");
        std::fs::write(
            game_a.join("Cargo.toml"),
            format!(
                "[package]\nname = \"game_a\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
                 [dependencies]\nregia = {{ path = \"{regia_toml}\" }}\n\
                 ext_path_plugin = {{ path = \"{}\" }}\n",
                toml_path(&ext_path_dir)
            ),
        )
        .expect("game_a manifest");
        std::fs::write(
            game_a.join("src/main.rs"),
            "fn main() {\n    let (mc, f) = regia::built_video_codecs();\n    println!(\"media_codecs={mc} features={}\", f.join(\",\"));\n}\n",
        )
        .expect("game_a main");

        let had_lock_before = game_a.join("Cargo.lock").exists();
        let report_a = project_report(&game_a, &ProfileFeatures::default(), &host_target, false, &engine)
            .expect("external path report");
        assert_eq!(
            game_a.join("Cargo.lock").exists(),
            had_lock_before,
            "project_report must not leave a stray Cargo.lock"
        );
        let built_a = run_built_video_codecs(&game_a.join("Cargo.toml"), &target_dir);
        assert!(
            report_a.media_codecs,
            "external path dep enables codecs: {report_a:?}"
        );
        assert_eq!(
            (report_a.media_codecs, report_a.codec_features.clone()),
            built_a,
            "project_report must agree with built video.codecs (external path)"
        );

        // Case B: external registry dependency (no `path` key, resolved from a local directory
        // source replacing crates-io) turns on `regia/media-codecs`.
        let vendor_dir = sandbox.join("vendor");
        let ext_reg_dir = vendor_dir.join("ext_reg_plugin");
        std::fs::create_dir_all(ext_reg_dir.join("src")).expect("ext_reg src");
        std::fs::write(
            ext_reg_dir.join("Cargo.toml"),
            "[package]\nname = \"ext_reg_plugin\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
             [dependencies]\nregia = { version = \"0.1.0\", features = [\"media-codecs\"] }\n",
        )
        .expect("ext_reg manifest");
        std::fs::write(ext_reg_dir.join("src/lib.rs"), "").expect("ext_reg lib");
        std::fs::write(ext_reg_dir.join(".cargo-checksum.json"), "{\"files\":{}}").expect("ext_reg checksum");

        let game_b = sandbox.join("game_external_registry");
        std::fs::create_dir_all(game_b.join("src")).expect("game_b src");
        std::fs::create_dir_all(game_b.join(".cargo")).expect("game_b .cargo");
        std::fs::write(
            game_b.join(".cargo/config.toml"),
            format!(
                "[source.crates-io]\nreplace-with = \"vendored-sources\"\n\n\
                 [source.vendored-sources]\ndirectory = \"{}\"\n",
                toml_path(&vendor_dir)
            ),
        )
        .expect("game_b cargo config");
        std::fs::write(
            game_b.join("Cargo.toml"),
            format!(
                "[package]\nname = \"game_b\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
                 [dependencies]\nregia = {{ version = \"0.1.0\" }}\next_reg_plugin = \"0.1.0\"\n\n\
                 [patch.crates-io]\nregia = {{ path = \"{regia_toml}\" }}\n"
            ),
        )
        .expect("game_b manifest");
        std::fs::write(
            game_b.join("src/main.rs"),
            "fn main() {\n    let (mc, f) = regia::built_video_codecs();\n    println!(\"media_codecs={mc} features={}\", f.join(\",\"));\n}\n",
        )
        .expect("game_b main");

        let report_b = project_report(&game_b, &ProfileFeatures::default(), &host_target, false, &engine)
            .expect("external registry report");
        let built_b = run_built_video_codecs(&game_b.join("Cargo.toml"), &target_dir);
        assert!(
            report_b.media_codecs,
            "external registry dep enables codecs: {report_b:?}"
        );
        assert_eq!(
            (report_b.media_codecs, report_b.codec_features.clone()),
            built_b,
            "project_report must agree with built video.codecs (external registry)"
        );

        // Case C: two external crates each enable part of `regia_media` directly (av1 + opus/vorbis)
        // without touching `regia`'s features at all; Cargo unifies them into all three decoders.
        let ext_av1 = sandbox.join("ext_av1");
        let ext_audio = sandbox.join("ext_audio");
        std::fs::create_dir_all(ext_av1.join("src")).expect("ext_av1 src");
        std::fs::create_dir_all(ext_audio.join("src")).expect("ext_audio src");
        std::fs::write(
            ext_av1.join("Cargo.toml"),
            format!(
                "[package]\nname = \"ext_av1\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
                 [dependencies]\nregia_media = {{ path = \"{media_toml}\", features = [\"av1\"] }}\n"
            ),
        )
        .expect("ext_av1 manifest");
        std::fs::write(ext_av1.join("src/lib.rs"), "").expect("ext_av1 lib");
        std::fs::write(
            ext_audio.join("Cargo.toml"),
            format!(
                "[package]\nname = \"ext_audio\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
                 [dependencies]\nregia_media = {{ path = \"{media_toml}\", features = [\"opus\", \"vorbis\"] }}\n"
            ),
        )
        .expect("ext_audio manifest");
        std::fs::write(ext_audio.join("src/lib.rs"), "").expect("ext_audio lib");

        let game_c = sandbox.join("game_split_media_unification");
        std::fs::create_dir_all(game_c.join("src")).expect("game_c src");
        std::fs::write(
            game_c.join("Cargo.toml"),
            format!(
                "[package]\nname = \"game_c\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
                 [dependencies]\nregia_media = {{ path = \"{media_toml}\" }}\n\
                 ext_av1 = {{ path = \"{}\" }}\next_audio = {{ path = \"{}\" }}\n",
                toml_path(&ext_av1),
                toml_path(&ext_audio)
            ),
        )
        .expect("game_c manifest");
        std::fs::write(
            game_c.join("src/main.rs"),
            "fn main() {\n    let (mc, f) = regia_media::built_video_codecs();\n    println!(\"media_codecs={mc} features={}\", f.join(\",\"));\n}\n",
        )
        .expect("game_c main");

        let report_c = project_report(&game_c, &ProfileFeatures::default(), &host_target, false, &engine)
            .expect("split media unification report");
        let built_c = run_built_video_codecs(&game_c.join("Cargo.toml"), &target_dir);
        assert!(
            report_c.media_codecs,
            "unified direct regia_media codecs: {report_c:?}"
        );
        assert_eq!(
            (report_c.media_codecs, report_c.codec_features.clone()),
            built_c,
            "project_report must agree with built video.codecs (split regia_media unification)"
        );

        // Case D: dev-dependencies, build-dependencies, and a sibling `server/` member in a split
        // workspace do not pollute `launcher/`.
        let ws = sandbox.join("split_ws");
        std::fs::create_dir_all(ws.join("launcher/src")).expect("launcher src");
        std::fs::create_dir_all(ws.join("server/src")).expect("server src");
        std::fs::write(
            ws.join("Cargo.toml"),
            "[workspace]\nresolver = \"3\"\nmembers = [\"launcher\", \"server\"]\n",
        )
        .expect("ws manifest");
        std::fs::write(
            ws.join("launcher/Cargo.toml"),
            format!(
                "[package]\nname = \"launcher\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
                 [dependencies]\nregia = {{ path = \"{regia_toml}\" }}\n\n\
                 [dev-dependencies]\nregia = {{ path = \"{regia_toml}\", features = [\"media-codecs\"] }}\n\n\
                 [build-dependencies]\nregia = {{ path = \"{regia_toml}\", features = [\"media-codecs\"] }}\n"
            ),
        )
        .expect("launcher manifest");
        std::fs::write(
            ws.join("launcher/src/main.rs"),
            "fn main() {\n    let (mc, f) = regia::built_video_codecs();\n    println!(\"media_codecs={mc} features={}\", f.join(\",\"));\n}\n",
        )
        .expect("launcher main");
        std::fs::write(
            ws.join("server/Cargo.toml"),
            format!(
                "[package]\nname = \"server\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
                 [dependencies]\nregia = {{ path = \"{regia_toml}\", features = [\"media-codecs\"] }}\n"
            ),
        )
        .expect("server manifest");
        std::fs::write(
            ws.join("server/src/main.rs"),
            "fn main() {\n    let (mc, f) = regia::built_video_codecs();\n    println!(\"media_codecs={mc} features={}\", f.join(\",\"));\n}\n",
        )
        .expect("server main");

        let client_report = project_report(&ws, &ProfileFeatures::default(), &host_target, false, &engine)
            .expect("split client report");
        let built_client = run_built_video_codecs(&ws.join("launcher/Cargo.toml"), &target_dir);
        assert_off(&client_report, "launcher unaffected by dev/build/server");
        assert_eq!(
            (client_report.media_codecs, client_report.codec_features.clone()),
            built_client
        );

        let server_report = project_report(&ws, &ProfileFeatures::default(), &host_target, true, &engine)
            .expect("split server report");
        let built_server = run_built_video_codecs(&ws.join("server/Cargo.toml"), &target_dir);
        assert!(server_report.media_codecs, "server enables codecs");
        assert_eq!(
            (server_report.media_codecs, server_report.codec_features.clone()),
            built_server
        );

        let _ = std::fs::remove_dir_all(sandbox);
    }

    /// KIF-0307 + KIF-2163/2187 end-to-end: decisive `target_env`/`target_vendor` cfg branches
    /// on real Cargo projects agree with the built binary's `video.codecs`, and an unresolvable
    /// external registry dependency returns an error instead of silently claiming codecs are off.
    #[test]
    fn kib_codec_feature_evaluation_decisive_cfg_branches_agree_with_built_video_codecs() {
        let engine = engine();
        let host = host_platform_name();
        let host_target = target(host);
        let sandbox = regia_test_utils::unique_temp_dir("kib_codec_cfg_built");
        let (regia_dir, _) = write_stub_engine_crates(&sandbox);
        let regia_toml = toml_path(&regia_dir);
        let target_dir = sandbox.join("target");

        let ext_dir = sandbox.join("ext_codec_dep");
        std::fs::create_dir_all(ext_dir.join("src")).expect("ext src");
        std::fs::write(
            ext_dir.join("Cargo.toml"),
            format!(
                "[package]\nname = \"ext_codec_dep\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
                 [dependencies]\nregia = {{ path = \"{regia_toml}\", features = [\"media-codecs\"] }}\n"
            ),
        )
        .expect("ext manifest");
        std::fs::write(ext_dir.join("src/lib.rs"), "").expect("ext lib");
        let ext_toml = toml_path(&ext_dir);

        // Decisive branches for the current host: one decisively false, one decisively true.
        let (false_cfg, true_cfg) = match host {
            "windows" => (
                "cfg(all(target_os = \"linux\", target_env = \"gnu\"))",
                "cfg(any(target_os = \"windows\", target_vendor = \"apple\"))",
            ),
            "macos" => (
                "cfg(all(target_os = \"windows\", target_env = \"msvc\"))",
                "cfg(any(target_os = \"macos\", target_env = \"msvc\"))",
            ),
            _ => (
                "cfg(all(target_os = \"windows\", target_env = \"msvc\"))",
                "cfg(any(target_os = \"linux\", target_vendor = \"apple\"))",
            ),
        };

        for (label, cfg_key, expected_on) in [
            ("decisive_false", false_cfg, false),
            ("decisive_true", true_cfg, true),
        ] {
            let game = sandbox.join(label);
            std::fs::create_dir_all(game.join("src")).expect("game src");
            std::fs::write(
                game.join("Cargo.toml"),
                format!(
                    "[package]\nname = \"{label}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
                     [dependencies]\nregia = {{ path = \"{regia_toml}\" }}\n\n\
                     [target.'{cfg_key}'.dependencies]\next_codec_dep = {{ path = \"{ext_toml}\" }}\n"
                ),
            )
            .expect("game manifest");
            std::fs::write(
                game.join("src/main.rs"),
                "fn main() {\n    let (mc, f) = regia::built_video_codecs();\n    println!(\"media_codecs={mc} features={}\", f.join(\",\"));\n}\n",
            )
            .expect("game main");

            let report = project_report(&game, &ProfileFeatures::default(), &host_target, false, &engine)
                .unwrap_or_else(|e| panic!("{label} ({cfg_key}): {e:#}"));
            let built = run_built_video_codecs(&game.join("Cargo.toml"), &target_dir);
            assert_eq!(report.media_codecs, expected_on, "{label}: {report:?}");
            assert_eq!(
                (report.media_codecs, report.codec_features.clone()),
                built,
                "{label}: report must agree with built video.codecs"
            );
        }

        // Exact-triple vs platform-wide target_env behavior on a real Cargo project: when Windows
        // MSVC and Windows GNU disagree on `target_env = "msvc"`, platform-wide `windows` refuses
        // to guess while exact-triple evaluation answers each triple cleanly.
        let win_env_game = sandbox.join("win_target_env_branch");
        std::fs::create_dir_all(win_env_game.join("src")).expect("win_env_game src");
        std::fs::write(
            win_env_game.join("Cargo.toml"),
            format!(
                "[package]\nname = \"win_env_game\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
                 [dependencies]\nregia = {{ path = \"{regia_toml}\" }}\n\n\
                 [target.'cfg(all(target_os = \"windows\", target_env = \"msvc\"))'.dependencies]\n\
                 ext_codec_dep = {{ path = \"{ext_toml}\" }}\n"
            ),
        )
        .expect("win_env_game manifest");
        std::fs::write(win_env_game.join("src/main.rs"), "fn main() {}\n").expect("win_env_game main");
        // Decisive on Linux, Android, macOS, iOS.
        for platform in ["linux", "android", "macos", "ios"] {
            let r = project_report(
                &win_env_game,
                &ProfileFeatures::default(),
                &target(platform),
                false,
                &engine,
            )
            .unwrap_or_else(|e| panic!("win_env_game on {platform}: {e:#}"));
            assert_off(&r, &format!("win_env_game on {platform}"));
        }
        // Platform-wide Windows disagrees between MSVC and GNU, so it must refuse to guess.
        assert!(
            project_report(
                &win_env_game,
                &ProfileFeatures::default(),
                &target("windows"),
                false,
                &engine,
            )
            .is_err(),
            "platform-wide windows must error when msvc and gnu disagree"
        );
        // Exact triples decide cleanly.
        let msvc_r = project_report_for_triple(
            &win_env_game,
            &ProfileFeatures::default(),
            "x86_64-pc-windows-msvc",
            false,
            &engine,
        )
        .expect("exact msvc triple");
        assert!(
            msvc_r.media_codecs,
            "exact msvc triple enables codecs: {msvc_r:?}"
        );
        let gnu_r = project_report_for_triple(
            &win_env_game,
            &ProfileFeatures::default(),
            "x86_64-pc-windows-gnu",
            false,
            &engine,
        )
        .expect("exact gnu triple");
        assert_off(&gnu_r, "exact gnu triple");

        // Refusal control: a real project with an unresolvable external registry dependency must
        // fail instead of silently guessing `media_codecs: false`.
        let unresolvable = sandbox.join("unresolvable_registry_dep");
        std::fs::create_dir_all(unresolvable.join("src")).expect("unresolvable src");
        std::fs::write(
            unresolvable.join("Cargo.toml"),
            format!(
                "[package]\nname = \"unresolvable\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
                 [dependencies]\nregia = {{ path = \"{regia_toml}\" }}\n\
                 no_such_external_codec_crate_xyz = \"99.99.99\"\n"
            ),
        )
        .expect("unresolvable manifest");
        std::fs::write(unresolvable.join("src/main.rs"), "fn main() {}\n").expect("unresolvable main");
        let err = project_report(
            &unresolvable,
            &ProfileFeatures::default(),
            &host_target,
            false,
            &engine,
        )
        .expect_err("unresolvable external registry dep must be an error");
        assert!(!format!("{err:#}").is_empty(), "{err:#}");
        assert!(
            !unresolvable.join("Cargo.lock").exists(),
            "failed resolution must not leave a stray Cargo.lock"
        );

        let _ = std::fs::remove_dir_all(sandbox);
    }
}
