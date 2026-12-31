// SPDX-License-Identifier: MPL-2.0
//! Fluid sampling and step-input types for unified air and water shell loads (ADR-17126).
//!
//! `regia_physics` stays independent of `regia_terrain` (`docs/02-architecture.md` § 1): this
//! module defines the [`FluidSampler`] trait and plain-data [`FluidSample`] / [`FluidStepInput`]
//! types, while the water-query adapter lives in `regia_framework::fluid_water`.
//!
//! Determinism: every function here uses `+ − × ÷` and square roots only (no platform libm) and
//! produces bit-identical results from identical [`FluidSample`] slices regardless of how the
//! samples were obtained or how many worker threads step the world.

use glam::DVec3;
use regia_core::math::det::quat_rotate;
use regia_core::math::{Quat, Vec3};
use regia_detsim::digest::DigestWriter;
use regia_detsim::hash::FloatRule;
use regia_ecs::prelude::{Entity, Resource, bevy_ecs};

use super::Kinematics;
use super::shell::{AeroShell, MAX_PATCHES, ShellLoads};

/// Standard fresh-water density, kg/m³.
pub const FRESH_WATER_DENSITY: f32 = 1000.0;
/// Standard sea-water density, kg/m³.
pub const SEA_WATER_DENSITY: f32 = 1025.0;

/// FNV-1a 64-bit offset basis for fluid step-input digests.
const DIGEST_BASIS: u64 = 0xcbf2_9ce4_8422_2325;

/// Liquid properties sampled at one world-space point.
///
/// The same [`FluidSample`] slice fed to the shell load evaluator always gives bit-identical loads.
/// When water is not deterministic on a networked host (for example visual waves on a client),
/// the server replicates either a per-body water plane (32 bytes) or the per-patch sample batch
/// so clients replay the exact same step input.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FluidSample {
    /// Density of the liquid below the free surface, kg/m³ (e.g. [`FRESH_WATER_DENSITY`]).
    /// Zero or non-positive means no liquid is present at this horizontal position (air only).
    pub density: f32,
    /// Flow velocity of the liquid at the surface, world space, m/s.
    pub flow_velocity: Vec3,
    /// World Y height of the free surface directly over or under the sampled point, meters.
    /// Ignored when `density <= 0.0` or non-finite.
    pub surface_height: f32,
    /// Outward upward unit normal of the free surface, world space (`Vec3::Y` for flat water).
    pub surface_normal: Vec3,
}

impl Default for FluidSample {
    fn default() -> Self {
        Self::AIR
    }
}

impl FluidSample {
    /// No liquid at this point (air only).
    pub const AIR: Self = Self {
        density: 0.0,
        flow_velocity: Vec3::ZERO,
        surface_height: f32::NEG_INFINITY,
        surface_normal: Vec3::Y,
    };

    /// Flat still liquid at `surface_height` (world Y, meters) with `density` (kg/m³).
    #[must_use]
    pub const fn flat_water(surface_height: f32, density: f32) -> Self {
        Self {
            density,
            flow_velocity: Vec3::ZERO,
            surface_height,
            surface_normal: Vec3::Y,
        }
    }

    /// Flat still fresh water ([`FRESH_WATER_DENSITY`]) at `surface_height` (world Y, meters).
    #[must_use]
    pub const fn fresh_water(surface_height: f32) -> Self {
        Self::flat_water(surface_height, FRESH_WATER_DENSITY)
    }

    /// Flat still sea water ([`SEA_WATER_DENSITY`]) at `surface_height` (world Y, meters).
    #[must_use]
    pub const fn sea_water(surface_height: f32) -> Self {
        Self::flat_water(surface_height, SEA_WATER_DENSITY)
    }

    /// Whether this sample describes a valid liquid surface.
    #[must_use]
    pub fn has_liquid(&self) -> bool {
        self.density.is_finite()
            && self.density > 0.0
            && self.surface_height.is_finite()
            && self.surface_normal.is_finite()
            && self.flow_velocity.is_finite()
    }

    /// Unit upward surface normal, falling back to `Vec3::Y` if degenerate or inverted.
    #[must_use]
    pub(in crate::aero) fn unit_normal(&self) -> Vec3 {
        let n = self.surface_normal.normalize_or(Vec3::Y);
        if n.y > 1.0e-4 { n } else { Vec3::Y }
    }
}

