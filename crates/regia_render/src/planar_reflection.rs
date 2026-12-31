// SPDX-License-Identifier: MPL-2.0
//! Planar reflection views: a reduced-resolution camera mirrored about a flat reflector (a lake,
//! a puddle, a floor mirror) that draws the opaque world and the sky into a texture the
//! reflector samples.
//!
//! The mirrored camera is the main camera composed with the reflection about the plane
//! (`R = I − 2nnᵀ`, translated by `2hn`). A reflection reverses handedness, which would turn
//! every triangle's winding and break back-face culling, so the view also flips its own x axis:
//! the view stays a proper rotation and the image is stored left-right mirrored. A consumer
//! looks the texture up projectively through [`PlanarReflectionCamera::clip_from_world`], which
//! accounts for the flip.
//!
//! Geometry on the far side of the plane (under the water, behind the mirror) must not reach the
//! reflection. The view's near plane is replaced by the reflector itself (an oblique near plane,
//! Lengyel 2005, see `docs/provenance.md`), so the rasterizer clips it with no shader change and
//! no clip-distance feature.
//!
//! [`plan_planar_reflections`] decides each frame which reflectors get a view: the reflector
//! must be in the main view, within its `max_distance`, with the camera on its front side, and
//! inside the frame's [`PlanarReflectionBudget`] (views and texels). A reflector without a view
//! falls back to screen-space reflections. [`crate::FrameRenderer::render_planar_reflection`]
//! draws one view.

// The `Resource` derive emits `bevy_ecs::` paths: the prelude re-exports the crate under that name.
use regia_app::prelude::{Resource, bevy_ecs};
use regia_core::glam::{Mat4, Vec3, Vec4};

/// Below this, a plane normal, a projection denominator or a clip `w` counts as zero.
const EPSILON: f32 = 1.0e-6;

/// First texture-view id of the planar reflection views: [`planar_reflection_view_id`] adds the
/// slot. The range sits apart from game texture-view asset ids and the stereo eyes.
pub const PLANAR_REFLECTION_VIEW_BASE: u64 = 0xFD01_0000_0000_0000;

/// The texture-view id of planar reflection slot `slot` ([`PLANAR_REFLECTION_VIEW_BASE`] +
/// `slot`): the id [`crate::FrameRenderer::read_texture_target`] and
/// [`crate::FrameRenderer::texture_target_view`] take.
#[must_use]
pub const fn planar_reflection_view_id(slot: u32) -> u64 {
    PLANAR_REFLECTION_VIEW_BASE | slot as u64
}

/// True when the texture view `view` (a [`crate::FramePassContext::texture_view`]) is a planar
/// reflection. A registered pass that draws a reflector skips itself there: the reflection holds
/// no reflectors, so it never recurses.
#[must_use]
pub const fn is_planar_reflection_view(view: Option<u64>) -> bool {
    match view {
        Some(id) => id & 0xFFFF_FFFF_0000_0000 == PLANAR_REFLECTION_VIEW_BASE,
        None => false,
    }
}

/// A flat reflector: the points `p` with `normal · p = offset`. The front side (the side the
/// reflection shows) is the one `normal` points to.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ReflectionPlane {
    /// Unit normal, pointing to the reflected side.
    pub normal: Vec3,
    /// `normal · p` of every point on the plane (the height of a horizontal plane).
    pub offset: f32,
}

impl ReflectionPlane {
    /// The horizontal plane `y = height`, reflecting what is above it (a water surface).
    #[must_use]
    pub const fn horizontal(height: f32) -> Self {
        Self {
            normal: Vec3::Y,
            offset: height,
        }
    }

    /// The plane through `point` facing `normal` (normalized here). `None` for a zero or
    /// non-finite normal or point.
    #[must_use]
    pub fn through(point: Vec3, normal: Vec3) -> Option<Self> {
        let normal = normal.try_normalize()?;
        let offset = normal.dot(point);
        offset.is_finite().then_some(Self { normal, offset })
    }

    /// Signed distance of `point` from the plane: positive on the front side.
    #[must_use]
    pub fn signed_distance(&self, point: Vec3) -> f32 {
        self.normal.dot(point) - self.offset
    }

    /// `point` mirrored about the plane.
    #[must_use]
    pub fn mirror_point(&self, point: Vec3) -> Vec3 {
        point - 2.0 * self.signed_distance(point) * self.normal
    }

    /// The world-space reflection about the plane: `p ↦ p − 2 (n·p − h) n`, a symmetric linear
    /// part `I − 2nnᵀ` plus the translation `2hn`. Its determinant is −1.
    #[must_use]
    pub fn mirror_matrix(&self) -> Mat4 {
        let n = self.normal;
        let t = 2.0 * self.offset * n;
        Mat4::from_cols(
            Vec4::new(1.0 - 2.0 * n.x * n.x, -2.0 * n.x * n.y, -2.0 * n.x * n.z, 0.0),
            Vec4::new(-2.0 * n.x * n.y, 1.0 - 2.0 * n.y * n.y, -2.0 * n.y * n.z, 0.0),
            Vec4::new(-2.0 * n.x * n.z, -2.0 * n.y * n.z, 1.0 - 2.0 * n.z * n.z, 0.0),
            Vec4::new(t.x, t.y, t.z, 1.0),
        )
    }

    /// The plane as `(n, −h)`: `dot(plane, (p, 1))` is the signed distance.
    #[must_use]
    pub fn as_vec4(&self) -> Vec4 {
        self.normal.extend(-self.offset)
    }
}

/// How one reflector's view is drawn. Every value is the game's to choose; the defaults are a
/// half-resolution view drawn within 150 m with a 2 cm clip bias.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlanarReflectionSettings {
    /// Texture size as a share of the main view's size, `1/16..=1`.
    pub resolution_scale: f32,
    /// The view is drawn only while the camera is within this distance (m) of the reflector's
    /// bounds; farther, the reflector falls back to screen-space reflections.
    pub max_distance: f32,
    /// Moves the clip plane this far (m) to the front side, so geometry that just touches the
    /// surface (a shore, a hull at the waterline, a displaced wave) does not leak a sliver of
    /// what lies under it into the reflection.
    pub clip_plane_bias: f32,
    /// Draws the reflection with one cascade, a shadow map no larger than 512, half the local
    /// shadow atlas, and no contact or extra directional shadows. The image is unchanged when
    /// the main view already draws no shadows.
    pub reduced_quality: bool,
    /// Extra blur of the reflection, in screen radii per unit of perceptual roughness. `0`
    /// keeps a single tap. A calm mirror stays sharp; a rougher surface softens.
    pub roughness_blur: f32,
}

impl Default for PlanarReflectionSettings {
    fn default() -> Self {
        Self {
            resolution_scale: 0.5,
            max_distance: 150.0,
            clip_plane_bias: 0.02,
            reduced_quality: false,
            roughness_blur: 0.0,
        }
    }
}

impl PlanarReflectionSettings {
    /// Smallest [`Self::resolution_scale`].
    pub const MIN_SCALE: f32 = 1.0 / 16.0;

