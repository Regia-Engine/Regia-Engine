// SPDX-License-Identifier: MPL-2.0
//! [`ClothPreview`]: one garment simulated without a `World`, an app or a renderer, for editors,
//! exporters and scripted tests.
//!
//! It owns the [`ClothSolver`] a [`BoundGarment`] builds, the same one the in-game path steps, so
//! pins, soft attachments, maps, layers, stitches and per-edge tearing are the same code and the
//! same bits. Nothing in its API is an ECS type.
//!
//! [`ClothPreview::enable_learned`] adds the learned solver. A preview runs on one
//! [`GarmentLevel`] at a time and keeps one state across them: the XPBD solver holds the positions
//! and velocities of the learned steps too, so a change of level continues from what was shown. When
//! the learned solver's guard trips, the garment goes back to its pose and continues on XPBD.
//!
//! The learned level does not tear cloth and does not collide with the body.
//!
//! ```
//! # use regia_physics::cloth::{asset::SimMeshInput, garment::GarmentSource};
//! # use regia_physics::cloth::garment::build::{BodyPose, CookedGarment};
//! # use regia_physics::cloth::preview::{ClothPreview, PreviewBody};
//! # use regia_core::math::{Affine3A, Isometry, Vec3};
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let garment = GarmentSource::from_ron_str(
//!     r#"(format_version: 1, name: "patch", solver: Xpbd, layers: [(
//!         name: "cloth", sim_mesh: (source: "patch.glb", node: "Patch"),
//!         pattern_rest: RestMesh3d, rest_dihedrals: Flat, layer_index: 0,
//!         maps: { "pin": Sparse(default: 0.0, entries: [(0, 1.0), (1, 1.0)]) },
//!     )])"#,
//! )?;
//! let mesh = SimMeshInput {
//!     positions: vec![Vec3::ZERO, Vec3::X, Vec3::NEG_Y],
//!     triangles: vec![[0, 1, 2]],
//!     ..SimMeshInput::default()
//! };
//! let cooked = CookedGarment::cook(&garment, &[mesh], None)?;
//! let mut preview = ClothPreview::new(cooked, PreviewBody::default())?;
//! preview.set_pose(&BodyPose {
//!     root: Isometry::from_translation(Vec3::new(0.01, 0.0, 0.0)),
//!     joints: Vec::new(),
//! })?;
//! preview.step(1.0 / 60.0)?;
//! let mut positions = vec![Vec3::ZERO; preview.particle_count()];
//! preview.positions(&mut positions)?;
//! # Ok(())
//! # }
//! ```

use std::collections::BTreeSet;

use regia_core::math::{Affine3A, Isometry, Vec3};

use super::asset::SimMeshInput;
use super::garment::build::{BodyPose, BoundGarment, CookedGarment, GarmentSkeleton, collider_at};
use super::garment::intersect;
use super::garment::learned_drive::{LearnedDevice, LearnedGarment, StepInput};
use super::garment::{GarmentError, StandInProxy};
use super::learned::guard::SolverFault;
use super::learned::solver::{LearnedSolverStats, replay_digest};
use super::learned::weights::ClothNetWeights;
use super::snapshot::{SnapshotKind, SnapshotShape, WorldSnapshot};
use super::{
    ClothCollider, ClothConfig, ClothError, ClothFault, ClothFaultKind, ClothRemeshTear, ClothShape,
    ClothSolver, ClothState, ClothTorn, PoseTarget, RemeshTearParams, RemeshTearStats, SewReport,
};

/// Fixed steps over which a change of level or LOD moves from the old shape to the new.
const LEVEL_BLEND_STEPS: u32 = 10;
/// Guard faults on XPBD after which the garment only follows its skin.
const XPBD_FAULTS_MAX: u32 = 2;

/// What moves a garment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum GarmentLevel {
    /// The learned solver.
    LearnedGpu,
    /// The XPBD solver.
    #[default]
    XpbdLod,
    /// No simulation: every vertex stays on the skinned pose.
    Skinned,
}

impl GarmentLevel {
    /// The level number: 0 for the learned solver, 1 for XPBD, 2 for skinning.
    #[must_use]
    pub const fn index(self) -> u8 {
        self as u8
    }

    /// The protocol name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::LearnedGpu => "LearnedGpu",
            Self::XpbdLod => "XpbdLod",
            Self::Skinned => "Skinned",
        }
    }

    /// The next cheaper level.
    #[must_use]
    pub const fn demoted(self) -> Self {
        match self {
            Self::LearnedGpu => Self::XpbdLod,
            Self::XpbdLod | Self::Skinned => Self::Skinned,
        }
    }
}

/// A guard fault of a garment: the state was not finite or ran away, and the garment went back to
/// its pose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GarmentFault {
    /// The level that faulted.
    pub from: GarmentLevel,
    /// The level the garment continues on.
    pub to: GarmentLevel,
    /// `nan_guard` or `explosion_guard`.
    pub reason: &'static str,
}

