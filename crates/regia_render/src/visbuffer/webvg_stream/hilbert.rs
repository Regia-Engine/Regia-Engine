// SPDX-License-Identifier: MPL-2.0
//! 3D Hilbert curve index, cube-expanded cell mapping, and canonical streaming directory sort
//! (`docs/specs/147-web-virtual-geometry.md` § 4.1, ADR-15788).
//!
//! The bit-level index implements the five steps of Skilling's 3D Hilbert transform
//! (J. Skilling, "Programming the Hilbert curve", AIP Conf. Proc. 707, 2004; earlier 3D
//! formulation in A. R. Butz, IEEE Trans. Computers, April 1971) transcribed in spec 147 § 4.1.

use std::cmp::Ordering;

use super::WebvgStreamError;
use crate::visbuffer::Meshlet;

/// Hilbert curve bit depth per axis used by VGPK v1 (`2^8 = 256` cells per axis).
pub const WEBVG_HILBERT_ORDER: u32 = 8;

/// Largest bit depth per axis whose 3D index (`3 * bits`) fits in a `u64` (`21 * 3 = 63`).
pub const WEBVG_MAX_HILBERT_BITS: u32 = 21;

/// Axis-aligned bounding box in object space used to map page centroids onto Hilbert cells.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WebvgBoundsAabb {
    /// Minimum corner `(x, y, z)`.
    pub min: [f32; 3],
    /// Maximum corner `(x, y, z)`.
    pub max: [f32; 3],
}

impl WebvgBoundsAabb {
    /// Constructs an AABB from explicit minimum and maximum corners.
    #[must_use]
    pub const fn new(min: [f32; 3], max: [f32; 3]) -> Self {
        Self { min, max }
    }

    /// Computes the enclosing AABB of a slice of object-space points, or `None` if empty.
    #[must_use]
    pub fn from_points(points: &[[f32; 3]]) -> Option<Self> {
        let first = *points.first()?;
        let mut min = first;
        let mut max = first;
        for p in &points[1..] {
            for axis in 0..3 {
                min[axis] = min[axis].min(p[axis]);
                max[axis] = max[axis].max(p[axis]);
            }
        }
        Some(Self { min, max })
    }

    /// Computes the AABB of cluster bounding-sphere centers, or `None` if `meshlets` is empty.
    #[must_use]
    pub fn from_meshlet_centers(meshlets: &[Meshlet]) -> Option<Self> {
        let first = meshlets.first()?;
        let mut min = [first.bounds[0], first.bounds[1], first.bounds[2]];
        let mut max = min;
        for m in &meshlets[1..] {
            for axis in 0..3 {
                min[axis] = min[axis].min(m.bounds[axis]);
                max[axis] = max[axis].max(m.bounds[axis]);
            }
        }
        Some(Self { min, max })
    }

    /// Computes the AABB enclosing the culling spheres of `meshlets`, or `None` if empty.
    #[must_use]
    pub fn from_meshlet_spheres(meshlets: &[Meshlet]) -> Option<Self> {
        let first = meshlets.first()?;
        let r0 = first.bounds[3].max(0.0);
        let mut min = [first.bounds[0] - r0, first.bounds[1] - r0, first.bounds[2] - r0];
        let mut max = [first.bounds[0] + r0, first.bounds[1] + r0, first.bounds[2] + r0];
        for m in &meshlets[1..] {
            let r = m.bounds[3].max(0.0);
            for axis in 0..3 {
                min[axis] = min[axis].min(m.bounds[axis] - r);
                max[axis] = max[axis].max(m.bounds[axis] + r);
            }
        }
        Some(Self { min, max })
    }

    /// Center of the AABB (`0.5 * (min + max)`).
    #[must_use]
    pub fn center(&self) -> [f32; 3] {
        [
            0.5 * (self.min[0] + self.max[0]),
            0.5 * (self.min[1] + self.max[1]),
            0.5 * (self.min[2] + self.max[2]),
        ]
    }

    /// Expands the AABB to a cube anchored at [`Self::min`] whose side is the longest axis
    /// extent, substituting `1.0` when the longest extent is zero or non-finite (spec 147 § 4.1).
    #[must_use]
    pub fn cube_origin_and_side(&self) -> ([f32; 3], f32) {
        let dx = (self.max[0] - self.min[0]).max(0.0);
        let dy = (self.max[1] - self.min[1]).max(0.0);
        let dz = (self.max[2] - self.min[2]).max(0.0);
        let longest = dx.max(dy).max(dz);
        let side = if longest.is_finite() && longest > 0.0 {
            longest
        } else {
            1.0
        };
        (self.min, side)
    }
}

/// Computes a page centroid as the center of the AABB of its clusters' bound centers
/// (spec 147 § 4.1). Returns `None` when `centers` is empty.
#[must_use]
pub fn page_centroid_from_centers(centers: &[[f32; 3]]) -> Option<[f32; 3]> {
    WebvgBoundsAabb::from_points(centers).map(|aabb| aabb.center())
}

