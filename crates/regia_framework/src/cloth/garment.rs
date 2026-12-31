// SPDX-License-Identifier: MPL-2.0
// Original code (spec 55 §§ 11.6, 11.7).

//! Garments on characters (spec 55 §§ 11.6 and 11.7): a [`GarmentSim`] puts a cooked
//! [`GarmentAsset`] on an entity, driven by the skin palette or the ragdoll of the character that
//! wears it.
//!
//! Every garment runs the solver of
//! [`ClothPreview`](regia_physics::cloth::ClothPreview), which is also what a tool without a world
//! uses, so both give the same positions. In `FixedUpdate`, after the rigid step and the
//! steps of [`ClothSet`](regia_physics::cloth::ClothSet), four systems run in a chain:
//!
//! 1. the pose: the garment's mesh LOD, its body colliders and the joints of its character;
//! 2. the level: [`LearnedGpu`](GarmentLevel::LearnedGpu), [`XpbdLod`](GarmentLevel::XpbdLod) or
//!    [`Skinned`](GarmentLevel::Skinned), chosen by [`level::Levels`] inside [`LearnedClothBudget`]
//!    and what `ClothSet` leaves of [`ClothBudget`](super::ClothBudget);
//! 3. the world: rigid colliders around the garment and the wind;
//! 4. the step, and the messages about it.
//!
//! In `PostUpdate` the visible sections follow, and a garment whose character was moved by
//! [`Teleport`] starts again from the new pose.
//!
//! Garments are for show. They read the rigid world and never write to it, they are not in the
//! physics digest, in network snapshots or in saves, and they never take particles from the cloth of
//! `ClothSet`.
//!
//! The learned solver needs a device and a trained model: [`LearnedClothBackend`] holds both. A garment
//! that cannot have it runs on XPBD, and [`ClothFallbackChanged`] says why.

pub mod level;
mod pose;
mod publish;
mod run;

use std::collections::BTreeMap;
use std::sync::Arc;

use regia_app::prelude::*;
use regia_app::{PostUpdate, PostUpdateSet};
use regia_physics::cloth::garment::build::ModelDomain;
use regia_physics::cloth::garment::learned_drive::LearnedDevice;
use regia_physics::cloth::garment::lod::GarmentAsset;
use regia_physics::cloth::garment::{GarmentError, GarmentSolverChoice, ModelRef};
use regia_physics::cloth::learned::weights::{ClothNetError, ClothNetWeights};
use regia_physics::cloth::preview::GarmentLevel;
use regia_physics::cloth::{FabricLayer, RemeshTearParams};
use regia_physics::{PhysicsStep, Teleport};
use tracing::{info, warn};

pub use run::{GarmentLearnedUse, GarmentProblem, GarmentState};

use super::{LOD_DISTANCES, SNAPSHOT_MARGIN, SkinnedMesh, skinned_owner};

/// A garment on an entity: the cooked asset, the character it follows and what may be set per instance.
/// Changing a field takes effect at the next fixed step.
#[derive(Component, Clone, Debug)]
#[require(GarmentState)]
pub struct GarmentSim {
    /// The cooked garment. Replacing the `Arc` starts the garment again from its pose.
    pub asset: Arc<GarmentAsset>,
    /// The entity with the [`SkinnedMesh`] that wears the garment. `None` takes the nearest one from this
    /// entity up its parents; without any, the garment follows this entity's transform.
    pub skinned_mesh: Option<Entity>,
    /// Replaces the solver the garment asks for.
    pub solver: Option<GarmentSolverChoice>,
    /// Iterations per substep of the learned solver, 1 to 30; `None` lets the budget choose inside the
    /// garment's own range.
    pub learned_iterations: Option<u32>,
    /// Replaces the distance in meters beyond which `Auto` leaves the learned solver.
    pub learned_max_distance: Option<f32>,
    /// Replaces whether the learned solver truncates steps that would pass through a triangle.
    pub dat: Option<bool>,
    /// What layers are made of, by layer name, in place of the values in the garment file. The garment
    /// keeps its motion when this changes. See
    /// [`CookedGarment::set_fabric`](regia_physics::cloth::garment::build::CookedGarment::set_fabric).
    pub fabrics: Vec<(String, FabricLayer)>,
    /// Distance in meters beyond which the garment only follows its pose.
    pub off_distance: f32,
    /// Collision layer of the world snapshot.
    pub layer: String,
    /// Margin in meters around the particles for the world snapshot.
    pub snapshot_margin: f32,
    /// The entity whose `MeshRenderer` shows every layer that has no entry in
    /// [`Self::layer_sections`].
    pub section: Option<Entity>,
    /// Entities whose `MeshRenderer` shows one layer each, by layer name, for layers with their own
    /// material.
    pub layer_sections: Vec<(String, Entity)>,
    /// Optional stress-guided re-meshed tearing configuration applied to the garment's XPBD solver
    /// (spec 55 § 2.5, ADR-17299).
    pub remesh_tear: Option<RemeshTearParams>,
}

