// SPDX-License-Identifier: MPL-2.0
//! What a swept mover sees: the [`MoverWorld`] contract, the tree-broadphase adapter
//! [`TreeMoverWorld`] over the mover queries of [`crate::query::world`], and [`ConvexSet`], a
//! convex-piece world (boxes, triangles, hulls, spheres, capsules) answered with GJK distance and
//! shape casts.
//!
//! A mover is a controller, not a solver body. Each piece the world holds has a [`MoverRole`]:
//! static geometry and [`MoverRole::Obstacle`] bodies are swept against at the pose and velocity
//! they had at the start of the tick; [`MoverRole::Push`] bodies (crates, debris the game shoves
//! through its own pipeline) and [`MoverRole::Ignore`] pieces are neither swept against nor reported
//! as planes.
//!
//! **Order.** [`MoverWorld::collide`] reports contacts in the unified-query order
//! ([`crate::query::unified::QueryHit::cmp_order`] at fraction `0`): static pieces before bodies,
//! then stable id ascending, then feature id ascending. The plane solver visits planes in that
//! order, so a tree layout never changes the result, and neither does the proxy-id choice between
//! owners. An owner made of several pieces numbers features per piece, so its planes tie on
//! feature id across pieces and keep ascending proxy-id order: re-adding one owner's pieces in
//! another order can change its plane order.

use core::cmp::Ordering;

use crate::constants::{LINEAR_SLOP, MAX_SHAPE_CAST_POINTS};
use crate::float::det_max;
use crate::linalg::{Aabb, Transform, Vec3};
use crate::narrow::distance::{
    DistanceInput, ShapeCastPairInput, ShapeProxy, SimplexCache, shape_cast, shape_distance,
};
use crate::pairs::{BroadPhasePairs, PairFilter, ProxyError, ProxyKind};
use crate::query::unified::HitSource;
use crate::query::world::{
    Capsule, MoverPlane, QueryFilter, QueryShape, ShapeCastInput, ShapeHit, ShapeLookup, cast_mover_shape,
    collide_mover_shape,
};

/// How a swept mover treats a piece of the world.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum MoverRole {
    /// Blocks the mover: swept against at its start-of-tick pose, reported as planes.
    #[default]
    Obstacle,
    /// Shoved by the game's own pipeline; the mover passes into it and reports nothing.
    Push,
    /// Invisible to the mover.
    Ignore,
}

/// Who a piece belongs to, for ordering and the mover rule.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MoverBody {
    /// Static geometry or a body.
    pub source: HitSource,
    /// Stable id (the unified-query `stable_id`).
    pub stable_id: u64,
    /// How the mover treats it.
    pub role: MoverRole,
    /// Its velocity at the start of the tick, metres per second (zero for static geometry). The
    /// mover keeps this velocity along the plane normal when it clips against the piece.
    pub velocity: Vec3,
}

impl MoverBody {
    /// Static geometry with `stable_id`.
    pub fn fixed(stable_id: u64) -> Self {
        Self {
            source: HitSource::Static,
            stable_id,
            role: MoverRole::Obstacle,
            velocity: Vec3::ZERO,
        }
    }

    /// A body with `stable_id`, `role` and start-of-tick `velocity`.
    pub fn body(stable_id: u64, role: MoverRole, velocity: Vec3) -> Self {
        Self {
            source: HitSource::Body,
            stable_id,
            role,
            velocity,
        }
    }
}

/// One plane the mover touches, with its owner.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MoverContact {
    /// The plane (normal toward the mover, through the piece's surface).
    pub plane: MoverPlane,
    /// The owner.
    pub body: MoverBody,
    /// Plane index within the owner, ascending.
    pub feature_id: u32,
}

impl MoverContact {
    /// The unified-query order at fraction `0`: source, stable id, feature id.
    pub fn cmp_order(&self, other: &Self) -> Ordering {
        self.body
            .source
            .cmp(&other.body.source)
            .then(self.body.stable_id.cmp(&other.body.stable_id))
            .then(self.feature_id.cmp(&other.feature_id))
    }
}

