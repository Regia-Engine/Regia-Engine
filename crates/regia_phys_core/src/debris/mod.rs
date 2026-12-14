// SPDX-License-Identifier: MPL-2.0
//! Deterministic debris: ballistic and rigid tiers behind one API (ADR-14320).
//!
//! Burst tick replay ([`replay`]) also uses the shared floor contract and has explicit historical
//! endpoint or bounded swept collision rules.
//!
//! Two chunk tiers share [`DebrisSystem`], with no second rigid-body solver:
//!
//! - **Ballistic tier** ([`ballistic`]):
//!   - closed-form flight, bounce and rest ([`eval_closed_form`]) as a parameterized family
//!     ([`BallisticParams`], [`BounceRule`], [`BounceHook`]);
//!   - stepped flight with [`ChunkCollide::GroundClampOnly`] via the single step function
//!     [`step_chunk`] generic over [`PoseScalar`] ([`F32Scalar`] and [`FixedScalar`] in mm, mrad
//!     and Q10 velocity per tick).
//! - **Rigid tier** ([`rigid`], [`ChunkCollide::Full`]):
//!   - debris chunks are ordinary dynamic bodies in the Soft Step [`World`] (convex hull, sphere
//!     or capsule shapes, sleeping, bullet flag for small/fast chunks);
//!   - spawn-time overlap resolution ([`SpawnOverlapRule`]) prevents creating any chunk inside
//!     static geometry;
//!   - optional post-step quantize-on-store ([`QuantizeGrid`]) rounds awake chunk poses and
//!     velocities onto an integer grid (e.g. mm, mrad, Q10 velocity per tick) without waking
//!     resting piles;
//!   - count cap and lifetime expiry evict chunks in deterministic order ([`RemovalOrder`]: oldest
//!     first, then ascending [`ChunkId`]).
//!
//! Offline fracture pieces ([`fracture`]) carry plain convex-hull vertex clouds, local poses and
//! mass/density in the versioned `RGFRAC01` binary codec (`fracture-pieces` v1); no runtime
//! fracturing runs here.
//!
//! All state — chunk records, ages, removal queue, quantized poses and the rigid [`World`] —
//! implements [`DetState`] and [`StateHash`].

pub mod ballistic;
pub mod error;
pub mod fixed;
pub mod floor;
pub mod fracture;
pub mod quantize;
pub mod replay;
pub mod rigid;

use crate::body::{BodyDef, BodyType, Material, ShapeDef};
use crate::det_math::DetMath;
use crate::geom::height::GridFrame;
use crate::geom::params::HullParams;
use crate::geom::shape::Shape;
use crate::hash::{Mix, StateHash};
use crate::linalg::{Quaternion, Transform, Vec3};
use crate::state::{DetReader, DetState, DetStateError, DetWriter};
use crate::world::{BodyError, BodyId, World, WorldDef};

pub use ballistic::{
    BallisticParams, BounceContext, BounceHook, BounceResult, BounceRule, ChunkCollide, ClosedFormChunk,
    ClosedFormSample, DebrisFloor, F32Scalar, FixedScalar, FlatFloor, PoseScalar, PoseScalarKind, Q10_ONE,
    Q10_SHIFT, QuadraticDragParams, SteppedChunk, TerrainFloor, eval_closed_form, step_ballistic_velocity,
    step_chunk,
};
pub use ballistic::{ChunkStepRules, step_chunk_with};
pub use fracture::{
    FRACTURE_PIECES_FORMAT_VERSION, FRACTURE_PIECES_MAGIC, FractureDecodeError, FractureEncodeError,
    FractureHull, FractureHullError, FracturePiece, FracturePieces, FractureValidationError, PieceMass,
    fracture_pieces_migration_sources, fracture_pieces_schema_fingerprint,
};
pub use quantize::{
    QuantizeGrid, QuantizedRigidPose, from_grid, quantize_quaternion, quantize_rigid_state, quantize_vec3,
    round_to_grid,
};
pub use rigid::{
    RigidDebrisConfig, SpawnOverlapRule, StaticOverlap, max_static_penetration, query_static_overlap,
    resolve_spawn_overlap, should_use_bullet,
};

/// Monotonically assigned identifier of a debris chunk.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ChunkId(pub u64);

impl StateHash for ChunkId {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(self.0);
    }
}

/// Height-grid cell coordinates reported as modified by terrain edits or a displacement field.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DirtyCell {
    /// World cell column from the grid's low X corner, independent of sample storage mirroring.
    pub col: usize,
    /// World cell row from the grid's low Z corner.
    pub row: usize,
}

/// Whether world `pos` (`x`, `z` read) lies in `cell` on `frame`, edges and corners included.
///
/// Uses the forward grid transform so non-binary spacings share exactly the same edge
/// coordinates as the height grid; an inverse transform can round across an edge.
pub(crate) fn dirty_cell_contains(frame: &GridFrame, cell: DirtyCell, pos: [f32; 3]) -> bool {
    let x0 = frame.origin[0] + cell.col as f32 * frame.spacing;
    let x1 = frame.origin[0] + cell.col.saturating_add(1) as f32 * frame.spacing;
    let z0 = frame.origin[1] + cell.row as f32 * frame.spacing;
    let z1 = frame.origin[1] + cell.row.saturating_add(1) as f32 * frame.spacing;
    pos[0] >= x0 && pos[0] <= x1 && pos[2] >= z0 && pos[2] <= z1
}

