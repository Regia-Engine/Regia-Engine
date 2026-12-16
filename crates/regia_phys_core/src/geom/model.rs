// SPDX-License-Identifier: MPL-2.0
// ADR-14206. Mark: adapt. Ported: `ConvexPart` (with `from_points`, `from_points_with` and
// `outside`), `CollisionModel` (with `from_parts`, `merged`, `encode`, `decode`, `fingerprint` and
// `vertex_count`), `DecodeError`, the point canonicalisation, the bounding sphere, `fnv1a`, the
// byte reader and the nine model tests. The module's loaders for the source game's model files are
// not copied. Named issues:
// - the three build constants are `HullParams` fields; the source's values are a test fixture and
//   the public default is neutral (`super::HullParams`); the magic is `RGCOLM01`.
// - `.sqrt()` is the shared `DetMath::sqrt` / `DetMath::sqrt_f64`; the std `min`/`max` calls are `crate::float::det_min`/
//   `det_max`. Away from a zero result these give std's bits; where a fold's result is a zero
//   (a box corner, a plane offset or a point query that lands exactly on `0`) the port gives `+0`
//   and the source the zero std picks, which differs by target and optimisation level.
// - the budget is capped at `MAX_VERTEX_BUDGET` so every count and index fits the codec's `u16`
//   fields (the source truncated past 65535 vertices); no budget below the cap moves a bit.
// - `encode` returns an error for a part whose counts or edge indices the format cannot hold,
//   instead of writing truncated counts, and cuts a long name at the last UTF-8 boundary at or
//   before byte 255 instead of at byte 255, so its bytes always decode.
// - `decode` reserves at most as many entries as the remaining bytes can hold, so a hostile count
//   allocates nothing it has not read; the error for every input is unchanged.

//! Convex collision parts and multi-part models with a canonical, fingerprinted byte form.
//!
//! A [`CollisionModel`] is one convex hull per part of an object, in the object's own frame. Each
//! [`ConvexPart`] keeps at most [`super::HullParams::max_vertices`] vertices, chosen greedily so the
//! part's own points stay within the tolerance of it, plus its face planes, its edges (for drawing)
//! and a bounding sphere. The whole model has a bounding sphere and box for broad phases.
//!
//! Construction is deterministic ([`super`]); [`CollisionModel::encode`] is the canonical form and
//! [`CollisionModel::fingerprint`] hashes it, so two machines compare shapes by one `u64`.
//!
//! The canonical bytes, little-endian: [`MAGIC`], `u32` part count; per part a `u8`-length UTF-8
//! name, `u16` vertex count and `3 x f32` each, `u16` plane count and `4 x f32` each, `u16` edge
//! count and `2 x u16` each, `3 x f32` centre and `f32` radius; then the model's `3 x f32` centre,
//! `f32` radius, `3 x f32` lo and `3 x f32` hi. Floats are raw bits, so a NaN or a `-0` round-trips.

use std::collections::BTreeMap;

use super::HullParams;
use super::hull::{HullError, P3, greedy_hull};
use crate::float::{det_max, det_min};
use crate::{DetMath, PinnedLibm};

/// First bytes of [`CollisionModel::encode`].
pub const MAGIC: &[u8; 8] = b"RGCOLM01";

/// Fewest bytes one encoded part takes: an empty name, three zero counts, centre and radius.
const MIN_PART_BYTES: usize = 1 + 2 + 2 + 2 + 16;

/// One convex piece, in the object's frame.
#[derive(Clone, Debug, PartialEq)]
pub struct ConvexPart {
    /// The part's name.
    pub name: String,
    /// Hull vertices.
    pub vertices: Vec<[f32; 3]>,
    /// Face planes `[nx, ny, nz, w]` with unit outward normals: a point `p` is inside when
    /// `n · p <= w` for every plane. Every vertex satisfies all of them exactly (in `f32`).
    pub planes: Vec<[f32; 4]>,
    /// Edges between faces that are not coplanar, as vertex index pairs (for wireframes).
    pub edges: Vec<[u16; 2]>,
    /// Bounding sphere centre.
    pub centre: [f32; 3],
    /// Bounding sphere radius.
    pub radius: f32,
}

/// Every part's hull of one object, plus bounds over all of them.
#[derive(Clone, Debug, PartialEq)]
pub struct CollisionModel {
    /// The parts, in the order they were given.
    pub parts: Vec<ConvexPart>,
    /// Bounding sphere centre of all parts.
    pub centre: [f32; 3],
    /// Bounding sphere radius of all parts.
    pub radius: f32,
    /// Smallest corner of the box around all parts.
    pub lo: [f32; 3],
    /// Largest corner of the box around all parts.
    pub hi: [f32; 3],
}

/// Why [`CollisionModel::decode`] refused bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DecodeError {
    /// The bytes ended early.
    Truncated,
    /// Wrong magic, an index out of range, bad text or trailing bytes.
    Invalid(&'static str),
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DecodeError::Truncated => write!(f, "collision model truncated"),
            DecodeError::Invalid(why) => write!(f, "invalid collision model: {why}"),
        }
    }
}

