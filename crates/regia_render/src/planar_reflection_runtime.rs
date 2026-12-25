// SPDX-License-Identifier: MPL-2.0
//! Planar reflections in the app (ADR-14607): the per-reflector opt-in ([`PlanarReflector`]), the
//! frame's budget ([`PlanarReflectionBudget`] as a resource), the `Render` system that plans and
//! draws the views ([`render_planar_reflections`]) and what it did ([`PlanarReflectionStats`]).
//!
//! A reflector is an entity with a [`PlanarReflector`] and a `GlobalTransform`: its plane passes
//! through the entity's origin with the entity's local +Y as its normal, and its surface bounds
//! are the entity's local box of `half_extents`. Each frame the system plans the reflectors
//! against the primary window view ([`crate::plan_planar_reflections`]) and draws the ones that
//! get a view after the frame's texture views, each into its own reflection slot. Water bodies
//! opt in by carrying a [`PlanarReflector`] next to their water component; the scene format of
//! the water body is unchanged.

use std::collections::HashMap;

use regia_app::prelude::*;
use regia_core::glam::{Mat3, Mat4, Vec3};
use regia_scene::GlobalTransform;

use crate::planar_reflection::{
    PlanarReflectionBudget, PlanarReflectionDecision, PlanarReflectionRequest, PlanarReflectionSettings,
    PlanarReflectionSkip, ReflectionPlane, main_view_projection, plan_planar_reflections,
    planar_reflection_view_id,
};
use crate::runtime::{ExtractedFrame, RuntimeRenderer};
use crate::{RenderDevice, RenderSettings};

/// Frames a reflection slot keeps its texture after its reflector last drew (a reflector that
/// leaves the view and comes back within this many frames reuses its targets).
const SLOT_RELEASE_FRAMES: u64 = 120;

/// The main view size planned with when no window surface exists (headless hosts).
const HEADLESS_SIZE: [u32; 2] = [1920, 1080];

/// How a reflective surface gets its reflection.
#[derive(Debug, Clone, Copy, PartialEq, Default, Reflect)]
pub enum Reflection {
    /// Screen-space reflections only (the default for every surface).
    #[default]
    ScreenSpace,
    /// A planar reflection view when the budget allows it, screen-space reflections otherwise
    /// (beyond `max_distance`, out of view, or on a tier whose budget is off).
    Planar {
        /// The view's size as a fraction of the main view's (clamped to 1/16..=1).
        resolution_scale: f32,
        /// Camera distance (m) to the surface's bounds beyond which no view is drawn.
        max_distance: f32,
        /// Meters the clip plane sits in front of the surface (hides seams where geometry
        /// crosses the surface).
        clip_plane_bias: f32,
        /// Draws the reflection with fewer shadow cascades and a smaller shadow map.
        reduced_quality: bool,
        /// Extra blur of the reflection per unit of perceptual roughness (`0` is one tap).
        roughness_blur: f32,
    },
}

impl Reflection {
    /// The planar view's settings, `None` for [`Reflection::ScreenSpace`].
    #[must_use]
    pub const fn planar(&self) -> Option<PlanarReflectionSettings> {
        match *self {
            Self::ScreenSpace => None,
            Self::Planar {
                resolution_scale,
                max_distance,
                clip_plane_bias,
                reduced_quality,
                roughness_blur,
            } => Some(PlanarReflectionSettings {
                resolution_scale,
                max_distance,
                clip_plane_bias,
                reduced_quality,
                roughness_blur,
            }),
        }
    }
}

impl From<PlanarReflectionSettings> for Reflection {
    fn from(settings: PlanarReflectionSettings) -> Self {
        Self::Planar {
            resolution_scale: settings.resolution_scale,
            max_distance: settings.max_distance,
            clip_plane_bias: settings.clip_plane_bias,
            reduced_quality: settings.reduced_quality,
            roughness_blur: settings.roughness_blur,
        }
    }
}

/// Marks an entity as a flat reflector (a lake surface, a floor mirror). Pair it with
/// `regia_scene::Transform`/`GlobalTransform`: the plane passes through the entity's origin with
/// its local +Y as the normal (the side the reflection is seen from).
#[derive(Component, Reflect, Debug, Clone, Copy, PartialEq)]
#[reflect(Component, Default)]
pub struct PlanarReflector {
    /// How the surface is reflected.
    pub reflection: Reflection,
    /// Half size of the surface's bounds in the entity's local space (the plane's extent in X
    /// and Z, and a small thickness in Y for waves).
    pub half_extents: Vec3,
}

