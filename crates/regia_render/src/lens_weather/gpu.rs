// SPDX-License-Identifier: MPL-2.0
//! The lens weather pass on the GPU: a [`FramePass`] at [`GraphSlot::BeforePost`] that reads the
//! view's [`LensWeather`] from [`FramePassContext::post`] (ADR-16458).
//!
//! Per view that asks for rain or grit: one copy of the colour target, then one full-size draw
//! (`shaders/lens_weather.wgsl`) that writes every pixel of the viewport from that copy. A view
//! that asks for neither returns before recording anything, and does not get the frame's
//! per-frame copy either ([`FramePass::writes_color`]), so its frame is byte-identical to one
//! without the pass.
//!
//! The droplets run on a frame-locked clock: frame `n` is `n / NOMINAL_HZ` seconds. The clock is
//! reduced on the CPU, in `f64`, to the lattice's slide (wrapped to `ROWS` cells, after which the
//! lattice's hash repeats) and the droplets' life phase (wrapped to `CYCLES` lifetimes), so the
//! shader's `f32` never loses precision on a long session and the wrap is invisible.

use crate::frame_work::counted::*;
use std::sync::atomic::{AtomicU64, Ordering};

use super::LensWeather;
use crate::bind_cache::{BindCache, PerSize};
use crate::device::TrackedDevice;
use crate::{FramePass, FramePassContext, FrameRenderer, GraphSlot, SlotColorSpace};

/// The pass's name in the frame graph (`render.graph`).
pub const LENS_WEATHER_PASS_NAME: &str = "lens_weather";

/// Droplet lattice cells per viewport height. The shader owns the value; the test checks the
/// mirror.
#[cfg(test)]
const DROP_CELLS: u32 = 7;
/// Grit lattice cells per viewport height. The shader owns the value; the test checks the mirror.
#[cfg(test)]
const GRIT_CELLS: u32 = 48;
/// Droplet rows before the lattice's hash repeats (mirrored in the shader).
const ROWS: u32 = 64;
/// Lifetimes before a droplet's hash repeats (mirrored in the shader).
const CYCLES: u32 = 64;
/// Frames per second of the frame-locked clock.
const NOMINAL_HZ: f64 = 60.0;
/// Lattice cells a droplet runs per second at a `wipe_dir` of length 1.
const SLIDE_CELLS_PER_S: f64 = 1.0;
/// Seconds a droplet lives, from forming to drying.
const LIFE_S: f64 = 2.5;
/// Uniform buffers kept for the views of one frame. A texture view does not advance the frame
/// clock, so a host that only draws texture views never starts a new frame: the slots wrap
/// instead of growing.
const MAX_VIEW_SLOTS: usize = 16;

/// Process-wide counters of every [`LensWeatherPass`] (the agent's `render.lens_weather`).
#[derive(Debug, Default)]
pub struct LensWeatherCounters {
    /// Views the pass drew rain or grit on.
    pub views_recorded: AtomicU64,
    /// Views it skipped because rain and grit were both 0 (or the slot carried no settings).
    pub views_idle: AtomicU64,
    /// Views it skipped because the colour target cannot be copied (the pass reads a copy).
    pub copy_skipped: AtomicU64,
    /// Views it skipped because the target is not the scene-referred HDR image in a supported
    /// format.
    pub target_skipped: AtomicU64,
}

/// The process-wide [`LensWeatherCounters`].
#[must_use]
pub fn lens_weather_counters() -> &'static LensWeatherCounters {
    static COUNTERS: LensWeatherCounters = LensWeatherCounters {
        views_recorded: AtomicU64::new(0),
        views_idle: AtomicU64::new(0),
        copy_skipped: AtomicU64::new(0),
        target_skipped: AtomicU64::new(0),
    };
    &COUNTERS
}

/// The uniform of `shaders/lens_weather.wgsl` (`WeatherParams`).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
struct WeatherParams {
    viewport: [f32; 4],
    weather: [f32; 4],
    axis: [f32; 4],
}

