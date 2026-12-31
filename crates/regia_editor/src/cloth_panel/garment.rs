// SPDX-License-Identifier: MPL-2.0
// Original code (spec 55 § 11.12). The map edits are `regia_physics::cloth::maps::edit_values`, the
// preview is `regia_physics::cloth::preview::ClothPreview`, which garments in a level run too.

//! The garment side of the cloth panel (spec 55 § 11.12): a `.garment.ron` opened beside `.cloth.ron`
//! and `.soft.ron`, with its solver, its trained model, the maps of its layers and a preview that runs
//! the solver the file asks for.
//!
//! Paint works on one layer at a time ([`GarmentDoc::layer`]). Maps live in the source, so a stroke is
//! an ordinary undoable change of the file.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use regia::physics::cloth::garment::build::{BodyPose, GarmentSkeleton, map_default};
use regia::physics::cloth::garment::learned_drive::{LearnedDevice, LearnedReadback};
use regia::physics::cloth::garment::lod::{GarmentAsset, GarmentMeshes};
use regia::physics::cloth::garment::{GarmentError, GarmentLayerSource, LearnedClothParams};
use regia::physics::cloth::learned::weights::{ClothNetPrecision, ClothNetWeights};
use regia::physics::cloth::preview::{ClothPreview as GarmentSolver, GarmentLevel, PreviewBody};
use regia_asset_pipeline::garment_cook::{GarmentCookError, load_garment, load_model};
use regia_core::math::Isometry;
use regia_framework::cloth::garment::{GarmentLibrary, GarmentState, LearnedClothBackend, LoadedGarment};

use super::*;

/// The numeric parameters a garment file has, in inspector order.
pub const GARMENT_PARAMS: &[&str] = &[
    "dt",
    "substeps",
    "iterations",
    "min_iterations",
    "query_radius",
    "gamma",
    "contact_radius",
    "contact_stiffness",
    "friction_eps",
    "attach_stiffness",
    "stitch_stiffness",
    "damping",
    "gravity_scale",
    "wind_scale",
    "inertia_scale",
    "teleport_distance",
    "learned_max_distance",
    "max_substeps_per_frame",
];

/// Largest `iterations` of the panel's slider, the format's own limit.
pub const MAX_ITERATIONS: u32 = 30;
/// Most trained models the picker lists.
const MAX_MODEL_FILES: usize = 256;
/// Folders below the garment's own the picker looks into.
const MODEL_SEARCH_DEPTH: u32 = 3;
/// Preview steps between two counts of crossing triangles while the preview runs.
const CROSSING_STEPS: u64 = 15;
/// Most crossing pairs the gizmos draw.
const MAX_CROSSINGS_DRAWN: usize = 512;

/// The solvers a garment can ask for, with the names the agent methods use.
const SOLVERS: [(GarmentSolverChoice, &str); 4] = [
    (GarmentSolverChoice::Auto, "auto"),
    (GarmentSolverChoice::LearnedGpu, "learned_gpu"),
    (GarmentSolverChoice::Xpbd, "xpbd"),
    (GarmentSolverChoice::Skinned, "skinned"),
];

pub(super) fn solver_name(choice: GarmentSolverChoice) -> &'static str {
    SOLVERS
        .iter()
        .find(|(solver, _)| *solver == choice)
        .map_or("auto", |(_, name)| name)
}

fn solver_of(name: &str) -> Option<GarmentSolverChoice> {
    SOLVERS
        .iter()
        .find(|(_, solver)| *solver == name)
        .map(|(choice, _)| *choice)
}

fn solver_label(choice: GarmentSolverChoice) -> String {
    match choice {
        GarmentSolverChoice::Auto => tr!("ed-cloth-panel-solver-auto", "Auto"),
        GarmentSolverChoice::LearnedGpu => tr!("ed-cloth-panel-solver-learned", "Learned GPU"),
        GarmentSolverChoice::Xpbd => tr!("ed-cloth-panel-solver-xpbd", "XPBD"),
        GarmentSolverChoice::Skinned => tr!("ed-cloth-panel-solver-skinned", "Skinned"),
    }
}

/// Whether the parameter `name` is a whole number.
pub(super) fn is_count(name: &str) -> bool {
    matches!(
        name,
        "substeps" | "iterations" | "min_iterations" | "max_substeps_per_frame"
    )
}

/// Whether the panel draws `name` as the garment's iterations slider.
pub(super) fn has_slider(source: &PanelSource, name: &str) -> bool {
    matches!(source, PanelSource::Garment(_)) && name == "iterations"
}

/// The value of the parameter `name`; `None` for a name outside [`GARMENT_PARAMS`].
#[must_use]
pub fn garment_param(p: &LearnedClothParams, name: &str) -> Option<f32> {
    Some(match name {
        "dt" => p.dt,
        "substeps" => p.substeps as f32,
        "iterations" => p.iterations as f32,
        "min_iterations" => p.min_iterations as f32,
        "query_radius" => p.query_radius,
        "gamma" => p.gamma,
        "contact_radius" => p.contact_radius,
        "contact_stiffness" => p.contact_stiffness,
        "friction_eps" => p.friction_eps,
        "attach_stiffness" => p.attach_stiffness,
        "stitch_stiffness" => p.stitch_stiffness,
        "damping" => p.damping,
        "gravity_scale" => p.gravity_scale,
        "wind_scale" => p.wind_scale,
        "inertia_scale" => p.inertia_scale,
        "teleport_distance" => p.teleport_distance,
        "learned_max_distance" => p.learned_max_distance,
        "max_substeps_per_frame" => p.max_substeps_per_frame as f32,
        _ => return None,
    })
}

