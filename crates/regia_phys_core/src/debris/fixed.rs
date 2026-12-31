// SPDX-License-Identifier: MPL-2.0
//! The integer debris rule set: the `Fixed` pose arm of the one stepped debris core
//! ([`super::ballistic::step_chunk_with`]) with whole-millimeter positions, milliradian
//! orientations and Q-scaled per-tick velocities (ADR-14925).
//!
//! # Units
//!
//! - position and half extents in millimeters (`i32`);
//! - orientation in milliradians (`i32`), wrapping;
//! - linear velocity in mm/tick scaled by [`FixedDebrisParams::q`] (`1024` = 1 mm/tick under the
//!   fixture);
//! - angular velocity in mrad/tick scaled by the same `q`.
//!
//! # One step ([`step_fixed_chunk`], `ChunkCollide::GroundClampOnly`)
//!
//! 1. A settled chunk does not move.
//! 2. Gravity is rounded once to whole mm/s² (`round(g * 1000)`, a non-finite `g` uses
//!    [`FixedDebrisParams::fallback_gravity_m_s2`]), scaled to `q`-mm/tick² with truncating
//!    division by `tick_hz²` (saturating), and subtracted from the vertical velocity (saturating).
//! 3. Each axis moves by `velocity / q` (truncating; saturating add) and turns by `spin / q`
//!    (truncating; wrapping add).
//! 4. The floor is `DebrisFloor::rest_floor` sampled at the chunk's position *before* step 3,
//!    converted with [`m_to_mm`] (a non-finite height reads as 0), plus `max(half_y, 0)`.
//! 5. Above the floor: the settle counter resets and the step ends. Otherwise the chunk is placed on
//!    the floor; a downward vertical velocity is scaled by `-restitution_num / fraction_den`, the
//!    horizontal velocities by `friction_num / fraction_den` and every spin by
//!    `spin_damp_num / fraction_den` (each `v * num / den` in `i64`, truncating).
//! 6. When the sum of absolute velocities is below `rest_speed_sum` and the sum of absolute spins
//!    below `rest_spin_sum` the settle counter counts up (saturating); reaching `settle_ticks` settles
//!    the chunk and zeroes its velocity and spin. Otherwise the counter resets.
//!
//! No wall, ceiling or chunk-to-chunk contact exists in this tier: a chunk that must collide with
//! anything but the floor is handed to the rigid tier with [`FixedDebris::hand_off`]
//! (`ChunkCollide::Full`), which spawns a rigid body; there is no second collision solver.
//!
//! Every operation is integer arithmetic or a single IEEE `f32` operation in a fixed order, so the
//! same inputs give the same bits on every target.

use super::ballistic::{ChunkStepRules, FixedScalar, SteppedChunk, step_chunk_with};
use super::{ChunkId, ChunkKindSpec, DebrisFloor, DirtyCell, SpawnChunkRequest, dirty_cell_contains};
use crate::det_math::DetMath;
use crate::float::det_max;
use crate::geom::height::GridFrame;
use crate::hash::{Mix, StateHash};
use crate::linalg::{Quaternion, Vec3, sqrt};
use crate::state::{DetReader, DetState, DetStateError, DetWriter};

/// Millimeters per meter and milliradians per radian.
const MILLI: f32 = 1000.0;

