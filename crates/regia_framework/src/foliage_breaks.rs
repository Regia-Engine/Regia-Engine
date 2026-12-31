// SPDX-License-Identifier: MPL-2.0
//! Storm breaks become debris bodies through the destruction system (spec 141 § 10.3,
//! ADR-11116, ADR-11747; destruction level 2, ADR-1597).
//!
//! `regia_render::foliage_dynamics::weather::PlantBreaks` decides a break on the CPU mirror (the
//! server's, for gameplay-relevant plants) and hands back a `BreakDebris`: the broken subtree's
//! bones, cooked mass, centre of mass and a convex proxy from its capsules. [`debris_asset`] turns
//! it into a one-chunk `.destructible` object with no support, a non-empty chunk LOD reference,
//! `pattern_id = Some(FOLIAGE_DEBRIS_PATTERN_ID)` and `falling.free_body`. [`spawn_break_debris`]
//! gives each break its own deterministic asset name ([`debris_asset_name`]), refuses non-server
//! worlds, defines it in [`DestructionWorld`] at the plant's pose and attaches it through
//! [`DestructionPhysics`] as a dynamic body with the cooked mass and initial velocity.
//!
//! [`FoliageWeatherPlugin`] drains the foliage run time's weather events each frame, spawns break
//! debris only on server/offline worlds, extracts a rigid drawable subtree mesh from the source
//! plant (or builds a hull-bounds proxy), registers its mesh set in [`DestructionMeshes`], attaches
//! a drawable child to the debris body's root entity, and plays [`SNOW_SHED_EFFECT`] at each snow
//! shed. With the `net` feature it also replicates each plant's hidden-bone set from the server to
//! clients (including late joiners), while `destruction_net` ships the inline debris asset before
//! any `Define` or `Snapshot` referencing it. Original code.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use regia_app::prelude::*;
use regia_audio::ImpactBank;
use regia_core::math::Vec3;
use regia_ecs::ecs::system::SystemParam;
#[cfg(feature = "net")]
use regia_net::bits::{BitReader, BitWriter, DecodeError};
#[cfg(feature = "net")]
use regia_net::codec::{CodecContext, LayoutHasher, ReplicateCodec};
#[cfg(feature = "net")]
use regia_net::message::{
    Direction, NetMessage, NetMessages, NetSender, ToOwnerMessage, register_net_message,
};
#[cfg(feature = "net")]
use regia_net::model::{NetId, NetMode, PeerId};
#[cfg(feature = "net")]
use regia_net::plugin::NetSet;
#[cfg(feature = "net")]
use regia_net::runtime::NetNode;
use regia_physics::destruction::{
    Authority, DESTRUCTIBLE_FORMAT_VERSION, DestructibleAsset, DestructibleChunk, DestructibleError,
    DestructibleId, DestructiblePose, Destruction, DestructionError, DestructionFx, DestructionFxMessage,
    DestructionMaterial, DestructionPhysics, DestructionWorld, FallingSettings, FxKind, MAX_HULL_POINTS,
    MAX_HULLS_PER_CHUNK,
};
use regia_physics::world::PhysicsWorld;
use regia_render::foliage_dynamics::blowdown::{BlowdownForest, FoliageFractureRecord};
use regia_render::foliage_dynamics::system::{
    FoliageDynamicsRuntime, FoliageWeatherEvent, commit_foliage_blowdown, update_foliage_dynamics,
};
use regia_render::foliage_dynamics::weather::BreakDebris;
use regia_render::{CpuMaterial, CpuMesh, LabVertex, MeshRenderer};
use regia_scene::Transform;
use regia_vfx::VfxScene;

use crate::destruction_debris::DebrisBudget;
use crate::destruction_draw::{
    DestructionChunkMeshes, DestructionIntactMesh, DestructionLodMeshes, DestructionMeshSet,
    DestructionMeshes,
};
use crate::destruction_fx::DestructionFxState;

/// The sound/VFX tag of foliage debris.
pub const FOLIAGE_DEBRIS_FX_TAG: &str = "wood";

/// The `DestructibleAsset::pattern_id` tag marking runtime-generated foliage debris assets.
/// `destruction_net` uses this tag to ship the asset definition inline before referencing it.
pub const FOLIAGE_DEBRIS_PATTERN_ID: &str = "foliage_debris";

/// The VFX library effect a snow shed plays (spec 141 § 10.2), when the project has one.
pub const SNOW_SHED_EFFECT: &str = "foliage_snow_shed";

/// Points per bone in a `BreakDebris` hull (two capsule ends, six offsets each).
const POINTS_PER_BONE: usize = 12;

/// Why a break could not become a debris body.
#[derive(Debug, thiserror::Error)]
pub enum FoliageBreakError {
    /// The debris asset failed validation (an empty or degenerate subtree).
    #[error("foliage debris asset: {0}")]
    Asset(#[from] DestructibleError),
    /// The destruction world refused it.
    #[error("foliage debris: {0}")]
    Destruction(#[from] DestructionError),
}

impl FoliageBreakError {
    /// The stable agent error code: `foliage_break_asset` or `foliage_break_destruction`.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Asset(_) => "foliage_break_asset",
            Self::Destruction(_) => "foliage_break_destruction",
        }
    }
}

/// Deterministic unique asset name for one foliage break so distinct broken subtrees never share
/// a single mesh-set key in [`DestructionMeshes`].
#[must_use]
pub fn debris_asset_name(debris: &BreakDebris, seed: u64) -> String {
    let mut hash: u64 = 0xCBF2_9CE4_8422_2325;
    let mut mix = |bytes: &[u8]| {
        for &b in bytes {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x0000_0100_0000_01B3);
        }
    };
    mix(&seed.to_le_bytes());
    mix(&debris.bone.to_le_bytes());
    mix(&debris.tick.to_le_bytes());
    mix(&debris.mass_kg.to_bits().to_le_bytes());
    for c in debris.centroid {
        mix(&c.to_bits().to_le_bytes());
    }
    for &b in &debris.bones {
        mix(&b.to_le_bytes());
    }
    format!("foliage_debris_{hash:016x}_b{}_t{}", debris.bone, debris.tick)
}

