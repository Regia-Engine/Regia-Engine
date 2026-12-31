// SPDX-License-Identifier: MPL-2.0
// Original code (spec 55 §§ 11.6, 11.7).

//! The fixed-step systems of garments and the state they keep.

use std::collections::BTreeMap;
use std::sync::Arc;

use regia_app::prelude::*;
use regia_core::math::{Quat, Vec3};
use regia_ecs::spawn_order::SpawnOrder;
use regia_physics::cloth::garment::GarmentSolverChoice;
use regia_physics::cloth::garment::build::BodyPose;
use regia_physics::cloth::garment::learned_drive::estimated_ms;
use regia_physics::cloth::garment::lod::GarmentAsset;
use regia_physics::cloth::learned::weights::ClothNetWeights;
use regia_physics::cloth::lod::{LOD_HYSTERESIS, RESUME_RESET_STEPS, budget_cost};
use regia_physics::cloth::preview::{BodyProxy, ClothPreview, GarmentFault, GarmentLevel, PreviewBody};
use regia_physics::cloth::{
    ClothError, ClothRemeshTear as PhysicsRemeshTear, ClothSet, ClothSolver, ClothState, ClothTorn,
    FabricLayer, PoseTarget, SoftSet, WindField as WindVolume, WindSortKey, wind_sort_key,
};
use regia_physics::{PhysicsLayers, PhysicsWorld, WorldQueries};
use regia_render::{Camera, CpuMesh};
use regia_scene::GlobalTransform;
use regia_scene::components::EntityGuid;
use regia_scene::components::InheritedVisibility;
use regia_scene::weather::SceneWind;
use regia_scene::wind_field::{PoseNodeQuery, WindField, world_translation};
use tracing::{debug_span, warn};

use super::super::{
    ClothBodyProxy, ClothBudget, ClothGlueState, ClothRemeshTear, ClothTear, ClothTeleported, SnapshotBuild,
    SnapshotQueries, build_snapshot, cloth_scene_wind, fixed_step, is_mirrored, particle_bounds, spawn_key,
};
use super::level::{
    DEVICE_UNSUPPORTED, LevelInput, LevelLimits, LevelState, Levels, MODEL_UNAVAILABLE, OUTSIDE_MODEL_DOMAIN,
    wanted,
};
use super::pose::{Characters, ProxySource, garment_skeleton};
use super::{ClothFallbackChanged, GarmentSim, LearnedClothBackend, LearnedClothBudget};

/// What the learned garments use at the moment.
#[derive(Resource, Clone, Debug, Default, PartialEq)]
pub struct GarmentLearnedUse {
    levels: Levels,
}

impl GarmentLearnedUse {
    /// Milliseconds of GPU time the learned garments take per fixed step, averaged.
    #[must_use]
    pub fn used_gpu_ms(&self) -> f32 {
        self.levels.average_ms()
    }

    /// Characters on the learned solver.
    #[must_use]
    pub fn active_characters(&self) -> u32 {
        self.levels.characters()
    }
}

/// Why a garment does not run, or runs with less than asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GarmentProblem {
    /// Stable code.
    pub code: &'static str,
    /// What is wrong, in words.
    pub message: String,
}

/// What a solver was built from. The garment builds again when it differs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BuildKey {
    /// Address of the asset.
    asset: usize,
    /// Address of the skeleton, 0 without one.
    skeleton: usize,
    /// Generation of the proxy list.
    proxies: u64,
    mesh_lod: usize,
    dat: Option<bool>,
    /// Generation of the fabrics.
    fabrics: u64,
    /// Bits of the fixed step.
    time_step: u32,
}

impl BuildKey {
    /// Whether the motion of the garment can carry over from `other`.
    fn same_garment(&self, other: &Self) -> bool {
        self.asset == other.asset && self.skeleton == other.skeleton
    }
}

/// A garment with a solver.
#[derive(Debug)]
struct Running {
    /// Held so that the address in `key` stays taken.
    asset: Arc<GarmentAsset>,
    key: BuildKey,
    preview: ClothPreview,
    triangles: Vec<[u32; 3]>,
    /// The material value outside the model's range.
    outside: Option<String>,
    /// `outside` was found for this very solver.
    domain_checked: bool,
    /// Address of the weights the learned solver runs, 0 without it.
    weights: usize,
    /// Fixed steps since the garment left the learned solver.
    off_learned: u32,
}

/// The two meshes of one visible section and the slot shown last.
pub(super) type SectionMeshes = ([Option<Arc<CpuMesh>>; 2], u8);