/// Every constant of the integer debris step. There is no default: a host supplies its own values,
/// and [`FixedDebrisParams::compat_fixture`] holds one set used by tests.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FixedDebrisParams {
    /// Velocity scale: one mm/tick (or mrad/tick) is `q` velocity units. Values below 1 act as 1.
    pub q: u32,
    /// Ticks per second. Values below 1 act as 1.
    pub tick_hz: u32,
    /// Gravity (m/s², positive pulls down) used when the step's gravity is not finite.
    pub fallback_gravity_m_s2: f32,
    /// Restitution numerator: a downward velocity on contact becomes `-v * num / fraction_den`.
    pub restitution_num: i32,
    /// Horizontal friction numerator on contact: `v * num / fraction_den`.
    pub friction_num: i32,
    /// Spin damping numerator on contact: `w * num / fraction_den`.
    pub spin_damp_num: i32,
    /// Denominator of the three contact fractions. Zero disables contact damping.
    pub fraction_den: u32,
    /// The settle counter counts while `|vx| + |vy| + |vz|` (velocity units) is below this.
    pub rest_speed_sum: i64,
    /// The settle counter counts while `|wx| + |wy| + |wz|` (velocity units) is below this.
    pub rest_spin_sum: i64,
    /// Settle counter value at which a chunk settles.
    pub settle_ticks: u8,
    /// Smallest horizontal radius (m) reported by [`horizontal_radius_m`].
    pub min_radius_m: f32,
}

impl FixedDebrisParams {
    /// Fixture values: a 60 Hz tick, Q10 velocities, a quarter-strength bounce, the contact
    /// fractions and rest thresholds the compat contract (C14) pins.
    #[must_use]
    pub const fn compat_fixture() -> Self {
        Self {
            q: 1024,
            tick_hz: 60,
            fallback_gravity_m_s2: 9.81,
            restitution_num: 64,
            friction_num: 220,
            spin_damp_num: 200,
            fraction_den: 256,
            rest_speed_sum: 3_500,
            rest_spin_sum: 8_000,
            settle_ticks: 8,
            min_radius_m: 0.3,
        }
    }

    fn q_i64(&self) -> i64 {
        i64::from(self.q.max(1))
    }

    fn hz_i64(&self) -> i64 {
        i64::from(self.tick_hz.max(1))
    }

    /// The step length in seconds, `1 / max(tick_hz, 1)`.
    #[must_use]
    pub fn dt(&self) -> f32 {
        // Integer clamps sit on their own lines so the float scan does not read them as `f32::max`.
        let hz = self.tick_hz.max(1);
        1.0 / hz as f32
    }

    /// Velocity units to m/s: `tick_hz / q / 1000`, each operation in `f32`.
    #[must_use]
    pub fn velocity_scale(&self) -> f32 {
        let hz = self.tick_hz.max(1);
        let q = self.q.max(1);
        (hz as f32) / (q as f32) / MILLI
    }

    fn damp(&self, value: i32, num: i64) -> i32 {
        if self.fraction_den == 0 {
            return value;
        }
        (i64::from(value) * num / i64::from(self.fraction_den)) as i32
    }
}

impl StateHash for FixedDebrisParams {
    fn hash_into(&self, mix: &mut Mix) {
        self.q.hash_into(mix);
        self.tick_hz.hash_into(mix);
        mix.f32(self.fallback_gravity_m_s2);
        self.restitution_num.hash_into(mix);
        self.friction_num.hash_into(mix);
        self.spin_damp_num.hash_into(mix);
        self.fraction_den.hash_into(mix);
        self.rest_speed_sum.hash_into(mix);
        self.rest_spin_sum.hash_into(mix);
        self.settle_ticks.hash_into(mix);
        mix.f32(self.min_radius_m);
    }
}

/// Millimeters to meters: `mm as f32 / 1000`.
#[must_use]
pub fn mm_to_m(mm: i32) -> f32 {
    mm as f32 / MILLI
}

/// Meters to whole millimeters: `round(m * 1000)` (half away from zero, saturating); a non-finite
/// value gives 0.
#[must_use]
pub fn m_to_mm(m: f32) -> i32 {
    if !m.is_finite() {
        return 0;
    }
    (m * MILLI).round() as i32
}

/// Milliradians to radians per axis: `mrad as f32 / 1000`.
#[must_use]
pub fn orientation_rad(ang_mrad: [i32; 3]) -> [f32; 3] {
    [
        ang_mrad[0] as f32 / MILLI,
        ang_mrad[1] as f32 / MILLI,
        ang_mrad[2] as f32 / MILLI,
    ]
}

