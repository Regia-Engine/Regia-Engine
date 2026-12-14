// SPDX-License-Identifier: MPL-2.0
//! The foliage dynamics cook (`docs/specs/141-foliage-dynamics.md` § 3, § 8.1, § 11.2,
//! ADR-10974): a plant mesh with a skeleton becomes a modal model of its whole coupled branch
//! hierarchy, written as `.plantdyn.bin` v1 ([`regia_render::foliage_dynamics::PlantDynamics`]).
//!
//! Steps: the skeleton from the source ([`skeleton`]: a spec 68 plant export, a glTF skin, an
//! explicit skeleton, or the auto-rig of a static mesh [`auto_rig()`], ADR-10995); bones split so none is longer than
//! a quarter of its branch, merged to the bone budget, capped at 256; the two-influence vertex
//! binding; per-bone properties from the geometry and the preset ([`modal::PhysicalRig`]); the
//! generalized symmetric eigenproblem ([`eigen`]) and the lowest 16 mass-normalized modes with
//! per-mode damping, shapes, wind projections, participation factors and the static residual
//! ([`modal::ModalModel`]); contact capsules and break data; the cluster-group motion bounds over
//! the meshlet cooker's clusters ([`cluster_group_bounds`]). Deterministic: the same input gives
//! the same bytes. Original code.

pub mod adopt;
pub mod auto_rig;
pub mod eigen;
pub mod host;
pub mod mesh_file;
pub mod modal;
pub mod skeleton;

use std::path::Path;

use regia_procgen::plant::{PlantMesh, PlantSkeleton};
use regia_render::foliage_dynamics::{
    ClusterGroupBounds, FoliagePreset, FrequencyBand, MAX_CLUSTER_GROUPS, MAX_PLANT_BONES, NO_PARENT,
    PlantBindingSource, PlantBone, PlantBoneOverride, PlantCylinder, PlantDynError, PlantDynSource,
    PlantDynamics, PlantMode, PlantRuntimeParams, PlantSourceBone, VertexBinding, foliage_preset,
};
use regia_render::visbuffer::MeshletMesh;

use crate::meshlet::{MeshletSettings, build_meshlet_mesh};
pub use adopt::{
    AdoptOptions, AdoptOutcome, PresetMatch, SwayParams, adopt_paths, adopt_plant, adopt_plant_files,
    match_preset,
};
pub use auto_rig::{AutoRig, AutoRigOptions, AutoRigReport, WindHints, auto_rig_mesh};
pub use eigen::{
    EigenError, EigenPairs, generalized_eigen, lowest_dense, lowest_generalized_eigen_diagonal,
    selected_lowest_diagonal, symmetric_eigen,
};
pub use mesh_file::{PlantMeshFile, load_plant_mesh};
pub use modal::{ModalModel, PhysicalBone, PhysicalRig};
pub use skeleton::{PlantRig, RigBone, RigBranch, RigBranches, SkinJoint, VertexBranch, build_rig};

/// Small `[f64; 3]` helpers.
pub(crate) mod v3 {
    pub(crate) fn add(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
        [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
    }
    pub(crate) fn sub(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
        [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
    }
    pub(crate) fn scale(a: [f64; 3], s: f64) -> [f64; 3] {
        [a[0] * s, a[1] * s, a[2] * s]
    }
    pub(crate) fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
        a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
    }
    pub(crate) fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
        [
            a[1] * b[2] - a[2] * b[1],
            a[2] * b[0] - a[0] * b[2],
            a[0] * b[1] - a[1] * b[0],
        ]
    }
    pub(crate) fn len(a: [f64; 3]) -> f64 {
        dot(a, a).sqrt()
    }
    pub(crate) fn normalize(a: [f64; 3]) -> [f64; 3] {
        let l = len(a);
        if l > 0.0 { scale(a, 1.0 / l) } else { a }
    }
}

