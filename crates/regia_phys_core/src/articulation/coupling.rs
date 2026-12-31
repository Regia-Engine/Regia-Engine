// SPDX-License-Identifier: MPL-2.0
//! Articulations that live in a [`World`]: their links collide, stack, sleep and are saved like any
//! other body.
//!
//! Every link owns an ordinary dynamic body, so the broad phase, the narrow phase, the contact and
//! joint rows, continuous collision and the islands see links through plain body ids. The tree
//! keeps the reduced-coordinate state. Inside each substep the two are kept in step by a
//! projection through the link Jacobians:
//!
//! 1. The solver changes the velocity of a link's body as if the body were free. The change times
//!    the body's mass and inertia is the impulse the rows applied to that link.
//! 2. That impulse is mapped on the joints with the transposed link Jacobian and divided by the
//!    generalized mass matrix, which gives the change of the generalized velocity.
//! 3. The link velocities that follow from the new generalized velocity are written back to the
//!    bodies, so the next row sees a velocity the joints allow.
//!
//! With `u` the stacked body velocities, `J` the stacked link Jacobians and `M_b` the body masses
//! and inertias, the three steps are `v ← v + (Jᵀ M_b J)⁻¹ Jᵀ M_b (u − J v)`, the projection of the
//! body velocities on the motions the tree allows, least in kinetic energy. It is the result exact
//! joint reaction impulses would give. The positions are integrated in generalized coordinates,
//! and the link poses are handed to the solver as the bodies' displacement in the step, so links
//! cannot drift apart at a joint.
//!
//! A tree edge is also an ordinary six-axis joint with every axis free between the parent's body
//! and the link's body. It applies no impulse; it exists so the constraint graph, the islands, the
//! collision filter between joined bodies and continuous collision treat the tree as connected.

use super::dynamics::{dot6, inertia_mul};
use super::joint::{self, ArticulationError, AxisDef, JointKind, LinkDef, LinkJoint};
use super::tree::{Articulation, link_velocities};
use crate::body::{Body, BodyDef, BodyType, NULL};
use crate::det_math::{DetMath, PinnedLibm};
use crate::float::det_clamp;
use crate::island::AWAKE_SET;
use crate::joint::{JointDef, JointError, JointId, JointSet, SixDofJointDef};
use crate::linalg::{Mat3, Quaternion, Transform, Vec3};
use crate::solver::tasks::TaskExecutor;
use crate::solver::{
    BodyState, BulletSpeed, SolverMath, StepContext, SubstepConstraintHook, body_active_in_filter,
};
use crate::state::{DetReader, DetStateError, DetWriter};
use crate::world::{BodyError, BodyId, World};
use std::collections::BTreeMap;

/// Sweeps over a tree's limit, motor and friction rows each time the tree is brought up to date
/// with the bodies.
const ROW_SWEEPS: u32 = 4;

/// Fraction of a joint limit violation removed per substep by moving the coordinate.
const LIMIT_CORRECTION: f32 = 0.2;

/// State index of a link whose body takes no part in the step.
const NO_STATE: usize = usize::MAX;

/// Handle of an articulation in a [`World`].
///
/// A handle goes stale when its articulation is destroyed or dissolved; every call then refuses it,
/// also after the slot is used again.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ArticulationId {
    index: u32,
    generation: u32,
}

impl ArticulationId {
    /// Slot of the articulation in the world.
    #[must_use]
    pub const fn index(self) -> u32 {
        self.index
    }

    /// How many articulations used the slot before this one.
    #[must_use]
    pub const fn generation(self) -> u32 {
        self.generation
    }
}

/// One link of an articulation in a world: the joint to its parent and the body that gives the
/// link its shape, mass and material.
#[derive(Clone, Debug, PartialEq)]
pub struct ArticulationLinkDef {
    /// The caller's stable name for the link, unique in the articulation.
    pub key: u32,
    /// The parent link's key, or `None` for the root link, whose joint attaches it to the world.
    pub parent: Option<u32>,
    /// The joint to the parent.
    pub joint: LinkJoint,
    /// The link's body. It must be dynamic. Its position, rotation and velocities are ignored: the
    /// pose follows from the joints, and the link starts at rest. Mass, center of mass and inertia
    /// of the link are those of the body.
    pub body: BodyDef,
    /// Whether the link collides with its parent link. Joined links ignore each other by default.
    pub collide_with_parent: bool,
}

/// An articulation to build in a world.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WorldArticulationDef {
    /// The links, in any order.
    pub links: Vec<ArticulationLinkDef>,
    /// The starting generalized position, laid out like [`Articulation::positions`]; empty for the
    /// rest pose, in which every joint has its two frames together.
    pub positions: Vec<f32>,
}

/// Why a call on an articulation in a world was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorldArticulationError {
    /// The links do not form one tree, or a value is bad.
    Tree(ArticulationError),
    /// The body of the link with key `link` was refused.
    Body {
        /// Key of the link.
        link: u32,
        /// Why its body was refused.
        error: BodyError,
    },
    /// The body of the link with this key is not dynamic.
    LinkNotDynamic(u32),
    /// The joint that ties the link with key `link` to its parent in the constraint graph was
    /// refused.
    Joint {
        /// Key of the link.
        link: u32,
        /// Why the joint was refused.
        error: JointError,
    },
    /// The handle names no articulation: it was destroyed or dissolved, or never existed.
    StaleId,
    /// The articulation has no link with this key.
    UnknownLink(u32),
}

impl core::fmt::Display for WorldArticulationError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match *self {
            Self::Tree(error) => write!(f, "{error}"),
            Self::Body { link, error } => write!(f, "the body of link {link} was refused: {error}"),
            Self::LinkNotDynamic(link) => write!(f, "the body of link {link} is not dynamic"),
            Self::Joint { link, error } => {
                write!(f, "the graph joint of link {link} was refused: {error}")
            }
            Self::StaleId => write!(f, "the handle names no articulation"),
            Self::UnknownLink(link) => write!(f, "the articulation has no link with key {link}"),
        }
    }
}

impl std::error::Error for WorldArticulationError {}

impl From<ArticulationError> for WorldArticulationError {
    fn from(error: ArticulationError) -> Self {
        Self::Tree(error)
    }
}

/// How a tree takes part in the step being solved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TreeMode {
    /// Every link body is awake and dynamic: the tree is solved.
    Live,
    /// No link body is awake, or a subset step leaves them all out: the tree is left alone.
    Skipped,
    /// Some link bodies are awake and some are not (one was disabled, its type was changed, or a
    /// subset step leaves it out): the awake ones are held still.
    Frozen,
}