/// Velocity units to m/s (or rad/s for spins) per axis: `v as f32 * velocity_scale`.
#[must_use]
pub fn velocity_m_s(vel_q: [i32; 3], params: &FixedDebrisParams) -> [f32; 3] {
    let scale = params.velocity_scale();
    [
        vel_q[0] as f32 * scale,
        vel_q[1] as f32 * scale,
        vel_q[2] as f32 * scale,
    ]
}

/// The chunk's horizontal radius in meters: `sqrt(hx² + hz²)` over the absolute X and Z half
/// extents, at least [`FixedDebrisParams::min_radius_m`].
#[must_use]
pub fn horizontal_radius_m(half_mm: [i32; 3], params: &FixedDebrisParams) -> f32 {
    let x = half_mm[0].unsigned_abs() as f32 / MILLI;
    let z = half_mm[2].unsigned_abs() as f32 / MILLI;
    det_max(sqrt(x * x + z * z), params.min_radius_m)
}

/// The integer rule set for one step at one gravity, run by [`step_chunk_with`] on a
/// [`SteppedChunk<FixedScalar>`].
///
/// Under this rule set the chunk's fields read: `angular_velocity` in `q`-scaled mrad/tick,
/// `half_height` the vertical half extent in mm, `bounces` the settle counter and `resting` the
/// settled flag.
#[derive(Clone, Copy, Debug)]
pub struct FixedStep<'a> {
    /// The constants.
    pub params: &'a FixedDebrisParams,
    /// Gravity this step (m/s², positive pulls down).
    pub gravity_m_s2: f32,
}

impl ChunkStepRules<FixedScalar> for FixedStep<'_> {
    fn integrate(&self, chunk: &mut SteppedChunk<FixedScalar>, _dt: f32) {
        let p = self.params;
        let g = if self.gravity_m_s2.is_finite() {
            self.gravity_m_s2
        } else {
            p.fallback_gravity_m_s2
        };
        let g_mm_s2 = (g * MILLI).round() as i64;
        let hz = p.hz_i64();
        // `tick_hz²` saturates: past `i64::MAX` the quotient is 0 either way, without overflow.
        let g_q = g_mm_s2.saturating_mul(p.q_i64()) / hz.saturating_mul(hz);
        let g_q = g_q.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
        chunk.velocity[1] = chunk.velocity[1].saturating_sub(g_q);
        let q = p.q_i64();
        for axis in 0..3 {
            let delta = i64::from(chunk.velocity[axis]) / q;
            chunk.position[axis] = chunk.position[axis].saturating_add(delta as i32);
            let turn = i64::from(chunk.angular_velocity[axis]) / q;
            chunk.orientation[axis] = chunk.orientation[axis].wrapping_add(turn as i32);
        }
    }

    fn floor_probe_m(
        &self,
        previous: &SteppedChunk<FixedScalar>,
        _current: &SteppedChunk<FixedScalar>,
    ) -> [f32; 3] {
        [
            mm_to_m(previous.position[0]),
            mm_to_m(previous.position[1]),
            mm_to_m(previous.position[2]),
        ]
    }

    fn resolve(&self, chunk: &mut SteppedChunk<FixedScalar>, floor_y: Option<f32>, _dt: f32) -> bool {
        let p = self.params;
        let Some(ground) = floor_y else {
            chunk.bounces = 0;
            return false;
        };
        let floor = m_to_mm(ground).saturating_add(chunk.half_height.max(0));
        if chunk.position[1] > floor {
            chunk.bounces = 0;
            return false;
        }
        chunk.position[1] = floor;
        if chunk.velocity[1] < 0 {
            chunk.velocity[1] = p.damp(chunk.velocity[1], -i64::from(p.restitution_num));
        }
        chunk.velocity[0] = p.damp(chunk.velocity[0], i64::from(p.friction_num));
        chunk.velocity[2] = p.damp(chunk.velocity[2], i64::from(p.friction_num));
        for spin in &mut chunk.angular_velocity {
            *spin = p.damp(*spin, i64::from(p.spin_damp_num));
        }
        let speed: i64 = chunk.velocity.iter().map(|v| i64::from(v.unsigned_abs())).sum();
        let spin: i64 = chunk
            .angular_velocity
            .iter()
            .map(|v| i64::from(v.unsigned_abs()))
            .sum();
        if speed < p.rest_speed_sum && spin < p.rest_spin_sum {
            chunk.bounces = chunk.bounces.saturating_add(1);
            if chunk.bounces >= p.settle_ticks {
                chunk.resting = true;
                chunk.velocity = [0; 3];
                chunk.angular_velocity = [0; 3];
            }
        } else {
            chunk.bounces = 0;
        }
        true
    }
}