impl Default for PlanarReflector {
    fn default() -> Self {
        Self::planar(PlanarReflectionSettings::default(), Vec3::new(1.0, 0.05, 1.0))
    }
}

impl PlanarReflector {
    /// A planar reflector with `settings` over a surface of `half_extents`.
    #[must_use]
    pub fn planar(settings: PlanarReflectionSettings, half_extents: Vec3) -> Self {
        Self {
            reflection: settings.into(),
            half_extents,
        }
    }

    /// The reflector's request for an entity at `transform`, `None` for screen-space
    /// reflections or a degenerate transform.
    #[must_use]
    pub fn request(&self, id: u64, transform: &GlobalTransform) -> Option<PlanarReflectionRequest> {
        let settings = self.reflection.planar()?;
        let affine = transform.0;
        let linear = Mat3::from(affine.matrix3);
        // Normals transform by the inverse transpose (a non-uniform scale keeps them normal).
        let normal = linear.inverse().transpose() * Vec3::Y;
        let origin = transform.translation();
        let plane = ReflectionPlane::through(origin, normal)?;
        let half = self.half_extents.abs();
        let mut min = Vec3::splat(f32::INFINITY);
        let mut max = Vec3::splat(f32::NEG_INFINITY);
        for corner in 0..8_u32 {
            let local = Vec3::new(
                if corner & 1 == 0 { -half.x } else { half.x },
                if corner & 2 == 0 { -half.y } else { half.y },
                if corner & 4 == 0 { -half.z } else { half.z },
            );
            let world = affine.transform_point3(local);
            min = min.min(world);
            max = max.max(world);
        }
        (min.is_finite() && max.is_finite()).then_some(PlanarReflectionRequest {
            id,
            plane,
            bounds_min: min,
            bounds_max: max,
            settings,
        })
    }
}

/// Where the frame's planar reflection budget came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlanarBudgetSource {
    /// A [`PlanarReflectionBudget`] resource the host inserted.
    Resource,
    /// The active render preset ([`PlanarReflectionBudget::for_preset`]).
    #[default]
    Preset,
    /// A customized profile: the platform's default preset's budget.
    PlatformDefault,
}

/// What the mirror composite draws over a planar reflection (ADR-15274).
///
/// `Off` composites mirror pixels only. `Texture` writes the reflection colour on every
/// pixel that lies on a reflector, with no roughness test. `Corner` does that and also
/// blits the first reflection into the top-left quarter of the frame.
#[derive(Resource, Reflect, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[reflect(Resource, Default)]
pub enum PlanarReflectionDebug {
    /// Composite mirror pixels. The frame is unchanged where no mirror lies.
    #[default]
    Off,
    /// The reflection colour on every pixel of a reflector.
    Texture,
    /// [`Self::Texture`], plus the first reflection in the top-left quarter.
    Corner,
}

impl PlanarReflectionDebug {
    /// The code the composite uniform carries (`0` off, `1` texture, `2` corner).
    #[must_use]
    pub const fn as_code(self) -> u8 {
        match self {
            Self::Off => 0,
            Self::Texture => 1,
            Self::Corner => 2,
        }
    }

    /// `Off` for any code other than `1` or `2`.
    #[must_use]
    pub const fn from_code(code: u8) -> Self {
        match code {
            1 => Self::Texture,
            2 => Self::Corner,
            _ => Self::Off,
        }
    }

    /// Stable lower-case name (`off`, `texture`, `corner`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Texture => "texture",
            Self::Corner => "corner",
        }
    }
}

impl PlanarBudgetSource {
    /// Stable lower-case name (agent results).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Resource => "resource",
            Self::Preset => "preset",
            Self::PlatformDefault => "platform_default",
        }
    }
}

/// One reflector in [`PlanarReflectionStats`].
#[derive(Debug, Clone, PartialEq)]
pub struct PlanarReflectionRow {
    /// The reflector's entity (`Entity::to_bits`).
    pub entity: u64,
    /// Camera distance (m) to its bounds.
    pub distance: f32,
    /// The view's size when drawn.
    pub size: [u32; 2],
    /// Why it fell back to screen-space reflections, `None` when drawn.
    pub skip: Option<PlanarReflectionSkip>,
    /// The texture view holding its image ([`crate::FrameRenderer::texture_target_view`]),
    /// `None` when it has no slot.
    pub view_id: Option<u64>,
    /// World to clip of the mirrored camera when drawn (the projective lookup of the image).
    pub clip_from_world: Option<Mat4>,
    /// CPU and GPU time of its view, ms (0 when not drawn).
    pub cpu_ms: f32,
    /// See `cpu_ms`.
    pub gpu_ms: f32,
    /// The render error when the view was planned but failed.
    pub error: Option<String>,
}