/// An articulation and the bodies of its links.
#[derive(Clone, Debug)]
pub(crate) struct WorldTree {
    tree: Articulation,
    /// Per link, in the tree's canonical order: its body.
    bodies: Vec<i32>,
    /// Per link: the graph joint to the parent's body, `NULL` for the root.
    edges: Vec<i32>,
    // Scratch of the step being solved; rebuilt by `begin_step`.
    mode: TreeMode,
    /// The tree is frozen only because a subset step leaves some of its links out, so the held links
    /// get their velocities back after the step.
    left_out: bool,
    /// Per link: index of its body in the solver's state array.
    state_index: Vec<usize>,
    /// Per link: the body's center of mass and rotation when the step began.
    start_center: Vec<Vec3>,
    start_q: Vec<Quaternion>,
    /// Per link: the world inertia the solver uses for the body through the step.
    start_inertia: Vec<Mat3>,
    /// Per link: the velocities last written to the solver.
    last_v: Vec<Vec3>,
    last_w: Vec<Vec3>,
    /// The generalized position when the step began, and the displacement since.
    q_start: Vec<f32>,
    step_disp: Vec<f32>,
    /// Generalized impulse gathered from the bodies, then the velocity change it gives.
    gathered: Vec<f64>,
}

impl WorldTree {
    fn new(tree: Articulation, bodies: Vec<i32>, edges: Vec<i32>) -> Self {
        let links = tree.links.len();
        let nv = tree.v.len();
        let nq = tree.q.len();
        Self {
            tree,
            bodies,
            edges,
            mode: TreeMode::Skipped,
            left_out: false,
            state_index: vec![NO_STATE; links],
            start_center: vec![Vec3::ZERO; links],
            start_q: vec![Quaternion::IDENTITY; links],
            start_inertia: vec![Mat3::ZERO; links],
            last_v: vec![Vec3::ZERO; links],
            last_w: vec![Vec3::ZERO; links],
            q_start: vec![0.0; nq],
            step_disp: vec![0.0; nv],
            gathered: vec![0.0; nv],
        }
    }

    /// Takes mass, center of mass and inertia of every link from its body.
    fn refresh_mass(&mut self, bodies: &[Body]) {
        for (link, &id) in self.tree.links.iter_mut().zip(&self.bodies) {
            let body = &bodies[id as usize];
            link.def.mass = body.mass;
            link.def.center_of_mass = body.local_center;
            link.def.inertia = body.inertia;
        }
    }

    /// Decides how the tree takes part in the step and, for a live tree, brings mass, kinematics,
    /// the factorization and the rows up to date.
    fn begin_step(
        &mut self,
        world: &World,
        ctx: &StepContext,
        math: &dyn DetMath,
        active_filter: Option<&[bool]>,
    ) {
        let bodies = &world.bodies;
        let mut awake = 0usize;
        let mut ready = 0usize;
        for (index, &id) in self.state_index.iter_mut().zip(&self.bodies) {
            let body = &bodies[id as usize];
            let can_move = body.alive && body.set_index == AWAKE_SET && body.is_dynamic();
            let live = can_move && body_active_in_filter(bodies, active_filter, id);
            ready += usize::from(can_move);
            *index = if live { body.local_index as usize } else { NO_STATE };
            awake += usize::from(live);
        }
        self.mode = if awake == self.bodies.len() {
            TreeMode::Live
        } else if awake == 0 {
            TreeMode::Skipped
        } else {
            TreeMode::Frozen
        };
        self.left_out = self.mode == TreeMode::Frozen && ready == self.bodies.len();
        if self.left_out {
            for (i, &id) in self.bodies.iter().enumerate() {
                self.last_v[i] = bodies[id as usize].linear_velocity;
                self.last_w[i] = bodies[id as usize].angular_velocity;
            }
        }
        if self.mode != TreeMode::Live {
            return;
        }

        self.refresh_mass(bodies);
        for (i, &id) in self.bodies.iter().enumerate() {
            let body = &bodies[id as usize];
            self.start_center[i] = body.center;
            self.start_q[i] = body.transform.q;
            self.start_inertia[i] = body.inertia.rotate_tensor(body.transform.q.to_matrix());
        }
        self.tree.update_kinematics(math);
        // The body velocities the solver starts from are compared with these, so a velocity the
        // caller gave a link body between steps enters the tree as an impulse.
        for (i, link) in self.tree.links.iter().enumerate() {
            self.last_v[i] = link.vel;
            self.last_w[i] = link.omega;
        }

        // Row impulses are kept per substep; rescale the warm start when the substep changes.
        let h = f64::from(ctx.h);
        let rate = 1.0 / h;
        if self.tree.impulse_rate != rate {
            let scale = if self.tree.impulse_rate > 0.0 {
                self.tree.impulse_rate / rate
            } else {
                0.0
            };
            for impulses in &mut self.tree.impulses {
                impulses.motor *= scale;
                impulses.friction *= scale;
                impulses.lower *= scale;
                impulses.upper *= scale;
            }
            self.tree.impulse_rate = rate;
        }

        self.tree.compute_mass();
        self.tree.factor_mass(h);
        self.tree.build_rows();
        self.q_start.copy_from_slice(&self.tree.q);
        self.step_disp.fill(0.0);
    }

    /// Sums, on the joints, the impulses the solver applied to the link bodies since the last
    /// write-back. Returns whether any body changed.
    fn gather(&mut self, states: &[BodyState]) -> bool {
        let nv = self.tree.v.len();
        self.gathered.fill(0.0);
        let mut any = false;
        for (i, link) in self.tree.links.iter().enumerate() {
            let state = &states[self.state_index[i]];
            let dv = state.v - self.last_v[i];
            let dw = state.w - self.last_w[i];
            if dv == Vec3::ZERO && dw == Vec3::ZERO {
                continue;
            }
            if !(dv.is_finite() && dw.is_finite()) {
                continue;
            }
            any = true;
            let m = f64::from(link.def.mass);
            let turn = [f64::from(dw.x), f64::from(dw.y), f64::from(dw.z)];
            let [nx, ny, nz] = inertia_mul(self.start_inertia[i], turn);
            let wrench = [
                m * f64::from(dv.x),
                m * f64::from(dv.y),
                m * f64::from(dv.z),
                nx,
                ny,
                nz,
            ];
            let columns = &self.tree.jac[i * nv..(i + 1) * nv];
            for &c in &self.tree.anc[link.anc_start..link.anc_start + link.anc_len] {
                let c = c as usize;
                self.gathered[c] += dot6(columns[c], wrench);
            }
        }
        any
    }