fn set_garment_param(p: &mut LearnedClothParams, name: &str, v: f32) -> Result<(), PanelError> {
    match name {
        "dt" => p.dt = v,
        "substeps" => p.substeps = count_of(v, name)?,
        "iterations" => {
            p.iterations = count_of(v, name)?;
            // The budget's floor cannot be above the count it starts from.
            p.min_iterations = p.min_iterations.min(p.iterations);
        }
        "min_iterations" => p.min_iterations = count_of(v, name)?,
        "query_radius" => p.query_radius = v,
        "gamma" => p.gamma = v,
        "contact_radius" => p.contact_radius = v,
        "contact_stiffness" => p.contact_stiffness = v,
        "friction_eps" => p.friction_eps = v,
        "attach_stiffness" => p.attach_stiffness = v,
        "stitch_stiffness" => p.stitch_stiffness = v,
        "damping" => p.damping = v,
        "gravity_scale" => p.gravity_scale = v,
        "wind_scale" => p.wind_scale = v,
        "inertia_scale" => p.inertia_scale = v,
        "teleport_distance" => p.teleport_distance = v,
        "learned_max_distance" => p.learned_max_distance = v,
        "max_substeps_per_frame" => p.max_substeps_per_frame = count_of(v, name)?,
        _ => {
            return Err(err(
                "unknown_param",
                format!(
                    "a garment has no parameter `{name}`; it has {}",
                    GARMENT_PARAMS.join(", ")
                ),
            ));
        }
    }
    Ok(())
}

/// A map with one value for every vertex.
fn uniform(value: f32) -> MapData {
    MapData::Sparse {
        default: value,
        entries: Vec::new(),
    }
}

/// Mean edge length in meters of the triangles of a sim mesh, 0 without any.
fn mean_edge(mesh: &SimView<'_>) -> f32 {
    let mut sum = 0.0;
    for triangle in mesh.triangles {
        let [a, b, c] = triangle.map(|v| mesh.positions[v as usize]);
        sum += a.distance(b) + b.distance(c) + c.distance(a);
    }
    sum / (3 * mesh.triangles.len()).max(1) as f32
}

/// The change that makes the active layer of the open garment of the fabric `name`.
pub(super) fn fabric_change(world: &World, name: &str) -> Result<ClothChange, PanelError> {
    let row = fabric_by_name(name).map_err(|e| PanelError::new(e.code(), e.to_string()))?;
    let doc = world
        .get_resource::<ClothPanel>()
        .and_then(|p| p.doc.as_ref())
        .ok_or_else(|| err("no_doc", "no cloth file is open; pass `path`"))?;
    let garment = doc.garment.as_ref().ok_or_else(|| {
        err(
            "unknown_param",
            "`fabric` is a garment setting; the open file does not have it",
        )
    })?;
    let mesh = sim(garment).ok_or_else(|| {
        err(
            "no_sim_mesh",
            "the bending value of a fabric depends on the layer's mesh, which did not load",
        )
    })?;
    let maps = FabricLayer::from(row.fabric)
        .maps(mean_edge(&mesh))
        .map_err(|e| err("bad_value", e.to_string()))?;
    Ok(ClothChange::Fabric {
        layer: garment.layer,
        maps,
    })
}

/// The fabric whose values the active layer has, to the last digit of the file.
fn active_fabric(source: &GarmentSource, doc: &GarmentDoc) -> Option<&'static str> {
    let layer = source.layers.get(doc.layer)?;
    let edge = mean_edge(&sim(doc)?);
    let row = FABRICS.iter().find(|row| {
        FabricLayer::from(row.fabric).maps(edge).is_ok_and(|maps| {
            maps.iter()
                .all(|(map, value)| layer.maps.get(*map) == Some(&uniform(*value)))
        })
    })?;
    Some(row.name)
}

/// Applies `change` to a garment. The caller validates the result.
pub(super) fn apply(source: &mut GarmentSource, change: &ClothChange) -> Result<(), PanelError> {
    match change {
        ClothChange::Param(name, v) => {
            set_garment_param(&mut source.learned_params, name, finite(*v, name)?)?
        }
        ClothChange::Solver(choice) => source.solver = *choice,
        ClothChange::Dat(on) => source.learned_params.dat = *on,
        ClothChange::Model(model) => source.model.clone_from(model),
        ClothChange::Fabric { layer, maps } => {
            let layer = source
                .layers
                .get_mut(*layer)
                .ok_or_else(|| err("unknown_layer", "the garment has no such layer"))?;
            for (map, value) in maps {
                layer.maps.insert((*map).to_owned(), uniform(*value));
            }
        }
        ClothChange::Tether(_)
        | ClothChange::Preset(_)
        | ClothChange::SelfCollision(_)
        | ClothChange::WindModel(_) => {
            return Err(err(
                "unknown_param",
                format!(
                    "`{}` is a cloth setting; a garment does not have it",
                    change.label()
                ),
            ));
        }
    }
    Ok(())
}

/// The trained model the open garment names.
#[derive(Clone, Debug)]
struct LoadedModel {
    reference: ModelRef,
    /// The weights, or the code and the message of what is wrong with the file.
    weights: Result<Arc<ClothNetWeights>, (String, String)>,
}

