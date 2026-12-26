// SPDX-License-Identifier: MPL-2.0
//! The starter content pack (`docs/specs/61` § 4-7): the v1 pack, provenance and license formats,
//! opening and verifying a pack, the rendered attribution, and the generators that build the
//! engine's own `core` and `core_2d` packs.
//!
//! A pack is a folder `<engine>/starter-content/<id>/` holding `pack.ron` (the manifest),
//! `licenses.ron` (every provenance record, the license texts and a count by license id),
//! `ATTRIBUTION.md` (rendered from `licenses.ron`) and, beside each asset, an
//! `<asset>.provenance.ron` sidecar. Content hashes are BLAKE3 of the file bytes, written
//! `b3:<64 hex digits>`.
//!
//! Nothing here runs per frame; the pack is read by the editor, the CLI and tools only.

mod audiogen;
mod core2d_pack;
mod core_pack;
mod credits;
mod fontgen;
mod meshgen;
mod pixelgen;
mod template_assets;
mod texgen;

pub use core_pack::{CORE_PACK_ID, CorePackSummary, TEXTURE_SIZE, build_core_pack};
pub use core2d_pack::{CORE_2D_PACK_ID, CORE_2D_TILE_SIZE, build_core_2d_pack};
pub use credits::{
    CREDIT_MISMATCH, CREDIT_MISSING, CREDIT_STALE, CREDITS_PAGE, CreditCheck, CreditLine, CreditReport,
    LICENSE_TEXT, PACK_RECORD_LICENSE, TEMPLATE_ASSET_LICENSE, TEMPLATE_CODE_LICENSE, TEMPLATES_DIR,
    check_credits_page, check_engine_credits, engine_credits, pack_credits, render_credits_page,
    template_credits,
};
pub use template_assets::{
    SHARED_TEMPLATE_DIR, TEMPLATE_AUDIO_3D, TEMPLATE_MESHES_3D, TEMPLATE_UI_ASSETS, THUMBNAIL_FILE,
    THUMBNAIL_HEIGHT, THUMBNAIL_TEMPLATES, THUMBNAIL_WIDTH, build_template_assets, check_template_licenses,
};
pub use texgen::{decode_png, encode_png};

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

/// The `format_version` of `pack.ron`, `*.provenance.ron` and `licenses.ron`.
pub const STARTER_FORMAT_VERSION: u32 = 1;

/// The folder, under the engine root, that holds the starter packs.
pub const STARTER_CONTENT_DIR: &str = "starter-content";

/// The manifest file name inside a pack folder.
pub const PACK_FILE: &str = "pack.ron";

/// The license manifest file name inside a pack folder.
pub const LICENSES_FILE: &str = "licenses.ron";

/// The rendered attribution file name inside a pack folder.
pub const ATTRIBUTION_FILE: &str = "ATTRIBUTION.md";

/// The suffix of a provenance sidecar: `<asset><suffix>`.
pub const PROVENANCE_SUFFIX: &str = ".provenance.ron";

/// The license ids a pack asset may carry (`docs/specs/61` § 4.3): CC0-1.0 for assets, MIT-0 for
/// code, OFL-1.1 for fonts. SPDX identifiers; anything else is rejected.
pub const LICENSE_ALLOW_LIST: [&str; 3] = ["CC0-1.0", "MIT-0", "OFL-1.1"];

/// The packs held to the CC0-only rule (`docs/specs/143` § 7.2): every asset is CC0-1.0, the font
/// included, so a game ships them with no notice at all. Other packs keep [`LICENSE_ALLOW_LIST`].
pub const CC0_ONLY_PACKS: [&str; 1] = ["core_2d"];

/// The one license an asset of a [`CC0_ONLY_PACKS`] pack or a template's `assets/` folder may carry.
pub const CC0_LICENSE: &str = "CC0-1.0";

/// The licenses pack `id` accepts: [`CC0_LICENSE`] alone for a [`CC0_ONLY_PACKS`] pack, the whole
/// [`LICENSE_ALLOW_LIST`] otherwise.
#[must_use]
pub fn pack_license_allowed(id: &str, license: &str) -> bool {
    if CC0_ONLY_PACKS.contains(&id) {
        license == CC0_LICENSE
    } else {
        LICENSE_ALLOW_LIST.contains(&license)
    }
}

