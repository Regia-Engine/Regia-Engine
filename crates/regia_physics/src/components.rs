// SPDX-License-Identifier: MPL-2.0
//! ECS components for physics bodies, colliders, joints and characters (specs/15 § 2).
//!
//! Generational handles ([`BodyHandle`], [`ColliderHandle`], [`JointHandle`]) are internal
//! runtime tokens inserted by this crate's sync systems. They derive `Reflect` and `serde`
//! with a stable `(raw, generation)` layout without registering `ReflectComponent`, so scene
//! serializers skip ephemeral handles. Deprecated aliases `RigidBodyHandle` and
//! `BodyMarker` remain as type aliases to [`BodyHandle`] (ADR-16908).
//!
//! The user-facing set: [`RigidBody`] (with [`BodyKind::Kinematic`]), [`Mass`], [`Collider`]
//! with every [`ColliderShape`] ([`Shape`]), [`Velocity`], [`ExternalForce`]/[`ExternalImpulse`],
//! [`Joint`] with `break_force`, and [`CharacterBody`] for the character controller (§ 4).

use regia_core::math::{Quat, Vec3};
use regia_ecs::attrs::Range;
use regia_ecs::prelude::*;
use regia_scene::Transform;

// ---------------------------------------------------------------------------
// Generational handles (runtime tokens, not saved in scene files; spec 15 § 1, ADR-16908)
// ---------------------------------------------------------------------------

/// Generational handle identifying a rigid body in [`PhysicsWorld`](crate::PhysicsWorld).
///
/// Handles carry `(raw, generation)`: a freed slot index is recycled with a new generation so
/// stale handles never alias a newly created body. Valid only within the world session that
/// issued it.
#[derive(
    Component,
    Reflect,
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    serde::Serialize,
    serde::Deserialize,
)]
#[reflect(Default)]
pub struct BodyHandle {
    /// Slot index of the body within its `PhysicsWorld`.
    pub raw: u32,
    /// Generation counter for the slot (invalidated when the slot is recycled).
    pub generation: u32,
}

/// Deprecated alias for [`BodyHandle`] (ADR-16908).
#[deprecated(since = "0.9.6", note = "use `BodyHandle` (ADR-16908)")]
pub type RigidBodyHandle = BodyHandle;

/// Deprecated M14 alias for [`BodyHandle`] (ADR-16908).
#[deprecated(since = "0.9.6", note = "use `BodyHandle` (ADR-16908)")]
pub type BodyMarker = BodyHandle;

/// Generational handle identifying a collider in [`PhysicsWorld`](crate::PhysicsWorld).
#[derive(
    Component,
    Reflect,
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    serde::Serialize,
    serde::Deserialize,
)]
#[reflect(Default)]
pub struct ColliderHandle {
    /// Slot index of the collider within its `PhysicsWorld`.
    pub raw: u32,
    /// Generation counter for the slot (invalidated when the slot is recycled).
    pub generation: u32,
}

/// Generational handle identifying a joint in [`PhysicsWorld`](crate::PhysicsWorld).
#[derive(
    Component,
    Reflect,
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    serde::Serialize,
    serde::Deserialize,
)]
#[reflect(Default)]
pub struct JointHandle {
    /// Slot index of the joint within its `PhysicsWorld`.
    pub raw: u32,
    /// Generation counter for the slot (invalidated when the slot is recycled).
    pub generation: u32,
}

impl BodyHandle {
    /// Creates a [`BodyHandle`] from a raw slot index with generation 0.
    #[must_use]
    pub const fn from_raw(raw: u32) -> Self {
        Self { raw, generation: 0 }
    }

    /// Creates a [`BodyHandle`] from explicit `(index, generation)` parts.
    #[must_use]
    pub const fn from_raw_parts(index: u32, generation: u32) -> Self {
        Self {
            raw: index,
            generation,
        }
    }

    /// Splits this handle into `(index, generation)`.
    #[must_use]
    pub const fn into_raw_parts(self) -> (u32, u32) {
        (self.raw, self.generation)
    }

    /// Slot index of the handle.
    #[must_use]
    pub const fn index(self) -> u32 {
        self.raw
    }

    /// Generation of the handle.
    #[must_use]
    pub const fn generation(self) -> u32 {
        self.generation
    }

    /// Wraps a backend body handle (crate-private conversion).
    pub(crate) fn from_rapier(handle: rapier3d::dynamics::RigidBodyHandle) -> Self {
        let (raw, generation) = handle.into_raw_parts();
        Self { raw, generation }
    }

    /// Converts to a backend body handle (crate-private conversion).
    pub(crate) fn to_handle(self) -> rapier3d::dynamics::RigidBodyHandle {
        rapier3d::dynamics::RigidBodyHandle::from_raw_parts(self.raw, self.generation)
    }
}

impl ColliderHandle {
    /// Creates a [`ColliderHandle`] from a raw slot index with generation 0.
    #[must_use]
    pub const fn from_raw(raw: u32) -> Self {
        Self { raw, generation: 0 }
    }

    /// Creates a [`ColliderHandle`] from explicit `(index, generation)` parts.
    #[must_use]
    pub const fn from_raw_parts(index: u32, generation: u32) -> Self {
        Self {
            raw: index,
            generation,
        }
    }

    /// Splits this handle into `(index, generation)`.
    #[must_use]
    pub const fn into_raw_parts(self) -> (u32, u32) {
        (self.raw, self.generation)
    }

    /// Slot index of the handle.
    #[must_use]
    pub const fn index(self) -> u32 {
        self.raw
    }

    /// Generation of the handle.
    #[must_use]
    pub const fn generation(self) -> u32 {
        self.generation
    }

    /// Wraps a backend collider handle (crate-private conversion).
    pub(crate) fn from_rapier(handle: rapier3d::geometry::ColliderHandle) -> Self {
        let (raw, generation) = handle.into_raw_parts();
        Self { raw, generation }
    }

    /// Converts to a backend collider handle (crate-private conversion).
    pub(crate) fn to_handle(self) -> rapier3d::geometry::ColliderHandle {
        rapier3d::geometry::ColliderHandle::from_raw_parts(self.raw, self.generation)
    }
}

impl JointHandle {
    /// Creates a [`JointHandle`] from a raw slot index with generation 0.
    #[must_use]
    pub const fn from_raw(raw: u32) -> Self {
        Self { raw, generation: 0 }
    }

    /// Creates a [`JointHandle`] from explicit `(index, generation)` parts.
    #[must_use]
    pub const fn from_raw_parts(index: u32, generation: u32) -> Self {
        Self {
            raw: index,
            generation,
        }
    }

