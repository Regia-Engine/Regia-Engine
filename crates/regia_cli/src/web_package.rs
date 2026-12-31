// SPDX-License-Identifier: MPL-2.0
//! The browser game package (`regia package --target web`, spec 141 § 2, ADR-11454).
//!
//! This module is the tool-free half of the packager: the `regia.web_package/1` manifest
//! (`regia-web-package.json`), per-variant budgets, BLAKE3 artifact records, generated host
//! header recipes and the checks a staged package must pass before it is published. The binary
//! (`commands/package_web.rs`) runs cargo, wasm-bindgen, wasm-opt and brotli and feeds their
//! output through these functions. Nothing here touches the network or a browser.
//!
//! Layout of a package directory (spec 141 § 2.2):
//!
//! ```text
//! index.html                  generated bootstrap (ADR-11301 platform resource)
//! regia-web-package.json      this manifest
//! single/game.js, game.wasm   the single-thread variant (+ .br / .gz encodings when shipping)
//! threaded/                   absent until the threads phase (W07); recorded as absent
//! host/_headers, nginx.conf   generated header recipes
//! host/diagnostics.html       header / isolation diagnostic page (never fetched by the game)
//! host/size-report.txt        reproducible size and budget report
//! regia-web-scene.json        scene index of a page pack ([`PageConfig`], ADR-17446)
//! packs/                      chunk files of a page pack
//! ```

use std::collections::BTreeMap;
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

mod page;

pub use page::{
    ISOLATION_HEADERS, PageConfig, PagePack, PageSource, check_isolation, is_chunk_file, is_isolated,
    page_header_rules, split_chunk_name,
};

/// The manifest's `schema` string.
pub const WEB_PACKAGE_SCHEMA: &str = "regia.web_package/1";
/// Registry name of the format (`regia upgrade-project`, `cargo xtask check-formats`).
pub const WEB_PACKAGE_FORMAT: &str = "web-package";
/// Current manifest version.
pub const WEB_PACKAGE_FORMAT_VERSION: u32 = 1;
/// File name of the manifest at the package root.
pub const MANIFEST_FILE: &str = "regia-web-package.json";
/// File name of the generated bootstrap at the package root.
pub const BOOTSTRAP_FILE: &str = "index.html";
/// The Binaryen release whose `wasm-opt` shipping packages require (spec 141 § 2.1).
pub const PINNED_WASM_OPT_VERSION: u32 = 133;
/// The wasm-bindgen export every browser game entry provides.
pub const GAME_ENTRY_EXPORT: &str = "start_web";
/// One mebibyte (spec 141 § 2.2: MiB means 1,048,576 bytes).
pub const MIB: u64 = 1_048_576;
/// One kibibyte.
pub const KIB: u64 = 1_024;
/// Size of one wasm linear-memory page.
pub const WASM_PAGE: u64 = 65_536;
/// Names that only a development agent bridge exports or embeds (spec 141 § 10). A shipping
/// package containing one of them in a wasm export, an import or the glue is refused.
pub const BRIDGE_MARKERS: &[&str] = &["regiaAgent", "regia_agent_bridge", "__regia_agent"];

/// The `regia.web_package/1` manifest. Every shipped file except the manifest itself is listed
/// with its size and BLAKE3 hash; nothing in it depends on the clock or the build host's paths,
/// so two builds of the same inputs with the same tools write the same bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebPackageManifest {
    /// Always [`WEB_PACKAGE_SCHEMA`].
    pub schema: String,
    /// Always [`WEB_PACKAGE_FORMAT_VERSION`] for this engine.
    pub format_version: u32,
    /// First 32 hex digits of a BLAKE3 hash over every file record (path and hash), in order.
    pub build_id: String,
    /// The `--profile` name the package was built with.
    pub profile: String,
    /// True for a development package (`--profile dev`); never deploy one publicly.
    pub development: bool,
    /// The game crate and its browser entry.
    pub game: GameEntry,
    /// Tools and settings that produced the artifacts.
    pub toolchain: Toolchain,
    /// Capabilities the bootstrap requires before it instantiates a variant.
    pub capabilities: Vec<String>,
    /// The wasm variants: `single` (always) and `threaded` (absent until W07).
    pub variants: Vec<Variant>,
    /// Every file in the package except this manifest, sorted by path.
    pub files: Vec<FileRecord>,
    /// Hashed content packs (`packs/`); empty until the assets phase (W04) adds them through
    /// this list.
    pub packs: Vec<PackRef>,
    /// The budgets the package was checked against, their sources and the measurements.
    pub budgets: BudgetRecord,
    /// Network origins the game may contact (`[web] endpoints` in `Regia.toml`), sorted.
    pub endpoints: Vec<String>,
}

/// The game crate and the wasm-bindgen export the bootstrap calls.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GameEntry {
    /// Cargo package name.
    pub package: String,
    /// Library (cdylib) target name.
    pub cdylib: String,
    /// Exported async entry, always [`GAME_ENTRY_EXPORT`].
    pub export: String,
}

/// Tool versions and build settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Toolchain {
    /// `rustc --version` of the build host.
    pub rustc: String,
    /// Cargo profile the wasm was built with (`web-release` for shipping).
    pub cargo_profile: String,
    /// Packager-applied host-independent rust flags (never raw host `RUSTFLAGS`), empty when none.
    pub rustflags: String,
    /// `wasm-bindgen --version`.
    pub wasm_bindgen: String,
    /// Optimizer state and version.
    pub optimizer: Optimizer,
    /// `brotli --version`, or null when transfer sizes were measured with gzip only (dev).
    pub brotli: Option<String>,
}

/// Whether `wasm-opt` ran.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub enum Optimizer {
    /// The pinned `wasm-opt` ran with these arguments.
    Applied {
        /// `wasm-opt --version`.
        version: String,
        /// Arguments passed before the input file.
        args: Vec<String>,
    },
    /// A development package skipped the optimizer explicitly (`--skip-wasm-opt`).
    SkippedDevelopment,
}

/// Name of a wasm variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VariantName {
    /// No atomics or shared memory; runs on every host (the default).
    Single,
    /// Atomics and shared memory; needs cross-origin isolation (spec 141 § 4).
    Threaded,
}

impl VariantName {
    /// The variant's directory name.
    #[must_use]
    pub fn dir(self) -> &'static str {
        match self {
            Self::Single => "single",
            Self::Threaded => "threaded",
        }
    }
}

/// One wasm variant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Variant {
    /// Which variant.
    pub name: VariantName,
    /// Present with its files, or absent with the reason.
    pub state: VariantState,
}

/// Whether a variant was built.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub enum VariantState {
    /// Built and shipped.
    Present {
        /// Package-relative path of the wasm module.
        wasm: String,
        /// Package-relative path of the wasm-bindgen glue module.
        glue: String,
        /// Initial linear memory in bytes, from the module's memory section.
        initial_memory: u64,
        /// Maximum linear memory in bytes, or null when the module declares no maximum.
        maximum_memory: Option<u64>,
    },
    /// Not built; the loader never selects it.
    Absent {
        /// Why (for `threaded`: the threads phase, W07, has not landed).
        reason: String,
    },
}

