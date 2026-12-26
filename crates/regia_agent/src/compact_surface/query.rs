// SPDX-License-Identifier: MPL-2.0
//! Clearance, a planar section outline, and a four-view thumbnail pack (ADR-15789).
//!
//! Clearance is the Euclidean gap between two integer boxes: on each axis the gap is 0 when
//! the closed intervals overlap or touch, otherwise the distance between the nearer faces.
//! `distance_sq` is the sum of the squared gaps. `distance_floor` is the integer square root.
//!
//! The section outline is the contour of the union of the rectangles cut by an axis-aligned
//! plane. A vertical boundary at an event `u` is the symmetric difference of the coverage
//! just left of `u` and just right of `u`. Horizontal edges are the tops and bottoms of the
//! merged intervals on each band between events. Collinear edges are then merged.

use std::collections::BTreeMap;

use super::world::{CompactError, CompactWorld, Solid};

/// Which world axis a section plane is perpendicular to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Axis {
    /// The plane `x = at`. Plane coordinates are `(y, z)`.
    X,
    /// The plane `y = at`. Plane coordinates are `(x, z)`.
    Y,
    /// The plane `z = at`. Plane coordinates are `(x, y)`.
    Z,
}

impl Axis {
    /// `x`, `y` or `z`.
    pub fn parse(name: &str) -> Result<Self, CompactError> {
        match name {
            "x" => Ok(Self::X),
            "y" => Ok(Self::Y),
            "z" => Ok(Self::Z),
            _ => Err(CompactError::BadAxis),
        }
    }

    /// `x`, `y` or `z`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::X => "x",
            Self::Y => "y",
            Self::Z => "z",
        }
    }
}

/// The closest pair of boxes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Clearance {
    /// The lexicographically smaller id.
    pub id_a: String,
    /// The other id.
    pub id_b: String,
    /// Squared Euclidean gap. Zero when the boxes overlap or touch.
    pub distance_sq: i64,
    /// Floor of the Euclidean gap.
    pub distance_floor: i64,
}

/// One rectangle where a box meets the section plane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SliceRect {
    /// Object id.
    pub id: String,
    /// Minimum plane coordinate `u`.
    pub u0: i32,
    /// Minimum plane coordinate `v`.
    pub v0: i32,
    /// Maximum plane coordinate `u`.
    pub u1: i32,
    /// Maximum plane coordinate `v`.
    pub v1: i32,
}

/// One edge of the section outline. Endpoints are ordered lexicographically.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct OutlineSeg {
    /// First endpoint `u`.
    pub u0: i32,
    /// First endpoint `v`.
    pub v0: i32,
    /// Second endpoint `u`.
    pub u1: i32,
    /// Second endpoint `v`.
    pub v1: i32,
}

/// Rectangles cut by a plane, and the outline of their union.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Section {
    /// Plane axis.
    pub axis: Axis,
    /// Plane position on that axis.
    pub at: i32,
    /// Cut rectangles, in id order.
    pub rects: Vec<SliceRect>,
    /// Outline edges, in lexicographic order, with shared edges removed.
    pub outline: Vec<OutlineSeg>,
}

/// Four equal RGBA8 thumbnails.
pub struct QuadViews<'a> {
    /// Width of one thumbnail, in pixels.
    pub width: u32,
    /// Height of one thumbnail, in pixels.
    pub height: u32,
    /// Front view, `width * height * 4` bytes.
    pub front: &'a [u8],
    /// Side view, same size as `front`.
    pub side: &'a [u8],
    /// Top view, same size as `front`.
    pub top: &'a [u8],
    /// Perspective view, same size as `front`.
    pub persp: &'a [u8],
}

/// Minimum gap between two boxes. Ids are ordered so `id_a < id_b`.
/// Among equal gaps the lexicographically smallest pair wins.
pub fn clearance(world: &CompactWorld) -> Result<Clearance, CompactError> {
    if world.len() < 2 {
        return Err(CompactError::NeedTwoObjects);
    }
    let mut best: Option<(i64, String, String)> = None;
    let objects: Vec<(&str, Solid)> = world.iter().collect();
    for (index, (id_a, solid_a)) in objects.iter().enumerate() {
        for (id_b, solid_b) in objects.iter().skip(index + 1) {
            let gap_x = axis_gap(solid_a.x, solid_a.hx, solid_b.x, solid_b.hx);
            let gap_y = axis_gap(solid_a.y, solid_a.hy, solid_b.y, solid_b.hy);
            let gap_z = axis_gap(solid_a.z, solid_a.hz, solid_b.z, solid_b.hz);
            let distance_sq = gap_x * gap_x + gap_y * gap_y + gap_z * gap_z;
            let pair = (*id_a, *id_b);
            let replace = match &best {
                None => true,
                Some((best_sq, best_a, best_b)) => {
                    distance_sq < *best_sq
                        || (distance_sq == *best_sq && pair < (best_a.as_str(), best_b.as_str()))
                }
            };
            if replace {
                best = Some((distance_sq, (*id_a).to_string(), (*id_b).to_string()));
            }
        }
    }
    let Some((distance_sq, id_a, id_b)) = best else {
        return Err(CompactError::NeedTwoObjects);
    };
    let distance_floor = i64::try_from(isqrt(u64::try_from(distance_sq).unwrap_or(0))).unwrap_or(0);
    Ok(Clearance {
        id_a,
        id_b,
        distance_sq,
        distance_floor,
    })
}