/// The copyright holder named in the provenance and credits of assets the engine generates or
/// authors.
pub const COPYRIGHT_HOLDER: &str = "Sphenisca Regia LLC";

/// One mebibyte, the unit of the pack budgets.
const MIB: u64 = 1024 * 1024;

/// `pack.ron`: the pack manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackManifest {
    /// Always [`STARTER_FORMAT_VERSION`].
    pub format_version: u32,
    /// The pack id, equal to its folder name.
    pub id: String,
    /// The pack's own version (semver).
    pub version: String,
    /// The lowest engine version the pack's assets load in.
    pub min_engine: String,
    /// Size ceilings `verify` enforces.
    pub budget: PackBudget,
    /// Class name (`materials`, `textures`, `meshes`, `terrain`, ...) to the asset ids in it. An
    /// asset id is the asset's path relative to the pack folder, with `/` separators.
    pub classes: BTreeMap<String, Vec<String>>,
    /// The locales the pack's text covers.
    pub locales_covered: Vec<String>,
}

/// The size ceilings of a pack, in MiB.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackBudget {
    /// Ceiling on the summed source bytes of every asset and sidecar.
    pub source_mb: u32,
    /// Ceiling on the estimated cooked bytes of every asset.
    pub cooked_mb: u32,
    /// Per-class ceilings on the estimated cooked bytes, keyed by class name.
    pub per_class: BTreeMap<String, u32>,
}

/// Where an asset came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Origin {
    /// Made by a generator in the repo; regenerates bit-identically from these fields.
    Generated {
        /// Generator id, `<crate>:<generator>`.
        generator: String,
        /// The generator's seed.
        seed: u64,
        /// BLAKE3 of the generator's canonical parameter text, `b3:<hex>`.
        params_hash: String,
    },
    /// Made by hand in-house.
    Authored {
        /// Who made it.
        author: String,
    },
    /// Taken from outside the repo.
    Imported {
        /// Where it was taken from.
        source_url: String,
        /// Its author.
        author: String,
    },
    /// Made with a tool's help, then reviewed and cleaned up by a person (`docs/specs/143` § 7.2).
    /// Rendered like [`Origin::Authored`].
    Assisted {
        /// Who reviewed and finished it.
        author: String,
        /// How it was made, in a few words (a process, not a product name).
        process: String,
    },
}

impl Origin {
    /// The credited maker: the generator id, the author, or the source URL of an import.
    #[must_use]
    pub fn source(&self) -> &str {
        match self {
            Origin::Generated { generator, .. } => generator,
            Origin::Authored { author } | Origin::Assisted { author, .. } => author,
            Origin::Imported { source_url, .. } => source_url,
        }
    }
}

/// `<asset>.provenance.ron`: where one asset came from and under which license it ships.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Provenance {
    /// Always [`STARTER_FORMAT_VERSION`].
    pub format_version: u32,
    /// The asset id (path relative to the pack folder).
    pub asset: String,
    /// Where the asset came from.
    pub origin: Origin,
    /// SPDX license id; must be on [`LICENSE_ALLOW_LIST`].
    pub license: String,
    /// Whether the license requires attribution in a shipped game.
    pub attribution_required: bool,
    /// The attribution line, when one is required or offered.
    pub attribution_text: Option<String>,
    /// The copyright holder, when the asset has one before its dedication or license.
    #[serde(default)]
    pub copyright_holder: Option<String>,
    /// The day the asset was made, `YYYY-MM-DD`.
    pub created: String,
    /// BLAKE3 of the asset's file bytes, `b3:<hex>`.
    pub content_hash: String,
}

/// One license's full record in `licenses.ron`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LicenseText {
    /// The license's full name.
    pub name: String,
    /// The license's canonical URL.
    pub url: String,
    /// The license's full text.
    pub text: String,
}

/// `licenses.ron`: every provenance record of a pack, the license texts and a count by license id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LicenseManifest {
    /// Always [`STARTER_FORMAT_VERSION`].
    pub format_version: u32,
    /// Every provenance record, sorted by asset id.
    pub entries: Vec<Provenance>,
    /// License id to its full record.
    pub licenses: BTreeMap<String, LicenseText>,
    /// License id to the number of entries under it.
    pub summary: BTreeMap<String, u32>,
}

/// An opened pack: its manifest and folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StarterPack {
    /// The parsed `pack.ron`.
    pub manifest: PackManifest,
    /// The pack folder.
    pub root: PathBuf,
}