/// Samples liquid properties for a batch of world-space points.
///
/// Implementations that read water bodies live outside `regia_physics` (such as
/// `regia_framework::fluid_water::WaterQuerySampler`) so `regia_physics` stays independent of
/// `regia_terrain`.
pub trait FluidSampler: Send + Sync {
    /// Whether this sampler can return any liquid in the world.
    ///
    /// Returning `false` lets the load evaluator skip point transforms and sampling and run the
    /// pure air path with one branch and zero per-patch overhead.
    fn has_fluid(&self) -> bool {
        true
    }

    /// Fills `out[..points.len()]` with the liquid properties at each world-space point in
    /// `points`. Points with no liquid receive [`FluidSample::AIR`]. Steady calls must not
    /// allocate.
    fn sample_batch(&self, points: &[Vec3], out: &mut [FluidSample]);
}

/// A sampler for a world with no water: always takes the zero-overhead pure-air branch.
#[derive(Debug, Clone, Copy, Default)]
pub struct AirOnlySampler;

impl FluidSampler for AirOnlySampler {
    fn has_fluid(&self) -> bool {
        false
    }

    fn sample_batch(&self, points: &[Vec3], out: &mut [FluidSample]) {
        for slot in out.iter_mut().take(points.len()) {
            *slot = FluidSample::AIR;
        }
    }
}

/// A uniform planar liquid body (flat or sloped, still or flowing) for tests and simple worlds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FlatWaterSampler {
    /// World Y height of the free surface, meters.
    pub surface_height: f32,
    /// Liquid density, kg/m³.
    pub density: f32,
    /// Uniform liquid flow velocity, world space, m/s.
    pub flow_velocity: Vec3,
    /// Upward unit normal of the free surface, world space.
    pub surface_normal: Vec3,
}

impl FlatWaterSampler {
    /// Flat still fresh water ([`FRESH_WATER_DENSITY`]) at `surface_height` (world Y, meters).
    #[must_use]
    pub const fn fresh_water(surface_height: f32) -> Self {
        Self {
            surface_height,
            density: FRESH_WATER_DENSITY,
            flow_velocity: Vec3::ZERO,
            surface_normal: Vec3::Y,
        }
    }

    /// Flat still sea water ([`SEA_WATER_DENSITY`]) at `surface_height` (world Y, meters).
    #[must_use]
    pub const fn sea_water(surface_height: f32) -> Self {
        Self {
            surface_height,
            density: SEA_WATER_DENSITY,
            flow_velocity: Vec3::ZERO,
            surface_normal: Vec3::Y,
        }
    }
}

impl FluidSampler for FlatWaterSampler {
    fn has_fluid(&self) -> bool {
        self.density.is_finite() && self.density > 0.0 && self.surface_height.is_finite()
    }

    fn sample_batch(&self, points: &[Vec3], out: &mut [FluidSample]) {
        let sample = if self.has_fluid() {
            FluidSample {
                density: self.density,
                flow_velocity: self.flow_velocity,
                surface_height: self.surface_height,
                surface_normal: self.surface_normal,
            }
        } else {
            FluidSample::AIR
        };
        for slot in out.iter_mut().take(points.len()) {
            *slot = sample;
        }
    }
}

/// Replays a pre-recorded or server-replicated slice of [`FluidSample`]s as a [`FluidSampler`].
#[derive(Debug, Clone, Copy)]
pub struct RecordedFluidSamples<'a>(pub &'a [FluidSample]);

impl FluidSampler for RecordedFluidSamples<'_> {
    fn has_fluid(&self) -> bool {
        self.0.iter().any(FluidSample::has_liquid)
    }

    fn sample_batch(&self, points: &[Vec3], out: &mut [FluidSample]) {
        let n = points.len().min(out.len());
        let copy = n.min(self.0.len());
        out[..copy].copy_from_slice(&self.0[..copy]);
        for slot in &mut out[copy..n] {
            *slot = FluidSample::AIR;
        }
    }
}

/// Who populated a [`FluidStepInput`] entry on the current fixed step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SampleOrigin {
    World,
    Explicit,
}