    /// The settings with every value made usable: scale clamped to `MIN_SCALE..=1` (1 when not
    /// finite), distance at least 0 (0 when NaN, infinite means no limit), bias at least 0 (0
    /// when not finite), blur at least 0 (0 when not finite). `reduced_quality` is kept.
    #[must_use]
    pub fn sanitized(self) -> Self {
        let finite_or = |value: f32, fallback: f32| if value.is_finite() { value } else { fallback };
        let max_distance = if self.max_distance.is_nan() {
            0.0
        } else {
            self.max_distance.max(0.0)
        };
        Self {
            resolution_scale: finite_or(self.resolution_scale, 1.0).clamp(Self::MIN_SCALE, 1.0),
            max_distance,
            clip_plane_bias: finite_or(self.clip_plane_bias, 0.0).max(0.0),
            reduced_quality: self.reduced_quality,
            roughness_blur: finite_or(self.roughness_blur, 0.0).max(0.0),
        }
    }

    /// The view's texture size for a main view of `size` pixels: each side scaled and rounded,
    /// at least 1 and at most [`crate::TextureViewSettings::MAX_EDGE`].
    #[must_use]
    pub fn extent(&self, size: [u32; 2]) -> [u32; 2] {
        let scale = self.sanitized().resolution_scale;
        size.map(|side| {
            let scaled = (side as f32 * scale).round() as u32;
            scaled.clamp(1, crate::TextureViewSettings::MAX_EDGE)
        })
    }
}

/// The mirrored camera of a planar reflection.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlanarReflectionCamera {
    /// World to view: the main view composed with the mirror and an x flip (a proper rotation).
    pub view: Mat4,
    /// View to clip: the main projection with its near plane replaced by the reflector
    /// (standard depth, near 0, far 1).
    pub projection: Mat4,
}

impl PlanarReflectionCamera {
    /// World to clip (`projection * view`): project a world point through this to find its
    /// texel in the reflection texture (`uv = (x/w · 0.5 + 0.5, 0.5 − y/w · 0.5)`).
    #[must_use]
    pub fn clip_from_world(&self) -> Mat4 {
        self.projection * self.view
    }

    /// The mirrored eye's position in the world.
    #[must_use]
    pub fn eye(&self) -> Vec3 {
        self.view.inverse().w_axis.truncate()
    }

    /// The camera as the frame's eye override: it culls with its own oblique frustum, whose
    /// near plane is the reflector.
    #[must_use]
    pub fn eye_camera(&self) -> crate::EyeCamera {
        crate::EyeCamera {
            view: self.view,
            projection: self.projection,
            cull: self.clip_from_world(),
        }
    }
}

/// The mirrored camera of the main camera `view` / `projection` (standard depth, near 0, far 1)
/// about `plane`, clipped at the plane moved `clip_plane_bias` to its front side.
///
/// `None` when the main eye is not in front of the clip plane (a camera under the water sees no
/// reflection of the world above), or a matrix is not invertible.
#[must_use]
pub fn planar_reflection_camera(
    view: Mat4,
    projection: Mat4,
    plane: ReflectionPlane,
    clip_plane_bias: f32,
) -> Option<PlanarReflectionCamera> {
    let flip = Mat4::from_scale(Vec3::new(-1.0, 1.0, 1.0));
    let mirrored = flip * view * plane.mirror_matrix();
    if !mirrored.is_finite() || mirrored.determinant().abs() < EPSILON {
        return None;
    }
    let bias = if clip_plane_bias.is_finite() {
        clip_plane_bias.max(0.0)
    } else {
        0.0
    };
    // The main eye must be in front of the clip plane: a camera under the water (or inside the
    // bias) sees no reflection of the world above.
    let main_eye = view.inverse().w_axis.truncate();
    if !clears_clip_plane(plane.signed_distance(main_eye), bias) {
        return None;
    }
    let clip = ReflectionPlane {
        normal: plane.normal,
        offset: plane.offset + bias,
    };
    // A world plane P maps to camera space as M⁻ᵀ P: P · p = (M⁻ᵀ P) · (M p).
    let camera_plane = mirrored.inverse().transpose() * clip.as_vec4();
    // The camera sits at the camera-space origin, so `w` is the mirrored eye's signed distance
    // from the clip plane; the oblique projection needs it on the clipped side.
    if camera_plane.w.is_nan() || camera_plane.w >= -EPSILON {
        return None;
    }
    let projection = oblique_projection(projection, camera_plane)?;
    Some(PlanarReflectionCamera {
        view: mirrored,
        projection,
    })
}

/// `projection` (standard depth, near 0, far 1) with its near plane replaced by the camera-space
/// plane `plane` (`dot(plane, (p, 1)) ≥ 0` is kept; the camera must be on the clipped side).
///
/// Oblique near-plane clipping (Lengyel 2005): clip `z` becomes `a · dot(plane, p)`, so `z ≥ 0`
/// is exactly the kept side. The scale `a` puts the far plane (`w − z = 0`) through the frustum
/// corner `q` farthest along the plane's side, `q = M⁻¹ (sgn cx, sgn cy, 1, 1)`, which keeps the
/// far plane as far out as the new near plane allows: `a = (row₃ · q) / (plane · q)`.
///
/// `None` when the projection is not invertible or the plane is parallel to the corner ray.
#[must_use]
pub fn oblique_projection(projection: Mat4, plane: Vec4) -> Option<Mat4> {
    if projection.determinant().abs() < EPSILON * EPSILON {
        return None;
    }
    let corner_clip = Vec4::new(plane.x.signum(), plane.y.signum(), 1.0, 1.0);
    let corner = projection.inverse() * corner_clip;
    let denominator = plane.dot(corner);
    if !denominator.is_finite() || denominator.abs() < EPSILON {
        return None;
    }
    let scale = projection.row(3).dot(corner) / denominator;
    // Rows are columns of the transpose: replace row 2 (clip z) and transpose back.
    let mut rows = projection.transpose();
    rows.z_axis = plane * scale;
    let oblique = rows.transpose();
    oblique.is_finite().then_some(oblique)
}

/// The main view's world-to-view and view-to-clip matrices (standard depth) for a look-at camera
/// at `eye` facing `target` with the picture's up along `up` (+Y without roll) and vertical field of
/// view `fov_y` (radians), as the frame builds them: with `horizontal_plus` the field of view widened for aspect ratios past 16:9
/// ([`crate::output::horizontal_plus_fov_y`]). `None` for a degenerate camera.
#[must_use]
#[allow(clippy::too_many_arguments)] // The plain camera values of three different camera types.
pub fn main_view_projection(
    eye: Vec3,
    target: Vec3,
    up: Vec3,
    fov_y: f32,
    near: f32,
    far: f32,
    horizontal_plus: bool,
    size: [u32; 2],
) -> Option<(Mat4, Mat4)> {
    let aspect = size[0].max(1) as f32 / size[1].max(1) as f32;
    let fov_y = if horizontal_plus {
        crate::output::horizontal_plus_fov_y(fov_y, aspect)
    } else {
        fov_y
    };
    if !eye.is_finite() || !target.is_finite() || eye.distance_squared(target) <= 0.0 {
        return None;
    }
    let view = crate::view_math::look_at_view(eye, target, up);
    let projection = regia_core::glam::camera::rh::proj::directx::perspective(fov_y, aspect, near, far);
    (view.is_finite() && projection.is_finite()).then_some((view, projection))
}

