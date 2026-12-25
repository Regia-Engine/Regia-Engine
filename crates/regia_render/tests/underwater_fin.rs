// SPDX-License-Identifier: MPL-2.0
//! End-to-end GPU tests, golden captures and 2560x1440 GPU timing for underwater optics (D2),
//! split-screen waterline meniscus and medium pass (D3), and wet camera lens film/drops/mist (D1)
//! (ADR-16507).
//!
//! Uses simple procedural stand-in geometry for a warm tropical cove (pale coral sand,
//! seagrass meadows, fringing reef corals and sea fans, coral rubble, dark volcanic headland, and
//! a sharp reef drop-off into deep blue water; no kelp).

use std::path::Path;
use std::sync::Mutex;

use regia_core::glam::Vec3;
use regia_render::{
    RenderDevice, TROPICAL_CORAL_SAND_BED, UnderwaterMediumGpu, UnderwaterMediumInputs,
    UnderwaterMediumSettings, WaterLensGpu, WaterLensInputs, WaterLensSettings, WaterOptics,
    WaterOpticsPreset, WaterlineMode, near_plane_height_above_water, under_haze, under_medium, under_sky_at,
    under_sun_at,
};

static SERIAL_GPU: Mutex<()> = Mutex::new(());

fn device() -> RenderDevice {
    match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    }
}

fn f32_to_f16(v: f32) -> u16 {
    let bits = v.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xff) as i32;
    let frac = bits & 0x7f_ffff;
    if exp == 255 {
        return sign | 0x7c00 | u16::from(frac != 0);
    }
    let new_exp = exp - 127 + 15;
    if new_exp >= 31 {
        return sign | 0x7c00;
    }
    if new_exp <= 0 {
        if new_exp < -10 {
            return sign;
        }
        let m = (frac | 0x80_0000) >> (1 - new_exp + 13);
        return sign | (m as u16);
    }
    sign | ((new_exp as u16) << 10) | ((frac >> 13) as u16)
}

fn f16_to_f32(bits: u16) -> f32 {
    let sign = if bits & 0x8000 != 0 { -1.0 } else { 1.0 };
    let exp = i32::from((bits >> 10) & 0x1f);
    let frac = f32::from(bits & 0x3ff);
    match exp {
        0 => sign * frac * 2f32.powi(-24),
        31 => {
            if frac == 0.0 {
                sign * f32::INFINITY
            } else {
                f32::NAN
            }
        }
        _ => sign * (1.0 + frac / 1024.0) * 2f32.powi(exp - 15),
    }
}

struct CameraSpec {
    eye: Vec3,
    target: Vec3,
    fov_y: f32,
    near: f32,
    far: f32,
}

impl CameraSpec {
    fn basis(&self) -> (Vec3, Vec3, Vec3) {
        let fwd = (self.target - self.eye).normalize();
        let right = fwd.cross(Vec3::Y).normalize();
        let up = right.cross(fwd);
        (right, up, fwd)
    }

    fn ray(&self, u: f32, v: f32, aspect: f32) -> Vec3 {
        let (right, up, fwd) = self.basis();
        let tan = (self.fov_y * 0.5).tan();
        let nx = u * 2.0 - 1.0;
        let ny = 1.0 - v * 2.0;
        (fwd + right * (nx * tan * aspect) + up * (ny * tan)).normalize()
    }
}

fn sun_dir() -> Vec3 {
    Vec3::new(0.32, 0.82, -0.48).normalize()
}

/// Stand-in tropical reef shelf height at world `(x, z)`: shallow pale coral-sand shelf
/// (`z > -18`) with fringing reef mounds, dropping steeply into a deep reef drop-off (`z < -18`).
fn seabed_height(x: f32, z: f32) -> f32 {
    let shelf = -2.2 - 0.14 * (-z).max(0.0);
    // Sharp fringing reef drop-off beyond z = -18 m.
    let drop_t = ((-18.0 - z) / 8.0).clamp(0.0, 1.0);
    let drop = drop_t * drop_t * (3.0 - 2.0 * drop_t) * 28.0;
    // Fringing reef coral heads and rubble along the shelf edge (x in -10..10, z in -16..-6).
    let reef_x = (x * 0.55).sin() * (z * 0.42).cos();
    let reef_mask = ((-z - 5.0) / 5.0).clamp(0.0, 1.0) * ((20.0 + z) / 4.0).clamp(0.0, 1.0);
    let coral_mound = reef_mask * (0.5 + 0.5 * reef_x).powi(2) * 1.15;
    shelf - drop + coral_mound
}

/// Stand-in material color at seabed `(x, y, z)`: pale coral sand, seagrass meadow patches,
/// fringing reef brain/elkhorn corals, sea fans and coral rubble (no kelp).
fn seabed_albedo(x: f32, y: f32, z: f32) -> [f32; 3] {
    let ripple = 0.5 + 0.5 * (x * 3.2 + z * 1.4).sin();
    let patch = ((x * 0.27).sin() * (z * 0.31 + 0.7).cos() + 1.0) * 0.5;
    // Seagrass meadows on shallow/mid sand (z in -10..-1, patch > 0.55).
    if z > -11.0 && z < -0.5 && patch > 0.56 {
        let blade = 0.5 + 0.5 * (x * 14.0 + z * 9.0).sin();
        return [0.10 + 0.05 * blade, 0.26 + 0.10 * blade, 0.09 + 0.03 * blade];
    }
    // Fringing reef corals & sea fans near the drop-off edge (z in -17..-9).
    if z > -18.5 && z < -8.5 && y > -3.5 {
        let coral_hash = ((x * 1.7 + z * 2.3).sin() * 437.5).fract().abs();
        if coral_hash > 0.72 {
            // Warm staghorn / brain coral head.
            return [0.68, 0.46, 0.26];
        }
        if coral_hash > 0.52 {
            // Purple-ochre sea fan.
            return [0.46, 0.24, 0.42];
        }
        // Coral rubble.
        return [0.58, 0.54, 0.47];
    }
    // Pale cream coral sand with subtle wave ripples.
    [0.74 + 0.05 * ripple, 0.70 + 0.05 * ripple, 0.59 + 0.04 * ripple]
}

