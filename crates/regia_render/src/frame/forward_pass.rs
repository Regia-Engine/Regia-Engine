// SPDX-License-Identifier: MPL-2.0
//! The forward colour pass of `FrameRenderer::render_into` (ADR-1552 split by pass): opaque
//! (CPU and GPU-driven), the sky, then the sorted blended, transmissive, glass and x-ray draws,
//! the refraction copy and the glass front layer. Moved out of `frame.rs` unchanged. The frame
//! still borrows its pipeline sets here, so the pass takes the renderer fields it touches
//! ([`ForwardFields`]) instead of `self`. It reads the outdoor state and stores the draws the
//! outdoor composite must not haze.

use crate::parallel_finish::pass_cuts::SegmentedEncoder as _;

use super::shadow_passes::GraphSets;
use super::*;

/// The GPU-driven colour pass: `[cull mode][culled, cull-none]` pipelines, the instanced object
/// bind group, the batch command buffer and the batches.
pub(super) type GpuColor = (
    [[wgpu::RenderPipeline; 2]; 2],
    wgpu::BindGroup,
    Option<wgpu::Buffer>,
    Vec<crate::gpu_driven::GpuBatch>,
);

/// What a frame-debugger draw record names of one frame draw (ADR-8224): its mesh, material and
/// object keys. Built only while a capture armed the draw log.
pub(super) fn draw_identity(draw: &Draw) -> crate::frame_stats::DrawIdentity {
    crate::frame_stats::DrawIdentity {
        mesh: Some(draw.mesh),
        material: Some(draw.material),
        objects: vec![draw.object],
        instances: None,
    }
}

/// The object keys of a GPU-driven batch (ADR-8224): the frame draws whose indirect command lies
/// in `start..start + count` (the culler's sorted order). Capture frames only.
fn batch_objects(draws: &[Draw], start: u32, count: u32) -> Vec<u64> {
    let end = start.saturating_add(count);
    draws
        .iter()
        .filter(|draw| {
            draw.indirect
                .is_some_and(|command| (start..end).contains(&command))
        })
        .map(|draw| draw.object)
        .collect()
}

/// The draw-record name of a blended draw's pipeline (ADR-8224), as the blend loop picks it.
fn blend_pipeline_name(graph: bool, xray: bool, alpha_mode: u32) -> &'static str {
    match (graph, alpha_mode) {
        (false, _) if xray => "xray",
        (true, ALPHA_PREMULTIPLIED) => "material_graph_premultiplied",
        (true, ALPHA_ADDITIVE) => "material_graph_additive",
        (true, _) => "material_graph_blend",
        (false, ALPHA_PREMULTIPLIED) => "premultiplied",
        (false, ALPHA_ADDITIVE) => "additive",
        (false, _) => "blend",
    }
}

/// The renderer fields the forward pass reads and writes.
pub(super) struct ForwardFields<'a> {
    pub(super) entries: &'a mut lifecycle::EntryLifecycle,
    pub(super) meshes: &'a mut crate::key_hash::KeyMap<u64, MeshEntry>,
    pub(super) materials: &'a mut crate::key_hash::KeyMap<u64, MaterialEntry>,
    pub(super) objects: &'a mut crate::key_hash::KeyMap<ObjectUniformKey, ObjectEntry>,
    pub(super) mask_decals: &'a mut mask_decals_gpu::MaskDecalState,
    pub(super) glass: &'a mut Vec<crate::glass::GlassInstance>,
    pub(super) shared_draw: &'a mut Option<Box<dyn crate::SharedPassDraw + Send + Sync>>,
    pub(super) outdoor: &'a mut crate::outdoor::OutdoorState,
    /// Where the pass leaves this frame's exempt redraw for the outdoor pass.
    pub(super) composite_redraw: &'a mut Option<(u64, CompositeRedraw)>,
    pub(super) frame_index: u64,
    /// Uploaded slot-1 `CURVATURE` buffers per mesh key (ADR-16822).
    pub(super) curvature_buffers: &'a super::CurvatureBuffers,
}

/// The forward pass's pipelines.
pub(super) struct ForwardPipes<'a> {
    pub(super) color_pipe: &'a wgpu::RenderPipeline,
    pub(super) color_pipe_ds: &'a wgpu::RenderPipeline,
    /// Silhouette-POM colour pipelines `[flat, curved]`. Clones of `color_pipe` when unused.
    pub(super) color_pipe_pom: &'a [wgpu::RenderPipeline; 2],
    /// Silhouette-POM colour pipelines `[flat, curved]`, cull-none.
    pub(super) color_pipe_pom_ds: &'a [wgpu::RenderPipeline; 2],
    /// The lite path's alpha-tested pipelines `[culled, cull-none]` (ADR-1874): its `color_pipe`s
    /// have no `discard`.
    pub(super) lite_tested: Option<[&'a wgpu::RenderPipeline; 2]>,
    pub(super) sky_pipe: &'a wgpu::RenderPipeline,
    pub(super) add_pipe: &'a crate::pipeline_warm::DeferredPipeline<wgpu::RenderPipeline>,
    pub(super) add_pipe_ds: &'a crate::pipeline_warm::DeferredPipeline<wgpu::RenderPipeline>,
    pub(super) blend_pipe: &'a crate::pipeline_warm::DeferredPipeline<wgpu::RenderPipeline>,
    pub(super) blend_pipe_ds: &'a crate::pipeline_warm::DeferredPipeline<wgpu::RenderPipeline>,
    pub(super) premul_pipe: &'a crate::pipeline_warm::DeferredPipeline<wgpu::RenderPipeline>,
    pub(super) premul_pipe_ds: &'a crate::pipeline_warm::DeferredPipeline<wgpu::RenderPipeline>,
    pub(super) xray_pipe: &'a crate::pipeline_warm::DeferredPipeline<wgpu::RenderPipeline>,
    pub(super) xray_pipe_ds: &'a crate::pipeline_warm::DeferredPipeline<wgpu::RenderPipeline>,
    pub(super) transmit_add_depth_pipe: &'a crate::pipeline_warm::DeferredPipeline<wgpu::RenderPipeline>,
    pub(super) transmit_add_depth_pipe_ds: &'a crate::pipeline_warm::DeferredPipeline<wgpu::RenderPipeline>,
    pub(super) transmit_add_pipe: &'a crate::pipeline_warm::DeferredPipeline<wgpu::RenderPipeline>,
    pub(super) transmit_add_pipe_ds: &'a crate::pipeline_warm::DeferredPipeline<wgpu::RenderPipeline>,
    pub(super) transmit_front_pipe: &'a crate::pipeline_warm::DeferredPipeline<wgpu::RenderPipeline>,
    pub(super) transmit_front_pipe_ds: &'a crate::pipeline_warm::DeferredPipeline<wgpu::RenderPipeline>,
    pub(super) transmit_mul_pipe: &'a crate::pipeline_warm::DeferredPipeline<wgpu::RenderPipeline>,
    pub(super) transmit_mul_pipe_ds: &'a crate::pipeline_warm::DeferredPipeline<wgpu::RenderPipeline>,
    pub(super) transmit_refract_pipe: &'a crate::pipeline_warm::DeferredPipeline<wgpu::RenderPipeline>,
    pub(super) transmit_refract_pipe_ds: &'a crate::pipeline_warm::DeferredPipeline<wgpu::RenderPipeline>,
}

/// The `DETAIL_UV1` pipelines, culled and cull-none (ADR-16444).
type DetailUv1Sets = [Option<crate::pipeline_warm::DeferredPipeline<wgpu::RenderPipeline>>; 2];

/// The frame's resolved variants of the material layers the standard pipeline does not draw.
pub(super) struct LayerFrame {
    /// The thin film's variants (`thin_film_gpu`, ADR-1977).
    pub(super) film: thin_film_gpu::FilmFrame,
    /// The weathering's variants (`weathering_gpu`, ADR-16670).
    pub(super) weather: weathering_gpu::WeatherFrame,
    /// The `DETAIL_UV1` pipelines, culled and cull-none (ADR-16444).
    pub(super) detail_uv1: DetailUv1Sets,
}

impl LayerFrame {
    /// The frame's variants beside the entities' own weathering groups.
    pub(super) fn layers<'a>(&'a self, weathering: &'a weathering_gpu::WeatheringState) -> SurfaceLayers<'a> {
        SurfaceLayers {
            film: &self.film,
            weather: &self.weather,
            weathering,
            detail_uv1: &self.detail_uv1,
        }
    }
}

/// What a draw with a thin film, weathering or second-UV detail maps is recorded with.
#[derive(Clone, Copy)]
pub(super) struct SurfaceLayers<'a> {
    film: &'a thin_film_gpu::FilmFrame,
    weather: &'a weathering_gpu::WeatherFrame,
    weathering: &'a weathering_gpu::WeatheringState,
    detail_uv1: &'a DetailUv1Sets,
}

impl<'a> SurfaceLayers<'a> {
    /// A weathered draw's pipeline and group 3: its entity's own scalars, else its material's.
    fn weather_draw(
        self,
        draw: &Draw,
        material: Option<&'a MaterialEntry>,
    ) -> Option<(&'a wgpu::RenderPipeline, &'a wgpu::BindGroup)> {
        if !draw.weathering {
            return None;
        }
        let bg = self
            .weathering
            .bind_group(draw.object)
            .or_else(|| Some(material?.weather.as_ref()?.bind_group()))?;
        Some((self.weather.pipeline(draw.cull_off, draw.alpha_mode)?, bg))
    }
}

/// What the forward pass reads from the frame.
pub(super) struct ForwardInputs<'a> {
    pub(super) scene: &'a FrameScene<'a>,
    pub(super) target: &'a FrameTarget<'a>,
    pub(super) draws: &'a [Draw],
    pub(super) opaque_ix: &'a [usize],
    pub(super) blend_ix: &'a [usize],
    pub(super) graph_sets: &'a GraphSets,
    pub(super) gpu_color: &'a Option<GpuColor>,
    pub(super) glass_pipes: &'a Option<(glass_gpu::GlassSet, wgpu::BindGroupLayout)>,
    pub(super) glass_pipes_ds: &'a Option<(glass_gpu::GlassSet, wgpu::BindGroupLayout)>,
    pub(super) glass_bgs: &'a [wgpu::BindGroup],
    pub(super) mask_sets: &'a [Option<mask_decals_gpu::MaskSet>; 2],
    /// The lightmap receivers' variants and group 3 (`lightmap_forward`, ADR-1623).
    pub(super) lightmap: &'a lightmap_forward::LightmapFrame,
    /// The thin film's, the weathering's and the second UV set's variants.
    pub(super) layers: SurfaceLayers<'a>,
    pub(super) single_indirect: &'a Option<wgpu::Buffer>,
    pub(super) texture_table_group: &'a Option<wgpu::BindGroup>,
    pub(super) timer: &'a Option<(FrameStamps, f32)>,
    pub(super) view_bg: &'a wgpu::BindGroup,
    pub(super) depth_view: &'a wgpu::TextureView,
    pub(super) msaa_depth: &'a Option<wgpu::TextureView>,
    pub(super) msaa_color: &'a Option<wgpu::TextureView>,
    pub(super) hdr_view: &'a Option<wgpu::TextureView>,
    pub(super) front_views: &'a Option<(wgpu::TextureView, wgpu::TextureView)>,
    pub(super) refract: &'a Option<(wgpu::Texture, wgpu::Texture, wgpu::BindGroup)>,
    pub(super) viewport: [f32; 4],
    pub(super) strategy: crate::gpu_driven::IndirectStrategy,
    pub(super) attach_w: u32,
    pub(super) attach_h: u32,
    pub(super) internal_w: u32,
    pub(super) internal_h: u32,
    pub(super) samples: u32,
    /// How the color attachment clears (`FrameModes::clear`).
    pub(super) clear: FrameClear,
    pub(super) airless: bool,
    pub(super) canopy_cheap: bool,
    pub(super) in_pass_stamps: bool,
    pub(super) linear_hdr: bool,
    pub(super) sky_pass: bool,
    /// Physical sky background, recorded after opaque depth and before every blended draw.
    pub(super) physical_sky: Option<&'a crate::outdoor::SkyPass>,
    pub(super) trims: bool,
    pub(super) vis_resolved: bool,
    /// The scattering draws ran first (`subsurface_gpu`): the colour and depth hold them.
    pub(super) subsurface_drawn: bool,
    /// The frame's translucent accumulation and composite (`oit_gpu`, ADR-2065).
    pub(super) oit: Option<&'a oit_gpu::OitPass>,
}

