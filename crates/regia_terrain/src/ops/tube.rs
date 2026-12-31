// SPDX-License-Identifier: MPL-2.0
//! Seeded rough-walled open tube mesh along a centerline, with deterministic self-intersection
//! validation and static triangle-mesh collision emission (ADR-12145, ADR-16565).

use super::{OpError, require};
use regia_asset::{
    CollisionProxyKind, CookedCollisionGeometry, CookedCollisionSet, CookedCollisionShape,
    collision_set::CollisionTriMesh,
};
use regia_core::math::{Rng, Vec3, detmath::det_sin_cos};
use serde::{Deserialize, Serialize};

/// Open-ended tube settings, in meters. Consecutive path points must differ.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TubeParams {
    /// Centerline samples, 2..=4096 points in world XYZ.
    pub path: Vec<[f32; 3]>,
    /// Nominal radius, finite and positive.
    pub radius_m: f32,
    /// Vertices per ring, 3..=128; total vertices at most 65536.
    pub sides: u32,
    /// Fractional radial roughness, 0..=0.5.
    pub roughness: f32,
    /// Integer noise seed.
    pub seed: u64,
}

/// Triangle mesh of a tube wall, with inward-facing winding and smooth vertex normals.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TubeMesh {
    /// World-space positions, one ring per path point; no duplicate seam vertex.
    pub positions: Vec<[f32; 3]>,
    /// Inward normals accumulated from adjacent triangle faces.
    pub normals: Vec<[f32; 3]>,
    /// Counterclockwise inward-facing triangle indices. Ends remain open.
    pub indices: Vec<u32>,
}

/// Classification of a detected tube self-intersection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TubeIntersectionKind {
    /// Consecutive rings cross or pinch on the inside of a tight bend.
    RingFoldover,
    /// Triangles belonging to non-adjacent ring strips intersect in 3D space.
    NonAdjacentSelfIntersection,
}

/// Deterministic witness for one tube self-intersection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct TubeIntersection {
    /// Whether the defect is a local bend foldover or a non-adjacent wall collision.
    pub kind: TubeIntersectionKind,
    /// Lower ring or strip index involved.
    pub ring_a: u32,
    /// Higher ring or strip index involved.
    pub ring_b: u32,
    /// Lower triangle index in `TubeMesh::indices` (divided by 3), or first triangle of `ring_a`.
    pub triangle_a: u32,
    /// Higher triangle index in `TubeMesh::indices` (divided by 3), or first triangle of `ring_b`.
    pub triangle_b: u32,
}

/// Validated tube presentation mesh paired with its static collision geometry and bounds.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TubeWithCollision {
    /// Rendered wall mesh with smooth inward normals.
    pub mesh: TubeMesh,
    /// Static triangle-mesh collision geometry matching the validated tube wall.
    pub collision: CollisionTriMesh,
    /// World-space axis-aligned minimum corner of `mesh.positions`.
    pub bounds_min: [f32; 3],
    /// World-space axis-aligned maximum corner of `mesh.positions`.
    pub bounds_max: [f32; 3],
}

impl TubeMesh {
    /// Build a static [`CollisionTriMesh`] matching this tube's vertices and inward-facing wall
    /// triangles, ready for physics collider attachment.
    #[must_use]
    pub fn collision_trimesh(&self) -> CollisionTriMesh {
        let (triangles, _) = self.indices.as_chunks::<3>();
        CollisionTriMesh {
            vertices: self.positions.clone(),
            indices: triangles.to_vec(),
        }
    }

    /// Wrap this tube's wall geometry in a single-shape [`CookedCollisionSet`] named `name`.
    #[must_use]
    pub fn collision_set(&self, name: &str) -> CookedCollisionSet {
        CookedCollisionSet::new(vec![CookedCollisionShape {
            node: name.to_owned(),
            requested: CollisionProxyKind::Mesh,
            translation: [0.0; 3],
            rotation: [0.0, 0.0, 0.0, 1.0],
            geometry: CookedCollisionGeometry::TriMesh(self.collision_trimesh()),
        }])
    }