impl LoadedModel {
    fn load(garment: &Path, reference: &ModelRef) -> Self {
        let weights = match load_model(garment, &reference.path) {
            Ok((found, weights)) if found.blake3 == reference.blake3 => Ok(Arc::new(weights)),
            Ok((found, _)) => Err((
                "clothnet_hash_mismatch".to_owned(),
                format!(
                    "the garment expects {}, the file has {}; pick the model again to accept it",
                    reference.blake3, found.blake3
                ),
            )),
            Err(e) => Err((e.code().to_owned(), e.to_string())),
        };
        Self {
            reference: reference.clone(),
            weights,
        }
    }
}

/// What the panel holds of an open garment besides its source.
#[derive(Clone, Debug)]
pub struct GarmentDoc {
    full: PathBuf,
    meshes: Option<Arc<GarmentMeshes>>,
    skeleton: Option<Arc<GarmentSkeleton>>,
    /// The layer that paint, the color ramp and the selection work on.
    pub layer: usize,
    model: Option<LoadedModel>,
    /// The `.clothnet.bin` files near the garment, relative to it.
    model_files: Arc<Vec<String>>,
}

/// Loads the meshes and the model of the garment at `full`. The second value says why there are no
/// meshes; the parameters stay editable then.
pub(super) fn open(full: &Path, source: &GarmentSource) -> (GarmentDoc, Option<String>) {
    let (meshes, skeleton, error) = match load_garment(full) {
        Ok(loaded) => (Some(Arc::new(loaded.meshes)), loaded.skeleton.map(Arc::new), None),
        Err(e) => (None, None, Some(format!("{e} ({})", e.code()))),
    };
    let doc = GarmentDoc {
        full: full.to_path_buf(),
        meshes,
        skeleton,
        layer: 0,
        model: source.model.as_ref().map(|m| LoadedModel::load(full, m)),
        model_files: Arc::new(model_files(full)),
    };
    (doc, error)
}

/// The `.clothnet.bin` files in the garment's folder and a few levels below it, sorted.
fn model_files(garment: &Path) -> Vec<String> {
    fn walk(folder: &Path, prefix: &str, depth: u32, out: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(folder) else {
            return;
        };
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(std::fs::DirEntry::file_name);
        for entry in entries {
            if out.len() >= MAX_MODEL_FILES {
                return;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                if depth > 0 {
                    walk(&entry.path(), &format!("{prefix}{name}/"), depth - 1, out);
                }
            } else if name.to_ascii_lowercase().ends_with(".clothnet.bin") {
                out.push(format!("{prefix}{name}"));
            }
        }
    }
    let mut out = Vec::new();
    if let Some(folder) = garment.parent() {
        walk(folder, "", MODEL_SEARCH_DEPTH, &mut out);
    }
    out
}

impl ClothDoc {
    /// The open garment, when the file is one.
    #[must_use]
    pub fn garment(&self) -> Option<&GarmentDoc> {
        self.garment.as_ref()
    }

    /// Loads the model again when the source names another one than the loaded one.
    pub(super) fn sync_model(&mut self) {
        let (PanelSource::Garment(source), Some(doc)) = (&self.source, &mut self.garment) else {
            return;
        };
        if source.model.as_ref() != doc.model.as_ref().map(|m| &m.reference) {
            doc.model = source.model.as_ref().map(|m| LoadedModel::load(&doc.full, m));
        }
    }
}

/// The layer paint works on, as the source has it.
pub(super) fn active_layer(doc: &ClothDoc) -> Option<&GarmentLayerSource> {
    let PanelSource::Garment(source) = &doc.source else {
        return None;
    };
    source.layers.get(doc.garment.as_ref()?.layer)
}

/// The sim mesh of the active layer.
pub(super) fn sim(doc: &GarmentDoc) -> Option<SimView<'_>> {
    let mesh = &doc.meshes.as_ref()?.layers.get(doc.layer)?.sim;
    Some(SimView {
        positions: &mesh.positions,
        triangles: &mesh.triangles,
    })
}

/// The static name of a garment map.
fn map_name(name: &str) -> Option<&'static str> {
    GARMENT_MAP_NAMES.into_iter().find(|known| *known == name)
}

/// One value per vertex of the active layer when the layer stores the map `name`.
pub(super) fn stored_map(doc: &ClothDoc, name: &str) -> Option<Vec<f32>> {
    let len = sim(doc.garment.as_ref()?)?.positions.len();
    active_layer(doc)?
        .maps
        .get(name)?
        .expand(len, map_name(name)?)
        .ok()
}

/// Makes the layer called `name` the one paint works on.
pub(super) fn set_layer(world: &mut World, name: &str) -> Result<(), PanelError> {
    let mut panel = panel_mut(world);
    let doc = panel
        .doc
        .as_mut()
        .ok_or_else(|| err("no_doc", "no cloth file is open"))?;
    let (PanelSource::Garment(source), Some(garment)) = (&doc.source, &mut doc.garment) else {
        return Err(err(
            "unknown_layer",
            format!(
                "only a garment has layers, the open file is a {}",
                doc.source.kind()
            ),
        ));
    };
    let index = source
        .layers
        .iter()
        .position(|layer| layer.name == name)
        .ok_or_else(|| {
            let names: Vec<&str> = source.layers.iter().map(|layer| layer.name.as_str()).collect();
            err(
                "unknown_layer",
                format!("the garment has no layer `{name}`; it has {}", names.join(", ")),
            )
        })?;
    if garment.layer != index {
        garment.layer = index;
        // The selection holds vertices of the layer it was made on.
        panel.selected.clear();
    }
    Ok(())
}

