// SPDX-License-Identifier: MPL-2.0
//! The browser Low tier's pipelines on a real GL device held to WebGL2 limits (ADR-11410).
//!
//! This is the native half of `web_low_has_no_forbidden_resources` and a native stand-in for the
//! render part of `web_game_renders_both_backends`: wgpu's GL backend (the same backend and the
//! same Naga GLSL translation the browser's WebGL2 path uses, here on a desktop GLES context) is
//! asked for a device with exactly `Limits::downlevel_webgl2_defaults()`, every Low pipeline is
//! created under a validation error scope, and analytic scenes are drawn and read back:
//!
//! - two vertex-buffer instances of an emissive quad (lighting zero): both squares have the exact
//!   tone-mapped emissive value, the gap between them keeps the clear color;
//! - the uniform-palette skinned path moves the quad by its joint's translation;
//! - an alpha-masked draw below its cutoff is discarded; a sorted-transparency draw blends with
//!   premultiplied alpha to the analytic value; the forward water entry draws;
//! - the depth-only shadow pass renders into the atlas the forward pass then samples;
//! - the post copy is exact and the edge filter blends exactly the two columns at a hard edge.
//!
//! The same scenes run on the default native backend (Vulkan; lavapipe in CI) with WebGPU's
//! default limits and must give the same pixels. Each draw's layout also passes
//! `check_webgl2_draw` against the GL device's probed capabilities clamped to the WebGL2 floor.
//! Finally `install_loss_flag` sees `Device::destroy` on each device.
//!
//! This is **not** a browser run: the browser package phases repeat it in headless Chrome and
//! Firefox. Run it with software GL on hosts with a vendor GPU so it never touches the card:
//! `__EGL_VENDOR_LIBRARY_FILENAMES=/usr/share/glvnd/egl_vendor.d/50_mesa.json LIBGL_ALWAYS_SOFTWARE=1`.
//! Without a GL adapter the test reports why and passes, unless `REGIA_GPU_STRICT=1`, which makes
//! a missing adapter a failure.

use regia_render::web_game::{
    LowPipelineKind, LowPipelines, WebBackend, WebCapabilities, WebPass, WebRenderRequest, WebTier,
    check_webgl2_draw, cpu_skin_positions, install_loss_flag, select_web_plan,
};

const W: u32 = 32;
const H: u32 = 32;
const COLOR: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;
const DEPTH: wgpu::TextureFormat = wgpu::TextureFormat::Depth24Plus;
const CLEAR: wgpu::Color = wgpu::Color {
    r: 0.0,
    g: 0.0,
    b: 1.0,
    a: 1.0,
};
/// The emissive value every lit-free quad shows after the shader's tone map (white point 1e4):
/// c = (0.5, 0.25, 0), L = 0.2851, mapped = L / (1 + L) (to 1e-9), so rgb = c * mapped / L.
const EMISSIVE: [f32; 3] = [0.5, 0.25, 0.0];

struct Gpu {
    label: &'static str,
    adapter: wgpu::Adapter,
    device: wgpu::Device,
    queue: wgpu::Queue,
}

fn open(backends: wgpu::Backends, label: &'static str, webgl2_limits: bool) -> Option<Gpu> {
    let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
    desc.backends = backends;
    let instance = wgpu::Instance::new(desc);
    let adapter = regia_core::tasks::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::LowPower,
        force_fallback_adapter: false,
        compatible_surface: None,
        apply_limit_buckets: false,
    }))
    .ok()?;
    let limits = if webgl2_limits {
        wgpu::Limits::downlevel_webgl2_defaults().using_resolution(adapter.limits())
    } else {
        wgpu::Limits::default()
    };
    let (device, queue) = regia_core::tasks::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        label: Some(label),
        required_features: wgpu::Features::empty(),
        required_limits: limits,
        experimental_features: wgpu::ExperimentalFeatures::disabled(),
        memory_hints: wgpu::MemoryHints::MemoryUsage,
        trace: wgpu::Trace::Off,
    }))
    .ok()?;
    Some(Gpu {
        label,
        adapter,
        device,
        queue,
    })
}