/// Planar reflections of the newest `Render` schedule ([`render_planar_reflections`]).
#[derive(Debug, Clone, PartialEq)]
pub struct PlanarReflectionStats {
    /// The frame's budget.
    pub budget: PlanarReflectionBudget,
    /// Where the budget came from.
    pub budget_source: PlanarBudgetSource,
    /// Entities with a [`PlanarReflector`] asking for a planar view.
    pub reflectors: u32,
    /// Entities with a [`PlanarReflector`] set to [`Reflection::ScreenSpace`], or whose transform
    /// gives no plane or bounds (a zero or non-finite scale).
    pub screen_space: u32,
    /// Views drawn.
    pub drawn: u32,
    /// Texels drawn over every view.
    pub texels: u64,
    /// CPU time of every view, ms.
    pub cpu_ms: f32,
    /// GPU time of every view, ms.
    pub gpu_ms: f32,
    /// One row per planar reflector, in query order.
    pub rows: Vec<PlanarReflectionRow>,
    /// Publication count (1-based); 0 before the first.
    pub seq: u64,
}

impl Default for PlanarReflectionStats {
    fn default() -> Self {
        EMPTY_STATS
    }
}

const EMPTY_STATS: PlanarReflectionStats = PlanarReflectionStats {
    budget: PlanarReflectionBudget::OFF,
    budget_source: PlanarBudgetSource::Preset,
    reflectors: 0,
    screen_space: 0,
    drawn: 0,
    texels: 0,
    cpu_ms: 0.0,
    gpu_ms: 0.0,
    rows: Vec::new(),
    seq: 0,
};

static STATS: std::sync::Mutex<PlanarReflectionStats> = std::sync::Mutex::new(EMPTY_STATS);

fn publish(stats: PlanarReflectionStats) {
    let mut slot = STATS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let seq = slot.seq + 1;
    *slot = PlanarReflectionStats { seq, ..stats };
}

/// The newest frame's [`PlanarReflectionStats`] (empty with `seq` 0 before the first).
#[must_use]
pub fn planar_reflection_stats() -> PlanarReflectionStats {
    STATS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// The reflection slots: which reflector draws into which texture view.
#[derive(Default)]
pub struct PlanarReflectionSlots {
    frame: u64,
    /// Reflector entity → (slot, frame it last drew).
    slots: HashMap<Entity, (u32, u64)>,
    free: Vec<u32>,
    next: u32,
}

impl PlanarReflectionSlots {
    fn slot_for(&mut self, entity: Entity) -> u32 {
        let frame = self.frame;
        if let Some(entry) = self.slots.get_mut(&entity) {
            entry.1 = frame;
            return entry.0;
        }
        let slot = self.free.pop().unwrap_or_else(|| {
            let slot = self.next;
            self.next += 1;
            slot
        });
        self.slots.insert(entity, (slot, frame));
        slot
    }

    fn slot_of(&self, entity: Entity) -> Option<u32> {
        self.slots.get(&entity).map(|entry| entry.0)
    }

    /// Releases the slots whose reflector has not drawn for [`SLOT_RELEASE_FRAMES`].
    fn release_stale(&mut self, renderer: &mut crate::FrameRenderer) {
        let frame = self.frame;
        let stale: Vec<Entity> = self
            .slots
            .iter()
            .filter(|(_, (_, drawn))| frame.saturating_sub(*drawn) > SLOT_RELEASE_FRAMES)
            .map(|(entity, _)| *entity)
            .collect();
        for entity in stale {
            if let Some((slot, _)) = self.slots.remove(&entity) {
                renderer.drop_planar_reflection(slot);
                self.free.push(slot);
            }
        }
    }
}

/// The per-instance side tables a reflection view reads: render overrides, scalar overlays,
/// material shading models and compute skinning options.
type SideTables<'w> = (
    Option<Res<'w, crate::ExtractedRenderOverrides>>,
    Option<Res<'w, crate::ExtractedScalarOverlays>>,
    Option<Res<'w, crate::ExtractedMaterialShading>>,
    Option<Res<'w, crate::ExtractedSkinning>>,
);