/// The world a swept mover moves through.
pub trait MoverWorld {
    /// Append the planes of every blocking piece within reach of `mover` (world-space points and
    /// radius), sorted by [`MoverContact::cmp_order`]. "Within reach" must include every piece
    /// closer than [`LINEAR_SLOP`] to touching: [`MoverWorld::cast`] skips pieces it touches at
    /// fraction `0`, so only a plane keeps the mover out of them.
    fn collide(&self, mover: &QueryShape<'_>, out: &mut Vec<MoverContact>);
    /// How far `mover` can travel along `translation` before it hits a blocking piece, as a fraction
    /// in `[0, 1]`. Pieces it already overlaps are ignored (their planes come from
    /// [`MoverWorld::collide`]).
    fn cast(&self, mover: &QueryShape<'_>, translation: Vec3) -> f32;
}

/// No geometry: nothing blocks.
#[derive(Clone, Copy, Debug, Default)]
pub struct EmptyMoverWorld;

impl MoverWorld for EmptyMoverWorld {
    fn collide(&self, _mover: &QueryShape<'_>, _out: &mut Vec<MoverContact>) {}

    fn cast(&self, _mover: &QueryShape<'_>, _translation: Vec3) -> f32 {
        1.0
    }
}

/// A [`ShapeLookup`] that also names each proxy's owner.
pub trait MoverLookup: ShapeLookup {
    /// The owner of proxy `id`, or `None` for an unknown id.
    fn mover_body(&self, id: u32) -> Option<MoverBody>;
}

/// A [`MoverWorld`] over a tree broadphase: candidates from [`BroadPhasePairs`], planes from
/// [`collide_mover_shape`] and casts from [`cast_mover_shape`], each proxy's role from
/// [`MoverLookup::mover_body`].
#[derive(Clone, Copy, Debug)]
pub struct TreeMoverWorld<'a, S: MoverLookup + ?Sized> {
    /// The trees.
    pub broadphase: &'a BroadPhasePairs,
    /// The shapes behind the proxies.
    pub shapes: &'a S,
    /// Which proxies the mover sees.
    pub filter: QueryFilter,
}

impl<S: MoverLookup + ?Sized> TreeMoverWorld<'_, S> {
    fn blocks(&self, id: u32) -> Option<MoverBody> {
        self.shapes
            .mover_body(id)
            .filter(|b| b.role == MoverRole::Obstacle)
    }
}

/// Forwards to the borrowed lookup so `cast_mover_shape` can take `&S` for an unsized `S`.
struct ByRef<'a, S: ?Sized>(&'a S);

impl<S: ShapeLookup + ?Sized> ShapeLookup for ByRef<'_, S> {
    fn ray_cast(&self, id: u32, origin: Vec3, translation: Vec3, max_fraction: f32) -> Option<ShapeHit> {
        self.0.ray_cast(id, origin, translation, max_fraction)
    }
    fn shape_cast(&self, id: u32, input: &ShapeCastInput<'_>) -> Option<ShapeHit> {
        self.0.shape_cast(id, input)
    }
    fn overlap(&self, id: u32, shape: &QueryShape<'_>) -> bool {
        self.0.overlap(id, shape)
    }
    fn closest_point(&self, id: u32, point: Vec3) -> Option<(Vec3, f32)> {
        self.0.closest_point(id, point)
    }
    fn collide_mover(&self, id: u32, mover: &Capsule, out: &mut Vec<MoverPlane>) {
        self.0.collide_mover(id, mover, out);
    }
    fn collide_mover_shape(&self, id: u32, mover: &QueryShape<'_>, out: &mut Vec<MoverPlane>) {
        self.0.collide_mover_shape(id, mover, out);
    }
}

