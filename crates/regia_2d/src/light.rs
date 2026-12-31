// SPDX-License-Identifier: MPL-2.0
//! 2D lights: ambient, point, spot and occluder components, the shading formula, and the
//! visible-light budget.
//!
//! Shading is `ambient + Σ color × intensity × atten(d) × cone × shadow × ndotl`. `d` is the XY
//! distance. `shadow` is 1 when a light does not cast shadows or no occluder blocks the ray;
//! otherwise it is evaluated against the light's polar shadow row (`d <= stored + bias`). A sprite
//! with no normal map uses `n = (0, 0, 1)`.

use std::collections::BTreeSet;
use std::sync::Mutex;

use bytemuck::{Pod, Zeroable};
use regia_app::prelude::*;
use regia_core::math::Vec2;
use regia_scene::{GlobalTransform, Transform};

use crate::camera::Rect2;

pub use crate::batch::{FLAG_DIAGONAL, FLAG_FLIP_X, FLAG_FLIP_Y};

/// Tracing span for the light pass.
pub const SPRITE2D_LIGHTS_SPAN: &str = "sprite2d.lights";
/// Tracing span for the shadow-row pass (polar shadow map rasterization).
pub const SPRITE2D_SHADOW_ROWS_SPAN: &str = "sprite2d.shadow_rows";
/// Tracing span for rebuilding tile occluder chunks.
pub const SPRITE2D_OCCLUDERS_REBUILD_SPAN: &str = "sprite2d.occluders_rebuild";

/// Which camera entity's [`AmbientLight2d`] wins over the resource. `None` uses the resource.
#[derive(Resource, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Light2dCamera(
    /// Camera entity, when a 2D camera is active.
    pub Option<Entity>,
);

/// Scene ambient light. The component on the camera entity wins; otherwise this resource.
#[derive(Resource, Reflect, Clone, Copy, Debug, PartialEq)]
#[reflect(Component, Resource, Default)]
pub struct AmbientLight2d {
    /// Linear RGB.
    pub color: [f32; 3],
    /// Multiplies `color`. `1` leaves a lit scene fully bright when no other light is added.
    pub intensity: f32,
}

impl Default for AmbientLight2d {
    fn default() -> Self {
        Self {
            color: [1.0, 1.0, 1.0],
            intensity: 1.0,
        }
    }
}

/// A point light in the XY plane.
#[derive(Component, Reflect, Clone, Copy, Debug, PartialEq)]
#[reflect(Component, Default)]
#[require(Transform)]
pub struct PointLight2d {
    /// Linear RGB.
    pub color: [f32; 3],
    /// Multiplies `color`.
    pub intensity: f32,
    /// XY radius. The contribution is 0 at this distance.
    pub radius: f32,
    /// Exponent of the smooth falloff (`1` is the default curve).
    pub falloff: f32,
    /// Distance above the plane, used by the normal term.
    pub height: f32,
    /// When true, hard 2D shadows are cast from occluders within `radius` (spec 86 § 16.3).
    pub shadows: bool,
    /// Sort-layer mask. Bit `i` lights sort layer `i` for `i < 32`. `u32::MAX` lights every layer.
    pub layers: u32,
}

impl Default for PointLight2d {
    fn default() -> Self {
        Self {
            color: [1.0, 1.0, 1.0],
            intensity: 1.0,
            radius: 128.0,
            falloff: 1.0,
            height: 32.0,
            shadows: false,
            layers: u32::MAX,
        }
    }
}

/// A spot light. The cone points along the entity's local +X after its Z rotation.
#[derive(Component, Reflect, Clone, Copy, Debug, PartialEq)]
#[reflect(Component, Default)]
#[require(Transform)]
pub struct SpotLight2d {
    /// Linear RGB.
    pub color: [f32; 3],
    /// Multiplies `color`.
    pub intensity: f32,
    /// XY radius. The contribution is 0 at this distance.
    pub radius: f32,
    /// Exponent of the smooth falloff.
    pub falloff: f32,
    /// Distance above the plane, used by the normal term.
    pub height: f32,
    /// When true, hard 2D shadows are cast from occluders within `radius` (spec 86 § 16.3).
    pub shadows: bool,
    /// Sort-layer mask. See [`PointLight2d::layers`].
    pub layers: u32,
    /// Full-brightness cone half-angle, in radians.
    pub inner_angle: f32,
    /// Outer cone half-angle, in radians. Past this the contribution is 0.
    pub outer_angle: f32,
}

