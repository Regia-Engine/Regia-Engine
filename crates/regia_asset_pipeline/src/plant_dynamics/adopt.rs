// SPDX-License-Identifier: MPL-2.0
//! The adopt migrator (spec 141 § 11.2, ADR-10995): a plant that sways through a `FoliageSway`
//! material becomes a dynamics plant. [`adopt_plant`] auto-rigs the mesh, picks the preset that
//! matches the sway, and cooks the `.plantdyn.ron` document it would write;
//! [`adopt_plant_files`] writes `.plantdyn.ron` and `.plantdyn.bin` (temporary files, then
//! renames). The caller keeps the material, and drops its sway stage only after
//! [`adopt_plant_files`] returns `Ok`: a failed adopt changes nothing.
//!
//! **Preset match.** A `FoliageSway` bends its plant's top by `amp · min(H / height_m, 1)²` with
//! `amp = min(stiffness · U, height_m / 2)` (spec 88); the cooked plant's top deflects by its
//! static response to a uniform wind `U` (drag `½ ρ C_d A U^(2+β)` at the four sample points, the
//! joint springs, the same rig). [`match_preset`] compares both at `U` = 10 m/s and picks the
//! preset with the smallest `|ln(δ_preset / δ_sway)|` among those whose height range holds the
//! mesh (all presets when none does); the static tip deflection under a wind load is the first
//! mode's stiffness for that load, which is what the sway's `stiffness` and `height_m` describe.
//! Ties go to the earlier table row.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use regia_render::foliage_dynamics::{
    FOLIAGE_PRESETS, FoliagePreset, PLANTDYN_BIN_SUFFIX, PLANTDYN_RON_SUFFIX, PlantBindingSource,
    PlantDynError, PlantDynSource, foliage_preset,
};

use super::auto_rig::{AutoRigOptions, AutoRigReport, WindHints, auto_rig_mesh};
use super::{
    PhysicalRig, PlantDynCook, PlantDynCookError, PlantMeshInput, PlantRig, SkeletonInput, build_rig,
    cook_plant_dynamics, explicit_skeleton, v3,
};

/// The wind speed the preset match compares at, m/s.
pub const MATCH_WIND_M_PER_S: f64 = 10.0;

/// Air density of the match's drag, kg/m³.
const AIR_DENSITY: f64 = 1.225;

/// The two `FoliageSway` values the match reads (spec 88).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SwayParams {
    /// Bend per meter per second of wind, meters.
    pub stiffness: f32,
    /// Height of full bend, meters.
    pub height_m: f32,
}

impl SwayParams {
    /// The sway's top offset at `wind` m/s for a plant `height` meters tall (its main bend).
    pub fn top_offset_m(&self, wind: f64, height: f64) -> f64 {
        let h = f64::from(self.height_m).max(1e-4);
        let amp = (f64::from(self.stiffness).max(0.0) * wind).min(0.5 * h);
        let t = (height / h).clamp(0.0, 1.0);
        amp * t * t
    }
}

/// Adopt options.
#[derive(Clone, Debug)]
pub struct AdoptOptions<'a> {
    /// The mesh path the document names (project-relative).
    pub mesh: String,
    /// The preset to use; `None` picks by [`match_preset`].
    pub preset: Option<String>,
    /// The sway to match (`None`: the `FoliageSway` default, 0.03 m per m/s over 2 m).
    pub sway: Option<SwayParams>,
    /// The ground point (the lowest vertex cluster when `None`).
    pub root: Option<[f32; 3]>,
    /// The bone budget (1..=256).
    pub bone_budget: u32,
    /// Plant-export `_WIND` hints, when the mesh carries layout 1.
    pub hints: Option<WindHints<'a>>,
}

impl AdoptOptions<'_> {
    /// Options for `mesh` with every other field at its default.
    pub fn new(mesh: impl Into<String>) -> Self {
        Self {
            mesh: mesh.into(),
            preset: None,
            sway: None,
            root: None,
            bone_budget: regia_render::foliage_dynamics::DEFAULT_BONE_BUDGET,
            hints: None,
        }
    }
}

