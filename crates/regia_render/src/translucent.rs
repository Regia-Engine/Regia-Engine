// SPDX-License-Identifier: MPL-2.0
//! The translucent-layer hook: external effect passes drawn by the frame renderer.
//!
//! This is the integration seam for `regia_vfx` (spec `26` § 3: particles, decals, trails
//! are simulated in compute and drawn after opaques). Implementors own every GPU resource;
//! the frame renderer calls them twice per frame:
//!
//! 1. [`TranslucentLayer::simulate`] on the frame's command encoder, after the forward pass
//!    is recorded (the scene depth view is passed for depth collision and soft particles);
//! 2. [`TranslucentLayer::draw`] inside a final colour pass — after the post stack when it is
//!    enabled — whose colour attachment is the frame's target and whose depth attachment is
//!    the scene depth, **read-only** (`depth_ops: None`), because effect shaders sample it.
//!    When the scene was rendered below the output size, that attachment is a nearest copy
//!    of the scene depth at the output size (the two attachments must match).
//!
//! Layers that do not participate in HDR draw in display space (the 8-bit target the host
//! presents). A layer that does ([`TranslucentLayer::participates_in_hdr`]) is drawn into the
//! pre-tonemap `Rgba16Float` target when the frame is single-sample, so its emissive cores
//! feed bloom. That path is skipped for MSAA and `Rg11b10` (no alpha); those frames use the
//! display pass. See ADR-049.
//!
//! On an HDR frame ([`LayerCamera::hdr`]) everything such a layer draws — decals first, then
//! [`TranslucentLayer::draw_hdr`] — lands in the pre-exposure target, before the post stack
//! multiplies by [`LayerCamera::exposure`]. The decals draw in their own pass; the scene
//! copy bound by [`TranslucentLayer::bind_decal_targets`] is then refreshed (it holds the
//! frame after decals) before the `draw_hdr` pass, so a refraction effect can sample it. Every colour the layer writes there must be
//! divided by that exposure, or it prints black at daylight EV (2.5e-5 at EV 15). The layer
//! then draws nothing on the display pass. An MSAA frame resolves its depth to one sample
//! for the display pass.

/// The camera contract passed to [`TranslucentLayer::simulate`] each frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LayerCamera {
    /// World-space eye.
    pub eye: [f32; 3],
    /// World-space look-at point.
    pub target: [f32; 3],
    /// World-space up of the picture: +Y without roll ([`crate::ExtractedCamera::up`]).
    pub up: [f32; 3],
    /// Vertical field of view (radians).
    pub fov_y: f32,
    /// Near plane.
    pub near: f32,
    /// Far plane.
    pub far: f32,
    /// Viewport width in pixels.
    pub width: u32,
    /// Viewport height in pixels.
    pub height: u32,
    /// Exposure multiplier the post stack applies this frame (manual EV, physical camera or
    /// the auto-exposure meter), or 1 when no post stack runs. HDR draws divide their colour
    /// by this so the authored value survives the later multiply.
    pub exposure: f32,
    /// The post stack's own exposure multiplier (scene radiance → display), or 1 when no post
    /// stack runs. Equals [`Self::exposure`] unless the HDR target is pre-exposed, where
    /// `exposure` is post ÷ pre-exposure. Layers map a light's lux to display brightness with
    /// this (`illuminance / π × display_exposure` is how bright a white surface shows).
    pub display_exposure: f32,
    /// `true` when this frame draws participating layers into the pre-exposure HDR target
    /// ([`TranslucentLayer::draw_decals`] and [`TranslucentLayer::draw_hdr`]). `false`: the
    /// display pass, where colours are display-referred and must not be divided.
    pub hdr: bool,
    /// Unit world direction toward the frame's sun (the directional light the meshes and
    /// the sky use this frame, after any atmosphere override). Decal relight and glint and
    /// particle lighting follow it.
    pub sun_direction: [f32; 3],
    /// Linear colour of that sun.
    pub sun_color: [f32; 3],
    /// Its illuminance in lux (`0` = no sun this frame).
    pub sun_illuminance: f32,
    /// The sky light at the ground this frame as radiance (`E / π`, cd/m²): `[sky from above,
    /// ground bounce below]`, the hemisphere ambient terrain and meshes are lit with. `None`
    /// without an atmosphere. Lit particles take it (ADR-1425).
    pub sky_ambient: Option<[[f32; 3]; 2]>,
}