/// Deterministic eviction order when enforcing [`DebrisConfig::max_chunks`] or expiring chunks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum RemovalOrder {
    /// Oldest spawn tick first; ties broken by lowest [`ChunkId`].
    #[default]
    OldestThenId,
}

impl RemovalOrder {
    fn tag(self) -> u32 {
        match self {
            Self::OldestThenId => 0,
        }
    }

    fn from_tag(tag: u32) -> Result<Self, DetStateError> {
        match tag {
            0 => Ok(Self::OldestThenId),
            v => Err(DetStateError::bad_value(format_args!("RemovalOrder tag {v}"))),
        }
    }
}

impl StateHash for RemovalOrder {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(u64::from(self.tag()));
    }
}

/// Entry in [`DebrisSystem`]'s persisted removal queue (ordered by eviction priority).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct RemovalEntry {
    /// Simulation tick when the chunk was spawned.
    pub spawn_tick: u64,
    /// Unique chunk identifier (tie-breaker).
    pub id: ChunkId,
}

impl StateHash for RemovalEntry {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(self.spawn_tick);
        self.id.hash_into(mix);
    }
}

/// System-wide deterministic debris configuration.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DebrisConfig {
    /// Maximum live chunks across the system (`0` = unlimited).
    pub max_chunks: usize,
    /// Default lifetime in seconds (`<= 0` or non-finite = infinite).
    pub default_lifetime: f32,
    /// Eviction order for count-cap removal.
    pub removal_order: RemovalOrder,
    /// Ballistic tier parameters (closed-form and stepped).
    pub ballistic: BallisticParams,
    /// Rigid tier parameters (`ChunkCollide::Full`).
    pub rigid: RigidDebrisConfig,
    /// Step size (seconds) used when converting initial velocities for [`PoseScalarKind::Fixed`].
    pub nominal_dt: f32,
}

impl Default for DebrisConfig {
    fn default() -> Self {
        Self {
            max_chunks: 512,
            default_lifetime: 20.0,
            removal_order: RemovalOrder::OldestThenId,
            ballistic: BallisticParams::REGIA,
            rigid: RigidDebrisConfig::default(),
            nominal_dt: 1.0 / 60.0,
        }
    }
}

impl DebrisConfig {
    fn save(&self, w: &mut DetWriter) {
        w.u64(self.max_chunks as u64);
        w.f32(self.default_lifetime);
        w.u32(self.removal_order.tag());
        self.ballistic.save(w);
        self.rigid.save(w);
        w.f32(self.nominal_dt);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            max_chunks: r.u64()? as usize,
            default_lifetime: r.f32()?,
            removal_order: RemovalOrder::from_tag(r.u32()?)?,
            ballistic: BallisticParams::load(r)?,
            rigid: RigidDebrisConfig::load(r)?,
            nominal_dt: r.f32()?,
        })
    }
}

impl StateHash for DebrisConfig {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(self.max_chunks as u64);
        mix.f32(self.default_lifetime);
        self.removal_order.hash_into(mix);
        self.ballistic.hash_into(mix);
        self.rigid.hash_into(mix);
        mix.f32(self.nominal_dt);
    }
}

/// Which tier and scalar mode a spawned chunk uses.
#[derive(Clone, Debug, PartialEq)]
pub enum ChunkKindSpec {
    /// Ballistic closed-form chunk evaluated as a pure function of elapsed time.
    BallisticClosedForm {
        /// Vertical half-extent above the rest floor (meters).
        half_height: f32,
        /// Spawn draw seed tag.
        seed: u64,
    },
    /// Stepped ballistic chunk with [`ChunkCollide::GroundClampOnly`] in `f32` or integer `Fixed`.
    BallisticStepped {
        /// `F32` or `Fixed` (mm, mrad, Q10 velocity per tick).
        scalar: PoseScalarKind,
        /// Vertical half-extent above the rest floor (meters).
        half_height: f32,
    },
    /// Rigid body in the Soft Step [`World`] ([`ChunkCollide::Full`]).
    Rigid {
        /// Collision shape in body coordinates.
        shape: Box<Shape>,
        /// Material density (kg/m³).
        density: f32,
        /// Surface properties.
        material: Material,
    },
}

impl ChunkKindSpec {
    /// Construct a [`ChunkKindSpec::Rigid`] without manual boxing.
    #[must_use]
    pub fn rigid(shape: Shape, density: f32, material: Material) -> Self {
        Self::Rigid {
            shape: Box::new(shape),
            density,
            material,
        }
    }
}

/// Parameters to spawn one debris chunk through [`DebrisSystem::spawn_chunk`].
#[derive(Clone, Debug, PartialEq)]
pub struct SpawnChunkRequest {
    /// Initial world position (meters).
    pub position: Vec3,
    /// Initial world orientation (unit quaternion for rigid; Euler-like rad vector for ballistic).
    pub rotation: Quaternion,
    /// Initial orientation angles `[rx, ry, rz]` (rad) for ballistic chunks.
    pub orientation_rad: [f32; 3],
    /// Initial linear velocity (m/s).
    pub linear_velocity: Vec3,
    /// Initial angular velocity (rad/s).
    pub angular_velocity: Vec3,
    /// Override lifetime in seconds (`None` uses [`DebrisConfig::default_lifetime`]).
    pub lifetime: Option<f32>,
    /// Tier and shape specification.
    pub kind: ChunkKindSpec,
}