/// One preset's match against the sway.
#[derive(Clone, Debug, PartialEq)]
pub struct PresetMatch {
    /// The preset.
    pub preset: &'static str,
    /// The cooked plant's static top deflection at [`MATCH_WIND_M_PER_S`], meters.
    pub tip_deflection_m: f64,
    /// The sway's top offset at the same wind, meters.
    pub sway_offset_m: f64,
    /// `|ln(tip / sway)|` (smaller is closer).
    pub score: f64,
    /// Whether the preset's height range holds the mesh.
    pub height_fits: bool,
}

/// What an adopt produced.
#[derive(Clone, Debug, PartialEq)]
pub struct AdoptOutcome {
    /// The `.plantdyn.ron` document (auto-rig binding, its skeleton, the preset).
    pub source: PlantDynSource,
    /// The cook of that document.
    pub cook: PlantDynCook,
    /// The auto-rig's report.
    pub auto_rig: AutoRigReport,
    /// Every candidate preset, best first (empty when the preset was given).
    pub candidates: Vec<PresetMatch>,
    /// The sway matched.
    pub sway: SwayParams,
    /// The files written (`.plantdyn.ron`, `.plantdyn.bin`), set by [`adopt_plant_files`].
    pub written: Option<(PathBuf, PathBuf)>,
}

/// The default sway the match uses when the caller has none (`FoliageSway::default`).
pub const DEFAULT_SWAY: SwayParams = SwayParams {
    stiffness: 0.03,
    height_m: 2.0,
};

/// Static top deflection of `rig` cooked with `preset` under a uniform wind of `wind` m/s along +X.
fn tip_deflection(rig: &PlantRig, preset: &FoliagePreset, wind: f64) -> Result<f64, PlantDynCookError> {
    let physical = PhysicalRig::new(rig, preset, &[])?;
    let areas = physical.sample_areas();
    let speed = wind.powf(2.0 + preset.reconfiguration_exponent);
    let forces: Vec<[f64; 3]> = areas
        .iter()
        .map(|a| [0.5 * AIR_DENSITY * preset.drag_coefficient * a * speed, 0.0, 0.0])
        .collect();
    let g = physical.sample_force(&forces);
    let theta = physical.static_solve(&g);
    let top = (0..physical.bones.len())
        .max_by(|&a, &b| {
            physical.bones[a].tip[1]
                .total_cmp(&physical.bones[b].tip[1])
                .then(b.cmp(&a))
        })
        .unwrap_or(0);
    let d = physical.point_displacement(top, physical.bones[top].tip, &theta);
    Ok(v3::len([d[0], 0.0, d[2]]))
}

/// Ranks the presets against `sway` for a built rig of a plant `height` meters tall (best first).
///
/// # Errors
///
/// [`PlantDynCookError::Input`] for an empty rig.
pub fn match_preset(
    rig: &PlantRig,
    sway: SwayParams,
    height: f64,
) -> Result<Vec<PresetMatch>, PlantDynCookError> {
    let _span = tracing::info_span!("plant_dynamics::match_preset", bones = rig.bones.len()).entered();
    let sway_offset = sway.top_offset_m(MATCH_WIND_M_PER_S, height).max(1e-6);
    let any_fits = FOLIAGE_PRESETS
        .iter()
        .any(|p| (p.height_range_m.0..=p.height_range_m.1).contains(&height));
    let mut out = Vec::new();
    for preset in FOLIAGE_PRESETS {
        let height_fits = (preset.height_range_m.0..=preset.height_range_m.1).contains(&height);
        if any_fits && !height_fits {
            continue;
        }
        let tip = tip_deflection(rig, preset, MATCH_WIND_M_PER_S)?;
        out.push(PresetMatch {
            preset: preset.name,
            tip_deflection_m: tip,
            sway_offset_m: sway_offset,
            score: (tip.max(1e-9) / sway_offset).ln().abs(),
            height_fits,
        });
    }
    // Stable: equal scores keep the table order.
    out.sort_by(|a, b| a.score.total_cmp(&b.score));
    Ok(out)
}

