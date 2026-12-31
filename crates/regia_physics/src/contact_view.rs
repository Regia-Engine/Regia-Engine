// SPDX-License-Identifier: MPL-2.0
//! The contact pairs of the last step.
//!
//! The step reads the core world's touching contacts. Points stay local to the collider, or to
//! the touching sub-shape of a compound. [`PhysicsWorld::contact_pairs_with`] borrows those
//! manifolds. [`PhysicsWorld::contact_pair_views`] builds an owned list from the same contacts.

use rapier3d::geometry::ColliderHandle;
use regia_core::math::{Quat, Vec3};

use crate::world::PhysicsWorld;
/// One contact point, in the frames of the two colliders (or their touching sub-shapes).
#[derive(Debug, Clone, Copy)]
pub(crate) struct PointView {
    /// The point on the first collider, local to it or its touching sub-shape.
    pub(crate) local_p1: Vec3,
    /// The point on the second collider, local to it (or to its touching sub-shape).
    pub(crate) local_p2: Vec3,
    /// Signed distance along the normal; negative when penetrating, positive when predicted.
    pub(crate) dist: f32,
    /// The normal impulse the point applied over the last step (N·s).
    pub(crate) impulse: f32,
}
/// The contact points of one manifold.
#[derive(Debug, Clone)]
pub(crate) struct ManifoldView {
    /// World-space unit normal from the first collider towards the second.
    pub(crate) normal: Vec3,
    /// The pose of the first collider's touching sub-shape in the collider frame, for a compound.
    /// Capture uses it to transform local points into world coordinates.
    #[cfg(feature = "capture")]
    pub(crate) subshape1: Option<(Vec3, Quat)>,
    /// The points.
    pub(crate) points: Vec<PointView>,
}
/// One contact pair of colliders.
#[derive(Debug, Clone)]
pub(crate) struct PairView {
    /// The first collider.
    pub(crate) collider1: ColliderHandle,
    /// The second collider, used to identify the contact's other body in capture records.
    #[cfg(feature = "capture")]
    pub(crate) collider2: ColliderHandle,
    /// Whether the solver treated any point of the pair. Capture records read it.
    #[cfg(feature = "capture")]
    pub(crate) active: bool,
    /// The manifolds.
    pub(crate) manifolds: Vec<ManifoldView>,
}

/// One contact pair of the last step with its totals. Core manifolds are stored inline (no heap
/// allocation for up to two manifolds), so a per-step caller stays allocation-free in that case.
pub(crate) struct PairRef<'a> {
    /// The first collider.
    pub(crate) collider1: ColliderHandle,
    /// The second collider.
    pub(crate) collider2: ColliderHandle,
    /// Whether the solver treated any point of the pair.
    pub(crate) active: bool,
    /// The normal impulse the pair applied over the last step, summed over its points (N·s).
    pub(crate) total_impulse: f32,
    /// The pair's normal impulse over the last step as a vector: each manifold's summed point
    /// impulses along its normal, summed over the manifolds (N·s).
    pub(crate) total_impulse_vector: Vec3,
    /// Core manifolds copied inline (zero heap allocation for up to two manifolds), plus the
    /// poses used to put each point into its collider frame.
    core: CorePair,

    _marker: std::marker::PhantomData<&'a ()>,
}