    /// Turns the gathered impulse into a velocity change; zero when it is not finite.
    fn solve_gathered(&mut self) {
        self.tree.factor.solve(&mut self.gathered);
        if self.gathered.iter().any(|x| !x.is_finite()) {
            self.gathered.fill(0.0);
        }
    }

    /// Adds the solved velocity change to the generalized velocity.
    fn apply_gathered(&mut self) {
        for (v, change) in self.tree.v.iter_mut().zip(&self.gathered) {
            *v = (f64::from(*v) + change) as f32;
        }
    }

    /// Writes the link velocities of the generalized velocity to the solver.
    fn scatter_velocities(&mut self, states: &mut [BodyState]) {
        link_velocities(&mut self.tree.links, &self.tree.axis_world, &self.tree.v);
        for (i, link) in self.tree.links.iter().enumerate() {
            let state = &mut states[self.state_index[i]];
            state.v = link.vel;
            state.w = link.omega;
            self.last_v[i] = link.vel;
            self.last_w[i] = link.omega;
        }
    }

    /// Writes the link poses to the solver as displacement since the step began.
    fn scatter_poses(&self, states: &mut [BodyState]) {
        for (i, link) in self.tree.links.iter().enumerate() {
            let state = &mut states[self.state_index[i]];
            state.dp = link.com - self.start_center[i];
            let dq = link.pose.q.mul_quat(self.start_q[i].conjugate());
            // The same rotation with a positive scalar part, so the solver's small-angle reads of
            // the displacement hold.
            state.dq = if dq.s < 0.0 {
                Quaternion { v: -dq.v, s: -dq.s }
            } else {
                dq
            };
        }
    }

    /// Brings the tree up to date with what the solver did to the link bodies, re-solves the tree's
    /// own rows and writes the result back.
    fn project(&mut self, states: &mut [BodyState], ctx: &StepContext) {
        if !self.gather(states) {
            return;
        }
        self.solve_gathered();
        self.apply_gathered();
        let h = f64::from(ctx.h);
        self.tree.sweep_rows(h, 1.0 / h, ROW_SWEEPS, false);
        self.scatter_velocities(states);
    }

    /// Start of a substep: the solver has integrated forces and warm started its rows.
    fn begin_substep(&mut self, states: &mut [BodyState], ctx: &StepContext) {
        if self.gather(states) {
            self.solve_gathered();
        }
        // Gravity, forces and damping on the link bodies arrive through the gathered impulse; the
        // tree adds its joint forces, link wrenches, joint damping and velocity-dependent terms.
        self.tree.accelerations(Vec3::ZERO);
        let h = f64::from(ctx.h);
        let tree = &mut self.tree;
        for ((v, a), change) in tree.v.iter_mut().zip(&tree.rhs).zip(&self.gathered) {
            *v = (f64::from(*v) + h * a + change) as f32;
        }
        tree.sweep_rows(h, 1.0 / h, ROW_SWEEPS, true);
        self.scatter_velocities(states);
    }

    /// After the solver integrated positions: integrates the joints instead and hands the link
    /// poses back.
    fn integrate(&mut self, states: &mut [BodyState], ctx: &StepContext, math: &dyn DetMath) {
        if self.gather(states) {
            self.solve_gathered();
            self.apply_gathered();
            let h = f64::from(ctx.h);
            self.tree.sweep_rows(h, 1.0 / h, ROW_SWEEPS, false);
        }
        let tree = &mut self.tree;
        for link in &tree.links {
            let kind = link.def.joint.kind;
            let dofs = link.dof..link.dof + link.ndof;
            for (d, v) in tree.disp[dofs.clone()].iter_mut().zip(&tree.v[dofs.clone()]) {
                *d = ctx.h * *v;
            }
            let coords = link.coord..link.coord + kind.coordinate_count();
            joint::advance(kind, &mut tree.q[coords], &tree.disp[dofs], math);
        }
        for (total, d) in self.step_disp.iter_mut().zip(&tree.disp) {
            *total += *d;
        }
        tree.restore_limits(LIMIT_CORRECTION);
        tree.update_kinematics(math);
        tree.compute_mass();
        tree.factor_mass(f64::from(ctx.h));
        tree.build_rows();
        self.scatter_velocities(states);
        self.scatter_poses(states);
    }

    /// Holds the awake links of a frozen tree where they are.
    fn pin(&self, states: &mut [BodyState]) {
        for &index in &self.state_index {
            if index == NO_STATE {
                continue;
            }
            let state = &mut states[index];
            state.v = Vec3::ZERO;
            state.w = Vec3::ZERO;
            state.dp = Vec3::ZERO;
            state.dq = Quaternion::IDENTITY;
        }
    }

    /// Gives the links held in a subset step the velocities they had before it.
    fn restore_velocities(&self, bodies: &mut [Body]) {
        for (i, &id) in self.bodies.iter().enumerate() {
            if self.state_index[i] != NO_STATE {
                bodies[id as usize].linear_velocity = self.last_v[i];
                bodies[id as usize].angular_velocity = self.last_w[i];
            }
        }
    }

    /// The fraction of the step at which continuous collision stopped a link, when it stopped one.
    fn impact_fraction(&self, world: &World) -> Option<f32> {
        let mut fraction: Option<f32> = None;
        for (i, &id) in self.bodies.iter().enumerate() {
            let body = &world.bodies[id as usize];
            if !body.alive || !body.had_time_of_impact {
                continue;
            }
            let event = world.ccd_hit_events.iter().find(|e| e.fast_body.raw() == id);
            let at = if let Some(event) = event {
                event.fraction
            } else {
                // No event names the body: read the fraction off the path of its center.
                let path = self.tree.links[i].com - self.start_center[i];
                let length_sq = path.dot(path);
                if length_sq > 0.0 {
                    (body.center - self.start_center[i]).dot(path) / length_sq
                } else {
                    0.0
                }
            };
            let at = if at.is_finite() {
                det_clamp(at, 0.0, 1.0)
            } else {
                0.0
            };
            fraction = Some(match fraction {
                Some(least) if least <= at => least,
                _ => at,
            });
        }
        fraction
    }

    /// Puts the tree at `fraction` of the way it moved in the step. Its speeds stay; `return_gravity`
    /// takes back what gravity added after that point.
    fn rewind(&mut self, fraction: f32, math: &dyn DetMath) {
        let tree = &mut self.tree;
        tree.q.copy_from_slice(&self.q_start);
        for d in &mut self.step_disp {
            *d *= fraction;
        }
        for link in &tree.links {
            let kind = link.def.joint.kind;
            let dofs = link.dof..link.dof + link.ndof;
            let coords = link.coord..link.coord + kind.coordinate_count();
            joint::advance(kind, &mut tree.q[coords], &self.step_disp[dofs], math);
        }
        tree.update_kinematics(math);
    }