/// Maps a 3D integer grid cell `(x, y, z)` at bit depth `bits` to its 3D Hilbert curve rank
/// (spec 147 § 4.1).
///
/// # Errors
///
/// Returns [`WebvgStreamError::InvalidHilbertBits`] when `bits == 0` or
/// `bits > WEBVG_MAX_HILBERT_BITS`, and [`WebvgStreamError::InvalidHilbertCoordinate`] when any
/// coordinate is outside `0..(1 << bits)`.
pub fn hilbert3d(x: u32, y: u32, z: u32, bits: u32) -> Result<u64, WebvgStreamError> {
    if bits == 0 || bits > WEBVG_MAX_HILBERT_BITS {
        return Err(WebvgStreamError::InvalidHilbertBits { bits });
    }
    let limit = 1u32 << bits;
    if x >= limit {
        return Err(WebvgStreamError::InvalidHilbertCoordinate {
            axis: "x",
            value: x,
            limit,
        });
    }
    if y >= limit {
        return Err(WebvgStreamError::InvalidHilbertCoordinate {
            axis: "y",
            value: y,
            limit,
        });
    }
    if z >= limit {
        return Err(WebvgStreamError::InvalidHilbertCoordinate {
            axis: "z",
            value: z,
            limit,
        });
    }

    // Step 1: copy coordinates and set M = 1 << (bits - 1).
    let mut coords = [x, y, z];
    let m = 1u32 << (bits - 1);

    // Step 2: inverse undo of excess work across bit planes Q = M down to 2.
    let mut q = m;
    while q > 1 {
        let p = q - 1;
        for i in 0..3 {
            if (coords[i] & q) != 0 {
                coords[0] ^= p;
            } else {
                let t = (coords[0] ^ coords[i]) & p;
                coords[0] ^= t;
                coords[i] ^= t;
            }
        }
        q >>= 1;
    }

    // Step 3: Gray encode across axes.
    coords[1] ^= coords[0];
    coords[2] ^= coords[1];

    // Step 4: accumulate reflection mask from axis 2 and apply to all three axes.
    let mut t = 0u32;
    let mut q = m;
    while q > 1 {
        if (coords[2] & q) != 0 {
            t ^= q - 1;
        }
        q >>= 1;
    }
    for coord in &mut coords {
        *coord ^= t;
    }

    // Step 5: interleave bits from MSB down to LSB.
    let mut idx = 0u64;
    for b in (0..bits).rev() {
        let bit0 = u64::from((coords[0] >> b) & 1);
        let bit1 = u64::from((coords[1] >> b) & 1);
        let bit2 = u64::from((coords[2] >> b) & 1);
        idx = (idx << 3) | (bit0 << 2) | (bit1 << 1) | bit2;
    }
    Ok(idx)
}

/// Quantizes an object-space `point` into a 3D integer cell inside `mesh_aabb` expanded to a
/// cube at bit depth `bits` (spec 147 § 4.1).
///
/// Each axis computes `floor((p - origin) / side * 2^bits)` and clamps to `0..=(2^bits - 1)`.
///
/// # Errors
///
/// Returns [`WebvgStreamError::InvalidHilbertBits`] when `bits == 0` or
/// `bits > WEBVG_MAX_HILBERT_BITS`.
pub fn hilbert_cell(
    point: [f32; 3],
    mesh_aabb: WebvgBoundsAabb,
    bits: u32,
) -> Result<[u32; 3], WebvgStreamError> {
    if bits == 0 || bits > WEBVG_MAX_HILBERT_BITS {
        return Err(WebvgStreamError::InvalidHilbertBits { bits });
    }
    let dx = (f64::from(mesh_aabb.max[0]) - f64::from(mesh_aabb.min[0])).max(0.0);
    let dy = (f64::from(mesh_aabb.max[1]) - f64::from(mesh_aabb.min[1])).max(0.0);
    let dz = (f64::from(mesh_aabb.max[2]) - f64::from(mesh_aabb.min[2])).max(0.0);
    let longest = dx.max(dy).max(dz);
    Ok(cell_in_cube(point, mesh_aabb.min, longest, bits))
}

/// Maps a point at a validated bit depth. Subtracting in f64 keeps points just below a cell
/// boundary on the correct side when the origin is far from zero.
pub(in crate::visbuffer) fn cell_in_cube(
    point: [f32; 3],
    origin: [f32; 3],
    side: f64,
    bits: u32,
) -> [u32; 3] {
    let side = if side.is_finite() && side > 0.0 { side } else { 1.0 };
    let cells = f64::from(1u32 << bits);
    let max_cell = (1u32 << bits) - 1;
    let mut out = [0u32; 3];
    for (axis, slot) in out.iter_mut().enumerate() {
        let scaled = (f64::from(point[axis]) - f64::from(origin[axis])) / side * cells;
        *slot = if !scaled.is_finite() || scaled <= 0.0 {
            0
        } else {
            let floored = scaled.floor();
            if floored >= f64::from(max_cell) {
                max_cell
            } else {
                floored as u32
            }
        };
    }
    out
}

