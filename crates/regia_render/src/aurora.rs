// SPDX-License-Identifier: MPL-2.0
//! Auroral curtain: a thin emission layer between two altitude shells (ADR-16556).
//!
//! The pass is off unless [`AuroraSettings::enabled`] is set, and a mobile tier skips it
//! unless [`AuroraSettings::allow_mobile`]. It draws after the atmosphere stamp and before
//! clouds, at a reduced resolution, and adds into the HDR target. Defaults leave every
//! existing frame untouched.

use regia_app::prelude::*;

use crate::compile_budget::CompileDevice as _;
use crate::frame_work::counted::*;

/// Bottom of the emitting shell, kilometres above the ground.
pub const SHELL_BOTTOM_KM: f32 = 100.0;
/// Top of the emitting shell, kilometres above the ground.
pub const SHELL_TOP_KM: f32 = 250.0;

/// 557.7 nm oxygen line: peaks low in the curtain.
pub(crate) const GREEN_LINE: LineShell = LineShell {
    wavelength_nm: 557.7,
    mu_km: 130.0,
    sigma_km: 22.0,
    amplitude: 1.0,
};
/// 630.0 nm oxygen line: dominates above about 200 km.
pub(crate) const RED_LINE: LineShell = LineShell {
    wavelength_nm: 630.0,
    mu_km: 230.0,
    sigma_km: 28.0,
    amplitude: 0.55,
};
/// 427.8 nm N₂⁺ line: a faint lower edge.
pub(crate) const BLUE_LINE: LineShell = LineShell {
    wavelength_nm: 427.8,
    mu_km: 108.0,
    sigma_km: 10.0,
    amplitude: 0.12,
};

const MU_FLOOR: f32 = 0.02;
const DESKTOP_STEPS: f32 = 6.0;
const CHEAP_STEPS: f32 = 3.0;
const DESKTOP_DIVISOR: f32 = 4.0;
const CHEAP_DIVISOR: f32 = 8.0;
/// 1 R = 10^6 / 4π photons cm⁻² s⁻¹ sr⁻¹ = 10^10 / 4π photons m⁻² s⁻¹ sr⁻¹.
const PHOTONS_PER_RAYLEIGH: f64 = 1.0e10 / (4.0 * std::f64::consts::PI);
/// hc in joule-nanometres.
const HC_J_NM: f64 = 1.986445501e-16;
/// Photopic conversion, lm/W, at 555 nm.
const K_CD: f64 = 683.002;

/// One auroral emission line: a Gaussian shell and its wavelength.
#[derive(Clone, Copy, Debug)]
pub(crate) struct LineShell {
    /// Wavelength in nanometres.
    pub wavelength_nm: f64,
    /// Altitude of the peak, kilometres.
    pub mu_km: f32,
    /// Vertical width, kilometres.
    pub sigma_km: f32,
    /// Relative column brightness of a solid curtain.
    pub amplitude: f32,
}

/// Host settings for the curtain. Absent or default draws nothing.
#[derive(Resource, Clone, Copy, Debug, PartialEq)]
pub struct AuroraSettings {
    /// Draw the curtain. Default false, so existing frames stay unchanged.
    pub enabled: bool,
    /// Column brightness of a solid curtain, kilorayleighs. The night preset uses 20; the
    /// physical range the pass is built for is about 1 to 100.
    pub intensity_kr: f32,
    /// Geographic latitude of the band, degrees. North is world +Z.
    pub band_latitude_deg: f32,
    /// Heading of the band's long axis, degrees clockwise from north.
    pub direction_deg: f32,
    /// Scroll speed of the folds, radians per second.
    pub speed: f32,
    /// Weights on the green, red and blue lines. `None` uses 1, 1, 1.
    pub color_mix: Option<[f32; 3]>,
    /// Draw on a mobile tier. Off by default; when set, the pass uses fewer steps and a
    /// coarser target.
    pub allow_mobile: bool,
    /// Phase time, seconds, used while [`Self::time_locked`] is set.
    pub time_s: f32,
    /// When set, [`Self::time_s`] is the phase. Otherwise the frame uses the app clock.
    pub time_locked: bool,
}

impl Default for AuroraSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            intensity_kr: 20.0,
            band_latitude_deg: 67.0,
            direction_deg: 0.0,
            speed: 0.02,
            color_mix: None,
            allow_mobile: false,
            time_s: 0.0,
            time_locked: false,
        }
    }
}

impl AuroraSettings {
    /// Night scene: the curtain on, at 20 kR, on a band near 67°N.
    ///
    /// This is the night entry beside the atmosphere presets. It is a resource, not an
    /// [`crate::AtmospherePreset`] variant, so existing matches and levels stay as they are.
    #[must_use]
    pub fn night() -> Self {
        Self {
            enabled: true,
            ..Self::default()
        }
    }
}

/// What one frame should draw. `OutdoorState::set_params` does not clear it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct AuroraFrame {
    /// Host settings, including the line mix.
    pub settings: AuroraSettings,
    /// Phase time, seconds.
    pub time_s: f32,
    /// Fewer steps and a coarser target.
    pub cheap: bool,
    /// Record the pass. False leaves the frame untouched.
    pub draw: bool,
}

impl Default for AuroraFrame {
    fn default() -> Self {
        Self {
            settings: AuroraSettings::default(),
            time_s: 0.0,
            cheap: false,
            draw: false,
        }
    }
}

/// Un-normalized line strengths at `altitude_km` (green, red, blue).
///
/// The green peak is the low shell and the red peak is the high shell. A test checks that
/// shape directly; the shader marches the same Gaussians divided by their vertical integral
/// so `intensity_kr` is a column brightness.
#[cfg(test)]
#[must_use]
pub(crate) fn emission_profile(altitude_km: f32) -> [f32; 3] {
    [
        shell_amp(altitude_km, GREEN_LINE),
        shell_amp(altitude_km, RED_LINE),
        shell_amp(altitude_km, BLUE_LINE),
    ]
}