#[derive(Debug, Clone)]
struct EntityFluidBatch {
    entity: Entity,
    origin: SampleOrigin,
    active: bool,
    samples: Vec<FluidSample>,
}

/// Per-step liquid samples fed to [`drive_shell_bodies`](super::shell_body::drive_shell_bodies)
/// and [`drive_aircraft`](super::drive_aircraft).
///
/// Populated before the shell-load systems either by a water-query adapter
/// (`regia_framework::fluid_water`) or explicitly by a networked/replay driver. Reuses internal
/// buffers across ticks so steady entities allocate nothing.
#[derive(Resource, Debug, Clone, Default)]
pub struct FluidStepInput {
    entries: Vec<EntityFluidBatch>,
    active_count: usize,
}

impl FluidStepInput {
    /// Whether any entity currently has active liquid samples in this step input.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.active_count > 0
    }

    /// Marks every entry inactive without releasing buffer capacity.
    pub fn clear(&mut self) {
        for entry in &mut self.entries {
            entry.active = false;
            entry.samples.clear();
        }
        self.active_count = 0;
    }

    /// Starts a sampling pass. Discard world entries and restore explicit inputs
    /// suppressed by the previous step's buoyancy choice.
    pub fn clear_world_samples(&mut self) {
        let mut active = 0;
        for entry in &mut self.entries {
            if entry.origin == SampleOrigin::World {
                entry.active = false;
                entry.samples.clear();
            } else if !entry.samples.is_empty() {
                entry.active = true;
                active += 1;
            }
        }
        self.active_count = active;
    }

    /// Uses air loads for this entity until the next sampling pass. Retain an explicit
    /// batch so removing a competing floater resumes the recorded water input.
    pub fn suppress_entity(&mut self, entity: Entity) {
        if self.is_active()
            && let Ok(index) = self
                .entries
                .binary_search_by_key(&entity.to_bits(), |e| e.entity.to_bits())
            && self.entries[index].active
        {
            self.entries[index].active = false;
            self.active_count -= 1;
        }
    }

    /// Records an explicit per-patch sample batch for `entity` (for server snapshots, replays and
    /// tests). Overrides any world-adapter samples for `entity` until [`Self::clear`].
    pub fn set_entity_samples(&mut self, entity: Entity, samples: &[FluidSample]) {
        self.write_samples(entity, samples, SampleOrigin::Explicit);
    }

    /// Records a world-adapter sample batch for `entity`. Does not overwrite an active explicit
    /// entry for the same entity.
    pub fn set_world_entity_samples(&mut self, entity: Entity, samples: &[FluidSample]) {
        self.write_samples(entity, samples, SampleOrigin::World);
    }

    fn write_samples(&mut self, entity: Entity, samples: &[FluidSample], origin: SampleOrigin) {
        let bits = entity.to_bits();
        let has_any = samples.iter().any(FluidSample::has_liquid);
        match self.entries.binary_search_by_key(&bits, |e| e.entity.to_bits()) {
            Ok(idx) => {
                let entry = &mut self.entries[idx];
                if origin == SampleOrigin::World && entry.origin == SampleOrigin::Explicit && entry.active {
                    return;
                }
                let was_active = entry.active;
                entry.origin = origin;
                entry.samples.clear();
                if has_any {
                    entry.samples.extend_from_slice(samples);
                    entry.active = true;
                } else {
                    entry.active = false;
                }
                if !was_active && entry.active {
                    self.active_count += 1;
                } else if was_active && !entry.active {
                    self.active_count = self.active_count.saturating_sub(1);
                }
            }
            Err(idx) => {
                if !has_any {
                    return;
                }
                let mut buf = Vec::with_capacity(samples.len().max(MAX_PATCHES));
                buf.extend_from_slice(samples);
                self.entries.insert(
                    idx,
                    EntityFluidBatch {
                        entity,
                        origin,
                        active: true,
                        samples: buf,
                    },
                );
                self.active_count += 1;
            }
        }
    }

    /// The active sample slice for `entity`, or `None` when `entity` uses the pure air path.
    #[must_use]
    pub fn entity_samples(&self, entity: Entity) -> Option<&[FluidSample]> {
        if self.active_count == 0 {
            return None;
        }
        let bits = entity.to_bits();
        let idx = self
            .entries
            .binary_search_by_key(&bits, |e| e.entity.to_bits())
            .ok()?;
        let entry = &self.entries[idx];
        entry.active.then_some(entry.samples.as_slice())
    }

    /// Canonical digest of all active entity sample batches, in sorted entity order.
    #[must_use]
    pub fn digest(&self) -> u64 {
        let mut digest = DigestWriter::new(DIGEST_BASIS, FloatRule::Canonical);
        digest.u64(self.active_count as u64);
        for entry in &self.entries {
            if !entry.active {
                continue;
            }
            digest.u64(entry.entity.to_bits());
            digest.u64(entry.samples.len() as u64);
            for sample in &entry.samples {
                digest.f32(sample.density);
                digest.f32(sample.surface_height);
                for c in sample.flow_velocity.to_array() {
                    digest.f32(c);
                }
                for c in sample.surface_normal.to_array() {
                    digest.f32(c);
                }
            }
        }
        digest.finish()
    }
}

