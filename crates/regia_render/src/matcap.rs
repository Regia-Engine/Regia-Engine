// SPDX-License-Identifier: MPL-2.0
//! Material-capture (matcap) viewport shading (`specs/13` § 11, ADR-15975).
//!
//! A matcap image captures the appearance of a shaded sphere seen from the front. In
//! [`crate::DebugViewMode::Matcap`], every surface maps its view-space shading normal (with normal
//! maps applied) into the unit circle inscribed in `[0, 1]^2` (`u = n_v.x * 0.5 + 0.5`,
//! `v = -n_v.y * 0.5 + 0.5`; Sloan et al. 2001) and outputs the sampled colour directly without
//! scene lights, exposure or post-processing.
//!
//! Five built-in 256×256 sRGB matcaps ([`MatcapPreset`]) are generated deterministically on demand
//! in Rust with rim-padded sphere projection so bilinear filtering near grazing silhouettes never
//! bleeds dark corner pixels. Hosts and editor sessions may supply any custom RGBA8 sRGB image via
//! [`MatcapImage`] and [`MatcapSource::Custom`].

use std::sync::{Arc, OnceLock};

use regia_app::prelude::*;
use thiserror::Error;

/// Default edge length in pixels of the built-in procedural matcaps.
pub const DEFAULT_MATCAP_SIZE: u32 = 256;

/// Maximum supported edge length in pixels for a matcap image.
pub const MAX_MATCAP_SIZE: u32 = 4096;

/// Neutral dark-grey studio backdrop in sRGB `[0, 1]` used when matcap view clears the target
/// without an explicit `PostSettings::clear_color`.
pub const MATCAP_CLEAR_SRGB: [f32; 3] = [0.18, 0.18, 0.18];

/// [`MATCAP_CLEAR_SRGB`] decoded to linear light via the IEC 61966-2-1 transfer function.
pub const MATCAP_CLEAR_LINEAR: [f32; 3] = [0.027_211_781, 0.027_211_781, 0.027_211_781];

/// Errors returned when validating or decoding a matcap image.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum MatcapError {
    /// Width or height is zero.
    #[error("matcap dimensions must be non-zero (got {width}x{height})")]
    ZeroDimension {
        /// Supplied width.
        width: u32,
        /// Supplied height.
        height: u32,
    },
    /// Width or height exceeds [`MAX_MATCAP_SIZE`].
    #[error("matcap dimensions {width}x{height} exceed the {MAX_MATCAP_SIZE}px limit")]
    TooLarge {
        /// Supplied width.
        width: u32,
        /// Supplied height.
        height: u32,
    },
    /// The RGBA8 buffer length does not equal `width * height * 4`.
    #[error("matcap byte length {actual} does not match {width}x{height}x4 ({expected})")]
    ByteLengthMismatch {
        /// Supplied width.
        width: u32,
        /// Supplied height.
        height: u32,
        /// Expected byte count.
        expected: usize,
        /// Actual byte count.
        actual: usize,
    },
    /// Image decoding failed.
    #[error("failed to decode matcap image: {0}")]
    Decode(String),
}

/// CPU-side RGBA8 sRGB material-capture image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatcapImage {
    /// Width in pixels (`1..=MAX_MATCAP_SIZE`).
    pub width: u32,
    /// Height in pixels (`1..=MAX_MATCAP_SIZE`).
    pub height: u32,
    /// Row-major top-to-bottom sRGB RGBA8 texels (`width * height * 4` bytes).
    pub rgba8: Vec<u8>,
}

