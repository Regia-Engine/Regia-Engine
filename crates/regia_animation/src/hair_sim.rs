// SPDX-License-Identifier: MPL-2.0
//! Hair guide dynamics: fixed-step Verlet chains over the curves of a groom (ADR-16734).
//!
//! [`HairGuideSim`] needs no `World`. A preview, a bake tool or a game system feeds it a
//! [`HairStepInput`] and reads the points back:
//!
//! ```
//! use regia_animation::hair_sim::{HairGuideSim, HairSimParams, HairStepInput};
//! use regia_core::math::Vec3;
//!
//! let rest = [Vec3::ZERO, Vec3::new(0.0, -0.1, 0.0), Vec3::new(0.0, -0.2, 0.0)];
//! let mut sim = HairGuideSim::from_guides(&rest, &[0, 3], HairSimParams::default())?;
//! let input = HairStepInput { wind: Vec3::new(4.0, 0.0, 0.0), ..Default::default() };
//! for _ in 0..30 {
//!     sim.step(1.0 / 60.0, &input)?;
//! }
//! assert!(sim.local_positions()[2].x > 0.0);
//! # Ok::<(), regia_animation::hair_sim::HairSimError>(())
//! ```
//!
//! Each fixed step walks every guide from root to tip: Verlet prediction with damping, air drag
//! and gravity, a pull toward the rest shape carried by the parent segment's swing, the segment
//! length, then the colliders. Points are kept relative to the root's translation, so constant
//! motion of the head adds no force and far-away characters keep their precision.
//!
//! The same calls with the same inputs give the same bits: the step uses only `+ - * /` and
//! `sqrt`, in a fixed order, on one thread.
//!
//! Provenance: Verlet chains with projected constraints (Jakobsen 2001), one-pass root-to-tip
//! length projection (Müller, Kim and Chentanez 2012), rest-state force balance (the problem
//! statement of Twigg and Kačić-Alesić 2011). See `docs/provenance.md`.

use std::sync::Arc;

use regia_asset::groom::{GroomAsset, GroomDerivedData, GroomError};
use regia_core::math::{Affine3A, Quat, Vec3};

use crate::spring::{ColliderShape, WorldCollider, constrain, push_out};

/// The most points one simulated groom may hold.
pub const MAX_HAIR_SIM_POINTS: usize = 65_536;
/// The most fixed steps one [`HairGuideSim::step`] call runs. A longer hitch drains over later calls.
pub const MAX_HAIR_SUBSTEPS: u32 = 8;
/// The most colliders one step tests.
pub const MAX_HAIR_COLLIDERS: usize = 32;