    /// World-space axis-aligned bounding box `(min, max)` of [`Self::positions`].
    #[must_use]
    pub fn bounds(&self) -> ([f32; 3], [f32; 3]) {
        let Some(&first) = self.positions.first() else {
            return ([0.0; 3], [0.0; 3]);
        };
        let mut min = first;
        let mut max = first;
        for &p in &self.positions[1..] {
            for axis in 0..3 {
                min[axis] = min[axis].min(p[axis]);
                max[axis] = max[axis].max(p[axis]);
            }
        }
        (min, max)
    }
}

/// Maximum witness count accepted by [`validate_tube_mesh`] to bound diagnostic work.
const MAX_VALIDATION_REPORTS: usize = 256;

/// Sweep rough rings along a centerline using projection of the previous ring's radial axis
/// onto the new tangent plane to avoid arbitrary axis flips. The first frame uses the world
/// axis least aligned with the tangent. Randomness uses Regia's seeded integer stream.
///
/// Validates both local tight-bend ring foldovers and non-adjacent 3D triangle self-intersections
/// deterministically in `f64` before returning the mesh.
///
/// # Errors
/// `op_bad_param` for invalid bounds, repeated points, reversing tangents, self-intersecting or
/// folded rings, overflow, or collapsed geometry.
pub fn lava_tube(params: &TubeParams) -> Result<TubeMesh, OpError> {
    require(
        (2..=4096).contains(&params.path.len())
            && (3..=128).contains(&params.sides)
            && params.path.len() * params.sides as usize <= 65536,
        "tube",
        "need 2..4096 path points, 3..128 sides, at most 65536 vertices",
    )?;
    require(
        params.radius_m.is_finite()
            && params.radius_m > 0.
            && params.roughness.is_finite()
            && (0.0..=0.5).contains(&params.roughness)
            && params.path.iter().flatten().all(|x| x.is_finite()),
        "tube",
        "need finite path/radius and roughness in [0,0.5]",
    )?;
    let _span = tracing::info_span!("terrain.lava_tube", rings = params.path.len()).entered();
    let points: Vec<Vec3> = params.path.iter().copied().map(Vec3::from_array).collect();
    require(
        points
            .windows(2)
            .all(|p| (p[1] - p[0]).length_squared().is_finite() && (p[1] - p[0]).length_squared() > 1e-12),
        "path",
        "consecutive points must differ by more than a micrometer",
    )?;
    let mut rng = Rng::new(params.seed);
    let mut previous: Option<Vec3> = None;
    let mut tangents = Vec::with_capacity(points.len());
    let mut positions = Vec::with_capacity(points.len() * params.sides as usize);
    for (i, &point) in points.iter().enumerate() {
        let before = if i == 0 {
            points[1] - point
        } else {
            point - points[i - 1]
        }
        .normalize();
        let after = if i + 1 == points.len() {
            before
        } else {
            (points[i + 1] - point).normalize()
        };
        let tangent = before + after;
        require(
            tangent.length_squared() > 1e-8,
            "path",
            "must not reverse direction at a ring",
        )?;
        let tangent = tangent.normalize();
        tangents.push(tangent);
        let least_axis = [Vec3::X, Vec3::Y, Vec3::Z]
            .into_iter()
            .min_by(|a, b| a.dot(tangent).abs().total_cmp(&b.dot(tangent).abs()))
            .unwrap_or(Vec3::X);
        let project = |v: Vec3| v - tangent * v.dot(tangent);
        let projected = project(previous.unwrap_or(least_axis));
        let u = if projected.length_squared() > 1e-8 {
            projected.normalize()
        } else {
            project(least_axis).normalize()
        };
        let v = tangent.cross(u);
        previous = Some(u);
        for side in 0..params.sides {
            let angle = side as f32 / params.sides as f32 * std::f32::consts::TAU;
            let (s, c) = det_sin_cos(angle);
            let radius = params.radius_m * (1. + params.roughness * (rng.f32() * 2. - 1.));
            let vertex = point + (u * c + v * s) * radius;
            require(vertex.is_finite(), "tube", "generated position overflow")?;
            positions.push(vertex.to_array());
        }
    }
    let mut indices = Vec::with_capacity((points.len() - 1) * params.sides as usize * 6);
    for ring in 0..points.len() as u32 - 1 {
        for side in 0..params.sides {
            let a = ring * params.sides + side;
            let b = ring * params.sides + (side + 1) % params.sides;
            let c = a + params.sides;
            let d = b + params.sides;
            indices.extend_from_slice(&[a, c, b, b, c, d]);
        }
    }
    let mut normals = vec![Vec3::ZERO; positions.len()];
    let (triangles, _) = indices.as_chunks::<3>();
    for &[a, b, c] in triangles {
        let [pa, pb, pc] = [a, b, c].map(|i| Vec3::from_array(positions[i as usize]));
        let n = (pb - pa).cross(pc - pa);
        require(
            n.is_finite() && n.length_squared() > 1e-20,
            "tube",
            "collapsed or overflowing triangle",
        )?;
        for i in [a, b, c] {
            normals[i as usize] += n;
        }
    }
    require(
        normals
            .iter()
            .all(|n| n.is_finite() && n.length_squared().is_finite() && n.length_squared() > 1e-20),
        "tube",
        "collapsed vertex normal",
    )?;

    let sep_eps = 1e-6 * f64::from(params.radius_m).max(1.0);
    let foldovers = detect_ring_foldovers(&positions, &points, &tangents, params.sides, sep_eps, 1);
    require(
        foldovers.is_empty(),
        "path",
        "tube folds over itself at a tight bend",
    )?;
    let non_adj =
        detect_non_adjacent_intersections(&positions, triangles, points.len() as u32, params.sides, 1);
    require(
        non_adj.is_empty(),
        "path",
        "tube walls self-intersect along the path",
    )?;

    Ok(TubeMesh {
        positions,
        normals: normals.into_iter().map(|n| n.normalize().to_array()).collect(),
        indices,
    })
}