/// The one-chunk free-body destructible of a break, in the plant's object space: the chunk's
/// centroid is the subtree's centre of mass, its mass the cooked mass, its proxy the capsule
/// hull (split into at most [`MAX_HULLS_PER_CHUNK`] hulls of whole bones), with a chunk LOD
/// reference and [`FOLIAGE_DEBRIS_PATTERN_ID`] set.
///
/// # Errors
///
/// [`DestructibleError`] when the debris has no hull points or a non-positive mass.
pub fn debris_asset(debris: &BreakDebris, name: &str) -> Result<DestructibleAsset, DestructibleError> {
    let c = debris.centroid;
    let rel: Vec<[f32; 3]> = debris
        .hull
        .iter()
        .map(|p| [p[0] - c[0], p[1] - c[1], p[2] - c[2]])
        .collect();
    // Whole bones per hull: at most 21 (252 points); a plant's 256 bones need 13 hulls.
    let bones_per_hull = (MAX_HULL_POINTS / POINTS_PER_BONE).max(1);
    let hulls: Vec<Vec<[f32; 3]>> = rel
        .chunks(bones_per_hull * POINTS_PER_BONE)
        .take(MAX_HULLS_PER_CHUNK)
        .map(<[[f32; 3]]>::to_vec)
        .collect();
    let mut lo = [f32::INFINITY; 3];
    let mut hi = [f32::NEG_INFINITY; 3];
    for p in &debris.hull {
        for k in 0..3 {
            lo[k] = lo[k].min(p[k]);
            hi[k] = hi[k].max(p[k]);
        }
    }
    if debris.hull.is_empty() {
        lo = c;
        hi = c;
    }
    let asset = DestructibleAsset {
        format_version: DESTRUCTIBLE_FORMAT_VERSION,
        name: name.to_owned(),
        source: None,
        pattern_id: Some(FOLIAGE_DEBRIS_PATTERN_ID.to_owned()),
        fracture_seed: None,
        replaces_stage: None,
        meshes: None,
        outer_material: None,
        inner_material: None,
        material: DestructionMaterial {
            fx_tag: FOLIAGE_DEBRIS_FX_TAG.to_owned(),
            ..DestructionMaterial::default()
        },
        chunks: vec![DestructibleChunk {
            name: format!("{name}_bone{}", debris.bone),
            parent: None,
            centroid: c,
            mass: debris.mass_kg,
            inertia: None,
            hulls,
            bounds_min: lo,
            bounds_max: hi,
            support: false,
            lods: vec![format!("{name}#chunk_0")],
            fx_tag: None,
            small: false,
            lifetime_secs: None,
            edge_heat: None,
        }],
        bonds: Vec::new(),
        load: None,
        falling: Some(FallingSettings {
            min_section_chunks: 2,
            free_body: true,
        }),
    };
    asset.validate()?;
    Ok(asset)
}

/// Extracts the triangles of `source` skinned to `bones` into a rigid object-space [`CpuMesh`]
/// for a broken branch debris body; returns `None` when no triangle binds to `bones`.
#[must_use]
pub fn extract_debris_mesh(source: &CpuMesh, bones: &[u16]) -> Option<CpuMesh> {
    if source.vertices.is_empty() || source.indices.len() < 3 || bones.is_empty() {
        return None;
    }
    let max_bone = bones.iter().copied().max().unwrap_or(0) as usize;
    let mut mask = vec![false; max_bone + 1];
    for &b in bones {
        mask[usize::from(b)] = true;
    }
    let vert_weight: Vec<f32> = source
        .vertices
        .iter()
        .map(|v| {
            v.joints
                .iter()
                .zip(v.weights)
                .filter(|&(j, _)| mask.get(*j as usize).copied().unwrap_or(false))
                .map(|(_, w)| w)
                .sum()
        })
        .collect();
    let tris = source.indices.as_chunks::<3>().0;
    let mut picked: Vec<[u32; 3]> = tris
        .iter()
        .copied()
        .filter(|tri| {
            tri.iter().all(|&i| (i as usize) < source.vertices.len())
                && tri.iter().map(|&i| vert_weight[i as usize]).sum::<f32>() >= 1.5
        })
        .collect();
    if picked.is_empty() {
        picked = tris
            .iter()
            .copied()
            .filter(|tri| {
                tri.iter().all(|&i| (i as usize) < source.vertices.len())
                    && tri.iter().map(|&i| vert_weight[i as usize]).sum::<f32>() > 0.0
            })
            .collect();
    }
    if picked.is_empty() {
        return None;
    }
    let mut remap = vec![u32::MAX; source.vertices.len()];
    let mut vertices = Vec::new();
    let mut indices = Vec::with_capacity(picked.len() * 3);
    for tri in picked {
        for i in tri {
            let slot = &mut remap[i as usize];
            if *slot == u32::MAX {
                *slot = vertices.len() as u32;
                let mut v = source.vertices[i as usize];
                // Debris draws as a rigid body; clear skin attributes.
                v.joints = [0; 4];
                v.weights = [0.0; 4];
                vertices.push(v);
            }
            indices.push(*slot);
        }
    }
    Some(CpuMesh { vertices, indices })
}