/// Outcome of [`DebrisSystem::spawn_chunk`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpawnOutcome {
    /// Chunk was spawned with this identifier.
    Spawned(ChunkId),
    /// Rigid chunk overlapped static geometry and was dropped by [`SpawnOverlapRule`].
    DroppedOverlap,
    /// Rigid body definition was rejected by [`World::create_body`].
    InvalidBody(BodyError),
}

/// Per-tier live state stored in a [`ChunkRecord`].
#[derive(Clone, Debug, PartialEq)]
pub enum ChunkState {
    /// Closed-form ballistic spawn draws.
    ClosedForm(ClosedFormChunk),
    /// Stepped ballistic chunk in Strict `f32`.
    SteppedF32(SteppedChunk<F32Scalar>),
    /// Stepped ballistic chunk in integer fixed-point (`mm`, `mrad`, Q10).
    SteppedFixed(SteppedChunk<FixedScalar>),
    /// Rigid body in the Soft Step [`World`].
    Rigid {
        /// Body handle in [`DebrisSystem::world`].
        body_id: BodyId,
        /// Vertical half-extent (meters), cached for dirty-cell / floor queries.
        half_height: f32,
        /// Last quantized grid state when [`RigidDebrisConfig::quantize`] is enabled.
        quantized: Option<QuantizedRigidPose>,
    },
}

impl ChunkState {
    fn save(&self, w: &mut DetWriter) {
        match self {
            Self::ClosedForm(c) => {
                w.u32(0);
                c.save(w);
            }
            Self::SteppedF32(c) => {
                w.u32(1);
                c.save(w);
            }
            Self::SteppedFixed(c) => {
                w.u32(2);
                c.save(w);
            }
            Self::Rigid {
                body_id,
                half_height,
                quantized,
            } => {
                w.u32(3);
                w.u32(body_id.index() as u32);
                w.f32(*half_height);
                match quantized {
                    None => w.bool(false),
                    Some(q) => {
                        w.bool(true);
                        q.save(w);
                    }
                }
            }
        }
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        match r.u32()? {
            0 => Ok(Self::ClosedForm(ClosedFormChunk::load(r)?)),
            1 => Ok(Self::SteppedF32(SteppedChunk::<F32Scalar>::load(r)?)),
            2 => Ok(Self::SteppedFixed(SteppedChunk::<FixedScalar>::load(r)?)),
            3 => {
                let raw_idx = r.u32()? as usize;
                let half_height = r.f32()?;
                let quantized = if r.bool()? {
                    Some(QuantizedRigidPose::load(r)?)
                } else {
                    None
                };
                // Reconstruct BodyId via World's index convention; validated against World on load.
                Ok(Self::Rigid {
                    body_id: body_id_from_index(raw_idx),
                    half_height,
                    quantized,
                })
            }
            v => Err(DetStateError::bad_value(format_args!("ChunkState tag {v}"))),
        }
    }
}

impl StateHash for ChunkState {
    fn hash_into(&self, mix: &mut Mix) {
        match self {
            Self::ClosedForm(c) => {
                mix.u64(0);
                c.hash_into(mix);
            }
            Self::SteppedF32(c) => {
                mix.u64(1);
                c.hash_into(mix);
            }
            Self::SteppedFixed(c) => {
                mix.u64(2);
                c.hash_into(mix);
            }
            Self::Rigid {
                body_id,
                half_height,
                quantized,
            } => {
                mix.u64(3);
                mix.u64(body_id.index() as u64);
                mix.f32(*half_height);
                quantized.hash_into(mix);
            }
        }
    }
}

/// Stored record for one active debris chunk.
#[derive(Clone, Debug, PartialEq)]
pub struct ChunkRecord {
    /// Unique chunk identifier.
    pub id: ChunkId,
    /// Simulation tick when spawned.
    pub spawn_tick: u64,
    /// Number of ticks stepped since spawn.
    pub age_ticks: u64,
    /// Elapsed simulated time in seconds since spawn, saturating at `f32::MAX`.
    pub age_s: f32,
    /// Expiry lifetime in seconds (`<= 0` or non-finite = infinite).
    pub lifetime_s: f32,
    /// Tier-specific state.
    pub state: ChunkState,
}

impl ChunkRecord {
    fn save(&self, w: &mut DetWriter) {
        w.u64(self.id.0);
        w.u64(self.spawn_tick);
        w.u64(self.age_ticks);
        w.f32(self.age_s);
        w.f32(self.lifetime_s);
        self.state.save(w);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            id: ChunkId(r.u64()?),
            spawn_tick: r.u64()?,
            age_ticks: r.u64()?,
            age_s: r.f32()?,
            lifetime_s: r.f32()?,
            state: ChunkState::load(r)?,
        })
    }
}