/// Generate a validated tube mesh together with its static [`CollisionTriMesh`] and world bounds.
///
/// # Errors
/// Returns the same `OpError::BadParam` errors as [`lava_tube`] if inputs or self-intersection
/// checks fail.
pub fn lava_tube_with_collision(params: &TubeParams) -> Result<TubeWithCollision, OpError> {
    let mesh = lava_tube(params)?;
    let collision = mesh.collision_trimesh();
    let (bounds_min, bounds_max) = mesh.bounds();
    Ok(TubeWithCollision {
        mesh,
        collision,
        bounds_min,
        bounds_max,
    })
}

/// Deterministically inspect a ring-swept [`TubeMesh`] for both tight-bend ring foldovers and
/// non-adjacent 3D triangle self-intersections, returning up to `max_reports.min(256)` witnesses.
///
/// Returns an empty list if the topology is invalid (`ring_count < 2`, `sides < 3`, or vertex/index
/// counts do not match `ring_count * sides` and `(ring_count - 1) * sides * 6`) or if no
/// self-intersection is present.
#[must_use]
pub fn validate_tube_mesh(
    mesh: &TubeMesh,
    ring_count: u32,
    sides: u32,
    max_reports: usize,
) -> Vec<TubeIntersection> {
    let cap = max_reports.min(MAX_VALIDATION_REPORTS);
    if cap == 0 || ring_count < 2 || sides < 3 {
        return Vec::new();
    }
    let expected_verts = ring_count as usize * sides as usize;
    let expected_indices = (ring_count as usize - 1) * sides as usize * 6;
    if mesh.positions.len() != expected_verts || mesh.indices.len() != expected_indices {
        return Vec::new();
    }
    if !mesh.positions.iter().flatten().all(|v| v.is_finite()) {
        return Vec::new();
    }

    let mut centers = Vec::with_capacity(ring_count as usize);
    let mut scale = 1.0_f64;
    for r in 0..ring_count as usize {
        let ring = &mesh.positions[r * sides as usize..(r + 1) * sides as usize];
        let mut sum = [0.0_f64; 3];
        for p in ring {
            sum[0] += f64::from(p[0]);
            sum[1] += f64::from(p[1]);
            sum[2] += f64::from(p[2]);
        }
        let inv = 1.0 / f64::from(sides);
        let c = Vec3::new(
            (sum[0] * inv) as f32,
            (sum[1] * inv) as f32,
            (sum[2] * inv) as f32,
        );
        for p in ring {
            let d = Vec3::from_array(*p) - c;
            scale = scale.max(f64::from(d.length()));
        }
        centers.push(c);
    }

    let mut tangents = Vec::with_capacity(ring_count as usize);
    for i in 0..ring_count as usize {
        let before = if i == 0 {
            centers[1] - centers[0]
        } else {
            centers[i] - centers[i - 1]
        };
        let after = if i + 1 == ring_count as usize {
            before
        } else {
            centers[i + 1] - centers[i]
        };
        let t = before.normalize_or_zero() + after.normalize_or_zero();
        tangents.push(t.normalize_or_zero());
    }

    let mut out = detect_ring_foldovers(&mesh.positions, &centers, &tangents, sides, 1e-6 * scale, cap);
    if out.len() < cap {
        let (triangles, _) = mesh.indices.as_chunks::<3>();
        let remaining = cap - out.len();
        out.extend(detect_non_adjacent_intersections(
            &mesh.positions,
            triangles,
            ring_count,
            sides,
            remaining,
        ));
    }
    out
}

