// SPDX-License-Identifier: MPL-2.0
//! Offline heightfield raising, hollow floors, mouth holes and solid lintels.
//!
//! [`carve`] returns an independent height grid and triangles for [`StaticTriSet`]. It changes no
//! simulation state. Bake once, then save the returned grid and merged static set using their
//! existing snapshot codecs. Scratch maps and the [`Carve`] diagnostic buffers are not tick state.
//!
//! Sample and cell keys are visited in ascending stored `(column, row)` order. Floor faces follow
//! each cell's [`TriangleSource`] triangle 0 then triangle 1. Solid faces are lintels first (mouth
//! order, top, bottom, then perimeter edges), steep floors next, reversed raised faces last. Hole
//! rectangles follow row then column. Merging preserves this order within the floor and solid lists;
//! the static store drops degenerate triangles and assigns dense ids in its documented build order.

use std::collections::{BTreeMap, BTreeSet};

use crate::det_math::{DetMath, Mode, PortableTrig};
use crate::float::{det_max, det_min};
use crate::geom::height::{HeightGrid, HeightInterp, Scale};
use crate::geom::tri_source::TriangleSource;
use crate::geom::tris::{StaticTriSet, SurfacesError, height_on_tri};

/// Three world-space vertices, wound counterclockwise when viewed from the outside.
pub type Tri = [[f32; 3]; 3];

/// Default cap on distinct raised samples. Once full, existing entries still accept higher tops.
pub const MAX_RAISED_SAMPLES: usize = 1 << 18;

/// Bake thresholds in world meters and unit-normal coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CarveParams {
    /// Raise only when `top > ground + raise_min` (one rounded addition).
    pub raise_min: f32,
    /// Hollow only when `roof >= ground + hollow_min` (one rounded addition).
    pub hollow_min: f32,
    /// Required opening height above both neighboring ground corners.
    pub mouth_headroom: f32,
    /// Upward shell classification threshold for [`split_shell`].
    pub top_min_ny: f32,
    /// Minimum upward unit normal of a generated floor.
    pub floor_min_ny: f32,
    /// Minimum downward unit normal magnitude of a generated ceiling.
    pub ceiling_min_ny: f32,
    /// Maximum distinct samples selected in input-triangle rasterization order, capped at
    /// [`MAX_RAISED_SAMPLES`]. Zero disables raising.
    pub max_raised_samples: usize,
    /// Barycentric slack passed to the shared [`height_on_tri`] helper.
    pub edge_slack: f32,
    /// Normal length at or below which the triangle is degenerate.
    pub normal_epsilon: f32,
    /// Absolute determinant below which a segment is parallel to a face.
    pub segment_epsilon: f32,
    /// Squared cross-product length at or below which a clipped triangle is discarded.
    pub clip_area_sq_min: f32,
}

impl Default for CarveParams {
    /// Zero clearance/raising thresholds, horizontal split at zero, 60-degree floor/ceiling
    /// limits, zero geometry tolerances, and a bounded sample count. Games supply their own
    /// clearance and shell-classification thresholds.
    fn default() -> Self {
        Self {
            raise_min: 0.0,
            hollow_min: 0.0,
            mouth_headroom: 0.0,
            top_min_ny: 0.0,
            floor_min_ny: 0.5,
            ceiling_min_ny: 0.5,
            max_raised_samples: MAX_RAISED_SAMPLES,
            edge_slack: 0.0,
            normal_epsilon: 0.0,
            segment_epsilon: 0.0,
            clip_area_sq_min: 0.0,
        }
    }
}

impl CarveParams {
    fn valid(&self) -> bool {
        [
            self.raise_min,
            self.hollow_min,
            self.mouth_headroom,
            self.edge_slack,
            self.normal_epsilon,
            self.segment_epsilon,
            self.clip_area_sq_min,
        ]
        .into_iter()
        .all(|x| x.is_finite() && x >= 0.0)
            && [self.top_min_ny, self.floor_min_ny, self.ceiling_min_ny]
                .into_iter()
                .all(|x| x.is_finite() && (0.0..=1.0).contains(&x))
    }
}

