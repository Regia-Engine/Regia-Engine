// SPDX-License-Identifier: MPL-2.0
//! The ECS side of the foliage dynamics run time (spec 141 § 2, § 4.4; ADR-10994): each frame,
//! [`update_foliage_dynamics`] assigns tiers to the [`FoliageDynamics`] plants, integrates the
//! elapsed ticks of the T1 plants (the CPU mirror; the GPU passes are [`super::gpu`]), evaluates
//! T0 for the rest, and writes every plant's bones as the joint palette of its mesh
//! ([`SkinJoints`]), interpolated between the previous and the current tick. The forward, depth,
//! shadow and velocity hosts already skin a palette (and the velocity pass keeps last frame's), so
//! the two-influence blend, the tick interpolation and exact motion vectors come from one path:
//! a palette lerped between the two ticks' bone matrices moves every vertex along the lerp of its
//! two posed positions, because skinning is linear in the matrices.
//!
//! The plant's mesh carries its binding as skin attributes ([`bind_plant_mesh`]: joint 0 the
//! bone, joint 1 its parent, weights `1 − w`, `w`). Without the component the mesh draws rigidly
//! (the palette this system wrote is removed with it).
//!
//! Tier switches are continuous to first order (spec 141 § 8.4, ADR-11912): a promotion seeds T1
//! from T0's closed form at the tick before the frame's first integrated tick, and a demotion
//! hands the plant's last T1 state to T0 as a free decay of its departure from T0's own value at
//! that tick. The species tables follow the live settings: the tier's T1 mode count, the clock's
//! tick length and `t0_modes`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use regia_core::math::{Affine3A, Vec3};
use regia_ecs::prelude::*;
use regia_scene::GlobalTransform;
use regia_scene::weather::{SceneWind, SceneWindMode, SurfaceWeather};
use regia_scene::wind_field::{WIND_DEFAULT_SEED, WindField};

use super::contact::{
    BoneContact, ContactTable, FoliageContactRecord, FoliageContactState, FoliagePusher, FoliagePushers,
    FoliageSyntheticPushers, LocalPusher, PUSHER_MIN_SPEED_M_PER_S, PUSHER_REST_RANGE_M, PusherCapsule,
    PusherCull, PusherDrive, PusherReaction, T2Debug, T2State, contact_impulse, modal_contact_force,
    posed_with_correction, rank_pushers, rest_contact, t2_tick,
};

use super::blowdown::{
    BlowdownForest, FoliageBlowdownOverride, FoliageBlowdownState, FoliageForceSource, FoliageForceSources,
    FoliageFractureRecord, PreparedForceFrame, SkeletalBlowdownStep, apply_skeletal_blowdown_tick,
    blowdown_params, root_flaw_factor,
};
use super::bounds::{ClusterMotionTable, cull_radius, instance_mode_bounds};
use super::pose::BonePose;
use super::probe::FoliagePassProbe;
#[cfg(test)]
use super::runtime::bone_transforms;
use super::runtime::{
    AIR_DENSITY_KG_M3, BoneXform, ModalBank, PlantInput, PointForce, RootFrame, SpeciesTable, TickClock,
    bone_transforms_with_plastic, displayed_angle, quat_rotate, raw_angle_vec, sub3,
};
use super::shadow_drift::FoliageShadowTrack;
use super::t0::{
    T0_MAX_MODES, T0Event, T0EventRing, T0Mode, T0Statistics, plant_key, t0_mean_forces, t0_modal, t0_modes,
};
use super::tiers::{FoliageDynamics, FoliageDynamicsState, TierCandidate, assign_tiers};
use super::weather::{
    BreakDebris, PlantBreaks, PlantSnow, PlantWeather, StaticLoad, WeatherLoad, flaw_factor,
    mode_point_shape, stress_ratio, weathered_table, weathered_table_for_scales,
};
use super::{MAX_WIND_SAMPLES, PlantDynamics};
use crate::runtime::{MeshRenderer, SkinJoints};
use crate::skin::JointMatrix;
use crate::{Camera, CpuMesh};

/// The cooked model of a [`FoliageDynamics`] plant, attached by whoever loads the
/// `.plantdyn.bin` (the asset bridge, a tool or a test). Plants sharing one `Arc` share a species.
#[derive(Component, Clone, Debug)]
pub struct FoliagePlantModel(pub Arc<PlantDynamics>);

/// Marks a [`SkinJoints`] palette this module wrote (removed with the plant's component).
#[derive(Component, Clone, Copy, Debug, Default)]
pub struct FoliageOwnedSkin;

/// The simulation clock foliage reads: the fixed tick now and the frame's fraction between the
/// previous and the current tick. With `auto_advance` the run time advances one tick per frame
/// (tools, tests, a host without a fixed clock).
#[derive(Resource, Clone, Copy, Debug, PartialEq)]
pub struct FoliageClock {
    /// The fixed simulation tick now.
    pub tick: u64,
    /// The frame's position between the previous tick (0) and the current one (1).
    pub fraction: f32,
    /// Ticks per second.
    pub hz: f32,
    /// Advance `tick` by one each frame.
    pub auto_advance: bool,
}

impl Default for FoliageClock {
    fn default() -> Self {
        Self {
            tick: 0,
            fraction: 1.0,
            hz: 60.0,
            auto_advance: false,
        }
    }
}

/// Tracks whether [`FoliageDynamicsPlugin`]'s fixed-step sync owns [`FoliageClock`].
/// If a host or test modifies [`FoliageClock`] directly, fixed-clock sync yields to it.
/// Managed automatically by [`FoliageDynamicsPlugin`]; fields are crate-internal.
#[derive(Resource, Clone, Copy, Debug)]
pub struct FoliageClockSync {
    last_synced: FoliageClock,
    fixed_owned: bool,
}

impl Default for FoliageClockSync {
    fn default() -> Self {
        Self {
            last_synced: FoliageClock::default(),
            fixed_owned: true,
        }
    }
}

/// `FixedUpdate` system: advances [`FoliageClock::tick`] once per fixed simulation step when the
/// plugin's fixed-clock sync owns the clock.
fn advance_foliage_clock(
    mut clock: ResMut<FoliageClock>,
    mut sync: ResMut<FoliageClockSync>,
    fixed: Option<Res<regia_app::FixedTime>>,
) {
    if clock.auto_advance {
        sync.fixed_owned = false;
        return;
    }
    if *clock != sync.last_synced {
        if sync.fixed_owned
            && clock.tick != sync.last_synced.tick
            && clock.fraction.to_bits() == sync.last_synced.fraction.to_bits()
        {
            clock.fraction = 1.0;
        }
        sync.fixed_owned = false;
        return;
    }
    sync.fixed_owned = true;
    clock.tick += 1;
    if let Some(fixed) = fixed.as_deref() {
        let hz = fixed.hz as f32;
        if hz.is_finite() && hz > 0.0 {
            clock.hz = hz;
        }
    }
    sync.last_synced = *clock;
}

/// `PostUpdate` system (before transform propagation, grass trample, and foliage dynamics):
/// publishes the fixed clock's interpolation fraction and tick rate onto [`FoliageClock`], or
/// advances one tick per call when the host has no [`regia_app::FixedTime`].
fn sync_foliage_clock(
    mut clock: ResMut<FoliageClock>,
    mut sync: ResMut<FoliageClockSync>,
    fixed: Option<Res<regia_app::FixedTime>>,
) {
    if clock.auto_advance {
        sync.fixed_owned = false;
        return;
    }
    if *clock != sync.last_synced {
        if sync.fixed_owned
            && clock.tick != sync.last_synced.tick
            && clock.fraction.to_bits() == sync.last_synced.fraction.to_bits()
        {
            clock.fraction = 1.0;
        }
        sync.fixed_owned = false;
        return;
    }
    let Some(fixed) = fixed.as_deref() else {
        sync.fixed_owned = false;
        clock.tick += 1;
        clock.fraction = 1.0;
        sync.last_synced = *clock;
        return;
    };
    sync.fixed_owned = true;
    let hz = fixed.hz as f32;
    if hz.is_finite() && hz > 0.0 {
        clock.hz = hz;
    }
    clock.fraction = fixed.overstep_fraction().clamp(0.0, 1.0);
    sync.last_synced = *clock;
}

/// Seconds a tier change cross-fades over by default (spec 141 § 8.4).
pub const TIER_FADE_S: f32 = 0.5;

/// A tier change fading out (spec 141 § 8.4), C1 so neither the position nor the velocity jumps:
/// the offset `Δp·(1 − smoothstep(s)) + Δv·T·φ(s)` is added to the new tier's palette, `s = τ / T`,
/// `τ` the time since the change, `φ(s) = s − 1.5 s² + 0.5 s⁴`. `Δp` is the palette the plant
/// showed under its old tier minus the new tier's, `Δv` the old tier's shown palette velocity
/// minus the new tier's, both on the frame of the change (per second). At `τ = 0` the offset is
/// `Δp` with slope `Δv` (the shown position and velocity carry on); at `τ = T` it is 0 with slope
/// 0. `φ` is the quartic with those ends whose curvature stays in `[−3, 3]`, so the velocity
/// term's acceleration is at most `3|Δv|/T` (`(Δv·τ)·(1 − smoothstep)` peaks at `6|Δv|/T`, on
/// the fade's last frame).
struct TierFade {
    offset: Vec<JointMatrix>,
    rate: Vec<JointMatrix>,
    start_s: f64,
}

struct PlantRun {
    species: usize,
    bank: ModalBank,
    t1: bool,
    /// The T1 decay a demotion handed to T0 (spec 141 § 4.5, § 8.4).
    handoff: Option<T0Event>,
    fade: Option<TierFade>,
    /// The plant has drawn a palette (a plant's first frame has nothing to fade from).
    shown: bool,
    /// The frame time of the palette the plant drew last, seconds.
    last_s: Option<f64>,
    /// T0's field statistics on the plant's last frame and the tick they were sampled on (a
    /// switch evaluates the new tier on the previous tick with them).
    last_stats: Option<(u64, T0Statistics)>,
    /// The snow each bone still carries (spec 141 § 10.2), once snow has fallen.
    snow: Option<PlantSnow>,
    /// Storm breaks (spec 141 § 10.3): the flaw factor and the hidden subtrees.
    breaks: Option<PlantBreaks>,
    /// The plant's stable key from its root position (`plant_key`), its flaw factor's seed.
    key: u64,
    /// The held T2 contact correction (spec 141 § 6.3).
    t2: T2State,
    /// The plant holds a T2 slot this frame.
    t2_slot: bool,
    /// The correction before the last tick (the previous pose of the palette pair).
    prev_extra: Vec<[f32; 2]>,
    /// Per-mode weather frequency scales (`ω'_k / ω_k`) currently baked into `bank`'s table.
    weather_scale: Vec<f64>,
    /// Permanent lean, flattening, felling, and fracture state (ADR-15928).
    blowdown: FoliageBlowdownState,
    /// Previous tick's root tilt quaternion `[x, y, z, w]` for tick interpolation.
    prev_root_tilt: [f32; 4],
    /// Previous tick's per-bone plastic angles for tick interpolation.
    prev_bone_plastic: Vec<[f32; 2]>,
}

#[derive(Clone)]
struct MeshBoundsInfo {
    table: Option<Arc<ClusterMotionTable>>,
    rest_aabb_local: ([f32; 3], [f32; 3]),
    rest_sphere: ([f32; 3], f32),
}

struct MeshBoundsEntry {
    model: Arc<PlantDynamics>,
    mesh: Arc<CpuMesh>,
    info: MeshBoundsInfo,
}

/// One limb joint's bend state observed on a fixed foliage dynamics tick when bend reporting
/// is enabled on [`FoliageDynamicsRuntime`] (ADR-15931).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FoliageBendSample {
    /// The plant entity.
    pub entity: Entity,
    /// Fixed simulation tick on which the bend occurred.
    pub tick: u64,
    /// Bone index in the plant rig.
    pub bone: u16,
    /// World-space position of the bending joint pivot.
    pub position: [f32; 3],
    /// Displayed bend angle magnitude, radians.
    pub bend_rad: f32,
    /// Absolute rate of change of the bend angle over this tick, rad/s.
    pub bend_rate_rad_s: f32,
    /// Bending stress ratio (`σ / MOR`, non-negative).
    pub stress_ratio: f32,
    /// Joint radius, metres.
    pub radius_m: f32,
}

/// Hard cap on undrained [`FoliageBendSample`]s so enabling reporting without draining stays bounded.
const MAX_PENDING_BEND_SAMPLES: usize = 4096;

/// A weather event of the foliage run time (spec 141 § 10.2-10.3, ADR-11116), drained by the
/// host with [`FoliageDynamicsRuntime::take_weather_events`]: a snow shed's VFX burst, or a storm
/// break whose subtree the host spawns as a debris body
/// (`regia_framework::foliage_breaks::spawn_break_debris`).
#[derive(Clone, Debug, PartialEq)]
pub enum FoliageWeatherEvent {
    /// A bone's subtree shed its snow.
    SnowShed {
        /// The plant.
        entity: Entity,
        /// The simulation tick.
        tick: u64,
        /// The bone whose subtree shed.
        bone: u16,
        /// The burst's world position (the bone's midpoint).
        position: [f32; 3],
        /// Snow released, kg.
        mass_kg: f32,
    },
    /// A joint broke; its subtree is hidden in the plant and should fall as debris.
    Break {
        /// The plant.
        entity: Entity,
        /// The break (object space).
        debris: BreakDebris,
        /// The plant's world translation.
        translation: [f32; 3],
        /// The plant's world rotation `[x, y, z, w]`.
        rotation: [f32; 4],
        /// The subtree's world velocity when it broke, m/s.
        velocity: [f32; 3],
    },
}

/// The run time's per-app state: the species tables, each plant's T1 bank, the tick clock and
/// the tier cross-fade length.
#[derive(Resource)]
pub struct FoliageDynamicsRuntime {
    species: Vec<(Arc<PlantDynamics>, SpeciesTable)>,
    /// Each species' per-mode instance displacement bounds (`instance_mode_bounds`).
    mode_bounds: Vec<Arc<[f32]>>,
    /// Each plant mesh's cluster motion table and rest bounds, by model and mesh.
    mesh_bounds: Vec<MeshBoundsEntry>,
    contact_tables: Vec<ContactTable>,
    /// Each species' dry table (the weather re-tunes `species` from it).
    base: Vec<SpeciesTable>,
    /// Each species' weather load in the current weather (`None` when dry).
    loads: Vec<Option<WeatherLoad>>,
    /// The weather the tables are tuned for.
    weather: PlantWeather,
    plants: BTreeMap<Entity, PlantRun>,
    clock: TickClock,
    t1_keys: BTreeSet<u64>,
    /// The T0 event ring (gust fronts, impulses, contact impulses).
    t0_events: T0EventRing,
    t0_pairs: BTreeSet<(u64, u64)>,
    tier_fade_s: f32,
    events: Vec<FoliageWeatherEvent>,
    /// Minimum bend angle (rad) to record in `bend_samples`; `None` disables bend reporting.
    bend_report_threshold: Option<f32>,
    /// Pending limb-bend samples collected on fixed T1 ticks.
    bend_samples: Vec<FoliageBendSample>,
    snow_sheds: u64,
    break_count: u64,
    seed: u64,
    /// Whether this process decides storm breaks locally (`false` on a networked client replica,
    /// where the server decides and replicates breaks, spec 141 § 10.3 / § 13).
    authoritative: bool,
    /// Replicated hidden-bone sets keyed by `plant_key`, applied immediately to registered plants
    /// and inherited by plants registered later.
    replicated_hidden: BTreeMap<u64, Vec<u16>>,
    /// Active external force sources synced from [`FoliageForceSources`] before each frame.
    active_forces: FoliageForceSources,
    /// Rich fracture records emitted by skeletal plants this frame (ADR-15928).
    fracture_records: Vec<FoliageFractureRecord>,
    /// Saved blowdown states loaded from ECS components before first plant registration.
    pending_blowdown: BTreeMap<Entity, FoliageBlowdownState>,
    /// Per-entity blowdown strength/yield overrides synced from [`FoliageBlowdownOverride`].
    blowdown_overrides: BTreeMap<Entity, FoliageBlowdownOverride>,
    /// Elapsed ticks integrated on the most recent frame (shared with `commit_foliage_blowdown`).
    last_frame_ticks: u32,
    /// Tick rate of the most recent frame.
    last_frame_hz: f32,
    /// Simulation tick of the most recent frame.
    last_frame_tick: u64,
}

impl Default for FoliageDynamicsRuntime {
    fn default() -> Self {
        Self {
            species: Vec::new(),
            mode_bounds: Vec::new(),
            mesh_bounds: Vec::new(),
            contact_tables: Vec::new(),
            base: Vec::new(),
            loads: Vec::new(),
            weather: PlantWeather::DRY,
            plants: BTreeMap::new(),
            clock: TickClock::default(),
            t1_keys: BTreeSet::new(),
            t0_events: T0EventRing::default(),
            t0_pairs: BTreeSet::new(),
            tier_fade_s: TIER_FADE_S,
            events: Vec::new(),
            bend_report_threshold: None,
            bend_samples: Vec::new(),
            snow_sheds: 0,
            break_count: 0,
            seed: WIND_DEFAULT_SEED,
            authoritative: true,
            replicated_hidden: BTreeMap::new(),
            active_forces: FoliageForceSources::default(),
            fracture_records: Vec::new(),
            pending_blowdown: BTreeMap::new(),
            blowdown_overrides: BTreeMap::new(),
            last_frame_ticks: 0,
            last_frame_hz: 60.0,
            last_frame_tick: 0,
        }
    }
}