/// The frame state the forward pass updates.
pub(super) struct ForwardState<'a> {
    pub(super) binds: &'a mut crate::submission::BindCounts,
    pub(super) draw_counts: &'a mut crate::frame_stats::FrameDrawCounts,
    pub(super) glass_stamped: &'a mut bool,
    pub(super) shared_color_stamped: &'a mut bool,
}

/// The colour an uncovered pixel clears to. A linear HDR clear is radiance too: pre-exposed like the
/// draws.
pub(super) fn forward_clear(pre_exposure: f32) -> wgpu::Color {
    let k = f64::from(pre_exposure);
    wgpu::Color {
        r: 0.02 * k,
        g: 0.02 * k,
        b: 0.025 * k,
        a: 1.0,
    }
}

/// One display-encoded channel back to linear with the 2.2 power the forward shaders use
/// (`utils.wgsl` `decode_srgb`), so a cleared pixel and a shaded pixel of the same display value
/// land on the same sRGB target value.
fn decode_srgb(encoded: f32) -> f32 {
    encoded.max(0.0).powf(2.2)
}

/// How the view's color attachment clears: one value so a pass that skips the sky behind a
/// solid background reads both together.
#[derive(Clone, Copy, Debug)]
pub(in crate::frame) struct FrameClear {
    /// The attachment's clear value (the background where no sky draws).
    pub(in crate::frame) color: wgpu::Color,
    /// The view clears to a solid color (`PostSettings::clear_color`): no sky draws behind the
    /// geometry.
    pub(in crate::frame) solid: bool,
}

/// The frame's color clear value: [`forward_clear`] when the sky fills the background, else the
/// view's solid color `solid` (linear display-referred, `PostSettings::clear_color`).
///
/// - A linear HDR frame writes the radiance that reads `solid` after the post stack's exposure:
///   `solid / post_exposure`, pre-exposed like every other draw. The post stack's display
///   transform then prints it like every other pixel.
/// - A display-referred frame tonemaps in the forward shader with the default display
///   transform, so the clear is that transform of `solid`, computed here: display-encoded for a
///   target the shader encodes (`encode_target`), decoded to linear for an sRGB target, whose
///   hardware encodes.
///
/// Either way the background does not depend on the exposure.
pub(super) fn background_clear(
    solid: Option<[f32; 3]>,
    linear_hdr: bool,
    post_exposure: f32,
    pre_exposure: f32,
    encode_target: bool,
) -> wgpu::Color {
    let Some(solid) = solid else {
        return forward_clear(pre_exposure);
    };
    let solid = solid.map(|c| if c.is_finite() { c.max(0.0) } else { 0.0 });
    let rgb = if linear_hdr {
        let scale = pre_exposure / post_exposure.max(f32::MIN_POSITIVE);
        solid.map(|c| c * scale)
    } else {
        let display = crate::tonemap::display_look(
            crate::tonemap::tonemap_agx(solid),
            crate::DEFAULT_LOOK_CONTRAST,
            crate::DEFAULT_LOOK_SATURATION,
        );
        if encode_target {
            display
        } else {
            display.map(decode_srgb)
        }
    };
    wgpu::Color {
        r: f64::from(rgb[0]),
        g: f64::from(rgb[1]),
        b: f64::from(rgb[2]),
        a: 1.0,
    }
}

/// Solid clear color for [`crate::DebugViewMode::Matcap`] (ADR-15975): bypasses exposure and
/// tonemapping so scene light or exposure changes never alter background pixels.
pub(super) fn matcap_background_clear(solid: Option<[f32; 3]>, encode_target: bool) -> wgpu::Color {
    let linear = solid
        .unwrap_or(crate::matcap::MATCAP_CLEAR_LINEAR)
        .map(|c| if c.is_finite() { c.clamp(0.0, 1.0) } else { 0.0 });
    let rgb = if encode_target {
        linear.map(crate::matcap::linear_to_srgb_channel)
    } else {
        linear
    };
    wgpu::Color {
        r: f64::from(rgb[0]),
        g: f64::from(rgb[1]),
        b: f64::from(rgb[2]),
        a: 1.0,
    }
}

/// Records the `before_blended` slot's passes into the frame encoder while the forward pass is ended.
pub(super) type BeforeBlendedHook<'a> =
    &'a mut dyn FnMut(&mut wgpu::CommandEncoder) -> Result<(), RenderError>;

/// Records the forward color pass. `before_blended`, when set, runs once between the opaque run
/// and the blended run, after resolving opaque color when multisampled.
pub(super) fn record_forward(
    fields: ForwardFields<'_>,
    encoder: &mut wgpu::CommandEncoder,
    pipes: &ForwardPipes<'_>,
    inputs: &ForwardInputs<'_>,
    state: ForwardState<'_>,
    before_blended: Option<BeforeBlendedHook<'_>>,
) -> Result<Option<crate::draw_replay::ReplayLog>, RenderError> {
    // Drop a plan from a frame that never reached its outdoor replay.
    *fields.composite_redraw = None;
    record_forward_body(fields, encoder, pipes, inputs, state, before_blended)
}