/// Caller-supplied height storage conversion. Implementations must be pure and use Strict math.
pub trait HeightQuantizer {
    /// Convert world `height` to a raw sample for a grid whose decoded height is
    /// `raw * height_scale`. The bake reads that rounded product back before making geometry.
    /// A quantizer may round or saturate; a non-finite raw or decoded result is rejected.
    fn raw_sample(&self, height: f32, height_scale: Scale) -> f32;
}

/// Invert `height_scale` on `height` (`height / s` for [`Scale::Mul`], `height * s` for
/// [`Scale::Div`]), with no intentional quantization.
#[derive(Clone, Copy, Debug, Default)]
pub struct IdentityQuantizer;

impl HeightQuantizer for IdentityQuantizer {
    fn raw_sample(&self, height: f32, height_scale: Scale) -> f32 {
        height_scale.invert(height)
    }
}

/// One sample selected for raising, in ascending stored `(ix, iz)` order.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RaisedSample {
    /// Stored sample column, including the grid's mirror convention.
    pub ix: usize,
    /// Stored sample row.
    pub iz: usize,
    /// World x coordinate.
    pub x: f32,
    /// World z coordinate.
    pub z: f32,
    /// Decoded height before the bake.
    pub before: f32,
    /// Decoded height after quantization and storage.
    pub after: f32,
}

/// Transient bake output. Persistent geometry uses the grid and static set's existing codecs.
#[derive(Clone, Debug, Default)]
pub struct Carve {
    /// Cloned and raised heightfield with rebuilt peak bounds; `None` when no sample was selected.
    pub map: Option<HeightGrid>,
    /// Old terrain under hollows and the adjoining ground, classified as floors.
    pub floors: Vec<Tri>,
    /// Solid lintels, steep terrain and downward-facing raised terrain.
    pub walls: Vec<Tri>,
    /// Mouth lintels, also present at the beginning of [`Carve::walls`].
    pub lintels: Vec<Tri>,
    /// One rectangular terrain hole per contiguous run of mouth cells along a row.
    pub holes: Vec<Vec<[f32; 2]>>,
    /// Selected samples in deterministic order.
    pub raised: Vec<RaisedSample>,
    /// Counts of selected samples, hollow cells and mouth cells.
    pub counts: (usize, usize, usize),
}

impl Carve {
    /// Merge the floors, solid faces and mouth holes while preserving the base fingerprint.
    /// The base contains the original placed shell collisions; this adds the derived terrain
    /// and mouth geometry.
    ///
    /// # Errors
    /// Returns the static set's validation error if its geometry limits are exceeded.
    pub fn merge_into(&self, base: &StaticTriSet) -> Result<StaticTriSet, SurfacesError> {
        base.merged_with_holes(&self.floors, &self.walls, &self.holes)
    }
}

/// Invalid bake input. No caller-owned data is modified on error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CarveError {
    /// A threshold is non-finite, negative or outside its unit-normal range.
    InvalidParams,
    /// A coordinate, sample, decoded height or arithmetic extent is non-finite.
    NotFinite,
    /// Only a two-triangle grid without overlay patches and with positive height scale is supported.
    UnsupportedGrid,
    /// The grid's stable triangle ids cannot fit in `u32`.
    TriangleIdOverflow,
    /// The quantizer returned a non-finite raw or decoded height.
    Quantization,
}

impl core::fmt::Display for CarveError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::InvalidParams => "invalid cave carve thresholds",
            Self::NotFinite => "non-finite cave carve geometry",
            Self::UnsupportedGrid => "cave carve requires an unpatched two-triangle grid with positive scale",
            Self::TriangleIdOverflow => "cave carve triangle ids exceed u32",
            Self::Quantization => "cave carve quantizer returned a non-finite height",
        })
    }
}