/// The runtime state of a [`GarmentSim`]: its solver, level and pose. Never saved.
#[derive(Component, Debug, Default)]
pub struct GarmentState {
    running: Option<Running>,
    /// The last build that was tried, which is not tried again as it is.
    tried: Option<BuildKey>,
    problem: Option<GarmentProblem>,
    /// Bounds and collider stamps of the last world snapshot.
    glue: ClothGlueState,
    owner: Option<Entity>,
    character: u64,
    distance: f32,
    visible: bool,
    hidden_steps: u32,
    lod: usize,
    pose: Option<BodyPose>,
    mirrored: bool,
    proxy_sources: Vec<ProxySource>,
    proxies: Vec<(String, BodyProxy)>,
    proxies_seen: Option<(usize, usize)>,
    proxy_generation: u64,
    /// The fabrics of the last build and how often they changed.
    fabrics: Vec<(String, FabricLayer)>,
    fabric_generation: u64,
    /// For a pair of mesh LODs, the particle of the first nearest to every particle of the second.
    maps: BTreeMap<(usize, usize), Vec<u32>>,
    level: LevelState,
    /// The level was not chosen yet for this solver.
    fresh: bool,
    choice: GarmentSolverChoice,
    reset: bool,
    teleported: bool,
    /// The solver started from its pose this frame. Transforms of a character spawned in the same frame
    /// are not propagated until the frame ends.
    unplaced: bool,
    reported_teleports: u64,
    faults: u64,
    previous: Vec<PoseTarget>,
    current: Vec<PoseTarget>,
    pub(super) sections: Vec<(Entity, SectionMeshes)>,
}

impl GarmentState {
    /// The solver, `None` until the character has a pose or when the garment cannot run.
    #[must_use]
    pub fn preview(&self) -> Option<&ClothPreview> {
        self.running.as_ref().map(|running| &running.preview)
    }

    /// The solver, mutably (`None` until the character has a pose or when the garment cannot run).
    #[must_use]
    pub fn preview_mut(&mut self) -> Option<&mut ClothPreview> {
        self.running.as_mut().map(|running| &mut running.preview)
    }

    /// Why the garment does not run, or runs with less than asked for.
    #[must_use]
    pub fn problem(&self) -> Option<&GarmentProblem> {
        self.problem.as_ref()
    }

    /// What moves the garment.
    #[must_use]
    pub fn level(&self) -> GarmentLevel {
        self.level.level
    }

    /// Why the garment runs below the solver asked for; `None` when it does not.
    #[must_use]
    pub fn fallback_reason(&self) -> Option<&'static str> {
        self.level.reason
    }

    /// Iterations per substep the budget allows the learned solver.
    #[must_use]
    pub fn learned_iterations(&self) -> u32 {
        self.level.iterations
    }

    /// The solver asked for: the garment's own choice or what [`GarmentSim::solver`] replaced it with.
    #[must_use]
    pub fn requested(&self) -> GarmentSolverChoice {
        self.choice
    }

    /// The character the garment follows.
    #[must_use]
    pub fn owner(&self) -> Option<Entity> {
        self.owner
    }

    /// Distance to the camera in meters, 0 without a camera.
    #[must_use]
    pub fn distance(&self) -> f32 {
        self.distance
    }

    /// The mesh LOD in use.
    #[must_use]
    pub fn lod(&self) -> usize {
        self.lod
    }

    /// Whether the garment is visible and steps.
    #[must_use]
    pub fn is_visible(&self) -> bool {
        self.visible
    }

    /// Guard faults since the garment was added.
    #[must_use]
    pub fn faults(&self) -> u64 {
        self.faults
    }

    /// Fixed steps the present solver has done.
    #[must_use]
    pub fn steps(&self) -> u64 {
        self.preview().map_or(0, |preview| preview.solver().stats().steps)
    }

    /// Positions and normals after the last fixed step, one per particle, in world space.
    #[must_use]
    pub fn output(&self) -> &[PoseTarget] {
        &self.current
    }

    /// The output of the fixed step before the last one.
    pub(super) fn previous(&self) -> &[PoseTarget] {
        &self.previous
    }

    /// Whether the character has a negative scale.
    pub(super) fn is_mirrored(&self) -> bool {
        self.mirrored
    }

    /// The asset, the visible mesh LOD and the triangles the section bindings number.
    pub(super) fn drawn(&self) -> Option<(&GarmentAsset, usize, &[[u32; 3]])> {
        let running = self.running.as_ref()?;
        Some((&running.asset, running.key.mesh_lod, &running.triangles))
    }

    /// Starts the garment again from its pose at the next fixed step, and lets a garment that faulted
    /// try its solver again.
    pub fn request_reset(&mut self) {
        self.reset = true;
    }

    /// Makes the next step of the learned solver fault, for tests of the fallback.
    ///
    /// # Errors
    /// [`ClothError::Backend`] when the garment does not run on the learned solver.
    pub fn inject_fault(&mut self) -> Result<(), ClothError> {
        match &mut self.running {
            Some(running) => running.preview.inject_fault(),
            None => Err(ClothError::Backend {
                reason: "the garment has no solver yet".to_owned(),
            }),
        }
    }

    /// Records a problem and logs it unless it is the one already recorded.
    fn trouble(&mut self, name: &str, code: &'static str, message: String) {
        let problem = GarmentProblem { code, message };
        if self.problem.as_ref() != Some(&problem) {
            warn!(target: "regia_framework", "garment {name}: {code} ({})", problem.message);
            self.problem = Some(problem);
        }
    }

    /// Copies the solver's output, keeping the last one for interpolation.
    fn read_output(&mut self, restart: bool) {
        let Some(running) = &self.running else {
            return;
        };
        std::mem::swap(&mut self.previous, &mut self.current);
        self.current.clear();
        self.current.extend_from_slice(running.preview.output());
        if restart || self.previous.len() != self.current.len() {
            self.previous.clone_from(&self.current);
        }
    }
}