impl StateHash for ChunkRecord {
    fn hash_into(&self, mix: &mut Mix) {
        self.id.hash_into(mix);
        mix.u64(self.spawn_tick);
        mix.u64(self.age_ticks);
        mix.f32(self.age_s);
        mix.f32(self.lifetime_s);
        self.state.hash_into(mix);
    }
}

/// Unified pose snapshot returned by [`DebrisSystem::query_chunk_pose`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChunkPoseView {
    /// World position (meters).
    pub position: Vec3,
    /// World orientation (unit quaternion; identity for ballistic chunks unless converted).
    pub rotation: Quaternion,
    /// Orientation angles `[rx, ry, rz]` (rad) for ballistic chunks (zero for rigid).
    pub orientation_rad: [f32; 3],
    /// Linear velocity (m/s).
    pub linear_velocity: Vec3,
    /// Whether the chunk is currently resting / asleep.
    pub resting: bool,
    /// Active collision tier for this chunk.
    pub collide: ChunkCollide,
}

/// Per-step counters returned by [`DebrisSystem::step`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DebrisStepStats {
    /// Total active chunks after the step.
    pub active_chunks: usize,
    /// Active rigid chunks currently awake.
    pub awake_rigid: usize,
    /// Active rigid chunks currently asleep.
    pub sleeping_rigid: usize,
    /// Number of chunks removed (by lifetime expiry) during this step.
    pub expired_this_step: usize,
}

/// Unified deterministic debris manager owning both the ballistic tier and the Soft Step rigid
/// [`World`].
#[derive(Clone, Debug)]
pub struct DebrisSystem {
    config: DebrisConfig,
    world: World,
    tick: u64,
    next_chunk_id: u64,
    chunks: Vec<ChunkRecord>,
    removal_queue: Vec<RemovalEntry>,
    last_removed: Vec<ChunkId>,
}

impl DebrisSystem {
    /// Create a new empty debris system with `world_def` and `config`.
    #[must_use]
    pub fn new(world_def: WorldDef, config: DebrisConfig) -> Self {
        Self {
            config,
            world: World::new(world_def),
            tick: 0,
            next_chunk_id: 1,
            chunks: Vec::new(),
            removal_queue: Vec::new(),
            last_removed: Vec::new(),
        }
    }

    /// Read the system configuration.
    #[must_use]
    pub fn config(&self) -> &DebrisConfig {
        &self.config
    }

    /// Update the system configuration (takes effect on subsequent spawns and steps).
    pub fn set_config(&mut self, config: DebrisConfig) {
        self.config = config;
    }

    /// Read the Soft Step solver world holding static geometry and rigid debris bodies.
    #[must_use]
    pub fn world(&self) -> &World {
        &self.world
    }

    /// Mutably access the Soft Step solver world (for adding static geometry or non-debris bodies).
    pub fn world_mut(&mut self) -> &mut World {
        &mut self.world
    }

    /// Current simulation tick counter.
    #[must_use]
    pub fn tick(&self) -> u64 {
        self.tick
    }

    /// Active chunk records, always in ascending [`ChunkId`] order.
    #[must_use]
    pub fn chunks(&self) -> &[ChunkRecord] {
        &self.chunks
    }

    /// Active chunk count.
    #[must_use]
    pub fn active_count(&self) -> usize {
        self.chunks.len()
    }

    /// Current deterministic eviction queue (oldest first, then ascending [`ChunkId`]).
    #[must_use]
    pub fn removal_queue(&self) -> &[RemovalEntry] {
        &self.removal_queue
    }

    /// Chunk IDs removed in the current tick, in removal order. Each step clears this list;
    /// spawn evictions and explicit removals append until the next step.
    #[must_use]
    pub fn last_removed(&self) -> &[ChunkId] {
        &self.last_removed
    }

    /// Number of active rigid chunks that are awake in [`Self::world`].
    #[must_use]
    pub fn awake_rigid_count(&self) -> usize {
        self.chunks
            .iter()
            .filter(|c| match c.state {
                ChunkState::Rigid { body_id, .. } => self.world.is_awake(body_id),
                _ => false,
            })
            .count()
    }

    /// Number of active rigid chunks that are asleep in [`Self::world`].
    #[must_use]
    pub fn sleeping_rigid_count(&self) -> usize {
        self.chunks
            .iter()
            .filter(|c| match c.state {
                ChunkState::Rigid { body_id, .. } => {
                    self.world.is_alive(body_id) && !self.world.is_awake(body_id)
                }
                _ => false,
            })
            .count()
    }