/// A pack failure. [`StarterError::code`] is the agent error code (`docs/specs/61` § 7).
#[derive(Debug, thiserror::Error)]
pub enum StarterError {
    /// The pack folder or its `pack.ron` does not exist.
    #[error("starter pack {0} not found")]
    Missing(String),
    /// A pack file does not parse, or names a format version this build does not read.
    #[error("starter pack file {path} is corrupt: {reason}")]
    Corrupt {
        /// The file.
        path: String,
        /// What is wrong with it.
        reason: String,
    },
    /// Reading or writing a pack file failed.
    #[error("starter pack io error on {path}: {source}")]
    Io {
        /// The file.
        path: String,
        /// The underlying error.
        source: std::io::Error,
    },
}

impl StarterError {
    /// The agent error code for this failure.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Missing(_) => "starter_pack_missing",
            Self::Corrupt { .. } | Self::Io { .. } => "starter_pack_corrupt",
        }
    }
}

/// One problem `verify` found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifyProblem {
    /// The asset id or pack file the problem is about.
    pub asset: String,
    /// The agent error code: `starter_license_rejected`, `starter_pack_corrupt`,
    /// `starter_budget_exceeded` or `starter_credit_missing`; the credits page check adds
    /// `starter_credit_mismatch` and `starter_credit_stale`.
    pub code: String,
    /// What is wrong, in words.
    pub detail: String,
}

/// The result of [`verify`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VerifyReport {
    /// No problems.
    pub ok: bool,
    /// Every problem found, sorted by asset then code.
    pub problems: Vec<VerifyProblem>,
    /// Number of assets the manifest lists.
    pub assets: u32,
    /// Summed source bytes of the assets and their sidecars, in MiB.
    pub source_mb: f64,
    /// Estimated cooked bytes of the assets, in MiB (see [`estimated_cooked_bytes`]).
    pub cooked_mb: f64,
    /// Estimated cooked MiB by class.
    pub cooked_mb_by_class: BTreeMap<String, f64>,
}

/// BLAKE3 of `bytes`, written `b3:<64 hex digits>`.
#[must_use]
pub fn content_hash(bytes: &[u8]) -> String {
    format!("b3:{}", blake3::hash(bytes).to_hex())
}

/// Serializes a pack record as RON with `\n` line ends on every OS, so the files match across
/// hosts.
///
/// # Errors
///
/// Returns [`StarterError::Corrupt`] when the value cannot be serialized.
pub fn to_ron<T: Serialize>(value: &T) -> Result<String, StarterError> {
    let config: ron::ser::PrettyConfig = Default::default();
    let config = config.new_line("\n").indentor("    ");
    let mut text = ron::ser::to_string_pretty(value, config).map_err(|e| StarterError::Corrupt {
        path: String::new(),
        reason: e.to_string(),
    })?;
    text.push('\n');
    Ok(text)
}

/// Parses a pack record from RON and checks its `format_version`.
///
/// # Errors
///
/// Returns [`StarterError::Corrupt`] when the text does not parse or names another version.
pub fn from_ron<T: for<'de> Deserialize<'de> + Versioned>(path: &str, text: &str) -> Result<T, StarterError> {
    let value: T = ron::from_str(text).map_err(|e| StarterError::Corrupt {
        path: path.to_owned(),
        reason: e.to_string(),
    })?;
    if value.format_version() != STARTER_FORMAT_VERSION {
        return Err(StarterError::Corrupt {
            path: path.to_owned(),
            reason: format!(
                "format_version {} (this build reads {STARTER_FORMAT_VERSION})",
                value.format_version()
            ),
        });
    }
    Ok(value)
}

/// A pack record carrying a `format_version`.
pub trait Versioned {
    /// The record's `format_version`.
    fn format_version(&self) -> u32;
}

impl Versioned for PackManifest {
    fn format_version(&self) -> u32 {
        self.format_version
    }
}

impl Versioned for Provenance {
    fn format_version(&self) -> u32 {
        self.format_version
    }
}

impl Versioned for LicenseManifest {
    fn format_version(&self) -> u32 {
        self.format_version
    }
}

fn read_text(path: &Path) -> Result<String, StarterError> {
    std::fs::read_to_string(path).map_err(|source| StarterError::Io {
        path: path.display().to_string(),
        source,
    })
}