impl GarmentSim {
    /// A garment with the settings of its asset, without a visible section.
    #[must_use]
    pub fn new(asset: Arc<GarmentAsset>) -> Self {
        Self {
            asset,
            skinned_mesh: None,
            solver: None,
            learned_iterations: None,
            learned_max_distance: None,
            dat: None,
            fabrics: Vec::new(),
            off_distance: LOD_DISTANCES[2],
            layer: "default".to_string(),
            snapshot_margin: SNAPSHOT_MARGIN,
            section: None,
            layer_sections: Vec::new(),
            remesh_tear: None,
        }
    }
}

/// The solver a saved garment asks for.
#[derive(Reflect, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[reflect(Default, Clone)]
pub enum GarmentSolverSetting {
    /// The solver the garment file names.
    #[default]
    Asset,
    /// The learned solver where the garment has a model and the limits allow it, else XPBD.
    Auto,
    /// The learned solver at any distance.
    LearnedGpu,
    /// XPBD on the CPU.
    Xpbd,
    /// No simulation.
    Skinned,
}

impl GarmentSolverSetting {
    /// The replacement for the garment's own choice.
    #[must_use]
    pub fn choice(self) -> Option<GarmentSolverChoice> {
        match self {
            Self::Asset => None,
            Self::Auto => Some(GarmentSolverChoice::Auto),
            Self::LearnedGpu => Some(GarmentSolverChoice::LearnedGpu),
            Self::Xpbd => Some(GarmentSolverChoice::Xpbd),
            Self::Skinned => Some(GarmentSolverChoice::Skinned),
        }
    }
}

/// A saved garment instance: what a level or prefab file stores. The [`GarmentLibrary`] turns it into a
/// [`GarmentSim`] whose character is the nearest [`SkinnedMesh`] up the parents. The visible
/// section is this entity; a child entity whose `Name` is a layer's name shows that layer instead.
#[derive(Component, Reflect, Clone, Debug, PartialEq)]
#[reflect(Component, Default, Clone)]
pub struct GarmentSimSource {
    /// The `.garment.ron` path, project-relative.
    #[reflect(@regia_ecs::attrs::AssetFilter("*.garment.ron"))]
    pub asset: String,
    /// The solver.
    pub solver: GarmentSolverSetting,
    /// Collision layer of the world snapshot.
    pub layer: String,
    /// Distance in meters beyond which the garment only follows its pose.
    pub off_distance: f32,
}

impl Default for GarmentSimSource {
    fn default() -> Self {
        Self {
            asset: String::new(),
            solver: GarmentSolverSetting::Asset,
            layer: "default".to_string(),
            off_distance: LOD_DISTANCES[2],
        }
    }
}

/// What a [`GarmentSimSource`] resolved to.
#[derive(Component, Clone, Debug, PartialEq, Eq)]
pub struct GarmentSourceState {
    /// The path this state belongs to.
    pub asset: String,
    /// The library's generation at the last read.
    pub generation: u64,
    /// The stable code of the load error.
    pub error: Option<&'static str>,
}

/// A garment with the trained models it names.
#[derive(Clone, Debug)]
pub struct LoadedGarment {
    /// The cooked garment.
    pub asset: GarmentAsset,
    /// Every trained model the garment names, with its weights. The loader checks the file against
    /// the hash the garment records.
    pub models: Vec<(ModelRef, Result<Arc<ClothNetWeights>, ClothNetError>)>,
}

/// Reads and cooks the garment of a project-relative path.
pub type GarmentLoader = Arc<dyn Fn(&str) -> Result<LoadedGarment, GarmentError> + Send + Sync>;