/// Why a cook failed. [`PlantDynCookError::code`] is the stable code.
#[derive(Debug, thiserror::Error, Clone, PartialEq)]
pub enum PlantDynCookError {
    /// The source document was refused.
    #[error(transparent)]
    Source(#[from] PlantDynError),
    /// The mesh or skeleton input is inconsistent; the message says what.
    #[error("plant dynamics input: {0}")]
    Input(String),
    /// More than 256 bones after the budget merge.
    #[error("{bones} bones after the merge, at most 256 per plant")]
    RigTooLarge {
        /// The bone count.
        bones: usize,
    },
    /// No skeleton source is available (an explicit source with no skeleton, or a mesh with no
    /// triangles to auto-rig).
    #[error("no rig: {0}")]
    NoRig(String),
    /// The auto-rig found no woody body (only flat or open parts), or the mesh file holds no mesh.
    #[error("not a plant: {0}")]
    NotAPlant(String),
    /// The eigen solve failed.
    #[error("modal analysis: {0}")]
    Eigen(EigenError),
    /// The meshlet clusters could not be built.
    #[error("meshlets: {0}")]
    Meshlets(String),
    /// Writing the cooked file failed.
    #[error("write {path}: {message}")]
    Write {
        /// The path.
        path: String,
        /// What failed.
        message: String,
    },
}

impl PlantDynCookError {
    /// The stable code (`foliage_rig_too_large`, `foliage_no_rig`, `foliage_not_a_plant`,
    /// `plantdyn_cook_input`, `plantdyn_cook_eigen`, `plantdyn_cook_meshlets`, `plantdyn_cook_write`,
    /// or the source document's code).
    pub fn code(&self) -> &'static str {
        match self {
            Self::Source(e) => e.code(),
            Self::Input(_) => "plantdyn_cook_input",
            Self::RigTooLarge { .. } => "foliage_rig_too_large",
            Self::NoRig(_) => "foliage_no_rig",
            Self::NotAPlant(_) => "foliage_not_a_plant",
            Self::Eigen(_) => "plantdyn_cook_eigen",
            Self::Meshlets(_) => "plantdyn_cook_meshlets",
            Self::Write { .. } => "plantdyn_cook_write",
        }
    }
}

/// The mesh the dynamics bind: positions, triangle indices and optional leaf flags.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PlantMeshInput {
    /// Object-space positions (+Y up, meters).
    pub positions: Vec<[f32; 3]>,
    /// Triangle-list indices.
    pub indices: Vec<u32>,
    /// Leaf or card vertices (empty: none, or the plant export's `_WIND.w` decides).
    pub leaf: Vec<bool>,
}

/// A spec 68 plant mesh flattened for the cook: every slot's vertices in slot order, the `_WIND`
/// and `_WIND_PIVOT` values, and the skeleton the mesh was made from.
#[derive(Clone, Debug, PartialEq)]
pub struct PlantExportMesh {
    /// The mesh.
    pub mesh: PlantMeshInput,
    /// `_WIND` per vertex.
    pub wind: Vec<[f32; 4]>,
    /// `_WIND_PIVOT` per vertex.
    pub wind_pivot: Vec<[f32; 3]>,
    /// The plant skeleton.
    pub skeleton: PlantSkeleton,
}

impl PlantExportMesh {
    /// Flattens a meshed plant (the LOD 0 the export writes).
    pub fn from_plant_mesh(plant: &PlantMesh) -> Self {
        let mut out = PlantMeshInput::default();
        let (mut wind, mut wind_pivot) = (Vec::new(), Vec::new());
        for slot in &plant.slots {
            let base = out.positions.len() as u32;
            out.positions.extend_from_slice(&slot.positions);
            out.indices.extend(slot.indices.iter().map(|i| base + i));
            wind.extend_from_slice(&slot.wind);
            wind_pivot.extend_from_slice(&slot.wind_pivot);
        }
        Self {
            mesh: out,
            wind,
            wind_pivot,
            skeleton: (*plant.skeleton).clone(),
        }
    }
}