    /// Splits this handle into `(index, generation)`.
    #[must_use]
    pub const fn into_raw_parts(self) -> (u32, u32) {
        (self.raw, self.generation)
    }

    /// Slot index of the handle.
    #[must_use]
    pub const fn index(self) -> u32 {
        self.raw
    }

    /// Generation of the handle.
    #[must_use]
    pub const fn generation(self) -> u32 {
        self.generation
    }

    /// Wraps a backend joint handle (crate-private conversion).
    pub(crate) fn from_rapier(handle: rapier3d::dynamics::ImpulseJointHandle) -> Self {
        let (raw, generation) = handle.into_raw_parts();
        Self { raw, generation }
    }

    /// Converts to a backend joint handle (crate-private conversion).
    pub(crate) fn to_handle(self) -> rapier3d::dynamics::ImpulseJointHandle {
        rapier3d::dynamics::ImpulseJointHandle::from_raw_parts(self.raw, self.generation)
    }
}

// ---------------------------------------------------------------------------
// RigidBody kind and component (spec 15 § 2)
// ---------------------------------------------------------------------------

/// Whether a body is dynamic, kinematic or static.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Reflect, Default, Component, serde::Serialize, serde::Deserialize,
)]
#[reflect(Component, Default)]
pub enum BodyKind {
    /// Moves under forces and collisions.
    #[default]
    Dynamic,
    /// Moved by gameplay writing its `Transform`; pushes dynamic bodies, never falls.
    Kinematic,
    /// Fixed in place, never moved.
    Static,
}

/// Per-axis translation/rotation locks (spec 15 § 2 `locked_axes`).
///
/// Stored as plain bools so it reflects and serializes; converted to rapier's bitflags
/// by the sync.
#[derive(
    Reflect, Debug, Clone, Copy, Default, PartialEq, Eq, Component, serde::Serialize, serde::Deserialize,
)]
#[reflect(Component, Default)]
pub struct LockedAxes {
    /// Lock translation along local X.
    pub translation_x: bool,
    /// Lock translation along local Y.
    pub translation_y: bool,
    /// Lock translation along local Z.
    pub translation_z: bool,
    /// Lock rotation around local X.
    pub rotation_x: bool,
    /// Lock rotation around local Y.
    pub rotation_y: bool,
    /// Lock rotation around local Z.
    pub rotation_z: bool,
}

impl LockedAxes {
    /// None locked.
    pub const FREE: Self = Self {
        translation_x: false,
        translation_y: false,
        translation_z: false,
        rotation_x: false,
        rotation_y: false,
        rotation_z: false,
    };

    /// Converts to the internal backend lock bitflags (crate-private).
    pub(crate) fn to_rapier(self) -> rapier3d::dynamics::LockedAxes {
        use rapier3d::dynamics::LockedAxes as RapierLocked;
        let mut axes = RapierLocked::empty();
        axes.set(RapierLocked::TRANSLATION_LOCKED_X, self.translation_x);
        axes.set(RapierLocked::TRANSLATION_LOCKED_Y, self.translation_y);
        axes.set(RapierLocked::TRANSLATION_LOCKED_Z, self.translation_z);
        axes.set(RapierLocked::ROTATION_LOCKED_X, self.rotation_x);
        axes.set(RapierLocked::ROTATION_LOCKED_Y, self.rotation_y);
        axes.set(RapierLocked::ROTATION_LOCKED_Z, self.rotation_z);
        axes
    }

    /// Converts from internal backend lock bitflags (crate-private).
    pub(crate) fn from_rapier(axes: rapier3d::dynamics::LockedAxes) -> Self {
        use rapier3d::dynamics::LockedAxes as RapierLocked;
        Self {
            translation_x: axes.contains(RapierLocked::TRANSLATION_LOCKED_X),
            translation_y: axes.contains(RapierLocked::TRANSLATION_LOCKED_Y),
            translation_z: axes.contains(RapierLocked::TRANSLATION_LOCKED_Z),
            rotation_x: axes.contains(RapierLocked::ROTATION_LOCKED_X),
            rotation_y: axes.contains(RapierLocked::ROTATION_LOCKED_Y),
            rotation_z: axes.contains(RapierLocked::ROTATION_LOCKED_Z),
        }
    }
}

/// A physics body (spec 15 § 2). Add with a [`Transform`]; the sync creates the rapier body.
///
/// Dynamic bodies are simulation-driven (their `Transform` is written by physics); Kinematic
/// bodies are gameplay-driven (their `Transform` is pushed to physics as the next pose);
/// Static bodies never move.
///
/// # Example
///
/// ```
/// use regia_physics::{BodyKind, RigidBody};
///
/// let body = RigidBody::dynamic();
/// assert_eq!(body.kind, BodyKind::Dynamic);
/// assert_eq!(body.gravity_scale, 1.0); // full gravity
/// assert_eq!(RigidBody::kinematic().kind, BodyKind::Kinematic);
/// ```
#[derive(Component, Reflect, Debug, Clone, PartialEq)]
#[reflect(Component, Default)]
pub struct RigidBody {
    /// How the body moves.
    pub kind: BodyKind,
    /// Linear damping (0 = none).
    #[reflect(@Range(0.0..=10.0))]
    pub linear_damping: f32,
    /// Angular damping (0 = none).
    #[reflect(@Range(0.0..=10.0))]
    pub angular_damping: f32,
    /// Multiplier on gravity (0 = weightless, negative = floats up).
    pub gravity_scale: f32,
    /// Continuous collision detection: prevents tunnelling at speed (costs time). A CCD body is
    /// swept against static geometry and against bodies without `ccd` at their end-of-step
    /// pose; it is not swept against another CCD body, and two fast bodies closing head-on can
    /// pass through each other (rapier's bullet rule, ADR-1387).
    pub ccd: bool,
    /// Whether the body may sleep when idle.
    pub can_sleep: bool,
    /// Per-axis motion locks.
    pub locked_axes: LockedAxes,
    /// Dominance group: a body never gets pushed by a body in a lower group (rapier dominance).
    pub dominance_group: i8,
    /// Create the body asleep (ADR-14785): it spawns at rest, counts as asleep from creation and
    /// reports no [`BodySlept`](crate::BodySlept). On the rapier backend its first step settles it
    /// (on a support by the contact solver's settling; a free body drops one step of gravity)
    /// and it then stays asleep until something wakes it (ADR-14877). Applies only to a `Dynamic` body
    /// with `can_sleep`; on any other body it is ignored. Read when the body is created; a
    /// later edit has no effect.
    pub start_asleep: bool,
}

impl Default for RigidBody {
    fn default() -> Self {
        Self {
            kind: BodyKind::default(),
            linear_damping: 0.0,
            angular_damping: 0.0,
            gravity_scale: 1.0,
            ccd: false,
            can_sleep: true,
            locked_axes: LockedAxes::FREE,
            dominance_group: 0,
            start_asleep: false,
        }
    }
}