/// The change that makes the open garment use the model at `path`, which is relative to the garment.
pub(super) fn model_change(world: &World, path: &str) -> Result<ClothChange, PanelError> {
    let garment = world
        .get_resource::<ClothPanel>()
        .and_then(|p| p.doc.as_ref())
        .ok_or_else(|| err("no_doc", "no cloth file is open; pass `path`"))?
        .garment
        .as_ref()
        .ok_or_else(|| {
            err(
                "unknown_param",
                "`model` is a garment setting; the open file does not have it",
            )
        })?;
    let (reference, _) = load_model(&garment.full, path)
        .map_err(|e| err("bad_model", format!("{path}: {e} ({})", e.code())))?;
    Ok(ClothChange::Model(Some(reference)))
}

/// The garment changes an edit call asks for. A model comes before a solver that needs it, and is taken
/// away after the solver that needed it.
pub(super) fn changes_of(world: &World, params: &Value) -> Result<Vec<ClothChange>, RpcError> {
    let mut out = Vec::new();
    let mut remove_model = false;
    let doc = world.get_resource::<ClothPanel>().and_then(|p| p.doc.as_ref());
    if doc.is_some_and(|doc| doc.garment.is_none())
        && let Some(key) = ["solver", "learned_iterations", "dat", "model", "fabric"]
            .into_iter()
            .find(|key| params.get(*key).is_some())
    {
        return Err(err(
            "unknown_param",
            format!("`{key}` is a garment setting; the open file does not have it"),
        )
        .rpc(HINT));
    }
    match params.get("model") {
        None => {}
        Some(Value::Null) => remove_model = true,
        Some(Value::String(path)) => out.push(model_change(world, path).map_err(|e| e.rpc(HINT))?),
        Some(_) => {
            return Err(RpcError::invalid_params(
                "`model` must be a .clothnet.bin path relative to the garment, or null",
            ));
        }
    }
    if let Some(solver) = params.get("solver").filter(|v| !v.is_null()) {
        let choice = solver
            .as_str()
            .and_then(solver_of)
            .ok_or_else(|| RpcError::invalid_params("`solver` must be auto, learned_gpu, xpbd or skinned"))?;
        out.push(ClothChange::Solver(choice));
    }
    if remove_model {
        out.push(ClothChange::Model(None));
    }
    if let Some(n) = num(params, "learned_iterations")? {
        out.push(ClothChange::Param("iterations".into(), n));
    }
    if let Some(on) = bool_param(params, "dat")? {
        out.push(ClothChange::Dat(on));
    }
    match params.get("fabric") {
        None | Some(Value::Null) => {}
        Some(Value::String(name)) => out.push(fabric_change(world, name).map_err(|e| e.rpc(HINT))?),
        Some(_) => {
            return Err(RpcError::invalid_params(
                "`fabric` must be a name from physics.cloth_fabrics",
            ));
        }
    }
    Ok(out)
}

// ------------------------------------------------------------------------------------- paint

/// Keeps a painted value inside what the garment format accepts for the map.
fn painted_value(map: &str, value: f32) -> f32 {
    match map {
        "tri_ke" | "tri_ka" | "edge_ke" | "reach" => value.max(0.0),
        "density" => value.max(1.0e-4),
        "friction" => value.clamp(0.0, 2.0),
        "attach" | "sim_mix" => value.clamp(0.0, 1.0),
        // A vertex is held or it is not.
        "pin" => {
            if value >= 0.5 {
                1.0
            } else {
                0.0
            }
        }
        _ => value,
    }
}

/// Paints `dabs` on the brush's map of the active layer. `Ok(None)` when `keep_going` says stop.
pub(super) fn paint_dab_list(
    before: Snapshot,
    dabs: &[Dab],
    brush: &ClothBrush,
    mut keep_going: impl FnMut(usize, usize) -> bool,
) -> Result<Option<PreparedPaint>, PanelError> {
    let no_mesh = || err("no_sim_mesh", "the garment's meshes did not load");
    let map = map_name(&brush.map).ok_or_else(|| err("bad_value", "not a map of a garment"))?;
    let default = map_default(map).unwrap_or(0.0);
    let base = before.garment.as_ref().ok_or_else(no_mesh)?;
    let meshes = base.meshes.as_ref().ok_or_else(no_mesh)?;
    let mesh = &meshes.layers.get(base.layer).ok_or_else(no_mesh)?.sim;
    let PanelSource::Garment(source) = &before.source else {
        return Err(no_mesh());
    };
    let layer = source.layers.get(base.layer).ok_or_else(no_mesh)?;
    let old = match layer.maps.get(map) {
        Some(data) => data
            .expand(mesh.positions.len(), map)
            .map_err(|e| err("bad_value", format!("{e} ({})", e.code())))?,
        None => vec![default; mesh.positions.len()],
    };
    let mut values = old.clone();
    for (index, dab) in dabs.iter().enumerate() {
        if !keep_going(index, dabs.len()) {
            return Ok(None);
        }
        if dab.strength != 0.0 {
            values = edit_values(
                &values,
                &mesh.positions,
                &mesh.triangles,
                &sphere_edit(brush.value, *dab),
            )
            .map_err(|e| err("bad_value", format!("{e} ({})", e.code())))?;
        }
    }
    for value in &mut values {
        *value = painted_value(map, *value);
    }
    let changed = old
        .iter()
        .zip(&values)
        .filter(|(a, b)| a.to_bits() != b.to_bits())
        .count();
    let after = if changed == 0 {
        None
    } else {
        let mut painted = source.clone();
        painted.layers[base.layer]
            .maps
            .insert(map.to_owned(), MapData::Dense(values));
        painted
            .validate()
            .map_err(|e| err("bad_value", format!("{e} ({})", e.code())))?;
        Some(Snapshot {
            source: PanelSource::Garment(painted),
            ..before.clone()
        })
    };
    Ok(Some(PreparedPaint {
        before,
        after,
        dabs: dabs.iter().map(|dab| dab.position.to_array()).collect(),
        changed,
    }))
}