/// The library's Low pipeline set, created under a validation error scope. The gate runs against
/// the device's probed capabilities (clamped to the WebGL2 floor on the GL device).
type Kit = LowPipelines;

fn kit(gpu: &Gpu, webgl2: bool) -> Kit {
    let caps = if webgl2 {
        WebCapabilities::from_adapter(WebBackend::WebGl2, &gpu.adapter).clamped_to_webgl2()
    } else {
        WebCapabilities::from_adapter(WebBackend::WebGpu, &gpu.adapter)
    };
    let scope = gpu.device.push_error_scope(wgpu::ErrorFilter::Validation);
    let kit = match LowPipelines::new(&gpu.device, &caps, COLOR, DEPTH) {
        Ok(kit) => kit,
        Err(err) => panic!("{}: the Low pipelines were refused: {err}", gpu.label),
    };
    let error = regia_core::tasks::block_on(scope.pop());
    assert!(
        error.is_none(),
        "{}: Low pipeline creation failed: {error:?}",
        gpu.label
    );
    kit
}

fn pipe(kit: &Kit, config: usize) -> &wgpu::RenderPipeline {
    match kit.pipeline(LowPipelineKind::ALL[config]) {
        Some(p) => p,
        None => panic!("no Low pipeline {config}"),
    }
}

fn buffer(gpu: &Gpu, usage: wgpu::BufferUsages, bytes: &[u8]) -> wgpu::Buffer {
    let b = gpu.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("web low"),
        size: bytes.len().next_multiple_of(4) as u64,
        usage: usage | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    gpu.queue.write_buffer(&b, 0, bytes);
    b
}

fn f32_bytes(values: &[f32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_le_bytes()).collect()
}

fn u32_bytes(values: &[u32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_le_bytes()).collect()
}

fn tex(gpu: &Gpu, w: u32, h: u32, format: wgpu::TextureFormat, usage: wgpu::TextureUsages) -> wgpu::Texture {
    gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("web low"),
        size: wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage,
        view_formats: &[],
    })
}

fn texels(gpu: &Gpu, w: u32, h: u32, rgba: &[u8]) -> wgpu::TextureView {
    let t = tex(
        gpu,
        w,
        h,
        COLOR,
        wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
    );
    gpu.queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: &t,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        rgba,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(w * 4),
            rows_per_image: Some(h),
        },
        wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        },
    );
    t.create_view(&wgpu::TextureViewDescriptor::default())
}

fn read(gpu: &Gpu, target: &wgpu::Texture, w: u32, h: u32) -> Vec<[u8; 4]> {
    let row = (w * 4).next_multiple_of(256);
    let out = gpu.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("web low readback"),
        size: u64::from(row * h),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut enc = gpu
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    enc.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture: target,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &out,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(row),
                rows_per_image: Some(h),
            },
        },
        wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        },
    );
    gpu.queue.submit([enc.finish()]);
    let (tx, rx) = std::sync::mpsc::channel();
    out.slice(..).map_async(wgpu::MapMode::Read, move |r| {
        let _ = tx.send(r);
    });
    gpu.device
        .poll(wgpu::PollType::wait_indefinitely())
        .expect("poll");
    rx.recv().expect("map callback").expect("map");
    let mapped = out.get_mapped_range(..).expect("mapped");
    let mut px = Vec::with_capacity((w * h) as usize);
    for y in 0..h {
        for x in 0..w {
            let at = (y * row + x * 4) as usize;
            px.push([mapped[at], mapped[at + 1], mapped[at + 2], mapped[at + 3]]);
        }
    }
    drop(mapped);
    out.unmap();
    px
}

/// The frame uniform: identity view-projection, camera at the origin, no sun, no lights, zero SH,
/// fog density 0, exposure 1, white point 1e4, no in-shader sRGB encode. Cascade far 0, so the sun
/// visibility returns before sampling (the shadow atlas is still bound and validated).
fn frame_uniform() -> Vec<f32> {
    let mut f = vec![0.0f32; 300];
    for i in 0..4 {
        f[i * 5] = 1.0;
    }
    f[22] = 1.0; // sun direction (any unit vector; the sun color is zero)
    f[27] = 1.0; // exposure
    f[106] = 1.0e4; // white point
    f
}