impl<'a> PairRef<'a> {
    pub(crate) fn from_core(
        collider1: ColliderHandle,
        collider2: ColliderHandle,
        total_impulse: f32,
        total_impulse_vector: Vec3,
        core: CorePair,
    ) -> Self {
        Self {
            collider1,
            collider2,
            active: true,
            total_impulse,
            total_impulse_vector,
            core,
            _marker: std::marker::PhantomData,
        }
    }
    /// The other collider of the pair, seen from `one`.
    pub(crate) fn other(&self, one: ColliderHandle) -> ColliderHandle {
        if self.collider1 == one {
            self.collider2
        } else {
            self.collider1
        }
    }
    /// World pose of [`Self::collider1`] without materializing lazy compatibility views.
    pub(crate) fn collider1_pose(&self, _world: &PhysicsWorld) -> Option<(Vec3, Quat)> {
        Some(self.core.pose1)
    }
    /// Every contact point of the pair, manifold after manifold.
    pub(crate) fn points(&self) -> impl Iterator<Item = PointView> + '_ {
        self.core.points()
    }
    /// The pair's manifolds, read in place.
    pub(crate) fn manifolds(&self) -> impl Iterator<Item = ManifoldRef<'_>> + '_ {
        self.core.manifold_refs()
    }
}
/// Inline storage for a contact's core manifolds (zero heap allocations for up to two manifolds,
/// with overflow to a heap vector for multi-triangle mesh contacts).
#[derive(Clone)]
pub(crate) struct CoreManifolds {
    inline: [regia_phys_core::contact::Manifold; 2],
    len: usize,
    overflow: Vec<regia_phys_core::contact::Manifold>,
}

impl CoreManifolds {
    /// Copies a slice of manifolds without heap allocation when `slice.len() <= 2`.
    pub(crate) fn from_slice(slice: &[regia_phys_core::contact::Manifold]) -> Self {
        match slice {
            [] => Self {
                inline: [regia_phys_core::contact::Manifold::default(); 2],
                len: 0,
                overflow: Vec::new(),
            },
            [a] => Self {
                inline: [*a, regia_phys_core::contact::Manifold::default()],
                len: 1,
                overflow: Vec::new(),
            },
            [a, b] => Self {
                inline: [*a, *b],
                len: 2,
                overflow: Vec::new(),
            },
            many => Self {
                inline: [regia_phys_core::contact::Manifold::default(); 2],
                len: 0,
                overflow: many.to_vec(),
            },
        }
    }
    /// The stored manifolds as a slice.
    pub(crate) fn as_slice(&self) -> &[regia_phys_core::contact::Manifold] {
        if self.overflow.is_empty() {
            &self.inline[..self.len]
        } else {
            self.overflow.as_slice()
        }
    }
}
/// A phys_v2 contact copied out of the core, with its collider poses.
#[derive(Clone)]
pub(crate) struct CorePair {
    /// Manifolds in the contact's own shape order.
    pub(crate) manifolds: CoreManifolds,
    /// `-1` when shape A sits on the second collider, so the normal is turned to point from
    /// the first collider toward the second.
    pub(crate) sign: f32,
    /// Center of mass of the body that carries shape A, world space.
    pub(crate) center_a: regia_phys_core::Vec3,
    /// World pose of the first collider.
    pub(crate) pose1: (Vec3, Quat),
    /// World pose of the second collider.
    pub(crate) pose2: (Vec3, Quat),
}

impl CorePair {
    fn points(&self) -> impl Iterator<Item = PointView> + '_ {
        let sign = self.sign;
        let center_a = self.center_a;
        let pose1 = self.pose1;
        let pose2 = self.pose2;
        self.manifolds.as_slice().iter().flat_map(move |manifold| {
            let n = manifold.normal.scale(sign);
            manifold.points().iter().filter_map(move |point| {
                let mid = center_a + point.anchor_a;
                let half = n.scale(0.5 * point.separation);
                let local_p1 = local_on(pose1, mid - half)?;
                let local_p2 = local_on(pose2, mid + half)?;
                Some(PointView {
                    local_p1,
                    local_p2,
                    dist: point.separation,
                    impulse: point.total_normal_impulse,
                })
            })
        })
    }
    /// Impulse totals over the points [`Self::points`] yields: the scalar sum, and that sum per
    /// manifold added along the manifold normal (already turned by `sign`).
    pub(crate) fn totals(&self) -> (f32, Vec3) {
        let mut total = 0.0f32;
        let mut vector = Vec3::ZERO;
        for manifold in self.manifolds.as_slice() {
            let n = manifold.normal.scale(self.sign);
            let mut manifold_impulse = 0.0f32;
            for point in manifold.points() {
                let mid = self.center_a + point.anchor_a;
                let half = n.scale(0.5 * point.separation);
                if local_on(self.pose1, mid - half).is_none() || local_on(self.pose2, mid + half).is_none() {
                    continue;
                }
                total += point.total_normal_impulse;
                manifold_impulse += point.total_normal_impulse;
            }
            vector += glam_vec(n) * manifold_impulse;
        }
        (total, vector)
    }

    fn manifold_refs(&self) -> impl Iterator<Item = ManifoldRef<'_>> + '_ {
        let sign = self.sign;
        let center_a = self.center_a;
        let pose1 = self.pose1;
        let pose2 = self.pose2;
        self.manifolds.as_slice().iter().map(move |manifold| {
            let n = manifold.normal.scale(sign);
            ManifoldRef {
                normal: glam_vec(n),
                subshape1: None,
                manifold,
                sign,
                center_a,
                pose1,
                pose2,
            }
        })
    }
}

