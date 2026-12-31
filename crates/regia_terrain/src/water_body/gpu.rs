// SPDX-License-Identifier: MPL-2.0
//! The GPU side of the water bodies: [`WaterRenderer`] owns the mesh, the uniforms, the ripple map
//! and the pipelines, and hands the frame renderer a [`TranslucentLayer`] that draws them.
//!
//! The frame renderer calls the layer once per rendered frame: `bind_decal_targets` gives the
//! scene-colour copy (HDR frames), `simulate` gives the scene depth and the camera (the uniforms
//! are written then), `wants_scene_after_decals` asks for a fresh copy only when this frame
//! composites, and `draw_hdr` (or `draw` on a display pass) records one indexed draw, plus one
//! for the ring grid when a plane carries a swell (ADR-1620).
//!
//! # Swell
//!
//! `simulate` also sizes the ring grid for the view ([`RingGrid::for_view`]; rebuilt only when
//! the grid or the swell bodies change), snaps its center to the camera on a step of two finest
//! cells, and writes the swell uniform: per body the first wave and wave count in a shared table
//! of [`MAX_SWELL_TABLE`] waves (each body capped by the tier's [`WaterTier::swell_waves`]),
//! its rest rectangle and level, and per wave `(k_x, k_z, A, H)` and the phase at the grid's
//! center, reduced in `f64` ([`Swell::instant`]).
//!
//! # Shore (spec 87, ADR-1828)
//!
//! On High and Ultra, plane, outline and mesh shore fields ([`ShoreField`], at most
//! [`MAX_SHORE_FIELDS`] per frame) are bound as one `Rgba32Float` texture array (depth, distance,
//! travel time, crest direction) read with `textureLoad` and blended in the shader exactly as
//! [`ShoreField::sample`] and [`ShoreField::travel`] do, so the drawn swell is shoaled by the same
//! depth the CPU queries use ([`ring_vertex_on`]); the fragment adds breaker and shore foam. With
//! [`super::WaterSettings::shore_refraction`] on, the swell's phase and direction also blend toward the
//! travel-time field near the shore (ADR-16308 § 4). Low binds no field (memory and fetches; the
//! swell is unshoaled).
//!
//! # Ocean (ADR-1969)
//!
//! A plane with an [`super::FftOcean`] is on the ring grid like a swell plane, with its own swell
//! or the ocean's stand-in; on High and Ultra it also rides the frame's ocean maps (binding 11),
//! which the compute pass in `ocean_gpu.rs` fills before the water draws. The pass is a frame
//! extension at the `after_opaque` slot ([`WaterRenderer::ocean_pass`]); `simulate` records it
//! when the slot did not run (a display-only frame, a host that did not register it).

use std::sync::{Arc, Mutex};

use bytemuck::{Pod, Zeroable};
use regia_render::{
    FramePass, FramePassContext, GraphSlot, LayerCamera, LayerFog, LayerLightShadows, LayerPlanarReflection,
    LayerWaterSurface, MAX_EXTRA_DIRECTIONAL, RenderDevice, RenderError, TranslucentLayer,
};
use serde::Serialize;

use super::caustics::{self, WaterCaustics};
use super::caustics_gpu::{CausticStats, CausticsGpu, ShaftFrame, WaterSunShadow};
use super::clock::WaterClock;
use super::contact_ripples::{
    CONTACT_HALF_M, CONTACT_MAP_SIZE, ContactRippleField, ContactStamp, raster_stamps, slope_texel_f16,
};
use super::cull::{CullBody, frustum_planes, visible_ranges_through_into};
use super::mesh::{
    RingChunk, WaterMesh, WaterVertex, build_mesh_with_plane_cell, build_ring_grid_chunks, build_ring_mesh,
};
use super::normal_map::{RIPPLE_MAP_SIZE, ripple_levels};
use super::ocean::{FftOcean, OceanFrame};
use super::ocean_gpu::{OCEAN_PASS_NAME, OceanCost, OceanGpu, OceanGridError, OceanMaps};
use super::shore::{SHORE_DEEP, ShoreField, WaveBed};
use super::swell::{MAX_RINGS, MAX_SWELL_TABLE, RingGrid, Swell};
use super::{MAX_BODIES, MAX_OBSTACLES, WaterBody, WaterObstacle, WaterShape, WaterTier};
use crate::shallow_water::{
    Neighbor, ShallowDraw, ShallowDrawFeed, ShallowDrawStats, ShallowMaps, ShallowTarget, ShallowView,
    WaterGroups, WaterLayouts,
};

/// Most shore fields one frame binds (spec 87 § 9); further fields are counted as dropped.
pub const MAX_SHORE_FIELDS: usize = 4;

/// `vec4`s of the shore uniform (binding 10): two per field, then the body slots' field map.
const SHORE_VEC4S: usize = 2 * MAX_SHORE_FIELDS + MAX_BODIES / 4 + 1;
const SHORE_BUFFER_ROWS: usize = SHORE_VEC4S + 2 * super::wake::MAX_WAKE_PATCHES;

/// The water shader (`water_body.wgsl`).
pub const SHADER: &str = include_str!("water_body.wgsl");

/// Longest side (pixels) of the private target a timed draw covers.
pub const TIMING_MAX_SIDE: u32 = 2048;

/// The compute entry point appended to [`SHADER`] for [`WaterRenderer::probe_ring_vertices`]: it
/// places ring-grid vertices with the vertex shader's own `ring_world`.
pub const PROBE_ENTRY: &str = r#"
@group(1) @binding(0) var<storage, read> probe_in: array<vec4<f32>>;
@group(1) @binding(1) var<storage, read_write> probe_out: array<vec4<f32>>;

@compute @workgroup_size(64)
fn cs_probe(@builtin(global_invocation_id) id: vec3<u32>) {
    let i = id.x;
    if (i >= arrayLength(&probe_in)) {
        return;
    }
    let q = probe_in[i];
    probe_out[i] = vec4<f32>(ring_world(min(u32(q.z), 15u), q.xy), 1.0);
}
"#;

/// `vec4`s in the swell uniform: the grid, three per body, two per table wave.
/// `vec4`s of ring-boundary shifts at the end of the swell uniform (two boundaries each; ADR-2342).
const RING_SHIFT_VEC4S: usize = (MAX_RINGS as usize).div_ceil(2);
const SWELL_VEC4S: usize = 1 + 3 * MAX_BODIES + 2 * MAX_SWELL_TABLE + RING_SHIFT_VEC4S;

/// Ambient illuminance (lux) assumed until a host reports the frame's ([`WaterRenderer::set_ambient_lux`]).
pub const DEFAULT_AMBIENT_LUX: f32 = 20_000.0;

// A plane's vertices carry a half width above the shader's "no bank" threshold (1e8).
const _: () = assert!(super::mesh::PLANE_HALF_WIDTH > 1.0e8);

/// Ripple scroll speeds, tiles per second, of the two fine layers (independent of the flow, so
/// still water moves too).
pub(super) const SCROLL: [[f64; 2]; 2] = [[0.8 * 0.021, 0.6 * 0.021], [-0.6 * 0.017, 0.8 * 0.017]];

/// Sky radiance the water reflects where neither a reflection ray nor the frame's own sky gives
/// one (scene-referred, before exposure).
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct WaterSky {
    /// Radiance straight up (linear RGB).
    pub zenith: [f32; 3],
    /// Radiance at the horizon (linear RGB).
    pub horizon: [f32; 3],
}

impl WaterSky {
    /// A clear-sky estimate from the ambient illuminance: a uniform sky of radiance `L` gives
    /// `π L` lux on a level surface, so `L = lux / π`, bluer at the zenith and paler at the
    /// horizon.
    #[must_use]
    pub fn from_ambient_lux(lux: f32) -> Self {
        let l = if lux.is_finite() { lux.max(0.0) } else { 0.0 } / std::f32::consts::PI;
        Self {
            zenith: [0.62 * l, 0.8 * l, 1.25 * l],
            horizon: [1.08 * l, 1.1 * l, 1.12 * l],
        }
    }
}

/// A debug view of the water (agent `water.set { debug }`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaterDebug {
    /// The shaded water.
    #[default]
    Off,
    /// What comes through the surface: the bed after absorption, plus in-scatter.
    Transmitted,
    /// What the surface reflects (screen-space hit, the frame's sky, or the fallback sky).
    Reflected,
    /// The shading normal, `n · 0.5 + 0.5`.
    Normal,
    /// The Fresnel reflectance.
    Fresnel,
    /// Whitewater (red) and ice (green) coverage.
    Masks,
    /// Depth of the shallow-water window: black at 0, half at 1 m.
    Depth,
    /// Velocity in the shallow-water window: X in red and Z in green around one half, speed in blue.
    Velocity,
    /// What draws the water: the shallow-water window green, every other body blue.
    Owner,
}

impl WaterDebug {
    /// Every view, in protocol order.
    pub const ALL: [Self; 9] = [
        Self::Off,
        Self::Transmitted,
        Self::Reflected,
        Self::Normal,
        Self::Fresnel,
        Self::Masks,
        Self::Depth,
        Self::Velocity,
        Self::Owner,
    ];

    /// The protocol name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Transmitted => "transmitted",
            Self::Reflected => "reflected",
            Self::Normal => "normal",
            Self::Fresnel => "fresnel",
            Self::Masks => "masks",
            Self::Depth => "depth",
            Self::Velocity => "velocity",
            Self::Owner => "owner",
        }
    }

    /// Parses a protocol name.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|v| v.name() == name)
    }

    /// The view for the shallow-water draw; 0 for the views every body answers.
    fn shallow_code(self) -> f32 {
        match self {
            Self::Depth => 6.0,
            Self::Velocity => 7.0,
            Self::Owner => 8.0,
            _ => 0.0,
        }
    }

    fn code(self) -> f32 {
        match self {
            Self::Off | Self::Depth | Self::Velocity | Self::Owner => 0.0,
            Self::Transmitted => 1.0,
            Self::Reflected => 2.0,
            Self::Normal => 3.0,
            Self::Fresnel => 4.0,
            Self::Masks => 5.0,
        }
    }
}