/// Where [`cook_plant_dynamics`] takes the skeleton from. A non-empty `skeleton` in the source
/// document always wins (it is the edited skeleton).
#[derive(Clone, Copy, Debug)]
pub enum SkeletonInput<'a> {
    /// The plant export's skeleton and wind attributes (spec 68, layout 1).
    PlantExport {
        /// The skeleton the mesh was made from.
        skeleton: &'a PlantSkeleton,
        /// `_WIND` per vertex.
        wind: &'a [[f32; 4]],
        /// `_WIND_PIVOT` per vertex.
        wind_pivot: &'a [[f32; 3]],
    },
    /// A glTF skin.
    Skin {
        /// The joints.
        joints: &'a [SkinJoint],
        /// `JOINTS_0` per vertex.
        vertex_joints: &'a [[u16; 4]],
        /// `WEIGHTS_0` per vertex.
        vertex_weights: &'a [[f32; 4]],
    },
    /// The source document's explicit skeleton.
    Explicit,
    /// The auto-rig of a static mesh ([`auto_rig()`]).
    AutoRig,
    /// The auto-rig with plant-export `_WIND` (layout 1) attributes as hints
    /// ([`auto_rig::WindHints`]).
    AutoRigHinted {
        /// `_WIND` per vertex.
        wind: &'a [[f32; 4]],
        /// `_WIND_PIVOT` per vertex.
        wind_pivot: &'a [[f32; 3]],
    },
}

/// What a cook produced.
#[derive(Clone, Debug, PartialEq)]
pub struct PlantDynCook {
    /// The cooked model.
    pub model: PlantDynamics,
    /// The cook report.
    pub report: PlantDynReport,
}

/// The cook report (spec 141 § 9.1: bone count, binding, clusters).
#[derive(Clone, Debug, PartialEq)]
pub struct PlantDynReport {
    /// Bones in the model.
    pub bones: usize,
    /// Branch segments before the budget merge.
    pub segments_before_merge: usize,
    /// Modes kept.
    pub modes: usize,
    /// Vertices bound.
    pub vertices: usize,
    /// Meshlet clusters covered by the bounds.
    pub clusters: usize,
    /// Cluster groups.
    pub groups: usize,
    /// Total mass, kg.
    pub total_mass_kg: f64,
    /// The first mode's frequency, Hz.
    pub first_mode_hz: f64,
    /// The plant's height above its root, meters (the bounding cylinder).
    pub height_m: f64,
    /// The main stem's section diameter a quarter of the way up it (the plant's breast-height
    /// diameter), meters: the `d` of the frequency band.
    pub stem_diameter_m: f64,
    /// The first mode against the preset's field-measured band (spec 141 § 9.2).
    pub band: FrequencyBand,
    /// The band warning when the first mode lies outside it (`None` inside).
    pub band_warning: Option<String>,
    /// The auto-rig's report when the skeleton came from the auto-rig.
    pub auto_rig: Option<AutoRigReport>,
}

/// The auto-rig of a static plant mesh (spec 141 § 9.1, [`auto_rig::auto_rig_mesh`]) without
/// hints: its branches go through the same binding as every other source.
///
/// # Errors
///
/// [`PlantDynCookError::NoRig`] for a mesh without triangles, [`PlantDynCookError::NotAPlant`]
/// when no woody body is found, [`PlantDynCookError::Input`] for a budget outside 1..=256.
pub fn auto_rig(
    mesh: &PlantMeshInput,
    root: Option<[f32; 3]>,
    bone_budget: u32,
) -> Result<RigBranches, PlantDynCookError> {
    let options = AutoRigOptions {
        root,
        bone_budget,
        hints: None,
    };
    auto_rig_mesh(mesh, &options).map(|r| r.branches)
}

/// The explicit skeleton (`.plantdyn.ron` `skeleton`) of a fixed-joint rig: bones parent first,
/// one per segment, with their branch ids, joints and section radii. The auto-rig's output written
/// this way reads back through [`skeleton::branches_from_explicit`] with the same joints.
///
/// # Errors
///
/// [`PlantDynCookError`] from [`build_rig`] (an inconsistent branch list or more than 256 bones).
pub fn explicit_skeleton(branches: &RigBranches) -> Result<Vec<PlantSourceBone>, PlantDynCookError> {
    let fixed = RigBranches {
        branches: branches.branches.clone(),
        vertices: Vec::new(),
        fixed_joints: true,
    };
    let rig = build_rig(&fixed, &PlantMeshInput::default(), MAX_PLANT_BONES)?;
    Ok(rig
        .bones
        .iter()
        .map(|b| PlantSourceBone {
            parent: b.parent.map(|p| p as u16),
            branch: b.branch as u16,
            pivot: b.pivot.map(|x| x as f32),
            tip: b.tip.map(|x| x as f32),
            radius_m: b.radius.max(1e-4) as f32,
        })
        .collect())
}