    /// Takes back the gravity the links gathered over `time_loss` seconds, the part of the step after
    /// the tree was stopped. The continuous pass does the same for a body outside a tree.
    fn return_gravity(&mut self, world: &World, time_loss: f32) {
        self.tree.compute_mass();
        self.tree.factor_mass(1.0 / self.tree.impulse_rate);
        let nv = self.tree.v.len();
        self.gathered.fill(0.0);
        for (i, link) in self.tree.links.iter().enumerate() {
            let body = &world.bodies[self.bodies[i] as usize];
            let dv = body
                .motion_locks
                .mask_linear(world.def.gravity.scale(-time_loss * body.gravity_scale));
            let m = f64::from(link.def.mass);
            let wrench = [
                m * f64::from(dv.x),
                m * f64::from(dv.y),
                m * f64::from(dv.z),
                0.0,
                0.0,
                0.0,
            ];
            let columns = &self.tree.jac[i * nv..(i + 1) * nv];
            for &c in &self.tree.anc[link.anc_start..link.anc_start + link.anc_len] {
                let c = c as usize;
                self.gathered[c] += dot6(columns[c], wrench);
            }
        }
        self.solve_gathered();
        self.apply_gathered();
        link_velocities(&mut self.tree.links, &self.tree.axis_world, &self.tree.v);
    }

    fn save(&self, w: &mut DetWriter) {
        let tree = &self.tree;
        w.length(tree.links.len());
        for (i, link) in tree.links.iter().enumerate() {
            let def = &link.def;
            w.u32(def.key);
            w.bool(def.parent.is_some());
            w.u32(def.parent.unwrap_or(0));
            w.u8(kind_tag(def.joint.kind));
            save_transform(w, def.joint.parent_frame);
            save_transform(w, def.joint.child_frame);
            for axis in &tree.axes[link.dof..link.dof + link.ndof] {
                save_axis(w, axis);
            }
            w.i32(self.bodies[i]);
            w.i32(self.edges[i]);
            link.force.save(w);
            link.torque.save(w);
        }
        w.seq(&tree.q, |w, x| w.f32(*x));
        w.seq(&tree.v, |w, x| w.f32(*x));
        w.seq(&tree.tau, |w, x| w.f32(*x));
        for impulses in &tree.impulses {
            w.f64(impulses.motor);
            w.f64(impulses.friction);
            w.f64(impulses.lower);
            w.f64(impulses.upper);
        }
        w.f64(tree.impulse_rate);
    }

    fn load(
        r: &mut DetReader<'_>,
        bodies: &[Body],
        joints: &JointSet,
        slot: u32,
        owners: &mut BTreeMap<i32, u32>,
    ) -> Result<Self, DetStateError> {
        let count = r.length()?;
        if count == 0 {
            return Err(bad("an articulation holds no link"));
        }
        let mut defs: Vec<LinkDef> = Vec::new();
        let mut link_bodies: Vec<i32> = Vec::new();
        let mut edges: Vec<i32> = Vec::new();
        let mut wrenches: Vec<(Vec3, Vec3)> = Vec::new();
        for _ in 0..count {
            let key = r.u32()?;
            let has_parent = r.bool()?;
            let parent_key = r.u32()?;
            let kind = kind_from_tag(r.u8()?)?;
            let parent_frame = load_transform(r)?;
            let child_frame = load_transform(r)?;
            let mut axes = [AxisDef::default(); 6];
            for axis in axes.iter_mut().take(kind.dof_count()) {
                *axis = load_axis(r)?;
            }
            let body = r.i32()?;
            let edge = r.i32()?;
            let force = Vec3::load(r)?;
            let torque = Vec3::load(r)?;
            if !(unit_length(parent_frame.q) && unit_length(child_frame.q)) {
                return Err(bad("a joint frame rotation is not of unit length"));
            }
            if !(force.is_finite() && torque.is_finite()) {
                return Err(bad("a link wrench is not finite"));
            }
            let alive = usize::try_from(body)
                .ok()
                .and_then(|i| bodies.get(i))
                .is_some_and(|b| b.alive);
            if !alive {
                return Err(bad("a link names a body that does not exist"));
            }
            if owners.insert(body, slot).is_some() {
                return Err(bad("two links share a body"));
            }
            defs.push(LinkDef {
                key,
                parent: has_parent.then_some(parent_key),
                joint: LinkJoint {
                    kind,
                    parent_frame,
                    child_frame,
                    axes,
                },
                mass: 1.0,
                center_of_mass: Vec3::ZERO,
                inertia: Mat3::ZERO,
            });
            link_bodies.push(body);
            edges.push(edge);
            wrenches.push((force, torque));
        }

        let mut tree = Articulation::new(&defs, &PinnedLibm)
            .map_err(|error| DetStateError::bad_value(format!("articulation section: {error}")))?;
        for (i, def) in defs.iter().enumerate() {
            let link = &mut tree.links[i];
            if link.def.key != def.key {
                return Err(bad("the links are not in canonical order"));
            }
            // The saved frames are stored as they are: normalizing them again could move a bit.
            link.def.joint.parent_frame = def.joint.parent_frame;
            link.def.joint.child_frame = def.joint.child_frame;
            link.force = wrenches[i].0;
            link.torque = wrenches[i].1;
            let parent_body = link.parent.map(|p| link_bodies[p]);
            match parent_body {
                None => {
                    if edges[i] != NULL {
                        return Err(bad("the root link names a graph joint"));
                    }
                }
                Some(parent_body) => {
                    let joined = joints
                        .get(JointId(edges[i]))
                        .is_ok_and(|j| j.body_a == parent_body && j.body_b == link_bodies[i]);
                    if !joined {
                        return Err(bad("a link's graph joint does not join it to its parent"));
                    }
                }
            }
        }

        let q = r.seq(|r| r.f32())?;
        let v = r.seq(|r| r.f32())?;
        let tau = r.seq(|r| r.f32())?;
        let nv = tree.v.len();
        if q.len() != tree.q.len() || v.len() != nv || tau.len() != nv {
            return Err(bad("a state array has the wrong length"));
        }
        if q.iter().chain(&v).chain(&tau).any(|x| !x.is_finite()) {
            return Err(bad("a state value is not finite"));
        }
        for link in &tree.links {
            let kind = link.def.joint.kind;
            let rotation = match kind {
                JointKind::Spherical => Some(link.coord),
                JointKind::Free => Some(link.coord + 3),
                JointKind::Fixed | JointKind::Revolute | JointKind::Prismatic => None,
            };
            if let Some(at) = rotation {
                let length_sq: f32 = q[at..at + 4].iter().map(|x| x * x).sum();
                if !(0.998..=1.002).contains(&length_sq) {
                    return Err(bad("a joint rotation is not of unit length"));
                }
            }
        }
        tree.q.copy_from_slice(&q);
        tree.v.copy_from_slice(&v);
        tree.tau.copy_from_slice(&tau);
        for impulses in &mut tree.impulses {
            impulses.motor = r.f64()?;
            impulses.friction = r.f64()?;
            impulses.lower = r.f64()?;
            impulses.upper = r.f64()?;
            let finite = impulses.motor.is_finite()
                && impulses.friction.is_finite()
                && impulses.lower.is_finite()
                && impulses.upper.is_finite();
            if !finite {
                return Err(bad("a row impulse is not finite"));
            }
        }
        let rate = r.f64()?;
        if !rate.is_finite() || rate < 0.0 {
            return Err(bad("the impulse rate is not a finite, non-negative number"));
        }
        tree.impulse_rate = rate;

        let mut loaded = Self::new(tree, link_bodies, edges);
        loaded.refresh_mass(bodies);
        loaded.tree.update_kinematics(&PinnedLibm);
        Ok(loaded)
    }
}