impl MatcapImage {
    /// Validates dimensions and buffer size and constructs a [`MatcapImage`].
    ///
    /// # Errors
    ///
    /// Returns [`MatcapError::ZeroDimension`], [`MatcapError::TooLarge`], or
    /// [`MatcapError::ByteLengthMismatch`] when the inputs are invalid.
    pub fn new(width: u32, height: u32, rgba8: Vec<u8>) -> Result<Self, MatcapError> {
        if width == 0 || height == 0 {
            return Err(MatcapError::ZeroDimension { width, height });
        }
        if width > MAX_MATCAP_SIZE || height > MAX_MATCAP_SIZE {
            return Err(MatcapError::TooLarge { width, height });
        }
        let expected = (width as usize)
            .checked_mul(height as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or(MatcapError::TooLarge { width, height })?;
        if rgba8.len() != expected {
            return Err(MatcapError::ByteLengthMismatch {
                width,
                height,
                expected,
                actual: rgba8.len(),
            });
        }
        Ok(Self { width, height, rgba8 })
    }

    /// Image dimensions `[width, height]`.
    #[must_use]
    pub const fn dimensions(&self) -> [u32; 2] {
        [self.width, self.height]
    }

    /// Clamped texel lookup at `(x, y)` (top-left origin).
    #[must_use]
    pub fn texel(&self, x: u32, y: u32) -> [u8; 4] {
        let cx = x.min(self.width - 1) as usize;
        let cy = y.min(self.height - 1) as usize;
        let i = (cy * self.width as usize + cx) * 4;
        [
            self.rgba8[i],
            self.rgba8[i + 1],
            self.rgba8[i + 2],
            self.rgba8[i + 3],
        ]
    }
}

/// Built-in procedural matcap presets generated deterministically at start-up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum MatcapPreset {
    /// Warm studio sculpting clay with soft key light and cool rim.
    #[default]
    Clay,
    /// Neutral mid-grey matte studio clay for unbiased form inspection.
    GreyClay,
    /// Glossy ivory ceramic with crisp softbox highlights to expose subtle surface ripples.
    Ceramic,
    /// High-contrast metallic studio chrome with horizon reflection for curvature inspection.
    Chrome,
    /// Clean view-space normal sphere (`n_v * 0.5 + 0.5`).
    Normal,
}

impl MatcapPreset {
    /// Every built-in preset, in menu order.
    pub const ALL: [Self; 5] = [
        Self::Clay,
        Self::GreyClay,
        Self::Ceramic,
        Self::Chrome,
        Self::Normal,
    ];

    /// Every built-in preset's stable protocol/preference name, in menu order.
    pub const NAMES: [&'static str; 5] = ["clay", "grey_clay", "ceramic", "chrome", "normal"];

    /// Stable lower-case protocol name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Clay => "clay",
            Self::GreyClay => "grey_clay",
            Self::Ceramic => "ceramic",
            Self::Chrome => "chrome",
            Self::Normal => "normal",
        }
    }

    /// Human-readable menu label (US English).
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Clay => "Clay",
            Self::GreyClay => "Grey clay",
            Self::Ceramic => "Ceramic",
            Self::Chrome => "Chrome",
            Self::Normal => "View normal",
        }
    }

    /// Parses [`Self::name`].
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|preset| preset.name() == name)
    }

    /// Cached 256×256 built-in matcap image for this preset.
    #[must_use]
    pub fn image(self) -> Arc<MatcapImage> {
        static CLAY: OnceLock<Arc<MatcapImage>> = OnceLock::new();
        static GREY_CLAY: OnceLock<Arc<MatcapImage>> = OnceLock::new();
        static CERAMIC: OnceLock<Arc<MatcapImage>> = OnceLock::new();
        static CHROME: OnceLock<Arc<MatcapImage>> = OnceLock::new();
        static NORMAL: OnceLock<Arc<MatcapImage>> = OnceLock::new();
        let slot = match self {
            Self::Clay => &CLAY,
            Self::GreyClay => &GREY_CLAY,
            Self::Ceramic => &CERAMIC,
            Self::Chrome => &CHROME,
            Self::Normal => &NORMAL,
        };
        Arc::clone(slot.get_or_init(|| Arc::new(self.generate(DEFAULT_MATCAP_SIZE))))
    }

    /// Procedurally generates this preset at `size`×`size` pixels (clamped to `1..=MAX_MATCAP_SIZE`).
    #[must_use]
    pub fn generate(self, size: u32) -> MatcapImage {
        let size = size.clamp(1, MAX_MATCAP_SIZE);
        let mut rgba8 = vec![0u8; (size * size * 4) as usize];
        let inv = 1.0 / size as f32;
        for y in 0..size {
            // Map top row (y = 0) to view_n.y = +1, bottom row to -1.
            let ny_raw = 1.0 - 2.0 * (y as f32 + 0.5) * inv;
            for x in 0..size {
                let nx_raw = 2.0 * (x as f32 + 0.5) * inv - 1.0;
                let r2 = nx_raw * nx_raw + ny_raw * ny_raw;
                // Project texels outside the inscribed unit disk onto the boundary circle so
                // bilinear sampling near the silhouette never bleeds dark corners.
                let (nx, ny, nz) = if r2 <= 1.0 {
                    (nx_raw, ny_raw, (1.0 - r2).sqrt())
                } else {
                    let r = r2.sqrt();
                    (nx_raw / r, ny_raw / r, 0.0)
                };
                let srgb = match self {
                    Self::Normal => [
                        (nx * 0.5 + 0.5).clamp(0.0, 1.0),
                        (ny * 0.5 + 0.5).clamp(0.0, 1.0),
                        (nz * 0.5 + 0.5).clamp(0.0, 1.0),
                    ],
                    _ => {
                        let linear = shade_procedural_preset(self, [nx, ny, nz]);
                        [
                            linear_to_srgb_channel(linear[0]),
                            linear_to_srgb_channel(linear[1]),
                            linear_to_srgb_channel(linear[2]),
                        ]
                    }
                };
                let i = ((y * size + x) * 4) as usize;
                rgba8[i] = (srgb[0] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                rgba8[i + 1] = (srgb[1] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                rgba8[i + 2] = (srgb[2] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                rgba8[i + 3] = 255;
            }
        }
        MatcapImage {
            width: size,
            height: size,
            rgba8,
        }
    }
}

/// Active matcap selection: either a built-in preset or a session-custom image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MatcapSource {
    /// One of the engine's procedural built-in presets.
    Builtin(MatcapPreset),
    /// A user-provided image for the current session (not stored in any project format).
    Custom {
        /// Display label (for example, a file name or `"custom"`).
        label: String,
        /// Validated RGBA8 sRGB image.
        image: Arc<MatcapImage>,
    },
}

impl Default for MatcapSource {
    fn default() -> Self {
        Self::Builtin(MatcapPreset::default())
    }
}

impl MatcapSource {
    /// Builds a custom session matcap source from a validated image and display label.
    #[must_use]
    pub fn custom(label: impl Into<String>, image: Arc<MatcapImage>) -> Self {
        Self::Custom {
            label: label.into(),
            image,
        }
    }

    /// Returns the underlying RGBA8 sRGB image.
    #[must_use]
    pub fn image(&self) -> Arc<MatcapImage> {
        match self {
            Self::Builtin(preset) => preset.image(),
            Self::Custom { image, .. } => Arc::clone(image),
        }
    }

    /// Returns the built-in preset when `self` is [`Self::Builtin`].
    #[must_use]
    pub const fn preset(&self) -> Option<MatcapPreset> {
        match self {
            Self::Builtin(preset) => Some(*preset),
            Self::Custom { .. } => None,
        }
    }

    /// Stable kind name: `"builtin"` or `"custom"`.
    #[must_use]
    pub const fn kind_name(&self) -> &'static str {
        match self {
            Self::Builtin(_) => "builtin",
            Self::Custom { .. } => "custom",
        }
    }

    /// Human-readable label for menus and status responses.
    #[must_use]
    pub fn label(&self) -> &str {
        match self {
            Self::Builtin(preset) => preset.label(),
            Self::Custom { label, .. } => label.as_str(),
        }
    }

    /// Returns true when both sources refer to the same matcap pixels (O(1) via `Arc::ptr_eq`
    /// on steady frames, falling back to content equality when distinct allocations occur).
    #[must_use]
    pub fn same_pixels(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Builtin(a), Self::Builtin(b)) => a == b,
            (Self::Custom { image: a, .. }, Self::Custom { image: b, .. }) => Arc::ptr_eq(a, b) || a == b,
            _ => false,
        }
    }
}