impl FoliageDynamicsRuntime {
    /// The tier cross-fade length, seconds ([`TIER_FADE_S`] by default; 0 switches at once).
    pub fn tier_fade_s(&self) -> f32 {
        self.tier_fade_s
    }

    /// Sets the tier cross-fade length (seconds; a negative or non-finite value is 0, a switch
    /// with no fade). Fades already running keep their start and take the new length.
    pub fn set_tier_fade_s(&mut self, seconds: f32) {
        self.tier_fade_s = if seconds.is_finite() {
            seconds.max(0.0)
        } else {
            0.0
        };
    }

    /// Whether `entity`'s plant is cross-fading a tier change this frame.
    pub fn is_fading(&self, entity: Entity) -> bool {
        self.plants.get(&entity).is_some_and(|p| p.fade.is_some())
    }

    /// Species registered so far.
    pub fn species_count(&self) -> usize {
        self.species.len()
    }

    /// The current modal coordinates of `entity`'s plant (empty when it is not a plant).
    pub fn plant_q(&self, entity: Entity) -> Vec<f32> {
        self.plants
            .get(&entity)
            .map_or_else(Vec::new, |p| p.bank.q(0, false))
    }

    /// Whether `entity`'s plant is T1 this frame.
    pub fn is_t1(&self, entity: Entity) -> bool {
        self.plants.get(&entity).is_some_and(|p| p.t1)
    }

    /// Whether `entity`'s plant holds a T2 contact slot this frame.
    pub fn is_t2(&self, entity: Entity) -> bool {
        self.plants.get(&entity).is_some_and(|p| p.t2_slot)
    }

    /// The held T2 correction of `entity`'s plant (empty when it is not a plant).
    pub fn plant_t2(&self, entity: Entity) -> Option<&T2State> {
        self.plants.get(&entity).map(|p| &p.t2)
    }

    /// The T0 event ring (gust fronts, impulses, contact impulses).
    pub fn events(&self) -> &T0EventRing {
        &self.t0_events
    }

    /// The T0 event ring, for sources that add events (a blast, a test).
    pub fn events_mut(&mut self) -> &mut T0EventRing {
        &mut self.t0_events
    }

    fn species_for(&mut self, model: &Arc<PlantDynamics>, dt: f32, modes: usize) -> usize {
        // A species is one model at one tick length and one mode count: a changed budget or tick
        // rate needs a new transition table, not the cached one.
        let effective_modes = model.modes.len().min(modes).min(super::MAX_PLANT_MODES);
        if let Some(i) = self.species.iter().position(|(m, sp)| {
            Arc::ptr_eq(m, model) && sp.dt.to_bits() == dt.to_bits() && sp.modes == effective_modes
        }) {
            return i;
        }
        let base = SpeciesTable::new(model, dt, modes);
        self.contact_tables.push(ContactTable::new(model, &base));
        let (table, load) = weather_tables(model, &base, self.weather);
        self.base.push(base);
        self.loads.push(load);
        self.species.push((Arc::clone(model), table));
        self.mode_bounds.push(instance_mode_bounds(model).into());
        self.species.len() - 1
    }

    fn mesh_bounds_for(&mut self, model: &Arc<PlantDynamics>, mesh: &Arc<CpuMesh>) -> MeshBoundsInfo {
        if let Some(e) = self
            .mesh_bounds
            .iter()
            .find(|e| Arc::ptr_eq(&e.model, model) && Arc::ptr_eq(&e.mesh, mesh))
        {
            return e.info.clone();
        }
        let positions: Vec<[f32; 3]> = mesh.vertices.iter().map(|v| v.position).collect();
        let rest = mesh_rest_bounds(&positions, model);
        let table = ClusterMotionTable::whole_mesh(model, &positions)
            .ok()
            .map(Arc::new);
        let info = MeshBoundsInfo {
            table,
            rest_aabb_local: rest.aabb,
            rest_sphere: rest.sphere,
        };
        self.mesh_bounds.push(MeshBoundsEntry {
            model: Arc::clone(model),
            mesh: Arc::clone(mesh),
            info: info.clone(),
        });
        info
    }

    /// Re-tunes every species for `weather` (spec 141 § 10.1): the added water and snow mass
    /// lowers each mode's frequency; every plant's bank takes its species' new table and rescales
    /// both kept ticks' modal states so the displayed pose stays continuous without a tick.
    /// Unchanged weather does nothing.
    pub fn set_weather(&mut self, weather: PlantWeather) {
        let weather = quantized(weather);
        if weather == self.weather {
            return;
        }
        let _span = tracing::debug_span!("foliage_dynamics::set_weather").entered();
        self.weather = weather;
        for (i, (model, table)) in self.species.iter_mut().enumerate() {
            let (t, load) = weather_tables(model, &self.base[i], weather);
            *table = t;
            self.loads[i] = load;
        }
        for run in self.plants.values_mut() {
            if let Some((model, table)) = self.species.get(run.species) {
                let base = &self.base[run.species];
                let load = self.loads[run.species].as_ref();
                retune_plant_bank(run, model, base, table, load);
            }
            if weather.snow_depth_m <= 0.0 {
                // Melted: the next snowfall starts with a full load again.
                run.snow = None;
            }
        }
    }

    /// Whether this run time decides storm breaks locally (`false` on a client replica).
    pub fn is_authoritative(&self) -> bool {
        self.authoritative
    }

    /// Sets whether this run time decides storm breaks locally (`false` on a client replica,
    /// where the server decides and replicates breaks, spec 141 § 10.3 / § 13).
    pub fn set_authoritative(&mut self, authoritative: bool) {
        self.authoritative = authoritative;
    }

    /// The stable position key (`plant_key`) of `entity`'s plant, if registered.
    pub fn plant_key(&self, entity: Entity) -> Option<u64> {
        self.plants.get(&entity).map(|p| p.key)
    }

    /// Every registered plant that currently has at least one hidden (broken) bone:
    /// `(entity, plant_key, sorted_hidden_bones)`.
    pub fn broken_plants(&self) -> Vec<(Entity, u64, Vec<u16>)> {
        self.plants
            .iter()
            .filter_map(|(&entity, run)| {
                let breaks = run.breaks.as_ref()?;
                let hidden: Vec<u16> = breaks
                    .hidden
                    .iter()
                    .enumerate()
                    .filter(|(_, h)| **h)
                    .map(|(i, _)| i as u16)
                    .collect();
                (!hidden.is_empty()).then_some((entity, run.key, hidden))
            })
            .collect()
    }

    /// Applies a server-replicated hidden-bone set to a plant (by `entity` if present, else by
    /// `plant_key`): the plant's hidden set becomes exactly `hidden` (the server's list replaces
    /// any bone the replica hid itself), its drag table follows, and snow on detached bones is
    /// cleared. The set is also cached under `plant_key` so a plant registered later inherits it on
    /// its first frame. Returns `true` if any plant's hidden set changed.
    pub fn apply_replicated_hidden(&mut self, entity: Option<Entity>, key: u64, hidden: &[u16]) -> bool {
        let mut list = hidden.to_vec();
        list.sort_unstable();
        list.dedup();
        if list.is_empty() {
            self.replicated_hidden.remove(&key);
        } else {
            self.replicated_hidden.insert(key, list);
        }
        let target_entities: Vec<Entity> = match entity {
            Some(e) if self.plants.contains_key(&e) => vec![e],
            _ => self
                .plants
                .iter()
                .filter(|(_, run)| run.key == key)
                .map(|(&e, _)| e)
                .collect(),
        };
        let mut changed = false;
        let seed = self.seed;
        for e in target_entities {
            let Some(run) = self.plants.get_mut(&e) else {
                continue;
            };
            let (model, sp) = &self.species[run.species];
            let base = &self.base[run.species];
            let load = self.loads[run.species].as_ref();
            if hidden.is_empty() && run.breaks.is_none() {
                continue;
            }
            let breaks = run
                .breaks
                .get_or_insert_with(|| PlantBreaks::new(model, flaw_factor(seed, run.key)));
            let mut plant_changed = false;
            for (b, slot) in breaks.hidden.iter_mut().enumerate() {
                let want = u16::try_from(b).is_ok_and(|b| hidden.contains(&b));
                if *slot != want {
                    *slot = want;
                    plant_changed = true;
                }
            }
            if plant_changed {
                if let Some(snow) = run.snow.as_mut() {
                    snow.clear_hidden(&breaks.hidden);
                }
                if hidden.is_empty() {
                    run.breaks = None;
                }
                retune_plant_bank(run, model, base, sp, load);
                changed = true;
            }
        }
        changed
    }

    /// The angular frequencies (rad/s) of the table `entity`'s plant integrates with (the
    /// weather's re-tuned table); empty when it is not a plant.
    pub fn plant_omega(&self, entity: Entity) -> Vec<f32> {
        self.plants
            .get(&entity)
            .and_then(|p| p.bank.species().first())
            .map_or_else(Vec::new, |t| t.omega.clone())
    }

    /// The weather the tables are tuned for.
    pub fn weather(&self) -> PlantWeather {
        self.weather
    }

    /// Sets the world seed the plants' flaw factors are drawn from (the wind field's seed by
    /// default).
    pub fn set_seed(&mut self, seed: u64) {
        self.seed = seed;
    }

    /// Takes the weather events since the last call (sheds, breaks), oldest first.
    pub fn take_weather_events(&mut self) -> Vec<FoliageWeatherEvent> {
        std::mem::take(&mut self.events)
    }

    /// Enables or disables per-tick limb-bend reporting for bones whose displayed bend angle
    /// reaches at least `min_bend_rad` radians (`None` disables reporting at zero cost).
    pub fn set_bend_report_threshold(&mut self, min_bend_rad: Option<f32>) {
        self.bend_report_threshold = min_bend_rad.filter(|v| v.is_finite() && *v >= 0.0);
        if self.bend_report_threshold.is_none() {
            self.bend_samples.clear();
        }
    }

    /// Current limb-bend reporting threshold in radians (`None` when disabled).
    #[must_use]
    pub fn bend_report_threshold(&self) -> Option<f32> {
        self.bend_report_threshold
    }

    /// Takes the limb-bend samples collected since the last call, oldest tick first.
    pub fn take_bend_samples(&mut self) -> Vec<FoliageBendSample> {
        std::mem::take(&mut self.bend_samples)
    }

    /// Takes the rich fracture records emitted since the last call (for debris budget and audio
    /// cue dispatch, ADR-15928), oldest first.
    pub fn take_fracture_records(&mut self) -> Vec<FoliageFractureRecord> {
        std::mem::take(&mut self.fracture_records)
    }

    /// Active external force sources currently mirrored into the plant solver.
    pub fn active_forces(&self) -> &FoliageForceSources {
        &self.active_forces
    }

    /// Replaces the mirrored external force sources directly (used by [`prepare_foliage_blowdown`]
    /// and tests running [`update_foliage_dynamics`] standalone).
    pub fn set_active_forces(&mut self, sources: FoliageForceSources) {
        self.active_forces = sources;
    }

    /// The current bend, lean, flattening, felling, and fracture state of `entity`'s plant, if
    /// registered.
    pub fn plant_blowdown(&self, entity: Entity) -> Option<&FoliageBlowdownState> {
        self.plants.get(&entity).map(|p| &p.blowdown)
    }

    /// Snapshot of every registered plant's blowdown state `(entity, plant_key, species_preset,
    /// state)` in deterministic entity order.
    pub fn blowdown_states(&self) -> Vec<(Entity, u64, String, FoliageBlowdownState)> {
        self.plants
            .iter()
            .map(|(&entity, run)| {
                let species = self
                    .species
                    .get(run.species)
                    .map_or_else(|| "unknown".to_owned(), |(m, _)| m.preset.clone());
                (entity, run.key, species, run.blowdown.clone())
            })
            .collect()
    }

    /// Iterates over `(entity, state)` for every registered plant.
    pub(crate) fn iter_blowdown(&self) -> impl Iterator<Item = (Entity, &FoliageBlowdownState)> {
        self.plants.iter().map(|(&e, run)| (e, &run.blowdown))
    }

    /// Snow sheds so far.
    pub fn snow_sheds(&self) -> u64 {
        self.snow_sheds
    }

    /// Storm breaks so far (agent breaks included).
    pub fn break_count(&self) -> u64 {
        self.break_count
    }

    /// The bones of `entity`'s plant hidden by breaks (empty when none or not a plant).
    pub fn hidden_bones(&self, entity: Entity) -> Vec<u16> {
        self.plants
            .get(&entity)
            .and_then(|p| p.breaks.as_ref())
            .map_or_else(Vec::new, |b| {
                b.hidden
                    .iter()
                    .enumerate()
                    .filter(|(_, h)| **h)
                    .map(|(i, _)| i as u16)
                    .collect()
            })
    }

    /// Breaks bone `bone` of `entity`'s plant now (the agent's `foliage.break`, spec 141 § 12),
    /// whatever its stress or preset; the break is also queued as a [`FoliageWeatherEvent::Break`]
    /// at the plant's world `pose` (translation, rotation `[x, y, z, w]`), at rest. Errors:
    /// `foliage_not_a_plant` (no such plant this frame) and `foliage_unknown_bone` (no such bone,
    /// or already broken off).
    pub fn break_bone(
        &mut self,
        entity: Entity,
        bone: u16,
        tick: u64,
        pose: ([f32; 3], [f32; 4]),
    ) -> Result<BreakDebris, &'static str> {
        let run = self.plants.get_mut(&entity).ok_or("foliage_not_a_plant")?;
        let (model, sp) = &self.species[run.species];
        let base = &self.base[run.species];
        let load = self.loads[run.species].as_ref();
        let (seed, key) = (self.seed, run.key);
        let breaks = run
            .breaks
            .get_or_insert_with(|| PlantBreaks::new(model, flaw_factor(seed, key)));
        let debris = breaks
            .force_break(model, usize::from(bone), tick)
            .ok_or("foliage_unknown_bone")?;
        if let Some(snow) = run.snow.as_mut() {
            snow.clear_hidden(&breaks.hidden);
        }
        sync_blowdown_fracture(&mut run.blowdown, model, breaks, &debris);
        retune_plant_bank(run, model, base, sp, load);
        let bone_idx = usize::from(debris.bone);
        let root_radius = model.bones.first().map_or(0.05, |b| b.radius_m);
        let bone_info = model.bones.get(bone_idx);
        let is_trunk = bone_info.is_none_or(|b| {
            b.parent == super::NO_PARENT || (b.depth <= 1 && b.radius_m >= 0.55 * root_radius)
        });
        let local_pivot = bone_info.map_or(debris.centroid, |b| b.pivot);
        let rot = regia_core::math::Quat::from_xyzw(pose.1[0], pose.1[1], pose.1[2], pose.1[3]);
        let world_pos = (regia_core::math::Vec3::from_array(pose.0)
            + rot * regia_core::math::Vec3::from_array(local_pivot))
        .to_array();
        let size_m = bone_info.map_or(0.1, |b| (2.0 * b.radius_m).max(0.01));
        self.fracture_records.push(FoliageFractureRecord {
            entity: Some(entity),
            forest_instance: None,
            instance_key: key,
            bone: debris.bone,
            is_trunk,
            position: world_pos,
            size_m,
            mass_kg: debris.mass_kg,
            species: model.preset.clone(),
            direction: [0.0, 1.0, 0.0],
            velocity: [0.0; 3],
            overload: debris.overload,
            tick,
            seed: key ^ tick.wrapping_mul(0x9e37_79b9) ^ u64::from(debris.bone),
        });
        self.break_count += 1;
        self.events.push(FoliageWeatherEvent::Break {
            entity,
            debris: debris.clone(),
            translation: pose.0,
            rotation: pose.1,
            velocity: [0.0; 3],
        });
        Ok(debris)
    }
}

struct RestBounds {
    aabb: ([f32; 3], [f32; 3]),
    sphere: ([f32; 3], f32),
}

fn mesh_rest_bounds(positions: &[[f32; 3]], model: &PlantDynamics) -> RestBounds {
    let Some(&first) = positions.first() else {
        let b = model.cylinder.base;
        let r = model.cylinder.radius.max(0.0);
        let h = model.cylinder.height.max(0.0);
        let min = [b[0] - r, b[1], b[2] - r];
        let max = [b[0] + r, b[1] + h, b[2] + r];
        let center = [b[0], b[1] + 0.5 * h, b[2]];
        return RestBounds {
            aabb: (min, max),
            sphere: (center, r.hypot(0.5 * h)),
        };
    };
    let (mut min, mut max) = (first, first);
    for &p in positions {
        for ((lo, hi), v) in min.iter_mut().zip(&mut max).zip(p) {
            *lo = lo.min(v);
            *hi = hi.max(v);
        }
    }
    let center = [0, 1, 2].map(|c| 0.5 * (min[c] + max[c]));
    let radius = positions
        .iter()
        .map(|p| dist2(*p, center))
        .fold(0.0f32, f32::max)
        .sqrt();
    RestBounds {
        aabb: (min, max),
        sphere: (center, radius),
    }
}