/// Mass properties of a rigid body in its own frame, for added-mass and water-entry calculations.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BodyMassProps {
    /// Body mass, kg (> 0).
    pub mass: f32,
    /// Center of mass, body space, meters.
    pub center_of_mass: Vec3,
    /// Principal moments of inertia about `center_of_mass`, kg·m² (each > 0).
    pub principal_inertia: Vec3,
    /// Rotation from principal axes into body axes (`Quat::IDENTITY` when aligned).
    pub principal_frame: Quat,
}

impl BodyMassProps {
    /// Body with principal axes aligned to the body frame.
    #[must_use]
    pub const fn from_inertia(mass: f32, center_of_mass: Vec3, principal_inertia: Vec3) -> Self {
        Self {
            mass,
            center_of_mass,
            principal_inertia,
            principal_frame: Quat::IDENTITY,
        }
    }

    /// Uniform solid box of total `mass` and `half_extents` (meters).
    #[must_use]
    pub fn from_box(mass: f32, center_of_mass: Vec3, half_extents: Vec3) -> Self {
        let (hx, hy, hz) = (half_extents.x, half_extents.y, half_extents.z);
        let factor = mass / 3.0;
        let inertia = Vec3::new(
            factor * (hy * hy + hz * hz),
            factor * (hx * hx + hz * hz),
            factor * (hx * hx + hy * hy),
        );
        Self::from_inertia(mass, center_of_mass, inertia)
    }

    /// Uniform solid sphere of total `mass` and `radius` (meters).
    #[must_use]
    pub fn from_sphere(mass: f32, center_of_mass: Vec3, radius: f32) -> Self {
        let i = 0.4 * mass * radius * radius;
        Self::from_inertia(mass, center_of_mass, Vec3::splat(i))
    }

    /// Whether mass and principal inertia are strictly positive and finite.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.mass.is_finite()
            && self.mass > 0.0
            && self.center_of_mass.is_finite()
            && self.principal_inertia.is_finite()
            && self.principal_inertia.min_element() > 0.0
            && self.principal_frame.is_finite()
    }

    /// 3×3 inertia tensor in the body frame.
    #[must_use]
    pub(in crate::aero) fn inertia_body(&self) -> SymMat3 {
        let diag = SymMat3([
            self.principal_inertia.x,
            self.principal_inertia.y,
            self.principal_inertia.z,
            0.0,
            0.0,
            0.0,
        ]);
        if self.principal_frame == Quat::IDENTITY {
            diag
        } else {
            diag.rotate(self.principal_frame.normalize())
        }
    }

    /// 3×3 inverse inertia tensor in the body frame.
    #[must_use]
    pub(in crate::aero) fn inv_inertia_body(&self) -> SymMat3 {
        let inv = Vec3::new(
            1.0 / self.principal_inertia.x.max(f32::MIN_POSITIVE),
            1.0 / self.principal_inertia.y.max(f32::MIN_POSITIVE),
            1.0 / self.principal_inertia.z.max(f32::MIN_POSITIVE),
        );
        let diag = SymMat3([inv.x, inv.y, inv.z, 0.0, 0.0, 0.0]);
        if self.principal_frame == Quat::IDENTITY {
            diag
        } else {
            diag.rotate(self.principal_frame.normalize())
        }
    }
}