/// What the water drew on the last frame (agent `water.state`).
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize)]
pub struct WaterFrameStats {
    /// Bodies in the mesh.
    pub bodies: u32,
    /// Vertices uploaded.
    pub vertices: u32,
    /// Triangles drawn per frame.
    pub triangles: u32,
    /// Obstacles evaluated on the last frame (the nearest ones, up to the tier's budget).
    pub obstacles: u32,
    /// Frames the layer drew in.
    pub frames_drawn: u64,
    /// The last frame composited over a scene copy (refraction, reflection rays).
    pub composite: bool,
    /// The last frame drew into the HDR target.
    pub hdr: bool,
    /// The tier in effect.
    pub tier: WaterTier,
    /// The costliest tier any drawn body drew at: [`Self::tier`], or higher when a body pins a
    /// higher one with [`WaterBody::tier`] (ADR-14609). Frame-wide work (the scene copy, the swell
    /// ring grid, the ocean maps, the obstacle list) follows it.
    pub drawn_tier: WaterTier,
    /// Drawn bodies that pin their own tier ([`WaterBody::tier`]).
    pub pinned_bodies: u32,
    /// Drawn bodies on Low with the one-tap refraction on ([`WaterBody::low_refraction_at`]).
    pub low_refraction_bodies: u32,
    /// The tick the last frame animated.
    pub tick: u64,
    /// Plane bodies drawn with a swell on the ring grid (ADR-1620).
    pub swell_bodies: u32,
    /// Swell waves drawn, all bodies together (each body capped by the tier).
    pub swell_waves: u32,
    /// Waves left out because the frame's shared table ([`MAX_SWELL_TABLE`]) was full.
    pub swell_waves_dropped: u32,
    /// The ring grid's finest cell (m); 0 without a swell.
    pub ring_cell_m: f32,
    /// Cells across the half of the ring grid's inner square.
    pub ring_half_cells: u32,
    /// Rings of the grid, the inner square included.
    pub rings: u32,
    /// Ring-grid vertices uploaded (all swell bodies).
    pub ring_vertices: u32,
    /// Ring-grid triangles in the uploaded mesh (all swell bodies).
    pub ring_triangles: u32,
    /// Ring-grid triangles the last frame drew after frustum culling (ADR-2342).
    pub ring_triangles_drawn: u32,
    /// Ring-grid chunks (the inner square, each ring's four sides; per body) in the mesh.
    pub ring_chunks: u32,
    /// Chunks the last frame left out because they lay outside the camera's frustum.
    pub ring_chunks_culled: u32,
    /// The ring grid's center (x, z): the camera snapped to two finest cells.
    pub ring_origin: [f64; 2],
    /// Shore fields bound on the last frame (spec 87; 0 on Low or with the switch off).
    pub shore_fields: u32,
    /// Shore fields left out because the frame holds at most [`MAX_SHORE_FIELDS`].
    pub shore_fields_dropped: u32,
    /// Texels of the bound shore fields (all layers, padding included; 0 with none bound).
    pub shore_texels: u64,
    /// Bodies riding the frame's FFT ocean (ADR-1969; 0 on Low or with the switch off).
    pub ocean_bodies: u32,
    /// Ocean bodies left to their swell: another spectrum than the frame's, or no ocean drawn.
    pub ocean_dropped: u32,
    /// Why the frame's first ocean could not run on this device (its grid is too large for the
    /// device's limits; ADR-3251), if it could not: that ocean draws as swell.
    pub ocean_refused: Option<OceanGridError>,
    /// Texels per side of the bound ocean maps (0 with none).
    pub ocean_size: u32,
    /// Compute dispatches of the last evolve.
    pub ocean_dispatches: u32,
    /// Evolves of the ocean maps since the renderer was created.
    pub ocean_evolves: u64,
    /// GPU memory of the bound ocean's lingering-foam history (bytes; 0 with none, ADR-2843).
    pub ocean_history_bytes: u64,
    /// Steps of the lingering-foam history since the renderer was created.
    pub ocean_history_steps: u64,
    /// History steps that restarted it: a new ocean or grid, a change of the bodies, a camera cut,
    /// a clock step back or longer than `ocean_foam::FOAM_MAX_STEP`.
    pub ocean_history_restarts: u64,
    /// GPU time of the last timed water draw (ms; ADR-2342), 0 until one ran. The draw is made
    /// into a private target of `gpu_ms_pixels` pixels with the frame's depth bound, so it costs
    /// the water alone (no scene copy, so a composite tier is timed as a blend).
    pub gpu_ms: f32,
    /// GPU time of the water's own render pass inside the frame renderer (ms; 0 when frame GPU
    /// timing is off or no water drew; ADR-11579).
    pub frame_gpu_ms: f32,
    /// Pixels of the target the last timed draw covered (the viewport clamped to 2048 per side).
    pub gpu_ms_pixels: u32,
    /// Timed draws so far.
    pub gpu_ms_samples: u64,
    /// `true` when the device can time passes (`TIMESTAMP_QUERY`).
    pub gpu_ms_supported: bool,
    /// The eye was under a plane body's surface on the last frame: the water column fogs the
    /// scene and the surface is drawn from below (ADR-2342).
    pub underwater: bool,
    /// How far under the surface the eye was (m; 0 above water).
    pub underwater_depth_m: f32,
    /// The last frame's eye stood inside a cell and the water was culled through its outdoor
    /// portals (ADR-8843).
    pub portal_restricted: bool,
    /// Mesh bodies (lakes, rivers; not the ring grid) the last frame drew.
    pub bodies_drawn: u32,
    /// Mesh bodies the last frame left out because no outdoor portal frustum admits their box.
    pub portal_culled_bodies: u32,
    /// Ring-grid chunks the last frame left out through the outdoor portals (after the frustum
    /// cull, when that is on).
    pub portal_culled_ring_chunks: u32,
    /// Extra directional lights (besides the sun) the last frame shaded on the water
    /// (ADR-10495): the slots the frame bound through `TranslucentLayer::bind_light_shadows`.
    pub extra_lights: u32,
    /// Of them, those the water looked up in the frame's shadow atlas (a shadow tile code was
    /// bound with the tile list); the rest are shaded unshadowed.
    pub extra_light_shadows: u32,
    /// The last frame had a planar reflection bound for its camera (ADR-14835): the one the frame
    /// renderer drew through `TranslucentLayer::bind_planar_reflection`.
    pub planar_reflection: bool,
    /// Plane bodies whose surface lay on that reflection's plane and sampled it; the others (and
    /// every ribbon) kept the screen-space reflection.
    pub planar_reflection_bodies: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
struct FrameUniform {
    view_proj: [[f32; 4]; 4],
    inv_view_proj: [[f32; 4]; 4],
    eye: [f32; 4],
    sun_dir: [f32; 4],
    sun_color: [f32; 4],
    sky_zenith: [f32; 4],
    sky_horizon: [f32; 4],
    screen: [f32; 4],
    depth: [f32; 4],
    flow: [f32; 4],
    coarse: [f32; 4],
    scroll: [f32; 4],
    mode: [f32; 4],
    misc: [f32; 4],
    /// The extra directional lights (ADR-10495): per slot the travel direction (`w` 1 = on), then
    /// colour × lux × out_scale (`w` the shadow tile code).
    extra_dir: [[f32; 4]; 2 * MAX_EXTRA_DIRECTIONAL],
    /// `xyz` the bodies' origin offset, `w` the lit extra slots.
    extra_origin: [f32; 4],
    /// Lava crust layers (ADR-14606): phase a, phase b, weight a, then the output scale the
    /// emission is multiplied by (radiance to target units).
    lava: [f32; 4],
    /// The planar reflection's clip space from the frame's world (ADR-14835; zero without one).
    planar_clip: [[f32; 4]; 4],
    /// The reflection's plane in the frame's world: normal `xyz`, `normal · p` in `w`.
    planar_plane: [f32; 4],
    /// `x` 1 with a reflection bound, `y` the factor from a sampled texel to radiance × out_scale,
    /// `z` the ripple distortion (m), `w` the table slots sampling it (bit per slot).
    planar_misc: [f32; 4],
    /// Forward height/linear fog parameters (`FogSettings::params_vec4`; ADR-15783).
    fog_params: [f32; 4],
    /// Forward fog color (`FogSettings::color_vec4`; `w > 0.5` analytic sky in-scatter).
    fog_color: [f32; 4],
    /// `x` scene exposure multiplier for flat fog color, `y` procedural `SKY_IBL_SCALE`, `zw` 0.
    fog_misc: [f32; 4],
    /// `x` 1 when the outdoor aerial LUT ran this frame, `y` 1 when froxel fog ran.
    /// `z` 1 when the contact-ripple map is live, `w` that map's half extent in meters (ADR-16548).
    /// Both stay 0 when no contact sprite is drawn, so the uniform matches a frame without one.
    fog_outdoor: [f32; 4],
    /// Froxel grid dimensions `(x, y, z, 0)` for `water_froxel_fog`.
    fog_froxel_grid: [f32; 4],
    /// Froxel depth range `(near, far, 0, 0)` in meters.
    fog_froxel_range: [f32; 4],
    /// The world displacement header (ADR-16462): `x` the waves drawn, 0 at rest.
    world_head: [u32; 4],
    /// The world displacement rows (ADR-16462): two per drawn wave, as `crate::WorldRows`.
    world_waves: [[f32; 4]; crate::WORLD_WAVE_ROWS],
    /// Swash strip handover rect `[origin_x, origin_z, span_x, span_z]` (ADR-16528; 0 when off).
    swash_rect: [f32; 4],
    /// Swash orientation and temporal fade `[cos_yaw, sin_yaw, half_cell_m, fade_in]`.
    swash_frame: [f32; 4],
    /// Swash effective four-edge fade margins `[m_neg_x, m_pos_x, m_neg_z, m_pos_z]` (m).
    swash_margins: [f32; 4],
}

/// Active swash shore-strip handover parameters written into [`FrameUniform`] (ADR-16528).
#[derive(Debug, Clone, Copy, PartialEq)]
struct SwashHandover {
    rect: [f32; 4],
    frame: [f32; 4],
    margins: [f32; 4],
}

/// Forward and outdoor fog parameters bound to the water for one frame (ADR-15783).
#[derive(Debug, Clone, Copy, PartialEq)]
struct FogInputs {
    params: [f32; 4],
    color: [f32; 4],
    fog_exposure: f32,
    sky_scale: f32,
    aerial_on: bool,
    froxel_on: bool,
    froxel_grid: [u32; 3],
    froxel_range: [f32; 2],
}

/// Bound fog state held across frames: parameters plus the outdoor texture views.
struct FogBound {
    inputs: FogInputs,
    aerial: Option<wgpu::TextureView>,
    froxel: Option<wgpu::TextureView>,
}

/// How far (m) a plane body's surface may lie from a planar reflection's plane and still sample it.
const PLANAR_LEVEL_TOLERANCE_M: f32 = 0.25;

/// How far (m) the tangential part of the surface normal moves the reflected point before it is
/// projected into the planar reflection: the ripples' distortion.
const PLANAR_DISTORTION_M: f32 = 0.35;

/// A planar reflection bound to the water for one frame (ADR-14835).
#[derive(Debug, Clone, Copy, PartialEq)]
struct PlanarInputs {
    /// Clip space of the mirrored view from the frame's world.
    clip_from_world: [[f32; 4]; 4],
    /// The plane in the frame's world (normal, `normal · p`).
    plane: [f32; 4],
    /// Table slots whose surface lies on the plane (bit per slot).
    slots: u32,
}

/// The factor from a texel of the display-referred planar reflection to exposed radiance at mid
/// grey: the reflection was tonemapped with AgX into an sRGB target, so its linear value `v` is
/// taken back with `k · v / (1 − v)`, whose `k` returns middle grey (0.18) exactly. The curve
/// approximates the inverse tonemap: exact at mid grey, close over the mid tones, and it caps
/// bright highlights (the 8-bit image clipped them anyway).
fn planar_mid_grey_factor() -> f32 {
    let display = regia_render::tonemap_agx([0.18; 3])[1];
    let linear = regia_core::math::srgb_to_linear(display);
    if linear > 0.0 && linear < 1.0 {
        0.18 * (1.0 - linear) / linear
    } else {
        1.0
    }
}

/// The table slots (bit per slot) of the plane `bodies` whose surface lies on `plane` (the frame's
/// world; `origin` the bodies' origin offset): a horizontal plane within
/// [`PLANAR_LEVEL_TOLERANCE_M`] of the surface. Ribbons follow their bed and never sample it.
#[cfg(test)]
fn planar_slots<'a>(
    bodies: impl Iterator<Item = (&'a WaterBody, Option<u32>)>,
    plane: [f32; 4],
    origin: [f32; 3],
) -> u32 {
    if plane[1] < 0.999 {
        return 0;
    }
    let mut slots = 0;
    for (body, slot) in bodies {
        let Some(slot) = slot.filter(|slot| (*slot as usize) < MAX_BODIES) else {
            continue;
        };
        let level = match &body.shape {
            WaterShape::Plane { center, .. } => center[1],
            WaterShape::Outline { level, .. } => *level,
            _ => continue,
        };
        // The plane's height in the frame's world; the body's level is in body space.
        let height = plane[3] / plane[1];
        if (level - origin[1] - height).abs() <= PLANAR_LEVEL_TOLERANCE_M {
            slots |= 1 << slot;
        }
    }
    slots
}

/// How far (m) a ribbon centerline or mesh vertex may lie from a reflection plane and still match
/// the plane (fragments further along a sloped stream smoothly fade out in `water_body.wgsl`).
const RIBBON_PLANAR_TOLERANCE_M: f32 = 0.5;

/// The table slots (bit per slot) of all non-lava water bodies (planes, outlines, ribbons and
/// meshes) whose surface meets `plane` in the frame's world (ADR-15932).
fn offscreen_planar_slots<'a>(
    bodies: impl Iterator<Item = (&'a WaterBody, Option<u32>)>,
    plane: [f32; 4],
    origin: [f32; 3],
) -> u32 {
    if plane[1] < super::reflection::MIN_REFLECTION_PLANE_NORMAL_Y {
        return 0;
    }
    let plane_dist = |p: [f32; 3]| {
        plane[0] * (p[0] - origin[0]) + plane[1] * (p[1] - origin[1]) + plane[2] * (p[2] - origin[2])
            - plane[3]
    };
    let mut slots = 0_u32;
    for (body, slot) in bodies {
        let Some(slot) = slot.filter(|slot| (*slot as usize) < MAX_BODIES) else {
            continue;
        };
        if body.look.is_lava() {
            continue;
        }
        let matches = match &body.shape {
            WaterShape::Plane { center, .. } => {
                if plane[1] >= 0.999 {
                    let height = plane[3] / plane[1];
                    (center[1] - origin[1] - height).abs() <= PLANAR_LEVEL_TOLERANCE_M
                } else {
                    plane_dist(*center).abs() <= RIBBON_PLANAR_TOLERANCE_M
                }
            }
            WaterShape::Outline { level, .. } => {
                plane[1] >= 0.999
                    && (*level - origin[1] - plane[3] / plane[1]).abs() <= PLANAR_LEVEL_TOLERANCE_M
            }
            WaterShape::Ribbon { points } => points
                .iter()
                .any(|pt| plane_dist(pt.position).abs() <= RIBBON_PLANAR_TOLERANCE_M),
            WaterShape::Mesh { vertices, .. } => vertices
                .iter()
                .any(|v| plane_dist(v.position).abs() <= RIBBON_PLANAR_TOLERANCE_M),
        };
        if matches {
            slots |= 1 << slot;
        }
    }
    slots
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
struct BodyUniform {
    absorption: [f32; 4],
    scatter: [f32; 4],
    surface: [f32; 4],
    wet: [f32; 4],
    ice: [f32; 4],
    ice_color: [f32; 4],
    /// Caustics (ADR-2432): strength (0 off), pattern scale, chromatic spread, shaft steps.
    caustic: [f32; 4],
    /// Lava (ADR-14606): hottest radiance (emissive × luminance), crust plate size (0: water).
    lava_emit: [f32; 4],
    /// Lava crust albedo, crust coverage.
    lava_crust: [f32; 4],
    /// Lava temperature-ramp exponents, crust glow.
    lava_ramp: [f32; 4],
    /// Lava far field: per-channel mean of `heat^ramp`, mean crust cover
    /// ([`super::lava::LavaLook::far_mean`]).
    lava_mean: [f32; 4],
    /// The body's drawn tier (ADR-14609): path (0 Low blend, 1 Low one-tap refraction, 2 the
    /// composite of High and Ultra), reflection march steps, sun shadow steps, obstacle budget.
    tier: [f32; 4],
    /// Sun glitter strength (x), geometric mesh normal flag (y).
    glitter: [f32; 4],
}

/// The screen-space ray work of `tier`: reflection march steps, hit refinement steps (one per
/// eight march steps) and sun shadow steps.
fn tier_rays(tier: WaterTier) -> (f32, f32, f32) {
    match tier {
        WaterTier::Low => (0.0, 0.0, 0.0),
        WaterTier::High => (tier.ssr_steps() as f32, 3.0, 10.0),
        WaterTier::Ultra => (tier.ssr_steps() as f32, 6.0, 16.0),
    }
}

/// The `tier` row of a body drawn at `tier` under the plugin's `plugin_tier` (ADR-14609).
fn body_tier_row(body: &WaterBody, plugin_tier: WaterTier) -> [f32; 4] {
    let drawn = body.drawn_tier(plugin_tier);
    let path = if drawn.composites() {
        2.0
    } else if body.low_refraction_at(plugin_tier) {
        1.0
    } else {
        0.0
    };
    let (steps, _, shadow) = tier_rays(drawn);
    [path, steps, shadow, drawn.obstacle_budget() as f32]
}

impl BodyUniform {
    fn of(body: &WaterBody, tier: WaterTier) -> Self {
        let l = &body.look;
        let c: &WaterCaustics = &l.caustics;
        // Lava has no caustics: its surface is opaque.
        let on = c.active_at(body.drawn_tier(tier)) && l.lava.is_none();
        let ice = body.ice.unwrap_or_default();
        Self {
            absorption: [l.absorption[0], l.absorption[1], l.absorption[2], l.scattering],
            scatter: [
                l.scatter_color[0],
                l.scatter_color[1],
                l.scatter_color[2],
                l.roughness,
            ],
            surface: [l.normal_strength, l.ripple_scale, l.refraction, l.foam],
            wet: [l.wet_height, l.wet_width, l.wet_darkening, l.glint],
            ice: [
                ice.width,
                ice.max_depth,
                if body.ice.is_some() { 1.0 } else { 0.0 },
                ice.clarity,
            ],
            ice_color: [ice.color[0], ice.color[1], ice.color[2], 0.0],
            caustic: if on {
                [c.strength, c.scale, c.chromatic, c.shaft_steps as f32]
            } else {
                [0.0; 4]
            },
            lava_emit: l.lava.map_or([0.0; 4], |v| {
                let e = v.radiance(1.0);
                [e[0], e[1], e[2], v.crust_scale]
            }),
            lava_crust: l.lava.map_or([0.0; 4], |v| {
                [
                    v.crust_color[0],
                    v.crust_color[1],
                    v.crust_color[2],
                    v.crust_coverage,
                ]
            }),
            lava_ramp: l
                .lava
                .map_or([0.0; 4], |v| [v.ramp[0], v.ramp[1], v.ramp[2], v.crust_glow]),
            lava_mean: l.lava.map_or([0.0; 4], |v| v.far_mean()),
            tier: body_tier_row(body, tier),
            glitter: [
                l.glitter,
                f32::from(matches!(body.shape, WaterShape::Mesh { .. })),
                0.0,
                0.0,
            ],
        }
    }
}

/// The frame inputs of one draw: everything `simulate` derives from the camera, the clock and the
/// settings. Pure, so tests check it without a GPU.
/// The per-frame switches of [`frame_uniform`].
#[derive(Debug, Clone, Copy)]
struct FrameInputs {
    tier: WaterTier,
    composite: bool,
    obstacles: u32,
    sky: WaterSky,
    ambient_lux: f32,
    debug: WaterDebug,
    /// The underwater view is on (ADR-2342): off keeps the uniform as it was before the view.
    underwater_view: bool,
    /// The plane body (table slot) whose surface is above the eye, and that surface's height
    /// (ADR-2342); `None` above water or with the view off.
    underwater: Option<(u32, f32)>,
    /// The frame's extra directional rows (colour in lux; ADR-10495), all zero without them.
    extra: [[f32; 4]; 2 * MAX_EXTRA_DIRECTIONAL],
    /// The bodies' origin offset (the frame's world is body space minus it).
    origin: [f32; 3],
    /// The planar reflection bound this frame (ADR-14835), `None` without one.
    planar: Option<PlanarInputs>,
    /// Forward and outdoor fog bound this frame (ADR-15783), `None` without fog.
    fog: Option<FogInputs>,
    /// The world displacement rows this frame (ADR-16462; all zero at rest).
    world: crate::WorldRows,
    /// Active swash strip handover bounds and margins (ADR-16528), `None` when swash is off.
    swash: Option<SwashHandover>,
    /// Half extent (m) of the contact-ripple map. `0` leaves `fog_outdoor.zw` at 0 (ADR-16548).
    contact_half: f32,
    /// Blend valid SSR hits over the planar reflection (`true`, ADR-15932) or let planar replace
    /// SSR directly (`false`).
    planar_ssr_blend: bool,
}

/// `misc.w` of the frame uniform (ADR-2342): 0 with the underwater view off (the surface is not
/// drawn from below, as before the view), 1 with it on and the eye above water, and the body's
/// table slot + 2 with the eye under that body's surface.
fn underwater_code(view: bool, underwater: Option<(u32, f32)>) -> f32 {
    match (view, underwater) {
        (false, _) => 0.0,
        (true, None) => 1.0,
        (true, Some((slot, _))) => (slot + 2) as f32,
    }
}

/// The camera's view-projection matrix, the one the water shader draws with.
fn camera_view_proj(camera: &LayerCamera) -> regia_core::glam::Mat4 {
    use regia_core::glam::Vec3;
    let aspect = camera.width.max(1) as f32 / camera.height.max(1) as f32;
    let view = regia_render::view_math::look_at_view(
        Vec3::from_array(camera.eye),
        Vec3::from_array(camera.target),
        Vec3::from_array(camera.up),
    );
    let (fov_y, near, far) =
        regia_render::view_math::usable_projection(camera.fov_y, camera.near, camera.far);
    let proj = regia_core::glam::camera::rh::proj::directx::perspective(fov_y, aspect, near, far);
    proj * view
}

fn frame_uniform(camera: &LayerCamera, clock: &WaterClock, inputs: &FrameInputs) -> FrameUniform {
    let FrameInputs {
        tier,
        composite,
        obstacles,
        sky,
        ambient_lux,
        debug,
        underwater_view,
        underwater,
        extra,
        origin,
        planar,
        fog,
        world,
        swash,
        contact_half,
        planar_ssr_blend,
    } = *inputs;
    use regia_core::glam::Vec3;
    let width = camera.width.max(1);
    let height = camera.height.max(1);
    let (fov_y, near, far) =
        regia_render::view_math::usable_projection(camera.fov_y, camera.near, camera.far);
    let view_proj = camera_view_proj(camera);
    let inv = view_proj.inverse();
    // HDR: the target holds radiance × pre-exposure (post ÷ `exposure`). Display: radiance ×
    // the post exposure, tonemapped in the shader.
    let out_scale = if camera.hdr {
        let pre = camera.display_exposure / camera.exposure;
        if pre.is_finite() && pre > 0.0 { pre } else { 1.0 }
    } else if camera.display_exposure.is_finite() && camera.display_exposure > 0.0 {
        camera.display_exposure
    } else {
        1.0
    };
    let sun_e = if camera.sun_illuminance.is_finite() {
        camera.sun_illuminance.max(0.0)
    } else {
        0.0
    };
    let amb = if ambient_lux.is_finite() {
        ambient_lux.max(0.0)
    } else {
        0.0
    };
    let phases = clock.phases();
    let seconds = clock.seconds();
    let scroll = |layer: [f64; 2]| {
        [
            (seconds * layer[0]).rem_euclid(1.0) as f32,
            (seconds * layer[1]).rem_euclid(1.0) as f32,
        ]
    };
    let (sa, sb) = (scroll(SCROLL[0]), scroll(SCROLL[1]));
    let s = |c: [f32; 3]| [c[0] * out_scale, c[1] * out_scale, c[2] * out_scale, 0.0];
    let (steps, refine, shadow) = tier_rays(tier);
    let to_sun = Vec3::from_array(camera.sun_direction).normalize_or(Vec3::Y);
    let (extra_dir, extra_lit) = super::receive::scaled_extra_rows(&extra, out_scale);
    FrameUniform {
        view_proj: view_proj.to_cols_array_2d(),
        inv_view_proj: inv.to_cols_array_2d(),
        eye: [
            camera.eye[0],
            camera.eye[1],
            camera.eye[2],
            clock.wrapped_seconds(),
        ],
        sun_dir: [to_sun.x, to_sun.y, to_sun.z, sun_e * out_scale],
        sun_color: [
            camera.sun_color[0],
            camera.sun_color[1],
            camera.sun_color[2],
            amb * out_scale,
        ],
        sky_zenith: s(sky.zenith),
        sky_horizon: s(sky.horizon),
        screen: [
            width as f32,
            height as f32,
            1.0 / width as f32,
            1.0 / height as f32,
        ],
        depth: [near, far, (0.5 * fov_y).tan(), underwater.map_or(0.0, |(_, y)| y)],
        flow: [
            phases.a,
            phases.b,
            phases.weight_a,
            super::clock::FLOW_CYCLE_SECS as f32,
        ],
        coarse: [
            phases.coarse,
            phases.coarse_weight,
            (4.0 * super::clock::FLOW_CYCLE_SECS) as f32,
            if matches!(tier, WaterTier::Low) { 0.0 } else { 1.0 },
        ],
        scroll: [sa[0], sa[1], sb[0], sb[1]],
        mode: [
            if composite { 1.0 } else { 0.0 },
            if composite { steps } else { 0.0 },
            obstacles as f32,
            if camera.hdr { 0.0 } else { 1.0 },
        ],
        misc: [
            refine,
            if composite { shadow } else { 0.0 },
            debug.code(),
            underwater_code(underwater_view, underwater),
        ],
        extra_dir,
        extra_origin: [origin[0], origin[1], origin[2], extra_lit as f32],
        lava: {
            let p = super::lava::lava_phases(seconds);
            [p.a, p.b, p.weight_a, out_scale]
        },
        planar_clip: planar.map_or([[0.0; 4]; 4], |p| p.clip_from_world),
        planar_plane: planar.map_or([0.0; 4], |p| p.plane),
        planar_misc: match planar {
            // Display-referred texel → exposed radiance (× k), then into this pass's units: the
            // HDR target holds radiance × pre-exposure, a display pass radiance × the exposure.
            Some(p) if p.slots != 0 => {
                let display = if camera.display_exposure.is_finite() && camera.display_exposure > 0.0 {
                    camera.display_exposure
                } else {
                    1.0
                };
                [
                    if planar_ssr_blend { 1.0 } else { 2.0 },
                    planar_mid_grey_factor() * out_scale / display,
                    PLANAR_DISTORTION_M,
                    p.slots as f32,
                ]
            }
            _ => [0.0; 4],
        },
        fog_params: fog.map_or([0.0; 4], |f| f.params),
        fog_color: fog.map_or([0.0; 4], |f| f.color),
        fog_misc: fog.map_or([1.0, 0.0, 0.0, 0.0], |f| [f.fog_exposure, f.sky_scale, 0.0, 0.0]),
        fog_outdoor: {
            let mut row = fog.map_or([0.0; 4], |f| {
                [
                    f32::from(u8::from(f.aerial_on)),
                    f32::from(u8::from(f.froxel_on)),
                    0.0,
                    0.0,
                ]
            });
            if contact_half > 0.0 {
                row[2] = 1.0;
                row[3] = contact_half;
            }
            row
        },
        fog_froxel_grid: fog.map_or([0.0; 4], |f| {
            [
                f.froxel_grid[0] as f32,
                f.froxel_grid[1] as f32,
                f.froxel_grid[2] as f32,
                0.0,
            ]
        }),
        fog_froxel_range: fog.map_or([0.05, 1000.0, 0.0, 0.0], |f| {
            [f.froxel_range[0], f.froxel_range[1], 0.0, 0.0]
        }),
        world_head: world.head,
        world_waves: world.waves,
        swash_rect: swash.map_or([0.0; 4], |s| s.rect),
        swash_frame: swash.map_or([0.0; 4], |s| s.frame),
        swash_margins: swash.map_or([0.0; 4], |s| s.margins),
    }
}

/// The nearest `budget` obstacles to `eye` (ties by list order), as `[x, z, radius, strength]`.
fn nearest_obstacles(all: &[WaterObstacle], eye: [f32; 3], budget: usize) -> Vec<[f32; 4]> {
    let mut order: Vec<(f32, usize)> = all
        .iter()
        .enumerate()
        .map(|(i, o)| {
            let dx = o.position[0] - eye[0];
            let dz = o.position[2] - eye[2];
            (dx * dx + dz * dz, i)
        })
        .collect();
    order.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
    order
        .into_iter()
        .take(budget.min(MAX_OBSTACLES))
        .map(|(_, i)| {
            let o = all[i];
            [o.position[0], o.position[2], o.radius, o.strength]
        })
        .collect()
}

/// The grid and the swell bodies (table slot, drift) a ring mesh was built for.
type RingKey = (RingGrid, Vec<(u32, [f32; 2])>);

/// What [`WaterRenderer::probe_ring_vertices`] found.
#[derive(Debug, Clone, PartialEq)]
pub struct RingProbe {
    /// The ring grid of the probed view.
    pub grid: RingGrid,
    /// Its center (x, z): the eye snapped to two finest cells.
    pub origin: [f64; 2],
    /// The shifts of the ring boundaries ([`RingGrid::ring_shifts`]) the GPU used.
    pub shifts: Vec<[f32; 2]>,
    /// The world position of each probed vertex, as the GPU computed it.
    pub positions: Vec<[f32; 3]>,
}

/// What `prepare_swell` decided for the frame: the grid and its center.
#[derive(Debug, Clone, PartialEq)]
struct SwellFrame {
    grid: RingGrid,
    origin: [f64; 2],
    /// Shifts of the ring boundaries (ADR-2342).
    shifts: Vec<[f32; 2]>,
}

/// The swell uniform for `bodies` (their table slots and swell) on `grid` around `origin`, at
/// `seconds`, each body capped at `cap` waves. Returns the packed `vec4`s, the waves drawn and the
/// waves dropped. Pure, so tests check it without a GPU. Production packs in place
/// (`swell_uniform_into`).
#[cfg(test)]
fn swell_uniform(
    bodies: &[(u32, &WaterBody)],
    grid: &RingGrid,
    origin: [f64; 2],
    shifts: &[[f32; 2]],
    seconds: f64,
    cap: usize,
) -> (Vec<[f32; 4]>, u32, u32) {
    let mut packed = vec![[0.0f32; 4]; SWELL_VEC4S];
    let (waves, dropped) = fill_swell(
        &mut packed,
        bodies.iter().copied(),
        grid,
        origin,
        shifts,
        seconds,
        cap.into(),
    );
    (packed, waves, dropped)
}

/// The shared wave limit and the optional second phase in each wave row.
struct SwellPacking {
    cap: usize,
    turn: bool,
}

impl From<usize> for SwellPacking {
    fn from(cap: usize) -> Self {
        Self { cap, turn: false }
    }
}

/// Packs into `packed`, which the caller keeps. A second pack of the same size does not allocate.
fn swell_uniform_into<'a>(
    packed: &mut Vec<[f32; 4]>,
    bodies: impl IntoIterator<Item = (u32, &'a WaterBody)>,
    grid: &RingGrid,
    origin: [f64; 2],
    shifts: &[[f32; 2]],
    seconds: f64,
    packing: impl Into<SwellPacking>,
) -> (u32, u32) {
    if packed.len() != SWELL_VEC4S {
        packed.resize(SWELL_VEC4S, [0.0; 4]);
    }
    fill_swell(packed, bodies, grid, origin, shifts, seconds, packing.into())
}

fn fill_swell<'a>(
    packed: &mut [[f32; 4]],
    bodies: impl IntoIterator<Item = (u32, &'a WaterBody)>,
    grid: &RingGrid,
    origin: [f64; 2],
    shifts: &[[f32; 2]],
    seconds: f64,
    SwellPacking { cap, turn }: SwellPacking,
) -> (u32, u32) {
    packed.fill([0.0; 4]);
    let ring_base = 1 + 3 * MAX_BODIES + 2 * MAX_SWELL_TABLE;
    for (j, d) in shifts.iter().take(MAX_RINGS as usize).enumerate() {
        let v = &mut packed[ring_base + j / 2];
        v[2 * (j % 2)] = d[0];
        v[2 * (j % 2) + 1] = d[1];
    }
    packed[0] = [
        origin[0] as f32,
        origin[1] as f32,
        grid.cell(),
        grid.inner_half_size(),
    ];
    let mut cursor = 0usize;
    let mut dropped = 0u32;
    for (slot, body) in bodies {
        let (Some(swell), Some(plane)) = (body.active_swell(), body.wave_plane()) else {
            continue;
        };
        let super::WavePlane {
            center, half_extent, ..
        } = plane;
        let slot = (slot as usize).min(MAX_BODIES - 1);
        // A body pinned to a tier draws that tier's waves (ADR-14609).
        let instant = swell.instant(seconds, origin, body.tier.map_or(cap, WaterTier::swell_waves));
        let n = instant.terms().len().min(MAX_SWELL_TABLE - cursor);
        dropped += (instant.terms().len() - n) as u32;
        let base = 1 + 3 * slot;
        packed[base] = [cursor as f32, n as f32, swell.crest_foam, swell.foam_onset];
        packed[base + 1] = [center[0], center[2], half_extent[0], half_extent[1]];
        packed[base + 2] = [center[1], if plane.fixed_edge { 2.0 } else { 1.0 }, 0.0, 0.0];
        let table = 1 + 3 * MAX_BODIES;
        for (i, w) in instant.terms().iter().take(n).enumerate() {
            packed[table + 2 * (cursor + i)] = [w.k[0], w.k[1], w.amplitude, w.horizontal];
            let datum = if turn { instant.time_phase[i] } else { 0.0 };
            packed[table + 2 * (cursor + i) + 1] = [w.phase, w.omega, datum, 0.0];
        }
        cursor += n;
    }
    (cursor as u32, dropped)
}

/// Whether a plane's rest rectangle is safe to clamp into. `f32::clamp` aborts when a bound
/// is NaN, and a non-finite center would be stored in the vertex.
fn plane_rect_is_drawable(center: &[f32; 3], half: &[f32; 2]) -> bool {
    center.iter().all(|c| c.is_finite())
        && half[0].is_finite()
        && half[0] > 0.0
        && half[1].is_finite()
        && half[1] > 0.0
}

/// Where the vertex shader puts the ring-grid vertex at offset `local` from the grid's center for
/// a swell plane `body` (CPU mirror of `water_body.wgsl` `ring_world`): the center plus the
/// offset, clamped to the rest rectangle, then displaced by the first `cap` waves, each faded on
/// the grid's cell there ([`RingGrid::fade_cell`]). `None` for a body without a swell.
#[must_use]
pub fn ring_vertex(
    body: &WaterBody,
    grid: &RingGrid,
    origin: [f64; 2],
    seconds: f64,
    cap: usize,
    local: [f32; 2],
) -> Option<[f32; 3]> {
    ring_vertex_on(body, None, grid, origin, seconds, cap, local)
}

/// [`ring_vertex`] over a shore field (spec 87 § 3): the waves are shoaled by the depth the field
/// gives at the vertex's rest point (`o + l` in `f32`, as the shader forms it), the mirror of
/// `water_body.wgsl` `ring_world` with a field bound.
#[must_use]
pub fn ring_vertex_on(
    body: &WaterBody,
    shore: Option<&ShoreField>,
    grid: &RingGrid,
    origin: [f64; 2],
    seconds: f64,
    cap: usize,
    local: [f32; 2],
) -> Option<[f32; 3]> {
    let frame = RingFrame {
        grid,
        shifts: &[],
        origin,
    };
    ring_vertex_snapped(body, shore, &frame, seconds, cap, local, false)
}

/// The ring grid of a frame as the vertex shader sees it: the grid, its per-ring boundary shifts
/// ([`RingGrid::ring_shifts`]) and its center.
#[derive(Debug, Clone, Copy)]
pub struct RingFrame<'a> {
    /// The grid.
    pub grid: &'a RingGrid,
    /// The shifts of the ring boundaries (empty: the rings do not snap on their own).
    pub shifts: &'a [[f32; 2]],
    /// The grid's center (x, z).
    pub origin: [f64; 2],
}

/// [`ring_vertex_on`] with the per-ring snap (ADR-2342): the vertex at `local` is first moved by
/// [`RingGrid::ring_shift`] of the boundary `shifts` ([`RingGrid::ring_shifts`]; empty: no move),
/// then clamped, shoaled and displaced as before; the fade cell still follows the unmoved `local`,
/// so the two rings that share a seam vertex agree on it. Mirrors `water_body.wgsl` `ring_world`.
/// `refraction` blends the swell's phase and direction toward the travel-time field (ADR-16308
/// § 4), matching the shader's `shore.flags.x`.
#[must_use]
pub fn ring_vertex_snapped(
    body: &WaterBody,
    shore: Option<&ShoreField>,
    frame: &RingFrame<'_>,
    seconds: f64,
    cap: usize,
    local: [f32; 2],
    refraction: bool,
) -> Option<[f32; 3]> {
    let (swell, center, half): (&Swell, [f32; 3], [f32; 2]) = match (&body.shape, body.active_swell()) {
        (
            WaterShape::Plane {
                center, half_extent, ..
            },
            Some(swell),
        ) => (swell, *center, *half_extent),
        _ => return None,
    };
    let RingFrame { grid, shifts, origin } = *frame;
    // A hand-built or deserialized plane may carry a non-finite center or a non-positive
    // half extent. `f32::clamp` aborts when a bound is NaN, so reject the vertex instead.
    if !plane_rect_is_drawable(&center, &half) {
        return None;
    }
    let o = [origin[0] as f32, origin[1] as f32];
    let shift = grid.ring_shift(shifts, local);
    let moved = [local[0] + shift[0], local[1] + shift[1]];
    let l = [
        (o[0] + moved[0]).clamp(center[0] - half[0], center[0] + half[0]) - o[0],
        (o[1] + moved[1]).clamp(center[2] - half[1], center[2] + half[1]) - o[1],
    ];
    let instant = swell.instant(seconds, origin, cap);
    let bed = WaveBed::at(shore, [o[0] + l[0], o[1] + l[1]], refraction);
    let d = instant.evaluate(l, grid.fade_cell(local), bed).0.offset;
    Some([o[0] + l[0] + d[0], center[1] + d[1], o[1] + l[1] + d[2]])
}

/// Shore field, ocean maps and ring vertex passed to [`ring_vertex_ocean`].
pub struct RingOceanParams<'a> {
    /// Shore field at the rest point, or none (deep water, no refraction).
    pub shore: Option<&'a ShoreField>,
    /// Ocean displacement maps for this frame.
    pub maps: &'a OceanFrame,
    /// Ring grid and its center (world x, z).
    pub ring: (&'a RingGrid, [f64; 2]),
    /// Water-clock time (s).
    pub seconds: f64,
    /// Waves kept from the swell (the tier's cap).
    pub cap: usize,
    /// Vertex in the ring's local frame (m).
    pub local: [f32; 2],
    /// Blend the swell's phase and direction toward the travel-time field (ADR-16308 § 4).
    pub refraction: bool,
}

/// [`ring_vertex_on`] of a plane with an ocean drawn on [`RingOceanParams::maps`] (the mirror of
/// `water_body.wgsl` `ring_world` when the body rides the ocean): the swell, or the ocean's
/// stand-in, and the ocean blended by the depth at the rest point. [`RingOceanParams::ring`] is
/// the grid and its center. [`RingOceanParams::refraction`] blends the swell's phase and direction
/// toward the travel-time field (ADR-16308 § 4). `None` for a body without either.
#[must_use]
pub fn ring_vertex_ocean(body: &WaterBody, params: RingOceanParams<'_>) -> Option<[f32; 3]> {
    let RingOceanParams {
        shore,
        maps,
        ring,
        seconds,
        cap,
        local,
        refraction,
    } = params;
    let WaterShape::Plane {
        center, half_extent, ..
    } = &body.shape
    else {
        return None;
    };
    let ocean = body.active_ocean()?;
    let swell = body.fallback_swell()?;
    // Same guard as [`ring_vertex_snapped`]: a non-finite center aborts `f32::clamp`.
    if !plane_rect_is_drawable(center, half_extent) {
        return None;
    }
    let (grid, origin) = ring;
    let o = [origin[0] as f32, origin[1] as f32];
    let l = [
        (o[0] + local[0]).clamp(center[0] - half_extent[0], center[0] + half_extent[0]) - o[0],
        (o[1] + local[1]).clamp(center[2] - half_extent[1], center[2] + half_extent[1]) - o[1],
    ];
    let bed = WaveBed::at(shore, [o[0] + l[0], o[1] + l[1]], refraction);
    let w = ocean.shore_weight(bed.depth);
    let cell = grid.fade_cell(local);
    let mut d = [0.0f32; 3];
    if w < 1.0 {
        let s = swell
            .instant(seconds, origin, cap)
            .evaluate(l, cell, bed)
            .0
            .offset;
        d = s.map(|c| (1.0 - w) * c);
    }
    if w > 0.0 {
        let f = maps.grid_offset_blended(
            origin[0] + f64::from(l[0]),
            origin[1] + f64::from(l[1]),
            cell,
            ocean.tile_blend,
        );
        for (c, v) in d.iter_mut().zip(f) {
            *c += w * v;
        }
    }
    Some([o[0] + l[0] + d[0], center[1] + d[1], o[1] + l[1] + d[2]])
}

/// The ring grid for a view of `bodies` (swell planes) from `camera` under `tier`, and its
/// center: the eye snapped to two finest cells.
fn swell_frame_for<'a>(
    bodies: impl IntoIterator<Item = &'a WaterBody>,
    camera: &LayerCamera,
    tier: WaterTier,
) -> Option<SwellFrame> {
    let (fov_y, _, far) = regia_render::view_math::usable_projection(camera.fov_y, camera.near, camera.far);
    let mut eye_height = f32::INFINITY;
    let mut reach = 0.0f32;
    for body in bodies {
        let (Some(swell), Some(plane)) = (body.active_swell(), body.wave_plane()) else {
            continue;
        };
        let super::WavePlane {
            center, half_extent, ..
        } = plane;
        eye_height = eye_height.min((camera.eye[1] - center[1]).abs());
        let dx = (camera.eye[0] - center[0]).abs() + half_extent[0];
        let dz = (camera.eye[2] - center[2]).abs() + half_extent[1];
        reach = reach.max(dx.max(dz) + swell.max_shift());
    }
    if !eye_height.is_finite() {
        return None;
    }
    let reach = reach.min(far.max(1.0));
    let grid = RingGrid::for_view(fov_y, camera.height, eye_height, tier.ring_cells(), reach);
    let snap = 2.0 * f64::from(grid.cell());
    let origin = [
        (f64::from(camera.eye[0]) / snap).floor() * snap,
        (f64::from(camera.eye[2]) / snap).floor() * snap,
    ];
    let shifts = grid.ring_shifts(origin, [f64::from(camera.eye[0]), f64::from(camera.eye[2])]);
    Some(SwellFrame { grid, origin, shifts })
}

/// Entries of the water's bind group layout (group 0): binding 0..=13, the FFT ocean's maps and
/// uniform at 11 and 12 (ADR-1969) and the contact-ripple map at 13 (ADR-16548).
/// `water_body.wgsl` declares the same bindings; the test `bind_layout_is_pinned` keeps the two
/// and this list in step.
fn bind_layout_entries() -> [wgpu::BindGroupLayoutEntry; 14] {
    let uniform = |binding: u32, visibility: wgpu::ShaderStages| wgpu::BindGroupLayoutEntry {
        binding,
        visibility,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    };
    let texture = |binding: u32, sample_type: wgpu::TextureSampleType| wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type,
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    };
    let sampler = |binding: u32| wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
        count: None,
    };
    [
        uniform(0, wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT),
        uniform(1, wgpu::ShaderStages::FRAGMENT),
        uniform(2, wgpu::ShaderStages::FRAGMENT),
        texture(3, wgpu::TextureSampleType::Depth),
        texture(4, wgpu::TextureSampleType::Float { filterable: true }),
        texture(5, wgpu::TextureSampleType::Float { filterable: true }),
        sampler(6),
        sampler(7),
        uniform(8, wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT),
        wgpu::BindGroupLayoutEntry {
            binding: 9,
            visibility: wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: false },
                view_dimension: wgpu::TextureViewDimension::D2Array,
                multisampled: false,
            },
            count: None,
        },
        uniform(10, wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT),
        wgpu::BindGroupLayoutEntry {
            binding: 11,
            visibility: wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: false },
                view_dimension: wgpu::TextureViewDimension::D2Array,
                multisampled: false,
            },
            count: None,
        },
        uniform(12, wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT),
        wgpu::BindGroupLayoutEntry {
            binding: 13,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: false },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        },
    ]
}

/// How far the drawn FFT ocean on grids of `size` texels can move a vertex at `seconds`:
/// `(rise, shift)` in meters (ADR-2342). The query grid's maps at that instant
/// ([`super::ocean::frame_at`], the GPU's own on the 128 grid) give each band's peak; a larger
/// grid holds the same modes plus finer ones in its last band, which add at most their strict
/// bound (the tables' `rise_bound` and `shift_bound` difference). Bilinear sampling and the wave
/// fade never exceed a band's peak. Padded by 1 % and 1 cm against the GPU's float rounding.
///
/// Ring culling reads it through `ring_cull_reach`. This tight reach is what
/// `ocean_reach_bounds_the_drawn_maps` pins.
fn ocean_reach(ocean: &FftOcean, size: u32, seconds: f64) -> (f32, f32) {
    let _span = tracing::info_span!("water_ocean_reach").entered();
    let frame = super::ocean::frame_at(ocean, seconds);
    reach_from_frame(&frame, ocean, size)
}

/// `(rise, shift)` from a frame that already exists, plus the strict bound of any modes a larger
/// drawn grid adds past the query grid. Padded by 1 % and 1 cm.
fn reach_from_frame(frame: &super::ocean::OceanFrame, ocean: &FftOcean, size: u32) -> (f32, f32) {
    let (mut rise, mut shift) = (frame.max_rise(), frame.max_shift());
    if size > super::ocean::OCEAN_QUERY_SIZE {
        let fine = super::ocean::tables_for(ocean, size);
        let query = &frame.tables;
        rise += (fine.rise_bound - query.rise_bound).max(0.0);
        shift += (fine.shift_bound - query.shift_bound).max(0.0);
    }
    (rise * 1.01 + 0.01, shift * 1.01 + 0.01)
}

/// The reach ring culling uses: the tick's query frame's peaks ([`ocean_reach`]). A frame
/// already built for this tick (by a surface query or an earlier cull) is reused; a cold tick
/// builds it once, and later queries of the tick share it.
///
/// Not the strict spectral bound: that sums every mode's amplitude as if all peaked at one
/// texel, more than twice the frame's peak, and the widened chunk boxes then reach every plane
/// of the frustum, so the cull drops nothing over an ocean (`water_extras_frame`
/// `ring_culling_keeps_the_ocean`, ADR-5555). Ring culling is opt-in, and one query-grid
/// transform a tick is what it costs.
fn ring_cull_reach(ocean: &FftOcean, size: u32, seconds: f64) -> (f32, f32) {
    if let Some(frame) = super::ocean::cached_query_frame(ocean, seconds) {
        return reach_from_frame(&frame, ocean, size);
    }
    ocean_reach(ocean, size, seconds)
}

/// Whether `eye` is under `body`'s surface (plane, outline lake, mesh or ribbon), and the surface
/// height there.
///
/// An eye outside the bounds widened by the shift bound, or above the rise bound, is not under
/// water and does not build an ocean frame. An eye that might be under samples the surface. With a
/// shore field (the shore switch on) a plane's or an outline lake's bed above the water level
/// dries the point (spec 87 § 3), so an eye inside a dry bank is not under water; the swell's
/// share of the bounds is widened by [`super::shore::SHOAL_MAX`] because shoaling can raise it.
fn body_eye_under<'a>(
    body: &WaterBody,
    eye: [f32; 3],
    clock: &WaterClock,
    shore: impl Into<super::query::BedQuery<'a>>,
) -> Option<f32> {
    let query = shore.into();
    let shore = query.field;
    match &body.shape {
        WaterShape::Plane {
            center, half_extent, ..
        } => {
            let (rise, shift) = plane_query_reach(body, clock, shore.is_some());
            let pad = 1.0e-3;
            let outside = (eye[0] - center[0]).abs() > half_extent[0] + shift + pad
                || (eye[2] - center[2]).abs() > half_extent[1] + shift + pad;
            if outside || eye[1] >= center[1] + rise + pad {
                return None;
            }
            let surface = body.surface_bed(eye[0], eye[2], clock, query)?;
            (surface.height.is_finite() && eye[1] < surface.height).then_some(surface.height)
        }
        WaterShape::Outline { .. } | WaterShape::Mesh { .. } => {
            let surface = body.surface_bed(eye[0], eye[2], clock, query)?;
            (surface.height.is_finite() && eye[1] < surface.height).then_some(surface.height)
        }
        // A ribbon: its sloped surface (the banks are its bounds). The fog below treats the
        // surface height at the eye as a local level, which is the generic volume path for a
        // stream (ADR-2342 § 9).
        WaterShape::Ribbon { .. } => {
            let surface = body.surface_on(eye[0], eye[2], clock, None)?;
            (surface.height.is_finite() && eye[1] < surface.height).then_some(surface.height)
        }
    }
}

/// Upper bound on the height and the horizontal shift [`WaterBody::surface`] can answer, without
/// building an ocean frame when none is cached. An active ocean is the whole answer in open water;
/// with a shore field (`shoaled`) it blends into the shoaled swell (its own or the ocean's
/// stand-in), and a blend stays under the larger of the two, as in `WaterBody::bounds_on`.
fn plane_query_reach(body: &WaterBody, clock: &WaterClock, shoaled: bool) -> (f32, f32) {
    let grow = if shoaled { super::shore::SHOAL_MAX } else { 1.0 };
    let swell_reach = |swell: &super::swell::Swell| (swell.max_rise() * grow, swell.max_shift() * grow);
    let Some(ocean) = body.active_ocean() else {
        return body.active_swell().map_or((0.0, 0.0), swell_reach);
    };
    let (rise, shift) = match super::ocean::cached_query_frame(ocean, clock.seconds()) {
        Some(frame) => (frame.max_rise(), frame.max_shift()),
        None => {
            let tables = super::ocean::tables_for(ocean, super::ocean::OCEAN_QUERY_SIZE);
            (tables.rise_bound, tables.shift_bound)
        }
    };
    let (near_rise, near_shift) = if shoaled {
        body.fallback_swell()
            .map_or((0.0, 0.0), |swell| swell_reach(&swell))
    } else {
        (0.0, 0.0)
    };
    (rise.max(near_rise), shift.max(near_shift))
}

struct Pipelines {
    module: wgpu::ShaderModule,
    layout: wgpu::PipelineLayout,
    built: Vec<(wgpu::TextureFormat, wgpu::RenderPipeline)>,
    /// The underwater fog pipelines (ADR-2342), built on first use.
    fog: Vec<(wgpu::TextureFormat, wgpu::RenderPipeline)>,
    /// The water-surface depth and optics publisher pipeline (ADR-15783), built lazily when a
    /// consumer asks for [`LayerWaterSurface`].
    surface: Option<wgpu::RenderPipeline>,
    /// Depth-only lava pass (`fs_lava_depth`, ADR-16606). Built on the first lava frame.
    lava_depth: Option<wgpu::RenderPipeline>,
}

/// Viewport-sized water-surface depth and optics textures published for submerged effects
/// (ADR-15783). Allocated lazily only when an active consumer requests them.
struct WaterSurfaceTargets {
    size: [u32; 2],
    depth: wgpu::TextureView,
    optics: wgpu::TextureView,
}

impl WaterSurfaceTargets {
    fn new(device: &wgpu::Device, size: [u32; 2]) -> Self {
        let extent = wgpu::Extent3d {
            width: size[0].max(1),
            height: size[1].max(1),
            depth_or_array_layers: 1,
        };
        let depth = device
            .create_texture(&wgpu::TextureDescriptor {
                label: Some("water surface depth"),
                size: extent,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Depth32Float,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            })
            .create_view(&wgpu::TextureViewDescriptor::default());
        let optics = device
            .create_texture(&wgpu::TextureDescriptor {
                label: Some("water surface optics"),
                size: extent,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba16Float,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            })
            .create_view(&wgpu::TextureViewDescriptor::default());
        Self { size, depth, optics }
    }
}