/// The folder of pack `id` under `engine_root` (the engine checkout or distribution folder).
#[must_use]
pub fn pack_dir(engine_root: &Path, id: &str) -> PathBuf {
    engine_root.join(STARTER_CONTENT_DIR).join(id)
}

/// Opens pack `id` under `engine_root/starter-content/`.
///
/// # Errors
///
/// [`StarterError::Missing`] when the folder or its `pack.ron` is absent, and
/// [`StarterError::Corrupt`] when `pack.ron` does not parse, names another version, or its `id`
/// is not the folder name.
pub fn open_pack(engine_root: &Path, id: &str) -> Result<StarterPack, StarterError> {
    open_pack_dir(&pack_dir(engine_root, id))
}

/// Opens the pack in folder `root`.
///
/// # Errors
///
/// As [`open_pack`].
pub fn open_pack_dir(root: &Path) -> Result<StarterPack, StarterError> {
    let _span = tracing::info_span!("starter_open_pack").entered();
    let manifest_path = root.join(PACK_FILE);
    if !manifest_path.is_file() {
        return Err(StarterError::Missing(root.display().to_string()));
    }
    let manifest: PackManifest = from_ron(PACK_FILE, &read_text(&manifest_path)?)?;
    let folder = root.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    if manifest.id != folder {
        return Err(StarterError::Corrupt {
            path: PACK_FILE.to_owned(),
            reason: format!("pack id {:?} does not match its folder {folder:?}", manifest.id),
        });
    }
    Ok(StarterPack {
        manifest,
        root: root.to_path_buf(),
    })
}

/// Reads the pack's `licenses.ron`.
///
/// # Errors
///
/// [`StarterError::Io`] when the file cannot be read and [`StarterError::Corrupt`] when it does
/// not parse.
pub fn read_licenses(pack: &StarterPack) -> Result<LicenseManifest, StarterError> {
    from_ron(LICENSES_FILE, &read_text(&pack.root.join(LICENSES_FILE))?)
}

/// Returns whether `asset` is a portable, pack-relative asset id: non-empty, using `/`
/// separators only, free of `.` segments, `..`, `\`, `:` (Windows drive prefixes and alternate
/// data streams), empty segments and NUL bytes, with only [`Component::Normal`] path components
/// (rejecting `Prefix`, `RootDir`, `ParentDir` and `CurDir`).
#[must_use]
pub fn portable_asset_id(asset: &str) -> bool {
    if asset.is_empty()
        || asset.contains("..")
        || asset.contains(['\\', ':', '\0'])
        || asset.split('/').any(|seg| seg.is_empty() || seg == ".")
    {
        return false;
    }
    let mut saw_normal = false;
    for component in Path::new(asset).components() {
        match component {
            Component::Normal(_) => saw_normal = true,
            Component::Prefix(_) | Component::RootDir | Component::CurDir | Component::ParentDir => {
                return false;
            }
        }
    }
    saw_normal
}

/// Reads the provenance sidecar of `asset` in `pack`.
///
/// # Errors
///
/// [`StarterError::Corrupt`] when `asset` is not a [`portable_asset_id`] or the sidecar does not
/// parse, and [`StarterError::Io`] when the sidecar cannot be read.
pub fn read_provenance(pack: &StarterPack, asset: &str) -> Result<Provenance, StarterError> {
    if !portable_asset_id(asset) {
        return Err(StarterError::Corrupt {
            path: asset.to_owned(),
            reason: "asset id leaves the pack folder".into(),
        });
    }
    let sidecar = format!("{asset}{PROVENANCE_SUFFIX}");
    from_ron(&sidecar, &read_text(&pack.root.join(&sidecar))?)
}

/// The estimated cooked size of an asset from its id and source size, the figure the pack
/// budgets are checked against: a PNG texture cooks to a block-compressed 4x4 format at one byte
/// per texel (BC7 and BC5 on desktop, ASTC 4x4 on Android) plus a full mip chain (4/3); every
/// other asset counts its source size.
#[must_use]
pub fn estimated_cooked_bytes(asset: &str, source: &[u8]) -> u64 {
    if asset.ends_with(".png")
        && let Some((width, height)) = png_size(source)
    {
        let texels = u64::from(width).saturating_mul(u64::from(height));
        return texels.saturating_mul(4) / 3;
    }
    source.len() as u64
}