impl std::error::Error for DecodeError {}

/// Why [`CollisionModel::encode`] could not write a model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EncodeError {
    /// A count does not fit its field: more than `u32::MAX` parts, or more than `u16::MAX`
    /// vertices, planes or edges in one part. Names the count.
    TooMany(&'static str),
    /// An edge names a vertex the part does not have.
    EdgeIndex,
}

impl std::fmt::Display for EncodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EncodeError::TooMany(what) => write!(f, "collision model has too many {what} to encode"),
            EncodeError::EdgeIndex => write!(f, "collision model edge names a missing vertex"),
        }
    }
}

impl std::error::Error for EncodeError {}

/// Keep finite points, sort by bits and drop exact duplicates, so the hull does not depend on input
/// order. `-0` and `+0` sort apart and both stay.
fn canonical(points: &mut Vec<P3>) {
    points.retain(|p| p.iter().all(|c| c.is_finite()));
    points.sort_by(|a, b| {
        a[0].total_cmp(&b[0])
            .then(a[1].total_cmp(&b[1]))
            .then(a[2].total_cmp(&b[2]))
    });
    points.dedup_by(|a, b| a.map(f64::to_bits) == b.map(f64::to_bits));
}

/// The IEEE square root every [`DetMath`] provider shares, so a model does not depend on the mode.
fn sqrt(x: f32) -> f32 {
    DetMath::sqrt(&PinnedLibm, x)
}

/// The box centre and the largest distance to it (a bounding sphere), plus the box.
fn sphere_of<'a>(points: impl Iterator<Item = &'a [f32; 3]> + Clone) -> ([f32; 3], f32, [f32; 3], [f32; 3]) {
    let (mut lo, mut hi) = ([f32::MAX; 3], [f32::MIN; 3]);
    for p in points.clone() {
        for k in 0..3 {
            lo[k] = det_min(lo[k], p[k]);
            hi[k] = det_max(hi[k], p[k]);
        }
    }
    let c = [
        (lo[0] + hi[0]) * 0.5,
        (lo[1] + hi[1]) * 0.5,
        (lo[2] + hi[2]) * 0.5,
    ];
    let mut r2 = 0.0f32;
    for p in points {
        let d = [p[0] - c[0], p[1] - c[1], p[2] - c[2]];
        r2 = det_max(r2, d[0] * d[0] + d[1] * d[1] + d[2] * d[2]);
    }
    (c, sqrt(r2), lo, hi)
}

impl ConvexPart {
    /// The hull of `points` built with `params`. Flat point sets are thickened to
    /// [`HullParams::flat_thickness`]; points that are not finite are dropped first. `None` for
    /// fewer than three distinct points, points on one line, or a lone triangle (three distinct
    /// points are too few for the hull to see a plane it could thicken).
    pub fn from_points(name: &str, points: &[[f32; 3]], params: &HullParams) -> Option<ConvexPart> {
        Self::from_points_with(name, points, params).map(|(p, _)| p)
    }