impl Pipelines {
    /// The full-screen pass that fogs the scene for an eye under water.
    fn get_fog(
        &mut self,
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
    ) -> Option<wgpu::RenderPipeline> {
        if let Some((_, p)) = self.fog.iter().find(|(f, _)| *f == format) {
            return Some(p.clone());
        }
        let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let premult = wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::One,
            dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
            operation: wgpu::BlendOperation::Add,
        };
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("water underwater fog"),
            layout: Some(&self.layout),
            vertex: wgpu::VertexState {
                module: &self.module,
                entry_point: Some("vs_fog"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &self.module,
                entry_point: Some("fs_fog"),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState {
                        color: premult,
                        alpha: premult,
                    }),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: Some(wgpu::DepthStencilState {
                format: wgpu::TextureFormat::Depth32Float,
                depth_write_enabled: Some(false),
                depth_compare: Some(wgpu::CompareFunction::Always),
                stencil: wgpu::StencilState::default(),
                bias: wgpu::DepthBiasState::default(),
            }),
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: regia_render::pipeline_cache::cache_for(device).as_deref(),
        });
        if let Some(err) = regia_core::tasks::block_on(scope.pop()) {
            tracing::error!(target: "regia_terrain", "water fog pipeline for {format:?}: {err}");
            return None;
        }
        self.fog.push((format, pipeline.clone()));
        Some(pipeline)
    }

    fn get(&mut self, device: &wgpu::Device, format: wgpu::TextureFormat) -> Option<wgpu::RenderPipeline> {
        if let Some((_, p)) = self.built.iter().find(|(f, _)| *f == format) {
            return Some(p.clone());
        }
        let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let premult = wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::One,
            dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
            operation: wgpu::BlendOperation::Add,
        };
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("water bodies"),
            layout: Some(&self.layout),
            vertex: wgpu::VertexState {
                module: &self.module,
                entry_point: Some("vs_main"),
                buffers: &[Some(wgpu::VertexBufferLayout {
                    array_stride: size_of::<WaterVertex>() as u64,
                    step_mode: wgpu::VertexStepMode::Vertex,
                    attributes: &WaterVertex::ATTRIBUTES,
                })],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &self.module,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState {
                        color: premult,
                        alpha: premult,
                    }),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                cull_mode: None,
                ..Default::default()
            },
            // The pass's depth is the scene depth, read-only; the shader does its own depth test
            // so the wet band can darken banks in front of the surface.
            depth_stencil: Some(wgpu::DepthStencilState {
                format: wgpu::TextureFormat::Depth32Float,
                depth_write_enabled: Some(false),
                depth_compare: Some(wgpu::CompareFunction::Always),
                stencil: wgpu::StencilState::default(),
                bias: wgpu::DepthBiasState::default(),
            }),
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: regia_render::pipeline_cache::cache_for(device).as_deref(),
        });
        if let Some(err) = regia_core::tasks::block_on(scope.pop()) {
            tracing::error!(target: "regia_terrain", "water pipeline for {format:?}: {err}");
            return None;
        }
        self.built.push((format, pipeline.clone()));
        Some(pipeline)
    }

    /// The lightweight water-surface depth and optics pass (`fs_water_surface`, ADR-15783).
    fn get_surface(&mut self, device: &wgpu::Device) -> Option<wgpu::RenderPipeline> {
        if let Some(p) = &self.surface {
            return Some(p.clone());
        }
        let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("water surface depth+optics"),
            layout: Some(&self.layout),
            vertex: wgpu::VertexState {
                module: &self.module,
                entry_point: Some("vs_main"),
                buffers: &[Some(wgpu::VertexBufferLayout {
                    array_stride: size_of::<WaterVertex>() as u64,
                    step_mode: wgpu::VertexStepMode::Vertex,
                    attributes: &WaterVertex::ATTRIBUTES,
                })],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &self.module,
                entry_point: Some("fs_water_surface"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: wgpu::TextureFormat::Rgba16Float,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                cull_mode: None,
                ..Default::default()
            },
            depth_stencil: Some(wgpu::DepthStencilState {
                format: wgpu::TextureFormat::Depth32Float,
                depth_write_enabled: Some(true),
                depth_compare: Some(wgpu::CompareFunction::Less),
                stencil: wgpu::StencilState::default(),
                bias: wgpu::DepthBiasState::default(),
            }),
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: regia_render::pipeline_cache::cache_for(device).as_deref(),
        });
        if let Some(err) = regia_core::tasks::block_on(scope.pop()) {
            tracing::error!(target: "regia_terrain", "water surface pipeline: {err}");
            return None;
        }
        self.surface = Some(pipeline.clone());
        Some(pipeline)
    }

    /// Depth-only lava pipeline (`fs_lava_depth`, ADR-16606). No colour target. The scene depth
    /// attachment is `Depth32Float` with a less-equal test, so nearer geometry keeps its depth.
    fn get_lava_depth(&mut self, device: &wgpu::Device) -> Option<wgpu::RenderPipeline> {
        if let Some(p) = &self.lava_depth {
            return Some(p.clone());
        }
        let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("lava scene depth"),
            layout: Some(&self.layout),
            vertex: wgpu::VertexState {
                module: &self.module,
                entry_point: Some("vs_main"),
                buffers: &[Some(wgpu::VertexBufferLayout {
                    array_stride: size_of::<WaterVertex>() as u64,
                    step_mode: wgpu::VertexStepMode::Vertex,
                    attributes: &WaterVertex::ATTRIBUTES,
                })],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &self.module,
                entry_point: Some("fs_lava_depth"),
                targets: &[],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                cull_mode: None,
                ..Default::default()
            },
            depth_stencil: Some(wgpu::DepthStencilState {
                format: wgpu::TextureFormat::Depth32Float,
                depth_write_enabled: Some(true),
                depth_compare: Some(wgpu::CompareFunction::LessEqual),
                stencil: wgpu::StencilState::default(),
                bias: wgpu::DepthBiasState::default(),
            }),
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: regia_render::pipeline_cache::cache_for(device).as_deref(),
        });
        if let Some(err) = regia_core::tasks::block_on(scope.pop()) {
            tracing::error!(target: "regia_terrain", "lava depth pipeline: {err}");
            return None;
        }
        self.lava_depth = Some(pipeline.clone());
        Some(pipeline)
    }
}

/// Encodes a crest direction (a unit 2-vector, `[0, 0]` where none) as an angle in radians,
/// `atan2(dir.z, dir.x)`. Reserve the negative zero bit pattern for a missing
/// gradient. An easterly ray always gets positive zero, even for a negative zero z.
/// The shader reads the unfiltered channel's bits before interpolating directions.
fn encode_dir(dir: [f32; 2]) -> f32 {
    if dir == [0.0; 2] {
        return -0.0;
    }
    let angle = dir[1].atan2(dir[0]);
    if angle == 0.0 { 0.0 } else { angle }
}

/// Writes one shore field into an `Rgba32Float` layer of `w` by `h` texels: depth, distance,
/// travel time and the crest direction angle.
///
/// An inconsistent field stays at [`SHORE_DEEP`]. A consistent field is the rectangle
/// [`ShoreField::sample`] reads (`size[0]` by `size[1]`); samples past that prefix are not
/// texels. `texels` is `w * h` long.
fn fill_shore_layer(texels: &mut [[f32; 4]], w: u32, h: u32, field: &ShoreField) {
    debug_assert_eq!(texels.len(), w as usize * h as usize);
    texels.fill([SHORE_DEEP, SHORE_DEEP, 0.0, 0.0]);
    // An inconsistent hand-built field stays deep rather than aborting the upload.
    // `is_consistent` allows arrays longer than the declared rectangle. The tail is not
    // part of the field [`ShoreField::sample`] reads, and walking it indexes past the layer.
    if field.is_consistent() {
        let fw = field.size[0] as usize;
        let rows = (field.size[1] as usize).min(h as usize);
        let cols = fw.min(w as usize);
        for (j, ((depth, distance), (time, dir))) in field
            .depth
            .chunks(fw)
            .zip(field.distance.chunks(fw))
            .zip(field.travel_time.chunks(fw).zip(field.travel_dir.chunks(fw)))
            .take(rows)
            .enumerate()
        {
            for (i, ((d, s), (t, n))) in depth
                .iter()
                .zip(distance)
                .zip(time.iter().zip(dir))
                .take(cols)
                .enumerate()
            {
                texels[j * w as usize + i] = [*d, *s, *t, encode_dir(*n)];
            }
        }
    }
}

/// Width and height of the shore texture: the largest consistent field, at least 1 and at most
/// `max_dim` (the device's 2D limit). An inconsistent field stays deep ([`fill_shore_layer`]),
/// so its declared size must not size the texture; a hand-built field wider than the device
/// limit is cut to it rather than failing texture validation, which is fatal.
fn shore_texture_dims(fields: &[Arc<ShoreField>], max_dim: u32) -> (u32, u32) {
    let consistent = || fields.iter().filter(|f| f.is_consistent());
    let max_dim = max_dim.max(1);
    let w = consistent().map(|f| f.size[0]).max().unwrap_or(1);
    let h = consistent().map(|f| f.size[1]).max().unwrap_or(1);
    (w.clamp(1, max_dim), h.clamp(1, max_dim))
}

/// The GPU copy of the frame's shore fields (binding 9 and 10).
struct ShoreGpu {
    buffer: wgpu::Buffer,
    view: wgpu::TextureView,
    /// The fields in the texture, in layer order.
    fields: Vec<Arc<ShoreField>>,
    /// Each body's field as the host set it (same order as `bodies`).
    per_body: Vec<Option<Arc<ShoreField>>>,
    /// Bumped whenever `view` is replaced (the bind group is rebuilt).
    generation: u64,
    /// Texels in the texture (all layers).
    texels: u64,
}

impl ShoreGpu {
    fn new(device: &wgpu::Device, queue: &wgpu::Queue) -> Self {
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("water shore"),
            size: (16 * SHORE_BUFFER_ROWS) as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        queue.write_buffer(&buffer, 0, bytemuck::cast_slice(&[[0.0f32; 4]; SHORE_VEC4S]));
        let (view, texels) = Self::texture(device, queue, &[]);
        Self {
            buffer,
            view,
            fields: Vec::new(),
            per_body: Vec::new(),
            generation: 0,
            texels,
        }
    }

    /// One `Rgba32Float` layer per field (depth, distance, travel time, crest direction angle),
    /// sized to the largest field; a 1 × 1 stand-in without fields.
    fn texture(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        fields: &[Arc<ShoreField>],
    ) -> (wgpu::TextureView, u64) {
        let (w, h) = shore_texture_dims(fields, device.limits().max_texture_dimension_2d);
        let layers = fields.len().max(1) as u32;
        let size = wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: layers,
        };
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("water shore fields"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba32Float,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let mut texels = vec![[0.0f32; 4]; w as usize * h as usize];
        for (layer, field) in fields.iter().enumerate() {
            fill_shore_layer(&mut texels, w, h, field);
            queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d {
                        x: 0,
                        y: 0,
                        z: layer as u32,
                    },
                    aspect: wgpu::TextureAspect::All,
                },
                bytemuck::cast_slice(&texels),
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(16 * w),
                    rows_per_image: Some(h),
                },
                wgpu::Extent3d {
                    width: w,
                    height: h,
                    depth_or_array_layers: 1,
                },
            );
        }
        let view = texture.create_view(&wgpu::TextureViewDescriptor {
            dimension: Some(wgpu::TextureViewDimension::D2Array),
            ..Default::default()
        });
        (view, u64::from(w) * u64::from(h) * u64::from(layers))
    }

    fn upload(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, fields: &[Arc<ShoreField>]) {
        let (view, texels) = Self::texture(device, queue, fields);
        self.view = view;
        self.texels = texels;
        self.fields = fields.to_vec();
        self.generation = self.generation.wrapping_add(1);
    }
}

/// Two timestamps around some passes, and their way back to the CPU.
struct PassTimer {
    queries: wgpu::QuerySet,
    resolve: wgpu::Buffer,
    readback: wgpu::Buffer,
}

impl PassTimer {
    fn new(device: &wgpu::Device) -> Self {
        let queries = device.create_query_set(&wgpu::QuerySetDescriptor {
            label: Some("water timestamps"),
            ty: wgpu::QueryType::Timestamp,
            count: 2,
        });
        let buffer = |label: &str, usage| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: 16,
                usage,
                mapped_at_creation: false,
            })
        };
        Self {
            queries,
            resolve: buffer(
                "water timestamp resolve",
                wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
            ),
            readback: buffer(
                "water timestamp readback",
                wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            ),
        }
    }

    /// Submits `encoder`, waits for it and answers the milliseconds between the two timestamps.
    fn finish(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        mut encoder: wgpu::CommandEncoder,
    ) -> Result<f32, RenderError> {
        encoder.resolve_query_set(&self.queries, 0..2, &self.resolve, 0);
        encoder.copy_buffer_to_buffer(&self.resolve, 0, &self.readback, 0, 16);
        queue.submit([encoder.finish()]);
        let (tx, rx) = std::sync::mpsc::channel();
        self.readback
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| {
                let _ = tx.send(result);
            });
        device
            .poll(wgpu::PollType::wait_indefinitely())
            .map_err(RenderError::Poll)?;
        rx.recv()
            .map_err(|_| RenderError::Readback("map callback dropped".into()))?
            .map_err(|e| RenderError::Readback(e.to_string()))?;
        let ticks = {
            let mapped = self
                .readback
                .slice(..)
                .get_mapped_range()
                .map_err(|e| RenderError::Readback(e.to_string()))?;
            let first = u64::from_le_bytes(mapped[0..8].try_into().unwrap_or_default());
            let last = u64::from_le_bytes(mapped[8..16].try_into().unwrap_or_default());
            last.saturating_sub(first)
        };
        self.readback.unmap();
        Ok(ticks as f32 * queue.get_timestamp_period() * 1.0e-6)
    }
}

/// The GPU state behind [`WaterRenderer`].
struct WaterGpu {
    device: wgpu::Device,
    queue: wgpu::Queue,
    bind_layout: wgpu::BindGroupLayout,
    pipelines: Pipelines,
    frame_buffer: wgpu::Buffer,
    bodies_buffer: wgpu::Buffer,
    obstacles_buffer: wgpu::Buffer,
    swell_buffer: wgpu::Buffer,
    ocean: OceanGpu,
    /// The caustic tile and shaft passes (ADR-2432).
    caustics: CausticsGpu,
    /// The tier the bodies' uniform was written for (caustics are tier gated).
    uniform_tier: Option<WaterTier>,
    /// The switch of [`WaterRenderer::set_ocean_draw`].
    ocean_draw: bool,
    /// The switch of [`WaterRenderer::set_shore_refraction`] (ADR-16308 § 4; off by default).
    shore_refraction: bool,
    wakes: super::WakeField,
    /// The frame renderer's camera-cut count last seen ([`WaterRenderer::set_camera_cuts`]).
    camera_cuts: Option<u64>,
    /// Per body of [`WaterRenderer::set_bodies`], whether the last evolve drew its FFT ocean.
    oceans_drawn: Vec<bool>,
    ring_vertex_buffer: Option<wgpu::Buffer>,
    ring_index_buffer: Option<wgpu::Buffer>,
    ring_index_count: u32,
    /// The chunks of one body's copy of the grid, and its index count.
    ring_chunks: Vec<RingChunk>,
    ring_body_indices: u32,
    /// Index ranges the last frame draws (the ring mesh after frustum culling).
    ring_draws: Vec<std::ops::Range<u32>>,
    /// Cull the ring grid by the camera's frustum (off by default; ADR-2342).
    ring_culling: bool,
    /// The grid and swell bodies the ring buffers were built for.
    ring_key: Option<RingKey>,
    /// Wave uniforms include lakes. Only rectangular planes draw a camera-centered grid.
    swell_slots: Vec<(u32, usize)>,
    ring_slots: Vec<(u32, usize)>,
    /// Swell uniform scratch, filled in place each frame.
    swell_packed: Vec<[f32; 4]>,
    /// Frustum boxes for the swell planes, reused each frame.
    cull_bodies: Vec<CullBody>,
    /// The outdoors the next view sees from inside a cell ([`TranslucentLayer::set_outdoor_portals`],
    /// ADR-8843), and the same moved into the bodies' world space.
    portals: regia_render::viscells::OutdoorPortals,
    portals_world: regia_render::viscells::OutdoorPortals,
    /// The frame's eye is inside a cell: cull through `portals_world`.
    portal_restricted: bool,
    /// Each mesh body's index range and vertex box, in draw order.
    mesh_bodies: Vec<(std::ops::Range<u32>, [f32; 3], [f32; 3])>,
    /// The mesh index ranges the last frame draws (every body, or the admitted ones).
    mesh_draws: Vec<std::ops::Range<u32>>,
    vertex_buffer: Option<wgpu::Buffer>,
    index_buffer: Option<wgpu::Buffer>,
    index_count: u32,
    ripple: wgpu::TextureView,
    ripple_sampler: wgpu::Sampler,
    /// Contact-ripple slopes, `Rgba16Float`, camera-centred (ADR-16548). The view is stable.
    contact_tex: wgpu::Texture,
    contact_view: wgpu::TextureView,
    /// Sprites copied from [`ContactRippleField`] for the next `simulate`.
    contact_stamps: Vec<ContactStamp>,
    clamp_sampler: wgpu::Sampler,
    stand_in_scene: wgpu::TextureView,
    depth: Option<wgpu::TextureView>,
    scene: Option<wgpu::TextureView>,
    bind_group: Option<(
        wgpu::BindGroup,
        wgpu::TextureView,
        Option<wgpu::TextureView>,
        u64,
        u64,
    )>,
    /// The bodies as the host set them.
    source: Vec<WaterBody>,
    /// The bodies as drawn: an ocean without a swell carries its stand-in.
    bodies: Vec<WaterBody>,
    /// Each body's mesh slot (same order as `bodies`).
    slots: Vec<Option<u32>>,
    shore: ShoreGpu,
    obstacles: Vec<WaterObstacle>,
    clock: WaterClock,
    tier: WaterTier,
    sky: Option<WaterSky>,
    ambient_lux: f32,
    enabled: bool,
    debug: WaterDebug,
    /// This frame composites (decided in `simulate`).
    composite: bool,
    /// `simulate` ran with a depth view this frame and something is drawn.
    armed: bool,
    /// The local origin in the bodies' space (spec 78 § 12.2): zero until a floating-origin rebase.
    origin_offset: [f32; 3],
    /// The world displacement field this frame (ADR-16462): its shader rows and the field the
    /// eye's underwater test samples.
    world_rows: crate::WorldRows,
    world_field: crate::WorldField,
    /// Plane-body cell size the world field asks for (`None` at rest: the [`PLANE_GRID`] mesh).
    ///
    /// [`PLANE_GRID`]: super::mesh::PLANE_GRID
    plane_cell: Option<f32>,
    /// Plane-body cell size the uploaded mesh was built with.
    built_plane_cell: Option<f32>,
    last_uniform: Option<FrameUniform>,
    stats: WaterFrameStats,
    /// The underwater view is on (ADR-2342; off by default).
    underwater: bool,
    /// When `true`, the D3 `UnderwaterMediumGpu` BeforePost pass owns the in-water fog and split
    /// waterline meniscus, so `water_body.wgsl::fs_fog` is skipped to prevent double-fogging
    /// while `underside` (Snell's window + TIR) and caustics/shafts stay active (ADR-16507).
    external_medium: bool,
    /// Each ring snaps on its own lattice (ADR-2342; off by default).
    ring_snap: bool,
    /// Time the water draw every this many frames (0 = never, the default).
    timing_every: u32,
    /// Frames since the last timed draw.
    timing_frames: u32,
    /// The frame's tile list, atlas and extra lights (ADR-10495).
    receive: super::receive::LightReceive,
    /// The render pipelines' group 2 layout (the tile list and the atlas).
    receive_layout: wgpu::BindGroupLayout,
    /// The group 2 built for `(receive.generation, planar_generation, fog_generation)`.
    receive_group: Option<((u64, u64, u64), wgpu::BindGroup)>,
    /// One zeroed tile and a 1 x 1 far-plane texel, bound until a frame binds its own.
    receive_stand_in: (wgpu::Buffer, wgpu::TextureView),
    /// The fragment stage reads the tile list (else the shader's private stand-in).
    fragment_storage: bool,
    /// The planar reflection bound for this frame's camera (ADR-14835): its color and inputs.
    planar: Option<(wgpu::TextureView, PlanarInputs)>,
    /// Calls that changed the bound planar reflection's view (group 2 is rebuilt on the next draw).
    planar_generation: u64,
    /// A 1 x 1 texel bound at group 2 binding 18 until a frame binds a planar reflection.
    planar_stand_in: wgpu::TextureView,
    /// Forward and outdoor fog bound for this frame (ADR-15783).
    fog: Option<FogBound>,
    /// Calls that changed the bound outdoor fog views (group 2 is rebuilt on the next draw).
    fog_generation: u64,
    /// 1 x 1 `Rgba16Float` clear-air texel `(0, 0, 0, 1)` bound at bindings 19 and 20 when off.
    fog_stand_in: wgpu::TextureView,
    /// Whether an active consumer asked for [`LayerWaterSurface`] this frame (ADR-15783).
    publish_water_surface: bool,
    /// Cached viewport-sized depth + optics targets for [`LayerWaterSurface`].
    surface_targets: Option<WaterSurfaceTargets>,
    /// Most recent published [`LayerWaterSurface`] from `simulate`.
    published_surface: Option<LayerWaterSurface>,
    /// Optional shallow-water swash solver and renderer (ADR-16505; allocated only when enabled).
    swash: Option<super::swash_gpu::SwashGpu>,
    /// Whether the swash pass is active.
    swash_enabled: bool,
    /// Pause stepping the swash solver while keeping the current sheet visible.
    swash_paused: bool,
    /// World area that the shallow-water window owns. The swash strip is not drawn there.
    swash_owned: Option<[f32; 4]>,
    /// Most recent swash draw uniform prepared during `simulate`.
    swash_draw: Option<super::swash_gpu::SwashDrawUniform>,
    /// Cached `@group(1)` scene/depth/ripple bind group for `water_swash_draw.wgsl`.
    swash_scene_group: Option<(wgpu::BindGroup, wgpu::TextureView, Option<wgpu::TextureView>)>,
    /// 1×1 depth bound in place of the scene depth while `fs_lava_depth` writes that attachment.
    lava_depth_view: wgpu::TextureView,
    /// Bind group for the lava depth pass, keyed by shore and ocean generation.
    lava_bind: Option<(wgpu::BindGroup, u64, u64)>,
    /// `simulate` armed a frame that draws at least one lava body. `record` does not clear it.
    lava_drawn: bool,
    /// Blend valid SSR hits over planar reflections (`true`, default, ADR-15932) or let planar
    /// replace SSR directly (`false`).
    planar_ssr_blend: bool,
    /// The shallow-water window's draw (spec 148 § 13); `None` while it is not drawn.
    shallow: Option<ShallowDraw>,
}