impl RigidBody {
    /// A dynamic body with default settings.
    pub fn dynamic() -> Self {
        Self::default()
    }

    /// A kinematic body with default settings.
    pub fn kinematic() -> Self {
        Self {
            kind: BodyKind::Kinematic,
            ..Self::default()
        }
    }

    /// A static body with default settings.
    pub fn static_body() -> Self {
        Self {
            kind: BodyKind::Static,
            ..Self::default()
        }
    }
}

/// How a body's mass is defined (spec 15 § 2 `Mass`).
#[derive(Reflect, Debug, Clone, PartialEq, Default, Component)]
#[reflect(Component, Default)]
pub enum Mass {
    /// Mass computed from the colliders' shapes × `density` (kg/m³). The default.
    #[default]
    Auto,
    /// An explicit mass in kg, center of mass (local) and principal inertia (local, diagonal).
    ///
    /// The mass and each principal moment must be finite and strictly positive. A zero, negative
    /// or non-finite value is not pushed: on spawn the body keeps the collider mass, and a later
    /// edit keeps the mass already in the solver. The drop is counted in
    /// `PhysicsStats::non_finite_inputs`.
    Explicit {
        /// Mass in kilograms. Must be finite and strictly positive.
        mass: f32,
        /// Center of mass in the body's local space.
        center_of_mass: Vec3,
        /// Principal moments of inertia on the local diagonal. Each must be finite and strictly
        /// positive.
        principal_inertia: Vec3,
    },
}

/// Linear and angular velocity of a body (m/s, rad/s). Read/write: an edit is pushed to the
/// simulation on its change tick and applied once — afterwards the simulation owns the value
/// (so impulses from collisions and character pushes are not overwritten) and writes results
/// back after each step without marking the component changed again.
#[derive(Component, Reflect, Debug, Clone, Default, PartialEq)]
#[reflect(Component, Default)]
pub struct Velocity {
    /// Linear velocity (m/s).
    pub linear: Vec3,
    /// Angular velocity (rad/s).
    pub angular: Vec3,
}

/// A persistent force (N) and torque (τ) applied every step while present.
#[derive(Component, Reflect, Debug, Clone, Default, PartialEq)]
#[reflect(Component, Default)]
pub struct ExternalForce {
    /// Force in newtons (world space).
    pub force: Vec3,
    /// Torque in newton-metres.
    pub torque: Vec3,
}

/// A one-shot impulse (kg·m/s) applied on the next step, then the component is removed.
#[derive(Component, Reflect, Debug, Clone, Default, PartialEq)]
#[reflect(Component, Default)]
pub struct ExternalImpulse {
    /// Linear impulse in kg·m/s (world space).
    pub impulse: Vec3,
    /// Angular impulse in kg·m²/s.
    pub torque_impulse: Vec3,
}

/// Marker: teleport the body to its current `Transform` on the next step (bypassing the
/// solver: the jump sweeps nothing, adds no velocity and is not blended by interpolation). The
/// velocity the body already had is kept; [`teleport`](crate::teleport::teleport) with
/// [`TeleportVelocity::Clear`](crate::teleport::TeleportVelocity::Clear) also stops it (ADR-7233).
#[derive(Component, Reflect, Debug, Clone, Copy, Default)]
#[reflect(Component, Default)]
pub struct Teleport;

/// Per-body opt-out of transform interpolation (spec 15 § 1).
#[derive(Component, Reflect, Debug, Clone, Copy, Default)]
#[reflect(Component, Default)]
pub struct NoInterpolation;

/// The body's pose after the most recent fixed step (internal; never saved).
#[derive(Component, Debug, Clone, Copy)]
pub struct PhysicsPose {
    /// Translation after the last step.
    pub translation: Vec3,
    /// Rotation after the last step.
    pub rotation: Quat,
}

/// The body's pose after the fixed step before the most recent one (internal; never saved).
#[derive(Component, Debug, Clone, Copy)]
pub struct PreviousPhysicsPose {
    /// Translation at the previous step.
    pub translation: Vec3,
    /// Rotation at the previous step.
    pub rotation: Quat,
}

// ---------------------------------------------------------------------------
// Collider (spec 15 § 2)
// ---------------------------------------------------------------------------

/// The shape of a collider. All shapes that can be described without an asset are here
/// (spec 15 § 2 `ColliderShape`); `TriMesh` is for static/kinematic bodies only.
#[derive(Reflect, Debug, Clone, PartialEq, Component)]
#[reflect(Component, Default)]
pub enum ColliderShape {
    /// Axis-aligned box with the given half-extents.
    Box {
        /// Half-extents (width/2, height/2, depth/2).
        half_extents: Vec3,
    },
    /// Sphere with the given radius.
    Sphere {
        /// Radius in metres.
        radius: f32,
    },
    /// Capsule with the given half-height (cylinder half) and radius.
    Capsule {
        /// Half-height of the cylindrical section.
        half_height: f32,
        /// Radius of the end caps.
        radius: f32,
        /// Long axis of the capsule (the shape is rotated into place by the sync).
        axis: ShapeAxis,
    },
    /// Cylinder with the given half-height and radius.
    Cylinder {
        /// Half-height.
        half_height: f32,
        /// Radius.
        radius: f32,
        /// Long axis.
        axis: ShapeAxis,
    },
    /// Cone with the given half-height and base radius.
    Cone {
        /// Half-height.
        half_height: f32,
        /// Base radius.
        radius: f32,
        /// Long axis.
        axis: ShapeAxis,
    },
    /// Convex hull from a set of points.
    ConvexHull {
        /// Points in the body's local space.
        points: Vec<Vec3>,
    },
    /// Triangle mesh (static/kinematic bodies only — never dynamic).
    TriMesh {
        /// Triangle vertices in local space.
        vertices: Vec<Vec3>,
        /// Triangle indices into `vertices`.
        indices: Vec<[u32; 3]>,
    },
    /// Heightfield for terrain ground collision. Build it from a terrain with
    /// `regia_terrain::TerrainMap::collision_heightfield`, whose fields map one to one.
    HeightField {
        /// Rows of the height matrix: the number of samples along **Z**.
        nx: usize,
        /// Columns of the height matrix: the number of samples along **X**.
        nz: usize,
        /// Heights, column-major: sample `(i, j)` (`i` along Z, `j` along X) is
        /// `heights[i + j * nx]`, so Z runs fastest. A terrain map's own heights are row-major
        /// with X fastest; copying them in unchanged mirrors the ground about X = Z. The field
        /// spans `[-0.5, 0.5] × scale` in X and Z around the collider. A NaN height is a hole (a
        /// tunnel mouth cut through the terrain, `regia_terrain::HolesMask::cut_heights`):
        /// every cell touching it is removed and collides with nothing.
        heights: Vec<f32>,
        /// World-space scale of the heightfield.
        scale: Vec3,
    },
    /// Several shapes at local offsets, moved as one collider.
    Compound {
        /// The child shapes with their local transforms.
        shapes: Vec<(Transform, ColliderShape)>,
    },
}