/// One integer debris chunk: an id, the stepped body and its half extents.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FixedDebrisChunk {
    id: ChunkId,
    body: SteppedChunk<FixedScalar>,
    half_mm: [i32; 3],
}

impl FixedDebrisChunk {
    /// A moving chunk with a zero settle counter.
    #[must_use]
    pub fn new(
        id: ChunkId,
        pos_mm: [i32; 3],
        vel_q: [i32; 3],
        ang_mrad: [i32; 3],
        spin_q: [i32; 3],
        half_mm: [i32; 3],
    ) -> Self {
        Self {
            id,
            body: SteppedChunk {
                position: pos_mm,
                orientation: ang_mrad,
                velocity: vel_q,
                angular_velocity: spin_q,
                half_height: half_mm[1],
                bounces: 0,
                resting: false,
            },
            half_mm,
        }
    }

    /// A settled chunk at an SI pose (meters, radians), each component through [`m_to_mm`]: the
    /// arrival side of a hand-off from the rigid tier for a body that sleeps there.
    #[must_use]
    pub fn at_rest(
        id: ChunkId,
        position_m: [f32; 3],
        orientation_rad: [f32; 3],
        half_mm: [i32; 3],
        params: &FixedDebrisParams,
    ) -> Self {
        let mut chunk = Self::new(
            id,
            position_m.map(m_to_mm),
            [0; 3],
            orientation_rad.map(m_to_mm),
            [0; 3],
            half_mm,
        );
        chunk.set_settle_state(true, params.settle_ticks);
        chunk
    }

    /// Set the settled flag and the settle counter.
    pub fn set_settle_state(&mut self, settled: bool, settle_ticks: u8) {
        self.body.resting = settled;
        self.body.bounces = settle_ticks;
    }

    /// The chunk's id.
    #[must_use]
    pub fn id(&self) -> ChunkId {
        self.id
    }

    /// Position (mm).
    #[must_use]
    pub fn pos_mm(&self) -> [i32; 3] {
        self.body.position
    }

    /// Linear velocity (`q`-scaled mm/tick).
    #[must_use]
    pub fn vel_q(&self) -> [i32; 3] {
        self.body.velocity
    }

    /// Orientation (mrad).
    #[must_use]
    pub fn ang_mrad(&self) -> [i32; 3] {
        self.body.orientation
    }

    /// Angular velocity (`q`-scaled mrad/tick).
    #[must_use]
    pub fn spin_q(&self) -> [i32; 3] {
        self.body.angular_velocity
    }

    /// Half extents (mm).
    #[must_use]
    pub fn half_mm(&self) -> [i32; 3] {
        self.half_mm
    }

    /// Whether the chunk is settled.
    #[must_use]
    pub fn settled(&self) -> bool {
        self.body.resting
    }

    /// The settle counter.
    #[must_use]
    pub fn settle_ticks(&self) -> u8 {
        self.body.bounces
    }

    /// The stepped body this chunk runs through the shared debris core.
    #[must_use]
    pub fn body(&self) -> &SteppedChunk<FixedScalar> {
        &self.body
    }

    fn save(&self, w: &mut DetWriter) {
        w.u64(self.id.0);
        self.body.save(w);
        for h in self.half_mm {
            w.i32(h);
        }
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let id = ChunkId(r.u64()?);
        let body = SteppedChunk::load(r)?;
        let half_mm = [r.i32()?, r.i32()?, r.i32()?];
        if body.half_height != half_mm[1] {
            return Err(DetStateError::BadValue {
                detail: "fixed debris chunk: half height differs from half_mm[1]".into(),
            });
        }
        Ok(Self { id, body, half_mm })
    }
}