fn xform_to_pose(xf: &BoneXform, rest_pivot: [f32; 3]) -> BonePose {
    let [x, y, z, w] = xf.rotation.map(f64::from);
    BonePose {
        rotation: [
            [
                1.0 - 2.0 * (y * y + z * z),
                2.0 * (x * y - w * z),
                2.0 * (x * z + w * y),
            ],
            [
                2.0 * (x * y + w * z),
                1.0 - 2.0 * (x * x + z * z),
                2.0 * (y * z - w * x),
            ],
            [
                2.0 * (x * z - w * y),
                2.0 * (y * z + w * x),
                1.0 - 2.0 * (x * x + y * y),
            ],
        ],
        rest_pivot: rest_pivot.map(f64::from),
        pivot: xf.pivot.map(f64::from),
    }
}

fn interp_xform(a: &BoneXform, b: &BoneXform, t: f32) -> BoneXform {
    let sign = if a.rotation[0] * b.rotation[0]
        + a.rotation[1] * b.rotation[1]
        + a.rotation[2] * b.rotation[2]
        + a.rotation[3] * b.rotation[3]
        < 0.0
    {
        -1.0
    } else {
        1.0
    };
    let mut q = [0, 1, 2, 3].map(|k| a.rotation[k] + (sign * b.rotation[k] - a.rotation[k]) * t);
    let len = (q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3]).sqrt();
    if len > 1e-12 {
        for c in &mut q {
            *c /= len;
        }
    } else {
        q = [0.0, 0.0, 0.0, 1.0];
    }
    BoneXform {
        rotation: q,
        pivot: [0, 1, 2].map(|k| a.pivot[k] + (b.pivot[k] - a.pivot[k]) * t),
    }
}

/// The weather a plant table is tuned for, quantized so slow weather drift re-tunes rarely
/// (wetness in 1/32 steps, snow depth in centimetres).
fn quantized(w: PlantWeather) -> PlantWeather {
    let q = |v: f32, step: f32| {
        if v.is_finite() && v > 0.0 {
            (v / step).round() * step
        } else {
            0.0
        }
    };
    PlantWeather {
        wetness: q(w.wetness.min(1.0), 1.0 / 32.0),
        snow_depth_m: q(w.snow_depth_m, 0.01),
    }
}

/// A species' table and load for `weather` (the dry table and no load when dry).
fn weather_tables(
    model: &PlantDynamics,
    base: &SpeciesTable,
    weather: PlantWeather,
) -> (SpeciesTable, Option<WeatherLoad>) {
    if weather.wetness <= 0.0 && weather.snow_depth_m <= 0.0 {
        return (base.clone(), None);
    }
    let load = WeatherLoad::new(model, weather, base.modes);
    (weathered_table(base, &load), Some(load))
}

/// Per-mode weather frequency scales for one plant (detached bones excluded from added mass).
fn plant_weather_scales(
    base: &SpeciesTable,
    load: Option<&WeatherLoad>,
    breaks: Option<&PlantBreaks>,
) -> Vec<f64> {
    match (load, breaks) {
        (Some(l), Some(b)) if b.hidden.iter().any(|h| *h) => l.frequency_scale_masked(&b.hidden),
        (Some(l), _) => l.frequency_scale.clone(),
        (None, _) => vec![1.0; base.modes],
    }
}

/// A plant's own table and weather frequency scales: detached bones carry no wind drag and
/// contribute no added rain/snow mass to the surviving plant's modal frequencies.
fn plant_table_for(
    model: &PlantDynamics,
    base: &SpeciesTable,
    species_weathered: &SpeciesTable,
    load: Option<&WeatherLoad>,
    breaks: Option<&PlantBreaks>,
) -> (SpeciesTable, Vec<f64>) {
    let scales = plant_weather_scales(base, load, breaks);
    match (load, breaks) {
        (Some(_), Some(b)) if b.hidden.iter().any(|h| *h) => {
            let weathered = weathered_table_for_scales(base, &scales);
            (b.broken_table(model, &weathered), scales)
        }
        (_, Some(b)) => (b.broken_table(model, species_weathered), scales),
        _ => (species_weathered.clone(), scales),
    }
}

/// Installs a plant's re-tuned species table and rescales its stored modal coordinates so the
/// physical pose stays continuous across weather or break-induced frequency changes.
fn retune_plant_bank(
    run: &mut PlantRun,
    model: &PlantDynamics,
    base: &SpeciesTable,
    species_weathered: &SpeciesTable,
    load: Option<&WeatherLoad>,
) {
    let (table, new_scales) = plant_table_for(model, base, species_weathered, load, run.breaks.as_ref());
    let ratio: Vec<f64> = (0..new_scales.len())
        .map(|k| {
            let old_s = run.weather_scale.get(k).copied().unwrap_or(1.0) as f32;
            let new_s = new_scales[k] as f32;
            if new_s.is_finite() && new_s > 0.0 {
                f64::from(old_s) / f64::from(new_s)
            } else {
                1.0
            }
        })
        .collect();
    run.bank.set_species_table(0, table);
    run.bank.scale_plant_state(0, &ratio);
    if let Some(T0Event::Handoff { q, qd, .. }) = run.handoff.as_mut() {
        for ((qk, qdk), &r) in q.iter_mut().zip(qd.iter_mut()).zip(&ratio) {
            *qk = (f64::from(*qk) * r) as f32;
            *qdk = (f64::from(*qdk) * r) as f32;
        }
    }
    run.weather_scale = new_scales;
}

/// Collapses the hidden (broken-off) bones of a palette onto their posed pivots: their vertices
/// shrink to a point at the break (bone scale 0, spec 141 § 10.3).
fn hide_bones(palette: &mut [JointMatrix], hidden: &[bool], rest_pivot: &[[f32; 3]]) {
    for ((m, h), rp) in palette.iter_mut().zip(hidden).zip(rest_pivot) {
        if !*h {
            continue;
        }
        let mut t = [0.0f32; 3];
        for (r, row) in m.m.iter().enumerate() {
            t[r] = row[0] * rp[0] + row[1] * rp[1] + row[2] * rp[2] + row[3];
        }
        m.m = [
            [0.0, 0.0, 0.0, t[0]],
            [0.0, 0.0, 0.0, t[1]],
            [0.0, 0.0, 0.0, t[2]],
        ];
    }
}

/// Writes a plant's binding into its mesh's skin attributes: joint 0 is the vertex's bone with
/// weight `1 − w`, joint 1 the bone's parent with weight `w` (`w = parent_weight / 255`; a root
/// bone takes its own weight 1). Vertices past the binding stream keep their attributes.
pub fn bind_plant_mesh(mesh: &mut CpuMesh, model: &PlantDynamics) {
    for (v, b) in mesh.vertices.iter_mut().zip(&model.binding) {
        let bone = u32::from(b.bone);
        let parent = model
            .bones
            .get(usize::from(b.bone))
            .map_or(super::NO_PARENT, |x| x.parent);
        let w = f32::from(b.parent_weight) / 255.0;
        if parent == super::NO_PARENT || b.parent_weight == 0 {
            v.joints = [bone, 0, 0, 0];
            v.weights = [1.0, 0.0, 0.0, 0.0];
        } else {
            v.joints = [bone, u32::from(parent), 0, 0];
            v.weights = [1.0 - w, w, 0.0, 0.0];
        }
    }
}

/// Binds a lower LOD of a plant's mesh to the same skeleton as `reference`, the plant's bound
/// LOD 0 ([`bind_plant_mesh`]; spec 141 § 8.4), so all LODs move with the one palette the run
/// time writes and a LOD switch does not change the motion. Each vertex of `lod` finds the
/// globally closest point on `reference`'s triangle surface (a balanced AABB BVH; ties to the
/// lower triangle index), and takes that point's skin weights: the corners' weights blended by
/// its barycentric coordinates, the four largest kept and renormalized. A vertex on the reference
/// surface therefore moves with that surface's own weight field even when another leaf has a
/// nearer corner. A reference without triangles takes the nearest vertex's weights (ties to the
/// lower index); an empty `reference` leaves `lod` as it is.
pub fn bind_plant_lod_mesh(lod: &mut CpuMesh, reference: &CpuMesh) {
    let Some(first) = reference.vertices.first() else {
        return;
    };
    let tris = reference.indices.as_chunks::<3>().0;
    let mut entries: Vec<TriEntry> = Vec::with_capacity(tris.len());
    for (t, &tri) in tris.iter().enumerate() {
        if !tri.iter().all(|&i| (i as usize) < reference.vertices.len()) {
            continue;
        }
        let a = reference.vertices[tri[0] as usize].position;
        let b = reference.vertices[tri[1] as usize].position;
        let c = reference.vertices[tri[2] as usize].position;
        let min = [0, 1, 2].map(|k| a[k].min(b[k]).min(c[k]));
        let max = [0, 1, 2].map(|k| a[k].max(b[k]).max(c[k]));
        let centroid = [0, 1, 2].map(|k| (a[k] + b[k] + c[k]) / 3.0);
        entries.push(TriEntry {
            index: t as u32,
            tri,
            min,
            max,
            centroid,
        });
    }
    if entries.is_empty() {
        // Reference has vertices but no valid triangles: bind each LOD vertex to the nearest
        // reference vertex (uniform grid; ties to the lower index).
        let (mut lo, mut hi) = (first.position, first.position);
        for v in &reference.vertices {
            for ((l, h), p) in lo.iter_mut().zip(hi.iter_mut()).zip(v.position) {
                *l = l.min(p);
                *h = h.max(p);
            }
        }
        let extent = (0..3).map(|c| hi[c] - lo[c]).fold(0.0f32, f32::max);
        let cells = ((reference.vertices.len() as f32).cbrt().ceil() as i32).clamp(1, 64);
        let cell = (extent / cells as f32).max(1e-4);
        let key = |p: [f32; 3]| -> [i32; 3] {
            let k = |c: usize| (((p[c] - lo[c]) / cell).floor() as i32).clamp(-(1 << 20), 1 << 20);
            [k(0), k(1), k(2)]
        };
        let mut grid: std::collections::HashMap<[i32; 3], Vec<u32>> = std::collections::HashMap::new();
        for (i, v) in reference.vertices.iter().enumerate() {
            grid.entry(key(v.position)).or_default().push(i as u32);
        }
        for v in &mut lod.vertices {
            let p = v.position;
            let k = key(p);
            let outside = (0..3)
                .map(|c| (k[c] - k[c].clamp(0, cells - 1)).abs())
                .max()
                .unwrap_or(0);
            let mut best: Option<(f32, u32)> = None;
            for r in 0..=(outside + cells + 1) {
                if let Some((d2, _)) = best
                    && ((r - 1).max(0) as f32 * cell).powi(2) > d2
                {
                    break;
                }
                for dx in -r..=r {
                    for dy in -r..=r {
                        for dz in -r..=r {
                            if dx.abs().max(dy.abs()).max(dz.abs()) != r {
                                continue;
                            }
                            let Some(list) = grid.get(&[k[0] + dx, k[1] + dy, k[2] + dz]) else {
                                continue;
                            };
                            for &i in list {
                                let d2 = dist2(reference.vertices[i as usize].position, p);
                                if best.is_none_or(|(b, bi)| d2 < b || (d2 == b && i < bi)) {
                                    best = Some((d2, i));
                                }
                            }
                        }
                    }
                }
            }
            if let Some((_, nearest)) = best {
                let src = &reference.vertices[nearest as usize];
                v.joints = src.joints;
                v.weights = src.weights;
            }
        }
        return;
    }
    let mut nodes: Vec<TriBvhNode> = Vec::with_capacity(entries.len() * 2);
    let len = entries.len();
    build_tri_bvh(&mut nodes, &mut entries, 0, len);
    let mut stack: Vec<(usize, f32)> = Vec::with_capacity(64);
    for v in &mut lod.vertices {
        let p = v.position;
        let mut best: Option<(f32, u32, [u32; 3], [f32; 3])> = None;
        stack.clear();
        stack.push((0, aabb_dist2(p, nodes[0].min, nodes[0].max)));
        while let Some((node_ix, box_d2)) = stack.pop() {
            if !can_beat(box_d2, best.map(|(b, ..)| b)) {
                continue;
            }
            match nodes[node_ix].kind {
                TriBvhKind::Leaf { start, len } => {
                    for entry in &entries[start..start + len] {
                        let e_d2 = aabb_dist2(p, entry.min, entry.max);
                        if !can_beat(e_d2, best.map(|(b, ..)| b)) {
                            continue;
                        }
                        let corner = |c: usize| reference.vertices[entry.tri[c] as usize].position;
                        let (q, bary) = closest_on_triangle(p, corner(0), corner(1), corner(2));
                        let d2 = dist2(q, p);
                        if best.is_none_or(|(b, bt, ..)| d2 < b || (d2 == b && entry.index < bt)) {
                            best = Some((d2, entry.index, entry.tri, bary));
                        }
                    }
                }
                TriBvhKind::Branch { left, right } => {
                    let dl = aabb_dist2(p, nodes[left].min, nodes[left].max);
                    let dr = aabb_dist2(p, nodes[right].min, nodes[right].max);
                    let cur = best.map(|(b, ..)| b);
                    if dl <= dr {
                        if can_beat(dr, cur) {
                            stack.push((right, dr));
                        }
                        if can_beat(dl, cur) {
                            stack.push((left, dl));
                        }
                    } else {
                        if can_beat(dl, cur) {
                            stack.push((left, dl));
                        }
                        if can_beat(dr, cur) {
                            stack.push((right, dr));
                        }
                    }
                }
            }
        }
        if let Some((_, _, tri, bary)) = best {
            let (joints, weights) = blend_skin(reference, tri, bary);
            v.joints = joints;
            v.weights = weights;
        }
    }
}

struct TriEntry {
    index: u32,
    tri: [u32; 3],
    min: [f32; 3],
    max: [f32; 3],
    centroid: [f32; 3],
}

enum TriBvhKind {
    Leaf { start: usize, len: usize },
    Branch { left: usize, right: usize },
}

struct TriBvhNode {
    min: [f32; 3],
    max: [f32; 3],
    kind: TriBvhKind,
}

fn build_tri_bvh(nodes: &mut Vec<TriBvhNode>, entries: &mut [TriEntry], start: usize, len: usize) -> usize {
    let mut min = [f32::INFINITY; 3];
    let mut max = [f32::NEG_INFINITY; 3];
    let mut cmin = [f32::INFINITY; 3];
    let mut cmax = [f32::NEG_INFINITY; 3];
    for e in &entries[start..start + len] {
        for c in 0..3 {
            min[c] = min[c].min(e.min[c]);
            max[c] = max[c].max(e.max[c]);
            cmin[c] = cmin[c].min(e.centroid[c]);
            cmax[c] = cmax[c].max(e.centroid[c]);
        }
    }
    let node_ix = nodes.len();
    if len <= 4 {
        nodes.push(TriBvhNode {
            min,
            max,
            kind: TriBvhKind::Leaf { start, len },
        });
        return node_ix;
    }
    let ext = [0, 1, 2].map(|c| cmax[c] - cmin[c]);
    let axis = if ext[0] >= ext[1] && ext[0] >= ext[2] {
        0
    } else if ext[1] >= ext[2] {
        1
    } else {
        2
    };
    let mid = len / 2;
    entries[start..start + len].select_nth_unstable_by(mid, |a, b| {
        a.centroid[axis]
            .total_cmp(&b.centroid[axis])
            .then(a.index.cmp(&b.index))
    });
    nodes.push(TriBvhNode {
        min,
        max,
        kind: TriBvhKind::Leaf { start, len },
    });
    let left = build_tri_bvh(nodes, entries, start, mid);
    let right = build_tri_bvh(nodes, entries, start + mid, len - mid);
    nodes[node_ix].kind = TriBvhKind::Branch { left, right };
    node_ix
}

fn aabb_dist2(p: [f32; 3], min: [f32; 3], max: [f32; 3]) -> f32 {
    let mut d2 = 0.0f32;
    for ((&pc, &lo), &hi) in p.iter().zip(&min).zip(&max) {
        let d = (lo - pc).max(0.0).max(pc - hi);
        d2 += d * d;
    }
    d2
}

fn can_beat(box_d2: f32, best: Option<f32>) -> bool {
    best.is_none_or(|b| box_d2 <= b * (1.0 + 1e-5) + 1e-12)
}

fn dist2(a: [f32; 3], b: [f32; 3]) -> f32 {
    (0..3).map(|c| (a[c] - b[c]) * (a[c] - b[c])).sum()
}