/// Short canonical alias for [`ColliderShape`] (ADR-16908).
///
/// Both names refer to the exact same reflected enum so existing scene files keep their
/// `ColliderShape` type path unchanged.
pub type Shape = ColliderShape;

impl ColliderShape {
    /// Returns `true` when this shape's parameters are valid and buildable by the physics
    /// backend (finite non-negative extents, valid hull/trimesh/heightfield data, non-nested
    /// compounds).
    #[must_use]
    pub fn is_valid(&self) -> bool {
        crate::step::validate_shape(self)
    }

    /// Builds a static/kinematic trimesh from raw triangle data (tunnel collision meshes).
    ///
    /// `indices` must be a non-empty multiple of three vertex indexes into `vertices`.
    #[must_use]
    pub fn trimesh_from_triangles(vertices: &[[f32; 3]], indices: &[u32]) -> Option<Self> {
        if indices.is_empty() || !indices.len().is_multiple_of(3) || vertices.is_empty() {
            return None;
        }
        if indices.iter().any(|&i| i as usize >= vertices.len()) {
            return None;
        }
        Some(Self::TriMesh {
            vertices: vertices.iter().map(|p| Vec3::new(p[0], p[1], p[2])).collect(),
            indices: indices.as_chunks::<3>().0.to_vec(),
        })
    }
}

impl Default for ColliderShape {
    fn default() -> Self {
        Self::Box {
            half_extents: Vec3::new(0.5, 0.5, 0.5),
        }
    }
}

/// The long axis of a capsule/cylinder/cone.
#[derive(Reflect, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ShapeAxis {
    /// +X.
    X,
    /// +Y (the default).
    #[default]
    Y,
    /// +Z.
    Z,
}

impl ShapeAxis {
    /// Rotation that turns a +Y-aligned shape into this axis.
    ///
    /// Bit constants, not `Quat::from_rotation_*`: those call the platform `f32::sin_cos`, whose
    /// result Rust does not guarantee to be stable across platforms and toolchains, and the
    /// fluid solver hashes the poses these quaternions build (ADR-4753). `sin(pi/4)` and
    /// `cos(pi/4)` are one fixed bit pattern each.
    pub fn from_y_rotation(self) -> Quat {
        /// `sin(pi/4)` == `cos(pi/4)`, the only f32 bit pattern either value can take.
        const S: f32 = f32::from_bits(0x3f35_04f3);
        match self {
            Self::Y => Quat::IDENTITY,
            Self::X => Quat::from_xyzw(0.0, 0.0, -S, S),
            Self::Z => Quat::from_xyzw(S, 0.0, 0.0, S),
        }
    }
}

/// How friction/restitution of two colliders combine (rapier `CoefficientCombineRule`).
#[derive(Reflect, Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum CombineRule {
    /// (a + b) / 2.
    #[default]
    Average,
    /// min(a, b).
    Min,
    /// a × b.
    Multiply,
    /// max(a, b).
    Max,
}

impl CombineRule {
    /// Converts to the internal backend combine-rule enum (crate-private).
    pub(crate) fn to_rapier(self) -> rapier3d::dynamics::CoefficientCombineRule {
        match self {
            Self::Average => rapier3d::dynamics::CoefficientCombineRule::Average,
            Self::Min => rapier3d::dynamics::CoefficientCombineRule::Min,
            Self::Multiply => rapier3d::dynamics::CoefficientCombineRule::Multiply,
            Self::Max => rapier3d::dynamics::CoefficientCombineRule::Max,
        }
    }
}

/// Which collision layer a collider belongs to (spec 15 § 3): the stable `id` of a layer of
/// `config/physics.ron` (ADR-10531).
///
/// The field keeps its version 1 name `index`: a version 1 layer file migrates with each layer's
/// id equal to its old list index, so a collider saved before stable ids already stores its
/// layer's id and no scene changes.
#[derive(Reflect, Debug, Clone, Copy, Default, PartialEq, Eq, Component)]
#[reflect(Component, Default)]
pub struct CollisionLayer {
    /// The layer's stable id (`LayerEntry::id`; the row and bit in `PhysicsLayers`). An id no
    /// layer has (a removed layer) collides with nothing.
    pub index: u16,
}

impl CollisionLayer {
    /// The layer with id `index`.
    pub fn new(index: u16) -> Self {
        Self { index }
    }
}

/// Which events a collider raises (spec 15 § 3).
#[derive(Reflect, Debug, Clone, Copy, Default, PartialEq, Eq, Component)]
#[reflect(Component, Default)]
pub struct ActiveEvents {
    /// Raise `CollisionStarted`/`CollisionEnded` (and trigger events for sensors).
    pub collision: bool,
    /// Raise `ContactForce` while a contact pair's total force exceeds the threshold.
    pub contact_force: bool,
}

impl ActiveEvents {
    /// Both event kinds.
    pub const ALL: Self = Self {
        collision: true,
        contact_force: true,
    };
}

/// What a collider takes part in (spec 15 § 3, ADR-14719).
#[derive(Reflect, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ColliderRole {
    /// Collides, pushes, raises contact events and is found by queries.
    #[default]
    Solid,
    /// Overlaps without pushing and raises trigger events (the same as [`Collider::sensor`]).
    Sensor,
    /// Found by raycasts, shape casts, overlaps and closest-point queries only: never in a
    /// contact pair, no mass, no contact, collision or trigger events. A query accepts it when
    /// the collider's own layer bit is in the query's layer mask (its layer row's collision
    /// mask is ignored, so a query-only collider on a layer that collides with nothing is still
    /// found).
    QueryOnly,
}