/// Why a simulator or a step was refused. A refused step leaves the state unchanged.
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum HairSimError {
    /// The groom itself is not valid.
    #[error(transparent)]
    Groom(#[from] GroomError),
    /// The offsets do not describe guides of at least two points, or a point is not finite.
    #[error("hair guides are malformed: {0}")]
    Guides(&'static str),
    /// Over [`MAX_HAIR_SIM_POINTS`].
    #[error("the groom has {0} guide points; the simulation limit is {MAX_HAIR_SIM_POINTS}")]
    TooManyPoints(usize),
    /// Over [`MAX_HAIR_COLLIDERS`].
    #[error("{0} hair colliders; the limit is {MAX_HAIR_COLLIDERS}")]
    TooManyColliders(usize),
    /// A setting or an input is not finite or lies outside its range.
    #[error("hair simulation value `{0}` is not finite or is out of range")]
    Value(&'static str),
    /// A checkpoint from another groom.
    #[error("the checkpoint belongs to a groom with a different number of points")]
    Checkpoint,
}

/// Simulation settings of one groom. A runtime value: the groom format does not store it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HairSimParams {
    /// Fixed steps per second, `15..=240`.
    pub step_hz: f32,
    /// Fraction `0..=1` of the distance to the rest shape recovered per step at the root.
    pub stiffness: f32,
    /// The same at the tip. Points between blend by arc length.
    pub tip_stiffness: f32,
    /// Fraction `0..=1` of the velocity relative to the head lost per step.
    pub damping: f32,
    /// How fast a strand takes on the speed of the air, 1/s, `0..=100`. `0` ignores wind and the
    /// head's own speed through the air.
    pub air_drag: f32,
    /// World gravity, m/s².
    pub gravity: Vec3,
    /// The direction gravity had, in groom space, when the groom was styled.
    pub rest_down: Vec3,
    /// Thickness added to every collider, meters, `0..=0.1`.
    pub hit_radius: f32,
    /// A root displacement this much larger than its last velocity predicts carries the hair along
    /// rigidly instead of whipping it, meters (above 0).
    pub teleport_distance: f32,
}

impl Default for HairSimParams {
    fn default() -> Self {
        Self {
            step_hz: 60.0,
            stiffness: 0.08,
            tip_stiffness: 0.02,
            damping: 0.05,
            air_drag: 1.0,
            gravity: Vec3::new(0.0, -9.81, 0.0),
            rest_down: Vec3::NEG_Y,
            hit_radius: 0.002,
            teleport_distance: 2.0,
        }
    }
}

impl HairSimParams {
    /// Checks every field.
    ///
    /// # Errors
    /// [`HairSimError::Value`] naming the first field outside its range.
    pub fn validate(&self) -> Result<(), HairSimError> {
        let within = |v: f32, lo: f32, hi: f32, name| {
            if v.is_finite() && (lo..=hi).contains(&v) {
                Ok(())
            } else {
                Err(HairSimError::Value(name))
            }
        };
        within(self.step_hz, 15.0, 240.0, "step_hz")?;
        within(self.stiffness, 0.0, 1.0, "stiffness")?;
        within(self.tip_stiffness, 0.0, 1.0, "tip_stiffness")?;
        within(self.damping, 0.0, 1.0, "damping")?;
        within(self.air_drag, 0.0, 100.0, "air_drag")?;
        within(self.gravity.length(), 0.0, 1000.0, "gravity")?;
        within(self.rest_down.length(), 1.0e-3, 1.0e3, "rest_down")?;
        within(self.hit_radius, 0.0, 0.1, "hit_radius")?;
        within(self.teleport_distance, 1.0e-3, 1.0e6, "teleport_distance")
    }
}

/// One collider in world space for one step.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HairCollider {
    /// World transform of the shape. The radius takes the largest axis scale.
    pub transform: Affine3A,
    /// The shape, in that transform's space.
    pub shape: ColliderShape,
}

/// What the world gives a step.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HairStepInput<'a> {
    /// Groom space to world. Translation, rotation and scale are used; shear is ignored.
    pub root: Affine3A,
    /// Air velocity at the groom, m/s.
    pub wind: Vec3,
    /// Colliders, tested in order.
    pub colliders: &'a [HairCollider],
}

/// A root transform split so that substeps can blend it without trigonometry.
#[derive(Clone, Copy, Debug, PartialEq)]
struct RootPose {
    translation: Vec3,
    rotation: Quat,
    scale: Vec3,
}

impl RootPose {
    fn new(root: &Affine3A) -> Result<Self, HairSimError> {
        let (scale, rotation, translation) = root.to_scale_rotation_translation();
        let usable = root.is_finite()
            && rotation.is_finite()
            && scale.is_finite()
            && scale.abs().min_element() > 1.0e-6;
        if usable {
            Ok(Self {
                translation,
                rotation,
                scale,
            })
        } else {
            Err(HairSimError::Value("root"))
        }
    }

    fn blend(&self, to: &Self, t: f32) -> Self {
        if t >= 1.0 {
            return *to;
        }
        // An axis that changes sign takes the new scale at once: a blend would cross zero, and the
        // points are divided by the scale to get back to groom space.
        let same_side = (self.scale * to.scale).cmpgt(Vec3::ZERO);
        Self {
            // `lerp` rounds two large products, and the noise shakes the hair far from the origin.
            translation: self.translation.lerp_monotonic(to.translation, t),
            rotation: self.rotation.lerp(to.rotation, t),
            scale: Vec3::select(same_side, self.scale.lerp(to.scale, t), to.scale),
        }
    }
}