/// The budget for this frame and where it came from.
fn frame_budget(
    resource: Option<&PlanarReflectionBudget>,
    settings: Option<&RenderSettings>,
) -> (PlanarReflectionBudget, PlanarBudgetSource) {
    if let Some(budget) = resource {
        return (*budget, PlanarBudgetSource::Resource);
    }
    let (preset, source) = match settings.and_then(RenderSettings::preset) {
        Some(preset) => (preset, PlanarBudgetSource::Preset),
        None => (
            crate::RenderProfilePreset::runtime_default(),
            PlanarBudgetSource::PlatformDefault,
        ),
    };
    let mut budget = PlanarReflectionBudget::for_preset(preset);
    // The profile field replaces the view cap of the preset row. Texels scale with the
    // views so one view still costs one view's share. The source stays preset or
    // platform_default; a resource is the only thing that replaces the whole budget.
    if let Some(settings) = settings {
        let views = settings.profile.max_planar_reflectors;
        if views != budget.max_views {
            let per_view = if budget.max_views > 0 {
                budget.max_texels / u64::from(budget.max_views)
            } else {
                1920 * 1080
            };
            budget.max_views = views;
            budget.max_texels = per_view.saturating_mul(u64::from(views));
        }
    }
    (budget, source)
}

/// The primary window view's size in pixels, as the window draw sizes it: the view's normalized
/// `viewport` rect on the window `surface`, on the headless view draw's target in a headless app
/// that runs one, or on [`HEADLESS_SIZE`] otherwise. `None` while a `windowed` app has no usable
/// surface (suspended, minimized, or lost before its re-creation): no window frame is drawn then,
/// so no reflection is either.
fn primary_view_size(
    viewport: [f32; 4],
    surface: Option<(u32, u32)>,
    windowed: bool,
    headless_draw: Option<(u32, u32)>,
) -> Option<[u32; 2]> {
    let (width, height) = match surface.filter(|(w, h)| *w > 0 && *h > 0) {
        Some(size) => size,
        None if windowed => return None,
        None => headless_draw.unwrap_or((HEADLESS_SIZE[0], HEADLESS_SIZE[1])),
    };
    let rect = crate::surface::pixel_viewport(viewport, width, height);
    Some([rect[2], rect[3]])
}