/// A collider (spec 15 § 2): a shape at an offset from its body, with a physical material,
/// a collision layer and event flags. On a child entity without a [`RigidBody`] it attaches
/// to the nearest ancestor body (compound, spec 15 § 2).
#[derive(Component, Reflect, Debug, Clone, PartialEq)]
#[reflect(Component, Default)]
pub struct Collider {
    /// The shape.
    pub shape: ColliderShape,
    /// Pose of the shape relative to its body (spec 15 § 2 `offset`).
    pub offset: Transform,
    /// Sensor colliders overlap but never push (trigger volumes). `true` is the same as
    /// [`ColliderRole::Sensor`]; together with [`ColliderRole::QueryOnly`] the collider is
    /// invalid and is not built.
    pub sensor: bool,
    /// What the collider takes part in ([`ColliderRole`]); see [`Collider::effective_role`].
    pub role: ColliderRole,
    /// A second, detailed shape that only queries with `QueryGeometry::Complex` test (a window
    /// frame for a box wall, a mesh for a hull). Same offset as `shape`; it never collides and
    /// adds no mass. Its bounds must lie within `shape`'s bounds grown by
    /// `regia_phys_core::body::MAX_QUERY_GEOMETRY_OVERHANG`, otherwise it is skipped with a
    /// warning and complex queries fall back to `shape`.
    pub query_shape: Option<ColliderShape>,
    /// Friction coefficient (0 = ice, 1 = rough).
    #[reflect(@Range(0.0..=2.0))]
    pub friction: f32,
    /// Restitution (bounciness, 0 = dead stop, 1 = perfect bounce).
    #[reflect(@Range(0.0..=1.0))]
    pub restitution: f32,
    /// Density (kg/m³) used for [`Mass::Auto`] mass computation. Zero = massless collider.
    #[reflect(@Range(0.0..=100.0))]
    pub density: f32,
    /// How friction combines with the other collider.
    pub friction_combine: CombineRule,
    /// How restitution combines with the other collider.
    pub restitution_combine: CombineRule,
    /// Which named layer this collider lives on.
    pub layer: CollisionLayer,
    /// Which events to raise.
    pub active_events: ActiveEvents,
    /// Total contact force above which `ContactForce` is raised (newtons).
    #[reflect(@regia_ecs::attrs::EditCondition("active_events.contact_force"))]
    pub contact_force_threshold: f32,
}

impl Default for Collider {
    fn default() -> Self {
        Self {
            shape: ColliderShape::default(),
            offset: Transform::IDENTITY,
            sensor: false,
            role: ColliderRole::Solid,
            query_shape: None,
            friction: 0.5,
            restitution: 0.0,
            density: 1.0,
            friction_combine: CombineRule::default(),
            restitution_combine: CombineRule::default(),
            layer: CollisionLayer::default(),
            active_events: ActiveEvents::default(),
            contact_force_threshold: 0.0,
        }
    }
}

impl Collider {
    /// The role the backend builds: `role`, except that `sensor = true` on a
    /// [`ColliderRole::Solid`] collider makes it a sensor. `None` for `sensor = true` together
    /// with [`ColliderRole::QueryOnly`], which is invalid (a query-only collider raises no
    /// trigger events).
    pub fn effective_role(&self) -> Option<ColliderRole> {
        match (self.sensor, self.role) {
            (true, ColliderRole::QueryOnly) => None,
            (true, _) => Some(ColliderRole::Sensor),
            (false, role) => Some(role),
        }
    }

    /// A heightfield collider in sim-grid placement: sample `(ix, iz)` sits at
    /// `(ix * spacing, iz * spacing)` from the collider's body origin, so the grid starts at the
    /// origin and runs towards `+X` and `+Z`. This is the layout of a simulation height grid that
    /// spaces `n` samples `width / n` apart from its corner. [`ColliderShape::HeightField`] on its
    /// own is centred on the collider and stretched over `scale`, which spaces the samples
    /// `scale / (n - 1)` apart (the engine terrain's layout).
    ///
    /// `heights` uses the [`ColliderShape::HeightField`] layout: sample `(ix, iz)` is
    /// `heights[iz + ix * samples_z]` (Z runs fastest), and a NaN height is a hole. The result is
    /// a [`ColliderShape::HeightField`] spanning `spacing * (samples - 1)` on each axis with
    /// [`Collider::offset`] moving its centre to half that span, so the surface passes through
    /// every sample exactly where the grid puts it. Every other field is the default.
    ///
    /// `None` when either axis has fewer than two samples, `heights` does not hold
    /// `samples_x * samples_z` values, or `spacing` is not a positive finite number.
    pub fn sim_grid_heightfield(
        samples_x: usize,
        samples_z: usize,
        heights: Vec<f32>,
        spacing: f32,
    ) -> Option<Self> {
        if samples_x < 2
            || samples_z < 2
            || samples_x.checked_mul(samples_z) != Some(heights.len())
            || !(spacing.is_finite() && spacing > 0.0)
        {
            return None;
        }
        let span_x = spacing * (samples_x - 1) as f32;
        let span_z = spacing * (samples_z - 1) as f32;
        Some(Self {
            shape: ColliderShape::HeightField {
                nx: samples_z,
                nz: samples_x,
                heights,
                scale: Vec3::new(span_x, 1.0, span_z),
            },
            offset: Transform::from_translation(Vec3::new(span_x * 0.5, 0.0, span_z * 0.5)),
            ..Self::default()
        })
    }
}

// ---------------------------------------------------------------------------
// Joints (spec 15 § 2)
// ---------------------------------------------------------------------------

/// A joint's motor: drives the joint axis towards a position/velocity like a spring-damper.
#[derive(Reflect, Debug, Clone, Copy, PartialEq)]
pub struct JointMotorConfig {
    /// Target angle (rad, revolute/spherical) or offset (m, prismatic).
    pub target_position: f32,
    /// Target velocity (rad/s or m/s).
    pub target_velocity: f32,
    /// Spring stiffness.
    pub stiffness: f32,
    /// Spring damping.
    pub damping: f32,
    /// Maximum motor force (0 = unlimited).
    pub max_force: f32,
}

/// One control point on a cubic Hermite spline path joint (`JointKind::Path`).
#[derive(Reflect, Debug, Clone, Copy, PartialEq)]
pub struct PathControlPoint {
    /// Control-point position in the path owner's local joint frame (meters).
    pub position: Vec3,
    /// Tangent vector at this control point.
    pub tangent: Vec3,
    /// Up/normal vector at this control point.
    pub normal: Vec3,
}

impl Default for PathControlPoint {
    fn default() -> Self {
        Self {
            position: Vec3::ZERO,
            tangent: Vec3::X,
            normal: Vec3::Y,
        }
    }
}

impl PathControlPoint {
    /// Builds smooth Catmull-Rom control points passing through `positions` with shared `normal`.
    #[must_use]
    pub fn catmull_rom(positions: &[Vec3], normal: Vec3, looped: bool) -> Vec<Self> {
        let n = positions.len();
        if n == 0 {
            return Vec::new();
        }
        let norm = normal.try_normalize().unwrap_or(Vec3::Y);
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            let prev = if i == 0 {
                if looped { positions[n - 1] } else { positions[0] }
            } else {
                positions[i - 1]
            };
            let next = if i + 1 == n {
                if looped { positions[0] } else { positions[n - 1] }
            } else {
                positions[i + 1]
            };
            let tangent = if !looped && (i == 0 || i + 1 == n) {
                next - prev
            } else {
                (next - prev) * 0.5
            };
            out.push(Self {
                position: positions[i],
                tangent,
                normal: norm,
            });
        }
        out
    }
}