/// The forward color pass. It leaves this frame's exempt redraw in
/// [`ForwardFields::composite_redraw`] when one is needed.
fn record_forward_body(
    fields: ForwardFields<'_>,
    encoder: &mut wgpu::CommandEncoder,
    pipes: &ForwardPipes<'_>,
    inputs: &ForwardInputs<'_>,
    state: ForwardState<'_>,
    before_blended: Option<BeforeBlendedHook<'_>>,
) -> Result<Option<crate::draw_replay::ReplayLog>, RenderError> {
    let ForwardFields {
        entries,
        meshes,
        materials,
        objects,
        mask_decals,
        glass,
        shared_draw,
        outdoor,
        composite_redraw,
        frame_index,
        curvature_buffers,
    } = fields;
    let ForwardPipes {
        color_pipe,
        color_pipe_ds,
        color_pipe_pom,
        color_pipe_pom_ds,
        lite_tested,
        sky_pipe,
        add_pipe,
        add_pipe_ds,
        blend_pipe,
        blend_pipe_ds,
        premul_pipe,
        premul_pipe_ds,
        xray_pipe,
        xray_pipe_ds,
        transmit_add_depth_pipe,
        transmit_add_depth_pipe_ds,
        transmit_add_pipe,
        transmit_add_pipe_ds,
        transmit_front_pipe,
        transmit_front_pipe_ds,
        transmit_mul_pipe,
        transmit_mul_pipe_ds,
        transmit_refract_pipe,
        transmit_refract_pipe_ds,
    } = *pipes;
    let ForwardInputs {
        scene,
        target,
        draws,
        opaque_ix,
        blend_ix,
        graph_sets,
        gpu_color,
        glass_pipes,
        glass_pipes_ds,
        glass_bgs,
        mask_sets,
        layers,
        lightmap,
        single_indirect,
        texture_table_group,
        timer,
        view_bg,
        depth_view,
        msaa_depth,
        msaa_color,
        hdr_view,
        front_views,
        refract,
        viewport,
        strategy,
        attach_w,
        attach_h,
        internal_w,
        internal_h,
        samples,
        clear: FrameClear {
            color: clear_color,
            solid: solid_clear,
        },
        airless,
        canopy_cheap,
        in_pass_stamps,
        linear_hdr,
        sky_pass,
        physical_sky,
        trims,
        vis_resolved,
        subsurface_drawn,
        oit,
    } = *inputs;
    let ForwardState {
        binds,
        draw_counts,
        glass_stamped,
        shared_color_stamped,
    } = state;
    // The outdoor composite hazes by depth after this pass. A full forward shader redraws an
    // opaque UnlitFog card afterwards. A sky-layer draw with fog off waits only for the froxel
    // pass: aerial perspective already skips a depth of 1. A lite forward shader has no second draw.
    let full_forward = lite_tested.is_none();
    let outdoor_hdr = samples == 1 && linear_hdr;
    let mist_only = outdoor.plan_mist(scene.quality.volumetric_fog);
    let froxel =
        outdoor_hdr && !airless && (scene.quality.volumetric_fog || mist_only) && outdoor.wants_fog();
    // `sky_pass` is the single-sample HDR LUT sky, which is when aerial perspective runs.
    let aerial = outdoor_hdr && sky_pass && !airless;
    let defer_no_fog_sky = full_forward && froxel;
    let redraw_later = full_forward && (froxel || aerial);
    let _span = tracing::info_span!("forward_pass").entered();
    let color_view = if linear_hdr {
        hdr_view.as_ref().expect("hdr view")
    } else {
        target.view
    };
    let (pass_color, resolve) = match msaa_color {
        Some(msaa) => (msaa, Some(color_view)),
        None => (color_view, None),
    };
    let forward_depth = msaa_depth.as_ref().unwrap_or(depth_view);
    let _crumb = crate::breadcrumbs::frame_pass("opaque");
    // The samples are dropped only when this pass is the last to use them: each of these ends it and
    // resumes in a pass that loads them.
    let discard_msaa = resolve.is_some()
        && oit.is_none()
        && refract.is_none()
        && physical_sky.is_none()
        && before_blended.is_none();
    let mut pass = encoder.segmented_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("forward"),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view: pass_color,
            depth_slice: None,
            resolve_target: resolve,
            ops: wgpu::Operations {
                // The visibility resolve already cleared and shaded this target.
                load: if target.load_color || vis_resolved || subsurface_drawn {
                    wgpu::LoadOp::Load
                } else {
                    wgpu::LoadOp::Clear(clear_color)
                },
                store: if discard_msaa {
                    wgpu::StoreOp::Discard
                } else {
                    wgpu::StoreOp::Store
                },
            },
        })],
        depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
            view: forward_depth,
            depth_ops: Some(wgpu::Operations {
                load: if scene.depth_prepass || subsurface_drawn {
                    wgpu::LoadOp::Load
                } else {
                    wgpu::LoadOp::Clear(1.0)
                },
                store: wgpu::StoreOp::Store,
            }),
            stencil_ops: None,
        }),
        timestamp_writes: None,
        ..Default::default()
    });
    // With post or TAAU the colour attachment is the view-sized HDR
    // target, not the window. Drawing at the window origin (the right
    // half of a split) puts the scissor outside that attachment.
    // The window rectangle is only for the final blit onto `target.view`.
    let draw_vp = if linear_hdr {
        [0.0, 0.0, internal_w as f32, internal_h as f32]
    } else {
        [
            viewport[0],
            viewport[1],
            viewport[2].max(1.0),
            viewport[3].max(1.0),
        ]
    };
    let sc_x = (draw_vp[0] as u32).min(attach_w.saturating_sub(1));
    let sc_y = (draw_vp[1] as u32).min(attach_h.saturating_sub(1));
    let sc_w = (draw_vp[2] as u32).clamp(1, attach_w - sc_x);
    let sc_h = (draw_vp[3] as u32).clamp(1, attach_h - sc_y);
    // The color/depth targets the draw records name (ADR-8224, ADR-11559, ADR-11724): color
    // attachment, MSAA resolve image when `msaa_color` resolves, then depth when stored.
    let target_name = match (msaa_color.is_some(), linear_hdr) {
        (true, _) => "msaa_color",
        (false, true) => "hdr_color",
        (false, false) => "output",
    };
    let opaque_targets: &'static [&'static str] =
        match (msaa_color.is_some(), linear_hdr, msaa_depth.is_some()) {
            (true, true, true) => &["msaa_color", "hdr_color", "msaa_depth"],
            (true, true, false) => &["msaa_color", "hdr_color", "depth"],
            (true, false, true) => &["msaa_color", "output", "msaa_depth"],
            (true, false, false) => &["msaa_color", "output", "depth"],
            (false, true, true) => &["hdr_color", "msaa_depth"],
            (false, true, false) => &["hdr_color", "depth"],
            (false, false, true) => &["output", "msaa_depth"],
            (false, false, false) => &["output", "depth"],
        };
    let blended_resolved_targets: &'static [&'static str] = match (msaa_color.is_some(), linear_hdr) {
        (true, true) => &["msaa_color", "hdr_color"],
        (true, false) => &["msaa_color", "output"],
        (false, true) => &["hdr_color"],
        (false, false) => &["output"],
    };
    let blended_replacement_targets: &'static [&'static str] = match (msaa_color.is_some(), linear_hdr) {
        (true, _) => &["msaa_color"],
        (false, true) => &["hdr_color"],
        (false, false) => &["output"],
    };
    let mut pass_targets = opaque_targets;
    let mut tally = crate::frame_stats::DrawTally::with_texture_table(texture_table_group.as_ref())
        .recording_targets("forward", "opaque", target_name, opaque_targets);
    // The replay scratch is single-sample. An MSAA frame's pipelines cannot target it.
    if samples == 1 && msaa_color.is_none() && msaa_depth.is_none() {
        tally = tally.replaying();
    }
    tally.set_bind_group(&mut pass, 0, view_bg, &[]);
    pass.set_viewport(draw_vp[0], draw_vp[1], draw_vp[2], draw_vp[3], 0.0, 1.0);
    pass.set_scissor_rect(sc_x, sc_y, sc_w, sc_h);
    tally.replay_viewport(draw_vp[0], draw_vp[1], draw_vp[2], draw_vp[3]);
    tally.replay_scissor(sc_x, sc_y, sc_w, sc_h);
    let mut mesh_binds = crate::submission::PassBinds::new(trims);
    if let Some((color_pipes, obj_bg, batch_cmds, batches)) = gpu_color {
        tally.set_bind_group(&mut pass, 1, obj_bg, &[]);
        // (graph key or 0, mask, cull-none, lightmap) of the bound pipeline.
        let mut bound_pipe: Option<(u64, bool, bool, bool)> = None;
        let mut bound_material: Option<u64> = None;
        let mut bound_mesh: Option<u64> = None;
        for batch in batches.iter().filter(|b| b.count > 0) {
            let Some(mesh) = meshes.get(&batch.mesh) else {
                continue;
            };
            let Some(material) = materials.get(&batch.material) else {
                continue;
            };
            // Same test as `fs_main`: `u32(material.alpha.x + 0.5) == 1` is mask.
            let mask = (material.params.alpha[0] + 0.5) as u32 == 1 || mesh.dithered;
            // A graph batch draws with its instanced pipelines only when the draw list
            // classified it as a ready graph draw (`batch.graph`) and the pass pipeline is
            // already built; otherwise it binds the standard surface without compiling on the
            // frame thread.
            let instanced = batch.graph.and_then(|key| {
                let set = graph_sets.get(&(key, batch.double_sided))?;
                let inst = set.instanced.as_ref()?;
                let pipe = if mask {
                    inst.color_mask.try_get()?
                } else {
                    inst.color_opaque.try_get()?
                };
                Some((key, pipe, set.uv1))
            });
            // A batch with a lightmap receiver (`lightmap_paths`, ADR-2107): its variant, group 3
            // and the UV2 stream.
            let lit = lightmap
                .paths
                .instanced_batch(batch.batch_id, batch.double_sided, mask);
            let want = (
                instanced.map_or(0, |(key, ..)| key),
                mask,
                batch.double_sided,
                lit.is_some(),
            );
            if bound_pipe != Some(want) {
                let (pipe, name) = match (lit, instanced) {
                    (Some((pipe, _)), _) => (pipe, "lightmap_instanced"),
                    (None, Some((_, pipe, _))) if mask => (pipe, "material_graph_mask_instanced"),
                    (None, Some((_, pipe, _))) => (pipe, "material_graph_instanced"),
                    (None, None) if mask => (
                        &color_pipes[usize::from(batch.double_sided)][1],
                        "standard_mask_instanced",
                    ),
                    (None, None) => (
                        &color_pipes[usize::from(batch.double_sided)][0],
                        "standard_instanced",
                    ),
                };
                tally.set_pipeline_named(&mut pass, pipe, name);
                bound_pipe = Some(want);
            }
            if bound_material != Some(batch.material) {
                tally.set_bind_group(&mut pass, 2, &material.bg, material.offsets());
                bound_material = Some(batch.material);
            }
            if let Some((_, table)) = lit {
                tally.set_bind_group(&mut pass, 3, table, &[]);
            }
            if lit.is_some() || instanced.is_some_and(|(.., uv1)| uv1) {
                let Some(uv1) = mesh.uv1.as_ref() else {
                    continue;
                };
                mesh_binds.vertex(&mut pass, 1, uv1);
                tally.replay_vertex(1, uv1);
            }
            if trims || bound_mesh != Some(batch.mesh) {
                mesh_binds.mesh(&mut pass, &mesh.vb, &mesh.ib);
                bound_mesh = Some(batch.mesh);
            }
            // The live bind is skipped when this mesh is already bound. The replay log still
            // needs the buffers, because a later draw is replayed without the earlier live pass.
            tally.replay_mesh(&mesh.vb, &mesh.ib);
            if let Some(cmds) = batch_cmds.as_ref() {
                tally.identify(|| crate::frame_stats::DrawIdentity {
                    mesh: Some(batch.mesh),
                    material: Some(batch.material),
                    objects: batch_objects(draws, batch.start, batch.count),
                    instances: Some(batch.count),
                });
                tally.draw_indexed_indirect(&mut pass, cmds, u64::from(batch.batch_id) * 20);
            }
        }
    }
    tally.set_pipeline_named(&mut pass, color_pipe, "standard");
    let mut bound_graph: (Option<u64>, bool) = (None, false);
    // A masked instance's or a lightmap receiver's pipeline is bound (`mask_decals_gpu`,
    // `lightmap_forward`): the next draw rebinds.
    let mut mask_bound = false;
    let mut bound_tested = false;
    for draw_index in opaque_ix {
        let draw = &draws[*draw_index];
        if gpu_color.is_some() && draw.indirect.is_some() {
            continue;
        }
        // Drawn before this pass (`subsurface_gpu`).
        if draw.subsurface {
            continue;
        }
        let lite_test = lite_tested
            .filter(|_| draw.alpha_mode != crate::ALPHA_OPAQUE || draw.lod_dither != super::LOD_DITHER_NONE);
        let graph = draw.graph.and_then(|key| graph_sets.get(&(key, draw.cull_off)));
        // A lightmap receiver: the `LIGHTMAP` pipeline, group 3 at its entry's block and the UV2
        // stream in slot 1 (below).
        let lightmapped = draw
            .lightmap
            .and_then(|entry| lightmap.bind(draw.cull_off, lite_test.is_some(), entry));
        let pom_curv_buf = if draw.silhouette_pom && graph.is_none() && lightmapped.is_none() {
            curvature_buffers.get(&draw.mesh).map(|(_, buf)| buf)
        } else {
            None
        };
        let pom_draw = draw.silhouette_pom
            && graph.is_none()
            && lightmapped.is_none()
            && !draw.mask
            && !draw.film
            && lite_tested.is_none();
        if let Some((pipe, bg, offset)) = lightmapped {
            tally.set_pipeline_named(&mut pass, pipe, "lightmap");
            tally.set_bind_group(&mut pass, 3, bg, &[offset]);
            mask_bound = true;
        } else if draw.mask
            && let Some(set) = mask_sets[usize::from(draw.cull_off)].as_ref()
            && let Some(bg) = mask_decals.bind_group(draw.object)
            && let Some(pipe) = set.opaque.try_get()
        {
            tally.set_pipeline_named(&mut pass, pipe, "mask_decals");
            tally.set_bind_group(&mut pass, 3, bg, &[]);
            mask_bound = true;
        } else if draw.film
            // The Mobile lite tiers (ADR-1874) shade an opaque film as its base Fresnel.
            && lite_tested.is_none()
            && let Some(pipe) = layers.film.pipeline(draw.cull_off, draw.alpha_mode)
            && let Some(binding) = materials.get(&draw.material).and_then(|m| m.film.as_ref())
        {
            tally.set_pipeline_named(&mut pass, pipe, "thin_film");
            tally.set_bind_group(&mut pass, 3, binding.bind_group(), &[]);
            mask_bound = true;
        } else if let Some((pipe, bg)) = layers.weather_draw(draw, materials.get(&draw.material)) {
            tally.set_pipeline_named(&mut pass, pipe, "weathering");
            tally.set_bind_group(&mut pass, 3, bg, &[]);
            mask_bound = true;
        } else if pom_draw {
            let curved = pom_curv_buf.is_some();
            let (pipe, name) = match (draw.cull_off, curved) {
                (false, false) => (&color_pipe_pom[0], "silhouette_pom"),
                (true, false) => (&color_pipe_pom_ds[0], "silhouette_pom_double_sided"),
                (false, true) => (&color_pipe_pom[1], "silhouette_pom_curved"),
                (true, true) => (&color_pipe_pom_ds[1], "silhouette_pom_curved_double_sided"),
            };
            tally.set_pipeline_named(&mut pass, pipe, name);
            mask_bound = true;
        } else if draw.detail_uv1
            && lite_tested.is_none()
            && let Some(pipe) = layers.detail_uv1[usize::from(draw.cull_off)]
                .as_ref()
                .and_then(|set| set.try_get())
            && meshes.get(&draw.mesh).is_some_and(|mesh| mesh.uv1.is_some())
        {
            tally.set_pipeline_named(&mut pass, pipe, "detail_uv1");
            mask_bound = true;
        } else if (draw.graph, draw.cull_off) != bound_graph
            || mask_bound
            || lite_test.is_some() != bound_tested
        {
            match graph {
                Some(graph) => tally.set_pipeline_named(&mut pass, graph.color.get(), "material_graph"),
                None if lite_test.is_some() => {
                    if let Some(pipes) = lite_test {
                        tally.set_pipeline_named(&mut pass, pipes[usize::from(draw.cull_off)], "lite_tested");
                    }
                }
                None if draw.cull_off => {
                    tally.set_pipeline_named(&mut pass, color_pipe_ds, "standard_double_sided")
                }
                None => tally.set_pipeline_named(&mut pass, color_pipe, "standard"),
            }
            bound_graph = (draw.graph, draw.cull_off);
            bound_tested = lite_test.is_some();
            mask_bound = false;
        }
        let Some(mesh) = meshes.get(&draw.mesh) else {
            missing_draw_entry(&entries.skips, "mesh", draw.mesh);
            continue;
        };
        let Some(object) = objects.get(&draw.uniform_key()) else {
            missing_draw_entry(&entries.skips, "object", draw.object);
            continue;
        };
        let Some(material) = materials.get(&draw.material) else {
            missing_draw_entry(&entries.skips, "material", draw.material);
            continue;
        };
        if lightmapped.is_some() || draw.detail_uv1 || graph.is_some_and(|graph| graph.uv1) {
            let Some(uv1) = mesh.uv1.as_ref() else {
                continue;
            };
            mesh_binds.vertex(&mut pass, 1, uv1);
            tally.replay_vertex(1, uv1);
        } else if pom_draw && let Some(buf) = pom_curv_buf {
            mesh_binds.vertex(&mut pass, 1, buf);
            tally.replay_vertex(1, buf);
        }
        tally.set_bind_group(&mut pass, 1, &object.bg, &[]);
        tally.set_bind_group(&mut pass, 2, &material.bg, material.offsets());
        mesh_binds.mesh(&mut pass, &mesh.vb, &mesh.ib);
        tally.replay_mesh(&mesh.vb, &mesh.ib);
        tally.identify(|| draw_identity(draw));
        if strategy == crate::gpu_driven::IndirectStrategy::SingleIndirect
            && draw.rigid
            && let Some(index) = draw.indirect
            && let Some(buf) = single_indirect.as_ref()
        {
            tally.draw_indexed_indirect(&mut pass, buf, u64::from(index) * 20);
        } else {
            tally.draw_indexed(&mut pass, mesh.indices(), mesh.base_vertex, 0..1);
        }
    }
    let opaque_replay = tally.take_replay();
    draw_counts.opaque = tally.finish();
    if samples == 1
        && let Some(draw) = shared_draw.as_ref()
    {
        let stamp = timer.as_ref().filter(|_| in_pass_stamps);
        if let Some((set, _)) = stamp {
            set.write_in_pass(&mut pass, SHARED_QUERY_BASE + 2);
        }
        draw.draw(&mut pass, crate::SharedPass::Color);
        mesh_binds.forget();
        if let Some((set, _)) = stamp {
            set.write_in_pass(&mut pass, SHARED_QUERY_BASE + 3);
            *shared_color_stamped = true;
        }
        // The shared draw binds its own group 0. The sky and the
        // translucent loop below use the frame's view group, and the
        // sky pass is optional, so put the view group back here.
        pass.set_bind_group(0, view_bg, &[]);
    }
    // Sky behind the opaque geometry. A view composited over an earlier one
    // (`load_color`) keeps what is already there; no IBL means no sky to show.
    // A solid clear color stands in for the sky.
    if scene.ibl && !target.load_color && !sky_pass && !airless && !solid_clear {
        pass.set_pipeline(sky_pipe);
        pass.set_bind_group(0, view_bg, &[]);
        pass.draw(0..3, 0..1);
    }
    if let Some(sky) = physical_sky.filter(|_| !solid_clear) {
        if samples == 1 {
            // Single-sample forward pass: draw physical sky inline at z = 1.0 with hardware
            // Equal depth compare, keeping HDR and depth on-tile with no pass split.
            sky.draw_background_inline(&mut pass);
            pass.set_bind_group(0, view_bg, &[]);
        } else {
            // MSAA fallback: sample single-sample opaque depth in a separate pass.
            drop(pass);
            sky.draw_background(encoder, pass_color);
            mesh_binds.forget();
            pass = oit_gpu::begin_blended_run(encoder, pass_color, forward_depth, resolve, false);
            pass_targets = blended_resolved_targets;
            pass.set_bind_group(0, view_bg, &[]);
            pass.set_viewport(draw_vp[0], draw_vp[1], draw_vp[2], draw_vp[3], 0.0, 1.0);
            pass.set_scissor_rect(sc_x, sc_y, sc_w, sc_h);
        }
    }
    // `before_blended` passes (ADR-16538): the color holds the lit opaque image and the sky
    // background, and the depth holds opaque geometry only. Ending the pass resolves MSAA color;
    // the hook expands a written result back to its samples before the blended run resumes.
    if let Some(hook) = before_blended {
        drop(pass);
        {
            let _span = tracing::info_span!("before_blended").entered();
            hook(encoder)?;
        }
        mesh_binds.forget();
        let store_depth = pass_targets == opaque_targets;
        pass = oit_gpu::begin_blended_run(encoder, pass_color, forward_depth, resolve, store_depth);
        if !store_depth {
            pass_targets = blended_resolved_targets;
        }
        pass.set_bind_group(0, view_bg, &[]);
        pass.set_viewport(draw_vp[0], draw_vp[1], draw_vp[2], draw_vp[3], 0.0, 1.0);
        pass.set_scissor_rect(sc_x, sc_y, sc_w, sc_h);
    }
    // The sky layer (ADR-10908): over the sky background, under every other blended draw.
    if draws.iter().any(|draw| draw.visible && draw.sky_layer) {
        record_sky_layer(
            &mut pass,
            &SkyLayerDraws {
                scene,
                draws,
                entries,
                meshes,
                materials,
                objects,
                graph_sets,
                layers,
                pipes,
                texture_table_group,
                target_name,
                targets: pass_targets,
                viewport: draw_vp,
                skip_no_fog: defer_no_fog_sky,
            },
            &mut mesh_binds,
            draw_counts,
        );
    }
    // The far-field panorama sits over the sky and under every blended draw (ADR-16492).
    // MSAA skips it: the depth test is the single-sample clear of 1.
    if samples == 1
        && let Some(draw) = shared_draw.as_ref()
    {
        let _span = tracing::info_span!("horizon_backdrop").entered();
        draw.draw_horizon(&mut pass);
        pass.set_bind_group(0, view_bg, &[]);
    }
    // Translucent draws accumulate and composite here, over the opaque image and under the rest of
    // the blended run: glass draws over them, and the refraction copy below sees them (ADR-2065).
    if let Some(oit) = oit {
        drop(pass);
        let counts = oit_gpu::record_oit(
            encoder,
            oit,
            &oit_gpu::OitDraws {
                entries,
                meshes,
                materials,
                objects,
                draws,
                graph_sets,
                view_bg,
                depth: forward_depth,
                color: pass_color,
                texture_table_group,
                viewport: draw_vp,
                scissor: [sc_x, sc_y, sc_w, sc_h],
                trims,
            },
            binds,
        );
        draw_counts.translucent = draw_counts.translucent.plus(counts);
        // A new pass holds no buffers.
        mesh_binds.forget();
        pass = oit_gpu::begin_blended_run(encoder, pass_color, forward_depth, resolve, false);
        pass_targets = blended_resolved_targets;
        pass.set_bind_group(0, view_bg, &[]);
        pass.set_viewport(draw_vp[0], draw_vp[1], draw_vp[2], draw_vp[3], 0.0, 1.0);
        pass.set_scissor_rect(sc_x, sc_y, sc_w, sc_h);
    }
    if let Some((source, copy, refract_bg)) = refract.as_ref() {
        let _span = tracing::info_span!("refraction_copy").entered();
        let _crumb = crate::breadcrumbs::frame_pass("refraction_copy");
        drop(pass);
        // `refraction_copy` / `glass_front_layer` (ADR-7986): stamps between the passes, so the
        // split works without in-pass timestamps too.
        let split_stamp = |encoder: &mut wgpu::CommandEncoder, k: u32| {
            if let Some((set, _)) = timer.as_ref() {
                set.write(encoder, super::timing::GLASS_SPLIT_QUERY_BASE + k);
            }
        };
        split_stamp(encoder, 0);
        encoder.copy_texture_to_texture(source.as_image_copy(), copy.as_image_copy(), source.size());
        split_stamp(encoder, 1);
        // Glass front layer: the nearest transmissive layer's depth and transmittance
        // (`fs_transmit`, depth-tested among the panes only: a pane nearer than a visible
        // one is visible too). The panes' own light is added after their run's
        // multiplies, the panes behind the nearest weighted by its transmittance
        // (`front_layer_weight`), so the far side of a canopy no longer adds its
        // reflection over the near side unattenuated.
        if let Some((front_depth, front_t)) = front_views.as_ref() {
            let _span = tracing::info_span!("glass_front_layer").entered();
            let _crumb = crate::breadcrumbs::frame_pass("glass_front_layer");
            split_stamp(encoder, 2);
            let mut front = encoder.segmented_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("glass front layer"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: front_t,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::WHITE),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: front_depth,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(1.0),
                        store: wgpu::StoreOp::Store,
                    }),
                    stencil_ops: None,
                }),
                timestamp_writes: None,
                ..Default::default()
            });
            let mut front_tally =
                crate::frame_stats::DrawTally::with_texture_table(texture_table_group.as_ref())
                    .recording_targets(
                        "forward",
                        "translucent",
                        "glass_front_transmittance",
                        &["glass_front_transmittance", "glass_front_depth"],
                    );
            front_tally.set_bind_group(&mut front, 0, view_bg, &[]);
            front.set_viewport(draw_vp[0], draw_vp[1], draw_vp[2], draw_vp[3], 0.0, 1.0);
            front.set_scissor_rect(sc_x, sc_y, sc_w, sc_h);
            let mut front_binds = crate::submission::PassBinds::new(trims);
            for draw_index in blend_ix {
                let draw = &draws[*draw_index];
                if !draw.transmissive || draw.graph.is_some() {
                    continue;
                }
                let Some(mesh) = meshes.get(&draw.mesh) else {
                    missing_draw_entry(&entries.skips, "mesh", draw.mesh);
                    continue;
                };
                let Some(object) = objects.get(&draw.uniform_key()) else {
                    missing_draw_entry(&entries.skips, "object", draw.object);
                    continue;
                };
                let Some(material) = materials.get(&draw.material) else {
                    missing_draw_entry(&entries.skips, "material", draw.material);
                    continue;
                };
                front_tally.set_pipeline_named(
                    &mut front,
                    if draw.cull_off {
                        transmit_front_pipe_ds.get()
                    } else {
                        transmit_front_pipe.get()
                    },
                    if draw.cull_off {
                        "glass_front_double_sided"
                    } else {
                        "glass_front"
                    },
                );
                front_tally.set_bind_group(&mut front, 1, &object.bg, &[]);
                front_tally.set_bind_group(&mut front, 2, &material.bg, material.offsets());
                front_binds.mesh(&mut front, &mesh.vb, &mesh.ib);
                front_tally.identify(|| draw_identity(draw));
                front_tally.draw_indexed(&mut front, mesh.indices(), mesh.base_vertex, 0..1);
            }
            draw_counts.translucent = draw_counts.translucent.plus(front_tally.finish());
            binds.add(front_binds.counts());
            drop(front);
            split_stamp(encoder, 3);
        }
        // A new pass holds no buffers.
        mesh_binds.forget();
        pass = encoder.segmented_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("forward blended (refraction)"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: pass_color,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Load,
                    store: wgpu::StoreOp::Store,
                },
            })],
            // Read-only: `fs_refract` samples the same depth.
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: forward_depth,
                depth_ops: None,
                stencil_ops: None,
            }),
            timestamp_writes: None,
            ..Default::default()
        });
        pass.set_bind_group(0, view_bg, &[]);
        pass.set_bind_group(3, refract_bg, &[]);
        pass.set_viewport(draw_vp[0], draw_vp[1], draw_vp[2], draw_vp[3], 0.0, 1.0);
        pass.set_scissor_rect(sc_x, sc_y, sc_w, sc_h);
        pass_targets = blended_replacement_targets;
    }
    // Translucent draws that stay in the original forward pass share its resolve target and stored
    // depth attachment; replacement passes bind read-only depth (`depth_ops: None`) and keep or
    // drop the resolve target per pass descriptor (ADR-11724, ADR-16538).
    let translucent_targets: &'static [&'static str] = pass_targets;
    // With the front layer, a run of consecutive transmissive draws multiplies first and
    // adds its panes' own light after (`deferred`), flushed before any other blended
    // draw and at the end. Without it each pane adds right after its multiply.
    let mut tally = crate::frame_stats::DrawTally::with_texture_table(texture_table_group.as_ref())
        .recording_targets("forward", "translucent", target_name, translucent_targets);
    let defer_adds = front_views.is_some();
    let mut deferred: Vec<usize> = Vec::new();
    // `forward_glass`: the translucent section below, timed inside the pass.
    let glass_stamp = timer.as_ref().filter(|_| in_pass_stamps && !blend_ix.is_empty());
    if let Some((set, _)) = glass_stamp {
        set.write_in_pass(&mut pass, FORWARD_GLASS_QUERY_BASE);
    }
    let flush_adds = |pass: &mut wgpu::RenderPass<'_>,
                      tally: &mut crate::frame_stats::DrawTally,
                      deferred: &mut Vec<usize>,
                      mesh_binds: &mut crate::submission::PassBinds| {
        for draw_index in deferred.drain(..) {
            let draw = &draws[draw_index];
            let Some(mesh) = meshes.get(&draw.mesh) else {
                missing_draw_entry(&entries.skips, "mesh", draw.mesh);
                continue;
            };
            let Some(object) = objects.get(&draw.uniform_key()) else {
                missing_draw_entry(&entries.skips, "object", draw.object);
                continue;
            };
            let Some(material) = materials.get(&draw.material) else {
                missing_draw_entry(&entries.skips, "material", draw.material);
                continue;
            };
            let ds = draw.cull_off;
            tally.set_bind_group(pass, 1, &object.bg, &[]);
            tally.set_bind_group(pass, 2, &material.bg, material.offsets());
            mesh_binds.mesh(pass, &mesh.vb, &mesh.ib);
            tally.identify(|| draw_identity(draw));
            let glass_for_draw = if ds {
                glass_pipes_ds.as_ref()
            } else {
                glass_pipes.as_ref()
            };
            if let (Some(index), Some((glass_set, _))) = (draw.glass, glass_for_draw)
                && let Some(glass_bg) = glass_bgs.get(index)
            {
                tally.set_bind_group(pass, 3, glass_bg, &[]);
                let cheap =
                    canopy_cheap && !draw.canopy_outside && glass.get(index).is_some_and(|g| g.inside);
                tally.set_pipeline_named(pass, glass_set.add_for(true, cheap), "glass_add");
                tally.draw_indexed(pass, mesh.indices(), mesh.base_vertex, 0..1);
                if let Some((_, _, refract_bg)) = refract.as_ref() {
                    tally.set_bind_group(pass, 3, refract_bg, &[]);
                }
                continue;
            }
            tally.set_pipeline_named(
                pass,
                if ds {
                    transmit_add_depth_pipe_ds.get()
                } else {
                    transmit_add_depth_pipe.get()
                },
                "transmit_add",
            );
            tally.draw_indexed(pass, mesh.indices(), mesh.base_vertex, 0..1);
        }
    };
    for draw_index in blend_ix {
        let draw = &draws[*draw_index];
        let Some(mesh) = meshes.get(&draw.mesh) else {
            missing_draw_entry(&entries.skips, "mesh", draw.mesh);
            continue;
        };
        let Some(object) = objects.get(&draw.uniform_key()) else {
            missing_draw_entry(&entries.skips, "object", draw.object);
            continue;
        };
        let Some(material) = materials.get(&draw.material) else {
            missing_draw_entry(&entries.skips, "material", draw.material);
            continue;
        };
        let ds = draw.cull_off;
        let graph = draw.graph.and_then(|key| graph_sets.get(&(key, draw.cull_off)));
        let defer = defer_adds && draw.transmissive && draw.graph.is_none();
        if !defer && !deferred.is_empty() {
            flush_adds(&mut pass, &mut tally, &mut deferred, &mut mesh_binds);
        }
        let pipeline = match (graph, draw.alpha_mode) {
            (None, _) if draw.xray && !draw.transmissive && ds => xray_pipe_ds.get(),
            (None, _) if draw.xray && !draw.transmissive => xray_pipe.get(),
            // Transmissive graph: `transmit_mul` below, then its own light added
            // (`fs_main` writes alpha 0 for it, so the target's alpha stays; ADR-347).
            (Some(graph), _) if draw.transmissive => graph.add.get(),
            (Some(graph), ALPHA_PREMULTIPLIED) => graph.premul.get(),
            (Some(graph), ALPHA_ADDITIVE) => graph.add.get(),
            (Some(graph), _) => graph.blend.get(),
            (None, ALPHA_PREMULTIPLIED) if ds => premul_pipe_ds.get(),
            (None, ALPHA_PREMULTIPLIED) => premul_pipe.get(),
            (None, ALPHA_ADDITIVE) if ds => add_pipe_ds.get(),
            (None, ALPHA_ADDITIVE) => add_pipe.get(),
            (None, _) if ds => blend_pipe_ds.get(),
            (None, _) => blend_pipe.get(),
        };
        // A masked instance (`mask_decals_gpu`): its blend variant and group 3.
        let mask_draw = if draw.mask {
            mask_sets[usize::from(ds)]
                .as_ref()
                .zip(mask_decals.bind_group(draw.object))
                .and_then(|(set, bg)| Some((set.blend.try_get()?, bg)))
        } else {
            None
        };
        // A thin film (`thin_film_gpu`): its blend variant and the material's group 3.
        let film_draw = if draw.film {
            layers
                .film
                .pipeline(ds, draw.alpha_mode)
                .zip(material.film.as_ref())
        } else {
            None
        };
        let weather_draw = layers.weather_draw(draw, Some(material));
        if graph.is_some_and(|graph| graph.uv1) {
            let Some(uv1) = mesh.uv1.as_ref() else {
                continue;
            };
            mesh_binds.vertex(&mut pass, 1, uv1);
        }
        tally.set_bind_group(&mut pass, 1, &object.bg, &[]);
        tally.set_bind_group(&mut pass, 2, &material.bg, material.offsets());
        mesh_binds.mesh(&mut pass, &mesh.vb, &mesh.ib);
        tally.identify(|| draw_identity(draw));
        // Cull-none `GLASS` set for a double-sided pane (a canopy seen from inside, a
        // window's back face). The frame's set culls back faces.
        let glass_for_draw = if ds {
            glass_pipes_ds.as_ref()
        } else {
            glass_pipes.as_ref()
        };
        if let (Some(index), Some((glass_set, _))) = (draw.glass, glass_for_draw)
            && let Some(glass_bg) = glass_bgs.get(index)
        {
            // Own-canopy / damaged glass: the `GLASS` variant with its own group 3. The
            // refraction copy was taken before any blended draw, so glass seen through
            // this instance still refracts.
            tally.set_bind_group(&mut pass, 3, glass_bg, &[]);
            tally.set_pipeline_named(&mut pass, &glass_set.mul, "glass_multiply");
            tally.draw_indexed(&mut pass, mesh.indices(), mesh.base_vertex, 0..1);
            if refract.is_some() && draw.refracts {
                tally.set_pipeline_named(&mut pass, &glass_set.refract, "glass_refract");
                tally.draw_indexed(&mut pass, mesh.indices(), mesh.base_vertex, 0..1);
            }
            if defer {
                deferred.push(*draw_index);
            } else {
                let cheap =
                    canopy_cheap && !draw.canopy_outside && glass.get(index).is_some_and(|g| g.inside);
                tally.set_pipeline_named(&mut pass, glass_set.add_for(false, cheap), "glass_add");
                tally.draw_indexed(&mut pass, mesh.indices(), mesh.base_vertex, 0..1);
            }
            if let Some((_, _, refract_bg)) = refract.as_ref() {
                tally.set_bind_group(&mut pass, 3, refract_bg, &[]);
            }
            continue;
        }
        if draw.transmissive && draw.graph.is_none() {
            // What is behind × transmittance, then + the surface's own light.
            tally.set_pipeline_named(
                &mut pass,
                if ds {
                    transmit_mul_pipe_ds.get()
                } else {
                    transmit_mul_pipe.get()
                },
                "transmit_multiply",
            );
            tally.draw_indexed(&mut pass, mesh.indices(), mesh.base_vertex, 0..1);
            if refract.is_some() && draw.refracts {
                // + transmittance × (bent background − unbent background).
                tally.set_pipeline_named(
                    &mut pass,
                    if ds {
                        transmit_refract_pipe_ds.get()
                    } else {
                        transmit_refract_pipe.get()
                    },
                    "transmit_refract",
                );
                tally.draw_indexed(&mut pass, mesh.indices(), mesh.base_vertex, 0..1);
            }
            if defer {
                deferred.push(*draw_index);
                continue;
            }
            // With the opaque depth bound (refraction copy), the pane's own reflection
            // takes its traced visibility (`fs_transmit_add`).
            tally.set_pipeline_named(
                &mut pass,
                match (refract.is_some(), ds) {
                    (true, true) => transmit_add_depth_pipe_ds.get(),
                    (true, false) => transmit_add_depth_pipe.get(),
                    (false, true) => transmit_add_pipe_ds.get(),
                    (false, false) => transmit_add_pipe.get(),
                },
                "transmit_add",
            );
        } else if draw.transmissive
            && let Some(graph) = graph
        {
            // A transmissive graph (ADR-347): what is behind × its tinted transmittance
            // (`fs_transmit` on the graph's base colour), then + its own light. It has no
            // refraction pass and no glass front layer.
            tally.set_pipeline_named(
                &mut pass,
                graph.transmit_mul.get(),
                "material_graph_transmit_multiply",
            );
            tally.draw_indexed(&mut pass, mesh.indices(), mesh.base_vertex, 0..1);
            tally.set_pipeline_named(&mut pass, pipeline, "material_graph_add");
        } else if let Some((pipe, bg)) = mask_draw {
            tally.set_pipeline_named(&mut pass, pipe, "mask_decals_blend");
            tally.set_bind_group(&mut pass, 3, bg, &[]);
            tally.draw_indexed(&mut pass, mesh.indices(), mesh.base_vertex, 0..1);
            // The transmissive draws after it read the refraction group there.
            if let Some((_, _, refract_bg)) = refract.as_ref() {
                tally.set_bind_group(&mut pass, 3, refract_bg, &[]);
            }
            continue;
        } else if let Some((pipe, binding)) = film_draw {
            tally.set_pipeline_named(&mut pass, pipe, "thin_film_blend");
            tally.set_bind_group(&mut pass, 3, binding.bind_group(), &[]);
            tally.draw_indexed(&mut pass, mesh.indices(), mesh.base_vertex, 0..1);
            if let Some((_, _, refract_bg)) = refract.as_ref() {
                tally.set_bind_group(&mut pass, 3, refract_bg, &[]);
            }
            continue;
        } else if let Some((pipe, bg)) = weather_draw {
            tally.set_pipeline_named(&mut pass, pipe, "weathering_blend");
            tally.set_bind_group(&mut pass, 3, bg, &[]);
            tally.draw_indexed(&mut pass, mesh.indices(), mesh.base_vertex, 0..1);
            if let Some((_, _, refract_bg)) = refract.as_ref() {
                tally.set_bind_group(&mut pass, 3, refract_bg, &[]);
            }
            continue;
        } else {
            tally.set_pipeline_named(
                &mut pass,
                pipeline,
                blend_pipeline_name(graph.is_some(), draw.xray, draw.alpha_mode),
            );
        }
        tally.draw_indexed(&mut pass, mesh.indices(), mesh.base_vertex, 0..1);
    }
    if !deferred.is_empty() {
        flush_adds(&mut pass, &mut tally, &mut deferred, &mut mesh_binds);
    }
    draw_counts.translucent = draw_counts.translucent.plus(tally.finish());
    if let Some((set, _)) = glass_stamp {
        set.write_in_pass(&mut pass, FORWARD_GLASS_QUERY_BASE + 1);
        *glass_stamped = true;
    }
    binds.add(mesh_binds.counts());
    if redraw_later {
        *composite_redraw = prepare_composite_redraw(
            &RedrawSources {
                scene,
                draws,
                entries,
                meshes,
                materials,
                objects,
                graph_sets,
                pipes,
                layers,
                view_bg,
                texture_table: texture_table_group,
                viewport,
            },
            defer_no_fog_sky,
        )
        .map(|plan| (frame_index, plan));
    }
    Ok(opaque_replay)
}

