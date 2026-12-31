// SPDX-License-Identifier: MPL-2.0
//! The voxel half of the cook (spec 122 § 11.2, ADR-16872): boxes to bricks, the static solid to distances, the
//! authored ops, and the checks of § 11.5.
//!
//! The cook first builds the whole static world as if there were no volume. `plan` checks the volumes against it;
//! `build` then moves the canonical triangles inside each volume into the field and leaves the rest in place, with
//! the indices they had (so the ranges that name them stay true, with gaps).
//!
//! Floats: this file uses IEEE `f64` `+ - * /`, comparison and `sqrt` in a fixed order, then `round_ties_even`
//! (`floor` and `ceil`, both exact, only bound a search); the lattice it writes is integer (spec 122 § 11.2 item 4). No sum crosses a thread, so the
//! thread count cannot change a bit.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;

use regia_voxel_core::{
    BRICK_EDGE, BRICK_VOXELS, BrickCoord, BrickCounts, DIST_CLAMP, DIST_ONE, FieldError, MAX_BRICKS_PER_AXIS,
    MAX_VOLUMES, MIN_RIM, Material, OpLog, OpReport, VolumeId, VolumeSpec, Voxel, VoxelCoord, VoxelField,
    check_volumes,
};
use serde::Serialize;

use crate::checks::{CheckFinding, TerrainBakeReport, fail, pass};
use crate::cook::{CookError, GroundInput, ground_mm_at};
use crate::cooked::{CookedTriangle, LatticeConstants, WorldGeomCooked};
use crate::cut::{LatticeVertex, MouthCut, cut_mouth, tri_vertices};
use crate::geom::WorldGeom;
use crate::ground::CellTriangle;
use crate::meshlayers::MeshLayersError;
use crate::query::SpanBuf;
use crate::voxel_source::VoxelVolumeSource;
use crate::voxel_table::{CookedVoxelVolume, DomainRect, lattice_diagonal_mm, volume_footprint};

/// Lattice points past a surface the clamp still tells apart: the reach of a triangle, in voxels.
const REACH_VOXELS: i64 = (DIST_CLAMP as i64) / (DIST_ONE as i64);
/// Points per brick edge.
const EDGE: usize = BRICK_EDGE as usize;
/// Most worker threads of one cook; the result is the same for every count.
const MAX_THREADS: usize = 8;

/// What the cook did with one volume.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct VoxelVolumeReport {
    /// The volume's id in the document.
    pub id: String,
    /// The named hole it fills.
    pub hole: String,
    /// The low corner of the snapped box, world millimetres.
    pub origin_mm: [i32; 3],
    /// Bricks per axis.
    pub bricks: [u16; 3],
    /// Millimetres per voxel.
    pub voxel_mm: u32,
    /// The frozen shell, lattice points.
    pub rim: u8,
    /// The domain rectangle: where the field is the ground.
    pub domain: DomainRect,
    /// Lattice triangles of the drawn ground the hole cuts.
    pub cut_triangles: u32,
    /// The ring loops of that cut, lattice vertices.
    pub rings: Vec<Vec<LatticeVertex>>,
    /// Canonical triangles that moved into the field.
    pub moved_triangles: u32,
    /// Bricks of air, of one solid material, and with stored voxels.
    pub air_bricks: u32,
    /// See [`VoxelVolumeReport::air_bricks`].
    pub solid_bricks: u32,
    /// See [`VoxelVolumeReport::air_bricks`].
    pub dense_bricks: u32,
    /// The largest measured step between the ground and the field at the seam, micrometres.
    pub ring_step_um: u32,
}

/// What the cook did with the map's volumes. Empty on a map without one.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct VoxelCookReport {
    /// One entry per volume, in document order.
    pub volumes: Vec<VoxelVolumeReport>,
    /// `VoxelField::resident_bytes` of the cooked field.
    pub resident_bytes: u64,
    /// The cap it was checked against.
    pub cap_bytes: u64,
}

/// What both voxel steps read.
pub(crate) struct VoxelInputs<'a> {
    /// The document's volumes.
    pub volumes: &'a [VoxelVolumeSource],
    /// The layer ids, for a finding's location.
    pub layers: &'a [String],
    /// The heightfield.
    pub ground: &'a GroundInput,
    /// The canonical set before a triangle left it.
    pub canonical: &'a WorldGeomCooked,
    /// The lattice triangles the layers' mouths cut.
    pub cut: &'a BTreeSet<(u32, u32, CellTriangle)>,
    /// `MeshLayersDocument::voxel_seam_mm`.
    pub seam_mm: u32,
    /// The field cap, bytes.
    pub cap_bytes: u64,
}

/// The snapped volumes, after every check that needs no field.
pub(crate) struct VoxelPlan {
    specs: Vec<VolumeSpec>,
    domains: Vec<DomainRect>,
    cuts: Vec<MouthCut>,
    /// Canonical triangles inside a volume, `(layer, index)`, with the volume.
    moved: BTreeMap<(u16, u32), usize>,
}

/// The cooked field.
pub(crate) struct VoxelBuild {
    /// `<map>.voxfield`.
    pub file: Vec<u8>,
    /// The canonical section's table.
    pub table: Vec<CookedVoxelVolume>,
    /// The report rows.
    pub report: VoxelCookReport,
}