impl Default for SpotLight2d {
    fn default() -> Self {
        Self {
            color: [1.0, 1.0, 1.0],
            intensity: 1.0,
            radius: 128.0,
            falloff: 1.0,
            height: 32.0,
            shadows: false,
            layers: u32::MAX,
            inner_angle: 0.35,
            outer_angle: 0.6,
        }
    }
}

/// Normal-map atlas for a sprite. Sprite names match the color atlas.
#[derive(Component, Reflect, Clone, Debug, PartialEq, Eq, Default)]
#[reflect(Component, Default)]
pub struct SpriteNormalMap {
    /// Asset path or registered name of the normal atlas.
    pub atlas: String,
}

/// A 2D light occluder polygon in local space (spec 86 § 16.1, § 16.3).
#[derive(Component, Reflect, Clone, Debug, PartialEq)]
#[reflect(Component, Default)]
#[require(Transform)]
pub struct Occluder2d {
    /// Local-space vertices (at least 2 points).
    pub polygon: Vec<[f32; 2]>,
    /// Connect the last point back to the first.
    pub closed: bool,
    /// When true and `closed`, pixels inside the polygon are not shadowed by it.
    pub self_lit: bool,
    /// Sort-layer mask: bit `i` casts shadows for lights whose mask includes layer `i`.
    /// `u32::MAX` blocks every layer.
    pub layers: u32,
}

impl Default for Occluder2d {
    fn default() -> Self {
        Self {
            polygon: Vec::new(),
            closed: true,
            self_lit: true,
            layers: u32::MAX,
        }
    }
}

/// Point or spot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LightKind {
    /// Omnidirectional in XY.
    Point,
    /// Conical.
    Spot,
}

/// One light considered for the frame budget.
#[derive(Clone, Debug, PartialEq)]
pub struct LightCandidate {
    /// Owning entity.
    pub entity: Entity,
    /// Point or spot.
    pub kind: LightKind,
    /// World XY.
    pub position: [f32; 2],
    /// Linear RGB.
    pub color: [f32; 3],
    /// Brightness.
    pub intensity: f32,
    /// XY radius.
    pub radius: f32,
    /// Falloff exponent.
    pub falloff: f32,
    /// Height above the plane.
    pub height: f32,
    /// Whether this light requests hard shadows from occluders.
    pub shadows: bool,
    /// Sort-layer mask.
    pub layers: u32,
    /// Unit XY cone direction. Unused for a point light.
    pub direction: [f32; 2],
    /// Inner cone half-angle, radians.
    pub inner_angle: f32,
    /// Outer cone half-angle, radians.
    pub outer_angle: f32,
}

/// One light as the GPU reads it (64 bytes, one instance).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Pod, Zeroable)]
pub struct GpuLight {
    /// World XY.
    pub position: [f32; 2],
    /// XY radius.
    pub radius: f32,
    /// Height above the plane.
    pub height: f32,
    /// Linear RGB.
    pub color: [f32; 3],
    /// Brightness.
    pub intensity: f32,
    /// Unit XY cone direction.
    pub direction: [f32; 2],
    /// Inner cone half-angle.
    pub inner_angle: f32,
    /// Outer cone half-angle.
    pub outer_angle: f32,
    /// Falloff exponent.
    pub falloff: f32,
    /// Sort-layer mask.
    pub layers: u32,
    /// `0` point, `1` spot.
    pub kind: u32,
    /// Polar shadow row index plus 1 (`0` = unshadowed; `row + 1` samples row `row`).
    pub shadow_row: u32,
}

impl GpuLight {
    /// A point light. The cone fields are unused (`kind` is 0).
    #[must_use]
    pub fn point(
        position: [f32; 2],
        color: [f32; 3],
        intensity: f32,
        radius: f32,
        falloff: f32,
        height: f32,
        layers: u32,
    ) -> Self {
        Self {
            position,
            radius,
            height,
            color,
            intensity,
            direction: [1.0, 0.0],
            inner_angle: 0.0,
            outer_angle: 0.0,
            falloff,
            layers,
            kind: 0,
            shadow_row: 0,
        }
    }

    /// A spot light (`kind` is 1). `direction` is normalized when it has length.
    #[must_use]
    pub fn into_spot(mut self, direction: [f32; 2], inner_angle: f32, outer_angle: f32) -> Self {
        self.direction = unit2(direction).unwrap_or([1.0, 0.0]);
        self.inner_angle = inner_angle;
        self.outer_angle = outer_angle;
        self.kind = 1;
        self
    }