/// Builds a rigid axis-aligned box mesh covering `[bounds_min, bounds_max]` in asset space as a
/// drawable fallback when a plant has no CPU mesh or on a replica without local source geometry.
#[must_use]
pub fn debris_proxy_mesh(mut bounds_min: [f32; 3], mut bounds_max: [f32; 3]) -> CpuMesh {
    for (lo, hi) in bounds_min.iter_mut().zip(&mut bounds_max) {
        if !(lo.is_finite() && hi.is_finite()) {
            *lo = -0.05;
            *hi = 0.05;
        } else if *hi - *lo < 0.02 {
            let mid = 0.5 * (*lo + *hi);
            *lo = mid - 0.01;
            *hi = mid + 0.01;
        }
    }
    let [x0, y0, z0] = bounds_min;
    let [x1, y1, z1] = bounds_max;
    let faces: [([[f32; 3]; 4], [f32; 3]); 6] = [
        (
            [[x0, y0, z1], [x1, y0, z1], [x1, y1, z1], [x0, y1, z1]],
            [0.0, 0.0, 1.0],
        ),
        (
            [[x1, y0, z0], [x0, y0, z0], [x0, y1, z0], [x1, y1, z0]],
            [0.0, 0.0, -1.0],
        ),
        (
            [[x1, y0, z1], [x1, y0, z0], [x1, y1, z0], [x1, y1, z1]],
            [1.0, 0.0, 0.0],
        ),
        (
            [[x0, y0, z0], [x0, y0, z1], [x0, y1, z1], [x0, y1, z0]],
            [-1.0, 0.0, 0.0],
        ),
        (
            [[x0, y1, z1], [x1, y1, z1], [x1, y1, z0], [x0, y1, z0]],
            [0.0, 1.0, 0.0],
        ),
        (
            [[x0, y0, z0], [x1, y0, z0], [x1, y0, z1], [x0, y0, z1]],
            [0.0, -1.0, 0.0],
        ),
    ];
    let uvs = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]];
    let mut vertices = Vec::with_capacity(24);
    let mut indices = Vec::with_capacity(36);
    for (corners, normal) in faces {
        let base = vertices.len() as u32;
        for (pos, uv) in corners.into_iter().zip(uvs) {
            vertices.push(LabVertex::from_pos_normal_uv(pos, normal, uv));
        }
        indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
    }
    CpuMesh { vertices, indices }
}

/// Spawns `debris` as a free debris body on an authoritative server/offline world: defines its
/// uniquely named [`debris_asset`] in `world` at the plant's `pose`, attaches it to `physics` (a
/// dynamic body with the cooked mass) and starts it with `velocity` (world, m/s: the subtree's
/// velocity when it broke). Returns the destructible's id.
///
/// # Errors
///
/// [`FoliageBreakError::Destruction`] with [`DestructionError::Replica`] when `world` is a
/// replica, or [`FoliageBreakError`] when the asset is degenerate or the world refuses it.
pub fn spawn_break_debris(
    world: &mut DestructionWorld,
    bridge: &mut DestructionPhysics,
    physics: &mut PhysicsWorld,
    debris: &BreakDebris,
    pose: DestructiblePose,
    velocity: [f32; 3],
    seed: u64,
) -> Result<DestructibleId, FoliageBreakError> {
    let _span = tracing::debug_span!("foliage_break_debris", bones = debris.bones.len()).entered();
    if world.authority() != Authority::Server {
        return Err(FoliageBreakError::Destruction(DestructionError::Replica));
    }
    let name = debris_asset_name(debris, seed);
    let asset = debris_asset(debris, &name)?;
    let id = world.define(Arc::new(asset), pose, seed)?;
    bridge.attach(physics, world, id)?;
    if let Some(handle) = bridge.intact_body(id)
        && velocity.iter().all(|v| v.is_finite())
    {
        physics.set_body_linear_velocity(handle, Vec3::from_array(velocity), true);
    }
    Ok(id)
}

/// Marker on each drawable child entity attached by [`FoliageWeatherPlugin`] to a foliage debris
/// body's root.
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
pub struct FoliageDebrisDraw(pub DestructibleId);

struct TrackedDebrisDraw {
    asset_name: String,
    mesh: Arc<CpuMesh>,
    material: Arc<CpuMaterial>,
    entity: Option<Entity>,
}

/// Tracks drawable meshes registered and attached for foliage break debris bodies.
#[derive(Resource, Default)]
pub struct FoliageDebrisDraws {
    entries: BTreeMap<DestructibleId, TrackedDebrisDraw>,
}

/// What [`foliage_weather_sync`] did since the app started.
#[derive(Resource, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FoliageWeatherTotals {
    /// Breaks spawned as debris bodies.
    pub debris: u64,
    /// Breaks that could not be spawned (replica, no `Destruction` or `PhysicsWorld`, or refused).
    pub debris_skipped: u64,
    /// Snow sheds that played [`SNOW_SHED_EFFECT`].
    pub bursts: u64,
    /// Snow sheds with no effect to play (no `VfxScene`, or the library lacks the effect).
    pub bursts_skipped: u64,
}

/// Default per-frame cap on debris bodies spawned from [`BlowdownForest`] when no explicit
/// [`DebrisBudget`] resource is present.
pub const DEFAULT_FOREST_DEBRIS_PER_FRAME: u32 = 16;

/// Maximum break audio messages forwarded from foliage fractures in a single frame: trunks first,
/// then the strongest limbs. [`FoliageFractureEvent`]s are not capped.
pub const MAX_FRACTURE_AUDIO_PER_FRAME: usize = 64;

/// Fracture event emitted whenever a tree trunk or limb snaps in either the skeletal foliage
/// runtime or [`BlowdownForest`] (ADR-15928).
///
/// Carries world position, characteristic member size, mass, and species so gameplay, VFX, and
/// audio systems can react directly, in addition to the automatic break sound bank routing via
/// [`DestructionFxMessage`].
#[derive(Message, Clone, Debug, PartialEq)]
pub struct FoliageFractureEvent {
    /// Source plant entity, or `None` when the fracture originated in [`BlowdownForest`].
    pub entity: Option<Entity>,
    /// Instance index inside [`BlowdownForest`] when `entity` is `None`.
    pub forest_instance: Option<u32>,
    /// Stable deterministic plant key (`plant_key`).
    pub instance_key: u64,
    /// Broken joint bone index (`0` for root/trunk snap).
    pub bone: u16,
    /// True when the main trunk snapped; false when a branch/limb broke off.
    pub is_trunk: bool,
    /// World-space fracture origin, metres.
    pub position: [f32; 3],
    /// Characteristic member diameter / size, metres.
    pub size_m: f32,
    /// Mass of the fractured part, kg.
    pub mass_kg: f32,
    /// Species / preset name (e.g. `"conifer"`, `"broadleaf_tree"`).
    pub species: String,
    /// Unit world direction of the force that broke the part (`[0, 1, 0]` for forced breaks).
    pub direction: [f32; 3],
    /// Stress overload ratio at fracture (`>= 1.0`, or `0.0` for forced breaks).
    pub overload: f32,
    /// Simulation tick of the fracture.
    pub tick: u64,
    /// Deterministic variation seed.
    pub seed: u64,
}