fn bad(detail: &str) -> DetStateError {
    DetStateError::bad_value(format!("articulation section: {detail}"))
}

fn unit_length(q: Quaternion) -> bool {
    let length_sq = q.v.dot(q.v) + q.s * q.s;
    (0.998..=1.002).contains(&length_sq)
}

const fn kind_tag(kind: JointKind) -> u8 {
    match kind {
        JointKind::Fixed => 0,
        JointKind::Revolute => 1,
        JointKind::Prismatic => 2,
        JointKind::Spherical => 3,
        JointKind::Free => 4,
    }
}

fn kind_from_tag(tag: u8) -> Result<JointKind, DetStateError> {
    match tag {
        0 => Ok(JointKind::Fixed),
        1 => Ok(JointKind::Revolute),
        2 => Ok(JointKind::Prismatic),
        3 => Ok(JointKind::Spherical),
        4 => Ok(JointKind::Free),
        _ => Err(bad("unknown joint kind")),
    }
}

fn save_transform(w: &mut DetWriter, transform: Transform) {
    transform.p.save(w);
    transform.q.save(w);
}

fn load_transform(r: &mut DetReader<'_>) -> Result<Transform, DetStateError> {
    let p = Vec3::load(r)?;
    let q = Quaternion::load(r)?;
    Ok(Transform::new(p, q))
}

fn save_axis(w: &mut DetWriter, axis: &AxisDef) {
    w.f32(axis.armature);
    w.f32(axis.damping);
    w.f32(axis.friction);
    w.bool(axis.enable_limit);
    w.f32(axis.lower);
    w.f32(axis.upper);
    w.bool(axis.enable_motor);
    w.f32(axis.motor_speed);
    w.f32(axis.max_motor_force);
}

fn load_axis(r: &mut DetReader<'_>) -> Result<AxisDef, DetStateError> {
    Ok(AxisDef {
        armature: r.f32()?,
        damping: r.f32()?,
        friction: r.f32()?,
        enable_limit: r.bool()?,
        lower: r.f32()?,
        upper: r.f32()?,
        enable_motor: r.bool()?,
        motor_speed: r.f32()?,
        max_motor_force: r.f32()?,
    })
}

/// The articulations of a world.
#[derive(Clone, Debug, Default)]
pub(crate) struct ArticulationStore {
    /// One entry per slot ever used; `None` once its articulation is gone.
    slots: Vec<Option<WorldTree>>,
    /// Per slot: how many articulations used it before the current one.
    generations: Vec<u32>,
    /// Empty slots; the last one is used next.
    free: Vec<u32>,
    /// Body of a link to the slot of its articulation.
    body_owner: BTreeMap<i32, u32>,
}

impl ArticulationStore {
    /// Whether the world never held an articulation.
    pub(crate) fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// Slot of the articulation that owns `body`.
    pub(crate) fn owner_of(&self, body: i32) -> Option<u32> {
        self.body_owner.get(&body).copied()
    }

    fn slot_of(&self, id: ArticulationId) -> Option<usize> {
        let index = id.index as usize;
        let live = self.generations.get(index) == Some(&id.generation)
            && self.slots.get(index).is_some_and(Option::is_some);
        live.then_some(index)
    }

    fn get(&self, id: ArticulationId) -> Option<&WorldTree> {
        self.slot_of(id).and_then(|index| self.slots[index].as_ref())
    }

    fn insert(&mut self, tree: WorldTree) -> ArticulationId {
        let index = if let Some(index) = self.free.pop() {
            index
        } else {
            self.slots.push(None);
            self.generations.push(0);
            (self.slots.len() - 1) as u32
        };
        for &body in &tree.bodies {
            self.body_owner.insert(body, index);
        }
        self.slots[index as usize] = Some(tree);
        ArticulationId {
            index,
            generation: self.generations[index as usize],
        }
    }

    /// Empties a slot and returns what it held.
    fn remove_slot(&mut self, index: usize) -> Option<WorldTree> {
        let tree = self.slots.get_mut(index)?.take()?;
        for body in &tree.bodies {
            self.body_owner.remove(body);
        }
        self.generations[index] = self.generations[index].wrapping_add(1);
        self.free.push(index as u32);
        Some(tree)
    }

    fn live(&self) -> impl Iterator<Item = &WorldTree> {
        self.slots.iter().flatten()
    }

    /// Writes the body of the snapshot section: every slot, then the list of empty slots.
    pub(crate) fn save(&self, w: &mut DetWriter) {
        w.length(self.slots.len());
        for (slot, generation) in self.slots.iter().zip(&self.generations) {
            w.u32(*generation);
            w.bool(slot.is_some());
            if let Some(tree) = slot {
                tree.save(w);
            }
        }
        w.seq(&self.free, |w, index| w.u32(*index));
    }