type V3 = [f64; 3];

#[inline]
fn to_v3(p: [f32; 3]) -> V3 {
    [f64::from(p[0]), f64::from(p[1]), f64::from(p[2])]
}

#[inline]
fn sub3(a: V3, b: V3) -> V3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

#[inline]
fn dot3(a: V3, b: V3) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

#[inline]
fn cross3(a: V3, b: V3) -> V3 {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

#[inline]
fn norm3(a: V3) -> V3 {
    let len = dot3(a, a).sqrt();
    if len > 0.0 {
        [a[0] / len, a[1] / len, a[2] / len]
    } else {
        [0.0; 3]
    }
}

/// Check consecutive rings for tight-bend plane crossing or backward longitudinal advance.
fn detect_ring_foldovers(
    positions: &[[f32; 3]],
    centers: &[Vec3],
    tangents: &[Vec3],
    sides: u32,
    eps: f64,
    max_reports: usize,
) -> Vec<TubeIntersection> {
    let mut reports = Vec::new();
    let sides_usize = sides as usize;
    let tris_per_strip = sides * 2;
    for r in 0..centers.len().saturating_sub(1) {
        let p0 = to_v3(centers[r].to_array());
        let p1 = to_v3(centers[r + 1].to_array());
        let t0 = norm3(to_v3(tangents[r].to_array()));
        let t1 = norm3(to_v3(tangents[r + 1].to_array()));
        let seg_dir = norm3(sub3(p1, p0));
        if dot3(seg_dir, seg_dir) == 0.0 {
            reports.push(TubeIntersection {
                kind: TubeIntersectionKind::RingFoldover,
                ring_a: r as u32,
                ring_b: (r + 1) as u32,
                triangle_a: r as u32 * tris_per_strip,
                triangle_b: r as u32 * tris_per_strip,
            });
            if reports.len() >= max_reports {
                return reports;
            }
            continue;
        }
        for s in 0..sides_usize {
            let v0 = to_v3(positions[r * sides_usize + s]);
            let v1 = to_v3(positions[(r + 1) * sides_usize + s]);
            // Ring r must remain strictly behind plane r+1, ring r+1 strictly ahead of plane r,
            // and the longitudinal edge must advance forward along the centerline segment.
            let v0_before_p1 = dot3(sub3(v0, p1), t1) < -eps;
            let v1_after_p0 = dot3(sub3(v1, p0), t0) > eps;
            let advances = dot3(sub3(v1, v0), seg_dir) > eps;
            if !(v0_before_p1 && v1_after_p0 && advances) {
                let tri = r as u32 * tris_per_strip + s as u32 * 2;
                reports.push(TubeIntersection {
                    kind: TubeIntersectionKind::RingFoldover,
                    ring_a: r as u32,
                    ring_b: (r + 1) as u32,
                    triangle_a: tri,
                    triangle_b: tri + 1,
                });
                if reports.len() >= max_reports {
                    return reports;
                }
                break;
            }
        }
    }
    reports
}

#[derive(Clone, Copy)]
struct Aabb3 {
    min: V3,
    max: V3,
}

impl Aabb3 {
    fn from_points(pts: impl IntoIterator<Item = V3>) -> Self {
        let mut iter = pts.into_iter();
        let first = iter.next().unwrap_or([0.0; 3]);
        let mut min = first;
        let mut max = first;
        for p in iter {
            for axis in 0..3 {
                min[axis] = min[axis].min(p[axis]);
                max[axis] = max[axis].max(p[axis]);
            }
        }
        Self { min, max }
    }

    fn union(self, other: Self) -> Self {
        Self {
            min: [
                self.min[0].min(other.min[0]),
                self.min[1].min(other.min[1]),
                self.min[2].min(other.min[2]),
            ],
            max: [
                self.max[0].max(other.max[0]),
                self.max[1].max(other.max[1]),
                self.max[2].max(other.max[2]),
            ],
        }
    }

    fn center(self) -> V3 {
        [
            0.5 * (self.min[0] + self.max[0]),
            0.5 * (self.min[1] + self.max[1]),
            0.5 * (self.min[2] + self.max[2]),
        ]
    }

    fn overlaps(self, other: Self, pad: f64) -> bool {
        self.min[0] <= other.max[0] + pad
            && self.max[0] + pad >= other.min[0]
            && self.min[1] <= other.max[1] + pad
            && self.max[1] + pad >= other.min[1]
            && self.min[2] <= other.max[2] + pad
            && self.max[2] + pad >= other.min[2]
    }
}

struct BvhNode {
    bounds: Aabb3,
    left: u32,
    right: u32,
    is_leaf: bool,
}

fn build_strip_bvh(strip_bounds: &[Aabb3]) -> Vec<BvhNode> {
    if strip_bounds.is_empty() {
        return Vec::new();
    }
    let mut indices: Vec<u32> = (0..strip_bounds.len() as u32).collect();
    let mut nodes = Vec::with_capacity(strip_bounds.len() * 2);
    build_bvh_recursive(strip_bounds, &mut indices, &mut nodes);
    nodes
}

fn build_bvh_recursive(strip_bounds: &[Aabb3], slice: &mut [u32], nodes: &mut Vec<BvhNode>) -> u32 {
    let my_idx = nodes.len() as u32;
    if slice.len() == 1 {
        let strip = slice[0];
        nodes.push(BvhNode {
            bounds: strip_bounds[strip as usize],
            left: strip,
            right: 0,
            is_leaf: true,
        });
        return my_idx;
    }
    let mut bounds = strip_bounds[slice[0] as usize];
    let mut centroid_box = Aabb3::from_points([bounds.center()]);
    for &idx in &slice[1..] {
        let b = strip_bounds[idx as usize];
        bounds = bounds.union(b);
        centroid_box = centroid_box.union(Aabb3::from_points([b.center()]));
    }
    let ext = sub3(centroid_box.max, centroid_box.min);
    let axis = if ext[0] >= ext[1] && ext[0] >= ext[2] {
        0
    } else if ext[1] >= ext[2] {
        1
    } else {
        2
    };
    slice.sort_by(|&a, &b| {
        let ca = strip_bounds[a as usize].center()[axis];
        let cb = strip_bounds[b as usize].center()[axis];
        ca.total_cmp(&cb).then_with(|| a.cmp(&b))
    });
    let mid = slice.len() / 2;
    let (left_slice, right_slice) = slice.split_at_mut(mid);
    nodes.push(BvhNode {
        bounds,
        left: 0,
        right: 0,
        is_leaf: false,
    });
    let left = build_bvh_recursive(strip_bounds, left_slice, nodes);
    let right = build_bvh_recursive(strip_bounds, right_slice, nodes);
    nodes[my_idx as usize].left = left;
    nodes[my_idx as usize].right = right;
    my_idx
}

/// Detect triangle-triangle intersections across non-adjacent ring strips (`j >= i + 2`).
fn detect_non_adjacent_intersections(
    positions: &[[f32; 3]],
    triangles: &[[u32; 3]],
    ring_count: u32,
    sides: u32,
    max_reports: usize,
) -> Vec<TubeIntersection> {
    let num_strips = ring_count.saturating_sub(1) as usize;
    if num_strips < 3 || max_reports == 0 {
        return Vec::new();
    }
    let sides_usize = sides as usize;
    let tris_per_strip = sides_usize * 2;
    let mut strip_bounds = Vec::with_capacity(num_strips);
    for s in 0..num_strips {
        let start = s * sides_usize;
        let end = (s + 2) * sides_usize;
        strip_bounds.push(Aabb3::from_points(
            positions[start..end].iter().copied().map(to_v3),
        ));
    }
    let bvh = build_strip_bvh(&strip_bounds);
    let mut reports = Vec::new();
    let mut stack = Vec::with_capacity(64);
    let mut candidates = Vec::new();
    const BROADPHASE_PAD: f64 = 1e-7;

    for (i, &bounds_i) in strip_bounds.iter().enumerate() {
        candidates.clear();
        stack.clear();
        stack.push(0_u32);
        while let Some(node_idx) = stack.pop() {
            let node = &bvh[node_idx as usize];
            if !node.bounds.overlaps(bounds_i, BROADPHASE_PAD) {
                continue;
            }
            if node.is_leaf {
                let j = node.left as usize;
                if j >= i + 2 {
                    candidates.push(j);
                }
            } else {
                stack.push(node.right);
                stack.push(node.left);
            }
        }
        candidates.sort_unstable();
        let tri_i_start = i * tris_per_strip;
        for &j in &candidates {
            let tri_j_start = j * tris_per_strip;
            'pair: for local_a in 0..tris_per_strip {
                let idx_a = tri_i_start + local_a;
                let ta = triangles[idx_a].map(|k| to_v3(positions[k as usize]));
                let box_a = Aabb3::from_points(ta);
                if !box_a.overlaps(strip_bounds[j], BROADPHASE_PAD) {
                    continue;
                }
                for local_b in 0..tris_per_strip {
                    let idx_b = tri_j_start + local_b;
                    let tb = triangles[idx_b].map(|k| to_v3(positions[k as usize]));
                    let box_b = Aabb3::from_points(tb);
                    if !box_a.overlaps(box_b, BROADPHASE_PAD) {
                        continue;
                    }
                    if triangles_intersect(ta, tb) {
                        reports.push(TubeIntersection {
                            kind: TubeIntersectionKind::NonAdjacentSelfIntersection,
                            ring_a: i as u32,
                            ring_b: j as u32,
                            triangle_a: idx_a as u32,
                            triangle_b: idx_b as u32,
                        });
                        if reports.len() >= max_reports {
                            return reports;
                        }
                        break 'pair;
                    }
                }
            }
        }
    }
    reports
}