impl From<FoliageFractureRecord> for FoliageFractureEvent {
    fn from(r: FoliageFractureRecord) -> Self {
        Self {
            entity: r.entity,
            forest_instance: r.forest_instance,
            instance_key: r.instance_key,
            bone: r.bone,
            is_trunk: r.is_trunk,
            position: r.position,
            size_m: r.size_m,
            mass_kg: r.mass_kg,
            species: r.species,
            direction: r.direction,
            overload: r.overload,
            tick: r.tick,
            seed: r.seed,
        }
    }
}

/// Most events [`FoliageFractureLog`] keeps.
pub const FOLIAGE_FRACTURE_LOG_LEN: usize = 256;

/// The latest [`FoliageFractureEvent`]s, oldest first, for tools that cannot read messages (the
/// agent method `foliage.blowdown_state`). Gameplay code reads the messages.
#[derive(Resource, Clone, Debug, Default)]
pub struct FoliageFractureLog {
    events: VecDeque<FoliageFractureEvent>,
}

impl FoliageFractureLog {
    /// Appends `event` and drops the oldest one above [`FOLIAGE_FRACTURE_LOG_LEN`].
    pub fn push(&mut self, event: FoliageFractureEvent) {
        if self.events.len() == FOLIAGE_FRACTURE_LOG_LEN {
            self.events.pop_front();
        }
        self.events.push_back(event);
    }

    /// The newest `count` events, oldest first.
    pub fn latest(&self, count: usize) -> impl Iterator<Item = &FoliageFractureEvent> {
        self.events.iter().skip(self.events.len().saturating_sub(count))
    }

    /// Events held.
    #[must_use]
    pub fn len(&self) -> usize {
        self.events.len()
    }

    /// Whether no event is held.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }
}

/// Cumulative counters for blowdown fracture events, debris budgeting, and break audio routing
/// (ADR-15928).
#[derive(Resource, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FoliageBlowdownTotals {
    /// Total [`FoliageFractureEvent`]s emitted.
    pub fractures_emitted: u64,
    /// Foliage debris bodies skipped because [`DebrisBudget`] refused the spawn.
    pub debris_budget_dropped: u64,
    /// Debris bodies spawned from [`BlowdownForest`] fractures.
    pub forest_debris_spawned: u64,
    /// Break audio [`DestructionFxMessage`]s forwarded to the break sound bank.
    pub audio_fx_sent: u64,
}

/// Builds a synthetic log/limb [`BreakDebris`] proxy for a [`BlowdownForest`] fracture record so
/// it spawns through the same [`spawn_break_debris`] destruction path as skeletal plant breaks.
#[must_use]
pub fn forest_fracture_debris(record: &FoliageFractureRecord) -> BreakDebris {
    let radius = (0.5 * record.size_m).clamp(0.03, 1.5);
    let length = if record.is_trunk {
        (record.size_m * 14.0).clamp(2.0, 12.0)
    } else {
        (record.size_m * 10.0).clamp(0.8, 5.0)
    };
    let half_l = 0.5 * length;
    let offsets = [
        [radius, 0.0, 0.0],
        [-radius, 0.0, 0.0],
        [0.0, radius, 0.0],
        [0.0, -radius, 0.0],
        [0.0, 0.0, radius],
        [0.0, 0.0, -radius],
    ];
    let mut hull = Vec::with_capacity(POINTS_PER_BONE);
    for end in [[0.0, -half_l, 0.0], [0.0, half_l, 0.0]] {
        for off in offsets {
            hull.push([end[0] + off[0], end[1] + off[1], end[2] + off[2]]);
        }
    }
    BreakDebris {
        bone: record.bone,
        tick: record.tick,
        overload: record.overload,
        bones: vec![record.bone],
        mass_kg: record.mass_kg.max(0.5),
        centroid: [0.0, 0.0, 0.0],
        hull,
    }
}