/// Generates a deterministic HDR scene (`Rgba16Float`) + Regia standard-Z depth (`Depth32Float`)
/// for the stand-in cove scene. When `apply_above_water_optics` is true, rays entering the water
/// from above integrate the exact D2 tropical optics so the above-surface golden shows turquoise
/// shallows over sand and deep blue past the reef drop-off.
fn synthesize_cove_scene(
    cam: &CameraSpec,
    width: u32,
    height: u32,
    optics: WaterOptics,
    apply_above_water_optics: bool,
) -> (Vec<u16>, Vec<f32>) {
    let aspect = width as f32 / height as f32;
    let (_, _, fwd) = cam.basis();
    let sun = sun_dir();
    let sunlight = [3.2_f32, 3.05, 2.8];
    let skylight = [0.55_f32, 0.78, 1.15];
    let med = under_medium(
        optics.absorption,
        optics.scattering,
        TROPICAL_CORAL_SAND_BED,
        sun.to_array(),
        sunlight,
        skylight,
    );

    let mut rgba = vec![0u16; (width * height * 4) as usize];
    let mut depth = vec![1.0f32; (width * height) as usize];

    for py in 0..height {
        let v = (py as f32 + 0.5) / height as f32;
        for px in 0..width {
            let u = (px as f32 + 0.5) / width as f32;
            let dir = cam.ray(u, v, aspect);
            let idx = (py * width + px) as usize;

            // Default sky gradient + crisp sun disc + distant dark volcanic headland silhouette.
            let sky_t = dir.y.clamp(0.0, 1.0).powf(0.55);
            let mut rgb = [
                0.52 * (1.0 - sky_t) + 0.16 * sky_t,
                0.76 * (1.0 - sky_t) + 0.44 * sky_t,
                0.98 * (1.0 - sky_t) + 0.96 * sky_t,
            ];
            let sun_dot = dir.dot(sun).max(0.0);
            if sun_dot > 0.9985 {
                let disc = ((sun_dot - 0.9985) / 0.0015).clamp(0.0, 1.0);
                rgb[0] += 8.0 * disc;
                rgb[1] += 7.5 * disc;
                rgb[2] += 6.5 * disc;
            }
            // Dark grey volcanic headland on the left horizon (above water).
            let headland_top = 0.14 * ((-dir.x - 0.15) * 2.4).clamp(0.0, 1.0).powf(0.8);
            if dir.y > 0.0 && dir.y < headland_top && dir.z < 0.0 {
                let shade = 0.09 + 0.06 * (dir.x * 11.0 + dir.y * 23.0).sin().abs();
                rgb = [shade * 0.95, shade * 0.92, shade * 0.88];
                depth[idx] = {
                    let z_view = 120.0 * dir.dot(fwd).max(0.1);
                    (cam.far * (z_view - cam.near) / (z_view * (cam.far - cam.near))).clamp(0.0, 1.0)
                };
            }

            // Ray-march stand-in seabed (and reef drop-off) for downward or submerged rays.
            let mut hit_t: Option<f32> = None;
            let mut prev_t = 0.25_f32;
            let mut prev_diff = cam.eye.y + dir.y * prev_t
                - seabed_height(cam.eye.x + dir.x * prev_t, cam.eye.z + dir.z * prev_t);
            if prev_diff <= 0.0 {
                hit_t = Some(prev_t);
            } else {
                for step in 1..=96 {
                    let t = 0.25 + (step as f32 / 96.0).powi(2) * 140.0;
                    let p = cam.eye + dir * t;
                    if p.y > 1.5 && dir.y > 0.0 {
                        break;
                    }
                    let diff = p.y - seabed_height(p.x, p.z);
                    if diff <= 0.0 {
                        let frac = prev_diff / (prev_diff - diff).max(1e-5);
                        hit_t = Some(prev_t + (t - prev_t) * frac);
                        break;
                    }
                    prev_t = t;
                    prev_diff = diff;
                }
            }

            if let Some(t) = hit_t {
                let p = cam.eye + dir * t;
                let eps = 0.15;
                let hx = seabed_height(p.x + eps, p.z) - seabed_height(p.x - eps, p.z);
                let hz = seabed_height(p.x, p.z + eps) - seabed_height(p.x, p.z - eps);
                let n = Vec3::new(-hx, 2.0 * eps, -hz).normalize();
                let albedo = seabed_albedo(p.x, p.y, p.z);
                let bed_depth = (-p.y).max(0.0);
                // Caustic shimmer on shallow sand/coral.
                let caustic = 1.0
                    + 0.35
                        * ((p.x * 2.9 + p.z * 1.7).sin() * (p.x * 1.3 - p.z * 3.1).cos())
                        * (-0.18 * bed_depth).exp();
                let sun_at = under_sun_at(&med, bed_depth);
                let sky_at = under_sky_at(&med, bed_depth);
                let ndl = n.dot(Vec3::from_array(med.sun)).max(0.0);
                let mut bed_rgb = [0.0f32; 3];
                for c in 0..3 {
                    let irr = sun_at[c] * ndl * caustic + sky_at[c] * (0.5 + 0.5 * n.y);
                    bed_rgb[c] = albedo[c] * irr / std::f32::consts::PI;
                }

                if apply_above_water_optics && cam.eye.y > 0.0 && dir.y < -1e-4 {
                    let t_surf = -cam.eye.y / dir.y;
                    if t > t_surf {
                        let water_reach = (t - t_surf).max(0.0);
                        let h = under_haze(&med, dir.to_array(), 0.0, water_reach);
                        let fres = regia_render::under_fresnel_down(-dir.y);
                        let refl = [0.22, 0.45, 0.72];
                        for c in 0..3 {
                            let under = bed_rgb[c] * h.keep[c] + h.light[c];
                            bed_rgb[c] = refl[c] * fres + under * (1.0 - fres);
                        }
                    }
                }

                rgb = bed_rgb;
                let z_view = (t * dir.dot(fwd)).max(cam.near);
                depth[idx] =
                    (cam.far * (z_view - cam.near) / (z_view * (cam.far - cam.near))).clamp(0.0, 1.0);
            } else if apply_above_water_optics && cam.eye.y > 0.0 && dir.y < -1e-4 {
                // Deep ocean horizon past the reef drop-off: infinite water column.
                let h = under_haze(&med, dir.to_array(), 0.0, 400.0);
                let fres = regia_render::under_fresnel_down(-dir.y);
                let refl = [0.22, 0.45, 0.72];
                for c in 0..3 {
                    rgb[c] = refl[c] * fres + h.light[c] * (1.0 - fres);
                }
            }

            let base = idx * 4;
            rgba[base] = f32_to_f16(rgb[0]);
            rgba[base + 1] = f32_to_f16(rgb[1]);
            rgba[base + 2] = f32_to_f16(rgb[2]);
            rgba[base + 3] = f32_to_f16(1.0);
        }
    }

    (rgba, depth)
}

