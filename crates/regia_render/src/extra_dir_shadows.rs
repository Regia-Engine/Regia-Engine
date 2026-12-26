// SPDX-License-Identifier: MPL-2.0
//! Shadows of the extra directional lights (KI-RN-001, ADR-10214).
//!
//! The sun keeps its cascaded shadow map. Each of the first
//! [`crate::FrameQuality::extra_directional_shadows`] extra directional lights whose component casts
//! shadows ([`crate::LightsViews::extra_shadows`]) gets a set of [`EXTRA_DIRECTIONAL_SHADOW_CASCADES`]
//! orthographic cascades, squares of [`EXTRA_DIRECTIONAL_SHADOW_TILE`] texels in the local shadow
//! atlas the point and spot lights and the near sun tile share. Cascade `k` is fit around the
//! camera's frustum slice up to [`EXTRA_DIRECTIONAL_SHADOW_SPLITS_M`]`[k]` (capped at the sun's
//! shadow distance), the same sphere fit as the sun's cascades. The forward and visibility-buffer
//! resolve, the terrain's scatter impostors and its water read them; the tiles are redrawn every
//! frame (no page cache).
//!
//! Budget per tier (the profile's `extra_directional_shadows`): Desktop High and Ultra 1 light,
//! every other preset 0. One light costs two 2048² depth squares (32 MiB of the atlas) and two
//! atlas draws of the mesh casters per frame; without shadowed local lights the atlas grows to the
//! smallest edge that holds the near sun tile and the cascades ([`extra_atlas_edge`]).

use crate::shadow::{AtlasRect, layout_local_shadow_tiles, layout_shadow_tiles_reserved, pack_atlas_rects};

/// Cascades one shadowed extra directional light gets.
pub const EXTRA_DIRECTIONAL_SHADOW_CASCADES: usize = 2;

/// Maximum extra directional shadow cascades across all extra directional lights.
pub const MAX_EXTRA_DIRECTIONAL_SHADOW_CASCADES: usize =
    crate::MAX_EXTRA_DIRECTIONAL * EXTRA_DIRECTIONAL_SHADOW_CASCADES;

/// Edge (texels) of one extra directional light's cascade square in the shadow atlas.
pub const EXTRA_DIRECTIONAL_SHADOW_TILE: u32 = 2048;

/// Far view distance (metres) of each extra-light cascade, nearest first. The second reaches past
/// the distances where scatter classes switch to impostors on the shipped presets.
pub const EXTRA_DIRECTIONAL_SHADOW_SPLITS_M: [f32; EXTRA_DIRECTIONAL_SHADOW_CASCADES] = [30.0, 200.0];

/// Largest atlas edge [`extra_atlas_edge`] grows to.
const MAX_ATLAS_EDGE: u32 = 8192;

/// The extra-light slots that get a cascade set this frame: the first `cap` slots (entity order)
/// among the `count` extra lights whose `casts` flag is set. `cap` is clamped to
/// [`crate::MAX_EXTRA_DIRECTIONAL`].
#[must_use]
pub fn shadowed_extra_slots(casts: &[bool], count: usize, cap: u32) -> [bool; crate::MAX_EXTRA_DIRECTIONAL] {
    let mut out = [false; crate::MAX_EXTRA_DIRECTIONAL];
    let cap = (cap as usize).min(crate::MAX_EXTRA_DIRECTIONAL);
    let mut taken = 0usize;
    for (slot, flag) in out.iter_mut().enumerate().take(count.min(casts.len())) {
        if taken >= cap {
            break;
        }
        if casts[slot] {
            *flag = true;
            taken += 1;
        }
    }
    out
}

/// The view distances `(near, far)` of each extra-light cascade for a view from `near` to
/// `shadow_far` metres; a cascade that would start past `shadow_far` is left out, so a short view
/// gets fewer cascades. Never empty when `shadow_far > near`.
#[must_use]
pub fn extra_cascade_slices(
    near: f32,
    shadow_far: f32,
) -> ([(f32, f32); EXTRA_DIRECTIONAL_SHADOW_CASCADES], usize) {
    let mut out = [(0.0, 0.0); EXTRA_DIRECTIONAL_SHADOW_CASCADES];
    let mut count = 0usize;
    let mut lo = near.max(0.0);
    for &split in &EXTRA_DIRECTIONAL_SHADOW_SPLITS_M {
        if shadow_far.is_nan() || shadow_far <= lo {
            break;
        }
        let hi = split.min(shadow_far);
        if hi <= lo {
            break;
        }
        out[count] = (lo, hi);
        count += 1;
        lo = hi;
    }
    (out, count)
}