/// Exact `f64` Möller (1997) triangle-triangle intersection test with coplanar 2D fallback.
fn triangles_intersect(t1: [V3; 3], t2: [V3; 3]) -> bool {
    let n1 = cross3(sub3(t1[1], t1[0]), sub3(t1[2], t1[0]));
    let n1_sq = dot3(n1, n1);
    let n2 = cross3(sub3(t2[1], t2[0]), sub3(t2[2], t2[0]));
    let n2_sq = dot3(n2, n2);
    if n1_sq <= 1e-30 || n2_sq <= 1e-30 {
        return false;
    }

    let scale = t1
        .iter()
        .chain(t2.iter())
        .flat_map(|v| v.iter())
        .fold(1.0_f64, |acc, &c| acc.max(c.abs()));
    let plane_eps1 = 1e-9 * scale * n1_sq.sqrt();
    let plane_eps2 = 1e-9 * scale * n2_sq.sqrt();

    let du = t2.map(|p| snap_zero(dot3(n1, sub3(p, t1[0])), plane_eps1));
    if (du[0] > 0.0 && du[1] > 0.0 && du[2] > 0.0) || (du[0] < 0.0 && du[1] < 0.0 && du[2] < 0.0) {
        return false;
    }

    let dv = t1.map(|p| snap_zero(dot3(n2, sub3(p, t2[0])), plane_eps2));
    if (dv[0] > 0.0 && dv[1] > 0.0 && dv[2] > 0.0) || (dv[0] < 0.0 && dv[1] < 0.0 && dv[2] < 0.0) {
        return false;
    }

    let dir = cross3(n1, n2);
    let dir_sq = dot3(dir, dir);
    if dir_sq <= 1e-18 * n1_sq * n2_sq {
        // Parallel planes: intersect iff coplanar and 2D projections overlap.
        return du[0] == 0.0 && du[1] == 0.0 && du[2] == 0.0 && coplanar_triangles_intersect(t1, t2, n1);
    }

    let Some((a_min, a_max)) = plane_crossing_interval(t1, dv, dir) else {
        return false;
    };
    let Some((b_min, b_max)) = plane_crossing_interval(t2, du, dir) else {
        return false;
    };
    let line_eps = 1e-9 * scale * dir_sq.sqrt();
    a_min <= b_max + line_eps && b_min <= a_max + line_eps
}