impl<S: MoverLookup + ?Sized> MoverWorld for TreeMoverWorld<'_, S> {
    fn collide(&self, mover: &QueryShape<'_>, out: &mut Vec<MoverContact>) {
        let mut hits = Vec::new();
        collide_mover_shape(
            self.broadphase,
            &ByRef(self.shapes),
            mover,
            self.filter,
            &mut hits,
        );
        let start = out.len();
        let mut feature = 0u32;
        let mut last = None;
        for hit in hits {
            let Some(body) = self.blocks(hit.id) else { continue };
            feature = if last == Some(hit.id) { feature + 1 } else { 0 };
            last = Some(hit.id);
            out.push(MoverContact {
                plane: hit.plane,
                body,
                feature_id: feature,
            });
        }
        // A stable sort keeps each owner's planes in the order its lookup wrote them.
        out[start..].sort_by(MoverContact::cmp_order);
    }

    fn cast(&self, mover: &QueryShape<'_>, translation: Vec3) -> f32 {
        cast_mover_shape(
            self.broadphase,
            &ByRef(self.shapes),
            mover,
            translation,
            self.filter,
            |id| self.blocks(id).is_some(),
        )
    }
}

/// One convex piece of a [`ConvexSet`]: the hull of `points` rounded by `radius`.
#[derive(Clone, Debug, PartialEq)]
pub struct ConvexPiece {
    /// Hull points, world space, at most [`MAX_SHAPE_CAST_POINTS`].
    pub points: Vec<Vec3>,
    /// Rounding radius.
    pub radius: f32,
    /// Owner and mover role.
    pub body: MoverBody,
}

impl ConvexPiece {
    /// An axis-aligned box from `center` and half extents.
    pub fn cuboid(center: Vec3, half: Vec3, body: MoverBody) -> Self {
        let mut points = Vec::with_capacity(8);
        for i in 0..8u32 {
            let sx = if i & 1 == 0 { -half.x } else { half.x };
            let sy = if i & 2 == 0 { -half.y } else { half.y };
            let sz = if i & 4 == 0 { -half.z } else { half.z };
            points.push(center + Vec3::new(sx, sy, sz));
        }
        Self {
            points,
            radius: 0.0,
            body,
        }
    }

    /// A triangle.
    pub fn triangle(a: Vec3, b: Vec3, c: Vec3, body: MoverBody) -> Self {
        Self {
            points: vec![a, b, c],
            radius: 0.0,
            body,
        }
    }

    fn aabb(&self) -> Option<Aabb> {
        QueryShape {
            points: &self.points,
            radius: self.radius,
        }
        .aabb()
    }

    fn proxy(&self) -> ShapeProxy<'_> {
        ShapeProxy {
            points: &self.points,
            radius: self.radius,
        }
    }

    /// `max over points of (n . p) + radius`: the piece's support plane offset along `n`.
    fn support_offset(&self, n: Vec3) -> f32 {
        let mut best = f32::MIN;
        for p in &self.points {
            let d = n.dot(*p);
            if d > best {
                best = d;
            }
        }
        best + self.radius
    }

    fn centroid(&self) -> Vec3 {
        centroid(&self.points)
    }
}

fn centroid(points: &[Vec3]) -> Vec3 {
    let mut sum = Vec3::ZERO;
    for p in points {
        sum += *p;
    }
    if points.is_empty() {
        return sum;
    }
    (1.0 / points.len() as f32) * sum
}

/// Why a [`ConvexSet`] refused a piece.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConvexSetError {
    /// No points, more than [`MAX_SHAPE_CAST_POINTS`], or a non-finite coordinate or radius.
    BadPiece,
    /// The broadphase refused the proxy.
    Proxy(ProxyError),
}

impl core::fmt::Display for ConvexSetError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::BadPiece => f.write_str("convex piece has no points, too many, or a non-finite value"),
            Self::Proxy(e) => write!(f, "broadphase refused the piece: {e:?}"),
        }
    }
}

impl std::error::Error for ConvexSetError {}

/// A world of convex pieces in a tree broadphase. Proxy id `i` is the `i`-th piece added. Planes come
/// from GJK closest points (the support plane of the piece along the separating direction), casts
/// from the GJK shape cast; both are exact for every convex mover, sphere to rounded hull.
#[derive(Debug, Default)]
pub struct ConvexSet {
    pieces: Vec<ConvexPiece>,
    /// Each piece's bounding box (radius included, no margin), by proxy id.
    bounds: Vec<Aabb>,
    broadphase: BroadPhasePairs,
    /// How far beyond touching a piece still reports a plane, metres. A plane seen slightly early
    /// keeps the solver from casting into it and stopping short.
    pub contact_margin: f32,
}