/// Line density per kilometre, normalized so a vertical integral equals the line amplitude.
#[cfg(test)]
#[must_use]
pub(crate) fn normalized_emission(altitude_km: f32) -> [f32; 3] {
    [
        column_weight(GREEN_LINE) * shell_shape(altitude_km, GREEN_LINE),
        column_weight(RED_LINE) * shell_shape(altitude_km, RED_LINE),
        column_weight(BLUE_LINE) * shell_shape(altitude_km, BLUE_LINE),
    ]
}

/// Linear Rec.709 cd/m² of one kilorayleigh at `wavelength_nm`.
///
/// 1 kR is 1000 × 10^10 / 4π photons m⁻² s⁻¹ sr⁻¹. Photon energy is hc/λ. Luminance is
/// 683.002 × V(λ) × that irradiance, with V(λ) = ȳ(λ) / ȳ(555) from the film's CIE fit,
/// then the film's XYZ-to-Rec.709 matrix. At 557.7 nm, V is near 1, so 1 kR is about
/// 2×10⁻⁴ cd/m² and 100 kR is about 0.02 cd/m².
#[must_use]
pub(crate) fn line_rgb_per_kr(wavelength_nm: f64) -> [f32; 3] {
    let xyz_unit = crate::thin_film::cie_xyz(wavelength_nm);
    let y_555 = crate::thin_film::cie_xyz(555.0)[1];
    let y_bar = xyz_unit[1].max(1.0e-12);
    let energy = HC_J_NM / wavelength_nm;
    let le_per_kr = PHOTONS_PER_RAYLEIGH * 1000.0 * energy;
    let luminance = K_CD * (y_bar / y_555) * le_per_kr;
    let scale = luminance / y_bar;
    let rgb =
        crate::thin_film::xyz_to_rec709([xyz_unit[0] * scale, xyz_unit[1] * scale, xyz_unit[2] * scale]);
    [rgb[0] as f32, rgb[1] as f32, rgb[2] as f32]
}

#[cfg(test)]
fn shell_amp(altitude_km: f32, shell: LineShell) -> f32 {
    shell.amplitude * shell_shape(altitude_km, shell)
}

#[cfg(test)]
fn shell_shape(altitude_km: f32, shell: LineShell) -> f32 {
    let d = (altitude_km - shell.mu_km) / shell.sigma_km;
    (-0.5 * d * d).exp()
}

fn column_weight(shell: LineShell) -> f32 {
    let integral = shell.sigma_km * (2.0 * std::f32::consts::PI).sqrt();
    shell.amplitude / integral
}

/// Resolve `settings` for this frame.
#[must_use]
pub(crate) fn resolve_frame(settings: AuroraSettings, mobile: bool, elapsed_s: f32) -> AuroraFrame {
    let time_s = if settings.time_locked {
        settings.time_s
    } else {
        elapsed_s
    };
    let draw = settings.enabled && (!mobile || settings.allow_mobile);
    AuroraFrame {
        settings,
        time_s,
        cheap: mobile && draw,
        draw,
    }
}

/// Copy the curtain onto the renderer before the view is drawn.
pub fn push_aurora(
    mut renderer: ResMut<crate::runtime::RuntimeRenderer>,
    aurora: Option<Res<AuroraSettings>>,
    render_settings: Option<Res<crate::runtime::RenderSettings>>,
    time: Option<Res<regia_app::Time>>,
) {
    let settings = aurora.as_deref().copied().unwrap_or_default();
    let mobile = crate::MOBILE_OS
        || render_settings
            .as_ref()
            .and_then(|settings| settings.preset())
            .is_some_and(|preset| {
                matches!(
                    preset,
                    crate::RenderProfilePreset::MobileLow | crate::RenderProfilePreset::MobileHigh
                )
            });
    let elapsed = time
        .as_ref()
        .map(|clock| clock.elapsed_secs())
        .unwrap_or(settings.time_s);
    renderer.0.set_aurora(resolve_frame(settings, mobile, elapsed));
}

/// GPU state for the reduced-resolution march and the upsample into HDR.
pub(crate) struct AuroraPass {
    shader: wgpu::ShaderModule,
    layout: wgpu::BindGroupLayout,
    pipeline_layout: wgpu::PipelineLayout,
    sampler: wgpu::Sampler,
    uniform: wgpu::Buffer,
    format: Option<wgpu::TextureFormat>,
    march: Option<wgpu::RenderPipeline>,
    upsample: Option<wgpu::RenderPipeline>,
    dummy: Option<GpuTex>,
    low: Option<LowTex>,
}

struct GpuTex {
    _texture: wgpu::Texture,
    view: wgpu::TextureView,
}

struct LowTex {
    _texture: wgpu::Texture,
    view: wgpu::TextureView,
    width: u32,
    height: u32,
}

/// One draw of the curtain.
pub(crate) struct AuroraDraw<'a> {
    /// HDR colour the upsample adds into.
    pub hdr: &'a wgpu::TextureView,
    /// Scene depth. Clear is 1; anything closer keeps its colour.
    pub depth: &'a wgpu::TextureView,
    /// HDR width.
    pub width: u32,
    /// HDR height.
    pub height: u32,
    /// HDR format. The low-resolution target matches it.
    pub format: wgpu::TextureFormat,
    /// Unjittered inverse view-projection, column-major.
    pub inv_view_proj: [[f32; 4]; 4],
    /// Camera position, metres.
    pub eye: [f32; 3],
    /// HDR pre-exposure. Radiance is multiplied by this.
    pub pre_exposure: f32,
    /// Planet radii and Rayleigh coefficients.
    pub planet: crate::AtmosphereParameters,
    /// Column occlusion in 0..=1, used only when the cloud pass will not draw.
    pub cloud_cover: f32,
    /// Resolved frame.
    pub frame: AuroraFrame,
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct AuroraGpu {
    inv_view_proj: [[f32; 4]; 4],
    eye_time: [f32; 4],
    band: [f32; 4],
    march: [f32; 4],
    green: [f32; 4],
    red: [f32; 4],
    blue: [f32; 4],
    mix: [f32; 4],
    planet: [f32; 4],
    rayleigh: [f32; 4],
    shells: [f32; 4],
    /// Green and red peaks: mu and sigma, kilometres.
    peaks: [f32; 4],
    /// Blue peak mu and sigma, kilometres. The last two components are unused.
    blue_peak: [f32; 4],
}