/// The garments of the app by path. A host adds cooked garments with [`Self::insert`] or installs
/// a loader with [`Self::set_loader`]; a path is loaded once and its failure is kept until
/// [`Self::reload`].
#[derive(Resource, Default)]
pub struct GarmentLibrary {
    loader: Option<GarmentLoader>,
    garments: BTreeMap<String, Result<Arc<GarmentAsset>, GarmentError>>,
    generation: u64,
}

impl std::fmt::Debug for GarmentLibrary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GarmentLibrary")
            .field("loader", &self.loader.is_some())
            .field("garments", &self.garments.keys())
            .field("generation", &self.generation)
            .finish()
    }
}

impl GarmentLibrary {
    /// Installs the loader for paths that are not in the library.
    pub fn set_loader(&mut self, loader: GarmentLoader) {
        self.loader = Some(loader);
        self.garments.retain(|_, garment| garment.is_ok());
        self.generation += 1;
    }

    /// Whether a loader is installed.
    #[must_use]
    pub fn has_loader(&self) -> bool {
        self.loader.is_some()
    }

    /// Adds or replaces the garment of `path`.
    pub fn insert(&mut self, path: impl Into<String>, asset: Arc<GarmentAsset>) {
        self.garments.insert(path.into(), Ok(asset));
        self.generation += 1;
    }

    /// Forgets the garment of `path`, so it loads again for every instance.
    pub fn reload(&mut self, path: &str) {
        self.garments.remove(path);
        self.generation += 1;
    }

    /// Grows whenever a garment was added or dropped.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// The garment of `path`, loading it when needed. Models it names go to `backend`.
    ///
    /// # Errors
    /// What the loader returned, or [`GarmentError::AssetInvalid`] without a loader.
    pub fn get(
        &mut self,
        path: &str,
        backend: Option<&mut LearnedClothBackend>,
    ) -> Result<Arc<GarmentAsset>, GarmentError> {
        if let Some(known) = self.garments.get(path) {
            return known.clone();
        }
        let loaded = match &self.loader {
            Some(loader) => loader(path),
            None => Err(GarmentError::AssetInvalid {
                reason: format!("{path} is not in the garment library, and it has no loader"),
            }),
        };
        let result = loaded.map(|loaded| {
            if let Some(backend) = backend {
                for (model, weights) in loaded.models {
                    match weights {
                        Ok(weights) => backend.insert_model(&model, weights),
                        Err(err) => backend.refuse_model(&model, &err),
                    }
                }
            }
            Arc::new(loaded.asset)
        });
        self.garments.insert(path.to_string(), result.clone());
        result
    }
}

/// How much of the graphics device learned garments may use. A garment that does not fit runs on XPBD.
#[derive(Resource, Clone, Copy, Debug, PartialEq)]
pub struct LearnedClothBudget {
    /// Most milliseconds of GPU time per fixed step for every learned garment together. 0 turns the
    /// learned solver off.
    pub max_gpu_ms: f32,
    /// Most characters with learned garments.
    pub max_learned_characters: u32,
}

impl LearnedClothBudget {
    /// A handheld PC.
    pub const HANDHELD: Self = Self {
        max_gpu_ms: 1.5,
        max_learned_characters: 2,
    };
    /// A phone or tablet.
    pub const MOBILE: Self = Self {
        max_gpu_ms: 2.5,
        max_learned_characters: 1,
    };
    /// A desktop PC.
    pub const DESKTOP: Self = Self {
        max_gpu_ms: 2.0,
        max_learned_characters: 8,
    };
}

impl Default for LearnedClothBudget {
    /// [`Self::MOBILE`] on Android and iOS, else [`Self::DESKTOP`]. A handheld PC looks like a desktop,
    /// so its host sets [`Self::HANDHELD`].
    fn default() -> Self {
        if cfg!(any(target_os = "android", target_os = "ios")) {
            Self::MOBILE
        } else {
            Self::DESKTOP
        }
    }
}