    /// Reads the body of the snapshot section against the bodies and joints already loaded.
    ///
    /// # Errors
    ///
    /// A [`DetStateError`] when the bytes end early or name a body, joint, link order or value the
    /// world cannot hold.
    pub(crate) fn load(
        r: &mut DetReader<'_>,
        bodies: &[Body],
        joints: &JointSet,
    ) -> Result<Self, DetStateError> {
        let count = r.length()?;
        if count == 0 {
            return Err(bad("the section holds no slot"));
        }
        let mut store = Self::default();
        for index in 0..count {
            store.generations.push(r.u32()?);
            let slot = if r.bool()? {
                Some(WorldTree::load(
                    r,
                    bodies,
                    joints,
                    index as u32,
                    &mut store.body_owner,
                )?)
            } else {
                None
            };
            store.slots.push(slot);
        }
        store.free = r.seq(|r| r.u32())?;
        let empty = store.slots.iter().filter(|slot| slot.is_none()).count();
        if store.free.len() != empty {
            return Err(bad("the empty-slot list does not match the slots"));
        }
        let mut seen = vec![false; count];
        for &index in &store.free {
            let index = index as usize;
            let free = store.slots.get(index).is_some_and(Option::is_none);
            if !free || seen[index] {
                return Err(bad("the empty-slot list names a slot twice or one in use"));
            }
            seen[index] = true;
        }
        Ok(store)
    }
}

/// Runs the articulations of `world` inside the solver's substeps, in front of `inner`.
struct LinkHook<'a, 'h> {
    trees: &'a mut [Option<WorldTree>],
    inner: Option<&'a mut (dyn SubstepConstraintHook + 'h)>,
    math: &'a dyn DetMath,
    /// The bodies a subset step advances (`World::step_body_subset`); `None` advances all.
    active_filter: Option<&'a [bool]>,
}

impl SubstepConstraintHook for LinkHook<'_, '_> {
    fn prepare(&mut self, world: &World, ctx: &StepContext) {
        if let Some(inner) = self.inner.as_deref_mut() {
            inner.prepare(world, ctx);
        }
        for tree in self.trees.iter_mut().flatten() {
            tree.begin_step(world, ctx, self.math, self.active_filter);
        }
    }

    fn warm_start(&mut self, world: &World, states: &mut [BodyState]) {
        if let Some(inner) = self.inner.as_deref_mut() {
            inner.warm_start(world, states);
        }
    }

    fn pre_solve_substep(&mut self, world: &World, states: &mut [BodyState], ctx: &StepContext) {
        if let Some(inner) = self.inner.as_deref_mut() {
            inner.pre_solve_substep(world, states, ctx);
        }
        for tree in self.trees.iter_mut().flatten() {
            match tree.mode {
                TreeMode::Live => tree.begin_substep(states, ctx),
                TreeMode::Frozen => tree.pin(states),
                TreeMode::Skipped => {}
            }
        }
    }

    fn solve(&mut self, world: &World, states: &mut [BodyState], ctx: &StepContext, use_bias: bool) {
        if let Some(inner) = self.inner.as_deref_mut() {
            inner.solve(world, states, ctx, use_bias);
        }
        self.project(states, ctx);
    }

    fn post_solve_substep(&mut self, world: &World, states: &mut [BodyState], ctx: &StepContext) {
        if let Some(inner) = self.inner.as_deref_mut() {
            inner.post_solve_substep(world, states, ctx);
        }
        self.project(states, ctx);
    }

    fn post_integrate(&mut self, world: &World, states: &mut [BodyState], ctx: &StepContext) {
        if let Some(inner) = self.inner.as_deref_mut() {
            inner.post_integrate(world, states, ctx);
        }
        for tree in self.trees.iter_mut().flatten() {
            match tree.mode {
                TreeMode::Live => tree.integrate(states, ctx, self.math),
                TreeMode::Frozen => tree.pin(states),
                TreeMode::Skipped => {}
            }
        }
    }

    fn post_restitution(&mut self, world: &World, states: &mut [BodyState], ctx: &StepContext) {
        if let Some(inner) = self.inner.as_deref_mut() {
            inner.post_restitution(world, states, ctx);
        }
        self.project(states, ctx);
    }
}

impl LinkHook<'_, '_> {
    /// Projects every live tree and holds every frozen one, in slot order.
    fn project(&mut self, states: &mut [BodyState], ctx: &StepContext) {
        for tree in self.trees.iter_mut().flatten() {
            match tree.mode {
                TreeMode::Live => tree.project(states, ctx),
                TreeMode::Frozen => tree.pin(states),
                TreeMode::Skipped => {}
            }
        }
    }
}

/// Solves one step of a world that holds articulations.
///
/// The trees run on the calling thread in slot order through a substep hook, so the result does
/// not depend on the number of worker threads. After the solver's continuous pass, a tree with a
/// link that was stopped at a time of impact is put back, as a whole, to that fraction of its step and
/// gives back the gravity of the rest of it.
pub(crate) fn solve_with_links(
    world: &mut World,
    dt: f32,
    math: SolverMath<'_>,
    hook: Option<&mut dyn SubstepConstraintHook>,
    executor: &dyn TaskExecutor,
    bullet_speed: BulletSpeed,
    active_filter: Option<&[bool]>,
) {
    let _span = tracing::trace_span!("phys_core.articulation_links").entered();
    let mut trees = core::mem::take(&mut world.articulations.slots);
    for tree in trees.iter_mut().flatten() {
        tree.mode = TreeMode::Skipped;
        tree.left_out = false;
        // The tree's own bias carries the gyroscopic term; the body integrator must not add it
        // a second time.
        for &id in &tree.bodies {
            world.bodies[id as usize].gyroscopic = false;
        }
    }
    {
        let mut link_hook = LinkHook {
            trees: &mut trees,
            inner: hook,
            math: math.as_dyn(),
            active_filter,
        };
        world.solve_bodies(
            dt,
            math,
            Some(&mut link_hook),
            executor,
            bullet_speed,
            active_filter,
        );
    }
    for tree in trees.iter_mut().flatten() {
        if tree.left_out {
            tree.restore_velocities(&mut world.bodies);
        }
        if tree.mode != TreeMode::Live {
            continue;
        }
        let Some(fraction) = tree.impact_fraction(world) else {
            continue;
        };
        tree.rewind(fraction, math.as_dyn());
        tree.return_gravity(world, (1.0 - fraction) * dt);
        write_link_bodies(world, tree, false);
        // The move events were written before the tree was put back.
        for &id in &tree.bodies {
            let body = &world.bodies[id as usize];
            if body.alive
                && let Some(event) = world.events.body_move.get_mut(body.body_move_index as usize)
            {
                event.transform = body.transform;
            }
        }
    }
    world.articulations.slots = trees;
}