#[inline]
fn snap_zero(value: f64, eps: f64) -> f64 {
    if value.abs() <= eps { 0.0 } else { value }
}

/// Compute the 1D interval along `dir` where triangle `tri` intersects the plane defined by signed
/// vertex distances `dists`. Handles single-vertex touches, on-plane edges, and standard crossings.
fn plane_crossing_interval(tri: [V3; 3], dists: [f64; 3], dir: V3) -> Option<(f64, f64)> {
    let proj = tri.map(|p| dot3(dir, p));
    let mut lo = f64::INFINITY;
    let mut hi = f64::NEG_INFINITY;
    let mut any = false;
    for i in 0..3 {
        if dists[i] == 0.0 {
            lo = lo.min(proj[i]);
            hi = hi.max(proj[i]);
            any = true;
        }
        let j = (i + 1) % 3;
        if (dists[i] > 0.0 && dists[j] < 0.0) || (dists[i] < 0.0 && dists[j] > 0.0) {
            let t = proj[i] + (proj[j] - proj[i]) * (dists[i] / (dists[i] - dists[j]));
            lo = lo.min(t);
            hi = hi.max(t);
            any = true;
        }
    }
    any.then_some((lo, hi))
}

fn coplanar_triangles_intersect(t1: [V3; 3], t2: [V3; 3], normal: V3) -> bool {
    let ax = normal[0].abs();
    let ay = normal[1].abs();
    let az = normal[2].abs();
    let (u, v) = if ax >= ay && ax >= az {
        (1, 2)
    } else if ay >= az {
        (0, 2)
    } else {
        (0, 1)
    };
    let p1 = t1.map(|p| [p[u], p[v]]);
    let p2 = t2.map(|p| [p[u], p[v]]);
    for i in 0..3 {
        let a0 = p1[i];
        let a1 = p1[(i + 1) % 3];
        for j in 0..3 {
            let b0 = p2[j];
            let b1 = p2[(j + 1) % 3];
            if segments_intersect_2d(a0, a1, b0, b1) {
                return true;
            }
        }
    }
    point_in_triangle_2d(p1[0], p2) || point_in_triangle_2d(p2[0], p1)
}

