// SPDX-License-Identifier: MPL-2.0
//! Baked card maps and the CPU references mirrored by `lab_forward.wgsl` (ADR-15545).
//!
//! Texture inputs reuse [`crate::GraphTexture`], including its cooked BC chain and portable
//! RGBA fallback. Slots 4 and 5 are reserved for strand data and flow on a mapped hair material.

use crate::{GraphTexture, LabTexture};

/// Root-to-tip is present in the packed strand texture's R channel.
pub const ROOT: u8 = 1;
/// Optical depth is present in G; zero is the exposed layer.
pub const DEPTH: u8 = 2;
/// Normalized strand identity is present in B.
pub const ID: u8 = 4;
/// Perceptual strand roughness is present in A.
pub const ROUGHNESS: u8 = 8;
/// All four packed strand channels.
pub const ALL: u8 = ROOT | DEPTH | ID | ROUGHNESS;
/// A flow map is present (computed by [`CardMaps::flags`], not stored in `channels`).
pub const FLOW: u8 = 16;
/// Marker distinguishing the card parameters from the edge-wear block they share.
pub(crate) const BLOCK_MARKER: f32 = -15545.0;

/// Optional baked strand and flow textures on a hair, grass, fur or feather card.
///
/// The packed linear RGBA texture is `[root-to-tip, depth, strand ID, roughness]`.
/// `channels` makes each missing channel independently fall back to the original shader.
/// Flow is linear XY, centered at 0.5, in the mesh tangent/bitangent frame; a neutral vector
/// keeps the mesh tangent. Texture slots 4 and 5 replace detail maps while these maps are active.
#[derive(Clone, Debug)]
pub struct CardMaps {
    /// Packed linear RGBA strand data (BC7 preferred).
    pub strand: Option<GraphTexture>,
    /// Linear XY strand direction (BC5 preferred).
    pub flow: Option<GraphTexture>,
    /// Present channels in `strand`: [`ROOT`], [`DEPTH`], [`ID`], [`ROUGHNESS`].
    pub channels: u8,
    /// Root darkening amount, 0..1, multiplied by `1 - ramp_t`.
    pub root_darkening: f32,
    /// Optical-depth scale, 0..8; layer visibility is `exp(-depth * depth_scale)`.
    pub depth_scale: f32,
    /// Strand hue variation, 0..1, as a blend toward a cyclic RGB permutation.
    pub hue_variation: f32,
    /// Strand value variation, 0..1, centered around the base value.
    pub value_variation: f32,
    /// Blend from the authored lobe exponents to map-derived widths, 0..1.
    pub roughness_strength: f32,
}

impl CardMaps {
    /// No maps; the material follows the original hair shader exactly.
    pub const EMPTY: Self = Self {
        strand: None,
        flow: None,
        channels: ALL,
        root_darkening: 0.0,
        depth_scale: 1.0,
        hue_variation: 0.08,
        value_variation: 0.12,
        roughness_strength: 1.0,
    };

    /// Only channels with an actual texture can become active. The renderer ignores these flags
    /// while hair shading is disabled.
    #[must_use]
    pub fn flags(&self) -> u8 {
        let available = |tex: &GraphTexture| {
            tex.dynamic.is_some()
                || tex.shared.is_some()
                || tex.compressed.is_some()
                || tex.asset.as_ref().is_some_and(|asset| asset.serial().is_some())
                || (tex.image.width != 0
                    && tex.image.height != 0
                    && u64::from(tex.image.width) * u64::from(tex.image.height)
                        <= tex.image.rgba.len() as u64 / 4)
        };
        self.strand
            .as_ref()
            .filter(|t| available(t))
            .map_or(0, |_| self.channels & ALL)
            | self.flow.as_ref().filter(|t| available(t)).map_or(0, |_| FLOW)
    }

    /// The mapped texture for the renderer's existing material binding slot.
    pub(crate) fn texture(&self, slot: usize) -> Option<&GraphTexture> {
        match slot {
            4 if self.flags() & ALL != 0 => self.strand.as_ref(),
            5 if self.flags() & FLOW != 0 => self.flow.as_ref(),
            _ => None,
        }
    }

    /// The two reused edge-wear vectors. No material record or shader binding grows.
    pub(crate) fn pack(&self) -> ([f32; 4], [f32; 4]) {
        let f = |v: f32, hi: f32, fallback: f32| {
            if v.is_finite() { v.clamp(0.0, hi) } else { fallback }
        };
        (
            [
                f32::from(self.flags()),
                f(self.depth_scale, 8.0, 1.0),
                f(self.root_darkening, 1.0, 0.0),
                f(self.roughness_strength, 1.0, 1.0),
            ],
            [
                f(self.hue_variation, 1.0, 0.08),
                f(self.value_variation, 1.0, 0.12),
                0.0,
                BLOCK_MARKER,
            ],
        )
    }
}