/// The weights of a model, or the code and the text of why it did not load.
type LoadedModel = Result<Arc<ClothNetWeights>, (&'static str, String)>;

/// The device and the trained models of the learned solver.
#[derive(Resource, Default)]
pub struct LearnedClothBackend {
    device: Option<LearnedDevice>,
    refusal: Option<String>,
    // By path and hash: a garment names its model relative to itself, so two garments may write the same path
    // for different files.
    models: Vec<(ModelRef, LoadedModel)>,
    /// Material values the models were trained on. A garment outside them runs on XPBD unless it asks for
    /// the learned solver by name.
    pub domain: ModelDomain,
    /// GPU milliseconds of one iteration of every garment, replacing measurements and
    /// estimates. For hosts with their own timing, and for tests.
    pub ms_per_iteration: Option<f32>,
}

impl std::fmt::Debug for LearnedClothBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LearnedClothBackend")
            .field("device", &self.device.is_some())
            .field("refusal", &self.refusal)
            .field(
                "models",
                &self
                    .models
                    .iter()
                    .map(|(model, _)| &model.path)
                    .collect::<Vec<_>>(),
            )
            .field("domain", &self.domain)
            .field("ms_per_iteration", &self.ms_per_iteration)
            .finish()
    }
}

impl LearnedClothBackend {
    /// Uses `device` for every garment that starts the learned solver from now on. A device that lacks
    /// compute shaders or a limit is refused, and [`Self::refusal`] says why.
    pub fn set_device(&mut self, device: Option<LearnedDevice>) {
        self.refusal = device.as_ref().and_then(|device| device.check().err());
        if let Some(reason) = &self.refusal {
            info!(target: "regia_framework", "learned cloth is off: {reason}");
        }
        self.device = device.filter(|_| self.refusal.is_none());
    }

    /// The device, `None` when there is none that can run the learned solver.
    #[must_use]
    pub fn device(&self) -> Option<&LearnedDevice> {
        self.device.as_ref()
    }

    /// Why the last device was refused.
    #[must_use]
    pub fn refusal(&self) -> Option<&str> {
        self.refusal.as_deref()
    }

    /// Adds the trained model that garments name as `model`.
    pub fn insert_model(&mut self, model: &ModelRef, weights: Arc<ClothNetWeights>) {
        self.put_model(model, Ok(weights));
    }

    /// Records that `model` did not load.
    pub fn refuse_model(&mut self, model: &ModelRef, error: &ClothNetError) {
        warn!(target: "regia_framework", "cloth model {}: {} ({error})", model.path, error.code());
        self.put_model(model, Err((error.code(), error.to_string())));
    }

    fn put_model(&mut self, model: &ModelRef, weights: LoadedModel) {
        match self.models.iter_mut().find(|(known, _)| known == model) {
            Some((_, slot)) => *slot = weights,
            None => self.models.push((model.clone(), weights)),
        }
    }

    fn find_model(&self, model: &ModelRef) -> Option<&LoadedModel> {
        self.models
            .iter()
            .find(|(known, _)| known == model)
            .map(|(_, weights)| weights)
    }

    /// The weights of `model`.
    #[must_use]
    pub fn model(&self, model: &ModelRef) -> Option<&Arc<ClothNetWeights>> {
        self.find_model(model)?.as_ref().ok()
    }

    /// Why `model` did not load: a stable code (`clothnet_invalid`, `clothnet_unsupported_version`
    /// or `clothnet_hash_mismatch`) and the reason in words.
    #[must_use]
    pub fn model_error(&self, model: &ModelRef) -> Option<(&'static str, &str)> {
        let (code, message) = self.find_model(model)?.as_ref().err()?;
        Some((code, message))
    }
}

/// A garment moved to another solver (spec 55 § 11.6). Written when the level changes, and also when XPBD
/// recovers from a fault without leaving XPBD (`from` equals `to`).
#[derive(Message, Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClothFallbackChanged {
    /// The garment.
    pub entity: Entity,
    /// The solver it left.
    pub from: GarmentLevel,
    /// The solver it entered.
    pub to: GarmentLevel,
    /// Why: one of the reasons in [`level`], or the guard's `nan_guard` or `explosion_guard`. On the way
    /// up it is the limit that no longer holds.
    pub reason: &'static str,
}