impl WaterGpu {
    fn new(device: &RenderDevice) -> Self {
        let d = &device.device;
        let entries = bind_layout_entries();
        let bind_layout = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("water bodies layout"),
            entries: &entries,
        });
        // ADR-10495: without fragment storage the tile list is the shader's private stand-in.
        let fragment_storage = super::receive::fragment_storage(&d.limits());
        let source = super::receive::shader_source(SHADER, fragment_storage);
        let module = d.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("water_body.wgsl"),
            source: regia_render::wgsl_source(&source),
        });
        let caustics = CausticsGpu::new(d, &device.queue, module.clone(), fragment_storage);
        let receive_layout = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("water light shadows layout"),
            entries: &super::receive::layout_entries(fragment_storage),
        });
        let layout = d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("water bodies pipeline layout"),
            bind_group_layouts: &[
                Some(&bind_layout),
                Some(&caustics.layout_g1),
                Some(&receive_layout),
            ],
            immediate_size: 0,
        });
        let receive_stand_in = receive_stand_ins(device);
        let swell_buffer = d.create_buffer(&wgpu::BufferDescriptor {
            label: Some("water swell"),
            size: (16 * SWELL_VEC4S) as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        // Zeroed: no body is a swell plane until `prepare_swell` says so.
        device.queue.write_buffer(
            &swell_buffer,
            0,
            bytemuck::cast_slice(&[[0.0f32; 4]; SWELL_VEC4S]),
        );
        let buffer = |label: &'static str, size: usize| {
            d.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: size as u64,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        };
        let frame_buffer = buffer("water frame", size_of::<FrameUniform>());
        let bodies_buffer = buffer("water bodies", size_of::<BodyUniform>() * MAX_BODIES);
        let obstacles_buffer = buffer("water obstacles", 16 * MAX_OBSTACLES);
        let levels = ripple_levels();
        let ripple_tex = d.create_texture(&wgpu::TextureDescriptor {
            label: Some("water ripple map"),
            size: wgpu::Extent3d {
                width: RIPPLE_MAP_SIZE,
                height: RIPPLE_MAP_SIZE,
                depth_or_array_layers: 1,
            },
            mip_level_count: levels.len() as u32,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        for (level, data) in levels.iter().enumerate() {
            device.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &ripple_tex,
                    mip_level: level as u32,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                &data.texels,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(data.size * 4),
                    rows_per_image: Some(data.size),
                },
                wgpu::Extent3d {
                    width: data.size,
                    height: data.size,
                    depth_or_array_layers: 1,
                },
            );
        }
        let ripple = ripple_tex.create_view(&wgpu::TextureViewDescriptor::default());
        let contact_tex = d.create_texture(&wgpu::TextureDescriptor {
            label: Some("water contact ripples"),
            size: wgpu::Extent3d {
                width: CONTACT_MAP_SIZE,
                height: CONTACT_MAP_SIZE,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba16Float,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let contact_bytes = (CONTACT_MAP_SIZE * CONTACT_MAP_SIZE * 8) as usize;
        device.queue.write_texture(
            contact_tex.as_image_copy(),
            &vec![0u8; contact_bytes],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(CONTACT_MAP_SIZE * 8),
                rows_per_image: Some(CONTACT_MAP_SIZE),
            },
            wgpu::Extent3d {
                width: CONTACT_MAP_SIZE,
                height: CONTACT_MAP_SIZE,
                depth_or_array_layers: 1,
            },
        );
        let contact_view = contact_tex.create_view(&wgpu::TextureViewDescriptor::default());
        let ripple_sampler = d.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("water ripple sampler"),
            address_mode_u: wgpu::AddressMode::Repeat,
            address_mode_v: wgpu::AddressMode::Repeat,
            address_mode_w: wgpu::AddressMode::Repeat,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Linear,
            anisotropy_clamp: 8,
            ..Default::default()
        });
        let clamp_sampler = d.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("water scene sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });
        let stand_in = d.create_texture(&wgpu::TextureDescriptor {
            label: Some("water scene stand-in"),
            size: wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba16Float,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        device.queue.write_texture(
            stand_in.as_image_copy(),
            &[0u8; 8],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(8),
                rows_per_image: Some(1),
            },
            wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
        );
        let lava_depth_tex = d.create_texture(&wgpu::TextureDescriptor {
            label: Some("lava depth stand-in"),
            size: wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Depth32Float,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let lava_depth_view = lava_depth_tex.create_view(&wgpu::TextureViewDescriptor::default());
        {
            let mut encoder = d.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("lava depth stand-in"),
            });
            {
                let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("lava depth stand-in"),
                    color_attachments: &[],
                    depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                        view: &lava_depth_view,
                        depth_ops: Some(wgpu::Operations {
                            load: wgpu::LoadOp::Clear(1.0),
                            store: wgpu::StoreOp::Store,
                        }),
                        stencil_ops: None,
                    }),
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
            }
            device.queue.submit([encoder.finish()]);
        }
        let shore = ShoreGpu::new(d, &device.queue);
        let ocean = OceanGpu::new(d, &device.queue);
        Self {
            device: d.clone(),
            queue: device.queue.clone(),
            bind_layout,
            pipelines: Pipelines {
                module,
                layout,
                built: Vec::new(),
                fog: Vec::new(),
                surface: None,
                lava_depth: None,
            },
            frame_buffer,
            bodies_buffer,
            obstacles_buffer,
            swell_buffer,
            ocean,
            caustics,
            uniform_tier: None,
            ocean_draw: true,
            shore_refraction: false,
            wakes: super::WakeField::default(),
            camera_cuts: None,
            oceans_drawn: Vec::new(),
            ring_vertex_buffer: None,
            ring_index_buffer: None,
            ring_index_count: 0,
            ring_chunks: Vec::new(),
            ring_body_indices: 0,
            ring_draws: Vec::new(),
            ring_culling: false,
            ring_key: None,
            swell_slots: Vec::new(),
            ring_slots: Vec::new(),
            swell_packed: Vec::new(),
            cull_bodies: Vec::new(),
            portals: regia_render::viscells::OutdoorPortals::default(),
            portals_world: regia_render::viscells::OutdoorPortals::default(),
            portal_restricted: false,
            mesh_bodies: Vec::new(),
            mesh_draws: Vec::new(),
            vertex_buffer: None,
            index_buffer: None,
            index_count: 0,
            ripple,
            ripple_sampler,
            contact_tex,
            contact_view,
            contact_stamps: Vec::new(),
            clamp_sampler,
            stand_in_scene: stand_in.create_view(&wgpu::TextureViewDescriptor::default()),
            depth: None,
            scene: None,
            slots: Vec::new(),
            shore,
            bind_group: None,
            source: Vec::new(),
            bodies: Vec::new(),
            obstacles: Vec::new(),
            clock: WaterClock::default(),
            tier: WaterTier::High,
            sky: None,
            ambient_lux: DEFAULT_AMBIENT_LUX,
            enabled: true,
            debug: WaterDebug::Off,
            composite: false,
            armed: false,
            origin_offset: [0.0; 3],
            world_rows: crate::WorldRows::default(),
            world_field: crate::WorldField::default(),
            plane_cell: None,
            built_plane_cell: None,
            last_uniform: None,
            stats: WaterFrameStats {
                gpu_ms_supported: device.device.features().contains(wgpu::Features::TIMESTAMP_QUERY),
                ..WaterFrameStats::default()
            },
            underwater: false,
            external_medium: false,
            ring_snap: false,
            timing_every: 0,
            timing_frames: 0,
            receive: super::receive::LightReceive::default(),
            receive_layout,
            receive_group: None,
            receive_stand_in,
            fragment_storage,
            planar: None,
            planar_generation: 0,
            planar_stand_in: planar_stand_in(device),
            fog: None,
            fog_generation: 0,
            fog_stand_in: fog_stand_in(device),
            publish_water_surface: false,
            surface_targets: None,
            published_surface: None,
            swash: None,
            swash_enabled: false,
            swash_paused: false,
            swash_owned: None,
            swash_draw: None,
            swash_scene_group: None,
            lava_depth_view,
            lava_bind: None,
            lava_drawn: false,
            planar_ssr_blend: true,
            shallow: None,
        }
    }

    /// The render pipelines' group 2: the bound tile list, atlas, planar reflection and outdoor
    /// aerial/froxel fog textures, or the stand-ins.
    fn receive_group(&mut self) -> wgpu::BindGroup {
        let generation = (
            self.receive.generation,
            self.planar_generation,
            self.fog_generation,
        );
        if let Some((g, group)) = &self.receive_group
            && *g == generation
        {
            return group.clone();
        }
        let (tiles, atlas) = self
            .receive
            .bound
            .as_ref()
            .map_or((&self.receive_stand_in.0, &self.receive_stand_in.1), |(t, a)| {
                (t, a)
            });
        let aerial = self
            .fog
            .as_ref()
            .and_then(|f| f.aerial.as_ref())
            .unwrap_or(&self.fog_stand_in);
        let froxel = self
            .fog
            .as_ref()
            .and_then(|f| f.froxel.as_ref())
            .unwrap_or(&self.fog_stand_in);
        let mut entries = Vec::with_capacity(5);
        if self.fragment_storage {
            entries.push(wgpu::BindGroupEntry {
                binding: 16,
                resource: tiles.as_entire_binding(),
            });
        }
        entries.push(wgpu::BindGroupEntry {
            binding: 17,
            resource: wgpu::BindingResource::TextureView(atlas),
        });
        entries.push(wgpu::BindGroupEntry {
            binding: super::receive::PLANAR_BINDING,
            resource: wgpu::BindingResource::TextureView(
                self.planar
                    .as_ref()
                    .map_or(&self.planar_stand_in, |(view, _)| view),
            ),
        });
        entries.push(wgpu::BindGroupEntry {
            binding: super::receive::AERIAL_LUT_BINDING,
            resource: wgpu::BindingResource::TextureView(aerial),
        });
        entries.push(wgpu::BindGroupEntry {
            binding: super::receive::FROXEL_FOG_BINDING,
            resource: wgpu::BindingResource::TextureView(froxel),
        });
        let group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("water light shadows bind"),
            layout: &self.receive_layout,
            entries: &entries,
        });
        self.receive_group = Some((generation, group.clone()));
        group
    }

    /// Takes the frame's distance fog and outdoor aerial/froxel views (ADR-15783). Group 2 is
    /// rebuilt only when the bound outdoor texture views change.
    fn take_fog(&mut self, fog: Option<&LayerFog<'_>>) {
        let next = fog.map(|f| FogBound {
            inputs: FogInputs {
                params: f.params,
                color: f.color,
                fog_exposure: f.fog_exposure,
                sky_scale: f.sky_scale,
                aerial_on: f.aerial_lut.is_some(),
                froxel_on: f.froxel_fog.is_some(),
                froxel_grid: f.froxel_grid,
                froxel_range: f.froxel_range,
            },
            aerial: f.aerial_lut.cloned(),
            froxel: f.froxel_fog.cloned(),
        });
        let same_views = match (&self.fog, &next) {
            (Some(a), Some(b)) => a.aerial == b.aerial && a.froxel == b.froxel,
            (None, None) => true,
            _ => false,
        };
        if !same_views {
            self.fog_generation = self.fog_generation.wrapping_add(1);
        }
        self.fog = next;
    }

    /// Takes the frame's planar reflection (`None`: none for this camera, back to the stand-in).
    /// Group 2 is rebuilt only when the bound view changes.
    fn take_planar(&mut self, reflection: Option<&LayerPlanarReflection<'_>>) {
        let next = reflection.map(|r| {
            (
                r.view.clone(),
                PlanarInputs {
                    clip_from_world: r.clip_from_world,
                    plane: r.plane,
                    slots: 0,
                },
            )
        });
        let same_view = match (&self.planar, &next) {
            (Some((a, _)), Some((b, _))) => a == b,
            (None, None) => true,
            _ => false,
        };
        if !same_view {
            self.planar_generation = self.planar_generation.wrapping_add(1);
        }
        self.planar = next;
    }

    fn set_bodies(&mut self, bodies: &[&WaterBody]) {
        let same = bodies.len() == self.source.len() && bodies.iter().zip(&self.source).all(|(a, b)| *a == b);
        if same && self.plane_cell == self.built_plane_cell {
            return;
        }
        let _span = tracing::info_span!("water_upload").entered();
        if !same {
            // Lingering foam belongs to the bodies it was made on (ADR-2843).
            self.ocean.reset_history();
            self.source = bodies.iter().map(|b| (*b).clone()).collect();
        }
        self.built_plane_cell = self.plane_cell;
        // An ocean without a swell draws on the ring grid with its stand-in.
        let drawn: Vec<WaterBody> = self
            .source
            .iter()
            .map(|b| {
                let mut drawn = b.clone();
                if b.active_ocean().is_some() {
                    drawn.swell = b.fallback_swell().map(std::borrow::Cow::into_owned);
                }
                drawn
            })
            .collect();
        let refs: Vec<&WaterBody> = drawn.iter().collect();
        let bodies = refs.as_slice();
        let (mesh, slots) = build_mesh_with_plane_cell(bodies, self.plane_cell);
        let mut obstacles = Vec::new();
        for (body, slot) in bodies.iter().zip(&slots) {
            if slot.is_some() {
                obstacles.extend_from_slice(&body.obstacles);
            }
        }
        self.bodies = bodies.iter().map(|b| (*b).clone()).collect();
        self.slots = slots.clone();
        self.upload_body_uniforms();
        self.swell_slots = slots
            .iter()
            .enumerate()
            .filter_map(|(i, slot)| {
                slot.filter(|_| self.bodies[i].active_swell().is_some())
                    .map(|s| (s, i))
            })
            .collect();
        self.ring_slots.clear();
        self.ring_slots.extend(
            self.swell_slots
                .iter()
                .copied()
                .filter(|(_, index)| matches!(self.bodies[*index].shape, WaterShape::Plane { .. })),
        );
        self.ring_key = None;
        self.stats.swell_bodies = self.swell_slots.len() as u32;
        self.obstacles = obstacles;
        self.index_count = mesh.indices.len() as u32;
        self.mesh_bodies = mesh_body_ranges(&mesh, &self.bodies, &self.slots);
        self.stats.bodies = slots.iter().flatten().count() as u32;
        self.stats.vertices = mesh.vertices.len() as u32;
        self.stats.triangles = self.index_count / 3;
        if mesh.indices.is_empty() {
            self.vertex_buffer = None;
            self.index_buffer = None;
            return;
        }
        let vb_bytes: &[u8] = bytemuck::cast_slice(&mesh.vertices);
        let ib_bytes: &[u8] = bytemuck::cast_slice(&mesh.indices);
        let fits = |b: &Option<wgpu::Buffer>, n: usize| b.as_ref().is_some_and(|b| b.size() >= n as u64);
        if !fits(&self.vertex_buffer, vb_bytes.len()) {
            self.vertex_buffer = Some(self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("water vertices"),
                size: (vb_bytes.len() as u64).next_power_of_two(),
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }));
        }
        if !fits(&self.index_buffer, ib_bytes.len()) {
            self.index_buffer = Some(self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("water indices"),
                size: (ib_bytes.len() as u64).next_power_of_two(),
                usage: wgpu::BufferUsages::INDEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }));
        }
        if let (Some(vb), Some(ib)) = (&self.vertex_buffer, &self.index_buffer) {
            self.queue.write_buffer(vb, 0, vb_bytes);
            self.queue.write_buffer(ib, 0, ib_bytes);
        }
    }

    /// The costliest tier a drawn body draws at under the plugin's tier ([`WaterBody::drawn_tier`],
    /// ADR-14609): the frame-wide work (ring grid, ocean maps, obstacle list) follows it.
    fn frame_tier(&self) -> WaterTier {
        self.bodies
            .iter()
            .zip(&self.slots)
            .filter(|(_, slot)| slot.is_some())
            .map(|(body, _)| body.drawn_tier(self.tier))
            .fold(self.tier, WaterTier::max)
    }

    /// Writes the bodies' uniform for the current tier (caustics are gated by it).
    fn upload_body_uniforms(&mut self) {
        let mut uniforms = [BodyUniform::zeroed(); MAX_BODIES];
        for (body, slot) in self.bodies.iter().zip(&self.slots) {
            if let Some(slot) = slot {
                uniforms[*slot as usize] = BodyUniform::of(body, self.tier);
            }
        }
        self.queue
            .write_buffer(&self.bodies_buffer, 0, bytemuck::cast_slice(&uniforms));
        self.uniform_tier = Some(self.tier);
    }

    /// Records the caustic tile pass and, under a surface whose body asks for them, the shaft
    /// pass (ADR-2432). Nothing is recorded, and nothing is created, while no body has caustics
    /// on at this tier.
    fn simulate_caustics(
        &mut self,
        depth: &wgpu::TextureView,
        camera: &LayerCamera,
        encoder: &mut wgpu::CommandEncoder,
        underwater: Option<(u32, f32)>,
    ) {
        self.caustics.stats.bodies = 0;
        self.caustics.stats.shafts_drawn = false;
        self.caustics.stats.from_above = false;
        let mut first: Option<&WaterCaustics> = None;
        // Steps, accumulate, and the body seen from above (slot, level).
        type ShaftPick = (u32, bool, Option<(u32, f32)>);
        let mut shafts: Option<ShaftPick> = None;
        for (body, slot) in self.bodies.iter().zip(&self.slots) {
            let Some(slot) = slot else { continue };
            let c = &body.look.caustics;
            if !c.active_at(body.drawn_tier(self.tier)) || body.look.is_lava() {
                continue;
            }
            self.caustics.stats.bodies += 1;
            first.get_or_insert(c);
            if c.shaft_steps == 0 {
                continue;
            }
            match underwater {
                Some((s, _)) if s == *slot => shafts = Some((c.shaft_steps, c.shaft_accumulate, None)),
                // Seen from above (ADR-3251, opt in): the first level body below the eye that asks.
                None if shafts.is_none() && c.shafts_from_above => {
                    let level = match &body.shape {
                        WaterShape::Plane { center, .. } => Some(center[1]),
                        WaterShape::Outline { level, .. } => Some(*level),
                        WaterShape::Ribbon { .. } | WaterShape::Mesh { .. } => None,
                    };
                    if let Some(level) = level
                        && level < camera.eye[1]
                    {
                        shafts = Some((c.shaft_steps, c.shaft_accumulate, Some((*slot, level))));
                    }
                }
                _ => {}
            }
        }
        let Some(first) = first else {
            self.caustics.no_shafts();
            return;
        };
        let sun =
            regia_core::glam::Vec3::from_array(camera.sun_direction).normalize_or(regia_core::glam::Vec3::Y);
        let sun_lit = sun.y >= 0.02 && camera.sun_illuminance.is_finite() && camera.sun_illuminance > 0.0;
        let mut extra_dirs: [Option<[f32; 3]>; MAX_EXTRA_DIRECTIONAL] = [None; MAX_EXTRA_DIRECTIONAL];
        let mut any_extra = false;
        for (slot, pair) in self.receive.rows.as_chunks::<2>().0.iter().enumerate() {
            let dir = pair[0];
            let colour = pair[1];
            let finite = dir.iter().chain(&colour).all(|v| v.is_finite());
            let bright = colour[..3].iter().any(|c| *c > 0.0);
            if dir[3] > 0.5 && finite && bright {
                let d = regia_core::glam::Vec3::new(-dir[0], -dir[1], -dir[2]);
                let len = d.length();
                if len > 0.0 {
                    let l = d / len;
                    if l.y >= 0.02 {
                        extra_dirs[slot] = Some(l.to_array());
                        any_extra = true;
                    }
                }
            }
        }
        if !sun_lit && !any_extra {
            self.caustics.no_shafts();
            return;
        }
        let group0 = self.caustics.compute_group0(
            &self.frame_buffer,
            &self.bodies_buffer,
            depth,
            &self.ripple_sampler,
        );
        if sun_lit {
            let params = caustics::tile_params(&self.clock, first.speed, sun.to_array());
            self.caustics.record_tile(encoder, &group0, &self.ripple, &params);
        }
        for (slot, dir) in extra_dirs.iter().enumerate() {
            if let Some(to_light) = dir {
                let params = caustics::tile_params(&self.clock, first.speed, *to_light);
                self.caustics
                    .record_extra_tile(slot, encoder, &group0, &self.ripple, &params);
            }
        }
        let (recv_tiles, recv_atlas) = self
            .receive
            .bound
            .as_ref()
            .map_or((&self.receive_stand_in.0, &self.receive_stand_in.1), |(t, a)| {
                (t, a)
            });
        match shafts {
            Some((steps, accumulate, from_above)) => {
                let shaft = ShaftFrame {
                    viewport: [camera.width, camera.height],
                    steps,
                    accumulate,
                    from_above,
                    view_proj: camera_view_proj(camera).to_cols_array_2d(),
                };
                self.caustics
                    .record_shafts(encoder, &group0, &shaft, recv_tiles, recv_atlas);
                self.caustics.stats.shafts_drawn = true;
            }
            None => self.caustics.no_shafts(),
        }
    }

    fn bind_group(&mut self) -> Option<wgpu::BindGroup> {
        let depth = self.depth.clone()?;
        let scene = if self.composite { self.scene.clone() } else { None };
        if let Some((group, d, s, g, o)) = &self.bind_group
            && *d == depth
            && *s == scene
            && *g == self.shore.generation
            && *o == self.ocean.generation
        {
            return Some(group.clone());
        }
        let scene_view = scene.as_ref().unwrap_or(&self.stand_in_scene);
        let group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("water bodies bind"),
            layout: &self.bind_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: self.frame_buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: self.bodies_buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: self.obstacles_buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::TextureView(&depth),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: wgpu::BindingResource::TextureView(scene_view),
                },
                wgpu::BindGroupEntry {
                    binding: 5,
                    resource: wgpu::BindingResource::TextureView(&self.ripple),
                },
                wgpu::BindGroupEntry {
                    binding: 6,
                    resource: wgpu::BindingResource::Sampler(&self.ripple_sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 7,
                    resource: wgpu::BindingResource::Sampler(&self.clamp_sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 8,
                    resource: self.swell_buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 9,
                    resource: wgpu::BindingResource::TextureView(&self.shore.view),
                },
                wgpu::BindGroupEntry {
                    binding: 10,
                    resource: self.shore.buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 11,
                    resource: wgpu::BindingResource::TextureView(self.ocean.view()),
                },
                wgpu::BindGroupEntry {
                    binding: 12,
                    resource: self.ocean.uniform.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 13,
                    resource: wgpu::BindingResource::TextureView(&self.contact_view),
                },
            ],
        });
        self.bind_group = Some((
            group.clone(),
            depth,
            scene,
            self.shore.generation,
            self.ocean.generation,
        ));
        Some(group)
    }

    /// Writes the contact-ripple map centred on `eye_xz` and returns its half extent.
    ///
    /// An empty stamp list returns `0` and does not upload, so `fog_outdoor.zw` stay 0.
    fn prepare_contact(&mut self, eye_xz: [f32; 2]) -> f32 {
        if self.contact_stamps.is_empty() {
            return 0.0;
        }
        let _span = tracing::info_span!("water_contact_ripples").entered();
        let slopes = raster_stamps(&self.contact_stamps, eye_xz, CONTACT_HALF_M, CONTACT_MAP_SIZE);
        let pairs = slopes.as_chunks::<2>().0;
        let mut packed = vec![0u16; pairs.len() * 4];
        for (i, pair) in pairs.iter().enumerate() {
            let texel = slope_texel_f16(*pair);
            let at = i * 4;
            packed[at..at + 4].copy_from_slice(&texel);
        }
        self.queue.write_texture(
            self.contact_tex.as_image_copy(),
            bytemuck::cast_slice(&packed),
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(CONTACT_MAP_SIZE * 8),
                rows_per_image: Some(CONTACT_MAP_SIZE),
            },
            wgpu::Extent3d {
                width: CONTACT_MAP_SIZE,
                height: CONTACT_MAP_SIZE,
                depth_or_array_layers: 1,
            },
        );
        CONTACT_HALF_M
    }

    /// Group 0 for `fs_lava_depth`. Binding 3 is the 1×1 stand-in, not the scene depth the pass
    /// writes (ADR-16606). The entry point does not sample it.
    fn lava_bind_group(&mut self) -> Option<wgpu::BindGroup> {
        if let Some((group, shore, ocean)) = &self.lava_bind
            && *shore == self.shore.generation
            && *ocean == self.ocean.generation
        {
            return Some(group.clone());
        }
        let depth = self.lava_depth_view.clone();
        let group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("lava depth bind"),
            layout: &self.bind_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: self.frame_buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: self.bodies_buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: self.obstacles_buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::TextureView(&depth),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: wgpu::BindingResource::TextureView(&self.stand_in_scene),
                },
                wgpu::BindGroupEntry {
                    binding: 5,
                    resource: wgpu::BindingResource::TextureView(&self.ripple),
                },
                wgpu::BindGroupEntry {
                    binding: 6,
                    resource: wgpu::BindingResource::Sampler(&self.ripple_sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 7,
                    resource: wgpu::BindingResource::Sampler(&self.clamp_sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 8,
                    resource: self.swell_buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 9,
                    resource: wgpu::BindingResource::TextureView(&self.shore.view),
                },
                wgpu::BindGroupEntry {
                    binding: 10,
                    resource: self.shore.buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 11,
                    resource: wgpu::BindingResource::TextureView(self.ocean.view()),
                },
                wgpu::BindGroupEntry {
                    binding: 12,
                    resource: self.ocean.uniform.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 13,
                    resource: wgpu::BindingResource::TextureView(&self.contact_view),
                },
            ],
        });
        self.lava_bind = Some((group.clone(), self.shore.generation, self.ocean.generation));
        Some(group)
    }

    fn clear_rings(&mut self) {
        self.ring_index_count = 0;
        self.ring_key = None;
        self.stats.ring_cell_m = 0.0;
        self.stats.ring_half_cells = 0;
        self.stats.rings = 0;
        self.stats.ring_vertices = 0;
        self.stats.ring_triangles = 0;
        self.stats.ring_triangles_drawn = 0;
        self.stats.ring_chunks = 0;
        self.stats.ring_chunks_culled = 0;
        self.ring_draws.clear();
        self.stats.ring_origin = [0.0, 0.0];
    }

    /// Sizes the ring grid for `camera`, rebuilds its buffers when the grid or the swell bodies
    /// changed, and writes the swell uniform. Returns the frame's grid and center.
    fn prepare_swell(&mut self, camera: &LayerCamera) -> Option<SwellFrame> {
        if self.swell_slots.is_empty() {
            if !self.swell_packed.is_empty() {
                self.swell_packed.fill([0.0; 4]);
                self.queue
                    .write_buffer(&self.swell_buffer, 0, bytemuck::cast_slice(&self.swell_packed));
                self.swell_packed.clear();
            }
            self.clear_rings();
            self.stats.swell_waves = 0;
            self.stats.swell_waves_dropped = 0;
            return None;
        }
        let _span = tracing::info_span!("water_swell").entered();
        let mut frame = swell_frame_for(
            self.swell_slots.iter().map(|(_, i)| &self.bodies[*i]),
            camera,
            self.frame_tier(),
        )?;
        if !self.ring_snap {
            // Off: every ring rides the inner grid's snap, as before the per-ring snap.
            frame.shifts.iter_mut().for_each(|d| *d = [0.0, 0.0]);
        }
        let seconds = self.clock.seconds();
        let packing = SwellPacking {
            cap: self.tier.swell_waves(),
            turn: self.shore_refraction,
        };
        let (waves, dropped) = {
            let grid = frame.grid;
            let origin = frame.origin;
            let WaterGpu {
                swell_packed,
                swell_slots,
                bodies,
                ..
            } = &mut *self;
            swell_uniform_into(
                swell_packed,
                swell_slots.iter().map(|(slot, i)| (*slot, &bodies[*i])),
                &grid,
                origin,
                &frame.shifts,
                seconds,
                packing,
            )
        };
        for (slot, _) in &self.swell_slots {
            let slot = (*slot as usize).min(MAX_BODIES - 1);
            if self.ocean.selection.slots[slot] {
                self.swell_packed[1 + 3 * slot + 2][2] = 1.0;
            }
        }
        self.ocean.write_uniform(&self.queue, frame.origin);
        self.queue
            .write_buffer(&self.swell_buffer, 0, bytemuck::cast_slice(&self.swell_packed));
        self.stats.swell_waves = waves;
        self.stats.swell_waves_dropped = dropped;
        if self.ring_slots.is_empty() {
            self.clear_rings();
            return Some(frame);
        }
        let unchanged = self.ring_key.as_ref().is_some_and(|(grid, flows)| {
            *grid == frame.grid
                && flows.len() == self.ring_slots.len()
                && flows
                    .iter()
                    .zip(&self.ring_slots)
                    .all(|((slot, flow), (s, i))| *slot == *s && *flow == Self::plane_flow(&self.bodies[*i]))
        });
        if !unchanged {
            let key_bodies: Vec<(u32, [f32; 2])> = self
                .ring_slots
                .iter()
                .map(|(slot, i)| (*slot, Self::plane_flow(&self.bodies[*i])))
                .collect();
            let key = (frame.grid, key_bodies);
            let _span = tracing::info_span!("water_ring_upload").entered();
            let mesh = build_ring_mesh(&key.0, &key.1);
            let (_, grid_indices, chunks) = build_ring_grid_chunks(&key.0);
            self.ring_body_indices = grid_indices.len() as u32;
            self.stats.ring_chunks = (chunks.len() * key.1.len()) as u32;
            self.ring_chunks = chunks;
            let vb_bytes: &[u8] = bytemuck::cast_slice(&mesh.vertices);
            let ib_bytes: &[u8] = bytemuck::cast_slice(&mesh.indices);
            let fits = |b: &Option<wgpu::Buffer>, n: usize| b.as_ref().is_some_and(|b| b.size() >= n as u64);
            if !fits(&self.ring_vertex_buffer, vb_bytes.len()) {
                self.ring_vertex_buffer = Some(self.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("water ring vertices"),
                    size: (vb_bytes.len() as u64).next_power_of_two().max(4),
                    usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                }));
            }
            if !fits(&self.ring_index_buffer, ib_bytes.len()) {
                self.ring_index_buffer = Some(self.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("water ring indices"),
                    size: (ib_bytes.len() as u64).next_power_of_two().max(4),
                    usage: wgpu::BufferUsages::INDEX | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                }));
            }
            if let (Some(vb), Some(ib)) = (&self.ring_vertex_buffer, &self.ring_index_buffer) {
                self.queue.write_buffer(vb, 0, vb_bytes);
                self.queue.write_buffer(ib, 0, ib_bytes);
            }
            self.ring_index_count = mesh.indices.len() as u32;
            self.stats.ring_vertices = mesh.vertices.len() as u32;
            self.stats.ring_triangles = self.ring_index_count / 3;
            self.ring_key = Some(key);
        }
        let culled = self.cull_ring(camera, frame.origin);
        self.stats.ring_chunks_culled = culled;
        self.stats.ring_triangles_drawn = self.ring_draws.iter().map(|r| (r.end - r.start) / 3).sum();
        self.stats.ring_cell_m = frame.grid.cell();
        self.stats.ring_half_cells = frame.grid.half_cells;
        self.stats.rings = frame.grid.rings;
        self.stats.ring_origin = frame.origin;
        Some(frame)
    }

    fn plane_flow(body: &WaterBody) -> [f32; 2] {
        match &body.shape {
            WaterShape::Plane { flow, .. } | WaterShape::Outline { flow, .. } => *flow,
            WaterShape::Ribbon { .. } | WaterShape::Mesh { .. } => [0.0, 0.0],
        }
    }

    /// Chooses the mesh index ranges to draw (ADR-8843): every body, or on a frame whose eye is
    /// inside a cell the bodies whose box, widened by what the world displacement can lift or
    /// lower it, some outdoor portal frustum admits.
    fn cull_mesh_bodies(&mut self) {
        self.mesh_draws.clear();
        let mut culled = 0u32;
        if self.portal_restricted {
            let lift = self.world_field.height_bound_m();
            for (range, lo, hi) in &self.mesh_bodies {
                if !self.portals_world.admits_box(
                    [lo[0], lo[1] - lift, lo[2]],
                    [hi[0], hi[1] + lift, hi[2]],
                    regia_render::viscells::OUTDOOR_NODE_MARGIN_M,
                ) {
                    culled += 1;
                    continue;
                }
                match self.mesh_draws.last_mut() {
                    Some(last) if last.end == range.start => last.end = range.end,
                    _ => self.mesh_draws.push(range.clone()),
                }
            }
        } else if self.index_count > 0 {
            self.mesh_draws.push(0..self.index_count);
        }
        self.stats.portal_restricted = self.portal_restricted;
        self.stats.portal_culled_bodies = culled;
        self.stats.bodies_drawn = self.mesh_bodies.len() as u32 - culled;
    }

    /// Chooses the ring index ranges to draw: all of them with culling off, otherwise the chunks
    /// whose box (widened by the swell's reach, doubled for shoaling, and by the world
    /// displacement's height bound) meets the camera's frustum.
    /// On a frame whose eye is inside a cell, the chunks no outdoor portal frustum admits are left
    /// out too (ADR-8843, whether the frustum cull is on or not). Writes `ring_draws` and returns
    /// the number of chunks the frustum left out.
    fn cull_ring(&mut self, camera: &LayerCamera, origin: [f64; 2]) -> u32 {
        let _span = tracing::info_span!("water_ring_cull").entered();
        self.stats.portal_culled_ring_chunks = 0;
        if !self.ring_culling && !self.portal_restricted {
            self.ring_draws.clear();
            self.ring_draws.push(0..self.ring_index_count);
            return 0;
        }
        let per_body = self.ring_body_indices;
        let ocean_size = self.ocean.size();
        let seconds = self.clock.seconds();
        let lift = self.world_field.height_bound_m();
        self.cull_bodies.clear();
        for (i, (slot, index)) in self.ring_slots.iter().enumerate() {
            let body = &self.bodies[*index];
            let (Some(swell), WaterShape::Plane { center, .. }) = (body.active_swell(), &body.shape) else {
                continue;
            };
            // The vertex is the shoaled swell blended with the frame's ocean by a weight in
            // 0..1, so it stays inside the larger of the two reaches (ADR-2342).
            let mut rise = swell.max_rise() * super::shore::SHOAL_MAX;
            let mut shift = swell.max_shift() * super::shore::SHOAL_MAX;
            let rides = self.ocean.selection.slots[(*slot as usize).min(MAX_BODIES - 1)];
            if let Some(ocean) = body.active_ocean().filter(|_| rides && ocean_size > 0) {
                let (r, d) = ring_cull_reach(ocean, ocean_size, seconds);
                rise = rise.max(r);
                shift = shift.max(d);
            }
            self.cull_bodies.push(CullBody {
                index_base: i as u32 * per_body,
                level: center[1],
                rise: rise + lift,
                shift,
            });
        }
        let planes = frustum_planes(&camera_view_proj(camera));
        let WaterGpu {
            ring_chunks,
            cull_bodies,
            ring_draws,
            ring_culling,
            portal_restricted,
            portals_world,
            ..
        } = self;
        let (culled, portal_culled) = visible_ranges_through_into(
            ring_chunks,
            cull_bodies,
            origin,
            (*ring_culling).then_some(&planes),
            (*portal_restricted).then_some(&*portals_world),
            ring_draws,
        );
        self.stats.portal_culled_ring_chunks = portal_culled;
        culled
    }

    /// Picks the frame's ocean and evolves its maps to the clock on `encoder`, once per instant:
    /// the `after_opaque` pass runs it first, `simulate` again for frames that skip the slot.
    fn evolve_ocean(&mut self, encoder: &mut wgpu::CommandEncoder) {
        let size = if self.enabled && self.ocean_draw {
            self.frame_tier().ocean_size()
        } else {
            0
        };
        self.ocean.select(
            &self.device,
            &self.queue,
            &self.bodies,
            &self.slots,
            size,
            self.tier,
        );
        self.ocean.evolve(&self.queue, encoder, self.clock.seconds());
        self.stats.ocean_bodies = self.ocean.selection.bodies;
        self.stats.ocean_dropped = self.ocean.selection.dropped;
        self.stats.ocean_refused = self.ocean.selection.refused;
        // Which bodies the frame drew on the ocean (ADR-3251), for queries that follow it.
        self.oceans_drawn.clear();
        let selection = &self.ocean.selection;
        self.oceans_drawn
            .extend(self.bodies.iter().zip(&self.slots).map(|(body, slot)| {
                body.active_ocean().is_some()
                    && slot.is_some_and(|s| selection.slots[(s as usize).min(MAX_BODIES - 1)])
            }));
        self.stats.ocean_size = self.ocean.size();
        self.stats.ocean_dispatches = self.ocean.dispatches;
        self.stats.ocean_evolves = self.ocean.evolves;
        self.stats.ocean_history_bytes = self.ocean.history_bytes();
        self.stats.ocean_history_steps = self.ocean.history_steps;
        self.stats.ocean_history_restarts = self.ocean.history_restarts;
    }

    fn simulate(
        &mut self,
        depth: &wgpu::TextureView,
        camera: &LayerCamera,
        encoder: &mut wgpu::CommandEncoder,
    ) {
        // Inside a cell only the water its outdoor portals show is drawn (ADR-8843): the list is
        // matched on the frame's eye, then moved into the bodies' space like the camera.
        self.portal_restricted = self.portals.restricts(camera.eye);
        if self.portal_restricted {
            self.portals
                .shift_into(self.origin_offset, &mut self.portals_world);
        }
        // Bodies keep their authored world-anchored positions: the camera moves into their space
        // here, and everything below runs as it did (spec 78 § 12.2, ADR-2022).
        let offset = self.origin_offset;
        let world_camera = LayerCamera {
            eye: std::array::from_fn(|axis| camera.eye[axis] + offset[axis]),
            target: std::array::from_fn(|axis| camera.target[axis] + offset[axis]),
            ..*camera
        };
        let camera = if offset == [0.0; 3] { camera } else { &world_camera };
        self.armed = false;
        self.lava_drawn = false;
        self.published_surface = None;
        let has_swash = self.swash_enabled && self.swash.is_some();
        if !self.enabled || (self.index_count == 0 && self.swell_slots.is_empty() && !has_swash) {
            return;
        }
        let _span = tracing::info_span!("water_prepare").entered();
        self.prepare_shore();
        self.evolve_ocean(encoder);
        self.cull_mesh_bodies();
        self.prepare_swell(camera);
        self.depth = Some(depth.clone());
        // A composite needs the HDR scene copy; without it (display pass, copy refused) the
        // frame blends.
        // A body pinned to a costlier tier lifts the frame-wide work to it (ADR-14609); the copy
        // is made when any drawn body reads it (a composite tier or the Low one-tap refraction).
        let frame_tier = self.frame_tier();
        let drawn = || {
            self.bodies
                .iter()
                .zip(&self.slots)
                .filter(|(_, slot)| slot.is_some())
                .map(|(body, _)| body)
        };
        let reads_scene = drawn().any(|b| b.reads_scene_at(self.tier));
        self.stats.drawn_tier = frame_tier;
        self.stats.pinned_bodies = drawn().filter(|b| b.tier.is_some()).count() as u32;
        self.stats.low_refraction_bodies = drawn().filter(|b| b.low_refraction_at(self.tier)).count() as u32;
        self.composite = reads_scene && camera.hdr && self.scene.is_some();
        let obstacles = nearest_obstacles(&self.obstacles, camera.eye, frame_tier.obstacle_budget());
        let mut packed = [[0.0f32; 4]; MAX_OBSTACLES];
        packed[..obstacles.len()].copy_from_slice(&obstacles);
        self.queue
            .write_buffer(&self.obstacles_buffer, 0, bytemuck::cast_slice(&packed));
        let sky = self
            .sky
            .unwrap_or_else(|| WaterSky::from_ambient_lux(self.ambient_lux));
        let underwater = self.underwater_at(camera.eye);
        self.stats.underwater = underwater.is_some();
        self.stats.underwater_depth_m = underwater.map_or(0.0, |(_, y)| y - camera.eye[1]);
        let planar = self.planar.as_ref().map(|(_, bound)| PlanarInputs {
            slots: offscreen_planar_slots(
                self.source.iter().zip(self.slots.iter().copied()),
                bound.plane,
                offset,
            ),
            ..*bound
        });
        self.stats.planar_reflection = planar.is_some();
        self.stats.planar_reflection_bodies = planar.map_or(0, |p| p.slots.count_ones());
        self.swash_draw = None;
        let swash_handover = if self.swash_enabled
            && let Some(swash) = self.swash.as_mut()
        {
            if !self.swash_paused {
                let dt = (self.clock.step_seconds as f32).clamp(1.0 / 240.0, 0.1);
                swash.step(encoder, dt);
            }
            let cfg = *swash.config();
            let [nx, nz] = cfg.grid_size();
            let (sy, cy) = cfg.yaw.sin_cos();
            let fade_in = swash.fade_in_weight();
            let margins = cfg.effective_edge_margins();
            Some((
                SwashHandover {
                    rect: [
                        cfg.origin[0],
                        cfg.origin[1],
                        nx as f32 * cfg.cell_size,
                        nz as f32 * cfg.cell_size,
                    ],
                    frame: [cy, sy, 0.5 * cfg.cell_size, fade_in],
                    margins,
                },
                cfg,
                [nx, nz],
                swash.sim_time(),
                swash.drift_mix(),
                swash.mesh_step(),
            ))
        } else {
            None
        };
        let contact_half = self.prepare_contact([camera.eye[0], camera.eye[2]]);
        let uniform = frame_uniform(
            camera,
            &self.clock,
            &FrameInputs {
                tier: frame_tier,
                composite: self.composite,
                obstacles: obstacles.len() as u32,
                sky,
                ambient_lux: self.ambient_lux,
                debug: self.debug,
                underwater_view: self.underwater,
                underwater,
                extra: self.receive.rows,
                origin: offset,
                planar,
                fog: self.fog.as_ref().map(|f| f.inputs),
                world: self.world_rows,
                swash: swash_handover.map(|(h, ..)| h),
                contact_half,
                planar_ssr_blend: self.planar_ssr_blend,
            },
        );
        (self.stats.extra_lights, self.stats.extra_light_shadows) = self.receive.counts();
        self.queue
            .write_buffer(&self.frame_buffer, 0, bytemuck::bytes_of(&uniform));
        self.last_uniform = Some(uniform);
        if self.uniform_tier != Some(self.tier) {
            self.upload_body_uniforms();
        }
        self.simulate_caustics(depth, camera, encoder, underwater);
        if let Some((handover, cfg, [nx, nz], sim_time, drift_mix, mesh_step)) = swash_handover {
            let look = self
                .bodies
                .first()
                .map_or_else(super::WaterLook::ocean, |b| b.look);
            let owner_strip = self
                .shallow
                .as_ref()
                .map_or([0.0; 2], |shallow| [shallow.strip_width(), shallow.half_cell()]);
            self.swash_draw = Some(super::swash_gpu::SwashDrawUniform {
                view_proj: uniform.view_proj,
                inv_view_proj: uniform.inv_view_proj,
                eye: [uniform.eye[0], uniform.eye[1], uniform.eye[2], sim_time],
                sun_dir: uniform.sun_dir,
                sun_color: uniform.sun_color,
                sky_zenith: [
                    uniform.sky_zenith[0],
                    uniform.sky_zenith[1],
                    uniform.sky_zenith[2],
                    uniform.lava[3],
                ],
                sky_horizon: [
                    uniform.sky_horizon[0],
                    uniform.sky_horizon[1],
                    uniform.sky_horizon[2],
                    uniform.mode[3],
                ],
                strip: [cfg.origin[0], cfg.origin[1], cfg.cell_size, drift_mix],
                grid: [nx as f32, nz as f32, mesh_step as f32, cfg.sea_level],
                orient: handover.frame,
                margins: handover.margins,
                absorption: [
                    look.absorption[0],
                    look.absorption[1],
                    look.absorption[2],
                    look.scattering,
                ],
                scatter: [
                    look.scatter_color[0],
                    look.scatter_color[1],
                    look.scatter_color[2],
                    look.wet_darkening,
                ],
                surface: [
                    look.normal_strength,
                    look.ripple_scale,
                    look.refraction,
                    look.roughness,
                ],
                screen: uniform.screen,
                depth_mode: [
                    uniform.depth[0],
                    uniform.depth[1],
                    uniform.depth[2],
                    if self.composite { 1.0 } else { 0.0 },
                ],
                flow: uniform.flow,
                scroll: uniform.scroll,
                optics: [look.glint, look.foam, owner_strip[0], owner_strip[1]],
                owned: self.swash_owned.unwrap_or_default(),
            });
        }
        self.stats.obstacles = obstacles.len() as u32;
        self.stats.composite = self.composite;
        self.stats.hdr = camera.hdr;
        self.stats.tier = self.tier;
        self.stats.tick = self.clock.tick;
        self.prepare_shallow(&uniform, camera.eye, encoder);
        self.armed = true;
        self.lava_drawn = self
            .bodies
            .iter()
            .zip(&self.slots)
            .any(|(body, slot)| slot.is_some() && body.look.is_lava());
        if self.publish_water_surface {
            self.record_water_surface(camera, underwater, encoder);
        }
        if self.timing_every > 0 {
            self.timing_frames += 1;
            if self.timing_frames >= self.timing_every {
                self.timing_frames = 0;
                // A failed timing (no timestamps, readback error) leaves the last value.
                let _ = self.time_draw(camera);
            }
        }
    }

    /// Records the lightweight water-surface depth and optics pass (`fs_water_surface`) into
    /// cached viewport-sized targets so downstream translucent layers (VFX particles) can
    /// depth-test against the water surface and apply water-column attenuation (ADR-15783).
    fn record_water_surface(
        &mut self,
        camera: &LayerCamera,
        underwater: Option<(u32, f32)>,
        encoder: &mut wgpu::CommandEncoder,
    ) {
        let _span = tracing::info_span!("water_surface_publish").entered();
        let size = [camera.width.max(1), camera.height.max(1)];
        if self.surface_targets.as_ref().is_none_or(|t| t.size != size) {
            self.surface_targets = Some(WaterSurfaceTargets::new(&self.device, size));
        }
        let Some(group) = self.bind_group() else { return };
        let Some(pipeline) = self.pipelines.get_surface(&self.device) else {
            return;
        };
        let group1 = self.caustics.draw_group();
        let group2 = self.receive_group();
        let Some(targets) = self.surface_targets.as_ref() else {
            return;
        };
        let depth_view = targets.depth.clone();
        let optics_view = targets.optics.clone();
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("water surface depth+optics"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &optics_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: 0.0,
                            g: 0.0,
                            b: 0.0,
                            a: 1.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &depth_view,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(1.0),
                        store: wgpu::StoreOp::Store,
                    }),
                    stencil_ops: None,
                }),
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&pipeline);
            pass.set_bind_group(0, &group, &[]);
            pass.set_bind_group(1, &group1, &[]);
            pass.set_bind_group(2, &group2, &[]);
            let flowing = self
                .shallow
                .as_mut()
                .is_some_and(|shallow| shallow.begin(&mut pass, ShallowTarget::Surface));
            if let (Some(vb), Some(ib)) = (&self.vertex_buffer, &self.index_buffer)
                && self.index_count > 0
                && !self.mesh_draws.is_empty()
            {
                pass.set_vertex_buffer(0, vb.slice(..));
                pass.set_index_buffer(ib.slice(..), wgpu::IndexFormat::Uint32);
                for range in &self.mesh_draws {
                    pass.draw_indexed(range.clone(), 0, 0..1);
                }
            }
            if let (Some(vb), Some(ib)) = (&self.ring_vertex_buffer, &self.ring_index_buffer)
                && self.ring_index_count > 0
            {
                pass.set_vertex_buffer(0, vb.slice(..));
                pass.set_index_buffer(ib.slice(..), wgpu::IndexFormat::Uint32);
                for range in &self.ring_draws {
                    pass.draw_indexed(range.clone(), 0, 0..1);
                }
            }
            if flowing && let Some(shallow) = self.shallow.as_mut() {
                let groups = WaterGroups {
                    frame: &group,
                    caustics: &group1,
                    receive: &group2,
                };
                shallow.draw(&mut pass, ShallowTarget::Surface, &groups);
            }
        }
        let (eye_underwater, surface_y, underwater_sigma_t, underwater_volume) = if let Some((slot, level)) =
            underwater
            && let Some(body) = self
                .bodies
                .iter()
                .zip(&self.slots)
                .find_map(|(b, s)| (*s == Some(slot)).then_some(b))
        {
            let eye_depth = (level - camera.eye[1]).max(0.0);
            let sigma_t = std::array::from_fn(|c| body.look.absorption[c] + body.look.scattering);
            let to_sun = regia_core::glam::Vec3::from_array(camera.sun_direction)
                .normalize_or(regia_core::glam::Vec3::Y);
            let sun_e = if camera.sun_illuminance.is_finite() {
                camera.sun_illuminance.max(0.0)
            } else {
                0.0
            };
            let amb_e = if self.ambient_lux.is_finite() {
                self.ambient_lux.max(0.0)
            } else {
                0.0
            };
            let mut light_in = [0.0f32; 3];
            for c in 0..3 {
                let down = (-sigma_t[c] * eye_depth / to_sun.y.max(0.25)).exp();
                light_in[c] = (sun_e * to_sun.y.max(0.0) * camera.sun_color[c] * down
                    + amb_e * (-sigma_t[c] * eye_depth).exp())
                    / std::f32::consts::PI;
            }
            for pair in self.receive.rows.as_chunks::<2>().0 {
                let dir = pair[0];
                let colour = pair[1];
                if dir[3] < 0.5 || !dir.iter().chain(&colour).all(|v| v.is_finite()) {
                    continue;
                }
                let d = regia_core::glam::Vec3::new(-dir[0], -dir[1], -dir[2]);
                let len = d.length();
                if len <= 0.0 {
                    continue;
                }
                let l = d / len;
                if l.y <= 0.0 {
                    continue;
                }
                for c in 0..3 {
                    let down = (-sigma_t[c] * eye_depth / l.y.max(0.25)).exp();
                    light_in[c] += colour[c].max(0.0) * (l.y / std::f32::consts::PI) * down;
                }
            }
            let volume = std::array::from_fn(|c| {
                let single = body.look.scattering / sigma_t[c].max(1.0e-4);
                body.look.scatter_color[c] * light_in[c] * single
            });
            (true, level, sigma_t, volume)
        } else {
            (false, 0.0, [0.0; 3], [0.0; 3])
        };
        self.published_surface = Some(LayerWaterSurface {
            depth: depth_view,
            optics: optics_view,
            eye_underwater,
            surface_y,
            underwater_sigma_t,
            underwater_volume,
        });
    }

    /// Gives the shallow-water draw this view: the bodies it stands beside, the eye and the clip space.
    fn prepare_shallow(&mut self, uniform: &FrameUniform, eye: [f32; 3], encoder: &mut wgpu::CommandEncoder) {
        let Some(shallow) = self.shallow.as_mut() else {
            return;
        };
        let mut table = [None; MAX_BODIES];
        let mut count = 0;
        for (body, slot) in self.bodies.iter().zip(&self.slots) {
            let Some(slot) = *slot else { continue };
            let level = match &body.shape {
                WaterShape::Plane { center, .. } => Some(center[1]),
                WaterShape::Outline { level, .. } => Some(*level),
                WaterShape::Ribbon { .. } | WaterShape::Mesh { .. } => None,
            };
            if let Some(entry) = table.get_mut(count) {
                *entry = Some(Neighbor {
                    slot,
                    level: level.unwrap_or(0.0),
                    flow: Self::plane_flow(body),
                    sea: body.active_swell().is_some(),
                    flat: level.is_some() && !body.look.is_lava(),
                });
                count += 1;
            }
        }
        let mut bodies = [Neighbor::default(); MAX_BODIES];
        for (body, entry) in bodies.iter_mut().zip(table.into_iter().flatten()) {
            *body = entry;
        }
        shallow.prepare(
            encoder,
            &ShallowView {
                view_proj: uniform.view_proj,
                eye,
                low: self.tier == WaterTier::Low,
                clock: self.clock,
                debug: self.debug.shallow_code(),
                bodies: &bodies[..count],
            },
        );
    }

    fn set_shallow(&mut self, feed: Option<ShallowDrawFeed>) {
        let Some(feed) = feed else {
            self.shallow = None;
            return;
        };
        if let Some(shallow) = self.shallow.as_mut() {
            shallow.set_feed(feed);
            return;
        }
        let layouts = WaterLayouts {
            shader: SHADER,
            fragment_storage: self.fragment_storage,
            frame: &self.bind_layout,
            caustics: &self.caustics.layout_g1,
            receive: &self.receive_layout,
            body_stride: size_of::<WaterVertex>() as u64,
        };
        self.shallow = ShallowDraw::new(&self.device, &self.queue, &layouts, feed);
        if let Some(shallow) = self.shallow.as_mut() {
            for (format, _) in &self.pipelines.built {
                shallow.warm(*format);
            }
            // The frame renderer asks for the published surface in the middle of play, when a layer wants it.
            shallow.warm_surface();
        }
    }

    /// Times the shallow-water maps and draw alone, after [`Self::time_draw`] and into its targets.
    fn time_shallow(
        &mut self,
        targets: [&wgpu::TextureView; 2],
        format: wgpu::TextureFormat,
        size: [u32; 2],
    ) -> Result<(), RenderError> {
        if self.shallow.is_none() {
            return Ok(());
        }
        let Some(group) = self.bind_group() else {
            return Ok(());
        };
        let (group1, group2) = (self.caustics.draw_group(), self.receive_group());
        let groups = WaterGroups {
            frame: &group,
            caustics: &group1,
            receive: &group2,
        };
        let timer = PassTimer::new(&self.device);
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("shallow water timing"),
            });
        let Some(shallow) = self.shallow.as_mut() else {
            return Ok(());
        };
        if shallow.record_timed(&mut encoder, &timer.queries, targets, format, &groups) {
            let ms = timer.finish(&self.device, &self.queue, encoder)?;
            shallow.note_time(ms, size[0] * size[1]);
        }
        Ok(())
    }

    fn record_shallow_motion(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        previous: &LayerCamera,
    ) -> bool {
        let offset = self.origin_offset;
        let previous = LayerCamera {
            eye: std::array::from_fn(|axis| previous.eye[axis] + offset[axis]),
            target: std::array::from_fn(|axis| previous.target[axis] + offset[axis]),
            ..*previous
        };
        if self.shallow.is_none() {
            return false;
        }
        let Some(group) = self.bind_group() else {
            return false;
        };
        let (group1, group2) = (self.caustics.draw_group(), self.receive_group());
        let groups = WaterGroups {
            frame: &group,
            caustics: &group1,
            receive: &group2,
        };
        self.shallow.as_mut().is_some_and(|shallow| {
            shallow.record_motion(
                encoder,
                target,
                camera_view_proj(&previous).to_cols_array_2d(),
                &groups,
            )
        })
    }

    /// Draws the armed water once into a private target (the viewport clamped to
    /// [`TIMING_MAX_SIDE`] per side) bracketed by timestamps, and stores the milliseconds in the
    /// stats. The frame's own draw is unaffected. `Ok(None)` when the device has no
    /// `TIMESTAMP_QUERY` or nothing is armed.
    fn time_draw(&mut self, camera: &LayerCamera) -> Result<Option<f32>, RenderError> {
        if !self.stats.gpu_ms_supported || !self.armed {
            return Ok(None);
        }
        let _span = tracing::info_span!("water_gpu_time").entered();
        let (w, h) = (
            camera.width.clamp(1, TIMING_MAX_SIDE),
            camera.height.clamp(1, TIMING_MAX_SIDE),
        );
        let format = wgpu::TextureFormat::Rgba16Float;
        let target = |label: &str, format| {
            self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d {
                    width: w,
                    height: h,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
            })
        };
        let color = target("water timing color", format).create_view(&wgpu::TextureViewDescriptor::default());
        let depth = target("water timing depth", wgpu::TextureFormat::Depth32Float)
            .create_view(&wgpu::TextureViewDescriptor::default());
        let timer = PassTimer::new(&self.device);
        // `record` consumes the armed state and counts a drawn frame: put both back after.
        let (armed, drawn) = (self.armed, self.stats.frames_drawn);
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("water timing"),
            });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("water timing"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &color,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Discard,
                    },
                })],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &depth,
                    depth_ops: None,
                    stencil_ops: None,
                }),
                timestamp_writes: Some(wgpu::RenderPassTimestampWrites {
                    query_set: &timer.queries,
                    beginning_of_pass_write_index: Some(0),
                    end_of_pass_write_index: Some(1),
                }),
                occlusion_query_set: None,
                multiview_mask: None,
            });
            self.record(&mut pass, format);
        }
        self.armed = armed;
        self.stats.frames_drawn = drawn;
        let ms = timer.finish(&self.device, &self.queue, encoder)?;
        self.stats.gpu_ms = ms;
        self.stats.gpu_ms_pixels = w * h;
        self.stats.gpu_ms_samples += 1;
        self.time_shallow([&color, &depth], format, [w, h])?;
        Ok(Some(ms))
    }

    /// The body (table slot) whose surface lies above `eye`, and the surface's height there (the
    /// swell included): `None` when underwater is off or the eye is over every body. Overlapping
    /// bodies answer the one whose surface lies highest (the "highest wet surface" of spec 87 § 4,
    /// ties by the lower slot), so a camera under two overlapping bodies reports the top one, as
    /// [`super::surface_at`] does.
    fn underwater_at(&self, eye: [f32; 3]) -> Option<(u32, f32)> {
        if !self.underwater {
            return None;
        }
        // The authored bodies: an ocean plane answers its FFT surface, not the drawn stand-in; a
        // ribbon answers its sloped surface; a bound shore field dries a bank (spec 87 § 3).
        //
        // The shore field index is the body's position in `set_bodies` order (per `set_shores`),
        // not the compacted draw slot: a body that drew no surface (failed to validate, or the
        // buffer capped) leaves a gap in `self.slots` that would otherwise shift which field the
        // eye is judged against.
        //
        // The world displacement (ADR-16462) raises every surface by the same height at the eye's
        // column, so the eye is judged at that height below its place against the rest surface.
        let lift = if self.world_rows.active() {
            self.world_field.sample(eye[0], eye[2])[0]
        } else {
            0.0
        };
        let rest_eye = [eye[0], eye[1] - lift, eye[2]];
        self.source
            .iter()
            .zip(&self.slots)
            .enumerate()
            .filter_map(|(i, (body, slot))| {
                let slot = (*slot)?;
                // Lava is opaque rock: the eye is never "under" it.
                if body.look.is_lava() {
                    return None;
                }
                let shore = self.shore.per_body.get(i).and_then(|f| f.as_deref());
                let height = body_eye_under(
                    body,
                    rest_eye,
                    &self.clock,
                    super::query::BedQuery {
                        field: shore,
                        turn: self.shore_refraction,
                        lift,
                    },
                )?;
                Some((slot, height + lift))
            })
            .max_by(|a, b| a.1.total_cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
    }

    /// Binds this frame's shore fields (bodies drawn at High and Ultra; none on Low): the texture
    /// is rebuilt only when the set of fields changes, the uniform (field rectangles, slot map)
    /// every frame.
    fn prepare_shore(&mut self) {
        let gate = self.frame_tier() != WaterTier::Low;
        let mut layers: Vec<Arc<ShoreField>> = Vec::new();
        let mut map = [0.0f32; MAX_BODIES];
        let mut dropped = 0u32;
        if gate {
            for ((body, slot), field) in self.bodies.iter().zip(&self.slots).zip(&self.shore.per_body) {
                let (Some(slot), Some(field)) = (slot, field) else {
                    continue;
                };
                if matches!(body.shape, WaterShape::Ribbon { .. })
                    || body.drawn_tier(self.tier) == WaterTier::Low
                {
                    continue;
                }
                let layer = match layers.iter().position(|f| Arc::ptr_eq(f, field)) {
                    Some(i) => i,
                    None if layers.len() < MAX_SHORE_FIELDS => {
                        layers.push(Arc::clone(field));
                        layers.len() - 1
                    }
                    None => {
                        dropped += 1;
                        continue;
                    }
                };
                map[(*slot as usize).min(MAX_BODIES - 1)] = (layer + 1) as f32;
            }
        }
        let same = layers.len() == self.shore.fields.len()
            && layers
                .iter()
                .zip(&self.shore.fields)
                .all(|(a, b)| Arc::ptr_eq(a, b));
        if !same {
            // A changed set re-uploads; an emptied one (Low, switch off, fields removed) frees
            // the layers for the 1 × 1 stand-in.
            let _span = tracing::info_span!("water_shore_upload").entered();
            self.shore.upload(&self.device, &self.queue, &layers);
        }
        self.stats.shore_texels = if layers.is_empty() { 0 } else { self.shore.texels };
        let mut packed = [[0.0f32; 4]; SHORE_BUFFER_ROWS];
        for (i, f) in layers.iter().enumerate() {
            packed[2 * i] = [f.origin[0], f.origin[1], f.cell, f.level];
            packed[2 * i + 1] = [f.size[0] as f32, f.size[1] as f32, 0.0, 0.0];
        }
        for (i, chunk) in map.as_chunks::<4>().0.iter().enumerate() {
            packed[2 * MAX_SHORE_FIELDS + i] = *chunk;
        }
        let mut rows = SHORE_VEC4S;
        for [a, b] in self.wakes.rings(&self.clock) {
            packed[rows] = a;
            packed[rows + 1] = b;
            rows += 2;
        }
        let mut lava = 0u32;
        for (body, slot) in self.bodies.iter().zip(&self.slots) {
            if let Some(slot) = slot
                && body.look.is_lava()
            {
                lava |= 1u32 << *slot;
            }
        }
        packed[SHORE_VEC4S - 1] = [
            f32::from(self.shore_refraction),
            ((rows - SHORE_VEC4S) / 2) as f32,
            lava as f32,
            0.0,
        ];
        self.queue
            .write_buffer(&self.shore.buffer, 0, bytemuck::cast_slice(&packed[..rows]));
        self.stats.shore_fields = layers.len() as u32;
        self.stats.shore_fields_dropped = dropped;
    }

    fn run_probe(&self, points: &[(u32, [f32; 2])]) -> Result<Vec<[f32; 3]>, RenderError> {
        use wgpu::util::DeviceExt;
        if points.is_empty() {
            return Ok(Vec::new());
        }
        let d = &self.device;
        let scope = d.push_error_scope(wgpu::ErrorFilter::Validation);
        let source = format!("{SHADER}\n{PROBE_ENTRY}");
        let module = d.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("water ring probe"),
            source: regia_render::wgsl_source(&source),
        });
        let pipeline = d.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("water ring probe"),
            layout: None,
            module: &module,
            entry_point: Some("cs_probe"),
            compilation_options: Default::default(),
            cache: None,
        });
        let input: Vec<[f32; 4]> = points
            .iter()
            .map(|(body, l)| [l[0], l[1], *body as f32, 0.0])
            .collect();
        let size = (input.len() * 16) as u64;
        let in_buf = d.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("water probe in"),
            contents: bytemuck::cast_slice(&input),
            usage: wgpu::BufferUsages::STORAGE,
        });
        let out_buf = d.create_buffer(&wgpu::BufferDescriptor {
            label: Some("water probe out"),
            size,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let readback = d.create_buffer(&wgpu::BufferDescriptor {
            label: Some("water probe readback"),
            size,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        // The ring vertex reads the world displacement rows from the frame uniform. The probe
        // checks the authored surface against the CPU `ring_vertex`, so it binds a zeroed frame:
        // no waves drawn, no lift.
        let rest_frame = d.create_buffer(&wgpu::BufferDescriptor {
            label: Some("water probe frame"),
            size: size_of::<FrameUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM,
            mapped_at_creation: false,
        });
        let group0 = d.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("water probe swell"),
            layout: &pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: rest_frame.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 8,
                    resource: self.swell_buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 9,
                    resource: wgpu::BindingResource::TextureView(&self.shore.view),
                },
                wgpu::BindGroupEntry {
                    binding: 10,
                    resource: self.shore.buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 11,
                    resource: wgpu::BindingResource::TextureView(self.ocean.view()),
                },
                wgpu::BindGroupEntry {
                    binding: 12,
                    resource: self.ocean.uniform.as_entire_binding(),
                },
            ],
        });
        let group1 = d.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("water probe io"),
            layout: &pipeline.get_bind_group_layout(1),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: in_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: out_buf.as_entire_binding(),
                },
            ],
        });
        let mut encoder = d.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("water probe"),
        });
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("water probe"),
                timestamp_writes: None,
            });
            pass.set_pipeline(&pipeline);
            pass.set_bind_group(0, &group0, &[]);
            pass.set_bind_group(1, &group1, &[]);
            pass.dispatch_workgroups((points.len() as u32).div_ceil(64), 1, 1);
        }
        encoder.copy_buffer_to_buffer(&out_buf, 0, &readback, 0, size);
        self.queue.submit([encoder.finish()]);
        if let Some(err) = regia_core::tasks::block_on(scope.pop()) {
            return Err(RenderError::Shader(format!("water ring probe: {err}")));
        }
        let (tx, rx) = std::sync::mpsc::channel();
        readback.slice(..).map_async(wgpu::MapMode::Read, move |result| {
            let _ = tx.send(result);
        });
        d.poll(wgpu::PollType::wait_indefinitely())
            .map_err(RenderError::Poll)?;
        rx.recv()
            .map_err(|_| RenderError::Readback("map callback dropped".into()))?
            .map_err(|e| RenderError::Readback(e.to_string()))?;
        let mapped = readback
            .slice(..)
            .get_mapped_range()
            .map_err(|e| RenderError::Readback(e.to_string()))?;
        let out: Vec<[f32; 3]> = bytemuck::cast_slice::<u8, [f32; 4]>(&mapped)
            .iter()
            .map(|v| [v[0], v[1], v[2]])
            .collect();
        drop(mapped);
        readback.unmap();
        Ok(out)
    }

    fn record(&mut self, pass: &mut wgpu::RenderPass<'_>, format: wgpu::TextureFormat) {
        if !self.armed {
            return;
        }
        let _span = tracing::info_span!("water_draw").entered();
        // A display target that stores encoded bytes gets the gamma in the shader.
        if let Some(mut uniform) = self.last_uniform
            && uniform.mode[3] > 0.5
        {
            let encoded = matches!(
                format,
                wgpu::TextureFormat::Rgba8Unorm | wgpu::TextureFormat::Bgra8Unorm
            );
            let want = if encoded { 2.0 } else { 1.0 };
            if uniform.mode[3] != want {
                uniform.mode[3] = want;
                self.queue
                    .write_buffer(&self.frame_buffer, 0, bytemuck::bytes_of(&uniform));
                self.last_uniform = Some(uniform);
            }
        }
        let Some(group) = self.bind_group() else { return };
        let Some(pipeline) = self.pipelines.get(&self.device, format) else {
            return;
        };
        let group1 = self.caustics.draw_group();
        let group2 = self.receive_group();
        let mut drew = false;
        if self.stats.underwater
            && !self.external_medium
            && let Some(fog) = self.pipelines.get_fog(&self.device, format)
        {
            let _span = tracing::info_span!("water_underwater_fog").entered();
            if let Some((column, maps)) = self.shallow.as_mut().and_then(|draw| draw.sediment_fog(format)) {
                pass.set_pipeline(&column);
                pass.set_bind_group(3, &maps, &[]);
            } else {
                pass.set_pipeline(&fog);
            }
            pass.set_bind_group(0, &group, &[]);
            pass.set_bind_group(1, &group1, &[]);
            pass.set_bind_group(2, &group2, &[]);
            pass.draw(0..3, 0..1);
            drew = true;
        }
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.set_bind_group(1, &group1, &[]);
        pass.set_bind_group(2, &group2, &[]);
        let flowing = self
            .shallow
            .as_mut()
            .is_some_and(|shallow| shallow.begin(pass, ShallowTarget::Color(format)));
        if self.draw_geometry(pass) {
            drew = true;
        }
        if flowing && let Some(shallow) = self.shallow.as_mut() {
            let groups = WaterGroups {
                frame: &group,
                caustics: &group1,
                receive: &group2,
            };
            shallow.draw(pass, ShallowTarget::Color(format), &groups);
            drew = true;
        }
        if self.swash_enabled
            && let Some(mut draw_params) = self.swash_draw
            && let Some(depth) = self.depth.clone()
        {
            let scene = if self.composite { self.scene.clone() } else { None };
            let cached = self
                .swash_scene_group
                .as_ref()
                .filter(|(_, d, s)| *d == depth && *s == scene)
                .map(|(g, _, _)| g.clone());
            let scene_group = match cached {
                Some(g) => Some(g),
                None => {
                    let scene_view = scene.as_ref().unwrap_or(&self.stand_in_scene);
                    let built = self.swash.as_ref().and_then(|swash| {
                        swash.create_scene_bind_group(
                            scene_view,
                            &depth,
                            &self.ripple,
                            &self.ripple_sampler,
                            &self.clamp_sampler,
                        )
                    });
                    if let Some(g) = built.as_ref() {
                        self.swash_scene_group = Some((g.clone(), depth, scene));
                    }
                    built
                }
            };
            if let (Some(swash), Some(scene_group)) = (self.swash.as_mut(), scene_group) {
                if draw_params.sky_horizon[3] > 0.5 {
                    let encoded = matches!(
                        format,
                        wgpu::TextureFormat::Rgba8Unorm | wgpu::TextureFormat::Bgra8Unorm
                    );
                    draw_params.sky_horizon[3] = if encoded { 2.0 } else { 1.0 };
                }
                swash.draw(pass, format, &draw_params, &scene_group);
                drew = true;
            }
        }
        if drew {
            self.stats.frames_drawn += 1;
        }
        self.armed = false;
    }

    /// The body's mesh and swell ring. Returns whether any range was drawn.
    fn draw_geometry(&self, pass: &mut wgpu::RenderPass<'_>) -> bool {
        let mut drew = false;
        if let (Some(vb), Some(ib)) = (&self.vertex_buffer, &self.index_buffer)
            && self.index_count > 0
            && !self.mesh_draws.is_empty()
        {
            pass.set_vertex_buffer(0, vb.slice(..));
            pass.set_index_buffer(ib.slice(..), wgpu::IndexFormat::Uint32);
            for range in &self.mesh_draws {
                pass.draw_indexed(range.clone(), 0, 0..1);
            }
            drew = true;
        }
        if let (Some(vb), Some(ib)) = (&self.ring_vertex_buffer, &self.ring_index_buffer)
            && self.ring_index_count > 0
        {
            pass.set_vertex_buffer(0, vb.slice(..));
            pass.set_index_buffer(ib.slice(..), wgpu::IndexFormat::Uint32);
            for range in &self.ring_draws {
                pass.draw_indexed(range.clone(), 0, 0..1);
                drew = true;
            }
        }
        drew
    }

    /// Writes lava into `depth` after the colour pass (ADR-16606). Water-only frames return
    /// before any pass. The scene depth must be single-sample `Depth32Float`.
    fn draw_scene_depth(&mut self, encoder: &mut wgpu::CommandEncoder, depth: &wgpu::TextureView) {
        if !self.lava_drawn {
            return;
        }
        let tex = depth.texture();
        if tex.format() != wgpu::TextureFormat::Depth32Float || tex.sample_count() != 1 {
            return;
        }
        let Some(pipeline) = self.pipelines.get_lava_depth(&self.device) else {
            return;
        };
        let Some(group) = self.lava_bind_group() else {
            return;
        };
        let group1 = self.caustics.draw_group();
        let group2 = self.receive_group();
        let _span = tracing::info_span!("lava_depth").entered();
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("lava depth"),
            color_attachments: &[],
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: depth,
                depth_ops: Some(wgpu::Operations {
                    load: wgpu::LoadOp::Load,
                    store: wgpu::StoreOp::Store,
                }),
                stencil_ops: None,
            }),
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.set_bind_group(1, &group1, &[]);
        pass.set_bind_group(2, &group2, &[]);
        let _ = self.draw_geometry(&mut pass);
    }
}