/// Width and height from a PNG's IHDR chunk.
fn png_size(bytes: &[u8]) -> Option<(u32, u32)> {
    const SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    if bytes.len() < 24 || bytes[..8] != SIGNATURE || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    Some((width, height))
}

fn problem(problems: &mut Vec<VerifyProblem>, asset: &str, code: &str, detail: String) {
    problems.push(VerifyProblem {
        asset: asset.to_owned(),
        code: code.to_owned(),
        detail,
    });
}

/// Reports every file in the pack folder that has no credit line ([`pack_credits`]) and is not a
/// listed asset (a listed asset without a readable record is already a license rejection).
fn check_stray_files(pack: &StarterPack, listed: &BTreeSet<&str>, problems: &mut Vec<VerifyProblem>) {
    let prefix = format!("{STARTER_CONTENT_DIR}/{}/", pack.manifest.id);
    match pack_credits(pack) {
        Ok(report) => {
            for stray in report.uncredited {
                let file = stray.asset.strip_prefix(&prefix).unwrap_or(&stray.asset);
                if !listed.contains(file) {
                    problem(problems, file, CREDIT_MISSING, stray.detail);
                }
            }
        }
        Err(e) => problem(
            problems,
            PACK_FILE,
            "starter_pack_corrupt",
            format!("cannot list the pack folder: {e}"),
        ),
    }
}

/// Checks a pack (`docs/specs/61` § 4.3, § 10 item 7): every listed asset exists and has a
/// provenance sidecar naming it, an allowed license and a matching content hash; no asset is
/// listed twice; `licenses.ron` holds exactly the sidecars' records, a text for every license
/// used and a correct summary; `ATTRIBUTION.md` is [`render_attribution`] of it; and the source,
/// cooked and per-class sizes are within the budget; and every other file in the pack folder has
/// a credit line ([`CREDIT_MISSING`] otherwise).
#[must_use]
pub fn verify(pack: &StarterPack) -> VerifyReport {
    let _span = tracing::info_span!("starter_verify").entered();
    let mut problems = Vec::new();
    let mut seen = BTreeSet::new();
    let mut records = Vec::new();
    let mut source_bytes = 0_u64;
    let mut cooked_by_class: BTreeMap<String, u64> = BTreeMap::new();
    for (class, assets) in &pack.manifest.classes {
        let class_cooked = cooked_by_class.entry(class.clone()).or_default();
        for asset in assets {
            if !seen.insert(asset.as_str()) {
                problem(
                    &mut problems,
                    asset,
                    "starter_pack_corrupt",
                    "listed more than once".into(),
                );
                continue;
            }
            if !portable_asset_id(asset) {
                problem(
                    &mut problems,
                    asset,
                    "starter_pack_corrupt",
                    "asset id leaves the pack folder".into(),
                );
                continue;
            }
            let bytes = match std::fs::read(pack.root.join(asset)) {
                Ok(bytes) => bytes,
                Err(e) => {
                    problem(
                        &mut problems,
                        asset,
                        "starter_pack_corrupt",
                        format!("cannot read the asset: {e}"),
                    );
                    continue;
                }
            };
            source_bytes = source_bytes.saturating_add(bytes.len() as u64);
            *class_cooked = class_cooked.saturating_add(estimated_cooked_bytes(asset, &bytes));
            let sidecar = pack.root.join(format!("{asset}{PROVENANCE_SUFFIX}"));
            let Ok(sidecar_text) = std::fs::read_to_string(&sidecar) else {
                problem(
                    &mut problems,
                    asset,
                    "starter_license_rejected",
                    "no provenance record".into(),
                );
                continue;
            };
            source_bytes = source_bytes.saturating_add(sidecar_text.len() as u64);
            let record: Provenance = match from_ron(asset, &sidecar_text) {
                Ok(record) => record,
                Err(e) => {
                    problem(
                        &mut problems,
                        asset,
                        "starter_license_rejected",
                        format!("unreadable provenance: {e}"),
                    );
                    continue;
                }
            };
            if record.asset != *asset {
                problem(
                    &mut problems,
                    asset,
                    "starter_pack_corrupt",
                    format!("provenance names {:?}", record.asset),
                );
            }
            if !LICENSE_ALLOW_LIST.contains(&record.license.as_str()) {
                problem(
                    &mut problems,
                    asset,
                    "starter_license_rejected",
                    format!("license {:?} is not on the allow list", record.license),
                );
            } else if !pack_license_allowed(&pack.manifest.id, &record.license) {
                problem(
                    &mut problems,
                    asset,
                    "starter_license_rejected",
                    format!(
                        "license {:?} is not {CC0_LICENSE}; pack {:?} accepts {CC0_LICENSE} only",
                        record.license, pack.manifest.id
                    ),
                );
            }
            if record.attribution_required
                && record
                    .attribution_text
                    .as_deref()
                    .is_none_or(|t| t.trim().is_empty())
            {
                problem(
                    &mut problems,
                    asset,
                    "starter_license_rejected",
                    "attribution is required but the record has no attribution text".into(),
                );
            }
            if record.content_hash != content_hash(&bytes) {
                problem(
                    &mut problems,
                    asset,
                    "starter_pack_corrupt",
                    "content hash does not match the file".into(),
                );
            }
            records.push(record);
        }
    }
    records.sort_by(|a, b| a.asset.cmp(&b.asset));
    check_licenses(pack, &records, &mut source_bytes, &mut problems);
    check_stray_files(pack, &seen, &mut problems);

    let cooked_bytes: u64 = cooked_by_class.values().copied().fold(0_u64, u64::saturating_add);
    let budget = &pack.manifest.budget;
    if source_bytes > u64::from(budget.source_mb) * MIB {
        problem(
            &mut problems,
            PACK_FILE,
            "starter_budget_exceeded",
            format!(
                "source {:.2} MiB over {} MiB",
                mib(source_bytes),
                budget.source_mb
            ),
        );
    }
    if cooked_bytes > u64::from(budget.cooked_mb) * MIB {
        problem(
            &mut problems,
            PACK_FILE,
            "starter_budget_exceeded",
            format!(
                "cooked {:.2} MiB over {} MiB",
                mib(cooked_bytes),
                budget.cooked_mb
            ),
        );
    }
    for (class, ceiling) in &budget.per_class {
        let used = cooked_by_class.get(class).copied().unwrap_or(0);
        if used > u64::from(*ceiling) * MIB {
            problem(
                &mut problems,
                PACK_FILE,
                "starter_budget_exceeded",
                format!("class {class}: cooked {:.2} MiB over {ceiling} MiB", mib(used)),
            );
        }
    }
    problems.sort_by(|a, b| (&a.asset, &a.code, &a.detail).cmp(&(&b.asset, &b.code, &b.detail)));
    VerifyReport {
        ok: problems.is_empty(),
        problems,
        assets: u32::try_from(seen.len()).unwrap_or(u32::MAX),
        source_mb: mib(source_bytes),
        cooked_mb: mib(cooked_bytes),
        cooked_mb_by_class: cooked_by_class.into_iter().map(|(k, v)| (k, mib(v))).collect(),
    }
}