/// The closest point to `p` on triangle `abc` and its barycentric coordinates (Ericson,
/// *Real-Time Collision Detection* § 5.1.5: the Voronoi regions of the vertices, the edges and
/// the face). A degenerate triangle falls to its nearest corner.
fn closest_on_triangle(p: [f32; 3], a: [f32; 3], b: [f32; 3], c: [f32; 3]) -> ([f32; 3], [f32; 3]) {
    let sub = |x: [f32; 3], y: [f32; 3]| [x[0] - y[0], x[1] - y[1], x[2] - y[2]];
    let dot = |x: [f32; 3], y: [f32; 3]| x[0] * y[0] + x[1] * y[1] + x[2] * y[2];
    let at = |u: f32, v: f32, w: f32| {
        (
            [
                a[0] * u + b[0] * v + c[0] * w,
                a[1] * u + b[1] * v + c[1] * w,
                a[2] * u + b[2] * v + c[2] * w,
            ],
            [u, v, w],
        )
    };
    let (ab, ac, ap) = (sub(b, a), sub(c, a), sub(p, a));
    let (d1, d2) = (dot(ab, ap), dot(ac, ap));
    if d1 <= 0.0 && d2 <= 0.0 {
        return at(1.0, 0.0, 0.0);
    }
    let bp = sub(p, b);
    let (d3, d4) = (dot(ab, bp), dot(ac, bp));
    if d3 >= 0.0 && d4 <= d3 {
        return at(0.0, 1.0, 0.0);
    }
    let vc = d1 * d4 - d3 * d2;
    if vc <= 0.0 && d1 >= 0.0 && d3 <= 0.0 {
        let v = if d1 - d3 > 0.0 { d1 / (d1 - d3) } else { 0.0 };
        return at(1.0 - v, v, 0.0);
    }
    let cp = sub(p, c);
    let (d5, d6) = (dot(ab, cp), dot(ac, cp));
    if d6 >= 0.0 && d5 <= d6 {
        return at(0.0, 0.0, 1.0);
    }
    let vb = d5 * d2 - d1 * d6;
    if vb <= 0.0 && d2 >= 0.0 && d6 <= 0.0 {
        let w = if d2 - d6 > 0.0 { d2 / (d2 - d6) } else { 0.0 };
        return at(1.0 - w, 0.0, w);
    }
    let va = d3 * d6 - d5 * d4;
    if va <= 0.0 && (d4 - d3) >= 0.0 && (d5 - d6) >= 0.0 {
        let denom = (d4 - d3) + (d5 - d6);
        let w = if denom > 0.0 { (d4 - d3) / denom } else { 0.0 };
        return at(0.0, 1.0 - w, w);
    }
    let sum = va + vb + vc;
    if !(sum.is_finite() && sum > 0.0) {
        return at(1.0, 0.0, 0.0);
    }
    let (v, w) = (vb / sum, vc / sum);
    at(1.0 - v - w, v, w)
}

/// The skin weights at barycentric `bary` of reference triangle `tri`: every corner's joints
/// weighted by its coordinate, summed per joint, the four largest kept (ties to the lower joint)
/// and renormalized.
fn blend_skin(reference: &CpuMesh, tri: [u32; 3], bary: [f32; 3]) -> ([u32; 4], [f32; 4]) {
    let mut acc: Vec<(u32, f32)> = Vec::with_capacity(12);
    for (corner, b) in tri.iter().zip(bary) {
        let v = &reference.vertices[*corner as usize];
        for (j, w) in v.joints.iter().zip(v.weights) {
            let w = w * b;
            if w <= 0.0 {
                continue;
            }
            match acc.iter_mut().find(|(x, _)| x == j) {
                Some(e) => e.1 += w,
                None => acc.push((*j, w)),
            }
        }
    }
    acc.sort_by(|x, y| y.1.total_cmp(&x.1).then(x.0.cmp(&y.0)));
    acc.truncate(4);
    let total: f32 = acc.iter().map(|e| e.1).sum();
    let (mut joints, mut weights) = ([0u32; 4], [0.0f32; 4]);
    if total > 0.0 {
        for (slot, (j, w)) in acc.iter().enumerate() {
            joints[slot] = *j;
            weights[slot] = w / total;
        }
    } else {
        let v = &reference.vertices[tri[0] as usize];
        (joints, weights) = (v.joints, v.weights);
    }
    (joints, weights)
}

/// The affine matrix of a bone transform, `x ↦ R x + (p − R rp)`, as a joint matrix.
pub fn bone_matrix(xf: &BoneXform, rest_pivot: [f32; 3]) -> JointMatrix {
    let [x, y, z, w] = xf.rotation;
    let r = [
        [
            1.0 - 2.0 * (y * y + z * z),
            2.0 * (x * y - w * z),
            2.0 * (x * z + w * y),
        ],
        [
            2.0 * (x * y + w * z),
            1.0 - 2.0 * (x * x + z * z),
            2.0 * (y * z - w * x),
        ],
        [
            2.0 * (x * z - w * y),
            2.0 * (y * z + w * x),
            1.0 - 2.0 * (x * x + y * y),
        ],
    ];
    let rr = quat_rotate(xf.rotation, rest_pivot);
    let t = sub3(xf.pivot, rr);
    JointMatrix {
        m: [
            [r[0][0], r[0][1], r[0][2], t[0]],
            [r[1][0], r[1][1], r[1][2], t[1]],
            [r[2][0], r[2][1], r[2][2], t[2]],
        ],
    }
}

/// The palette at tick fraction `frac`: the elementwise lerp of the two ticks' bone matrices.
pub fn interpolated_palette(
    sp: &SpeciesTable,
    previous: &[BoneXform],
    current: &[BoneXform],
    frac: f32,
) -> Vec<JointMatrix> {
    let t = frac.clamp(0.0, 1.0);
    previous
        .iter()
        .zip(current)
        .zip(&sp.rest_pivot)
        .map(|((a, b), rp)| {
            let (ma, mb) = (bone_matrix(a, *rp), bone_matrix(b, *rp));
            let mut m = ma;
            for (row, (ra, rb)) in m.m.iter_mut().zip(ma.m.iter().zip(&mb.m)) {
                for c in 0..4 {
                    row[c] = ra[c] + (rb[c] - ra[c]) * t;
                }
            }
            m
        })
        .collect()
}

/// Unit world directions of a plant's local axes, stripping scale magnitude while preserving axis
/// reflections for negative-scale transforms so wind speed stays in meters per second and a
/// mirrored plant's world-space deflection follows the world wind.
fn world_to_object_axes(gt: &GlobalTransform) -> [regia_core::math::Vec3; 3] {
    let m = gt.0.matrix3;
    let unit = |v: regia_core::math::Vec3| {
        let len = v.length();
        if len.is_finite() && len > 1e-6 {
            v / len
        } else {
            regia_core::math::Vec3::ZERO
        }
    };
    [
        unit(m.x_axis.into()),
        unit(m.y_axis.into()),
        unit(m.z_axis.into()),
    ]
}

/// World-space bounding radius of a plant's cylinder, accounting for the entity's transform
/// scale (Y along the cylinder axis, max of X/Z across its horizontal radius).
fn scaled_cylinder_radius(cylinder: &super::PlantCylinder, gt: &GlobalTransform) -> f32 {
    let m = gt.0.matrix3;
    let sx = regia_core::math::Vec3::from(m.x_axis).length();
    let sy = regia_core::math::Vec3::from(m.y_axis).length();
    let sz = regia_core::math::Vec3::from(m.z_axis).length();
    let r = (cylinder.height * sy).max(cylinder.radius * sx.max(sz));
    if r.is_finite() { r } else { 0.0 }
}

/// The wind at a plant's sample points in its object axes, from the wind field (the CPU mirror)
/// or the scene wind, on `tick`.
fn plant_input(
    sp: &SpeciesTable,
    gt: &GlobalTransform,
    field: Option<&WindField>,
    scene: Option<&SceneWind>,
    tick: u64,
) -> PlantInput {
    let axes = world_to_object_axes(gt);
    let mut input = PlantInput::default();
    let frame = field.map(|f| f.frame(tick));
    for s in 0..sp.samples.min(MAX_WIND_SAMPLES) {
        let p = gt.0.transform_point3(sp.sample_points[s].into());
        let (u, turb) = match (&frame, scene) {
            (Some(frame), _) => {
                // The field's turbulence is σ (m/s); the input carries the intensity I_u = σ / |u|.
                let w = frame.sample(p.to_array());
                let v = w.velocity;
                let speed = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
                (v, if speed > 0.1 { w.turbulence / speed } else { 0.0 })
            }
            (None, Some(scene)) if scene.mode != SceneWindMode::Off => {
                ([scene.velocity_m_per_s[0], 0.0, scene.velocity_m_per_s[1]], 0.0)
            }
            (None, _) => ([0.0; 3], 0.0),
        };
        let u_vec = regia_core::math::Vec3::from(u);
        let local = [axes[0].dot(u_vec), axes[1].dot(u_vec), axes[2].dot(u_vec)];
        let local = if local.iter().all(|c| c.is_finite()) {
            local
        } else {
            [0.0; 3]
        };
        input.wind[s] = [local[0], local[1], local[2], turb];
    }
    input
}

/// Updates a plant's [`FoliageBlowdownState`] fracture bookkeeping from `breaks` and `debris`.
fn sync_blowdown_fracture(
    blowdown: &mut FoliageBlowdownState,
    model: &PlantDynamics,
    breaks: &PlantBreaks,
    debris: &BreakDebris,
) {
    let bone_idx = usize::from(debris.bone);
    let root_radius = model.bones.first().map_or(0.05, |b| b.radius_m);
    let is_trunk = model
        .bones
        .get(bone_idx)
        .is_none_or(|b| b.parent == super::NO_PARENT || (b.depth <= 1 && b.radius_m >= 0.55 * root_radius));
    if is_trunk {
        blowdown.trunk_fractured = true;
    }
    if !blowdown.fracture_joints.contains(&debris.bone) {
        blowdown.fracture_joints.push(debris.bone);
        blowdown.fracture_joints.sort_unstable();
    }
    blowdown.fractured_bones = breaks
        .hidden
        .iter()
        .enumerate()
        .filter(|(_, h)| **h)
        .map(|(i, _)| i as u16)
        .collect();
}

/// The wind and external force sources (downwash cone, radial shock front) at a plant's sample
/// points in its object axes on `tick`, plus any shock-blast point forces on its attached bones.
fn plant_input_with_forces(
    sp: &SpeciesTable,
    gt: &GlobalTransform,
    field: Option<&WindField>,
    scene: Option<&SceneWind>,
    forces: &PreparedForceFrame,
    tick: u64,
) -> (PlantInput, Vec<PointForce>, [[f32; 3]; MAX_WIND_SAMPLES]) {
    let mut input = plant_input(sp, gt, field, scene, tick);
    let mut extra_sample = [[0.0f32; 3]; MAX_WIND_SAMPLES];
    if forces.is_empty() {
        return (input, Vec::new(), extra_sample);
    }
    let axes = world_to_object_axes(gt);
    let inv_half_rho = 1.0 / (0.5 * AIR_DENSITY_KG_M3);
    let mut blast_points = Vec::new();
    let mut sample_pressure = [[0.0f32; 3]; MAX_WIND_SAMPLES];
    let mut any_blast = false;

    for s in 0..sp.samples.min(MAX_WIND_SAMPLES) {
        let p_world = gt.0.transform_point3(sp.sample_points[s].into()).to_array();
        let ext = forces.sample(p_world);
        if ext.velocity != [0.0; 3] {
            let v_vec = Vec3::from(ext.velocity);
            let local = [axes[0].dot(v_vec), axes[1].dot(v_vec), axes[2].dot(v_vec)];
            if local.iter().all(|c| c.is_finite()) {
                input.wind[s][0] += local[0];
                input.wind[s][1] += local[1];
                input.wind[s][2] += local[2];
            }
        }
        if ext.blast_pressure_pa != [0.0; 3] {
            let p_vec = Vec3::from(ext.blast_pressure_pa);
            let p_loc = [axes[0].dot(p_vec), axes[1].dot(p_vec), axes[2].dot(p_vec)];
            if p_loc.iter().all(|c| c.is_finite()) {
                sample_pressure[s] = p_loc;
                let cd_area = sp.sample_drag[s] * inv_half_rho;
                extra_sample[s] = [p_loc[0] * cd_area, p_loc[1] * cd_area, p_loc[2] * cd_area];
                any_blast = true;
            }
        }
    }

    if any_blast {
        for b in 0..sp.bones {
            let drag = sp.bone_drag[b];
            let s = usize::from(sp.bone_sample[b]);
            if drag <= 0.0 || s >= sp.samples {
                continue;
            }
            let p_loc = sample_pressure[s];
            if p_loc == [0.0; 3] {
                continue;
            }
            let cd_area = drag * inv_half_rho;
            blast_points.push(PointForce {
                plant: 0,
                bone: b as u16,
                force: [p_loc[0] * cd_area, p_loc[1] * cd_area, p_loc[2] * cd_area],
            });
        }
    }
    (input, blast_points, extra_sample)
}

/// T0's field statistics from a plant's sampled wind (the mean at each sample point; the profile
/// is already in the samples).
fn t0_statistics(sp: &SpeciesTable, input: &PlantInput) -> T0Statistics {
    let mut stats = T0Statistics {
        turbulence_intensity: input.wind[0][3],
        ..T0Statistics::default()
    };
    for s in 0..sp.samples.min(MAX_WIND_SAMPLES) {
        stats.sample_mean[s] = [input.wind[s][0], input.wind[s][1], input.wind[s][2]];
        stats.sample_profile[s] = 1.0;
    }
    stats
}

/// T0's modes for `stats`, at most `limit` of them (the `t0_modes` setting, spec 141 § 4.3).
fn t0_modes_limited(sp: &SpeciesTable, stats: &T0Statistics, limit: usize) -> Vec<T0Mode> {
    let mut modes = t0_modes(sp, stats);
    modes.truncate(limit);
    modes
}

/// The T0 events a plant evaluates: its region's ring (contact impulses, gust fronts) and its own
/// hand-off.
fn t0_events(ring: &[T0Event], handoff: Option<&T0Event>) -> Vec<T0Event> {
    let mut events = ring.to_vec();
    events.extend(handoff.copied());
    events
}

/// T0's modal coordinates at `t_s` (the plant's hand-off included), as many as T0 has modes.
fn t0_q(
    sp: &SpeciesTable,
    modes: &[T0Mode],
    stats: &T0Statistics,
    root: [f32; 3],
    (handoff, ring): (Option<&T0Event>, &[T0Event]),
    t_s: f64,
    hz: f32,
) -> Vec<f32> {
    let events = t0_events(ring, handoff);
    t0_modal(sp, modes, stats, root, &events, t_s, hz)
        .iter()
        .take(modes.len())
        .map(|v| *v as f32)
        .collect()
}

/// T0's position and velocity per mode at `t_s` (the velocity by a central difference; one-sided
/// when the hand-off started less than the step before `t_s`, whose free response is 0 earlier).
fn t0_state(
    sp: &SpeciesTable,
    modes: &[T0Mode],
    stats: &T0Statistics,
    root: [f32; 3],
    (handoff, ring): (Option<&T0Event>, &[T0Event]),
    t_s: f64,
    hz: f32,
) -> (Vec<f32>, Vec<f32>) {
    let h = 1e-3;
    let fresh = matches!(handoff, Some(T0Event::Handoff { tick, .. })
        if t_s - *tick as f64 / f64::from(hz.max(1.0)) < h);
    let back = if fresh { 0.0 } else { h };
    let q = t0_q(sp, modes, stats, root, (handoff, ring), t_s, hz);
    let qa = t0_modal(sp, modes, stats, root, &t0_events(ring, handoff), t_s - back, hz);
    let qb = t0_modal(sp, modes, stats, root, &t0_events(ring, handoff), t_s + h, hz);
    let qd = qa
        .iter()
        .zip(&qb)
        .take(modes.len())
        .map(|(a, b)| ((b - a) / (h + back)) as f32)
        .collect();
    (q, qd)
}

/// T0's bones at the previous and the current tick (`times`, seconds), applying any permanent
/// root lean and per-bone plastic bend.
fn t0_pair(
    sp: &SpeciesTable,
    modes: &[T0Mode],
    stats: &T0Statistics,
    root: [f32; 3],
    (handoff, ring): (Option<&T0Event>, &[T0Event]),
    (times, hz): ([f64; 2], f32),
    (root_frame, plastic): (&RootFrame, &[[f32; 2]]),
) -> (Vec<BoneXform>, Vec<BoneXform>) {
    // The static residual `R·F` of the mean-wind loads (spec 141 § 3.3): the modes T0 draws
    // leave it out, the cooked residual carries it.
    let forces = t0_mean_forces(sp, stats);
    let at = |time: f64| {
        let q = t0_q(sp, modes, stats, root, (handoff, ring), time, hz);
        bone_transforms_with_plastic(sp, &q, &forces[..sp.samples], root_frame, plastic)
    };
    (at(times[0]), at(times[1]))
}

/// A T1 plant's bones at its two kept ticks, applying permanent root lean and per-bone plastic.
fn t1_pair(
    sp: &SpeciesTable,
    bank: &ModalBank,
    prev_root: &RootFrame,
    cur_root: &RootFrame,
    prev_plastic: &[[f32; 2]],
    cur_plastic: &[[f32; 2]],
) -> (Vec<BoneXform>, Vec<BoneXform>) {
    (
        bone_transforms_with_plastic(
            sp,
            &bank.q(0, true),
            &bank.forces(0, true),
            prev_root,
            prev_plastic,
        ),
        bone_transforms_with_plastic(
            sp,
            &bank.q(0, false),
            &bank.forces(0, false),
            cur_root,
            cur_plastic,
        ),
    )
}

/// World down (−Y) in a plant's object axes (gravity loads on a tilted plant).
fn object_down(gt: &GlobalTransform) -> [f64; 3] {
    let d = gt.0.matrix3.inverse() * regia_core::math::Vec3::NEG_Y;
    let d = d.normalize_or_zero();
    if d == regia_core::math::Vec3::ZERO {
        [0.0, -1.0, 0.0]
    } else {
        [f64::from(d.x), f64::from(d.y), f64::from(d.z)]
    }
}