impl ConvexSet {
    /// An empty set with a contact margin of `4 * LINEAR_SLOP`.
    pub fn new() -> Self {
        Self {
            pieces: Vec::new(),
            bounds: Vec::new(),
            broadphase: BroadPhasePairs::new(),
            contact_margin: 4.0 * LINEAR_SLOP,
        }
    }

    /// Add a piece; its proxy id is returned. Static owners go in the static tree, bodies in the
    /// kinematic tree. The proxy box is the piece's box grown by [`ConvexSet::contact_margin`], so set
    /// the margin before adding pieces.
    pub fn add(&mut self, piece: ConvexPiece) -> Result<u32, ConvexSetError> {
        let finite = piece.radius.is_finite()
            && piece.radius >= 0.0
            && piece
                .points
                .iter()
                .all(|p| p.x.is_finite() && p.y.is_finite() && p.z.is_finite());
        if piece.points.is_empty() || piece.points.len() > MAX_SHAPE_CAST_POINTS || !finite {
            return Err(ConvexSetError::BadPiece);
        }
        // The proxy box grows by the contact margin so a mover within the margin is a candidate.
        let bounds = piece.aabb().ok_or(ConvexSetError::BadPiece)?;
        let aabb = bounds.inflate(self.contact_margin);
        let id = u32::try_from(self.pieces.len()).map_err(|_| ConvexSetError::BadPiece)?;
        let kind = match piece.body.source {
            HitSource::Static => ProxyKind::Static,
            HitSource::Body => ProxyKind::Kinematic,
        };
        self.broadphase
            .create_proxy(id, aabb, kind, PairFilter::DEFAULT, id)
            .map_err(ConvexSetError::Proxy)?;
        self.pieces.push(piece);
        self.bounds.push(bounds);
        Ok(id)
    }

    /// The pieces, by proxy id.
    pub fn pieces(&self) -> &[ConvexPiece] {
        &self.pieces
    }

    /// The broadphase.
    pub fn broadphase(&self) -> &BroadPhasePairs {
        &self.broadphase
    }

    /// The set as a [`MoverWorld`], seeing every proxy.
    pub fn mover_world(&self) -> TreeMoverWorld<'_, Self> {
        TreeMoverWorld {
            broadphase: &self.broadphase,
            shapes: self,
            filter: QueryFilter::DEFAULT,
        }
    }

    fn get(&self, id: u32) -> Option<&ConvexPiece> {
        self.pieces.get(id as usize)
    }

    /// The plane `piece` pushes `mover` along, when the mover is within `margin` of it.
    fn plane(piece: &ConvexPiece, mover: &QueryShape<'_>, margin: f32) -> Option<MoverPlane> {
        let input = DistanceInput {
            proxy_a: piece.proxy(),
            proxy_b: ShapeProxy {
                points: mover.points,
                radius: mover.radius,
            },
            transform: Transform::IDENTITY,
            use_radii: false,
        };
        let mut cache = SimplexCache::default();
        let out = shape_distance(&input, &mut cache, None);
        let reach = piece.radius + mover.radius + margin;
        if out.distance >= reach {
            return None;
        }
        let normal = if out.distance > 0.0 && out.normal != Vec3::ZERO {
            out.normal
        } else {
            Self::exit_normal(piece, mover)
        };
        Some(MoverPlane {
            normal,
            offset: piece.support_offset(normal),
            point: out.point_a,
        })
    }

    /// The shortest way out when the cores overlap: of `+Y, -Y, +X, -X, +Z, -Z`, both sides of a
    /// triangle's face normal and the centroid-to-centroid direction (in that order), the direction
    /// with the largest separation. Exact for an axis-aligned box or a triangle; a fair push-out for
    /// other hulls. Ties keep the earlier candidate.
    fn exit_normal(piece: &ConvexPiece, mover: &QueryShape<'_>) -> Vec3 {
        let mut candidates = [Vec3::ZERO; 9];
        candidates[..6].copy_from_slice(&[Vec3::Y, -Vec3::Y, Vec3::X, -Vec3::X, Vec3::Z, -Vec3::Z]);
        if let [a, b, c] = piece.points[..] {
            let face = (b - a).cross(c - a).normalize();
            candidates[6] = face;
            candidates[7] = -face;
        }
        candidates[8] = (centroid(mover.points) - piece.centroid()).normalize();
        let mut best = Vec3::Y;
        let mut best_sep = f32::MIN;
        for n in candidates {
            if n == Vec3::ZERO {
                continue;
            }
            let plane = MoverPlane {
                normal: n,
                offset: piece.support_offset(n),
                point: Vec3::ZERO,
            };
            let sep = mover_separation(mover, &plane);
            if sep > best_sep {
                best_sep = sep;
                best = n;
            }
        }
        best
    }

    /// The distance between the mover's rounded surface and `id`'s, negative when they overlap
    /// (the overlap depth along the GJK normal, or along the support plane when the cores overlap).
    pub fn separation(&self, id: u32, mover: &QueryShape<'_>) -> Option<f32> {
        let piece = self.get(id)?;
        let input = DistanceInput {
            proxy_a: piece.proxy(),
            proxy_b: ShapeProxy {
                points: mover.points,
                radius: mover.radius,
            },
            transform: Transform::IDENTITY,
            use_radii: false,
        };
        let mut cache = SimplexCache::default();
        let out = shape_distance(&input, &mut cache, None);
        if out.distance > 0.0 && out.normal != Vec3::ZERO {
            return Some(out.distance - piece.radius - mover.radius);
        }
        let plane = Self::plane(piece, mover, f32::MAX)?;
        Some(mover_separation(mover, &plane))
    }
}

