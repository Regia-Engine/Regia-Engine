// SPDX-License-Identifier: MPL-2.0
//! The per-step capture hook on the facade (spec 15 "Capture hook", ADR-14718).
//!
//! The hook is the backend-neutral contract of `regia_phys_core::capture`: a [`StepObserver`]
//! is called once after every fixed step with a [`StepInfo`] and a read-only [`StepView`] of
//! the channels it enabled. Attach one through the [`PhysicsCapture`] resource; a system just
//! before the next `step_physics` hands it to the backend (`WorldBackend::set_step_observer`),
//! and a system just after it reports the step. `step_physics` itself is unchanged.
//!
//! **Rapier backend.** Bodies, shapes (keyed: reported on first sight and after a change of
//! geometry, material, sensor flag, collision groups or parent), contacts, joints and user draws
//! are captured. Broadphase proxies are not ([`StepView::supported`] leaves BROADPHASE out and
//! its accessor yields no records), rapier exposes no solver sub-step boundary
//! ([`StepObserver::solver_substeps`] is ignored), and rapier scene queries and character moves
//! are not tapped (QUERIES and CHARACTERS stay silent). Body ids are the owning entity's bits;
//! joint ids are the rapier joint index. `JointRecord::broken` is always `false`: a broken joint
//! is removed by the facade and drops out of the next step's records.
//!
//! **Cost.** Without an observer the step pays one branch and allocates nothing. The module
//! exists only with the `capture` feature (enabled by `regia_agent`); without it the hook, the
//! resource and the `draw_*` functions are compiled out.
//!
//! **Determinism.** The observer reads the world after the step and never writes it; it is not
//! part of `PhysicsWorld::state_digest`.
//!
//! [`PhysicsCapture`]: crate::capture::PhysicsCapture
//! [`StepInfo`]: crate::capture::StepInfo
//! [`StepObserver`]: crate::capture::StepObserver
//! [`StepObserver::solver_substeps`]: crate::capture::StepObserver::solver_substeps
//! [`StepView`]: crate::capture::StepView
//! [`StepView::supported`]: crate::capture::StepView::supported

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use rapier3d::geometry::{Collider, ColliderHandle};
use rapier3d::parry::shape::ShapeType;
use regia_app::{FixedTime, Time};
use regia_core::math::det::quat_rotate;
use regia_core::math::{Quat, Vec3};
use regia_ecs::prelude::*;

pub use regia_phys_core::capture::{
    BodyRecord, CONTACT_RECORD_POINTS, CaptureChannels, CharacterMoveRecord, ContactPointRecord,
    ContactRecord, FilterRecord, JointRecord, ProxyRecord, QueryHitRecord, QueryKind, QueryRecord, Records,
    ShapeRecord, Shapes, StepInfo, StepObserver, StepSource, StepView, UserDraw, UserShape,
};
use regia_phys_core::joint::JointType;
use regia_phys_core::{BodyType, ShapeKind};

use crate::convert::{from_rapier_pose, from_rapier_vec3};
use crate::world::PhysicsWorld;

/// The channels the rapier backend captures.
pub const RAPIER_SUPPORTED: CaptureChannels = CaptureChannels::BODIES
    .union(CaptureChannels::SHAPES)
    .union(CaptureChannels::CONTACTS)
    .union(CaptureChannels::JOINTS)
    .union(CaptureChannels::USER);

// ----- the ECS-facing resource -----

/// A change waiting for the next step.
enum Pending {
    Attach(Box<dyn StepObserver>),
    Detach,
}

/// The capture observer of the app's physics world.
///
/// [`PhysicsCapture::attach`] and [`PhysicsCapture::detach`] take effect just before the next
/// fixed step. The observer then lives in the backend until it is detached.
#[derive(Resource)]
pub struct PhysicsCapture {
    pending: Mutex<Option<Pending>>,
    attached: bool,
    channels: CaptureChannels,
    frame: Option<u64>,
}

impl Default for PhysicsCapture {
    fn default() -> Self {
        Self {
            pending: Mutex::new(None),
            attached: false,
            channels: CaptureChannels::NONE,
            frame: None,
        }
    }
}