/// Rectangles where boxes meet the plane `axis = at`, and the outline of their union.
#[must_use]
pub fn section_outline(world: &CompactWorld, axis: Axis, at: i32) -> Section {
    let mut rects = Vec::new();
    for (id, solid) in world.iter() {
        if let Some(rect) = slice_rect(id, solid, axis, at) {
            rects.push(rect);
        }
    }
    rects.sort_by(|left, right| left.id.cmp(&right.id));
    let outline = outline_of(&rects);
    Section {
        axis,
        at,
        rects,
        outline,
    }
}

/// Pack front, side, top and perspective into one image, front|side on the top row.
pub fn pack_quad(views: QuadViews<'_>) -> Result<Vec<u8>, CompactError> {
    let width = views.width;
    let height = views.height;
    if width == 0 || height == 0 || width > 256 || height > 256 {
        return Err(CompactError::ImageSize);
    }
    let pixels = usize::try_from(width)
        .ok()
        .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
        .ok_or(CompactError::ImageSize)?;
    let view_bytes = pixels.checked_mul(4).ok_or(CompactError::ImageSize)?;
    for view in [views.front, views.side, views.top, views.persp] {
        if view.len() != view_bytes {
            return Err(CompactError::BadImage);
        }
    }
    let out_w = usize::try_from(width).unwrap_or(0).saturating_mul(2);
    let out_h = usize::try_from(height).unwrap_or(0).saturating_mul(2);
    let out_bytes = out_w
        .checked_mul(out_h)
        .and_then(|n| n.checked_mul(4))
        .ok_or(CompactError::ImageSize)?;
    let mut out = vec![0u8; out_bytes];
    blit(&mut out, out_w, 0, 0, views.front, width, height);
    blit(&mut out, out_w, width, 0, views.side, width, height);
    blit(&mut out, out_w, 0, height, views.top, width, height);
    blit(&mut out, out_w, width, height, views.persp, width, height);
    Ok(out)
}

fn axis_gap(a_center: i32, a_half: i32, b_center: i32, b_half: i32) -> i64 {
    let a0 = i64::from(a_center) - i64::from(a_half);
    let a1 = i64::from(a_center) + i64::from(a_half);
    let b0 = i64::from(b_center) - i64::from(b_half);
    let b1 = i64::from(b_center) + i64::from(b_half);
    if a1 < b0 {
        b0 - a1
    } else if b1 < a0 {
        a0 - b1
    } else {
        0
    }
}

/// Floor of the square root. The step `(x + n / x) / 2` is Heron's method with truncating division.
fn isqrt(n: u64) -> u64 {
    if n < 2 {
        return n;
    }
    let mut x = n;
    let mut y = x.div_ceil(2);
    while y < x {
        x = y;
        y = (x + n / x) / 2;
    }
    x
}

fn hits(center: i32, half: i32, at: i32) -> bool {
    let lo = i64::from(center) - i64::from(half);
    let hi = i64::from(center) + i64::from(half);
    lo <= i64::from(at) && hi >= i64::from(at)
}

fn slice_rect(id: &str, solid: Solid, axis: Axis, at: i32) -> Option<SliceRect> {
    let (along, half, u, hu, v, hv) = match axis {
        Axis::X => (solid.x, solid.hx, solid.y, solid.hy, solid.z, solid.hz),
        Axis::Y => (solid.y, solid.hy, solid.x, solid.hx, solid.z, solid.hz),
        Axis::Z => (solid.z, solid.hz, solid.x, solid.hx, solid.y, solid.hy),
    };
    if !hits(along, half, at) {
        return None;
    }
    Some(SliceRect {
        id: id.to_string(),
        u0: u.saturating_sub(hu),
        v0: v.saturating_sub(hv),
        u1: u.saturating_add(hu),
        v1: v.saturating_add(hv),
    })
}

