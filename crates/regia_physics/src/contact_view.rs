// SPDX-License-Identifier: MPL-2.0
//! The contact pairs of the last step, read from whichever backend stepped the world.
//!
//! The default build reads rapier's narrow phase, keeping its values as they are (points local to
//! the collider, or to the touching sub-shape of a compound, with rapier's per-point impulses), so
//! callers compute exactly what they computed on the narrow phase directly. The `phys_v2` build
//! never runs rapier's narrow phase and answers from the core world's touching contacts.
//! [`PhysicsWorld::contact_pairs_with`] borrows those manifolds. [`PhysicsWorld::contact_pair_views`]
//! still builds an owned list from the same contacts.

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
    #[cfg(all(feature = "phys_v2", not(feature = "rapier"), feature = "capture"))]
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
    #[cfg(all(feature = "phys_v2", not(feature = "rapier"), feature = "capture"))]
    pub(crate) collider2: ColliderHandle,
    /// Whether the solver treated any point of the pair. Capture records read it.
    #[cfg(all(feature = "phys_v2", not(feature = "rapier"), feature = "capture"))]
    pub(crate) active: bool,
    /// The manifolds.
    pub(crate) manifolds: Vec<ManifoldView>,
}

impl PairView {
    #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
    fn from_rapier(pair: &rapier3d::geometry::ContactPair) -> Self {
        use crate::convert::from_rapier_vec3;
        Self {
            collider1: pair.collider1,
            manifolds: pair
                .manifolds()
                .iter()
                .map(|m| ManifoldView {
                    normal: from_rapier_vec3(m.data.normal),
                    points: m
                        .points
                        .iter()
                        .map(|p| PointView {
                            local_p1: from_rapier_vec3(p.local_p1),
                            local_p2: from_rapier_vec3(p.local_p2),
                            dist: p.dist,
                            impulse: p.data.impulse,
                        })
                        .collect(),
                })
                .collect(),
        }
    }
}

/// One contact pair of the last step with its totals, its points read in place where the backend
/// allows: the default build borrows rapier's pair and copies nothing, so a per-step caller stays
/// allocation-free.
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
    #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
    pair: &'a rapier3d::geometry::ContactPair,
    /// Core manifolds copied inline (zero heap allocation for up to two manifolds), plus the
    /// poses used to put each point into its collider frame.
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    core: CorePair,
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    _marker: std::marker::PhantomData<&'a ()>,
}

impl<'a> PairRef<'a> {
    #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
    fn from_rapier(pair: &'a rapier3d::geometry::ContactPair) -> Self {
        use crate::convert::from_rapier_vec3;
        Self {
            collider1: pair.collider1,
            collider2: pair.collider2,
            active: pair.has_any_active_contact(),
            total_impulse: pair.total_impulse_magnitude(),
            total_impulse_vector: from_rapier_vec3(pair.total_impulse()),
            pair,
        }
    }

    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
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

    /// World pose of [`Self::collider1`] without materializing lazy compatibility views under
    /// `phys_v2`.
    pub(crate) fn collider1_pose(&self, world: &PhysicsWorld) -> Option<(Vec3, Quat)> {
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            let _ = world;
            Some(self.core.pose1)
        }
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            use crate::convert::from_rapier_pose;
            let first = world.colliders.get(self.collider1)?;
            Some(from_rapier_pose(first.position()))
        }
    }

    /// Every contact point of the pair, manifold after manifold.
    pub(crate) fn points(&self) -> impl Iterator<Item = PointView> + '_ {
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            self.pair
                .manifolds()
                .iter()
                .flat_map(|m| m.points.iter().map(rapier_point))
        }
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            self.core.points()
        }
    }

    /// The pair's manifolds, read in place.
    pub(crate) fn manifolds(&self) -> impl Iterator<Item = ManifoldRef<'_>> + '_ {
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            use crate::convert::{from_rapier_pose, from_rapier_vec3};
            self.pair.manifolds().iter().map(|manifold| ManifoldRef {
                normal: from_rapier_vec3(manifold.data.normal),
                subshape1: manifold.subshape_pos1().map(from_rapier_pose),
                manifold,
            })
        }
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            self.core.manifold_refs()
        }
    }
}

/// Inline storage for a contact's core manifolds (zero heap allocations for up to two manifolds,
/// with overflow to a heap vector for multi-triangle mesh contacts).
#[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
#[derive(Clone)]
pub(crate) struct CoreManifolds {
    inline: [regia_phys_core::contact::Manifold; 2],
    len: usize,
    overflow: Vec<regia_phys_core::contact::Manifold>,
}

#[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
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
#[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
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

#[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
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

#[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
fn glam_vec(v: regia_phys_core::Vec3) -> Vec3 {
    Vec3::new(v.x, v.y, v.z)
}

/// The point `world` in the collider frame of `pose`, or `None` when it is not finite.
#[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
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
    #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
    manifold: &'a rapier3d::geometry::ContactManifold,
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    manifold: &'a regia_phys_core::contact::Manifold,
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    sign: f32,
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    center_a: regia_phys_core::Vec3,
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    pose1: (Vec3, Quat),
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    pose2: (Vec3, Quat),
}

impl ManifoldRef<'_> {
    /// The manifold's points.
    pub(crate) fn points(&self) -> impl Iterator<Item = PointView> + '_ {
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            self.manifold.points.iter().map(rapier_point)
        }
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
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

/// A rapier manifold point in the view's units.
#[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
fn rapier_point(p: &rapier3d::geometry::Contact) -> PointView {
    use crate::convert::from_rapier_vec3;
    PointView {
        local_p1: from_rapier_vec3(p.local_p1),
        local_p2: from_rapier_vec3(p.local_p2),
        dist: p.dist,
        impulse: p.data.impulse,
    }
}

impl PhysicsWorld {
    /// The contact pairs of the last step that involve `collider`, borrowed where the backend
    /// allows (see [`PairRef`]).
    pub(crate) fn contact_pairs_with(&self, collider: ColliderHandle) -> impl Iterator<Item = PairRef<'_>> {
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            crate::backend::phys_v2::borrowed_contacts(self, Some(collider))
        }
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            self.narrow_phase
                .contact_pairs_with(collider)
                .map(PairRef::from_rapier)
        }
    }

    /// The contact pair of colliders `a` and `b` after the last step, in either order, borrowed
    /// where the backend allows (see [`PairRef`]).
    pub(crate) fn contact_pair(&self, a: ColliderHandle, b: ColliderHandle) -> Option<PairRef<'_>> {
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            crate::backend::phys_v2::borrowed_contacts(self, Some(a)).find(|pair| pair.other(a) == b)
        }
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            self.narrow_phase.contact_pair(a, b).map(PairRef::from_rapier)
        }
    }

    /// Every contact pair of the last step, in the backend's order.
    pub(crate) fn contact_pair_views(&self) -> Vec<PairView> {
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            crate::backend::phys_v2::contact_pairs(self, None)
        }
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            self.narrow_phase
                .contact_pairs()
                .map(PairView::from_rapier)
                .collect()
        }
    }
}