impl Default for CardMaps {
    fn default() -> Self {
        Self::EMPTY
    }
}

/// Whether either temporal resolve can accumulate the card's stochastic coverage.
pub(crate) fn temporal_frame(taau: bool, post: Option<&crate::PostSettings>, shadow_debug: u32) -> bool {
    shadow_debug == 0 && (taau || post.is_some_and(|post| post.enabled && post.taa))
}

/// The ramp coordinate: a baked channel replaces `v`, while absence preserves `v`.
#[must_use]
pub fn ramp_coordinate(v: f32, root: Option<f32>) -> f32 {
    root.unwrap_or(v)
}

/// Exponential visibility through normalized baked optical depth (Beer–Lambert).
/// This is a cheap baked layer approximation, not a light-space deep shadow map.
#[must_use]
pub fn depth_visibility(depth: f32, scale: f32) -> f32 {
    (-depth.clamp(0.0, 1.0) * scale.clamp(0.0, 8.0)).exp()
}

/// Map roughness to a Kajiya–Kay exponent via `e = 2 / roughness^4 - 2`, clamped to
/// 1..2048, then blend with the authored exponent.
#[must_use]
pub fn lobe_exponent(authored: f32, roughness: f32, strength: f32) -> f32 {
    let r = roughness.clamp(0.04, 1.0);
    let mapped = (2.0 / (r * r * r * r) - 2.0).clamp(1.0, 2048.0);
    authored + (mapped - authored) * strength.clamp(0.0, 1.0)
}

/// Stable per-strand hue/value tint. ID is a normalized scalar, not a packed integer.
/// Hue blends toward `gbr` below ID 0.5 and `brg` above it; value is centered at ID 0.5.
#[must_use]
pub fn strand_color(color: [f32; 3], id: f32, hue: f32, value: f32) -> [f32; 3] {
    let id = id.clamp(0.0, 1.0);
    let k = (2.0 * id - 1.0).abs() * hue;
    let other = if id < 0.5 {
        [color[1], color[2], color[0]]
    } else {
        [color[2], color[0], color[1]]
    };
    let gain = 1.0 + (2.0 * id - 1.0) * value;
    [0, 1, 2].map(|i| (color[i] + (other[i] - color[i]) * k) * gain)
}

/// Decode flow in the orthonormal card frame. `tangent` and `normal` are unit, perpendicular
/// world-space vectors; `handedness` is the mesh tangent's sign. Neutral XY keeps the tangent.
#[must_use]
pub fn flow_tangent(flow: [f32; 2], tangent: [f32; 3], normal: [f32; 3], handedness: f32) -> [f32; 3] {
    let xy = flow.map(|v| v * 2.0 - 1.0);
    let length = (xy[0] * xy[0] + xy[1] * xy[1]).sqrt();
    if length < 0.01 {
        return tangent;
    }
    let b = [
        normal[1] * tangent[2] - normal[2] * tangent[1],
        normal[2] * tangent[0] - normal[0] * tangent[2],
        normal[0] * tangent[1] - normal[1] * tangent[0],
    ];
    [0, 1, 2].map(|i| (tangent[i] * xy[0] + b[i] * handedness * xy[1]) / length)
}

/// Pack same-size single-channel byte maps into linear RGBA strand data. Missing R/G/B/A
/// channels fill 0/0/128/128 but remain disabled in the returned channel mask.
///
/// # Errors
/// Returns `card_map_dimensions` for zero/overflowing dimensions or a wrong channel length.
pub fn pack_channels(
    width: u32,
    height: u32,
    channels: [Option<&[u8]>; 4],
) -> Result<(LabTexture, u8), &'static str> {
    let len = u64::from(width) * u64::from(height);
    let Some(bytes) = len.checked_mul(4).and_then(|n| usize::try_from(n).ok()) else {
        return Err("card_map_dimensions");
    };
    if width == 0
        || height == 0
        || width > 8192
        || height > 8192
        || channels.iter().flatten().any(|c| c.len() as u64 != len)
    {
        return Err("card_map_dimensions");
    }
    let mut rgba = vec![0; bytes];
    let defaults = [0, 0, 128, 128];
    let mut flags = 0;
    for (i, map) in channels.iter().enumerate() {
        if map.is_some() {
            flags |= 1 << i;
        }
        for (j, pixel) in rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            pixel[i] = map.map_or(defaults[i], |values| values[j]);
        }
    }
    Ok((LabTexture { width, height, rgba }, flags))
}