/// Cooks a model straight from branches with a preset and a mode count (no mesh, no cluster
/// groups): the run-time tests and tools that need a physical plant without a source document.
///
/// # Errors
///
/// [`PlantDynCookError`] from the rig build or the modal analysis.
pub fn cook_branches(
    branches: &RigBranches,
    preset: &FoliagePreset,
    modes: usize,
    bone_budget: usize,
) -> Result<PlantDynamics, PlantDynCookError> {
    cook_branches_with_mesh(branches, &PlantMeshInput::default(), preset, modes, bone_budget)
}

/// [`cook_branches`] with a mesh bound to the branches (`branches.vertices` has one entry per
/// mesh vertex): its leaf triangles give each bone its leaf area, drag area and leaf mass and its
/// leaf envelope (spec 141 § 3.2), as a cooked source's mesh does. Tests and tools that need a
/// leafy plant without a source document use it.
///
/// # Errors
///
/// [`PlantDynCookError`] from the rig build or the modal analysis.
pub fn cook_branches_with_mesh(
    branches: &RigBranches,
    mesh: &PlantMeshInput,
    preset: &FoliagePreset,
    modes: usize,
    bone_budget: usize,
) -> Result<PlantDynamics, PlantDynCookError> {
    let rig = build_rig(branches, mesh, bone_budget)?;
    let physical = PhysicalRig::new(&rig, preset, &[])?;
    let modal = ModalModel::analyze(&physical, modes)?;
    Ok(assemble(
        preset.name,
        &physical,
        &modal,
        &rig,
        mesh,
        ClusterGroupBounds::default(),
    ))
}

/// Cooks an already built rig with a preset and per-bone overrides (no mesh, no cluster groups):
/// the weather tests re-cook a plant with added mass through it (spec 141 § 14 "Weather").
///
/// # Errors
///
/// [`PlantDynCookError`] from the physical properties or the modal analysis.
pub fn cook_rig(
    rig: &PlantRig,
    preset: &FoliagePreset,
    overrides: &[PlantBoneOverride],
    modes: usize,
) -> Result<PlantDynamics, PlantDynCookError> {
    let mesh = PlantMeshInput::default();
    let physical = PhysicalRig::new(rig, preset, overrides)?;
    let modal = ModalModel::analyze(&physical, modes)?;
    Ok(assemble(
        preset.name,
        &physical,
        &modal,
        rig,
        &mesh,
        ClusterGroupBounds::default(),
    ))
}