fn upload_scene(
    device: &RenderDevice,
    width: u32,
    height: u32,
    rgba: &[u16],
    depth: &[f32],
) -> (wgpu::Texture, wgpu::TextureView, wgpu::Texture, wgpu::TextureView) {
    let color_tex = device.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("cove_scene_color"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba16Float,
        usage: wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_DST
            | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    device.queue.write_texture(
        color_tex.as_image_copy(),
        bytemuck::cast_slice(rgba),
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(width * 8),
            rows_per_image: Some(height),
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
    let color_view = color_tex.create_view(&wgpu::TextureViewDescriptor::default());

    let depth_src = device.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("cove_scene_depth_r32"),
        size: wgpu::Extent3d {
            width,
            height,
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
        depth_src.as_image_copy(),
        bytemuck::cast_slice(depth),
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(width * 4),
            rows_per_image: Some(height),
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
    let depth_src_view = depth_src.create_view(&wgpu::TextureViewDescriptor::default());

    let depth_tex = device.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("cove_scene_depth"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Depth32Float,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    });
    let depth_view = depth_tex.create_view(&wgpu::TextureViewDescriptor::default());

    // Populate Depth32Float via a fullscreen depth-only pass (wgpu forbids write_texture to Depth32Float).
    let blit_shader = device.device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("depth_upload_blit"),
        source: wgpu::ShaderSource::Wgsl(
            r#"
@group(0) @binding(0) var src: texture_2d<f32>;

@vertex
fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    let p = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    return vec4<f32>(p * 2.0 - vec2<f32>(1.0), 0.0, 1.0);
}

@fragment
fn fs(@builtin(position) pos: vec4<f32>) -> @builtin(frag_depth) f32 {
    return textureLoad(src, vec2<i32>(pos.xy), 0).r;
}
"#
            .into(),
        ),
    });
    let blit_bgl = device
        .device
        .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("depth_upload_bgl"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: false },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            }],
        });
    let blit_bg = device.device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("depth_upload_bg"),
        layout: &blit_bgl,
        entries: &[wgpu::BindGroupEntry {
            binding: 0,
            resource: wgpu::BindingResource::TextureView(&depth_src_view),
        }],
    });
    let blit_pl = device
        .device
        .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("depth_upload_pl"),
            bind_group_layouts: &[Some(&blit_bgl)],
            immediate_size: 0,
        });
    let blit_pipe = device
        .device
        .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("depth_upload_pipe"),
            layout: Some(&blit_pl),
            vertex: wgpu::VertexState {
                module: &blit_shader,
                entry_point: Some("vs"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &blit_shader,
                entry_point: Some("fs"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &[],
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: Some(wgpu::DepthStencilState {
                format: wgpu::TextureFormat::Depth32Float,
                depth_write_enabled: Some(true),
                depth_compare: Some(wgpu::CompareFunction::Always),
                stencil: wgpu::StencilState::default(),
                bias: wgpu::DepthBiasState::default(),
            }),
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });
    let mut enc = device
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    {
        let mut rp = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("depth_upload_pass"),
            color_attachments: &[],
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
        rp.set_pipeline(&blit_pipe);
        rp.set_bind_group(0, &blit_bg, &[]);
        rp.draw(0..3, 0..1);
    }
    device.queue.submit([enc.finish()]);
    (color_tex, color_view, depth_tex, depth_view)
}