/// One reflector asking for a view this frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlanarReflectionRequest {
    /// The caller's id for the reflector (an entity bits, a body index); returned in the
    /// decision.
    pub id: u64,
    /// The reflector's plane.
    pub plane: ReflectionPlane,
    /// World-space minimum corner of the reflector's surface bounds.
    pub bounds_min: Vec3,
    /// World-space maximum corner of the reflector's surface bounds.
    pub bounds_max: Vec3,
    /// How its view is drawn.
    pub settings: PlanarReflectionSettings,
}

/// The frame's planar reflection budget: how many views and texels it may draw. Reflectors
/// past the budget fall back to screen-space reflections. As a resource it replaces the render
/// preset's budget (`render_planar_reflections`).
#[derive(Resource, Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlanarReflectionBudget {
    /// Views per frame (0 turns planar reflections off).
    pub max_views: u32,
    /// Texels per frame over every view drawn (width × height summed).
    pub max_texels: u64,
}

impl PlanarReflectionBudget {
    /// No planar reflections: every reflector uses screen-space reflections.
    pub const OFF: Self = Self {
        max_views: 0,
        max_texels: 0,
    };

    /// The budget of a render preset. Mobile and the Steam Deck draw none (a second view of
    /// the opaque world costs more than their frame has); Desktop Low draws one quarter-size
    /// 1080p view's worth; High, Ultra and Cinematic draw two full 1080p views. The profile's
    /// `max_planar_reflectors` can lower or raise the view count; a `PlanarReflectionBudget`
    /// resource replaces the whole row.
    #[must_use]
    pub fn for_preset(preset: crate::RenderProfilePreset) -> Self {
        use crate::RenderProfilePreset as Preset;
        match preset {
            Preset::DesktopLow => Self {
                max_views: 1,
                max_texels: 960 * 540,
            },
            Preset::DesktopHigh => Self {
                max_views: 2,
                max_texels: 2 * 1920 * 1080,
            },
            Preset::DesktopUltra | Preset::Cinematic => Self {
                max_views: 2,
                max_texels: 2 * 1920 * 1080,
            },
            _ => Self::OFF,
        }
    }
}

/// Why a reflector got no planar reflection view this frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PlanarReflectionSkip {
    /// The budget is off (this tier draws none).
    Off,
    /// The reflector's bounds are outside the main view.
    OutOfView,
    /// The camera is farther than `max_distance` from the reflector.
    TooFar,
    /// The camera is not in front of the reflector (under the water).
    BehindPlane,
    /// Nearer reflectors used the frame's views or texels.
    Budget,
}

impl PlanarReflectionSkip {
    /// Stable lower-case name (agent results and logs).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::OutOfView => "out_of_view",
            Self::TooFar => "too_far",
            Self::BehindPlane => "behind_plane",
            Self::Budget => "budget",
        }
    }
}

/// What [`plan_planar_reflections`] decided for one reflector.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlanarReflectionDecision {
    /// The request's id.
    pub id: u64,
    /// Distance (m) from the camera to the reflector's bounds.
    pub distance: f32,
    /// The view's texture size when drawn.
    pub size: [u32; 2],
    /// `None`: draw the view. `Some`: the reason it falls back to screen-space reflections.
    pub skip: Option<PlanarReflectionSkip>,
}

impl PlanarReflectionDecision {
    /// True when the reflector gets a view this frame.
    #[must_use]
    pub const fn drawn(&self) -> bool {
        self.skip.is_none()
    }
}

/// Decides which reflectors get a planar reflection view this frame, for a main camera at `eye`
/// with world-to-clip `clip_from_world` (standard depth) and a view of `size` pixels.
///
/// Each request is checked for sight (its bounds against the view frustum), distance, and the
/// camera's side of the plane; the survivors are drawn nearest first while the budget's views
/// and texels last. Decisions come back in request order.
#[must_use]
pub fn plan_planar_reflections(
    eye: Vec3,
    clip_from_world: Mat4,
    size: [u32; 2],
    requests: &[PlanarReflectionRequest],
    budget: PlanarReflectionBudget,
) -> Vec<PlanarReflectionDecision> {
    let frustum = crate::Frustum::from_view_proj(&clip_from_world);
    let mut decisions: Vec<PlanarReflectionDecision> = requests
        .iter()
        .map(|request| {
            let settings = request.settings.sanitized();
            let closest = eye.clamp(request.bounds_min, request.bounds_max);
            let distance = eye.distance(closest);
            let skip = if budget.max_views == 0 {
                Some(PlanarReflectionSkip::Off)
            } else if !clears_clip_plane(request.plane.signed_distance(eye), settings.clip_plane_bias) {
                Some(PlanarReflectionSkip::BehindPlane)
            } else if distance.is_nan() || distance > settings.max_distance {
                Some(PlanarReflectionSkip::TooFar)
            } else if !aabb_in_frustum(&frustum, request.bounds_min, request.bounds_max) {
                Some(PlanarReflectionSkip::OutOfView)
            } else {
                None
            };
            PlanarReflectionDecision {
                id: request.id,
                distance,
                size: settings.extent(size),
                skip,
            }
        })
        .collect();
    let mut order: Vec<usize> = (0..decisions.len()).filter(|&i| decisions[i].drawn()).collect();
    order.sort_by(|&a, &b| decisions[a].distance.total_cmp(&decisions[b].distance));
    let mut views = 0_u32;
    let mut texels = 0_u64;
    for index in order {
        let decision = &mut decisions[index];
        let cost = u64::from(decision.size[0]) * u64::from(decision.size[1]);
        if views < budget.max_views && texels + cost <= budget.max_texels {
            views += 1;
            texels += cost;
        } else {
            decision.skip = Some(PlanarReflectionSkip::Budget);
        }
    }
    decisions
}

/// True when an eye `height` meters in front of a reflector is in front of its clip plane, moved
/// `bias` meters to the front side. The planner and [`planar_reflection_camera`] share it, so a
/// reflector the planner draws is never refused by the camera.
fn clears_clip_plane(height: f32, bias: f32) -> bool {
    height > bias + EPSILON
}

/// True unless one frustum plane has all eight corners of the box behind it.
fn aabb_in_frustum(frustum: &crate::Frustum, min: Vec3, max: Vec3) -> bool {
    frustum.planes().iter().all(|plane| {
        // The box corner farthest along the plane's inward normal.
        let corner = Vec3::new(
            if plane[0] >= 0.0 { max.x } else { min.x },
            if plane[1] >= 0.0 { max.y } else { min.y },
            if plane[2] >= 0.0 { max.z } else { min.z },
        );
        plane[0] * corner.x + plane[1] * corner.y + plane[2] * corner.z + plane[3] >= 0.0
    })
}