// ------------------------------------------------------------------------------------- preview

/// The simulate preview of a garment: the solver a level runs, on the rest pose of the garment's
/// skeleton. It has no body proxies, which belong to a character; the garment's own stand-ins and its
/// body mesh collide.
#[derive(Debug)]
pub struct GarmentPreview {
    /// The solver.
    pub cloth: GarmentSolver,
    /// Fixed steps run.
    pub steps: u64,
    /// Why the preview is not on the level the file asks for: a stable code and a sentence.
    pub fallback: Option<(String, String)>,
    /// Steps the solver threw away because they blew up.
    pub faults: u64,
    /// Pairs of crossing triangles at the last count.
    pub crossings: Vec<[u32; 2]>,
}

fn device_of(world: &World) -> Option<LearnedDevice> {
    if let Some(device) = world
        .get_resource::<LearnedClothBackend>()
        .and_then(LearnedClothBackend::device)
    {
        return Some(device.clone());
    }
    world
        .get_resource::<regia_render::RenderDevice>()
        .map(|render| LearnedDevice::Gpu {
            device: render.device.clone(),
            queue: render.queue.clone(),
            readback: LearnedReadback::Latest,
        })
}

/// Turns the learned solver on, or says why it cannot run: a code and a sentence.
fn enable_learned(
    world: &World,
    choice: GarmentSolverChoice,
    doc: &GarmentDoc,
    cloth: &mut GarmentSolver,
) -> Result<(), (String, String)> {
    let because = |code: &str, message: &str| (code.to_owned(), message.to_owned());
    let model = doc
        .model
        .as_ref()
        .ok_or_else(|| because("model_unavailable", "the garment names no trained model"))?;
    let weights = model.weights.as_ref().map_err(Clone::clone)?;
    let device = device_of(world)
        .ok_or_else(|| because("cloth_gpu_unavailable", "there is no graphics device to run on"))?;
    device
        .check()
        .map_err(|message| because("cloth_gpu_unavailable", &message))?;
    if choice == GarmentSolverChoice::Auto {
        let domain = world
            .get_resource::<LearnedClothBackend>()
            .map(|backend| backend.domain)
            .unwrap_or_default();
        if let Some(message) = cloth.garment().outside_domain(&domain) {
            return Err(because("garment_outside_model_domain", &message));
        }
    }
    cloth
        .enable_learned(weights, &device)
        .map_err(|e| (e.code().to_owned(), e.to_string()))?;
    cloth
        .set_level(GarmentLevel::LearnedGpu)
        .map_err(|e| (e.code().to_owned(), e.to_string()))
}

pub(super) fn build_preview(world: &World) -> Result<GarmentPreview, PanelError> {
    let panel = world
        .get_resource::<ClothPanel>()
        .ok_or_else(|| err("no_doc", "no cloth file is open"))?;
    let doc = panel
        .doc
        .as_ref()
        .ok_or_else(|| err("no_doc", "no cloth file is open"))?;
    let (PanelSource::Garment(source), Some(garment)) = (&doc.source, &doc.garment) else {
        return Err(err("no_sim_mesh", "the open file is not a garment"));
    };
    let meshes = garment.meshes.as_ref().ok_or_else(|| {
        err(
            "no_sim_mesh",
            format!(
                "the garment's meshes did not load: {}",
                doc.sim_error.as_deref().unwrap_or("no reason given")
            ),
        )
    })?;
    let mut source = (**source).clone();
    let choice = source.solver;
    source.collision.proxies.clear();
    let bad = |e: &dyn std::fmt::Display, code: &str| err("bad_value", format!("{e} ({code})"));
    let asset =
        GarmentAsset::cook(&source, meshes, garment.skeleton.as_deref()).map_err(|e| bad(&e, e.code()))?;
    let cooked = asset
        .lods()
        .first()
        .and_then(|lod| lod.garment.clone())
        .ok_or_else(|| err("no_sim_mesh", "the garment has nothing to simulate"))?;
    let body = PreviewBody {
        skeleton: garment.skeleton.as_deref().cloned(),
        proxies: Vec::new(),
        body_mesh: asset.body_mesh().cloned(),
    };
    let mut cloth =
        GarmentSolver::with_time_step(cooked, body, PREVIEW_STEP).map_err(|e| bad(&e, e.code()))?;
    let place = target_world(world, panel.target);
    let (_, rotation, translation) = place.to_scale_rotation_translation();
    let joints = garment
        .skeleton
        .as_ref()
        .map(|skeleton| {
            skeleton
                .bind_pose()
                .into_iter()
                .map(|joint| place * joint)
                .collect()
        })
        .unwrap_or_default();
    cloth
        .reset(&BodyPose {
            root: Isometry::new(rotation, translation),
            joints,
        })
        .map_err(|e| bad(&e, e.code()))?;
    let mut fallback = None;
    match choice {
        GarmentSolverChoice::Skinned => cloth
            .set_level(GarmentLevel::Skinned)
            .map_err(|e| bad(&e, e.code()))?,
        GarmentSolverChoice::Xpbd => {}
        GarmentSolverChoice::Auto | GarmentSolverChoice::LearnedGpu => {
            if let Err(reason) = enable_learned(world, choice, garment, &mut cloth) {
                cloth.disable_learned();
                fallback = Some(reason);
            }
        }
    }
    Ok(GarmentPreview {
        cloth,
        steps: 0,
        fallback,
        faults: 0,
        crossings: Vec::new(),
    })
}