    /// Spawn one debris chunk through the unified API.
    ///
    /// For [`ChunkKindSpec::Rigid`], runs the spawn-time static overlap query first; if the rule
    /// drops the chunk, no existing chunk is evicted and [`SpawnOutcome::DroppedOverlap`] is
    /// returned. Otherwise enforces [`DebrisConfig::max_chunks`] in [`DebrisConfig::removal_order`]
    /// before inserting the new chunk.
    pub fn spawn_chunk<M: DetMath>(&mut self, req: SpawnChunkRequest, math: &M) -> SpawnOutcome {
        if !req.position.is_finite()
            || !req.rotation.v.is_finite()
            || !req.rotation.s.is_finite()
            || !req.linear_velocity.is_finite()
            || !req.angular_velocity.is_finite()
            || !req.orientation_rad.iter().all(|v| v.is_finite())
            || match &req.kind {
                ChunkKindSpec::BallisticClosedForm { half_height, .. }
                | ChunkKindSpec::BallisticStepped { half_height, .. } => {
                    !half_height.is_finite() || *half_height < 0.0
                }
                ChunkKindSpec::Rigid { material, .. } => {
                    !material.friction.is_finite()
                        || material.friction < 0.0
                        || !material.restitution.is_finite()
                        || !(0.0..=1.0).contains(&material.restitution)
                        || !material.rolling_resistance.is_finite()
                        || material.rolling_resistance < 0.0
                        || !material.tangent_velocity.is_finite()
                }
            }
        {
            return SpawnOutcome::InvalidBody(BodyError::InvalidDefinition);
        }
        let lifetime_s = req.lifetime.unwrap_or(self.config.default_lifetime);

        // Pre-validate rigid spawn overlap before evicting any existing chunk.
        let rigid_prepared = match &req.kind {
            ChunkKindSpec::Rigid {
                shape,
                density,
                material,
            } => {
                let initial_xf = Transform::new(req.position, req.rotation.normalize());
                let Some(resolved_xf) =
                    resolve_spawn_overlap(&self.world, shape, initial_xf, &self.config.rigid.spawn_overlap)
                else {
                    return SpawnOutcome::DroppedOverlap;
                };
                let mut shape_def = ShapeDef::new((**shape).clone());
                shape_def.density = *density;
                shape_def.material = *material;
                let mut body_def = BodyDef::new(BodyType::Dynamic, resolved_xf.p, shape_def);
                body_def.rotation = resolved_xf.q;
                body_def.linear_velocity = req.linear_velocity;
                body_def.angular_velocity = req.angular_velocity;
                body_def.linear_damping = self.config.rigid.linear_damping;
                body_def.angular_damping = self.config.rigid.angular_damping;
                body_def.sleep_threshold = self.config.rigid.sleep_threshold;
                body_def.enable_sleep = true;
                body_def.continuous = should_use_bullet(shape, req.linear_velocity, &self.config.rigid);
                let (_, ext) = shape.extent(Vec3::ZERO);
                Some((body_def, ext.y))
            }
            _ => None,
        };

        let id = ChunkId(self.next_chunk_id);
        let state = match (req.kind, rigid_prepared) {
            (ChunkKindSpec::Rigid { .. }, Some((body_def, half_height))) => {
                let body_id = match self.world.create_body(&body_def) {
                    Ok(bid) => bid,
                    Err(e) => return SpawnOutcome::InvalidBody(e),
                };
                let quantized = if let Some(grid) = self.config.rigid.quantize {
                    if grid.is_valid() {
                        let (qp, xf_q, v_q, w_q) = quantize_rigid_state(
                            self.world.transform(body_id),
                            self.world.linear_velocity(body_id),
                            self.world.angular_velocity(body_id),
                            &grid,
                            math,
                        );
                        self.world
                            .write_quantized_state(body_id, xf_q.p, xf_q.q, v_q, w_q, false);
                        Some(qp)
                    } else {
                        None
                    }
                } else {
                    None
                };
                ChunkState::Rigid {
                    body_id,
                    half_height,
                    quantized,
                }
            }
            (ChunkKindSpec::BallisticClosedForm { half_height, seed }, None) => {
                ChunkState::ClosedForm(ClosedFormChunk {
                    origin: req.position.to_array(),
                    velocity: req.linear_velocity.to_array(),
                    orientation: req.orientation_rad,
                    angular_velocity: req.angular_velocity.to_array(),
                    half_height,
                    seed,
                })
            }
            (ChunkKindSpec::BallisticStepped { scalar, half_height }, None) => {
                let dt = self.config.nominal_dt;
                match scalar {
                    PoseScalarKind::F32 => ChunkState::SteppedF32(SteppedChunk::<F32Scalar>::from_si(
                        req.position.to_array(),
                        req.orientation_rad,
                        req.linear_velocity.to_array(),
                        req.angular_velocity.to_array(),
                        half_height,
                        dt,
                    )),
                    PoseScalarKind::Fixed => ChunkState::SteppedFixed(SteppedChunk::<FixedScalar>::from_si(
                        req.position.to_array(),
                        req.orientation_rad,
                        req.linear_velocity.to_array(),
                        req.angular_velocity.to_array(),
                        half_height,
                        dt,
                    )),
                }
            }
            _ => return SpawnOutcome::InvalidBody(BodyError::InvalidDefinition),
        };

        // Failed body creation must not evict a live chunk.
        self.enforce_cap_for_incoming(1);
        self.next_chunk_id += 1;
        let record = ChunkRecord {
            id,
            spawn_tick: self.tick,
            age_ticks: 0,
            age_s: 0.0,
            lifetime_s,
            state,
        };
        self.chunks.push(record);
        self.removal_queue.push(RemovalEntry {
            spawn_tick: self.tick,
            id,
        });
        // Keep queue ordered by (spawn_tick, id) ascending.
        self.removal_queue.sort_unstable();
        SpawnOutcome::Spawned(id)
    }