/// The mesh LOD of a garment `distance` meters away that is at LOD `now`: a LOD is left only a tenth past
/// its edge.
pub(super) fn mesh_lod_at(asset: &GarmentAsset, distance: f32, now: usize) -> usize {
    let lods = asset.lods();
    let mut lod = now.min(lods.len().saturating_sub(1));
    while lod + 1 < lods.len() && distance > lods[lod + 1].distance_m * (1.0 + LOD_HYSTERESIS) {
        lod += 1;
    }
    while lod > 0 && distance < lods[lod].distance_m * (1.0 - LOD_HYSTERESIS) {
        lod -= 1;
    }
    lod
}

/// Notes the garments whose character has a new [`Teleport`](regia_physics::Teleport). Runs before the
/// rigid step, which takes the marker off a body.
pub(super) fn note_teleports(
    moved: super::TeleportedQuery,
    mut garments: Query<(Entity, &mut GarmentState), With<GarmentSim>>,
    characters: Characters,
) {
    if moved.is_empty() {
        return;
    }
    let moved: Vec<Entity> = moved.iter().collect();
    for (entity, mut state) in &mut garments {
        if characters.under_any(entity, &moved)
            || state
                .owner
                .is_some_and(|owner| characters.under_any(owner, &moved))
        {
            state.teleported = true;
        }
    }
}

/// The cameras a garment's distance is measured to.
type Cameras<'w, 's> = Query<'w, 's, (Entity, &'static Camera, &'static GlobalTransform)>;

/// The colliders entities hold out to cloth.
type BodyProxies<'w, 's> = Query<'w, 's, (Entity, Ref<'static, ClothBodyProxy>, &'static GlobalTransform)>;