impl GarmentPreview {
    pub(super) fn step(&mut self, steps: u32) -> Result<u64, PanelError> {
        let mut faults = Vec::new();
        for _ in 0..steps {
            if let Err(e) = self.cloth.step(PREVIEW_STEP) {
                if self.cloth.level() != GarmentLevel::LearnedGpu {
                    return Err(err("bad_value", format!("{e} ({})", e.code())));
                }
                // The device refused the garment: the preview goes on where a level would.
                self.cloth.disable_learned();
                self.fallback = Some((e.code().to_owned(), e.to_string()));
            }
            self.cloth.drain_faults(&mut faults);
            self.steps += 1;
            if self.steps.is_multiple_of(CROSSING_STEPS) {
                self.crossings = self.cloth.intersections();
            }
        }
        if steps > 1 && !self.steps.is_multiple_of(CROSSING_STEPS) {
            self.crossings = self.cloth.intersections();
        }
        self.faults += faults.len() as u64;
        if let Some(fault) = faults.last() {
            self.fallback = Some((
                fault.reason.to_owned(),
                format!(
                    "the {} step blew up and was thrown away, the garment goes on as {}",
                    fault.from.name(),
                    fault.to.name()
                ),
            ));
        }
        Ok(self.steps)
    }

    pub(super) fn json(&self) -> Value {
        let output = self.cloth.output();
        let sum = output
            .iter()
            .fold(Vec3::ZERO, |sum, vertex| sum + vertex.position);
        json!({
            "steps": self.steps,
            "digest": format!("{:016x}", self.cloth.replay_digest()),
            "centroid": (sum / output.len().max(1) as f32).to_array(),
        })
    }

    /// The preview mesh, two edges per triangle.
    pub(super) fn segments(&self, out: &mut Vec<Segment>) {
        let output = self.cloth.output();
        let corners = |triangle: [usize; 3]| {
            triangle.map(|i| output.get(i).map_or(Vec3::ZERO, |vertex| vertex.position))
        };
        for (index, triangle) in self.cloth.triangles().iter().enumerate() {
            if self.cloth.triangle_visible(index) {
                let p = corners(*triangle);
                out.push((p[0], p[1], CLOTH_PREVIEW));
                out.push((p[1], p[2], CLOTH_PREVIEW));
            }
        }
    }

    /// The outlines of the triangles that cross each other.
    pub(super) fn crossing_shape(&self) -> ClothGizmoShape {
        let output = self.cloth.output();
        let triangles = self.cloth.triangles();
        let mut segments = Vec::new();
        for index in self.crossings.iter().take(MAX_CROSSINGS_DRAWN).flatten() {
            let Some(triangle) = triangles.get(*index as usize) else {
                continue;
            };
            let p = triangle.map(|i| output.get(i).map_or(Vec3::ZERO, |vertex| vertex.position));
            for k in 0..3 {
                segments.push((p[k], p[(k + 1) % 3], CLOTH_INTERSECTION));
            }
        }
        ClothGizmoShape {
            kind: "intersection",
            vertex: None,
            segments,
        }
    }
}

// ------------------------------------------------------------------------------------- telemetry

/// How the garment runs: the preview while it is on, else the target instance.
#[derive(Clone, Debug, PartialEq)]
pub struct GarmentTelemetry {
    /// `preview` or `instance`.
    pub from: &'static str,
    /// The level it runs on: `learned_gpu`, `xpbd` or `skinned`.
    pub level: &'static str,
    /// Why it is not on the level it asks for.
    pub fallback: Option<(String, String)>,
    /// Iterations per substep of the learned solver.
    pub iterations: Option<u32>,
    /// GPU milliseconds of one step, once the device measured one.
    pub gpu_ms: Option<f32>,
    /// Residual of the learned solver's last step.
    pub residual: Option<f32>,
    /// Pairs of crossing triangles; an instance does not count them.
    pub intersections: Option<usize>,
    /// Steps thrown away because they blew up.
    pub nan_faults: u64,
}

fn level_name(level: GarmentLevel) -> &'static str {
    match level {
        GarmentLevel::LearnedGpu => "learned_gpu",
        GarmentLevel::XpbdLod => "xpbd",
        GarmentLevel::Skinned => "skinned",
    }
}

fn read_telemetry(
    from: &'static str,
    cloth: Option<&GarmentSolver>,
    level: GarmentLevel,
    fallback: Option<(String, String)>,
    intersections: Option<usize>,
    nan_faults: u64,
) -> GarmentTelemetry {
    let status = cloth
        .filter(|_| level == GarmentLevel::LearnedGpu)
        .and_then(GarmentSolver::learned_status);
    GarmentTelemetry {
        from,
        level: level_name(level),
        fallback,
        iterations: status.as_ref().map(|s| s.iterations),
        gpu_ms: status.as_ref().filter(|s| s.measured).map(|s| s.step_ms),
        residual: status
            .as_ref()
            .map(|s| s.stats.residual)
            .filter(|r| r.is_finite()),
        intersections,
        nan_faults,
    }
}