/// The role of a file: decides whether it is fetched at startup and by which variant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub enum FileRole {
    /// `index.html`: fetched first by every client.
    Bootstrap,
    /// wasm-bindgen glue of a variant: fetched at startup when that variant is selected.
    Glue(VariantName),
    /// wasm module of a variant: fetched at startup when that variant is selected.
    Wasm(VariantName),
    /// A pre-compressed copy of another file (`of`), served instead of it with
    /// `Content-Encoding`; never an extra transfer.
    Encoded {
        /// Path of the original file.
        of: String,
        /// `br` or `gzip`.
        encoding: String,
    },
    /// Host recipe, diagnostic page or size report: never fetched by the game.
    Host,
    /// Licence notices and credits: never fetched by the game.
    Notice,
    /// A content pack the game fetches at startup (assets phase).
    EagerPack,
    /// A content pack the game fetches later (assets phase).
    LazyPack,
}

impl FileRole {
    /// Whether a client that selected `variant` fetches this file before the game is playable.
    #[must_use]
    pub fn eager_for(&self, variant: VariantName) -> bool {
        match self {
            Self::Bootstrap | Self::EagerPack => true,
            Self::Glue(v) | Self::Wasm(v) => *v == variant,
            Self::Encoded { .. } | Self::Host | Self::Notice | Self::LazyPack => false,
        }
    }

    /// Whether the file is part of the content a client running `variant` can ever fetch.
    #[must_use]
    pub fn content_for(&self, variant: VariantName) -> bool {
        self.eager_for(variant) || matches!(self, Self::LazyPack)
    }
}

/// One shipped file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileRecord {
    /// Package-relative path with `/` separators.
    pub path: String,
    /// What the file is for.
    pub role: FileRole,
    /// Size on disk.
    pub bytes: u64,
    /// gzip (level 9) size.
    pub gzip_bytes: u64,
    /// Brotli quality 11 size, or null when no Brotli encoder was available (dev only).
    pub brotli_bytes: Option<u64>,
    /// BLAKE3 hex of the bytes.
    pub blake3: String,
}

impl FileRecord {
    /// Bytes a client transfers for this file: the Brotli q11 size when measured (spec 141
    /// § 2.2), else the gzip size (development packages without a Brotli encoder). A page pack's
    /// chunk file has no encoded copy, so it transfers at its size on disk.
    #[must_use]
    pub fn transfer_bytes(&self) -> u64 {
        if is_chunk_file(&self.path) {
            return self.bytes;
        }
        self.brotli_bytes.unwrap_or(self.gzip_bytes)
    }
}

/// A content pack reference (assets phase, W04). Packs keep their own frozen formats; the web
/// manifest only names and hashes them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackRef {
    /// Package-relative path under `packs/`.
    pub path: String,
    /// BLAKE3 hex of the pack.
    pub blake3: String,
    /// Size on disk.
    pub bytes: u64,
}

/// A budgeted quantity (spec 141 § 2.2 table).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetItem {
    /// Selected wasm + glue + bootstrap, transferred.
    StartupWasm,
    /// The generated bootstrap, raw bytes.
    Bootstrap,
    /// Every eagerly fetched file of a variant, transferred.
    FirstPlayable,
    /// Every file a client of a variant can fetch, transferred.
    CompleteContent,
    /// Initial linear memory.
    InitialMemory,
    /// Maximum linear memory.
    MaximumMemory,
}

impl BudgetItem {
    /// Every item, in report order.
    pub const ALL: [BudgetItem; 6] = [
        Self::StartupWasm,
        Self::Bootstrap,
        Self::FirstPlayable,
        Self::CompleteContent,
        Self::InitialMemory,
        Self::MaximumMemory,
    ];

    /// The `[web.budgets]` key that overrides this item, or `None` when it cannot be overridden
    /// (the bootstrap limit belongs to ADR-11301's platform-resource rule).
    #[must_use]
    pub fn override_key(self) -> Option<&'static str> {
        match self {
            Self::StartupWasm => Some("startup_wasm_mib"),
            Self::Bootstrap => None,
            Self::FirstPlayable => Some("first_playable_mib"),
            Self::CompleteContent => Some("complete_content_mib"),
            Self::InitialMemory => Some("initial_memory_mib"),
            Self::MaximumMemory => Some("maximum_memory_mib"),
        }
    }

    /// Default (target, hard limit) in bytes.
    #[must_use]
    pub fn defaults(self) -> (u64, u64) {
        match self {
            Self::StartupWasm => (8 * MIB, 16 * MIB),
            Self::Bootstrap => (4 * KIB, 8 * KIB),
            Self::FirstPlayable => (24 * MIB, 32 * MIB),
            Self::CompleteContent => (96 * MIB, 128 * MIB),
            Self::InitialMemory => (64 * MIB, 128 * MIB),
            Self::MaximumMemory => (512 * MIB, 512 * MIB),
        }
    }

    /// Snake-case name, as in the manifest.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::StartupWasm => "startup_wasm",
            Self::Bootstrap => "bootstrap",
            Self::FirstPlayable => "first_playable",
            Self::CompleteContent => "complete_content",
            Self::InitialMemory => "initial_memory",
            Self::MaximumMemory => "maximum_memory",
        }
    }
}

/// One budget limit and where it came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetLimit {
    /// The item.
    pub item: BudgetItem,
    /// Target in bytes (a miss warns).
    pub target: u64,
    /// Hard limit in bytes (a miss fails staging).
    pub limit: u64,
    /// `default`, or `Regia.toml [web.budgets] <key> = <MiB>` when the project overrode it.
    pub source: String,
}

/// One measurement against a limit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetMeasure {
    /// The item.
    pub item: BudgetItem,
    /// The variant measured, or null for variant-independent items (the bootstrap).
    pub variant: Option<VariantName>,
    /// Measured bytes.
    pub measured: u64,
    /// The hard limit it was checked against.
    pub limit: u64,
    /// Whether the measurement is within the target.
    pub within_target: bool,
    /// Whether the measurement is within the hard limit.
    pub within_limit: bool,
    /// Paths that make up the measurement (empty for memory items).
    pub files: Vec<String>,
}

/// Limits plus measurements, as recorded in the manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetRecord {
    /// Limits in [`BudgetItem::ALL`] order.
    pub limits: Vec<BudgetLimit>,
    /// Measurements: per present variant, plus the bootstrap once.
    pub measures: Vec<BudgetMeasure>,
}

/// `[web]` in `Regia.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebConfig {
    /// Origins the game may contact (`https://host[:port]` or `wss://host[:port]`).
    #[serde(default)]
    pub endpoints: Vec<String>,
    /// Budget overrides in MiB.
    #[serde(default)]
    pub budgets: BudgetOverrides,
    /// `[web.page]`: the cooked scene a page pack ships.
    #[serde(default)]
    pub page: Option<PageConfig>,
}