/// Finds the pose of every garment's character, its distance and mesh LOD, and builds the solver when
/// what it was built from changed.
pub(super) fn pose_garments(
    fixed: Option<Res<FixedTime>>,
    mut garments: Query<(
        Entity,
        &GarmentSim,
        &mut GarmentState,
        Option<&InheritedVisibility>,
    )>,
    characters: Characters,
    (cameras, camera_order): (Cameras, Option<Res<SpawnOrder<Camera>>>),
    (proxies, proxy_order): (BodyProxies, Option<Res<SpawnOrder<ClothBodyProxy>>>),
    visibility: Query<&InheritedVisibility>,
) {
    if garments.is_empty() {
        return;
    }
    let _span = debug_span!("garment_pose").entered();
    let time_step = fixed_step(fixed.as_deref());
    let eye = cameras
        .iter()
        .min_by_key(|(entity, camera, _)| (camera.order, spawn_key(camera_order.as_deref(), *entity)))
        .map(|(_, _, transform)| Vec3::from(transform.0.translation));
    let proxy_count = proxies.iter().count();
    let proxies_changed = proxies.iter().any(|(_, proxy, _)| proxy.is_changed());
    for (entity, sim, mut state, own_visibility) in &mut garments {
        let state = &mut *state;
        state.visible = own_visibility
            .or_else(|| visibility.get(sim.section?).ok())
            .is_none_or(|visible| visible.0);
        state.hidden_steps = if state.visible {
            state.hidden_steps
        } else {
            state.hidden_steps.saturating_add(1)
        };
        let owner = characters.owner(entity, sim.skinned_mesh);
        state.character = characters.root(owner.unwrap_or(entity)).to_bits();
        let world = characters.root_world(entity, owner);
        state.mirrored = is_mirrored(world);
        state.distance = eye.map_or(0.0, |eye| eye.distance(Vec3::from(world.translation)));
        if !state.visible {
            continue;
        }
        let Some(pose) = characters.pose(entity, owner) else {
            continue;
        };
        state.lod = mesh_lod_at(&sim.asset, state.distance, state.lod);
        let mesh_lod = sim.asset.mesh_lod(state.lod);
        let Some(cooked) = sim.asset.lods()[mesh_lod].garment.as_ref() else {
            continue;
        };

        // The body's own colliders, looked up again when the world gained, lost or changed one.
        let joints = pose.joints.len();
        if proxies_changed || state.proxies_seen != Some((proxy_count, joints)) || state.owner != owner {
            let (sources, placed) = match owner {
                Some(owner) => {
                    characters.proxies(owner, cooked.proxy_names(), &proxies, proxy_order.as_deref())
                }
                None => Default::default(),
            };
            if sources != state.proxy_sources {
                state.proxy_generation += 1;
                state.proxy_sources = sources;
                state.proxies = placed;
            }
            state.proxies_seen = Some((proxy_count, joints));
        }
        state.owner = owner;
        state.pose = Some(pose);

        if !same_fabrics(&state.fabrics, &sim.fabrics) {
            state.fabric_generation += 1;
            state.fabrics.clone_from(&sim.fabrics);
        }
        let skeleton = owner.and_then(|owner| characters.skeleton(owner));
        let key = BuildKey {
            asset: Arc::as_ptr(&sim.asset).addr(),
            skeleton: skeleton.map_or(0, |skeleton| Arc::as_ptr(skeleton).addr()),
            proxies: state.proxy_generation,
            mesh_lod,
            dat: sim.dat,
            fabrics: state.fabric_generation,
            time_step: time_step.to_bits(),
        };
        if state.tried == Some(key) || state.running.as_ref().is_some_and(|running| running.key == key) {
            continue;
        }
        state.tried = Some(key);
        let mut garment = cooked.clone();
        if let Some(dat) = sim.dat {
            let mut params = *garment.learned_params();
            params.dat = dat;
            garment.set_learned_params(params);
        }
        let built = sim
            .fabrics
            .iter()
            .try_for_each(|(layer, fabric)| garment.set_fabric(layer, fabric))
            .and_then(|()| skeleton.map(|skeleton| garment_skeleton(skeleton)).transpose())
            .and_then(|skeleton| {
                let body = PreviewBody {
                    skeleton,
                    proxies: state.proxies.clone(),
                    body_mesh: sim.asset.body_mesh().cloned(),
                };
                ClothPreview::with_time_step(garment, body, time_step)
            });
        match built {
            Ok(preview) => install(state, sim, key, preview),
            Err(err) => {
                if state
                    .running
                    .as_ref()
                    .is_some_and(|running| !running.key.same_garment(&key))
                {
                    state.running = None;
                    state.previous.clear();
                    state.current.clear();
                }
                state.trouble(sim.asset.name(), err.code(), err.to_string());
            }
        }
    }
}

/// Whether two lists of fabrics build the same garment. Two refused values count as equal: a value that is
/// not a number never equals itself, and would be tried again every step.
fn same_fabrics(a: &[(String, FabricLayer)], b: &[(String, FabricLayer)]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|((name_a, a), (name_b, b))| {
            name_a == name_b && (a == b || (a.validate().is_err() && b.validate().is_err()))
        })
}