/// How the learned solver of a garment is doing.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LearnedStatus {
    /// Iterations per substep in use.
    pub iterations: u32,
    /// Fewest and most iterations the budget may choose.
    pub iteration_range: [u32; 2],
    /// GPU milliseconds of one fixed step.
    pub step_ms: f32,
    /// Whether `step_ms` was measured on the device; otherwise it comes from a cost model.
    pub measured: bool,
    /// Counters of the solver.
    pub stats: LearnedSolverStats,
}

/// A body collider that moves with a joint.
#[derive(Debug, Clone, PartialEq)]
pub struct BodyProxy {
    /// The joint.
    pub joint: String,
    /// The shape in the frame of the joint. A plane stays where it is in the world.
    pub shape: ClothShape,
    /// Friction coefficient (0 or more).
    pub friction: f32,
}

impl From<StandInProxy> for BodyProxy {
    fn from(proxy: StandInProxy) -> Self {
        let ClothCollider { shape, friction } = collider_at(&proxy, &Affine3A::IDENTITY);
        Self {
            joint: proxy.joint,
            shape,
            friction,
        }
    }
}

impl BodyProxy {
    fn at(&self, joint_world: &Affine3A) -> ClothCollider {
        let shape = match self.shape {
            ClothShape::Sphere { center, radius } => ClothShape::Sphere {
                center: joint_world.transform_point3(center),
                radius,
            },
            ClothShape::Capsule { a, b, radius } => ClothShape::Capsule {
                a: joint_world.transform_point3(a),
                b: joint_world.transform_point3(b),
                radius,
            },
            plane @ ClothShape::Plane { .. } => plane,
        };
        ClothCollider {
            shape,
            friction: self.friction,
        }
    }
}

/// The body a [`ClothPreview`] puts its garment on.
#[derive(Debug, Clone, Default)]
pub struct PreviewBody {
    /// The skeleton; `None` makes the garment follow the root transform.
    pub skeleton: Option<GarmentSkeleton>,
    /// The body colliders by name, each on a joint of the skeleton. `collision.proxies` of the
    /// garment picks from them by name, and an empty list there picks all of them.
    pub proxies: Vec<(String, BodyProxy)>,
    /// The mesh `collision.body_mesh` of the garment names, in the bind-pose model space of the
    /// skeleton. Without it that collider is left out.
    pub body_mesh: Option<SimMeshInput>,
}

/// One garment simulated on its own.
///
/// Set a body pose with [`Self::set_pose`], advance with [`Self::step`], read with
/// [`Self::positions`]. The same garment, poses and steps give the same bits on every run.
#[derive(Debug)]
pub struct ClothPreview {
    garment: BoundGarment,
    solver: ClothSolver,
    /// The chosen proxies and the joint of each.
    proxies: Vec<(BodyProxy, usize)>,
    /// The pose the last fixed step ended at, and the one the next ends at.
    reached: Pose,
    next: Pose,
    output: Vec<PoseTarget>,
    body_mesh: Option<SimMeshInput>,
    /// Shapes of the world around the garment.
    world: Vec<SnapshotShape>,
    wind: Vec3,
    level: GarmentLevel,
    learned: Option<LearnedGarment>,
    /// Where the root was one step before `reached`.
    root_before: Isometry,
    /// What a change of level adds to the shape, fading over the steps left.
    offset: Vec<Vec3>,
    offset_left: u32,
    faults: Vec<GarmentFault>,
    solver_faults: Vec<ClothFault>,
    xpbd_faults: u32,
    /// Names of the layers held still.
    frozen: BTreeSet<String>,
    /// Per-layer particle membership, kept updated as remeshed tearing adds split vertices.
    layer_particles: Vec<(String, Vec<usize>)>,
    /// Number of [`ClothSolver::split_lineage`] entries already reflected in `layer_particles`.
    tracked_lineage: usize,
}

#[derive(Debug, Clone, Default)]
struct Pose {
    body: BodyPose,
    targets: Vec<PoseTarget>,
    colliders: Vec<ClothCollider>,
    /// The body mesh, in the frame of the root.
    body_mesh: Vec<[Vec3; 3]>,
}

impl ClothPreview {
    /// A preview of `garment` on `body` in the skeleton's bind pose, at the solver's default fixed
    /// step of 1/60 s.
    ///
    /// # Errors
    /// What [`CookedGarment::bind`] answers, and [`GarmentError::AssetInvalid`] when two proxies have
    /// one name, or the garment names a proxy, or a proxy names a joint, that `body` does not have.
    pub fn new(garment: CookedGarment, body: PreviewBody) -> Result<Self, GarmentError> {
        Self::with_time_step(garment, body, ClothConfig::default().time_step)
    }