/// The mover's signed distance from `plane`: `min over points of (n . p) - radius - offset`.
pub fn mover_separation(mover: &QueryShape<'_>, plane: &MoverPlane) -> f32 {
    let mut low = f32::MAX;
    for p in mover.points {
        let d = plane.normal.dot(*p);
        if d < low {
            low = d;
        }
    }
    low - mover.radius - plane.offset
}

impl ShapeLookup for ConvexSet {
    fn ray_cast(&self, id: u32, origin: Vec3, translation: Vec3, max_fraction: f32) -> Option<ShapeHit> {
        let point = [origin];
        self.shape_cast(
            id,
            &ShapeCastInput {
                shape: QueryShape {
                    points: &point,
                    radius: 0.0,
                },
                translation,
                max_fraction,
                can_encroach: false,
            },
        )
    }

    fn shape_cast(&self, id: u32, input: &ShapeCastInput<'_>) -> Option<ShapeHit> {
        let piece = self.get(id)?;
        if input.shape.points.is_empty() || input.shape.points.len() > MAX_SHAPE_CAST_POINTS {
            return None;
        }
        let out = shape_cast(&ShapeCastPairInput {
            proxy_a: piece.proxy(),
            proxy_b: ShapeProxy {
                points: input.shape.points,
                radius: input.shape.radius,
            },
            transform: Transform::IDENTITY,
            translation_b: input.translation,
            max_fraction: input.max_fraction,
            can_encroach: input.can_encroach,
        });
        out.hit.then_some(ShapeHit {
            fraction: out.fraction,
            point: out.point,
            normal: out.normal,
        })
    }

    fn overlap(&self, id: u32, shape: &QueryShape<'_>) -> bool {
        self.separation(id, shape).is_some_and(|s| s < 0.0)
    }

    fn closest_point(&self, id: u32, point: Vec3) -> Option<(Vec3, f32)> {
        let piece = self.get(id)?;
        let q = [point];
        let input = DistanceInput {
            proxy_a: piece.proxy(),
            proxy_b: ShapeProxy::new(&q, 0.0),
            transform: Transform::IDENTITY,
            use_radii: true,
        };
        let mut cache = SimplexCache::default();
        let out = shape_distance(&input, &mut cache, None);
        Some((out.point_a, out.distance))
    }

    fn collide_mover(&self, id: u32, mover: &Capsule, out: &mut Vec<MoverPlane>) {
        let centers = [mover.center1, mover.center2];
        self.collide_mover_shape(
            id,
            &QueryShape {
                points: &centers,
                radius: mover.radius,
            },
            out,
        );
    }