/// Puts a new solver to work. It takes over the motion of the one before it when that ran the same
/// garment on the same skeleton, and starts from the pose otherwise.
fn install(state: &mut GarmentState, sim: &GarmentSim, key: BuildKey, mut preview: ClothPreview) {
    state.problem = None;
    let old = state.running.take();
    let mut carried = false;
    let mut outside = None;
    if let Some(old) = old.filter(|old| old.key.same_garment(&key)) {
        // Kept so that the same finding is not logged again; the next choice of a level checks it.
        outside.clone_from(&old.outside);
        let lods = (old.key.mesh_lod, key.mesh_lod);
        let map = state
            .maps
            .entry(lods)
            .or_insert_with(|| preview.garment().nearest_rest(old.preview.garment()));
        match preview.adopt(&old.preview, map) {
            Ok(()) => carried = true,
            Err(err) => {
                let message = format!("the garment starts again at its new mesh: {err}");
                state.trouble(sim.asset.name(), err.code(), message);
            }
        }
        if lods.0 != lods.1 {
            state.level.clear_fault();
        }
    } else {
        state.maps.clear();
        state.level = LevelState::default();
        state.fresh = true;
    }
    state.unplaced = !carried;
    if !carried
        && let Some(pose) = &state.pose
        && let Err(err) = preview.reset(pose)
    {
        state.trouble(sim.asset.name(), err.code(), err.to_string());
        return;
    }
    let triangles = preview
        .triangles()
        .iter()
        .map(|triangle| triangle.map(|i| u32::try_from(i).unwrap_or(u32::MAX)))
        .collect();
    state.reported_teleports = preview.solver().diagnostics().teleports;
    state.glue.snapshot_reuse = None;
    state.running = Some(Running {
        asset: Arc::clone(&sim.asset),
        key,
        preview,
        triangles,
        outside,
        domain_checked: false,
        weights: 0,
        off_learned: 0,
    });
    state.read_output(!carried);
}

/// The trained model of a garment, or why there is none to run.
fn usable_model<'a>(
    running: &Running,
    choice: GarmentSolverChoice,
    backend: &'a LearnedClothBackend,
) -> Result<&'a Arc<ClothNetWeights>, &'static str> {
    if backend.device().is_none() {
        return Err(DEVICE_UNSUPPORTED);
    }
    let model = running.preview.garment().model().ok_or(MODEL_UNAVAILABLE)?;
    let weights = backend.model(model).ok_or_else(|| {
        backend
            .model_error(model)
            .map_or(MODEL_UNAVAILABLE, |(code, _)| code)
    })?;
    // Only a garment that asks for the learned solver by name runs outside what it was trained on.
    if running.outside.is_some() && choice != GarmentSolverChoice::LearnedGpu {
        return Err(OUTSIDE_MODEL_DOMAIN);
    }
    Ok(weights)
}

/// Particle-substeps the cloth and soft bodies of the game take.
fn particles_in_use(cloths: &ClothSet, softs: &SoftSet) -> usize {
    let cost = |solver: &ClothSolver| {
        if solver.state() == ClothState::Paused {
            0
        } else {
            budget_cost(solver.particles().len(), solver.lod_level())
        }
    };
    let cloth: usize = cloths.iter().map(|(_, solver)| cost(solver)).sum();
    let soft: usize = softs.iter().map(|(_, solver)| cost(solver.cloth())).sum();
    cloth + soft
}