fn read_rgba16f(device: &RenderDevice, texture: &wgpu::Texture, width: u32, height: u32) -> Vec<[f32; 3]> {
    let row = (width * 8).div_ceil(256) * 256;
    let buffer = device.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("underwater_fin_readback"),
        size: u64::from(row * height),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = device
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    encoder.copy_texture_to_buffer(
        texture.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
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
    device.queue.submit([encoder.finish()]);
    let (tx, rx) = std::sync::mpsc::channel();
    buffer.slice(..).map_async(wgpu::MapMode::Read, move |r| {
        let _ = tx.send(r);
    });
    let _ = device.device.poll(wgpu::PollType::wait_indefinitely());
    match rx.recv() {
        Ok(Ok(())) => {}
        other => panic!("readback failed: {other:?}"),
    }
    let data = buffer.slice(..).get_mapped_range().expect("mapped range");
    let mut out = Vec::with_capacity((width * height) as usize);
    for y in 0..height {
        for x in 0..width {
            let at = (y * row + x * 8) as usize;
            let c = |i: usize| f16_to_f32(u16::from_le_bytes([data[at + 2 * i], data[at + 2 * i + 1]]));
            out.push([c(0), c(1), c(2)]);
        }
    }
    out
}

fn tonemap_srgb(rgb: [f32; 3]) -> [u8; 3] {
    let mut out = [0u8; 3];
    for i in 0..3 {
        // Simple ACES-like filmic curve for golden inspection PNGs.
        let x = (rgb[i].max(0.0) * 1.15).max(0.0);
        let mapped = (x * (2.51 * x + 0.03)) / (x * (2.43 * x + 0.59) + 0.14);
        let s = mapped.clamp(0.0, 1.0).powf(1.0 / 2.2);
        out[i] = (s * 255.0).round() as u8;
    }
    out
}

fn save_png(path: &Path, width: u32, height: u32, pixels: &[[f32; 3]]) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let file = std::fs::File::create(path).expect("create png");
    let mut encoder = png::Encoder::new(file, width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().expect("png header");
    let mut bytes = Vec::with_capacity((width * height * 3) as usize);
    for px in pixels {
        bytes.extend_from_slice(&tonemap_srgb(*px));
    }
    writer.write_image_data(&bytes).expect("png data");
}

fn mean_rgb(pixels: &[[f32; 3]], width: u32, y0: u32, y1: u32) -> [f32; 3] {
    let mut sum = [0.0f64; 3];
    let mut count = 0u64;
    for y in y0..y1 {
        for x in 0..width {
            let p = pixels[(y * width + x) as usize];
            for c in 0..3 {
                sum[c] += f64::from(p[c]);
            }
            count += 1;
        }
    }
    let denom = count.max(1) as f64;
    [
        (sum[0] / denom) as f32,
        (sum[1] / denom) as f32,
        (sum[2] / denom) as f32,
    ]
}

fn medium_inputs(
    cam: &CameraSpec,
    width: u32,
    height: u32,
    optics: WaterOptics,
    time: f32,
) -> UnderwaterMediumInputs {
    let (right, up, fwd) = cam.basis();
    UnderwaterMediumInputs {
        eye: cam.eye.to_array(),
        near: cam.near,
        far: cam.far,
        right: right.to_array(),
        up: up.to_array(),
        forward: fwd.to_array(),
        fov_y: cam.fov_y,
        aspect: width as f32 / height as f32,
        sun_dir: sun_dir().to_array(),
        sunlight: [3.2, 3.05, 2.8],
        skylight: [0.55, 0.78, 1.15],
        surface_height: 0.0,
        surface_slope: [0.0, 0.0],
        water_depth_m: 12.0,
        optics,
        time,
    }
}

#[test]
fn golden_views_above_split_below_and_crossing_lens() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dev = device();
    let dump_dir = std::env::var("REGIA_UNDERWATER_DUMP_DIR").ok();
    let (width, height) = if dump_dir.is_some() { (640, 360) } else { (160, 90) };
    let optics = WaterOpticsPreset::Tropical.optics();
    let med_settings = UnderwaterMediumSettings {
        enabled: true,
        line_width_px: 12.0,
        bed_reflectance: TROPICAL_CORAL_SAND_BED,
        wave_amplitude: 0.012,
        wave_frequency: 3.5,
        custom_optics: None,
    };
    let lens_settings = WaterLensSettings::default();

    let mut medium = UnderwaterMediumGpu::new(&dev.device, &dev.queue);
    let mut lens = WaterLensGpu::new(&dev.device, &dev.queue);

    // -----------------------------------------------------------------------
    // 1. ABOVE SURFACE: warm tropical turquoise over shallow sand, deep blue past reef drop-off.
    //    Medium and lens passes must skip completely (zero GPU cost above water).
    // -----------------------------------------------------------------------
    let cam_above = CameraSpec {
        eye: Vec3::new(0.0, 2.6, 2.0),
        target: Vec3::new(0.0, -0.8, -14.0),
        fov_y: 58.0_f32.to_radians(),
        near: 0.1,
        far: 400.0,
    };
    let (rgba_above, depth_above) = synthesize_cove_scene(&cam_above, width, height, optics, true);
    let (tex_above, view_above, _, depth_view_above) =
        upload_scene(&dev, width, height, &rgba_above, &depth_above);
    let mut enc = dev
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    let inputs_above = medium_inputs(&cam_above, width, height, optics, 1.0);
    let probe_above = medium.probe(&mut enc, &med_settings, &inputs_above, width, height);
    assert_eq!(probe_above.mode, WaterlineMode::Above);
    assert!(
        medium
            .compose(
                &mut enc,
                &med_settings,
                probe_above,
                &view_above,
                &depth_view_above,
                [width, height]
            )
            .is_none(),
        "above-surface camera must skip medium composition"
    );
    dev.queue.submit([enc.finish()]);
    let px_above = read_rgba16f(&dev, &tex_above, width, height);
    assert!(
        px_above
            .iter()
            .all(|p| p.iter().all(|c| c.is_finite() && *c >= 0.0))
    );
    // Lower band looks into shallow pale coral sand -> turquoise (G, B >> R).
    let shallow = mean_rgb(&px_above, width, (height * 3) / 4, height);
    assert!(
        shallow[1] > shallow[0] * 1.4 && shallow[2] > shallow[0] * 1.2,
        "shallow tropical sand should read turquoise: {shallow:?}"
    );
    // Mid-horizon band looks past the reef drop-off into deep water -> deep blue (B > G).
    let deep = mean_rgb(&px_above, width, (height * 48) / 100, (height * 56) / 100);
    assert!(
        deep[2] > deep[1] * 1.25 && deep[2] > deep[0] * 2.0,
        "deep water past reef drop-off should read deep blue: {deep:?}"
    );

    // -----------------------------------------------------------------------
    // 2. AT THE SURFACE (SPLIT WATERLINE): clean dry sky above, rippled meniscus band,
    //    tropical in-water fog & absorption below.
    // -----------------------------------------------------------------------
    let cam_split = CameraSpec {
        eye: Vec3::new(0.0, 0.0, -3.0),
        target: Vec3::new(0.0, 0.0, -18.0),
        fov_y: 58.0_f32.to_radians(),
        near: 0.1,
        far: 400.0,
    };
    let (rgba_split, depth_split) = synthesize_cove_scene(&cam_split, width, height, optics, false);
    let (tex_split_in, view_split_in, _, depth_view_split) =
        upload_scene(&dev, width, height, &rgba_split, &depth_split);
    let mut enc = dev
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    let inputs_split = medium_inputs(&cam_split, width, height, optics, 1.5);
    let probe_split = medium.probe(&mut enc, &med_settings, &inputs_split, width, height);
    assert_eq!(probe_split.mode, WaterlineMode::Crossing);
    assert!(
        probe_split.submerged_share > 0.3 && probe_split.submerged_share < 0.7,
        "split camera should straddle surface: {}",
        probe_split.submerged_share
    );
    let (split_out_tex, _) = medium
        .compose(
            &mut enc,
            &med_settings,
            probe_split,
            &view_split_in,
            &depth_view_split,
            [width, height],
        )
        .expect("split camera runs medium compose");
    let split_out_clone = split_out_tex.clone();
    dev.queue.submit([enc.finish()]);
    let px_split_in = read_rgba16f(&dev, &tex_split_in, width, height);
    let px_split_out = read_rgba16f(&dev, &split_out_clone, width, height);
    assert!(
        px_split_out
            .iter()
            .all(|p| p.iter().all(|c| c.is_finite() && *c >= 0.0))
    );
    // Top quarter (dry air above meniscus) must match input with zero underwater fog bleed.
    let mut top_max_diff = 0.0f32;
    for y in 0..(height / 4) {
        for x in 0..width {
            let i = (y * width + x) as usize;
            for c in 0..3 {
                top_max_diff = top_max_diff.max((px_split_out[i][c] - px_split_in[i][c]).abs());
            }
        }
    }
    assert!(
        top_max_diff < 1e-3,
        "air above waterline must remain dry and untouched, max diff {top_max_diff}"
    );
    // Bottom quarter (underwater) must show Beer-Lambert red loss & blue-cyan scatter shift.
    let bot_in = mean_rgb(&px_split_in, width, (height * 3) / 4, height);
    let bot_out = mean_rgb(&px_split_out, width, (height * 3) / 4, height);
    assert!(
        bot_out[2] / bot_out[0].max(1e-4) > bot_in[2] / bot_in[0].max(1e-4) * 1.4,
        "underwater half of split image must absorb red and scatter blue-cyan: in={bot_in:?}, out={bot_out:?}"
    );

    // -----------------------------------------------------------------------
    // 3. BELOW THE SURFACE: submerged view across seagrass, coral heads, coral rubble and
    //    out into the deep blue reef drop-off.
    // -----------------------------------------------------------------------
    let cam_below = CameraSpec {
        eye: Vec3::new(0.0, -2.0, -4.0),
        target: Vec3::new(0.0, -2.2, -20.0),
        fov_y: 62.0_f32.to_radians(),
        near: 0.1,
        far: 400.0,
    };
    let (rgba_below, depth_below) = synthesize_cove_scene(&cam_below, width, height, optics, false);
    let (_, view_below_in, _, depth_view_below) =
        upload_scene(&dev, width, height, &rgba_below, &depth_below);
    let mut enc = dev
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    let inputs_below = medium_inputs(&cam_below, width, height, optics, 2.2);
    let probe_below = medium.probe(&mut enc, &med_settings, &inputs_below, width, height);
    assert_eq!(probe_below.mode, WaterlineMode::Submerged);
    let (below_out_tex, _) = medium
        .compose(
            &mut enc,
            &med_settings,
            probe_below,
            &view_below_in,
            &depth_view_below,
            [width, height],
        )
        .expect("submerged camera runs medium compose");
    let below_out_clone = below_out_tex.clone();
    dev.queue.submit([enc.finish()]);
    let px_below = read_rgba16f(&dev, &below_out_clone, width, height);
    assert!(
        px_below
            .iter()
            .all(|p| p.iter().all(|c| c.is_finite() && *c >= 0.0))
    );
    let mid_below = mean_rgb(&px_below, width, height / 3, (height * 2) / 3);
    assert!(
        mid_below[2] > mid_below[0] * 2.5 && mid_below[1] > mid_below[0] * 1.8,
        "submerged tropical water must absorb red and glow cyan-blue: {mid_below:?}"
    );

    // -----------------------------------------------------------------------
    // 4. CROSSING / SURFACING WITH WET LENS (D1): camera emerges from -0.3 m through 0.0 m
    //    to +0.25 m, tearing the water film into draining streaks and metaball drops.
    // -----------------------------------------------------------------------
    let mut t = 3.0_f32;
    let dt = 1.0 / 60.0;
    for step in 0..40 {
        let frac = step as f32 / 39.0;
        let eye_y = -0.30 + frac * 0.55;
        let cam_step = CameraSpec {
            eye: Vec3::new(0.0, eye_y, 2.0),
            target: Vec3::new(0.0, eye_y - 0.15, -14.0),
            fov_y: 58.0_f32.to_radians(),
            near: 0.1,
            far: 400.0,
        };
        let (right, up, fwd) = cam_step.basis();
        let med_in = medium_inputs(&cam_step, width, height, optics, t);
        let mut enc = dev
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        let p = medium.probe(&mut enc, &med_settings, &med_in, width, height);
        let probed_gpu = p.lowest_m <= 0.9;
        let l_in = WaterLensInputs {
            eye: cam_step.eye.to_array(),
            near: cam_step.near,
            far: cam_step.far,
            right: right.to_array(),
            up: up.to_array(),
            forward: fwd.to_array(),
            fov_y: cam_step.fov_y,
            aspect: width as f32 / height as f32,
            sun_dir: sun_dir().to_array(),
            sunlight: [3.2, 3.05, 2.8],
            sun_seen: 1.0,
            dt,
            time: t,
            line_width_px: med_settings.line_width_px,
            submerged_share: p.submerged_share,
            crossing: p.mode == WaterlineMode::Crossing || step < 25,
            probed: probed_gpu,
        };
        let line_cb = |u: f32, v: f32| near_plane_height_above_water(&med_in, &med_settings, u, v);
        lens.simulate(
            &mut enc,
            &lens_settings,
            &l_in,
            probed_gpu.then_some(&line_cb as &dyn Fn(f32, f32) -> f32),
            probed_gpu.then_some(medium.line_view()),
        );
        dev.queue.submit([enc.finish()]);
        t += dt;
    }
    assert!(lens.is_wet(&lens_settings), "surfacing must leave the lens wet");
    assert!(
        lens.drops().count() > 5,
        "surfacing must tear the film into drops, got {}",
        lens.drops().count()
    );
    // Render final surfaced frame through the wet lens (refraction + film blur + sun glare).
    let cam_surfaced = CameraSpec {
        eye: Vec3::new(0.0, 0.25, 2.0),
        target: Vec3::new(0.0, 0.10, -14.0),
        fov_y: 58.0_f32.to_radians(),
        near: 0.1,
        far: 400.0,
    };
    let (rgba_surf, depth_surf) = synthesize_cove_scene(&cam_surfaced, width, height, optics, true);
    let (tex_surf_in, view_surf_in, _, _) = upload_scene(&dev, width, height, &rgba_surf, &depth_surf);
    let (right, up, fwd) = cam_surfaced.basis();
    let med_in_s = medium_inputs(&cam_surfaced, width, height, optics, t);
    let mut enc = dev
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    let p_s = medium.probe(&mut enc, &med_settings, &med_in_s, width, height);
    let l_in_s = WaterLensInputs {
        eye: cam_surfaced.eye.to_array(),
        near: cam_surfaced.near,
        far: cam_surfaced.far,
        right: right.to_array(),
        up: up.to_array(),
        forward: fwd.to_array(),
        fov_y: cam_surfaced.fov_y,
        aspect: width as f32 / height as f32,
        sun_dir: sun_dir().to_array(),
        sunlight: [3.2, 3.05, 2.8],
        sun_seen: 1.0,
        dt,
        time: t,
        line_width_px: med_settings.line_width_px,
        submerged_share: p_s.submerged_share,
        crossing: false,
        probed: true,
    };
    let (lens_out_tex, _) = lens
        .encode(
            &mut enc,
            &lens_settings,
            &l_in_s,
            &view_surf_in,
            [width, height],
            Some(medium.line_view()),
        )
        .expect("wet lens must encode");
    let lens_out_clone = lens_out_tex.clone();
    dev.queue.submit([enc.finish()]);
    let px_surf_in = read_rgba16f(&dev, &tex_surf_in, width, height);
    let px_surf_out = read_rgba16f(&dev, &lens_out_clone, width, height);
    assert!(
        px_surf_out
            .iter()
            .all(|p| p.iter().all(|c| c.is_finite() && *c >= 0.0))
    );
    let mean_diff: f32 = px_surf_in
        .iter()
        .zip(&px_surf_out)
        .map(|(a, b)| (a[0] - b[0]).abs() + (a[1] - b[1]).abs() + (a[2] - b[2]).abs())
        .sum::<f32>()
        / (px_surf_in.len() as f32 * 3.0);
    assert!(
        mean_diff > 0.005,
        "wet lens film/drops/glare must visibly alter the surfaced frame, mean_diff={mean_diff}"
    );

    // Clearing the lens returns to dry (zero GPU work).
    lens.clear();
    assert!(!lens.is_wet(&lens_settings));

    if let Some(dir) = dump_dir {
        let dir = Path::new(&dir);
        save_png(&dir.join("01_above_tropical.png"), width, height, &px_above);
        save_png(&dir.join("02_split_waterline.png"), width, height, &px_split_out);
        save_png(&dir.join("03_below_reef.png"), width, height, &px_below);
        save_png(&dir.join("04_crossing_wet_lens.png"), width, height, &px_surf_out);
    }
}