/// A broken subtree's velocity (object axes, m/s) at its center of mass from the plant's modal
/// velocities (the weathered table's coordinates renormalized back to the cooked shapes).
fn subtree_velocity(
    model: &PlantDynamics,
    sp: &SpeciesTable,
    bank: &ModalBank,
    scales: &[f64],
    debris: &BreakDebris,
) -> [f32; 3] {
    let c = debris.centroid.map(f64::from);
    let mut v = [0.0f64; 3];
    for k in 0..sp.modes {
        let qd = f64::from(bank.mode_state(0, k, false)[1]);
        let scale = scales.get(k).copied().unwrap_or(1.0);
        let shape = mode_point_shape(model, k, usize::from(debris.bone), c);
        for a in 0..3 {
            v[a] += shape[a] * qd * scale;
        }
    }
    v.map(|x| if x.is_finite() { x as f32 } else { 0.0 })
}

/// Read-only environment shared across a plant's T1 fixed ticks in one frame.
struct T1StepEnv<'a> {
    entity: Entity,
    model: &'a PlantDynamics,
    base: &'a SpeciesTable,
    sp: &'a SpeciesTable,
    load: Option<&'a WeatherLoad>,
    gt: &'a GlobalTransform,
    field: Option<&'a WindField>,
    scene: Option<&'a SceneWind>,
    force_frames: &'a [(u64, PreparedForceFrame)],
    override_cfg: Option<FoliageBlowdownOverride>,
    tick: u64,
    ticks: u32,
    dt: f32,
    seed: u64,
    authoritative: bool,
}

/// Output counters and event queue updated by [`t1_weather_tick`].
struct T1WeatherOut<'a> {
    snow_sheds: &'a mut u64,
    break_count: &'a mut u64,
    events: &'a mut Vec<FoliageWeatherEvent>,
    bend_threshold: Option<f32>,
    bend_samples: &'a mut Vec<FoliageBendSample>,
    fracture_records: &'a mut Vec<FoliageFractureRecord>,
}

/// The static weather load of a plant's remaining snow on its attached bones, along `down`.
fn t1_static_load(
    env: &T1StepEnv<'_>,
    snow: Option<&PlantSnow>,
    breaks: Option<&PlantBreaks>,
    scales: &[f64],
) -> StaticLoad {
    env.load.map_or_else(StaticLoad::default, |l| {
        let fraction = snow.map_or(&[][..], |s| &s.fraction[..]);
        let hidden = breaks.map_or(&[][..], |b| &b.hidden[..]);
        l.static_load_masked(env.model, fraction, hidden, object_down(env.gt))
            .renormalized(scales)
    })
}

/// Sets up a T1 plant's snow (a full load on a first snowfall, none on detached bones) and its
/// static weather load before its first tick of the frame.
fn t1_weather_prepare(run: &mut PlantRun, env: &T1StepEnv<'_>) {
    if let Some(load) = env.load
        && load.snow_kg.iter().any(|m| *m > 0.0)
        && run.snow.is_none()
    {
        let mut snow = PlantSnow::full(env.model);
        if let Some(breaks) = run.breaks.as_ref() {
            snow.clear_hidden(&breaks.hidden);
        }
        run.snow = Some(snow);
    }
    let load = t1_static_load(env, run.snow.as_ref(), run.breaks.as_ref(), &run.weather_scale);
    run.bank.set_static_load(0, load);
}

/// Snow shedding, blowdown plastic yielding/felling, and (on authoritative processes) storm /
/// blast fractures after T1 tick `at`, with the drag table and static load updated before the next
/// tick (spec 141 § 10.2-10.3, § 13; ADR-15928). Running it per tick keeps sheds, yielding, and
/// breaks independent of how ticks group into render frames.
fn t1_weather_tick(
    run: &mut PlantRun,
    env: &T1StepEnv<'_>,
    out: &mut T1WeatherOut<'_>,
    at: u64,
    extra_sample_forces: &[[f32; 3]; MAX_WIND_SAMPLES],
    has_external_forces: bool,
) {
    let (model, sp, load) = (env.model, env.sp, env.load);
    let plant_sp = run.bank.species().first().cloned().unwrap_or_else(|| sp.clone());
    let (q, forces) = (run.bank.q(0, false), run.bank.forces(0, false));
    let mut total_forces = forces;
    for s in 0..plant_sp.samples.min(MAX_WIND_SAMPLES) {
        total_forces[s] = [
            forces[s][0] + extra_sample_forces[s][0],
            forces[s][1] + extra_sample_forces[s][1],
            forces[s][2] + extra_sample_forces[s][2],
        ];
    }
    let raw_angles: Vec<[f32; 2]> = (0..plant_sp.bones)
        .map(|b| raw_angle_vec(&plant_sp, b, &q, &total_forces))
        .collect();
    let mut load_dirty = false;
    if let (Some(snow), Some(load)) = (run.snow.as_mut(), load) {
        let hidden = run.breaks.as_ref().map_or(&[][..], |b| &b.hidden[..]);
        let sheds = snow.shed_masked(model, &plant_sp, load, &q, &forces, hidden);
        if !sheds.is_empty() {
            load_dirty = true;
            for shed in sheds {
                *out.snow_sheds += 1;
                let p = env.gt.0.transform_point3(shed.position.into()).to_array();
                out.events.push(FoliageWeatherEvent::SnowShed {
                    entity: env.entity,
                    tick: at,
                    bone: shed.bone,
                    position: p,
                    mass_kg: shed.mass_kg,
                });
            }
        }
    }
    let stem_flaw = flaw_factor(env.seed, run.key);
    let root_flaw = root_flaw_factor(env.seed, run.key);
    if model.params.breakable && env.authoritative {
        let breaks = run
            .breaks
            .get_or_insert_with(|| PlantBreaks::new(model, stem_flaw));
        let strength_scale = env.override_cfg.map_or(1.0, |o| o.stem_strength_scale);
        let broke = if has_external_forces || (strength_scale - 1.0).abs() > 1.0e-5 {
            let mags: Vec<f32> = raw_angles.iter().map(|a| a[0].hypot(a[1])).collect();
            breaks.check_with_angles(model, &mags, strength_scale, at)
        } else {
            breaks.check(model, &plant_sp, &q, &forces, at)
        };
        if let Some(debris) = broke {
            *out.break_count += 1;
            if let Some(snow) = run.snow.as_mut() {
                snow.clear_hidden(&breaks.hidden);
            }
            sync_blowdown_fracture(&mut run.blowdown, model, breaks, &debris);
            load_dirty = true;
            let (_, rotation, translation) = env.gt.0.to_scale_rotation_translation();
            let v_obj = subtree_velocity(model, &plant_sp, &run.bank, &run.weather_scale, &debris);
            let velocity = env.gt.0.transform_vector3(v_obj.into()).to_array();
            let bone_idx = usize::from(debris.bone);
            let bone_info = model.bones.get(bone_idx);
            let root_radius = model.bones.first().map_or(0.05, |b| b.radius_m);
            let is_trunk = bone_info.is_none_or(|b| {
                b.parent == super::NO_PARENT || (b.depth <= 1 && b.radius_m >= 0.55 * root_radius)
            });
            let local_pivot = bone_info.map_or(debris.centroid, |b| b.pivot);
            let world_pos = env.gt.0.transform_point3(Vec3::from(local_pivot)).to_array();
            let size_m = bone_info.map_or(0.1, |b| (2.0 * b.radius_m).max(0.01));
            // Estimate outward push direction from combined sample forces or velocity.
            let mut fsum = [0.0f32; 3];
            for f in total_forces.iter().take(plant_sp.samples) {
                fsum[0] += f[0];
                fsum[1] += f[1];
                fsum[2] += f[2];
            }
            let dir_w = env.gt.0.transform_vector3(Vec3::from(fsum));
            let direction = if dir_w.length_squared() > 1.0e-8 {
                dir_w.normalize().to_array()
            } else if Vec3::from(velocity).length_squared() > 1.0e-8 {
                Vec3::from(velocity).normalize().to_array()
            } else {
                [0.0, 1.0, 0.0]
            };
            // The broken subtree no longer catches wind or adds weather mass on the next tick.
            retune_plant_bank(run, model, env.base, sp, load);
            out.fracture_records.push(FoliageFractureRecord {
                entity: Some(env.entity),
                forest_instance: None,
                instance_key: run.key,
                bone: debris.bone,
                is_trunk,
                position: world_pos,
                size_m,
                mass_kg: debris.mass_kg,
                species: model.preset.clone(),
                direction,
                velocity,
                overload: debris.overload,
                tick: at,
                seed: run.key ^ at.wrapping_mul(0x9e37_79b9) ^ u64::from(debris.bone),
            });
            out.events.push(FoliageWeatherEvent::Break {
                entity: env.entity,
                debris,
                translation: translation.to_array(),
                rotation: rotation.to_array(),
                velocity,
            });
        }
    }
    let hidden = run.breaks.as_ref().map_or(&[][..], |b| &b.hidden[..]);
    if has_external_forces || run.blowdown.is_damaged() || env.override_cfg.is_some() {
        apply_skeletal_blowdown_tick(
            &mut run.blowdown,
            &SkeletalBlowdownStep {
                model,
                raw_angles: &raw_angles,
                sample_forces: &total_forces[..plant_sp.samples],
                hidden,
                stem_flaw,
                root_flaw,
                override_cfg: env.override_cfg,
                dt: env.dt,
            },
        );
    } else {
        // Track elastic bend readback even under ambient wind without altering intact pose.
        let mut max_angle = 0.0f32;
        for (b, a) in raw_angles.iter().enumerate() {
            if hidden.get(b).copied().unwrap_or(false) {
                continue;
            }
            max_angle = max_angle.max(a[0].hypot(a[1]));
        }
        let max_lean = blowdown_params(&model.preset).max_lean_rad;
        run.blowdown.current_bend_rad = (run.blowdown.lean_angle_rad() + max_angle).min(max_lean);
    }
    if load_dirty {
        let load = t1_static_load(env, run.snow.as_ref(), run.breaks.as_ref(), &run.weather_scale);
        run.bank.set_static_load(0, load);
    }
    if let Some(min_bend) = out.bend_threshold
        && out.bend_samples.len() < MAX_PENDING_BEND_SAMPLES
    {
        let hidden = run.breaks.as_ref().map_or(&[][..], |b| &b.hidden[..]);
        let q_prev = run.bank.q(0, true);
        let f_prev = run.bank.forces(0, true);
        let inv_dt = 1.0 / plant_sp.dt.max(1.0e-6);
        for (b, bone) in model.bones.iter().enumerate() {
            if hidden.get(b).copied().unwrap_or(false) {
                continue;
            }
            let angle = displayed_angle(&plant_sp, b, &q, &forces);
            if angle >= min_bend {
                let prev_angle = displayed_angle(&plant_sp, b, &q_prev, &f_prev);
                let position = env.gt.0.transform_point3(bone.pivot.into()).to_array();
                out.bend_samples.push(FoliageBendSample {
                    entity: env.entity,
                    tick: at,
                    bone: b as u16,
                    position,
                    bend_rad: angle,
                    bend_rate_rad_s: (angle - prev_angle).abs() * inv_dt,
                    stress_ratio: stress_ratio(model, b, angle),
                    radius_m: bone.radius_m,
                });
                if out.bend_samples.len() >= MAX_PENDING_BEND_SAMPLES {
                    break;
                }
            }
        }
    }
}

/// Integrates `env.ticks` elapsed fixed ticks one by one without contacts, with
/// [`t1_weather_tick`] after each (spec 141 § 4.1, § 10.2-10.3, § 13); returns the last tick's
/// input (none when no tick elapsed).
fn step_t1_ticks(run: &mut PlantRun, env: &T1StepEnv<'_>, out: &mut T1WeatherOut<'_>) -> Option<PlantInput> {
    t1_weather_prepare(run, env);
    let mut last = None;
    for k in 0..env.ticks {
        if k + 1 == env.ticks {
            run.prev_root_tilt = run.blowdown.root_tilt_quat();
            run.prev_bone_plastic.clone_from(&run.blowdown.bone_plastic);
        }
        let at = env.tick + 1 - u64::from(env.ticks - k);
        let empty = PreparedForceFrame::default();
        let forces = env.force_frames.get(k as usize).map_or(&empty, |(_, f)| f);
        let plant_sp = run.bank.species().first().unwrap_or(env.sp);
        let (input, blast_points, extra_sample) =
            plant_input_with_forces(plant_sp, env.gt, env.field, env.scene, forces, at);
        run.bank.step(&[input], &blast_points);
        last = Some(input);
        t1_weather_tick(run, env, out, at, &extra_sample, !forces.is_empty());
    }
    last
}

/// The field statistics the plant saw on `tick` if its last frame sampled them there, else
/// `fallback` (this frame's).
fn stats_on(run: &PlantRun, tick: u64, fallback: T0Statistics) -> T0Statistics {
    run.last_stats
        .filter(|(at, _)| *at == tick)
        .map_or(fallback, |(_, s)| s)
}

/// One pose's palette.
fn pose_palette(sp: &SpeciesTable, bones: &[BoneXform]) -> Vec<JointMatrix> {
    interpolated_palette(sp, bones, bones, 1.0)
}

/// `(a − b)·scale`, matrix by matrix (missing entries count as 0).
fn palette_diff(a: &[JointMatrix], b: &[JointMatrix], scale: f32) -> Vec<JointMatrix> {
    let zero = JointMatrix { m: [[0.0; 4]; 3] };
    a.iter()
        .zip(b.iter().chain(std::iter::repeat(&zero)))
        .map(|(a, b)| {
            let mut m = *a;
            for (row, (ra, rb)) in m.m.iter_mut().zip(a.m.iter().zip(&b.m)) {
                for (o, (x, y)) in row.iter_mut().zip(ra.iter().zip(rb)) {
                    *o = (x - y) * scale;
                }
            }
            m
        })
        .collect()
}

/// A hand-off `age_s` old has rung down (`e^(−ζω t)` under 1e-5 for every T0 mode).
fn handoff_spent(sp: &SpeciesTable, modes: &[T0Mode], age_s: f64) -> bool {
    let slowest = (0..modes.len().min(sp.modes))
        .map(|k| f64::from(sp.zeta[k]) * f64::from(sp.omega[k]))
        .fold(f64::INFINITY, f64::min);
    slowest.is_finite() && slowest > 0.0 && age_s * slowest > 11.5
}

/// `palette` with a tier fade's remaining offset added: `Δp·(1 − smoothstep(s)) + Δv·T·φ(s)`,
/// `s` the share of `fade_s` (`T`) since the change and `φ(s) = s − 1.5 s² + 0.5 s⁴`.
fn apply_fade(palette: &[JointMatrix], fade: Option<&TierFade>, now_s: f64, fade_s: f64) -> Vec<JointMatrix> {
    let Some(fade) = fade else {
        return palette.to_vec();
    };
    let tau = (now_s - fade.start_s).max(0.0);
    let s = if fade_s > 0.0 {
        (tau / fade_s).clamp(0.0, 1.0)
    } else {
        1.0
    };
    let wp = 1.0 - s * s * (3.0 - 2.0 * s);
    let phi = s - 1.5 * s * s + 0.5 * s * s * s * s;
    let (wp, wv) = (wp as f32, (fade_s.max(0.0) * phi) as f32);
    let zero = JointMatrix { m: [[0.0; 4]; 3] };
    palette
        .iter()
        .zip(fade.offset.iter().chain(std::iter::repeat(&zero)))
        .zip(fade.rate.iter().chain(std::iter::repeat(&zero)))
        .map(|((p, o), r)| {
            let mut m = *p;
            for (row, (orow, rrow)) in m.m.iter_mut().zip(o.m.iter().zip(&r.m)) {
                for (x, (d, v)) in row.iter_mut().zip(orow.iter().zip(rrow)) {
                    *x += d * wp + v * wv;
                }
            }
            m
        })
        .collect()
}

/// A pusher's capsules and velocity in a plant's object space, `back_s` seconds before the
/// current tick.
fn local_pusher(
    index: usize,
    p: &FoliagePusher,
    to_object: &Affine3A,
    scale: f32,
    back_s: f32,
) -> LocalPusher {
    let back = p.velocity * back_s;
    let capsules = p
        .capsules
        .iter()
        .map(|c| {
            PusherCapsule::new(
                to_object.transform_point3(c.a - back),
                to_object.transform_point3(c.b - back),
                c.radius / scale,
            )
        })
        .collect();
    let v = to_object.transform_vector3(p.velocity);
    LocalPusher {
        index,
        capsules,
        velocity: if v.is_finite() { v.to_array() } else { [0.0; 3] },
        drive: p.drive,
        mass_kg: p.mass_kg,
        kinetic_j: p.kinetic_energy_j(),
        strength: if p.strength.is_finite() { p.strength } else { 1.0 },
    }
}

/// A plant's contacts this frame: the kept pushers near it, mapped into its object space, and the
/// deepest rest-pose contact of each (the CPU mirror, spec 141 § 6.2).
struct PlantContacts {
    pushers: Vec<(usize, LocalPusher, Option<BoneContact>)>,
}