/// `Render`: plans the [`PlanarReflector`]s against the primary window view and draws the ones
/// that get a view into their reflection slots, after the frame's texture views
/// ([`crate::FrameRenderer::render_planar_reflection`]). Publishes [`PlanarReflectionStats`]
/// ([`planar_reflection_stats`]).
#[allow(clippy::too_many_arguments)]
#[tracing::instrument(skip_all)]
pub fn render_planar_reflections(
    device: Option<Res<RenderDevice>>,
    extracted: Option<Res<ExtractedFrame>>,
    runtime: Option<ResMut<RuntimeRenderer>>,
    settings: Option<Res<RenderSettings>>,
    budget: Option<Res<PlanarReflectionBudget>>,
    debug: Option<Res<PlanarReflectionDebug>>,
    surfaces: Option<Res<crate::surface::WindowSurfaces>>,
    headless_draw: Option<Res<crate::headless_draw::HeadlessViewDraw>>,
    game_warm: Option<Res<crate::GameFrameWarm>>,
    reflectors: Query<(Entity, &PlanarReflector, &GlobalTransform)>,
    mut slots: Local<PlanarReflectionSlots>,
    (overrides, scalar_overlays, shading, skinning): SideTables<'_>,
) {
    let _mem = regia_core::memory::enter_owner(&crate::heap_owners::FRAME);
    let (Some(device), Some(extracted), Some(mut runtime)) = (device, extracted, runtime) else {
        return;
    };
    if let Some(debug) = debug.as_deref() {
        runtime.0.set_planar_reflection_debug(debug.as_code());
    }
    if game_warm
        .as_deref()
        .is_some_and(crate::GameFrameWarm::holds_scene)
    {
        return;
    }
    // Only the reflections drawn below reach this frame's translucent layers (ADR-14835).
    runtime.0.clear_planar_reflections();
    slots.frame += 1;
    let (budget, budget_source) = frame_budget(budget.as_deref(), settings.as_deref());
    let mut stats = PlanarReflectionStats {
        budget,
        budget_source,
        ..PlanarReflectionStats::default()
    };
    let mut entities = Vec::new();
    let mut requests = Vec::new();
    for (entity, reflector, transform) in &reflectors {
        match reflector.request(entity.to_bits(), transform) {
            Some(request) => {
                entities.push(entity);
                requests.push(request);
            }
            None => stats.screen_space += 1,
        }
    }
    stats.reflectors = requests.len() as u32;
    // Without a reflector or a drawable frame the view list is not even built.
    let primary = if requests.is_empty() || !extracted.is_renderable() {
        None
    } else {
        extracted
            .window_view_refs()
            .first()
            .map(|(index, view)| (*index, view.camera, view.viewport))
    };
    let surfaces = surfaces.as_deref();
    let size = primary.and_then(|(_, _, viewport)| {
        primary_view_size(
            viewport,
            surfaces.and_then(crate::surface::WindowSurfaces::primary_size),
            surfaces.is_some_and(|surfaces| surfaces.created_total() > 0),
            headless_draw
                .as_deref()
                .and_then(crate::headless_draw::HeadlessViewDraw::size),
        )
    });
    let (Some((view_index, camera, _)), Some(size)) = (primary, size) else {
        slots.release_stale(&mut runtime.0);
        publish(stats);
        return;
    };
    let horizontal_plus = extracted.quality.horizontal_plus;
    let Some((view, projection)) = main_view_projection(
        Vec3::from_array(camera.eye),
        Vec3::from_array(camera.target),
        camera.fov_y,
        camera.near,
        camera.far,
        horizontal_plus,
        size,
    ) else {
        slots.release_stale(&mut runtime.0);
        publish(stats);
        return;
    };
    let decisions = plan_planar_reflections(
        Vec3::from_array(camera.eye),
        projection * view,
        size,
        &requests,
        budget,
    );
    if decisions.iter().any(PlanarReflectionDecision::drawn) {
        // The per-instance tables of this frame: with no texture view before it, the renderer
        // still holds the previous window frame's.
        crate::runtime::sync_view_tables(
            &mut runtime.0,
            &extracted,
            crate::runtime::ViewTables {
                overrides: overrides.as_deref(),
                scalar_overlays: scalar_overlays.as_deref(),
                shading: shading.as_deref(),
                skinning: skinning.as_deref(),
            },
        );
    }
    for ((decision, request), entity) in decisions.iter().zip(&requests).zip(&entities) {
        let mut row = PlanarReflectionRow {
            entity: entity.to_bits(),
            distance: decision.distance,
            size: decision.size,
            skip: decision.skip,
            view_id: slots.slot_of(*entity).map(planar_reflection_view_id),
            clip_from_world: None,
            cpu_ms: 0.0,
            gpu_ms: 0.0,
            error: None,
        };
        if decision.drawn() {
            let slot = slots.slot_for(*entity);
            row.view_id = Some(planar_reflection_view_id(slot));
            let scene = extracted.frame_scene(view_index, size[0], size[1]);
            match runtime
                .0
                .render_planar_reflection(&device, slot, scene, request.plane, &request.settings)
            {
                Ok(frame) => {
                    stats.drawn += 1;
                    stats.texels += u64::from(frame.size[0]) * u64::from(frame.size[1]);
                    stats.cpu_ms += frame.timing.cpu_ms;
                    stats.gpu_ms += frame.timing.gpu_ms;
                    row.size = frame.size;
                    row.clip_from_world = Some(frame.clip_from_world);
                    row.cpu_ms = frame.timing.cpu_ms;
                    row.gpu_ms = frame.timing.gpu_ms;
                }
                Err(err) => {
                    tracing::warn!(target: "regia_render", "planar reflection slot {slot} failed: {err}");
                    row.error = Some(err.to_string());
                }
            }
        }
        stats.rows.push(row);
    }
    slots.release_stale(&mut runtime.0);
    publish(stats);
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_core::glam::{Affine3A, Quat};

    fn settings() -> PlanarReflectionSettings {
        PlanarReflectionSettings {
            resolution_scale: 0.5,
            max_distance: 120.0,
            clip_plane_bias: 0.05,
            ..PlanarReflectionSettings::default()
        }
    }

    #[test]
    fn screen_space_reflectors_ask_for_no_view() {
        let reflector = PlanarReflector {
            reflection: Reflection::ScreenSpace,
            half_extents: Vec3::ONE,
        };
        assert!(reflector.request(1, &GlobalTransform::IDENTITY).is_none());
        assert_eq!(Reflection::from(settings()).planar(), Some(settings()));
    }

    #[test]
    fn request_takes_the_plane_and_bounds_from_the_transform() {
        let reflector = PlanarReflector::planar(settings(), Vec3::new(10.0, 0.5, 4.0));
        let transform = GlobalTransform(Affine3A::from_translation(Vec3::new(3.0, 2.0, -1.0)));
        let request = reflector.request(7, &transform).expect("a flat reflector");
        assert_eq!(request.id, 7);
        assert!((request.plane.normal - Vec3::Y).length() < 1.0e-6);
        assert!((request.plane.signed_distance(Vec3::new(0.0, 5.0, 0.0)) - 3.0).abs() < 1.0e-5);
        assert!((request.bounds_min - Vec3::new(-7.0, 1.5, -5.0)).length() < 1.0e-5);
        assert!((request.bounds_max - Vec3::new(13.0, 2.5, 3.0)).length() < 1.0e-5);

        // A mirror on a wall: local +Y turned to +Z.
        let wall = GlobalTransform(Affine3A::from_rotation_translation(
            Quat::from_rotation_x(std::f32::consts::FRAC_PI_2),
            Vec3::new(0.0, 0.0, -4.0),
        ));
        let request = reflector.request(8, &wall).expect("a wall mirror");
        assert!((request.plane.normal - Vec3::Z).length() < 1.0e-5);
        assert!((request.plane.signed_distance(Vec3::ZERO) - 4.0).abs() < 1.0e-5);
    }

    #[test]
    fn budget_resource_wins_over_the_preset() {
        let own = PlanarReflectionBudget {
            max_views: 3,
            max_texels: 100,
        };
        assert_eq!(
            frame_budget(Some(&own), None),
            (own, PlanarBudgetSource::Resource)
        );
        let deck = RenderSettings::from_profile(crate::RenderProfilePreset::Deck);
        assert_eq!(
            frame_budget(None, Some(&deck)),
            (PlanarReflectionBudget::OFF, PlanarBudgetSource::Preset)
        );
    }

    #[test]
    fn the_profile_field_replaces_the_view_cap() {
        let mut high = RenderSettings::from_profile(crate::RenderProfilePreset::DesktopHigh);
        high.profile.max_planar_reflectors = 0;
        let (budget, source) = frame_budget(None, Some(&high));
        assert_eq!(source, PlanarBudgetSource::Preset);
        assert_eq!(budget.max_views, 0);
        assert_eq!(budget.max_texels, 0);
        let mut mobile = RenderSettings::from_profile(crate::RenderProfilePreset::MobileHigh);
        mobile.profile.max_planar_reflectors = 2;
        let (budget, source) = frame_budget(None, Some(&mobile));
        assert_eq!(source, PlanarBudgetSource::Preset);
        assert_eq!(budget.max_views, 2);
        assert_eq!(budget.max_texels, 2 * 1920 * 1080);
    }

    #[test]
    fn view_size_follows_the_primary_views_viewport_and_target() {
        let full = [0.0, 0.0, 1.0, 1.0];
        let left_half = [0.0, 0.0, 0.5, 1.0];
        // Split screen: the window draws the view at its rect, not the whole surface.
        assert_eq!(
            primary_view_size(left_half, Some((1920, 1080)), true, None),
            Some([960, 1080])
        );
        assert_eq!(
            primary_view_size(full, Some((2560, 1440)), true, None),
            Some([2560, 1440])
        );
        // A headless app drawing its views offscreen draws them at the draw's size.
        assert_eq!(
            primary_view_size(full, None, false, Some((1280, 1024))),
            Some([1280, 1024])
        );
        assert_eq!(primary_view_size(full, None, false, None), Some(HEADLESS_SIZE));
        // A windowed app without its surface (suspended, minimized) draws no window frame.
        assert_eq!(primary_view_size(full, None, true, None), None);
        assert_eq!(primary_view_size(full, Some((0, 0)), true, None), None);
    }

    #[test]
    fn slots_are_reused_and_released() {
        let mut slots = PlanarReflectionSlots::default();
        let a = Entity::from_raw_u32(1).expect("a valid entity index");
        let b = Entity::from_raw_u32(2).expect("a valid entity index");
        slots.frame = 1;
        assert_eq!(slots.slot_for(a), 0);
        assert_eq!(slots.slot_for(b), 1);
        assert_eq!(slots.slot_for(a), 0);
        assert_eq!(slots.slot_of(b), Some(1));
    }
}