fn fracture_destructible_id(record: &FoliageFractureRecord) -> DestructibleId {
    let mut h =
        record.instance_key ^ record.tick.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ u64::from(record.bone);
    h = (h ^ (h >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 31;
    // Set high bit so synthetic foliage fracture ids never collide with low-numbered destructibles.
    DestructibleId(0x8000_0000 | ((h as u32) & 0x7fff_ffff))
}

fn fracture_audio_magnitude(record: &FoliageFractureRecord) -> f32 {
    let mass = if record.mass_kg.is_finite() {
        record.mass_kg.max(0.5)
    } else {
        1.0
    };
    let size = if record.size_m.is_finite() {
        record.size_m.max(0.02)
    } else {
        0.1
    };
    let overload = if record.overload.is_finite() {
        record.overload.max(1.0)
    } else {
        1.0
    };
    (mass * (1.5 + size * 8.0) * overload).clamp(5.0, 50_000.0)
}

fn resolve_fracture_fx_tag(
    species: &str,
    impact_bank: Option<&ImpactBank>,
    fx_state: Option<&DestructionFxState>,
) -> String {
    if !species.is_empty() {
        let bank_knows = impact_bank.is_some_and(|bank| {
            let def = bank.def();
            def.destruction_materials.contains_key(species) || def.materials.contains_key(species)
        });
        let table_knows = fx_state
            .and_then(|s| s.player.table())
            .is_some_and(|t| t.rows.iter().any(|r| r.tag == species));
        if bank_knows || table_knows {
            return species.to_owned();
        }
    }
    FOLIAGE_DEBRIS_FX_TAG.to_owned()
}

/// Nested system params for blowdown fractures, debris budgeting, and audio cue dispatch.
#[derive(SystemParam)]
struct BlowdownSyncParams<'w> {
    forest: Option<ResMut<'w, BlowdownForest>>,
    debris_budget: Option<ResMut<'w, DebrisBudget>>,
    totals: ResMut<'w, FoliageBlowdownTotals>,
    impact_bank: Option<Res<'w, ImpactBank>>,
    fx_state: Option<Res<'w, DestructionFxState>>,
    fracture_events: MessageWriter<'w, FoliageFractureEvent>,
    fracture_log: ResMut<'w, FoliageFractureLog>,
    fx_messages: MessageWriter<'w, DestructionFxMessage>,
}

/// ECS access for [`foliage_weather_sync`].
#[derive(SystemParam)]
pub struct FoliageWeatherIo<'w, 's> {
    runtime: Option<ResMut<'w, FoliageDynamicsRuntime>>,
    destruction: Option<ResMut<'w, Destruction>>,
    physics: Option<ResMut<'w, PhysicsWorld>>,
    vfx: Option<ResMut<'w, VfxScene>>,
    meshes: Option<ResMut<'w, DestructionMeshes>>,
    draws: ResMut<'w, FoliageDebrisDraws>,
    totals: ResMut<'w, FoliageWeatherTotals>,
    blowdown: BlowdownSyncParams<'w>,
    plant_meshes: Query<'w, 's, &'static MeshRenderer>,
    commands: Commands<'w, 's>,
    #[cfg(feature = "net")]
    mode: Option<Res<'w, NetMode>>,
}

fn register_debris_mesh_set(
    meshes: Option<&mut DestructionMeshes>,
    asset_name: &str,
    mesh: &Arc<CpuMesh>,
    material: &Arc<CpuMaterial>,
) {
    if let Some(meshes) = meshes {
        meshes.register(
            asset_name.to_owned(),
            DestructionMeshSet {
                chunks: vec![DestructionChunkMeshes {
                    lods: vec![DestructionLodMeshes {
                        surface: Some(Arc::clone(mesh)),
                        cut: None,
                    }],
                }],
                surface_material: Arc::clone(material),
                cut_material: Arc::clone(material),
            },
        );
    }
}

/// Whether this world is a replica for storm breaks: a networked client, or a destruction world
/// that is not the server's.
fn foliage_is_replica(net_client: bool, destruction: Option<&Destruction>) -> bool {
    net_client || destruction.is_some_and(|d| d.world.authority() != Authority::Server)
}

/// `PostUpdate`, before `update_foliage_dynamics`: sets whether the foliage run time decides storm
/// breaks locally from the net mode and the destruction authority. It runs every frame, including
/// frames with no `FixedUpdate` step (the first frame of automatic time has a zero delta), so a
/// replica never breaks a plant on its own before the client net systems have run.
pub fn foliage_break_authority(
    runtime: Option<ResMut<FoliageDynamicsRuntime>>,
    destruction: Option<Res<Destruction>>,
    #[cfg(feature = "net")] mode: Option<Res<NetMode>>,
) {
    let Some(mut runtime) = runtime else {
        return;
    };
    #[cfg(feature = "net")]
    let net_client = mode.as_deref().is_some_and(|m| m.is_client());
    #[cfg(not(feature = "net"))]
    let net_client = false;
    let authoritative = !foliage_is_replica(net_client, destruction.as_deref());
    if runtime.is_authoritative() != authoritative {
        runtime.set_authoritative(authoritative);
    }
}

/// `PostUpdate`, after `update_foliage_dynamics`: drains the foliage weather events, spawns each
/// break as a debris body on server/offline worlds ([`spawn_break_debris`]), registers and attaches
/// drawable meshes for debris bodies, and plays [`SNOW_SHED_EFFECT`] at each shed.
pub fn foliage_weather_sync(mut io: FoliageWeatherIo<'_, '_>) {
    #[cfg(feature = "net")]
    let net_client = io.mode.as_deref().is_some_and(|m| m.is_client());
    #[cfg(not(feature = "net"))]
    let net_client = false;
    let is_replica = foliage_is_replica(net_client, io.destruction.as_deref());

    let mut fractures: Vec<FoliageFractureRecord> = Vec::new();
    if let Some(runtime) = io.runtime.as_deref_mut() {
        runtime.set_authoritative(!is_replica);
        fractures.extend(runtime.take_fracture_records());
        let events = runtime.take_weather_events();
        if !events.is_empty() {
            let _span = tracing::debug_span!("foliage_weather_sync", events = events.len()).entered();
            for event in events {
                match event {
                    FoliageWeatherEvent::Break {
                        entity,
                        debris,
                        translation,
                        rotation,
                        velocity,
                    } => {
                        let seed = entity.to_bits() ^ (debris.tick << 16) ^ u64::from(debris.bone);
                        let budget_ok = if is_replica {
                            false
                        } else if let Some(budget) = io.blowdown.debris_budget.as_deref_mut() {
                            if budget.push(seed, 1) > 0 {
                                true
                            } else {
                                io.blowdown.totals.debris_budget_dropped += 1;
                                false
                            }
                        } else {
                            true
                        };
                        let spawned = if !budget_ok {
                            None
                        } else {
                            match (io.destruction.as_deref_mut(), io.physics.as_deref_mut()) {
                                (Some(d), Some(p)) if d.world.authority() == Authority::Server => {
                                    let pose = DestructiblePose {
                                        translation,
                                        rotation,
                                    };
                                    match spawn_break_debris(
                                        &mut d.world,
                                        &mut d.physics,
                                        p,
                                        &debris,
                                        pose,
                                        velocity,
                                        seed,
                                    ) {
                                        Ok(id) => {
                                            Some((id, d.world.instance(id).map(|i| Arc::clone(i.asset()))))
                                        }
                                        Err(e) => {
                                            tracing::warn!(target: "regia_framework", code = e.code(), "foliage debris: {e}");
                                            None
                                        }
                                    }
                                }
                                _ => None,
                            }
                        };
                        if let Some((id, Some(asset))) = spawned {
                            let source = io.plant_meshes.get(entity).ok();
                            let chunk = &asset.chunks[0];
                            let mesh = Arc::new(
                                source
                                    .and_then(|r| extract_debris_mesh(&r.mesh, &debris.bones))
                                    .unwrap_or_else(|| debris_proxy_mesh(chunk.bounds_min, chunk.bounds_max)),
                            );
                            let material = source.map_or_else(
                                || Arc::new(CpuMaterial::default()),
                                |r| Arc::clone(&r.material),
                            );
                            register_debris_mesh_set(io.meshes.as_deref_mut(), &asset.name, &mesh, &material);
                            io.draws.entries.insert(
                                id,
                                TrackedDebrisDraw {
                                    asset_name: asset.name.clone(),
                                    mesh,
                                    material,
                                    entity: None,
                                },
                            );
                            io.totals.debris += 1;
                        } else {
                            io.totals.debris_skipped += 1;
                        }
                    }
                    FoliageWeatherEvent::SnowShed {
                        position, tick, bone, ..
                    } => {
                        let played = io.vfx.as_deref_mut().and_then(|v| {
                            v.spawn(
                                SNOW_SHED_EFFECT,
                                Vec3::from_array(position),
                                Vec3::NEG_Y,
                                tick ^ (u64::from(bone) << 32),
                            )
                        });
                        if played.is_some() {
                            io.totals.bursts += 1;
                        } else {
                            io.totals.bursts_skipped += 1;
                        }
                    }
                }
            }
        }
    }

    if let Some(forest) = io.blowdown.forest.as_deref_mut() {
        fractures.extend(forest.take_fractures());
    }

    if !fractures.is_empty() {
        let _span = tracing::debug_span!("foliage_blowdown_fractures", count = fractures.len()).entered();
        let mut forest_spawns_this_frame = 0u32;
        let mut audio_candidates: Vec<(usize, bool, f32)> = Vec::with_capacity(fractures.len());

        for (idx, record) in fractures.iter().enumerate() {
            // Spawn debris bodies for BlowdownForest fractures (skeletal breaks already spawned
            // above), gated by DebrisBudget (or the default per-frame cap).
            if record.entity.is_none() && !is_replica {
                let break_id = record.instance_key ^ (record.tick << 16) ^ u64::from(record.bone);
                let budget_ok = if let Some(budget) = io.blowdown.debris_budget.as_deref_mut() {
                    if budget.push(break_id, 1) > 0 {
                        true
                    } else {
                        io.blowdown.totals.debris_budget_dropped += 1;
                        io.totals.debris_skipped += 1;
                        false
                    }
                } else if forest_spawns_this_frame < DEFAULT_FOREST_DEBRIS_PER_FRAME {
                    true
                } else {
                    io.blowdown.totals.debris_budget_dropped += 1;
                    io.totals.debris_skipped += 1;
                    false
                };
                if budget_ok
                    && let (Some(d), Some(p)) = (io.destruction.as_deref_mut(), io.physics.as_deref_mut())
                    && d.world.authority() == Authority::Server
                {
                    let debris = forest_fracture_debris(record);
                    let pose = DestructiblePose {
                        translation: record.position,
                        rotation: [0.0, 0.0, 0.0, 1.0],
                    };
                    match spawn_break_debris(
                        &mut d.world,
                        &mut d.physics,
                        p,
                        &debris,
                        pose,
                        record.velocity,
                        record.seed,
                    ) {
                        Ok(id) => {
                            if let Some(asset) = d.world.instance(id).map(|i| Arc::clone(i.asset())) {
                                let chunk = &asset.chunks[0];
                                let mesh = Arc::new(debris_proxy_mesh(chunk.bounds_min, chunk.bounds_max));
                                let material = Arc::new(CpuMaterial::default());
                                register_debris_mesh_set(
                                    io.meshes.as_deref_mut(),
                                    &asset.name,
                                    &mesh,
                                    &material,
                                );
                                io.draws.entries.insert(
                                    id,
                                    TrackedDebrisDraw {
                                        asset_name: asset.name.clone(),
                                        mesh,
                                        material,
                                        entity: None,
                                    },
                                );
                            }
                            forest_spawns_this_frame += 1;
                            io.totals.debris += 1;
                            io.blowdown.totals.forest_debris_spawned += 1;
                        }
                        Err(e) => {
                            tracing::warn!(target: "regia_framework", code = e.code(), "forest debris: {e}");
                            io.totals.debris_skipped += 1;
                        }
                    }
                }
            }

            let mag = fracture_audio_magnitude(record);
            audio_candidates.push((idx, record.is_trunk, mag));
            let event = FoliageFractureEvent::from(record.clone());
            io.blowdown.fracture_log.push(event.clone());
            io.blowdown.fracture_events.write(event);
            io.blowdown.totals.fractures_emitted += 1;
        }

        // Prioritize trunk snaps and strongest fractures when forwarding to the break sound bank.
        if audio_candidates.len() > MAX_FRACTURE_AUDIO_PER_FRAME {
            audio_candidates.sort_by(|a, b| {
                b.1.cmp(&a.1)
                    .then_with(|| b.2.total_cmp(&a.2))
                    .then_with(|| a.0.cmp(&b.0))
            });
            audio_candidates.truncate(MAX_FRACTURE_AUDIO_PER_FRAME);
            audio_candidates.sort_by_key(|a| a.0);
        }
        for (idx, _, mag) in audio_candidates {
            let record = &fractures[idx];
            let fx_tag = resolve_fracture_fx_tag(
                &record.species,
                io.blowdown.impact_bank.as_deref(),
                io.blowdown.fx_state.as_deref(),
            );
            io.blowdown.fx_messages.write(DestructionFxMessage(DestructionFx {
                destructible: fracture_destructible_id(record),
                kind: FxKind::BondBreak,
                position: record.position,
                magnitude: mag,
                fx_tag,
                seed: record.seed,
            }));
            io.blowdown.totals.audio_fx_sent += 1;
        }
    }

    // Sync drawable children for both locally spawned and replicated foliage debris bodies.
    let Some(d) = io.destruction.as_deref() else {
        return;
    };
    for (id, inst) in d.world.instances() {
        let asset = inst.asset();
        if asset.pattern_id.as_deref() != Some(FOLIAGE_DEBRIS_PATTERN_ID) {
            continue;
        }
        if io.draws.entries.contains_key(&id) {
            continue;
        }
        let Some(chunk) = asset.chunks.first() else {
            continue;
        };
        let mesh = Arc::new(debris_proxy_mesh(chunk.bounds_min, chunk.bounds_max));
        let material = Arc::new(CpuMaterial::default());
        register_debris_mesh_set(io.meshes.as_deref_mut(), &asset.name, &mesh, &material);
        io.draws.entries.insert(
            id,
            TrackedDebrisDraw {
                asset_name: asset.name.clone(),
                mesh,
                material,
                entity: None,
            },
        );
    }
    let stale: Vec<DestructibleId> = io
        .draws
        .entries
        .keys()
        .copied()
        .filter(|id| d.world.instance(*id).is_none())
        .collect();
    for id in stale {
        if let Some(removed) = io.draws.entries.remove(&id) {
            if let Some(e) = removed.entity {
                io.commands.entity(e).try_despawn();
            }
            if let Some(meshes) = io.meshes.as_deref_mut() {
                meshes.remove(&removed.asset_name);
            }
        }
    }
    for (&id, entry) in &mut io.draws.entries {
        if entry.entity.is_some() {
            continue;
        }
        let Some(root) = d.root_entity(id) else {
            continue;
        };
        let child = io
            .commands
            .spawn((
                MeshRenderer::new(Arc::clone(&entry.mesh), Arc::clone(&entry.material)),
                Transform::default(),
                ChildOf(root),
                DestructionIntactMesh(id),
                FoliageDebrisDraw(id),
            ))
            .id();
        entry.entity = Some(child);
    }
}

/// Most broken plants carried by one [`FoliageBreaksMessage`].
#[cfg(feature = "net")]
pub const MAX_FOLIAGE_BREAK_PLANTS_PER_MESSAGE: usize = 256;

/// Most hidden bones listed for one plant in [`FoliageBreakState`].
#[cfg(feature = "net")]
pub const MAX_FOLIAGE_HIDDEN_BONES: usize = 256;

/// One plant's server-authoritative hidden-bone set (spec 141 § 10.3 / § 13).
#[cfg(feature = "net")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FoliageBreakState {
    /// Replicated entity id if the plant carries a `NetId`.
    pub net_id: Option<NetId>,
    /// Deterministic root-position key (`plant_key`) for statically placed plants.
    pub plant_key: u64,
    /// Sorted indices of hidden (broken-off) bones.
    pub hidden_bones: Vec<u16>,
}