impl StateHash for FixedDebrisChunk {
    fn hash_into(&self, mix: &mut Mix) {
        self.id.hash_into(mix);
        self.body.hash_into(mix);
        self.half_mm.hash_into(mix);
    }
}

/// One integer step of `chunk` at `gravity_m_s2` against `floor`, through the shared debris core
/// ([`step_chunk_with`] with [`FixedStep`], `dt = 1 / tick_hz`). Returns `true` if the chunk
/// touched the floor this step.
pub fn step_fixed_chunk(
    chunk: &mut FixedDebrisChunk,
    params: &FixedDebrisParams,
    gravity_m_s2: f32,
    floor: &dyn DebrisFloor,
) -> bool {
    let rules = FixedStep { params, gravity_m_s2 };
    step_chunk_with(&mut chunk.body, &rules, params.dt(), floor)
}

/// The pose of one chunk stepped by [`FixedDebris::advance`], in SI units.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FixedChunkPose {
    /// The chunk.
    pub id: ChunkId,
    /// Position (m), [`mm_to_m`] per axis.
    pub position_m: [f32; 3],
    /// Orientation angles (rad), [`orientation_rad`].
    pub orientation_rad: [f32; 3],
    /// Linear velocity (m/s), [`velocity_m_s`].
    pub velocity_m_s: [f32; 3],
    /// Horizontal radius (m), [`horizontal_radius_m`].
    pub radius_m: f32,
    /// Whether the chunk is settled after the step and the hold check.
    pub settled: bool,
}

/// A chunk leaving the integer tier for the rigid tier, in SI units.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FixedHandOff {
    /// The chunk's id in the integer tier.
    pub id: ChunkId,
    /// Position (m).
    pub position_m: [f32; 3],
    /// Orientation angles (rad) by axis: `[pitch about X, yaw about Y, roll about Z]`.
    pub orientation_rad: [f32; 3],
    /// Linear velocity (m/s).
    pub velocity_m_s: [f32; 3],
    /// Angular velocity (rad/s).
    pub angular_velocity_rad_s: [f32; 3],
    /// Absolute half extents (m).
    pub half_extents_m: [f32; 3],
}

impl FixedHandOff {
    /// A rigid-tier spawn request carrying this pose and velocity, with the default lifetime.
    ///
    /// The rotation is `Ry(yaw) * Rx(pitch) * Rz(roll)` from [`Self::orientation_rad`]
    /// (`[pitch, yaw, roll]` by axis), each factor [`Quaternion::from_axis_angle`] through `math`.
    #[must_use]
    pub fn spawn_request(&self, kind: ChunkKindSpec, math: &impl DetMath) -> SpawnChunkRequest {
        let [rx, ry, rz] = self.orientation_rad;
        let rotation = Quaternion::from_axis_angle(Vec3::Y, ry, math)
            .mul_quat(Quaternion::from_axis_angle(Vec3::X, rx, math))
            .mul_quat(Quaternion::from_axis_angle(Vec3::Z, rz, math));
        let [px, py, pz] = self.position_m;
        let [vx, vy, vz] = self.velocity_m_s;
        let [wx, wy, wz] = self.angular_velocity_rad_s;
        SpawnChunkRequest {
            position: Vec3::new(px, py, pz),
            rotation,
            orientation_rad: self.orientation_rad,
            linear_velocity: Vec3::new(vx, vy, vz),
            angular_velocity: Vec3::new(wx, wy, wz),
            lifetime: None,
            kind,
        }
    }
}