    /// Spawn every piece of an offline-cut [`FracturePieces`] set at `parent_pose` with optional
    /// parent linear velocity and outward impulse speed `burst_speed` (m/s).
    ///
    /// Returns one [`SpawnOutcome`] per piece in author order.
    pub fn spawn_fracture_pieces<M: DetMath>(
        &mut self,
        pieces: &FracturePieces,
        parent_pose: Transform,
        parent_velocity: Vec3,
        burst_speed: f32,
        hull_params: &HullParams,
        math: &M,
    ) -> Vec<SpawnOutcome> {
        let mut outcomes = Vec::with_capacity(pieces.pieces.len());
        for piece in &pieces.pieces {
            let Ok((hull, density)) = piece.to_runtime_hull(hull_params) else {
                outcomes.push(SpawnOutcome::InvalidBody(BodyError::InvalidDefinition));
                continue;
            };
            let world_pose = piece.world_transform(parent_pose);
            let local_offset = Vec3::new(
                piece.local_position[0],
                piece.local_position[1],
                piece.local_position[2],
            );
            let outward = parent_pose.q.rotate(local_offset).normalize();
            let vel = parent_velocity + outward.scale(burst_speed);
            let req = SpawnChunkRequest {
                position: world_pose.p,
                rotation: world_pose.q,
                orientation_rad: [0.0, 0.0, 0.0],
                linear_velocity: vel,
                angular_velocity: Vec3::ZERO,
                lifetime: None,
                kind: ChunkKindSpec::rigid(
                    Shape::Hull(hull),
                    density,
                    Material {
                        friction: piece.friction,
                        restitution: piece.restitution,
                        ..Material::default()
                    },
                ),
            };
            outcomes.push(self.spawn_chunk(req, math));
        }
        outcomes
    }

    /// Advance the debris system by `dt` seconds.
    ///
    /// Steps the Soft Step [`World`], applies post-step quantize-on-store to awake rigid chunks
    /// when configured, steps all stepped ballistic chunks via [`step_chunk`], ages all chunks,
    /// and expires any chunks past their lifetime in deterministic removal order.
    pub fn step<M: DetMath>(&mut self, dt: f32, floor: &dyn DebrisFloor, math: &M) -> DebrisStepStats {
        let _span = tracing::trace_span!("phys_core.debris.step").entered();
        let _fp_report = self.world.def().mode.enter_step();
        self.last_removed.clear();
        self.tick += 1;

        self.world.step(dt);

        let quantize = self.config.rigid.quantize.filter(|g| g.is_valid());
        let ballistic_params = self.config.ballistic;
        let mut expired: Vec<RemovalEntry> = Vec::new();

        for chunk in &mut self.chunks {
            chunk.age_ticks += 1;
            if dt.is_finite() && dt > 0.0 {
                let age_s = chunk.age_s + dt;
                chunk.age_s = if age_s.is_finite() { age_s } else { f32::MAX };
            }
            match &mut chunk.state {
                ChunkState::ClosedForm(_) => {}
                ChunkState::SteppedF32(c) => {
                    step_chunk(c, &ballistic_params, dt, floor);
                }
                ChunkState::SteppedFixed(c) => {
                    step_chunk(c, &ballistic_params, dt, floor);
                }
                ChunkState::Rigid {
                    body_id, quantized, ..
                } => {
                    if let Some(grid) = quantize
                        && self.world.is_alive(*body_id)
                    {
                        if self.world.is_awake(*body_id) {
                            let (qp, xf_q, v_q, w_q) = quantize_rigid_state(
                                self.world.transform(*body_id),
                                self.world.linear_velocity(*body_id),
                                self.world.angular_velocity(*body_id),
                                &grid,
                                math,
                            );
                            self.world
                                .write_quantized_state(*body_id, xf_q.p, xf_q.q, v_q, w_q, false);
                            *quantized = Some(qp);
                        } else {
                            let needs_final_snap =
                                quantized.is_none_or(|q| q.lin_vel != [0, 0, 0] || q.ang_vel != [0, 0, 0]);
                            if needs_final_snap {
                                let (qp, xf_q, _, _) = quantize_rigid_state(
                                    self.world.transform(*body_id),
                                    Vec3::ZERO,
                                    Vec3::ZERO,
                                    &grid,
                                    math,
                                );
                                self.world.write_quantized_state(
                                    *body_id,
                                    xf_q.p,
                                    xf_q.q,
                                    Vec3::ZERO,
                                    Vec3::ZERO,
                                    true,
                                );
                                *quantized = Some(qp);
                            }
                        }
                    }
                }
            }

            if chunk.lifetime_s.is_finite() && chunk.lifetime_s > 0.0 && chunk.age_s >= chunk.lifetime_s {
                expired.push(RemovalEntry {
                    spawn_tick: chunk.spawn_tick,
                    id: chunk.id,
                });
            }
        }

        expired.sort_unstable();
        for entry in &expired {
            self.remove_chunk_by_id(entry.id);
        }

        DebrisStepStats {
            active_chunks: self.chunks.len(),
            awake_rigid: self.awake_rigid_count(),
            sleeping_rigid: self.sleeping_rigid_count(),
            expired_this_step: expired.len(),
        }
    }