/// Puts every link body at its link's pose and velocity.
fn write_link_bodies(world: &mut World, tree: &WorldTree, wake: bool) {
    for (link, &id) in tree.tree.links.iter().zip(&tree.bodies) {
        if !world.bodies[id as usize].alive {
            continue;
        }
        world.set_body_transform_preserved(BodyId::from_raw(id), link.pose, wake);
        let body = &mut world.bodies[id as usize];
        body.linear_velocity = link.vel;
        body.angular_velocity = link.omega;
    }
}

impl World {
    /// Builds an articulation whose links collide, stack and sleep like any other body.
    ///
    /// Each link gets a dynamic body made from its [`ArticulationLinkDef::body`], placed where the
    /// joints put the link; mass, center of mass and inertia of the link are those of the body.
    /// Each link other than the root also gets one joint with every axis free to its parent's
    /// body, which counts in [`World::joint_count`]: it ties the tree together for islands,
    /// sleeping and the collision filter, and applies no force. Do not destroy those joints.
    ///
    /// The links' bodies are found with [`World::articulation_link_body`]. Ordinary joints may
    /// attach to them, which is also how a loop is closed. Contacts and joints act on the tree
    /// through its link Jacobians; their rows are sized for a free body, so a link should not be
    /// much lighter than what rests on it or hangs from it.
    ///
    /// # Errors
    ///
    /// A [`WorldArticulationError`] when the links do not form one tree, a link's body is not
    /// dynamic or is refused, or `positions` has the wrong length. Nothing is created then.
    pub fn create_articulation(
        &mut self,
        def: &WorldArticulationDef,
    ) -> Result<ArticulationId, WorldArticulationError> {
        let placeholder: Vec<LinkDef> = def
            .links
            .iter()
            .map(|link| LinkDef {
                key: link.key,
                parent: link.parent,
                joint: link.joint,
                mass: 1.0,
                center_of_mass: Vec3::ZERO,
                inertia: Mat3::ZERO,
            })
            .collect();
        let mut tree = Articulation::new(&placeholder, &PinnedLibm)?;
        if !def.positions.is_empty() {
            tree.set_positions(&def.positions, &PinnedLibm)?;
        }
        for link in &def.links {
            if link.body.body_type != BodyType::Dynamic {
                return Err(WorldArticulationError::LinkNotDynamic(link.key));
            }
            Self::validate_body_def(&link.body).map_err(|error| WorldArticulationError::Body {
                link: link.key,
                error,
            })?;
        }

        let count = tree.links.len();
        let mut bodies: Vec<i32> = Vec::with_capacity(count);
        let mut edges: Vec<i32> = Vec::with_capacity(count);
        let mut failure = None;
        for link in &tree.links {
            let key = link.def.key;
            let pose = link.pose;
            let Some(link_def) = def.links.iter().find(|link| link.key == key) else {
                failure = Some(WorldArticulationError::UnknownLink(key));
                break;
            };
            let mut body_def = link_def.body.clone();
            body_def.position = pose.p;
            body_def.rotation = pose.q;
            body_def.linear_velocity = Vec3::ZERO;
            body_def.angular_velocity = Vec3::ZERO;
            body_def.start_asleep = false;
            let body = match self.create_body(&body_def) {
                Ok(body) => body,
                Err(error) => {
                    failure = Some(WorldArticulationError::Body { link: key, error });
                    break;
                }
            };
            bodies.push(body.raw());
            let Some(parent) = link.parent else {
                edges.push(NULL);
                continue;
            };
            let joint_def = SixDofJointDef {
                base: JointDef {
                    collide_connected: link_def.collide_with_parent,
                    ..JointDef::default()
                },
                ..SixDofJointDef::default()
            };
            match self.create_six_dof_joint(BodyId::from_raw(bodies[parent]), body, &joint_def) {
                Ok(joint) => edges.push(joint.0),
                Err(error) => {
                    failure = Some(WorldArticulationError::Joint { link: key, error });
                    break;
                }
            }
        }
        if let Some(error) = failure {
            for &edge in &edges {
                if edge != NULL {
                    let destroyed = self.destroy_joint(JointId(edge));
                    debug_assert!(destroyed.is_ok(), "a graph joint made above must be destroyable");
                }
            }
            for &body in &bodies {
                self.destroy_body(BodyId::from_raw(body));
            }
            return Err(error);
        }

        for &body in &bodies {
            self.bodies[body as usize].gyroscopic = false;
        }
        let mut tree = WorldTree::new(tree, bodies, edges);
        tree.refresh_mass(&self.bodies);
        tree.tree.update_kinematics(&PinnedLibm);
        Ok(self.articulations.insert(tree))
    }

    /// Destroys an articulation together with the bodies of its links.
    ///
    /// # Errors
    ///
    /// [`WorldArticulationError::StaleId`] when `id` names no articulation.
    pub fn destroy_articulation(&mut self, id: ArticulationId) -> Result<(), WorldArticulationError> {
        let slot = self
            .articulations
            .slot_of(id)
            .ok_or(WorldArticulationError::StaleId)?;
        let Some(tree) = self.articulations.remove_slot(slot) else {
            return Err(WorldArticulationError::StaleId);
        };
        self.destroy_edges(&tree);
        for &body in &tree.bodies {
            self.destroy_body(BodyId::from_raw(body));
        }
        Ok(())
    }

    /// Takes an articulation apart: its links stay in the world as ordinary free dynamic bodies
    /// with the pose and velocity they have, the joints that tied them to their parents are
    /// destroyed, and `id` goes stale.
    ///
    /// # Errors
    ///
    /// [`WorldArticulationError::StaleId`] when `id` names no articulation.
    pub fn dissolve_articulation(&mut self, id: ArticulationId) -> Result<(), WorldArticulationError> {
        let slot = self
            .articulations
            .slot_of(id)
            .ok_or(WorldArticulationError::StaleId)?;
        self.dissolve_articulation_slot(slot as u32);
        Ok(())
    }

    /// Removes one link and its body from an articulation.
    ///
    /// A tree with a link taken out of its middle is no longer one tree, so the result is the same
    /// for every link: the articulation is dissolved as by [`World::dissolve_articulation`], then
    /// the body of the removed link is destroyed. Destroying a link's body with
    /// [`World::destroy_body`] does the same. To keep part of the tree articulated, build a new
    /// articulation from the remaining links.
    ///
    /// # Errors
    ///
    /// [`WorldArticulationError::StaleId`] when `id` names no articulation, or
    /// [`WorldArticulationError::UnknownLink`] when it has no link with `key`; nothing changes then.
    pub fn remove_articulation_link(
        &mut self,
        id: ArticulationId,
        key: u32,
    ) -> Result<(), WorldArticulationError> {
        if self.articulations.slot_of(id).is_none() {
            return Err(WorldArticulationError::StaleId);
        }
        let Some(body) = self.articulation_link_body(id, key) else {
            return Err(WorldArticulationError::UnknownLink(key));
        };
        // Destroying a link's body dissolves its articulation first.
        self.destroy_body(body);
        Ok(())
    }