/// The `licenses.ron` and `ATTRIBUTION.md` half of [`verify`].
fn check_licenses(
    pack: &StarterPack,
    records: &[Provenance],
    source_bytes: &mut u64,
    problems: &mut Vec<VerifyProblem>,
) {
    let manifest = match read_licenses(pack) {
        Ok(manifest) => manifest,
        Err(e) => {
            problem(problems, LICENSES_FILE, "starter_license_rejected", e.to_string());
            return;
        }
    };
    if let Ok(meta) = std::fs::metadata(pack.root.join(LICENSES_FILE)) {
        *source_bytes += meta.len();
    }
    if manifest.entries != records {
        problem(
            problems,
            LICENSES_FILE,
            "starter_license_rejected",
            "entries differ from the provenance sidecars".into(),
        );
    }
    let mut counts: BTreeMap<String, u32> = BTreeMap::new();
    for record in records {
        *counts.entry(record.license.clone()).or_default() += 1;
    }
    if manifest.summary != counts {
        problem(
            problems,
            LICENSES_FILE,
            "starter_license_rejected",
            "summary does not count the entries".into(),
        );
    }
    for id in counts.keys() {
        match manifest.licenses.get(id) {
            Some(text) if !text.text.trim().is_empty() => {}
            _ => problem(
                problems,
                LICENSES_FILE,
                "starter_license_rejected",
                format!("no license text for {id}"),
            ),
        }
    }
    match std::fs::read_to_string(pack.root.join(ATTRIBUTION_FILE)) {
        Ok(text) => {
            *source_bytes += text.len() as u64;
            if text != render_attribution(&manifest) {
                problem(
                    problems,
                    ATTRIBUTION_FILE,
                    "starter_pack_corrupt",
                    "does not match render_attribution of licenses.ron".into(),
                );
            }
        }
        Err(e) => problem(
            problems,
            ATTRIBUTION_FILE,
            "starter_pack_corrupt",
            format!("cannot read: {e}"),
        ),
    }
}