/// Persistent per-body fluid state carried between fixed steps (water-entry added-mass history).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct FluidBodyState {
    prev_entry_added_mass: f32,
    initialized: bool,
}

impl FluidBodyState {
    /// Uninitialized state: on the first step, seeds the previous wetted added mass from the
    /// body's initial immersion so spawning a body already submerged does not emit a slam impulse.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            prev_entry_added_mass: 0.0,
            initialized: false,
        }
    }

    /// State initialized in air (zero previous wetted added mass), so the very first step that
    /// touches water produces a water-entry impulse.
    #[must_use]
    pub const fn in_air() -> Self {
        Self {
            prev_entry_added_mass: 0.0,
            initialized: true,
        }
    }

    /// Previous step's Wagner wetted waterplane added mass, kg.
    #[must_use]
    pub const fn prev_entry_added_mass(&self) -> f32 {
        self.prev_entry_added_mass
    }

    /// Resets the state to uninitialized.
    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// Updates the entry added-mass history and returns the positive growth `Delta m_a` (kg).
    pub(in crate::aero) fn advance_entry_added_mass(&mut self, current: f32) -> f32 {
        let current = if current.is_finite() && current > 0.0 {
            current
        } else {
            0.0
        };
        if !self.initialized {
            self.initialized = true;
            self.prev_entry_added_mass = current;
            return 0.0;
        }
        let delta = (current - self.prev_entry_added_mass).max(0.0);
        self.prev_entry_added_mass = current;
        delta
    }
}

/// Per-patch fluid summary for reporting and diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct PatchFluidInfo {
    /// Submerged share of the patch (`0.0` in air, `1.0` fully submerged).
    pub submerged_share: f32,
    /// Effective fluid density acting on the patch, kg/m³.
    pub density: f32,
    /// Hydrostatic pressure force on this patch, body space, newtons.
    pub hydrostatic_force: Vec3,
}

/// Per-section fluid summary reported by `physics.aero_shell`.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct SectionFluidInfo {
    /// Area-weighted mean submerged share across the section's patches (`0..=1`).
    pub submerged_share: f32,
    /// Area-weighted mean effective fluid density across the section's patches, kg/m³.
    pub density: f32,
    /// Summed hydrostatic pressure force on the section's patches, body space, newtons.
    pub hydrostatic_force: Vec3,
}

/// Result of one fixed-step fluid evaluation for a dynamic body.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct FluidStepOutput {
    /// Effective-mass-adjusted continuous fluid force and torque to apply for the step, world space.
    pub loads: ShellLoads,
    /// Unadjusted physical fluid force and torque (hydrostatic + hydrodynamic), world space.
    pub raw_loads: ShellLoads,
    /// Hydrostatic buoyancy force and torque alone, world space.
    pub hydrostatic: ShellLoads,
    /// Water-entry slamming linear impulse, world space, N·s.
    pub entry_impulse: Vec3,
    /// Water-entry slamming angular impulse about the center of mass, world space, N·m·s.
    pub entry_torque_impulse: Vec3,
    /// Area-weighted submerged share of the whole shell (`0..=1`).
    pub submerged_share: f32,
    /// Diagonal added mass along the mean fluid surface normal, kg.
    pub added_mass_vertical: f32,
}

/// Samples `sampler` at every patch center of `shell` transformed into world space, writing into
/// `out`. Returns the number of samples written (`0` when `!sampler.has_fluid()`). Allocates
/// nothing.
pub fn sample_shell_points(
    shell: &AeroShell,
    kinematics: &Kinematics,
    center_of_mass: Vec3,
    sampler: &dyn FluidSampler,
    out: &mut [FluidSample],
) -> usize {
    if !sampler.has_fluid() {
        return 0;
    }
    let patches = shell.patches();
    let count = patches.len().min(out.len()).min(MAX_PATCHES);
    if count == 0 {
        return 0;
    }
    let mut points = [Vec3::ZERO; MAX_PATCHES];
    for (slot, patch) in points[..count].iter_mut().zip(&patches[..count]) {
        *slot = kinematics.center_of_mass + quat_rotate(kinematics.rotation, patch.center - center_of_mass);
    }
    sampler.sample_batch(&points[..count], &mut out[..count]);
    count
}