/// How the connected body's orientation is constrained along a [`JointKind::Path`].
#[derive(Reflect, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PathRotationMode {
    /// Free to rotate about all axes.
    #[default]
    Free,
    /// May only rotate around the path tangent.
    AroundTangent,
    /// May only rotate around the path normal.
    AroundNormal,
    /// May only rotate around the path binormal.
    AroundBinormal,
    /// Orientation locked to the path's `(tangent, normal, binormal)` frame.
    ToPath,
    /// Orientation locked to the path owner's frame (ignoring path curvature).
    FullyConstrained,
}

/// Motor operating mode along a [`JointKind::Path`].
#[derive(Reflect, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PathMotorMode {
    /// Motor disabled (passive friction `max_friction` still applies when positive).
    #[default]
    Off,
    /// Drive speed along the path tangent toward `motor_target` (m/s).
    Velocity,
    /// Drive path fraction toward `motor_target`.
    Position,
}

/// The kind of joint connecting two bodies (spec 15 § 2 `Joint`).
#[derive(Reflect, Debug, Clone, Default, PartialEq)]
pub enum JointKind {
    /// Welds the two bodies together.
    #[default]
    Fixed,
    /// Hinge around `axis` with optional angle limits (rad) and motor.
    Revolute {
        /// Hinge axis in the first body's local space.
        axis: Vec3,
        /// Min/max angle around the axis (rad).
        limits: Option<(f32, f32)>,
        /// Motor driving the axis.
        motor: Option<JointMotorConfig>,
    },
    /// Slider along `axis` with optional distance limits (m) and motor.
    Prismatic {
        /// Slide axis in the first body's local space.
        axis: Vec3,
        /// Min/max offset along the axis (m).
        limits: Option<(f32, f32)>,
        /// Motor driving the axis.
        motor: Option<JointMotorConfig>,
    },
    /// Ball joint with an optional cone limit around Y (rad).
    Spherical {
        /// Half-angle of the allowed cone around the first body's Y axis (rad): the swing
        /// away from Y is bounded, the twist about Y stays free. The cone is applied as
        /// per-axis swing limits about X and Z (exact along those axes, up to about √2 ×
        /// the half-angle on the diagonals).
        cone_limit: Option<f32>,
    },
    /// Keeps the anchors' distance within `[min, max]` metres. `min == max` for a rigid
    /// rope of exact length; `min == 0` behaves like a rope.
    Distance {
        /// Minimum distance between the anchors.
        min: f32,
        /// Maximum distance between the anchors.
        max: f32,
    },
    /// Ball joint with per-axis angle ranges in a joint frame (ragdoll limbs, spec 93 § 2.1).
    ///
    /// The angles are the rotation of this entity's body relative to the connected body,
    /// measured from `rest` and positive by the right-hand rule about each axis. The swing
    /// limit is the bounding box of `bend` and `side` (exact along each axis, wider on the
    /// diagonals).
    SwingTwist {
        /// Twist axis in this body's local space (a limb's bone direction).
        twist_axis: Vec3,
        /// Bend axis in this body's local space; made perpendicular to `twist_axis`.
        bend_axis: Vec3,
        /// Min/max rotation about the bend axis (rad).
        bend: (f32, f32),
        /// Min/max rotation about `twist_axis × bend_axis` (rad).
        side: (f32, f32),
        /// Min/max rotation about the twist axis (rad).
        twist: (f32, f32),
        /// The rotation of this body relative to the connected body (`connected⁻¹ · this`)
        /// at which every angle is zero; `None` takes the relative rotation the bodies have
        /// when the joint is created.
        rest: Option<Quat>,
    },
    /// Couples rotation of this entity's body about `axis_a` with rotation of `connected`
    /// about `axis_b`: `w_a · axis_a + ratio * (w_b · axis_b) = 0`.
    Gear {
        /// Hinge axis in this body's local space.
        axis_a: Vec3,
        /// Hinge axis in the connected body's local space.
        axis_b: Vec3,
        /// Gear ratio `w_a = -ratio * w_b` (for meshing external gears: `teeth_b / teeth_a`).
        ratio: f32,
    },
    /// Couples rotation of this entity's body (pinion) about `hinge_axis` with linear
    /// translation of `connected` (rack) along `slider_axis`:
    /// `w_a · hinge_axis - ratio * (v_b · slider_axis) = 0`.
    RackAndPinion {
        /// Pinion rotation axis in this body's local space.
        hinge_axis: Vec3,
        /// Rack translation axis in the connected body's local space.
        slider_axis: Vec3,
        /// Ratio `theta_pinion / x_rack` in radians per meter.
        ratio: f32,
    },
    /// Links this body's `anchor` and `connected`'s `connected_anchor` by a rope running over
    /// two fixed world-space pulley points (`fixed_point_a` and `fixed_point_b`).
    /// Effective rope length `len_a + ratio * len_b` stays within `[min_length, max_length]`.
    /// Negative `min_length` or `max_length` auto-measures from the initial poses.
    Pulley {
        /// Fixed world-space pulley sheave on this body's side.
        fixed_point_a: Vec3,
        /// Fixed world-space pulley sheave on the connected body's side.
        fixed_point_b: Vec3,
        /// Mechanical advantage ratio `> 0.0` (`len_a + ratio * len_b`).
        ratio: f32,
        /// Minimum effective rope length (m; `< 0` auto-measures from initial pose).
        min_length: f32,
        /// Maximum effective rope length (m; `< 0` auto-measures from initial pose).
        max_length: f32,
    },
    /// Constrains `connected` to follow a piecewise cubic Hermite spline path in this body's
    /// local space (anchored at `anchor`).
    Path {
        /// Spline control points (at least 2).
        points: Vec<PathControlPoint>,
        /// Whether the last control point connects back to the first.
        looped: bool,
        /// Orientation constraint mode along the path.
        rotation_mode: PathRotationMode,
        /// Motor operating mode along the path tangent.
        motor_mode: PathMotorMode,
        /// Target speed (m/s, `Velocity`) or target path fraction (`Position`).
        motor_target: f32,
        /// Position motor spring frequency (Hz).
        motor_stiffness: f32,
        /// Position motor damping ratio.
        motor_damping: f32,
        /// Maximum motor force along the path tangent (N; `0` = unlimited).
        max_force: f32,
        /// Passive friction force along the path tangent when motor is `Off` (N).
        max_friction: f32,
    },
}