/// The water bodies' GPU renderer. Cheap to clone (a shared handle).
///
/// A host that drives `regia_render::FrameRenderer` itself installs [`Self::layer`] with the
/// frame renderer's translucent layers, then sets the bodies, the clock and the tier before each
/// frame. [`super::WaterPlugin`] does all of that for an ECS app.
#[derive(Clone)]
pub struct WaterRenderer {
    gpu: Arc<Mutex<WaterGpu>>,
    layer: Arc<WaterLayer>,
}

impl std::fmt::Debug for WaterRenderer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WaterRenderer")
            .field("stats", &self.stats())
            .finish()
    }
}

impl WaterRenderer {
    /// Creates the renderer on `device`: the ripple map is uploaded and the HDR pipeline built.
    #[must_use]
    pub fn new(device: &RenderDevice) -> Self {
        let mut gpu = WaterGpu::new(device);
        let d = gpu.device.clone();
        let _ = gpu.pipelines.get(&d, wgpu::TextureFormat::Rgba16Float);
        let gpu = Arc::new(Mutex::new(gpu));
        Self {
            layer: Arc::new(WaterLayer {
                gpu: Arc::clone(&gpu),
            }),
            gpu,
        }
    }

    fn with<R>(&self, f: impl FnOnce(&mut WaterGpu) -> R) -> Option<R> {
        self.gpu.lock().ok().map(|mut gpu| f(&mut gpu))
    }