    /// Assigns polar shadow row `row` (0-based) to this light.
    #[must_use]
    pub fn with_shadow_row(mut self, row: u32) -> Self {
        self.shadow_row = row.saturating_add(1);
        self
    }

    /// The GPU record for a budget survivor.
    #[must_use]
    pub fn from_candidate(light: &LightCandidate) -> Self {
        let kind = match light.kind {
            LightKind::Point => 0,
            LightKind::Spot => 1,
        };
        Self {
            position: light.position,
            radius: light.radius,
            height: light.height,
            color: light.color,
            intensity: light.intensity,
            direction: unit2(light.direction).unwrap_or([1.0, 0.0]),
            inner_angle: light.inner_angle,
            outer_angle: light.outer_angle,
            falloff: light.falloff,
            layers: light.layers,
            kind,
            shadow_row: 0,
        }
    }
}

/// `color × intensity`, the value cleared into the accumulation target.
#[must_use]
pub fn ambient_rgb(light: &AmbientLight2d) -> [f32; 3] {
    [
        light.color[0] * light.intensity,
        light.color[1] * light.intensity,
        light.color[2] * light.intensity,
    ]
}

/// World XY from the propagated transform, else the local transform, else the origin.
#[must_use]
pub fn world_xy(global: Option<&GlobalTransform>, local: Option<&Transform>) -> [f32; 2] {
    if let Some(global) = global {
        let t = global.translation();
        return [t.x, t.y];
    }
    if let Some(local) = local {
        return [local.translation.x, local.translation.y];
    }
    [0.0, 0.0]
}

/// Unit XY along the entity's local +X (the spot cone). A zero axis becomes +X.
#[must_use]
pub fn spot_direction(global: Option<&GlobalTransform>, local: Option<&Transform>) -> [f32; 2] {
    let axis = if let Some(global) = global {
        let x = global.0.matrix3.x_axis;
        [x.x, x.y]
    } else if let Some(local) = local {
        let x = local.rotation * regia_core::math::Vec3::X;
        [x.x, x.y]
    } else {
        return [1.0, 0.0];
    };
    unit2(axis).unwrap_or([1.0, 0.0])
}

/// Visible-light cap: 32 on Android and iOS, 64 when `steam_deck` is set, otherwise 128.
#[must_use]
pub fn light_cap_for_target(os: &str, steam_deck: bool) -> usize {
    if os == "android" || os == "ios" {
        32
    } else if steam_deck {
        64
    } else {
        128
    }
}

/// [`light_cap_for_target`] for this process. `SteamDeck=1` selects the deck cap.
#[must_use]
pub fn runtime_light_cap() -> usize {
    let steam_deck = std::env::var_os("SteamDeck").is_some_and(|value| value == "1");
    light_cap_for_target(std::env::consts::OS, steam_deck)
}

/// Shadowed-light cap: 8 on Android and iOS, 16 when `steam_deck` is set, otherwise 32
/// (spec 86 § 16.5).
#[must_use]
pub fn shadowed_light_cap_for_target(os: &str, steam_deck: bool) -> usize {
    if os == "android" || os == "ios" {
        8
    } else if steam_deck {
        16
    } else {
        32
    }
}

/// [`shadowed_light_cap_for_target`] for this process. `SteamDeck=1` selects the deck cap.
#[must_use]
pub fn runtime_shadowed_light_cap() -> usize {
    let steam_deck = std::env::var_os("SteamDeck").is_some_and(|value| value == "1");
    shadowed_light_cap_for_target(std::env::consts::OS, steam_deck)
}

/// True when the device can record GPU timestamps.
#[must_use]
pub fn timestamps_enabled(device: &regia_render::RenderDevice) -> bool {
    device.device.features().contains(wgpu::Features::TIMESTAMP_QUERY)
}