impl PhysicsCapture {
    /// Attach `observer`, replacing any attached one, from the next step on.
    pub fn attach(&mut self, observer: Box<dyn StepObserver>) {
        self.channels = observer.channels();
        self.attached = true;
        *self.pending_mut() = Some(Pending::Attach(observer));
    }

    /// Detach the observer from the next step on (it is dropped).
    pub fn detach(&mut self) {
        self.channels = CaptureChannels::NONE;
        self.attached = false;
        *self.pending_mut() = Some(Pending::Detach);
    }

    /// Whether an observer is attached (or will be on the next step).
    #[must_use]
    pub fn is_attached(&self) -> bool {
        self.attached
    }

    /// The attached observer's channels, or [`CaptureChannels::NONE`].
    #[must_use]
    pub fn channels(&self) -> CaptureChannels {
        self.channels
    }

    fn pending_mut(&mut self) -> &mut Option<Pending> {
        match self.pending.get_mut() {
            Ok(p) => p,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// Applies a pending attach or detach to `world` and starts a new frame when `frame` (the
    /// app's frame counter) moved since the last step. Called by [`sync_capture`] before the step.
    pub(crate) fn sync(&mut self, world: &mut PhysicsWorld, frame: Option<u64>) {
        use crate::backend::WorldBackend;
        match self.pending_mut().take() {
            Some(Pending::Attach(observer)) => {
                world.set_step_observer(Some(observer));
            }
            Some(Pending::Detach) => {
                world.set_step_observer(None);
            }
            None => {}
        }
        if let Some(frame) = frame
            && self.frame != Some(frame)
        {
            self.frame = Some(frame);
            world.capture_begin_frame();
        }
        let channels = world.capture.channels();
        self.attached = world.capture.is_attached();
        self.channels = channels;
        USER_ENABLED.store(channels.contains(CaptureChannels::USER), Ordering::Relaxed);
    }
}

impl std::fmt::Debug for PhysicsCapture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PhysicsCapture")
            .field("attached", &self.attached)
            .field("channels", &self.channels)
            .finish_non_exhaustive()
    }
}

// ----- the systems around `step_physics` -----

/// Applies a pending attach or detach and the frame boundary. Runs in `PhysicsStep` just before
/// `step_physics`.
pub(crate) fn sync_capture(
    capture: Option<ResMut<PhysicsCapture>>,
    time: Option<Res<Time>>,
    mut physics: ResMut<PhysicsWorld>,
) {
    if let Some(mut capture) = capture {
        capture.sync(&mut physics, time.as_deref().map(Time::frame_count));
    }
}

/// Reports the step `step_physics` just ran to the attached observer. Runs in `PhysicsStep`
/// just after `step_physics`; one branch when no observer is attached.
pub(crate) fn report_capture(fixed: Res<FixedTime>, mut physics: ResMut<PhysicsWorld>) {
    use crate::backend::WorldBackend;
    if !physics.capture.is_attached() {
        return;
    }
    let step = physics.step_count;
    if physics.capture.reported == step {
        return;
    }
    physics.capture.reported = step;
    physics.capture_after_step(step, fixed.step().as_secs_f32());
}

// ----- gameplay debug draws (USER channel) -----

/// Whether an attached observer has USER enabled; the `draw_*` functions return at once when not.
static USER_ENABLED: AtomicBool = AtomicBool::new(false);
/// Draws queued since the last step. Process-wide: every app's capture shares it.
static USER_DRAWS: Mutex<Vec<UserDraw>> = Mutex::new(Vec::new());

fn queue_draw(tag: &str, color: [f32; 4], entity: Option<Entity>, shape: UserShape) {
    if !USER_ENABLED.load(Ordering::Relaxed) {
        return;
    }
    let draw = UserDraw {
        tag: tag.to_owned(),
        color,
        entity: entity.map(Entity::to_bits),
        shape,
    };
    match USER_DRAWS.lock() {
        Ok(mut q) => q.push(draw),
        Err(poisoned) => poisoned.into_inner().push(draw),
    }
}