/// Adopts a plant in memory (spec 141 § 11.2): auto-rig, preset (given or matched), the document
/// and its cook. Nothing is written.
///
/// # Errors
///
/// [`PlantDynCookError`]: the auto-rig's errors (`foliage_no_rig`, `foliage_not_a_plant`), an
/// unknown given preset (`foliage_unknown_preset`), or the cook's.
pub fn adopt_plant(
    mesh: &PlantMeshInput,
    options: &AdoptOptions<'_>,
) -> Result<AdoptOutcome, PlantDynCookError> {
    let _span = tracing::info_span!("plant_dynamics::adopt", vertices = mesh.positions.len()).entered();
    let rig_options = AutoRigOptions {
        root: options.root,
        bone_budget: options.bone_budget,
        hints: options.hints,
    };
    let auto = auto_rig_mesh(mesh, &rig_options)?;
    let sway = options.sway.unwrap_or(DEFAULT_SWAY);
    let (preset, candidates) = match &options.preset {
        Some(name) => {
            let p = foliage_preset(name).ok_or_else(|| PlantDynError::UnknownPreset(name.clone()))?;
            (p.name, Vec::new())
        }
        None => {
            let built = build_rig(&auto.branches, mesh, options.bone_budget as usize)?;
            let ranked = match_preset(&built, sway, auto.report.height_m)?;
            let best = ranked.first().map_or("shrub", |m| m.preset);
            (best, ranked)
        }
    };
    let mut source = PlantDynSource::new(
        options.mesh.clone(),
        PlantBindingSource::AutoRig { root: options.root },
        preset,
    );
    source.bone_budget = options.bone_budget;
    source.skeleton = explicit_skeleton(&auto.branches)?;
    let input = match options.hints {
        Some(h) => SkeletonInput::AutoRigHinted {
            wind: h.wind,
            wind_pivot: h.wind_pivot,
        },
        None => SkeletonInput::AutoRig,
    };
    // The cook of the very document written, so a later re-cook gives the same bytes.
    let cook = cook_plant_dynamics(&source, mesh, input, None)?;
    Ok(AdoptOutcome {
        source,
        cook,
        auto_rig: auto.report,
        candidates,
        sway,
        written: None,
    })
}

/// The `.plantdyn.ron` and `.plantdyn.bin` paths beside a mesh: `<dir>/<stem>.plantdyn.*`, with
/// `<stem>` the file name without its `.glb` / `.gltf` suffix. `out_dir` replaces the mesh's
/// folder.
pub fn adopt_paths(mesh_file: &Path, out_dir: Option<&Path>) -> (PathBuf, PathBuf) {
    let name = mesh_file
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "plant".into());
    let lower = name.to_ascii_lowercase();
    let stem = [".glb", ".gltf"]
        .iter()
        .find(|s| lower.ends_with(*s))
        .map_or(name.as_str(), |s| &name[..name.len() - s.len()]);
    let dir = out_dir
        .map(Path::to_path_buf)
        .or_else(|| mesh_file.parent().map(Path::to_path_buf))
        .unwrap_or_default();
    (
        dir.join(format!("{stem}{PLANTDYN_RON_SUFFIX}")),
        dir.join(format!("{stem}{PLANTDYN_BIN_SUFFIX}")),
    )
}

/// Process-unique counter for staging and backup files so concurrent adopts never collide.
static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

/// Creates a unique temporary file beside `dest`, writes `bytes` and flushes it to disk.
///
/// Uses `create_new(true)` (`O_CREAT | O_EXCL` on Unix, `CREATE_NEW` on Windows) so a pre-existing
/// file or symlink at the candidate name is never opened or truncated; retries on name collision.
fn write_unique_temp(dest: &Path, bytes: &[u8]) -> std::io::Result<PathBuf> {
    use std::io::Write as _;
    let pid = std::process::id();
    for _ in 0..1024 {
        let seq = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let mut name = dest.file_name().map(|n| n.to_os_string()).unwrap_or_default();
        name.push(format!(".tmp{pid}-{seq}"));
        let candidate = dest.with_file_name(name);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(mut file) => {
                if let Err(e) = file.write_all(bytes).and_then(|()| file.sync_all()) {
                    drop(file);
                    let _ = std::fs::remove_file(&candidate);
                    return Err(e);
                }
                return Ok(candidate);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not allocate a unique temporary file",
    ))
}