#[inline]
fn orient_2d(a: [f64; 2], b: [f64; 2], c: [f64; 2]) -> f64 {
    (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])
}

#[inline]
fn on_segment_2d(a: [f64; 2], b: [f64; 2], p: [f64; 2], eps: f64) -> bool {
    p[0] >= a[0].min(b[0]) - eps
        && p[0] <= a[0].max(b[0]) + eps
        && p[1] >= a[1].min(b[1]) - eps
        && p[1] <= a[1].max(b[1]) + eps
}

fn segments_intersect_2d(a: [f64; 2], b: [f64; 2], c: [f64; 2], d: [f64; 2]) -> bool {
    let scale = [a[0], a[1], b[0], b[1], c[0], c[1], d[0], d[1]]
        .into_iter()
        .fold(1.0_f64, |acc, v| acc.max(v.abs()));
    let eps = 1e-11 * scale * scale;
    let lin_eps = 1e-11 * scale;
    let o1 = orient_2d(a, b, c);
    let o2 = orient_2d(a, b, d);
    let o3 = orient_2d(c, d, a);
    let o4 = orient_2d(c, d, b);
    if ((o1 > eps && o2 < -eps) || (o1 < -eps && o2 > eps))
        && ((o3 > eps && o4 < -eps) || (o3 < -eps && o4 > eps))
    {
        return true;
    }
    (o1.abs() <= eps && on_segment_2d(a, b, c, lin_eps))
        || (o2.abs() <= eps && on_segment_2d(a, b, d, lin_eps))
        || (o3.abs() <= eps && on_segment_2d(c, d, a, lin_eps))
        || (o4.abs() <= eps && on_segment_2d(c, d, b, lin_eps))
}