/// The frame's foliage dynamics (spec 141 § 2, § 6, § 10): pushers and contacts, the weather,
/// tiers with their fades, the T1 and T2 ticks, T0 with its events, and the palettes.
// A system's parameters are its data access (ADR-10994 item 11, as the other render systems).
#[allow(clippy::too_many_arguments)]
pub fn update_foliage_dynamics(
    mut commands: Commands,
    mut runtime: ResMut<FoliageDynamicsRuntime>,
    mut clock: ResMut<FoliageClock>,
    mut state: ResMut<FoliageDynamicsState>,
    mut offered: ResMut<FoliagePushers>,
    mut synthetic: ResMut<FoliageSyntheticPushers>,
    // Paired to stay within a system's 16 parameters.
    (mut contact_state, probe): (ResMut<FoliageContactState>, Option<ResMut<FoliagePassProbe>>),
    field: Option<Res<WindField>>,
    scene: Option<Res<SceneWind>>,
    surface: Option<Res<SurfaceWeather>>,
    fixed: Option<Res<regia_app::FixedTime>>,
    clock_sync: Option<Res<FoliageClockSync>>,
    plants: Query<(
        Entity,
        &FoliageDynamics,
        &FoliagePlantModel,
        &GlobalTransform,
        Option<&MeshRenderer>,
    )>,
    cameras: Query<(Entity, &Camera, &GlobalTransform)>,
    mut skins: Query<(&mut SkinJoints, Option<&mut FoliageShadowTrack>), With<FoliageOwnedSkin>>,
    orphans: Query<Entity, (With<FoliageOwnedSkin>, Without<FoliageDynamics>)>,
) {
    let _span = tracing::info_span!("foliage_dynamics::update", plants = plants.iter().len()).entered();
    let started = std::time::Instant::now();
    for e in &orphans {
        commands
            .entity(e)
            .remove::<(SkinJoints, FoliageOwnedSkin, FoliageShadowTrack)>();
    }
    if clock.auto_advance || (fixed.is_none() && clock_sync.is_none()) {
        clock.tick += 1;
        clock.fraction = 1.0;
    }
    let hz = if clock.hz.is_finite() && clock.hz > 0.0 {
        clock.hz
    } else {
        60.0
    };
    let dt = 1.0 / hz;
    let rt = &mut *runtime;
    // Rain weight and snow load (spec 141 § 10): the weather re-tunes the species tables.
    if let Some(field) = field.as_deref() {
        rt.seed = field.seed;
    }
    rt.set_weather(surface.as_deref().map_or(PlantWeather::DRY, |w| PlantWeather {
        wetness: w.wetness,
        snow_depth_m: w.snow_depth_m,
    }));
    if clock_sync.as_deref().is_some_and(|s| s.fixed_owned) {
        rt.clock.seed_if_unset(0);
    }
    let ticks = rt.clock.advance(clock.tick);
    rt.last_frame_ticks = ticks;
    rt.last_frame_hz = hz;
    rt.last_frame_tick = clock.tick;
    let force_frames: Vec<(u64, PreparedForceFrame)> = (0..ticks)
        .map(|k| {
            let tick = clock.tick + 1 - u64::from(ticks - k);
            (tick, rt.active_forces.prepare(tick, hz))
        })
        .collect();
    let cur_force_frame = if let Some((_, last)) = force_frames.last() {
        last.clone()
    } else {
        rt.active_forces.prepare(clock.tick, hz)
    };
    let budget = state.budget();
    let t0_limit = (state.config.t0_modes as usize).min(T0_MAX_MODES);
    // A tier with no T1 modes still keeps a bank as wide as T0 for the promotion seed.
    let t1_modes = if budget.t1_modes == 0 {
        t0_limit.max(1)
    } else {
        budget.t1_modes as usize
    };
    let eye = cameras
        .iter()
        .min_by_key(|(entity, camera, _)| (camera.order, entity.index_u32()))
        .map(|(_, _, gt)| gt.translation())
        .unwrap_or_default();
    // Register species and plants; drop plants that left.
    let alive: BTreeSet<Entity> = plants.iter().map(|(e, ..)| e).collect();
    rt.plants.retain(|e, _| alive.contains(e));
    // The frame's pushers (spec 141 § 6.1, § 6.8): every source's offer plus the synthetic ones;
    // slow bodies count only near a plant; ranked players first under the tier's budget.
    let mut all: Vec<FoliagePusher> = std::mem::take(&mut offered.pushers);
    all.extend(synthetic.active.iter().map(|s| s.pusher.clone()));
    let roots: Vec<(Vec3, f32)> = plants
        .iter()
        .map(|(_, _, m, gt, _)| {
            let c = m.0.cylinder;
            let base = gt.0.transform_point3(Vec3::from(c.base));
            (base, c.radius + c.height)
        })
        .collect();
    all.retain(|p| {
        if p.capsules.is_empty() || !p.mass_kg.is_finite() {
            return false;
        }
        if p.velocity.length() > PUSHER_MIN_SPEED_M_PER_S {
            return true;
        }
        let (c, r) = p.swept_bounds(dt);
        roots
            .iter()
            .any(|(base, reach)| c.distance(*base) < r + reach + PUSHER_REST_RANGE_M)
    });
    let ranked = rank_pushers(&all, eye, budget.pushers);
    let kept: Vec<usize> = ranked.kept.clone();
    // Each kept pusher's swept bounds once per frame, binned in a grid, so each plant tests only
    // the pushers around it (testing every one is 131,072 tests a tick on the Deck row and 2
    // million on the desktop row); the same set and order as testing every kept pusher.
    let kept_bounds: Vec<(Vec3, f32)> = kept.iter().map(|&pi| all[pi].swept_bounds(dt)).collect();
    let cull = PusherCull::new(&kept_bounds);
    let mut near_kept: Vec<u32> = Vec::new();
    let mut candidates = Vec::new();
    let mut entities = Vec::new();
    let mut plant_contacts: Vec<PlantContacts> = Vec::new();
    for (e, dynamics, model, gt, mesh_renderer) in &plants {
        // Keep the full T1 mode count on the demotion frame so the old-tier palette and handoff
        // are evaluated before shrinking the bank to T0's mode limit.
        let plant_modes = if dynamics.t0_only && !rt.plants.get(&e).is_some_and(|r| r.t1) {
            t0_limit.max(1)
        } else {
            t1_modes
        };
        let species = rt.species_for(&model.0, dt, plant_modes);
        if let Some(run) = rt.plants.get_mut(&e)
            && run.species != species
        {
            if Arc::ptr_eq(&rt.species[run.species].0, &model.0) {
                // Same model, new tick length or mode budget: a bank on the new table that
                // keeps each mode's position and velocity.
                let sp = &rt.species[species].1;
                let (bank_table, weather_scale) = plant_table_for(
                    &model.0,
                    &rt.base[species],
                    sp,
                    rt.loads[species].as_ref(),
                    run.breaks.as_ref(),
                );
                let mut bank = ModalBank::new(vec![bank_table], vec![0]);
                let state: Vec<[f32; 2]> = (0..run.bank.stride_modes())
                    .map(|k| run.bank.mode_state(0, k, false))
                    .collect();
                let q: Vec<f32> = state.iter().map(|s| s[0]).collect();
                let qd: Vec<f32> = state.iter().map(|s| s[1]).collect();
                bank.set_plant_state(0, &q, &qd);
                run.bank = bank;
                run.species = species;
                run.weather_scale = weather_scale;
            } else {
                // A replaced model: bones, modes, snow and breaks all belong to the old one.
                rt.plants.remove(&e);
            }
        }
        let bounds_info = mesh_renderer.map(|mr| rt.mesh_bounds_for(&model.0, &mr.mesh));
        let sp = &rt.species[species].1;
        let base_sp = &rt.base[species];
        let load_sp = rt.loads[species].as_ref();
        let key = plant_key(gt.translation().to_array());
        let cached_hidden = rt.replicated_hidden.get(&key);
        let saved_blowdown = if !rt.plants.contains_key(&e) {
            rt.pending_blowdown.remove(&e)
        } else {
            None
        };
        let seed = rt.seed;
        let table = &rt.contact_tables[species];
        let run = rt.plants.entry(e).or_insert_with(|| {
            // A plant registered after the server replicated its breaks or loaded from a saved
            // aftermath starts with those bones hidden.
            let has_saved_breaks = saved_blowdown
                .as_ref()
                .is_some_and(|b| !b.fractured_bones.is_empty());
            let breaks = if cached_hidden.is_some() || has_saved_breaks {
                let mut pb = PlantBreaks::new(&model.0, flaw_factor(seed, key));
                if let Some(hidden) = cached_hidden {
                    for &b in hidden {
                        if let Some(slot) = pb.hidden.get_mut(usize::from(b)) {
                            *slot = true;
                        }
                    }
                }
                if let Some(saved) = saved_blowdown.as_ref() {
                    for &b in &saved.fractured_bones {
                        if let Some(slot) = pb.hidden.get_mut(usize::from(b)) {
                            *slot = true;
                        }
                    }
                }
                Some(pb)
            } else {
                None
            };
            let blowdown = saved_blowdown.unwrap_or_default();
            let prev_root_tilt = blowdown.root_tilt_quat();
            let prev_bone_plastic = blowdown.bone_plastic.clone();
            let (bank_table, weather_scale) =
                plant_table_for(&model.0, base_sp, sp, load_sp, breaks.as_ref());
            PlantRun {
                species,
                bank: ModalBank::new(vec![bank_table], vec![0]),
                t1: false,
                handoff: None,
                fade: None,
                shown: false,
                last_s: None,
                last_stats: None,
                snow: None,
                breaks,
                key,
                t2: T2State::new(sp.bones),
                t2_slot: false,
                prev_extra: Vec::new(),
                weather_scale,
                blowdown,
                prev_root_tilt,
                prev_bone_plastic,
            }
        });
        let root = gt.translation();
        let distance = root.distance(eye);
        let radius = scaled_cylinder_radius(&model.0.cylinder, gt);
        // The kept pushers near this plant, in its object space.
        let scale = gt.0.matrix3.determinant().abs().cbrt().max(1e-6);
        let cyl = model.0.cylinder;
        let base_w = gt.0.transform_point3(Vec3::from(cyl.base));
        let reach_w = (cyl.radius + cyl.height + table.max_capsule_radius) * scale;
        let mut near = PlantContacts { pushers: Vec::new() };
        cull.near(base_w, reach_w, &mut near_kept);
        // Only plants with a pusher in reach need the inverse.
        let to_object = if near_kept.is_empty() {
            Affine3A::IDENTITY
        } else {
            gt.0.inverse()
        };
        for &k in &near_kept {
            let pi = kept[k as usize];
            let p = &all[pi];
            let local = local_pusher(pi, p, &to_object, scale, 0.0);
            // The T0 motion envelope: a tenth of the plant's height.
            let hit = rest_contact(sp, table, &local.capsules, 0.1 * cyl.height);
            near.pushers.push((pi, local, hit));
        }
        let contact = near.pushers.iter().any(|(_, _, h)| h.is_some()) || run.t2.is_active();
        candidates.push(TierCandidate {
            key: e.to_bits(),
            species: species as u32,
            bones: sp.bones as u32,
            contact,
            priority: dynamics.priority,
            screen_size: radius / distance.max(1e-3),
            distance_m: distance,
            t0_only: dynamics.t0_only,
        });
        entities.push((e, *gt, bounds_info));
        plant_contacts.push(near);
    }
    let assignment = assign_tiers(&candidates, &budget, state.config.t1_distance_m, &rt.t1_keys);
    state.record_assignment(&assignment);
    state.counts.dropped_ticks = rt.clock.dropped_ticks;
    rt.t1_keys = assignment.t1.iter().map(|&i| candidates[i].key).collect();
    let in_t1: BTreeSet<usize> = assignment.t1.iter().copied().collect();
    // T2 slots (spec 141 § 6.8): contacted T1 plants ranked by their best pusher's rank, then
    // distance; the rest take the T1 modal contact force.
    let mut t2_wanted: Vec<usize> = assignment
        .t1
        .iter()
        .copied()
        .filter(|&i| candidates[i].contact)
        .collect();
    let best_rank = |i: usize| {
        plant_contacts[i]
            .pushers
            .iter()
            .filter(|(_, _, h)| h.is_some())
            .map(|(pi, ..)| all[*pi].rank)
            .min()
            .unwrap_or(super::contact::PusherRank::Body)
    };
    t2_wanted.sort_by(|&a, &b| {
        best_rank(a)
            .cmp(&best_rank(b))
            .then(candidates[a].distance_m.total_cmp(&candidates[b].distance_m))
            .then(candidates[a].key.cmp(&candidates[b].key))
    });
    t2_wanted.truncate(budget.t2_plants as usize);
    let in_t2: BTreeSet<usize> = t2_wanted.iter().copied().collect();
    let mut records: Vec<FoliageContactRecord> = Vec::new();
    let mut cpu_records: Vec<FoliageContactRecord> = Vec::new();
    let mut reactions: BTreeMap<u64, PusherReaction> = BTreeMap::new();
    let mut debug: Vec<T2Debug> = Vec::new();
    let mut pairs = 0u32;
    let mut dropped_pairs = 0u32;
    let mut pass_through = 0u32;
    let mut t0_pairs_now: BTreeSet<(u64, u64)> = BTreeSet::new();
    // Tick times are `tick / hz` in f64, exactly as T0 times its events (`t0_modal`): a hand-off
    // stamped with the previous tick is then at age 0 on `prev_t`, not 1e-9 s before it (where
    // its free response is still 0). `t − f64::from(dt)` with the f32 `dt` misses by that much.
    let t = clock.tick as f64 / f64::from(hz);
    let prev_t = (clock.tick as f64 - 1.0) / f64::from(hz);
    // The frame's time, between the previous tick and the current one.
    let frac = clock.fraction.clamp(0.0, 1.0);
    let now_s = t - (t - prev_t) * f64::from(1.0 - frac);
    let fade_s = f64::from(rt.tier_fade_s);
    let mut fading = 0u32;
    // The per-pass probe's counts (spec 141 § 15).
    let mut wind_samples = 0u32;
    let mut modal_steps = 0u32;
    let mut palettes = 0u32;
    let mut palettes_changed = 0u32;
    let mut tracks_moving = 0u32;
    for (i, (e, gt, bounds_info)) in entities.iter().enumerate() {
        let Some(run) = rt.plants.get_mut(e) else {
            continue;
        };
        let (model_arc, sp) = (&rt.species[run.species].0, &rt.species[run.species].1);
        let mode_bounds = &rt.mode_bounds[run.species];
        let table = &rt.contact_tables[run.species];
        let near = &plant_contacts[i];
        let pkey = e.to_bits();
        let world = |p: [f32; 3]| gt.0.transform_point3(Vec3::from(p)).to_array();
        let world_v = |v: [f32; 3]| gt.0.transform_vector3(Vec3::from(v)).to_array();
        // The CPU mirror's list (gameplay pushers, rest pose): deterministic, GPU-independent.
        for (pi, _, hit) in &near.pushers {
            if let Some((bone, depth, point)) = hit {
                pairs += 1;
                if !in_t2.contains(&i) {
                    dropped_pairs += 1;
                }
                if all[*pi].gameplay {
                    cpu_records.push(FoliageContactRecord {
                        pusher: all[*pi].key,
                        plant: pkey,
                        bone: *bone,
                        depth_m: *depth,
                        force_n: [0.0; 3],
                        point: world(*point),
                        tier: 0,
                    });
                }
            }
        }
        let root = gt.translation().to_array();
        // The hand-off belongs to the plant, not to the root it had at the demotion, so it
        // follows a plant that moves (T0 matches a hand-off to the plant by its root key).
        if let Some(T0Event::Handoff { plant, root: at, .. }) = run.handoff.as_mut() {
            *plant = plant_key(root);
            *at = root;
        }
        // The T0 events of the plant's region (contact impulses, gust fronts) before this frame's.
        let ring0: Vec<T0Event> = rt.t0_events.events_at(root[0], root[2]).to_vec();
        let to_t1 = in_t1.contains(&i);
        let switching = to_t1 != run.t1;
        // T0 for this frame: the stationary response from this frame's field statistics plus the
        // plant's own hand-off (the gust and impulse rings are not fed to the CPU mirror yet).
        // A T1 plant that stays T1 needs none of it.
        let (stats, t0) = if !to_t1 || !run.t1 {
            let (input, _, _) = plant_input_with_forces(
                sp,
                gt,
                field.as_deref(),
                scene.as_deref(),
                &cur_force_frame,
                clock.tick,
            );
            wind_samples += 1;
            let stats = t0_statistics(sp, &input);
            let t0 = t0_modes_limited(sp, &stats, t0_limit);
            (stats, t0)
        } else {
            (T0Statistics::default(), Vec::new())
        };
        let override_cfg = rt.blowdown_overrides.get(e).copied();
        // What the plant showed under its old tier on this frame (only on a switch, and only if
        // it has drawn before), with any fade still running.
        let mut old_palette = None;
        // On a switch, the new tier's pose one tick earlier (for its velocity).
        let mut new_prev: Option<Vec<BoneXform>> = None;
        let prev_tick = clock.tick.saturating_sub(1);
        // The statistics this frame samples (for the next frame's switch).
        let mut sampled = (!to_t1 || !run.t1).then_some(stats);
        let (prev, cur) = if to_t1 {
            let promoted = !run.t1;
            if promoted {
                if run.shown {
                    let old_root = RootFrame {
                        translation: [0.0; 3],
                        tilt: run.blowdown.root_tilt_quat(),
                    };
                    let (p, c) = t0_pair(
                        sp,
                        &t0,
                        &stats,
                        root,
                        (run.handoff.as_ref(), &ring0),
                        ([prev_t, t], hz),
                        (&old_root, &run.blowdown.bone_plastic),
                    );
                    old_palette = Some(interpolated_palette(sp, &p, &c, clock.fraction));
                }
                // Promotion (spec 141 § 8.4): T1 starts from T0's closed form at the tick before
                // the frame's first integrated tick (the hand-off included, with the statistics
                // T0 drew that tick), position and velocity per mode (the velocity by a central
                // difference), so after the frame's ticks it lands on the clock and the switch is
                // continuous to first order.
                let seed_tick = clock.tick.saturating_sub(u64::from(ticks));
                let seed_t = seed_tick as f64 / f64::from(hz);
                let model = &rt.species[run.species].0;
                let (bank_table, weather_scale) = plant_table_for(
                    model,
                    &rt.base[run.species],
                    sp,
                    rt.loads[run.species].as_ref(),
                    run.breaks.as_ref(),
                );
                run.bank = ModalBank::new(vec![bank_table], vec![0]);
                run.weather_scale = weather_scale;
                let seed_stats = stats_on(run, seed_tick, stats);
                let t0_seed = t0_modes_limited(sp, &seed_stats, t0_limit);
                let (q, qd) = t0_state(
                    sp,
                    &t0_seed,
                    &seed_stats,
                    root,
                    (run.handoff.as_ref(), &ring0),
                    seed_t,
                    hz,
                );
                run.bank.set_plant_state(0, &q, &qd);
                run.handoff = None;
            }
            run.t1 = true;
            let env = T1StepEnv {
                entity: *e,
                model: &rt.species[run.species].0,
                base: &rt.base[run.species],
                sp,
                load: rt.loads[run.species].as_ref(),
                gt,
                field: field.as_deref(),
                scene: scene.as_deref(),
                force_frames: &force_frames,
                override_cfg,
                tick: clock.tick,
                ticks,
                dt,
                seed: rt.seed,
                authoritative: rt.authoritative,
            };
            let mut wout = T1WeatherOut {
                snow_sheds: &mut rt.snow_sheds,
                break_count: &mut rt.break_count,
                events: &mut rt.events,
                bend_threshold: rt.bend_report_threshold,
                bend_samples: &mut rt.bend_samples,
                fracture_records: &mut rt.fracture_records,
            };
            t1_weather_prepare(run, &env);
            // A plant holding a correction counts as contacted, so it keeps its slot while it
            // releases and rings down.
            let t2 = in_t2.contains(&i);
            if run.t2_slot && !t2 {
                // Lost the slot: release what it holds into the modes now.
                t2_tick(
                    sp,
                    table,
                    &mut run.bank,
                    0,
                    &mut run.t2,
                    &[],
                    &RootFrame::IDENTITY,
                );
                run.t2 = T2State::new(sp.bones);
            }
            run.t2_slot = t2;
            let mut last_t2 = None;
            let mut last_input = None;
            let empty_forces = PreparedForceFrame::default();
            for k in 0..ticks {
                if k + 1 == ticks {
                    run.prev_root_tilt = run.blowdown.root_tilt_quat();
                    run.prev_bone_plastic.clone_from(&run.blowdown.bone_plastic);
                }
                let tick = clock.tick + 1 - u64::from(ticks - k);
                let back = (ticks - 1 - k) as f32 * dt;
                let forces_k = force_frames.get(k as usize).map_or(&empty_forces, |(_, f)| f);
                let plant_sp = run.bank.species().first().unwrap_or(sp);
                let (input, blast_points, extra_sample) =
                    plant_input_with_forces(plant_sp, gt, field.as_deref(), scene.as_deref(), forces_k, tick);
                wind_samples += 1;
                modal_steps += 1;
                last_input = Some(input);
                let to_object = gt.0.inverse();
                let scale = gt.0.matrix3.determinant().abs().cbrt().max(1e-6);
                let locals: Vec<LocalPusher> = near
                    .pushers
                    .iter()
                    .map(|(pi, _, _)| local_pusher(*pi, &all[*pi], &to_object, scale, back))
                    .collect();
                if run.t2_slot {
                    run.prev_extra = run.t2.extra();
                    run.bank.step(&[input], &blast_points);
                    last_t2 = Some(t2_tick(
                        sp,
                        table,
                        &mut run.bank,
                        0,
                        &mut run.t2,
                        &locals,
                        &RootFrame::IDENTITY,
                    ));
                } else {
                    let mut points = blast_points;
                    for (li, lp) in locals.iter().enumerate() {
                        if near.pushers[li].2.is_none() {
                            continue;
                        }
                        let (forces, worst) =
                            modal_contact_force(sp, table, &run.bank, 0, lp, &RootFrame::IDENTITY);
                        if k + 1 == ticks
                            && let Some((bone, depth, point)) = worst
                        {
                            let total = forces.iter().fold([0.0f32; 3], |a, f| {
                                [a[0] + f.force[0], a[1] + f.force[1], a[2] + f.force[2]]
                            });
                            let fw = world_v(total);
                            records.push(FoliageContactRecord {
                                pusher: all[lp.index].key,
                                plant: pkey,
                                bone,
                                depth_m: depth,
                                force_n: fw,
                                point: world(point),
                                tier: 1,
                            });
                            let r = reactions.entry(all[lp.index].key).or_insert(PusherReaction {
                                pusher: all[lp.index].key,
                                ..PusherReaction::default()
                            });
                            for (f, w) in r.force_n.iter_mut().zip(fw) {
                                *f -= w;
                            }
                        }
                        points.extend(forces);
                    }
                    run.bank.step(&[input], &points);
                }
                t1_weather_tick(run, &env, &mut wout, tick, &extra_sample, !forces_k.is_empty());
            }
            if let Some(out) = last_t2 {
                pass_through += out.pass_through;
                for share in &out.shares {
                    let p = &all[share.index];
                    let fw = world_v(share.force);
                    records.push(FoliageContactRecord {
                        pusher: p.key,
                        plant: pkey,
                        bone: share.bone,
                        depth_m: share.depth_m,
                        force_n: fw,
                        point: world(share.point),
                        tier: 2,
                    });
                    let r = reactions.entry(p.key).or_insert(PusherReaction {
                        pusher: p.key,
                        ..PusherReaction::default()
                    });
                    for (f, w) in r.force_n.iter_mut().zip(fw) {
                        *f -= w;
                    }
                    r.energy_j += share.energy_j;
                }
                debug.push(T2Debug {
                    plant: pkey,
                    joints: run
                        .t2
                        .delta
                        .iter()
                        .enumerate()
                        .filter(|(_, d)| d[0] != 0.0 || d[1] != 0.0)
                        .map(|(b, d)| {
                            (
                                b as u16,
                                (d[0] * d[0] + d[1] * d[1]).sqrt(),
                                run.t2.saturated.get(b).copied().unwrap_or(false),
                            )
                        })
                        .collect(),
                    residual_m: out.residual_m,
                });
            }
            if let Some(input) = last_input {
                sampled = Some(t0_statistics(sp, &input));
            }
            let prev_root = RootFrame {
                translation: [0.0; 3],
                tilt: run.prev_root_tilt,
            };
            let cur_root = RootFrame {
                translation: [0.0; 3],
                tilt: run.blowdown.root_tilt_quat(),
            };
            if promoted {
                // T1's velocity over its first tick, with this tick's forces on both ends (the
                // gap between T1's instantaneous loads and T0's mean-wind residual appears in the
                // position offset, not as a velocity).
                new_prev = Some(bone_transforms_with_plastic(
                    sp,
                    &run.bank.q(0, true),
                    &run.bank.forces(0, false),
                    &prev_root,
                    &run.prev_bone_plastic,
                ));
            }
            // A bank that has integrated at most one tick still has zeros in the previous
            // force slot: `ModalBank::new` leaves both slots empty and `step` writes only
            // the other one. Draw this tick's forces on the previous end until a second
            // step has rotated a real sample into that slot, including on a later frame
            // that integrates no tick.
            let prev_forces = if run.bank.ticks() <= 1 {
                run.bank.forces(0, false)
            } else {
                run.bank.forces(0, true)
            };
            if run.t2_slot {
                let mut extra = run.t2.extra();
                let mut prev_extra = if run.prev_extra.len() == sp.bones {
                    run.prev_extra.clone()
                } else {
                    extra.clone()
                };
                for (e_slot, &p) in extra.iter_mut().zip(&run.blowdown.bone_plastic) {
                    e_slot[0] += p[0];
                    e_slot[1] += p[1];
                }
                for (e_slot, &p) in prev_extra.iter_mut().zip(&run.prev_bone_plastic) {
                    e_slot[0] += p[0];
                    e_slot[1] += p[1];
                }
                (
                    posed_with_correction(sp, &run.bank.q(0, true), &prev_forces, &prev_extra, &prev_root),
                    posed_with_correction(
                        sp,
                        &run.bank.q(0, false),
                        &run.bank.forces(0, false),
                        &extra,
                        &cur_root,
                    ),
                )
            } else {
                (
                    bone_transforms_with_plastic(
                        sp,
                        &run.bank.q(0, true),
                        &prev_forces,
                        &prev_root,
                        &run.prev_bone_plastic,
                    ),
                    bone_transforms_with_plastic(
                        sp,
                        &run.bank.q(0, false),
                        &run.bank.forces(0, false),
                        &cur_root,
                        &run.blowdown.bone_plastic,
                    ),
                )
            }
        } else {
            if run.t1 {
                // Demotion (spec 141 § 4.5, § 8.4): the T1 state runs this frame's ticks (what
                // the plant would have shown); its difference from T0's stationary response on
                // the previous tick (with the statistics of that tick) decays freely from there
                // as a hand-off, so the first K₀ modes continue in position and velocity and
                // T0's tick pair holds the hand-off on both ends; the rest of the difference
                // fades.
                let env = T1StepEnv {
                    entity: *e,
                    model: &rt.species[run.species].0,
                    base: &rt.base[run.species],
                    sp,
                    load: rt.loads[run.species].as_ref(),
                    gt,
                    field: field.as_deref(),
                    scene: scene.as_deref(),
                    force_frames: &force_frames,
                    override_cfg,
                    tick: clock.tick,
                    ticks,
                    dt,
                    seed: rt.seed,
                    authoritative: rt.authoritative,
                };
                let mut out = T1WeatherOut {
                    snow_sheds: &mut rt.snow_sheds,
                    break_count: &mut rt.break_count,
                    events: &mut rt.events,
                    bend_threshold: rt.bend_report_threshold,
                    bend_samples: &mut rt.bend_samples,
                    fracture_records: &mut rt.fracture_records,
                };
                if let Some(input) = step_t1_ticks(run, &env, &mut out) {
                    sampled = Some(t0_statistics(sp, &input));
                }
                wind_samples += ticks;
                modal_steps += ticks;
                let prev_root = RootFrame {
                    translation: [0.0; 3],
                    tilt: run.prev_root_tilt,
                };
                let cur_root = RootFrame {
                    translation: [0.0; 3],
                    tilt: run.blowdown.root_tilt_quat(),
                };
                let (p, c) = t1_pair(
                    sp,
                    &run.bank,
                    &prev_root,
                    &cur_root,
                    &run.prev_bone_plastic,
                    &run.blowdown.bone_plastic,
                );
                if run.shown {
                    old_palette = Some(interpolated_palette(sp, &p, &c, clock.fraction));
                }
                let prev_stats = stats_on(run, prev_tick, stats);
                let t0_prev = t0_modes_limited(sp, &prev_stats, t0_limit);
                let (qs, qds) = t0_state(sp, &t0_prev, &prev_stats, root, (None, &ring0), prev_t, hz);
                let mut q = [0.0f32; T0_MAX_MODES];
                let mut qd = [0.0f32; T0_MAX_MODES];
                for (k, (qk, qdk)) in q.iter_mut().zip(qd.iter_mut()).enumerate().take(t0.len()) {
                    let [q1, qd1] = run.bank.mode_state(0, k, true);
                    *qk = q1 - qs.get(k).copied().unwrap_or(0.0);
                    *qdk = qd1 - qds.get(k).copied().unwrap_or(0.0);
                }
                let handoff = T0Event::Handoff {
                    tick: prev_tick,
                    plant: plant_key(root),
                    root,
                    q,
                    qd,
                };
                // T0 on the previous tick as it continues from there (the hand-off at age 0,
                // so T1's first K₀ modes exactly).
                let qp = t0_q(
                    sp,
                    &t0_prev,
                    &prev_stats,
                    root,
                    (Some(&handoff), &ring0),
                    prev_t,
                    hz,
                );
                let forces = t0_mean_forces(sp, &prev_stats);
                new_prev = Some(bone_transforms_with_plastic(
                    sp,
                    &qp,
                    &forces[..sp.samples],
                    &cur_root,
                    &run.blowdown.bone_plastic,
                ));
                run.handoff = Some(handoff);
            }
            let was_t1 = run.t1;
            run.t1 = false;
            if run.t2_slot {
                run.t2 = T2State::new(sp.bones);
                run.t2_slot = false;
            }
            let mut t0_stepped = was_t1;
            if !was_t1 && ticks > 0 && !rt.active_forces.is_empty() {
                let scale = gt.0.matrix3.determinant().abs().cbrt().max(1e-6);
                let cyl = model_arc.cylinder;
                let base_w = gt.0.transform_point3(Vec3::from(cyl.base)).to_array();
                let center_w = [base_w[0], base_w[1] + 0.5 * cyl.height * scale, base_w[2]];
                let reach_w = (cyl.radius + cyl.height) * scale;
                if force_frames
                    .iter()
                    .any(|(_, f)| f.affects_sphere(center_w, reach_w))
                {
                    let env = T1StepEnv {
                        entity: *e,
                        model: model_arc,
                        base: &rt.base[run.species],
                        sp,
                        load: rt.loads[run.species].as_ref(),
                        gt,
                        field: field.as_deref(),
                        scene: scene.as_deref(),
                        force_frames: &force_frames,
                        override_cfg,
                        tick: clock.tick,
                        ticks,
                        dt,
                        seed: rt.seed,
                        authoritative: rt.authoritative,
                    };
                    let mut out = T1WeatherOut {
                        snow_sheds: &mut rt.snow_sheds,
                        break_count: &mut rt.break_count,
                        events: &mut rt.events,
                        bend_threshold: rt.bend_report_threshold,
                        bend_samples: &mut rt.bend_samples,
                        fracture_records: &mut rt.fracture_records,
                    };
                    let _ = step_t1_ticks(run, &env, &mut out);
                    t0_stepped = true;
                }
            }
            if !t0_stepped && run.blowdown.felled && ticks > 0 {
                let max_lean = blowdown_params(&model_arc.preset).max_lean_rad;
                for _ in 0..ticks {
                    run.blowdown
                        .advance_felling(model_arc.cylinder.height, max_lean, dt);
                }
                run.blowdown.current_bend_rad = run.blowdown.lean_angle_rad();
            }
            // A contact on a T0 plant is an impulse event at the plant (spec 141 § 4.5 part 3), once
            // per contact start, on every backend.
            for (pi, _, hit) in &near.pushers {
                if hit.is_none() {
                    continue;
                }
                let p = &all[*pi];
                let pair = (pkey, p.key);
                t0_pairs_now.insert(pair);
                if rt.t0_pairs.contains(&pair) {
                    continue;
                }
                let crown = sp.sample_mass.last().copied().unwrap_or(1.0);
                let impulse = contact_impulse(p, crown, dt);
                rt.t0_events.push_at(
                    root[0],
                    root[2],
                    T0Event::Impulse {
                        tick: clock.tick,
                        position: root,
                        radius_m: 0.05,
                        impulse,
                    },
                    clock.tick,
                    hz,
                );
                if let Some((bone, depth, point)) = hit {
                    records.push(FoliageContactRecord {
                        pusher: p.key,
                        plant: pkey,
                        bone: *bone,
                        depth_m: *depth,
                        force_n: [impulse[0] * hz, impulse[1] * hz, impulse[2] * hz],
                        point: world(*point),
                        tier: 0,
                    });
                }
            }
            modal_steps += 1;
            // This frame's ring, its new contact impulses included.
            let ring1: Vec<T0Event> = rt.t0_events.events_at(root[0], root[2]).to_vec();
            if let Some(T0Event::Handoff { tick, .. }) = run.handoff
                && handoff_spent(sp, &t0, t - tick as f64 / f64::from(hz))
            {
                run.handoff = None;
            }
            let t0_root = RootFrame {
                translation: [0.0; 3],
                tilt: run.blowdown.root_tilt_quat(),
            };
            t0_pair(
                sp,
                &t0,
                &stats,
                root,
                (run.handoff.as_ref(), &ring1),
                ([prev_t, t], hz),
                (&t0_root, &run.blowdown.bone_plastic),
            )
        };
        let raw = interpolated_palette(sp, &prev, &cur, clock.fraction);
        if let Some(old) = old_palette.filter(|_| switching && fade_s > 0.0) {
            // A change while a fade runs starts from what the plant showed, fade included.
            let shown = apply_fade(&old, run.fade.as_ref(), now_s, fade_s);
            let offset = palette_diff(&shown, &raw, 1.0);
            // The velocity the plant showed: this frame's old-tier palette against the palette it
            // drew last frame (any fade included); the new tier's: its last tick's slope.
            let last_drawn = skins.get(*e).ok().map(|(s, _)| s.palette.clone());
            let since = run.last_s.map(|s| now_s - s).filter(|d| *d > 1e-6);
            let rate = match (last_drawn, since, new_prev.as_ref()) {
                (Some(last), Some(since), Some(np)) => {
                    let old_rate = palette_diff(&shown, &last, (1.0 / since) as f32);
                    let new_rate = palette_diff(&pose_palette(sp, &cur), &pose_palette(sp, np), hz);
                    palette_diff(&old_rate, &new_rate, 1.0)
                }
                // Nothing to measure a velocity from: the position fade alone.
                _ => Vec::new(),
            };
            run.fade = Some(TierFade {
                offset,
                rate,
                start_s: now_s,
            });
        }
        if let Some(s) = sampled {
            run.last_stats = Some((clock.tick, s));
        }
        run.last_s = Some(now_s);
        let palette = apply_fade(&raw, run.fade.as_ref(), now_s, fade_s);
        if run
            .fade
            .as_ref()
            .is_some_and(|f| fade_s <= 0.0 || now_s - f.start_s >= fade_s)
        {
            run.fade = None;
        }
        run.shown = true;
        fading += u32::from(run.fade.is_some());
        let mut palette = palette;
        if let Some(breaks) = run.breaks.as_ref() {
            hide_bones(&mut palette, &breaks.hidden, &sp.rest_pivot);
        }
        // The frame's foliage shadow track (spec 141 § 8.1, § 8.2): modal coordinates, the
        // per-cluster oriented-box pose bound across both ticks, and the interpolated bone poses
        // (T2 corrections included) for exact pose drift.
        let disp_q: Vec<f32> = if to_t1 {
            let pq = run.bank.q(0, true);
            let cq = run.bank.q(0, false);
            pq.iter().zip(&cq).map(|(a, b)| a + (b - a) * frac).collect()
        } else {
            let ring = rt.t0_events.events_at(root[0], root[2]);
            t0_q(sp, &t0, &stats, root, (run.handoff.as_ref(), ring), now_s, hz)
        };
        let to_poses = |xfs: &[BoneXform]| -> Vec<BonePose> {
            xfs.iter()
                .zip(&sp.rest_pivot)
                .map(|(xf, &rp)| xform_to_pose(xf, rp))
                .collect()
        };
        let prev_poses = to_poses(&prev[..]);
        let cur_poses = to_poses(&cur[..]);
        let disp_poses: Vec<BonePose> = prev
            .iter()
            .zip(&cur)
            .zip(&sp.rest_pivot)
            .map(|((a, b), &rp)| xform_to_pose(&interp_xform(a, b, frac), rp))
            .collect();
        let (table, rest_aabb_local, rest_sphere) = match bounds_info {
            Some(info) => (info.table.clone(), info.rest_aabb_local, info.rest_sphere),
            None => {
                let RestBounds { aabb, sphere } = mesh_rest_bounds(&[], model_arc);
                (None, aabb, sphere)
            }
        };
        // A fade offset or a collapsed broken subtree moves vertices off the tick poses: bound
        // the drawn palette too.
        let off_pose = run.fade.is_some() || run.breaks.as_ref().is_some_and(|b| b.hidden.iter().any(|h| *h));
        let radius_m = table.as_ref().map_or(0.0, |tbl| {
            let mut r = cull_radius(tbl.pose_radius(0, &prev_poses), tbl.pose_radius(0, &cur_poses));
            if off_pose {
                r = r.max(tbl.palette_radius(0, &palette));
            }
            r as f32
        });
        palettes += 1;
        tracks_moving += u32::from(radius_m.is_finite() && radius_m > 0.0);
        let shadow_track = FoliageShadowTrack {
            q: disp_q,
            mode_bounds: Arc::clone(mode_bounds),
            radius_m: if radius_m.is_finite() {
                radius_m.max(0.0)
            } else {
                0.0
            },
            flutter_m: 0.0,
            rest_aabb_local,
            rest_sphere,
            table,
            poses: disp_poses,
        };
        match skins.get_mut(*e) {
            Ok((mut skin, track)) => {
                let same: &[u8] = bytemuck::cast_slice(&skin.palette);
                if same != bytemuck::cast_slice::<JointMatrix, u8>(&palette) {
                    skin.palette = palette;
                    palettes_changed += 1;
                }
                match track {
                    Some(mut existing) => *existing = shadow_track,
                    None => {
                        commands.entity(*e).insert(shadow_track);
                    }
                }
            }
            Err(_) => {
                palettes_changed += 1;
                commands
                    .entity(*e)
                    .insert((SkinJoints { palette }, FoliageOwnedSkin, shadow_track));
            }
        }
    }
    state.counts.fading = fading;
    rt.t0_pairs = t0_pairs_now;
    // Passive pushers: the velocity change their paid energy implies.
    for r in reactions.values_mut() {
        if r.energy_j <= 0.0 {
            continue;
        }
        if let Some(p) = all
            .iter()
            .find(|p| p.key == r.pusher && p.drive == PusherDrive::Passive)
        {
            let v2 = p.velocity.length_squared();
            let m = p.mass_kg.max(1e-6);
            let v_new = (v2 - 2.0 * r.energy_j / m).max(0.0).sqrt();
            let v = p.velocity.length();
            if v > 0.0 {
                r.velocity_change = (p.velocity * (v_new / v - 1.0)).to_array();
            }
        }
    }
    state.counts.pushers = kept.len() as u32;
    state.counts.dropped_pushers = ranked.dropped;
    state.counts.contacts = pairs;
    state.counts.dropped_contacts = dropped_pairs;
    state.counts.t2 = rt.plants.values().filter(|p| p.t2_slot).count() as u32;
    state.counts.pass_through = pass_through;
    if let Some(mut probe) = probe {
        let frame = probe.frame;
        probe.wind.record(frame, wind_samples, wind_samples);
        probe.pushers.record(frame, kept.len() as u32, kept.len() as u32);
        probe.modal.record(frame, modal_steps, modal_steps);
        probe.bones.record(frame, palettes, palettes_changed);
        probe.contact.record(frame, pairs, records.len() as u32);
        probe.bounds.record(frame, palettes, tracks_moving);
        probe.update_cpu_ms = started.elapsed().as_secs_f32() * 1000.0;
        probe.completed = frame;
    }
    // A frame without a fixed tick (a paused game, a render rate above the tick rate) handles no
    // T1 or T2 contact: the state keeps the last tick's, as `FoliageContactState` states, so a
    // reader between ticks sees what that tick did instead of an empty list. The frame's T0
    // contact starts join them; the CPU mirror, the ranking and the reactions stay per frame (a
    // reaction is applied once, on the frame that produced it).
    let tick = if ticks == 0 {
        records.extend(contact_state.contacts.iter().filter(|r| r.tier != 0).copied());
        debug = std::mem::take(&mut contact_state.debug);
        contact_state.tick
    } else {
        clock.tick
    };
    records.sort_by_key(|r| (r.plant, r.pusher));
    cpu_records.sort_by_key(|r| (r.plant, r.pusher));
    debug.sort_by_key(|d| d.plant);
    *contact_state = FoliageContactState {
        tick,
        contacts: records,
        cpu_contacts: cpu_records,
        reactions: reactions.into_values().collect(),
        ranked: kept.iter().map(|&i| all[i].key).collect(),
        debug,
    };
    synthetic.advance(ticks, dt);
}