    /// Builds the pipelines for `formats` now, so the first frame that draws water compiles none.
    ///
    /// # Errors
    ///
    /// [`RenderError::Shader`] naming the first format whose pipeline failed.
    pub fn warm(&self, formats: &[wgpu::TextureFormat]) -> Result<(), RenderError> {
        self.with(|gpu| {
            let d = gpu.device.clone();
            for format in formats {
                if gpu.pipelines.get(&d, *format).is_none() {
                    return Err(RenderError::Shader(format!("water pipeline for {format:?}")));
                }
                if gpu.shallow.as_mut().is_some_and(|shallow| !shallow.warm(*format)) {
                    return Err(RenderError::Shader(format!(
                        "shallow water pipeline for {format:?}"
                    )));
                }
            }
            Ok(())
        })
        .unwrap_or(Ok(()))
    }

    /// Sets the bodies drawn from the next frame on (in order; at most [`MAX_BODIES`], invalid ones
    /// skipped). The mesh is rebuilt only when the bodies changed.
    pub fn set_bodies(&self, bodies: &[&WaterBody]) {
        self.with(|gpu| gpu.set_bodies(bodies));
    }

    /// Publishes this renderer's lava columns and `strength` for the heat-haze pass (ADR-16606).
    ///
    /// `strength` is clamped to 0..=4 by the pass. No lava body publishes no column, and the pass
    /// then records nothing. Call it after [`Self::set_bodies`], [`Self::set_clock`] and
    /// [`Self::set_origin_offset`].
    pub fn publish_lava_haze(&self, strength: f32) {
        self.with(|gpu| {
            let columns =
                super::lava::local_haze_sources(&gpu.source, gpu.clock.seconds(), gpu.origin_offset);
            let seconds = gpu.clock.seconds() as f32;
            regia_render::lava_haze::publish(&columns, strength, seconds);
        });
    }

    /// Sets each body's shore field, in the order of [`Self::set_bodies`] (spec 87; `None` for a
    /// body without one). High and Ultra bind up to [`MAX_SHORE_FIELDS`] of them.
    pub fn set_shores(&self, shores: &[Option<Arc<ShoreField>>]) {
        self.with(|gpu| {
            let same = gpu.shore.per_body.len() == shores.len()
                && gpu
                    .shore
                    .per_body
                    .iter()
                    .zip(shores)
                    .all(|(old, new)| match (old, new) {
                        (None, None) => true,
                        (Some(old), Some(new)) => Arc::ptr_eq(old, new),
                        _ => false,
                    });
            if !same {
                gpu.shore.per_body = shores.to_vec();
            }
        });
    }

    /// Sets the clock the next frame animates by.
    pub fn set_clock(&self, clock: WaterClock) {
        self.with(|gpu| gpu.clock = clock);
    }

    /// Copies the floater wake history. The draw samples it at the renderer clock.
    /// Passing `None` clears the wake without changing the simulation's field.
    pub fn set_wakes(&self, field: Option<&super::WakeField>) {
        self.with(|gpu| match field {
            Some(field) => gpu.wakes.clone_from(field),
            None => gpu.wakes = super::WakeField::default(),
        });
    }

    /// Copies the live contact-ripple sprites for the next draw (ADR-16548).
    ///
    /// An empty field clears the list. The map is rastered in `simulate`, centred on the camera
    /// after the origin offset, and is not read by buoyancy.
    pub fn set_contact_ripples(&self, field: &ContactRippleField) {
        self.with(|gpu| {
            gpu.contact_stamps.clear();
            field.push_stamps(&mut gpu.contact_stamps);
        });
    }

    /// The local origin in the bodies' space (`OriginOffset`, spec 78 § 12.2).
    pub fn set_origin_offset(&self, offset: [f32; 3]) {
        self.with(|gpu| gpu.origin_offset = offset);
    }

    /// Sets the world displacement field the next frame draws (ADR-16462,
    /// [`crate::WorldDisplacement`]): every surface rises by the field's height at its world
    /// position and tilts by its gradient, and the eye's underwater test answers the raised
    /// surface. A body's rest level is unchanged; an empty field draws as before.
    pub fn set_world_displacement(&self, field: &crate::WorldField) {
        self.with(|gpu| {
            gpu.world_rows = field.gpu_rows();
            gpu.world_field.clone_from(field);
            gpu.plane_cell = gpu.world_rows.narrowest_half_width().map(plane_cell_for);
            if gpu.plane_cell != gpu.built_plane_cell && !gpu.source.is_empty() {
                let source = gpu.source.clone();
                let refs: Vec<&WaterBody> = source.iter().collect();
                gpu.set_bodies(&refs);
            }
        });
    }

    /// Sets the tier.
    pub fn set_tier(&self, tier: WaterTier) {
        self.with(|gpu| gpu.tier = tier);
    }

    /// Overrides the fallback sky (`None`: [`WaterSky::from_ambient_lux`] of the ambient light).
    pub fn set_sky(&self, sky: Option<WaterSky>) {
        self.with(|gpu| gpu.sky = sky);
    }

    /// Sets the frame's ambient (sky) illuminance in lux, which lights the in-scatter, foam and ice
    /// and gives the fallback sky.
    pub fn set_ambient_lux(&self, lux: f32) {
        self.with(|gpu| gpu.ambient_lux = if lux.is_finite() { lux.max(0.0) } else { 0.0 });
    }

    /// Draws the FFT ocean on High and Ultra (`true`, the default) or the swell alone. Queries
    /// are not affected ([`super::WaterSettings::ocean_draw`]).
    pub fn set_ocean_draw(&self, draw: bool) {
        self.with(|gpu| gpu.ocean_draw = draw);
    }

    /// Forgets the ocean's lingering foam (ADR-2843): the next evolve restarts the history from
    /// no foam. Without a history this does nothing.
    pub fn reset_ocean_foam(&self) {
        self.with(|gpu| gpu.ocean.reset_history());
    }

    /// Hands over the frame renderer's camera-cut count
    /// ([`regia_render::FrameRenderer::camera_cut_count`]); a count that moved since the last call
    /// is a camera cut, and the ocean's lingering foam restarts (ADR-2843). `WaterPlugin` calls
    /// this before every frame, so a cut the frame renderer detects while drawing restarts the
    /// history on the next frame.
    pub fn set_camera_cuts(&self, count: u64) {
        self.with(|gpu| {
            if gpu.camera_cuts.is_some_and(|seen| seen != count) {
                gpu.ocean.reset_history();
                // The shafts' history too (ADR-3251).
                gpu.caustics.reset_history();
            }
            gpu.camera_cuts = Some(count);
        });
    }

    /// Sets the debug view.
    pub fn set_debug(&self, debug: WaterDebug) {
        self.with(|gpu| gpu.debug = debug);
    }

    /// Controls whether valid screen-space reflection hits blend over planar reflections
    /// (`true`, the default, ADR-15932) or planar reflections replace SSR directly (`false`).
    pub fn set_planar_ssr_blend(&self, blend: bool) {
        self.with(|gpu| gpu.planar_ssr_blend = blend);
    }

    /// Whether valid SSR hits currently blend over planar reflections.
    #[must_use]
    pub fn planar_ssr_blend(&self) -> bool {
        match self.gpu.lock() {
            Ok(gpu) => gpu.planar_ssr_blend,
            Err(_) => true,
        }
    }

    /// Times the water draw every `every` frames (0 stops; ADR-2342). Each timing draws the water
    /// once more into a private target and waits for the GPU, so leave it off in a shipped frame.
    pub fn set_gpu_timing(&self, every: u32) {
        self.with(|gpu| {
            gpu.timing_every = every;
            gpu.timing_frames = 0;
        });
    }

    /// Times one water draw for `camera` now (the same measurement as [`Self::set_gpu_timing`]):
    /// prepares the water for the view first. `Ok(None)` without `TIMESTAMP_QUERY` or without a
    /// body to draw.
    ///
    /// # Errors
    ///
    /// [`RenderError::Poll`] / [`RenderError::Readback`] when the readback fails.
    pub fn measure_gpu_ms(
        &self,
        depth: &wgpu::TextureView,
        camera: &LayerCamera,
    ) -> Result<Option<f32>, RenderError> {
        let Ok(mut gpu) = self.gpu.lock() else {
            return Ok(None);
        };
        let every = std::mem::take(&mut gpu.timing_every);
        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("water timing prepare"),
            });
        gpu.simulate(depth, camera, &mut encoder);
        gpu.queue.submit([encoder.finish()]);
        gpu.timing_every = every;
        gpu.time_draw(camera)
    }

    /// Turns frustum culling of the ring grid on or off (off by default; ADR-2342). The picture
    /// is the same either way; off draws every chunk in one call.
    pub fn set_ring_culling(&self, on: bool) {
        self.with(|gpu| gpu.ring_culling = on);
    }

    /// Turns the per-ring snap of the ring grid on or off (off by default; ADR-2342): on, each
    /// ring sits on its own lattice so the far rings move rarely and by whole steps
    /// ([`RingGrid::ring_shifts`]); off, every ring follows the inner grid's snap.
    pub fn set_ring_snap(&self, on: bool) {
        self.with(|gpu| gpu.ring_snap = on);
    }

    /// Turns the underwater view on or off (off by default; ADR-2342). Off draws nothing from
    /// below and does not fog the scene.
    pub fn set_underwater(&self, on: bool) {
        self.with(|gpu| gpu.underwater = on);
    }

    /// Tells the water renderer whether the D3 `UnderwaterMediumGpu` pass is handling the
    /// underwater medium and split waterline (`true` skips `fs_fog` to avoid double-fogging while
    /// keeping the surface underside and caustics/shafts active; ADR-16507).
    pub fn set_external_medium(&self, external: bool) {
        self.with(|gpu| gpu.external_medium = external);
    }

    /// Turns the water on or off without dropping the bodies.
    pub fn set_enabled(&self, enabled: bool) {
        self.with(|gpu| gpu.enabled = enabled);
    }

    /// Turns the shore travel-time refraction blend on or off (off by default; ADR-16308 § 4).
    /// On, the swell's phase and direction blend toward the travel-time field near the shore;
    /// off, the swell draws exactly as before the field was uploaded.
    pub fn set_shore_refraction(&self, on: bool) {
        self.with(|gpu| gpu.shore_refraction = on);
    }

    /// Enables and configures the shallow-water swash shore strip over `bed` (ADR-16505).
    ///
    /// # Errors
    ///
    /// Returns [`RenderError`] if `config` is invalid or the swash shader fails to compile.
    pub fn enable_swash(
        &self,
        config: super::swash::SwashConfig,
        bed: &dyn super::swash::SwashBedSource,
    ) -> Result<(), RenderError> {
        let Ok(mut gpu) = self.gpu.lock() else {
            return Err(RenderError::Shader("water renderer lock poisoned".into()));
        };
        if let Some(swash) = gpu.swash.as_mut() {
            swash
                .reconfigure(config, bed)
                .map_err(|e| RenderError::Shader(format!("invalid swash config: {e}")))?;
        } else {
            let swash =
                super::swash_gpu::SwashGpu::new(gpu.device.clone(), gpu.queue.clone(), config, bed, true)?;
            gpu.swash = Some(swash);
        }
        gpu.swash_enabled = true;
        Ok(())
    }

    /// Disables the shallow-water swash shore strip without dropping existing water bodies.
    pub fn disable_swash(&self) {
        self.with(|gpu| {
            gpu.swash_enabled = false;
            gpu.swash_draw = None;
        });
    }

    /// Pauses or resumes stepping the swash solver while keeping the current sheet visible.
    pub fn set_swash_paused(&self, paused: bool) {
        self.with(|gpu| gpu.swash_paused = paused);
    }

    /// World area `[min_x, min_z, max_x, max_z]` in which the swash strip is not drawn (spec 148 § 12).
    pub fn set_swash_owned(&self, area: Option<[f32; 4]>) {
        self.with(|gpu| gpu.swash_owned = area);
    }

    /// Draws the shallow-water window from `feed` (spec 148 § 13), or stops drawing it. Call it once after each
    /// step of the solver: the foam and the motion are measured between two calls. The first call builds the
    /// pipelines for every format this renderer has drawn into; `None` frees everything.
    ///
    /// The window borrows the look of the water beside it: nothing is drawn without a water body.
    pub fn set_shallow(&self, feed: Option<ShallowDrawFeed>) {
        self.with(|gpu| gpu.set_shallow(feed));
    }

    /// What the last frame drew of the shallow-water window; `None` while it is not drawn.
    #[must_use]
    pub fn shallow_draw_stats(&self) -> Option<ShallowDrawStats> {
        self.with(|gpu| gpu.shallow.as_ref().map(ShallowDraw::stats))
            .flatten()
    }

    /// Reads the shallow-water window's picture maps back. It stalls the frame: for tests and tools.
    ///
    /// # Errors
    ///
    /// [`RenderError`] when the wait or the mapping fails.
    pub fn read_shallow_maps(&self) -> Result<Option<ShallowMaps>, RenderError> {
        self.with(|gpu| match gpu.shallow.as_ref() {
            Some(shallow) => shallow.read_maps(),
            None => Ok(None),
        })
        .unwrap_or(Ok(None))
    }

    /// Records the shallow-water window's screen motion into `target`, an `Rgba16Float` texture of the view's size
    /// that keeps its contents elsewhere: previous minus current position in uv, as the scene's motion vectors.
    /// The view is the one this renderer last prepared; `previous` is the camera of the frame before. `false` when
    /// nothing of the window was drawn.
    ///
    /// Water is drawn after the temporal resolve, so the frame renderer does not read this itself: it is for a
    /// host whose upscaler takes the water's motion.
    pub fn record_shallow_motion(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        previous: &LayerCamera,
    ) -> bool {
        self.with(|gpu| gpu.record_shallow_motion(encoder, target, previous))
            .unwrap_or(false)
    }

    /// Simulated time of the swash (s); 0 while it is off.
    pub(crate) fn swash_time(&self) -> f32 {
        self.with(|gpu| gpu.swash.as_ref().map(super::swash_gpu::SwashGpu::sim_time))
            .flatten()
            .unwrap_or(0.0)
    }

    /// Uploads updated bed elevations (for example after a crater dig) while conserving water
    /// depth per cell.
    pub fn sync_swash_bed(&self, bed: &dyn super::swash::SwashBedSource) {
        self.with(|gpu| {
            if let Some(swash) = gpu.swash.as_mut() {
                swash.sync_bed(bed);
            }
        });
    }

    /// Replaces the strip's bed with `bed` and restarts its water from still sea level, for a
    /// change of bed source. Use [`Self::sync_swash_bed`] for a local edit of the same bed.
    pub fn rebuild_swash_bed(&self, bed: &dyn super::swash::SwashBedSource) {
        self.with(|gpu| {
            if let Some(swash) = gpu.swash.as_mut() {
                swash.rebuild_bed(bed);
            }
        });
    }

    /// Reads the strip's cells back from the GPU.
    #[cfg(test)]
    pub(super) fn swash_readback(&self) -> super::swash_gpu::SwashReadback {
        self.with(|gpu| {
            gpu.swash
                .as_ref()
                .expect("swash strip")
                .readback()
                .expect("readback")
        })
        .expect("water renderer")
    }

    /// Shifts the active swash strip to `new_origin` on the GPU without resetting overlapping
    /// cells (ADR-16528). Returns `true` if overlapping state was preserved.
    pub fn recenter_swash(&self, new_origin: [f32; 2], bed: &dyn super::swash::SwashBedSource) -> bool {
        self.with(|gpu| {
            gpu.swash
                .as_mut()
                .is_some_and(|swash| swash.recenter(new_origin, bed))
        })
        .unwrap_or(false)
    }

    /// Schedules a reset of the swash strip back to still sea level on the next step.
    pub fn reset_swash(&self) {
        self.with(|gpu| {
            if let Some(swash) = gpu.swash.as_mut() {
                swash.reset();
            }
        });
    }

    /// Advances the GPU swash compute pass immediately by `dt` seconds (for headless warmup
    /// before capturing a frame). Returns the number of substeps executed.
    pub fn step_swash_once(&self, dt: f32) -> u32 {
        self.with(|gpu| {
            let Some(swash) = gpu.swash.as_mut() else {
                return 0;
            };
            let mut encoder = gpu
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("water swash warmup step"),
                });
            let steps = swash.step(&mut encoder, dt);
            gpu.queue.submit([encoder.finish()]);
            steps
        })
        .unwrap_or(0)
    }

    /// Lightweight metadata stats for the GPU swash solver (no readback stall).
    #[must_use]
    pub fn swash_stats(&self) -> super::swash::SwashStats {
        self.with(|gpu| {
            if gpu.swash_enabled
                && let Some(swash) = gpu.swash.as_ref()
            {
                swash.stats()
            } else {
                super::swash::SwashStats::default()
            }
        })
        .unwrap_or_default()
    }

    /// Full swash stats including GPU readback of water volume, max depth, speed, foam, and
    /// wetness cell counts. Blocks until the GPU completes.
    ///
    /// # Errors
    ///
    /// Returns [`RenderError`] if swash is not initialized or readback fails.
    pub fn swash_stats_readback(&self) -> Result<super::swash::SwashStats, RenderError> {
        let Ok(gpu) = self.gpu.lock() else {
            return Err(RenderError::Readback("water renderer lock poisoned".into()));
        };
        let swash = gpu
            .swash
            .as_ref()
            .ok_or_else(|| RenderError::Readback("swash solver is not initialized".into()))?;
        swash.stats_with_readback()
    }

    /// Returns the exported [`super::swash::SwashWetnessMask`] carrying the live `Rg32Float` GPU
    /// texture view when swash is enabled.
    #[must_use]
    pub fn swash_wetness_mask(&self) -> super::swash::SwashWetnessMask {
        self.with(|gpu| {
            if gpu.swash_enabled
                && let Some(swash) = gpu.swash.as_ref()
            {
                swash.wetness_mask()
            } else {
                super::swash::SwashWetnessMask::default()
            }
        })
        .unwrap_or_default()
    }

    /// What the caustic passes did (ADR-2432); all zero while no body has caustics on.
    #[must_use]
    pub fn caustic_stats(&self) -> CausticStats {
        self.with(|gpu| gpu.caustics.stats).unwrap_or_default()
    }

    /// Binds the frame's sun shadow for the shaft march (ADR-3251), or unbinds it (`None`, the
    /// default: the march is unshadowed and its output the same bytes as without this call). The
    /// engine frame hands its cascade over each frame when the host wires it (the
    /// translucent-layer hookup); a host with its own shadow map may call this itself.
    pub fn set_sun_shadow(&self, shadow: Option<WaterSunShadow>) {
        self.with(|gpu| gpu.caustics.sun_shadow = shadow);
    }

    /// Per body of [`Self::set_bodies`] (in that order), whether the last frame drew its FFT ocean
    /// (ADR-3251): `false` for a body without one, and for an ocean the renderer left to its swell
    /// (Low, the `ocean_draw` switch off, a grid too large for the device, another spectrum than
    /// the frame's ocean). Written into `out` (cleared first), so a caller that keeps the vector
    /// allocates nothing per frame. Empty until a frame ran.
    pub fn oceans_drawn_into(&self, out: &mut Vec<bool>) {
        out.clear();
        self.with(|gpu| out.extend_from_slice(&gpu.oceans_drawn));
    }

    /// Checks that this renderer's device can run `ocean`'s compute pass at `grid` texels per
    /// side (ADR-3251), with its lingering-foam history if it has one.
    ///
    /// # Errors
    ///
    /// The [`OceanGridError`] the renderer's size check refuses the grid with (it then draws that
    /// ocean as swell); a poisoned lock reports nothing.
    pub fn check_ocean_grid(&self, ocean: &FftOcean, grid: u32) -> Result<(), OceanGridError> {
        self.with(|gpu| {
            super::ocean_gpu::check_ocean_grid(
                &gpu.device.limits(),
                grid,
                super::ocean_gpu::has_history(ocean),
            )
        })
        .unwrap_or(Ok(()))
    }

    /// Restarts the shafts' temporal history (ADR-3251), as a camera cut does.
    pub fn reset_shaft_history(&self) {
        self.with(|gpu| gpu.caustics.reset_history());
    }

    /// The shafts the last frame's draw sampled, read back from the GPU (ADR-3251): the
    /// accumulation when a resolve ran, else the raw half-resolution march; `[r, g, b, a]` per
    /// texel, row by row, and the size. `None` before the first shaft pass. Blocks until the GPU
    /// is done: for checks, not per frame.
    pub fn read_shafts(&self) -> Option<(Vec<[f32; 4]>, [u32; 2])> {
        self.with(|gpu| gpu.caustics.read_shafts()).flatten()
    }

    /// The caustic tile as the last tile pass wrote it: `CAUSTIC_TILE_SIZE²` texels of
    /// `[tr J, det J, dr_x, dr_z]` (see [`super::caustics`]), read back from the GPU. `None`
    /// before the first tile pass. Blocks until the GPU is done.
    #[must_use]
    pub fn read_caustic_tile(&self) -> Option<Vec<[f32; 4]>> {
        self.with(|gpu| gpu.caustics.read_tile()).flatten()
    }

    /// What the last frame drew.
    #[must_use]
    pub fn stats(&self) -> WaterFrameStats {
        self.with(|gpu| gpu.stats).unwrap_or_default()
    }

    /// Places ring-grid vertices on the GPU with the vertex shader's own math (`ring_world`, run
    /// by the compute entry [`PROBE_ENTRY`]), for the swell bodies set last and a view from
    /// `camera`: each `(body slot, offset from the grid's center)` gives the world position the
    /// vertex is drawn at. Also returns the grid and its center, so a test can compare with
    /// [`ring_vertex`] and [`WaterBody::surface`]. Blocks until the GPU is done.
    ///
    /// # Errors
    ///
    /// [`RenderError::Shader`] when the probe pipeline does not build (or no swell body is set),
    /// [`RenderError::Poll`] / [`RenderError::Readback`] when the readback fails.
    pub fn probe_ring_vertices(
        &self,
        camera: &LayerCamera,
        points: &[(u32, [f32; 2])],
    ) -> Result<RingProbe, RenderError> {
        let Ok(mut gpu) = self.gpu.lock() else {
            return Err(RenderError::Shader("water renderer lock poisoned".into()));
        };
        gpu.prepare_shore();
        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("water ocean probe"),
            });
        gpu.evolve_ocean(&mut encoder);
        gpu.queue.submit([encoder.finish()]);
        let frame = gpu
            .prepare_swell(camera)
            .ok_or_else(|| RenderError::Shader("no swell body to probe".into()))?;
        let positions = gpu.run_probe(points)?;
        Ok(RingProbe {
            grid: frame.grid,
            origin: frame.origin,
            shifts: frame.shifts,
            positions,
        })
    }

    /// Evolves the frame's ocean to the clock if needed and reads its maps back (`None` with no
    /// ocean drawn: Low, the switch off, no ocean body). For the CPU mirror's checks. Blocks until
    /// the GPU is done.
    ///
    /// # Errors
    ///
    /// [`RenderError::Shader`] on a poisoned lock, [`RenderError::Poll`] and
    /// [`RenderError::Readback`] when the readback fails.
    pub fn read_ocean_maps(&self) -> Result<Option<OceanMaps>, RenderError> {
        let Ok(mut gpu) = self.gpu.lock() else {
            return Err(RenderError::Shader("water renderer lock poisoned".into()));
        };
        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("water ocean read"),
            });
        gpu.evolve_ocean(&mut encoder);
        gpu.queue.submit([encoder.finish()]);
        gpu.ocean.read_maps(&gpu.device, &gpu.queue)
    }

    /// Times the FFT ocean's compute pass at `size` texels on this renderer's device (ADR-2126),
    /// on a simulation of its own: the frame's maps are not disturbed. `None` when `size` is not
    /// one of [`super::ocean::OCEAN_GRIDS`] or the device cannot run it. Blocks until the GPU is
    /// done, for each of the `frames`, so use it for checks, not per frame.
    ///
    /// # Errors
    ///
    /// [`RenderError::Shader`] on a poisoned lock, [`RenderError::Poll`] and
    /// [`RenderError::Readback`] when reading the timestamps fails.
    pub fn measure_ocean_cost(
        &self,
        ocean: &FftOcean,
        size: u32,
        frames: u32,
    ) -> Result<Option<OceanCost>, RenderError> {
        let Ok(mut guard) = self.gpu.lock() else {
            return Err(RenderError::Shader("water renderer lock poisoned".into()));
        };
        let gpu = &mut *guard;
        gpu.ocean.measure(&gpu.device, &gpu.queue, ocean, size, frames)
    }

    /// The compute pass of the FFT ocean, for [`regia_render::FrameRenderer::register_pass`]: it
    /// evolves the maps at the `after_opaque` slot and shows in `render.graph`. `WaterPlugin`
    /// registers it when a body has an ocean. A host that does not gets the same evolve from
    /// the layer's `simulate`, unlisted.
    #[must_use]
    pub fn ocean_pass(&self) -> Box<dyn FramePass> {
        Box::new(OceanPass {
            gpu: Arc::clone(&self.gpu),
        })
    }

    /// Records the latest GPU duration (ms) of the water's own pass inside the frame renderer
    /// ([`regia_render::GpuTimings::water_ms`], ADR-11579), reported in `water.state`.
    pub fn set_frame_gpu_ms(&self, ms: f32) {
        if let Ok(mut gpu) = self.gpu.lock() {
            gpu.stats.frame_gpu_ms = if ms.is_finite() && ms >= 0.0 { ms } else { 0.0 };
        }
    }

    /// The translucent layer to install on the frame renderer.
    #[must_use]
    pub fn layer(&self) -> Arc<dyn TranslucentLayer> {
        self.layer.clone()
    }

    /// `true` when `layer` is this renderer's layer ([`Self::layer`]); compares the data
    /// pointers only.
    #[must_use]
    pub fn owns_layer(&self, layer: &Arc<dyn TranslucentLayer>) -> bool {
        std::ptr::eq(
            Arc::as_ptr(layer).cast::<()>(),
            Arc::as_ptr(&self.layer).cast::<()>(),
        )
    }
}

/// The ocean's compute pass at the `after_opaque` slot ([`WaterRenderer::ocean_pass`]).
struct OceanPass {
    gpu: Arc<Mutex<WaterGpu>>,
}

impl FramePass for OceanPass {
    fn name(&self) -> &str {
        OCEAN_PASS_NAME
    }

    fn slot(&self) -> GraphSlot {
        GraphSlot::AfterOpaque
    }

    fn writes(&self) -> &[&'static str] {
        &["water_ocean_maps"]
    }

    fn record(&mut self, ctx: &mut FramePassContext<'_>) -> Result<(), String> {
        let mut gpu = self
            .gpu
            .lock()
            .map_err(|_| "water renderer lock poisoned".to_string())?;
        gpu.evolve_ocean(ctx.encoder);
        Ok(())
    }

    fn capture_snapshot(&self) -> Option<Box<dyn FramePass>> {
        Some(Box::new(OceanPass {
            gpu: Arc::clone(&self.gpu),
        }))
    }
}

/// The [`TranslucentLayer`] of a [`WaterRenderer`].
struct WaterLayer {
    gpu: Arc<Mutex<WaterGpu>>,
}

impl TranslucentLayer for WaterLayer {
    fn simulate(&self, depth: &wgpu::TextureView, camera: &LayerCamera, encoder: &mut wgpu::CommandEncoder) {
        if let Ok(mut gpu) = self.gpu.lock() {
            gpu.simulate(depth, camera, encoder);
        }
    }

    fn draw(&self, pass: &mut wgpu::RenderPass<'_>, format: wgpu::TextureFormat) {
        if let Ok(mut gpu) = self.gpu.lock() {
            gpu.record(pass, format);
        }
    }

    fn participates_in_hdr(&self) -> bool {
        true
    }

    fn draw_hdr(&self, pass: &mut wgpu::RenderPass<'_>, format: wgpu::TextureFormat) {
        self.draw(pass, format);
    }

    fn draw_scene_depth(&self, encoder: &mut wgpu::CommandEncoder, depth: &wgpu::TextureView) {
        if let Ok(mut gpu) = self.gpu.lock() {
            gpu.draw_scene_depth(encoder, depth);
        }
    }

    fn bind_decal_targets(&self, _receiver: Option<&wgpu::TextureView>, scene: Option<&wgpu::TextureView>) {
        if let Ok(mut gpu) = self.gpu.lock() {
            gpu.scene = scene.cloned();
        }
    }

    fn wants_scene_after_decals(&self) -> bool {
        self.gpu.lock().is_ok_and(|gpu| gpu.armed && gpu.composite)
    }

    fn has_decals(&self) -> bool {
        false
    }

    fn set_outdoor_portals(&self, portals: Option<&regia_render::viscells::OutdoorPortals>) {
        if let Ok(mut gpu) = self.gpu.lock() {
            match portals {
                Some(portals) => gpu.portals.clone_from(portals),
                None => gpu.portals.clear(),
            }
        }
    }

    fn capture_name(&self) -> &str {
        "water"
    }

    fn capture_snapshot(&self) -> Option<Arc<dyn TranslucentLayer>> {
        Some(Arc::new(WaterLayer {
            gpu: Arc::clone(&self.gpu),
        }))
    }

    fn bind_light_shadows(&self, shadows: Option<&LayerLightShadows<'_>>) {
        if let Ok(mut gpu) = self.gpu.lock() {
            gpu.receive.take(shadows);
        }
    }

    fn is_water_pass(&self) -> bool {
        self.gpu.lock().is_ok_and(|gpu| gpu.armed)
    }

    fn bind_planar_reflection(&self, reflection: Option<&LayerPlanarReflection<'_>>) {
        if let Ok(mut gpu) = self.gpu.lock() {
            gpu.take_planar(reflection);
        }
    }

    fn bind_fog(&self, fog: Option<&LayerFog<'_>>) {
        if let Ok(mut gpu) = self.gpu.lock() {
            gpu.take_fog(fog);
        }
    }