/// Server-to-client reliable-ordered message replicating plant hidden-bone sets (spec 141 § 10.3).
#[cfg(feature = "net")]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FoliageBreaksMessage {
    /// Plants whose hidden-bone set is published by the server.
    pub plants: Vec<FoliageBreakState>,
}

#[cfg(feature = "net")]
impl NetMessage for FoliageBreaksMessage {
    const DIRECTION: Direction = Direction::ToOwner;
}

#[cfg(feature = "net")]
impl ToOwnerMessage for FoliageBreaksMessage {}

#[cfg(feature = "net")]
impl ReplicateCodec for FoliageBreaksMessage {
    fn encode(&self, w: &mut BitWriter, _cx: &CodecContext) {
        w.write_varint(self.plants.len() as u64);
        for plant in &self.plants {
            match plant.net_id {
                Some(id) => {
                    w.write_bool(true);
                    w.write_varint(u64::from(id.0));
                }
                None => w.write_bool(false),
            }
            w.write_bits(plant.plant_key, 64);
            w.write_varint(plant.hidden_bones.len() as u64);
            for &bone in &plant.hidden_bones {
                w.write_varint(u64::from(bone));
            }
        }
    }

    fn decode(r: &mut BitReader, _cx: &CodecContext) -> Result<Self, DecodeError> {
        let count = r.read_len(MAX_FOLIAGE_BREAK_PLANTS_PER_MESSAGE)?;
        if count > r.remaining_bits() / 64 {
            return Err(DecodeError::Invalid(
                "foliage breaks list is longer than its message",
            ));
        }
        let mut plants = Vec::with_capacity(count);
        for _ in 0..count {
            let net_id = if r.read_bool()? {
                let raw = u32::try_from(r.read_varint()?)
                    .map_err(|_| DecodeError::Invalid("foliage break net_id above u32"))?;
                Some(NetId(raw))
            } else {
                None
            };
            let plant_key = r.read_bits(64)?;
            let bone_count = r.read_len(MAX_FOLIAGE_HIDDEN_BONES)?;
            if bone_count > r.remaining_bits() / 8 {
                return Err(DecodeError::Invalid(
                    "foliage hidden bones list is longer than its message",
                ));
            }
            let mut hidden_bones = Vec::with_capacity(bone_count);
            for _ in 0..bone_count {
                let bone = u16::try_from(r.read_varint()?)
                    .map_err(|_| DecodeError::Invalid("foliage hidden bone above u16"))?;
                hidden_bones.push(bone);
            }
            plants.push(FoliageBreakState {
                net_id,
                plant_key,
                hidden_bones,
            });
        }
        Ok(Self { plants })
    }