/// Snaps a volume's box outward to whole bricks (spec 122 § 11.2 item 1): the origin on the `voxel_mm` lattice, the
/// last lattice point at or past the box. The error holds the brick counts when an axis needs more than
/// [`MAX_BRICKS_PER_AXIS`].
fn snap(volume: &VoxelVolumeSource, id: u16, lattice: &LatticeConstants) -> Result<VolumeSpec, [i64; 3]> {
    let v = i64::from(volume.voxel_mm);
    let edge = i64::from(BRICK_EDGE);
    let lo = volume.min_mm.map(|c| i64::from(c).div_euclid(v) * v);
    let bricks: [i64; 3] = std::array::from_fn(|a| {
        let last = -(lo[a] - i64::from(volume.max_mm[a])).div_euclid(v);
        last.div_euclid(edge) + 1
    });
    if bricks.iter().any(|&b| b > i64::from(MAX_BRICKS_PER_AXIS)) {
        return Err(bricks);
    }
    let rim = (2 * lattice_diagonal_mm(lattice) + 2 * v + v - 1).div_euclid(v);
    let below = volume.strata.last().map_or(1, |&(_, material)| material);
    Ok(VolumeSpec {
        id: VolumeId(id),
        voxel_mm: volume.voxel_mm,
        // In range: the document holds a box to +-2^24 mm, and the snap moves it by less than a voxel.
        origin_mm: lo.map(|c| c as i32),
        bricks: bricks.map(|b| b as u16),
        // A rim past 255 points is past half of every volume, which `check_volumes` refuses.
        rim: u8::try_from(rim).unwrap_or(u8::MAX).max(MIN_RIM),
        below: Material(below),
        above: Material::AIR,
    })
}

/// Checks the volumes against the static world (spec 122 § 11.5, the checks that need no field). The plan is `None`
/// exactly when a check failed.
pub(crate) fn plan(inputs: &VoxelInputs<'_>) -> Result<(Vec<CheckFinding>, Option<VoxelPlan>), CookError> {
    let _span = tracing::info_span!("voxel_plan", volumes = inputs.volumes.len()).entered();
    let lattice = &inputs.canonical.lattice;
    let mut out = Vec::new();
    let mut specs = Vec::new();
    for (i, volume) in inputs.volumes.iter().enumerate() {
        match snap(volume, u16::try_from(i).unwrap_or(u16::MAX), lattice) {
            Ok(spec) => specs.push(spec),
            Err(bricks) => out.push(fail(
                "voxel_volume_too_large",
                &location(volume),
                format!("{bricks:?} bricks, at most {MAX_BRICKS_PER_AXIS} on an axis"),
            )),
        }
    }
    if inputs.volumes.len() > MAX_VOLUMES {
        out.push(fail(
            "voxel_volume_too_large",
            "voxel_volumes",
            format!("{} volumes, at most {MAX_VOLUMES}", inputs.volumes.len()),
        ));
    }
    if !out.is_empty() {
        return Ok((out, None));
    }
    pass(
        &mut out,
        "voxel_volume_too_large",
        "voxel_volumes",
        format!(
            "{} volumes within {MAX_BRICKS_PER_AXIS} bricks on every axis",
            specs.len()
        ),
    );
    match check_volumes(&specs) {
        Ok(()) => pass(
            &mut out,
            "voxel_volumes_touch",
            "voxel_volumes",
            "no two volumes touch",
        ),
        Err(e @ FieldError::VolumesTouch { a, b }) => {
            let name = |i: u16| inputs.volumes.get(usize::from(i)).map_or("", |v| v.id.as_str());
            out.push(fail(
                e.code(),
                &format!("volumes `{}` and `{}`", name(a), name(b)),
                "the snapped boxes touch",
            ));
            return Ok((out, None));
        }
        Err(e @ FieldError::BadVolume { id, .. }) => {
            let at = inputs
                .volumes
                .get(usize::from(id))
                .map_or_else(String::new, location);
            out.push(fail(e.code(), &at, e.to_string()));
            return Ok((out, None));
        }
        Err(e) => {
            out.push(fail(e.code(), "voxel_volumes", e.to_string()));
            return Ok((out, None));
        }
    }
    let domains: Vec<DomainRect> = specs.iter().map(|spec| DomainRect::of(spec, lattice)).collect();
    let tris: Vec<([[i64; 3]; 3], CookedTriangle)> = world_triangles(inputs.canonical);
    let mut moved = BTreeMap::new();
    let mut cuts = Vec::new();
    for (vi, ((volume, spec), domain)) in inputs.volumes.iter().zip(&specs).zip(&domains).enumerate() {
        let before = out.iter().filter(|c| !c.passed).count();
        out.push(ground_in_box(inputs, volume, spec));
        out.extend(layers_in_box(inputs, volume, spec, domain, &tris, vi, &mut moved));
        if out.iter().filter(|c| !c.passed).count() == before {
            cuts.push(cut_mouth(lattice, &volume_footprint(volume.hole_id(), domain))?);
        }
    }
    let passed = out.iter().all(|c| c.passed);
    let plan = VoxelPlan {
        specs,
        domains,
        cuts,
        moved,
    };
    Ok((out, passed.then_some(plan)))
}

fn location(volume: &VoxelVolumeSource) -> String {
    format!("volume `{}`", volume.id)
}

/// Every canonical triangle in world millimetres.
fn world_triangles(canonical: &WorldGeomCooked) -> Vec<([[i64; 3]; 3], CookedTriangle)> {
    canonical
        .triangles_sorted()
        .into_iter()
        .map(|(origin, t)| {
            let v = t.v.map(|p| {
                [
                    i64::from(p[0]) + i64::from(origin[0]),
                    i64::from(p[1]),
                    i64::from(p[2]) + i64::from(origin[1]),
                ]
            });
            (v, t)
        })
        .collect()
}