/// Connects this entity's body to `connected`'s body with a joint (spec 15 § 2).
///
/// Anchors are in each body's local space. When the linear constraint force on the joint
/// (angular reactions are not counted) exceeds `break_force` (and it is non-zero), the joint is removed and a
/// [`JointBroken`](crate::events::JointBroken) message is raised (spec 15 § 2 `break_force`).
#[derive(Component, Reflect, Debug, Clone, PartialEq)]
#[reflect(Component, Default)]
pub struct Joint {
    /// What the joint locks/allows.
    pub kind: JointKind,
    /// The other body.
    pub connected: Entity,
    /// Anchor on this entity's body (local space).
    pub anchor: Vec3,
    /// Anchor on the connected body (local space).
    pub connected_anchor: Vec3,
    /// Linear constraint force (N, angular reactions not counted) above which the joint breaks; 0 = unbreakable.
    pub break_force: f32,
}

impl Default for Joint {
    fn default() -> Self {
        Self {
            kind: JointKind::default(),
            connected: Entity::PLACEHOLDER,
            anchor: Vec3::ZERO,
            connected_anchor: Vec3::ZERO,
            break_force: 0.0,
        }
    }
}

/// Next to a [`Joint`]: the joint also breaks when the estimated constraint torque (N·m)
/// exceeds this on a step; 0 or absent = no torque limit. The estimate adds the locked angular
/// axes and the angular limit reactions to the moment of the linear reaction about the joint
/// point (`(center of mass − anchor) × F` on the connected body). A load hanging to the side of
/// the anchor counts even when the angular rows are quiet. `Joint::break_force` (linear) keeps
/// working beside it, and either one breaks the joint. Like `break_force`, a broken joint stays
/// broken until its [`Joint`] changes.
#[derive(Component, Reflect, Debug, Clone, Copy, PartialEq, Default)]
#[reflect(Component, Default)]
pub struct JointBreakTorque(pub f32);

/// Marker next to a [`Joint`]: the two jointed bodies do not collide with each other
/// (ragdoll limbs, chains of overlapping links). Read when the joint is created.
#[derive(Component, Reflect, Debug, Clone, Copy, Default, PartialEq, Eq)]
#[reflect(Component, Default)]
pub struct JointNoContacts;

// ---------------------------------------------------------------------------
// Character body (spec 15 § 2/§ 4)
// ---------------------------------------------------------------------------

/// Ground/contact state of a character, written by the character-controller move.
#[derive(Reflect, Debug, Clone, Copy, PartialEq)]
pub struct CharacterGround {
    /// Whether the character rests on ground this step.
    pub grounded: bool,
    /// World-space normal of the ground surface (up-ish when grounded).
    pub ground_normal: Vec3,
    /// The entity whose collider is the ground (placeholder if none).
    pub ground_entity: Entity,
    /// World-space velocity of the ground body (m/s). Informational: the move's translation
    /// already includes the platform's motion, so do not add `ground_velocity * dt` again.
    pub ground_velocity: Vec3,
    /// Yaw rate of the ground body (platform rotation, rad/s).
    pub ground_angular_velocity: f32,
    /// Whether the character's head touched a ceiling this step.
    pub ceiling_hit: bool,
    /// Whether the character is sliding down a slope too steep to stand on.
    pub sliding: bool,
}

impl Default for CharacterGround {
    fn default() -> Self {
        Self {
            grounded: false,
            ground_normal: Vec3::Y,
            ground_entity: Entity::PLACEHOLDER,
            ground_velocity: Vec3::ZERO,
            ground_angular_velocity: 0.0,
            ceiling_hit: false,
            sliding: false,
        }
    }
}

/// Marks a character entity and configures the kinematic character controller
/// (spec 15 § 4). The movement state machine lives in `regia_framework::Character`;
/// this component carries the physics-side settings and the resulting ground state.
#[derive(Component, Reflect, Debug, Clone, PartialEq)]
#[reflect(Component, Default)]
pub struct CharacterBody {
    /// Skin width: the small gap kept between the capsule and the world (spec 15 § 4 `offset`).
    pub offset: f32,
    /// Minimum free width required to autostep onto a stair (metres).
    pub autostep_min_width: f32,
    /// Whether autostepping may climb dynamic bodies (spec 15 § 4).
    pub autostep_include_dynamic: bool,
    /// Slope angle at which a walkable slope starts sliding (rad; spec 15 § 4).
    pub min_slope_slide_angle: f32,
    /// Whether to slide along walls (spec 15 § 4 `slide`).
    pub slide: bool,
    /// Mass used when pushing dynamic bodies (kg; spec 15 § 4).
    pub mass: f32,
    /// Latest ground state (written by the controller move; read by gameplay).
    pub ground: CharacterGround,
}

impl Default for CharacterBody {
    fn default() -> Self {
        Self {
            offset: 0.02,
            autostep_min_width: 0.15,
            autostep_include_dynamic: false,
            min_slope_slide_angle: std::f32::consts::FRAC_PI_4,
            slide: true,
            mass: 70.0,
            ground: CharacterGround::default(),
        }
    }
}

// ---------------------------------------------------------------------------
// Debris tag (M14, unchanged)
// ---------------------------------------------------------------------------

/// Marks an entity as cosmetic debris — driven by rapier, never feeds back to the sim.
///
/// Debris entities are managed by the [`crate::DebrisSpawner`] budget system: oldest
/// debris is despawned (optionally with a fade) when the budget is exceeded.
#[derive(Component, Reflect, Debug, Clone, Default)]
#[reflect(Component, Default)]
pub struct DebrisTag {
    /// Physics-clock time ([`crate::PhysicsWorld::fixed_elapsed_secs`]) the chunk's lifetime
    /// counts from: the end of the first fixed step that simulates it. `None` until that step or
    /// the `PostUpdate` init-debris-spawn-times system records it.
    pub spawn_time_secs: Option<f64>,
    /// Lifetime in simulated (fixed-step) seconds after which the chunk automatically despawns.
    pub lifetime_secs: f64,
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_kind_default_is_dynamic() {
        assert_eq!(BodyKind::default(), BodyKind::Dynamic);
    }

    #[test]
    fn collider_shape_box() {
        let s = ColliderShape::Box {
            half_extents: Vec3::new(1.0, 2.0, 3.0),
        };
        match &s {
            ColliderShape::Box { half_extents } => {
                assert!((*half_extents - Vec3::new(1.0, 2.0, 3.0)).length() < 1e-6);
            }
            _ => panic!("expected Box"),
        }
    }