    fn layout(h: &mut LayoutHasher) {
        h.write_str("regia_framework::foliage_breaks::FoliageBreaksMessage/1");
    }
}

/// Server-side replication state for plant hidden-bone sets (spec 141 § 10.3 / § 13).
#[cfg(feature = "net")]
#[derive(Resource, Debug, Default)]
pub struct FoliageBreaksNet {
    announced: BTreeMap<u64, FoliageBreakState>,
    peers: std::collections::BTreeSet<PeerId>,
}

/// Registers [`FoliageBreaksMessage`] and initializes [`FoliageBreaksNet`] on `world`.
#[cfg(feature = "net")]
pub fn install_foliage_breaks_net(world: &mut World) {
    register_net_message::<FoliageBreaksMessage>(world);
    world.init_resource::<FoliageBreaksNet>();
}

/// Server (`FixedUpdate`, before `NetSet::Send`): replicates changed plant hidden-bone sets to
/// connected peers and sends the full set to newly joined peers.
#[cfg(feature = "net")]
pub fn foliage_breaks_net_server(
    mut state: ResMut<FoliageBreaksNet>,
    runtime: Option<Res<FoliageDynamicsRuntime>>,
    mode: Option<Res<NetMode>>,
    net_ids: Query<&NetId>,
    mut sender: NetSender,
) {
    let mode = mode.as_deref().copied().unwrap_or_default();
    if !mode.is_server() || mode == NetMode::Offline {
        if !state.peers.is_empty() || !state.announced.is_empty() {
            state.peers.clear();
            state.announced.clear();
        }
        return;
    }
    let Some(runtime) = runtime.as_deref() else {
        return;
    };
    let peers = sender.peers();
    state.peers.retain(|p| peers.contains(p));
    let new_peers: Vec<PeerId> = peers
        .iter()
        .copied()
        .filter(|p| !state.peers.contains(p))
        .collect();
    let existing_peers: Vec<PeerId> = state.peers.iter().copied().collect();

    let mut broken_now: BTreeMap<u64, FoliageBreakState> = BTreeMap::new();
    for (entity, plant_key, hidden_bones) in runtime.broken_plants() {
        let net_id = net_ids.get(entity).ok().copied();
        broken_now.insert(
            plant_key,
            FoliageBreakState {
                net_id,
                plant_key,
                hidden_bones,
            },
        );
    }

    let mut changed = Vec::new();
    let cleared_keys: Vec<u64> = state
        .announced
        .keys()
        .copied()
        .filter(|k| !broken_now.contains_key(k))
        .collect();
    for plant_key in cleared_keys {
        if let Some(prev) = state.announced.remove(&plant_key) {
            changed.push(FoliageBreakState {
                net_id: prev.net_id,
                plant_key,
                hidden_bones: Vec::new(),
            });
        }
    }
    for (plant_key, entry) in broken_now {
        if state.announced.get(&plant_key) != Some(&entry) {
            state.announced.insert(plant_key, entry.clone());
            changed.push(entry);
        }
    }

    if !changed.is_empty() && !existing_peers.is_empty() {
        for chunk in changed.chunks(MAX_FOLIAGE_BREAK_PLANTS_PER_MESSAGE) {
            for &peer in &existing_peers {
                let _ = sender.send_session_to_peer(
                    peer,
                    FoliageBreaksMessage {
                        plants: chunk.to_vec(),
                    },
                );
            }
        }
    }

    if !new_peers.is_empty() {
        let all: Vec<FoliageBreakState> = state.announced.values().cloned().collect();
        for peer in new_peers {
            let mut ok = true;
            for chunk in all.chunks(MAX_FOLIAGE_BREAK_PLANTS_PER_MESSAGE) {
                if sender
                    .send_session_to_peer(
                        peer,
                        FoliageBreaksMessage {
                            plants: chunk.to_vec(),
                        },
                    )
                    .is_err()
                {
                    ok = false;
                    break;
                }
            }
            if ok {
                state.peers.insert(peer);
            }
        }
    }
}