impl std::error::Error for CarveError {}

impl CarveError {
    /// Stable lowercase diagnostic code for a bake host's structured error response.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::InvalidParams => "carve_invalid_params",
            Self::NotFinite => "carve_not_finite",
            Self::UnsupportedGrid => "carve_unsupported_grid",
            Self::TriangleIdOverflow => "carve_triangle_id_overflow",
            Self::Quantization => "carve_quantization",
        }
    }
}

/// An outward-wound mesh separated into faces used by the bake.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ShellFaces {
    /// Upward exterior faces that raise the heightfield.
    pub tops: Vec<Tri>,
    /// Downward interior faces that establish hollow openings.
    pub roofs: Vec<Tri>,
    /// Remaining faces that can block a mouth.
    pub sides: Vec<Tri>,
}

struct Grid<'a> {
    map: &'a HeightGrid,
    params: &'a CarveParams,
    max_x: usize,
    max_z: usize,
}

impl Grid<'_> {
    fn x(&self, ix: usize) -> f32 {
        let world = if self.map.frame().mirror_x {
            self.max_x - ix
        } else {
            ix
        };
        self.map.frame().origin[0] + world as f32 * self.map.frame().spacing
    }

    fn z(&self, iz: usize) -> f32 {
        self.map.frame().origin[1] + iz as f32 * self.map.frame().spacing
    }

    fn height(&self, ix: usize, iz: usize) -> f32 {
        self.map.sample(ix, iz)
    }

    fn ix_range(&self, x0: f32, x1: f32) -> Option<(usize, usize)> {
        let frame = self.map.frame();
        let lo = (x0 - frame.origin[0]) / frame.spacing;
        let hi = (x1 - frame.origin[0]) / frame.spacing;
        if frame.mirror_x {
            index_range(self.max_x as f32 - hi, self.max_x as f32 - lo, self.max_x)
        } else {
            index_range(lo, hi, self.max_x)
        }
    }

    fn iz_range(&self, z0: f32, z1: f32) -> Option<(usize, usize)> {
        let frame = self.map.frame();
        index_range(
            (z0 - frame.origin[1]) / frame.spacing,
            (z1 - frame.origin[1]) / frame.spacing,
            self.max_z,
        )
    }
}

/// Enumerate the grid's own two triangles, replacing only their heights.
fn cell_triangles(g: &Grid<'_>, cx: usize, cz: usize, height: &dyn Fn(usize, usize) -> f32) -> Vec<Tri> {
    let world_col = if g.map.frame().mirror_x {
        g.max_x - 1 - cx
    } else {
        cx
    };
    let first = 2 * (cz * g.max_x + world_col);
    (0..2)
        .filter_map(|i| g.map.triangle_by_id((first + i) as u32))
        .map(|source| {
            source.vertices.map(|p| {
                let frame = g.map.frame();
                let col = ((p.x - frame.origin[0]) / frame.spacing).round() as usize;
                let col = col.min(g.max_x);
                let ix = if frame.mirror_x { g.max_x - col } else { col };
                let iz = (((p.z - frame.origin[1]) / frame.spacing).round() as usize).min(g.max_z);
                [p.x, height(ix, iz), p.z]
            })
        })
        .collect()
}

/// Split an outward-wound shell into upward tops, downward roofs and near-vertical sides.
///
/// Normal components are `(b-a) × (c-a)`; length squared adds x, y then z, followed by the
/// provider's square root and `normal.y / length`. Degenerate triangles become sides.
///
/// # Errors
/// Returns [`CarveError`] for invalid thresholds or non-finite input coordinates.
pub fn split_shell(mode: Mode, triangles: &[Tri], params: &CarveParams) -> Result<ShellFaces, CarveError> {
    let _guard = mode.enter_step();
    if !params.valid() {
        return Err(CarveError::InvalidParams);
    }
    if !triangles.iter().flatten().flatten().all(|x| x.is_finite()) {
        return Err(CarveError::NotFinite);
    }
    let (mut tops, mut roofs, mut sides) = (Vec::new(), Vec::new(), Vec::new());
    for t in triangles {
        let ny = normal_y(t, params.normal_epsilon);
        if ny > params.top_min_ny {
            tops.push(*t);
        } else if ny < -params.top_min_ny {
            roofs.push(*t);
        } else {
            sides.push(*t);
        }
    }
    Ok(ShellFaces { tops, roofs, sides })
}