/// `voxel_ground_outside_box`: the ground over the footprint is on the map, `rim + 1` lattice points or more above
/// the box bottom, and below its top. The ground is planar between the points this visits, so they hold its extremes.
fn ground_in_box(inputs: &VoxelInputs<'_>, volume: &VoxelVolumeSource, spec: &VolumeSpec) -> CheckFinding {
    const CODE: &str = "voxel_ground_outside_box";
    let lattice = &inputs.canonical.lattice;
    let (lo, hi) = spec.box_mm();
    let map = [lattice.vertex_mm(0), lattice.vertex_mm(lattice.cells())];
    if [0, 2].iter().any(|&a| lo[a] < map[0] || hi[a] > map[1]) {
        return fail(
            CODE,
            &location(volume),
            format!(
                "the footprint {lo:?} to {hi:?} leaves the ground, {} to {} mm",
                map[0], map[1]
            ),
        );
    }
    let mut points = rect_crossings(lattice, [lo[0], lo[2]], [hi[0], hi[2]]);
    points.extend(
        [[lo[0], lo[2]], [lo[0], hi[2]], [hi[0], lo[2]], [hi[0], hi[2]]].map(|p| p.map(|c| c as f64)),
    );
    let inside = |a: usize| {
        let (first, last) = (cell_of(lattice, lo[a]), cell_of(lattice, hi[a]) + 1);
        (first..=last)
            .map(|i| lattice.vertex_mm(i))
            .filter(move |c| (lo[a]..=hi[a]).contains(c))
            .collect::<Vec<i64>>()
    };
    let xs = inside(0);
    for z in inside(2) {
        points.extend(xs.iter().map(|&x| [x as f64, z as f64]));
    }
    let mut low = ([0.0; 2], f64::INFINITY);
    let mut high = ([0.0; 2], f64::NEG_INFINITY);
    for p in points {
        let y = ground_mm_at(inputs.ground, lattice, p[0], p[1]);
        if y < low.1 {
            low = (p, y);
        }
        if y > high.1 {
            high = (p, y);
        }
    }
    let floor = lo[1] + (i64::from(spec.rim) + 1) * i64::from(spec.voxel_mm);
    let (least, most) = (floor as f64, hi[1] as f64);
    if low.1 < least {
        fail(
            CODE,
            &format!("{} at ({:.0}, {:.0}) mm", location(volume), low.0[0], low.0[1]),
            format!(
                "ground at {:.0} mm, at least {floor} mm needed ({} points over the box bottom)",
                low.1,
                spec.rim + 1
            ),
        )
    } else if high.1 >= most {
        fail(
            CODE,
            &format!("{} at ({:.0}, {:.0}) mm", location(volume), high.0[0], high.0[1]),
            format!("ground at {:.0} mm, not below the box top {} mm", high.1, hi[1]),
        )
    } else {
        let mut ok = fail(
            CODE,
            &location(volume),
            format!(
                "ground {:.0} to {:.0} mm within {floor} to {} mm",
                low.1, high.1, hi[1]
            ),
        );
        ok.passed = true;
        ok
    }
}