#[allow(clippy::cast_precision_loss)]
fn mib(bytes: u64) -> f64 {
    bytes as f64 / MIB as f64
}

/// Renders `ATTRIBUTION.md` from a license manifest: the credits (copyright holders and the
/// generators each one's assets come from), every attribution line a license requires, a count
/// by license and each license's full text. The output depends only on the manifest (sorted, no
/// clock), so it is stable.
#[must_use]
pub fn render_attribution(manifest: &LicenseManifest) -> String {
    let mut out = String::from("# Starter content credits and licenses\n\n");
    out.push_str(
        "This file is generated from `licenses.ron`. Every asset's own record is the \
         `<asset>.provenance.ron` file beside it.\n\n## Credits\n\n",
    );
    let mut holders: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for entry in &manifest.entries {
        let holder = entry.copyright_holder.as_deref().unwrap_or("No copyright holder");
        let source = entry.origin.source();
        holders.entry(holder).or_default().insert(source);
    }
    if holders.is_empty() {
        out.push_str("The pack has no assets.\n");
    }
    for (holder, sources) in &holders {
        out.push_str(&format!("- {holder}: assets made by "));
        let list: Vec<&str> = sources.iter().copied().collect();
        out.push_str(
            &list
                .iter()
                .map(|s| format!("`{s}`"))
                .collect::<Vec<_>>()
                .join(", "),
        );
        out.push_str(".\n");
    }
    let required: Vec<&Provenance> = manifest
        .entries
        .iter()
        .filter(|e| e.attribution_required)
        .collect();
    out.push_str("\n## Required attribution\n\n");
    if required.is_empty() {
        out.push_str("None: no asset's license requires attribution.\n");
    }
    for entry in required {
        let text = entry
            .attribution_text
            .as_deref()
            .unwrap_or("(attribution text missing)");
        out.push_str(&format!("- `{}`: {text}\n", entry.asset));
    }
    out.push_str("\n## Licenses\n\n| License | Assets |\n|---|---|\n");
    for (id, count) in &manifest.summary {
        out.push_str(&format!("| {id} | {count} |\n"));
    }
    for (id, license) in &manifest.licenses {
        out.push_str(&format!(
            "\n### {id}: {}\n\n<{}>\n\n```text\n",
            license.name, license.url
        ));
        out.push_str(license.text.trim_end());
        out.push_str("\n```\n");
    }
    out
}

/// One asset as `content.starter_list` reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StarterAssetInfo {
    /// The asset id.
    pub id: String,
    /// The class it is listed under.
    pub class: String,
    /// Its source size in bytes (0 when unreadable).
    pub bytes: u64,
    /// Its license id from the provenance sidecar, when the sidecar reads.
    pub license: Option<String>,
    /// Its generator id, when it was generated.
    pub generator: Option<String>,
}

/// Lists every asset of a pack with its class, size, license and generator, in manifest order
/// (classes sorted by name). Non-portable or escaping asset ids are reported with `bytes: 0` and
/// no provenance fields without touching the filesystem.
#[must_use]
pub fn list_assets(pack: &StarterPack) -> Vec<StarterAssetInfo> {
    let mut out = Vec::new();
    for (class, assets) in &pack.manifest.classes {
        for asset in assets {
            let (bytes, record) = if portable_asset_id(asset) {
                let bytes = std::fs::metadata(pack.root.join(asset))
                    .map(|m| m.len())
                    .unwrap_or(0);
                let record = read_provenance(pack, asset).ok();
                (bytes, record)
            } else {
                (0, None)
            };
            out.push(StarterAssetInfo {
                id: asset.clone(),
                class: class.clone(),
                bytes,
                license: record.as_ref().map(|r| r.license.clone()),
                generator: record.and_then(|r| match r.origin {
                    Origin::Generated { generator, .. } => Some(generator),
                    _ => None,
                }),
            });
        }
    }
    out
}