    fn publishes_water_surface(&self) -> bool {
        true
    }

    fn set_publish_water_surface(&self, publish: bool) {
        if let Ok(mut gpu) = self.gpu.lock() {
            gpu.publish_water_surface = publish;
        }
    }

    fn water_surface(&self) -> Option<LayerWaterSurface> {
        self.gpu.lock().ok().and_then(|gpu| gpu.published_surface.clone())
    }
}

/// The group 2 outdoor fog stand-in (ADR-15783): one clear-air `Rgba16Float` texel `(0, 0, 0, 1)`,
/// never sampled when outdoor fog flags are 0.
fn fog_stand_in(device: &RenderDevice) -> wgpu::TextureView {
    let texture = device.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("water outdoor fog stand-in"),
        size: wgpu::Extent3d {
            width: 1,
            height: 1,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba16Float,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    // IEEE f16: 0.0 = 0x0000, 1.0 = 0x3c00.
    let clear: [u16; 4] = [0x0000, 0x0000, 0x0000, 0x3c00];
    device.queue.write_texture(
        texture.as_image_copy(),
        bytemuck::cast_slice(&clear),
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(8),
            rows_per_image: Some(1),
        },
        wgpu::Extent3d {
            width: 1,
            height: 1,
            depth_or_array_layers: 1,
        },
    );
    texture.create_view(&wgpu::TextureViewDescriptor::default())
}

/// The group 2 planar reflection stand-in (ADR-14835): one black texel, never sampled (no slot
/// bit is set without a reflection).
fn planar_stand_in(device: &RenderDevice) -> wgpu::TextureView {
    let texture = device.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("water planar reflection stand-in"),
        size: wgpu::Extent3d {
            width: 1,
            height: 1,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8UnormSrgb,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    device.queue.write_texture(
        texture.as_image_copy(),
        &[0, 0, 0, 255],
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(4),
            rows_per_image: Some(1),
        },
        wgpu::Extent3d {
            width: 1,
            height: 1,
            depth_or_array_layers: 1,
        },
    );
    texture.create_view(&wgpu::TextureViewDescriptor::default())
}