/// The integer debris tier: chunks in ascending [`ChunkId`] order stepped by [`step_fixed_chunk`]
/// with `ChunkCollide::GroundClampOnly`.
///
/// Spawning, damage and render packing belong to the host; this type owns the step, the floor
/// clamp, the settle counter, dirty-list re-settling and the hand-off to the rigid tier.
#[derive(Clone, Debug, PartialEq)]
pub struct FixedDebris {
    params: FixedDebrisParams,
    chunks: Vec<FixedDebrisChunk>,
}

impl FixedDebris {
    /// An empty tier.
    #[must_use]
    pub fn new(params: FixedDebrisParams) -> Self {
        Self {
            params,
            chunks: Vec::new(),
        }
    }

    /// The constants.
    #[must_use]
    pub fn params(&self) -> &FixedDebrisParams {
        &self.params
    }

    /// Insert `chunk` in id order; a chunk with the same id is replaced.
    pub fn insert(&mut self, chunk: FixedDebrisChunk) {
        match self.chunks.binary_search_by_key(&chunk.id, |c| c.id) {
            Ok(i) => self.chunks[i] = chunk,
            Err(i) => self.chunks.insert(i, chunk),
        }
    }

    /// Remove and return chunk `id`.
    pub fn remove(&mut self, id: ChunkId) -> Option<FixedDebrisChunk> {
        let i = self.chunks.binary_search_by_key(&id, |c| c.id).ok()?;
        Some(self.chunks.remove(i))
    }

    /// The chunks in ascending id order.
    #[must_use]
    pub fn chunks(&self) -> &[FixedDebrisChunk] {
        &self.chunks
    }

    /// One tick: every unsettled chunk, in id order, takes one [`step_fixed_chunk`] with the floor
    /// sampled at its pre-step position. A chunk settled by that step is woken again when
    /// `hold(id, position_m, radius_m)` returns `true` (something still rests on it). `poses` is
    /// cleared and receives the pose of each chunk stepped this tick, in id order.
    pub fn advance(
        &mut self,
        gravity_m_s2: f32,
        floor: &dyn DebrisFloor,
        hold: &mut dyn FnMut(ChunkId, [f32; 3], f32) -> bool,
        poses: &mut Vec<FixedChunkPose>,
    ) {
        let _span = tracing::trace_span!("phys_core.debris.fixed_advance").entered();
        poses.clear();
        let params = self.params;
        for chunk in &mut self.chunks {
            if chunk.settled() {
                continue;
            }
            step_fixed_chunk(chunk, &params, gravity_m_s2, floor);
            let p = chunk.pos_mm();
            let position_m = [mm_to_m(p[0]), mm_to_m(p[1]), mm_to_m(p[2])];
            let radius_m = horizontal_radius_m(chunk.half_mm, &params);
            if chunk.settled() && hold(chunk.id, position_m, radius_m) {
                chunk.body.resting = false;
            }
            poses.push(FixedChunkPose {
                id: chunk.id,
                position_m,
                orientation_rad: orientation_rad(chunk.ang_mrad()),
                velocity_m_s: velocity_m_s(chunk.vel_q(), &params),
                radius_m,
                settled: chunk.settled(),
            });
        }
    }

    /// Wake settled chunks whose position lies in any of `dirty_cells` on `frame` (the cell rule of
    /// `DebrisSystem::notify_dirty_cells`: edges and corners belong to every adjacent cell). A woken
    /// chunk keeps its settle counter, so on an unchanged floor it settles again on its next step;
    /// on a lowered floor it falls and settles on the new height. Returns the number woken.
    pub fn notify_dirty_cells(&mut self, dirty_cells: &[DirtyCell], frame: &GridFrame) -> usize {
        if dirty_cells.is_empty() || !frame.spacing.is_finite() || frame.spacing <= 0.0 {
            return 0;
        }
        let mut woken = 0usize;
        for chunk in &mut self.chunks {
            if !chunk.settled() {
                continue;
            }
            let p = chunk.pos_mm();
            let pos = [mm_to_m(p[0]), mm_to_m(p[1]), mm_to_m(p[2])];
            if dirty_cells.iter().any(|dc| dirty_cell_contains(frame, *dc, pos)) {
                chunk.body.wake_for_resettle();
                woken += 1;
            }
        }
        woken
    }