const _: () = assert!(std::mem::size_of::<AuroraGpu>() == 256);

/// Shader contract row for `shaders/aurora.wgsl` (`crate::shader_contract`, ADR-3002).
pub(crate) fn contract_rows() -> Vec<crate::ContractRow> {
    vec![crate::contract_row!(
        "aurora.wgsl",
        "AuroraGpu",
        AuroraGpu {
            inv_view_proj,
            eye_time,
            band,
            march,
            green,
            red,
            blue,
            mix,
            planet,
            rayleigh,
            shells,
            peaks,
            blue_peak,
        }
    )]
}

impl AuroraPass {
    /// Compile the shader and the bind layout. Pipelines follow the first HDR format.
    pub(crate) fn new(device: &wgpu::Device) -> Self {
        let shader = device.compile_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("aurora.wgsl"),
            source: wgpu::ShaderSource::Wgsl(include_str!("../shaders/aurora.wgsl").into()),
        });
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("aurora"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Depth,
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("aurora"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("aurora upsample"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });
        let uniform = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("aurora uniform"),
            size: std::mem::size_of::<AuroraGpu>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Self {
            shader,
            layout,
            pipeline_layout,
            sampler,
            uniform,
            format: None,
            march: None,
            upsample: None,
            dummy: None,
            low: None,
        }
    }

    /// March the shell into a reduced target and add it to `args.hdr`.
    pub(crate) fn draw(
        &mut self,
        device: &wgpu::Device,
        queue: &crate::device::TrackedQueue,
        encoder: &mut wgpu::CommandEncoder,
        args: &AuroraDraw<'_>,
    ) {
        let _span = tracing::info_span!("aurora").entered();
        self.ensure_format(device, args.format);
        let divisor = if args.frame.cheap {
            CHEAP_DIVISOR
        } else {
            DESKTOP_DIVISOR
        };
        let steps = if args.frame.cheap {
            CHEAP_STEPS
        } else {
            DESKTOP_STEPS
        };
        let low_w = low_dim(args.width, divisor);
        let low_h = low_dim(args.height, divisor);
        self.ensure_low(device, args.format, low_w, low_h);
        let gpu = pack_uniform(args, steps, divisor);
        queue.write_buffer(&self.uniform, 0, bytemuck::bytes_of(&gpu));
        let dummy = self.dummy.as_ref().map(|tex| &tex.view);
        let low = self.low.as_ref();
        let (Some(dummy), Some(low)) = (dummy, low) else {
            return;
        };
        let march_bg = self.bind(device, args.depth, dummy);
        let march = self.march.as_ref();
        let upsample = self.upsample.as_ref();
        let (Some(march), Some(upsample)) = (march, upsample) else {
            return;
        };
        {
            let mut pass = encoder.counted_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("aurora march"),
                color_attachments: &[Some(color_attachment(&low.view, true))],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                ..Default::default()
            });
            pass.counted_set_pipeline(march);
            pass.counted_set_bind_group(0, &march_bg, &[]);
            pass.counted_draw(0..3, 0..1);
        }
        let up_bg = self.bind(device, args.depth, &low.view);
        let mut pass = encoder.counted_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("aurora upsample"),
            color_attachments: &[Some(color_attachment(args.hdr, false))],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            ..Default::default()
        });
        pass.counted_set_pipeline(upsample);
        pass.counted_set_bind_group(0, &up_bg, &[]);
        pass.counted_draw(0..3, 0..1);
    }

    fn ensure_format(&mut self, device: &wgpu::Device, format: wgpu::TextureFormat) {
        if self.format == Some(format) {
            return;
        }
        let additive = Some(wgpu::BlendState {
            color: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::One,
                dst_factor: wgpu::BlendFactor::One,
                operation: wgpu::BlendOperation::Add,
            },
            alpha: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::Zero,
                dst_factor: wgpu::BlendFactor::One,
                operation: wgpu::BlendOperation::Add,
            },
        });
        self.march = Some(self.pipeline(device, format, "fs_aurora", None, "aurora march"));
        self.upsample = Some(self.pipeline(device, format, "fs_upsample", additive, "aurora upsample"));
        self.dummy = Some(GpuTex::solid(device, format));
        self.low = None;
        self.format = Some(format);
    }

    fn ensure_low(&mut self, device: &wgpu::Device, format: wgpu::TextureFormat, width: u32, height: u32) {
        if self
            .low
            .as_ref()
            .is_some_and(|low| low.width == width && low.height == height)
        {
            return;
        }
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("aurora low"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        self.low = Some(LowTex {
            _texture: texture,
            view,
            width,
            height,
        });
    }

    fn pipeline(
        &self,
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
        entry: &str,
        blend: Option<wgpu::BlendState>,
        label: &str,
    ) -> wgpu::RenderPipeline {
        device.compile_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some(label),
            layout: Some(&self.pipeline_layout),
            vertex: wgpu::VertexState {
                module: &self.shader,
                entry_point: Some("vs_fullscreen"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &self.shader,
                entry_point: Some(entry),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            multiview_mask: None,
            cache: crate::pipeline_cache::cache_for(device).as_deref(),
        })
    }

    fn bind(
        &self,
        device: &wgpu::Device,
        depth: &wgpu::TextureView,
        color: &wgpu::TextureView,
    ) -> wgpu::BindGroup {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("aurora"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: self.uniform.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(depth),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(color),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
            ],
        })
    }
}

