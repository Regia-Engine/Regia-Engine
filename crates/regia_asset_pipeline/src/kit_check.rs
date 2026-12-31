// SPDX-License-Identifier: MPL-2.0
//! Kit check: imports a drop folder of assets through the normal cook without touching the project.
//!
//! [`check_kit`] copies the folder into a scratch project under the system temp directory, gives that
//! project the import settings of the real one, cooks it and answers one [`KitAssetRow`] per file:
//! the detected kind, the import result, the messages, the cooked size and the budgets of
//! `config/validation.ron` the file breaks. The cook writes `.meta` sidecars beside the sources and a
//! cache under the project root, so a folder checked in place would change; the copy takes those
//! writes and is removed when the check ends.
//!
//! The kit stands in for the content of `assets/`: import-rule globs match the paths inside the
//! folder, and an asset the kit names but does not hold is missing, even when the project has it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use regia_asset::{
    AssetId, AssetManifest, CookedMesh, CookedTexture, cooked_cache_dir, cooked_file_name,
    decode_cooked_file, normalise_asset_path,
};
use serde::Serialize;
use walkdir::WalkDir;

use crate::cook::{MissingPayloads, cook_project_from, name_ends_with};
use crate::cook_cache::SharedCacheChoice;
use crate::precommit::FileSyntaxProblem;
use crate::validation_rules::ValidationFile;
use crate::validators::ValidationConfig;
use crate::{CookOptions, CookReport};

/// The `format_version` written into every [`KitReport`].
pub const KIT_REPORT_FORMAT_VERSION: u32 = 1;

/// Most files one check takes. A larger folder is refused before anything is copied, which also
/// stops a check pointed at a home or root directory by mistake.
pub const MAX_KIT_FILES: usize = 20_000;

/// The project's budgets, relative to its root.
const LIMITS_FILE: &str = "config/validation.ron";

/// Project files that change how a source imports, copied into the scratch project.
const SETTINGS_FILES: [&str; 5] = [
    regia_asset::import_rules::IMPORT_RULES_FILE,
    regia_asset::import_presets::IMPORT_PRESETS_PATH,
    crate::lod_classes::LOD_CLASSES_FILE,
    crate::audio_cook::LOUDNESS_CONFIG_FILE,
    crate::audio_transcode::AUDIO_COOK_CONFIG_FILE,
];

/// Why a kit check could not give a report.
#[derive(Debug, thiserror::Error)]
pub enum KitCheckError {
    /// The folder does not exist.
    #[error("the kit folder {0} does not exist")]
    FolderMissing(PathBuf),
    /// The path names something other than a folder.
    #[error("{0} is not a folder; pass the folder that holds the kit's files")]
    NotAFolder(PathBuf),
    /// The folder holds no asset files.
    #[error("the kit folder {0} holds no asset files")]
    FolderEmpty(PathBuf),
    /// The folder holds more than [`MAX_KIT_FILES`] files.
    #[error("the kit folder {0} holds more than {MAX_KIT_FILES} files; check it in parts")]
    TooManyFiles(PathBuf),
    /// The project's budgets do not read.
    #[error("cannot read the project's budgets: {0}")]
    Limits(String),
    /// The project's import settings do not read, so no file can be imported as the project would.
    #[error("the project's import settings are not usable: {0}")]
    Settings(String),
    /// Reading the folder or writing the scratch project failed.
    #[error("{path}: {source}")]
    Io {
        /// The file or folder.
        path: PathBuf,
        /// The error.
        source: std::io::Error,
    },
    /// The cook itself stopped.
    #[error("the import run failed: {0}")]
    Cook(String),
    /// The caller stopped the check.
    #[error("the kit check was cancelled")]
    Cancelled,
}

impl KitCheckError {
    /// The stable error code (lowercase ascii and `_`).
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::FolderMissing(_) => "kit_folder_missing",
            Self::NotAFolder(_) => "kit_not_a_folder",
            Self::FolderEmpty(_) => "kit_folder_empty",
            Self::TooManyFiles(_) => "kit_too_many_files",
            Self::Limits(_) => "kit_limits_invalid",
            Self::Settings(_) => "kit_settings_invalid",
            Self::Io { .. } => "kit_io",
            Self::Cook(_) => "kit_cook_failed",
            Self::Cancelled => "kit_check_cancelled",
        }
    }
}