/// The frame's light shadows a layer may shade its own surfaces with
/// ([`TranslucentLayer::bind_light_shadows`], ADR-10495): the forward pass's light buffers with
/// the local shadow tile list and the shadow atlas, and the extra directional lights' rows.
#[derive(Clone, Copy, Debug)]
pub struct LayerLightShadows<'a> {
    /// The forward pass's buffers by handle. A layer that receives shadows reads
    /// [`crate::EngineLights::tiles`] (the frame's `ShadowTile` list, 96 bytes each) and
    /// [`crate::EngineLights::atlas`] (the `Depth32Float` shadow atlas the tiles index).
    pub lights: &'a crate::EngineLights,
    /// The extra directional lights besides the sun, packed as
    /// [`crate::SharedFrameInfo::extra_directional`] packs them: per slot the travel direction
    /// (`w` = 1 when the slot is on), then linear colour × lux, whose `w` is the light's shadow
    /// tile code when the frame shadows it (ADR-10214: 0 unshadowed, else
    /// `first + 1 + 256 × (cascades − 1)` into the tile list).
    pub extra_directional: [[f32; 4]; 2 * crate::MAX_EXTRA_DIRECTIONAL],
}

/// A translucent effect layer (VFX particles, projected decals, trails) drawn after the
/// frame's colour passes.
///
/// Implementations must be cheap to clone behind an `Arc` (the renderer keeps them for its
/// lifetime) and must not panic: a layer that cannot record its work records nothing.
pub trait TranslucentLayer: Send + Sync {
    /// Records GPU simulation work (compute) onto the frame encoder, once per frame before
    /// the colour passes are submitted.
    ///
    /// `depth` is the frame's scene depth (`Depth32Float`) — bind it for depth collision and
    /// soft-particle fading.
    fn simulate(&self, depth: &wgpu::TextureView, camera: &LayerCamera, encoder: &mut wgpu::CommandEncoder);