fn glam_vec(v: regia_phys_core::Vec3) -> Vec3 {
    Vec3::new(v.x, v.y, v.z)
}
/// The point `world` in the collider frame of `pose`, or `None` when it is not finite.
fn local_on(pose: (Vec3, Quat), world: regia_phys_core::Vec3) -> Option<Vec3> {
    let (t, r) = pose;
    let local = regia_core::math::det::quat_rotate(r.inverse(), glam_vec(world) - t);
    local.is_finite().then_some(local)
}
/// One manifold of a [`PairRef`], read in place.
pub(crate) struct ManifoldRef<'a> {
    /// World-space unit normal from the first collider towards the second.
    pub(crate) normal: Vec3,
    /// The pose of the first collider's touching sub-shape in the collider frame, for a compound.
    pub(crate) subshape1: Option<(Vec3, Quat)>,

    manifold: &'a regia_phys_core::contact::Manifold,

    sign: f32,

    center_a: regia_phys_core::Vec3,

    pose1: (Vec3, Quat),

    pose2: (Vec3, Quat),
}

impl ManifoldRef<'_> {
    /// The manifold's points.
    pub(crate) fn points(&self) -> impl Iterator<Item = PointView> + '_ {
        {
            let sign = self.sign;
            let center_a = self.center_a;
            let pose1 = self.pose1;
            let pose2 = self.pose2;
            let n = self.manifold.normal.scale(sign);
            self.manifold.points().iter().filter_map(move |point| {
                let mid = center_a + point.anchor_a;
                let half = n.scale(0.5 * point.separation);
                Some(PointView {
                    local_p1: local_on(pose1, mid - half)?,
                    local_p2: local_on(pose2, mid + half)?,
                    dist: point.separation,
                    impulse: point.total_normal_impulse,
                })
            })
        }
    }
}

impl PhysicsWorld {
    /// The contact pairs of the last step that involve `collider`, borrowed where the backend
    /// allows (see [`PairRef`]).
    pub(crate) fn contact_pairs_with(&self, collider: ColliderHandle) -> impl Iterator<Item = PairRef<'_>> {
        crate::backend::phys_v2::borrowed_contacts(self, Some(collider))
    }
    /// The contact pair of colliders `a` and `b` after the last step, in either order, borrowed
    /// where the backend allows (see [`PairRef`]).
    pub(crate) fn contact_pair(&self, a: ColliderHandle, b: ColliderHandle) -> Option<PairRef<'_>> {
        crate::backend::phys_v2::borrowed_contacts(self, Some(a)).find(|pair| pair.other(a) == b)
    }
    /// Every contact pair of the last step, borrowed where the backend allows (see [`PairRef`]).
    pub(crate) fn all_contact_pair_refs(&self) -> impl Iterator<Item = PairRef<'_>> {
        crate::backend::phys_v2::borrowed_contacts(self, None)
    }
    /// Every contact pair of the last step, in the backend's order.
    pub(crate) fn contact_pair_views(&self) -> Vec<PairView> {
        crate::backend::phys_v2::contact_pairs(self, None)
    }
}