/// Area of the disk inside `view` (ADR-15399, sampled as ADR-17643 says): exact when the view holds
/// the disk, else an 8×8 sample. A disk that reaches the view never counts as 0.
#[must_use]
pub fn visible_disk_area(position: [f32; 2], radius: f32, view: &Rect2) -> f32 {
    if !radius.is_finite() || radius <= 0.0 || !position[0].is_finite() || !position[1].is_finite() {
        return 0.0;
    }
    let disk = Rect2::new(
        position[0] - radius,
        position[1] - radius,
        radius * 2.0,
        radius * 2.0,
    );
    if !rects_overlap(&disk, view) {
        return 0.0;
    }
    if rect_contains_rect(view, &disk) {
        return std::f32::consts::PI * radius * radius;
    }
    let center = Vec2::from(position);
    let inside = |point: Vec2| {
        let offset = (point - center) / radius;
        offset.length_squared() <= 1.0
    };
    let view_max = view.min + view.size;
    if !inside(center.max(view.min).min(view_max)) {
        return 0.0;
    }
    // Over the part of the disk's square that is in view, so a light far larger than the view is
    // sampled where the view is.
    let min = disk.min.max(view.min);
    let cell = ((disk.min + disk.size).min(view_max) - min) / 8.0;
    let hit = (0..64)
        .filter(|i| {
            let at = Vec2::new((i % 8) as f32 + 0.5, (i / 8) as f32 + 0.5);
            inside(min + at * cell)
        })
        .count();
    // The closest point is in both, so a sliver between the samples still counts as one.
    hit.max(1) as f32 * cell.x * cell.y
}

/// Keeps up to `cap` lights by `intensity × visible area`, then by lower entity id.
///
/// The returned count is how many visible lights were dropped for the cap. Culled lights
/// (non-finite, non-positive intensity or radius, mask 0, or no area in view) are not counted.
#[must_use]
pub fn select_lights(lights: &[LightCandidate], view: &Rect2, cap: usize) -> (Vec<LightCandidate>, u32) {
    struct Ranked<'a> {
        light: &'a LightCandidate,
        score: f32,
        bits: u64,
    }
    let mut ranked = Vec::new();
    for light in lights {
        if !candidate_counts(light) {
            continue;
        }
        let area = visible_disk_area(light.position, light.radius, view);
        if area <= 0.0 || !area.is_finite() {
            continue;
        }
        let score = light.intensity * area;
        if !score.is_finite() {
            continue;
        }
        ranked.push(Ranked {
            light,
            score,
            bits: light.entity.to_bits(),
        });
    }
    ranked.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.bits.cmp(&b.bits)));
    let keep = cap.min(ranked.len());
    let dropped = u32::try_from(ranked.len() - keep).unwrap_or(u32::MAX);
    let kept = ranked
        .into_iter()
        .take(keep)
        .map(|ranked| ranked.light.clone())
        .collect();
    (kept, dropped)
}

/// RGB light at `pixel` for `normal` (tangent space, +Y up). Values above 1 are kept.
#[must_use]
pub fn shade_rgb(ambient: [f32; 3], lights: &[GpuLight], pixel: [f32; 2], normal: [f32; 3]) -> [f32; 3] {
    let mut rgb = if ambient.iter().all(|c| c.is_finite()) {
        ambient
    } else {
        [0.0, 0.0, 0.0]
    };
    for light in lights {
        let add = contribution(light, pixel, normal);
        rgb[0] += add[0];
        rgb[1] += add[1];
        rgb[2] += add[2];
    }
    rgb
}

/// Tiled flip bits on a tangent-space normal, as they turn the drawn tile: the diagonal mirrors the
/// image over its top-left to bottom-right axis, which with +Y up swaps X and Y and negates both, then
/// the mirrors negate.
#[must_use]
pub fn apply_normal_flip(mut normal: [f32; 3], flags: u32) -> [f32; 3] {
    if flags & FLAG_DIAGONAL != 0 {
        normal = [-normal[1], -normal[0], normal[2]];
    }
    if flags & FLAG_FLIP_X != 0 {
        normal[0] = -normal[0];
    }
    if flags & FLAG_FLIP_Y != 0 {
        normal[1] = -normal[1];
    }
    normal
}

/// Clears the once-per-name missing-normal set (tests).
pub fn reset_sprite_normal_missing_log() {
    missing_names()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
}

/// Logs `sprite_normal_missing` the first time `name` is reported.
pub fn note_sprite_normal_missing(name: &str) {
    let mut names = missing_names()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if names.insert(name.to_owned()) {
        tracing::warn!(target: "regia_2d", sprite = name, "sprite_normal_missing");
    }
}

/// How many distinct names have been reported since the log was reset.
#[must_use]
pub fn sprite_normal_missing_count() -> usize {
    missing_names()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .len()
}