fn point_in_triangle_2d(p: [f64; 2], tri: [[f64; 2]; 3]) -> bool {
    let scale = [p, tri[0], tri[1], tri[2]]
        .into_iter()
        .flatten()
        .fold(1.0_f64, |acc, v| acc.max(v.abs()));
    let eps = 1e-11 * scale * scale;
    let d1 = orient_2d(tri[0], tri[1], p);
    let d2 = orient_2d(tri[1], tri[2], p);
    let d3 = orient_2d(tri[2], tri[0], p);
    let has_neg = d1 < -eps || d2 < -eps || d3 < -eps;
    let has_pos = d1 > eps || d2 > eps || d3 > eps;
    !(has_neg && has_pos)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moller_triangle_intersection_covers_crossing_coplanar_and_disjoint() {
        let a = [[0.0, 0.0, 0.0], [2.0, 0.0, 0.0], [0.0, 2.0, 0.0]];
        let crossing = [[0.5, 0.5, -1.0], [0.5, 0.5, 1.0], [2.0, 2.0, 0.0]];
        assert!(triangles_intersect(a, crossing));

        let vertex_touch = [[0.5, 0.5, 0.0], [0.5, 0.5, 1.0], [1.5, 0.5, 1.0]];
        assert!(triangles_intersect(a, vertex_touch));

        let coplanar_overlap = [[0.2, 0.2, 0.0], [1.0, 0.2, 0.0], [0.2, 1.0, 0.0]];
        assert!(triangles_intersect(a, coplanar_overlap));

        let coplanar_disjoint = [[3.0, 0.0, 0.0], [4.0, 0.0, 0.0], [3.0, 1.0, 0.0]];
        assert!(!triangles_intersect(a, coplanar_disjoint));

        let parallel_separated = [[0.0, 0.0, 0.5], [2.0, 0.0, 0.5], [0.0, 2.0, 0.5]];
        assert!(!triangles_intersect(a, parallel_separated));
    }
}