fn arr(v: Vec3) -> [f32; 3] {
    [v.x, v.y, v.z]
}

/// Queue a sphere on the USER channel of the next captured step. No-op when no attached
/// observer has USER enabled.
pub fn draw_sphere(tag: &str, color: [f32; 4], entity: Option<Entity>, center: Vec3, radius: f32) {
    queue_draw(
        tag,
        color,
        entity,
        UserShape::Sphere {
            center: arr(center),
            radius,
        },
    );
}

/// Queue an oriented box on the USER channel of the next captured step. No-op when no attached
/// observer has USER enabled.
pub fn draw_box(
    tag: &str,
    color: [f32; 4],
    entity: Option<Entity>,
    center: Vec3,
    half_extents: Vec3,
    rotation: Quat,
) {
    queue_draw(
        tag,
        color,
        entity,
        UserShape::Box {
            center: arr(center),
            half_extents: arr(half_extents),
            rotation: [rotation.x, rotation.y, rotation.z, rotation.w],
        },
    );
}

/// Queue a line segment on the USER channel of the next captured step. No-op when no attached
/// observer has USER enabled.
pub fn draw_line(tag: &str, color: [f32; 4], entity: Option<Entity>, from: Vec3, to: Vec3) {
    queue_draw(
        tag,
        color,
        entity,
        UserShape::Line {
            from: arr(from),
            to: arr(to),
        },
    );
}

/// Queue an arrow on the USER channel of the next captured step. No-op when no attached
/// observer has USER enabled.
pub fn draw_arrow(tag: &str, color: [f32; 4], entity: Option<Entity>, from: Vec3, to: Vec3) {
    queue_draw(
        tag,
        color,
        entity,
        UserShape::Arrow {
            from: arr(from),
            to: arr(to),
        },
    );
}

/// Queue a text label on the USER channel of the next captured step. No-op when no attached
/// observer has USER enabled.
pub fn draw_text(tag: &str, color: [f32; 4], entity: Option<Entity>, at: Vec3, text: &str) {
    queue_draw(
        tag,
        color,
        entity,
        UserShape::Text {
            at: arr(at),
            text: text.to_owned(),
        },
    );
}

// ----- the backend's side -----

/// A collider's shape fingerprint and the step that first reported it.
#[derive(Clone, Copy)]
struct ShapeMark {
    generation: u32,
    fingerprint: u64,
    revision: u64,
}

/// The attached observer and its bookkeeping, held by [`PhysicsWorld`].
pub(crate) struct RapierCapture {
    observer: Option<Mutex<Box<dyn StepObserver>>>,
    channels: CaptureChannels,
    frame_step: u32,
    /// Collider index → shape mark; kept up to date while SHAPES is on.
    marks: BTreeMap<u32, ShapeMark>,
    user: Vec<UserDraw>,
    /// The last step reported, so a fixed tick that did not step reports nothing.
    reported: u64,
}

impl Default for RapierCapture {
    fn default() -> Self {
        Self {
            observer: None,
            channels: CaptureChannels::NONE,
            frame_step: 0,
            marks: BTreeMap::new(),
            user: Vec::new(),
            reported: 0,
        }
    }
}

impl RapierCapture {
    pub(crate) fn is_attached(&self) -> bool {
        self.observer.is_some()
    }

    pub(crate) fn channels(&self) -> CaptureChannels {
        self.channels
    }

    pub(crate) fn begin_frame(&mut self) {
        self.frame_step = 0;
    }

    /// Replace the observer; returns the previous one.
    pub(crate) fn set(&mut self, observer: Option<Box<dyn StepObserver>>) -> Option<Box<dyn StepObserver>> {
        self.channels = observer.as_ref().map_or(CaptureChannels::NONE, |o| o.channels());
        self.marks.clear();
        self.frame_step = 0;
        let previous = self.observer.take();
        self.observer = observer.map(Mutex::new);
        previous.map(|m| match m.into_inner() {
            Ok(o) => o,
            Err(poisoned) => poisoned.into_inner(),
        })
    }
}