/// Symmetric 3×3 matrix stored as `[xx, yy, zz, xy, xz, yz]`.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(in crate::aero) struct SymMat3(pub [f32; 6]);

impl SymMat3 {
    pub const ZERO: Self = Self([0.0; 6]);

    /// Scalar multiple of the 3×3 identity matrix.
    #[must_use]
    pub const fn diag_scalar(s: f32) -> Self {
        Self([s, s, s, 0.0, 0.0, 0.0])
    }

    /// Adds `weight * v * v^T`.
    pub fn add_outer(&mut self, v: Vec3, weight: f32) {
        self.0[0] += weight * v.x * v.x;
        self.0[1] += weight * v.y * v.y;
        self.0[2] += weight * v.z * v.z;
        self.0[3] += weight * v.x * v.y;
        self.0[4] += weight * v.x * v.z;
        self.0[5] += weight * v.y * v.z;
    }

    /// Adds `other` element-wise.
    #[must_use]
    pub fn add(self, other: Self) -> Self {
        Self(std::array::from_fn(|i| self.0[i] + other.0[i]))
    }

    /// Matrix-vector product `M * v`.
    #[must_use]
    pub fn mul_vec(self, v: Vec3) -> Vec3 {
        let [xx, yy, zz, xy, xz, yz] = self.0;
        Vec3::new(
            xx * v.x + xy * v.y + xz * v.z,
            xy * v.x + yy * v.y + yz * v.z,
            xz * v.x + yz * v.y + zz * v.z,
        )
    }

    /// Matrix-vector product in `f64` for energy checks.
    #[must_use]
    pub fn mul_dvec3(self, v: DVec3) -> DVec3 {
        let [xx, yy, zz, xy, xz, yz] = self.0.map(f64::from);
        DVec3::new(
            xx * v.x + xy * v.y + xz * v.z,
            xy * v.x + yy * v.y + yz * v.z,
            xz * v.x + yz * v.y + zz * v.z,
        )
    }

    /// Quadratic form `v^T M v`.
    #[must_use]
    pub fn quad_form(self, v: Vec3) -> f32 {
        v.dot(self.mul_vec(v))
    }

    /// Trace `xx + yy + zz`.
    #[must_use]
    pub fn trace(self) -> f32 {
        self.0[0] + self.0[1] + self.0[2]
    }

    /// Rotates the tensor by `q`: `R M R^T`.
    #[must_use]
    pub fn rotate(self, q: Quat) -> Self {
        let r_inv = Quat::from_xyzw(-q.x, -q.y, -q.z, q.w);
        let col = |axis: Vec3| quat_rotate(q, self.mul_vec(quat_rotate(r_inv, axis)));
        let c0 = col(Vec3::X);
        let c1 = col(Vec3::Y);
        let c2 = col(Vec3::Z);
        Self([
            c0.x,
            c1.y,
            c2.z,
            0.5 * (c0.y + c1.x),
            0.5 * (c0.z + c2.x),
            0.5 * (c1.z + c2.y),
        ])
    }

    /// Exact inverse of a symmetric positive-definite 3×3 matrix (in `f64`), returning `None` if
    /// singular or non-finite.
    #[must_use]
    pub fn invert_spd(self) -> Option<Self> {
        let [xx, yy, zz, xy, xz, yz] = self.0.map(f64::from);
        let c00 = yy * zz - yz * yz;
        let c11 = xx * zz - xz * xz;
        let c22 = xx * yy - xy * xy;
        let c01 = xz * yz - xy * zz;
        let c02 = xy * yz - xz * yy;
        let c12 = xy * xz - xx * yz;
        let det = xx * c00 + xy * c01 + xz * c02;
        if !(det.is_finite() && det > 1.0e-30) {
            return None;
        }
        let inv = 1.0 / det;
        let out = [
            (c00 * inv) as f32,
            (c11 * inv) as f32,
            (c22 * inv) as f32,
            (c01 * inv) as f32,
            (c02 * inv) as f32,
            (c12 * inv) as f32,
        ];
        out.iter().all(|v| v.is_finite()).then_some(Self(out))
    }
}