fn io_error(path: &Path) -> impl FnOnce(std::io::Error) -> KitCheckError + '_ {
    move |source| KitCheckError::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// What to check, and against which project.
#[derive(Debug, Clone)]
pub struct KitCheckOptions {
    /// The project whose import settings and budgets apply. It is only read.
    pub project_root: PathBuf,
    /// The drop folder. It is only read.
    pub folder: PathBuf,
    /// Platform tag to cook for (`linux`, `windows`, `android`, ...).
    pub platform: String,
    /// List the files and their kinds without copying or importing anything.
    pub dry_run: bool,
}

impl KitCheckOptions {
    /// A full check of `folder` for the host platform.
    #[must_use]
    pub fn new(project_root: &Path, folder: &Path) -> Self {
        Self {
            project_root: project_root.to_path_buf(),
            folder: folder.to_path_buf(),
            platform: crate::host_platform().to_owned(),
            dry_run: false,
        }
    }
}

/// How one file imported.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum KitResult {
    /// Imported, inside every budget.
    Ok,
    /// Imported with a warning or over a budget, or not a file the engine imports.
    Warning,
    /// Did not import.
    Error,
}

/// One budget a file breaks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KitLimitBreak {
    /// `triangles`, `texture_size`, `texture_power_of_two` or `bones`.
    pub limit: &'static str,
    /// What the file has (`texture_size`: its longest side; `texture_power_of_two`: the side that is not one).
    pub value: u64,
    /// The most the project allows (`texture_power_of_two`: the next smaller power of two).
    pub max: u64,
}

/// The report row of one file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KitAssetRow {
    /// Path inside the kit folder, `/` separators.
    pub path: String,
    /// The kind the file name says: `mesh`, `animation`, `texture`, `material`, `audio`, `video`, `font`, `map`,
    /// `buffer`, `data` or `other`.
    pub kind: &'static str,
    /// The import result; `None` in a dry run.
    pub result: Option<KitResult>,
    /// Why the file did not import.
    pub errors: Vec<String>,
    /// What the importer warned about.
    pub warnings: Vec<String>,
    /// Bytes of the source file.
    pub source_bytes: u64,
    /// Bytes of every cooked file made from this source, sub-assets included.
    pub cooked_bytes: u64,
    /// Triangles of the file's largest mesh at its full level of detail.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub triangles: Option<u64>,
    /// Width and height of the file's largest cooked texture.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub texture_size: Option<[u32; 2]>,
    /// Bones of the file's largest skin or skeleton.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bones: Option<u64>,
    /// The budgets the file breaks.
    pub limits: Vec<KitLimitBreak>,
    /// The kit's glTF files that import this buffer or image.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub imported_by: Vec<String>,
    /// Why a file that is fine has no cooked output of its own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<&'static str>,
}

/// The budgets a kit is checked against, from `config/validation.ron` (engine defaults without one).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KitLimits {
    /// Most triangles of one mesh.
    pub triangles: u64,
    /// Longest texture side in pixels.
    pub texture_size: u32,
    /// Whether texture sides must be powers of two.
    pub texture_power_of_two: bool,
    /// Most bones of one skin or skeleton.
    pub bones: u32,
}

impl From<&ValidationConfig> for KitLimits {
    fn from(config: &ValidationConfig) -> Self {
        Self {
            triangles: config.mesh_triangle_budget,
            texture_size: config.max_texture_dimension,
            texture_power_of_two: config.texture_power_of_two,
            bones: config.mesh_bone_budget,
        }
    }
}

/// Row counts and the cooked size of the whole kit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct KitTotals {
    /// Files checked.
    pub files: usize,
    /// Rows with the result `ok`.
    pub ok: usize,
    /// Rows with the result `warning`.
    pub warnings: usize,
    /// Rows with the result `error`.
    pub errors: usize,
    /// Bytes of all cooked files. A texture two models share counts once here and in both rows.
    pub cooked_bytes: u64,
}