/// Bake placed upward `tops`, downward `roofs` and upright `sides` into a heightfield.
///
/// The largest top per sample wins; the lowest roof meeting `ground + hollow_min` determines
/// its hollow opening. Quantization runs once per selected sample in stored-key order. A mouth
/// needs an unraised corner below `raised - mouth_headroom`, an opening at least
/// `max(inside_ground, outside_ground) + mouth_headroom`, and a clear segment at
/// `max(inside_ground, outside_ground) + mouth_headroom * 0.5`. Each operation rounds to f32;
/// comparisons include boundary contacts. The grid's own triangle enumeration supplies every
/// floor, ceiling and lintel; no cell diagonal is defined here.
///
/// # Errors
/// Returns [`CarveError`] for invalid parameters, non-finite inputs or quantized heights,
/// unsupported interpolation/patches, or too many grid triangles for stable ids.
pub fn carve<Q: HeightQuantizer + ?Sized>(
    mode: Mode,
    map: &HeightGrid,
    tops: &[Tri],
    roofs: &[Tri],
    sides: &[Tri],
    params: &CarveParams,
    quantizer: &Q,
) -> Result<Carve, CarveError> {
    let _guard = mode.enter_step();
    if !params.valid() {
        return Err(CarveError::InvalidParams);
    }
    if !matches!(map.interp(), HeightInterp::TwoTriangle { .. })
        || !map.patches().is_empty()
        || map.frame().height_scale.value() <= 0.0
    {
        return Err(CarveError::UnsupportedGrid);
    }
    let (w, d) = (map.cols(), map.rows());
    if (w - 1)
        .checked_mul(d - 1)
        .and_then(|v| v.checked_mul(2))
        .is_none_or(|v| v > u32::MAX as usize)
    {
        return Err(CarveError::TriangleIdOverflow);
    }
    if !map.frame().height_scale.value().is_finite()
        || !map.frame().origin.into_iter().all(f32::is_finite)
        || !map
            .raw_samples()
            .iter()
            .all(|v| v.is_finite() && map.frame().height_scale.apply(*v).is_finite())
        || !tops
            .iter()
            .chain(roofs)
            .chain(sides)
            .flatten()
            .flatten()
            .all(|v| v.is_finite())
    {
        return Err(CarveError::NotFinite);
    }
    let g = Grid {
        map,
        params,
        max_x: w - 1,
        max_z: d - 1,
    };
    if !g.x(0).is_finite() || !g.x(g.max_x).is_finite() || !g.z(g.max_z).is_finite() {
        return Err(CarveError::NotFinite);
    }
    if tops.is_empty() {
        return Ok(Carve::default());
    }

    // The top of the rock over each sample the classes cover.
    let mut raised: BTreeMap<(usize, usize), f32> = BTreeMap::new();
    rasterise(&g, tops, |(ix, iz), top| {
        if top <= g.height(ix, iz) + params.raise_min {
            return;
        }
        let room = raised.len() < params.max_raised_samples.min(MAX_RAISED_SAMPLES);
        let v = match raised.entry((ix, iz)) {
            std::collections::btree_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::btree_map::Entry::Vacant(e) if room => e.insert(top),
            std::collections::btree_map::Entry::Vacant(_) => return,
        };
        *v = det_max(*v, top);
    });
    if raised.is_empty() {
        return Ok(Carve::default());
    }
    // Raised samples under a roof with room over the ground: the hollow of the cave. The rest of
    // the raised samples are solid rock up to the top.
    // The lowest such roof over each, the piece's opening height there.
    let mut roof_at: BTreeMap<(usize, usize), f32> = BTreeMap::new();
    rasterise(&g, roofs, |k, roof| {
        if raised.contains_key(&k) && roof >= g.height(k.0, k.1) + params.hollow_min {
            let v = roof_at.entry(k).or_insert(roof);
            *v = det_min(*v, roof);
        }
    });
    let hollow: BTreeSet<(usize, usize)> = roof_at.keys().copied().collect();
    let quantised: BTreeMap<(usize, usize), f32> = raised
        .iter()
        .map(|(&k, &top)| (k, quantizer.raw_sample(top, map.frame().height_scale)))
        .collect();
    if quantised
        .values()
        .any(|v| !v.is_finite() || !map.frame().height_scale.apply(*v).is_finite())
    {
        return Err(CarveError::Quantization);
    }
    let new_h = |ix: usize, iz: usize| -> f32 {
        quantised
            .get(&(ix, iz))
            .map_or_else(|| g.height(ix, iz), |&r| map.frame().height_scale.apply(r))
    };
    // The cave's floor: the old ground in the hollow, the rock's top elsewhere.
    let floor_h = |ix: usize, iz: usize| -> f32 {
        if hollow.contains(&(ix, iz)) {
            g.height(ix, iz)
        } else {
            new_h(ix, iz)
        }
    };

    // Cells with a hollow corner, and which of them are mouths: open on low ground.
    let mut cells: BTreeSet<(usize, usize)> = BTreeSet::new();
    for &(ix, iz) in &hollow {
        for (cx, cz) in [
            (ix.wrapping_sub(1), iz.wrapping_sub(1)),
            (ix, iz.wrapping_sub(1)),
            (ix.wrapping_sub(1), iz),
            (ix, iz),
        ] {
            if cx < g.max_x && cz < g.max_z {
                cells.insert((cx, cz));
            }
        }
    }
    let corners = |cx: usize, cz: usize| [(cx, cz), (cx + 1, cz), (cx, cz + 1), (cx + 1, cz + 1)];
    // The piece's opening height over a cell: its lowest roof over the hollow corners.
    let opening = |cx: usize, cz: usize| {
        corners(cx, cz)
            .iter()
            .filter_map(|k| roof_at.get(k))
            .copied()
            .fold(f32::MAX, det_min)
    };
    // Every face of the pieces, with its box, for the test that a cell is open through them.
    let faces: Vec<(Tri, [f32; 3], [f32; 3])> = tops
        .iter()
        .chain(roofs)
        .chain(sides)
        .map(|t| {
            let (mut lo, mut hi) = ([f32::MAX; 3], [f32::MIN; 3]);
            for p in t {
                for i in 0..3 {
                    lo[i] = det_min(lo[i], p[i]);
                    hi[i] = det_max(hi[i], p[i]);
                }
            }
            (*t, lo, hi)
        })
        .collect();
    let blocked = |p: [f32; 3], q: [f32; 3]| {
        faces.iter().any(|(t, lo, hi)| {
            (0..3).all(|i| det_min(p[i], q[i]) <= hi[i] && det_max(p[i], q[i]) >= lo[i])
                && segment_crosses(p, q, t, params.segment_epsilon)
        })
    };
    let mouths: BTreeSet<(usize, usize)> = cells
        .iter()
        .copied()
        .filter(|&(cx, cz)| {
            let top = opening(cx, cz);
            let ks = corners(cx, cz);
            ks.iter().filter(|k| hollow.contains(k)).any(|&(hx, hz)| {
                ks.iter().filter(|k| !quantised.contains_key(k)).any(|&(ox, oz)| {
                    let (floor, ground) = (g.height(hx, hz), g.height(ox, oz));
                    // Low ground beside the rock, room under the piece's roof, and nothing of
                    // the piece between the two corners at a craft's height.
                    let y = det_max(floor, ground) + params.mouth_headroom * 0.5;
                    ground < new_h(hx, hz) - params.mouth_headroom
                        && top >= det_max(floor, ground) + params.mouth_headroom
                        && !blocked([g.x(hx), y, g.z(hz)], [g.x(ox), y, g.z(oz)])
                })
            })
        })
        .collect();

    // The covered ground: every cave cell, and the cells round a mouth (the hole's edge).
    let mut floor_cells = cells.clone();
    for &(cx, cz) in &mouths {
        for dz in 0..3usize {
            for dx in 0..3usize {
                let (x, z) = ((cx + dx).wrapping_sub(1), (cz + dz).wrapping_sub(1));
                if x < g.max_x && z < g.max_z {
                    floor_cells.insert((x, z));
                }
            }
        }
    }
    let mut out = Carve {
        counts: (quantised.len(), cells.len(), mouths.len()),
        ..Carve::default()
    };
    out.lintels = lintels(&g, &mouths, &opening, &new_h, &floor_h);
    out.walls.extend(out.lintels.iter().copied());
    for &(cx, cz) in &floor_cells {
        for t in cell_triangles(&g, cx, cz, &floor_h) {
            if normal_y(&t, params.normal_epsilon) >= params.floor_min_ny {
                out.floors.push(t);
            } else {
                out.walls.push(t);
            }
        }
    }
    // The roof: the raised cells over the hollow facing down, flat enough to be ceilings, and
    // every face of a cell closed on low ground (the piece's side stands between), so a craft
    // inside is held where the rock is drawn.
    for &(cx, cz) in &cells {
        if mouths.contains(&(cx, cz)) {
            continue;
        }
        let side = corners(cx, cz).iter().any(|k| !quantised.contains_key(k));
        for t in cell_triangles(&g, cx, cz, &new_h) {
            let down = [t[0], t[2], t[1]];
            if side || normal_y(&down, params.normal_epsilon) <= -params.ceiling_min_ny {
                out.walls.push(down);
            }
        }
    }
    // Mouth holes, one rectangle per run of cells along a row.
    let mut rows: Vec<(usize, usize)> = mouths.iter().map(|&(x, z)| (z, x)).collect();
    rows.sort_unstable();
    let rect = |cz: usize, a: usize, b: usize| {
        let (x0, x1) = (g.x(b + 1), g.x(a));
        let (z0, z1) = (g.z(cz), g.z(cz + 1));
        vec![[x0, z0], [x1, z0], [x1, z1], [x0, z1]]
    };
    let mut run: Option<(usize, usize, usize)> = None;
    for (cz, cx) in rows {
        run = match run {
            Some((rz, a, b)) if rz == cz && b + 1 == cx => Some((rz, a, cx)),
            Some((rz, a, b)) => {
                out.holes.push(rect(rz, a, b));
                Some((cz, cx, cx))
            }
            None => Some((cz, cx, cx)),
        };
    }
    if let Some((rz, a, b)) = run {
        out.holes.push(rect(rz, a, b));
    }

    let mut new_map = map.clone();
    for (&(ix, iz), &raw) in &quantised {
        // In range by construction.
        new_map.set_raw_sample(ix, iz, raw);
    }
    new_map.rebuild_peaks();
    out.raised = quantised
        .keys()
        .map(|&(ix, iz)| RaisedSample {
            ix,
            iz,
            x: g.x(ix),
            z: g.z(iz),
            before: g.height(ix, iz),
            after: new_h(ix, iz),
        })
        .collect();
    out.map = Some(new_map);
    Ok(out)
}