/// Cooks a plant (spec 141 § 3, § 8.1). `meshlets` are the plant's cooked clusters (the meshlet
/// cooker's output for the same vertex buffer); `None` builds them with the default settings.
///
/// # Errors
///
/// [`PlantDynCookError`]: the source refused, an inconsistent or non-finite input (or one whose
/// cooked model the `.plantdyn.bin` reader would refuse), no rig, more than 256 bones, a failed
/// eigen solve, or meshlets that cannot be built.
pub fn cook_plant_dynamics(
    source: &PlantDynSource,
    mesh: &PlantMeshInput,
    skeleton: SkeletonInput<'_>,
    meshlets: Option<&MeshletMesh>,
) -> Result<PlantDynCook, PlantDynCookError> {
    let _span = tracing::info_span!("plant_dynamics::cook", vertices = mesh.positions.len()).entered();
    source.validate()?;
    let preset =
        foliage_preset(&source.preset).ok_or_else(|| PlantDynError::UnknownPreset(source.preset.clone()))?;
    if let Some((v, p)) = mesh
        .positions
        .iter()
        .enumerate()
        .find(|(_, p)| !p.iter().all(|c| c.is_finite()))
    {
        return Err(PlantDynCookError::Input(format!(
            "vertex {v} has a non-finite position {p:?}"
        )));
    }
    let hints = match skeleton {
        SkeletonInput::AutoRigHinted { wind, wind_pivot } => Some(WindHints { wind, wind_pivot }),
        _ => None,
    };
    let auto_root = match &source.binding {
        PlantBindingSource::AutoRig { root } => Some(*root),
        _ => None,
    };
    let mut auto_report = None;
    let branches = if !source.skeleton.is_empty() {
        let mut branches = skeleton::branches_from_explicit(&source.skeleton, mesh)?;
        if let Some(root) = auto_root
            && mesh.indices.len() >= 3
        {
            // An auto-rigged plant: the unedited skeleton takes the auto-rig's own vertex
            // assignment; an edited one keeps its leaf clusters and binds the rest by distance.
            let options = AutoRigOptions {
                root,
                bone_budget: source.bone_budget,
                hints,
            };
            match auto_rig_mesh(mesh, &options) {
                Ok(rerun) if explicit_skeleton(&rerun.branches).ok().as_ref() == Some(&source.skeleton) => {
                    branches.vertices = rerun.branches.vertices;
                    auto_report = Some(rerun.report);
                }
                _ => branches.vertices = auto_rig::assign_vertices(mesh, &branches, hints),
            }
        }
        branches
    } else {
        match skeleton {
            SkeletonInput::PlantExport {
                skeleton,
                wind,
                wind_pivot,
            } => skeleton::branches_from_plant_export(skeleton, mesh, wind, wind_pivot)?,
            SkeletonInput::Skin {
                joints,
                vertex_joints,
                vertex_weights,
            } => skeleton::branches_from_skin(joints, mesh, vertex_joints, vertex_weights)?,
            SkeletonInput::Explicit => {
                return Err(PlantDynCookError::NoRig(
                    "the document's `skeleton` is empty".into(),
                ));
            }
            SkeletonInput::AutoRig | SkeletonInput::AutoRigHinted { .. } => {
                let options = AutoRigOptions {
                    root: auto_root.flatten(),
                    bone_budget: source.bone_budget,
                    hints,
                };
                let rig = auto_rig_mesh(mesh, &options)?;
                auto_report = Some(rig.report);
                rig.branches
            }
        }
    };
    let rig = build_rig(&branches, mesh, source.bone_budget as usize)?;
    let physical = PhysicalRig::new(&rig, preset, &source.overrides)?;
    let modal = ModalModel::analyze(&physical, source.modes as usize)?;
    let built;
    let meshlets = match meshlets {
        Some(m) => Some(m),
        None if mesh.indices.len() >= 3 => {
            built = build_meshlet_mesh(&mesh.positions, &mesh.indices, &MeshletSettings::default())
                .map_err(|e| PlantDynCookError::Meshlets(e.to_string()))?;
            Some(&built)
        }
        None => None,
    };
    let groups = match meshlets {
        Some(m) => cluster_group_bounds(&physical, &modal, &rig.binding, &mesh.positions, m)?,
        None => ClusterGroupBounds::default(),
    };
    let model = assemble(preset.name, &physical, &modal, &rig, mesh, groups);
    // The run time loads only what its reader accepts. Finite input can still overflow on the way
    // to `f32` (coordinates near `f32::MAX` give an infinite cylinder radius), so the cook reads
    // its own bytes back and refuses what the reader would.
    PlantDynamics::from_bytes(&model.to_bytes()).map_err(|e| {
        PlantDynCookError::Input(format!("the cooked model fails the `.plantdyn.bin` reader: {e}"))
    })?;
    let height_m = f64::from(model.cylinder.height);
    let stem_diameter_m = stem_diameter(&physical);
    let first_mode_hz = modal.omega[0] / std::f64::consts::TAU;
    let band = preset.check_first_mode(height_m, stem_diameter_m, first_mode_hz);
    let band_warning = band.warning(preset.name);
    if let Some(w) = &band_warning {
        tracing::warn!(target: "regia::foliage", "{}: {w}", source.mesh);
    }
    let report = PlantDynReport {
        bones: model.bones.len(),
        segments_before_merge: rig.segments_before_merge,
        modes: model.modes.len(),
        vertices: model.binding.len(),
        clusters: model.cluster_groups.cluster_group.len(),
        groups: usize::from(model.cluster_groups.group_count),
        total_mass_kg: physical.bones.iter().map(|b| b.mass).sum(),
        first_mode_hz,
        height_m,
        stem_diameter_m,
        band,
        band_warning,
        auto_rig: auto_report,
    };
    Ok(PlantDynCook { model, report })
}