impl GpuTex {
    fn solid(device: &wgpu::Device, format: wgpu::TextureFormat) -> Self {
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("aurora dummy"),
            size: wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        Self {
            _texture: texture,
            view,
        }
    }
}

fn low_dim(full: u32, divisor: f32) -> u32 {
    let div = divisor.max(1.0) as u32;
    (full / div).max(1)
}

fn color_attachment(view: &wgpu::TextureView, clear: bool) -> wgpu::RenderPassColorAttachment<'_> {
    wgpu::RenderPassColorAttachment {
        view,
        depth_slice: None,
        resolve_target: None,
        ops: wgpu::Operations {
            load: if clear {
                wgpu::LoadOp::Clear(wgpu::Color::BLACK)
            } else {
                wgpu::LoadOp::Load
            },
            store: wgpu::StoreOp::Store,
        },
    }
}

fn pack_uniform(args: &AuroraDraw<'_>, steps: f32, divisor: f32) -> AuroraGpu {
    let settings = args.frame.settings;
    let mix = settings.color_mix.unwrap_or([1.0, 1.0, 1.0]);
    let green = line_rgb_per_kr(GREEN_LINE.wavelength_nm);
    let red = line_rgb_per_kr(RED_LINE.wavelength_nm);
    let blue = line_rgb_per_kr(BLUE_LINE.wavelength_nm);
    AuroraGpu {
        inv_view_proj: args.inv_view_proj,
        eye_time: [args.eye[0], args.eye[1], args.eye[2], args.frame.time_s],
        band: [
            1.0,
            settings.intensity_kr,
            settings.band_latitude_deg,
            settings.direction_deg.to_radians(),
        ],
        march: [settings.speed, steps, args.cloud_cover.clamp(0.0, 1.0), divisor],
        green: [green[0], green[1], green[2], column_weight(GREEN_LINE)],
        red: [red[0], red[1], red[2], column_weight(RED_LINE)],
        blue: [blue[0], blue[1], blue[2], column_weight(BLUE_LINE)],
        mix: [
            mix[0],
            mix[1],
            mix[2],
            if settings.color_mix.is_some() { 1.0 } else { 0.0 },
        ],
        planet: [
            args.planet.bottom_radius_km,
            args.planet.rayleigh_scale_height_km,
            SHELL_BOTTOM_KM,
            SHELL_TOP_KM,
        ],
        rayleigh: [
            args.planet.rayleigh_scattering[0],
            args.planet.rayleigh_scattering[1],
            args.planet.rayleigh_scattering[2],
            MU_FLOOR,
        ],
        shells: [args.pre_exposure, args.width as f32, args.height as f32, 0.0],
        peaks: [
            GREEN_LINE.mu_km,
            GREEN_LINE.sigma_km,
            RED_LINE.mu_km,
            RED_LINE.sigma_km,
        ],
        blue_peak: [BLUE_LINE.mu_km, BLUE_LINE.sigma_km, 0.0, 0.0],
    }
}