/// What [`check_kit`] found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KitReport {
    /// [`KIT_REPORT_FORMAT_VERSION`].
    pub format_version: u32,
    /// No file failed to import.
    pub ok: bool,
    /// [`Self::ok`], and nothing warned or broke a budget.
    pub clean: bool,
    /// Nothing was imported; the rows have no result.
    pub dry_run: bool,
    /// The checked folder.
    pub folder: String,
    /// The platform tag the files were cooked for.
    pub platform: String,
    /// The budgets that applied.
    pub limits: KitLimits,
    /// The counts.
    pub totals: KitTotals,
    /// One row per file, sorted by path.
    pub assets: Vec<KitAssetRow>,
    /// Import errors that name no single file.
    pub errors: Vec<String>,
    /// Import warnings that name no single file.
    pub warnings: Vec<String>,
    /// The scratch project the files were imported in (empty in a dry run). It no longer exists.
    #[serde(skip)]
    pub scratch: PathBuf,
}

/// The kind a file name says. It needs no import, so a dry run and a file that fails to import have
/// one too.
#[must_use]
pub fn kind_of_file(path: &Path) -> &'static str {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    let ends = |suffixes: &[&str]| suffixes.iter().any(|s| name_ends_with(name, s));
    if ends(&[
        ".material.ron",
        ".matgraph.ron",
        ".matinst.ron",
        ".matfunc.ron",
        ".matlayer.ron",
        ".mtlx",
    ]) {
        return "material";
    }
    if ends(&[".tilemap.ron", ".autotile.ron", ".atlas.ron"]) {
        return "map";
    }
    if ends(&[".texpack.ron"]) {
        return "texture";
    }
    if crate::audio_cook::is_ambience(path) {
        return "audio";
    }
    if crate::webm_cook::is_video_ron(path) {
        return "video";
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match ext.as_str() {
        "glb" | "gltf" | "fbx" | "obj" | "ply" | "stl" | "usd" | "usda" | "usdc" | "usdz" => "mesh",
        "bvh" => "animation",
        "png" | "jpg" | "jpeg" | "tga" | "bmp" | "psd" | "svg" | "dds" | "exr" | "hdr" | "aseprite"
        | "ase" | "cube" => "texture",
        "tmx" | "tmj" | "tsx" | "tsj" | "ldtk" => "map",
        "bin" => "buffer",
        "ron" | "csv" => "data",
        ext if crate::audio_cook::is_audio_extension(ext) => "audio",
        ext if crate::font_subset::is_font_extension(ext) => "font",
        ext if crate::webm_cook::is_video_extension(ext)
            || crate::webm_cook::is_refused_video_extension(ext) =>
        {
            "video"
        }
        _ => "other",
    }
}

/// The files of a kit folder.
struct Listing {
    /// Files that get a row and are imported, relative to the folder.
    assets: Vec<(PathBuf, u64)>,
    /// `.meta` sidecars and the redirect table: copied, no row.
    companions: Vec<PathBuf>,
    /// Symbolic links and special files: a row, not copied.
    skipped: Vec<(PathBuf, &'static str)>,
}

fn list_kit(folder: &Path) -> Result<Listing, KitCheckError> {
    let meta = match std::fs::metadata(folder) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(KitCheckError::FolderMissing(folder.to_path_buf()));
        }
        Err(e) => return Err(io_error(folder)(e)),
    };
    if !meta.is_dir() {
        return Err(KitCheckError::NotAFolder(folder.to_path_buf()));
    }
    let mut listing = Listing {
        assets: Vec::new(),
        companions: Vec::new(),
        skipped: Vec::new(),
    };
    let mut seen = 0usize;
    let walk = WalkDir::new(folder)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|e| !crate::stream_cook::is_upgrade_stage_dir(e));
    for entry in walk {
        let entry = entry.map_err(|e| {
            let path = e.path().unwrap_or(folder).to_path_buf();
            KitCheckError::Io {
                path,
                source: e.into(),
            }
        })?;
        if entry.file_type().is_dir() || entry.depth() == 0 {
            continue;
        }
        seen += 1;
        if seen > MAX_KIT_FILES {
            return Err(KitCheckError::TooManyFiles(folder.to_path_buf()));
        }
        let rel = entry
            .path()
            .strip_prefix(folder)
            .unwrap_or(entry.path())
            .to_path_buf();
        let name = entry.file_name().to_string_lossy();
        if entry.file_type().is_symlink() {
            listing.skipped.push((
                rel,
                "a symbolic link; it is not followed, so the file was not checked",
            ));
        } else if !entry.file_type().is_file() {
            listing
                .skipped
                .push((rel, "not a regular file; it was not checked"));
        } else if name_ends_with(&name, ".meta")
            || (entry.depth() == 1 && name == regia_asset::redirects::REDIRECTS_FILE)
        {
            listing.companions.push(rel);
        } else if !crate::db::is_sidecar_or_scratch_name(&name) {
            let bytes = entry.metadata().map_or(0, |m| m.len());
            listing.assets.push((rel, bytes));
        }
    }
    if listing.assets.is_empty() && listing.skipped.is_empty() {
        return Err(KitCheckError::FolderEmpty(folder.to_path_buf()));
    }
    Ok(listing)
}