/// `[web.budgets]`: explicit project budgets in whole MiB. Every override is printed in the size
/// report and recorded in the manifest (spec 141 § 2.2: no silent escalation).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetOverrides {
    /// Hard limit for selected wasm + glue + bootstrap, transferred.
    pub startup_wasm_mib: Option<u64>,
    /// Hard limit for the first playable closure, transferred.
    pub first_playable_mib: Option<u64>,
    /// Hard limit for the complete content, transferred.
    pub complete_content_mib: Option<u64>,
    /// Hard limit for initial linear memory.
    pub initial_memory_mib: Option<u64>,
    /// Hard limit for maximum linear memory.
    pub maximum_memory_mib: Option<u64>,
}

impl BudgetOverrides {
    fn get(&self, item: BudgetItem) -> Option<u64> {
        match item {
            BudgetItem::StartupWasm => self.startup_wasm_mib,
            BudgetItem::Bootstrap => None,
            BudgetItem::FirstPlayable => self.first_playable_mib,
            BudgetItem::CompleteContent => self.complete_content_mib,
            BudgetItem::InitialMemory => self.initial_memory_mib,
            BudgetItem::MaximumMemory => self.maximum_memory_mib,
        }
    }
}

/// An error of the web packager. The message starts with a stable lowercase code
/// (`web_budget_exceeded: ...`), the convention of every packaging refusal.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{code}: {detail}")]
pub struct WebPackageError {
    /// Stable code (documented on `book/agents/web-games.md`).
    pub code: &'static str,
    /// Human-readable detail.
    pub detail: String,
}

impl WebPackageError {
    /// A new error.
    #[must_use]
    pub fn new(code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
        }
    }
}

/// Reads `[web]` from the text of a `Regia.toml`. A missing table is the default; unknown keys
/// and a zero or out-of-range budget are refused (`web_config_invalid`).
pub fn web_config_from_regia_toml(text: &str) -> Result<WebConfig, WebPackageError> {
    #[derive(Deserialize)]
    struct Root {
        #[serde(default)]
        web: Option<toml::Value>,
    }
    let root: Root = toml::from_str(text)
        .map_err(|e| WebPackageError::new("web_config_invalid", format!("Regia.toml: {}", e.message())))?;
    let Some(web) = root.web else {
        return Ok(WebConfig::default());
    };
    let config: WebConfig = web.try_into().map_err(|e: toml::de::Error| {
        WebPackageError::new("web_config_invalid", format!("[web]: {}", e.message()))
    })?;
    for item in BudgetItem::ALL {
        if let (Some(key), Some(mib)) = (item.override_key(), config.budgets.get(item))
            && (mib == 0 || mib > 64 * 1024)
        {
            return Err(WebPackageError::new(
                "web_config_invalid",
                format!("[web.budgets] {key} = {mib}: give whole MiB between 1 and 65536"),
            ));
        }
    }
    let mut seen = std::collections::BTreeSet::new();
    for endpoint in &config.endpoints {
        validate_endpoint(endpoint)?;
        if !seen.insert(endpoint.as_str()) {
            return Err(WebPackageError::new(
                "web_config_invalid",
                format!("[web] endpoints lists {endpoint} twice"),
            ));
        }
    }
    if let Some(page) = &config.page {
        page.sources()?;
    }
    Ok(config)
}

/// An endpoint is an origin: `https://` or `wss://`, a host, an optional port, nothing else.
fn validate_endpoint(endpoint: &str) -> Result<(), WebPackageError> {
    let bad = |why: &str| {
        WebPackageError::new(
            "web_config_invalid",
            format!("[web] endpoint {endpoint:?}: {why} (write an origin such as https://play.example.com)"),
        )
    };
    let rest = endpoint
        .strip_prefix("https://")
        .or_else(|| endpoint.strip_prefix("wss://"))
        .ok_or_else(|| bad("only https:// and wss:// origins are allowed"))?;
    let (host, port) = match rest.rsplit_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (rest, None),
    };
    if host.is_empty()
        || !host
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-')
    {
        return Err(bad("the host must be lowercase letters, digits, dots and dashes"));
    }
    if let Some(port) = port
        && !matches!(port.parse::<u16>(), Ok(p) if p != 0)
    {
        return Err(bad("the port must be 1-65535"));
    }
    Ok(())
}

/// The effective limits: defaults, replaced by any project override.
#[must_use]
pub fn budget_limits(overrides: &BudgetOverrides) -> Vec<BudgetLimit> {
    BudgetItem::ALL
        .iter()
        .map(|&item| {
            let (target, limit) = item.defaults();
            match (item.override_key(), overrides.get(item)) {
                (Some(key), Some(mib)) => BudgetLimit {
                    item,
                    target: target.min(mib * MIB),
                    limit: mib * MIB,
                    source: format!("Regia.toml [web.budgets] {key} = {mib}"),
                },
                _ => BudgetLimit {
                    item,
                    target,
                    limit,
                    source: "default".to_owned(),
                },
            }
        })
        .collect()
}

/// Measures every budget item: each present variant separately (a client downloads one wasm
/// variant, never both), counting every file that variant fetches eagerly. Absent variants are
/// not measured.
#[must_use]
pub fn measure_budgets(
    files: &[FileRecord],
    variants: &[Variant],
    limits: &[BudgetLimit],
) -> Vec<BudgetMeasure> {
    let limit_of = |item: BudgetItem| {
        limits
            .iter()
            .find(|l| l.item == item)
            .map_or_else(|| item.defaults(), |l| (l.target, l.limit))
    };
    let measure = |item: BudgetItem, variant: Option<VariantName>, measured: u64, files: Vec<String>| {
        let (target, limit) = limit_of(item);
        BudgetMeasure {
            item,
            variant,
            measured,
            limit,
            within_target: measured <= target,
            within_limit: measured <= limit,
            files,
        }
    };
    let mut out = Vec::new();
    let bootstrap: Vec<&FileRecord> = files.iter().filter(|f| f.role == FileRole::Bootstrap).collect();
    out.push(measure(
        BudgetItem::Bootstrap,
        None,
        bootstrap.iter().map(|f| f.bytes).sum(),
        bootstrap.iter().map(|f| f.path.clone()).collect(),
    ));
    for variant in variants {
        let VariantState::Present {
            initial_memory,
            maximum_memory,
            ..
        } = &variant.state
        else {
            continue;
        };
        let name = variant.name;
        let sum = |pick: &dyn Fn(&FileRole) -> bool| {
            let chosen: Vec<&FileRecord> = files.iter().filter(|f| pick(&f.role)).collect();
            (
                chosen.iter().map(|f| f.transfer_bytes()).sum::<u64>(),
                chosen.iter().map(|f| f.path.clone()).collect::<Vec<_>>(),
            )
        };
        let (bytes, paths) = sum(&|role| {
            matches!(role, FileRole::Bootstrap)
                || matches!(role, FileRole::Glue(v) | FileRole::Wasm(v) if *v == name)
        });
        out.push(measure(BudgetItem::StartupWasm, Some(name), bytes, paths));
        let (bytes, paths) = sum(&|role| role.eager_for(name));
        out.push(measure(BudgetItem::FirstPlayable, Some(name), bytes, paths));
        let (bytes, paths) = sum(&|role| role.content_for(name));
        out.push(measure(BudgetItem::CompleteContent, Some(name), bytes, paths));
        out.push(measure(
            BudgetItem::InitialMemory,
            Some(name),
            *initial_memory,
            Vec::new(),
        ));
        // No declared maximum means the module may grow to the 4 GiB wasm32 ceiling.
        let maximum = maximum_memory.unwrap_or(65_536 * WASM_PAGE);
        out.push(measure(
            BudgetItem::MaximumMemory,
            Some(name),
            maximum,
            Vec::new(),
        ));
    }
    out
}