/// Query item for [`prepare_foliage_blowdown`].
pub type BlowdownPlantRow<'a> = (
    Entity,
    Option<&'a FoliageBlowdownState>,
    Option<&'a FoliageBlowdownOverride>,
);

/// `PostUpdate` system (after transform propagation, before [`update_foliage_dynamics`]):
/// mirrors [`FoliageForceSource`] components and `follow_entity` transforms into
/// [`FoliageForceSources`] and [`FoliageDynamicsRuntime`], and ingests saved
/// [`FoliageBlowdownState`] and [`FoliageBlowdownOverride`] components (ADR-15928).
pub fn prepare_foliage_blowdown(
    mut sources: ResMut<FoliageForceSources>,
    mut runtime: ResMut<FoliageDynamicsRuntime>,
    source_comps: Query<(Entity, &GlobalTransform, &FoliageForceSource)>,
    transforms: Query<&GlobalTransform>,
    plants: Query<BlowdownPlantRow<'_>, With<FoliageDynamics>>,
) {
    let _span = tracing::debug_span!("foliage_blowdown::prepare").entered();
    let comps: Vec<(Entity, [f32; 3], regia_core::math::Quat, FoliageForceSource)> = source_comps
        .iter()
        .map(|(entity, gt, src)| {
            let (_, rot, pos) = gt.0.to_scale_rotation_translation();
            (entity, pos.to_array(), rot, *src)
        })
        .collect();
    sources.sync_entities(comps, |target| {
        transforms.get(target).ok().map(|gt| {
            let (_, rot, pos) = gt.0.to_scale_rotation_translation();
            (pos.to_array(), rot)
        })
    });
    runtime.active_forces = sources.clone();

    runtime.blowdown_overrides.clear();
    for (entity, state, ov) in &plants {
        if let Some(ov) = ov {
            runtime.blowdown_overrides.insert(entity, *ov);
        }
        if let Some(saved) = state
            && !runtime.plants.contains_key(&entity)
        {
            runtime.pending_blowdown.insert(entity, saved.clone());
        }
    }
}