    /// [`ConvexPart::from_points`], also returning how far (metres) the farthest input point lies
    /// outside the hull's faces (`0` when the hull holds every point).
    pub fn from_points_with(
        name: &str,
        points: &[[f32; 3]],
        params: &HullParams,
    ) -> Option<(ConvexPart, f32)> {
        let max_vertices = params.vertex_budget();
        let mut pts: Vec<P3> = points.iter().map(|p| p.map(f64::from)).collect();
        canonical(&mut pts);
        let tol = f64::from(params.tolerance);
        let (hull, error) = match greedy_hull(&pts, max_vertices, tol) {
            Ok(h) => h,
            Err(HullError::Flat(n)) => {
                let h = f64::from(params.flat_thickness) * 0.5;
                let mut thick: Vec<P3> = Vec::with_capacity(pts.len() * 2);
                for p in &pts {
                    thick.push([p[0] - n[0] * h, p[1] - n[1] * h, p[2] - n[2] * h]);
                    thick.push([p[0] + n[0] * h, p[1] + n[1] * h, p[2] + n[2] * h]);
                }
                canonical(&mut thick);
                greedy_hull(&thick, max_vertices, tol).ok()?
            }
            Err(HullError::Degenerate) => return None,
        };
        let vertices: Vec<[f32; 3]> = hull.vertices.iter().map(|v| v.map(|c| c as f32)).collect();

        // Group coplanar triangles into faces; each face keeps the plane of its first triangle.
        let scale = {
            let (_, r, _, _) = sphere_of(vertices.iter());
            f64::from(det_max(r, 1e-3))
        };
        let mut groups: Vec<(P3, f64)> = Vec::new();
        let mut group_of = Vec::with_capacity(hull.faces.len());
        for f in &hull.faces {
            let (a, b, c) = (hull.vertices[f[0]], hull.vertices[f[1]], hull.vertices[f[2]]);
            let u = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
            let v = [c[0] - a[0], c[1] - a[1], c[2] - a[2]];
            let n = [
                u[1] * v[2] - u[2] * v[1],
                u[2] * v[0] - u[0] * v[2],
                u[0] * v[1] - u[1] * v[0],
            ];
            let len = PinnedLibm.sqrt_f64(n[0] * n[0] + n[1] * n[1] + n[2] * n[2]);
            if len.is_nan() || len <= 0.0 {
                group_of.push(usize::MAX);
                continue;
            }
            let n = [n[0] / len, n[1] / len, n[2] / len];
            let d = n[0] * a[0] + n[1] * a[1] + n[2] * a[2];
            let found = groups.iter().position(|(gn, gd)| {
                gn[0] * n[0] + gn[1] * n[1] + gn[2] * n[2] > 1.0 - 1e-9 && (gd - d).abs() <= 1e-6 * scale
            });
            group_of.push(found.unwrap_or_else(|| {
                groups.push((n, d));
                groups.len() - 1
            }));
        }
        let planes: Vec<[f32; 4]> = groups
            .iter()
            .map(|(n, _)| {
                let n = n.map(|c| c as f32);
                let w = vertices
                    .iter()
                    .map(|v| n[0] * v[0] + n[1] * v[1] + n[2] * v[2])
                    .fold(f32::MIN, det_max);
                [n[0], n[1], n[2], w]
            })
            .collect();
        let mut edges: Vec<[u16; 2]> = Vec::new();
        let mut owner: BTreeMap<(usize, usize), usize> = BTreeMap::new();
        for (fi, f) in hull.faces.iter().enumerate() {
            for k in 0..3 {
                owner.insert((f[k], f[(k + 1) % 3]), group_of[fi]);
            }
        }
        for (&(a, b), &g) in &owner {
            if a < b && owner.get(&(b, a)).is_none_or(|&h| h != g) {
                edges.push([a as u16, b as u16]);
            }
        }
        let (centre, radius, _, _) = sphere_of(vertices.iter());
        Some((
            ConvexPart {
                name: name.to_owned(),
                vertices,
                planes,
                edges,
                centre,
                radius,
            },
            error as f32,
        ))
    }

    /// How far `p` lies outside the part's faces: the largest `n · p - w` (negative inside). Not the
    /// Euclidean distance near edges and corners, where it is smaller. `f32::MIN` for a part with no
    /// planes.
    pub fn outside(&self, p: [f32; 3]) -> f32 {
        self.planes
            .iter()
            .map(|q| q[0] * p[0] + q[1] * p[1] + q[2] * p[2] - q[3])
            .fold(f32::MIN, det_max)
    }
}

impl CollisionModel {
    /// A model of `parts`; `None` when there are none.
    pub fn from_parts(parts: Vec<ConvexPart>) -> Option<CollisionModel> {
        if parts.is_empty() {
            return None;
        }
        let (centre, radius, lo, hi) = sphere_of(parts.iter().flat_map(|p| p.vertices.iter()));
        Some(CollisionModel {
            parts,
            centre,
            radius,
            lo,
            hi,
        })
    }

    /// Build a multi-part model from named point sets using `params`, skipping any part whose
    /// points are degenerate (fewer than four non-collinear points). Returns `None` when no part
    /// survives.
    #[must_use]
    pub fn from_part_points(parts: &[(&str, &[[f32; 3]])], params: &HullParams) -> Option<CollisionModel> {
        let built: Vec<ConvexPart> = parts
            .iter()
            .filter_map(|&(name, points)| ConvexPart::from_points(name, points, params))
            .collect();
        Self::from_parts(built)
    }

    /// One hull, named `merged`, around every part's vertices (for an object whose pieces need no
    /// separate hulls). `None` when the vertices are too few or too thin to hull.
    pub fn merged(&self, params: &HullParams) -> Option<CollisionModel> {
        let points: Vec<[f32; 3]> = self
            .parts
            .iter()
            .flat_map(|p| p.vertices.iter().copied())
            .collect();
        Self::from_parts(vec![ConvexPart::from_points("merged", &points, params)?])
    }

    /// The canonical bytes ([module docs](self)). A name longer than 255 bytes is cut at the last
    /// UTF-8 character boundary at or before byte 255.
    ///
    /// # Errors
    ///
    /// [`EncodeError`] when a count does not fit its field or an edge names a missing vertex. Parts
    /// built by [`ConvexPart::from_points`] always fit.
    pub fn encode(&self) -> Result<Vec<u8>, EncodeError> {
        self.encode_with_magic(MAGIC)
    }