#[test]
fn rain_on_lens_runs_without_any_water_surface() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dev = device();
    let (width, height) = (160, 90);
    let cam = CameraSpec {
        eye: Vec3::new(0.0, 20.0, 0.0),
        target: Vec3::new(0.0, 18.0, -10.0),
        fov_y: 60.0_f32.to_radians(),
        near: 0.1,
        far: 400.0,
    };
    let (rgba, depth) =
        synthesize_cove_scene(&cam, width, height, WaterOpticsPreset::Tropical.optics(), true);
    let (tex_in, view_in, _, _) = upload_scene(&dev, width, height, &rgba, &depth);
    let (right, up, fwd) = cam.basis();
    let mut lens = WaterLensGpu::new(&dev.device, &dev.queue);
    let rain_settings = WaterLensSettings {
        rain_rate: 0.85,
        ..WaterLensSettings::default()
    };
    let mut t = 0.0_f32;
    let dt = 1.0 / 60.0;
    for _ in 0..30 {
        let mut enc = dev
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        let l_in = WaterLensInputs {
            eye: cam.eye.to_array(),
            near: cam.near,
            far: cam.far,
            right: right.to_array(),
            up: up.to_array(),
            forward: fwd.to_array(),
            fov_y: cam.fov_y,
            aspect: width as f32 / height as f32,
            sun_dir: sun_dir().to_array(),
            sunlight: [2.0, 2.0, 2.0],
            sun_seen: 0.5,
            dt,
            time: t,
            line_width_px: 12.0,
            submerged_share: 0.0,
            crossing: false,
            probed: false,
        };
        lens.simulate(&mut enc, &rain_settings, &l_in, None, None);
        dev.queue.submit([enc.finish()]);
        t += dt;
    }
    assert!(lens.is_wet(&rain_settings));
    assert!(lens.drops().count() > 5);
    let mut enc = dev
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    let l_in = WaterLensInputs {
        eye: cam.eye.to_array(),
        near: cam.near,
        far: cam.far,
        right: right.to_array(),
        up: up.to_array(),
        forward: fwd.to_array(),
        fov_y: cam.fov_y,
        aspect: width as f32 / height as f32,
        sun_dir: sun_dir().to_array(),
        sunlight: [2.0, 2.0, 2.0],
        sun_seen: 0.5,
        dt,
        time: t,
        line_width_px: 12.0,
        submerged_share: 0.0,
        crossing: false,
        probed: false,
    };
    let (out_tex, _) = lens
        .encode(&mut enc, &rain_settings, &l_in, &view_in, [width, height], None)
        .expect("rain-on-lens encodes without waterline");
    let out_clone = out_tex.clone();
    dev.queue.submit([enc.finish()]);
    let px_in = read_rgba16f(&dev, &tex_in, width, height);
    let px_out = read_rgba16f(&dev, &out_clone, width, height);
    assert!(
        px_out
            .iter()
            .all(|p| p.iter().all(|c| c.is_finite() && *c >= 0.0))
    );
    let max_diff = px_in
        .iter()
        .zip(&px_out)
        .map(|(a, b)| {
            (a[0] - b[0])
                .abs()
                .max((a[1] - b[1]).abs())
                .max((a[2] - b[2]).abs())
        })
        .fold(0.0f32, f32::max);
    assert!(
        max_diff > 0.01,
        "rain drops must refract/blur the dry scene, max_diff={max_diff}"
    );
}