/// What [`record_sky_layer`] draws with.
struct SkyLayerDraws<'a, 'p> {
    scene: &'a FrameScene<'a>,
    draws: &'a [Draw],
    entries: &'a lifecycle::EntryLifecycle,
    meshes: &'a crate::key_hash::KeyMap<u64, MeshEntry>,
    materials: &'a crate::key_hash::KeyMap<u64, MaterialEntry>,
    objects: &'a crate::key_hash::KeyMap<ObjectUniformKey, ObjectEntry>,
    graph_sets: &'a GraphSets,
    pipes: &'a ForwardPipes<'p>,
    layers: SurfaceLayers<'a>,
    texture_table_group: &'a Option<wgpu::BindGroup>,
    target_name: &'static str,
    /// The attachments of the pass the layer draws into: the forward pass's own list, or the
    /// replacement blended run's targets after `physical_sky` or `before_blended`.
    targets: &'static [&'static str],
    viewport: [f32; 4],
    /// Skip the draws [`deferred_sky_draw`] names. The froxel pass would haze them; they are drawn
    /// after it.
    skip_no_fog: bool,
}

/// The sky layer (`LabMaterial::sky_layer`, ADR-10908): the frame's visible `Draw::sky_layer`
/// draws with sky meshes (`LabMaterial::sky_mesh`, ADR-16538) first and then submission order,
/// with the viewport's depth range collapsed onto the far plane. Every fragment lands at depth 1,
/// so the blended pipelines' `LessEqual` test passes only where the depth is still the clear (no
/// opaque surface: the sky), and nothing writes depth. Restores the full depth range for the draws
/// after it. A draw whose blend variant is not built yet waits a frame.
fn record_sky_layer(
    pass: &mut wgpu::RenderPass<'_>,
    sky: &SkyLayerDraws<'_, '_>,
    mesh_binds: &mut crate::submission::PassBinds,
    draw_counts: &mut crate::frame_stats::FrameDrawCounts,
) {
    let _span = tracing::info_span!("sky_layer").entered();
    let [x, y, w, h] = sky.viewport;
    pass.set_viewport(x, y, w, h, 1.0, 1.0);
    let mut tally = crate::frame_stats::DrawTally::with_texture_table(sky.texture_table_group.as_ref())
        .recording_targets("forward", "translucent", sky.target_name, sky.targets);
    let p = sky.pipes;
    for sky_mesh_group in [true, false] {
        for draw in sky
            .draws
            .iter()
            .filter(|draw| draw.visible && draw.sky_layer && is_sky_mesh(sky.scene, draw) == sky_mesh_group)
        {
            if sky.skip_no_fog && deferred_sky_draw(sky.scene, sky.materials, draw) {
                continue;
            }
            let Some(mesh) = sky.meshes.get(&draw.mesh) else {
                missing_draw_entry(&sky.entries.skips, "mesh", draw.mesh);
                continue;
            };
            let Some(object) = sky.objects.get(&draw.uniform_key()) else {
                missing_draw_entry(&sky.entries.skips, "object", draw.object);
                continue;
            };
            let Some(material) = sky.materials.get(&draw.material) else {
                missing_draw_entry(&sky.entries.skips, "material", draw.material);
                continue;
            };
            let ds = draw.cull_off;
            let graph = draw.graph.and_then(|key| sky.graph_sets.get(&(key, ds)));
            let film_draw = if draw.film && graph.is_none() {
                sky.layers
                    .film
                    .pipeline(ds, draw.alpha_mode)
                    .zip(material.film.as_ref())
                    .map(|(pipe, binding)| (pipe, binding.bind_group(), "thin_film_blend"))
            } else {
                None
            };
            // The variant of its own group 3 this draw takes, if any.
            let own_draw = film_draw.or_else(|| {
                sky.layers
                    .weather_draw(draw, Some(material))
                    .map(|(pipe, bg)| (pipe, bg, "weathering_blend"))
            });
            let pipeline = match (graph, draw.alpha_mode) {
                (Some(graph), ALPHA_PREMULTIPLIED) => Some(graph.premul.get()),
                (Some(graph), ALPHA_ADDITIVE) => Some(graph.add.get()),
                (Some(graph), _) => Some(graph.blend.get()),
                (None, ALPHA_PREMULTIPLIED) if ds => p.premul_pipe_ds.try_get(),
                (None, ALPHA_PREMULTIPLIED) => p.premul_pipe.try_get(),
                (None, ALPHA_ADDITIVE) if ds => p.add_pipe_ds.try_get(),
                (None, ALPHA_ADDITIVE) => p.add_pipe.try_get(),
                (None, _) if ds => p.blend_pipe_ds.try_get(),
                (None, _) => p.blend_pipe.try_get(),
            };
            let Some(pipeline) = own_draw.map(|(pipe, ..)| pipe).or(pipeline) else {
                continue;
            };
            if graph.is_some_and(|graph| graph.uv1) {
                let Some(uv1) = mesh.uv1.as_ref() else {
                    continue;
                };
                mesh_binds.vertex(pass, 1, uv1);
            }
            tally.set_bind_group(pass, 1, &object.bg, &[]);
            tally.set_bind_group(pass, 2, &material.bg, material.offsets());
            mesh_binds.mesh(pass, &mesh.vb, &mesh.ib);
            tally.identify(|| draw_identity(draw));
            tally.set_pipeline_named(
                pass,
                pipeline,
                own_draw.map_or_else(
                    || blend_pipeline_name(graph.is_some(), false, draw.alpha_mode),
                    |(.., name)| name,
                ),
            );
            if let Some((_, bg, _)) = own_draw {
                tally.set_bind_group(pass, 3, bg, &[]);
            }
            tally.draw_indexed(pass, mesh.indices(), mesh.base_vertex, 0..1);
        }
    }
    draw_counts.translucent = draw_counts.translucent.plus(tally.finish());
    pass.set_viewport(x, y, w, h, 0.0, 1.0);
}