fn index_range(lo: f32, hi: f32, max: usize) -> Option<(usize, usize)> {
    if !(lo.is_finite() && hi.is_finite()) || hi < 0.0 || lo > max as f32 {
        return None;
    }
    let a = det_max(lo, 0.0).ceil() as usize;
    let b = det_min(hi, max as f32) as usize;
    // Converting the maximum to f32 can round past the last integer sample.
    let (a, b) = (a.min(max), b.min(max));
    (a <= b).then_some((a, b))
}

/// The unit normal's y of `t`, wound as given.
fn normal_y(t: &Tri, epsilon: f32) -> f32 {
    let u = [t[1][0] - t[0][0], t[1][1] - t[0][1], t[1][2] - t[0][2]];
    let v = [t[2][0] - t[0][0], t[2][1] - t[0][1], t[2][2] - t[0][2]];
    let n = [
        u[1] * v[2] - u[2] * v[1],
        u[2] * v[0] - u[0] * v[2],
        u[0] * v[1] - u[1] * v[0],
    ];
    let len = DetMath::sqrt(&PortableTrig, n[0] * n[0] + n[1] * n[1] + n[2] * n[2]);
    if len > epsilon { n[1] / len } else { 0.0 }
}

/// Whether the segment `p`..`q` crosses `t` (ends and edges included).
fn segment_crosses(p: [f32; 3], q: [f32; 3], t: &Tri, epsilon: f32) -> bool {
    let sub = |a: [f32; 3], b: [f32; 3]| [a[0] - b[0], a[1] - b[1], a[2] - b[2]];
    let cross = |a: [f32; 3], b: [f32; 3]| {
        [
            a[1] * b[2] - a[2] * b[1],
            a[2] * b[0] - a[0] * b[2],
            a[0] * b[1] - a[1] * b[0],
        ]
    };
    let dot = |a: [f32; 3], b: [f32; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    let (e1, e2, d) = (sub(t[1], t[0]), sub(t[2], t[0]), sub(q, p));
    let h = cross(d, e2);
    let det = dot(e1, h);
    if det == 0.0 || det.abs() < epsilon {
        return false;
    }
    let s = sub(p, t[0]);
    let u = dot(s, h) / det;
    if !(0.0..=1.0).contains(&u) {
        return false;
    }
    let qv = cross(s, e1);
    let v = dot(d, qv) / det;
    if v < 0.0 || u + v > 1.0 {
        return false;
    }
    (0.0..=1.0).contains(&(dot(e2, qv) / det))
}

/// The part of `t` where the linear function taking the values `d` at its corners is at least 0,
/// as triangles wound as `t` is.
fn clip_where(t: &Tri, d: [f32; 3], area_sq_min: f32) -> Vec<Tri> {
    let mut poly: Vec<[f32; 3]> = Vec::with_capacity(4);
    for i in 0..3 {
        let j = (i + 1) % 3;
        let (a, b) = (t[i], t[j]);
        if d[i] >= 0.0 {
            poly.push(a);
        }
        if (d[i] >= 0.0) != (d[j] >= 0.0) {
            let k = d[i] / (d[i] - d[j]);
            poly.push([
                a[0] + (b[0] - a[0]) * k,
                a[1] + (b[1] - a[1]) * k,
                a[2] + (b[2] - a[2]) * k,
            ]);
        }
    }
    let area = |t: &Tri| {
        let u = [t[1][0] - t[0][0], t[1][1] - t[0][1], t[1][2] - t[0][2]];
        let v = [t[2][0] - t[0][0], t[2][1] - t[0][1], t[2][2] - t[0][2]];
        let n = [
            u[1] * v[2] - u[2] * v[1],
            u[2] * v[0] - u[0] * v[2],
            u[0] * v[1] - u[1] * v[0],
        ];
        n[0] * n[0] + n[1] * n[1] + n[2] * n[2]
    };
    (1..poly.len().saturating_sub(1))
        .map(|i| [poly[0], poly[i], poly[i + 1]])
        .filter(|t| area(t) > area_sq_min)
        .collect()
}

/// For every sample under one of `tris`, `f(sample, height of the triangle there)`.
fn rasterise(g: &Grid<'_>, tris: &[Tri], mut f: impl FnMut((usize, usize), f32)) {
    for t in tris {
        let (mut lo, mut hi) = ([f32::MAX; 2], [f32::MIN; 2]);
        for p in t {
            (lo[0], lo[1], hi[0], hi[1]) = (
                det_min(lo[0], p[0]),
                det_min(lo[1], p[2]),
                det_max(hi[0], p[0]),
                det_max(hi[1], p[2]),
            );
        }
        let (Some((ix0, ix1)), Some((iz0, iz1))) = (g.ix_range(lo[0], hi[0]), g.iz_range(lo[1], hi[1]))
        else {
            continue;
        };
        for iz in iz0..=iz1 {
            for ix in ix0..=ix1 {
                if let Some(y) = height_on_tri(t[0], t[1], t[2], g.x(ix), g.z(iz), g.params.edge_slack) {
                    f((ix, iz), y);
                }
            }
        }
    }
}

fn lintels(
    g: &Grid<'_>,
    mouths: &BTreeSet<(usize, usize)>,
    opening: &dyn Fn(usize, usize) -> f32,
    new_h: &dyn Fn(usize, usize) -> f32,
    floor_h: &dyn Fn(usize, usize) -> f32,
) -> Vec<Tri> {
    let mut out = Vec::new();
    for &(cx, cz) in mouths {
        let top = opening(cx, cz);
        let over = |i: usize, j: usize| det_max(new_h(i, j), top);
        out.extend(cell_triangles(g, cx, cz, &over));
        for f in cell_triangles(g, cx, cz, floor_h) {
            for c in clip_where(&f, f.map(|p| top - p[1]), g.params.clip_area_sq_min) {
                out.push([c[0], c[2], c[1]].map(|p| [p[0], top, p[2]]));
            }
        }
        let centre = [(g.x(cx) + g.x(cx + 1)) * 0.5, (g.z(cz) + g.z(cz + 1)) * 0.5];
        // Each edge round the cell, with the cell across it.
        let edges = [
            ((cx, cz), (cx + 1, cz), (cx, cz.wrapping_sub(1))),
            ((cx + 1, cz), (cx + 1, cz + 1), (cx + 1, cz)),
            ((cx + 1, cz + 1), (cx, cz + 1), (cx, cz + 1)),
            ((cx, cz + 1), (cx, cz), (cx.wrapping_sub(1), cz)),
        ];
        for (a, b, across) in edges {
            if mouths.contains(&across) && opening(across.0, across.1) <= top {
                continue;
            }
            let (ha, hb) = (over(a.0, a.1), over(b.0, b.1));
            let p = |k: (usize, usize), y: f32| [g.x(k.0), y, g.z(k.1)];
            let (a_low, b_low, a_top, b_top) = (p(a, top), p(b, top), p(a, ha), p(b, hb));
            for (t, tall) in [
                ([a_low, b_low, b_top], hb > top),
                ([a_low, b_top, a_top], ha > top),
            ] {
                if !tall {
                    continue;
                }
                // Wound so its normal points away from the cell's centre.
                let u = [t[1][0] - t[0][0], t[1][1] - t[0][1], t[1][2] - t[0][2]];
                let v = [t[2][0] - t[0][0], t[2][1] - t[0][1], t[2][2] - t[0][2]];
                let (nx, nz) = (u[1] * v[2] - u[2] * v[1], u[0] * v[1] - u[1] * v[0]);
                let mid = [
                    (a_low[0] + b_low[0]) * 0.5 - centre[0],
                    (a_low[2] + b_low[2]) * 0.5 - centre[1],
                ];
                out.push(if nx * mid[0] + nz * mid[1] < 0.0 {
                    [t[0], t[2], t[1]]
                } else {
                    t
                });
            }
        }
    }
    out
}

#[cfg(test)]
#[path = "../../tests/support/oracle_partner_cave_math.rs"]
mod differential;