/// Record the curtain when `args.frame` asked for it.
pub(crate) fn draw_aurora(
    pass: &mut Option<AuroraPass>,
    device: &wgpu::Device,
    queue: &crate::device::TrackedQueue,
    encoder: &mut wgpu::CommandEncoder,
    args: &AuroraDraw<'_>,
) {
    if !args.frame.draw {
        return;
    }
    let pass = pass.get_or_insert_with(|| AuroraPass::new(device));
    pass.draw(device, queue, encoder, args);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn green_peaks_below_red_and_red_dominates_above_200_km() {
        let mut green_at = 0;
        let mut green_peak = -1.0;
        let mut red_at = 0;
        let mut red_peak = -1.0;
        for h in 90..=300 {
            let profile = emission_profile(h as f32);
            if profile[0] > green_peak {
                green_peak = profile[0];
                green_at = h;
            }
            if profile[1] > red_peak {
                red_peak = profile[1];
                red_at = h;
            }
        }
        assert!(
            green_at < red_at,
            "green peak {green_at} km, red peak {red_at} km"
        );
        assert!(green_at < 180, "green peak {green_at} km");
        assert!(red_at > 200, "red peak {red_at} km");
        for h in 200..=260 {
            let profile = emission_profile(h as f32);
            assert!(
                profile[1] > profile[0],
                "at {h} km red {} is not above green {}",
                profile[1],
                profile[0]
            );
        }
    }

    #[test]
    fn column_weights_integrate_to_the_line_amplitudes() {
        let mut sum = [0.0; 3];
        let dh = 0.5;
        for step in 0..800 {
            let profile = normalized_emission(step as f32 * dh);
            sum[0] += profile[0] * dh;
            sum[1] += profile[1] * dh;
            sum[2] += profile[2] * dh;
        }
        assert!(
            (sum[0] - GREEN_LINE.amplitude).abs() < 0.02,
            "green column {sum:?}"
        );
        assert!((sum[1] - RED_LINE.amplitude).abs() < 0.02, "red column {sum:?}");
        assert!((sum[2] - BLUE_LINE.amplitude).abs() < 0.02, "blue column {sum:?}");
    }

    #[test]
    fn one_kilorayleigh_is_a_dim_night_glow_and_noon_hides_it() {
        let green = line_rgb_per_kr(GREEN_LINE.wavelength_nm);
        let y = 0.2126 * green[0] + 0.7152 * green[1] + 0.0722 * green[2];
        assert!(green[1] > green[0] && green[1] > green[2], "green line {green:?}");
        assert!(
            (1.0e-4..4.0e-4).contains(&y),
            "1 kR at 557.7 nm is {y} cd/m² ({green:?})"
        );
        let red = line_rgb_per_kr(RED_LINE.wavelength_nm);
        assert!(red[0] > red[1], "red line {red:?}");
        let add = y * 100.0;
        let night_off = crate::display_radiance([0.002, 0.002, 0.002], -6.0);
        let night_on = crate::display_radiance([0.002 + add, 0.002 + add, 0.002], -6.0);
        let night_delta = (0..3)
            .map(|i| night_off[i].abs_diff(night_on[i]))
            .max()
            .unwrap_or(0);
        assert!(night_delta > 1, "night code delta {night_delta}");
        let noon_off = crate::display_radiance([8000.0, 8000.0, 8000.0], 14.0);
        let noon_on = crate::display_radiance([8000.0 + add, 8000.0 + add, 8000.0 + add], 14.0);
        let noon_delta = (0..3)
            .map(|i| noon_off[i].abs_diff(noon_on[i]))
            .max()
            .unwrap_or(0);
        assert!(noon_delta <= 1, "noon code delta {noon_delta} (add {add} cd/m²)");
    }

    #[test]
    fn mobile_stays_off_unless_asked_and_then_uses_the_cheap_path() {
        let night = AuroraSettings::night();
        assert!(!resolve_frame(night, true, 1.0).draw);
        let cheap = resolve_frame(
            AuroraSettings {
                allow_mobile: true,
                ..night
            },
            true,
            1.0,
        );
        assert!(cheap.draw && cheap.cheap);
        let desktop = resolve_frame(night, false, 4.0);
        assert!(desktop.draw && !desktop.cheap && desktop.time_s == 4.0);
        let locked = resolve_frame(
            AuroraSettings {
                time_locked: true,
                time_s: 30.0,
                ..night
            },
            false,
            4.0,
        );
        assert_eq!(locked.time_s, 30.0);
        assert!(!resolve_frame(AuroraSettings::default(), false, 0.0).draw);
    }

    #[test]
    fn set_outdoor_does_not_clear_the_curtain() {
        let mut renderer = crate::FrameRenderer::new();
        let frame = resolve_frame(AuroraSettings::night(), false, 12.0);
        renderer.set_aurora(frame);
        renderer.set_outdoor(crate::OutdoorParams::default());
        let kept = renderer.aurora_frame();
        assert!(kept.draw);
        assert_eq!(kept.time_s, 12.0);
    }

    #[test]
    fn aurora_shader_is_standalone_and_layout_clean() {
        let source = include_str!("../shaders/aurora.wgsl");
        let layout = crate::wgsl_function_layout_errors("aurora.wgsl", source).expect("spir-v layout");
        assert!(layout.is_empty(), "{layout:?}");
        let dx12 = crate::shader_hlsl::wgsl_dx12_problems(&[("aurora.wgsl", source)]);
        assert!(dx12.is_empty(), "{dx12:?}");
    }

    fn look_inv(width: u32, height: u32) -> [[f32; 4]; 4] {
        use regia_core::glam::Vec3;
        use regia_core::glam::camera::rh::proj::directx::perspective;
        use regia_core::glam::camera::rh::view::look_at_mat4;
        let eye = Vec3::new(0.0, 1.7, 0.0);
        let view = look_at_mat4(eye, eye + Vec3::new(0.0, 0.25, 1.0), Vec3::Y);
        let proj = perspective(60f32.to_radians(), width as f32 / height as f32, 0.1, 20_000.0);
        (proj * view).inverse().to_cols_array_2d()
    }

    fn mat_vec(m: [[f32; 4]; 4], p: [f32; 4]) -> [f32; 4] {
        [
            m[0][0] * p[0] + m[1][0] * p[1] + m[2][0] * p[2] + m[3][0] * p[3],
            m[0][1] * p[0] + m[1][1] * p[1] + m[2][1] * p[2] + m[3][1] * p[3],
            m[0][2] * p[0] + m[1][2] * p[1] + m[2][2] * p[2] + m[3][2] * p[3],
            m[0][3] * p[0] + m[1][3] * p[1] + m[2][3] * p[2] + m[3][3] * p[3],
        ]
    }

    fn view_y(inv: [[f32; 4]; 4], uv: [f32; 2]) -> f32 {
        let ndc_x = uv[0] * 2.0 - 1.0;
        let ndc_y = 1.0 - uv[1] * 2.0;
        let far = mat_vec(inv, [ndc_x, ndc_y, 1.0, 1.0]);
        let near = mat_vec(inv, [ndc_x, ndc_y, 0.0, 1.0]);
        let dx = far[0] / far[3] - near[0] / near[3];
        let dy = far[1] / far[3] - near[1] / near[3];
        let dz = far[2] / far[3] - near[2] / near[3];
        dy / (dx * dx + dy * dy + dz * dz).sqrt()
    }

    fn f32_to_f16(v: f32) -> u16 {
        let bits = v.to_bits();
        let sign = ((bits >> 16) & 0x8000) as u16;
        let exp = ((bits >> 23) & 0xff) as i32;
        let frac = bits & 0x7f_ffff;
        if exp == 0 {
            return sign;
        }
        if exp == 255 {
            return sign | 0x7c00 | u16::from(frac != 0);
        }
        let half_exp = exp - 127 + 15;
        if half_exp <= 0 {
            return sign;
        }
        if half_exp >= 31 {
            return sign | 0x7c00;
        }
        sign | ((half_exp as u16) << 10) | ((frac >> 13) as u16)
    }

    fn f16_to_f32(h: u16) -> f32 {
        let sign = u32::from((h >> 15) & 1);
        let exp = u32::from((h >> 10) & 0x1f);
        let frac = u32::from(h & 0x3ff);
        let bits = if exp == 0 {
            sign << 31
        } else if exp == 31 {
            (sign << 31) | (0xff << 23) | (frac << 13)
        } else {
            (sign << 31) | ((exp + 127 - 15) << 23) | (frac << 13)
        };
        f32::from_bits(bits)
    }

    struct Shot {
        fill: [f32; 3],
        settings: AuroraSettings,
        time_s: f32,
        cloud_cover: f32,
        draw: bool,
    }

    fn frame_extent(width: u32, height: u32) -> wgpu::Extent3d {
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        }
    }

    fn hdr_target(device: &wgpu::Device, width: u32, height: u32) -> wgpu::Texture {
        device.create_texture(&wgpu::TextureDescriptor {
            label: Some("aurora hdr"),
            size: frame_extent(width, height),
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba16Float,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::COPY_SRC
                | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        })
    }

    fn depth_target(device: &wgpu::Device, width: u32, height: u32) -> wgpu::Texture {
        device.create_texture(&wgpu::TextureDescriptor {
            label: Some("aurora depth"),
            size: frame_extent(width, height),
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Depth32Float,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        })
    }

    fn uniform_fill(width: u32, height: u32, rgb: [f32; 3]) -> Vec<u8> {
        let mut pixel = [0u8; 8];
        for (index, channel) in rgb.iter().enumerate() {
            let bytes = f32_to_f16(*channel).to_le_bytes();
            pixel[index * 2] = bytes[0];
            pixel[index * 2 + 1] = bytes[1];
        }
        let alpha = f32_to_f16(1.0).to_le_bytes();
        pixel[6] = alpha[0];
        pixel[7] = alpha[1];
        let pixels = (width * height) as usize;
        let mut bytes = Vec::with_capacity(pixels * 8);
        for _ in 0..pixels {
            bytes.extend_from_slice(&pixel);
        }
        bytes
    }

    fn upload_fill(
        queue: &crate::device::TrackedQueue,
        texture: &wgpu::Texture,
        width: u32,
        height: u32,
        bytes: &[u8],
    ) {
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            bytes,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(width * 8),
                rows_per_image: Some(height),
            },
            frame_extent(width, height),
        );
    }

    fn clear_far_depth(encoder: &mut wgpu::CommandEncoder, view: &wgpu::TextureView) {
        let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("aurora depth clear"),
            color_attachments: &[],
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view,
                depth_ops: Some(wgpu::Operations {
                    load: wgpu::LoadOp::Clear(1.0),
                    store: wgpu::StoreOp::Store,
                }),
                stencil_ops: None,
            }),
            timestamp_writes: None,
            ..Default::default()
        });
    }

    fn draw_shot(
        device: &wgpu::Device,
        queue: &crate::device::TrackedQueue,
        encoder: &mut wgpu::CommandEncoder,
        shot: &Shot,
        views: (&wgpu::TextureView, &wgpu::TextureView),
        size: (u32, u32),
    ) {
        if !shot.draw {
            return;
        }
        let mut pass = AuroraPass::new(device);
        let frame = resolve_frame(
            AuroraSettings {
                time_s: shot.time_s,
                time_locked: true,
                ..shot.settings
            },
            false,
            0.0,
        );
        pass.draw(
            device,
            queue,
            encoder,
            &AuroraDraw {
                hdr: views.0,
                depth: views.1,
                width: size.0,
                height: size.1,
                format: wgpu::TextureFormat::Rgba16Float,
                inv_view_proj: look_inv(size.0, size.1),
                eye: [0.0, 1.7, 0.0],
                pre_exposure: 1.0,
                planet: crate::AtmosphereParameters::earth(),
                cloud_cover: shot.cloud_cover,
                frame,
            },
        );
    }

    fn render_codes(width: u32, height: u32, shot: &Shot, exposure_ev: f32) -> Vec<[u8; 4]> {
        let fill = uniform_fill(width, height, shot.fill);
        render_filled(width, height, &fill, shot, exposure_ev)
    }

    fn render_filled(width: u32, height: u32, fill: &[u8], shot: &Shot, exposure_ev: f32) -> Vec<[u8; 4]> {
        let device = crate::RenderDevice::shared_headless().expect("headless device");
        let queue = crate::device::TrackedQueue::observe(&device.queue);
        let hdr = hdr_target(&device.device, width, height);
        let depth = depth_target(&device.device, width, height);
        upload_fill(&queue, &hdr, width, height, fill);
        let hdr_view = hdr.create_view(&wgpu::TextureViewDescriptor::default());
        let depth_view = depth.create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = device
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("aurora test"),
            });
        clear_far_depth(&mut encoder, &depth_view);
        draw_shot(
            &device.device,
            &queue,
            &mut encoder,
            shot,
            (&hdr_view, &depth_view),
            (width, height),
        );
        read_display(&device.device, &queue, encoder, &hdr, width, height, exposure_ev)
    }

    fn read_display(
        device: &wgpu::Device,
        queue: &crate::device::TrackedQueue,
        mut encoder: wgpu::CommandEncoder,
        hdr: &wgpu::Texture,
        width: u32,
        height: u32,
        exposure_ev: f32,
    ) -> Vec<[u8; 4]> {
        let row = (width * 8).div_ceil(256) * 256;
        let read = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("aurora read"),
            size: u64::from(row) * u64::from(height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: hdr,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &read,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(row),
                    rows_per_image: Some(height),
                },
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        queue.submit([encoder.finish()]);
        read.slice(..).map_async(wgpu::MapMode::Read, |result| {
            result.expect("map aurora readback");
        });
        device
            .poll(wgpu::PollType::wait_indefinitely())
            .expect("poll aurora readback");
        let mapped = read.slice(..).get_mapped_range().expect("mapped aurora readback");
        let mut codes = Vec::with_capacity((width * height) as usize);
        for y in 0..height {
            let row_at = y * row;
            for x in 0..width {
                let at = (row_at + x * 8) as usize;
                let mut rgb = [0.0; 3];
                for channel in 0..3 {
                    let h = u16::from_le_bytes([mapped[at + channel * 2], mapped[at + channel * 2 + 1]]);
                    rgb[channel] = f16_to_f32(h);
                }
                codes.push(crate::display_radiance(rgb, exposure_ev));
            }
        }
        drop(mapped);
        read.unmap();
        codes
    }

    fn code_delta(a: &[[u8; 4]], b: &[[u8; 4]], keep: impl Fn(u32, u32) -> bool, width: u32) -> u8 {
        let mut delta = 0u8;
        for (i, (left, right)) in a.iter().zip(b).enumerate() {
            let x = i as u32 % width;
            let y = i as u32 / width;
            if !keep(x, y) {
                continue;
            }
            for channel in 0..3 {
                delta = delta.max(left[channel].abs_diff(right[channel]));
            }
        }
        delta
    }

    #[test]
    fn night_frame_aurora_changes_the_sky_and_noon_does_not() {
        let width = 128;
        let height = 128;
        let inv = look_inv(width, height);
        let sky = |x, y| {
            view_y(
                inv,
                [(x as f32 + 0.5) / width as f32, (y as f32 + 0.5) / height as f32],
            ) > 0.05
        };
        let ground = |x, y| {
            let uv_y = (y as f32 + 0.5) / height as f32;
            uv_y > 0.90 && view_y(inv, [(x as f32 + 0.5) / width as f32, uv_y]) < 0.0
        };
        let off = Shot {
            fill: [0.002, 0.002, 0.003],
            settings: AuroraSettings::default(),
            time_s: 0.0,
            cloud_cover: 0.0,
            draw: false,
        };
        let on = Shot {
            fill: [0.002, 0.002, 0.003],
            settings: AuroraSettings {
                intensity_kr: 100.0,
                ..AuroraSettings::night()
            },
            time_s: 0.0,
            cloud_cover: 0.0,
            draw: true,
        };
        let off_codes = render_codes(width, height, &off, -6.0);
        let on_codes = render_codes(width, height, &on, -6.0);
        let sky_delta = code_delta(&off_codes, &on_codes, sky, width);
        let ground_delta = code_delta(&off_codes, &on_codes, ground, width);
        assert!(sky_delta > 1, "night sky code delta {sky_delta}");
        assert!(ground_delta <= 1, "ground code delta {ground_delta}");
        let covered = Shot {
            cloud_cover: 1.0,
            ..on
        };
        let covered_codes = render_codes(width, height, &covered, -6.0);
        let covered_delta = code_delta(&off_codes, &covered_codes, sky, width);
        assert!(covered_delta <= 1, "full cloud cover still shows {covered_delta}");
        let noon_off = Shot {
            fill: [8000.0, 8000.0, 8000.0],
            ..off
        };
        let noon_on = Shot {
            fill: [8000.0, 8000.0, 8000.0],
            ..on
        };
        let noon_off_codes = render_codes(width, height, &noon_off, 14.0);
        let noon_on_codes = render_codes(width, height, &noon_on, 14.0);
        let noon_delta = code_delta(&noon_off_codes, &noon_on_codes, |_, _| true, width);
        assert!(noon_delta <= 1, "noon code delta {noon_delta}");
    }

    fn view_dir(inv: [[f32; 4]; 4], uv: [f32; 2]) -> [f32; 3] {
        let ndc_x = uv[0] * 2.0 - 1.0;
        let ndc_y = 1.0 - uv[1] * 2.0;
        let far = mat_vec(inv, [ndc_x, ndc_y, 1.0, 1.0]);
        let near = mat_vec(inv, [ndc_x, ndc_y, 0.0, 1.0]);
        let dx = far[0] / far[3] - near[0] / near[3];
        let dy = far[1] / far[3] - near[1] / near[3];
        let dz = far[2] / far[3] - near[2] / near[3];
        let len = (dx * dx + dy * dy + dz * dz).sqrt();
        [dx / len, dy / len, dz / len]
    }

    fn night_luts() -> (crate::AtmosphereLuts, crate::AtmosphereParameters) {
        let time = crate::TimeOfDay {
            hour: 22.0,
            day_of_year: 350,
            latitude_deg: 65.0,
        };
        let sun = crate::sun_position(&time);
        let params = crate::AtmosphereParameters::earth();
        (crate::build_atmosphere_luts(sun.direction, 1.7), params)
    }

    fn sky_fill(
        width: u32,
        height: u32,
        luts: &crate::AtmosphereLuts,
        params: &crate::AtmosphereParameters,
    ) -> Vec<u8> {
        let inv = look_inv(width, height);
        let mut bytes = Vec::with_capacity((width * height * 8) as usize);
        for y in 0..height {
            for x in 0..width {
                let uv = [(x as f32 + 0.5) / width as f32, (y as f32 + 0.5) / height as f32];
                let rgb = crate::sample_sky(luts, view_dir(inv, uv), params);
                for channel in rgb {
                    bytes.extend_from_slice(&f32_to_f16(channel).to_le_bytes());
                }
                bytes.extend_from_slice(&f32_to_f16(1.0).to_le_bytes());
            }
        }
        bytes
    }

    fn plate_ev() -> f32 {
        std::env::var("REGIA_AURORA_EV")
            .ok()
            .and_then(|text| text.parse().ok())
            .unwrap_or(-6.0)
    }

    fn codes_to_rgba(codes: &[[u8; 4]]) -> Vec<u8> {
        let mut rgba = Vec::with_capacity(codes.len() * 4);
        for pixel in codes {
            rgba.extend_from_slice(pixel);
        }
        rgba
    }

    fn write_plate(dir: &std::path::Path, name: &str, width: u32, height: u32, rgba: &[u8]) {
        let tmp = dir.join(format!("{name}.tmp"));
        let file = std::fs::File::create(&tmp).expect("create plate");
        let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().expect("png header");
        writer.write_image_data(rgba).expect("png data");
        writer.finish().expect("png finish");
        std::fs::rename(&tmp, dir.join(name)).expect("rename plate");
    }

    fn night_shot(on: bool, time_s: f32) -> Shot {
        Shot {
            fill: [0.0, 0.0, 0.0],
            settings: if on {
                AuroraSettings::night()
            } else {
                AuroraSettings::default()
            },
            time_s,
            cloud_cover: 0.0,
            draw: on,
        }
    }

    /// Night sky with the curtain off and on, at two times 30 s apart.
    #[test]
    #[ignore = "1920x1080 night plates; set REGIA_AURORA_PLATES to the output directory"]
    fn night_plates_off_and_on_thirty_seconds_apart() {
        let dir = std::path::PathBuf::from(
            std::env::var("REGIA_AURORA_PLATES").expect("set REGIA_AURORA_PLATES to the output directory"),
        );
        std::fs::create_dir_all(&dir).expect("create plate directory");
        let width = 1920;
        let height = 1080;
        let (luts, params) = night_luts();
        let fill = sky_fill(width, height, &luts, &params);
        let ev = plate_ev();
        let shots = [
            ("night-off-t0.png", false, 0.0),
            ("night-on-t0.png", true, 0.0),
            ("night-off-t30.png", false, 30.0),
            ("night-on-t30.png", true, 30.0),
        ];
        let mut stored = Vec::new();
        for (name, on, time_s) in shots {
            let codes = render_filled(width, height, &fill, &night_shot(on, time_s), ev);
            write_plate(&dir, name, width, height, &codes_to_rgba(&codes));
            stored.push(codes);
        }
        let off_delta = code_delta(&stored[0], &stored[2], |_, _| true, width);
        assert!(off_delta <= 1, "off plates differ by {off_delta}");
        let on_delta = code_delta(&stored[1], &stored[3], |_, _| true, width);
        assert!(on_delta > 1, "on plates 30 s apart differ by {on_delta}");
        let glow = code_delta(&stored[0], &stored[1], |_, _| true, width);
        assert!(glow > 1, "night on vs off differ by {glow}");
        println!("aurora_plates={}", dir.display());
    }

    fn le_u64(bytes: &[u8]) -> u64 {
        let mut raw = [0u8; 8];
        raw.copy_from_slice(bytes);
        u64::from_le_bytes(raw)
    }

    fn stamp_ms(device: &crate::RenderDevice, pass: &mut AuroraPass, shot: &Shot) -> f64 {
        let queue = crate::device::TrackedQueue::observe(&device.queue);
        let width = 1920;
        let height = 1080;
        let hdr = hdr_target(&device.device, width, height);
        let depth = depth_target(&device.device, width, height);
        upload_fill(
            &queue,
            &hdr,
            width,
            height,
            &uniform_fill(width, height, shot.fill),
        );
        let hdr_view = hdr.create_view(&wgpu::TextureViewDescriptor::default());
        let depth_view = depth.create_view(&wgpu::TextureViewDescriptor::default());
        let set = device.device.create_query_set(&wgpu::QuerySetDescriptor {
            label: Some("aurora cost"),
            ty: wgpu::QueryType::Timestamp,
            count: 2,
        });
        let resolve = device.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("aurora cost resolve"),
            size: 16,
            usage: wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let staging = device.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("aurora cost staging"),
            size: 16,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut encoder = device
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("aurora cost"),
            });
        clear_far_depth(&mut encoder, &depth_view);
        encoder.write_timestamp(&set, 0);
        let frame = resolve_frame(
            AuroraSettings {
                time_s: shot.time_s,
                time_locked: true,
                ..shot.settings
            },
            false,
            0.0,
        );
        pass.draw(
            &device.device,
            &queue,
            &mut encoder,
            &AuroraDraw {
                hdr: &hdr_view,
                depth: &depth_view,
                width,
                height,
                format: wgpu::TextureFormat::Rgba16Float,
                inv_view_proj: look_inv(width, height),
                eye: [0.0, 1.7, 0.0],
                pre_exposure: 1.0,
                planet: crate::AtmosphereParameters::earth(),
                cloud_cover: shot.cloud_cover,
                frame,
            },
        );
        encoder.write_timestamp(&set, 1);
        encoder.resolve_query_set(&set, 0..2, &resolve, 0);
        encoder.copy_buffer_to_buffer(&resolve, 0, &staging, 0, 16);
        queue.submit([encoder.finish()]);
        staging.slice(..).map_async(wgpu::MapMode::Read, |result| {
            result.expect("map timestamps");
        });
        device
            .device
            .poll(wgpu::PollType::wait_indefinitely())
            .expect("poll timestamps");
        let mapped = staging
            .slice(..)
            .get_mapped_range()
            .expect("mapped aurora timestamps");
        let t0 = le_u64(&mapped[..8]);
        let t1 = le_u64(&mapped[8..16]);
        drop(mapped);
        staging.unmap();
        let period = f64::from(device.queue.get_timestamp_period());
        t1.saturating_sub(t0) as f64 * period / 1.0e6
    }

    /// Desktop march plus upsample at 1920×1080. GPU timestamps, not a wall clock.
    #[test]
    #[ignore = "RTX 5080 timing via rig-slot --card; asserts the pass is under 0.3 ms"]
    fn aurora_pass_stays_under_a_third_of_a_millisecond() {
        let device = crate::RenderDevice::shared_headless().expect("headless device");
        let needed = wgpu::Features::TIMESTAMP_QUERY | wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS;
        assert!(
            device.device.features().contains(needed),
            "TIMESTAMP_QUERY missing; cannot measure the aurora pass"
        );
        let shot = Shot {
            fill: [0.002, 0.002, 0.003],
            settings: AuroraSettings {
                intensity_kr: 20.0,
                ..AuroraSettings::night()
            },
            time_s: 0.0,
            cloud_cover: 0.0,
            draw: true,
        };
        let mut pass = AuroraPass::new(&device.device);
        let _warm_a = stamp_ms(&device, &mut pass, &shot);
        let _warm_b = stamp_ms(&device, &mut pass, &shot);
        let mut samples = Vec::new();
        for _ in 0..5 {
            samples.push(stamp_ms(&device, &mut pass, &shot));
        }
        samples.sort_by(|left, right| left.partial_cmp(right).unwrap_or(std::cmp::Ordering::Equal));
        let median = samples[samples.len() / 2];
        println!("aurora_ms={median:.4} samples={samples:?}");
        assert!(
            median < 0.3,
            "aurora pass median {median} ms (samples {samples:?})"
        );
    }
}