fn material_uniform(base_alpha: f32, cutoff: f32) -> Vec<f32> {
    let mut m = vec![0.0f32; 20];
    m[3] = base_alpha; // base color (0, 0, 0, a)
    m[4] = EMISSIVE[0];
    m[5] = EMISSIVE[1];
    m[6] = EMISSIVE[2];
    m[7] = cutoff;
    m[8] = 0.0; // metallic
    m[9] = 1.0; // roughness
    m[10] = 1.0; // normal scale
    m[16] = 0.1; // water deep color
    m[17] = 0.2;
    m[18] = 0.3;
    m[19] = 0.5;
    m
}

/// A quad in clip space covering x in [-0.9, -0.1], y in [-0.5, 0.5], z = 0.5.
fn quad_vertices() -> Vec<f32> {
    let corners = [
        (-0.9, -0.5),
        (-0.1, -0.5),
        (-0.1, 0.5),
        (-0.9, -0.5),
        (-0.1, 0.5),
        (-0.9, 0.5),
    ];
    let mut v = Vec::new();
    for (x, y) in corners {
        v.extend_from_slice(&[x, y, 0.5, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 1.0, 0.5, 0.5, 0.5, 0.5]);
    }
    v
}

fn instance(tx: f32) -> [f32; 16] {
    [
        1.0, 0.0, 0.0, tx, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 1.0, 1.0, 0.0, 0.0,
    ]
}

fn expected_emissive(alpha: f32, over: [f32; 3]) -> [f32; 3] {
    let lum = 0.2126 * EMISSIVE[0] + 0.7152 * EMISSIVE[1] + 0.0722 * EMISSIVE[2];
    let mapped = lum * (1.0 + lum / 1.0e8) / (1.0 + lum);
    let k = mapped / lum;
    [
        EMISSIVE[0] * k * alpha + over[0] * (1.0 - alpha),
        EMISSIVE[1] * k * alpha + over[1] * (1.0 - alpha),
        EMISSIVE[2] * k * alpha + over[2] * (1.0 - alpha),
    ]
}

fn near(px: [u8; 4], rgb: [f32; 3], tol: i32) -> bool {
    (0..3).all(|i| (i32::from(px[i]) - (rgb[i] * 255.0).round() as i32).abs() <= tol)
}

struct Scene<'a> {
    gpu: &'a Gpu,
    kit: &'a Kit,
    frame: wgpu::BindGroup,
    skin: wgpu::BindGroup,
    shadow_pass: wgpu::BindGroup,
    vertices: wgpu::Buffer,
    skin_vertices: wgpu::Buffer,
    target: wgpu::Texture,
    depth: wgpu::TextureView,
    atlas: wgpu::Texture,
    white: wgpu::TextureView,
    flat_normal: wgpu::TextureView,
    black: wgpu::TextureView,
    linear: wgpu::Sampler,
}