    /// Encode the model with a caller-supplied 8-byte format header `magic`, using the same
    /// canonical little-endian per-part hull layout as [`Self::encode`].
    ///
    /// # Errors
    ///
    /// [`EncodeError`] when a count does not fit its field or an edge names a missing vertex.
    pub fn encode_with_magic(&self, magic: &[u8; 8]) -> Result<Vec<u8>, EncodeError> {
        let mut w = Vec::new();
        w.extend_from_slice(magic);
        let count = u32::try_from(self.parts.len()).map_err(|_| EncodeError::TooMany("parts"))?;
        w.extend_from_slice(&count.to_le_bytes());
        let f = |w: &mut Vec<u8>, v: f32| w.extend_from_slice(&v.to_bits().to_le_bytes());
        let len16 = |n: usize, what: &'static str| u16::try_from(n).map_err(|_| EncodeError::TooMany(what));
        for p in &self.parts {
            let mut cut = core::cmp::min(p.name.len(), 255);
            while !p.name.is_char_boundary(cut) {
                cut -= 1;
            }
            let name = &p.name.as_bytes()[..cut];
            w.push(name.len() as u8);
            w.extend_from_slice(name);
            w.extend_from_slice(&len16(p.vertices.len(), "vertices")?.to_le_bytes());
            for v in &p.vertices {
                v.iter().for_each(|c| f(&mut w, *c));
            }
            w.extend_from_slice(&len16(p.planes.len(), "planes")?.to_le_bytes());
            for q in &p.planes {
                q.iter().for_each(|c| f(&mut w, *c));
            }
            w.extend_from_slice(&len16(p.edges.len(), "edges")?.to_le_bytes());
            for e in &p.edges {
                if e.iter().any(|&i| usize::from(i) >= p.vertices.len()) {
                    return Err(EncodeError::EdgeIndex);
                }
                w.extend_from_slice(&e[0].to_le_bytes());
                w.extend_from_slice(&e[1].to_le_bytes());
            }
            p.centre.iter().for_each(|c| f(&mut w, *c));
            f(&mut w, p.radius);
        }
        self.centre.iter().for_each(|c| f(&mut w, *c));
        f(&mut w, self.radius);
        self.lo.iter().chain(&self.hi).for_each(|c| f(&mut w, *c));
        Ok(w)
    }

    /// Read [`CollisionModel::encode`]'s bytes back. No count makes it reserve more entries than the
    /// remaining bytes can hold, so hostile input allocates at most in proportion to its length.
    ///
    /// # Errors
    ///
    /// [`DecodeError`] for truncated or malformed bytes.
    pub fn decode(bytes: &[u8]) -> Result<CollisionModel, DecodeError> {
        Self::decode_with_magic(bytes, MAGIC)
    }

    /// Decode a per-part convex hull model whose 8-byte header matches `expected_magic`.
    ///
    /// Uses the same little-endian binary layout and bounded hostile-input checks as
    /// [`Self::decode`], allowing callers to import external per-part hull blobs that share the
    /// payload layout under another 8-byte magic header without copying or rewriting them first.
    ///
    /// # Errors
    ///
    /// [`DecodeError`] when the magic header does not match `expected_magic`, the input is
    /// truncated, a part name is not valid UTF-8, an edge index is out of range, or trailing bytes
    /// remain.
    pub fn decode_with_magic(bytes: &[u8], expected_magic: &[u8; 8]) -> Result<CollisionModel, DecodeError> {
        let mut r = Reader { b: bytes, at: 0 };
        let magic = r.take(8)?;
        if magic != expected_magic {
            // Same family, other layout: name the version so the caller knows to upgrade, not that
            // the bytes are garbage.
            if expected_magic == MAGIC && magic[..6] == MAGIC[..6] {
                return Err(DecodeError::Invalid(
                    "unsupported format version (this build reads RGCOLM01)",
                ));
            }
            return Err(DecodeError::Invalid("magic"));
        }
        let count = r.u32()? as usize;
        let mut parts = Vec::with_capacity(core::cmp::min(count, r.remaining() / MIN_PART_BYTES));
        for _ in 0..count {
            let len = r.u8()? as usize;
            let name =
                String::from_utf8(r.take(len)?.to_vec()).map_err(|_| DecodeError::Invalid("part name"))?;
            let nv = r.u16()? as usize;
            let mut vertices = Vec::with_capacity(core::cmp::min(nv, r.remaining() / 12));
            for _ in 0..nv {
                vertices.push([r.f32()?, r.f32()?, r.f32()?]);
            }
            let np = r.u16()? as usize;
            let mut planes = Vec::with_capacity(core::cmp::min(np, r.remaining() / 16));
            for _ in 0..np {
                planes.push([r.f32()?, r.f32()?, r.f32()?, r.f32()?]);
            }
            let ne = r.u16()? as usize;
            let mut edges = Vec::with_capacity(core::cmp::min(ne, r.remaining() / 4));
            for _ in 0..ne {
                let e = [r.u16()?, r.u16()?];
                if e.iter().any(|&i| i as usize >= nv) {
                    return Err(DecodeError::Invalid("edge index"));
                }
                edges.push(e);
            }
            let centre = [r.f32()?, r.f32()?, r.f32()?];
            let radius = r.f32()?;
            parts.push(ConvexPart {
                name,
                vertices,
                planes,
                edges,
                centre,
                radius,
            });
        }
        let centre = [r.f32()?, r.f32()?, r.f32()?];
        let radius = r.f32()?;
        let lo = [r.f32()?, r.f32()?, r.f32()?];
        let hi = [r.f32()?, r.f32()?, r.f32()?];
        if r.at != bytes.len() {
            return Err(DecodeError::Invalid("trailing bytes"));
        }
        Ok(CollisionModel {
            parts,
            centre,
            radius,
            lo,
            hi,
        })
    }