/// The lattice cell that holds `mm` along one axis, the border cells for a point off the map.
fn cell_of(lattice: &LatticeConstants, mm: i64) -> u32 {
    let (mut lo, mut hi) = (0, lattice.cells().max(1));
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        if lattice.vertex_mm(mid) <= mm {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    lo
}

/// Where the lattice edges (both axes and the diagonal of each cell) cross the border of a rectangle on the map.
fn rect_crossings(lattice: &LatticeConstants, lo: [i64; 2], hi: [i64; 2]) -> Vec<[f64; 2]> {
    let mut out = Vec::new();
    for axis in 0..2 {
        let other = 1 - axis;
        let (first, last) = (cell_of(lattice, lo[axis]), cell_of(lattice, hi[axis]));
        for side in [lo[other], hi[other]] {
            let j = cell_of(lattice, side);
            let (s0, s1) = (lattice.vertex_mm(j), lattice.vertex_mm(j + 1));
            for i in first..=last {
                let (c0, c1) = (lattice.vertex_mm(i), lattice.vertex_mm(i + 1));
                // The diagonal runs from (x0, z1) to (x1, z0), so it reads the same with the axes swapped.
                let diagonal = c0 as f64 + (s1 - side) as f64 / (s1 - s0) as f64 * (c1 - c0) as f64;
                for at in [c0 as f64, diagonal, c1 as f64] {
                    if at >= lo[axis] as f64 && at <= hi[axis] as f64 {
                        let mut p = [0.0; 2];
                        p[axis] = at;
                        p[other] = side as f64;
                        out.push(p);
                    }
                }
            }
        }
    }
    out
}

/// `layer_crosses_voxel_volume` and `blocker_in_voxel_volume` of one volume. Triangles inside go into `moved`.
///
/// A triangle that shares volume with the box has to lie in the domain rectangle: in the band between the two the
/// static world answers every query, so a triangle that left the canonical set there would leave a hole.
fn layers_in_box(
    inputs: &VoxelInputs<'_>,
    volume: &VoxelVolumeSource,
    spec: &VolumeSpec,
    domain: &DomainRect,
    tris: &[([[i64; 3]; 3], CookedTriangle)],
    vi: usize,
    moved: &mut BTreeMap<(u16, u32), usize>,
) -> Vec<CheckFinding> {
    let (lo, hi) = spec.box_mm();
    let at = |t: &CookedTriangle, v: &[[i64; 3]; 3]| {
        let layer = inputs.layers.get(usize::from(t.layer)).map_or("", String::as_str);
        format!(
            "{}, layer `{layer}` triangle {} at {:?} mm",
            location(volume),
            t.index,
            centroid(v)
        )
    };
    let is_plug =
        |t: &CookedTriangle| {
            inputs.canonical.plugs.iter().any(|p| {
                p.triangles.layer == t.layer && (p.triangles.start..p.triangles.end).contains(&t.index)
            })
        };
    let in_domain = |p: [i64; 2]| (0..2).all(|a| domain.min_mm[a] <= p[a] && p[a] <= domain.max_mm[a]);
    let mut crossing: Option<(String, u32)> = None;
    let mut blocker: Option<(String, u32)> = None;
    let mut inside = 0u32;
    for (v, t) in tris {
        if !triangle_meets_box(v, lo, hi) {
            continue;
        }
        let whole = v
            .iter()
            .all(|p| in_domain([p[0], p[2]]) && lo[1] <= p[1] && p[1] <= hi[1]);
        if !whole {
            crossing.get_or_insert_with(|| (at(t, v), 0)).1 += 1;
        } else if is_plug(t) {
            blocker.get_or_insert_with(|| (at(t, v), 0)).1 += 1;
        } else {
            inside += 1;
            moved.insert((t.layer, t.index), vi);
        }
    }
    let lattice = &inputs.canonical.lattice;
    for &(j, i, t) in inputs.cut {
        let v = tri_vertices(i, j, t).map(|(a, b)| [lattice.vertex_mm(a), lattice.vertex_mm(b)]);
        let apart =
            |a: usize, axis: usize| v.iter().all(|p| p[a] <= lo[axis]) || v.iter().all(|p| p[a] >= hi[axis]);
        if apart(0, 0) || apart(1, 2) || v.iter().all(|&p| in_domain(p)) {
            continue;
        }
        crossing
            .get_or_insert_with(|| {
                (
                    format!("{}, the mouth cut of cell ({i}, {j})", location(volume)),
                    0,
                )
            })
            .1 += 1;
    }
    let mut out = Vec::new();
    match crossing {
        Some((at, count)) => out.push(fail(
            "layer_crosses_voxel_volume",
            &at,
            format!(
                "{count} triangles reach into the box and are not wholly inside {:?} to {:?} mm",
                domain.min_mm, domain.max_mm
            ),
        )),
        None => pass(
            &mut out,
            "layer_crosses_voxel_volume",
            &location(volume),
            format!("{inside} layer triangles inside, none across"),
        ),
    }
    match blocker {
        Some((at, count)) => out.push(fail(
            "blocker_in_voxel_volume",
            &at,
            format!("{count} blocker plug triangles inside; author the collapse as a `Fill` op"),
        )),
        None => pass(
            &mut out,
            "blocker_in_voxel_volume",
            &location(volume),
            "no blocker plug inside",
        ),
    }
    out
}

fn centroid(v: &[[i64; 3]; 3]) -> [i64; 3] {
    std::array::from_fn(|a| (v[0][a] + v[1][a] + v[2][a]).div_euclid(3))
}

fn cross(a: [i128; 3], b: [i128; 3]) -> [i128; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn dot(a: [i128; 3], b: [i128; 3]) -> i128 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

/// The triangle and the open box share a point: no separating axis among the box normals, the triangle's normal and
/// their nine edge products (both are convex). Touching is apart. Exact: coordinates stay under 2^27 after the box
/// centre is doubled away, so every product is under 2^85.
fn triangle_meets_box(v: &[[i64; 3]; 3], lo: [i64; 3], hi: [i64; 3]) -> bool {
    let p: [[i128; 3]; 3] = v.map(|c| std::array::from_fn(|a| i128::from(2 * c[a] - lo[a] - hi[a])));
    let half: [i128; 3] = std::array::from_fn(|a| i128::from(hi[a] - lo[a]));
    let apart = |axis: [i128; 3]| {
        let d = p.map(|c| dot(axis, c));
        let r: i128 = (0..3).map(|a| axis[a].abs() * half[a]).sum();
        axis != [0; 3] && (d.iter().all(|&d| d >= r) || d.iter().all(|&d| d <= -r))
    };
    let unit = [[1, 0, 0], [0, 1, 0], [0, 0, 1]];
    if unit.iter().any(|&axis| apart(axis)) {
        return false;
    }
    let edge = |a: usize, b: usize| std::array::from_fn(|k| p[b][k] - p[a][k]);
    let edges: [[i128; 3]; 3] = [edge(0, 1), edge(1, 2), edge(2, 0)];
    if apart(cross(edges[0], edges[1])) {
        return false;
    }
    !edges.iter().any(|&e| unit.iter().any(|&u| apart(cross(e, u))))
}

fn sub(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn cross_f(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn dot_f(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

/// A surface triangle ready for point distances.
struct Surface {
    v: [[f64; 3]; 3],
    /// Edge vectors `v[k] -> v[k + 1]`.
    e: [[f64; 3]; 3],
    /// Edge lengths squared.
    ee: [f64; 3],
    n: [f64; 3],
    nn: f64,
    /// `n x e[k]`: points from edge `k` into the triangle, in its plane.
    inward: [[f64; 3]; 3],
    /// Bounds, rounded outward to the millimetre.
    lo: [i64; 3],
    hi: [i64; 3],
    /// A layer's triangle, not the ground's.
    layer: bool,
}

impl Surface {
    fn new(v: [[f64; 3]; 3], layer: bool) -> Self {
        let e: [[f64; 3]; 3] = std::array::from_fn(|k| sub(v[(k + 1) % 3], v[k]));
        let n = cross_f(e[0], e[1]);
        let mut lo = [i64::MAX; 3];
        let mut hi = [i64::MIN; 3];
        for p in &v {
            for a in 0..3 {
                let (floor, ceil) = (p[a].floor() as i64, p[a].ceil() as i64);
                lo[a] = lo[a].min(floor);
                hi[a] = hi[a].max(ceil);
            }
        }
        Self {
            v,
            ee: e.map(|e| dot_f(e, e)),
            nn: dot_f(n, n),
            inward: e.map(|e| cross_f(n, e)),
            e,
            n,
            lo,
            hi,
            layer,
        }
    }

    /// The squared distance from `p` to the nearest point of the triangle: to its plane when `p` projects inside all
    /// three edges, else to the nearest edge. A triangle without area has only its edges.
    fn distance_squared(&self, p: [f64; 3]) -> f64 {
        let from: [[f64; 3]; 3] = self.v.map(|v| sub(p, v));
        if self.nn > 0.0 && (0..3).all(|k| dot_f(self.inward[k], from[k]) >= 0.0) {
            let h = dot_f(self.n, from[0]);
            return h * h / self.nn;
        }
        let mut best = f64::INFINITY;
        for ((from, e), ee) in from.into_iter().zip(self.e).zip(self.ee) {
            let along = dot_f(from, e);
            let t = if along <= 0.0 {
                0.0
            } else if along >= ee {
                1.0
            } else {
                along / ee
            };
            let d = sub(from, e.map(|c| c * t));
            let d2 = dot_f(d, d);
            if d2 < best {
                best = d2;
            }
        }
        best
    }
}

/// Squared distances of one brick's points, `[ground, layers]`.
type BrickDistances = Box<[[f64; 2]; BRICK_VOXELS]>;
/// One brick's voxels.
type BrickCells = Box<[Voxel; BRICK_VOXELS]>;

/// One volume while its bricks are filled.
struct Volume<'a> {
    source: &'a VoxelVolumeSource,
    spec: &'a VolumeSpec,
    ground: &'a GroundInput,
    lattice: &'a LatticeConstants,
    world: &'a WorldGeom,
    surfaces: &'a [Surface],
}

impl Volume<'_> {
    /// Point `i` along `axis`, world millimetres.
    fn point_mm(&self, axis: usize, i: usize) -> i64 {
        i64::from(self.spec.origin_mm[axis]) + i as i64 * i64::from(self.spec.voxel_mm)
    }

    /// The lattice points along `axis` within the clamp's reach of `[lo, hi]`, clipped to `[first, last]`.
    fn reach(&self, axis: usize, lo: i64, hi: i64, first: i64, last: i64) -> std::ops::RangeInclusive<usize> {
        let v = i64::from(self.spec.voxel_mm);
        let origin = i64::from(self.spec.origin_mm[axis]);
        let from = -(origin - (lo - REACH_VOXELS * v)).div_euclid(v);
        let to = (hi + REACH_VOXELS * v - origin).div_euclid(v);
        let (from, to) = (from.max(first), to.min(last));
        if from > to {
            // An empty range: `from` alone could be past the lattice.
            return std::ops::RangeInclusive::new(1, 0);
        }
        from as usize..=to as usize
    }

    /// The bricks of layer `brick_z` that are not all air, ascending `(by, bx)`.
    fn slab(&self, brick_z: usize) -> Result<Vec<(BrickCoord, BrickCells)>, CookError> {
        let [nx, ny, _] = self.spec.bricks.map(usize::from);
        let last = |bricks: usize| (bricks * EDGE) as i64 - 1;
        let (z_first, z_last) = ((brick_z * EDGE) as i64, ((brick_z + 1) * EDGE) as i64 - 1);
        let mut distances: BTreeMap<usize, BrickDistances> = BTreeMap::new();
        for s in self.surfaces {
            let zs = self.reach(2, s.lo[2], s.hi[2], z_first, z_last);
            let ys = self.reach(1, s.lo[1], s.hi[1], 0, last(ny));
            let xs = self.reach(0, s.lo[0], s.hi[0], 0, last(nx));
            for z in zs {
                for y in ys.clone() {
                    for x in xs.clone() {
                        let p = [0, 1, 2].map(|a| self.point_mm(a, [x, y, z][a]) as f64);
                        let d2 = s.distance_squared(p);
                        let brick = distances
                            .entry(y / EDGE * nx + x / EDGE)
                            .or_insert_with(|| Box::new([[f64::INFINITY; 2]; BRICK_VOXELS]));
                        let best = &mut brick[local(x, y, z)][usize::from(s.layer)];
                        if d2 < *best {
                            *best = d2;
                        }
                    }
                }
            }
        }
        let columns = self.columns(brick_z)?;
        let far: BrickDistances = Box::new([[f64::INFINITY; 2]; BRICK_VOXELS]);
        let mut out = Vec::new();
        for by in 0..ny {
            for bx in 0..nx {
                let near = distances.get(&(by * nx + bx)).unwrap_or(&far);
                let mut cells: BrickCells = Box::new([Voxel::AIR; BRICK_VOXELS]);
                for (i, cell) in cells.iter_mut().enumerate() {
                    let (x, y, z) = (i % EDGE, i / EDGE % EDGE, i / (EDGE * EDGE));
                    let column = &columns[z * nx * EDGE + bx * EDGE + x];
                    *cell = self.voxel(column, self.point_mm(1, by * EDGE + y) as f64, near[i]);
                }
                if cells.iter().any(|&c| c != Voxel::AIR) {
                    let at = BrickCoord {
                        volume: self.spec.id,
                        x: bx as u8,
                        y: by as u8,
                        z: brick_z as u8,
                    };
                    out.push((at, cells));
                }
            }
        }
        Ok(out)
    }

    /// The static columns of layer `brick_z`, `x + nx * z`.
    fn columns(&self, brick_z: usize) -> Result<Vec<Column>, CookError> {
        let state = self.world.new_state();
        let mut spans = SpanBuf::default();
        let mut out = Vec::new();
        for z in brick_z * EDGE..(brick_z + 1) * EDGE {
            for x in 0..usize::from(self.spec.bricks[0]) * EDGE {
                let (x_mm, z_mm) = (self.point_mm(0, x), self.point_mm(2, z));
                let ground = ground_mm_at(self.ground, self.lattice, x_mm as f64, z_mm as f64);
                // The box is within +-2^24 mm, so both casts are exact.
                let at = [x_mm, z_mm].map(|mm| crate::units::mm_to_m(0, mm as i32));
                self.world.floors_at(&state, at[0], at[1], &mut spans);
                if spans.overflowed {
                    return Err(CookError::Ground(format!(
                        "volume `{}`: the column at ({x_mm}, {z_mm}) mm has more floors than a column query holds",
                        self.source.id
                    )));
                }
                let free = spans
                    .spans()
                    .iter()
                    .filter(|s| s.floor.tri.is_some())
                    .map(|s| {
                        let lid = s.ceiling.map_or(f64::INFINITY, |c| f64::from(c.y) * 1000.0);
                        (f64::from(s.floor.y) * 1000.0, lid)
                    })
                    .collect();
                out.push(Column { ground, free });
            }
        }
        Ok(out)
    }

    /// The voxel at height `y` of a column with the squared distances `near` to the ground and to the layers.
    fn voxel(&self, column: &Column, y: f64, near: [f64; 2]) -> Voxel {
        let solid = y < column.ground && !column.free.iter().any(|&(floor, lid)| floor <= y && y < lid);
        let on_layer = near[1] < near[0];
        let d2 = if on_layer { near[1] } else { near[0] };
        let clamp = f64::from(DIST_CLAMP);
        let units = regia_detsim::math::sqrt_f64(d2) * f64::from(DIST_ONE) / f64::from(self.spec.voxel_mm);
        let far = units >= clamp;
        // Under the clamp, so the cast is exact.
        let units = if far {
            DIST_CLAMP
        } else {
            units.round_ties_even() as i16
        };
        if !solid {
            return Voxel {
                dist: units,
                material: Material::AIR,
            };
        }
        let material = if on_layer && !far {
            self.source.layer_material
        } else {
            self.source.stratum(column.ground - y)
        };
        Voxel {
            // A solid point on the surface itself is one unit under it: the sign is what makes it solid.
            dist: -units.max(1),
            material: Material(material),
        }
    }
}

/// A static column: the ground height, and the free intervals under a layer, millimetres.
struct Column {
    ground: f64,
    free: Vec<(f64, f64)>,
}

/// The index of a volume's lattice point in its brick.
fn local(x: usize, y: usize, z: usize) -> usize {
    x % EDGE + EDGE * (y % EDGE + EDGE * (z % EDGE))
}

/// The surfaces that reach into a volume: the ground's lattice triangles no mouth cuts, and the canonical ones.
fn surfaces(
    inputs: &VoxelInputs<'_>,
    spec: &VolumeSpec,
    tris: &[([[i64; 3]; 3], CookedTriangle)],
) -> Vec<Surface> {
    let lattice = &inputs.canonical.lattice;
    let reach = REACH_VOXELS * i64::from(spec.voxel_mm);
    let (lo, hi) = spec.box_mm();
    let mut out = Vec::new();
    let cells = |a: usize| cell_of(lattice, lo[a] - reach)..=cell_of(lattice, hi[a] + reach);
    for j in cells(2) {
        for i in cells(0) {
            for t in 0..2 {
                if inputs.cut.contains(&(j, i, t)) {
                    continue;
                }
                let v = tri_vertices(i, j, t).map(|(a, b)| {
                    let y =
                        f64::from(crate::cut::count_height_m(lattice, &inputs.ground.counts, a, b)) * 1000.0;
                    [lattice.vertex_mm(a) as f64, y, lattice.vertex_mm(b) as f64]
                });
                out.push(Surface::new(v, false));
            }
        }
    }
    for (v, _) in tris {
        let apart =
            (0..3).any(|a| v.iter().all(|p| p[a] < lo[a] - reach) || v.iter().all(|p| p[a] > hi[a] + reach));
        if !apart {
            out.push(Surface::new(v.map(|p| p.map(|c| c as f64)), true));
        }
    }
    out
}

/// Builds the field of a plan: voxelize, apply the authored ops, check the seam and the budget (spec 122 § 11.2
/// items 4 to 7). `canonical_bytes` is `inputs.canonical` encoded; `ops` holds each volume's op log. The build is
/// `None` exactly when a check failed.
pub(crate) fn build(
    inputs: &VoxelInputs<'_>,
    plan: &VoxelPlan,
    canonical_bytes: &[u8],
    ops: &[Option<OpLog>],
) -> Result<(Vec<CheckFinding>, Option<VoxelBuild>), CookError> {
    let _span = tracing::info_span!("voxel_build", volumes = plan.specs.len()).entered();
    let fault = |e: &dyn std::fmt::Display| CookError::Ground(format!("voxel field: {e}"));
    let world = WorldGeom::from_canonical_bytes(canonical_bytes).map_err(|e| fault(&e))?;
    let tris = world_triangles(inputs.canonical);
    let threads = std::thread::available_parallelism()
        .map_or(1, NonZeroUsize::get)
        .min(MAX_THREADS);
    let mut field = VoxelField::new(&plan.specs, Material::AIR).map_err(|e| fault(&e))?;
    for (source, spec) in inputs.volumes.iter().zip(&plan.specs) {
        let surfaces = surfaces(inputs, spec, &tris);
        let volume = Volume {
            source,
            spec,
            ground: inputs.ground,
            lattice: &inputs.canonical.lattice,
            world: &world,
            surfaces: &surfaces,
        };
        let slabs: Vec<usize> = (0..usize::from(spec.bricks[2])).collect();
        for batch in slabs.chunks(threads) {
            for bricks in run_slabs(&volume, batch)? {
                for (at, cells) in bricks {
                    field.write_brick(at, &cells).map_err(|e| fault(&e))?;
                }
            }
            // Ops can only free part of what the surfaces fill, so a field this far over fails either way.
            if field.resident_bytes() / 2 > inputs.cap_bytes {
                return Ok((vec![budget(field.resident_bytes(), inputs.cap_bytes)], None));
            }
        }
    }
    let threads = NonZeroUsize::new(threads).unwrap_or(NonZeroUsize::MIN);
    let mut op_report = OpReport::default();
    for ((source, spec), log) in inputs.volumes.iter().zip(&plan.specs).zip(ops) {
        for (i, op) in log.iter().flat_map(OpLog::ops).enumerate() {
            field
                .apply_authored(spec.id, op, threads, &mut op_report)
                .map_err(|e| {
                    CookError::Document(MeshLayersError::Invalid(format!(
                        "volume `{}` op {i}: {e}",
                        source.id
                    )))
                })?;
        }
    }
    let mut out = Vec::new();
    let mut steps = Vec::new();
    for (vi, source) in inputs.volumes.iter().enumerate() {
        let (finding, step_um) = ring_step(
            inputs,
            source,
            &plan.specs[vi],
            &plan.domains[vi],
            &plan.cuts[vi],
            &field,
        );
        out.push(finding);
        steps.push(step_um);
    }
    let resident_bytes = field.resident_bytes();
    out.push(budget(resident_bytes, inputs.cap_bytes));
    if out.iter().any(|c| !c.passed) {
        return Ok((out, None));
    }
    let mut file = Vec::new();
    field.encode(&mut file);
    let field_hash = field.field_hash();
    let read = VoxelField::decode(&file).map_err(|e| fault(&e))?;
    if read.field_hash() != field_hash {
        return Err(fault(&"the written file reads back to another hash"));
    }
    let counts: BTreeMap<u16, BrickCounts> = field
        .brick_counts()
        .into_iter()
        .map(|(id, c)| (id.0, c))
        .collect();
    let mut table = Vec::new();
    let mut volumes = Vec::new();
    for (vi, (source, spec)) in inputs.volumes.iter().zip(&plan.specs).enumerate() {
        let hole = source.hole_id().to_string();
        table.push(CookedVoxelVolume {
            spec: *spec,
            hole: hole.clone(),
            field_hash,
        });
        let count = |f: fn(&BrickCounts) -> u32| counts.get(&spec.id.0).map_or(0, f);
        volumes.push(VoxelVolumeReport {
            id: source.id.clone(),
            hole,
            origin_mm: spec.origin_mm,
            bricks: spec.bricks,
            voxel_mm: spec.voxel_mm,
            rim: spec.rim,
            domain: plan.domains[vi],
            cut_triangles: plan.cuts[vi].cut.len() as u32,
            rings: plan.cuts[vi].rings.clone(),
            moved_triangles: plan.moved.values().filter(|&&v| v == vi).count() as u32,
            air_bricks: count(|c| c.air),
            solid_bricks: count(|c| c.solid),
            dense_bricks: count(|c| c.dense),
            ring_step_um: steps[vi],
        });
    }
    let report = VoxelCookReport {
        volumes,
        resident_bytes,
        cap_bytes: inputs.cap_bytes,
    };
    Ok((out, Some(VoxelBuild { file, table, report })))
}

/// The brick layers of `batch`, one thread each, in order.
fn run_slabs(volume: &Volume<'_>, batch: &[usize]) -> Result<Vec<Vec<(BrickCoord, BrickCells)>>, CookError> {
    std::thread::scope(|scope| {
        let handles: Vec<_> = batch
            .iter()
            .map(|&brick_z| scope.spawn(move || volume.slab(brick_z)))
            .collect();
        handles
            .into_iter()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|_| Err(CookError::Ground("a voxel cook thread stopped".to_string())))
            })
            .collect()
    })
}