/// Off-screen reflection strategy for water surfaces on a given tier (ADR-15932).
///
/// Hardware ray-traced reflections (`rt_reflections`) trace opaque geometry before translucent
/// water passes draw, so water uses this tiered planar-reflection policy (with SSR blending on
/// tiers that run water SSR) to reflect off-screen objects on every tier, including Steam Deck
/// and Android.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WaterReflectionMode {
    /// No off-screen water reflection pass; water keeps screen-space reflections or sky fallback.
    Off,
    /// Culled, lower-detail planar reflection view budgeted for handheld, mobile and low tiers.
    BudgetedPlanar,
    /// Culled planar reflection view blended with screen-space reflections where SSR is valid.
    #[default]
    PlanarWithSsr,
}

impl WaterReflectionMode {
    /// Stable lower-case protocol name (`"off"`, `"budgeted_planar"`, `"planar_with_ssr"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::BudgetedPlanar => "budgeted_planar",
            Self::PlanarWithSsr => "planar_with_ssr",
        }
    }

    /// Parses a stable protocol name.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "off" => Some(Self::Off),
            "budgeted_planar" => Some(Self::BudgetedPlanar),
            "planar_with_ssr" => Some(Self::PlanarWithSsr),
            _ => None,
        }
    }

    /// True when this mode renders a mirrored planar reflection view.
    #[must_use]
    pub const fn uses_planar(self) -> bool {
        !matches!(self, Self::Off)
    }
}

/// Scene-detail and culling budget applied to a planar reflection view (ADR-15932).
///
/// Controls how aggressively the mirrored reflection pass reduces resolution, draw distance,
/// shadow passes, terrain shading and light counts so every tier stays within its frame budget.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlanarReflectionDetail {
    /// Hard upper bound (px) on either side of the reflection texture; aspect ratio is preserved
    /// when a larger viewport is clamped down to this edge.
    pub max_edge: u32,
    /// Far-plane clamp (m) applied to the mirrored camera so distant objects are frustum-culled
    /// out of the reflection view. `f32::INFINITY` keeps the main camera's far plane.
    pub max_draw_distance: f32,
    /// Maximum sun shadow cascades rendered for the reflection view (`0` skips sun shadows).
    pub sun_cascades: u32,
    /// Sun shadow cascade edge resolution (px) when `sun_cascades > 0`.
    pub shadow_resolution: u32,
    /// Whether point and spot lights cast shadows into the reflection view.
    pub local_shadows: bool,
    /// Whether FXAA runs in the reflection view's post stack (`false` for water surfaces whose
    /// wave normals already filter the lookup).
    pub fxaa: bool,
    /// Whether the reflection view runs a depth prepass (`false` avoids a second geometry pass when
    /// screen-space effects are disabled).
    pub depth_prepass: bool,
    /// Uses simplified two-layer vertex-normal terrain shading in the reflection view.
    pub simplified_terrain: bool,
    /// Upper cap on local lights uploaded for the reflection view.
    pub max_visible_lights: u32,
}

impl Default for PlanarReflectionDetail {
    fn default() -> Self {
        Self::for_preset(crate::RenderProfilePreset::DesktopHigh)
    }
}

impl PlanarReflectionDetail {
    /// Lower-detail culling profile tuned for `preset` (every preset, including mobile and Deck).
    #[must_use]
    pub const fn for_preset(preset: crate::RenderProfilePreset) -> Self {
        use crate::RenderProfilePreset as Preset;
        match preset {
            Preset::MobileLow => Self {
                max_edge: 192,
                max_draw_distance: 80.0,
                sun_cascades: 0,
                shadow_resolution: 0,
                local_shadows: false,
                fxaa: false,
                depth_prepass: false,
                simplified_terrain: true,
                max_visible_lights: 4,
            },
            Preset::MobileHigh => Self {
                max_edge: 320,
                max_draw_distance: 120.0,
                sun_cascades: 0,
                shadow_resolution: 0,
                local_shadows: false,
                fxaa: false,
                depth_prepass: false,
                simplified_terrain: true,
                max_visible_lights: 8,
            },
            Preset::Deck => Self {
                max_edge: 320,
                max_draw_distance: 140.0,
                sun_cascades: 0,
                shadow_resolution: 0,
                local_shadows: false,
                fxaa: false,
                depth_prepass: false,
                simplified_terrain: true,
                max_visible_lights: 8,
            },
            Preset::DesktopLow => Self {
                max_edge: 480,
                max_draw_distance: 180.0,
                sun_cascades: 0,
                shadow_resolution: 0,
                local_shadows: false,
                fxaa: false,
                depth_prepass: false,
                simplified_terrain: true,
                max_visible_lights: 12,
            },
            Preset::DesktopHigh => Self {
                max_edge: 960,
                max_draw_distance: 280.0,
                sun_cascades: 1,
                shadow_resolution: 512,
                local_shadows: false,
                fxaa: false,
                depth_prepass: false,
                simplified_terrain: false,
                max_visible_lights: 16,
            },
            Preset::DesktopUltra => Self {
                max_edge: 1280,
                max_draw_distance: 450.0,
                sun_cascades: 2,
                shadow_resolution: 1024,
                local_shadows: false,
                fxaa: false,
                depth_prepass: false,
                simplified_terrain: false,
                max_visible_lights: 32,
            },
            Preset::Cinematic => Self {
                max_edge: 1920,
                max_draw_distance: 600.0,
                sun_cascades: 2,
                shadow_resolution: 1024,
                local_shadows: true,
                fxaa: false,
                depth_prepass: false,
                simplified_terrain: false,
                max_visible_lights: 64,
            },
        }
    }

    /// Clamps every field into a valid, finite range.
    #[must_use]
    pub fn sanitized(self) -> Self {
        let max_draw_distance = if self.max_draw_distance.is_nan() {
            150.0
        } else if self.max_draw_distance.is_infinite() && self.max_draw_distance.is_sign_positive() {
            f32::INFINITY
        } else {
            self.max_draw_distance.max(1.0)
        };
        Self {
            max_edge: self.max_edge.clamp(16, crate::TextureViewSettings::MAX_EDGE),
            max_draw_distance,
            sun_cascades: self.sun_cascades.min(crate::forward::CASCADE_COUNT),
            shadow_resolution: if self.sun_cascades == 0 {
                0
            } else {
                self.shadow_resolution.clamp(64, 2048)
            },
            local_shadows: self.local_shadows,
            fxaa: self.fxaa,
            depth_prepass: self.depth_prepass,
            simplified_terrain: self.simplified_terrain,
            max_visible_lights: self.max_visible_lights.min(crate::MAX_UPLOADED_LIGHTS),
        }
    }