    /// [`Self::new`] with a fixed step of `time_step` seconds.
    ///
    /// # Errors
    /// As [`Self::new`], and [`GarmentError::AssetInvalid`] for a step the solver refuses.
    pub fn with_time_step(
        garment: CookedGarment,
        body: PreviewBody,
        time_step: f32,
    ) -> Result<Self, GarmentError> {
        let invalid = |reason: String| GarmentError::AssetInvalid { reason };
        let mut names = BTreeSet::new();
        for (name, _) in &body.proxies {
            if !names.insert(name.as_str()) {
                return Err(invalid(format!("two body proxies are named {name:?}")));
            }
        }
        let wanted = garment.proxy_names();
        if let Some(name) = wanted.iter().find(|name| !names.contains(name.as_str())) {
            return Err(invalid(format!("the body has no proxy named {name:?}")));
        }
        let mut proxies = Vec::new();
        for (name, proxy) in &body.proxies {
            if !wanted.is_empty() && !wanted.contains(name) {
                continue;
            }
            let joint = body
                .skeleton
                .as_ref()
                .and_then(|s| s.names().iter().position(|joint| *joint == proxy.joint))
                .ok_or_else(|| {
                    invalid(format!(
                        "body proxy {name:?} is on joint {:?}, which the skeleton does not have",
                        proxy.joint
                    ))
                })?;
            proxies.push((proxy.clone(), joint));
        }
        let body_mesh = garment.body_mesh().and(body.body_mesh);
        if let Some(mesh) = &body_mesh {
            super::garment::lod::check_body_mesh(mesh)?;
        }
        let garment = garment.bind(body.skeleton)?;
        let pose = BodyPose {
            joints: garment
                .skeleton()
                .map(GarmentSkeleton::bind_pose)
                .unwrap_or_default(),
            ..BodyPose::default()
        };
        let fail = |e: ClothError| invalid(e.to_string());
        let mut solver = garment.build_solver(time_step, &pose)?;
        solver.set_root_motion(pose.root, pose.root).map_err(fail)?;
        for (proxy, joint) in &proxies {
            solver
                .add_collider(proxy.at(&pose.joints[*joint]))
                .map_err(fail)?;
        }
        let layer_particles = garment.layer_names_and_particles();
        let mut preview = Self {
            garment,
            solver,
            proxies,
            reached: Pose::default(),
            next: Pose::default(),
            output: Vec::new(),
            body_mesh,
            world: Vec::new(),
            wind: Vec3::ZERO,
            level: GarmentLevel::default(),
            learned: None,
            root_before: pose.root,
            offset: Vec::new(),
            frozen: BTreeSet::new(),
            offset_left: 0,
            faults: Vec::new(),
            solver_faults: Vec::new(),
            xpbd_faults: 0,
            layer_particles,
            tracked_lineage: 0,
        };
        // A garment that asks for no simulation gets none.
        if preview.garment.solver_choice() == super::garment::GarmentSolverChoice::Skinned {
            preview.level = GarmentLevel::Skinned;
        }
        preview.next = preview.evaluate(&pose).map_err(fail)?;
        preview.reached.clone_from(&preview.next);
        preview.show();
        Ok(preview)
    }

    /// Targets and colliders at `body`, in the solver's collider order.
    fn evaluate(&self, body: &BodyPose) -> Result<Pose, ClothError> {
        let mut pose = Pose {
            body: body.clone(),
            ..Pose::default()
        };
        self.garment.pose_targets(body, &mut pose.targets)?;
        self.garment.stand_in_colliders(body, &mut pose.colliders)?;
        pose.colliders.extend(
            self.proxies
                .iter()
                .map(|(proxy, joint)| proxy.at(&body.joints[*joint])),
        );
        if let (Some(mesh), Some(collider)) = (&self.body_mesh, self.garment.body_mesh()) {
            pose.body_mesh = self
                .garment
                .skinned_triangles(mesh, body, collider.contact_radius)?;
            let inverse = body.root.inverse();
            for point in pose.body_mesh.iter_mut().flatten() {
                *point = inverse.transform_point(*point);
            }
        }
        Ok(pose)
    }

    /// Sets the body pose the next fixed step ends at. The body moves there from the pose of the last
    /// step across that step's substeps.
    ///
    /// # Errors
    /// [`ClothError::PoseSizeMismatch`] when the pose does not have one matrix per joint,
    /// [`ClothError::NonFinite`] for a value that is not finite; nothing changes then.
    pub fn set_pose(&mut self, body: &BodyPose) -> Result<(), ClothError> {
        self.next = self.evaluate(body)?;
        Ok(())
    }