fn budget(resident: u64, cap: u64) -> CheckFinding {
    let mut finding = fail(
        "voxel_over_budget",
        "voxel_volumes",
        format!("{resident} resident bytes, at most {cap}"),
    );
    finding.passed = resident <= cap;
    finding
}

/// `voxel_ring_step`: the ground and the field's floor meet along the seam (spec 122 § 11.2 item 6). Visits every
/// lattice-edge crossing of the domain's border, every vertex of the render ring and every midpoint of its edges.
fn ring_step(
    inputs: &VoxelInputs<'_>,
    source: &VoxelVolumeSource,
    spec: &VolumeSpec,
    domain: &DomainRect,
    cut: &MouthCut,
    field: &VoxelField,
) -> (CheckFinding, u32) {
    const CODE: &str = "voxel_ring_step";
    let lattice = &inputs.canonical.lattice;
    let mut points: Vec<[i64; 2]> = rect_crossings(lattice, domain.min_mm, domain.max_mm)
        .into_iter()
        .map(|p| p.map(|c| c.round_ties_even() as i64))
        .collect();
    for ring in &cut.rings {
        for (k, &(i, j)) in ring.iter().enumerate() {
            let (a, b) = ring[(k + 1) % ring.len()];
            let here = [lattice.vertex_mm(i), lattice.vertex_mm(j)];
            let next = [lattice.vertex_mm(a), lattice.vertex_mm(b)];
            points.push(here);
            points.push([0, 1].map(|c| (here[c] + next[c]).div_euclid(2)));
        }
    }
    let mut worst = ([0i64; 2], -1.0f64);
    for &p in &points {
        let ground = ground_mm_at(inputs.ground, lattice, p[0] as f64, p[1] as f64);
        let mut step = f64::INFINITY;
        for floor in column_floors(field, spec, p) {
            let d = floor as f64 - ground;
            let d = if d < 0.0 { -d } else { d };
            if d < step {
                step = d;
            }
        }
        if step > worst.1 {
            worst = (p, step);
        }
    }
    let at = format!("{} at ({}, {}) mm", location(source), worst.0[0], worst.0[1]);
    if worst.1.is_infinite() {
        return (fail(CODE, &at, "the field has no floor under the seam"), u32::MAX);
    }
    let mut finding = fail(
        CODE,
        &at,
        format!(
            "{:.3} mm over {} points, at most {} mm",
            worst.1,
            points.len(),
            inputs.seam_mm
        ),
    );
    finding.passed = worst.1 <= f64::from(inputs.seam_mm);
    (finding, (worst.1 * 1000.0).ceil() as u32)
}