/// The group 2 stand-ins (ADR-10495): one zeroed tile (no light names it) and a 1 x 1 texel at the
/// far plane (lit).
fn receive_stand_ins(device: &RenderDevice) -> (wgpu::Buffer, wgpu::TextureView) {
    let d = &device.device;
    let tiles = d.create_buffer(&wgpu::BufferDescriptor {
        label: Some("water light shadow tiles stand-in"),
        size: super::receive::EXTRA_LIGHT_TILE_BYTES,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let atlas = d.create_texture(&wgpu::TextureDescriptor {
        label: Some("water light shadow atlas stand-in"),
        size: wgpu::Extent3d {
            width: 1,
            height: 1,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::R32Float,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    device.queue.write_texture(
        atlas.as_image_copy(),
        &1.0f32.to_le_bytes(),
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(4),
            rows_per_image: Some(1),
        },
        wgpu::Extent3d {
            width: 1,
            height: 1,
            depth_or_array_layers: 1,
        },
    );
    (tiles, atlas.create_view(&wgpu::TextureViewDescriptor::default()))
}

/// Each body's index range in `mesh` (bodies are appended whole, in order) and the box its surface
/// stays in without a world displacement: the box of its vertices, and for a lake with waves, whose
/// vertices the shader lifts and lowers, the height range of [`WaterBody::bounds_on`].
fn mesh_body_ranges(
    mesh: &WaterMesh,
    bodies: &[WaterBody],
    slots: &[Option<u32>],
) -> Vec<(std::ops::Range<u32>, [f32; 3], [f32; 3])> {
    let mut out: Vec<(std::ops::Range<u32>, [f32; 3], [f32; 3])> = Vec::new();
    let mut current: Option<u32> = None;
    for (k, index) in mesh.indices.iter().enumerate() {
        let Some(vertex) = mesh.vertices.get(*index as usize) else {
            continue;
        };
        let p = vertex.position;
        let k = k as u32;
        match out.last_mut() {
            Some((range, lo, hi)) if current == Some(vertex.body) && range.end == k => {
                range.end = k + 1;
                for axis in 0..3 {
                    lo[axis] = lo[axis].min(p[axis]);
                    hi[axis] = hi[axis].max(p[axis]);
                }
            }
            _ => {
                current = Some(vertex.body);
                let waving = bodies
                    .iter()
                    .zip(slots)
                    .find(|(body, slot)| **slot == Some(vertex.body) && body.active_swell().is_some());
                let (mut lo, mut hi) = (p, p);
                if let Some((body, _)) = waving {
                    let (low, high) = body.bounds_on(true);
                    lo[1] = lo[1].min(low[1]);
                    hi[1] = hi[1].max(high[1]);
                }
                out.push((k..k + 1, lo, hi));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn camera(hdr: bool) -> LayerCamera {
        LayerCamera {
            eye: [0.0, 2.0, 0.0],
            target: [10.0, 0.0, 0.0],
            up: [0.0, 1.0, 0.0],
            fov_y: 0.9,
            near: 0.1,
            far: 2000.0,
            width: 2560,
            height: 1440,
            exposure: 2.5e-5 / 4.0e-5,
            display_exposure: 2.5e-5,
            hdr,
            sun_direction: [0.3, 0.2, 0.1],
            sun_color: [1.0, 0.9, 0.8],
            sun_illuminance: 80_000.0,
            sky_ambient: None,
        }
    }

    fn inputs(tier: WaterTier, composite: bool, obstacles: u32) -> FrameInputs {
        FrameInputs {
            tier,
            composite,
            obstacles,
            sky: WaterSky::from_ambient_lux(20_000.0),
            ambient_lux: 20_000.0,
            debug: WaterDebug::Off,
            underwater_view: false,
            underwater: None,
            extra: [[0.0; 4]; 2 * MAX_EXTRA_DIRECTIONAL],
            origin: [0.0; 3],
            planar: None,
            fog: None,
            world: crate::WorldRows::default(),
            swash: None,
            contact_half: 0.0,
            planar_ssr_blend: true,
        }
    }

    #[test]
    fn uniform_is_a_pure_function_of_camera_clock_and_tier() {
        let clock = WaterClock {
            tick: 600,
            ..WaterClock::default()
        };
        let a = frame_uniform(&camera(true), &clock, &inputs(WaterTier::High, true, 3));
        let b = frame_uniform(&camera(true), &clock, &inputs(WaterTier::High, true, 3));
        assert_eq!(bytemuck::bytes_of(&a), bytemuck::bytes_of(&b));
        let later = WaterClock { tick: 601, ..clock };
        let c = frame_uniform(&camera(true), &later, &inputs(WaterTier::High, true, 3));
        assert_ne!(a.flow, c.flow);
        assert_ne!(a.scroll, c.scroll);
        // HDR: radiance × pre-exposure (4e-5 here).
        assert!(
            (a.sun_dir[3] - 80_000.0 * 4.0e-5).abs() < 1.0e-3,
            "{:?}",
            a.sun_dir
        );
        // The sun direction is normalized.
        let l = (a.sun_dir[0].powi(2) + a.sun_dir[1].powi(2) + a.sun_dir[2].powi(2)).sqrt();
        assert!((l - 1.0).abs() < 1.0e-5);
        assert_eq!(a.mode, [1.0, 24.0, 3.0, 0.0]);
        assert_eq!(a.coarse[3], 1.0);
        // The inverse really inverts.
        let vp = regia_core::glam::Mat4::from_cols_array_2d(&a.view_proj);
        let inv = regia_core::glam::Mat4::from_cols_array_2d(&a.inv_view_proj);
        assert!((vp * inv).abs_diff_eq(regia_core::glam::Mat4::IDENTITY, 1.0e-3));
    }

    #[test]
    fn low_tier_and_display_pass_turn_the_rays_off() {
        let clock = WaterClock::default();
        let low = frame_uniform(&camera(true), &clock, &inputs(WaterTier::Low, false, 0));
        assert_eq!(low.mode[0], 0.0);
        assert_eq!(low.mode[1], 0.0);
        assert_eq!(low.misc[1], 0.0);
        assert_eq!(low.coarse[3], 0.0);
        let display = frame_uniform(&camera(false), &clock, &inputs(WaterTier::Ultra, false, 0));
        assert_eq!(display.mode[3], 1.0);
        assert!((display.sun_dir[3] - 80_000.0 * 2.5e-5).abs() < 1.0e-4);
        // A broken exposure falls back to 1 instead of NaN.
        let mut broken = camera(true);
        broken.exposure = 0.0;
        let u = frame_uniform(&broken, &clock, &inputs(WaterTier::High, true, 0));
        assert!(u.sun_dir[3].is_finite());
    }

    #[test]
    fn nearest_obstacles_are_sorted_and_capped() {
        let obstacles: Vec<WaterObstacle> = (0..100)
            .map(|i| WaterObstacle {
                position: [100.0 - i as f32, 0.0, 0.0],
                radius: 0.3,
                strength: 1.0,
            })
            .collect();
        let near = nearest_obstacles(&obstacles, [0.0, 5.0, 0.0], 32);
        assert_eq!(near.len(), 32);
        assert_eq!(near[0][0], 1.0);
        assert!(near.windows(2).all(|w| w[0][0] <= w[1][0]));
        assert!(nearest_obstacles(&obstacles, [0.0; 3], 500).len() == MAX_OBSTACLES);
        assert!(nearest_obstacles(&obstacles, [0.0; 3], 0).is_empty());
    }

    #[test]
    fn sky_from_ambient_is_bluer_overhead() {
        let sky = WaterSky::from_ambient_lux(std::f32::consts::PI * 1000.0);
        assert!(sky.zenith[2] > sky.zenith[0]);
        assert!((sky.horizon[1] - 1100.0).abs() < 1.0);
        assert_eq!(WaterSky::from_ambient_lux(f32::NAN).zenith, [0.0; 3]);
    }

    /// Every `@group(0) @binding(N)` declaration of `src`, as `(N, "var<...> name: type")`.
    fn declared_bindings(src: &str) -> Vec<(u32, String)> {
        src.lines()
            .filter_map(|line| {
                let rest = line.trim().strip_prefix("@group(0) @binding(")?;
                let (n, decl) = rest.split_once(')')?;
                Some((n.parse().ok()?, decl.trim().trim_end_matches(';').to_string()))
            })
            .collect()
    }

    /// The water's bindings are pinned (ADR-2342, ADR-16548): the shader declares exactly bindings
    /// 0..=13 in this order and form, the FFT ocean's maps and uniform at 11 and 12 next to the
    /// swell (8) and the shore (9, 10), and the contact-ripple map at 13; the layout gives each
    /// the kind and stages the shader needs (the ring grid's vertex stage reads the swell, the
    /// shore and the ocean); and the ocean's compute shader keeps its own five. A merge that
    /// moves, renames or drops one fails here.
    #[test]
    fn bind_layout_is_pinned() {
        let pinned: [(u32, &str); 14] = [
            (0, "var<uniform> frame: Frame"),
            (1, "var<uniform> bodies: Bodies"),
            (2, "var<uniform> obstacles: Obstacles"),
            (3, "var depth_tex: texture_depth_2d"),
            (4, "var scene_tex: texture_2d<f32>"),
            (5, "var ripple_tex: texture_2d<f32>"),
            (6, "var ripple_samp: sampler"),
            (7, "var clamp_samp: sampler"),
            (8, "var<uniform> swell: Swell"),
            (9, "var shore_tex: texture_2d_array<f32>"),
            (10, "var<uniform> shore: Shore"),
            (11, "var ocean_tex: texture_2d_array<f32>"),
            (12, "var<uniform> ocean: Ocean"),
            (13, "var contact_tex: texture_2d<f32>"),
        ];
        let declared = declared_bindings(SHADER);
        let expected: Vec<(u32, String)> = pinned.iter().map(|(n, d)| (*n, (*d).to_string())).collect();
        assert_eq!(declared, expected, "water_body.wgsl bindings moved");
        let vf = wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT;
        let f = wgpu::ShaderStages::FRAGMENT;
        let entries = bind_layout_entries();
        let stages: Vec<(u32, wgpu::ShaderStages)> =
            entries.iter().map(|e| (e.binding, e.visibility)).collect();
        assert_eq!(
            stages,
            vec![
                (0, vf),
                (1, f),
                (2, f),
                (3, f),
                (4, f),
                (5, f),
                (6, f),
                (7, f),
                (8, vf),
                (9, vf),
                (10, vf),
                (11, vf),
                (12, vf),
                (13, f),
            ]
        );
        for (entry, (n, decl)) in entries.iter().zip(&pinned) {
            let kind_ok = match entry.ty {
                wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    ..
                } => decl.starts_with("var<uniform>"),
                wgpu::BindingType::Sampler(_) => decl.ends_with(": sampler"),
                wgpu::BindingType::Texture {
                    sample_type,
                    view_dimension,
                    ..
                } => match (sample_type, view_dimension) {
                    (wgpu::TextureSampleType::Depth, wgpu::TextureViewDimension::D2) => {
                        decl.ends_with("texture_depth_2d")
                    }
                    (wgpu::TextureSampleType::Float { .. }, wgpu::TextureViewDimension::D2) => {
                        decl.ends_with("texture_2d<f32>")
                    }
                    (
                        wgpu::TextureSampleType::Float { filterable: false },
                        wgpu::TextureViewDimension::D2Array,
                    ) => decl.ends_with("texture_2d_array<f32>"),
                    _ => false,
                },
                _ => false,
            };
            assert!(kind_ok, "binding {n}: layout {:?} vs shader `{decl}`", entry.ty);
        }
        // The underwater view adds entry points, not bindings.
        for entry in ["fn vs_fog(", "fn fs_fog(", "fn underside(", "fn ring_shift("] {
            assert!(SHADER.contains(entry), "{entry}");
        }
        assert_eq!(
            declared_bindings(super::super::ocean_gpu::OCEAN_SHADER),
            vec![
                (0, "var<uniform> params: Params".to_string()),
                (1, "var<storage, read> modes: array<vec4<f32>>".to_string()),
                (2, "var<storage, read> twiddles: array<vec2<f32>>".to_string()),
                (3, "var<storage, read> src: array<vec4<f32>>".to_string()),
                (4, "var<storage, read_write> dst: array<vec4<f32>>".to_string()),
            ],
            "water_ocean.wgsl bindings moved"
        );
    }

    /// The ocean's reach bounds the drawn maps at the instant, on the query grid and on a finer
    /// one (its extra modes added by their strict bound), and is far tighter than the strict bound
    /// of every mode, so culling over an ocean can drop chunks.
    #[test]
    fn ocean_reach_bounds_the_drawn_maps() {
        let ocean = FftOcean {
            wind_speed: 14.0,
            ..FftOcean::default()
        };
        for seconds in [0.0, 10.0, 1234.5] {
            for size in [super::super::ocean::OCEAN_QUERY_SIZE, 256] {
                let (rise, shift) = ocean_reach(&ocean, size, seconds);
                let drawn = super::super::ocean::frame_of(&ocean, seconds, size);
                assert!(
                    drawn.max_rise() <= rise,
                    "{size} {seconds}: {} > {rise}",
                    drawn.max_rise()
                );
                assert!(
                    drawn.max_shift() <= shift,
                    "{size} {seconds}: {} > {shift}",
                    drawn.max_shift()
                );
                let strict = super::super::ocean::tables_for(&ocean, size);
                assert!(rise < 0.5 * strict.rise_bound, "{rise} vs {}", strict.rise_bound);
            }
        }
    }

    /// Ring culling reads the tick's query frame: a cold tick transforms once, and the cull, a
    /// second cull and a surface query of that tick share the frame (no second transform). The
    /// reach is the frame's tight peak, well under the strict spectral bound, which culled nothing
    /// over an ocean (ADR-5555).
    #[test]
    fn ring_cull_reach_is_tight_and_transforms_once_a_tick() {
        use super::super::ocean::OCEAN_QUERY_SIZE;
        let ocean = FftOcean {
            seed: 0xC011_u32,
            ..FftOcean::default()
        };
        let seconds = 4242.5;
        super::super::ocean::test_reset_ocean_counts();
        let before = super::super::ocean::test_ocean_evolves();
        let (rise, shift) = ring_cull_reach(&ocean, OCEAN_QUERY_SIZE, seconds);
        assert_eq!(
            super::super::ocean::test_ocean_evolves(),
            before + 1,
            "a cold ring reach transforms once"
        );
        let strict = super::super::ocean::tables_for(&ocean, OCEAN_QUERY_SIZE);
        assert!(rise < 0.5 * strict.rise_bound, "{rise} vs {}", strict.rise_bound);
        assert!(
            shift < 0.5 * strict.shift_bound,
            "{shift} vs {}",
            strict.shift_bound
        );
        let mid = super::super::ocean::test_ocean_evolves();
        let frame = super::super::ocean::frame_at(&ocean, seconds);
        let (rise2, shift2) = ring_cull_reach(&ocean, OCEAN_QUERY_SIZE, seconds);
        assert_eq!(
            super::super::ocean::test_ocean_evolves(),
            mid,
            "the tick's frame is reused by the query and the second cull"
        );
        let want = reach_from_frame(&frame, &ocean, OCEAN_QUERY_SIZE);
        assert!((rise - want.0).abs() < 1.0e-4 && (shift - want.1).abs() < 1.0e-4);
        assert!((rise2 - want.0).abs() < 1.0e-4 && (shift2 - want.1).abs() < 1.0e-4);
    }

    /// An eye above the ocean's height bound is not underwater, and does not build a frame.
    #[test]
    fn underwater_above_the_bound_does_not_build_a_frame() {
        use super::super::ocean::OCEAN_QUERY_SIZE;
        let ocean = FftOcean {
            seed: 0x0E1E_u32,
            ..FftOcean::default()
        };
        let strict = super::super::ocean::tables_for(&ocean, OCEAN_QUERY_SIZE);
        let mut body = WaterBody::plane([0.0, 0.0, 0.0], [100.0, 100.0], super::super::WaterLook::ocean());
        body.ocean = Some(ocean);
        let clock = WaterClock {
            tick: 1,
            step_seconds: 5151.25,
            running: true,
        };
        super::super::ocean::test_reset_ocean_counts();
        let eye_y = strict.rise_bound + 2.0;
        assert!(body_eye_under(&body, [0.0, eye_y, 0.0], &clock, None).is_none());
        assert_eq!(
            super::super::ocean::test_ocean_evolves(),
            0,
            "an eye above the bound must not transform"
        );
    }

    /// The bounds that skip the surface query never hide a surface the query finds: near a shore
    /// the swell is shoaled in height and in sideways reach, and an ocean blends into it.
    #[test]
    fn an_eye_under_a_shoaled_swell_is_underwater() {
        use super::super::shore::{ShoreBakeDesc, ShoreField};
        use super::super::swell::Swell;
        // Three metres of water under an 80 m wave of 0.5 m amplitude: shoaled about 1.5 times
        // and under the breaking cap.
        let field = ShoreField::bake(
            &ShoreBakeDesc {
                level: 0.0,
                min: [-160.0, -40.0],
                max: [160.0, 40.0],
                cell: 1.0,
                period: 8.0,
            },
            |_, _| -3.0,
        )
        .expect("bake");
        let swell = Swell::open_sea([1.0, 0.0], 1.0, 80.0, 1);
        let (still_rise, still_shift) = (swell.max_rise(), swell.max_shift());
        let sea = |ocean: Option<FftOcean>| {
            let mut body = WaterBody::plane([0.0, 0.0, 0.0], [100.0, 30.0], super::super::WaterLook::ocean());
            body.swell = Some(swell.clone());
            body.ocean = ocean;
            body
        };
        // An almost flat wind sea that gives way to the swell in under 50 m of water.
        let calm = FftOcean {
            height_scale: 0.01,
            shore_start: 60.0,
            shore_end: 50.0,
            ..FftOcean::default()
        };
        for (name, body) in [("swell", sea(None)), ("ocean", sea(Some(calm)))] {
            let (mut rise, mut reach) = (0.0f32, 0.0f32);
            for tick in (0..1200).step_by(30) {
                let clock = WaterClock {
                    tick,
                    ..WaterClock::default()
                };
                for step in 0..=60 {
                    let x = 98.0 + step as f32 * 0.05;
                    let Some(surface) = body.surface_on(x, 0.0, &clock, Some(&field)) else {
                        continue;
                    };
                    rise = rise.max(surface.height);
                    reach = reach.max(x - 100.0);
                    let eye = [x, surface.height - 0.02, 0.0];
                    assert_eq!(
                        body_eye_under(&body, eye, &clock, Some(&field)),
                        Some(surface.height),
                        "{name}: eye {eye:?} at tick {tick}"
                    );
                }
            }
            assert!(
                rise > 1.2 * still_rise && reach > 1.2 * still_shift,
                "{name}: rise {rise} of {still_rise}, reach {reach} of {still_shift}: not shoaled"
            );
        }
    }

    /// With every extra off (the default) the frame uniform is the one before them: `misc.w` and
    /// `depth.w` are 0 whatever the eye; on, `misc.w` says above (1) or under body slot + 2.
    #[test]
    fn underwater_code_is_zero_when_off() {
        assert_eq!(underwater_code(false, None), 0.0);
        assert_eq!(underwater_code(false, Some((3, 2.0))), 0.0);
        assert_eq!(underwater_code(true, None), 1.0);
        assert_eq!(underwater_code(true, Some((0, 2.0))), 2.0);
        assert_eq!(underwater_code(true, Some((15, 2.0))), 17.0);
        let camera = camera(true);
        let clock = WaterClock::default();
        let off = frame_uniform(&camera, &clock, &inputs(WaterTier::High, true, 0));
        assert_eq!((off.misc[3], off.depth[3]), (0.0, 0.0));
        let on = frame_uniform(
            &camera,
            &clock,
            &FrameInputs {
                underwater_view: true,
                underwater: Some((4, 7.5)),
                ..inputs(WaterTier::High, true, 0)
            },
        );
        assert_eq!((on.misc[3], on.depth[3]), (6.0, 7.5));
    }

    /// A contact map that is off leaves `fog_outdoor` as it was. On, only `zw` change (ADR-16548).
    #[test]
    fn contact_half_zero_leaves_the_outdoor_fog_row() {
        let clock = WaterClock::default();
        let camera = camera(true);
        let off = frame_uniform(&camera, &clock, &inputs(WaterTier::High, true, 0));
        assert_eq!(off.fog_outdoor, [0.0; 4]);
        let on = frame_uniform(
            &camera,
            &clock,
            &FrameInputs {
                contact_half: 24.0,
                ..inputs(WaterTier::High, true, 0)
            },
        );
        assert_eq!(on.fog_outdoor, [0.0, 0.0, 1.0, 24.0]);
        assert_eq!(on.sun_dir, off.sun_dir);
        assert_eq!(on.fog_params, off.fog_params);
        assert_eq!(on.view_proj, off.view_proj);
    }

    /// ADR-10495: the frame's extra rows reach the uniform with the colour scaled like the sun's
    /// illuminance, the tile code kept, the bodies' origin and the lit count; none leaves them zero.
    #[test]
    fn uniform_carries_the_extra_lights_and_the_origin() {
        let clock = WaterClock::default();
        let cam = camera(true);
        let off = frame_uniform(&cam, &clock, &inputs(WaterTier::High, true, 0));
        assert_eq!(off.extra_origin, [0.0; 4]);
        assert_eq!(off.extra_dir, [[0.0; 4]; 2 * MAX_EXTRA_DIRECTIONAL]);
        let mut extra = [[0.0; 4]; 2 * MAX_EXTRA_DIRECTIONAL];
        extra[2] = [0.3, -1.0, 0.0, 1.0];
        extra[3] = [1000.0, 2000.0, 500.0, 257.0];
        let on = frame_uniform(
            &cam,
            &clock,
            &FrameInputs {
                extra,
                origin: [1.0, 2.0, 3.0],
                planar: None,
                ..inputs(WaterTier::High, true, 0)
            },
        );
        let out_scale = cam.display_exposure / cam.exposure;
        assert_eq!(on.extra_dir[0], [0.0; 4]);
        assert_eq!(on.extra_dir[2], [0.3, -1.0, 0.0, 1.0]);
        assert_eq!(
            on.extra_dir[3],
            [1000.0 * out_scale, 2000.0 * out_scale, 500.0 * out_scale, 257.0]
        );
        assert_eq!(on.extra_origin, [1.0, 2.0, 3.0, 1.0]);
        // Everything else is the uniform without them.
        assert_eq!(on.sun_dir, off.sun_dir);
        assert_eq!(on.misc, off.misc);
    }

    #[test]
    fn uniform_sizes_match_the_shader() {
        // 12 rows, then the extra lights' 6 rows and their origin row (ADR-10495), the lava row
        // (ADR-14606), the planar reflection's matrix and two rows (ADR-14835), the 6 fog rows
        // (ADR-15783), the world displacement header and its 64 rows (ADR-16462), and the 3 swash
        // handover rows (ADR-16528); a body is 7 rows, the lava look's 4 rows and the tier row,
        // then the glitter row (ADR-16318).
        assert_eq!(
            size_of::<FrameUniform>(),
            128 + 20 * 16 + 64 + 11 * 16 + 16 + 64 * 16
        );
        assert_eq!(size_of::<BodyUniform>(), 13 * 16);
        let module = naga::front::wgsl::parse_str(SHADER).expect("water_body.wgsl parses");
        let wgsl_size = |name: &str| {
            module
                .types
                .iter()
                .find(|(_, ty)| ty.name.as_deref() == Some(name))
                .map(|(_, ty)| ty.inner.size(module.to_ctx()) as usize)
        };
        assert_eq!(wgsl_size("Frame"), Some(size_of::<FrameUniform>()));
        assert_eq!(wgsl_size("Body"), Some(size_of::<BodyUniform>()));
    }

    /// The shader takes a body's hit refinement as one step per eight march steps.
    #[test]
    fn refinement_is_an_eighth_of_the_march() {
        for tier in [WaterTier::Low, WaterTier::High, WaterTier::Ultra] {
            let (steps, refine, _) = tier_rays(tier);
            assert_eq!(steps, 8.0 * refine, "{tier:?}");
        }
    }

    /// A body's tier row (ADR-14609): its pin wins over the plugin's tier, and the one-tap path
    /// needs Low, the opt-in and a refraction strength.
    #[test]
    fn body_tier_rows_follow_the_pin_and_the_opt_in() {
        let mut body = WaterBody::plane([0.0; 3], [10.0, 10.0], super::super::WaterLook::lake());
        assert_eq!(body_tier_row(&body, WaterTier::Low), [0.0, 0.0, 0.0, 0.0]);
        assert_eq!(body_tier_row(&body, WaterTier::High), [2.0, 24.0, 10.0, 32.0]);
        assert_eq!(
            body_tier_row(&body, WaterTier::Ultra),
            [2.0, 48.0, 16.0, MAX_OBSTACLES as f32]
        );
        body.look.low_refraction = true;
        assert_eq!(body_tier_row(&body, WaterTier::Low)[0], 1.0);
        assert_eq!(body_tier_row(&body, WaterTier::High)[0], 2.0);
        body.look.refraction = 0.0;
        assert_eq!(body_tier_row(&body, WaterTier::Low)[0], 0.0);
        body.look.refraction = 0.5;
        body.tier = Some(WaterTier::High);
        assert_eq!(body_tier_row(&body, WaterTier::Low), [2.0, 24.0, 10.0, 32.0]);
        body.tier = Some(WaterTier::Low);
        assert_eq!(body_tier_row(&body, WaterTier::Ultra), [1.0, 0.0, 0.0, 0.0]);
    }

    /// Caustics follow the body's drawn tier, not the plugin's.
    #[test]
    fn caustics_follow_the_pinned_tier() {
        let mut body = WaterBody::plane([0.0; 3], [10.0, 10.0], super::super::WaterLook::lake());
        body.look.caustics = WaterCaustics {
            enabled: true,
            ..WaterCaustics::default()
        };
        let high = BodyUniform::of(&body, WaterTier::High).caustic;
        assert!(high[0] > 0.0);
        body.tier = Some(WaterTier::High);
        assert_eq!(BodyUniform::of(&body, WaterTier::Low).caustic, high);
        body.tier = Some(WaterTier::Low);
        assert_eq!(BodyUniform::of(&body, WaterTier::High).caustic, [0.0; 4]);
    }

    /// A planar reflection is sampled by the plane and outline bodies on its plane only (ADR-14835):
    /// within the level tolerance, in the frame's world (the origin offset taken off), never by a
    /// ribbon, a body without a table slot, or any body of a plane that is not horizontal.
    #[test]
    fn planar_reflection_slots_are_the_bodies_on_the_plane() {
        use super::super::{RibbonPoint, WaterLook};
        let pond = WaterBody::plane([0.0, 2.0, 0.0], [10.0, 10.0], WaterLook::lake());
        let lower = WaterBody::plane([30.0, 1.0, 0.0], [10.0, 10.0], WaterLook::lake());
        let lake = WaterBody::outline(
            2.1,
            vec![[50.0, 0.0], [60.0, 0.0], [55.0, 8.0]],
            WaterLook::lake(),
        );
        let point = |x: f32| RibbonPoint {
            position: [x, 2.0, 40.0],
            width: 3.0,
            depth: 1.0,
            speed: None,
        };
        let river = WaterBody::ribbon(vec![point(0.0), point(10.0)], WaterLook::clear_stream());
        let bodies = [&pond, &lower, &lake, &river, &pond];
        let table = [Some(0), Some(1), Some(2), Some(3), None];
        let slots = |plane: [f32; 4], origin: [f32; 3]| {
            planar_slots(bodies.iter().copied().zip(table), plane, origin)
        };
        assert_eq!(slots([0.0, 1.0, 0.0, 2.0], [0.0; 3]), 0b0101);
        assert_eq!(slots([0.0, 1.0, 0.0, 1.0], [0.0; 3]), 0b0010);
        assert_eq!(slots([0.0, 1.0, 0.0, 1.5], [0.0; 3]), 0);
        // Bodies 0.5 m up in their own space sit on the frame's y = 1.5.
        assert_eq!(slots([0.0, 1.0, 0.0, 1.5], [0.0, 0.5, 0.0]), 0b0101);
        assert_eq!(slots([0.6, 0.8, 0.0, 1.6], [0.0; 3]), 0);
    }

    /// ADR-15932: off-screen planar slot matching covers planes, outlines, level and gently sloped
    /// ribbons (streams), and mesh water while excluding lava and steep planes.
    #[test]
    fn offscreen_planar_slots_match_ribbons_meshes_and_tilted_planes() {
        use super::super::{LavaLook, RibbonPoint, WaterLook, WaterMeshVertex};
        let pond = WaterBody::plane([0.0, 2.0, 0.0], [10.0, 10.0], WaterLook::lake());
        let lava = WaterBody::plane(
            [0.0, 2.0, 0.0],
            [10.0, 10.0],
            WaterLook::lava(LavaLook::default()),
        );
        let pt = |z: f32, y: f32| RibbonPoint {
            position: [0.0, y, z],
            width: 3.0,
            depth: 1.0,
            speed: Some(1.0),
        };
        let stream = WaterBody::ribbon(vec![pt(0.0, 2.0), pt(-10.0, 1.0)], WaterLook::clear_stream());
        let mesh = WaterBody::mesh(
            vec![
                WaterMeshVertex::at([-2.0, 2.0, -2.0]),
                WaterMeshVertex::at([2.0, 2.0, -2.0]),
                WaterMeshVertex::at([0.0, 2.0, 2.0]),
            ],
            vec![0, 1, 2],
            regia_core::glam::Mat4::IDENTITY,
            WaterLook::lake(),
        )
        .expect("mesh");
        let bodies = [&pond, &lava, &stream, &mesh];
        let table = [Some(0), Some(1), Some(2), Some(3)];
        let matched =
            offscreen_planar_slots(bodies.iter().copied().zip(table), [0.0, 1.0, 0.0, 2.0], [0.0; 3]);
        // Pond (0), stream (2) and mesh (3) match; lava (1) is excluded.
        assert_eq!(matched, 0b1101);
        // Sloped stream plane derived from the stream matches the stream cleanly.
        let sloped = stream
            .reflection_plane_for([0.0, 5.0, -5.0])
            .expect("sloped plane");
        let sloped_match = offscreen_planar_slots(
            bodies.iter().copied().zip(table),
            [sloped.normal.x, sloped.normal.y, sloped.normal.z, sloped.offset],
            [0.0; 3],
        );
        assert_eq!(sloped_match & (1 << 2), 1 << 2);
        // Plane steeper than 60 degrees matches nothing.
        assert_eq!(
            offscreen_planar_slots(bodies.iter().copied().zip(table), [0.9, 0.4, 0.0, 0.0], [0.0; 3],),
            0
        );
    }

    /// ADR-15932: `planar_ssr_blend` switches `planar_misc.x` between 1.0 (blended with SSR) and
    /// 2.0 (planar replaces SSR directly).
    #[test]
    fn planar_ssr_blend_encodes_mode_in_planar_misc() {
        let clock = WaterClock::default();
        let reflection = PlanarInputs {
            clip_from_world: regia_core::glam::Mat4::IDENTITY.to_cols_array_2d(),
            plane: [0.0, 1.0, 0.0, 0.0],
            slots: 0b1,
        };
        let blended = frame_uniform(
            &camera(true),
            &clock,
            &FrameInputs {
                planar: Some(reflection),
                planar_ssr_blend: true,
                ..inputs(WaterTier::High, true, 0)
            },
        );
        let override_only = frame_uniform(
            &camera(true),
            &clock,
            &FrameInputs {
                planar: Some(reflection),
                planar_ssr_blend: false,
                ..inputs(WaterTier::High, true, 0)
            },
        );
        assert_eq!(blended.planar_misc[0], 1.0);
        assert_eq!(override_only.planar_misc[0], 2.0);
    }

    /// Without a planar reflection, or with one no body lies on, the uniform's planar rows are zero
    /// (the shader's branch is skipped and the water draws as before); with one, they carry the
    /// matrix, the plane, the slots and the texel factor in this pass's units.
    #[test]
    fn planar_reflection_rows_of_the_frame_uniform() {
        let clock = WaterClock::default();
        let off = frame_uniform(&camera(true), &clock, &inputs(WaterTier::High, true, 0));
        assert_eq!(off.planar_clip, [[0.0; 4]; 4]);
        assert_eq!(off.planar_plane, [0.0; 4]);
        assert_eq!(off.planar_misc, [0.0; 4]);
        let reflection = PlanarInputs {
            clip_from_world: regia_core::glam::Mat4::from_scale(regia_core::glam::Vec3::splat(2.0))
                .to_cols_array_2d(),
            plane: [0.0, 1.0, 0.0, 1.5],
            slots: 0,
        };
        let with = |slots: u32, hdr: bool| {
            frame_uniform(
                &camera(hdr),
                &clock,
                &FrameInputs {
                    planar: Some(PlanarInputs { slots, ..reflection }),
                    ..inputs(WaterTier::High, hdr, 0)
                },
            )
        };
        assert_eq!(with(0, true).planar_misc, [0.0; 4]);
        let on = with(0b1001, true);
        assert_eq!(on.planar_clip, reflection.clip_from_world);
        assert_eq!(on.planar_plane, reflection.plane);
        let k = planar_mid_grey_factor();
        let cam = camera(true);
        assert_eq!(on.planar_misc[0], 1.0);
        assert!((on.planar_misc[1] - k / cam.exposure).abs() <= 1.0e-6 * k / cam.exposure);
        assert_eq!(on.planar_misc[2], PLANAR_DISTORTION_M);
        assert_eq!(on.planar_misc[3], 9.0);
        // A display pass writes radiance x the exposure: the texel comes back as exposed radiance.
        assert!((with(0b1, false).planar_misc[1] - k).abs() <= 1.0e-6);
    }

    /// The texel-to-radiance curve returns middle grey through the AgX tonemap and the sRGB
    /// target exactly, and stays close to the inverse tonemap over the mid tones.
    #[test]
    fn planar_texel_curve_inverts_the_tonemap_at_mid_grey() {
        let k = planar_mid_grey_factor();
        let back = |radiance: f32| {
            let display = regia_render::tonemap_agx([radiance; 3])[1];
            let v = regia_core::math::srgb_to_linear(display);
            k * v / (1.0 - v).max(1.0 / 16.0)
        };
        assert!((back(0.18) - 0.18).abs() <= 1.0e-4, "{}", back(0.18));
        for radiance in [0.05f32, 0.1, 0.3, 0.6] {
            let got = back(radiance);
            assert!(
                (got / radiance - 1.0).abs() <= 0.35,
                "{radiance} came back as {got}"
            );
        }
    }

    /// ADR-026 (no struct/array function locals in SPIR-V 1.6) and the DX12 checks (ADR-367).
    #[test]
    fn shader_passes_the_engine_shader_rules() {
        let found = regia_render::wgsl_function_layout_errors("water_body.wgsl", SHADER)
            .expect("water_body.wgsl parses");
        assert!(found.is_empty(), "{found:?}");
        let dx12 = regia_render::shader_hlsl::wgsl_dx12_problems(&[("water_body.wgsl", SHADER)]);
        assert!(dx12.is_empty(), "{}", dx12.join("\n"));
    }

    fn sea() -> WaterBody {
        let mut sea = WaterBody::plane([5.0, 1.5, -3.0], [400.0, 300.0], super::super::WaterLook::ocean());
        sea.swell = Some(Swell::open_sea([1.0, 0.3], 1.2, 24.0, 12));
        sea
    }

    /// The swell constants and layout the shader repeats agree with the Rust side.
    #[test]
    fn swell_constants_mirror_the_rust_side() {
        use super::super::swell::{FOAM_RAMP, MAX_SWELL_WAVES};
        assert!(SHADER.contains(&format!("const MAX_SWELL_WAVES: u32 = {MAX_SWELL_WAVES}u;")));
        assert!(SHADER.contains(&format!("const FOAM_RAMP: f32 = {FOAM_RAMP};")));
        assert!(SHADER.contains(&format!("b: array<SwellBody, {MAX_BODIES}>")));
        assert!(SHADER.contains(&format!("w: array<vec4<f32>, {}>", 2 * MAX_SWELL_TABLE)));
        assert!(SHADER.contains("@group(0) @binding(8) var<uniform> swell: Swell;"));
        assert_eq!(
            SWELL_VEC4S * 16,
            16 + 48 * MAX_BODIES + 32 * MAX_SWELL_TABLE + 16 * RING_SHIFT_VEC4S
        );
        // The probe module (shader + compute entry) parses too.
        let probe = format!("{SHADER}\n{PROBE_ENTRY}");
        let found = regia_render::wgsl_function_layout_errors("water_body.wgsl + probe", &probe)
            .expect("probe parses");
        assert!(found.is_empty(), "{found:?}");
    }

    /// The packed table: the body's header, rectangle and level; each wave's vector, amplitudes and
    /// phase; the tier cap and the shared table limit.
    #[test]
    fn swell_uniform_packs_bodies_and_waves() {
        let sea = sea();
        let lake = WaterBody::plane([0.0; 3], [5.0, 5.0], super::super::WaterLook::lake());
        let grid = RingGrid::for_view(1.0, 720, 10.0, 32, 500.0);
        let origin = [4.0, -2.0];
        let (packed, waves, dropped) = swell_uniform(&[(1, &lake), (3, &sea)], &grid, origin, &[], 12.5, 8);
        assert_eq!((waves, dropped), (8, 0));
        assert_eq!(packed.len(), SWELL_VEC4S);
        assert_eq!(packed[0], [4.0, -2.0, grid.cell(), grid.inner_half_size()]);
        assert_eq!(packed[1 + 3], [0.0; 4], "the lake has no swell");
        let b = 1 + 3 * 3;
        let swell = sea.swell.as_ref().expect("swell");
        assert_eq!(packed[b], [0.0, 8.0, swell.crest_foam, swell.foam_onset]);
        assert_eq!(packed[b + 1], [5.0, -3.0, 400.0, 300.0]);
        assert_eq!(packed[b + 2], [1.5, 1.0, 0.0, 0.0]);
        let instant = swell.instant(12.5, origin, 8);
        let table = 1 + 3 * MAX_BODIES;
        for (i, w) in instant.terms().iter().enumerate() {
            assert_eq!(packed[table + 2 * i], [w.k[0], w.k[1], w.amplitude, w.horizontal]);
            assert_eq!(packed[table + 2 * i + 1], [w.phase, w.omega, 0.0, 0.0]);
        }
        // Twelve 12-wave seas overflow the 128-wave table.
        let many: Vec<(u32, &WaterBody)> = (0..12).map(|i| (i, &sea)).collect();
        let (_, waves, dropped) = swell_uniform(&many, &grid, origin, &[], 0.0, 32);
        assert_eq!(waves as usize, MAX_SWELL_TABLE);
        assert_eq!(dropped as usize, 12 * 12 - MAX_SWELL_TABLE);
        // Two packs into one buffer keep that buffer and match a fresh pack.
        let mut reused = Vec::new();
        let (waves_a, dropped_a) = swell_uniform_into(&mut reused, [(3, &sea)], &grid, origin, &[], 12.5, 8);
        let ptr = reused.as_ptr();
        let cap = reused.capacity();
        let first = reused.clone();
        let (waves_b, dropped_b) = swell_uniform_into(&mut reused, [(3, &sea)], &grid, origin, &[], 12.5, 8);
        assert_eq!((waves_a, dropped_a), (waves_b, dropped_b));
        assert_eq!(reused, first);
        assert_eq!(reused.as_ptr(), ptr, "the second pack must keep the buffer");
        assert_eq!(reused.capacity(), cap);
        let (fresh, _, _) = swell_uniform(&[(3, &sea)], &grid, origin, &[], 12.5, 8);
        assert_eq!(reused, fresh);
    }

    #[test]
    fn shore_swell_wave_rows_share_the_time_phase_and_clear_it_when_disabled() {
        let sea = sea();
        let grid = RingGrid::for_view(1.0, 720, 10.0, 32, 500.0);
        let mut rows = Vec::new();
        let seconds = 6.25;
        let instant = sea.active_swell().expect("waves").instant(seconds, [0.0; 2], 3);
        let table = 1 + 3 * MAX_BODIES;
        for (origin, turn) in [([4.0, -3.0], true), ([-8.5, 20.25], true), ([0.0; 2], false)] {
            let (waves, _) = swell_uniform_into(
                &mut rows,
                [(2, &sea)],
                &grid,
                origin,
                &[],
                seconds,
                SwellPacking { cap: 3, turn },
            );
            assert_eq!(waves, 3);
            for (i, w) in instant.terms().iter().enumerate() {
                let row = rows[table + 2 * i + 1];
                assert_eq!(row[2], if turn { w.phase } else { 0.0 });
            }
        }
    }

    /// Near the grid's center every wave is resolved, so the vertex the grid draws lies on the
    /// surface the CPU query answers: the same height within 1 mm at the vertex's x and z.
    #[test]
    fn ring_vertices_lie_on_the_queried_surface() {
        let sea = sea();
        let camera = camera(true);
        let frame = swell_frame_for([&sea], &camera, WaterTier::Ultra).expect("frame");
        let clock = WaterClock {
            tick: 7_777,
            ..WaterClock::default()
        };
        let cell = frame.grid.cell();
        // Waves this grid resolves fully near its center.
        let shortest = sea
            .swell
            .as_ref()
            .map(|s| s.waves.iter().map(|w| w.wavelength).fold(f32::MAX, f32::min))
            .unwrap_or(0.0);
        assert!(shortest >= 4.0 * cell, "{shortest} vs cell {cell}");
        for local in [
            [0.0f32, 0.0],
            [cell * 3.0, -cell * 5.0],
            [-cell * 7.0, cell * 2.0],
        ] {
            let v = ring_vertex(&sea, &frame.grid, frame.origin, clock.seconds(), 32, local).expect("vertex");
            let q = sea.surface(v[0], v[2], &clock).expect("inside");
            assert!(
                (q.height - v[1]).abs() < 1.0e-3,
                "{local:?}: query {} vs vertex {}",
                q.height,
                v[1]
            );
        }
        // Outside the rectangle the vertex is clamped to its edge.
        let far = ring_vertex(&sea, &frame.grid, frame.origin, 0.0, 32, [1.0e5, 0.0]).expect("vertex");
        assert!(far[0] <= 405.0 + sea.swell.as_ref().map_or(0.0, Swell::max_shift) + 1.0e-3);
        assert!(
            ring_vertex(
                &WaterBody::plane([0.0; 3], [1.0, 1.0], super::super::WaterLook::lake()),
                &frame.grid,
                frame.origin,
                0.0,
                32,
                [0.0; 2]
            )
            .is_none()
        );
    }

    /// A plane whose center is not finite yields no ring vertex. `f32::clamp` aborts when a
    /// bound is NaN, and a non-finite `y` would be written into the vertex.
    #[test]
    fn ring_vertex_rejects_a_non_finite_center() {
        let good = sea();
        let camera = camera(true);
        let frame = swell_frame_for([&good], &camera, WaterTier::Ultra).expect("frame");
        for center in [
            [f32::NAN, 1.5, -3.0],
            [5.0, f32::NAN, -3.0],
            [5.0, 1.5, f32::INFINITY],
        ] {
            let mut bad = sea();
            if let WaterShape::Plane { center: slot, .. } = &mut bad.shape {
                *slot = center;
            }
            assert!(
                ring_vertex(&bad, &frame.grid, frame.origin, 0.0, 32, [0.0, 0.0]).is_none(),
                "{center:?}"
            );
        }
    }

    /// A consistent field whose arrays are longer than `size[0] * size[1]` still fills only
    /// that rectangle. The extra samples are not texels ([`ShoreField::sample`] never reads
    /// them) and must not index past the layer.
    #[test]
    fn a_long_consistent_shore_field_fills_its_rectangle() {
        use super::super::shore::SHORE_FORMAT_VERSION;
        let field = ShoreField {
            format_version: SHORE_FORMAT_VERSION,
            origin: [0.0, 0.0],
            cell: 1.0,
            size: [2, 2],
            level: 0.0,
            distance: vec![2.0, 3.0, 4.0, 5.0, 9.0],
            depth: vec![1.0, 1.5, 2.0, 2.5, 8.0],
            travel_time: vec![0.0; 5],
            travel_dir: vec![[0.0; 2]; 5],
        };
        assert!(field.is_consistent());
        let mut texels = vec![[0.0f32; 4]; 4];
        fill_shore_layer(&mut texels, 2, 2, &field);
        assert_eq!(
            texels,
            [
                [1.0, 2.0, 0.0, 0.0],
                [1.5, 3.0, 0.0, 0.0],
                [2.0, 4.0, 0.0, 0.0],
                [2.5, 5.0, 0.0, 0.0]
            ]
        );
    }

    /// The direction angle encodes a unit crest direction as `atan2(dir.z, dir.x)` and the layer
    /// fill carries the travel time and that angle in its last two channels.
    #[test]
    fn shore_layer_encodes_travel_time_and_direction() {
        use super::super::shore::SHORE_FORMAT_VERSION;
        assert_eq!(encode_dir([1.0, 0.0]), 0.0);
        assert!((encode_dir([0.0, 1.0]) - std::f32::consts::FRAC_PI_2).abs() < 1.0e-6);
        assert_eq!(encode_dir([0.0, 0.0]), 0.0);
        // A 2×1 field fails [`ShoreField::is_consistent`] (bilinear sampling needs 2×2), and
        // [`fill_shore_layer`] then leaves the deep sentinel, whose travel-time channel is 0.
        let field = ShoreField {
            format_version: SHORE_FORMAT_VERSION,
            origin: [0.0, 0.0],
            cell: 1.0,
            size: [2, 2],
            level: 0.0,
            distance: vec![1.0, 2.0, 3.0, 4.0],
            depth: vec![1.5, 2.5, 3.5, 4.5],
            travel_time: vec![3.0, 4.0, 5.0, 6.0],
            travel_dir: vec![[0.0, 1.0], [1.0, 0.0], [0.0, -1.0], [-1.0, 0.0]],
        };
        assert!(field.is_consistent());
        let mut texels = vec![[0.0f32; 4]; 4];
        fill_shore_layer(&mut texels, 2, 2, &field);
        assert_eq!(texels[0][2], 3.0, "travel time in z");
        assert!(
            (texels[0][3] - std::f32::consts::FRAC_PI_2).abs() < 1.0e-6,
            "dir +z in w"
        );
        assert_eq!(texels[1], [2.5, 2.0, 4.0, 0.0], "dir +x in w is 0");
        assert_eq!(texels[2][2], 5.0, "second row travel time");
        assert!(
            (texels[2][3] + std::f32::consts::FRAC_PI_2).abs() < 1.0e-6,
            "dir -z in w"
        );
        assert!(
            (texels[3][3] - std::f32::consts::PI).abs() < 1.0e-5,
            "dir -x in w"
        );
    }

    /// A one-row field is not a bilinear grid (`h < 2`), so the upload leaves the deep sentinel
    /// and does not copy the travel time.
    #[test]
    fn a_one_row_shore_field_is_not_uploaded() {
        use super::super::shore::SHORE_FORMAT_VERSION;
        let field = ShoreField {
            format_version: SHORE_FORMAT_VERSION,
            origin: [0.0, 0.0],
            cell: 1.0,
            size: [2, 1],
            level: 0.0,
            distance: vec![1.0, 2.0],
            depth: vec![1.5, 2.5],
            travel_time: vec![3.0, 4.0],
            travel_dir: vec![[0.0, 1.0], [1.0, 0.0]],
        };
        assert!(!field.is_consistent());
        let mut texels = vec![[0.0f32; 4]; 2];
        fill_shore_layer(&mut texels, 2, 1, &field);
        assert_eq!(texels[0], [super::SHORE_DEEP, super::SHORE_DEEP, 0.0, 0.0]);
    }

    /// The shore texture is sized by consistent fields only and stays within the device's 2D
    /// limit: an inconsistent hand-built field with a huge declared size, or a consistent one
    /// wider than the limit, must not ask for a texture that fails validation.
    #[test]
    fn shore_texture_dims_skip_inconsistent_fields_and_respect_the_limit() {
        use super::super::shore::SHORE_FORMAT_VERSION;
        let field = |size: [u32; 2], n: usize| {
            Arc::new(ShoreField {
                format_version: SHORE_FORMAT_VERSION,
                origin: [0.0, 0.0],
                cell: 1.0,
                size,
                level: 0.0,
                distance: vec![1.0; n],
                depth: vec![1.0; n],
                travel_time: vec![0.0; n],
                travel_dir: vec![[0.0; 2]; n],
            })
        };
        let good = field([16, 8], 128);
        let broken = field([1_000_000, 2], 0);
        assert!(!broken.is_consistent());
        assert_eq!(shore_texture_dims(&[good.clone(), broken], 8192), (16, 8));
        assert_eq!(shore_texture_dims(&[], 8192), (1, 1));
        let wide = field([9000, 2], 18_000);
        assert!(wide.is_consistent());
        assert_eq!(shore_texture_dims(&[wide.clone(), good], 8192), (8192, 8));
        // The layer fill already clips a field to the texture.
        let mut texels = vec![[0.0f32; 4]; 8192 * 2];
        fill_shore_layer(&mut texels, 8192, 2, &wide);
        assert_eq!(texels[8191], [1.0, 1.0, 0.0, 0.0]);
    }

    /// A plane with a non-finite or non-positive half extent yields no ring vertex (`f32::clamp`
    /// would abort on the NaN).
    #[test]
    fn ring_vertex_rejects_bad_half_extents() {
        let camera = camera(true);
        for half in [[-1.0f32, 10.0], [f32::NAN, 10.0], [10.0, 0.0]] {
            let mut bad = sea();
            if let WaterShape::Plane { half_extent, .. } = &mut bad.shape {
                *half_extent = half;
            }
            let frame = swell_frame_for([&bad], &camera, WaterTier::Ultra).expect("frame");
            assert!(
                ring_vertex(&bad, &frame.grid, frame.origin, 0.0, 32, [0.0, 0.0]).is_none(),
                "{half:?}"
            );
        }
    }

    /// The grid centers on the eye, snapped to two cells, and reaches the far side of the body.
    #[test]
    fn swell_frame_snaps_to_the_eye() {
        let sea = sea();
        let camera = camera(true);
        let f = swell_frame_for([&sea], &camera, WaterTier::High).expect("frame");
        let snap = 2.0 * f64::from(f.grid.cell());
        for (o, e) in f.origin.iter().zip([camera.eye[0], camera.eye[2]]) {
            assert!((o / snap).fract() == 0.0);
            assert!(f64::from(e) - o >= 0.0 && f64::from(e) - o < snap);
        }
        assert!(f.grid.half_cells <= WaterTier::High.ring_cells());
        let lake = WaterBody::plane([0.0; 3], [5.0, 5.0], super::super::WaterLook::lake());
        assert!(swell_frame_for([&lake], &camera, WaterTier::High).is_none());
    }

    /// The constants the shader repeats agree with the Rust side.
    #[test]
    fn shader_constants_mirror_the_rust_side() {
        for (name, value) in [
            ("SLOPE_RANGE", super::super::normal_map::SLOPE_RANGE),
            ("SLOPE_SQ_RANGE", super::super::normal_map::SLOPE_SQ_RANGE),
            ("GRAVITY", super::super::GRAVITY),
            ("WATER_IOR", crate::water::WATER_IOR),
        ] {
            let line = SHADER
                .lines()
                .find(|l| l.starts_with(&format!("const {name}: f32 = ")))
                .unwrap_or_else(|| panic!("no const {name}"));
            let text = line.trim_end_matches(';').rsplit(' ').next().unwrap_or("");
            assert_eq!(text.parse::<f32>().ok(), Some(value), "{name}");
        }
        assert!(SHADER.contains(&format!("array<Body, {MAX_BODIES}>")));
        assert!(SHADER.contains(&format!("array<vec4<f32>, {MAX_OBSTACLES}>")));
        assert!(SHADER.contains("const PLANE_HALF_WIDTH: f32 = 1.0e8;"));
    }

    /// The shore constants and layout the shader repeats agree with the Rust side (spec 87).
    #[test]
    fn shore_constants_mirror_the_rust_side() {
        use super::super::shore;
        for (name, value) in [
            ("SHORE_DEEP", shore::SHORE_DEEP),
            ("BREAKING_INDEX", shore::BREAKING_INDEX),
            ("SHOAL_MAX", shore::SHOAL_MAX),
            ("DEEP_KH", shore::DEEP_KH),
            ("MIN_KH", shore::MIN_KH),
            ("BREAKER_ONSET", shore::BREAKER_ONSET),
            ("SHORE_REFRACT_BAND", shore::SHORE_REFRACT_BAND),
        ] {
            let line = SHADER
                .lines()
                .find(|l| l.starts_with(&format!("const {name}: f32 = ")))
                .unwrap_or_else(|| panic!("no const {name}"));
            let text = line.trim_end_matches(';').rsplit(' ').next().unwrap_or("");
            let parsed = text.parse::<f32>().unwrap_or(f32::NAN);
            assert!(
                (parsed - value).abs() <= value.abs() * 1.0e-6,
                "{name}: {text} vs {value}"
            );
        }
        assert!(SHADER.contains(&format!("f: array<vec4<f32>, {}>", 2 * MAX_SHORE_FIELDS)));
        assert!(SHADER.contains(&format!("map: array<vec4<f32>, {}>", MAX_BODIES / 4)));
        assert!(SHADER.contains("flags: vec4<f32>,"));
        assert_eq!(SHORE_VEC4S, 2 * MAX_SHORE_FIELDS + MAX_BODIES / 4 + 1);
        assert!(SHADER.contains("@group(0) @binding(9) var shore_tex: texture_2d_array<f32>;"));
        assert!(SHADER.contains("@group(0) @binding(10) var<uniform> shore: Shore;"));
    }

    /// The ocean layout the shader repeats agrees with the Rust side (ADR-1969).
    #[test]
    fn ocean_constants_mirror_the_rust_side() {
        use super::super::ocean::OCEAN_BANDS;
        use super::super::ocean_gpu::OCEAN_VEC4S;
        assert_eq!(OCEAN_VEC4S, 3 + 2 * OCEAN_BANDS);
        assert!(SHADER.contains(&format!("band: array<vec4<f32>, {}>", 2 * OCEAN_BANDS)));
        assert!(SHADER.contains(&format!("b < {OCEAN_BANDS}u; b = b + 1u")));
        assert!(SHADER.contains("@group(0) @binding(11) var ocean_tex: texture_2d_array<f32>;"));
        assert!(SHADER.contains("@group(0) @binding(12) var<uniform> ocean: Ocean;"));
    }

    /// The `water_body.wgsl` copy of the sun-glitter mirror (ADR-16318) carries the same
    /// `glitter_*` functions and constants as `water.wgsl` and the Rust reference, so the wiring is
    /// never left with a stale helper.
    #[test]
    fn body_shader_carries_the_glitter_mirror() {
        for name in [
            "glitter_mss_total",
            "glitter_spread",
            "glitter_share",
            "glitter_catching",
            "glitter_hash",
            "glitter_poisson",
            "glitter_dot",
            "glitter_round",
            "glitter_level",
            "glitter_spark",
            "glitter_unresolved_spread",
        ] {
            assert!(
                SHADER.contains(&format!("fn {name}(")),
                "water_body.wgsl lost `{name}`"
            );
        }
        for c in ["SUN_DISC_RADIUS", "SPARK_DENSITY", "SPARK_FACET", "SPARK_CHANGES"] {
            assert!(
                SHADER.contains(&format!("const {c}: f32 = ")),
                "water_body.wgsl lost `{c}`"
            );
        }
    }

    /// The sun glitter is a High/Ultra composite feature (ADR-16318, ADR-16468): its only call
    /// site is guarded by both the strength and the composite tier, so the Low tier's blend path
    /// evaluates no glitter (no cost on the mobile tier). A strength of 0 (a stream or a river,
    /// or an explicit 0) draws none.
    #[test]
    fn glitter_is_gated_off_the_low_tier() {
        let guard = "body.glitter.x > 0.0 && body.tier.x > 1.5";
        let call = SHADER
            .find("glitter_share(v, to_sun, n, spread)")
            .expect("glitter wiring");
        assert!(
            SHADER[..call].contains(guard),
            "the glitter call is not guarded by the strength and the tier"
        );
        // A body on the Low tier draws the blend path (tier.x <= 1), so the guard is false there.
        assert!(SHADER.contains("path (0 Low blend, 1 Low one-tap refraction, 2 the"));
    }

    /// The ocean uniform's wind row (ADR-16318) carries the wind speed and the (unit) direction the
    /// wind blows toward, normalized so `glitter_spread` gets the unit direction the CPU's
    /// `slope_covariance` normalizes internally.
    #[test]
    fn ocean_uniform_carries_the_wind_normalized() {
        use super::super::ocean::{FftOcean, OceanTables};
        use super::super::ocean_gpu::{OCEAN_VEC4S, ocean_uniform};
        let ocean = FftOcean {
            wind_speed: 8.0,
            wind_direction: [3.0, 4.0],
            ..FftOcean::default()
        };
        let tables = OceanTables::new(&ocean, 128);
        let packed = ocean_uniform(&tables, [0.0, 0.0]);
        assert_eq!(packed.len(), OCEAN_VEC4S);
        assert_eq!(packed[2][0], 8.0);
        assert!((packed[2][1] - 0.6).abs() < 1.0e-6, "{packed:?}");
        assert!((packed[2][2] - 0.8).abs() < 1.0e-6, "{packed:?}");
        assert_eq!(packed[2][3], 0.0);
        // A zero-length direction falls back to +x, as the CPU's `unit2` does.
        let calm = OceanTables::new(
            &FftOcean {
                wind_speed: 4.0,
                wind_direction: [0.0, 0.0],
                ..FftOcean::default()
            },
            128,
        );
        let packed = ocean_uniform(&calm, [0.0, 0.0]);
        assert_eq!(packed[2][1], 1.0);
        assert_eq!(packed[2][2], 0.0);
    }

    /// Lace foam and the tile blend ride spare lanes of the ocean uniform and stay off until the
    /// ocean asks (ADR-16498).
    #[test]
    fn ocean_uniform_flags_foam_look_and_tile_blend() {
        use super::super::ocean::FftOcean;
        use super::super::ocean::OceanTables;
        use super::super::ocean_gpu::ocean_uniform;
        let off = FftOcean::default();
        let packed = ocean_uniform(&OceanTables::new(&off, 32), [0.0, 0.0]);
        assert_eq!(packed[1][3], 0.0);
        assert_eq!(packed[2][3], 0.0);
        let on = FftOcean {
            foam_look: true,
            tile_blend: true,
            ..off
        };
        let packed = ocean_uniform(&OceanTables::new(&on, 32), [0.0, 0.0]);
        assert_eq!(packed[1][3], 1.0);
        assert_eq!(packed[2][3], 1.0);
        assert_eq!(packed[1][0], off.shore_start);
        assert_eq!(packed[1][1], off.shore_end);
    }
}

#[cfg(test)]
mod portal_cull_tests {
    use super::*;

    #[test]
    fn mesh_body_ranges_split_the_index_list_per_body_with_its_box() {
        let a = WaterBody::plane([0.0, 1.0, 0.0], [5.0, 5.0], super::super::WaterLook::lake());
        let b = WaterBody::plane([100.0, 2.0, 0.0], [10.0, 5.0], super::super::WaterLook::lake());
        let (mesh, slots) = super::super::mesh::build_mesh(&[&a, &b]);
        let ranges = mesh_body_ranges(&mesh, &[a, b], &slots);
        assert_eq!(ranges.len(), 2);
        assert_eq!(ranges[0].0.start, 0);
        assert_eq!(ranges[0].0.end, ranges[1].0.start);
        assert_eq!(ranges[1].0.end as usize, mesh.indices.len());
        assert_eq!((ranges[0].1, ranges[0].2), ([-5.0, 1.0, -5.0], [5.0, 1.0, 5.0]));
        assert_eq!((ranges[1].1, ranges[1].2), ([90.0, 2.0, -5.0], [110.0, 2.0, 5.0]));
    }
}

/// Plane-body grid cell for a ring of half width `half_width`: the largest of 0.5, 1, 2, 4 and
/// 8 m that is at most half of it (0.5 m for narrower rings), so a bell spans at least four
/// cells and the cell only changes when the narrowest ring changes size class.
fn plane_cell_for(half_width: f32) -> f32 {
    [8.0, 4.0, 2.0, 1.0]
        .into_iter()
        .find(|cell| *cell <= 0.5 * half_width)
        .unwrap_or(0.5)
}

#[cfg(test)]
mod plane_cell_tests {
    use super::plane_cell_for;

    #[test]
    fn plane_cells_step_with_the_narrowest_ring() {
        assert_eq!(plane_cell_for(5.0), 2.0);
        assert_eq!(plane_cell_for(16.0), 8.0);
        assert_eq!(plane_cell_for(100.0), 8.0);
        assert_eq!(plane_cell_for(2.0), 1.0);
        assert_eq!(plane_cell_for(0.3), 0.5);
    }
}