    /// Puts body and cloth at `body` with no velocity, as after a cut in an animation. Frozen layers
    /// thaw and sewing ends.
    ///
    /// # Errors
    /// As [`Self::set_pose`].
    pub fn reset(&mut self, body: &BodyPose) -> Result<(), ClothError> {
        self.next = self.evaluate(body)?;
        self.reached.clone_from(&self.next);
        self.root_before = self.next.body.root;
        self.feed()?;
        self.release();
        self.solver.reset_to_pose();
        self.clear_offset();
        self.xpbd_faults = 0;
        self.settle_learned()?;
        self.show();
        Ok(())
    }

    fn feed(&mut self) -> Result<(), ClothError> {
        // The learned solver scales the wind itself, XPBD takes the wind it should feel.
        let scale = if self.level == GarmentLevel::LearnedGpu {
            1.0
        } else {
            self.garment.learned_params().wind_scale
        };
        self.solver.set_wind(self.wind * scale)?;
        let (from, to) = (&self.reached, &self.next);
        self.solver.set_pose_targets(&from.targets, &to.targets)?;
        self.solver.set_root_motion(from.body.root, to.body.root)?;
        for (index, (from, to)) in from.colliders.iter().zip(&to.colliders).enumerate() {
            self.solver.set_collider(index, *to)?;
            self.solver.set_collider_previous(index, from.shape)?;
        }
        if !self.world.is_empty() || !to.body_mesh.is_empty() {
            let mut shapes = self.world.clone();
            if let Some(collider) = self.garment.body_mesh().filter(|_| !to.body_mesh.is_empty()) {
                // The triangles keep the shape of the new pose and move with the root, so friction sees
                // the speed of the body but not that of a single limb.
                shapes.push(SnapshotShape {
                    // After every shape of the world.
                    key: (u64::MAX, u32::MAX, u64::MAX),
                    kind: SnapshotKind::Triangles {
                        triangles: to.body_mesh.clone(),
                    },
                    prev: from.body.root,
                    cur: to.body.root,
                    friction: collider.friction,
                });
                WorldSnapshot::cap_triangles(&mut shapes, self.solver.centroid());
            }
            self.solver.set_snapshot(WorldSnapshot::new(shapes)?);
        }
        Ok(())
    }

    /// Replaces the rigid shapes around the garment. XPBD collides with them from the next step on.
    /// They stay until replaced, moving across each step from their `prev` to their `cur` pose.
    pub fn set_world(&mut self, shapes: Vec<SnapshotShape>) {
        if shapes.is_empty() && !self.world.is_empty() {
            self.solver.set_snapshot(WorldSnapshot::default());
        }
        self.world = shapes;
    }

    /// Advances by `dt` seconds in fixed steps and returns how many ran. Time short of a fixed step is
    /// kept for the next call. When several run, the body reaches the pose at the end of the first
    /// and stays there, so set a pose per fixed step to follow a fast motion.
    ///
    /// # Errors
    /// [`ClothError::NonFinite`] or [`ClothError::Negative`] for `dt`, [`ClothError::Backend`] when
    /// the learned solver's device failed.
    pub fn step(&mut self, dt: f32) -> Result<u32, ClothError> {
        self.feed()?;
        let ran = if self.level == GarmentLevel::XpbdLod {
            self.solver.step(dt)?
        } else {
            self.step_mirrored(dt)?
        };
        if ran > 0 {
            self.root_before = if ran == 1 {
                self.reached.body.root
            } else {
                self.next.body.root
            };
            self.reached.clone_from(&self.next);
            self.offset_left = self.offset_left.saturating_sub(ran);
        }
        self.watch_solver();
        self.sync_layer_particles();
        self.show();
        Ok(ran)
    }

    fn sync_layer_particles(&mut self) {
        let lineage = self.solver.split_lineage();
        if self.tracked_lineage >= lineage.len() {
            return;
        }
        for entry in &lineage[self.tracked_lineage..] {
            if let Some((_, list)) = self
                .layer_particles
                .iter_mut()
                .find(|(_, list)| list.contains(&entry.parent_a))
            {
                list.push(entry.particle);
            }
        }
        self.tracked_lineage = lineage.len();
    }

    /// Fixed steps of the two levels the XPBD solver does not compute. It keeps the time, the pose,
    /// the life cycle and the resulting state.
    fn step_mirrored(&mut self, dt: f32) -> Result<u32, ClothError> {
        if !self.solver.begin_steps(dt)? {
            return Ok(0);
        }
        let step = self.solver.config.time_step;
        let mut ran = 0;
        while self.solver.next_step_due(ran) {
            match self.level {
                GarmentLevel::LearnedGpu => self.learned_step()?,
                GarmentLevel::Skinned => {
                    self.solver.snap_to_pose();
                    self.solver.consume_inputs();
                    self.solver.steps += 1;
                }
                // A fault moved the garment to XPBD between two steps of this call.
                GarmentLevel::XpbdLod => self.solver.fixed_step(step),
            }
            self.solver.accumulator = (self.solver.accumulator - step).max(0.0);
            ran += 1;
        }
        Ok(ran)
    }