/// Fog off on the packed material (`alpha.z` bit 4, `MATERIAL_NO_FOG`).
fn material_fog_off(materials: &crate::key_hash::KeyMap<u64, MaterialEntry>, key: u64) -> bool {
    materials
        .get(&key)
        .is_some_and(|material| (material.params.alpha[2] + 0.5) as u32 & 16 != 0)
}

/// Whether the draw comes from a sky mesh (`LabMaterial::sky_mesh`, ADR-16538).
fn is_sky_mesh(scene: &FrameScene<'_>, draw: &Draw) -> bool {
    scene
        .meshes
        .get(draw.src)
        .is_some_and(|mesh| mesh.material.sky_mesh)
}

/// A fog-off sky-layer draw that waits for the froxel composite. A sky mesh does not wait: it is
/// the background every other sky-layer, backdrop and blended draw goes over, and drawing it after
/// them would erase them wherever no opaque surface was drawn.
fn deferred_sky_draw(
    scene: &FrameScene<'_>,
    materials: &crate::key_hash::KeyMap<u64, MaterialEntry>,
    draw: &Draw,
) -> bool {
    draw.visible && draw.sky_layer && material_fog_off(materials, draw.material) && !is_sky_mesh(scene, draw)
}

/// An opaque `UnlitFog` card. Its forward colour is put back after the outdoor composite.
/// A blended card is already a second blend, and an x-ray draw ignores the depth the composite used.
fn exempt_unlit_fog(draw: &Draw) -> bool {
    draw.visible
        && !draw.sky_layer
        && !draw.xray
        && draw.alpha_mode < ALPHA_BLEND
        && draw.over[1] & crate::render_override::OVERRIDE_UNLIT_FOG != 0
}