/// ECS resource selecting the active matcap texture for [`crate::DebugViewMode::Matcap`].
///
/// Kept as a dedicated resource beside [`crate::DebugView`] so existing `DebugView` struct
/// literals stay unbroken while runtime and editor worlds share one matcap state.
#[derive(Resource, Debug, Clone, PartialEq, Eq, Default)]
pub struct MatcapSettings {
    /// Active built-in preset or session-custom matcap image.
    pub source: MatcapSource,
}

/// Exact IEC 61966-2-1 linear-to-sRGB transfer function for one channel in `[0, 1]`.
#[must_use]
pub fn linear_to_srgb_channel(linear: f32) -> f32 {
    let c = linear.clamp(0.0, 1.0);
    if c <= 0.003_130_8 {
        c * 12.92
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    }
}

/// Exact IEC 61966-2-1 sRGB-to-linear transfer function for one channel in `[0, 1]`.
#[must_use]
pub fn srgb_to_linear_channel(srgb: f32) -> f32 {
    let c = srgb.clamp(0.0, 1.0);
    if c <= 0.040_45 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn normalize3(v: [f32; 3]) -> [f32; 3] {
    let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    if len > 1e-6 {
        [v[0] / len, v[1] / len, v[2] / len]
    } else {
        [0.0, 0.0, 1.0]
    }
}

fn dot3(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn add3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

fn scale3(a: [f32; 3], s: f32) -> [f32; 3] {
    [a[0] * s, a[1] * s, a[2] * s]
}

fn mul3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] * b[0], a[1] * b[1], a[2] * b[2]]
}