/// Client (`FixedUpdate`, after `NetSet::Apply`): disables local storm-break decisions on replicas
/// and applies server-replicated hidden-bone sets to [`FoliageDynamicsRuntime`].
#[cfg(feature = "net")]
pub fn foliage_breaks_net_client(
    mut runtime: Option<ResMut<FoliageDynamicsRuntime>>,
    inbox: Option<Res<NetMessages<FoliageBreaksMessage>>>,
    mode: Option<Res<NetMode>>,
    entities: Query<(Entity, &NetId)>,
) {
    if !mode.as_deref().copied().unwrap_or_default().is_client() {
        return;
    }
    let Some(runtime) = runtime.as_deref_mut() else {
        return;
    };
    runtime.set_authoritative(false);
    let Some(inbox) = inbox.as_deref() else {
        return;
    };
    for received in inbox.iter() {
        for plant in &received.msg.plants {
            let target = plant.net_id.and_then(|want| {
                entities
                    .iter()
                    .find(|(_, id)| **id == want)
                    .map(|(entity, _)| entity)
            });
            runtime.apply_replicated_hidden(target, plant.plant_key, &plant.hidden_bones);
        }
    }
}

/// Registers [`foliage_weather_sync`] after the foliage run time (spec 141 § 10.2-10.3) and, with
/// feature `net`, wires server-to-client replication of plant hidden-bone sets.
#[derive(Default)]
pub struct FoliageWeatherPlugin;

impl Plugin for FoliageWeatherPlugin {
    fn build(&self, app: &mut App) {
        app.add_message::<FoliageFractureEvent>()
            .add_message::<DestructionFxMessage>()
            .init_resource::<FoliageWeatherTotals>()
            .init_resource::<FoliageBlowdownTotals>()
            .init_resource::<FoliageFractureLog>()
            .init_resource::<FoliageDebrisDraws>()
            .add_systems(
                PostUpdate,
                foliage_break_authority.before(update_foliage_dynamics),
            )
            .add_systems(
                PostUpdate,
                foliage_weather_sync
                    .after(update_foliage_dynamics)
                    .after(commit_foliage_blowdown),
            );
        #[cfg(feature = "net")]
        {
            install_foliage_breaks_net(app.world_mut());
            app.add_systems(
                FixedUpdate,
                foliage_breaks_net_client
                    .after(NetSet::Apply)
                    .run_if(resource_exists::<NetNode>),
            )
            .add_systems(
                FixedUpdate,
                foliage_breaks_net_server
                    .after(NetSet::Apply)
                    .before(NetSet::Send)
                    .run_if(resource_exists::<NetNode>),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debris_proxy_mesh_is_non_empty_even_for_flat_bounds() {
        let mesh = debris_proxy_mesh([1.0, 2.0, 3.0], [1.0, 2.0, 3.0]);
        assert_eq!(mesh.vertices.len(), 24);
        assert_eq!(mesh.indices.len(), 36);
        assert!(mesh.vertices.iter().all(|v| v.weights == [0.0; 4]));
    }

    #[cfg(feature = "net")]
    #[test]
    fn foliage_breaks_message_round_trips_and_rejects_hostile_lengths() {
        let msg = FoliageBreaksMessage {
            plants: vec![
                FoliageBreakState {
                    net_id: Some(NetId(42)),
                    plant_key: 0x1234_5678_9abc_def0,
                    hidden_bones: vec![1, 2, 5],
                },
                FoliageBreakState {
                    net_id: None,
                    plant_key: 99,
                    hidden_bones: vec![0],
                },
            ],
        };
        let cx = CodecContext::detached();
        let mut w = BitWriter::new();
        msg.encode(&mut w, &cx);
        let bytes = w.finish();
        let mut r = BitReader::new(&bytes);
        assert_eq!(FoliageBreaksMessage::decode(&mut r, &cx), Ok(msg));

        // Hostile huge plant count.
        let mut bad = BitWriter::new();
        bad.write_varint(u64::MAX);
        let bad_bytes = bad.finish();
        let mut r = BitReader::new(&bad_bytes);
        assert!(FoliageBreaksMessage::decode(&mut r, &cx).is_err());
    }
}