impl<'a> Scene<'a> {
    fn new(gpu: &'a Gpu, kit: &'a Kit) -> Self {
        let d = &gpu.device;
        let uniform = wgpu::BufferUsages::UNIFORM;
        let atlas = tex(
            gpu,
            64,
            32,
            DEPTH,
            wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
        );
        let atlas_view = atlas.create_view(&wgpu::TextureViewDescriptor::default());
        let compare = d.create_sampler(&wgpu::SamplerDescriptor {
            compare: Some(wgpu::CompareFunction::LessEqual),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let linear = d.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let frame_buf = buffer(gpu, uniform, &f32_bytes(&frame_uniform()));
        let frame = d.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("frame"),
            layout: kit.layout(0),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: frame_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&atlas_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&compare),
                },
            ],
        });
        // Joint 0 translates by +1 in x; every other joint is identity.
        let mut rows = vec![0.0f32; 768];
        for j in 0..64 {
            rows[j * 12] = 1.0;
            rows[j * 12 + 5] = 1.0;
            rows[j * 12 + 10] = 1.0;
        }
        rows[3] = 1.0;
        let skin_buf = buffer(gpu, uniform, &f32_bytes(&rows));
        let skin = d.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("skin"),
            layout: kit.layout(2),
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: skin_buf.as_entire_binding(),
            }],
        });
        let mut identity = [0.0f32; 16];
        for i in 0..4 {
            identity[i * 5] = 1.0;
        }
        let sp_buf = buffer(gpu, uniform, &f32_bytes(&identity));
        let shadow_pass = d.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("shadow pass"),
            layout: kit.layout(3),
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: sp_buf.as_entire_binding(),
            }],
        });
        let vertices = buffer(gpu, wgpu::BufferUsages::VERTEX, &f32_bytes(&quad_vertices()));
        let mut skin_v = Vec::new();
        for _ in 0..6 {
            skin_v.extend(u32_bytes(&[0, 0, 0, 0]));
            skin_v.extend(f32_bytes(&[1.0, 0.0, 0.0, 0.0]));
        }
        let skin_vertices = buffer(gpu, wgpu::BufferUsages::VERTEX, &skin_v);
        let target = tex(
            gpu,
            W,
            H,
            COLOR,
            wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        );
        let depth = tex(gpu, W, H, DEPTH, wgpu::TextureUsages::RENDER_ATTACHMENT)
            .create_view(&wgpu::TextureViewDescriptor::default());
        Self {
            gpu,
            kit,
            frame,
            skin,
            shadow_pass,
            vertices,
            skin_vertices,
            target,
            depth,
            atlas,
            white: texels(gpu, 1, 1, &[255, 255, 255, 255]),
            flat_normal: texels(gpu, 1, 1, &[128, 128, 255, 255]),
            black: texels(gpu, 1, 1, &[0, 0, 0, 255]),
            linear,
        }
    }

    fn material(&self, base_alpha: f32, cutoff: f32) -> wgpu::BindGroup {
        let buf = buffer(
            self.gpu,
            wgpu::BufferUsages::UNIFORM,
            &f32_bytes(&material_uniform(base_alpha, cutoff)),
        );
        self.gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("material"),
            layout: self.kit.layout(1),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&self.white),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&self.flat_normal),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::TextureView(&self.white),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: wgpu::BindingResource::TextureView(&self.white),
                },
                wgpu::BindGroupEntry {
                    binding: 5,
                    resource: wgpu::BindingResource::Sampler(&self.linear),
                },
                wgpu::BindGroupEntry {
                    binding: 6,
                    resource: wgpu::BindingResource::TextureView(&self.black),
                },
                wgpu::BindGroupEntry {
                    binding: 7,
                    resource: wgpu::BindingResource::Sampler(&self.linear),
                },
            ],
        })
    }

    /// Clear the target, then draw `config` with `instances` (x translations) and read back.
    fn draw(&self, config: usize, instances: &[f32], base_alpha: f32, cutoff: f32) -> Vec<[u8; 4]> {
        let c = LowPipelineKind::ALL[config];
        let inst: Vec<f32> = instances.iter().flat_map(|tx| instance(*tx)).collect();
        let inst_buf = buffer(self.gpu, wgpu::BufferUsages::VERTEX, &f32_bytes(&inst));
        let material = self.material(base_alpha, cutoff);
        let scope = self.gpu.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let mut enc = self
            .gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        // Depth-only shadow pass into the atlas first (the forward pass binds the atlas).
        {
            let atlas_view = self.atlas.create_view(&wgpu::TextureViewDescriptor::default());
            let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("web low shadow"),
                color_attachments: &[],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &atlas_view,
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
            pass.set_pipeline(pipe(self.kit, 5));
            pass.set_bind_group(3, &self.shadow_pass, &[]);
            pass.set_vertex_buffer(0, self.vertices.slice(..));
            pass.set_vertex_buffer(1, inst_buf.slice(..));
            pass.draw(0..6, 0..1);
        }
        {
            let view = self.target.create_view(&wgpu::TextureViewDescriptor::default());
            let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("web low forward"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(CLEAR),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &self.depth,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(1.0),
                        store: wgpu::StoreOp::Discard,
                    }),
                    stencil_ops: None,
                }),
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(pipe(self.kit, config));
            pass.set_bind_group(0, &self.frame, &[]);
            pass.set_bind_group(1, &material, &[]);
            if c.is_skinned() {
                pass.set_bind_group(2, &self.skin, &[]);
                pass.set_vertex_buffer(2, self.skin_vertices.slice(..));
            }
            pass.set_vertex_buffer(0, self.vertices.slice(..));
            pass.set_vertex_buffer(1, inst_buf.slice(..));
            pass.draw(0..6, 0..instances.len() as u32);
        }
        self.gpu.queue.submit([enc.finish()]);
        let error = regia_core::tasks::block_on(scope.pop());
        assert!(error.is_none(), "{}: {}: {error:?}", self.gpu.label, c.label());
        read(self.gpu, &self.target, W, H)
    }

    /// Run a post entry over an 8×8 image whose left half is black and right half white.
    fn post(&self, config: usize) -> Vec<[u8; 4]> {
        let mut img = Vec::new();
        for _y in 0..8 {
            for x in 0..8 {
                let v = if x < 4 { 0 } else { 255 };
                img.extend_from_slice(&[v, v, v, 255]);
            }
        }
        let src = texels(self.gpu, 8, 8, &img);
        let post_buf = buffer(
            self.gpu,
            wgpu::BufferUsages::UNIFORM,
            &f32_bytes(&[1.0 / 8.0, 1.0 / 8.0, 0.05, 1.0, 0.0, 0.0, 0.0, 0.0]),
        );
        let clamp = self.gpu.device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let group = self.gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("post"),
            layout: self.kit.layout(4),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: post_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&src),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&clamp),
                },
            ],
        });
        let out = tex(
            self.gpu,
            8,
            8,
            COLOR,
            wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        );
        let scope = self.gpu.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let mut enc = self
            .gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        {
            let view = out.create_view(&wgpu::TextureViewDescriptor::default());
            let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("web low post"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(CLEAR),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(pipe(self.kit, config));
            pass.set_bind_group(0, &group, &[]);
            pass.draw(0..3, 0..1);
        }
        self.gpu.queue.submit([enc.finish()]);
        let error = regia_core::tasks::block_on(scope.pop());
        assert!(error.is_none(), "{}: post: {error:?}", self.gpu.label);
        read(self.gpu, &out, 8, 8)
    }
}