/// How the open garment runs; `None` with neither a preview nor an instance.
pub(super) fn telemetry(world: &World, panel: &ClothPanel) -> Option<GarmentTelemetry> {
    if let Some(preview) = &panel.garment_preview {
        return Some(read_telemetry(
            "preview",
            Some(&preview.cloth),
            preview.cloth.level(),
            preview.fallback.clone(),
            Some(preview.crossings.len()),
            preview.faults,
        ));
    }
    let state = world.get::<GarmentState>(panel.target?)?;
    let fallback = state.fallback_reason().map(|reason| {
        let message = state.problem().map_or_else(String::new, |p| p.message.clone());
        (reason.to_owned(), message)
    });
    Some(read_telemetry(
        "instance",
        state.preview(),
        state.level(),
        fallback,
        None,
        state.faults(),
    ))
}

impl GarmentTelemetry {
    pub(super) fn json(&self) -> Value {
        json!({
            "from": self.from,
            "fallback_level": self.level,
            "fallback_reason": self.fallback.as_ref().map(|(code, _)| code),
            "fallback_message": self.fallback.as_ref().map(|(_, message)| message),
            "iterations": self.iterations,
            "gpu_ms": self.gpu_ms,
            "residual": self.residual,
            "intersections": self.intersections,
            "nan_faults": self.nan_faults,
        })
    }
}

fn precision_name(precision: ClothNetPrecision) -> &'static str {
    match precision {
        ClothNetPrecision::F32 => "f32",
        ClothNetPrecision::F16 => "f16",
    }
}

pub(super) fn source_json(source: &GarmentSource, doc: Option<&GarmentDoc>) -> Value {
    let p = &source.learned_params;
    let params: serde_json::Map<String, Value> = GARMENT_PARAMS
        .iter()
        .filter_map(|n| garment_param(p, n).map(|v| ((*n).to_owned(), json!(v))))
        .collect();
    let active = doc.map_or(0, |doc| doc.layer);
    let model = source.model.as_ref().map(|reference| {
        let loaded = doc
            .and_then(|doc| doc.model.as_ref())
            .filter(|loaded| loaded.reference == *reference);
        let weights = loaded.map(|loaded| &loaded.weights);
        json!({
            "path": reference.path,
            "blake3": reference.blake3,
            "precision": weights.and_then(|w| w.as_ref().ok()).map(|w| precision_name(w.precision())),
            "error": weights.and_then(|w| w.as_ref().err()).map(|(code, _)| code),
        })
    });
    let layers: Vec<Value> = source
        .layers
        .iter()
        .enumerate()
        .map(|(index, layer)| {
            let sim = doc.and_then(|doc| doc.meshes.as_ref()?.layers.get(index));
            json!({
                "name": layer.name,
                "layer_index": layer.layer_index,
                "vertices": sim.map(|mesh| mesh.sim.positions.len()),
                "maps": layer.maps.keys().collect::<Vec<_>>(),
            })
        })
        .collect();
    json!({
        "kind": "garment",
        "name": source.name,
        "solver": solver_name(source.solver),
        "params": params,
        "dat": p.dat,
        "model": model,
        "models": doc.map(|doc| &*doc.model_files),
        "layer": source.layers.get(active).map(|layer| &layer.name),
        "fabric": doc.and_then(|doc| active_fabric(source, doc)),
        "layers": layers,
        "lods": source.lods.len(),
        "maps": source.layers.get(active).map(|layer| layer.maps.keys().collect::<Vec<_>>()),
    })
}

// ------------------------------------------------------------------------------------- UI

/// What the garment widgets ask for.
#[derive(Default)]
pub(super) struct GarmentAsk {
    pub change: Option<ClothChange>,
    /// A model to load and use, relative to the garment.
    pub model: Option<String>,
    pub layer: Option<String>,
    /// A fabric for the active layer.
    pub fabric: Option<&'static str>,
}