    /// Dissolves the articulation in `slot`; does nothing when the slot is empty.
    pub(crate) fn dissolve_articulation_slot(&mut self, slot: u32) {
        let Some(tree) = self.articulations.remove_slot(slot as usize) else {
            return;
        };
        self.destroy_edges(&tree);
        for &body in &tree.bodies {
            let body = &mut self.bodies[body as usize];
            if body.alive {
                body.update_isotropic_inertia();
            }
        }
    }

    /// Destroys the graph joints of a tree that left the store.
    fn destroy_edges(&mut self, tree: &WorldTree) {
        for (i, &edge) in tree.edges.iter().enumerate() {
            let Some(parent) = tree.tree.links[i].parent else {
                continue;
            };
            // A joint the caller destroyed is skipped, also when its id now names another joint.
            let (a, b) = (tree.bodies[parent], tree.bodies[i]);
            let ours = self
                .joints
                .get(JointId(edge))
                .is_ok_and(|joint| joint.body_a == a && joint.body_b == b);
            if ours {
                let destroyed = self.destroy_joint(JointId(edge));
                debug_assert!(destroyed.is_ok(), "a live graph joint must be destroyable");
            }
        }
    }

    /// The articulation behind `id`: its state, joint settings, link poses and velocities.
    #[must_use]
    pub fn articulation(&self, id: ArticulationId) -> Option<&Articulation> {
        self.articulations.get(id).map(|tree| &tree.tree)
    }

    /// The articulation behind `id`, to change joint settings, joint forces and link wrenches.
    ///
    /// A sleeping articulation does not wake by itself: call [`World::wake_articulation`] after a
    /// change that should move it. Change positions and velocities with
    /// [`World::set_articulation_positions`] and [`World::set_articulation_velocities`], which also
    /// move the link bodies; a position written through this reference reaches the bodies only in
    /// the next step. [`Articulation::step`] must not be called on an articulation in a world.
    #[must_use]
    pub fn articulation_mut(&mut self, id: ArticulationId) -> Option<&mut Articulation> {
        let slot = self.articulations.slot_of(id)?;
        self.articulations.slots[slot].as_mut().map(|tree| &mut tree.tree)
    }

    /// The body of the link with `key`.
    #[must_use]
    pub fn articulation_link_body(&self, id: ArticulationId, key: u32) -> Option<BodyId> {
        let tree = self.articulations.get(id)?;
        let link = tree.tree.link_index(key)?;
        Some(BodyId::from_raw(tree.bodies[link]))
    }

    /// The articulation `body` is a link of.
    #[must_use]
    pub fn body_articulation(&self, body: BodyId) -> Option<ArticulationId> {
        let index = self.articulations.owner_of(body.raw())?;
        Some(ArticulationId {
            index,
            generation: self.articulations.generations[index as usize],
        })
    }

    /// Wakes every link of an articulation, and with them the island they are in.
    ///
    /// # Errors
    ///
    /// [`WorldArticulationError::StaleId`] when `id` names no articulation.
    pub fn wake_articulation(&mut self, id: ArticulationId) -> Result<(), WorldArticulationError> {
        let tree = self
            .articulations
            .get(id)
            .ok_or(WorldArticulationError::StaleId)?;
        let Some(&root) = tree.bodies.first() else {
            return Ok(());
        };
        self.wake_body(BodyId::from_raw(root));
        Ok(())
    }

    /// Replaces the generalized position and moves the link bodies to match. Wakes the
    /// articulation.
    ///
    /// # Errors
    ///
    /// [`WorldArticulationError::StaleId`], or [`WorldArticulationError::Tree`] when `q` has the
    /// wrong length or holds a value that is not finite; nothing changes then.
    pub fn set_articulation_positions(
        &mut self,
        id: ArticulationId,
        q: &[f32],
    ) -> Result<(), WorldArticulationError> {
        let slot = self
            .articulations
            .slot_of(id)
            .ok_or(WorldArticulationError::StaleId)?;
        let Some(mut tree) = self.articulations.slots[slot].take() else {
            return Err(WorldArticulationError::StaleId);
        };
        let result = tree.tree.set_positions(q, &PinnedLibm);
        if result.is_ok() {
            write_link_bodies(self, &tree, true);
        }
        self.articulations.slots[slot] = Some(tree);
        result.map_err(WorldArticulationError::Tree)
    }

    /// Replaces the generalized velocity and gives the link bodies the matching velocities. Wakes
    /// the articulation.
    ///
    /// # Errors
    ///
    /// [`WorldArticulationError::StaleId`], or [`WorldArticulationError::Tree`] when `v` has the
    /// wrong length or holds a value that is not finite; nothing changes then.
    pub fn set_articulation_velocities(
        &mut self,
        id: ArticulationId,
        v: &[f32],
    ) -> Result<(), WorldArticulationError> {
        let slot = self
            .articulations
            .slot_of(id)
            .ok_or(WorldArticulationError::StaleId)?;
        let Some(mut tree) = self.articulations.slots[slot].take() else {
            return Err(WorldArticulationError::StaleId);
        };
        let result = tree.tree.set_velocities(v);
        if result.is_ok() {
            for (link, &body) in tree.tree.links.iter().zip(&tree.bodies) {
                self.wake_body(BodyId::from_raw(body));
                let body = &mut self.bodies[body as usize];
                body.linear_velocity = link.vel;
                body.angular_velocity = link.omega;
            }
        }
        self.articulations.slots[slot] = Some(tree);
        result.map_err(WorldArticulationError::Tree)
    }

    /// Number of articulations in the world.
    #[must_use]
    pub fn articulation_count(&self) -> usize {
        self.articulations.live().count()
    }

    /// Number of links over all articulations; each is also one of the world's bodies.
    #[must_use]
    pub fn articulation_link_count(&self) -> usize {
        self.articulations.live().map(|tree| tree.tree.link_count()).sum()
    }

    /// Number of generalized velocities over all articulations: the rows of their joint-space
    /// systems.
    #[must_use]
    pub fn articulation_dof_count(&self) -> usize {
        self.articulations.live().map(|tree| tree.tree.dof_count()).sum()
    }
}