fn missing_names() -> &'static Mutex<BTreeSet<String>> {
    static NAMES: std::sync::OnceLock<Mutex<BTreeSet<String>>> = std::sync::OnceLock::new();
    NAMES.get_or_init(|| Mutex::new(BTreeSet::new()))
}

fn candidate_counts(light: &LightCandidate) -> bool {
    light.layers != 0
        && light.intensity > 0.0
        && light.intensity.is_finite()
        && light.radius > 0.0
        && light.radius.is_finite()
        && light.position.iter().all(|v| v.is_finite())
        && light.height.is_finite()
        && light.color.iter().all(|v| v.is_finite())
        && light.falloff.is_finite()
}

fn rects_overlap(a: &Rect2, b: &Rect2) -> bool {
    a.min.x < b.min.x + b.size.x
        && b.min.x < a.min.x + a.size.x
        && a.min.y < b.min.y + b.size.y
        && b.min.y < a.min.y + a.size.y
}

fn rect_contains_rect(outer: &Rect2, inner: &Rect2) -> bool {
    inner.min.x >= outer.min.x
        && inner.min.y >= outer.min.y
        && inner.min.x + inner.size.x <= outer.min.x + outer.size.x
        && inner.min.y + inner.size.y <= outer.min.y + outer.size.y
}

fn unit2(v: [f32; 2]) -> Option<[f32; 2]> {
    let len = (v[0] * v[0] + v[1] * v[1]).sqrt();
    if len > 1.0e-6 && len.is_finite() {
        Some([v[0] / len, v[1] / len])
    } else {
        None
    }
}

fn unit3(v: [f32; 3]) -> Option<[f32; 3]> {
    let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    if len > 1.0e-6 && len.is_finite() {
        Some([v[0] / len, v[1] / len, v[2] / len])
    } else {
        None
    }
}

fn contribution(light: &GpuLight, pixel: [f32; 2], normal: [f32; 3]) -> [f32; 3] {
    if !light.radius.is_finite()
        || light.radius <= 0.0
        || !light.intensity.is_finite()
        || !light.position[0].is_finite()
        || !light.position[1].is_finite()
    {
        return [0.0; 3];
    }
    let dx = pixel[0] - light.position[0];
    let dy = pixel[1] - light.position[1];
    let dist = (dx * dx + dy * dy).sqrt();
    if !dist.is_finite() || dist > light.radius {
        return [0.0; 3];
    }
    let atten = attenuate(dist, light.radius, light.falloff);
    let cone = if light.kind == 0 {
        1.0
    } else {
        cone_factor(dx, dy, dist, light)
    };
    let n = unit3(normal).unwrap_or([0.0, 0.0, 1.0]);
    let lx = light.position[0] - pixel[0];
    let ly = light.position[1] - pixel[1];
    let lz = light.height;
    let llen = (lx * lx + ly * ly + lz * lz).sqrt();
    if !llen.is_finite() || llen <= 1.0e-8 {
        return [0.0; 3];
    }
    let ndotl = ((n[0] * lx + n[1] * ly + n[2] * lz) / llen).max(0.0);
    let scale = light.intensity * atten * cone * ndotl;
    if !scale.is_finite() {
        return [0.0; 3];
    }
    [
        light.color[0] * scale,
        light.color[1] * scale,
        light.color[2] * scale,
    ]
}

fn attenuate(dist: f32, radius: f32, falloff: f32) -> f32 {
    if !falloff.is_finite() {
        return 0.0;
    }
    if falloff == 0.0 {
        return 1.0;
    }
    let t = (dist / radius).clamp(0.0, 1.0);
    let base = 1.0 - t * t;
    if base <= 0.0 {
        return 0.0;
    }
    base.powf(2.0 * falloff)
}

fn cone_factor(dx: f32, dy: f32, dist: f32, light: &GpuLight) -> f32 {
    if dist <= 1.0e-4 {
        return 1.0;
    }
    let dir = unit2(light.direction).unwrap_or([1.0, 0.0]);
    let dot = ((dx / dist) * dir[0] + (dy / dist) * dir[1]).clamp(-1.0, 1.0);
    let angle = dot.acos();
    if !light.outer_angle.is_finite()
        || !light.inner_angle.is_finite()
        || light.outer_angle <= light.inner_angle
    {
        return if angle <= light.inner_angle { 1.0 } else { 0.0 };
    }
    1.0 - smooth_hermite(light.inner_angle, light.outer_angle, angle)
}

fn smooth_hermite(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}