/// Chooses the level of every visible garment.
pub(super) fn choose_levels(
    mut garments: Query<(Entity, &GarmentSim, &mut GarmentState)>,
    order: Option<Res<SpawnOrder<GarmentSim>>>,
    backend: Res<LearnedClothBackend>,
    (budget, particles): (Res<LearnedClothBudget>, Res<ClothBudget>),
    (cloths, softs): (Res<ClothSet>, Res<SoftSet>),
    mut levels: ResMut<GarmentLearnedUse>,
    mut changed: MessageWriter<ClothFallbackChanged>,
) {
    if garments.is_empty() {
        return;
    }
    let _span = debug_span!("garment_levels").entered();
    let domain_changed = backend.is_changed();
    let mut chosen: Vec<(Entity, LevelInput, LevelState)> = Vec::new();
    for (entity, sim, mut state) in &mut garments {
        let state = &mut *state;
        let lod = state.lod;
        let Some(running) = state.running.as_mut().filter(|_| state.visible) else {
            continue;
        };
        let garment = running.preview.garment();
        let choice = sim.solver.unwrap_or(garment.solver_choice());
        if choice != state.choice {
            state.choice = choice;
            state.level.clear_fault();
        }
        let params = *garment.learned_params();
        if domain_changed || !std::mem::replace(&mut running.domain_checked, true) {
            let outside = garment.outside_domain(&backend.domain);
            if let Some(what) = outside
                .as_ref()
                .filter(|what| running.outside.as_ref() != Some(*what))
                && garment.model().is_some()
            {
                warn!(
                    target: "regia_framework",
                    "garment {}: {OUTSIDE_MODEL_DOMAIN} ({what})", sim.asset.name()
                );
            }
            running.outside = outside;
        }
        let iterations = sim.learned_iterations.map_or(
            [params.min_iterations.min(params.iterations), params.iterations],
            |n| [n, n],
        );
        let measured = running
            .preview
            .learned_status()
            .filter(|status| status.step_ms > 0.0 && status.iterations > 0)
            .map(|status| status.step_ms / status.iterations as f32);
        let input = LevelInput {
            key: spawn_key(order.as_deref(), entity),
            character: state.character,
            distance: state.distance,
            choice,
            lod_level: if lod == 0 {
                GarmentLevel::LearnedGpu
            } else {
                match sim.asset.lods()[lod].solver {
                    GarmentSolverChoice::Skinned => GarmentLevel::Skinned,
                    GarmentSolverChoice::Xpbd => GarmentLevel::XpbdLod,
                    GarmentSolverChoice::Auto | GarmentSolverChoice::LearnedGpu => GarmentLevel::LearnedGpu,
                }
            },
            has_model: garment.model().is_some(),
            blocked: usable_model(running, choice, &backend).err(),
            learned_max_distance: sim.learned_max_distance.unwrap_or(params.learned_max_distance),
            off_distance: sim.off_distance,
            particles: garment.particle_count(),
            iterations,
            ms_per_iteration: backend
                .ms_per_iteration
                .or(measured)
                .unwrap_or_else(|| estimated_ms(running.triangles.len(), params.substeps)),
        };
        if std::mem::take(&mut state.fresh) {
            state.level.level = wanted(&input);
        }
        chosen.push((entity, input, state.level));
    }
    chosen.sort_by_key(|(_, input, _)| input.key);
    let inputs: Vec<LevelInput> = chosen.iter().map(|(_, input, _)| *input).collect();
    let mut states: Vec<LevelState> = chosen.iter().map(|(_, _, state)| *state).collect();
    let limits = LevelLimits {
        max_gpu_ms: budget.max_gpu_ms,
        max_learned_characters: budget.max_learned_characters,
        particles: particles
            .max_particles_per_step
            .saturating_sub(particles_in_use(&cloths, &softs)),
    };
    let mut changes = Vec::new();
    levels.levels.decide(&inputs, &mut states, &limits, &mut changes);
    for ((entity, ..), next) in chosen.iter().zip(states) {
        if let Ok((_, _, mut state)) = garments.get_mut(*entity) {
            state.level = next;
        }
    }
    changed.write_batch(changes.into_iter().map(|change| ClothFallbackChanged {
        entity: chosen[change.index].0,
        from: change.from,
        to: change.to,
        reason: change.reason,
    }));
}

/// What the garment systems read of a wind volume.
type WindVolumes<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static WindVolume,
        &'static GlobalTransform,
        Option<&'static EntityGuid>,
    ),
>;

/// The scene's wind: one value, or a field over the world.
type SceneWinds<'w> = (Option<Res<'w, SceneWind>>, Option<Res<'w, WindField>>);