fn read_limits(project_root: &Path) -> Result<ValidationConfig, KitCheckError> {
    let path = project_root.join(LIMITS_FILE);
    match std::fs::read_to_string(&path) {
        Ok(text) => ValidationFile::from_ron(&text)
            .map(|file| file.limits)
            .map_err(|e| KitCheckError::Limits(e.to_string())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(ValidationConfig::default()),
        Err(e) => Err(KitCheckError::Limits(format!("{}: {e}", path.display()))),
    }
}

/// The scratch project's directory, removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    /// A new directory under the system temp directory. `create_dir` fails on an existing name, so
    /// two checks never share one.
    fn create() -> Result<Self, KitCheckError> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir();
        // The importers compare resolved paths; macOS's temp directory is behind a symbolic link.
        let base = base.canonicalize().unwrap_or(base);
        loop {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = base.join(format!("regia-kit-check-{}-{n}", std::process::id()));
            match std::fs::create_dir(&dir) {
                Ok(()) => return Ok(Self(dir)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(io_error(&dir)(e)),
            }
        }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.0) {
            tracing::warn!(
                target: "regia_asset_pipeline",
                path = %self.0.display(),
                %error,
                "the kit check's scratch project was not removed"
            );
        }
    }
}

/// Copies the bytes of `from`, not its permissions: a read-only source would leave a scratch file
/// Windows refuses to delete.
fn copy_file(from: &Path, to: &Path) -> Result<(), KitCheckError> {
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent).map_err(io_error(parent))?;
    }
    let mut source = std::fs::File::open(from).map_err(io_error(from))?;
    let mut target = std::fs::File::create(to).map_err(io_error(to))?;
    std::io::copy(&mut source, &mut target).map_err(io_error(from))?;
    Ok(())
}

/// The `Regia.toml` of the scratch project: the project's `[cook]` and `[content.diet]` tables, which
/// change what a source cooks to. The shared cache and the overlay roots stay out, since a check must
/// neither publish a kit's files nor fill in the ones it lacks. The cook is told to leave the overlay
/// roots of the environment out too ([`MissingPayloads::Refuse`]).
fn scratch_manifest(project_root: &Path) -> Result<String, KitCheckError> {
    let Some(path) = regia_core::brand::project_manifest(project_root) else {
        return Ok(String::new());
    };
    let text = std::fs::read_to_string(&path).map_err(io_error(&path))?;
    let settings = |e: &dyn std::fmt::Display| KitCheckError::Settings(format!("{}: {e}", path.display()));
    let project: toml::Table = text.parse().map_err(|e: toml::de::Error| settings(&e))?;
    let mut out = toml::Table::new();
    if let Some(cook) = project.get("cook") {
        let mut cook = cook.clone();
        if let Some(table) = cook.as_table_mut() {
            table.remove("shared_cache");
            table.remove("overlay_roots");
        }
        out.insert("cook".to_owned(), cook);
    }
    if let Some(diet) = project.get("content").and_then(|c| c.get("diet")) {
        let mut content = toml::Table::new();
        content.insert("diet".to_owned(), diet.clone());
        out.insert("content".to_owned(), toml::Value::Table(content));
    }
    toml::to_string(&out).map_err(|e| settings(&e))
}