/// One exempt draw, resolved while the forward pass still holds the frame's entries.
struct ExemptDraw {
    pipeline: wgpu::RenderPipeline,
    pipeline_name: &'static str,
    object_bg: wgpu::BindGroup,
    material_bg: wgpu::BindGroup,
    dyn_offset: Option<u32>,
    vb: wgpu::Buffer,
    ib: wgpu::Buffer,
    uv1: Option<wgpu::Buffer>,
    first_index: u32,
    index_count: u32,
    base_vertex: i32,
    mesh_key: u64,
    material_key: u64,
    object_key: u64,
    /// Group 3 of a filmed or weathered draw.
    layer_bg: Option<wgpu::BindGroup>,
}

/// Draws stored by the forward pass and replayed after the outdoor composite.
pub(super) struct CompositeRedraw {
    view_bg: wgpu::BindGroup,
    texture_table: Option<wgpu::BindGroup>,
    viewport: [f32; 4],
    unlit: Vec<ExemptDraw>,
    sky: Vec<ExemptDraw>,
}

/// What the forward pass reads while it builds the exempt redraw.
struct RedrawSources<'a> {
    scene: &'a FrameScene<'a>,
    draws: &'a [Draw],
    entries: &'a lifecycle::EntryLifecycle,
    meshes: &'a crate::key_hash::KeyMap<u64, MeshEntry>,
    materials: &'a crate::key_hash::KeyMap<u64, MaterialEntry>,
    objects: &'a crate::key_hash::KeyMap<ObjectUniformKey, ObjectEntry>,
    graph_sets: &'a GraphSets,
    pipes: &'a ForwardPipes<'a>,
    layers: SurfaceLayers<'a>,
    view_bg: &'a wgpu::BindGroup,
    texture_table: &'a Option<wgpu::BindGroup>,
    viewport: [f32; 4],
}

/// Mesh, object and material of one exempt draw. A missing entry is recorded and skipped.
struct ExemptEntry<'a> {
    mesh: &'a MeshEntry,
    object: &'a ObjectEntry,
    material: &'a MaterialEntry,
}

fn exempt_entry<'a>(src: &'a RedrawSources<'_>, draw: &Draw) -> Option<ExemptEntry<'a>> {
    let Some(mesh) = src.meshes.get(&draw.mesh) else {
        missing_draw_entry(&src.entries.skips, "mesh", draw.mesh);
        return None;
    };
    let Some(object) = src.objects.get(&draw.uniform_key()) else {
        missing_draw_entry(&src.entries.skips, "object", draw.object);
        return None;
    };
    let Some(material) = src.materials.get(&draw.material) else {
        missing_draw_entry(&src.entries.skips, "material", draw.material);
        return None;
    };
    Some(ExemptEntry {
        mesh,
        object,
        material,
    })
}

/// The thin-film pipeline and group 3, when this draw uses the film instead of the base pipeline.
fn filmed_binding(
    draw: &Draw,
    graph_present: bool,
    material: &MaterialEntry,
    film: &thin_film_gpu::FilmFrame,
) -> Option<(wgpu::RenderPipeline, wgpu::BindGroup)> {
    if draw.film && !graph_present {
        let pipe = film.pipeline(draw.cull_off, draw.alpha_mode)?;
        let binding = material.film.as_ref()?;
        Some((Clone::clone(pipe), Clone::clone(binding.bind_group())))
    } else {
        None
    }
}

/// The weathering pipeline and group 3, when this draw is weathered.
fn weathered_binding(
    draw: &Draw,
    graph_present: bool,
    material: &MaterialEntry,
    layers: SurfaceLayers<'_>,
) -> Option<(wgpu::RenderPipeline, wgpu::BindGroup)> {
    if graph_present {
        return None;
    }
    let (pipe, bg) = layers.weather_draw(draw, Some(material))?;
    Some((Clone::clone(pipe), Clone::clone(bg)))
}

fn exempt_draw(
    draw: &Draw,
    entry: &ExemptEntry<'_>,
    pipeline: wgpu::RenderPipeline,
    pipeline_name: &'static str,
    uv1: Option<wgpu::Buffer>,
    layer_bg: Option<wgpu::BindGroup>,
) -> ExemptDraw {
    ExemptDraw {
        pipeline,
        pipeline_name,
        object_bg: entry.object.bg.clone(),
        material_bg: entry.material.bg.clone(),
        dyn_offset: entry.material.dyn_offset,
        vb: entry.mesh.vb.clone(),
        ib: entry.mesh.ib.clone(),
        uv1,
        first_index: entry.mesh.first_index,
        index_count: entry.mesh.index_count,
        base_vertex: entry.mesh.base_vertex,
        mesh_key: draw.mesh,
        material_key: draw.material,
        object_key: draw.object,
        layer_bg,
    }
}

/// Second UV stream when the graph reads it.
///
/// `None` skips the draw: the graph reads UV1 and the mesh has no stream. `Some(None)` is a
/// graph that does not read UV1. `Some(Some)` is the stream to bind.
fn exempt_uv1(graph_uv1: bool, mesh: &MeshEntry) -> Option<Option<wgpu::Buffer>> {
    if !graph_uv1 {
        return Some(None);
    }
    Some(Some(Clone::clone(mesh.uv1.as_ref()?)))
}

fn prepare_composite_redraw(src: &RedrawSources<'_>, defer_sky: bool) -> Option<CompositeRedraw> {
    let sky_waiting = defer_sky
        && src
            .draws
            .iter()
            .any(|draw| deferred_sky_draw(src.scene, src.materials, draw));
    let unlit_waiting = src.draws.iter().any(exempt_unlit_fog);
    if !sky_waiting && !unlit_waiting {
        return None;
    }
    Some(CompositeRedraw {
        view_bg: Clone::clone(src.view_bg),
        texture_table: (*src.texture_table).clone(),
        viewport: src.viewport,
        unlit: if unlit_waiting {
            prepare_unlit(src)
        } else {
            Vec::new()
        },
        sky: if sky_waiting { prepare_sky(src) } else { Vec::new() },
    })
}