    /// Reflection texture size for a main view of `size` pixels: scales by
    /// `settings.resolution_scale`, then shrinks proportionally so neither side exceeds
    /// [`Self::max_edge`].
    #[must_use]
    pub fn extent(&self, settings: &PlanarReflectionSettings, size: [u32; 2]) -> [u32; 2] {
        let detail = self.sanitized();
        let raw = settings.extent(size);
        let longest = raw[0].max(raw[1]);
        if longest <= detail.max_edge {
            return raw;
        }
        let ratio = detail.max_edge as f32 / longest as f32;
        [
            ((raw[0] as f32 * ratio).round() as u32).clamp(1, detail.max_edge),
            ((raw[1] as f32 * ratio).round() as u32).clamp(1, detail.max_edge),
        ]
    }

    /// Strips expensive main-view features from `quality` for the reflection pass so the mirrored
    /// render stays lower-detail and strictly within tier budgets.
    pub fn apply_quality(&self, quality: &mut crate::FrameQuality) {
        let detail = self.sanitized();
        quality.sun_shadow_trace = crate::hwrt::RtShadowRequest::Off;
        quality.restir_gi = false;
        quality.many_light_sampling = false;
        quality.subsurface_scattering = false;
        quality.order_independent_transparency = false;
        quality.parallax_occlusion = false;
        quality.horizon_ao = false;
        quality.bent_normals = false;
        quality.stochastic_shadows = crate::StochasticShadows::OFF;
        quality.angular_sun_penumbra = false;
        quality.emissive_lights = 0;
        quality.max_visible_lights = quality.max_visible_lights.min(detail.max_visible_lights);
        if detail.simplified_terrain {
            quality.terrain_budget.far_layers_m = 1;
            quality.terrain_budget.vertex_normal_m = 1;
            quality.terrain_budget.virtual_texture = false;
        }
    }
}

/// Complete per-tier off-screen reflection policy for water surfaces (ADR-15932).
///
/// Unlike [`PlanarReflectionBudget::for_preset`] (which turns general-purpose `PlanarReflector`
/// views off on handheld and mobile presets), every tier has a budgeted water off-screen
/// reflection path here, with Steam Deck and Android running shadow-free, prepass-free,
/// simplified-terrain low-resolution planar reflections.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WaterReflectionPolicy {
    /// Preset this policy belongs to.
    pub preset: crate::RenderProfilePreset,
    /// Off-screen reflection strategy for water on this tier.
    pub mode: WaterReflectionMode,
    /// Maximum water reflection views and texels per frame.
    pub budget: PlanarReflectionBudget,
    /// Default planar reflection settings (resolution scale, distance limit, clip bias).
    pub settings: PlanarReflectionSettings,
    /// Lower-detail culling profile for the mirrored scene render.
    pub detail: PlanarReflectionDetail,
    /// Blend valid screen-space reflection hits over the planar reflection where SSR is available.
    pub ssr_blend: bool,
}

impl WaterReflectionPolicy {
    /// Water off-screen reflection policy for `preset`.
    #[must_use]
    pub const fn for_preset(preset: crate::RenderProfilePreset) -> Self {
        use crate::RenderProfilePreset as Preset;
        let detail = PlanarReflectionDetail::for_preset(preset);
        match preset {
            Preset::MobileLow => Self {
                preset,
                mode: WaterReflectionMode::BudgetedPlanar,
                budget: PlanarReflectionBudget {
                    max_views: 1,
                    max_texels: 192 * 108,
                },
                settings: PlanarReflectionSettings {
                    resolution_scale: 0.25,
                    max_distance: 80.0,
                    clip_plane_bias: 0.04,
                    reduced_quality: false,
                    roughness_blur: 0.0,
                },
                detail,
                ssr_blend: false,
            },
            Preset::MobileHigh => Self {
                preset,
                mode: WaterReflectionMode::BudgetedPlanar,
                budget: PlanarReflectionBudget {
                    max_views: 1,
                    max_texels: 320 * 180,
                },
                settings: PlanarReflectionSettings {
                    resolution_scale: 0.25,
                    max_distance: 120.0,
                    clip_plane_bias: 0.04,
                    reduced_quality: false,
                    roughness_blur: 0.0,
                },
                detail,
                ssr_blend: false,
            },
            Preset::Deck => Self {
                preset,
                mode: WaterReflectionMode::BudgetedPlanar,
                budget: PlanarReflectionBudget {
                    max_views: 1,
                    max_texels: 320 * 200,
                },
                settings: PlanarReflectionSettings {
                    resolution_scale: 0.25,
                    max_distance: 140.0,
                    clip_plane_bias: 0.04,
                    reduced_quality: false,
                    roughness_blur: 0.0,
                },
                detail,
                ssr_blend: false,
            },
            Preset::DesktopLow => Self {
                preset,
                mode: WaterReflectionMode::BudgetedPlanar,
                budget: PlanarReflectionBudget {
                    max_views: 1,
                    max_texels: 480 * 270,
                },
                settings: PlanarReflectionSettings {
                    resolution_scale: 0.25,
                    max_distance: 180.0,
                    clip_plane_bias: 0.03,
                    reduced_quality: false,
                    roughness_blur: 0.0,
                },
                detail,
                ssr_blend: false,
            },
            Preset::DesktopHigh => Self {
                preset,
                mode: WaterReflectionMode::PlanarWithSsr,
                budget: PlanarReflectionBudget {
                    max_views: 1,
                    max_texels: 960 * 540,
                },
                settings: PlanarReflectionSettings {
                    resolution_scale: 0.5,
                    max_distance: 250.0,
                    clip_plane_bias: 0.03,
                    reduced_quality: false,
                    roughness_blur: 0.0,
                },
                detail,
                ssr_blend: true,
            },
            Preset::DesktopUltra => Self {
                preset,
                mode: WaterReflectionMode::PlanarWithSsr,
                budget: PlanarReflectionBudget {
                    max_views: 1,
                    max_texels: 1280 * 720,
                },
                settings: PlanarReflectionSettings {
                    resolution_scale: 0.5,
                    max_distance: 400.0,
                    clip_plane_bias: 0.02,
                    reduced_quality: false,
                    roughness_blur: 0.0,
                },
                detail,
                ssr_blend: true,
            },
            Preset::Cinematic => Self {
                preset,
                mode: WaterReflectionMode::PlanarWithSsr,
                budget: PlanarReflectionBudget {
                    max_views: 1,
                    max_texels: 1920 * 1080,
                },
                settings: PlanarReflectionSettings {
                    resolution_scale: 0.5,
                    max_distance: 600.0,
                    clip_plane_bias: 0.02,
                    reduced_quality: false,
                    roughness_blur: 0.0,
                },
                detail,
                ssr_blend: true,
            },
        }
    }

    /// Policies for every render preset (all realtime tiers plus [`crate::RenderProfilePreset::Cinematic`]).
    #[must_use]
    pub const fn all_presets() -> [Self; 7] {
        use crate::RenderProfilePreset as Preset;
        [
            Self::for_preset(Preset::MobileLow),
            Self::for_preset(Preset::MobileHigh),
            Self::for_preset(Preset::DesktopLow),
            Self::for_preset(Preset::DesktopHigh),
            Self::for_preset(Preset::DesktopUltra),
            Self::for_preset(Preset::Deck),
            Self::for_preset(Preset::Cinematic),
        ]
    }