    /// Remove chunk `id` and return its state in SI units for the rigid tier
    /// ([`FixedHandOff::spawn_request`] with a rigid [`ChunkKindSpec`]).
    pub fn hand_off(&mut self, id: ChunkId) -> Option<FixedHandOff> {
        let chunk = self.remove(id)?;
        let p = chunk.pos_mm();
        let h = chunk.half_mm;
        Some(FixedHandOff {
            id,
            position_m: [mm_to_m(p[0]), mm_to_m(p[1]), mm_to_m(p[2])],
            orientation_rad: orientation_rad(chunk.ang_mrad()),
            velocity_m_s: velocity_m_s(chunk.vel_q(), &self.params),
            angular_velocity_rad_s: velocity_m_s(chunk.spin_q(), &self.params),
            half_extents_m: [
                h[0].unsigned_abs() as f32 / MILLI,
                h[1].unsigned_abs() as f32 / MILLI,
                h[2].unsigned_abs() as f32 / MILLI,
            ],
        })
    }
}

impl StateHash for FixedDebris {
    fn hash_into(&self, mix: &mut Mix) {
        self.params.hash_into(mix);
        self.chunks.hash_into(mix);
    }
}

impl DetState for FixedDebris {
    const STATE_TAG: [u8; 8] = *b"debfixd1";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        let p = &self.params;
        w.u32(p.q);
        w.u32(p.tick_hz);
        w.f32(p.fallback_gravity_m_s2);
        w.i32(p.restitution_num);
        w.i32(p.friction_num);
        w.i32(p.spin_damp_num);
        w.u32(p.fraction_den);
        w.i64(p.rest_speed_sum);
        w.i64(p.rest_spin_sum);
        w.u8(p.settle_ticks);
        w.f32(p.min_radius_m);
        w.length(self.chunks.len());
        for c in &self.chunks {
            c.save(w);
        }
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let params = FixedDebrisParams {
            q: r.u32()?,
            tick_hz: r.u32()?,
            fallback_gravity_m_s2: r.f32()?,
            restitution_num: r.i32()?,
            friction_num: r.i32()?,
            spin_damp_num: r.i32()?,
            fraction_den: r.u32()?,
            rest_speed_sum: r.i64()?,
            rest_spin_sum: r.i64()?,
            settle_ticks: r.u8()?,
            min_radius_m: r.f32()?,
        };
        let n = r.length()?;
        let mut chunks: Vec<FixedDebrisChunk> = Vec::new();
        for _ in 0..n {
            let c = FixedDebrisChunk::load(r)?;
            if chunks.last().is_some_and(|last| last.id >= c.id) {
                return Err(DetStateError::BadValue {
                    detail: "fixed debris: chunk ids not strictly ascending".into(),
                });
            }
            chunks.push(c);
        }
        Ok(Self { params, chunks })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::debris::FlatFloor;
    use crate::state::{DetReadLimits, DetReader};

    #[test]
    fn snapshot_round_trips_and_hashes_match() {
        let params = FixedDebrisParams::compat_fixture();
        let mut sys = FixedDebris::new(params);
        sys.insert(FixedDebrisChunk::new(
            ChunkId(4),
            [0, 3000, 0],
            [900, 0, -400],
            [1, 2, 3],
            [5000, 0, 0],
            [300, 200, 100],
        ));
        sys.insert(FixedDebrisChunk::new(
            ChunkId(2),
            [10, 500, 10],
            [0; 3],
            [0; 3],
            [0; 3],
            [100, 100, 100],
        ));
        let mut poses = Vec::new();
        let mut never = |_: ChunkId, _: [f32; 3], _: f32| false;
        for _ in 0..20 {
            sys.advance(9.81, &FlatFloor::at(0.0), &mut never, &mut poses);
        }
        let mut w = DetWriter::default();
        sys.save(&mut w);
        let Ok(bytes) = w.into_bytes() else {
            panic!("small state encodes");
        };
        let Ok(mut r) = DetReader::new(&bytes, DetReadLimits::DEFAULT) else {
            panic!("reader");
        };
        let Ok(back) = FixedDebris::load(&mut r) else {
            panic!("round trip");
        };
        assert_eq!(back, sys);
        assert_eq!(back.state_hash(), sys.state_hash());
    }