/// Pixel at the center of the left square, the right square (instance 1), and the gap.
fn probes(px: &[[u8; 4]]) -> ([u8; 4], [u8; 4], [u8; 4], [u8; 4]) {
    let at = |x: u32, y: u32| px[(y * W + x) as usize];
    // Left square spans clip x [-0.9, -0.1] = pixels 1.6..14.4; the right one 17.6..30.4.
    (at(8, 16), at(24, 16), at(16, 16), at(8, 2))
}

/// Everything one device must show. Returns the probed pixels so two backends can be compared.
fn run_suite(gpu: &Gpu, webgl2: bool) -> Vec<[u8; 4]> {
    let kit = kit(gpu, webgl2);
    let scene = Scene::new(gpu, &kit);
    let mut seen = Vec::new();
    let emissive = expected_emissive(1.0, [0.0; 3]);
    let blue = [0.0, 0.0, 1.0];

    // Opaque, two vertex-buffer instances.
    let px = scene.draw(0, &[0.0, 1.0], 1.0, 0.0);
    let (left, right, gap, corner) = probes(&px);
    assert!(
        near(left, emissive, 2),
        "{}: left {left:?} vs {emissive:?}",
        gpu.label
    );
    assert!(near(right, emissive, 2), "{}: right {right:?}", gpu.label);
    assert!(
        near(gap, blue, 0) && near(corner, blue, 0),
        "{}: gap {gap:?} corner {corner:?}",
        gpu.label
    );
    seen.extend([left, right, gap, corner]);

    // Skinned: one instance at the origin, joint 0 moves it right by 1.
    let px = scene.draw(4, &[0.0], 1.0, 0.0);
    let (left, right, _, _) = probes(&px);
    assert!(near(left, blue, 0), "{}: skinned left {left:?}", gpu.label);
    assert!(near(right, emissive, 2), "{}: skinned right {right:?}", gpu.label);
    seen.extend([left, right]);

    // Masked below its cutoff: discarded.
    let px = scene.draw(1, &[0.0], 0.5, 0.6);
    let (left, ..) = probes(&px);
    assert!(near(left, blue, 0), "{}: masked {left:?}", gpu.label);
    // Masked above its cutoff: drawn.
    let px = scene.draw(1, &[0.0], 0.7, 0.6);
    let (left, ..) = probes(&px);
    assert!(near(left, emissive, 2), "{}: masked kept {left:?}", gpu.label);
    seen.push(left);

    // Sorted transparency, premultiplied alpha 0.5 over the blue clear.
    let px = scene.draw(2, &[0.0], 0.5, 0.0);
    let (left, ..) = probes(&px);
    let blended = expected_emissive(0.5, blue);
    assert!(
        near(left, blended, 2),
        "{}: transparent {left:?} vs {blended:?}",
        gpu.label
    );
    seen.push(left);

    // Forward water draws (its value depends on the SH sky, zero here, and Fresnel).
    let px = scene.draw(3, &[0.0], 1.0, 0.0);
    let (left, ..) = probes(&px);
    assert!(!near(left, blue, 0), "{}: water drew nothing", gpu.label);

    // Post: copy exact, edge filter blends exactly the two edge columns.
    let copy = scene.post(7);
    for (i, p) in copy.iter().enumerate() {
        let want = if i % 8 < 4 { 0 } else { 255 };
        assert_eq!(p[0], want, "{}: copy texel {i}", gpu.label);
    }
    let aa = scene.post(6);
    let row: Vec<u8> = (0..8).map(|x| aa[(4 * 8 + x) as usize][0]).collect();
    assert_eq!(
        (row[0], row[1], row[2]),
        (0, 0, 0),
        "{}: edge aa {row:?}",
        gpu.label
    );
    assert_eq!(
        (row[5], row[6], row[7]),
        (255, 255, 255),
        "{}: edge aa {row:?}",
        gpu.label
    );
    assert!(
        (i32::from(row[3]) - 43).abs() <= 3,
        "{}: edge aa col 3 {row:?}",
        gpu.label
    );
    assert!(
        (i32::from(row[4]) - 213).abs() <= 3,
        "{}: edge aa col 4 {row:?}",
        gpu.label
    );
    seen.extend(row.iter().map(|v| [*v, 0, 0, 0]));

    // Every draw's layout passes the WebGL2 draw gate for this device clamped to the floor.
    if webgl2 {
        let caps = WebCapabilities::from_adapter(WebBackend::WebGl2, &gpu.adapter).clamped_to_webgl2();
        let plan = select_web_plan(WebRenderRequest::forced_webgl2(), &caps).expect("low plan on GL");
        assert_eq!(plan.tier, WebTier::Low);
        assert!(!plan.runs(WebPass::GpuCulling));
        for kind in LowPipelineKind::ALL {
            let found = check_webgl2_draw(&kind.draw_desc(COLOR), &caps);
            assert!(found.is_empty(), "{}: {found:?}", kind.label());
        }
    }
    seen
}