/// Hands every simulated garment the rigid colliders around it and the wind at its place.
pub(super) fn feed_world(
    mut garments: Query<(Entity, &GarmentSim, &mut GarmentState)>,
    world: Option<Res<PhysicsWorld>>,
    layers: Option<Res<PhysicsLayers>>,
    rigid: SnapshotQueries,
    (scene, field): SceneWinds,
    (volumes, volume_order): (WindVolumes, Option<Res<SpawnOrder<WindVolume>>>),
    (cloths, nodes): (Res<ClothSet>, PoseNodeQuery),
) {
    if garments.is_empty() {
        return;
    }
    let _span = debug_span!("garment_world").entered();
    let queries = world.as_deref().map(|world| WorldQueries {
        world,
        layers: layers.as_deref(),
    });
    let scene_wind = scene.as_deref().and_then(cloth_scene_wind);
    let frame = field.as_deref().map(|field| field.frame(field.tick));
    let mut keyed: Vec<(WindSortKey, WindVolume, Vec3, Quat)> = volumes
        .iter()
        .map(|(entity, volume, transform, guid)| {
            let (_, rotation, translation) = transform.0.to_scale_rotation_translation();
            (
                wind_sort_key(guid, volume_order.as_deref(), entity),
                *volume,
                translation,
                rotation,
            )
        })
        .collect();
    keyed.sort_by_key(|(key, ..)| *key);
    for (entity, sim, mut state) in &mut garments {
        let state = &mut *state;
        if !state.visible || state.level.level == GarmentLevel::Skinned {
            continue;
        }
        let Some(running) = &mut state.running else {
            continue;
        };
        let preview = &mut running.preview;
        if let Some(queries) = &queries {
            let bounds = particle_bounds(preview.output().iter().map(|vertex| vertex.position));
            let around = (sim.layer.as_str(), sim.snapshot_margin);
            if let Some(SnapshotBuild::Fresh(snapshot)) =
                build_snapshot(queries, &rigid, around, bounds, &mut state.glue)
            {
                preview.set_world(snapshot.shapes().to_vec());
            }
        }
        let ambient = match &frame {
            Some(frame) if !frame.off => {
                let at = world_translation(entity, &nodes);
                Some(frame.sample(at.to_array()).velocity_vec3()).filter(|wind| wind.is_finite())
            }
            Some(_) => None,
            None => scene_wind,
        };
        let (at, step) = (preview.solver().centroid(), preview.solver().stats().steps);
        let wind = keyed
            .iter()
            .map(|(_, volume, origin, rotation)| volume.sample(*origin, *rotation, at, step))
            .fold(cloths.global_wind() + ambient.unwrap_or(Vec3::ZERO), |a, b| a + b);
        // Finite by construction; a refused value keeps the wind of the step before.
        let _ = preview.set_wind(wind);
    }
}

/// Puts the solver of a garment on the level chosen for it.
fn apply_level(
    running: &mut Running,
    level: GarmentLevel,
    choice: GarmentSolverChoice,
    backend: &LearnedClothBackend,
) -> Result<(), (&'static str, String)> {
    if level == GarmentLevel::LearnedGpu {
        running.off_learned = 0;
        let weights = usable_model(running, choice, backend).map_err(|reason| (reason, reason.to_owned()))?;
        let address = Arc::as_ptr(weights).addr();
        if !running.preview.has_learned() || running.weights != address {
            let Some(device) = backend.device() else {
                return Err((DEVICE_UNSUPPORTED, DEVICE_UNSUPPORTED.to_owned()));
            };
            running
                .preview
                .enable_learned(weights, device)
                .map_err(|err| (err.code(), err.to_string()))?;
            running.weights = address;
        }
    } else if running.preview.has_learned() {
        running.off_learned = running.off_learned.saturating_add(1);
    }
    running
        .preview
        .set_level(level)
        .map_err(|err| (err.code(), err.to_string()))?;
    if running.off_learned > RESUME_RESET_STEPS {
        // Free the buffers of a garment that stayed away.
        running.preview.disable_learned();
        running.weights = 0;
        running.off_learned = 0;
    }
    Ok(())
}

/// The messages of the garment step.
type StepMessages<'w> = (
    MessageWriter<'w, ClothFallbackChanged>,
    MessageWriter<'w, ClothTeleported>,
    MessageWriter<'w, ClothTear>,
    MessageWriter<'w, ClothRemeshTear>,
);