fn outline_of(rects: &[SliceRect]) -> Vec<OutlineSeg> {
    let mut events = Vec::new();
    for rect in rects {
        events.push(rect.u0);
        events.push(rect.u1);
    }
    events.sort_unstable();
    events.dedup();
    let mut verticals: BTreeMap<i32, Vec<(i32, i32)>> = BTreeMap::new();
    let mut horizontals: BTreeMap<i32, Vec<(i32, i32)>> = BTreeMap::new();
    for &u in &events {
        let diff = xor_spans(&coverage(rects, u, false), &coverage(rects, u, true));
        if !diff.is_empty() {
            verticals.entry(u).or_default().extend(diff);
        }
    }
    for pair in events.windows(2) {
        let (ua, ub) = (pair[0], pair[1]);
        if ua == ub {
            continue;
        }
        for (v0, v1) in band_coverage(rects, ua, ub) {
            horizontals.entry(v0).or_default().push((ua, ub));
            horizontals.entry(v1).or_default().push((ua, ub));
        }
    }
    let mut out = Vec::new();
    for (u, spans) in verticals {
        for (v0, v1) in merge_intervals(spans) {
            if v0 != v1 {
                out.push(segment(u, v0, u, v1));
            }
        }
    }
    for (v, spans) in horizontals {
        for (u0, u1) in merge_intervals(spans) {
            if u0 != u1 {
                out.push(segment(u0, v, u1, v));
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

fn coverage(rects: &[SliceRect], u: i32, right: bool) -> Vec<(i32, i32)> {
    let mut spans = Vec::new();
    for rect in rects {
        let hit = if right {
            rect.u0 <= u && rect.u1 > u
        } else {
            rect.u0 < u && rect.u1 >= u
        };
        if hit {
            spans.push((rect.v0, rect.v1));
        }
    }
    merge_intervals(spans)
}

fn band_coverage(rects: &[SliceRect], ua: i32, ub: i32) -> Vec<(i32, i32)> {
    let mut spans = Vec::new();
    for rect in rects {
        if rect.u0 <= ua && rect.u1 >= ub {
            spans.push((rect.v0, rect.v1));
        }
    }
    merge_intervals(spans)
}

fn xor_spans(left: &[(i32, i32)], right: &[(i32, i32)]) -> Vec<(i32, i32)> {
    let mut points = Vec::new();
    for (start, end) in left.iter().chain(right.iter()) {
        points.push(*start);
        points.push(*end);
    }
    points.sort_unstable();
    points.dedup();
    let mut spans = Vec::new();
    for pair in points.windows(2) {
        let (lo, hi) = (pair[0], pair[1]);
        if lo == hi {
            continue;
        }
        let in_left = left.iter().any(|(start, end)| *start <= lo && *end >= hi);
        let in_right = right.iter().any(|(start, end)| *start <= lo && *end >= hi);
        if in_left != in_right {
            spans.push((lo, hi));
        }
    }
    merge_intervals(spans)
}

fn merge_intervals(mut spans: Vec<(i32, i32)>) -> Vec<(i32, i32)> {
    spans.retain(|(start, end)| start < end);
    spans.sort_unstable();
    let mut merged: Vec<(i32, i32)> = Vec::new();
    for (start, end) in spans {
        if merged.is_empty() {
            merged.push((start, end));
            continue;
        }
        let last = merged.len() - 1;
        if start <= merged[last].1 {
            merged[last].1 = merged[last].1.max(end);
        } else {
            merged.push((start, end));
        }
    }
    merged
}

fn segment(u0: i32, v0: i32, u1: i32, v1: i32) -> OutlineSeg {
    if (u1, v1) < (u0, v0) {
        OutlineSeg {
            u0: u1,
            v0: v1,
            u1: u0,
            v1: v0,
        }
    } else {
        OutlineSeg { u0, v0, u1, v1 }
    }
}

fn blit(dst: &mut [u8], dst_w: usize, x0: u32, y0: u32, src: &[u8], width: u32, height: u32) {
    let width = usize::try_from(width).unwrap_or(0);
    let height = usize::try_from(height).unwrap_or(0);
    let x0 = usize::try_from(x0).unwrap_or(0);
    let y0 = usize::try_from(y0).unwrap_or(0);
    for y in 0..height {
        for x in 0..width {
            let source = (y * width + x) * 4;
            let dest = ((y0 + y) * dst_w + (x0 + x)) * 4;
            if let (Some(from), Some(into)) = (src.get(source..source + 4), dst.get_mut(dest..dest + 4)) {
                into.copy_from_slice(from);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compact_surface::world::{Act, CompactError, CompactWorld};

    fn place(world: &mut CompactWorld, id: &str, x: i32, y: i32, z: i32) {
        let applied = world.apply_batch(&[Act::Spawn {
            id: id.to_string(),
            x,
            y,
            z,
            hx: 1,
            hy: 1,
            hz: 1,
        }]);
        assert!(applied.is_ok(), "{id}");
    }

    fn must_clearance(world: &CompactWorld) -> Clearance {
        match clearance(world) {
            Ok(gap) => gap,
            Err(error) => panic!("{error}"),
        }
    }

    #[test]
    fn clearance_is_the_euclidean_gap_between_aabbs() {
        let mut world = CompactWorld::new();
        assert_eq!(clearance(&world), Err(CompactError::NeedTwoObjects));
        place(&mut world, "a", 0, 0, 0);
        assert_eq!(clearance(&world), Err(CompactError::NeedTwoObjects));
        place(&mut world, "b", 5, 0, 0);
        let gap = must_clearance(&world);
        assert_eq!(gap.id_a, "a");
        assert_eq!(gap.id_b, "b");
        assert_eq!(gap.distance_sq, 9);
        assert_eq!(gap.distance_floor, 3);

        let mut touching = CompactWorld::new();
        place(&mut touching, "a", 0, 0, 0);
        place(&mut touching, "b", 2, 0, 0);
        assert_eq!(must_clearance(&touching).distance_sq, 0);

        let mut ties = CompactWorld::new();
        place(&mut ties, "a", 0, 0, 0);
        place(&mut ties, "c", -5, 0, 0);
        place(&mut ties, "b", 5, 0, 0);
        let tied = must_clearance(&ties);
        assert_eq!(tied.distance_sq, 9);
        assert_eq!((tied.id_a.as_str(), tied.id_b.as_str()), ("a", "b"));
    }

    #[test]
    fn section_outline_of_two_boxes_drops_the_shared_edge() {
        let mut world = CompactWorld::new();
        place(&mut world, "a", 1, 1, 0);
        place(&mut world, "b", 3, 1, 0);
        let section = section_outline(&world, Axis::Z, 0);
        assert_eq!(section.rects.len(), 2);
        assert_eq!(section.outline.len(), 4);
        assert!(section.outline.iter().all(|edge| !(edge.u0 == 2 && edge.u1 == 2)));
        let min_u = section.outline.iter().map(|edge| edge.u0.min(edge.u1)).min();
        let max_u = section.outline.iter().map(|edge| edge.u0.max(edge.u1)).max();
        let min_v = section.outline.iter().map(|edge| edge.v0.min(edge.v1)).min();
        let max_v = section.outline.iter().map(|edge| edge.v0.max(edge.v1)).max();
        assert_eq!((min_u, max_u, min_v, max_v), (Some(0), Some(4), Some(0), Some(2)));

        let mut solo = CompactWorld::new();
        place(&mut solo, "a", 1, 1, 0);
        let one = section_outline(&solo, Axis::Z, 0);
        assert_eq!(one.outline.len(), 4);

        let mut apart = CompactWorld::new();
        place(&mut apart, "a", 1, 1, 0);
        place(&mut apart, "b", 6, 1, 0);
        assert_eq!(section_outline(&apart, Axis::Z, 0).outline.len(), 8);

        assert!(section_outline(&world, Axis::Z, 100).rects.is_empty());
        assert!(section_outline(&world, Axis::Z, 100).outline.is_empty());

        let mut stacked = CompactWorld::new();
        place(&mut stacked, "a", 1, 1, 0);
        place(&mut stacked, "b", 1, 3, 0);
        let stack = section_outline(&stacked, Axis::Z, 0);
        assert_eq!(stack.outline.len(), 4);
        assert!(stack.outline.iter().all(|edge| !(edge.v0 == 2 && edge.v1 == 2)));
    }

    #[test]
    fn pack_quad_places_four_views_in_one_image() {
        let front = [1u8, 0, 0, 255];
        let side = [0u8, 2, 0, 255];
        let top = [0u8, 0, 3, 255];
        let persp = [4u8, 4, 4, 255];
        let packed = match pack_quad(QuadViews {
            width: 1,
            height: 1,
            front: &front,
            side: &side,
            top: &top,
            persp: &persp,
        }) {
            Ok(bytes) => bytes,
            Err(error) => panic!("{error}"),
        };
        assert_eq!(packed.len(), 16);
        assert_eq!(&packed[0..4], &front);
        assert_eq!(&packed[4..8], &side);
        assert_eq!(&packed[8..12], &top);
        assert_eq!(&packed[12..16], &persp);
        assert_eq!(
            pack_quad(QuadViews {
                width: 0,
                height: 1,
                front: &front,
                side: &side,
                top: &top,
                persp: &persp,
            }),
            Err(CompactError::ImageSize)
        );
        assert_eq!(
            pack_quad(QuadViews {
                width: 1,
                height: 1,
                front: &[0, 0, 0],
                side: &side,
                top: &top,
                persp: &persp,
            }),
            Err(CompactError::BadImage)
        );
    }
}