/// The solver, `DAT`, model and layer pickers and the telemetry strip.
pub(super) fn draw(
    ui: &mut egui::Ui,
    source: &GarmentSource,
    doc: &GarmentDoc,
    telemetry: Option<&GarmentTelemetry>,
) -> GarmentAsk {
    let mut ask = GarmentAsk::default();
    ui.horizontal(|ui| {
        let mut solver = source.solver;
        egui::ComboBox::from_id_salt("garment-solver")
            .selected_text(tr!(
                "ed-cloth-panel-solver",
                "solver: { $solver }",
                solver = solver_label(solver)
            ))
            .show_ui(ui, |ui| {
                for (choice, _) in SOLVERS {
                    ui.selectable_value(&mut solver, choice, solver_label(choice));
                }
            });
        if solver != source.solver {
            ask.change = Some(ClothChange::Solver(solver));
        }
        let mut dat = source.learned_params.dat;
        if ui
            .checkbox(&mut dat, tr!("ed-cloth-panel-dat", "DAT"))
            .on_hover_text(tr!(
                "ed-cloth-panel-dat-hint",
                "Divide and truncate: limit each step of the learned solver so that layers cannot pass through each other."
            ))
            .changed()
        {
            ask.change = Some(ClothChange::Dat(dat));
        }
    });
    let current = source.model.as_ref().map(|m| m.path.as_str());
    egui::ComboBox::from_id_salt("garment-model")
        .selected_text(tr!(
            "ed-cloth-panel-model",
            "model: { $model }",
            model = current.unwrap_or("none")
        ))
        .show_ui(ui, |ui| {
            if ui
                .selectable_label(current.is_none(), tr!("ed-cloth-panel-none", "none"))
                .clicked()
                && current.is_some()
            {
                ask.change = Some(ClothChange::Model(None));
            }
            for file in doc.model_files.iter() {
                // Picking the current file again accepts its new content.
                if ui
                    .selectable_label(current == Some(file.as_str()), file.as_str())
                    .clicked()
                {
                    ask.model = Some(file.clone());
                }
            }
        });
    if let Some(loaded) = &doc.model {
        match &loaded.weights {
            Ok(weights) => {
                let hash = &loaded.reference.blake3;
                let short = hash.get(..16).unwrap_or(hash);
                let precision = precision_name(weights.precision());
                ui.weak(format!("BLAKE3 {short} · {precision}")) // l10n: verbatim
                    .on_hover_text(hash.as_str());
            }
            Err((code, message)) => {
                ui.colored_label(ui.visuals().error_fg_color, format!("{code}: {message}"));
            }
        }
    }
    if let Some(active) = source.layers.get(doc.layer) {
        egui::ComboBox::from_id_salt("garment-layer")
            .selected_text(tr!(
                "ed-cloth-panel-layer",
                "layer: { $layer }",
                layer = active.name.as_str()
            ))
            .show_ui(ui, |ui| {
                for (index, layer) in source.layers.iter().enumerate() {
                    if ui
                        .selectable_label(index == doc.layer, layer.name.as_str())
                        .clicked()
                    {
                        ask.layer = Some(layer.name.clone());
                    }
                }
            });
        let fabric = active_fabric(source, doc);
        let own = tr!("ed-cloth-panel-fabric-own", "own values");
        egui::ComboBox::from_id_salt("garment-fabric")
            .selected_text(tr!(
                "ed-cloth-panel-fabric",
                "fabric: { $fabric }",
                fabric = fabric.unwrap_or(own.as_str())
            ))
            .show_ui(ui, |ui| {
                for row in &FABRICS {
                    if ui
                        .selectable_label(fabric == Some(row.name), row.name)
                        .on_hover_text(row.about)
                        .clicked()
                    {
                        ask.fabric = Some(row.name);
                    }
                }
            })
            .response
            .on_hover_text(tr!(
                "ed-cloth-panel-fabric-hint",
                "Set weight, stretch and bending of this layer to those of a fabric."
            ));
    }
    if let Some(telemetry) = telemetry {
        draw_telemetry(ui, telemetry);
    }
    ask
}

fn draw_telemetry(ui: &mut egui::Ui, telemetry: &GarmentTelemetry) {
    let number =
        |v: Option<f32>, digits: usize| v.map_or_else(|| "-".to_owned(), |v| format!("{v:.digits$}"));
    ui.weak(tr!(
        "ed-cloth-panel-telemetry",
        "{ $level }: GPU { $ms } ms, residual { $residual }, { $crossings } intersections, { $faults } faults",
        level = telemetry.level,
        ms = number(telemetry.gpu_ms, 2),
        residual = number(telemetry.residual, 4),
        crossings = telemetry
            .intersections
            .map_or_else(|| "-".to_owned(), |n| n.to_string()),
        faults = telemetry.nan_faults
    ));
    if let Some((code, message)) = &telemetry.fallback {
        ui.colored_label(ui.visuals().warn_fg_color, format!("{code}: {message}"));
    }
}

// ------------------------------------------------------------------------------------- level

/// Lets the garments of `world` load their `.garment.ron` from the open project. A world without the
/// cloth glue, and one whose game installed a loader of its own, stay as they are.
pub(crate) fn install_loader(world: &mut World) {
    let Some(root) = crate::mesh_source::project_root(world) else {
        return;
    };
    let Some(mut library) = world.get_resource_mut::<GarmentLibrary>() else {
        return;
    };
    if library.has_loader() {
        return;
    }
    library.set_loader(Arc::new(move |path: &str| {
        let invalid = |reason: String| GarmentError::AssetInvalid { reason };
        let full = [root.join(path), root.join("assets").join(path)]
            .into_iter()
            .find(|full| full.is_file())
            .ok_or_else(|| invalid(format!("`{path}` is not in the project")))?;
        let loaded = load_garment(&full).map_err(|e| match e {
            GarmentCookError::Garment(e) => e,
            other => invalid(format!("{other} ({})", other.code())),
        })?;
        let models = loaded
            .source
            .model
            .iter()
            .zip(loaded.model)
            .map(|(reference, file)| (reference.clone(), file.weights.map(Arc::new)))
            .collect();
        Ok(LoadedGarment {
            asset: loaded.asset,
            models,
        })
    }));
}

/// Makes the level's garments read the file at `path` again after a save.
pub(super) fn reload_instances(world: &mut World, path: &str) {
    let mut query = world.query::<&GarmentSimSource>();
    let mut assets: Vec<String> = query
        .iter(world)
        .filter(|source| same_project_file(&source.asset, path))
        .map(|source| source.asset.clone())
        .collect();
    assets.sort();
    assets.dedup();
    if let Some(mut library) = world.get_resource_mut::<GarmentLibrary>() {
        for asset in assets {
            library.reload(&asset);
        }
    }
}

#[cfg(test)]
mod tests;