fn fill_scratch(
    root: &Path,
    options: &KitCheckOptions,
    listing: &Listing,
    cancel: &AtomicBool,
) -> Result<(), KitCheckError> {
    let manifest = root.join(regia_core::brand::MANIFEST_FILE);
    std::fs::write(&manifest, scratch_manifest(&options.project_root)?).map_err(io_error(&manifest))?;
    for file in SETTINGS_FILES {
        let from = options.project_root.join(file);
        if from.is_file() {
            copy_file(&from, &root.join(file))?;
        }
    }
    let assets = root.join("assets");
    let files = listing.assets.iter().map(|(rel, _)| rel);
    for rel in files.chain(&listing.companions) {
        if cancel.load(Ordering::Relaxed) {
            return Err(KitCheckError::Cancelled);
        }
        copy_file(&options.folder.join(rel), &assets.join(rel))?;
    }
    Ok(())
}

/// Checks the drop folder of `options` (see the module docs). `cancel` is read between files.
///
/// # Errors
///
/// A folder that is missing, empty, too large or not a folder; project budgets or import settings
/// that do not read; a failed copy; a cancelled check. A file that does not import is a row, not an
/// error.
#[tracing::instrument(skip_all, fields(folder = %options.folder.display(), dry_run = options.dry_run))]
pub fn check_kit(options: &KitCheckOptions, cancel: &AtomicBool) -> Result<KitReport, KitCheckError> {
    let config = read_limits(&options.project_root)?;
    // Listed before the scratch project exists, so a kit folder that holds the temp directory does
    // not pick it up.
    let listing = list_kit(&options.folder)?;
    let mut rows: BTreeMap<String, KitAssetRow> = BTreeMap::new();
    for (rel, bytes) in &listing.assets {
        let row = new_row(rel, *bytes);
        rows.insert(row.path.clone(), row);
    }
    for (rel, why) in &listing.skipped {
        let mut row = new_row(rel, 0);
        row.warnings.push((*why).to_owned());
        rows.insert(row.path.clone(), row);
    }
    let mut report = KitReport {
        format_version: KIT_REPORT_FORMAT_VERSION,
        ok: true,
        clean: true,
        dry_run: options.dry_run,
        folder: options.folder.display().to_string(),
        platform: options.platform.trim().to_ascii_lowercase(),
        limits: KitLimits::from(&config),
        totals: KitTotals::default(),
        assets: Vec::new(),
        errors: Vec::new(),
        warnings: Vec::new(),
        scratch: PathBuf::new(),
    };
    if !options.dry_run {
        let scratch = Scratch::create()?;
        report.scratch.clone_from(&scratch.0);
        fill_scratch(&scratch.0, options, &listing, cancel)?;
        let cook = cook_project_from(
            CookOptions {
                project_root: scratch.0.clone(),
                platform: options.platform.clone(),
                incremental: true,
            },
            &SharedCacheChoice::Off,
            cancel,
            MissingPayloads::Refuse,
        )
        .map_err(|e| KitCheckError::Cook(e.to_string()))?;
        if cook.cancelled {
            return Err(KitCheckError::Cancelled);
        }
        apply_cook(&mut rows, &mut report, &scratch.0, cook)?;
    }
    report.assets = rows.into_values().collect();
    finish(&mut report);
    Ok(report)
}

fn new_row(rel: &Path, source_bytes: u64) -> KitAssetRow {
    KitAssetRow {
        path: normalise_asset_path(rel),
        kind: kind_of_file(rel),
        result: None,
        errors: Vec::new(),
        warnings: Vec::new(),
        source_bytes,
        cooked_bytes: 0,
        triangles: None,
        texture_size: None,
        bones: None,
        limits: Vec::new(),
        imported_by: Vec::new(),
        note: None,
    }
}

/// Sets each row's result and the totals.
fn finish(report: &mut KitReport) {
    report.totals.files = report.assets.len();
    if !report.dry_run {
        for row in &mut report.assets {
            let result = if !row.errors.is_empty() {
                report.totals.errors += 1;
                KitResult::Error
            } else if !row.warnings.is_empty() || !row.limits.is_empty() {
                report.totals.warnings += 1;
                KitResult::Warning
            } else {
                report.totals.ok += 1;
                KitResult::Ok
            };
            row.result = Some(result);
        }
    }
    report.ok = report.totals.errors == 0 && report.errors.is_empty();
    report.clean = report.ok && report.totals.warnings == 0 && report.warnings.is_empty();
}