impl std::fmt::Debug for RapierCapture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RapierCapture")
            .field("attached", &self.observer.is_some())
            .field("channels", &self.channels)
            .finish_non_exhaustive()
    }
}

/// Report the finished step `step` to the attached observer. One branch when none is attached.
#[inline]
pub(crate) fn after_step(world: &mut PhysicsWorld, step: u64, dt: f32) {
    if world.capture.observer.is_some() {
        after_step_slow(world, step, dt);
    }
}

#[cold]
fn after_step_slow(world: &mut PhysicsWorld, step: u64, dt: f32) {
    let mut capture = std::mem::take(&mut world.capture);
    if capture.channels.contains(CaptureChannels::SHAPES) {
        refresh_marks(&mut capture.marks, world, step);
    }
    if capture.channels.contains(CaptureChannels::USER) {
        capture.user.clear();
        let mut queued = match USER_DRAWS.lock() {
            Ok(q) => q,
            Err(poisoned) => poisoned.into_inner(),
        };
        std::mem::swap(&mut *queued, &mut capture.user);
    }
    let info = StepInfo {
        step,
        dt,
        frame_step: capture.frame_step,
        solver_substep: None,
    };
    if let Some(observer) = capture.observer.as_mut() {
        let source = RapierSource {
            world,
            marks: &capture.marks,
        };
        let view = StepView::new(&source, capture.channels, &capture.user);
        let observer = match observer.get_mut() {
            Ok(o) => o,
            Err(poisoned) => poisoned.into_inner(),
        };
        observer.on_step(&info, &view);
        capture.channels = observer.channels();
    }
    capture.frame_step = capture.frame_step.saturating_add(1);
    USER_ENABLED.store(
        capture.channels.contains(CaptureChannels::USER),
        Ordering::Relaxed,
    );
    world.capture = capture;
}

/// FNV-1a over 64-bit words.
fn fnv(hash: u64, word: u64) -> u64 {
    let mut h = hash;
    for byte in word.to_le_bytes() {
        h ^= u64::from(byte);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// What a shape record reports, hashed: geometry kind and local bounds, material, sensor flag,
/// groups and parent.
fn fingerprint(collider: &Collider) -> u64 {
    let shape = collider.shape();
    let local = shape.compute_local_aabb();
    let groups = collider.collision_groups();
    let parent = collider.parent().map_or(u64::MAX, |h| {
        let (index, generation) = h.into_raw_parts();
        (u64::from(generation) << 32) | u64::from(index)
    });
    let mut h = 0xcbf2_9ce4_8422_2325;
    h = fnv(h, shape.shape_type() as u64);
    for v in [local.mins, local.maxs] {
        h = fnv(h, u64::from(v.x.to_bits()));
        h = fnv(h, u64::from(v.y.to_bits()));
        h = fnv(h, u64::from(v.z.to_bits()));
    }
    h = fnv(h, u64::from(collider.friction().to_bits()));
    h = fnv(h, u64::from(collider.restitution().to_bits()));
    h = fnv(h, u64::from(collider.is_sensor()));
    h = fnv(
        h,
        (u64::from(groups.memberships.bits()) << 32) | u64::from(groups.filter.bits()),
    );
    fnv(h, parent)
}

/// Bring the shape marks up to date: new or changed colliders get `step` as their revision,
/// removed ones are dropped. Allocates only for colliders seen for the first time.
fn refresh_marks(marks: &mut BTreeMap<u32, ShapeMark>, world: &PhysicsWorld, step: u64) {
    marks.retain(|&index, mark| {
        world
            .colliders
            .get(ColliderHandle::from_raw_parts(index, mark.generation))
            .is_some()
    });
    for (handle, collider) in world.colliders.iter() {
        let (index, generation) = handle.into_raw_parts();
        let fp = fingerprint(collider);
        match marks.get_mut(&index) {
            Some(mark) if mark.generation == generation && mark.fingerprint == fp => {}
            Some(mark) => {
                *mark = ShapeMark {
                    generation,
                    fingerprint: fp,
                    revision: step,
                };
            }
            None => {
                marks.insert(
                    index,
                    ShapeMark {
                        generation,
                        fingerprint: fp,
                        revision: step,
                    },
                );
            }
        }
    }
}

fn shape_kind(shape: ShapeType) -> ShapeKind {
    match shape {
        ShapeType::Ball => ShapeKind::Sphere,
        ShapeType::Capsule => ShapeKind::Capsule,
        ShapeType::HalfSpace => ShapeKind::HalfSpace,
        ShapeType::TriMesh => ShapeKind::Mesh,
        ShapeType::HeightField => ShapeKind::HeightField,
        ShapeType::Compound => ShapeKind::Compound,
        _ => ShapeKind::Hull,
    }
}

/// The joint kind a rapier joint's locked axes describe; free linear axes read as `Distance`.
fn joint_kind(joint: &rapier3d::dynamics::GenericJoint) -> JointType {
    use rapier3d::dynamics::JointAxesMask as M;
    let locked = joint.locked_axes;
    if locked == M::LOCKED_FIXED_AXES {
        JointType::Weld
    } else if locked == M::LOCKED_REVOLUTE_AXES {
        JointType::Revolute
    } else if locked == M::LOCKED_PRISMATIC_AXES {
        JointType::Prismatic
    } else if locked == M::LOCKED_SPHERICAL_AXES {
        JointType::Spherical
    } else {
        JointType::Distance
    }
}

/// The step view's source over a rapier world.
struct RapierSource<'a> {
    world: &'a PhysicsWorld,
    marks: &'a BTreeMap<u32, ShapeMark>,
}

impl RapierSource<'_> {
    /// A body's record id: the owning entity's bits, else the rapier handle with the top bit set.
    fn body_id(&self, handle: rapier3d::dynamics::RigidBodyHandle) -> u64 {
        match self.world.entity_of_body(handle) {
            Some(entity) => entity.to_bits(),
            None => (1 << 63) | u64::from(handle.into_raw_parts().0),
        }
    }

    fn collider_body_id(&self, handle: ColliderHandle) -> u64 {
        let collider = self.world.colliders.get(handle);
        match collider.and_then(Collider::parent) {
            Some(body) => self.body_id(body),
            None => self
                .world
                .entity_of_collider(handle)
                .map_or((1 << 62) | u64::from(handle.into_raw_parts().0), Entity::to_bits),
        }
    }
}