    #[test]
    fn sim_grid_heightfield_starts_at_the_origin() {
        let collider = Collider::sim_grid_heightfield(4, 3, vec![0.0; 12], 2.0).expect("valid grid");
        match &collider.shape {
            ColliderShape::HeightField { nx, nz, scale, .. } => {
                assert_eq!((*nx, *nz), (3, 4), "nx counts Z samples, nz counts X samples");
                assert_eq!(*scale, Vec3::new(6.0, 1.0, 4.0));
            }
            _ => panic!("expected HeightField"),
        }
        // The field spans [-0.5, 0.5] * scale around the offset: [0, 6] x [0, 4].
        assert_eq!(collider.offset.translation, Vec3::new(3.0, 0.0, 2.0));
    }

    #[test]
    fn sim_grid_heightfield_rejects_bad_grids() {
        assert!(Collider::sim_grid_heightfield(1, 3, vec![0.0; 3], 1.0).is_none());
        assert!(Collider::sim_grid_heightfield(3, 3, vec![0.0; 8], 1.0).is_none());
        assert!(Collider::sim_grid_heightfield(3, 3, vec![0.0; 9], 0.0).is_none());
        assert!(Collider::sim_grid_heightfield(3, 3, vec![0.0; 9], f32::NAN).is_none());
    }

    #[test]
    fn debris_tag_defaults() {
        let tag = DebrisTag::default();
        assert_eq!(tag.spawn_time_secs, None);
        assert_eq!(tag.lifetime_secs, 0.0);
    }

    #[test]
    fn handle_round_trip() {
        let h = rapier3d::dynamics::RigidBodyHandle::from_raw_parts(42, 7);
        let handle = BodyHandle::from_rapier(h);
        let back = handle.to_handle();
        assert_eq!(back, h, "index and generation survive the round trip");
        assert_eq!(handle.into_raw_parts(), (42, 7));
        assert_eq!(BodyHandle::from_raw_parts(42, 7), handle);
    }

    #[test]
    fn handles_round_trip_through_serde() {
        let b = BodyHandle::from_raw_parts(11, 3);
        let c = ColliderHandle::from_raw_parts(22, 5);
        let j = JointHandle::from_raw_parts(33, 9);
        assert_eq!(
            ron::from_str::<BodyHandle>(&ron::to_string(&b).expect("ser body")).expect("de body"),
            b
        );
        assert_eq!(
            ron::from_str::<ColliderHandle>(&ron::to_string(&c).expect("ser col")).expect("de col"),
            c
        );
        assert_eq!(
            ron::from_str::<JointHandle>(&ron::to_string(&j).expect("ser joint")).expect("de joint"),
            j
        );
    }

    #[test]
    fn from_raw_keeps_the_m14_generation_zero_shape() {
        let handle = BodyHandle::from_raw(42);
        assert_eq!(handle.generation, 0);
        assert_eq!(handle.to_handle().into_raw_parts().0, 42);
    }

    #[test]
    fn rigid_body_helpers() {
        assert_eq!(RigidBody::dynamic().kind, BodyKind::Dynamic);
        assert_eq!(RigidBody::kinematic().kind, BodyKind::Kinematic);
        assert_eq!(RigidBody::static_body().kind, BodyKind::Static);
        assert_eq!(RigidBody::default().gravity_scale, 1.0);
        assert!(RigidBody::default().can_sleep);
    }

    #[test]
    fn locked_axes_convert() {
        let locked = LockedAxes {
            translation_y: true,
            rotation_x: true,
            ..LockedAxes::FREE
        };
        let rapier = locked.to_rapier();
        use rapier3d::dynamics::LockedAxes as L;
        assert!(rapier.contains(L::TRANSLATION_LOCKED_Y));
        assert!(rapier.contains(L::ROTATION_LOCKED_X));
        assert!(!rapier.contains(L::TRANSLATION_LOCKED_X));
        assert!(!rapier.contains(L::ROTATION_LOCKED_Z));
        assert!(LockedAxes::FREE.to_rapier().is_empty());
    }

    #[test]
    fn mass_default_is_auto() {
        assert_eq!(Mass::default(), Mass::Auto);
    }

    #[test]
    fn shape_axis_rotations_move_y_into_place() {
        // Rotating +Y by the axis rotation must land on the target axis.
        for (axis, target) in [
            (ShapeAxis::X, Vec3::X),
            (ShapeAxis::Y, Vec3::Y),
            (ShapeAxis::Z, Vec3::Z),
        ] {
            let rotated = axis.from_y_rotation() * Vec3::Y;
            assert!(
                (rotated - target).length() < 1e-5,
                "{axis:?}: {rotated} != {target}"
            );
        }
    }

    #[test]
    fn shape_axis_rotations_are_bit_constants() {
        // ADR-4753: the X and Z turns must be fixed bit patterns (no platform sin_cos), the
        // same on every target the engine ships. 0x3f3504f3 is sin(pi/4) == cos(pi/4) in f32.
        const S: u32 = 0x3f35_04f3;
        assert_eq!(ShapeAxis::Y.from_y_rotation(), Quat::IDENTITY);
        assert_eq!(
            ShapeAxis::X.from_y_rotation().to_array().map(f32::to_bits),
            [0, 0, 0xbf35_04f3, S]
        );
        assert_eq!(
            ShapeAxis::Z.from_y_rotation().to_array().map(f32::to_bits),
            [S, 0, 0, S]
        );
    }

    #[test]
    fn collider_defaults_are_physical() {
        let c = Collider::default();
        assert!(!c.sensor);
        assert!((c.friction - 0.5).abs() < 1e-6);
        assert_eq!(c.restitution, 0.0);
        assert!((c.density - 1.0).abs() < 1e-6);
        assert_eq!(c.layer, CollisionLayer::default());
        assert_eq!(c.active_events, ActiveEvents::default());
    }

    #[test]
    fn joint_defaults() {
        let j = Joint::default();
        assert_eq!(j.kind, JointKind::Fixed);
        assert_eq!(j.connected, Entity::PLACEHOLDER);
        assert_eq!(j.break_force, 0.0);
    }

    #[test]
    fn character_body_defaults() {
        let cb = CharacterBody::default();
        assert!((cb.offset - 0.02).abs() < 1e-6);
        assert!((cb.mass - 70.0).abs() < 1e-6);
        assert!(!cb.ground.grounded);
    }

    #[test]
    // ADR-16908: unit test explicitly exercises deprecated handle aliases.
    #[allow(deprecated)]
    fn deprecated_body_aliases_match_body_handle() {
        let marker: BodyMarker = BodyMarker::from_raw(7);
        let rigid: RigidBodyHandle = marker;
        let handle: BodyHandle = rigid;
        assert_eq!(handle.raw, 7);
        assert_eq!(handle.generation, 0);
    }
}