/// Puts what the cook reported and wrote into the rows.
fn apply_cook(
    rows: &mut BTreeMap<String, KitAssetRow>,
    report: &mut KitReport,
    root: &Path,
    cook: CookReport,
) -> Result<(), KitCheckError> {
    let assets = root.join("assets");
    // Messages name files by their scratch path; the reader knows them by their kit path.
    let prefixes = [
        format!("{}{}", assets.display(), std::path::MAIN_SEPARATOR),
        format!("{}{}", root.display(), std::path::MAIN_SEPARATOR),
    ];
    let clean = |text: &str| {
        prefixes
            .iter()
            .fold(text.to_owned(), |text, prefix| text.replace(prefix, ""))
    };

    let mut unsupported = BTreeSet::new();
    for (source, message) in &cook.errors {
        let message = clean(message);
        let row = source.strip_prefix("assets/").and_then(|rel| rows.get_mut(rel));
        match row {
            Some(row) if message.starts_with("unsupported source extension") => {
                unsupported.insert(row.path.clone());
            }
            Some(row) => row.errors.push(message),
            None if source == "Regia.toml" || source == regia_asset::import_rules::IMPORT_RULES_FILE => {
                return Err(KitCheckError::Settings(format!("{source}: {message}")));
            }
            None => report.errors.push(format!("{source}: {message}")),
        }
    }
    for warning in &cook.warnings {
        let warning = clean(warning);
        match source_named_in(&warning, rows).and_then(|path| rows.get_mut(&path)) {
            Some(row) => row.warnings.push(warning),
            None => report.warnings.push(warning),
        }
    }
    report.warnings.extend(cook.permutation_problems.iter().cloned());

    let sources: Vec<PathBuf> = rows
        .keys()
        .map(|rel| assets.join(rel))
        .filter(|path| path.is_file())
        .collect();
    let users = gltf_users(&sources, &assets);
    measure_outputs(rows, report, root)?;

    for (path, row) in rows.iter_mut() {
        let source = assets.join(path);
        if !source.is_file() {
            continue;
        }
        if let Some(by) = users.get(path) {
            row.imported_by.clone_from(by);
        }
        if !row.errors.is_empty() || row.cooked_bytes > 0 {
            continue;
        }
        // Nothing imported the file by itself, so its text was not read by its own importer.
        let parsed = match crate::precommit::check_file_syntax(&source) {
            Ok(()) => true,
            Err(FileSyntaxProblem::Error(message)) => {
                row.errors.push(message);
                continue;
            }
            Err(FileSyntaxProblem::NotParsed(message)) => {
                row.warnings.push(message);
                false
            }
        };
        if !row.imported_by.is_empty() {
            row.note = Some("imported through the files in imported_by");
        } else if unsupported.contains(path) {
            let mut message =
                "no importer cooks this kind of file, so it is not in a package's pak".to_owned();
            if parsed {
                message.push_str("; only its syntax was checked if it is RON or JSON");
            }
            row.warnings.push(message);
        } else if row.warnings.is_empty() {
            row.note = Some("read by the assets that use it; it has no cooked output of its own");
        }
    }
    // A buffer or image is only as good as the import that reads it.
    let failed: BTreeSet<String> = rows
        .values()
        .filter(|row| !row.errors.is_empty())
        .map(|row| row.path.clone())
        .collect();
    for row in rows.values_mut() {
        if !row.imported_by.is_empty()
            && row.cooked_bytes == 0
            && row.imported_by.iter().all(|by| failed.contains(by))
        {
            row.note = None;
            row.warnings.push(format!(
                "not checked: {} did not import",
                row.imported_by.join(", ")
            ));
        }
    }
    for row in rows.values_mut() {
        row.limits = broken_limits(row, &report.limits);
    }
    Ok(())
}

/// The row whose `assets/` path `text` names, the longest one when several match.
fn source_named_in(text: &str, rows: &BTreeMap<String, KitAssetRow>) -> Option<String> {
    rows.keys()
        .filter(|path| names_path(text, &format!("assets/{path}")))
        .max_by_key(|path| path.len())
        .cloned()
}