/// Computes the 3D Hilbert rank for an object-space `point` inside `mesh_aabb` at bit depth
/// `bits` (spec 147 § 4.1).
///
/// # Errors
///
/// Propagates [`WebvgStreamError::InvalidHilbertBits`] if `bits` is out of range.
pub fn hilbert_rank_for_point(
    point: [f32; 3],
    mesh_aabb: WebvgBoundsAabb,
    bits: u32,
) -> Result<u64, WebvgStreamError> {
    let [cx, cy, cz] = hilbert_cell(point, mesh_aabb, bits)?;
    hilbert3d(cx, cy, cz, bits)
}

/// Canonical VGPK v1 directory sort key (spec 147 § 4.1).
///
/// Ordering places root pages first by ascending `page_id`, followed by non-root pages ordered
/// by descending `lod_band` (coarse first), ascending `hilbert_rank`, and ascending `page_id`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WebvgPageSortKey {
    /// Unique page identifier within the pack.
    pub page_id: u32,
    /// LOD band (`0` is the finest band; larger numbers are coarser).
    pub lod_band: u32,
    /// 3D Hilbert rank (`0` for root pages).
    pub hilbert_rank: u64,
    /// `true` when every cluster in the page is a root (`parent_error == ROOT_ERROR`).
    pub is_root: bool,
}

/// Compares two [`WebvgPageSortKey`] values in canonical VGPK v1 streaming order (spec 147 § 4.1).
#[must_use]
pub fn webvg_page_sort_cmp(a: &WebvgPageSortKey, b: &WebvgPageSortKey) -> Ordering {
    match (a.is_root, b.is_root) {
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        (true, true) => a.page_id.cmp(&b.page_id),
        (false, false) => b
            .lod_band
            .cmp(&a.lod_band)
            .then_with(|| a.hilbert_rank.cmp(&b.hilbert_rank))
            .then_with(|| a.page_id.cmp(&b.page_id)),
    }
}

impl Ord for WebvgPageSortKey {
    fn cmp(&self, other: &Self) -> Ordering {
        webvg_page_sort_cmp(self, other)
    }
}

impl PartialOrd for WebvgPageSortKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Sorts `pages` in place into canonical VGPK v1 streaming order (spec 147 § 4.1):
/// roots by ascending `page_id`, then non-roots by descending `lod_band`, ascending
/// `hilbert_rank`, and ascending `page_id`.
pub fn sort_webvg_pages<T>(pages: &mut [T], key: impl Fn(&T) -> WebvgPageSortKey) {
    pages.sort_by(|a, b| webvg_page_sort_cmp(&key(a), &key(b)));
}

/// Unranked page descriptor passed to [`order_webvg_pages`] by a pack writer or test fixture.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WebvgPageOrderInput {
    /// Unique page identifier.
    pub page_id: u32,
    /// LOD band (`0` = finest).
    pub lod_band: u32,
    /// `true` when every cluster in the page is a root cluster.
    pub is_root: bool,
    /// Center of the AABB of this page's cluster bound centers.
    pub centroid: [f32; 3],
}

/// Page ranked with [`WEBVG_HILBERT_ORDER`] and sorted into canonical VGPK v1 directory order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WebvgOrderedPage {
    /// Unique page identifier.
    pub page_id: u32,
    /// LOD band (`0` = finest).
    pub lod_band: u32,
    /// `true` when every cluster in the page is a root cluster.
    pub is_root: bool,
    /// Assigned 3D Hilbert rank (`0` for root pages).
    pub hilbert_rank: u64,
}

impl WebvgOrderedPage {
    /// Returns the sort key of this ordered page.
    #[must_use]
    pub const fn sort_key(&self) -> WebvgPageSortKey {
        WebvgPageSortKey {
            page_id: self.page_id,
            lod_band: self.lod_band,
            hilbert_rank: self.hilbert_rank,
            is_root: self.is_root,
        }
    }
}

/// Assigns VGPK v1 (`hilbert_order = 8`) Hilbert ranks to `pages` inside `mesh_aabb`
/// (setting `0` for root pages) and returns them sorted in canonical streaming order
/// (spec 147 § 4.1).
///
/// # Errors
///
/// Propagates [`WebvgStreamError`] if Hilbert evaluation fails.
pub fn order_webvg_pages(
    pages: &[WebvgPageOrderInput],
    mesh_aabb: WebvgBoundsAabb,
) -> Result<Vec<WebvgOrderedPage>, WebvgStreamError> {
    let mut ranked = Vec::with_capacity(pages.len());
    for p in pages {
        let hilbert_rank = if p.is_root {
            0
        } else {
            hilbert_rank_for_point(p.centroid, mesh_aabb, WEBVG_HILBERT_ORDER)?
        };
        ranked.push(WebvgOrderedPage {
            page_id: p.page_id,
            lod_band: p.lod_band,
            is_root: p.is_root,
            hilbert_rank,
        });
    }
    sort_webvg_pages(&mut ranked, WebvgOrderedPage::sort_key);
    Ok(ranked)
}