fn prepare_unlit(src: &RedrawSources<'_>) -> Vec<ExemptDraw> {
    let mut out = Vec::new();
    for draw in src.draws.iter().filter(|draw| exempt_unlit_fog(draw)) {
        let Some(entry) = exempt_entry(src, draw) else {
            continue;
        };
        let ds = draw.cull_off;
        let graph = draw.graph.and_then(|key| src.graph_sets.get(&(key, ds)));
        let filmed = filmed_binding(draw, graph.is_some(), entry.material, src.layers.film);
        let weathered = weathered_binding(draw, graph.is_some(), entry.material, src.layers);
        // Detail maps on the second UV set draw through their own variant once it is built.
        let detail_uv1 = src.layers.detail_uv1[usize::from(ds)]
            .as_ref()
            .and_then(|set| set.try_get())
            .filter(|_| {
                draw.detail_uv1 && filmed.is_none() && weathered.is_none() && entry.mesh.uv1.is_some()
            });
        // Replace, not alpha-blend: an HDR opaque fragment stores roughness in alpha.
        let base = match graph {
            Some(graph) => Clone::clone(graph.color.get()),
            None if ds => Clone::clone(src.pipes.color_pipe_ds),
            None => Clone::clone(src.pipes.color_pipe),
        };
        let (pipeline, layer_bg, name) = match (filmed, weathered, detail_uv1) {
            (Some((pipe, bg)), ..) => (pipe, Some(bg), "thin_film"),
            (None, Some((pipe, bg)), _) => (pipe, Some(bg), "weathering"),
            (None, None, Some(pipe)) => (Clone::clone(pipe), None, "detail_uv1"),
            (None, None, None) if graph.is_some() => (base, None, "material_graph"),
            (None, None, None) if ds => (base, None, "standard_double_sided"),
            (None, None, None) => (base, None, "standard"),
        };
        let reads_uv1 = detail_uv1.is_some() || graph.is_some_and(|graph| graph.uv1);
        let Some(uv1) = exempt_uv1(reads_uv1, entry.mesh) else {
            continue;
        };
        out.push(exempt_draw(draw, &entry, pipeline, name, uv1, layer_bg));
    }
    out
}

fn prepare_sky(src: &RedrawSources<'_>) -> Vec<ExemptDraw> {
    let mut out = Vec::new();
    let p = src.pipes;
    for draw in src
        .draws
        .iter()
        .filter(|draw| deferred_sky_draw(src.scene, src.materials, draw))
    {
        let Some(entry) = exempt_entry(src, draw) else {
            continue;
        };
        let ds = draw.cull_off;
        let graph = draw.graph.and_then(|key| src.graph_sets.get(&(key, ds)));
        let filmed = filmed_binding(draw, graph.is_some(), entry.material, src.layers.film);
        let weathered = weathered_binding(draw, graph.is_some(), entry.material, src.layers);
        let base = match (graph, draw.alpha_mode) {
            (Some(graph), ALPHA_PREMULTIPLIED) => Some(Clone::clone(graph.premul.get())),
            (Some(graph), ALPHA_ADDITIVE) => Some(Clone::clone(graph.add.get())),
            (Some(graph), _) => Some(Clone::clone(graph.blend.get())),
            (None, ALPHA_PREMULTIPLIED) if ds => p.premul_pipe_ds.try_get().cloned(),
            (None, ALPHA_PREMULTIPLIED) => p.premul_pipe.try_get().cloned(),
            (None, ALPHA_ADDITIVE) if ds => p.add_pipe_ds.try_get().cloned(),
            (None, ALPHA_ADDITIVE) => p.add_pipe.try_get().cloned(),
            (None, _) if ds => p.blend_pipe_ds.try_get().cloned(),
            (None, _) => p.blend_pipe.try_get().cloned(),
        };
        let (pipeline, layer_bg, name) = match (filmed, weathered) {
            (Some((pipe, bg)), _) => (pipe, Some(bg), "thin_film_blend"),
            (None, Some((pipe, bg))) => (pipe, Some(bg), "weathering_blend"),
            (None, None) => {
                let Some(pipeline) = base else {
                    continue;
                };
                (
                    pipeline,
                    None,
                    blend_pipeline_name(graph.is_some(), false, draw.alpha_mode),
                )
            }
        };
        let Some(uv1) = exempt_uv1(graph.is_some_and(|graph| graph.uv1), entry.mesh) else {
            continue;
        };
        out.push(exempt_draw(draw, &entry, pipeline, name, uv1, layer_bg));
    }
    out
}

/// Puts opaque UnlitFog cards and fog-off sky draws back onto `color` after the outdoor composite.
///
/// No-op when this frame stored nothing, or the stored plan is from another frame. The draw log
/// records the draws. The frame's published draw counts do not include them: those were copied
/// before the outdoor pass.
pub(super) fn replay_composite_redraw(
    renderer: &mut FrameRenderer,
    encoder: &mut wgpu::CommandEncoder,
    color: &wgpu::TextureView,
    depth: &wgpu::TextureView,
) {
    let Some((frame, plan)) = renderer.composite_redraw.take() else {
        return;
    };
    if frame != renderer.frame_index {
        return;
    }
    let _span = tracing::info_span!("composite_exempt").entered();
    let mut pass = encoder.segmented_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("composite exempt"),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view: color,
            depth_slice: None,
            resolve_target: None,
            ops: wgpu::Operations {
                load: wgpu::LoadOp::Load,
                store: wgpu::StoreOp::Store,
            },
        })],
        depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
            view: depth,
            depth_ops: Some(wgpu::Operations {
                load: wgpu::LoadOp::Load,
                store: wgpu::StoreOp::Store,
            }),
            stencil_ops: None,
        }),
        timestamp_writes: None,
        ..Default::default()
    });
    pass.set_bind_group(0, &plan.view_bg, &[]);
    let [x, y, w, h] = plan.viewport;
    if !plan.unlit.is_empty() {
        pass.set_viewport(x, y, w, h, 0.0, 1.0);
        let mut tally = crate::frame_stats::DrawTally::with_texture_table(plan.texture_table.as_ref())
            .recording_targets("forward", "opaque", "hdr_color", &["hdr_color", "depth"]);
        issue_exempt_draws(&mut pass, &mut tally, &plan.unlit);
        let _counts = tally.finish();
    }
    if !plan.sky.is_empty() {
        pass.set_viewport(x, y, w, h, 1.0, 1.0);
        let mut tally = crate::frame_stats::DrawTally::with_texture_table(plan.texture_table.as_ref())
            .recording_targets("forward", "translucent", "hdr_color", &["hdr_color", "depth"]);
        issue_exempt_draws(&mut pass, &mut tally, &plan.sky);
        let _counts = tally.finish();
        pass.set_viewport(x, y, w, h, 0.0, 1.0);
    }
}

fn issue_exempt_draws(
    pass: &mut wgpu::RenderPass<'_>,
    tally: &mut crate::frame_stats::DrawTally,
    draws: &[ExemptDraw],
) {
    let mut mesh_binds = crate::submission::PassBinds::new(false);
    for draw in draws {
        if let Some(uv1) = &draw.uv1 {
            mesh_binds.vertex(pass, 1, uv1);
        }
        tally.set_bind_group(pass, 1, &draw.object_bg, &[]);
        tally.set_bind_group(pass, 2, &draw.material_bg, draw.dyn_offset.as_slice());
        mesh_binds.mesh(pass, &draw.vb, &draw.ib);
        let (mesh_key, material_key, object_key) = (draw.mesh_key, draw.material_key, draw.object_key);
        tally.identify(|| crate::frame_stats::DrawIdentity {
            mesh: Some(mesh_key),
            material: Some(material_key),
            objects: vec![object_key],
            instances: None,
        });
        tally.set_pipeline_named(pass, &draw.pipeline, draw.pipeline_name);
        if let Some(layer) = &draw.layer_bg {
            tally.set_bind_group(pass, 3, layer, &[]);
        }
        tally.draw_indexed(
            pass,
            draw.first_index..draw.first_index + draw.index_count,
            draw.base_vertex,
            0..1,
        );
    }
}

/// The renderer fields the GPU-driven colour batches read and write.
pub(super) struct GpuColorFields<'a> {
    pub(super) culler: &'a mut crate::gpu_driven::GpuCuller,
    pub(super) belt: &'a mut crate::staging::StagingBelt,
    pub(super) scratch: &'a mut scratch::FrameScratch,
    pub(super) skin_buf: &'a Option<wgpu::Buffer>,
    pub(super) late_gpu_color_builds: &'a mut u64,
}

/// What the GPU-driven colour batches read from the frame.
pub(super) struct GpuColorInputs<'a> {
    /// The frame's draws.
    pub(super) draws: &'a [Draw],
    /// The view bind group layout.
    pub(super) view_bgl: &'a wgpu::BindGroupLayout,
    /// The material bind group layout.
    pub(super) mat_bgl: &'a wgpu::BindGroupLayout,
    /// The colour format of the pass.
    pub(super) color_format: wgpu::TextureFormat,
    /// The pipelines encode sRGB in the shader.
    pub(super) encode: bool,
    /// The sample count the frame picked before its targets.
    pub(super) samples_early: u32,
    /// The scene draws both faces.
    pub(super) double_sided: bool,
}

/// The GPU-driven colour pass of the frame when it draws instanced batches (`mdi`): uploads the
/// object table, builds the instanced object group and the colour pipeline variants the batches
/// bind (counted in `late_gpu_color_builds` when the forward-set overlap missed one).
pub(super) fn prepare_gpu_color(
    fields: GpuColorFields<'_>,
    d: &crate::TrackedDevice,
    encoder: &mut wgpu::CommandEncoder,
    inputs: &GpuColorInputs<'_>,
    mdi: bool,
) -> Result<Option<GpuColor>, RenderError> {
    let GpuColorFields {
        culler,
        belt,
        scratch,
        skin_buf,
        late_gpu_color_builds,
    } = fields;
    let GpuColorInputs {
        draws,
        view_bgl,
        mat_bgl,
        color_format,
        encode,
        samples_early,
        double_sided,
    } = *inputs;
    if !mdi {
        return Ok(None);
    }
    // The record id is the draw index, so a shared object key does not share a slot and no
    // lookup is needed. The bytes are scratch: a steady frame allocates nothing (ADR-385).
    let mut bytes = scratch.object_bytes.take();
    scratch::pack_gpu_objects(&mut bytes, draws.len(), culler.draws(), |index| {
        let draw = &draws[index];
        ObjectData {
            model: draw.model,
            skin: [
                draw.joint_base,
                draw.lod_dither.to_bits(),
                draw.over[0],
                draw.over[1],
            ],
        }
    });
    {
        let mut sink = crate::staging::LiveBelt {
            belt,
            device: d,
            encoder,
        };
        culler.write_objects(d, &mut sink, &bytes)?;
    }
    scratch.object_bytes.give(bytes);
    let skin = skin_buf.clone().expect("skin buffer");
    // Each (mesh, material) batch is one instanced indirect draw: the cull packs the
    // batch's visible object slots and counts them into the batch command, so a
    // thousand rocks of one mesh cost one draw, not a thousand (specs/13 § 5 step 4).
    let bg = culler.instanced_object_bind_group(d, &skin)?;
    // Opaque omits `discard` so the depth prepass can reject fragments.
    // Mask keeps it. Draws stay in batch order; only the pipeline changes.
    // `[cull mode][mask]`: `[culled, cull-none]` × `[opaque, mask]`. Double-sided batches
    // ([`crate::gpu_driven::GpuBatch::double_sided`]) sort after the culled ones.
    let any_ds = culler.batches().iter().any(|batch| batch.double_sided);
    // Every variant the frame may bind, compiled side by side
    // (`GpuCuller::color_pipelines`).
    let mut variants = vec![(double_sided, false), (double_sided, true)];
    if any_ds {
        variants.extend([(true, false), (true, true)]);
    }
    let built_before = culler.color_pipelines_built();
    let pipes = culler.color_pipelines(
        d,
        color_format,
        encode,
        samples_early,
        true,
        view_bgl,
        mat_bgl,
        &variants,
    )?;
    // Built here, not with the forward set: the overlap above missed a variant.
    *late_gpu_color_builds += culler.color_pipelines_built() - built_before;
    let culled = [pipes[0].clone(), pipes[1].clone()];
    let cull_none = if any_ds {
        [pipes[2].clone(), pipes[3].clone()]
    } else {
        culled.clone()
    };
    Ok(Some((
        [culled, cull_none],
        bg,
        culler.batch_commands().cloned(),
        culler.batches().to_vec(),
    )))
}