/// Whether `path` stands in `text` as a whole path, not as the start or end of a longer one.
fn names_path(text: &str, path: &str) -> bool {
    text.match_indices(path).any(|(at, _)| {
        let before = text[..at].chars().next_back();
        let mut after = text[at + path.len()..].chars();
        let part_of_name = |c: char| c.is_alphanumeric() || matches!(c, '_' | '-' | '/');
        let ends = match after.next() {
            Some('.') => !after.next().is_some_and(char::is_alphanumeric),
            Some(c) => !part_of_name(c),
            None => true,
        };
        ends && !before.is_some_and(part_of_name)
    })
}

/// The kit paths of the glTF files that read each buffer or image.
fn gltf_users(sources: &[PathBuf], assets: &Path) -> BTreeMap<String, Vec<String>> {
    let mut users: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for gltf in sources {
        let Ok(user) = gltf.strip_prefix(assets).map(normalise_asset_path) else {
            continue;
        };
        for input in crate::cook::gltf_inputs(std::slice::from_ref(gltf)) {
            if let Ok(rel) = input.strip_prefix(assets) {
                let by = users.entry(normalise_asset_path(rel)).or_default();
                if !by.contains(&user) {
                    by.push(user.clone());
                }
            }
        }
    }
    users
}

/// Adds up and measures the cooked files of each row.
fn measure_outputs(
    rows: &mut BTreeMap<String, KitAssetRow>,
    report: &mut KitReport,
    root: &Path,
) -> Result<(), KitCheckError> {
    let cache = cooked_cache_dir(root, &report.platform);
    let manifest = AssetManifest::read_from_cache(&cache)
        .map_err(|e| KitCheckError::Cook(e.to_string()))?
        .unwrap_or_default();
    let mut outputs: BTreeMap<String, BTreeSet<AssetId>> = BTreeMap::new();
    for entry in &manifest.entries {
        let source = entry.path.split_once('#').map_or(entry.path.as_str(), |(s, _)| s);
        if let Some(rel) = source.strip_prefix("assets/") {
            outputs.entry(rel.to_owned()).or_default().insert(entry.id);
        }
    }
    let mut counted = BTreeSet::new();
    for (rel, ids) in outputs {
        let Some(row) = rows.get_mut(&rel) else {
            continue;
        };
        for id in ids {
            let path = cache.join(cooked_file_name(id));
            let bytes = match std::fs::read(&path) {
                Ok(bytes) => bytes,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(io_error(&path)(e)),
            };
            let size = bytes.len() as u64;
            row.cooked_bytes += size;
            if counted.insert(id) {
                report.totals.cooked_bytes += size;
            }
            measure(row, &bytes);
        }
    }
    Ok(())
}

/// Raises the row's measurements to those of one cooked file.
fn measure(row: &mut KitAssetRow, bytes: &[u8]) {
    let Ok((header, payload)) = decode_cooked_file(bytes) else {
        return;
    };
    let is = |type_path: &str| header.type_tag == regia_core::id::TypePathHash::of(type_path);
    if is("regia_asset::CookedMesh") {
        if let Ok(mesh) = CookedMesh::from_postcard(payload) {
            row.triangles = row.triangles.max(Some(full_detail_triangles(&mesh)));
            if let Some(skin) = &mesh.skin {
                row.bones = row.bones.max(Some(skin.joint_names.len() as u64));
            }
        }
    } else if is("regia_asset::CookedTexture") {
        if let Ok(texture) = CookedTexture::from_postcard(payload) {
            let size = [texture.width, texture.height];
            let longest = |s: [u32; 2]| s[0].max(s[1]);
            if row.texture_size.is_none_or(|old| longest(size) > longest(old)) {
                row.texture_size = Some(size);
            }
        }
    } else if is("regia_animation::Skeleton")
        && let Ok(skeleton) = postcard::from_bytes::<regia_animation::Skeleton>(payload)
    {
        row.bones = row.bones.max(Some(skeleton.joint_names.len() as u64));
    }
}