#[derive(Debug)]
struct Topology {
    /// Rest points in groom space, guide after guide.
    rest: Vec<Vec3>,
    /// Start of each guide in `rest`, plus the total.
    offsets: Vec<u32>,
    /// Arc length fraction of each point along its guide.
    along: Vec<f32>,
}

/// The moving state of a [`HairGuideSim`], for [`HairGuideSim::checkpoint`].
#[derive(Clone, Debug, PartialEq)]
pub struct HairSimState {
    /// World axes, relative to `root.translation`.
    current: Vec<Vec3>,
    /// World axes, relative to `previous_root.translation`.
    previous: Vec<Vec3>,
    root: RootPose,
    previous_root: RootPose,
    /// Root velocity over the last step, m/s.
    velocity: Vec3,
    started: bool,
    accumulator: f64,
    steps: u64,
}

/// Simulates the guides of one groom. See the module page.
#[derive(Clone, Debug)]
pub struct HairGuideSim {
    topology: Arc<Topology>,
    params: HairSimParams,
    state: HairSimState,
    /// This call's colliders, relative to its root translation.
    colliders: Vec<WorldCollider>,
}

impl HairGuideSim {
    /// Simulates every guide of `groom`, in the asset's order.
    ///
    /// # Errors
    /// [`HairSimError`] for an invalid groom or setting, or one over the point limit.
    pub fn from_groom(groom: &GroomAsset, params: HairSimParams) -> Result<Self, HairSimError> {
        let data = GroomDerivedData::from_groom(groom)?;
        let rest: Vec<Vec3> = data.positions.iter().map(|&p| Vec3::from(p)).collect();
        Self::from_guides(&rest, &data.guide_offsets, params)
    }

    /// Simulates curves given as flat groom-space points and prefix offsets (`guides + 1` entries).
    ///
    /// # Errors
    /// [`HairSimError`] for malformed offsets, a non-finite point, a bad setting or too many points.
    pub fn from_guides(rest: &[Vec3], offsets: &[u32], params: HairSimParams) -> Result<Self, HairSimError> {
        params.validate()?;
        if rest.len() > MAX_HAIR_SIM_POINTS {
            return Err(HairSimError::TooManyPoints(rest.len()));
        }
        if offsets.len() < 2 || offsets[0] != 0 || offsets[offsets.len() - 1] as usize != rest.len() {
            return Err(HairSimError::Guides("offsets must run from 0 to the point count"));
        }
        if offsets.windows(2).any(|w| w[1] < w[0].saturating_add(2)) {
            return Err(HairSimError::Guides("a guide needs at least two points"));
        }
        if !rest.iter().all(|p| p.is_finite()) {
            return Err(HairSimError::Guides("a point is not finite"));
        }
        let mut along = Vec::with_capacity(rest.len());
        for guide in offsets.windows(2) {
            let points = &rest[guide[0] as usize..guide[1] as usize];
            let total: f32 = points.windows(2).map(|w| w[0].distance(w[1])).sum();
            let mut length = 0.0;
            along.push(0.0);
            for w in points.windows(2) {
                length += w[0].distance(w[1]);
                along.push(if total > 0.0 { length / total } else { 1.0 });
            }
        }
        let identity = RootPose {
            translation: Vec3::ZERO,
            rotation: Quat::IDENTITY,
            scale: Vec3::ONE,
        };
        Ok(Self {
            state: HairSimState {
                current: rest.to_vec(),
                previous: rest.to_vec(),
                root: identity,
                previous_root: identity,
                velocity: Vec3::ZERO,
                started: false,
                accumulator: 0.0,
                steps: 0,
            },
            topology: Arc::new(Topology {
                rest: rest.to_vec(),
                offsets: offsets.to_vec(),
                along,
            }),
            params,
            colliders: Vec::new(),
        })
    }

    /// The settings.
    #[must_use]
    pub fn params(&self) -> &HairSimParams {
        &self.params
    }

    /// Replaces the settings and keeps the motion.
    ///
    /// # Errors
    /// [`HairSimError::Value`]; the old settings then stay.
    pub fn set_params(&mut self, params: HairSimParams) -> Result<(), HairSimError> {
        params.validate()?;
        self.params = params;
        Ok(())
    }