    /// Re-settle resting chunks whose world `(x, z)` lies inside any cell of `dirty_cells` on
    /// `frame`: wakes sleeping rigid bodies in [`Self::world`] and clears `resting` on stepped
    /// ballistic chunks so they re-query [`DebrisFloor::rest_floor`] on the next step.
    ///
    /// A position on a cell edge or corner belongs to every adjacent cell. Cell indices count
    /// from the low world corner even when `frame.mirror_x` reverses stored sample columns.
    /// Returns the number of chunks woken.
    pub fn notify_dirty_cells(&mut self, dirty_cells: &[DirtyCell], frame: &GridFrame) -> usize {
        let _span = tracing::trace_span!("phys_core.debris.resettle").entered();
        if dirty_cells.is_empty() || !frame.spacing.is_finite() || frame.spacing <= 0.0 {
            return 0;
        }
        let mut woken = 0usize;
        for chunk in &mut self.chunks {
            let pos = match &chunk.state {
                ChunkState::ClosedForm(_) => continue,
                ChunkState::SteppedF32(c) => {
                    if !c.resting {
                        continue;
                    }
                    c.position_m()
                }
                ChunkState::SteppedFixed(c) => {
                    if !c.resting {
                        continue;
                    }
                    c.position_m()
                }
                ChunkState::Rigid { body_id, .. } => {
                    if !self.world.is_alive(*body_id) || self.world.is_awake(*body_id) {
                        continue;
                    }
                    self.world.position(*body_id).to_array()
                }
            };

            let hit = dirty_cells.iter().any(|dc| dirty_cell_contains(frame, *dc, pos));
            if !hit {
                continue;
            }
            match &mut chunk.state {
                ChunkState::SteppedF32(c) => {
                    c.wake_for_resettle();
                    woken += 1;
                }
                ChunkState::SteppedFixed(c) => {
                    c.wake_for_resettle();
                    woken += 1;
                }
                ChunkState::Rigid { body_id, .. } => {
                    self.world.wake_body(*body_id);
                    woken += 1;
                }
                ChunkState::ClosedForm(_) => {}
            }
        }
        woken
    }

    /// Query the current world pose of chunk `id` across any tier.
    ///
    /// Analytical evaluation requires round-to-nearest and gradual underflow on entry, just
    /// like the standalone ballistic helpers. The caller and floor hook preserve those controls.
    #[must_use]
    pub fn query_chunk_pose<M: DetMath>(
        &self,
        id: ChunkId,
        floor: &dyn DebrisFloor,
        math: &M,
    ) -> Option<ChunkPoseView> {
        let idx = self.chunks.binary_search_by_key(&id, |c| c.id).ok()?;
        let chunk = &self.chunks[idx];
        Some(match &chunk.state {
            ChunkState::ClosedForm(c) => {
                let s = eval_closed_form(c, chunk.age_s, &self.config.ballistic, floor, math);
                ChunkPoseView {
                    position: Vec3::new(s.position[0], s.position[1], s.position[2]),
                    rotation: Quaternion::IDENTITY,
                    orientation_rad: s.orientation,
                    linear_velocity: Vec3::new(s.velocity[0], s.velocity[1], s.velocity[2]),
                    resting: s.resting,
                    collide: ChunkCollide::GroundClampOnly,
                }
            }
            ChunkState::SteppedF32(c) => {
                let p = c.position_m();
                let v = c.velocity_m_s(self.config.nominal_dt);
                ChunkPoseView {
                    position: Vec3::new(p[0], p[1], p[2]),
                    rotation: Quaternion::IDENTITY,
                    orientation_rad: c.orientation_rad(),
                    linear_velocity: Vec3::new(v[0], v[1], v[2]),
                    resting: c.resting,
                    collide: ChunkCollide::GroundClampOnly,
                }
            }
            ChunkState::SteppedFixed(c) => {
                let p = c.position_m();
                let v = c.velocity_m_s(self.config.nominal_dt);
                ChunkPoseView {
                    position: Vec3::new(p[0], p[1], p[2]),
                    rotation: Quaternion::IDENTITY,
                    orientation_rad: c.orientation_rad(),
                    linear_velocity: Vec3::new(v[0], v[1], v[2]),
                    resting: c.resting,
                    collide: ChunkCollide::GroundClampOnly,
                }
            }
            ChunkState::Rigid { body_id, .. } => ChunkPoseView {
                position: self.world.position(*body_id),
                rotation: self.world.rotation(*body_id),
                orientation_rad: [0.0, 0.0, 0.0],
                linear_velocity: self.world.linear_velocity(*body_id),
                resting: !self.world.is_awake(*body_id),
                collide: ChunkCollide::Full,
            },
        })
    }

    /// Deepest penetration (positive meters, `0.0` if separated) across all active rigid chunks
    /// against every static body in [`Self::world`].
    #[must_use]
    pub fn max_rigid_static_penetration(&self) -> f32 {
        let mut worst = 0.0f32;
        for chunk in &self.chunks {
            if let ChunkState::Rigid { body_id, .. } = chunk.state {
                let pen = max_static_penetration(&self.world, body_id);
                if pen > worst {
                    worst = pen;
                }
            }
        }
        worst
    }