#[test]
fn web_low_pipelines_render_on_gl_under_webgl2_limits_and_match_the_native_backend() {
    let strict = std::env::var("REGIA_GPU_STRICT").is_ok_and(|v| v == "1");
    let Some(gl) = open(wgpu::Backends::GL, "gl webgl2 limits", true) else {
        assert!(
            !strict,
            "REGIA_GPU_STRICT=1 and no GL adapter/device with WebGL2 limits"
        );
        eprintln!("web_low_pipelines: no GL adapter with WebGL2 limits on this host; not run");
        return;
    };
    let info = gl.adapter.get_info();
    eprintln!(
        "web_low_pipelines: GL adapter {} ({:?}, driver {} {})",
        info.name, info.device_type, info.driver, info.driver_info
    );
    let limits = gl.device.limits();
    assert_eq!(limits.max_storage_buffers_per_shader_stage, 0);
    assert_eq!(limits.max_uniform_buffer_binding_size, 16 << 10);
    let gl_px = run_suite(&gl, true);
    let flag = install_loss_flag(&gl.device);
    gl.device.destroy();
    let _ = gl.device.poll(wgpu::PollType::wait_indefinitely());
    assert!(flag.destroyed() && !flag.lost(), "GL device destroy not reported");

    let Some(native) = open(wgpu::Backends::PRIMARY, "native webgpu limits", false) else {
        assert!(!strict, "REGIA_GPU_STRICT=1 and no primary-backend adapter");
        eprintln!("web_low_pipelines: no primary-backend adapter; GL half only");
        return;
    };
    let info = native.adapter.get_info();
    eprintln!(
        "web_low_pipelines: native adapter {} ({:?}, {:?})",
        info.name, info.device_type, info.backend
    );
    let native_px = run_suite(&native, false);
    for (i, (a, b)) in gl_px.iter().zip(&native_px).enumerate() {
        let diff = (0..3)
            .map(|c| (i32::from(a[c]) - i32::from(b[c])).abs())
            .max()
            .unwrap_or(0);
        assert!(diff <= 2, "probe {i}: GL {a:?} vs native {b:?}");
    }
    let flag = install_loss_flag(&native.device);
    native.device.destroy();
    let _ = native.device.poll(wgpu::PollType::wait_indefinitely());
    assert!(flag.destroyed(), "native device destroy not reported");
}