/// Turns every [`GarmentSimSource`] into a [`GarmentSim`] and follows changes of the library.
fn resolve_garment_sources(
    mut commands: Commands,
    mut library: ResMut<GarmentLibrary>,
    mut backend: ResMut<LearnedClothBackend>,
    sources: Query<(
        Entity,
        &GarmentSimSource,
        Option<&GarmentSourceState>,
        Option<&GarmentSim>,
    )>,
    (parents, children, names): (Query<&ChildOf>, Query<&Children>, Query<&Name>),
    owners: Query<(), With<SkinnedMesh>>,
) {
    for (entity, source, state, existing) in &sources {
        if source.asset.is_empty()
            || state
                .is_some_and(|state| state.asset == source.asset && state.generation == library.generation())
        {
            continue;
        }
        let loaded = library.get(&source.asset, Some(&mut backend));
        if let Err(err) = &loaded
            && state.is_none_or(|state| state.asset != source.asset || state.error != Some(err.code()))
        {
            warn!(target: "regia_framework", "garment {}: {} ({err})", source.asset, err.code());
        }
        commands.entity(entity).insert(GarmentSourceState {
            asset: source.asset.clone(),
            generation: library.generation(),
            error: loaded.as_ref().err().map(GarmentError::code),
        });
        let Ok(asset) = loaded else {
            continue;
        };
        if existing.is_some_and(|sim| Arc::ptr_eq(&sim.asset, &asset)) {
            continue;
        }
        let mut sim = existing.cloned().unwrap_or_else(|| {
            let mut sim = GarmentSim::new(Arc::clone(&asset));
            sim.skinned_mesh = skinned_owner(entity, &parents, &owners);
            sim.solver = source.solver.choice();
            sim.layer.clone_from(&source.layer);
            sim.off_distance = source.off_distance;
            sim.section = Some(entity);
            sim
        });
        sim.layer_sections = children
            .get(entity)
            .into_iter()
            .flat_map(|children| children.iter())
            .filter_map(|child| {
                let name = names.get(child).ok()?.as_str();
                asset
                    .layers()
                    .iter()
                    .any(|layer| layer == name)
                    .then(|| (name.to_string(), child))
            })
            .collect();
        sim.asset = asset;
        commands.entity(entity).insert(sim);
    }
}

/// Gives the learned solver the renderer's device, once per device. A device a host set itself stays.
fn follow_render_device(
    device: Option<Res<regia_render::RenderDevice>>,
    mut backend: ResMut<LearnedClothBackend>,
    mut offered: Local<bool>,
) {
    use regia_physics::cloth::garment::learned_drive::LearnedReadback;
    let Some(device) = device else {
        return;
    };
    if *offered && !device.is_changed() {
        return;
    }
    *offered = true;
    if matches!(backend.device(), Some(LearnedDevice::Reference)) {
        return;
    }
    backend.set_device(Some(LearnedDevice::Gpu {
        device: device.device.clone(),
        queue: device.queue.clone(),
        readback: LearnedReadback::Latest,
    }));
}

/// Adds the garment resources, messages and systems.
pub(super) fn build(app: &mut App) {
    regia_ecs::spawn_order::track_spawn_order::<GarmentSim>(app.world_mut());
    app.init_resource::<GarmentLibrary>()
        .init_resource::<LearnedClothBudget>()
        .init_resource::<LearnedClothBackend>()
        .init_resource::<GarmentLearnedUse>()
        .add_message::<ClothFallbackChanged>()
        .add_observer(drop_state)
        .add_systems(Update, (resolve_garment_sources, follow_render_device))
        .add_systems(FixedUpdate, run::note_teleports.before(PhysicsStep))
        .add_systems(
            FixedUpdate,
            (
                run::pose_garments,
                run::choose_levels,
                run::feed_world,
                run::step_garments,
            )
                .chain()
                .after(PhysicsStep)
                .after(super::apply_cloth_reaction),
        )
        .add_systems(
            PostUpdate,
            (run::settle_teleported, publish::publish_garments)
                .chain()
                .after(PostUpdateSet::TransformPropagate),
        );
}

/// Drops the solver of a garment that was taken off, so that one put on later starts from its pose.
fn drop_state(removed: On<Remove<GarmentSim>>, mut commands: Commands) {
    commands
        .entity(removed.event().entity)
        .try_remove::<GarmentState>();
}

/// The entities that got a [`Teleport`] since the last fixed step.
type TeleportedQuery<'w, 's> = Query<'w, 's, Entity, Changed<Teleport>>;

#[cfg(test)]
mod tests;