    /// FNV-1a (64-bit) of [`CollisionModel::encode`]: equal on two machines exactly when the shapes
    /// are bit-identical.
    ///
    /// # Errors
    ///
    /// [`EncodeError`] when the model cannot be encoded.
    pub fn fingerprint(&self) -> Result<u64, EncodeError> {
        Ok(fnv1a(&self.encode()?))
    }

    /// Total vertices over all parts.
    pub fn vertex_count(&self) -> usize {
        self.parts.iter().map(|p| p.vertices.len()).sum()
    }
}

/// FNV-1a, 64-bit (Fowler, Noll and Vo; offset basis `0xcbf29ce484222325`, prime `0x100000001b3`).
pub fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// Version of the [`CollisionModel::encode`] layout. It is also the `01` at the end of [`MAGIC`]:
/// a new layout bumps both, and [`CollisionModel::decode`] refuses any magic but the current one.
pub const COLLISION_MODEL_FORMAT_VERSION: u32 = 1;

/// The layout of [`CollisionModel::encode`], written out field by field (for
/// `cargo xtask check-formats`). The codec is hand-written, not serde, so this string is the schema:
/// changing the byte layout without changing this text, or the reverse, is a review error.
#[must_use]
pub fn collision_model_schema_fingerprint() -> String {
    format!(
        "collision-model v{COLLISION_MODEL_FORMAT_VERSION} little-endian: magic[8]={magic}; parts:u32; \
         part{{name_len:u8 name:utf8[name_len<=255]; vertices:u16 [x:f32 y:f32 z:f32]; \
         planes:u16 [nx:f32 ny:f32 nz:f32 w:f32]; edges:u16 [a:u16 b:u16 (< vertices)]; \
         centre:f32x3 radius:f32}}; centre:f32x3 radius:f32 lo:f32x3 hi:f32x3; no trailing bytes",
        magic = String::from_utf8_lossy(MAGIC),
    )
}

/// The `from` versions of the collision model's migration steps: none yet (v1 is the first layout).
#[must_use]
pub fn collision_model_migration_sources() -> Vec<u32> {
    Vec::new()
}