/// The floors of the field's column at a world point, ascending (spec 122 § 10.2): the four lattice columns around
/// it weighted bilinearly, a floor where the sum goes from solid to free, rounded down to the millimetre.
fn column_floors(field: &VoxelField, spec: &VolumeSpec, at: [i64; 2]) -> Vec<i64> {
    let v = i64::from(spec.voxel_mm);
    let origin = spec.origin_mm.map(i64::from);
    let [nx, ny, nz] = spec.points().map(i64::from);
    let (dx, dz) = (at[0] - origin[0], at[1] - origin[2]);
    let (ix, iz) = (dx.div_euclid(v), dz.div_euclid(v));
    if ix < 0 || iz < 0 || ix + 1 >= nx || iz + 1 >= nz {
        return Vec::new();
    }
    let (fx, fz) = (dx.rem_euclid(v), dz.rem_euclid(v));
    let level = |y: i64| -> i64 {
        [(0, 0), (1, 0), (0, 1), (1, 1)]
            .iter()
            .map(|&(a, b)| {
                let weight = (if a == 1 { fx } else { v - fx }) * (if b == 1 { fz } else { v - fz });
                let voxel = field.voxel(VoxelCoord {
                    volume: spec.id,
                    x: (ix + a) as u16,
                    y: y as u16,
                    z: (iz + b) as u16,
                });
                // The four points are in the volume: `ix`, `iz` and `y` are inside its counts.
                i64::from(voxel.unwrap_or(Voxel::AIR).dist) * weight
            })
            .sum()
    };
    let mut out = Vec::new();
    let mut below = level(0);
    for y in 1..ny {
        let here = level(y);
        if below < 0 && here >= 0 {
            out.push(origin[1] + (y - 1) * v + (-below * v).div_euclid(here - below));
        }
        below = here;
    }
    out
}