    /// Number of guides.
    #[must_use]
    pub fn guide_count(&self) -> usize {
        self.topology.offsets.len() - 1
    }

    /// Start of each guide in the position arrays, plus the point count.
    #[must_use]
    pub fn guide_offsets(&self) -> &[u32] {
        &self.topology.offsets
    }

    /// Fixed steps run since the last reset.
    #[must_use]
    pub fn steps(&self) -> u64 {
        self.state.steps
    }

    /// Returns to the rest shape. The next step takes its root pose without any inertia.
    pub fn reset(&mut self) {
        let state = &mut self.state;
        state.current.copy_from_slice(&self.topology.rest);
        state.previous.copy_from_slice(&self.topology.rest);
        state.velocity = Vec3::ZERO;
        state.started = false;
        state.accumulator = 0.0;
        state.steps = 0;
    }

    /// Advances by `dt` seconds in whole fixed steps and returns how many ran. The rest of `dt`
    /// carries over. The root moves evenly from the last step's time to `input.root` at the end of
    /// `dt`; a step that ends earlier uses the pose of its own time, so steady motion stays steady
    /// at any frame rate.
    ///
    /// # Errors
    /// [`HairSimError`] for a negative or non-finite `dt` or an unusable input.
    pub fn step(&mut self, dt: f32, input: &HairStepInput<'_>) -> Result<u32, HairSimError> {
        if !(dt.is_finite() && dt >= 0.0) {
            return Err(HairSimError::Value("dt"));
        }
        let root = self.read(input)?;
        self.start(root);
        let h = 1.0 / f64::from(self.params.step_hz);
        self.state.accumulator = (self.state.accumulator + f64::from(dt)).min(1.0);
        // Fixed-schedule steps arrive rounded to whole nanoseconds: without the slack a 1/60 s
        // step would fall just short of one simulation step.
        let steps = (((self.state.accumulator + 1.0e-6) / h) as u32).min(MAX_HAIR_SUBSTEPS);
        if steps > 0 {
            let end = f64::from(steps) * h;
            let left = self.state.accumulator - end;
            // A remainder inside the slack is rounding: the last step then ends exactly on `root`.
            let left = if left.abs() <= 1.0e-6 { 0.0 } else { left };
            self.state.accumulator = left;
            let since = end + left;
            self.advance(root, steps, since, input.wind);
        }
        Ok(steps)
    }