    #[test]
    fn unsorted_snapshot_is_refused() {
        let params = FixedDebrisParams::compat_fixture();
        let mut sys = FixedDebris::new(params);
        sys.insert(FixedDebrisChunk::new(
            ChunkId(1),
            [0; 3],
            [0; 3],
            [0; 3],
            [0; 3],
            [1; 3],
        ));
        sys.insert(FixedDebrisChunk::new(
            ChunkId(2),
            [0; 3],
            [0; 3],
            [0; 3],
            [0; 3],
            [1; 3],
        ));
        sys.chunks.swap(0, 1);
        let mut w = DetWriter::default();
        sys.save(&mut w);
        let Ok(bytes) = w.into_bytes() else {
            panic!("small state encodes");
        };
        let Ok(mut r) = DetReader::new(&bytes, DetReadLimits::DEFAULT) else {
            panic!("reader");
        };
        assert!(matches!(
            FixedDebris::load(&mut r),
            Err(DetStateError::BadValue { .. })
        ));
    }

    #[test]
    fn zero_fraction_den_skips_contact_damping() {
        let params = FixedDebrisParams {
            fraction_den: 0,
            ..FixedDebrisParams::compat_fixture()
        };
        let mut c = FixedDebrisChunk::new(
            ChunkId(1),
            [0, 100, 0],
            [5000, -9000, 0],
            [0; 3],
            [0; 3],
            [100; 3],
        );
        step_fixed_chunk(&mut c, &params, 0.0, &FlatFloor::at(0.0));
        assert_eq!(c.pos_mm()[1], 100);
        assert_eq!(c.vel_q(), [5000, -9000, 0]);
    }

    #[test]
    fn missing_floor_is_airborne() {
        struct NoFloor;
        impl DebrisFloor for NoFloor {
            fn floor_at(&self, _: Vec3) -> Option<crate::debris::DebrisFloorSample> {
                None
            }
        }
        let params = FixedDebrisParams::compat_fixture();
        let mut c = FixedDebrisChunk::new(ChunkId(1), [0, 0, 0], [0; 3], [0; 3], [0; 3], [100; 3]);
        c.set_settle_state(false, 5);
        assert!(!step_fixed_chunk(&mut c, &params, 9.81, &NoFloor));
        assert_eq!(c.settle_ticks(), 0);
        assert!(c.pos_mm()[1] <= 0);
    }
}

#[cfg(test)]
mod saturation_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use crate::debris::FlatFloor;

    struct NoFloor;
    impl DebrisFloor for NoFloor {
        fn floor_at(&self, _: Vec3) -> Option<crate::debris::DebrisFloorSample> {
            None
        }
    }

    #[test]
    fn large_gravity_and_high_floor_saturate_instead_of_wrapping() {
        let params = FixedDebrisParams {
            tick_hz: 1,
            ..FixedDebrisParams::compat_fixture()
        };
        let mut c = FixedDebrisChunk::new(ChunkId(1), [0, 10_000, 0], [0; 3], [0; 3], [0; 3], [100; 3]);
        step_fixed_chunk(&mut c, &params, 2.2e6, &NoFloor);
        assert_eq!(
            c.vel_q()[1],
            -i32::MAX,
            "huge downward gravity must not wrap upward"
        );

        let mut high = FixedDebrisChunk::new(
            ChunkId(2),
            [0, i32::MAX - 10, 0],
            [0, -1024, 0],
            [0; 3],
            [0; 3],
            [1000; 3],
        );
        let hit = step_fixed_chunk(&mut high, &params, 0.0, &FlatFloor::at(2_147_483.0));
        assert!(hit && high.pos_mm()[1] == i32::MAX);
    }
}