    fn learned_step(&mut self) -> Result<(), ClothError> {
        let Some(learned) = &mut self.learned else {
            self.level = GarmentLevel::XpbdLod;
            return Ok(());
        };
        let solver = &mut self.solver;
        // The learned parameters have their own distance.
        let own = std::mem::replace(
            &mut solver.tuning.teleport_distance,
            self.garment.learned_params().teleport_distance,
        );
        let before = solver.teleports;
        solver.check_teleport();
        solver.tuning.teleport_distance = own;
        if solver.teleports != before {
            self.root_before = solver.pose.root_cur.unwrap_or_default();
            self.offset_left = 0;
            let (positions, velocities) = particle_state(solver);
            learned.set_state(&positions, &velocities, true)?;
        }
        let to = solver.pose.root_cur.unwrap_or_default();
        let from = solver.pose.root_prev.unwrap_or(to);
        let wind = solver.current_wind();
        let fault = learned.fixed_step(
            &self.garment,
            &StepInput {
                from: &solver.pose.prev,
                to: &solver.pose.cur,
                roots: [self.root_before, from, to],
                wind,
                wind_model: solver.tuning.wind_model,
                air_density: solver.tuning.air_density,
            },
        )?;
        self.root_before = from;
        if let Some(fault) = fault {
            solver.reset_to_pose();
            self.offset_left = 0;
            self.level = GarmentLevel::XpbdLod;
            self.xpbd_faults = 0;
            self.faults.push(GarmentFault {
                from: GarmentLevel::LearnedGpu,
                to: GarmentLevel::XpbdLod,
                reason: match fault {
                    SolverFault::NonFinite => "nan_guard",
                    SolverFault::Explosion => "explosion_guard",
                },
            });
        } else {
            let state = learned.positions().iter().zip(learned.velocities());
            for ((p, previous), (&position, &velocity)) in
                solver.particles.iter_mut().zip(&mut solver.previous).zip(state)
            {
                *previous = p.position;
                p.position = position;
                p.velocity = velocity;
            }
        }
        solver.consume_inputs();
        solver.advance_state();
        solver.steps += 1;
        Ok(())
    }

    /// Turns the XPBD solver's guard events into garment faults and stops simulating a garment that
    /// keeps faulting.
    fn watch_solver(&mut self) {
        self.solver.drain_faults(&mut self.solver_faults);
        for fault in std::mem::take(&mut self.solver_faults) {
            self.xpbd_faults += 1;
            let to = if self.xpbd_faults >= XPBD_FAULTS_MAX {
                GarmentLevel::Skinned
            } else {
                GarmentLevel::XpbdLod
            };
            self.faults.push(GarmentFault {
                from: GarmentLevel::XpbdLod,
                to,
                reason: match fault.kind {
                    ClothFaultKind::NonFinite => "nan_guard",
                    ClothFaultKind::Runaway => "explosion_guard",
                },
            });
            if to == GarmentLevel::Skinned {
                self.level = to;
                self.clear_offset();
                break;
            }
        }
    }

    /// Gives the learned solver the state of the particles, with settling steps after a reset.
    fn settle_learned(&mut self) -> Result<(), ClothError> {
        let Some(learned) = &mut self.learned else {
            return Ok(());
        };
        let (positions, velocities) = particle_state(&self.solver);
        learned.set_state(&positions, &velocities, self.solver.state == ClothState::Settling)
    }

    /// Computes the shown shape from the state.
    fn show(&mut self) {
        if self.level == GarmentLevel::Skinned {
            self.output.clone_from(&self.solver.pose.cur);
        } else {
            self.solver.output(&mut self.output);
        }
        if self.offset_left > 0 {
            let share = self.offset_left as f32 / LEVEL_BLEND_STEPS as f32;
            for (vertex, offset) in self.output.iter_mut().zip(&self.offset) {
                vertex.position += *offset * share;
            }
        }
    }

    fn clear_offset(&mut self) {
        self.offset.clear();
        self.offset_left = 0;
    }

    /// Lets the shown shape move from `before` to the present one over the next steps.
    fn blend_from(&mut self, before: &[Vec3]) {
        self.clear_offset();
        self.show();
        self.offset.extend(
            before
                .iter()
                .zip(&self.output)
                .map(|(old, new)| *old - new.position),
        );
        if self.offset.iter().any(|offset| *offset != Vec3::ZERO) {
            self.offset_left = LEVEL_BLEND_STEPS;
            self.show();
        }
    }