impl WeatherParams {
    /// The parameters of a view with `weather` (sanitized here) at frame `frame_index`.
    fn new(weather: &LensWeather, viewport: [f32; 4], frame_index: u64) -> Self {
        let weather = weather.sanitized();
        let (slide, life) = droplet_clock(&weather, frame_index);
        let (axis, moving) = match weather.wipe() {
            Some((dir, _)) => (dir, 1.0),
            // Beading droplets have no axis; any unit one keeps the lattice well formed.
            None => ([0.0, -1.0], 0.0),
        };
        Self {
            viewport,
            weather: [weather.rain, weather.grit, slide, life],
            axis: [axis[0], axis[1], moving, 0.0],
        }
    }
}

/// The droplet lattice's slide (cells, in `0..ROWS`) and the droplets' life phase (lifetimes, in
/// `0..CYCLES`) at frame `frame_index`. Both are 0 without rain, so a grit-only view's uniform
/// does not change from frame to frame.
fn droplet_clock(weather: &LensWeather, frame_index: u64) -> (f32, f32) {
    if weather.rain <= 0.0 {
        return (0.0, 0.0);
    }
    let seconds = frame_index as f64 / NOMINAL_HZ;
    let speed = weather.wipe().map_or(0.0, |(_, speed)| f64::from(speed));
    let slide = (seconds * speed * SLIDE_CELLS_PER_S).rem_euclid(f64::from(ROWS));
    let life = (seconds / LIFE_S).rem_euclid(f64::from(CYCLES));
    // `rem_euclid` can round up to the modulus itself; the shader's wrap treats it as 0.
    (slide as f32, life as f32)
}

/// Pipelines, layout and sampler (created on the first view that asks for weather).
struct Pipelines {
    bgl: wgpu::BindGroupLayout,
    /// `fs_main` per colour format.
    draw: Vec<(wgpu::TextureFormat, wgpu::RenderPipeline)>,
    layout: wgpu::PipelineLayout,
    module: wgpu::ShaderModule,
    sampler: wgpu::Sampler,
}

/// The copy of the colour target the pass reads.
struct SceneCopy {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
}

/// The lens weather pass. [`FrameRenderer::enable_lens_weather`] registers it; the runtime
/// renderer does at start.
#[derive(Default)]
pub struct LensWeatherPass {
    pipelines: Option<Pipelines>,
    /// One copy per colour target size and format in use.
    copies: PerSize<(wgpu::Extent3d, wgpu::TextureFormat), SceneCopy>,
    /// One uniform buffer per view recorded in a frame, with the parameters it holds: an
    /// unchanged view writes nothing.
    uniforms: Vec<(wgpu::Buffer, Option<WeatherParams>)>,
    frame: Option<u64>,
    views_this_frame: usize,
    bind_groups: BindCache<(usize, wgpu::TextureView)>,
}