/// Steps every visible garment once, and reports faults, tears and teleports.
pub(super) fn step_garments(
    fixed: Option<Res<FixedTime>>,
    mut garments: Query<(Entity, &GarmentSim, &mut GarmentState)>,
    backend: Res<LearnedClothBackend>,
    (mut changed, mut teleported, mut tears, mut remesh_tears): StepMessages,
    mut scratch: Local<(Vec<GarmentFault>, Vec<ClothTorn>, Vec<PhysicsRemeshTear>)>,
) {
    if garments.is_empty() {
        return;
    }
    let _span = debug_span!("garment_step").entered();
    let time_step = fixed_step(fixed.as_deref());
    let (faults, torn, remesh_drained) = &mut *scratch;
    for (entity, sim, mut state) in &mut garments {
        let state = &mut *state;
        if !state.visible {
            continue;
        }
        let remesh_err = state.running.as_mut().and_then(|running| {
            (running.preview.remesh_tear() != sim.remesh_tear)
                .then(|| running.preview.set_remesh_tear(sim.remesh_tear).err())
                .flatten()
        });
        if let Some(err) = remesh_err {
            state.trouble(sim.asset.name(), err.code(), err.to_string());
        }
        let (Some(running), Some(pose)) = (&mut state.running, &state.pose) else {
            continue;
        };
        let asked_reset = std::mem::take(&mut state.reset);
        let resumed = std::mem::take(&mut state.hidden_steps) > RESUME_RESET_STEPS;
        if asked_reset || resumed || state.teleported {
            if asked_reset {
                state.level.clear_fault();
            }
            let outcome = running.preview.reset(pose);
            state.read_output(true);
            if let Err(err) = outcome {
                state.trouble(sim.asset.name(), err.code(), err.to_string());
            }
            // The end of the frame places a teleported garment again and reports it.
            if !state.teleported {
                teleported.write(ClothTeleported { entity });
            }
            continue;
        }

        let mut lost = apply_level(running, state.level.level, state.choice, &backend).err();
        if lost.is_none() {
            let exact = sim.learned_iterations;
            running
                .preview
                .set_learned_iterations(exact.unwrap_or(state.level.iterations), exact.is_some());
            let stepped = running
                .preview
                .set_pose(pose)
                .and_then(|()| running.preview.step(time_step));
            lost = stepped.err().map(|err| (err.code(), err.to_string()));
        }
        faults.clear();
        torn.clear();
        remesh_drained.clear();
        running.preview.drain_faults(faults);
        running.preview.drain_torn(torn);
        running.preview.drain_remesh_tears(remesh_drained);
        if lost.is_some() && state.level.level == GarmentLevel::LearnedGpu {
            // The device refused the garment: XPBD goes on from the last state.
            running.preview.disable_learned();
            running.weights = 0;
            faults.push(GarmentFault {
                from: GarmentLevel::LearnedGpu,
                to: GarmentLevel::XpbdLod,
                reason: DEVICE_UNSUPPORTED,
            });
        }
        let teleports = running.preview.solver().diagnostics().teleports;
        if teleports > std::mem::replace(&mut state.reported_teleports, teleports) {
            teleported.write(ClothTeleported { entity });
        }
        for fault in faults.iter() {
            state.faults += 1;
            state.level.note_fault(fault.to, fault.reason);
            warn!(
                target: "regia_framework",
                "garment {}: {} moved it from {} to {}",
                sim.asset.name(), fault.reason, fault.from.name(), fault.to.name()
            );
            changed.write(ClothFallbackChanged {
                entity,
                from: fault.from,
                to: fault.to,
                reason: fault.reason,
            });
        }
        for cut in torn.iter() {
            tears.write(ClothTear {
                entity,
                constraint: cut.constraint,
                step: cut.step,
            });
        }
        for split in remesh_drained.iter() {
            remesh_tears.write(ClothRemeshTear {
                entity,
                step: split.step,
                vertex: split.vertex,
                duplicate_vertex: split.duplicate_vertex,
                position: split.position,
                direction: split.direction,
                stress_normal: split.stress_normal,
                principal_stretch: split.principal_stretch,
                triangles_split: split.triangles_split,
                added_particles: split.added_particles,
                topology_version: split.topology_version,
            });
        }
        state.read_output(false);
        if let Some((code, message)) = lost {
            state.trouble(sim.asset.name(), code, message);
        }
    }
}

/// Places a teleported garment on the pose its character has at the end of the frame, without motion. A garment
/// whose solver is new is placed the same way when the character is not where the solver found it, which is not
/// a teleport and is not reported.
pub(super) fn settle_teleported(
    mut garments: Query<(Entity, &GarmentSim, &mut GarmentState)>,
    characters: Characters,
    mut teleported: MessageWriter<ClothTeleported>,
) {
    for (entity, sim, mut state) in &mut garments {
        if !state.teleported && !state.unplaced {
            continue;
        }
        let state = &mut *state;
        let moved = std::mem::take(&mut state.teleported);
        state.unplaced = false;
        let Some(pose) = characters.pose(entity, characters.owner(entity, sim.skinned_mesh)) else {
            continue;
        };
        let Some(running) = &mut state.running else {
            continue;
        };
        // The character may have changed since the last fixed step, which then builds again.
        let fits = state
            .pose
            .as_ref()
            .is_some_and(|last| last.joints.len() == pose.joints.len());
        if !fits || (!moved && state.pose.as_ref() == Some(&pose)) {
            continue;
        }
        let outcome = running.preview.reset(&pose);
        state.pose = Some(pose);
        state.read_output(true);
        match outcome {
            Ok(()) if moved => {
                teleported.write(ClothTeleported { entity });
            }
            Ok(()) => {}
            Err(err) => state.trouble(sim.asset.name(), err.code(), err.to_string()),
        }
    }
}