/// Measures GPU cost at 2560x1440 on a hardware GPU.
/// Run with:
/// `cargo test -p regia_render --release --test underwater_fin bench_2560x1440_gpu_cost -- --ignored --nocapture`
#[test]
#[ignore]
fn bench_2560x1440_gpu_cost() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dev = device();
    let info = dev.adapter.get_info();
    let width = 2560u32;
    let height = 1440u32;
    let optics = WaterOpticsPreset::Tropical.optics();
    let med_settings = UnderwaterMediumSettings {
        enabled: true,
        line_width_px: 12.0,
        bed_reflectance: TROPICAL_CORAL_SAND_BED,
        wave_amplitude: 0.012,
        wave_frequency: 3.5,
        custom_optics: None,
    };
    let lens_settings = WaterLensSettings {
        rain_rate: 0.8,
        ..WaterLensSettings::default()
    };

    let color_tex = dev.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("bench_color_1440p"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba16Float,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    let color_view = color_tex.create_view(&wgpu::TextureViewDescriptor::default());
    let depth_tex = dev.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("bench_depth_1440p"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Depth32Float,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    });
    let depth_view = depth_tex.create_view(&wgpu::TextureViewDescriptor::default());

    let mut medium = UnderwaterMediumGpu::new(&dev.device, &dev.queue);
    let mut lens = WaterLensGpu::new(&dev.device, &dev.queue);
    lens.add_spray(1.0, width as f32 / height as f32);

    let cam_split = CameraSpec {
        eye: Vec3::new(0.0, 0.0, -3.0),
        target: Vec3::new(0.0, 0.0, -18.0),
        fov_y: 58.0_f32.to_radians(),
        near: 0.1,
        far: 400.0,
    };
    let cam_below = CameraSpec {
        eye: Vec3::new(0.0, -2.5, -3.0),
        target: Vec3::new(0.0, -2.5, -18.0),
        fov_y: 58.0_f32.to_radians(),
        near: 0.1,
        far: 400.0,
    };

    let has_ts = dev
        .device
        .features()
        .contains(wgpu::Features::TIMESTAMP_QUERY | wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS);
    let period_ns = f64::from(dev.queue.get_timestamp_period());
    let query_set = has_ts.then(|| {
        dev.device.create_query_set(&wgpu::QuerySetDescriptor {
            label: Some("underwater_bench_ts"),
            ty: wgpu::QueryType::Timestamp,
            count: 2,
        })
    });
    let resolve_buf = has_ts.then(|| {
        dev.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("underwater_bench_ts_resolve"),
            size: 16,
            usage: wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        })
    });
    let read_buf = has_ts.then(|| {
        dev.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("underwater_bench_ts_read"),
            size: 16,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        })
    });

    struct BenchTimer<'a> {
        dev: &'a RenderDevice,
        adapter_name: &'a str,
        has_ts: bool,
        period_ns: f64,
        query_set: Option<&'a wgpu::QuerySet>,
        resolve_buf: Option<&'a wgpu::Buffer>,
        read_buf: Option<&'a wgpu::Buffer>,
    }

    impl BenchTimer<'_> {
        fn run(&self, label: &str, mut record: impl FnMut(&mut wgpu::CommandEncoder)) {
            for _ in 0..5 {
                let mut enc = self
                    .dev
                    .device
                    .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
                record(&mut enc);
                self.dev.queue.submit([enc.finish()]);
                let _ = self.dev.device.poll(wgpu::PollType::wait_indefinitely());
            }
            let mut samples_ms = Vec::with_capacity(20);
            for _ in 0..20 {
                let mut enc = self
                    .dev
                    .device
                    .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
                if let Some(qs) = self.query_set {
                    enc.write_timestamp(qs, 0);
                }
                let wall_start = std::time::Instant::now();
                record(&mut enc);
                if let (Some(qs), Some(res), Some(rd)) = (self.query_set, self.resolve_buf, self.read_buf) {
                    enc.write_timestamp(qs, 1);
                    enc.resolve_query_set(qs, 0..2, res, 0);
                    enc.copy_buffer_to_buffer(res, 0, rd, 0, 16);
                }
                self.dev.queue.submit([enc.finish()]);
                let _ = self.dev.device.poll(wgpu::PollType::wait_indefinitely());
                let wall_ms = wall_start.elapsed().as_secs_f64() * 1000.0;
                if let Some(rd) = self.read_buf {
                    let (tx, rx) = std::sync::mpsc::channel();
                    rd.slice(..).map_async(wgpu::MapMode::Read, move |r| {
                        let _ = tx.send(r);
                    });
                    let _ = self.dev.device.poll(wgpu::PollType::wait_indefinitely());
                    let _ = rx.recv();
                    let ms = {
                        let data = rd.slice(..).get_mapped_range().expect("ts map");
                        let t0 = u64::from_le_bytes(data[0..8].try_into().expect("t0"));
                        let t1 = u64::from_le_bytes(data[8..16].try_into().expect("t1"));
                        (t1.saturating_sub(t0) as f64) * self.period_ns / 1_000_000.0
                    };
                    rd.unmap();
                    samples_ms.push(ms);
                } else {
                    samples_ms.push(wall_ms);
                }
            }
            samples_ms.sort_by(f64::total_cmp);
            let p50 = samples_ms[samples_ms.len() / 2];
            let p95 = samples_ms[(samples_ms.len() * 19) / 20];
            println!(
                "UNDERWATER_1440P_COST adapter=\"{}\" ts={} case={} p50_ms={:.4} p95_ms={:.4}",
                self.adapter_name, self.has_ts, label, p50, p95
            );
        }
    }

    let timer = BenchTimer {
        dev: &dev,
        adapter_name: &info.name,
        has_ts,
        period_ns,
        query_set: query_set.as_ref(),
        resolve_buf: resolve_buf.as_ref(),
        read_buf: read_buf.as_ref(),
    };

    timer.run("split_waterline_medium", |enc| {
        let inp = medium_inputs(&cam_split, width, height, optics, 1.5);
        let p = medium.probe(enc, &med_settings, &inp, width, height);
        let _ = medium.compose(enc, &med_settings, p, &color_view, &depth_view, [width, height]);
    });

    timer.run("submerged_medium", |enc| {
        let inp = medium_inputs(&cam_below, width, height, optics, 2.0);
        let p = medium.probe(enc, &med_settings, &inp, width, height);
        let _ = medium.compose(enc, &med_settings, p, &color_view, &depth_view, [width, height]);
    });

    let (right, up, fwd) = cam_split.basis();
    let mut t = 3.0_f32;
    let line_view_owned = medium.line_view().clone();
    timer.run("wet_lens_only", |enc| {
        t += 1.0 / 60.0;
        let l_in = WaterLensInputs {
            eye: cam_split.eye.to_array(),
            near: cam_split.near,
            far: cam_split.far,
            right: right.to_array(),
            up: up.to_array(),
            forward: fwd.to_array(),
            fov_y: cam_split.fov_y,
            aspect: width as f32 / height as f32,
            sun_dir: sun_dir().to_array(),
            sunlight: [3.2, 3.05, 2.8],
            sun_seen: 1.0,
            dt: 1.0 / 60.0,
            time: t,
            line_width_px: 12.0,
            submerged_share: 0.45,
            crossing: true,
            probed: true,
        };
        lens.simulate(enc, &lens_settings, &l_in, None, Some(&line_view_owned));
        let _ = lens.encode(
            enc,
            &lens_settings,
            &l_in,
            &color_view,
            [width, height],
            Some(&line_view_owned),
        );
    });

    timer.run("crossing_medium_plus_lens", |enc| {
        t += 1.0 / 60.0;
        let inp = medium_inputs(&cam_split, width, height, optics, t);
        let p = medium.probe(enc, &med_settings, &inp, width, height);
        let l_in = WaterLensInputs {
            eye: cam_split.eye.to_array(),
            near: cam_split.near,
            far: cam_split.far,
            right: right.to_array(),
            up: up.to_array(),
            forward: fwd.to_array(),
            fov_y: cam_split.fov_y,
            aspect: width as f32 / height as f32,
            sun_dir: sun_dir().to_array(),
            sunlight: [3.2, 3.05, 2.8],
            sun_seen: 1.0,
            dt: 1.0 / 60.0,
            time: t,
            line_width_px: 12.0,
            submerged_share: p.submerged_share,
            crossing: true,
            probed: true,
        };
        lens.simulate(enc, &lens_settings, &l_in, None, Some(&line_view_owned));
        let med_out = medium.compose(enc, &med_settings, p, &color_view, &depth_view, [width, height]);
        let after_med = med_out.map_or(&color_view, |(_, v)| v);
        let _ = lens.encode(
            enc,
            &lens_settings,
            &l_in,
            after_med,
            [width, height],
            Some(&line_view_owned),
        );
    });
}