    /// Prepares the learned solver with a trained model. The level does not change; use
    /// [`Self::set_level`].
    ///
    /// # Errors
    /// [`GarmentError::AssetInvalid`] when the solver refuses the garment or the device.
    pub fn enable_learned(
        &mut self,
        weights: &ClothNetWeights,
        device: &LearnedDevice,
    ) -> Result<(), GarmentError> {
        let (positions, _) = particle_state(&self.solver);
        self.learned = Some(LearnedGarment::new(
            &self.garment,
            weights,
            device,
            self.solver.config.time_step,
            &positions,
        )?);
        Ok(())
    }

    /// Whether [`Self::enable_learned`] ran.
    #[must_use]
    pub fn has_learned(&self) -> bool {
        self.learned.is_some()
    }

    /// Drops the learned solver, for instance after its device was lost. A garment on it continues on
    /// XPBD.
    pub fn disable_learned(&mut self) {
        self.learned = None;
        if self.level == GarmentLevel::LearnedGpu {
            self.level = GarmentLevel::XpbdLod;
        }
    }

    /// The level the garment runs on.
    #[must_use]
    pub fn level(&self) -> GarmentLevel {
        self.level
    }

    /// Changes the level. The cloth keeps its positions and velocities, and what still differs
    /// between the two shapes fades over ten fixed steps. Coming from [`GarmentLevel::Skinned`] the
    /// cloth starts on the pose.
    ///
    /// # Errors
    /// [`ClothError::Backend`] for [`GarmentLevel::LearnedGpu`] without [`Self::enable_learned`].
    pub fn set_level(&mut self, level: GarmentLevel) -> Result<(), ClothError> {
        if level == self.level {
            return Ok(());
        }
        if level == GarmentLevel::LearnedGpu && self.learned.is_none() {
            return Err(ClothError::Backend {
                reason: "the learned solver is not enabled for this garment".to_owned(),
            });
        }
        if level != GarmentLevel::XpbdLod {
            self.release();
        }
        let before: Vec<Vec3> = self.output.iter().map(|vertex| vertex.position).collect();
        if self.level == GarmentLevel::Skinned {
            self.solver.reset_to_pose();
        }
        self.level = level;
        self.xpbd_faults = 0;
        if level == GarmentLevel::LearnedGpu {
            self.root_before = self.reached.body.root;
            self.settle_learned()?;
        }
        self.blend_from(&before);
        Ok(())
    }

    /// Takes over the state of `old`, which is the same garment at another LOD on the same body.
    /// `map` is [`BoundGarment::nearest_rest`] from that garment to this one. The level becomes the
    /// old one when this garment can run it.
    ///
    /// # Errors
    /// [`ClothError::PoseSizeMismatch`] or [`ClothError::ParticleOutOfRange`] for a map that does not
    /// fit.
    pub fn adopt(&mut self, old: &ClothPreview, map: &[u32]) -> Result<(), ClothError> {
        if let Some(&index) = map.iter().find(|&&i| i as usize >= old.output.len()) {
            return Err(ClothError::ParticleOutOfRange {
                index: index as usize,
                len: old.output.len(),
            });
        }
        let reached = self.evaluate(&old.reached.body)?;
        let next = self.evaluate(&old.next.body)?;
        // The distance between the two meshes in the present pose, so a finer mesh keeps its detail.
        let state: Vec<(u32, Vec3)> = map
            .iter()
            .zip(&reached.targets)
            .map(|(&i, target)| (i, target.position - old.reached.targets[i as usize].position))
            .collect();
        self.solver.adopt_state(&old.solver, &state)?;
        self.reached = reached;
        self.next = next;
        self.root_before = old.root_before;
        self.world.clone_from(&old.world);
        self.wind = old.wind;
        self.feed()?;
        self.level = match old.level {
            GarmentLevel::LearnedGpu if self.learned.is_none() => GarmentLevel::XpbdLod,
            level => level,
        };
        self.settle_learned()?;
        let before: Vec<Vec3> = state
            .iter()
            .map(|&(i, offset)| old.output[i as usize].position + offset)
            .collect();
        self.blend_from(&before);
        Ok(())
    }

    /// Moves the guard faults since the last call into `out`.
    pub fn drain_faults(&mut self, out: &mut Vec<GarmentFault>) {
        out.append(&mut self.faults);
    }

    /// Breaks the state of the learned solver on purpose, so a test can watch the guard recover.
    ///
    /// # Errors
    /// [`ClothError::Backend`] without [`Self::enable_learned`].
    pub fn inject_fault(&mut self) -> Result<(), ClothError> {
        match &mut self.learned {
            Some(learned) => learned.poison(),
            None => Err(ClothError::Backend {
                reason: "the learned solver is not enabled for this garment".to_owned(),
            }),
        }
    }

    /// Sets the iterations per substep of the learned solver, between the garment's `min_iterations`
    /// and `iterations`, or anywhere from 1 to 30 when `exact`.
    pub fn set_learned_iterations(&mut self, iterations: u32, exact: bool) {
        if let Some(learned) = &mut self.learned {
            learned.set_iterations(iterations, exact);
        }
    }