    fn collide_mover_shape(&self, id: u32, mover: &QueryShape<'_>, out: &mut Vec<MoverPlane>) {
        if mover.points.is_empty() || mover.points.len() > MAX_SHAPE_CAST_POINTS {
            return;
        }
        if let Some(plane) = self
            .get(id)
            .and_then(|piece| Self::plane(piece, mover, self.contact_margin))
        {
            out.push(plane);
        }
    }
}

impl MoverLookup for ConvexSet {
    fn mover_body(&self, id: u32) -> Option<MoverBody> {
        self.get(id).map(|p| p.body)
    }
}

impl ConvexSet {
    /// The set as a [`ScanMoverWorld`]: every piece tested in turn, nothing allocated.
    pub fn scan_world(&self) -> ScanMoverWorld<'_> {
        ScanMoverWorld { set: self }
    }
}

/// A [`MoverWorld`] over a [`ConvexSet`] that tests every piece in turn instead of walking the
/// broadphase tree. It gives the same planes, in the same order, and the same cast fractions as
/// [`ConvexSet::mover_world`], and allocates nothing: [`MoverWorld::collide`] only appends to the
/// caller's buffer and orders its own entries with an in-place insertion sort. A piece whose box,
/// grown by the contact margin plus [`LINEAR_SLOP`], misses the mover's box (its swept box for a
/// cast) is skipped before any distance test, as the tree world's broadphase skips it. Its cost
/// grows with the piece count, so it suits small sets (a room, a test scene, a character's
/// neighborhood gathered by the game) and a step that must not allocate.
#[derive(Clone, Copy, Debug)]
pub struct ScanMoverWorld<'a> {
    set: &'a ConvexSet,
}

impl ScanMoverWorld<'_> {
    /// How far a piece's box grows before the overlap test: the contact margin (planes are reported
    /// that far out) plus [`LINEAR_SLOP`] (a cast stops that short of touching), so the box test
    /// never drops a piece the distance or cast test would keep.
    fn grow(&self) -> f32 {
        det_max(self.set.contact_margin, 0.0) + LINEAR_SLOP
    }
}

impl MoverWorld for ScanMoverWorld<'_> {
    fn collide(&self, mover: &QueryShape<'_>, out: &mut Vec<MoverContact>) {
        if mover.points.is_empty() || mover.points.len() > MAX_SHAPE_CAST_POINTS {
            return;
        }
        let Some(reach) = mover.aabb() else { return };
        let start = out.len();
        let grow = self.grow();
        for (piece, bounds) in self.set.pieces.iter().zip(&self.set.bounds) {
            if piece.body.role != MoverRole::Obstacle || !bounds.inflate(grow).overlaps(reach) {
                continue;
            }
            if let Some(plane) = ConvexSet::plane(piece, mover, self.set.contact_margin) {
                out.push(MoverContact {
                    plane,
                    body: piece.body,
                    feature_id: 0,
                });
            }
        }
        // Stable insertion sort: pieces with equal keys keep their insertion order, as the tree
        // world's stable sort keeps them in proxy-id order.
        let own = &mut out[start..];
        for i in 1..own.len() {
            let mut j = i;
            while j > 0 && own[j - 1].cmp_order(&own[j]) == Ordering::Greater {
                own.swap(j - 1, j);
                j -= 1;
            }
        }
    }

    fn cast(&self, mover: &QueryShape<'_>, translation: Vec3) -> f32 {
        let input = ShapeCastInput {
            shape: *mover,
            translation,
            max_fraction: 1.0,
            can_encroach: mover.radius > 0.0,
        };
        let mut fraction = 1.0f32;
        let Some(start) = mover.aabb() else {
            return fraction;
        };
        let swept = Aabb {
            lower: start.lower.min(start.lower + translation),
            upper: start.upper.max(start.upper + translation),
        };
        let grow = self.grow();
        for ((id, piece), bounds) in (0u32..).zip(&self.set.pieces).zip(&self.set.bounds) {
            if piece.body.role != MoverRole::Obstacle || !bounds.inflate(grow).overlaps(swept) {
                continue;
            }
            if let Some(hit) = self.set.shape_cast(id, &input)
                && hit.fraction > 0.0
                && hit.fraction < fraction
            {
                fraction = hit.fraction;
            }
        }
        fraction
    }
}