impl VoxelPlan {
    /// Takes the triangles inside a volume out of the canonical set. The others keep their indices, so a section's
    /// ranges may now name indices no triangle has; a tile left empty goes.
    pub(crate) fn take_moved(&self, canonical: &mut WorldGeomCooked) {
        for tile in &mut canonical.tiles {
            tile.triangles
                .retain(|t| !self.moved.contains_key(&(t.layer, t.index)));
        }
        canonical.tiles.retain(|t| !t.triangles.is_empty());
    }
}

/// Each volume's footprint as an XZ rectangle, world millimetres: the nested ground keeps full pitch there, so the
/// seam compares the field with the ground the sim stands on. Empty for a box the plan refuses.
pub(crate) fn footprints(volumes: &[VoxelVolumeSource], lattice: &LatticeConstants) -> Vec<[[i64; 2]; 2]> {
    volumes
        .iter()
        .filter_map(|volume| snap(volume, 0, lattice).ok())
        .map(|spec| {
            let (lo, hi) = spec.box_mm();
            [[lo[0], lo[2]], [hi[0], hi[2]]]
        })
        .collect()
}

/// The voxel step at the end of a cook: checks the volumes against the finished static world, builds the field, moves
/// the triangles inside the volumes out of the canonical section and writes the table into it. Appends its checks to
/// `bake`, and names the final canonical section there. Returns the report and the `.voxfield` bytes.
///
/// # Errors
///
/// [`CookError::Checks`] with every finding when a check failed, the audit's own ones included.
pub(crate) fn run(
    inputs: &VoxelInputs<'_>,
    canonical_bytes: &[u8],
    ops: &[Option<OpLog>],
    bake: &mut TerrainBakeReport,
) -> Result<(WorldGeomCooked, VoxelBuild), CookError> {
    let (findings, plan) = plan(inputs)?;
    bake.checks.extend(findings);
    // A static world that fails its own audit is not worth a field: its findings are the answer.
    let audited = bake.checks.iter().all(|c| c.passed || c.waived);
    let Some(plan) = plan.filter(|_| audited) else {
        return Err(refused(bake));
    };
    let (findings, build) = build(inputs, &plan, canonical_bytes, ops)?;
    bake.checks.extend(findings);
    let Some(build) = build else {
        return Err(refused(bake));
    };
    let mut canonical = inputs.canonical.clone();
    plan.take_moved(&mut canonical);
    canonical.voxels = build.table.clone();
    let fault = |e: crate::cooked::GeomLoadError| CookError::Ground(e.to_string());
    canonical.check().map_err(fault)?;
    let hash = crate::cooked::content_hash_of(&canonical).map_err(fault)?;
    bake.content_hash = hash.iter().map(|b| format!("{b:02x}")).collect();
    bake.memory_bytes = crate::pitch::sim_ground_bytes(&canonical);
    Ok((canonical, build))
}