/// Fails with `web_budget_exceeded` naming every measurement over its hard limit.
pub fn check_budgets(measures: &[BudgetMeasure]) -> Result<(), WebPackageError> {
    let over: Vec<String> = measures
        .iter()
        .filter(|m| !m.within_limit)
        .map(|m| {
            format!(
                "{}{} {} B > {} B",
                m.item.name(),
                m.variant.map(|v| format!(" ({})", v.dir())).unwrap_or_default(),
                m.measured,
                m.limit
            )
        })
        .collect();
    if over.is_empty() {
        Ok(())
    } else {
        Err(WebPackageError::new(
            "web_budget_exceeded",
            format!(
                "{}; raise a content or memory budget explicitly in Regia.toml [web.budgets] if intended",
                over.join("; ")
            ),
        ))
    }
}

/// The human-readable size report (`host/size-report.txt`, also printed). Deterministic.
#[must_use]
pub fn size_report(manifest_files: &[FileRecord], budgets: &BudgetRecord) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "Regia web package size report ({WEB_PACKAGE_SCHEMA})");
    let _ = writeln!(
        out,
        "Transfer = Brotli q11 when measured, else gzip -9; MiB = 1,048,576 bytes."
    );
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "{:<36} {:>12} {:>12} {:>12}",
        "file", "raw", "gzip", "brotli"
    );
    for file in manifest_files {
        let _ = writeln!(
            out,
            "{:<36} {:>12} {:>12} {:>12}",
            file.path,
            file.bytes,
            file.gzip_bytes,
            file.brotli_bytes
                .map_or_else(|| "-".to_owned(), |b| b.to_string())
        );
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "Budget limits:");
    for limit in &budgets.limits {
        let _ = writeln!(
            out,
            "  {:<18} target {:>12} limit {:>12}  ({})",
            limit.item.name(),
            limit.target,
            limit.limit,
            limit.source
        );
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "Measurements:");
    for m in &budgets.measures {
        let verdict = if !m.within_limit {
            "OVER LIMIT"
        } else if !m.within_target {
            "over target"
        } else {
            "ok"
        };
        let _ = writeln!(
            out,
            "  {:<18} {:<9} {:>12} / {:>12}  {verdict}",
            m.item.name(),
            m.variant.map_or("-", VariantName::dir),
            m.measured,
            m.limit
        );
    }
    out
}