/// The main stem's diameter a quarter of the way up it: the root bone's chain of continuing
/// segments, at a quarter of its length (spec 141 § 9.2's trunk diameter; a quarter avoids the
/// root flare and, on a shrub, the short thick crown below its stems).
fn stem_diameter(rig: &PhysicalRig) -> f64 {
    let mut chain = vec![0usize];
    let mut cur = 0usize;
    while let Some(next) = (cur + 1..rig.bones.len())
        .find(|&b| rig.bones[b].parent == Some(cur) && rig.bones[b].continues_parent)
    {
        chain.push(next);
        cur = next;
    }
    let total: f64 = chain.iter().map(|&b| rig.bones[b].length()).sum();
    let mut acc = 0.0;
    for &b in &chain {
        acc += rig.bones[b].length();
        if acc >= 0.25 * total {
            return 2.0 * rig.bones[b].radius;
        }
    }
    2.0 * rig.bones[0].radius
}

/// Writes `model` to `path` atomically (a temporary file beside it, then a rename).
///
/// # Errors
///
/// [`PlantDynCookError::Write`] when the directory or file cannot be written.
pub fn write_plantdyn_bin(path: &Path, model: &PlantDynamics) -> Result<(), PlantDynCookError> {
    let err = |e: std::io::Error| PlantDynCookError::Write {
        path: path.display().to_string(),
        message: e.to_string(),
    };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(err)?;
    }
    let tmp = path.with_extension(format!("bin.tmp{}", std::process::id()));
    std::fs::write(&tmp, model.to_bytes()).map_err(err)?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        err(e)
    })
}

/// Rounds a non-negative bound up into `f32` (with a small margin for the `f32` shapes the run time
/// evaluates), so a stored bound never falls below the `f64` one.
fn bound_f32(x: f64) -> f32 {
    ((x * (1.0 + 1e-5)) as f32).max(0.0)
}