    /// Rewinds to the rest shape and runs `step` fixed steps, asking `input` for the inputs of
    /// each (from 0). The result has the same bits whatever this simulator ran before.
    ///
    /// # Errors
    /// [`HairSimError`] from the first unusable input; the simulator then stands at the step
    /// before it.
    pub fn seek<'a>(
        &mut self,
        step: u64,
        mut input: impl FnMut(u64) -> HairStepInput<'a>,
    ) -> Result<(), HairSimError> {
        self.reset();
        self.advance_to(step, &mut input)
    }

    /// Runs fixed steps forward until [`Self::steps`] reaches `step`, asking `input` for each.
    /// After [`Self::restore`] this continues a seek from the checkpoint.
    ///
    /// # Errors
    /// As [`Self::seek`].
    pub fn advance_to<'a>(
        &mut self,
        step: u64,
        mut input: impl FnMut(u64) -> HairStepInput<'a>,
    ) -> Result<(), HairSimError> {
        let h = 1.0 / f64::from(self.params.step_hz);
        while self.state.steps < step {
            let next = input(self.state.steps);
            let root = self.read(&next)?;
            self.start(root);
            self.advance(root, 1, h, next.wind);
        }
        Ok(())
    }

    /// Copies the moving state.
    #[must_use]
    pub fn checkpoint(&self) -> HairSimState {
        self.state.clone()
    }

    /// Returns to a state copied by [`Self::checkpoint`].
    ///
    /// # Errors
    /// [`HairSimError::Checkpoint`] when the point counts differ.
    pub fn restore(&mut self, state: &HairSimState) -> Result<(), HairSimError> {
        if state.current.len() != self.topology.rest.len() {
            return Err(HairSimError::Checkpoint);
        }
        self.state.clone_from(state);
        Ok(())
    }

    /// The simulated points in world space at the last fixed step, guide after guide.
    #[must_use]
    pub fn world_positions(&self) -> Vec<Vec3> {
        let origin = self.state.root.translation;
        self.state.current.iter().map(|&p| origin + p).collect()
    }

    /// The simulated points in groom space, guide after guide: what a bake stores.
    #[must_use]
    pub fn local_positions(&self) -> Vec<Vec3> {
        let mut out = Vec::new();
        self.read_local(1.0, &mut out);
        out
    }

    /// The blend for [`Self::read_local`] `extra` seconds after the last [`Self::step`]: the time
    /// since the last fixed step as a fraction of one, `0..=1`.
    #[must_use]
    pub fn fraction(&self, extra: f32) -> f32 {
        let since = self.state.accumulator as f32 + extra;
        crate::num::unit_weight(since * self.params.step_hz)
    }

    /// Fills `out` with groom-space points between the previous fixed step (`0`) and the last
    /// one (`1`), for drawing between fixed steps. Roots are the rest roots exactly.
    pub fn read_local(&self, alpha: f32, out: &mut Vec<Vec3>) {
        let alpha = crate::num::unit_weight(alpha);
        let state = &self.state;
        let (now, was) = (&state.root, &state.previous_root);
        let (now_inverse, was_inverse) = (now.rotation.conjugate(), was.rotation.conjugate());
        out.clear();
        out.extend(state.current.iter().zip(&state.previous).map(|(&c, &p)| {
            let c = now_inverse * c / now.scale;
            if alpha >= 1.0 {
                c
            } else {
                (was_inverse * p / was.scale).lerp(c, alpha)
            }
        }));
        for &start in &self.topology.offsets[..self.guide_count()] {
            out[start as usize] = self.topology.rest[start as usize];
        }
    }

    /// The largest distance between a point and its rest position, in groom units.
    #[must_use]
    pub fn max_deflection(&self) -> f32 {
        self.local_positions()
            .iter()
            .zip(&self.topology.rest)
            .fold(0.0, |most, (p, rest)| most.max(p.distance(*rest)))
    }

    /// Checks an input and stores its colliders before any state changes.
    fn read(&mut self, input: &HairStepInput<'_>) -> Result<RootPose, HairSimError> {
        let root = RootPose::new(&input.root)?;
        if !input.wind.is_finite() || input.wind.length() > 1.0e3 {
            return Err(HairSimError::Value("wind"));
        }
        if input.colliders.len() > MAX_HAIR_COLLIDERS {
            return Err(HairSimError::TooManyColliders(input.colliders.len()));
        }
        self.colliders.clear();
        for collider in input.colliders {
            let m = &collider.transform;
            let scale = m.x_axis.length().max(m.y_axis.length()).max(m.z_axis.length());
            let (radius, tail) = match collider.shape {
                ColliderShape::Sphere { radius } => (radius, Vec3::ZERO),
                ColliderShape::Capsule { radius, tail } => (radius, tail),
            };
            let placed = WorldCollider {
                a: m.transform_point3(Vec3::ZERO) - root.translation,
                b: m.transform_point3(tail) - root.translation,
                radius: radius * scale,
            };
            if !(placed.a.is_finite() && placed.b.is_finite() && placed.radius.is_finite() && radius >= 0.0) {
                return Err(HairSimError::Value("collider"));
            }
            self.colliders.push(placed);
        }
        Ok(root)
    }

    /// Places the rest shape at the first root pose, at rest relative to it.
    fn start(&mut self, root: RootPose) {
        let state = &mut self.state;
        if state.started {
            return;
        }
        for ((c, p), &rest) in state
            .current
            .iter_mut()
            .zip(&mut state.previous)
            .zip(&self.topology.rest)
        {
            *c = root.rotation * (root.scale * rest);
            *p = *c;
        }
        state.root = root;
        state.previous_root = root;
        state.velocity = Vec3::ZERO;
        state.started = true;
    }

    /// Runs `steps` fixed steps while the root moves to `to`, which it reaches `since` seconds
    /// after the last fixed step.
    fn advance(&mut self, to: RootPose, steps: u32, since: f64, wind: Vec3) {
        let travel = to.translation - self.state.root.translation;
        let surprise = (travel - self.state.velocity * since as f32).length();
        if surprise > self.params.teleport_distance {
            self.carry(to);
        }
        let from = self.state.root;
        let h = 1.0 / f64::from(self.params.step_hz);
        for i in 1..=steps {
            let root = from.blend(&to, (f64::from(i) * h / since) as f32);
            self.fixed_step(root, wind);
        }
    }

    /// Moves the hair rigidly with the root and stops it.
    fn carry(&mut self, to: RootPose) {
        let state = &mut self.state;
        let from = state.root;
        let back = from.rotation.conjugate();
        for (c, p) in state.current.iter_mut().zip(&mut state.previous) {
            *c = to.rotation * (to.scale * (back * *c / from.scale));
            *p = *c;
        }
        state.root = to;
        state.previous_root = to;
        state.velocity = Vec3::ZERO;
    }

    fn fixed_step(&mut self, root: RootPose, wind: Vec3) {
        let params = &self.params;
        let dt = 1.0 / params.step_hz;
        let state = &mut self.state;
        let travel = root.translation - state.root.translation;
        // The points ride in the root's frame: only a change of its velocity pushes them.
        let lag = travel - state.velocity * dt;
        let keep = 1.0 - params.damping;
        let down = root.rotation * params.rest_down.normalize_or_zero();
        let fall = (params.gravity - down * params.gravity.length()) * (dt * dt);
        // Implicit drag: stable for any rate.
        let drag = params.air_drag * dt / (1.0 + params.air_drag * dt);
        let air = wind * dt - travel;
        let topology = &*self.topology;
        for guide in topology.offsets.windows(2) {
            let (start, end) = (guide[0] as usize, guide[1] as usize);
            state.previous[start] = state.current[start];
            state.current[start] = root.rotation * (root.scale * topology.rest[start]);
            let mut inherited = Quat::IDENTITY;
            for k in start..end - 1 {
                let head = state.current[k];
                let rest = root.rotation * (root.scale * (topology.rest[k + 1] - topology.rest[k]));
                let length = rest.length();
                if length <= 1.0e-9 {
                    state.previous[k + 1] = state.current[k + 1];
                    state.current[k + 1] = head;
                    continue;
                }
                let rest_dir = inherited * (rest / length);
                let target = head + rest_dir * length;
                let at = state.current[k + 1];
                let mut motion = (at - state.previous[k + 1]) * keep;
                // A thin fiber feels the flow across it; the flow along it slips past.
                let segment = (at - state.previous[k]).try_normalize().unwrap_or(rest_dir);
                let flow = air - motion;
                motion += (flow - segment * flow.dot(segment)) * drag;
                let stiffness =
                    params.stiffness + (params.tip_stiffness - params.stiffness) * topology.along[k + 1];
                let mut next = (at + motion - lag + fall).lerp(target, stiffness);
                next = constrain(head, next, length, 0.0, target);
                for collider in &self.colliders {
                    next = push_out(next, collider, params.hit_radius);
                }
                next = constrain(head, next, length, 0.0, target);
                state.previous[k + 1] = at;
                state.current[k + 1] = next;
                let sim_dir = (next - head).try_normalize().unwrap_or(rest_dir);
                inherited = (arc(rest_dir, sim_dir) * inherited).normalize();
            }
        }
        state.previous_root = state.root;
        state.root = root;
        state.velocity = travel / dt;
        state.steps += 1;
    }
}

/// The shortest rotation from one unit vector to another. Opposite vectors take a half turn about
/// a perpendicular axis, built without trigonometry so that every platform agrees on its bits.
fn arc(from: Vec3, to: Vec3) -> Quat {
    let w = 1.0 + from.dot(to);
    if w < 1.0e-6 {
        let axis = from.any_orthonormal_vector();
        return Quat::from_xyzw(axis.x, axis.y, axis.z, 0.0);
    }
    let axis = from.cross(to);
    Quat::from_xyzw(axis.x, axis.y, axis.z, w).normalize()
}

#[cfg(test)]
mod tests;