/// BLAKE3 hex of `bytes`.
#[must_use]
pub fn blake3_hex(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

/// gzip level 9 size of `bytes`.
pub fn gzip_len(bytes: &[u8]) -> std::io::Result<u64> {
    Ok(gzip(bytes)?.len() as u64)
}

/// gzip level 9 encoding of `bytes` (no file name, zero mtime: reproducible).
pub fn gzip(bytes: &[u8]) -> std::io::Result<Vec<u8>> {
    use std::io::Write as _;
    let mut encoder = flate2::GzBuilder::new()
        .mtime(0)
        .write(Vec::new(), flate2::Compression::best());
    encoder.write_all(bytes)?;
    encoder.finish()
}

/// The build id: BLAKE3 over `path NUL hash LF` of each record, in order, first 32 hex digits.
#[must_use]
pub fn build_id(files: &[FileRecord]) -> String {
    let mut hasher = blake3::Hasher::new();
    for file in files {
        hasher.update(file.path.as_bytes());
        hasher.update(&[0]);
        hasher.update(file.blake3.as_bytes());
        hasher.update(b"\n");
    }
    hasher.finalize().to_hex()[..32].to_owned()
}

/// Escapes text for an HTML text node or a double-quoted attribute.
fn html_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// The generated bootstrap (`index.html`). A platform resource under ADR-11301: it checks that
/// WebAssembly exists, imports the single variant's glue, instantiates `single/game.wasm` and
/// calls the game's exported `start_web(canvas, "auto", 0)`. It holds no game, asset or network
/// logic. The threaded selection joins in W07; until then there is nothing to choose.
#[must_use]
pub fn bootstrap_html(title: &str) -> String {
    let title = html_escape(title);
    format!(
        r#"<!doctype html>
<html lang="en"><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>{title}</title>
<style>html,body{{margin:0;height:100%;background:#000}}canvas{{display:block;width:100vw;height:100vh}}#status{{position:fixed;left:1em;bottom:1em;color:#ddd;font:14px system-ui,sans-serif}}</style>
<canvas id="game" width="1280" height="720"></canvas><p id="status">Loading…</p>
<script type="module">
const s = document.getElementById('status');
if (typeof WebAssembly !== 'object') {{ s.textContent = 'This browser cannot run WebAssembly.'; }}
else try {{
  const m = await import('./single/game.js');
  await m.default({{ module_or_path: new URL('./single/game.wasm', import.meta.url) }});
  s.hidden = true;
  await m.{GAME_ENTRY_EXPORT}(document.getElementById('game'), 'auto', 0);
}} catch (e) {{ s.hidden = false; s.textContent = 'Could not start: ' + e; }}
</script>
</html>
"#
    )
}

/// The diagnostic page (`host/diagnostics.html`): reports the page's isolation, SAB, worker and
/// WebGPU availability and the headers the host actually sends for the bootstrap and the single
/// variant. The game never loads it. A platform resource under ADR-11301.
#[must_use]
pub fn diagnostics_html() -> String {
    r#"<!doctype html>
<html lang="en"><meta charset="utf-8"><title>Regia web host check</title>
<pre id="out">Checking…</pre>
<script type="module">
const rows = [
  ['protocol', location.protocol + (location.protocol === 'https:' || location.hostname === 'localhost' || location.hostname === '127.0.0.1' ? ' (ok)' : ' (HTTPS required outside localhost)')],
  ['crossOriginIsolated', String(self.crossOriginIsolated === true)],
  ['SharedArrayBuffer', String(typeof SharedArrayBuffer === 'function')],
  ['Worker', String(typeof Worker === 'function')],
  ['WebGPU', String('gpu' in navigator)],
];
const want = { '../index.html': 'text/html', '../single/game.js': 'text/javascript', '../single/game.wasm': 'application/wasm' };
for (const [p, type] of Object.entries(want)) {
  try {
    const r = await fetch(p, { cache: 'no-store' });
    const h = (n) => r.headers.get(n) || '-';
    const ok = r.ok && h('content-type').startsWith(type);
    rows.push([p, `${r.status} ${ok ? 'ok' : 'WRONG (want ' + type + ')'} type=${h('content-type')} encoding=${h('content-encoding')} cache=${h('cache-control')} coop=${h('cross-origin-opener-policy')} coep=${h('cross-origin-embedder-policy')}`]);
    await r.body?.cancel();
  } catch (e) { rows.push([p, 'failed: ' + e]); }
}
rows.push(['note', 'COOP same-origin + COEP require-corp matter only for the threaded variant, which this package does not contain.']);
document.getElementById('out').textContent = rows.map((r) => r.join(': ')).join('\n');
</script>
</html>
"#
    .to_owned()
}

/// The diagnostic page of a page pack: [`diagnostics_html`], which also marks a page that is not
/// cross-origin isolated and a file without an isolation header as wrong.
#[must_use]
pub fn isolated_diagnostics_html() -> String {
    let isolation = ISOLATION_HEADERS
        .iter()
        .map(|(name, value)| format!("['{}', '{value}']", name.to_ascii_lowercase()))
        .collect::<Vec<_>>()
        .join(", ");
    diagnostics_html()
        .replace(
            "String(self.crossOriginIsolated === true)",
            "self.crossOriginIsolated === true ? 'true' : 'false WRONG (see the rows below)'",
        )
        .replace(
            "const want = { ",
            &format!("const isolation = [{isolation}];\nconst want = {{ '../regia-web-scene.json': 'application/json', "),
        )
        .replace(
            "coep=${h('cross-origin-embedder-policy')}`",
            "coep=${h('cross-origin-embedder-policy')} corp=${h('cross-origin-resource-policy')}${isolation.filter(([n, v]) => h(n) !== v).map(([n, v]) => ` WRONG (want ${n}: ${v})`).join('')}`",
        )
        .replace(
            "COOP same-origin + COEP require-corp matter only for the threaded variant, which this package does not contain.",
            "Every file of this package needs the three Cross-Origin headers in host/_headers.",
        )
}

/// One header rule of the generated recipes: a path pattern (`/index.html`, `/single/*`,
/// `/*.wasm`) and the headers a host must send for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeaderRule {
    /// Pattern: an exact path, a `/dir/*` prefix or a `/*.ext` suffix.
    pub pattern: String,
    /// Header name/value pairs.
    pub headers: Vec<(String, String)>,
}

impl HeaderRule {
    fn new(pattern: &str, headers: &[(&str, &str)]) -> Self {
        Self {
            pattern: pattern.to_owned(),
            headers: headers
                .iter()
                .map(|(n, v)| ((*n).to_owned(), (*v).to_owned()))
                .collect(),
        }
    }

    /// Whether `path` (package-relative, leading `/`) matches the pattern.
    #[must_use]
    pub fn matches(&self, path: &str) -> bool {
        if let Some(ext) = self.pattern.strip_prefix("/*") {
            path.ends_with(ext)
        } else if let Some(prefix) = self.pattern.strip_suffix('*') {
            path.starts_with(prefix)
        } else {
            path == self.pattern
        }
    }
}

/// Content type of a package path by its final extension (before any encoding suffix).
#[must_use]
pub fn content_type(path: &str) -> &'static str {
    let base = path
        .strip_suffix(".br")
        .or_else(|| path.strip_suffix(".gz"))
        .unwrap_or(path);
    match base.rsplit_once('.').map(|(_, ext)| ext) {
        Some("wasm") => "application/wasm",
        Some("js") => "text/javascript; charset=utf-8",
        Some("html") => "text/html; charset=utf-8",
        Some("json") => "application/json",
        Some("txt" | "conf" | "md") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// The header rules of a package (spec 141 § 2.3). Later rules add to earlier ones; a header
/// named twice takes the later value. Unhashed files are revalidated (`no-cache`); `packs/`
/// names are content hashes and are immutable. Isolation headers are not part of a package
/// without the threaded variant: COOP/COEP stay a commented block in the recipes.
#[must_use]
pub fn header_rules() -> Vec<HeaderRule> {
    vec![
        HeaderRule::new(
            "/*",
            &[
                ("X-Content-Type-Options", "nosniff"),
                ("Cache-Control", "no-cache"),
            ],
        ),
        HeaderRule::new("/*.wasm", &[("Content-Type", "application/wasm")]),
        HeaderRule::new("/*.js", &[("Content-Type", "text/javascript; charset=utf-8")]),
        HeaderRule::new("/*.html", &[("Content-Type", "text/html; charset=utf-8")]),
        HeaderRule::new("/*.json", &[("Content-Type", "application/json")]),
        HeaderRule::new(
            "/*.wasm.br",
            &[
                ("Content-Type", "application/wasm"),
                ("Content-Encoding", "br"),
                ("Vary", "Accept-Encoding"),
            ],
        ),
        HeaderRule::new(
            "/*.wasm.gz",
            &[
                ("Content-Type", "application/wasm"),
                ("Content-Encoding", "gzip"),
                ("Vary", "Accept-Encoding"),
            ],
        ),
        HeaderRule::new(
            "/*.js.br",
            &[
                ("Content-Type", "text/javascript; charset=utf-8"),
                ("Content-Encoding", "br"),
                ("Vary", "Accept-Encoding"),
            ],
        ),
        HeaderRule::new(
            "/*.js.gz",
            &[
                ("Content-Type", "text/javascript; charset=utf-8"),
                ("Content-Encoding", "gzip"),
                ("Vary", "Accept-Encoding"),
            ],
        ),
        HeaderRule::new(
            "/packs/*",
            &[("Cache-Control", "public, max-age=31536000, immutable")],
        ),
    ]
}

/// Headers a host following `rules` sends for `path` (leading `/`), names compared without case.
#[must_use]
pub fn headers_for(rules: &[HeaderRule], path: &str) -> BTreeMap<String, String> {
    let mut out: BTreeMap<String, String> = BTreeMap::new();
    for rule in rules.iter().filter(|r| r.matches(path)) {
        for (name, value) in &rule.headers {
            out.insert(name.to_ascii_lowercase(), value.clone());
        }
    }
    out
}

/// Renders the rules as a `_headers` file (the path-block format several static hosts read).
#[must_use]
pub fn render_headers_file(rules: &[HeaderRule]) -> String {
    let mut out = String::from(
        "# Generated by `regia package --target web` (regia.web_package/1). Copy to the site root as\n\
         # `_headers` on hosts that read this format. Serve over HTTPS outside localhost.\n",
    );
    out.push_str(if is_isolated(rules) {
        "# The Cross-Origin-* headers isolate the page: send them with every file and with /.\n"
    } else {
        "# Threaded variant only (absent in this package): add to the entry document\n\
         #   Cross-Origin-Opener-Policy: same-origin\n\
         #   Cross-Origin-Embedder-Policy: require-corp\n"
    });
    for rule in rules {
        let _ = writeln!(out, "{}", rule.pattern);
        for (name, value) in &rule.headers {
            let _ = writeln!(out, "  {name}: {value}");
        }
    }
    out
}

/// Parses a `_headers` file back into rules (comments and blank lines skipped). Used by the
/// resource check to prove the written recipe says what [`header_rules`] says.
pub fn parse_headers_file(text: &str) -> Result<Vec<HeaderRule>, WebPackageError> {
    let mut rules: Vec<HeaderRule> = Vec::new();
    for (n, line) in text.lines().enumerate() {
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        if let Some(header) = line.strip_prefix("  ") {
            let rule = rules.last_mut().ok_or_else(|| {
                WebPackageError::new(
                    "web_headers_invalid",
                    format!("line {}: header before any path", n + 1),
                )
            })?;
            let (name, value) = header.split_once(": ").ok_or_else(|| {
                WebPackageError::new(
                    "web_headers_invalid",
                    format!("line {}: expected `Name: value`", n + 1),
                )
            })?;
            rule.headers.push((name.to_owned(), value.to_owned()));
        } else if line.starts_with('/') {
            rules.push(HeaderRule {
                pattern: line.to_owned(),
                headers: Vec::new(),
            });
        } else {
            return Err(WebPackageError::new(
                "web_headers_invalid",
                format!("line {}: expected a /path or an indented header", n + 1),
            ));
        }
    }
    Ok(rules)
}

/// Computes the merged headers for a representative path using the same rule union as
/// [`headers_for`] (later matching rules win, case-insensitive on header name) and ensures
/// `Vary: Accept-Encoding` is present.
fn nginx_headers_for(rules: &[HeaderRule], representative_path: &str) -> BTreeMap<String, String> {
    let mut by_lower: BTreeMap<String, (String, String)> = BTreeMap::new();
    for rule in rules.iter().filter(|r| r.matches(representative_path)) {
        for (name, value) in &rule.headers {
            by_lower.insert(name.to_ascii_lowercase(), (name.clone(), value.clone()));
        }
    }
    by_lower
        .entry("vary".to_owned())
        .or_insert_with(|| ("Vary".to_owned(), "Accept-Encoding".to_owned()));
    by_lower.into_values().collect()
}

fn write_nginx_headers(out: &mut String, indent: &str, headers: &BTreeMap<String, String>) {
    for (name, value) in headers {
        if name.eq_ignore_ascii_case("content-type") {
            // For direct .br/.gz requests the extension is not in the MIME map.
            let _ = writeln!(out, "{indent}default_type \"{value}\";");
        } else {
            let _ = writeln!(out, "{indent}add_header {name} \"{value}\" always;");
        }
    }
}

/// Renders the rules as an nginx `server` fragment.
///
/// Prefix locations (`location ^~ /packs/`) stop nginx from evaluating sibling regex locations,
/// so every suffix rule is also emitted as a nested regex location inside each prefix location
/// with the full union of matching rules (ADR-11666). That keeps `Content-Encoding` and the
/// original MIME type (`default_type`) alongside immutable caching on direct compressed pack
/// requests such as `/packs/<hash>.wasm.br`.
#[must_use]
pub fn render_nginx(rules: &[HeaderRule]) -> String {
    let mut out = String::from(
        "# Generated by `regia package --target web` (regia.web_package/1): an nginx server fragment.\n\
         # Serve over HTTPS outside localhost. gzip_static/brotli_static serve the shipped .gz/.br\n\
         # files with Content-Encoding (brotli_static needs the ngx_brotli module).\n",
    );
    let isolated = is_isolated(rules);
    out.push_str(if isolated {
        "# The Cross-Origin-* headers isolate the page: every location sends them.\n"
    } else {
        "# Threaded variant only (absent in this package):\n\
         #   add_header Cross-Origin-Opener-Policy same-origin always;\n\
         #   add_header Cross-Origin-Embedder-Policy require-corp always;\n"
    });
    out.push_str(
        "types { application/wasm wasm; text/javascript js; text/html html; application/json json; }\n\
         gzip_static on;\n\
         brotli_static on;\n\
         add_header Vary Accept-Encoding always;\n",
    );
    let mut suffixes: Vec<&str> = Vec::new();
    let mut prefixes: Vec<&str> = Vec::new();
    let mut exacts: Vec<&str> = Vec::new();
    for rule in rules {
        if rule.pattern == "/*" {
            continue;
        }
        if let Some(ext) = rule.pattern.strip_prefix("/*") {
            if !suffixes.contains(&ext) {
                suffixes.push(ext);
            }
        } else if let Some(prefix) = rule.pattern.strip_suffix('*') {
            if !prefixes.contains(&prefix) {
                prefixes.push(prefix);
            }
        } else if !exacts.contains(&rule.pattern.as_str()) {
            exacts.push(rule.pattern.as_str());
        }
    }
    // nginx picks the first matching regex; check longer/more-specific suffixes first.
    suffixes.sort_by_key(|ext| std::cmp::Reverse(ext.len()));

    for ext in &suffixes {
        let headers = nginx_headers_for(rules, &format!("/__regia_file{ext}"));
        let _ = writeln!(out, "location ~* {}$ {{", regex_escape(ext));
        write_nginx_headers(&mut out, "    ", &headers);
        let _ = writeln!(out, "}}");
    }
    for prefix in &prefixes {
        let base_headers = nginx_headers_for(rules, &format!("{prefix}__regia_file"));
        let _ = writeln!(out, "location ^~ {prefix} {{");
        write_nginx_headers(&mut out, "    ", &base_headers);
        for ext in &suffixes {
            let nested_headers = nginx_headers_for(rules, &format!("{prefix}__regia_file{ext}"));
            let _ = writeln!(out, "    location ~* {}$ {{", regex_escape(ext));
            write_nginx_headers(&mut out, "        ", &nested_headers);
            let _ = writeln!(out, "    }}");
        }
        let _ = writeln!(out, "}}");
    }
    for exact in &exacts {
        let headers = nginx_headers_for(rules, exact);
        let _ = writeln!(out, "location = {exact} {{");
        write_nginx_headers(&mut out, "    ", &headers);
        let _ = writeln!(out, "}}");
    }
    out.push_str(
        "add_header X-Content-Type-Options nosniff always;\nadd_header Cache-Control no-cache always;\n",
    );
    if isolated {
        for (name, value) in ISOLATION_HEADERS {
            let _ = writeln!(out, "add_header {name} {value} always;");
        }
    }
    out
}

fn regex_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len() * 2);
    for c in text.chars() {
        if !c.is_ascii_alphanumeric() {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Checks the rules against every shipped file: `.wasm` as `application/wasm`, scripts and
/// documents with their types, every pre-compressed copy with the original's type, its
/// `Content-Encoding` and `Vary: Accept-Encoding`, and nothing cached immutably unless it lives
/// under `packs/`. Returns every problem (`web_headers_invalid`).
pub fn check_header_rules(rules: &[HeaderRule], files: &[FileRecord]) -> Result<(), WebPackageError> {
    let mut problems = Vec::new();
    for file in files {
        let path = format!("/{}", file.path);
        let headers = headers_for(rules, &path);
        let want_type = content_type(&file.path);
        let got_type = headers.get("content-type").map(String::as_str).unwrap_or("");
        let typed = matches!(
            want_type,
            "application/wasm"
                | "text/javascript; charset=utf-8"
                | "text/html; charset=utf-8"
                | "application/json"
        );
        if typed && got_type != want_type {
            problems.push(format!("{path}: Content-Type {got_type:?}, want {want_type:?}"));
        }
        if let FileRole::Encoded { encoding, .. } = &file.role {
            if headers.get("content-encoding") != Some(encoding) {
                problems.push(format!("{path}: Content-Encoding must be {encoding}"));
            }
            if headers.get("vary").map(String::as_str) != Some("Accept-Encoding") {
                problems.push(format!("{path}: Vary: Accept-Encoding missing"));
            }
        } else if headers.contains_key("content-encoding") {
            problems.push(format!(
                "{path}: an unencoded file must not claim a Content-Encoding"
            ));
        }
        let cache = headers.get("cache-control").map(String::as_str).unwrap_or("");
        if cache.contains("immutable") && !file.path.starts_with("packs/") {
            problems.push(format!("{path}: unhashed file cached as immutable"));
        }
        if headers.get("x-content-type-options").map(String::as_str) != Some("nosniff") {
            problems.push(format!("{path}: X-Content-Type-Options: nosniff missing"));
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(WebPackageError::new("web_headers_invalid", problems.join("; ")))
    }
}

/// What a wasm module declares that the packager checks: custom sections, exports, imports and
/// its linear memory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WasmSummary {
    /// Names of custom sections (`name`, `.debug_info`, `producers`, ...), in order.
    pub custom_sections: Vec<String>,
    /// Export names.
    pub exports: Vec<String>,
    /// `module.name` of each import.
    pub imports: Vec<String>,
    /// Initial memory in pages, when the module defines or imports one.
    pub memory_initial_pages: Option<u64>,
    /// Maximum memory in pages, when declared.
    pub memory_maximum_pages: Option<u64>,
    /// Whether the memory is shared (threads proposal).
    pub memory_shared: bool,
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn err(&self, what: &str) -> WebPackageError {
        WebPackageError::new("web_wasm_invalid", format!("{what} at byte {}", self.at))
    }

    fn byte(&mut self) -> Result<u8, WebPackageError> {
        let b = *self
            .bytes
            .get(self.at)
            .ok_or_else(|| self.err("unexpected end"))?;
        self.at += 1;
        Ok(b)
    }

    fn leb(&mut self, max_bits: u32) -> Result<u64, WebPackageError> {
        let mut value = 0u64;
        let mut shift = 0u32;
        loop {
            let b = self.byte()?;
            if shift >= max_bits {
                return Err(self.err("LEB128 too long"));
            }
            value |= u64::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                return Ok(value);
            }
            shift += 7;
        }
    }

    fn u32(&mut self) -> Result<u64, WebPackageError> {
        self.leb(35)
    }

    fn take(&mut self, len: u64) -> Result<&'a [u8], WebPackageError> {
        let len = usize::try_from(len).map_err(|_| self.err("length overflow"))?;
        let end = self
            .at
            .checked_add(len)
            .ok_or_else(|| self.err("length overflow"))?;
        let slice = self
            .bytes
            .get(self.at..end)
            .ok_or_else(|| self.err("length past end"))?;
        self.at = end;
        Ok(slice)
    }

    fn name(&mut self) -> Result<String, WebPackageError> {
        let len = self.u32()?;
        let bytes = self.take(len)?;
        String::from_utf8(bytes.to_vec()).map_err(|_| self.err("name is not UTF-8"))
    }

    /// Memory limits: flags, initial, optional maximum. Returns (initial, maximum, shared).
    fn limits(&mut self) -> Result<(u64, Option<u64>, bool), WebPackageError> {
        let flags = self.byte()?;
        if flags > 0x07 {
            return Err(self.err("unknown memory limits flags"));
        }
        let bits = if flags & 0x04 != 0 { 70 } else { 35 };
        let initial = self.leb(bits)?;
        let maximum = if flags & 0x01 != 0 {
            Some(self.leb(bits)?)
        } else {
            None
        };
        Ok((initial, maximum, flags & 0x02 != 0))
    }
}

/// Reads the sections of a wasm module the packager checks. Other sections are skipped by size.
pub fn inspect_wasm(bytes: &[u8]) -> Result<WasmSummary, WebPackageError> {
    if bytes.get(..8) != Some(b"\0asm\x01\0\0\0".as_slice()) {
        return Err(WebPackageError::new(
            "web_wasm_invalid",
            "not a version-1 WebAssembly module",
        ));
    }
    let mut r = Reader { bytes, at: 8 };
    let mut summary = WasmSummary::default();
    while r.at < bytes.len() {
        let id = r.byte()?;
        let size = r.u32()?;
        let body = r.take(size)?;
        let mut s = Reader { bytes: body, at: 0 };
        match id {
            0 => summary.custom_sections.push(s.name()?),
            2 => {
                for _ in 0..s.u32()? {
                    let module = s.name()?;
                    let field = s.name()?;
                    summary.imports.push(format!("{module}.{field}"));
                    match s.byte()? {
                        0 => {
                            s.u32()?;
                        }
                        1 => {
                            s.byte()?;
                            s.limits()?;
                        }
                        2 => {
                            let (initial, maximum, shared) = s.limits()?;
                            summary.memory_initial_pages = Some(initial);
                            summary.memory_maximum_pages = maximum;
                            summary.memory_shared = shared;
                        }
                        3 => {
                            s.byte()?;
                            s.byte()?;
                        }
                        4 => {
                            s.byte()?;
                            s.u32()?;
                        }
                        _ => return Err(s.err("unknown import kind")),
                    }
                }
            }
            5 => {
                if s.u32()? > 0 {
                    let (initial, maximum, shared) = s.limits()?;
                    summary.memory_initial_pages = Some(initial);
                    summary.memory_maximum_pages = maximum;
                    summary.memory_shared = shared;
                }
            }
            7 => {
                for _ in 0..s.u32()? {
                    summary.exports.push(s.name()?);
                    s.byte()?;
                    s.u32()?;
                }
            }
            _ => {}
        }
    }
    Ok(summary)
}

/// Shipping checks on the optimized single-variant module and its glue: no symbol or debug
/// sections (`name`, `.debug_*`, `sourceMappingURL`, `external_debug_info`), no agent-bridge
/// export, import or glue text, the game entry exported, and an unshared linear memory (an
/// undeclared maximum is measured as 4 GiB by [`measure_budgets`]). Development packages skip the
/// symbol check (they may keep names).
pub fn check_wasm_resources(
    summary: &WasmSummary,
    glue: &str,
    shipping: bool,
) -> Result<(), WebPackageError> {
    let mut problems = Vec::new();
    if shipping {
        for section in &summary.custom_sections {
            if section == "name"
                || section.starts_with(".debug")
                || section == "sourceMappingURL"
                || section == "external_debug_info"
            {
                problems.push(format!(
                    "custom section {section:?} (symbols/debug info belong in development output)"
                ));
            }
        }
        if glue.contains("sourceMappingURL") {
            problems.push("glue references a source map".to_owned());
        }
        for marker in BRIDGE_MARKERS {
            if summary
                .exports
                .iter()
                .chain(&summary.imports)
                .any(|n| n.contains(marker))
                || glue.contains(marker)
            {
                problems.push(format!("development agent bridge marker {marker:?} present"));
            }
        }
    }
    if !glue.contains(&format!("export function {GAME_ENTRY_EXPORT}(")) {
        problems.push(format!(
            "glue does not export {GAME_ENTRY_EXPORT}(canvas, backend, frames)"
        ));
    }
    if !summary.exports.iter().any(|name| name == GAME_ENTRY_EXPORT) {
        problems.push(format!("module does not export {GAME_ENTRY_EXPORT}"));
    }
    if summary.memory_shared {
        problems.push("single variant declares shared memory".to_owned());
    }
    if summary.memory_initial_pages.is_none() {
        problems.push("module declares no linear memory".to_owned());
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(WebPackageError::new("web_resource_invalid", problems.join("; ")))
    }
}

/// Checks a staged directory against its manifest: every listed file exists with the recorded
/// size and hash, no unlisted file is present (besides the manifest), the build id matches,
/// absent variants have no files, the bootstrap stays under its hard limit, and a page pack's scene
/// index names exactly the chunk files that ship. `read` returns
/// the bytes of a package-relative path; `list` returns every package-relative file path.
pub fn verify_package(
    manifest: &WebPackageManifest,
    list: &[String],
    read: &dyn Fn(&str) -> std::io::Result<Vec<u8>>,
) -> Result<(), WebPackageError> {
    let mut problems = Vec::new();
    if manifest.schema != WEB_PACKAGE_SCHEMA || manifest.format_version != WEB_PACKAGE_FORMAT_VERSION {
        problems.push(format!(
            "schema {:?} v{} is not {WEB_PACKAGE_SCHEMA} v{WEB_PACKAGE_FORMAT_VERSION}",
            manifest.schema, manifest.format_version
        ));
    }
    let listed: std::collections::BTreeSet<&str> = manifest.files.iter().map(|f| f.path.as_str()).collect();
    for path in list {
        if path != MANIFEST_FILE && !listed.contains(path.as_str()) {
            problems.push(format!("{path}: not listed in the manifest"));
        }
    }
    for file in &manifest.files {
        match read(&file.path) {
            Ok(bytes) => {
                if bytes.len() as u64 != file.bytes || blake3_hex(&bytes) != file.blake3 {
                    problems.push(format!("{}: size or BLAKE3 differs from the manifest", file.path));
                }
            }
            Err(e) => problems.push(format!("{}: {e}", file.path)),
        }
    }
    if build_id(&manifest.files) != manifest.build_id {
        problems.push("build_id does not match the file records".to_owned());
    }
    for variant in &manifest.variants {
        if let VariantState::Absent { .. } = variant.state {
            let prefix = format!("{}/", variant.name.dir());
            if list.iter().any(|p| p.starts_with(&prefix)) {
                problems.push(format!("absent variant {} has files", variant.name.dir()));
            }
        }
    }
    if !manifest
        .variants
        .iter()
        .any(|v| v.name == VariantName::Single && matches!(v.state, VariantState::Present { .. }))
    {
        problems.push("the single variant is missing".to_owned());
    }
    let (_, bootstrap_limit) = BudgetItem::Bootstrap.defaults();
    if manifest
        .files
        .iter()
        .any(|f| f.role == FileRole::Bootstrap && f.bytes > bootstrap_limit)
    {
        problems.push(format!("bootstrap over {bootstrap_limit} bytes"));
    }
    problems.extend(page::scene_problems(&manifest.files, &manifest.packs, read));
    if problems.is_empty() {
        Ok(())
    } else {
        Err(WebPackageError::new("web_package_integrity", problems.join("; ")))
    }
}

/// Reads a manifest: the version is checked before the full parse so a newer manifest is
/// refused as newer (`web_package_newer`), not as malformed.
pub fn parse_manifest(text: &str) -> Result<WebPackageManifest, WebPackageError> {
    let peek: serde_json::Value = serde_json::from_str(text)
        .map_err(|e| WebPackageError::new("web_manifest_invalid", e.to_string()))?;
    let version = peek
        .get("format_version")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| WebPackageError::new("web_manifest_invalid", "format_version missing"))?;
    if version > u64::from(WEB_PACKAGE_FORMAT_VERSION) {
        return Err(WebPackageError::new(
            "web_package_newer",
            format!("manifest v{version} is newer than this engine's v{WEB_PACKAGE_FORMAT_VERSION}"),
        ));
    }
    if peek.get("schema").and_then(serde_json::Value::as_str) != Some(WEB_PACKAGE_SCHEMA) {
        return Err(WebPackageError::new(
            "web_manifest_invalid",
            format!("schema is not {WEB_PACKAGE_SCHEMA}"),
        ));
    }
    serde_json::from_value(peek).map_err(|e| WebPackageError::new("web_manifest_invalid", e.to_string()))
}

/// The manifest's version without a full parse (`regia upgrade-project`), or an error when the
/// file is not a web package manifest.
pub fn manifest_version(bytes: &[u8]) -> Result<Option<u32>, String> {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return Err("not JSON".to_owned());
    };
    if value.get("schema").and_then(serde_json::Value::as_str) != Some(WEB_PACKAGE_SCHEMA) {
        return Ok(None);
    }
    value
        .get("format_version")
        .and_then(serde_json::Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .map(Some)
        .ok_or_else(|| "format_version missing".to_owned())
}

/// Serializes a manifest: pretty JSON with a trailing newline, field order fixed by the types.
pub fn manifest_json(manifest: &WebPackageManifest) -> Result<String, WebPackageError> {
    let mut text = serde_json::to_string_pretty(manifest)
        .map_err(|e| WebPackageError::new("web_manifest_invalid", e.to_string()))?;
    text.push('\n');
    Ok(text)
}

/// Serde field and variant lists of the manifest (`cargo xtask check-formats`).
#[must_use]
pub fn web_package_schema_fingerprint() -> String {
    use regia_core::schema::{
        join_field_lists, serde_field_names, serde_variant_names, serde_variant_shapes,
    };
    join_field_lists(&[
        serde_field_names::<WebPackageManifest>(),
        serde_field_names::<GameEntry>(),
        serde_field_names::<Toolchain>(),
        serde_variant_names::<Optimizer>(),
        serde_variant_shapes::<Optimizer>(),
        serde_variant_names::<VariantName>(),
        serde_field_names::<Variant>(),
        serde_variant_names::<VariantState>(),
        serde_variant_shapes::<VariantState>(),
        serde_variant_names::<FileRole>(),
        serde_variant_shapes::<FileRole>(),
        serde_field_names::<FileRecord>(),
        serde_field_names::<PackRef>(),
        serde_variant_names::<BudgetItem>(),
        serde_field_names::<BudgetLimit>(),
        serde_field_names::<BudgetMeasure>(),
        serde_field_names::<BudgetRecord>(),
    ])
}

/// Migration sources of the manifest: none, v1 is the first version.
#[must_use]
pub fn web_package_migration_sources() -> Vec<u32> {
    Vec::new()
}

/// The `threaded` placeholder every package records until the threads phase (W07) lands.
#[must_use]
pub fn threaded_absent() -> Variant {
    Variant {
        name: VariantName::Threaded,
        state: VariantState::Absent {
            reason: "the threaded artifact is built by the threads phase (spec 141 § 4, plan W07), \
                     not yet implemented"
                .to_owned(),
        },
    }
}

#[cfg(test)]
mod tests;