    /// Sanitizes settings and detail into valid ranges.
    #[must_use]
    pub fn sanitized(self) -> Self {
        Self {
            settings: self.settings.sanitized(),
            detail: self.detail.sanitized(),
            ..self
        }
    }

    /// Computes a reflection texture size that fits both `detail.max_edge` and `budget.max_texels`
    /// while preserving viewport aspect ratio (covers portrait mobile and square viewports).
    #[must_use]
    pub fn fit_extent(&self, settings: &PlanarReflectionSettings, size: [u32; 2]) -> [u32; 2] {
        let mut extent = self.detail.extent(settings, size);
        let texels = u64::from(extent[0]) * u64::from(extent[1]);
        if self.budget.max_texels > 0 && texels > self.budget.max_texels {
            let ratio = (self.budget.max_texels as f64 / texels as f64).sqrt();
            extent = [
                ((f64::from(extent[0]) * ratio).floor() as u32).max(1),
                ((f64::from(extent[1]) * ratio).floor() as u32).max(1),
            ];
        }
        extent
    }
}

/// Plans water off-screen planar reflections against `policy` (nearest visible water body first,
/// honoring `policy.mode`, `policy.detail.max_edge`, and `policy.budget`).
#[must_use]
pub fn plan_water_reflections(
    eye: Vec3,
    clip_from_world: Mat4,
    size: [u32; 2],
    requests: &[PlanarReflectionRequest],
    policy: &WaterReflectionPolicy,
) -> Vec<PlanarReflectionDecision> {
    let policy = policy.sanitized();
    let effective_budget = if policy.mode.uses_planar() {
        policy.budget
    } else {
        PlanarReflectionBudget::OFF
    };
    let frustum = crate::Frustum::from_view_proj(&clip_from_world);
    let mut decisions: Vec<PlanarReflectionDecision> = requests
        .iter()
        .map(|request| {
            let settings = request.settings.sanitized();
            let closest = eye.clamp(request.bounds_min, request.bounds_max);
            let distance = eye.distance(closest);
            let extent = policy.fit_extent(&settings, size);
            let skip = if effective_budget.max_views == 0 {
                Some(PlanarReflectionSkip::Off)
            } else if !clears_clip_plane(request.plane.signed_distance(eye), settings.clip_plane_bias) {
                Some(PlanarReflectionSkip::BehindPlane)
            } else if distance.is_nan() || distance > settings.max_distance {
                Some(PlanarReflectionSkip::TooFar)
            } else if !aabb_in_frustum(&frustum, request.bounds_min, request.bounds_max) {
                Some(PlanarReflectionSkip::OutOfView)
            } else {
                None
            };
            PlanarReflectionDecision {
                id: request.id,
                distance,
                size: extent,
                skip,
            }
        })
        .collect();
    let mut order: Vec<usize> = (0..decisions.len()).filter(|&i| decisions[i].drawn()).collect();
    order.sort_by(|&a, &b| decisions[a].distance.total_cmp(&decisions[b].distance));
    let mut views = 0_u32;
    let mut texels = 0_u64;
    for index in order {
        let decision = &mut decisions[index];
        let cost = u64::from(decision.size[0]) * u64::from(decision.size[1]);
        if views < effective_budget.max_views && texels + cost <= effective_budget.max_texels {
            views += 1;
            texels += cost;
        } else {
            decision.skip = Some(PlanarReflectionSkip::Budget);
        }
    }
    decisions
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_core::glam::camera::rh::proj::directx::perspective;

    fn look(eye: Vec3, target: Vec3) -> Mat4 {
        crate::view_math::look_at_view(eye, target, Vec3::Y)
    }

    fn ndc(clip_from_world: Mat4, point: Vec3) -> Vec4 {
        let clip = clip_from_world * point.extend(1.0);
        Vec4::new(clip.x / clip.w, clip.y / clip.w, clip.z / clip.w, clip.w)
    }

    #[test]
    fn mirror_matrix_reflects_points_and_fixes_the_plane() {
        let plane = ReflectionPlane::horizontal(2.0);
        let mirror = plane.mirror_matrix();
        let p = Vec3::new(1.0, 5.0, -3.0);
        assert!((mirror.transform_point3(p) - Vec3::new(1.0, -1.0, -3.0)).length() < 1e-5);
        assert!((plane.mirror_point(p) - Vec3::new(1.0, -1.0, -3.0)).length() < 1e-5);
        let on = Vec3::new(-4.0, 2.0, 7.0);
        assert!((mirror.transform_point3(on) - on).length() < 1e-5);
        assert!((mirror.determinant() + 1.0).abs() < 1e-5);
        // A tilted plane: mirroring twice is the identity.
        let tilted = ReflectionPlane::through(Vec3::new(0.0, 1.0, 0.0), Vec3::new(0.3, 1.0, -0.2))
            .expect("finite plane");
        let twice = tilted.mirror_matrix() * tilted.mirror_matrix();
        assert!(twice.abs_diff_eq(Mat4::IDENTITY, 1e-5));
        assert!(ReflectionPlane::through(Vec3::ZERO, Vec3::ZERO).is_none());
    }

    /// The mirrored view is a proper rotation (winding and back-face culling survive), its eye
    /// is the mirrored eye, and a point on the plane lands on the main view's pixel with x
    /// flipped: the screen-space lookup of a reflector.
    #[test]
    fn reflection_camera_mirrors_the_eye_and_flips_x() {
        let eye = Vec3::new(0.0, 5.0, 0.0);
        let view = look(eye, Vec3::new(0.0, 0.0, -10.0));
        let projection = perspective(0.8, 1.5, 0.1, 500.0);
        let plane = ReflectionPlane::horizontal(0.0);
        let camera = planar_reflection_camera(view, projection, plane, 0.0).expect("eye above plane");
        assert!((camera.view.determinant() - 1.0).abs() < 1e-4);
        assert!((camera.eye() - Vec3::new(0.0, -5.0, 0.0)).length() < 1e-4);
        let main = projection * view;
        for point in [Vec3::new(1.5, 0.0, -8.0), Vec3::new(-2.0, 0.0, -12.0)] {
            let a = ndc(main, point);
            let b = ndc(camera.clip_from_world(), point);
            assert!((a.x + b.x).abs() < 1e-4, "x flipped: {a} vs {b}");
            assert!((a.y - b.y).abs() < 1e-4, "y kept: {a} vs {b}");
        }
        // A point above the plane lands where its mirror image does in the main view, x flipped.
        let above = Vec3::new(1.0, 3.0, -20.0);
        let a = ndc(main, plane.mirror_point(above));
        let b = ndc(camera.clip_from_world(), above);
        assert!((a.x + b.x).abs() < 1e-4 && (a.y - b.y).abs() < 1e-4, "{a} vs {b}");
    }

    /// The oblique near plane is the reflector: depth 0 on the (biased) plane, inside 0..1 above
    /// it within the frustum, negative (clipped) below it.
    #[test]
    fn oblique_near_plane_clips_at_the_reflector() {
        let view = look(Vec3::new(0.0, 4.0, 0.0), Vec3::new(0.0, 0.0, -8.0));
        let projection = perspective(0.9, 1.0, 0.1, 300.0);
        let plane = ReflectionPlane::horizontal(0.0);
        let bias = 0.05;
        let camera = planar_reflection_camera(view, projection, plane, bias).expect("eye above plane");
        let clip_from_world = camera.clip_from_world();
        let on_plane = ndc(clip_from_world, Vec3::new(0.3, bias, -10.0));
        assert!(on_plane.z.abs() < 1e-3, "on the clip plane: {on_plane}");
        let above = ndc(clip_from_world, Vec3::new(0.0, 2.0, -12.0));
        assert!(above.w > 0.0 && above.z > 0.0 && above.z < 1.0, "kept: {above}");
        let below = ndc(clip_from_world, Vec3::new(0.0, -1.0, -6.0));
        assert!(below.z < 0.0, "clipped: {below}");
        // Between the plane and its bias: clipped too.
        let sliver = ndc(clip_from_world, Vec3::new(0.0, 0.5 * bias, -10.0));
        assert!(sliver.z < 0.0, "inside the bias: {sliver}");
        // The x and y rows are the main projection's: the field of view is unchanged.
        assert_eq!(camera.projection.row(0), projection.row(0));
        assert_eq!(camera.projection.row(1), projection.row(1));
        assert_eq!(camera.projection.row(3), projection.row(3));
    }

    /// The far plane of the oblique frustum still contains the corner Lengyel's method puts it
    /// through, so a point far along the view is still inside the depth range.
    #[test]
    fn oblique_far_plane_passes_through_the_corner() {
        let projection = perspective(1.0, 1.6, 0.1, 100.0);
        // A camera-space plane facing up-forward, with the camera (origin) on its clipped side.
        let plane = Vec4::new(0.0, 0.8, -0.6, -2.0);
        let oblique = oblique_projection(projection, plane).expect("oblique");
        let corner = projection.inverse() * Vec4::new(1.0, 1.0, 1.0, 1.0);
        let clip = oblique * corner;
        assert!(
            (clip.z / clip.w - 1.0).abs() < 1e-3,
            "corner on the far plane: {clip}"
        );
        assert!(oblique_projection(Mat4::ZERO, plane).is_none());
    }

    #[test]
    fn camera_under_the_plane_gets_no_reflection() {
        let projection = perspective(0.9, 1.0, 0.1, 300.0);
        let plane = ReflectionPlane::horizontal(0.0);
        let under = look(Vec3::new(0.0, -2.0, 0.0), Vec3::new(0.0, -3.0, -8.0));
        assert!(planar_reflection_camera(under, projection, plane, 0.0).is_none());
        // Above the plane but inside the bias: also none.
        let skimming = look(Vec3::new(0.0, 0.01, 0.0), Vec3::new(0.0, 0.0, -8.0));
        assert!(planar_reflection_camera(skimming, projection, plane, 0.05).is_none());
    }

    #[test]
    fn view_ids_are_their_own_range() {
        assert!(is_planar_reflection_view(Some(planar_reflection_view_id(0))));
        assert!(is_planar_reflection_view(Some(planar_reflection_view_id(7))));
        assert!(!is_planar_reflection_view(None));
        assert!(!is_planar_reflection_view(Some(0x5C)));
        assert!(!is_planar_reflection_view(Some(crate::STEREO_EYE_VIEWS[0])));
    }

    #[test]
    fn settings_extent_scales_and_clamps() {
        let settings = PlanarReflectionSettings {
            resolution_scale: 0.5,
            ..PlanarReflectionSettings::default()
        };
        assert_eq!(settings.extent([1920, 1080]), [960, 540]);
        let tiny = PlanarReflectionSettings {
            resolution_scale: 0.0,
            ..settings
        };
        assert_eq!(tiny.extent([1920, 1080]), [120, 68]);
        let broken = PlanarReflectionSettings {
            resolution_scale: f32::NAN,
            max_distance: f32::NAN,
            clip_plane_bias: -1.0,
            reduced_quality: true,
            roughness_blur: f32::NAN,
        }
        .sanitized();
        assert_eq!(broken.resolution_scale, 1.0);
        assert_eq!(broken.max_distance, 0.0);
        assert_eq!(broken.clip_plane_bias, 0.0);
        assert!(broken.reduced_quality);
        assert_eq!(broken.roughness_blur, 0.0);
        let negative = PlanarReflectionSettings {
            roughness_blur: -2.0,
            ..PlanarReflectionSettings::default()
        }
        .sanitized();
        assert_eq!(negative.roughness_blur, 0.0);
    }

    fn request(id: u64, center: Vec3, half: f32, max_distance: f32) -> PlanarReflectionRequest {
        PlanarReflectionRequest {
            id,
            plane: ReflectionPlane::horizontal(center.y),
            bounds_min: center - Vec3::new(half, 0.0, half),
            bounds_max: center + Vec3::new(half, 0.0, half),
            settings: PlanarReflectionSettings {
                max_distance,
                ..PlanarReflectionSettings::default()
            },
        }
    }

    #[test]
    fn plan_skips_out_of_view_far_behind_and_over_budget() {
        let eye = Vec3::new(0.0, 5.0, 0.0);
        let clip_from_world =
            perspective(0.9, 16.0 / 9.0, 0.1, 1000.0) * look(eye, Vec3::new(0.0, 0.0, -20.0));
        let requests = [
            request(1, Vec3::new(0.0, 0.0, -20.0), 10.0, 120.0), // in view, near
            request(2, Vec3::new(0.0, 0.0, 60.0), 5.0, 500.0),   // behind the camera
            request(3, Vec3::new(0.0, 0.0, -400.0), 10.0, 120.0), // beyond max distance
            request(4, Vec3::new(0.0, 8.0, -30.0), 10.0, 120.0), // camera under its plane
            request(5, Vec3::new(5.0, 0.0, -60.0), 10.0, 120.0), // in view, farther
        ];
        let budget = PlanarReflectionBudget {
            max_views: 1,
            max_texels: u64::MAX,
        };
        let plan = plan_planar_reflections(eye, clip_from_world, [1920, 1080], &requests, budget);
        let skips: Vec<_> = plan.iter().map(|d| (d.id, d.skip)).collect();
        assert_eq!(
            skips,
            vec![
                (1, None),
                (2, Some(PlanarReflectionSkip::OutOfView)),
                (3, Some(PlanarReflectionSkip::TooFar)),
                (4, Some(PlanarReflectionSkip::BehindPlane)),
                (5, Some(PlanarReflectionSkip::Budget)),
            ]
        );
        assert_eq!(plan[0].size, [960, 540]);
        // Two views but texels for one: the nearer one wins.
        let texel_bound = PlanarReflectionBudget {
            max_views: 2,
            max_texels: 960 * 540,
        };
        let plan = plan_planar_reflections(eye, clip_from_world, [1920, 1080], &requests, texel_bound);
        assert!(plan[0].drawn() && !plan[4].drawn());
        // Off: every reflector falls back.
        let plan = plan_planar_reflections(
            eye,
            clip_from_world,
            [1920, 1080],
            &requests,
            PlanarReflectionBudget::OFF,
        );
        assert!(plan.iter().all(|d| d.skip == Some(PlanarReflectionSkip::Off)));
    }

    #[test]
    fn planner_and_camera_agree_at_the_clip_plane() {
        // A reflector the planner draws must get a camera: otherwise the view fails every frame.
        let projection = perspective(0.9, 16.0 / 9.0, 0.1, 1000.0);
        let target = Vec3::new(0.0, 0.0, -20.0);
        let requests = [request(1, target, 10.0, 120.0)];
        let budget = PlanarReflectionBudget {
            max_views: 1,
            max_texels: u64::MAX,
        };
        let bias = requests[0].settings.clip_plane_bias;
        for (height, expect_drawn) in [(bias + EPSILON * 0.5, false), (bias + 1.0e-4, true)] {
            let eye = Vec3::new(0.0, height, 0.0);
            let view = look(eye, target);
            let plan = plan_planar_reflections(eye, projection * view, [1920, 1080], &requests, budget);
            let camera = planar_reflection_camera(view, projection, requests[0].plane, bias);
            assert_eq!(plan[0].drawn(), expect_drawn, "planner at height {height}");
            assert_eq!(camera.is_some(), expect_drawn, "camera at height {height}");
        }
    }

    #[test]
    fn deck_and_mobile_presets_draw_none() {
        use crate::RenderProfilePreset as Preset;
        assert_eq!(
            PlanarReflectionBudget::for_preset(Preset::Deck),
            PlanarReflectionBudget::OFF
        );
        assert_eq!(
            PlanarReflectionBudget::for_preset(Preset::MobileHigh),
            PlanarReflectionBudget::OFF
        );
        assert!(PlanarReflectionBudget::for_preset(Preset::DesktopHigh).max_views > 0);
        assert_eq!(
            PlanarReflectionBudget::for_preset(Preset::DesktopUltra).max_views,
            2
        );
        assert_eq!(
            PlanarReflectionBudget::for_preset(Preset::Cinematic).max_texels,
            2 * 1920 * 1080
        );
        assert_eq!(
            crate::RenderProfile::from_preset(Preset::MobileLow).max_planar_reflectors,
            0
        );
        assert_eq!(
            crate::RenderProfile::from_preset(Preset::MobileHigh).max_planar_reflectors,
            0
        );
        assert_eq!(
            crate::RenderProfile::from_preset(Preset::Deck).max_planar_reflectors,
            0
        );
        assert_eq!(
            crate::RenderProfile::from_preset(Preset::DesktopLow).max_planar_reflectors,
            1
        );
        assert_eq!(
            crate::RenderProfile::from_preset(Preset::DesktopHigh).max_planar_reflectors,
            2
        );
        assert_eq!(
            crate::RenderProfile::from_preset(Preset::DesktopUltra).max_planar_reflectors,
            2
        );
        assert_eq!(crate::cinematic::cinematic_profile().max_planar_reflectors, 2);
    }

    #[test]
    fn water_reflection_policy_covers_every_preset_including_deck_and_mobile() {
        use crate::RenderProfilePreset as Preset;
        for policy in WaterReflectionPolicy::all_presets() {
            assert!(
                policy.mode.uses_planar(),
                "{:?} must enable an off-screen water reflection path",
                policy.preset
            );
            assert!(policy.budget.max_views >= 1);
            assert!(policy.budget.max_texels > 0);
            assert!(policy.detail.max_edge >= 192);
            // Portrait phone, landscape desktop, Deck and square viewports all fit the budget.
            for viewport in [[1080, 2400], [1280, 800], [1920, 1080], [1024, 1024]] {
                let extent = policy.fit_extent(&policy.settings, viewport);
                assert!(extent[0] >= 1 && extent[1] >= 1);
                assert!(extent[0] <= policy.detail.max_edge && extent[1] <= policy.detail.max_edge);
                assert!(
                    u64::from(extent[0]) * u64::from(extent[1]) <= policy.budget.max_texels,
                    "{:?} viewport {viewport:?} -> {extent:?} > {}",
                    policy.preset,
                    policy.budget.max_texels
                );
            }
        }
        // Budgeted mobile, Deck and DesktopLow tiers run zero shadow passes and simplified terrain.
        for budgeted in [
            Preset::MobileLow,
            Preset::MobileHigh,
            Preset::Deck,
            Preset::DesktopLow,
        ] {
            let p = WaterReflectionPolicy::for_preset(budgeted);
            assert_eq!(p.mode, WaterReflectionMode::BudgetedPlanar);
            assert_eq!(p.detail.sun_cascades, 0);
            assert!(!p.detail.local_shadows);
            assert!(!p.detail.depth_prepass);
            assert!(p.detail.simplified_terrain);
            assert!(!p.ssr_blend);
        }
        // High, Ultra and Cinematic blend planar reflections with SSR.
        for ssr_tier in [Preset::DesktopHigh, Preset::DesktopUltra, Preset::Cinematic] {
            let p = WaterReflectionPolicy::for_preset(ssr_tier);
            assert_eq!(p.mode, WaterReflectionMode::PlanarWithSsr);
            assert!(p.ssr_blend);
        }
    }

    #[test]
    fn water_reflection_mode_round_trips_names() {
        for mode in [
            WaterReflectionMode::Off,
            WaterReflectionMode::BudgetedPlanar,
            WaterReflectionMode::PlanarWithSsr,
        ] {
            assert_eq!(WaterReflectionMode::from_name(mode.as_str()), Some(mode));
        }
        assert_eq!(WaterReflectionMode::from_name("unknown"), None);
    }

    #[test]
    fn plan_water_reflections_respects_mode_and_fits_portrait_mobile() {
        let eye = Vec3::new(0.0, 5.0, 0.0);
        let clip_from_world =
            perspective(0.9, 1080.0 / 2400.0, 0.1, 1000.0) * look(eye, Vec3::new(0.0, 0.0, -20.0));
        let reqs = [
            request(1, Vec3::new(0.0, 0.0, -15.0), 8.0, 120.0),
            request(2, Vec3::new(0.0, 0.0, -40.0), 8.0, 120.0),
        ];
        let mobile = WaterReflectionPolicy::for_preset(crate::RenderProfilePreset::MobileLow);
        let plan = plan_water_reflections(eye, clip_from_world, [1080, 2400], &reqs, &mobile);
        assert!(plan[0].drawn());
        assert_eq!(plan[1].skip, Some(PlanarReflectionSkip::Budget));
        assert!(u64::from(plan[0].size[0]) * u64::from(plan[0].size[1]) <= mobile.budget.max_texels);

        let off = WaterReflectionPolicy {
            mode: WaterReflectionMode::Off,
            ..mobile
        };
        let off_plan = plan_water_reflections(eye, clip_from_world, [1080, 2400], &reqs, &off);
        assert!(off_plan.iter().all(|d| d.skip == Some(PlanarReflectionSkip::Off)));
    }
}