fn mix3(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    let u = 1.0 - t;
    [a[0] * u + b[0] * t, a[1] * u + b[1] * t, a[2] * u + b[2] * t]
}

fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Evaluates the procedural linear-light shading of a built-in preset at unit view normal `n`.
fn shade_procedural_preset(preset: MatcapPreset, n: [f32; 3]) -> [f32; 3] {
    let view = [0.0, 0.0, 1.0];
    let ndotv = dot3(n, view).clamp(0.0, 1.0);
    let fresnel = (1.0 - ndotv).powf(4.0);
    let key_dir = normalize3([-0.45, 0.62, 0.64]);
    let fill_dir = normalize3([0.70, 0.15, 0.50]);
    let rim_dir = normalize3([0.25, 0.65, -0.72]);
    let key_half = normalize3(add3(key_dir, view));
    let fill_half = normalize3(add3(fill_dir, view));

    // Soft wrapped diffuse for readable silhouette separation.
    let key_diff = ((dot3(n, key_dir) + 0.25) / 1.25).clamp(0.0, 1.0);
    let fill_diff = ((dot3(n, fill_dir) + 0.35) / 1.35).clamp(0.0, 1.0);
    let rim_term = ((1.0 - ndotv).powf(2.4) * (dot3(n, rim_dir) * 0.5 + 0.5)).clamp(0.0, 1.0);
    let hemi_up = (n[1] * 0.5 + 0.5).clamp(0.0, 1.0);

    let linear = match preset {
        MatcapPreset::Clay => {
            let albedo = [0.44, 0.17, 0.11];
            let amb = mix3([0.05, 0.03, 0.03], [0.16, 0.12, 0.10], hemi_up);
            let light = add3(
                amb,
                add3(
                    scale3([1.05, 0.96, 0.88], key_diff * 0.92),
                    scale3([0.36, 0.44, 0.56], fill_diff * 0.42),
                ),
            );
            let spec = dot3(n, key_half).max(0.0).powf(24.0) * 0.14;
            let rim = scale3([0.55, 0.48, 0.46], rim_term * 0.26);
            add3(add3(mul3(albedo, light), scale3([1.0, 0.92, 0.86], spec)), rim)
        }
        MatcapPreset::GreyClay => {
            let albedo = [0.34, 0.34, 0.35];
            let amb = mix3([0.05, 0.05, 0.06], [0.18, 0.19, 0.21], hemi_up);
            let light = add3(
                amb,
                add3(
                    scale3([1.0, 0.99, 0.97], key_diff * 0.95),
                    scale3([0.45, 0.48, 0.54], fill_diff * 0.40),
                ),
            );
            let spec = dot3(n, key_half).max(0.0).powf(28.0) * 0.10;
            let rim = scale3([0.50, 0.54, 0.60], rim_term * 0.28);
            add3(add3(mul3(albedo, light), [spec, spec, spec]), rim)
        }
        MatcapPreset::Ceramic => {
            let albedo = [0.68, 0.66, 0.62];
            let amb = mix3([0.08, 0.08, 0.09], [0.24, 0.25, 0.28], hemi_up);
            let light = add3(
                amb,
                add3(
                    scale3([1.0, 0.98, 0.95], key_diff * 0.82),
                    scale3([0.40, 0.46, 0.55], fill_diff * 0.35),
                ),
            );
            // Dual-lobe crisp studio softbox highlights for ripple/normal inspection.
            let spec_sharp = dot3(n, key_half).max(0.0).powf(160.0) * 0.95;
            let spec_broad = dot3(n, key_half).max(0.0).powf(24.0) * 0.16;
            let spec_fill = dot3(n, fill_half).max(0.0).powf(64.0) * 0.22;
            let env_rim = scale3([0.85, 0.88, 0.95], fresnel * 0.38);
            add3(
                add3(mul3(albedo, light), [spec_sharp + spec_broad + spec_fill; 3]),
                env_rim,
            )
        }
        MatcapPreset::Chrome => {
            // Perfect mirror reflection R = 2*(N·V)*N - V against a studio environment dome.
            let refl = normalize3([2.0 * ndotv * n[0], 2.0 * ndotv * n[1], 2.0 * ndotv * n[2] - 1.0]);
            let ry = refl[1];
            let horizon = smoothstep(-0.08, 0.08, ry);
            let ground = mix3(
                [0.04, 0.04, 0.05],
                [0.14, 0.13, 0.12],
                smoothstep(-0.85, -0.05, ry),
            );
            let sky = mix3([0.42, 0.47, 0.56], [0.14, 0.18, 0.26], smoothstep(0.05, 0.90, ry));
            let mut env = mix3(ground, sky, horizon);
            // Bright studio overhead strip light and side softbox for curvature flow lines.
            let strip = smoothstep(0.55, 0.82, ry) * smoothstep(0.55, 0.15, refl[0].abs());
            let side_box = smoothstep(0.68, 0.92, dot3(refl, normalize3([-0.6, 0.45, 0.65])));
            let cool_box = smoothstep(0.72, 0.94, dot3(refl, normalize3([0.75, 0.25, 0.55])));
            env = add3(env, scale3([0.95, 0.97, 1.0], strip * 0.85));
            env = add3(env, scale3([1.0, 0.97, 0.92], side_box * 0.95));
            env = add3(env, scale3([0.65, 0.78, 0.98], cool_box * 0.55));
            let metallic_tint = [0.92, 0.94, 0.97];
            let base = mul3(env, metallic_tint);
            add3(base, scale3([0.85, 0.90, 0.98], fresnel * 0.25))
        }
        MatcapPreset::Normal => [0.5, 0.5, 0.5],
    };
    // Soft rolloff above 0.92 so studio highlights never clip harshly.
    linear.map(|c| {
        let c = c.max(0.0);
        c / (1.0 + c * 0.35)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preset_names_round_trip_and_unknown_returns_none() {
        assert_eq!(MatcapPreset::ALL.len(), MatcapPreset::NAMES.len());
        for (preset, name) in MatcapPreset::ALL.into_iter().zip(MatcapPreset::NAMES) {
            assert_eq!(preset.name(), name);
            assert_eq!(MatcapPreset::from_name(name), Some(preset));
            assert!(!preset.label().is_empty());
        }
        assert_eq!(MatcapPreset::from_name("unknown"), None);
    }

    #[test]
    fn matcap_image_validates_inputs() {
        assert!(matches!(
            MatcapImage::new(0, 16, Vec::new()),
            Err(MatcapError::ZeroDimension { .. })
        ));
        assert!(matches!(
            MatcapImage::new(MAX_MATCAP_SIZE + 1, 1, vec![0; 4]),
            Err(MatcapError::TooLarge { .. })
        ));
        assert!(matches!(
            MatcapImage::new(4, 4, vec![0; 12]),
            Err(MatcapError::ByteLengthMismatch { .. })
        ));
        let ok = MatcapImage::new(2, 2, [10, 20, 30, 255].repeat(4)).expect("valid");
        assert_eq!(ok.dimensions(), [2, 2]);
        assert_eq!(ok.texel(1, 1), [10, 20, 30, 255]);
    }

    #[test]
    fn all_builtin_presets_generate_distinct_valid_spheres_with_rim_padding() {
        let mut centers = Vec::new();
        for preset in MatcapPreset::ALL {
            let img = preset.image();
            assert_eq!(img.dimensions(), [DEFAULT_MATCAP_SIZE, DEFAULT_MATCAP_SIZE]);
            assert!(img.rgba8.as_chunks::<4>().0.iter().all(|px| px[3] == 255));
            let center = img.texel(DEFAULT_MATCAP_SIZE / 2, DEFAULT_MATCAP_SIZE / 2);
            let corner = img.texel(0, 0);
            // Rim-padded corners must not drop to zero black.
            assert!(
                u16::from(corner[0]) + u16::from(corner[1]) + u16::from(corner[2]) > 0,
                "preset {} corner should be rim-padded, not black",
                preset.name()
            );
            assert_ne!(
                center,
                corner,
                "preset {} must shade differently from center to rim",
                preset.name()
            );
            centers.push((preset.name(), center));
        }
        // Normal preset centre faces +Z -> view normal (0, 0, 1) -> RGB (~128, ~128, 255).
        let normal_center = MatcapPreset::Normal.image().texel(128, 128);
        assert!(normal_center[0].abs_diff(128) <= 2);
        assert!(normal_center[1].abs_diff(128) <= 2);
        assert!(normal_center[2] >= 253);
    }

    #[test]
    fn iec_srgb_round_trip_is_exact_for_every_u8_level() {
        for v in 0u8..=255 {
            let s = f32::from(v) / 255.0;
            let lin = srgb_to_linear_channel(s);
            let back = (linear_to_srgb_channel(lin) * 255.0 + 0.5).floor() as u8;
            assert_eq!(back, v, "round-trip failed at level {v}");
        }
        for i in 0..3 {
            let decoded = srgb_to_linear_channel(MATCAP_CLEAR_SRGB[i]);
            assert!((decoded - MATCAP_CLEAR_LINEAR[i]).abs() < 1e-6);
        }
    }
}