/// Per-vertex, per-mode motion bounds `m_v,k` (spec 141 § 8.1): the displacement a vertex takes per
/// unit modal coordinate `k`, with the arc correction. The linear part is `|d_k(v)|`, the vertex's
/// exact first-order displacement `Σ_j ψ_jk × (v − c_j)` over its chain (`ψ_jk` the joint's
/// rotation vector per unit `q_k`), blended by the cooked parent weight like the vertex itself. The
/// arc correction is `Σ_j |ψ_jk| (ℓ_j(v) − |v − c_j|)`, with `ℓ_j(v)` the path length along the
/// chain from joint `j` to the vertex: the lever a bent chain gains when the rotations downstream
/// straighten it (zero on a straight branch). The rotation reconstruction moves a point on a chord no
/// longer than its arc, so a group radius `Σ_k |q_k| m_g,k` contains the vertices over the deflections
/// `cluster_group_bounds_contain_vertices` checks (joint angles up to 0.5 rad); it is not a bound for
/// arbitrarily large rotations. Mode-major output (`k * V + v`).
pub fn vertex_mode_bounds(
    rig: &PhysicalRig,
    modal: &ModalModel,
    binding: &[VertexBinding],
    positions: &[[f32; 3]],
) -> Vec<f64> {
    let nb = rig.bones.len();
    let nk = modal.modes();
    // ψ_jk per mode and joint.
    let psi: Vec<[f64; 3]> = (0..nk)
        .flat_map(|k| {
            let shape = modal.shape(k);
            (0..nb).map(move |j| {
                let [a0, a1] = rig.bones[j].axes;
                v3::add(v3::scale(a0, shape[2 * j]), v3::scale(a1, shape[2 * j + 1]))
            })
        })
        .collect();
    // Path length from each ancestor's pivot to the bone's pivot: (ancestor, length) pairs.
    let mut paths: Vec<Vec<(usize, f64)>> = Vec::with_capacity(nb);
    for (b, bone) in rig.bones.iter().enumerate() {
        let mut list = vec![(b, 0.0)];
        if let Some(p) = bone.parent {
            let step = v3::len(v3::sub(bone.pivot, rig.bones[p].pivot));
            list.extend(paths[p].iter().map(|&(j, l)| (j, l + step)));
        }
        paths.push(list);
    }
    // The linear displacement and the arc correction of `v` rigid on `bone`, per unit q_k.
    let rigid = |bone: usize, v: [f64; 3], k: usize| -> ([f64; 3], f64) {
        let reach = v3::len(v3::sub(v, rig.bones[bone].pivot));
        let mut d = [0.0; 3];
        let mut arc = 0.0;
        for &(j, l) in &paths[bone] {
            let r = v3::sub(v, rig.bones[j].pivot);
            let w = psi[k * nb + j];
            d = v3::add(d, v3::cross(w, r));
            arc += v3::len(w) * (l + reach - v3::len(r)).max(0.0);
        }
        (d, arc)
    };
    let nv = positions.len();
    let mut out = vec![0.0; nk * nv];
    for (v, (bind, pos)) in binding.iter().zip(positions).enumerate() {
        let b = usize::from(bind.bone).min(nb - 1);
        let p = pos.map(f64::from);
        let w = f64::from(bind.parent_weight) / 255.0;
        let parent = rig.bones[b].parent.filter(|_| bind.parent_weight > 0);
        for k in 0..nk {
            let (d_own, arc_own) = rigid(b, p, k);
            out[k * nv + v] = match parent {
                Some(par) => {
                    let (d_par, arc_par) = rigid(par, p, k);
                    let d = v3::add(v3::scale(d_own, 1.0 - w), v3::scale(d_par, w));
                    v3::len(d) + (1.0 - w) * arc_own + w * arc_par
                }
                None => v3::len(d_own) + arc_own,
            };
        }
    }
    out
}

/// Cluster-group motion bounds (spec 141 § 8.1): `m_c,k` is the largest `m_v,k` over a cluster's
/// vertices; clusters are grouped by their vertices' mean bone depth into at most eight groups, and
/// a group's bound is the largest over its clusters.
///
/// # Errors
///
/// [`PlantDynCookError::Meshlets`] when a cluster indexes past the vertex buffer.
pub fn cluster_group_bounds(
    rig: &PhysicalRig,
    modal: &ModalModel,
    binding: &[VertexBinding],
    positions: &[[f32; 3]],
    meshlets: &MeshletMesh,
) -> Result<ClusterGroupBounds, PlantDynCookError> {
    let _span = tracing::trace_span!(
        "plant_dynamics::cluster_bounds",
        clusters = meshlets.meshlets.len()
    )
    .entered();
    let nk = modal.modes();
    let nv = positions.len();
    let per_vertex = vertex_mode_bounds(rig, modal, binding, positions);
    let max_depth = rig.bones.iter().map(|b| b.depth).max().unwrap_or(0);
    let groups = (max_depth + 1).min(MAX_CLUSTER_GROUPS);
    let mut cluster_group = Vec::with_capacity(meshlets.meshlets.len());
    let mut mode_bounds = vec![0.0f64; groups * nk];
    for (c, m) in meshlets.meshlets.iter().enumerate() {
        let start = m.vertex_offset as usize;
        let verts = meshlets
            .vertices
            .get(start..start + m.vertex_count as usize)
            .ok_or_else(|| {
                PlantDynCookError::Meshlets(format!("cluster {c} indexes past the vertex list"))
            })?;
        let mut depth_sum = 0.0;
        for &v in verts {
            let v = v as usize;
            let bind = binding.get(v).ok_or_else(|| {
                PlantDynCookError::Meshlets(format!("cluster {c} names vertex {v} of {}", binding.len()))
            })?;
            depth_sum += rig.bones[usize::from(bind.bone).min(rig.bones.len() - 1)].depth as f64;
        }
        let mean = depth_sum / verts.len().max(1) as f64;
        let g = ((mean / (max_depth + 1) as f64 * groups as f64) as usize).min(groups - 1);
        cluster_group.push(g as u8);
        for k in 0..nk {
            let worst = verts
                .iter()
                .map(|&v| per_vertex[k * nv + v as usize])
                .fold(0.0f64, f64::max);
            let slot = &mut mode_bounds[g * nk + k];
            *slot = slot.max(worst);
        }
    }
    Ok(ClusterGroupBounds {
        cluster_group,
        group_count: groups as u8,
        mode_bounds: mode_bounds.into_iter().map(bound_f32).collect(),
    })
}