struct Reader<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn remaining(&self) -> usize {
        self.b.len().saturating_sub(self.at)
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8], DecodeError> {
        let end = self.at.checked_add(n).ok_or(DecodeError::Truncated)?;
        let s = self.b.get(self.at..end).ok_or(DecodeError::Truncated)?;
        self.at = end;
        Ok(s)
    }
    fn u8(&mut self) -> Result<u8, DecodeError> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, DecodeError> {
        let s = self.take(2)?;
        Ok(u16::from_le_bytes([s[0], s[1]]))
    }
    fn u32(&mut self) -> Result<u32, DecodeError> {
        let s = self.take(4)?;
        Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }
    fn f32(&mut self) -> Result<f32, DecodeError> {
        Ok(f32::from_bits(self.u32()?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The build constants of the source the port is checked against (crate test fixture only).
    fn fixture() -> HullParams {
        HullParams {
            max_vertices: 32,
            tolerance: 0.02,
            flat_thickness: 0.1,
        }
    }

    fn from_points(name: &str, points: &[[f32; 3]]) -> Option<ConvexPart> {
        ConvexPart::from_points(name, points, &fixture())
    }

    fn from_points_with(
        name: &str,
        points: &[[f32; 3]],
        max_vertices: u32,
        tolerance: f32,
    ) -> Option<(ConvexPart, f32)> {
        let params = HullParams {
            max_vertices,
            tolerance,
            ..fixture()
        };
        ConvexPart::from_points_with(name, points, &params)
    }

    /// The eight corners of a cube of edge 2 centred at the origin.
    fn cube_corners() -> Vec<[f32; 3]> {
        let mut p = Vec::new();
        for x in [-1.0f32, 1.0] {
            for y in [-1.0, 1.0] {
                for z in [-1.0, 1.0] {
                    p.push([x, y, z]);
                }
            }
        }
        p
    }

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() <= 1e-6
    }

    #[test]
    fn too_few_or_collinear_points_get_no_part() {
        let empty: Vec<[f32; 3]> = Vec::new();
        assert_eq!(from_points("p", &empty), None);
        assert_eq!(from_points("p", &[[0.0, 0.0, 0.0]]), None);
        assert_eq!(from_points("p", &[[0.0, 0.0, 0.0], [1.0, 0.0, 0.0]]), None);
        // Three distinct points, but on one line.
        assert_eq!(
            from_points("p", &[[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [2.0, 0.0, 0.0]]),
            None
        );
        // Repeats of one point: the distinct points after de-duplication decide.
        assert_eq!(from_points("p", &[[1.0, 2.0, 3.0]; 5]), None);
        // A lone triangle, with or without a repeated corner: still only three distinct points, too
        // few for the hull to see a plane it could thicken.
        let triangle = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]];
        assert_eq!(from_points("p", &triangle), None);
        assert_eq!(
            from_points("p", &[triangle[0], triangle[1], triangle[2], triangle[1]]),
            None
        );
    }

    #[test]
    fn a_flat_quad_becomes_a_slab_of_the_flat_thickness() {
        // The four corners of a unit square in the xz plane.
        let quad = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0, 1.0]];
        let part = from_points("quad", &quad).expect("slab");
        // Thickened by the flat thickness in total: the box [0,1] x [-0.05, 0.05] x [0,1].
        assert_eq!(part.vertices.len(), 8);
        for v in &part.vertices {
            assert!(close(v[1].abs(), 0.05), "{v:?}");
        }
        assert_eq!(part.planes.len(), 6);
        assert_eq!(part.edges.len(), 12);
        // Hand-computed against the y = ±0.05 planes: inside, just inside, just outside.
        assert!(close(part.outside([0.5, 0.0, 0.5]), -0.05));
        assert!(close(part.outside([0.5, 0.049, 0.5]), -0.001));
        assert!(close(part.outside([0.5, 0.051, 0.5]), 0.001));
        assert!(close(part.outside([0.5, -0.051, 0.5]), 0.001));
        // Bounding sphere: the square's centre, out to a corner.
        for k in 0..3 {
            assert!(close(part.centre[k], [0.5, 0.0, 0.5][k]));
        }
        assert!(close(part.radius, sqrt(0.5f32 * 0.5 + 0.05 * 0.05 + 0.5 * 0.5)));
    }

    #[test]
    fn duplicate_points_and_order_do_not_change_the_part() {
        let corners = cube_corners();
        let plain = from_points("cube", &corners).expect("cube");
        // Reversed order: the points are sorted by bits first.
        let mut reversed = corners.clone();
        reversed.reverse();
        assert_eq!(from_points("cube", &reversed).expect("cube"), plain);
        // Every corner twice in a fixed scrambled order, plus points that are not finite (dropped on
        // the way in).
        let mut noisy = Vec::new();
        for k in 0..2 {
            for (i, p) in corners.iter().enumerate() {
                noisy.push(*p);
                if (i + k) % 3 == 0 {
                    noisy.push(*p);
                }
            }
        }
        noisy.push([f32::NAN, 0.0, 0.0]);
        noisy.push([f32::INFINITY, 1.0, 1.0]);
        noisy.push([1.0, f32::NEG_INFINITY, 0.0]);
        assert_eq!(from_points("cube", &noisy).expect("cube"), plain);
    }

    #[test]
    fn point_queries_on_a_cube_match_hand_computed_answers() {
        let part = from_points("cube", &cube_corners()).expect("cube");
        // Six planes with unit axis normals and w = 1, so outside = max(n . p - w) is exact
        // arithmetic on these samples.
        assert_eq!(part.vertices.len(), 8);
        assert_eq!(part.planes.len(), 6);
        assert_eq!(part.edges.len(), 12);
        assert!(close(part.outside([0.0, 0.0, 0.0]), -1.0));
        assert!(close(part.outside([0.5, 0.5, 0.5]), -0.5));
        assert!(close(part.outside([1.0, 1.0, 1.0]), 0.0));
        assert!(close(part.outside([-1.0, 0.0, 0.0]), 0.0));
        assert!(close(part.outside([2.0, 0.0, 0.0]), 1.0));
        // At a corner, outside is the plane distance, not the Euclidean one (`outside` docs).
        assert!(close(part.outside([2.0, 2.0, 2.0]), 1.0));
        assert!(part.outside([2.0, 2.0, 2.0]) < sqrt(3.0));
        // Bounding sphere: the centre of the box, out to a corner.
        assert!(part.centre.iter().all(|&c| close(c, 0.0)));
        assert!(close(part.radius, sqrt(3.0)));
    }

    #[test]
    fn ray_queries_on_a_cube_match_hand_computed_crossings() {
        let part = from_points("cube", &cube_corners()).expect("cube");
        // A ray at quarter height: p(x) = [x, 0.25, 0.25], so outside = max(|x| - 1, -0.75):
        // positive strictly before x = -1 and after x = 1, zero on both crossing planes.
        for x in [-1.5f32, -1.0, -0.75, -0.25, 0.0, 0.25, 0.5, 0.9, 1.0, 1.25, 2.0] {
            let want = det_max(x.abs() - 1.0, -0.75);
            let got = part.outside([x, 0.25, 0.25]);
            assert!(close(got, want), "x = {x}: outside {got}, want {want}");
        }
        // A ray that passes high above: p(x) = [x, 2, 2] never enters (outside = max(|x| - 1, 1)).
        for x in [-2.0f32, -1.0, 0.0, 0.5, 1.0, 2.0] {
            let want = det_max(x.abs() - 1.0, 1.0);
            assert!(close(part.outside([x, 2.0, 2.0]), want), "x = {x}");
        }
        // The body diagonal leaves through a corner: outside([k, k, k]) = k - 1 for k >= 0, smaller
        // than the Euclidean distance (k - 1) * sqrt(3) beyond it.
        for k in [0.0f32, 0.5, 1.0, 1.25, 2.0] {
            assert!(close(part.outside([k, k, k]), k - 1.0), "k = {k}");
        }
    }

    #[test]
    fn the_budget_and_tolerance_bound_the_hull_and_its_reported_error() {
        let corners = cube_corners();
        // The full budget holds every corner, so no point lies outside at all.
        let (full, err) = from_points_with("cube", &corners, 32, 0.02).expect("cube");
        assert_eq!(full.vertices.len(), 8);
        assert_eq!(err, 0.0);
        // A tetrahedron-sized budget: four vertices and four face planes, and every input point no
        // farther outside than the reported error.
        let (tet, err) = from_points_with("cube", &corners, 4, 0.0).expect("tetra");
        assert_eq!(tet.vertices.len(), 4);
        assert_eq!(tet.planes.len(), 4);
        assert_eq!(tet.edges.len(), 6);
        assert!(err > 0.0, "{err}");
        for p in &corners {
            assert!(tet.outside(*p) <= err + 1e-6, "{p:?} is {err} out at most");
        }
        // A tolerance larger than the whole model stops at the first tetrahedron as well.
        let (lazy, err) = from_points_with("cube", &corners, 32, 10.0).expect("lazy");
        assert_eq!(lazy.vertices.len(), 4);
        assert!(err > 0.0 && err <= 10.0, "{err}");
    }

    #[test]
    fn model_bounds_span_every_part() {
        let near = from_points("near", &cube_corners()).expect("near");
        let far: Vec<[f32; 3]> = cube_corners()
            .into_iter()
            .map(|p| [p[0] + 5.0, p[1], p[2]])
            .collect();
        let far = from_points("far", &far).expect("far");
        let model = CollisionModel::from_parts(vec![near, far]).expect("model");
        assert_eq!(model.vertex_count(), 16);
        // Hand-computed: the box [-1, 1]^3 joined to [4, 6] x [-1, 1] x [-1, 1] on x.
        for k in 0..3 {
            assert!(close(model.lo[k], -1.0));
            assert!(close(model.hi[k], if k == 0 { 6.0 } else { 1.0 }));
            assert!(close(model.centre[k], if k == 0 { 2.5 } else { 0.0 }));
        }
        // A sphere around [2.5, 0, 0] through the far corner [6, 1, 1].
        assert!(close(model.radius, sqrt(3.5f32 * 3.5 + 1.0 + 1.0)));
        // No parts, no model.
        assert_eq!(CollisionModel::from_parts(Vec::new()), None);
    }

    #[test]
    fn a_merged_model_is_one_hull_containing_every_part() {
        let low = from_points("low", &cube_corners()).expect("low");
        let high: Vec<[f32; 3]> = cube_corners()
            .into_iter()
            .map(|p| [p[0], p[1] + 4.0, p[2]])
            .collect();
        let high = from_points("high", &high).expect("high");
        let model = CollisionModel::from_parts(vec![low, high]).expect("model");
        let merged = model.merged(&fixture()).expect("merged");
        assert_eq!(merged.parts.len(), 1);
        assert_eq!(merged.parts[0].name, "merged");
        // Every vertex of every part lies inside or on the merged hull.
        for p in model.parts.iter().flat_map(|p| p.vertices.iter()) {
            assert!(merged.parts[0].outside(*p) <= 1e-5, "{p:?}");
        }
    }

    #[test]
    fn canonical_bytes_round_trip_and_the_fingerprint_is_fnv1a() {
        let model = CollisionModel::from_parts(vec![from_points("cube", &cube_corners()).expect("cube")])
            .expect("model");
        let bytes = model.encode().expect("encode");
        assert_eq!(&bytes[..8], b"RGCOLM01");
        assert_eq!(CollisionModel::decode(&bytes).expect("decode"), model);
        // Built again from the same points: bit-identical bytes.
        let again = CollisionModel::from_parts(vec![from_points("cube", &cube_corners()).expect("cube")])
            .expect("model");
        assert_eq!(again.encode().expect("encode"), bytes);
        // The fingerprint is FNV-1a of the bytes: the offset basis of the empty input, and the
        // published one-round value for b"a" (basis ^ 0x61, times the prime).
        assert_eq!(fnv1a(&[]), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(model.fingerprint(), Ok(fnv1a(&bytes)));
        // Damaged bytes are refused: truncated, trailing, wrong magic.
        assert_eq!(
            CollisionModel::decode(&bytes[..bytes.len() - 1]),
            Err(DecodeError::Truncated)
        );
        let mut trailing = bytes.clone();
        trailing.push(0);
        assert_eq!(
            CollisionModel::decode(&trailing),
            Err(DecodeError::Invalid("trailing bytes"))
        );
        let mut wrong_magic = bytes.clone();
        wrong_magic[0] = b'X';
        assert_eq!(
            CollisionModel::decode(&wrong_magic),
            Err(DecodeError::Invalid("magic"))
        );
    }

    #[test]
    fn a_newer_layout_is_refused_by_version() {
        let model = CollisionModel::from_parts(vec![
            ConvexPart::from_points("cube", &cube_corners(), &HullParams::default()).expect("cube"),
        ])
        .expect("model");
        let mut bytes = model.encode().expect("encode");
        bytes[7] = b'2';
        let err = CollisionModel::decode(&bytes).expect_err("a v2 magic");
        assert!(err.to_string().contains("version"), "{err}");
    }

    // Regia's own tests from here on.

    #[test]
    fn hostile_counts_reserve_nothing_they_have_not_read() {
        // A u32::MAX part count with no parts behind it.
        let mut b = MAGIC.to_vec();
        b.extend_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(CollisionModel::decode(&b), Err(DecodeError::Truncated));
        // One part claiming 65535 vertices, planes and edges with nothing behind the vertex count.
        let mut b = MAGIC.to_vec();
        b.extend_from_slice(&1u32.to_le_bytes());
        b.push(0);
        b.extend_from_slice(&u16::MAX.to_le_bytes());
        assert_eq!(CollisionModel::decode(&b), Err(DecodeError::Truncated));
        // An edge naming a vertex past the count is refused before the bytes run out.
        let mut b = MAGIC.to_vec();
        b.extend_from_slice(&1u32.to_le_bytes());
        b.push(0);
        b.extend_from_slice(&0u16.to_le_bytes());
        b.extend_from_slice(&0u16.to_le_bytes());
        b.extend_from_slice(&u16::MAX.to_le_bytes());
        b.extend_from_slice(&[0, 0, 0, 0]);
        assert_eq!(
            CollisionModel::decode(&b),
            Err(DecodeError::Invalid("edge index"))
        );
        // A name that is not UTF-8.
        let mut b = MAGIC.to_vec();
        b.extend_from_slice(&1u32.to_le_bytes());
        b.extend_from_slice(&[1, 0xff]);
        assert_eq!(CollisionModel::decode(&b), Err(DecodeError::Invalid("part name")));
    }

    #[test]
    fn encode_refuses_what_decode_would_refuse_and_cuts_names_on_a_char_boundary() {
        let cube = from_points("cube", &cube_corners()).expect("cube");
        let mut bad = cube.clone();
        bad.edges.push([0, 8]);
        let model = CollisionModel::from_parts(vec![bad]).expect("model");
        assert_eq!(model.encode(), Err(EncodeError::EdgeIndex));
        let mut many = cube.clone();
        many.planes = vec![[0.0; 4]; 65_536];
        let model = CollisionModel::from_parts(vec![many]).expect("model");
        assert_eq!(model.encode(), Err(EncodeError::TooMany("planes")));
        // 127 two-byte characters plus one more: byte 255 splits the last one, so 254 bytes stay.
        let mut long = cube;
        long.name = "é".repeat(128);
        let model = CollisionModel::from_parts(vec![long]).expect("model");
        let back = CollisionModel::decode(&model.encode().expect("encode")).expect("decode");
        assert_eq!(back.parts[0].name, "é".repeat(127));
    }

    #[test]
    fn non_finite_and_signed_zero_floats_round_trip_by_bits() {
        let part = ConvexPart {
            name: String::new(),
            vertices: vec![[-0.0, f32::NAN, f32::INFINITY]],
            planes: vec![[f32::from_bits(0xffc0_0001), 0.0, -0.0, f32::NEG_INFINITY]],
            edges: vec![[0, 0]],
            centre: [-0.0; 3],
            radius: f32::from_bits(1),
        };
        let model = CollisionModel::from_parts(vec![part]).expect("model");
        let bytes = model.encode().expect("encode");
        let back = CollisionModel::decode(&bytes).expect("decode");
        assert_eq!(back.encode().expect("encode"), bytes);
    }

    #[test]
    fn the_budget_is_capped_so_every_count_fits() {
        let params = HullParams {
            max_vertices: u32::MAX,
            ..HullParams::default()
        };
        assert_eq!(params.vertex_budget(), super::super::MAX_VERTEX_BUDGET as usize);
        let tiny = HullParams {
            max_vertices: 0,
            ..HullParams::default()
        };
        let (part, _) = ConvexPart::from_points_with("cube", &cube_corners(), &tiny).expect("cube");
        assert_eq!(part.vertices.len(), 4);
    }

    #[test]
    fn the_magic_ends_in_the_format_version_and_the_fingerprint_names_both() {
        assert_eq!(
            &MAGIC[6..],
            format!("{COLLISION_MODEL_FORMAT_VERSION:02}").as_bytes()
        );
        let print = collision_model_schema_fingerprint();
        assert!(print.contains("v1 ") && print.contains("RGCOLM01"), "{print}");
        assert!(collision_model_migration_sources().is_empty());
    }
}