impl StepSource for RapierSource<'_> {
    fn visit_bodies(&self, f: &mut dyn FnMut(&BodyRecord)) {
        for (handle, rb) in self.world.bodies.iter() {
            let (t, r) = from_rapier_pose(rb.position());
            let body_type = if rb.is_dynamic() {
                BodyType::Dynamic
            } else if rb.is_kinematic() {
                BodyType::Kinematic
            } else {
                BodyType::Static
            };
            f(&BodyRecord {
                id: self.body_id(handle),
                position: arr(t),
                rotation: [r.x, r.y, r.z, r.w],
                linear_velocity: arr(from_rapier_vec3(rb.linvel())),
                angular_velocity: arr(from_rapier_vec3(rb.angvel())),
                awake: !rb.is_sleeping(),
                body_type,
                mass: if rb.is_dynamic() { rb.mass() } else { 0.0 },
            });
        }
    }

    fn visit_shapes(&self, since: u64, f: &mut dyn FnMut(&ShapeRecord)) {
        for (handle, collider) in self.world.colliders.iter() {
            let (index, generation) = handle.into_raw_parts();
            let revision = match self.marks.get(&index) {
                Some(mark) if mark.generation == generation => mark.revision,
                _ => 0,
            };
            if revision < since {
                continue;
            }
            let aabb = collider.compute_aabb();
            let groups = collider.collision_groups();
            f(&ShapeRecord {
                body: self.collider_body_id(handle),
                kind: shape_kind(collider.shape().shape_type()),
                aabb_min: arr(from_rapier_vec3(aabb.mins)),
                aabb_max: arr(from_rapier_vec3(aabb.maxs)),
                friction: collider.friction(),
                restitution: collider.restitution(),
                is_sensor: collider.is_sensor(),
                category_bits: u64::from(groups.memberships.bits()),
                mask_bits: u64::from(groups.filter.bits()),
                revision,
            });
        }
    }

    /// Under `phys_v2` the core world owns the contacts and rapier's narrow phase is never
    /// stepped, so the records come from the backend's pair views (the same pairs
    /// `physics.stats` counts).
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    fn visit_contacts(&self, f: &mut dyn FnMut(&ContactRecord)) {
        let world = self.world;
        for pair in world.contact_pair_views() {
            if !pair.active {
                continue;
            }
            let Some(collider) = world.colliders.get(pair.collider1) else {
                continue;
            };
            let (t, r) = from_rapier_pose(collider.position());
            let a = self.collider_body_id(pair.collider1);
            let b = self.collider_body_id(pair.collider2);
            for manifold in &pair.manifolds {
                if manifold.points.is_empty() {
                    continue;
                }
                // A compound's points are local to its touching sub-shape.
                let (st, sr) = manifold.subshape1.unwrap_or((Vec3::ZERO, Quat::IDENTITY));
                let mut points = [ContactPointRecord::default(); CONTACT_RECORD_POINTS];
                let mut n = 0u8;
                for (slot, p) in points.iter_mut().zip(&manifold.points) {
                    *slot = ContactPointRecord {
                        position: arr(t + r * (st + sr * p.local_p1)),
                        depth: -p.dist,
                        normal_impulse: p.impulse,
                    };
                    n += 1;
                }
                f(&ContactRecord {
                    a,
                    b,
                    normal: arr(manifold.normal),
                    points,
                    point_count: n,
                });
            }
        }
    }

    #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
    fn visit_contacts(&self, f: &mut dyn FnMut(&ContactRecord)) {
        let world = self.world;
        for pair in world.narrow_phase.contact_pairs() {
            if !pair.has_any_active_contact() {
                continue;
            }
            let Some(collider) = world.colliders.get(pair.collider1) else {
                continue;
            };
            let (t, r) = from_rapier_pose(collider.position());
            let a = self.collider_body_id(pair.collider1);
            let b = self.collider_body_id(pair.collider2);
            for manifold in pair.manifolds() {
                if manifold.points.is_empty() {
                    continue;
                }
                let mut points = [ContactPointRecord::default(); CONTACT_RECORD_POINTS];
                let mut n = 0u8;
                for (slot, p) in points.iter_mut().zip(&manifold.points) {
                    *slot = ContactPointRecord {
                        position: arr(t + r * from_rapier_vec3(p.local_p1)),
                        depth: -p.dist,
                        normal_impulse: p.data.impulse,
                    };
                    n += 1;
                }
                f(&ContactRecord {
                    a,
                    b,
                    normal: arr(from_rapier_vec3(manifold.data.normal)),
                    points,
                    point_count: n,
                });
            }
        }
    }

    fn visit_joints(&self, f: &mut dyn FnMut(&JointRecord)) {
        let world = self.world;
        for (handle, joint) in world.impulse_joints.iter() {
            let error = match (world.bodies.get(joint.body1()), world.bodies.get(joint.body2())) {
                (Some(a), Some(b)) => {
                    let (ta, ra) = from_rapier_pose(a.position());
                    let (tb, rb) = from_rapier_pose(b.position());
                    let anchor_a = ta + quat_rotate(ra, from_rapier_vec3(joint.data.local_anchor1()));
                    let anchor_b = tb + quat_rotate(rb, from_rapier_vec3(joint.data.local_anchor2()));
                    anchor_a.distance(anchor_b)
                }
                _ => 0.0,
            };
            let i = joint.impulses;
            f(&JointRecord {
                id: u64::from(handle.into_raw_parts().0),
                kind: joint_kind(&joint.data),
                body_a: self.body_id(joint.body1()),
                body_b: self.body_id(joint.body2()),
                error,
                impulse: Vec3::new(i[0], i[1], i[2]).length(),
                broken: false,
            });
        }
    }

    fn visit_proxies(&self, _f: &mut dyn FnMut(&ProxyRecord)) {}

    fn supported(&self) -> CaptureChannels {
        RAPIER_SUPPORTED
    }
}