/// `PostUpdate` system (after [`update_foliage_dynamics`]): writes updated
/// [`FoliageBlowdownState`] back onto ECS plant entities (so scene and demo saves persist
/// permanent lean, flattening, and fracture state) and advances [`BlowdownForest`] for the
/// frame's elapsed fixed ticks (ADR-15928).
pub fn commit_foliage_blowdown(
    mut commands: Commands,
    runtime: Res<FoliageDynamicsRuntime>,
    sources: Option<Res<FoliageForceSources>>,
    field: Option<Res<WindField>>,
    scene: Option<Res<SceneWind>>,
    mut forest: Option<ResMut<BlowdownForest>>,
    mut states: Query<&mut FoliageBlowdownState, With<FoliageDynamics>>,
) {
    let _span = tracing::debug_span!("foliage_blowdown::commit").entered();
    for (entity, state) in runtime.iter_blowdown() {
        match states.get_mut(entity) {
            Ok(mut existing) => {
                if *existing != *state {
                    *existing = state.clone();
                }
            }
            Err(_) => {
                if state.is_damaged() {
                    commands.entity(entity).insert(state.clone());
                }
            }
        }
    }

    if let Some(forest) = forest.as_deref_mut()
        && !forest.is_empty()
        && runtime.last_frame_ticks > 0
    {
        let active = sources.as_deref().unwrap_or(&runtime.active_forces);
        let ticks = runtime.last_frame_ticks;
        let hz = runtime.last_frame_hz;
        let end_tick = runtime.last_frame_tick;
        for k in 0..ticks {
            let at = end_tick + 1 - u64::from(ticks - k);
            let wind_xz = if let Some(wf) = field.as_deref() {
                let w = wf.frame(at).sample([0.0, 10.0, 0.0]).velocity;
                [w[0], w[2]]
            } else if let Some(sw) = scene.as_deref()
                && sw.mode != SceneWindMode::Off
            {
                sw.velocity_m_per_s
            } else {
                [0.0, 0.0]
            };
            let _ = forest.step(at, hz, wind_xz, active);
        }
    }
}

/// Registers the foliage dynamics run time: the state, the clock and [`update_foliage_dynamics`]
/// in `PostUpdate` after transform propagation (so the palette is in this frame's extraction).
pub struct FoliageDynamicsPlugin;

impl regia_app::Plugin for FoliageDynamicsPlugin {
    fn build(&self, app: &mut regia_app::App) {
        app.register_type::<FoliageDynamics>();
        app.register_type::<FoliageForceSource>();
        app.register_type::<FoliageBlowdownState>();
        app.register_type::<FoliageBlowdownOverride>();
        if !app.world().contains_resource::<FoliageDynamicsState>() {
            app.insert_resource(FoliageDynamicsState::default());
        }
        app.init_resource::<FoliageClock>();
        app.init_resource::<FoliageClockSync>();
        app.init_resource::<FoliageDynamicsRuntime>();
        app.init_resource::<FoliageForceSources>();
        app.init_resource::<BlowdownForest>();
        app.register_type::<super::contact::FoliageContact>();
        app.init_resource::<FoliagePushers>();
        app.init_resource::<FoliageSyntheticPushers>();
        app.init_resource::<FoliageContactState>();
        app.init_resource::<FoliagePassProbe>();
        app.add_systems(regia_app::First, super::probe::begin_foliage_probe_frame);
        app.add_systems(regia_app::FixedUpdate, advance_foliage_clock);
        app.add_systems(
            regia_app::PostUpdate,
            sync_foliage_clock
                .before(regia_scene::propagate::propagate_transforms)
                .before(update_foliage_dynamics),
        );
        app.add_systems(
            regia_app::PostUpdate,
            (
                prepare_foliage_blowdown,
                update_foliage_dynamics,
                commit_foliage_blowdown,
            )
                .chain()
                .after(regia_scene::propagate::propagate_transforms),
        );
        // The field-driven legacy sway and the no-double-sway guard (spec 141 § 11, ADR-14802).
        app.init_resource::<super::field_sway::FoliageFieldSway>();
        app.add_systems(
            regia_app::PostUpdate,
            (
                super::field_sway::update_field_sway,
                super::field_sway::drop_legacy_sway,
            )
                .after(regia_scene::propagate::propagate_transforms),
        );
    }
}

#[cfg(test)]
#[path = "system_tests.rs"]
mod tests;

#[cfg(test)]
mod fade_tests {
    use super::*;

    fn one(v: f32) -> Vec<JointMatrix> {
        vec![JointMatrix { m: [[v; 4]; 3] }]
    }

    /// The fade is C1 (spec 141 § 8.4, ADR-11037, ADR-11058): at the change it adds exactly `Δp`
    /// with slope `Δv`, at its end nothing with slope 0, and its curvature stays bounded.
    #[test]
    fn tier_fade_matches_position_and_velocity() {
        let fade = TierFade {
            offset: one(2.0),
            rate: one(-3.0),
            start_s: 10.0,
        };
        let (len, h) = (0.5, 1e-4);
        let at = |t: f64| f64::from(apply_fade(&one(0.0), Some(&fade), t, len)[0].m[1][2]);
        assert!((at(10.0) - 2.0).abs() < 1e-6, "Δp at the change");
        let slope0 = (at(10.0 + h) - at(10.0)) / h;
        assert!((slope0 + 3.0).abs() < 1e-2, "slope Δv at the change ({slope0})");
        assert!(at(10.5).abs() < 1e-6, "nothing at the end");
        let slope1 = (at(10.5) - at(10.5 - h)) / h;
        assert!(slope1.abs() < 1e-2, "slope 0 at the end ({slope1})");
        assert!(at(11.0).abs() < 1e-6, "nothing after the end");
        // The curvature stays within `3|Δv|/T + 6|Δp|/T²` all through the fade (60 Hz frames).
        let dt = 1.0 / 60.0;
        let bound = (3.0 * 3.0 / len + 6.0 * 2.0 / (len * len)) * dt * dt;
        for f in 1..40 {
            let t = 10.0 + f64::from(f) * dt;
            let acc = (at(t + dt) - 2.0 * at(t) + at(t - dt)).abs();
            assert!(
                acc <= bound * 1.01,
                "frame {f}: second difference {acc} over {bound}"
            );
        }
        // The velocity term alone peaks at `3|Δv|/T` (at the change and at the end), half of
        // what `(Δv·τ)·(1 − smoothstep)` reaches on the fade's last frame.
        let v_only = TierFade {
            offset: Vec::new(),
            ..fade
        };
        let atv = |t: f64| f64::from(apply_fade(&one(0.0), Some(&v_only), t, len)[0].m[1][2]);
        let peak = (1..30)
            .map(|f| {
                let t = 10.0 + f64::from(f) * dt;
                (atv(t + dt) - 2.0 * atv(t) + atv(t - dt)).abs()
            })
            .fold(0.0, f64::max);
        let limit = 3.0 * 3.0 / len * dt * dt;
        assert!(
            peak <= limit * 1.01,
            "velocity term curvature {peak} over {limit}"
        );
        // An empty rate is the position fade alone.
        let c0 = TierFade {
            rate: Vec::new(),
            ..fade
        };
        let w = f64::from(apply_fade(&one(1.0), Some(&c0), 10.25, len)[0].m[0][0]);
        assert!(
            (w - 2.0).abs() < 1e-6,
            "half way: 1 + 2·(1 − smoothstep(½)) = 2 ({w})"
        );
        // A zero-length fade is a switch.
        let switched = f64::from(apply_fade(&one(1.0), Some(&c0), 10.0, 0.0)[0].m[0][0]);
        assert!(
            (switched - 1.0).abs() < 1e-6,
            "a zero-length fade adds nothing ({switched})"
        );
    }
}

#[cfg(test)]
#[path = "system_review_tests.rs"]
mod review_tests;