/// Adopts `mesh` and writes `ron_path` and `bin_path`: both as exclusive unique temporary files
/// first, then renamed (the cooked model first). `Ok` means both files are in place; only then may
/// the caller drop the material's sway stage. On an error any previous cooked binary is restored
/// and nothing new is left behind (ADR-11749).
///
/// # Errors
///
/// [`adopt_plant`]'s errors, and [`PlantDynCookError::Write`] when a file cannot be written.
pub fn adopt_plant_files(
    mesh: &PlantMeshInput,
    options: &AdoptOptions<'_>,
    ron_path: &Path,
    bin_path: &Path,
) -> Result<AdoptOutcome, PlantDynCookError> {
    let mut outcome = adopt_plant(mesh, options)?;
    let text = outcome.source.to_ron_string()?;
    let bytes = outcome.cook.model.to_bytes();
    let err = |path: &Path, e: std::io::Error| PlantDynCookError::Write {
        path: path.display().to_string(),
        message: e.to_string(),
    };
    for path in [ron_path, bin_path] {
        if std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir()) {
            return Err(err(
                path,
                std::io::Error::new(
                    std::io::ErrorKind::IsADirectory,
                    "destination path is a directory",
                ),
            ));
        }
        if let Some(dir) = path.parent()
            && !dir.as_os_str().is_empty()
        {
            std::fs::create_dir_all(dir).map_err(|e| err(path, e))?;
        }
    }
    let bin_tmp = write_unique_temp(bin_path, &bytes).map_err(|e| err(bin_path, e))?;
    let ron_tmp = match write_unique_temp(ron_path, text.as_bytes()) {
        Ok(path) => path,
        Err(e) => {
            let _ = std::fs::remove_file(&bin_tmp);
            return Err(err(ron_path, e));
        }
    };
    // Keep a durable backup of any pre-existing regular binary so a failed source rename restores
    // it instead of deleting the previously published model (ADR-11749).
    let bin_backup = if std::fs::symlink_metadata(bin_path).is_ok_and(|m| m.is_file()) {
        let prior = match std::fs::read(bin_path) {
            Ok(prior) => prior,
            Err(e) => {
                let _ = std::fs::remove_file(&ron_tmp);
                let _ = std::fs::remove_file(&bin_tmp);
                return Err(err(bin_path, e));
            }
        };
        match write_unique_temp(bin_path, &prior) {
            Ok(backup) => Some(backup),
            Err(e) => {
                let _ = std::fs::remove_file(&ron_tmp);
                let _ = std::fs::remove_file(&bin_tmp);
                return Err(err(bin_path, e));
            }
        }
    } else {
        None
    };
    if let Err(e) = std::fs::rename(&bin_tmp, bin_path) {
        let _ = std::fs::remove_file(&ron_tmp);
        let _ = std::fs::remove_file(&bin_tmp);
        if let Some(backup) = &bin_backup {
            let _ = std::fs::remove_file(backup);
        }
        return Err(err(bin_path, e));
    }
    if let Err(e) = std::fs::rename(&ron_tmp, ron_path) {
        let _ = std::fs::remove_file(&ron_tmp);
        if let Some(backup) = &bin_backup {
            let _ = std::fs::rename(backup, bin_path);
        } else {
            let _ = std::fs::remove_file(bin_path);
        }
        return Err(err(ron_path, e));
    }
    if let Some(backup) = &bin_backup {
        let _ = std::fs::remove_file(backup);
    }
    outcome.written = Some((ron_path.to_path_buf(), bin_path.to_path_buf()));
    Ok(outcome)
}