    /// Draws into the final colour pass: the colour attachment is the frame target in
    /// `format` (8-bit sRGB or Unorm), the depth attachment is the scene depth, read-only.
    /// Layers that cannot draw into `format` record nothing.
    fn draw(&self, pass: &mut wgpu::RenderPass<'_>, format: wgpu::TextureFormat);

    /// `true` when [`Self::draw_hdr`] should run into the pre-tonemap HDR target on a
    /// single-sample `Rgba16Float` frame. The default stays on the display pass only.
    fn participates_in_hdr(&self) -> bool {
        false
    }

    /// `false` when the layer has nothing to simulate or draw this frame (no live effect,
    /// decal, trail or weather). When no installed layer is active the frame leaves them out
    /// entirely, as if none were installed: no [`Self::simulate`] call, no decal receiver or
    /// scene-colour copy, no HDR copy and no pass (ADR-2585). Asked once per frame, before
    /// [`Self::simulate`]; a layer that goes active again must draw with the targets and
    /// pipelines it already built. Default `true`.
    fn is_active(&self) -> bool {
        true
    }

    /// Draws into the pre-tonemap HDR colour target (`format` is `Rgba16Float`). Depth is
    /// the scene depth, read-only. The default records nothing.
    fn draw_hdr(&self, _pass: &mut wgpu::RenderPass<'_>, _format: wgpu::TextureFormat) {}

    /// Draws projected decals into the same colour pass, before [`TranslucentLayer::draw`]
    /// (or before [`TranslucentLayer::draw_hdr`] on an HDR frame, in the HDR pass, so a scorch
    /// sits under the fire and smoke in front of it).
    ///
    /// The default records nothing. Depth is read-only, so a host without a G-buffer still
    /// projects them. See the decal ADR in `docs/decisions.md`.
    fn draw_decals(&self, _pass: &mut wgpu::RenderPass<'_>, _format: wgpu::TextureFormat) {}

    /// Binds the decal receiver and an optional scene-colour copy before
    /// [`TranslucentLayer::simulate`].
    ///
    /// The frame renderer calls this once the views exist. The receiver may still be
    /// cleared, and the copy may still be filled, later in the frame — before
    /// [`TranslucentLayer::draw_decals`]. The default ignores both views.
    fn bind_decal_targets(&self, _receiver: Option<&wgpu::TextureView>, _scene: Option<&wgpu::TextureView>) {}

    /// `true` when the layer samples the scene copy after its decals (a refraction effect).
    /// On an HDR frame the renderer then re-copies the buffer between the decal and the
    /// `draw_hdr` passes; otherwise it skips that full-screen copy. Default `false`.
    fn wants_scene_after_decals(&self) -> bool {
        false
    }

    /// `true` when the layer will draw decals this frame. The renderer skips the receiver
    /// stamp and the scene-colour copy when no layer does. Default `true`.
    fn has_decals(&self) -> bool {
        true
    }

    /// The occlusion view this layer wants this frame (spec 99 § 5.6). Default `None`.
    fn precipitation_occlusion_request(&self) -> Option<crate::surface_weather::PrecipOcclusionRequest> {
        None
    }

    /// The occlusion view aimed along the frame's sun, if this layer wants it (effects that show
    /// only in the sun's shafts). It is the lowest claim on the tile: the view stays with rain,
    /// snow and a host's request, and a wet or snowy surface keeps it straight down, so it is drawn
    /// only on a dry frame nothing else needs it on. It arrives through
    /// [`TranslucentLayer::bind_sun_occlusion`]. Default `None`.
    fn sun_occlusion_request(&self) -> Option<crate::surface_weather::SunOcclusionRequest> {
        None
    }

    /// Binds the occlusion view aimed along the sun ([`TranslucentLayer::sun_occlusion_request`])
    /// before [`TranslucentLayer::simulate`]; `None` when the frame has none.
    /// [`TranslucentLayer::bind_precipitation_occlusion`] never receives this view. The default
    /// ignores it.
    fn bind_sun_occlusion(&self, _binding: Option<&crate::surface_weather::PrecipOcclusionBinding<'_>>) {}

    /// Binds the precipitation occlusion view before [`TranslucentLayer::simulate`]; `None`
    /// when the frame has none. The default ignores it.
    fn bind_precipitation_occlusion(
        &self,
        _binding: Option<&crate::surface_weather::PrecipOcclusionBinding<'_>>,
    ) {
    }

    /// Tells the layer whether `format` stores linear values (`Rgba8UnormSrgb`),
    /// display-encoded bytes (`Rgba8Unorm`) or pre-exposure radiance (`Rgba16Float` on an
    /// HDR frame).
    ///
    /// Called after [`TranslucentLayer::simulate`] and before the colour pass, on the
    /// same frame the decals composite. The default ignores it.
    fn note_colour_format(&self, _format: wgpu::TextureFormat) {}

    /// The forward decals this layer hands the frame (ADR-3255), asked before each view's forward
    /// pass is staged. `binding` tells the layer whether the renderer's device has the
    /// forward-decal binding (the process switch on a device with room): a layer routes its next
    /// frame's decals by it, and keeps every decal on its projected pass without it. A feed whose
    /// generation moved replaces the decals the host set with `FrameRenderer::set_forward_decals`.
    /// The default supplies none.
    fn forward_decal_feed(&self, _binding: bool) -> Option<crate::forward_decals::ForwardDecalFeed> {
        None
    }

    /// The outdoors the next view sees from inside a cell ([`crate::viscells::OutdoorPortals`],
    /// ADR-8843; [`crate::FrameRenderer::set_outdoor_portals`]). A layer of outdoor content (the
    /// water) may leave out what lies in none of the list's frusta on a frame whose
    /// [`LayerCamera::eye`] the list [restricts](crate::viscells::OutdoorPortals::restricts).
    /// Kept until the next call. The default ignores it.
    fn set_outdoor_portals(&self, _portals: Option<&crate::viscells::OutdoorPortals>) {}

    /// Name listed when a tiled screenshot cannot copy this layer (ADR-8378). Lowercase ascii,
    /// digits and `_`. The default is `translucent`.
    fn capture_name(&self) -> &str {
        "translucent"
    }

    /// An owned copy of the state this layer draws with, for a renderer built on a screenshot
    /// worker (ADR-8378).
    ///
    /// `None` (the default) refuses the capture before it starts when [`Self::is_active`] is
    /// true. An inactive layer is left out of both the check and the worker.
    fn capture_snapshot(&self) -> Option<std::sync::Arc<dyn TranslucentLayer>> {
        None
    }

    /// Binds the frame's shadow tile list, shadow atlas and extra directional lights
    /// ([`LayerLightShadows`], ADR-10495) before [`Self::simulate`], once per frame; `None` when
    /// the frame has no light buffers yet. A layer with surfaces of its own (the water) shades
    /// the extra lights with them and looks each shadowed light up in the atlas the way the
    /// meshes do. Kept until the next call. The default ignores it.
    fn bind_light_shadows(&self, _shadows: Option<&LayerLightShadows<'_>>) {}

    /// `true` when this layer draws in its own GPU-timed water render pass whose duration is
    /// reported in [`crate::GpuTimings::water_ms`] (ADR-11579). The default is `false` (drawn
    /// inside the shared translucent pass).
    fn is_water_pass(&self) -> bool {
        false
    }

    /// Binds the planar reflection the frame renderer drew this frame for the camera the layer
    /// is about to simulate with ([`LayerPlanarReflection`], ADR-14835), before [`Self::simulate`]
    /// on a main view; `None` when no reflection was drawn for this camera this frame. A layer
    /// with a flat mirror surface (the water) samples it where the surface lies on the plane.
    /// Kept until the next call. The default ignores it.
    fn bind_planar_reflection(&self, _reflection: Option<&LayerPlanarReflection<'_>>) {}

    /// Binds the frame's height fog, linear distance fog, analytic aerial perspective and
    /// physical-atmosphere outdoor tables ([`LayerFog`], ADR-15783) before [`Self::simulate`];
    /// `None` when no fog or outdoor aerial pass is active this frame. A layer whose own surface
    /// terms draw after the opaque and outdoor passes (the water) applies the matching fog so
    /// surface reflection and glint recede identically to the opaque scene at equal distance.
    /// Kept until the next call. The default ignores it.
    fn bind_fog(&self, _fog: Option<&LayerFog<'_>>) {}

    /// `true` when this layer reads the water surface depth and optics seam published by a
    /// water layer ([`LayerWaterSurface`], ADR-15783) to depth-test and column-tint submerged
    /// effects. Asked once per frame before [`Self::simulate`]; when no active layer asks, the
    /// water layer skips its surface-depth pass completely. Default `false`.
    fn wants_water_surface(&self) -> bool {
        false
    }

    /// `true` when this layer publishes a water surface depth and optics buffer
    /// ([`Self::water_surface`], ADR-15783). The renderer simulates publishers before consumers so
    /// the published targets are recorded ahead of dependent layers. Default `false`.
    fn publishes_water_surface(&self) -> bool {
        false
    }

    /// Tells a publisher whether an active consumer asked for [`LayerWaterSurface`] this frame
    /// (ADR-15783). Called before [`Self::simulate`]. The default ignores it.
    fn set_publish_water_surface(&self, _publish: bool) {}

    /// The water surface depth and optics recorded during [`Self::simulate`] when publishing is
    /// enabled (ADR-15783). Default `None`.
    fn water_surface(&self) -> Option<LayerWaterSurface> {
        None
    }

    /// Binds the water surface depth and optics published by the water layer this frame
    /// ([`LayerWaterSurface`], ADR-15783) before [`Self::simulate`]; `None` when no water surface
    /// was published. Kept until the next call. The default ignores it.
    fn bind_water_surface(&self, _surface: Option<&LayerWaterSurface>) {}

    /// Writes this layer's opaque surfaces into the scene depth after the colour pass
    /// (ADR-16606). The colour pass stays read-only so it can sample the scene depth.
    /// The default does nothing.
    fn draw_scene_depth(&self, _encoder: &mut wgpu::CommandEncoder, _depth: &wgpu::TextureView) {}
}

/// The frame's distance fog and outdoor aerial-perspective state handed to translucent layers
/// ([`TranslucentLayer::bind_fog`], ADR-15783).
#[derive(Clone, Copy, Debug)]
pub struct LayerFog<'a> {
    /// Packed forward-fog parameters ([`crate::FogSettings::params_vec4`]):
    /// `(density, height_falloff, base_height, 1)` for exponential height fog,
    /// `(1 / (end - start), start, 0, 2)` for linear distance fog, or `w == 0` when off.
    pub params: [f32; 4],
    /// Packed forward-fog color ([`crate::FogSettings::color_vec4`]): linear RGB in `xyz`,
    /// `w > 0.5` for analytic sky in-scatter (aerial perspective), else flat fog color.
    pub color: [f32; 4],
    /// Scene exposure multiplier (`1 / (1.2 * 2^exposure_ev)`) used by the forward pass to convert
    /// flat display-referred `color.rgb` into scene radiance (cd/m²).
    pub fog_exposure: f32,
    /// Procedural sky radiance scale (`SKY_IBL_SCALE`) used by analytic `haze_inscatter`.
    pub sky_scale: f32,
    /// The outdoor physical-atmosphere aerial-perspective LUT (`Rgba16Float`, 16 slices × 2 km,
    /// unfilterable) when the outdoor atmosphere pass ran this frame, else `None`.
    pub aerial_lut: Option<&'a wgpu::TextureView>,
    /// The active outdoor froxel volumetric-fog accumulated atlas (`Rgba16Float`, unfilterable)
    /// when the outdoor froxel fog pass ran this frame, else `None`.
    pub froxel_fog: Option<&'a wgpu::TextureView>,
    /// Froxel grid dimensions `(x, y, z)` for `froxel_fog`.
    pub froxel_grid: [u32; 3],
    /// Froxel depth range `[near, far]` in meters matching the outdoor fog composite.
    pub froxel_range: [f32; 2],
}

/// The water surface depth and optical parameters published for submerged translucent effects
/// ([`TranslucentLayer::water_surface`], [`TranslucentLayer::bind_water_surface`], ADR-15783).
#[derive(Clone, Debug)]
pub struct LayerWaterSurface {
    /// Viewport-sized `Depth32Float` buffer holding the nearest water-surface depth (cleared to
    /// `1.0` where no water surface covers the pixel).
    pub depth: wgpu::TextureView,
    /// Viewport-sized `Rgba16Float` buffer holding the water body's extinction `sigma_t` in `rgb`
    /// (`1/m`) and the surface transmission factor in `a` (`0` on opaque lava, opaque ice, or
    /// total internal reflection; Fresnel/Snell transmission otherwise).
    pub optics: wgpu::TextureView,
    /// `true` when the camera eye is below an active water surface this frame.
    pub eye_underwater: bool,
    /// Height of the water surface above the eye when [`Self::eye_underwater`] is `true`, else `0`.
    pub surface_y: f32,
    /// Extinction `sigma_t` (`1/m`) of the water body containing the eye when underwater.
    pub underwater_sigma_t: [f32; 3],
    /// Underwater column in-scatter radiance (unscaled scene radiance, cd/m²) of the body
    /// containing the eye when underwater; consumers scale it into their own target exposure units.
    pub underwater_volume: [f32; 3],
}

/// A planar reflection a layer may sample ([`TranslucentLayer::bind_planar_reflection`],
/// ADR-14835): the mirrored view's color and the matrix that projects a world point onto it.
#[derive(Clone, Copy, Debug)]
pub struct LayerPlanarReflection<'a> {
    /// The reflection's color, `Rgba8UnormSrgb` (display-referred, tonemapped as the main view
    /// would be). Sample it filtered; the view is valid until the next frame.
    pub view: &'a wgpu::TextureView,
    /// Clip space of the mirrored view from the frame's world space (column-major), the
    /// left-right flip included: `uv = (ndc.x * 0.5 + 0.5, 0.5 - ndc.y * 0.5)`.
    pub clip_from_world: [[f32; 4]; 4],
    /// The mirror plane in the frame's world space, as [`crate::ReflectionPlane`] holds it: unit
    /// normal (toward the reflected side) in `xyz`, and `w == dot(normal, p)` on the plane.
    pub plane: [f32; 4],
    /// The reflection target's size in pixels.
    pub size: [u32; 2],
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A layer that overrides only the required methods and counts its calls.
    #[derive(Default)]
    struct Dummy {
        calls: AtomicU32,
    }

    impl TranslucentLayer for Dummy {
        fn simulate(
            &self,
            _depth: &wgpu::TextureView,
            _camera: &LayerCamera,
            _encoder: &mut wgpu::CommandEncoder,
        ) {
            self.calls.fetch_add(1, Ordering::Relaxed);
        }

        fn draw(&self, _pass: &mut wgpu::RenderPass<'_>, _format: wgpu::TextureFormat) {
            self.calls.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// ADR-10495 / ADR-15783: a layer written before the optional hooks existed compiles
    /// unchanged, and every default body is a no-op with no calls into the layer and no panic.
    #[test]
    fn translucent_default_bind_light_shadows_is_a_no_op() {
        let dummy = Dummy::default();
        let layer: &dyn TranslucentLayer = &dummy;
        layer.bind_light_shadows(None);
        layer.bind_light_shadows(None);
        layer.bind_fog(None);
        layer.set_publish_water_surface(true);
        layer.bind_water_surface(None);
        assert!(!layer.wants_water_surface());
        assert!(!layer.publishes_water_surface());
        assert!(layer.water_surface().is_none());
        assert_eq!(dummy.calls.load(Ordering::Relaxed), 0);
        // The other defaults it relies on are unchanged.
        assert!(layer.is_active());
        assert!(!layer.participates_in_hdr());
    }
}