/// The frame's forward draw statistics (instanced or per-object opaque and graph draws,
/// double-sided per-object draws, skinned crowds and their batches) into `stats`.
pub(super) fn count_forward_draws(stats: &mut DrawStats, draws: &[Draw], gpu_color: &Option<GpuColor>) {
    // Same test as the colour loop: an instanced opaque draw (rigid, or skinned with a palette
    // sphere) skips the CPU loop. Only those two kinds get an indirect slot.
    let instanced_draw =
        |draw: &Draw| gpu_color.is_some() && draw.indirect.is_some() && draw.alpha_mode < ALPHA_BLEND;
    let graph_draws = draws.iter().filter(|draw| draw.visible && draw.graph.is_some());
    stats.graph_instanced = graph_draws.clone().filter(|draw| instanced_draw(draw)).count();
    stats.graph_per_object = graph_draws.filter(|draw| !instanced_draw(draw)).count();
    let forward_opaque = draws
        .iter()
        .filter(|draw| draw.visible && !draw.vis && draw.alpha_mode < ALPHA_BLEND);
    stats.instanced = forward_opaque.clone().filter(|draw| instanced_draw(draw)).count();
    stats.per_object = forward_opaque
        .clone()
        .filter(|draw| !instanced_draw(draw))
        .count();
    stats.double_sided_per_object = forward_opaque
        .clone()
        .filter(|draw| draw.cull_off && !instanced_draw(draw))
        .count();
    // Skinned crowds (ADR-1368): how many skinned draws the colour pass made, how many of
    // them went through the instanced batches, and how many draws they would take if every
    // `(cull mode, mesh, material, pipeline)` group were one.
    let skinned = forward_opaque.filter(|draw| !draw.rigid);
    let skinned_counts = skinned_instancing::SkinnedCounts::count(skinned.map(|draw| {
        skinned_instancing::SkinnedDraw {
            cull_off: draw.cull_off,
            mesh: draw.mesh,
            material: draw.material,
            graph: draw.graph,
            solo: (draw.mask
                || draw.film
                || draw.weathering
                || draw.subsurface
                || draw.silhouette_pom
                || draw.detail_uv1)
                .then_some(draw.object),
            instanced: instanced_draw(draw),
        }
    }));
    skinned_counts.apply(stats);
    stats.skinned_batches = gpu_color.as_ref().map_or(0, |(.., batches)| {
        batches
            .iter()
            .filter(|batch| batch.skinned && batch.count > 0)
            .count()
    });
    stats.static_batches = gpu_color.as_ref().map_or(0, |(.., batches)| {
        batches.iter().filter(|batch| batch.is_static).count()
    });
}

/// What the refraction copy and the glass groups are built from.
pub(super) struct RefractionInputs<'a> {
    /// The frame's scene (screen-space refraction switch).
    pub(super) scene: &'a FrameScene<'a>,
    /// The linear HDR colour texture, `None` on a display-referred frame.
    pub(super) hdr_texture: &'a Option<wgpu::Texture>,
    /// The single-sample scene depth.
    pub(super) depth_view: &'a wgpu::TextureView,
    /// The frame's draws.
    pub(super) draws: &'a [Draw],
    /// Indices of the blended draws, sorted.
    pub(super) blend_ix: &'a [usize],
    /// The refraction bind group layout.
    pub(super) refract_bgl: &'a wgpu::BindGroupLayout,
    /// The refraction sampler.
    pub(super) refract_sampler: &'a wgpu::Sampler,
    /// The culled glass pipelines and their instance layout, when a draw needs them.
    pub(super) glass_pipes: &'a Option<(glass_gpu::GlassSet, wgpu::BindGroupLayout)>,
    /// The cull-none glass pipelines and their instance layout, when a draw needs them.
    pub(super) glass_pipes_ds: &'a Option<(glass_gpu::GlassSet, wgpu::BindGroupLayout)>,
    /// Vertical field of view (radians).
    pub(super) fov_y: f32,
    /// Internal (pre-upscale) render height.
    pub(super) internal_h: u32,
    /// MSAA sample count.
    pub(super) samples: u32,
}

/// The refraction copy, glass front layer and per-instance glass groups the forward pass binds.
pub(super) struct RefractionPrep {
    /// The glass front layer (depth, transmittance), when the frame refracts.
    pub(super) front_views: Option<(wgpu::TextureView, wgpu::TextureView)>,
    /// The HDR source, its copy and the refraction group, when the frame refracts.
    pub(super) refract: Option<(wgpu::Texture, wgpu::Texture, wgpu::BindGroup)>,
    /// Each glass instance's group 3 this frame.
    pub(super) glass_bgs: Vec<wgpu::BindGroup>,
    /// Viewer-inside glass uses the cheap canopy shader.
    pub(super) canopy_cheap: bool,
}

impl FrameRenderer {
    /// The indirect command buffer the forward pass draws from with one indirect call per batch;
    /// `None` on every other indirect strategy.
    pub(super) fn single_indirect_args(
        &self,
        strategy: crate::gpu_driven::IndirectStrategy,
    ) -> Option<wgpu::Buffer> {
        if strategy == crate::gpu_driven::IndirectStrategy::SingleIndirect {
            self.culler.indirect().cloned()
        } else {
            None
        }
    }

    /// Prepares the screen-space refraction (copy target, front layer, group) and the glass
    /// instances' groups for the forward pass.
    pub(super) fn prepare_refraction(
        &mut self,
        d: &crate::TrackedDevice,
        q: &crate::device::TrackedQueue,
        inputs: &RefractionInputs<'_>,
    ) -> RefractionPrep {
        let RefractionInputs {
            scene,
            hdr_texture,
            depth_view,
            draws,
            blend_ix,
            refract_bgl,
            refract_sampler,
            glass_pipes,
            glass_pipes_ds,
            fov_y,
            internal_h,
            samples,
        } = *inputs;
        // Screen-space refraction: an HDR frame without MSAA with at least one refracting
        // glass draw. The forward pass then splits after the sky; the opaque frame is
        // copied and the blended draws run in a second pass that reads it (depth read-only).
        // The glass front layer runs with the refraction copy (its depth and transmittance).
        let mut front_views: Option<(wgpu::TextureView, wgpu::TextureView)> = None;
        let mut refract_view: Option<wgpu::TextureView> = None;
        let refract = match hdr_texture.as_ref() {
            Some(source)
                if scene.quality.screen_space_refraction
                    && samples == 1
                    && blend_ix
                        .iter()
                        .any(|&i| draws[i].refracts && draws[i].graph.is_none()) =>
            {
                let size = source.size();
                let crate::TransientTexture {
                    texture: copy,
                    view: copy_view,
                    ..
                } = self.refract_copy(d, size.width, size.height, source.format());
                let front = self.front_layer(d, size.width, size.height);
                let bg = d.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("lab refraction bg"),
                    layout: refract_bgl,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 7,
                            resource: wgpu::BindingResource::TextureView(&front.0),
                        },
                        wgpu::BindGroupEntry {
                            binding: 8,
                            resource: wgpu::BindingResource::TextureView(&front.1),
                        },
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: wgpu::BindingResource::TextureView(&copy_view),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: wgpu::BindingResource::TextureView(depth_view),
                        },
                        wgpu::BindGroupEntry {
                            binding: 2,
                            resource: wgpu::BindingResource::Sampler(refract_sampler),
                        },
                    ],
                });
                front_views = Some(front);
                refract_view = Some(copy_view);
                Some((source.clone(), copy, bg))
            }
            _ => None,
        };

        // Per-instance glass: this frame's group 3 for each instance (refraction copy + page).
        // Viewer-inside instances add their own light with the cheap canopy shader unless the
        // setting asks for the full one or the camera is clearly outside them
        // (`Draw::canopy_outside`, ADR-262).
        let canopy = self.canopy_glass();
        let canopy_cheap = canopy.shading == crate::glass::CanopyShading::Cheap;
        let glass_bgs = match glass_pipes.as_ref().or(glass_pipes_ds.as_ref()) {
            Some((_, glass_bgl)) => {
                let frame = glass_gpu::GlassFrame {
                    refract: refract_view.as_ref().map(|view| (view, depth_view)),
                    front: front_views.as_ref().map(|(depth, t)| (depth, t)),
                    pixel_angle: 2.0 * (fov_y * 0.5).tan() / internal_h.max(1) as f32,
                    nearest_layer_only: canopy_cheap && canopy.nearest_layer_only,
                };
                self.glass_gpu.prepare(d, q, glass_bgl, &self.glass, &frame)
            }
            None => Vec::new(),
        };
        RefractionPrep {
            front_views,
            refract,
            glass_bgs,
            canopy_cheap,
        }
    }
}

/// Capture and finalization inputs retained until the forward pass has finished recording.
pub(super) struct ForwardFinish<'a> {
    /// The opaque loop's captured encoder calls, when a draw replay was armed.
    pub(super) opaque_replay: Option<&'a crate::draw_replay::ReplayLog>,
    /// The HDR color attachment's backing texture, on an HDR frame.
    pub(super) hdr_texture: Option<&'a wgpu::Texture>,
    /// The host's output attachment.
    pub(super) target: FrameTarget<'a>,
    /// The format used by the opaque pipelines' color attachment.
    pub(super) color_format: wgpu::TextureFormat,
    /// The forward depth attachment.
    pub(super) depth_view: &'a wgpu::TextureView,
    /// Draw counts produced by the subsurface pass.
    pub(super) subsurface_counts: Option<crate::frame_stats::PassDrawCounts>,
    /// Transparency targets to release after their composite has been dispatched.
    pub(super) oit_pass: Option<oit_gpu::OitPass>,
    /// Effective sample count of the forward attachments.
    pub(super) samples: u32,
}

impl FrameRenderer {
    /// Records any opaque draw replay, then finishes transparency, counts and timestamps.
    pub(super) fn finish_forward(
        &mut self,
        d: &crate::TrackedDevice,
        rec: &mut steps::recording::PassRecording,
        cx: &steps::recording::FrameRecording,
        finish: ForwardFinish<'_>,
    ) {
        let ForwardFinish {
            opaque_replay,
            hdr_texture,
            target,
            color_format,
            depth_view,
            subsurface_counts,
            oit_pass,
            samples,
        } = finish;
        // Single-draw replay of the opaque loop, before later passes rewrite buffers
        // the replayed draws read (ADR-12474, ADR-14117).
        if let (Some(log), Some(copies)) = (opaque_replay, self.extension_passes.pass_copies.as_deref_mut()) {
            let color = if cx.modes.linear_hdr {
                hdr_texture
            } else {
                Some(target.view.texture())
            };
            if let Some(color) = color {
                let (resource, encoding) = if cx.modes.linear_hdr {
                    ("hdr_color", "linear_clamp")
                } else {
                    ("output", "display")
                };
                let frame_index = self.frame_index;
                crate::draw_replay::replay_color_draw(
                    copies,
                    d,
                    &mut rec.encoder,
                    crate::draw_replay::ColorReplay {
                        log,
                        color,
                        format: color_format,
                        depth: depth_view.texture(),
                        clear: cx.modes.clear.color,
                        pass: "forward",
                        frame: frame_index,
                        resource,
                        encoding,
                        scale: cx.modes.post_exposure / cx.modes.pre_exposure.max(f32::MIN_POSITIVE),
                    },
                );
            }
        }
        if let Some(counts) = subsurface_counts {
            rec.draw_counts.opaque = rec.draw_counts.opaque.plus(counts);
        }
        if self.dispatch_node(BuiltinNode::OitComposite, oit_pass.is_some())
            && let Some(pass) = oit_pass
        {
            self.oit.finish(pass);
        }
        // A texture view's draws are part of the host's frame, not the frame's own counts.
        if !cx.open.view_pass {
            self.draw_counts = rec.draw_counts;
        }
        rec.finish_forward_timestamps();
        // After the forward stamp, so the forward time is the colour pass alone (the terrain
        // virtual texture's feedback reduction lands in the next bucket).
        if samples == 1
            && !cx.open.view_pass
            && let Some(draw) = self.shared_draw.as_ref()
        {
            draw.encode_after_color(&mut rec.encoder);
        }
    }
}