impl LensWeatherPass {
    /// A pass with nothing created yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn ensure_pipelines(
        &mut self,
        device: &TrackedDevice,
        format: wgpu::TextureFormat,
    ) -> Result<(), String> {
        if self.pipelines.is_none() {
            let module = crate::lens::shader_module(
                device,
                "lens weather",
                include_str!("../../shaders/lens_weather.wgsl"),
                "lens_weather.wgsl",
                &[],
            )
            .map_err(|err| err.to_string())?;
            let bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("lens weather bgl"),
                entries: &[
                    crate::lens::color_entry(0),
                    crate::lens::sampler_entry(1),
                    crate::lens::uniform_entry(2),
                ],
            });
            let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("lens weather layout"),
                bind_group_layouts: &[Some(&bgl)],
                immediate_size: 0,
            });
            let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
                label: Some("lens weather sampler"),
                address_mode_u: wgpu::AddressMode::ClampToEdge,
                address_mode_v: wgpu::AddressMode::ClampToEdge,
                mag_filter: wgpu::FilterMode::Linear,
                min_filter: wgpu::FilterMode::Linear,
                ..Default::default()
            });
            self.pipelines = Some(Pipelines {
                bgl,
                draw: Vec::new(),
                layout,
                module,
                sampler,
            });
        }
        let Some(pipelines) = self.pipelines.as_mut() else {
            return Err("lens weather pipelines missing".into());
        };
        if !pipelines.draw.iter().any(|(f, _)| *f == format) {
            let made = crate::lens::fullscreen_pipeline_formats(
                device,
                "lens weather",
                &pipelines.layout,
                &pipelines.module,
                "fs_main",
                &[format],
            );
            pipelines.draw.push((format, made));
        }
        Ok(())
    }

    /// Starts a frame's per-view state when `frame_index` moved on: the uniform slots start over
    /// and copies no view asked for lately go. Runs on idle views too, so a pass whose weather
    /// cleared lets its copies go.
    fn begin_view(&mut self, frame_index: u64) {
        if self.frame == Some(frame_index) {
            return;
        }
        self.frame = Some(frame_index);
        self.views_this_frame = 0;
        if self.copies.evict(frame_index) {
            self.bind_groups.clear();
        }
    }

    /// The uniform slot of the view being recorded ([`MAX_VIEW_SLOTS`]).
    fn next_view_slot(&mut self) -> usize {
        let slot = self.views_this_frame % MAX_VIEW_SLOTS;
        self.views_this_frame = self.views_this_frame.wrapping_add(1);
        slot
    }

    /// A copy of the colour target (same size and format); `None` when the target cannot be
    /// copied.
    fn copy_color(&mut self, ctx: &mut FramePassContext<'_>) -> Option<wgpu::TextureView> {
        let source = ctx.color.texture();
        if !source.usage().contains(wgpu::TextureUsages::COPY_SRC)
            || source.sample_count() != 1
            || source.mip_level_count() != 1
            || source.depth_or_array_layers() != 1
        {
            return None;
        }
        let size = source.size();
        let format = source.format();
        let device = ctx.device;
        let copy = self
            .copies
            .get_or_insert_with((size, format), ctx.frame_index, || {
                let texture = device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("lens weather scene copy"),
                    size,
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                    view_formats: &[],
                });
                let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
                SceneCopy { texture, view }
            });
        ctx.encoder.copy_texture_to_texture(
            wgpu::TexelCopyTextureInfo {
                texture: source,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            copy.texture.as_image_copy(),
            wgpu::Extent3d {
                width: size.width,
                height: size.height,
                depth_or_array_layers: 1,
            },
        );
        Some(copy.view.clone())
    }

    /// The uniform buffer of this frame's `index`-th view, with `params` written into it unless
    /// it already holds them.
    fn uniform(&mut self, ctx: &FramePassContext<'_>, index: usize, params: &WeatherParams) -> wgpu::Buffer {
        while self.uniforms.len() <= index {
            self.uniforms.push((
                ctx.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("lens weather params"),
                    size: std::mem::size_of::<WeatherParams>() as u64,
                    usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                }),
                None,
            ));
        }
        let (buffer, held) = &mut self.uniforms[index];
        if held.as_ref() != Some(params) {
            ctx.write_buffer(buffer, 0, bytemuck::bytes_of(params));
            *held = Some(*params);
        }
        buffer.clone()
    }

    /// Records the weather of one view (already known to be active).
    fn record_view(&mut self, ctx: &mut FramePassContext<'_>, weather: &LensWeather) -> Result<(), String> {
        let _span = tracing::info_span!("lens_weather").entered();
        let _crumb = crate::breadcrumbs::frame_pass("lens_weather");
        let counters = lens_weather_counters();
        if ctx.color_space != SlotColorSpace::SceneLinearHdr
            || !matches!(
                ctx.color_format,
                wgpu::TextureFormat::Rgba16Float | wgpu::TextureFormat::Rg11b10Ufloat
            )
        {
            counters.target_skipped.fetch_add(1, Ordering::Relaxed);
            return Err(format!(
                "lens weather needs the scene-referred HDR target (got {:?}, {:?})",
                ctx.color_space, ctx.color_format
            ));
        }
        self.ensure_pipelines(ctx.device, ctx.color_format)?;
        let Some(copy) = self.copy_color(ctx) else {
            // Nothing to read the frame from: leave the view as it is.
            counters.copy_skipped.fetch_add(1, Ordering::Relaxed);
            return Ok(());
        };
        let slot = self.next_view_slot();
        let viewport = ctx.viewport;
        let params = WeatherParams::new(weather, viewport, ctx.frame_index);
        let uniform = self.uniform(ctx, slot, &params);
        let Some(pipelines) = self.pipelines.as_ref() else {
            return Err("lens weather pipelines missing".into());
        };
        let Some((_, pipeline)) = pipelines.draw.iter().find(|(f, _)| *f == ctx.color_format) else {
            return Err("lens weather pipeline missing".into());
        };
        let device = ctx.device;
        let group = self.bind_groups.get_or_insert_with((slot, copy.clone()), || {
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("lens weather bind group"),
                layout: &pipelines.bgl,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&copy),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(&pipelines.sampler),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: uniform.as_entire_binding(),
                    },
                ],
            })
        });
        let mut pass = ctx.encoder.counted_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("lens weather"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: ctx.color,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Load,
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        // Inside the viewport only: a split-screen neighbour keeps its own weather.
        let [x, y, w, h] = viewport;
        pass.set_viewport(x, y, w.max(1.0), h.max(1.0), 0.0, 1.0);
        let size = ctx.color.texture().size();
        let x0 = (x.max(0.0) as u32).min(size.width.saturating_sub(1));
        let y0 = (y.max(0.0) as u32).min(size.height.saturating_sub(1));
        let sw = (w.max(1.0) as u32).min(size.width - x0).max(1);
        let sh = (h.max(1.0) as u32).min(size.height - y0).max(1);
        pass.set_scissor_rect(x0, y0, sw, sh);
        pass.counted_set_pipeline(pipeline);
        pass.counted_set_bind_group(0, &group, &[]);
        pass.counted_draw(0..3, 0..1);
        drop(pass);
        counters.views_recorded.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

impl FramePass for LensWeatherPass {
    fn name(&self) -> &str {
        LENS_WEATHER_PASS_NAME
    }

    fn slot(&self) -> GraphSlot {
        GraphSlot::BeforePost
    }

    fn reads(&self) -> &[&'static str] {
        &["color"]
    }

    /// Only a view that asks for rain or grit writes (and gets the frame's per-frame copy).
    fn writes_color(&self, post: Option<&crate::PostSettings>) -> bool {
        post.and_then(|post| post.lens_weather)
            .is_some_and(|weather| weather.is_active())
    }

    fn writes(&self) -> &[&'static str] {
        &["color"]
    }

    /// The pipeline for the desktop HDR format (`Rgba16Float`), so the first rainy frame compiles
    /// nothing. Nothing on Android or iOS, where pipelines compile on first use to keep start-up
    /// short.
    fn prewarm(&mut self, device: &TrackedDevice) -> Result<usize, String> {
        if crate::MOBILE_OS {
            return Ok(0);
        }
        self.ensure_pipelines(device, wgpu::TextureFormat::Rgba16Float)?;
        Ok(1)
    }

    fn capture_snapshot(&self) -> Option<Box<dyn FramePass>> {
        Some(Box::new(LensWeatherPass::new()))
    }

    fn record(&mut self, ctx: &mut FramePassContext<'_>) -> Result<(), String> {
        self.begin_view(ctx.frame_index);
        let weather = ctx
            .post
            .and_then(|post| post.lens_weather)
            .map(|weather| weather.sanitized());
        match weather.filter(LensWeather::is_active) {
            Some(weather) => self.record_view(ctx, &weather),
            None => {
                lens_weather_counters().views_idle.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
        }
    }
}

impl FrameRenderer {
    /// Registers the lens weather pass ([`LensWeatherPass`], ADR-16458) when it is not registered
    /// yet. It records only on views whose post settings carry active
    /// [`crate::PostSettings::lens_weather`]. Returns `true` when it registered the pass now.
    pub fn enable_lens_weather(&mut self) -> bool {
        if self
            .registered_passes()
            .iter()
            .any(|name| name == LENS_WEATHER_PASS_NAME)
        {
            return false;
        }
        self.register_pass(Box::new(LensWeatherPass::new())).is_ok()
    }
}

/// Rust and WGSL struct rows of this module (`shader_contract`, ADR-3002).
pub(crate) fn contract_rows() -> Vec<crate::ContractRow> {
    vec![crate::contract_row!(
        "lens_weather.wgsl",
        "WeatherParams",
        WeatherParams {
            viewport,
            weather,
            axis
        }
    )]
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: &str = include_str!("../../shaders/lens_weather.wgsl");

    #[test]
    fn the_uniform_and_constants_match_the_shader() {
        assert_eq!(std::mem::size_of::<WeatherParams>(), 16 * 3);
        assert!(SOURCE.contains("viewport: vec4<f32>,"));
        assert!(SOURCE.contains("weather: vec4<f32>,"));
        assert!(SOURCE.contains("axis: vec4<f32>,"));
        assert!(SOURCE.contains(&format!("const DROP_CELLS: f32 = {DROP_CELLS}.0;")));
        assert!(SOURCE.contains(&format!("const GRIT_CELLS: f32 = {GRIT_CELLS}.0;")));
        assert!(SOURCE.contains(&format!("const ROWS: i32 = {ROWS};")));
        assert!(SOURCE.contains(&format!("const CYCLES: i32 = {CYCLES};")));
    }

    #[test]
    fn rain_on_still_glass_runs_down_at_the_nominal_speed() {
        let weather = LensWeather {
            rain: 0.6,
            grit: 0.0,
            wipe_dir: [0.0, -1.0],
        };
        let at = |frame| WeatherParams::new(&weather, [0.0, 0.0, 256.0, 144.0], frame);
        let start = at(0);
        assert_eq!(start.weather[..2], [0.6, 0.0]);
        assert_eq!(start.axis[..3], [0.0, -1.0, 1.0]);
        // One second of frames slides the lattice one cell and ages the droplets 1 / LIFE_S.
        let later = at(60);
        assert!((later.weather[2] - 1.0).abs() < 1.0e-6);
        assert!((later.weather[3] - (1.0 / LIFE_S) as f32).abs() < 1.0e-6);
    }

    #[test]
    fn the_clock_wraps_and_stays_in_range_on_a_long_session() {
        let weather = LensWeather {
            rain: 1.0,
            grit: 0.0,
            wipe_dir: [3.0, 0.0],
        };
        for frame in [0, 1, 59, 3_839, 3_840, 1 << 31, u64::MAX / 3, u64::MAX] {
            let (slide, life) = droplet_clock(&weather, frame);
            assert!(
                (0.0..=ROWS as f32).contains(&slide),
                "frame {frame}: slide {slide}"
            );
            assert!(
                (0.0..=CYCLES as f32).contains(&life),
                "frame {frame}: life {life}"
            );
        }
        // A full lattice period later the slide is where it was.
        let period = (f64::from(ROWS) / 3.0 * NOMINAL_HZ) as u64;
        let (a, _) = droplet_clock(&weather, 5);
        let (b, _) = droplet_clock(&weather, 5 + period);
        assert!((a - b).abs() < 1.0e-3, "{a} vs {b}");
    }

    #[test]
    fn grit_alone_and_beading_droplets_keep_a_steady_slide() {
        let grit = LensWeather {
            rain: 0.0,
            grit: 1.0,
            wipe_dir: [0.0, -1.0],
        };
        let a = WeatherParams::new(&grit, [0.0; 4], 10);
        let b = WeatherParams::new(&grit, [0.0; 4], 500);
        assert_eq!(a, b, "a grit-only view writes its uniform once");
        let beading = LensWeather {
            rain: 0.5,
            grit: 0.0,
            wipe_dir: [0.0, 0.0],
        };
        let p = WeatherParams::new(&beading, [0.0; 4], 500);
        assert_eq!(p.weather[2], 0.0);
        assert_eq!(p.axis[2], 0.0);
        assert!(p.weather[3] > 0.0, "beading droplets still form and dry");
    }

    #[test]
    fn view_slots_stay_bounded_when_the_frame_clock_stands_still() {
        let mut pass = LensWeatherPass::new();
        pass.begin_view(7);
        let most = (0..1000).map(|_| pass.next_view_slot()).max();
        assert_eq!(most, Some(MAX_VIEW_SLOTS - 1));
        pass.begin_view(8);
        assert_eq!(pass.next_view_slot(), 0, "a new frame starts over");
    }

    #[test]
    fn only_active_weather_writes_the_colour_target() {
        let pass = LensWeatherPass::new();
        let mut post = crate::PostSettings::default();
        assert!(!pass.writes_color(None));
        assert!(!pass.writes_color(Some(&post)));
        post.lens_weather = Some(LensWeather::OFF);
        assert!(!pass.writes_color(Some(&post)));
        post.lens_weather = Some(LensWeather {
            grit: 0.2,
            ..LensWeather::OFF
        });
        assert!(pass.writes_color(Some(&post)));
    }
}