    /// How the learned solver is doing; `None` without [`Self::enable_learned`].
    #[must_use]
    pub fn learned_status(&self) -> Option<LearnedStatus> {
        let learned = self.learned.as_ref()?;
        let params = self.garment.learned_params();
        Some(LearnedStatus {
            iterations: learned.iterations(),
            iteration_range: [
                params.min_iterations,
                params.iterations.max(params.min_iterations),
            ],
            step_ms: learned.step_ms(),
            measured: learned.measured(),
            stats: *learned.stats(),
        })
    }

    /// Hash of the positions, velocities and step count, equal for a repeated run on one device.
    #[must_use]
    pub fn replay_digest(&self) -> u64 {
        let (positions, velocities) = particle_state(&self.solver);
        let raw = |values: &[Vec3]| values.iter().map(|v| v.to_array()).collect::<Vec<_>>();
        replay_digest(&raw(&positions), &raw(&velocities), self.solver.steps)
    }

    /// The pairs of triangles of the shown shape that cut through each other, as indices into
    /// [`Self::triangles`]. Triangles that share a vertex or a stitch do not count, and neither do torn
    /// ones. This tests the whole garment, so call it when asked, not every frame.
    #[must_use]
    pub fn intersections(&self) -> Vec<[u32; 2]> {
        let positions: Vec<Vec3> = self.output.iter().map(|vertex| vertex.position).collect();
        intersect::intersecting_pairs(
            &positions,
            self.solver.triangles(),
            self.solver.stitched_pairs().into_iter(),
            |index| self.solver.triangle_visible(index),
        )
    }

    /// The garment on its skeleton.
    #[must_use]
    pub fn garment(&self) -> &BoundGarment {
        &self.garment
    }

    /// Number of live particles: welded base sim vertices plus any vertices added by remeshed tearing.
    #[must_use]
    pub fn particle_count(&self) -> usize {
        self.solver.particles().len()
    }

    /// Writes the position of every particle in world space, in meters.
    ///
    /// These are the positions a game shows: a cloth that has just started, was reset or teleported blends in from its
    /// pose over [`BLEND_IN_STEPS`](super::lod::BLEND_IN_STEPS) fixed steps.
    ///
    /// # Errors
    /// [`ClothError::PoseSizeMismatch`] when `out` does not have [`Self::particle_count`] entries.
    pub fn positions(&self, out: &mut [Vec3]) -> Result<(), ClothError> {
        self.read(out, |vertex| vertex.position)
    }

    /// Writes the unit normal of every particle.
    ///
    /// # Errors
    /// As [`Self::positions`].
    pub fn normals(&self, out: &mut [Vec3]) -> Result<(), ClothError> {
        self.read(out, |vertex| vertex.normal)
    }

    /// Position and normal of every particle in world space after the last step.
    #[must_use]
    pub fn output(&self) -> &[PoseTarget] {
        &self.output
    }

    fn read(&self, out: &mut [Vec3], value: impl Fn(&PoseTarget) -> Vec3) -> Result<(), ClothError> {
        if out.len() != self.output.len() {
            return Err(ClothError::PoseSizeMismatch {
                len: out.len(),
                expected: self.output.len(),
            });
        }
        for (out, vertex) in out.iter_mut().zip(&self.output) {
            *out = value(vertex);
        }
        Ok(())
    }

    /// Triangles as particle indices, layer after layer (including split triangles added by remeshing).
    #[must_use]
    pub fn triangles(&self) -> &[[usize; 3]] {
        self.solver.triangles()
    }

    /// All currently visible triangles (excluding triangles retired by remeshing or hidden by per-edge
    /// tearing).
    #[must_use]
    pub fn visible_triangles(&self) -> Vec<[usize; 3]> {
        self.solver.visible_triangles()
    }

    /// Whether a triangle is still whole; tearing one of its edges hides it.
    #[must_use]
    pub fn triangle_visible(&self, index: usize) -> bool {
        self.solver.triangle_visible(index)
    }

    /// Moves the edges torn since the last call into `out`.
    pub fn drain_torn(&mut self, out: &mut Vec<ClothTorn>) {
        self.solver.drain_torn(out);
    }

    /// Sews the garment from where its pieces are now: the stitches close without gravity, then gravity
    /// comes on and the cloth settles. [`Self::sew_report`] tells how far it is. The garment moves to
    /// [`GarmentLevel::XpbdLod`]; leaving that level ends sewing.
    ///
    /// # Errors
    /// [`ClothError::NoSeams`] for a garment without a stitch that can close. A welded stitch is one
    /// vertex already and does not count.
    pub fn sew(&mut self) -> Result<(), ClothError> {
        self.set_level(GarmentLevel::XpbdLod)?;
        self.solver.sew()
    }