/// Smallest atlas edge that holds the squares `reserved` (the near sun tile, then the extra-light
/// cascades) when no local light needs the atlas: the largest square, then grown in steps of the
/// extra-light tile until they pack (at most 8192).
#[must_use]
pub fn extra_atlas_edge(reserved: &[u32]) -> u32 {
    let largest = reserved.iter().copied().max().unwrap_or(0);
    if largest == 0 {
        return 0;
    }
    let mut edge = largest;
    while edge < MAX_ATLAS_EDGE {
        if pack_atlas_rects(reserved, edge).is_some() {
            return edge;
        }
        edge += EXTRA_DIRECTIONAL_SHADOW_TILE.min(largest);
    }
    MAX_ATLAS_EDGE
}

/// Atlas layout with the near sun tile (`near`, 0 = none) and `extra` squares of `extra_edge`
/// reserved before the local-light faces: `(near rect, extra rects, face rects)`. The faces' largest
/// size class is halved until everything fits; when the extra squares cannot fit at all they are
/// dropped (empty) and the layout is [`layout_shadow_tiles_reserved`]'s.
#[must_use]
pub fn layout_with_extra_squares(
    near: u32,
    extra: usize,
    extra_edge: u32,
    faces: &[u32],
    importance: &[f32],
    atlas: u32,
) -> (Option<AtlasRect>, Vec<AtlasRect>, Vec<AtlasRect>) {
    if extra == 0 || extra_edge == 0 || extra_edge > atlas {
        let (near_rect, rects) = layout_shadow_tiles_reserved(near, faces, importance, atlas);
        return (near_rect, Vec::new(), rects);
    }
    let near = if near > atlas { 0 } else { near };
    let mut edges: Vec<u32> = layout_local_shadow_tiles(faces, importance, atlas)
        .iter()
        .map(|rect| rect.size)
        .collect();
    let lead = usize::from(near > 0);
    for _ in 0..24 {
        let mut sizes = Vec::with_capacity(lead + extra + edges.len());
        if near > 0 {
            sizes.push(near);
        }
        sizes.extend(std::iter::repeat_n(extra_edge, extra));
        sizes.extend_from_slice(&edges);
        if let Some(rects) = pack_atlas_rects(&sizes, atlas) {
            let near_rect = (near > 0).then(|| rects[0]);
            let extra_rects = rects[lead..lead + extra].to_vec();
            let face_rects = rects[lead + extra..].to_vec();
            return (near_rect, extra_rects, face_rects);
        }
        let max_edge = edges.iter().copied().max().unwrap_or(1);
        if edges.is_empty() || max_edge <= 1 {
            break;
        }
        let next = (max_edge / 2).max(1);
        for edge in &mut edges {
            if *edge == max_edge {
                *edge = next;
            }
        }
    }
    let (near_rect, rects) = layout_shadow_tiles_reserved(near, faces, importance, atlas);
    (near_rect, Vec::new(), rects)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FrameQuality, RenderProfile, RenderProfilePreset};

    #[test]
    fn extra_directional_shadow_tier_cap() {
        // Desktop High and Ultra shadow one extra directional light; every other preset none, and
        // the lab baseline none (blessed images stay as they were).
        for (preset, want) in [
            (RenderProfilePreset::MobileLow, 0),
            (RenderProfilePreset::MobileHigh, 0),
            (RenderProfilePreset::DesktopLow, 0),
            (RenderProfilePreset::Deck, 0),
            (RenderProfilePreset::DesktopHigh, 1),
            (RenderProfilePreset::DesktopUltra, 1),
            (RenderProfilePreset::Cinematic, 1),
        ] {
            let quality = FrameQuality::from_profile(&RenderProfile::from_preset(preset));
            assert_eq!(quality.extra_directional_shadows, want, "{preset:?}");
        }
        assert_eq!(FrameQuality::LAB.extra_directional_shadows, 0);
        // A profile asking for more than the extra lights a frame draws is clamped.
        let mut profile = RenderProfile::from_preset(RenderProfilePreset::DesktopHigh);
        profile.extra_directional_shadows = 99;
        assert_eq!(
            FrameQuality::from_profile(&profile).extra_directional_shadows,
            crate::MAX_EXTRA_DIRECTIONAL as u32
        );
        // The cap takes the first casting lights in slot order; a light that does not cast is
        // skipped, not counted.
        let casts = [false, true, true];
        assert_eq!(shadowed_extra_slots(&casts, 3, 1), [false, true, false]);
        assert_eq!(shadowed_extra_slots(&casts, 3, 0), [false; 3]);
        assert_eq!(shadowed_extra_slots(&casts, 3, 9), [false, true, true]);
        assert_eq!(shadowed_extra_slots(&casts, 2, 9), [false, true, false]);
    }

    #[test]
    fn extra_cascades_follow_the_shadow_distance() {
        let (slices, count) = extra_cascade_slices(0.1, 400.0);
        assert_eq!(count, 2);
        assert_eq!(slices[0], (0.1, 30.0));
        assert_eq!(slices[1], (30.0, 200.0));
        // A short view: one cascade, ending at the view's shadow distance.
        let (slices, count) = extra_cascade_slices(0.1, 20.0);
        assert_eq!(count, 1);
        assert_eq!(slices[0], (0.1, 20.0));
        assert_eq!(extra_cascade_slices(5.0, 5.0).1, 0);
        assert_eq!(extra_cascade_slices(0.1, f32::NAN).1, 0);
    }

    #[test]
    fn extra_squares_share_the_atlas_without_overlap() {
        // High: near tile 2048, one light's two cascades, four spot faces in the 8192 atlas.
        let faces = [1u32, 1, 1, 1];
        let importance = [1.0f32, 0.5, 0.25, 0.1];
        let (near, extra, rects) = layout_with_extra_squares(2048, 2, 2048, &faces, &importance, 8192);
        let near = near.expect("near tile kept");
        assert_eq!(extra.len(), 2);
        assert_eq!(rects.len(), 4);
        let mut all = vec![near];
        all.extend_from_slice(&extra);
        all.extend_from_slice(&rects);
        for rect in &extra {
            assert_eq!(rect.size, 2048);
        }
        for (i, a) in all.iter().enumerate() {
            assert!(
                a.x + a.size <= 8192 && a.y + a.size <= 8192,
                "{a:?} leaves the atlas"
            );
            for b in &all[i + 1..] {
                let apart =
                    a.x + a.size <= b.x || b.x + b.size <= a.x || a.y + a.size <= b.y || b.y + b.size <= a.y;
                assert!(apart, "{a:?} overlaps {b:?}");
            }
        }
        // No extra squares: the old layout, unchanged.
        let (n0, e0, r0) = layout_with_extra_squares(2048, 0, 2048, &faces, &importance, 8192);
        let (n1, r1) = layout_shadow_tiles_reserved(2048, &faces, &importance, 8192);
        assert_eq!((n0, r0), (n1, r1));
        assert!(e0.is_empty());
        // Squares bigger than the atlas are dropped, never clipped.
        let (_, e2, _) = layout_with_extra_squares(0, 2, 4096, &faces, &importance, 2048);
        assert!(e2.is_empty());
    }

    #[test]
    fn extra_atlas_edge_is_the_smallest_that_packs() {
        assert_eq!(extra_atlas_edge(&[]), 0);
        // High without local lights: the near tile and two cascades fit a 4096 square.
        assert_eq!(extra_atlas_edge(&[2048, 2048, 2048]), 4096);
        // No near tile: two cascades side by side.
        assert_eq!(extra_atlas_edge(&[2048, 2048]), 4096);
        // Ultra: a 4096 near tile and two 2048 cascades in a 6144 square.
        assert_eq!(extra_atlas_edge(&[4096, 2048, 2048]), 6144);
        assert!(pack_atlas_rects(&[4096, 2048, 2048], 6144).is_some());
    }

    #[test]
    fn tile_code_round_trips() {
        use crate::lights_views::extra_shadow_tile_code;
        assert_eq!(extra_shadow_tile_code(None), 0.0);
        assert_eq!(extra_shadow_tile_code(Some((3, 0))), 0.0);
        assert_eq!(extra_shadow_tile_code(Some((0, 1))), 1.0);
        let code = extra_shadow_tile_code(Some((7, 2))) as u32;
        // The shader's decode.
        assert_eq!((code & 255) - 1, 7);
        assert_eq!((code >> 8) + 1, 2);
    }
}