/// Regression test for `blend_skin` vs `cpu_skin_positions`: non-unit weight sums, all-zero
/// weights, and out-of-range joint indices must match `cpu_skin_positions` on the GPU.
fn run_skin_edge_cases(gpu: &Gpu, webgl2: bool) {
    let kit = kit(gpu, webgl2);
    let scene = Scene::new(gpu, &kit);
    let emissive = expected_emissive(1.0, [0.0; 3]);
    let blue = [0.0, 0.0, 1.0];

    // 64-joint palette: joints 0, 1, and 63 translate by +1 in x; all other joints are identity.
    // Joint 63 translating by +1 catches `min(joint, 63u)` clamping an out-of-range index to 63.
    let mut mats = [[[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0]]; 64];
    for j in [0usize, 1, 63] {
        mats[j][0][3] = 1.0;
    }
    let rows: Vec<f32> = mats
        .iter()
        .flat_map(|m| m.iter().flat_map(|r| r.iter().copied()))
        .collect();
    let skin_buf = buffer(gpu, wgpu::BufferUsages::UNIFORM, &f32_bytes(&rows));
    let skin_group = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("skin edge cases"),
        layout: kit.layout(2),
        entries: &[wgpu::BindGroupEntry {
            binding: 0,
            resource: skin_buf.as_entire_binding(),
        }],
    });
    let inst_buf = buffer(gpu, wgpu::BufferUsages::VERTEX, &f32_bytes(&instance(0.0)));
    let material = scene.material(1.0, 0.0);

    let draw_with = |joints: [u32; 4], weights: [f32; 4]| -> Vec<[u8; 4]> {
        let mut skin_v = Vec::new();
        for _ in 0..6 {
            skin_v.extend(u32_bytes(&joints));
            skin_v.extend(f32_bytes(&weights));
        }
        let skin_vertices = buffer(gpu, wgpu::BufferUsages::VERTEX, &skin_v);
        let scope = gpu.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let mut enc = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        {
            let view = scene.target.create_view(&wgpu::TextureViewDescriptor::default());
            let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("web low skin edge"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(CLEAR),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &scene.depth,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(1.0),
                        store: wgpu::StoreOp::Discard,
                    }),
                    stencil_ops: None,
                }),
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(pipe(&kit, 4));
            pass.set_bind_group(0, &scene.frame, &[]);
            pass.set_bind_group(1, &material, &[]);
            pass.set_bind_group(2, &skin_group, &[]);
            pass.set_vertex_buffer(0, scene.vertices.slice(..));
            pass.set_vertex_buffer(1, inst_buf.slice(..));
            pass.set_vertex_buffer(2, skin_vertices.slice(..));
            pass.draw(0..6, 0..1);
        }
        gpu.queue.submit([enc.finish()]);
        let error = regia_core::tasks::block_on(scope.pop());
        assert!(error.is_none(), "{}: skin edge: {error:?}", gpu.label);
        read(gpu, &scene.target, W, H)
    };

    struct SkinCase {
        name: &'static str,
        joints_gpu: [u32; 4],
        weights_gpu: [f32; 4],
        joints_cpu: [u16; 4],
        weights_cpu: [u16; 4],
        expects_right: bool,
    }

    let cases = [
        SkinCase {
            name: "non-unit weight sum normalizes to +1 translation",
            joints_gpu: [0, 1, 0, 0],
            weights_gpu: [0.25, 0.25, 0.0, 0.0],
            joints_cpu: [0, 1, 0, 0],
            weights_cpu: [16_384, 16_384, 0, 0],
            expects_right: true,
        },
        SkinCase {
            name: "zero weights keep the bind pose",
            joints_gpu: [0, 0, 0, 0],
            weights_gpu: [0.0, 0.0, 0.0, 0.0],
            joints_cpu: [0, 0, 0, 0],
            weights_cpu: [0, 0, 0, 0],
            expects_right: false,
        },
        SkinCase {
            name: "out-of-range joint with positive weight keeps the bind pose instead of clamping to 63",
            joints_gpu: [64, 0, 0, 0],
            weights_gpu: [1.0, 0.0, 0.0, 0.0],
            joints_cpu: [64, 0, 0, 0],
            weights_cpu: [65_535, 0, 0, 0],
            expects_right: false,
        },
        SkinCase {
            name: "out-of-range joint with zero weight is ignored and positive weight normalizes",
            joints_gpu: [0, 99, 0, 0],
            weights_gpu: [0.5, 0.0, 0.0, 0.0],
            joints_cpu: [0, 99, 0, 0],
            weights_cpu: [32_768, 0, 0, 0],
            expects_right: true,
        },
    ];

    for case in cases {
        let cpu = cpu_skin_positions(
            &[[-0.5, 0.0, 0.5]],
            &[case.joints_cpu],
            &[case.weights_cpu],
            &mats,
        )[0];
        let want_x = if case.expects_right { 0.5 } else { -0.5 };
        assert!(
            (cpu[0] - want_x).abs() < 1e-5,
            "cpu_skin_positions reference mismatch for {}: {cpu:?}",
            case.name
        );
        let px = draw_with(case.joints_gpu, case.weights_gpu);
        let (left, right, _, _) = probes(&px);
        if case.expects_right {
            assert!(
                near(left, blue, 0) && near(right, emissive, 2),
                "{}: {}: expected right square lit, got left={left:?} right={right:?}",
                gpu.label,
                case.name
            );
        } else {
            assert!(
                near(left, emissive, 2) && near(right, blue, 0),
                "{}: {}: expected bind pose (left square lit), got left={left:?} right={right:?}",
                gpu.label,
                case.name
            );
        }
    }
}

#[test]
fn web_low_skinned_shader_matches_cpu_skin_for_non_unit_zero_and_oob_joints() {
    let strict = std::env::var("REGIA_GPU_STRICT").is_ok_and(|v| v == "1");
    let Some(gl) = open(wgpu::Backends::GL, "gl skin edge", true) else {
        assert!(
            !strict,
            "REGIA_GPU_STRICT=1 and no GL adapter/device with WebGL2 limits"
        );
        return;
    };
    run_skin_edge_cases(&gl, true);
    let Some(native) = open(wgpu::Backends::PRIMARY, "native skin edge", false) else {
        assert!(!strict, "REGIA_GPU_STRICT=1 and no primary-backend adapter");
        return;
    };
    run_skin_edge_cases(&native, false);
}