    /// Explicitly remove a chunk by [`ChunkId`]. Returns `true` if found and removed.
    pub fn remove_chunk(&mut self, id: ChunkId) -> bool {
        self.remove_chunk_by_id(id)
    }

    fn enforce_cap_for_incoming(&mut self, incoming: usize) {
        if self.config.max_chunks == 0 {
            return;
        }
        while self.chunks.len().saturating_add(incoming) > self.config.max_chunks {
            let Some(victim) = self.removal_queue.first().copied() else {
                break;
            };
            self.remove_chunk_by_id(victim.id);
        }
    }

    fn remove_chunk_by_id(&mut self, id: ChunkId) -> bool {
        let Ok(idx) = self.chunks.binary_search_by_key(&id, |c| c.id) else {
            return false;
        };
        let removed = self.chunks.remove(idx);
        if let ChunkState::Rigid { body_id, .. } = removed.state {
            self.world.destroy_body(body_id);
        }
        if let Some(qidx) = self.removal_queue.iter().position(|e| e.id == id) {
            self.removal_queue.remove(qidx);
        }
        self.last_removed.push(id);
        true
    }
}

/// Reconstruct a [`BodyId`] from its serialized creation-order index.
///
/// `BodyId` wraps an `i32` index; `World` allocates indices sequentially from `0`, so we look up
/// the matching handle via [`World`]'s public API during snapshot load.
fn body_id_from_index(idx: usize) -> BodyId {
    // Reconstructed during DebrisSystem::load by mapping through the loaded World's body count.
    // Stored temporarily via crate-internal helper on BodyId.
    BodyId::from_raw(idx as i32)
}

impl StateHash for DebrisSystem {
    fn hash_into(&self, mix: &mut Mix) {
        self.config.hash_into(mix);
        self.world.hash_into(mix);
        mix.u64(self.tick);
        mix.u64(self.next_chunk_id);
        self.chunks.hash_into(mix);
        self.removal_queue.hash_into(mix);
        self.last_removed.hash_into(mix);
    }
}

impl DetState for DebrisSystem {
    const STATE_TAG: [u8; 8] = *b"detdeb01";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        self.config.save(w);
        self.world.save(w);
        w.u64(self.tick);
        w.u64(self.next_chunk_id);
        w.seq(&self.chunks, |w, c| c.save(w));
        w.seq(&self.removal_queue, |w, e| {
            w.u64(e.spawn_tick);
            w.u64(e.id.0);
        });
        w.seq(&self.last_removed, |w, id| w.u64(id.0));
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let config = DebrisConfig::load(r)?;
        let world = World::load(r)?;
        let tick = r.u64()?;
        let next_chunk_id = r.u64()?;
        let chunks = r.seq(ChunkRecord::load)?;
        let removal_queue = r.seq(|r| {
            Ok(RemovalEntry {
                spawn_tick: r.u64()?,
                id: ChunkId(r.u64()?),
            })
        })?;
        let last_removed = r.seq(|r| Ok(ChunkId(r.u64()?)))?;
        if next_chunk_id == 0
            || chunks.windows(2).any(|w| w[0].id >= w[1].id)
            || chunks
                .iter()
                .any(|c| c.id.0 == 0 || c.id.0 >= next_chunk_id || c.spawn_tick > tick)
        {
            return Err(DetStateError::bad_value(
                "invalid debris chunk ordering or identifier",
            ));
        }
        let mut expected_queue: Vec<_> = chunks
            .iter()
            .map(|c| RemovalEntry {
                spawn_tick: c.spawn_tick,
                id: c.id,
            })
            .collect();
        expected_queue.sort_unstable();
        if removal_queue != expected_queue {
            return Err(DetStateError::bad_value(
                "debris removal queue does not match live chunks",
            ));
        }
        // Each rigid chunk owns one live dynamic body, never static geometry or another chunk.
        let mut rigid_body_ids = Vec::new();
        for chunk in &chunks {
            if let ChunkState::Rigid { body_id, .. } = chunk.state {
                if !world.is_alive(body_id) || world.body_type(body_id) != BodyType::Dynamic {
                    return Err(DetStateError::bad_value(
                        "rigid debris chunk must reference a live dynamic body",
                    ));
                }
                rigid_body_ids.push(body_id.index());
            }
        }
        rigid_body_ids.sort_unstable();
        if rigid_body_ids.windows(2).any(|w| w[0] == w[1]) {
            return Err(DetStateError::bad_value("rigid debris chunks share a body"));
        }
        Ok(Self {
            config,
            world,
            tick,
            next_chunk_id,
            chunks,
            removal_queue,
            last_removed,
        })
    }
}

/// Tick replay parameters, persistent descriptors, and evaluation entry points.
pub use replay::{
    DebrisBurst, DebrisParams, DebrisPiece, DebrisState, RestContext, RestRule, debris_draws, tick_replay_at,
    tick_replay_at_mode,
};

/// Typed replay-domain and work-budget failure.
pub use error::DebrisError;
/// Shared swept floor adapters and hit types.
pub use floor::{DebrisFloorSample, DebrisHit, FloorQueryAdapter, PlaneFloor, triangle_sweep};

#[cfg(test)]
mod review_tests;