    /// How far sewing has come; `None` before [`Self::sew`] and after sewing was ended.
    #[must_use]
    pub fn sew_report(&self) -> Option<SewReport> {
        self.solver.sew_report()
    }

    /// Holds a layer where it is, with infinite mass: it neither falls nor follows the body, and the
    /// other layers collide with it and hang on it. The garment moves to [`GarmentLevel::XpbdLod`];
    /// leaving that level thaws it, and [`Self::adopt`] does not take it over.
    ///
    /// # Errors
    /// [`ClothError::BadParam`] for a layer the garment does not have.
    pub fn freeze(&mut self, layer: &str) -> Result<(), ClothError> {
        let particles = self.known_layer(layer)?;
        self.set_level(GarmentLevel::XpbdLod)?;
        self.solver.freeze(&particles)?;
        self.frozen.insert(layer.to_owned());
        Ok(())
    }

    /// Lets a frozen layer move again, from rest. A vertex welded to a layer that is still frozen stays
    /// held.
    ///
    /// # Errors
    /// [`ClothError::BadParam`] for a layer the garment does not have.
    pub fn thaw(&mut self, layer: &str) -> Result<(), ClothError> {
        let mut particles = self.known_layer(layer)?;
        self.frozen.remove(layer);
        for other in &self.frozen {
            let held = self.layer_particles(other).unwrap_or_default();
            particles.retain(|p| !held.contains(p));
        }
        self.solver.thaw(&particles)
    }

    /// Names of the frozen layers, sorted.
    pub fn frozen(&self) -> impl Iterator<Item = &str> + '_ {
        self.frozen.iter().map(String::as_str)
    }

    /// Ends sewing and thaws every layer.
    fn release(&mut self) {
        self.solver.stop_sewing();
        self.solver.thaw_all();
        self.frozen.clear();
    }

    fn known_layer(&self, layer: &str) -> Result<Vec<usize>, ClothError> {
        self.layer_particles(layer)
            .map(<[usize]>::to_vec)
            .ok_or(ClothError::BadParam { what: "layer" })
    }

    /// Configures stress-guided re-meshed tearing on the XPBD solver (spec 55 § 2.5, ADR-17299).
    ///
    /// # Errors
    /// [`RemeshTearParams::validate`]'s error; nothing changes when rejected.
    pub fn set_remesh_tear(&mut self, params: Option<RemeshTearParams>) -> Result<(), ClothError> {
        self.solver.set_remesh_tear(params)
    }

    /// Current stress-guided re-meshed tearing parameters, if configured.
    #[must_use]
    pub fn remesh_tear(&self) -> Option<RemeshTearParams> {
        self.solver.remesh_tear()
    }

    /// Cumulative counters for re-meshed tearing on this preview's solver.
    #[must_use]
    pub fn remesh_tear_stats(&self) -> RemeshTearStats {
        self.solver.remesh_tear_stats()
    }

    /// Moves the remesh fracture events recorded since the last call into `out`.
    pub fn drain_remesh_tears(&mut self, out: &mut Vec<ClothRemeshTear>) {
        self.solver.drain_remesh_tears(out);
    }

    /// Per-particle UV coordinates (interpolated across remesh splits).
    #[must_use]
    pub fn uvs(&self) -> &[[f32; 2]] {
        self.solver.uvs()
    }

    /// Monotonically increasing topology revision (`0` before the first remesh split).
    #[must_use]
    pub fn topology_version(&self) -> u64 {
        self.solver.topology_version()
    }

    /// The particle of every sim vertex of a layer, by layer name (including vertices created in that
    /// layer by remeshed tearing).
    #[must_use]
    pub fn layer_particles(&self, layer: &str) -> Option<&[usize]> {
        self.layer_particles
            .iter()
            .find(|(name, _)| name == layer)
            .map(|(_, particles)| particles.as_slice())
    }

    /// Sets the wind in m/s. Both solvers scale it by `wind_scale` of the garment.
    ///
    /// # Errors
    /// [`ClothError::NonFinite`].
    pub fn set_wind(&mut self, wind: Vec3) -> Result<(), ClothError> {
        self.solver.set_wind(wind)?;
        self.wind = wind;
        Ok(())
    }

    /// The solver, for its statistics and constraints.
    #[must_use]
    pub fn solver(&self) -> &ClothSolver {
        &self.solver
    }

    /// The solver, mutably.
    #[must_use]
    pub fn solver_mut(&mut self) -> &mut ClothSolver {
        &mut self.solver
    }

    /// Hash of the whole simulation state, equal for equal bits.
    #[must_use]
    pub fn state_digest(&self) -> u64 {
        self.solver.state_digest()
    }
}

fn particle_state(solver: &ClothSolver) -> (Vec<Vec3>, Vec<Vec3>) {
    solver.particles.iter().map(|p| (p.position, p.velocity)).unzip()
}