fn refused(bake: &TerrainBakeReport) -> CookError {
    let mut bake = bake.clone();
    bake.passed = false;
    CookError::Checks(bake)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LO: [i64; 3] = [0, 0, 0];
    const HI: [i64; 3] = [1000, 1000, 1000];

    /// Overlap without a corner in the box, contact on a face, and the diagonal gap that no box axis separates.
    #[test]
    fn a_triangle_meets_the_open_box_exactly() {
        let meets = |v: [[i64; 3]; 3]| triangle_meets_box(&v, LO, HI);
        assert!(
            meets([[100, 100, 100], [200, 100, 100], [100, 200, 100]]),
            "inside"
        );
        assert!(
            meets([[-9000, 500, -9000], [9000, 500, -9000], [0, 500, 20_000]]),
            "around"
        );
        assert!(
            meets([[-500, 500, 500], [1500, 501, 500], [1500, 502, 501]]),
            "through"
        );
        assert!(
            !meets([[1000, 0, 0], [1000, 1000, 0], [1000, 0, 1000]]),
            "on a face"
        );
        assert!(
            meets([[999, 0, 0], [999, 1000, 0], [999, 0, 1000]]),
            "one millimetre in"
        );
        // x + z = 2000 touches the box at one edge; its bounds overlap the box.
        assert!(
            !meets([[2000, 0, 0], [0, 0, 2000], [0, 1000, 2000]]),
            "on an edge"
        );
        assert!(
            !meets([[2100, 0, 0], [0, 0, 2100], [0, 1000, 2100]]),
            "past an edge"
        );
        assert!(
            meets([[1900, -10, 0], [0, -10, 1900], [0, 3000, 1900]]),
            "over an edge"
        );
    }

    /// The nearest point is in the face, on an edge or at a corner, for either winding and for a triangle without
    /// area.
    #[test]
    fn the_distance_is_to_the_nearest_part_of_the_triangle() {
        let v = [[0.0, 0.0, 0.0], [4.0, 0.0, 0.0], [0.0, 0.0, 4.0]];
        let flat = [[0.0, 0.0, 0.0], [4.0, 0.0, 0.0], [2.0, 0.0, 0.0]];
        for s in [Surface::new(v, false), Surface::new([v[0], v[2], v[1]], false)] {
            for (p, want) in [
                ([1.0, 3.0, 1.0], 9.0),
                ([1.0, -2.0, 1.0], 4.0),
                ([2.0, 0.0, -3.0], 9.0),
                ([-3.0, 4.0, 2.0], 25.0),
                ([-1.0, 2.0, -2.0], 9.0),
                ([7.0, 0.0, -4.0], 25.0),
                ([4.0, 1.0, 4.0], 9.0),
                ([1.0, 0.0, 1.0], 0.0),
            ] {
                assert!((s.distance_squared(p) - want).abs() < 1e-9, "{p:?}");
            }
        }
        let s = Surface::new(flat, false);
        assert!((s.distance_squared([3.0, 2.0, 0.0]) - 4.0).abs() < 1e-9);
        assert!((s.distance_squared([7.0, 4.0, 0.0]) - 25.0).abs() < 1e-9);
    }
}