/// Differentiate a card's world-position offset along its tangent and bitangent with a symmetric
/// `1/64` m (`0.015625` m, span `1/32` m) central difference, then rebuild its normal. This mirrors
/// the mapped-card vertex shader (ADR-15781). Degenerate frames preserve the input. The offset is
/// sampled at the same time and attributes.
#[must_use]
pub fn deformed_frame(
    position: [f32; 3],
    tangent: [f32; 3],
    normal: [f32; 3],
    handedness: f32,
    offset: impl Fn([f32; 3]) -> [f32; 3],
) -> ([f32; 3], [f32; 3]) {
    use regia_core::glam::Vec3;
    let p = Vec3::from_array(position);
    let raw_normal = Vec3::from_array(normal);
    let raw_tangent = Vec3::from_array(tangent);
    let valid_input = raw_normal.length() > 1e-5 && raw_tangent.length() > 1e-5;
    if !valid_input {
        return (tangent, normal);
    }
    let n = raw_normal / raw_normal.length();
    let projected = raw_tangent - n * n.dot(raw_tangent);
    let t = projected / projected.length_squared().max(1e-12).sqrt();
    let b = n.cross(t) * handedness;
    let step = 0.015625;
    let span = 0.03125;
    let dt = t * span
        + (Vec3::from_array(offset((p + t * step).to_array()))
            - Vec3::from_array(offset((p - t * step).to_array())));
    let db = b * span
        + (Vec3::from_array(offset((p + b * step).to_array()))
            - Vec3::from_array(offset((p - b * step).to_array())));
    let bent_normal = dt.cross(db) * handedness;
    let dt_len = dt.length();
    let bn_len = bent_normal.length();
    if dt_len > 1e-8 && bn_len > 1e-12 {
        return ((dt / dt_len).to_array(), (bent_normal / bn_len).to_array());
    }
    (tangent, normal)
}

/// Root darkening multiplier at the already clamped ramp coordinate.
#[must_use]
pub fn root_darkening(ramp: f32, amount: f32) -> f32 {
    1.0 - amount.clamp(0.0, 1.0) * (1.0 - ramp.clamp(0.0, 1.0))
}

/// The mapped primary and secondary exponents, preserving their authored ratio before blending.
/// This is the CPU reference for `card_lobe_exponents` in the shader.
#[must_use]
pub fn lobe_exponents(primary: f32, secondary: f32, roughness: f32, strength: f32) -> [f32; 2] {
    let mapped = lobe_exponent(primary, roughness, 1.0);
    let second = (mapped * (secondary / primary.max(1.0))).clamp(1.0, 2048.0);
    [
        primary + (mapped - primary) * strength,
        secondary + (second - secondary) * strength,
    ]
}

/// Per-strand shift: a baked normalized ID replaces the procedural cell hash when present.
#[must_use]
pub fn mapped_shift(hair: &super::HairFactors, u: f32, id: Option<f32>) -> f32 {
    match id {
        Some(id) => (id - 0.5) * hair.shift_noise,
        None => super::strand_shift(hair, u),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashed_cards_follow_both_temporal_resolves_and_skip_disabled_post() {
        let mut post = crate::PostSettings {
            enabled: true,
            taa: true,
            ..Default::default()
        };
        assert!(temporal_frame(false, Some(&post), 0));
        assert!(temporal_frame(true, None, 0));
        assert!(!temporal_frame(false, None, 0));
        assert!(!temporal_frame(true, Some(&post), 1));
        post.enabled = false;
        assert!(!temporal_frame(false, Some(&post), 0));
        post.enabled = true;
        post.taa = false;
        assert!(!temporal_frame(false, Some(&post), 0));
    }

    #[test]
    fn pack_bounds_all_factors_and_rejects_unreasonable_sizes() {
        let maps = CardMaps {
            depth_scale: f32::NAN,
            root_darkening: 2.0,
            roughness_strength: -1.0,
            hue_variation: f32::INFINITY,
            value_variation: 4.0,
            ..CardMaps::EMPTY
        };
        let (a, b) = maps.pack();
        assert_eq!(&a[1..], &[1.0, 1.0, 0.0]);
        assert_eq!(&b[..2], &[0.08, 1.0]);
        assert!(pack_channels(u32::MAX, 1, [None; 4]).is_err());
        assert!(pack_channels(u32::MAX, u32::MAX, [None; 4]).is_err());
    }
}