fn full_detail_triangles(mesh: &CookedMesh) -> u64 {
    let bytes = if let Some(lod) = mesh.lods.first() {
        u64::from(lod.index_byte_length)
    } else if mesh.submeshes.is_empty() {
        mesh.indices.len() as u64
    } else {
        mesh.submeshes
            .iter()
            .map(|s| u64::from(s.index_byte_length))
            .sum()
    };
    let width = match mesh.index_width {
        regia_asset::CookedIndexWidth::U16 => 2,
        regia_asset::CookedIndexWidth::U32 => 4,
    };
    bytes / width / 3
}

fn broken_limits(row: &KitAssetRow, limits: &KitLimits) -> Vec<KitLimitBreak> {
    let mut out = Vec::new();
    let mut over = |limit, value: Option<u64>, max: u64| {
        if let Some(value) = value.filter(|v| *v > max) {
            out.push(KitLimitBreak { limit, value, max });
        }
    };
    over("triangles", row.triangles, limits.triangles);
    let longest = row.texture_size.map(|[w, h]| u64::from(w.max(h)));
    over("texture_size", longest, u64::from(limits.texture_size));
    over("bones", row.bones, u64::from(limits.bones));
    if limits.texture_power_of_two
        && let Some(side) = row
            .texture_size
            .and_then(|size| size.into_iter().find(|side| *side > 0 && !side.is_power_of_two()))
    {
        out.push(KitLimitBreak {
            limit: "texture_power_of_two",
            value: u64::from(side),
            max: 1u64 << side.ilog2(),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_is_named_only_as_a_whole() {
        for (text, named) in [
            ("data table assets/a.csv not cooked", true),
            ("assets/a.csv: bad", true),
            ("see assets/a.csv.", true),
            ("assets/a.csv#mesh0 moved", true),
            ("assets/a.csv.bak", false),
            ("assets/a.csv2", false),
            ("old/assets/a.csv", false),
        ] {
            assert_eq!(names_path(text, "assets/a.csv"), named, "{text}");
        }
    }

    #[test]
    fn kinds_come_from_the_name() {
        for (name, kind) in [
            ("a/Hero.GLB", "mesh"),
            ("run.bvh", "animation"),
            ("rock.material.ron", "material"),
            ("rock.png", "texture"),
            ("maps.texpack.ron", "texture"),
            ("hit.wav", "audio"),
            ("cave.ambience.ron", "audio"),
            ("intro.webm", "video"),
            ("ui.ttf", "font"),
            ("town.tmx", "map"),
            ("hero.bin", "buffer"),
            ("loot.table.csv", "data"),
            ("LICENSE", "other"),
        ] {
            assert_eq!(kind_of_file(Path::new(name)), kind, "{name}");
        }
    }

    #[test]
    fn a_side_that_is_not_a_power_of_two_breaks_that_rule_only() {
        let mut row = new_row(Path::new("a.png"), 1);
        row.texture_size = Some([64, 48]);
        let mut limits = KitLimits::from(&ValidationConfig::default());
        assert!(broken_limits(&row, &limits).is_empty());
        limits.texture_power_of_two = true;
        assert_eq!(
            broken_limits(&row, &limits),
            vec![KitLimitBreak {
                limit: "texture_power_of_two",
                value: 48,
                max: 32
            }]
        );
    }

    #[test]
    fn the_scratch_manifest_keeps_cook_settings_and_drops_the_caches() {
        let dir = regia_test_utils::TempDir::new("kit-manifest");
        std::fs::write(
            dir.join(regia_core::brand::MANIFEST_FILE),
            "[project]\nname = \"x\"\n[cook]\ntexture_quality = \"draft\"\n[cook.shared_cache]\npath = \"/c\"\n\
             [cook.overlay_roots]\npaths = [\"x\"]\n[content]\nother = 1\n[content.diet]\nenabled = true\n",
        )
        .expect("manifest");
        let text = scratch_manifest(&dir).expect("scratch manifest");
        let table: toml::Table = text.parse().expect("toml");
        assert_eq!(table["cook"]["texture_quality"].as_str(), Some("draft"));
        assert!(table["cook"].get("shared_cache").is_none());
        assert!(table["cook"].get("overlay_roots").is_none());
        assert_eq!(table["content"]["diet"]["enabled"].as_bool(), Some(true));
        assert!(table["content"].get("other").is_none() && table.get("project").is_none());
    }
}