/// The cooked model from the analysis (all values narrowed to `f32`).
fn assemble(
    preset_name: &str,
    rig: &PhysicalRig,
    modal: &ModalModel,
    built: &PlantRig,
    mesh: &PlantMeshInput,
    cluster_groups: ClusterGroupBounds,
) -> PlantDynamics {
    let f = |x: f64| x as f32;
    let f3 = |v: [f64; 3]| v.map(|x| x as f32);
    let p = &rig.preset;
    let nb = rig.bones.len();
    let nk = modal.modes();
    let bones: Vec<PlantBone> = rig
        .bones
        .iter()
        .map(|b| PlantBone {
            parent: b.parent.map_or(NO_PARENT, |p| p as u16),
            pivot: f3(b.pivot),
            tip: f3(b.tip),
            axis0: f3(b.axes[0]),
            radius_m: f(b.radius),
            capsule_radius_m: f(b.capsule_radius),
            mass_kg: f(b.mass),
            stiffness: f(b.stiffness),
            drag_area_m2: f(b.drag_area),
            center_of_pressure: f3(b.center_of_pressure),
            section_modulus_m3: f(b.section_modulus),
            sample: b.sample as u8,
            depth: b.depth.min(255) as u8,
        })
        .collect();
    let modes: Vec<PlantMode> = (0..nk)
        .map(|k| PlantMode {
            omega: f(modal.omega[k]),
            zeta: f(modal.zeta[k]),
            participation: f3(modal.participation[k]),
        })
        .collect();
    let angle_shapes: Vec<[f32; 2]> = (0..nk)
        .flat_map(|k| {
            let shape = modal.shape(k);
            (0..nb).map(move |b| [shape[2 * b] as f32, shape[2 * b + 1] as f32])
        })
        .collect();
    // The bounding cylinder from the root: bone ends, capsules and vertices.
    let base = rig.bones[0].pivot;
    let mut radius = 0.0f64;
    let mut height = 0.0f64;
    let horiz = |q: [f64; 3]| (q[0] - base[0]).hypot(q[2] - base[2]);
    for b in &rig.bones {
        for q in [b.pivot, b.tip] {
            radius = radius.max(horiz(q) + b.capsule_radius);
            height = height.max(q[1] - base[1] + b.capsule_radius);
        }
    }
    for q in &mesh.positions {
        let q = q.map(f64::from);
        radius = radius.max(horiz(q));
        height = height.max(q[1] - base[1]);
    }
    PlantDynamics {
        preset: preset_name.to_owned(),
        params: PlantRuntimeParams {
            drag_coefficient: f(p.drag_coefficient),
            reconfiguration_exponent: f(p.reconfiguration_exponent),
            leaf_width_m: f(p.leaf_width_m),
            alpha_max_rad: f(p.alpha_max_rad),
            modulus_of_rupture_pa: f(p.modulus_of_rupture_pa),
            breakable: p.breakable,
        },
        total_mass_kg: f(rig.bones.iter().map(|b| b.mass).sum()),
        cylinder: PlantCylinder {
            base: f3(base),
            radius: f(radius),
            height: f(height),
        },
        sample_points: rig.sample_points.iter().map(|s| f3(*s)).collect(),
        modes,
        angle_shapes,
        displacement_shapes: modal.displacement.iter().map(|d| f3(*d)).collect(),
        wind_projections: modal.wind.iter().map(|w| f3(*w)).collect(),
        residual: modal.residual.iter().map(|r| [f3(r[0]), f3(r[1])]).collect(),
        bones,
        cluster_groups,
        binding: built.binding.clone(),
    }
}
