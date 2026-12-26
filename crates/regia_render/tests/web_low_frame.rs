// SPDX-License-Identifier: MPL-2.0
//! The browser Low tier's frame recorder on a real GL device held to WebGL2 limits (ADR-11410).
//!
//! `LowFrame::record` draws one analytic scene through the library path the browser host uses
//! (CPU draw list, shadow atlas, forward, post) and the pixels and counters are checked:
//!
//! - two instances of an emissive opaque quad keep the exact tone-mapped emissive value; a
//!   half-transparent quad drawn over them and over the clear color in the gap between them
//!   blends to the analytic premultiplied value;
//! - a draw outside the frustum is culled; a water draw and an alpha-tested draw carrying a
//!   palette are refused (never drawn in the bind pose), and a palette-skinned opaque draw is drawn;
//! - with the cascades on, the shadow pass records the opaque, the alpha-tested, the
//!   palette-skinned opaque and the palette-skinned alpha-tested casters per cascade (zero
//!   `shadow_palette_refused`) and, with the sun dark, the image is unchanged;
//! - the post copy and no post give the same image; the edge filter leaves flat areas untouched;
//! - a target in the wrong format or without `RENDER_ATTACHMENT` is refused with its code.
//!
//! Everything runs under a validation error scope, on GL with `Limits::downlevel_webgl2_defaults()`
//! and on the default native backend, which must agree. Not a browser run (the browser package
//! phases repeat it in headless browsers). Run with software GL on hosts with a vendor GPU:
//! `__EGL_VENDOR_LIBRARY_FILENAMES=/usr/share/glvnd/egl_vendor.d/50_mesa.json LIBGL_ALWAYS_SOFTWARE=1`.
//! Without an adapter the test reports why and passes, unless `REGIA_GPU_STRICT=1`.

use std::sync::{Mutex, PoisonError};

use regia_render::web_game::{
    LowDraw, LowDrawClass, LowDrawItem, LowFrame, LowFrameConfig, LowFrameStats, LowFrameUniform,
    LowMaterialMaps, LowMaterialUniform, LowMesh, LowPipelineKind, LowPipelines, LowPost, LowSkin,
    LowSkinPalette, LowSkinUniform, LowView, MAX_LOW_JOINTS, WebBackend, WebCapabilities, cpu_skin_positions,
};

// Keep GL and Vulkan initialization, GPU work and teardown on one test thread at a time,
// including on software adapters. Each test acquires this before creating any GPU objects.
static GPU_TEST_LOCK: Mutex<()> = Mutex::new(());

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

fn bytes_f32(values: &[f32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_le_bytes()).collect()
}

fn vertex_buffer(gpu: &Gpu, bytes: &[u8]) -> wgpu::Buffer {
    let b = gpu.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("web low frame test"),
        size: bytes.len().next_multiple_of(4) as u64,
        usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    gpu.queue.write_buffer(&b, 0, bytes);
    b
}

fn target(gpu: &Gpu, format: wgpu::TextureFormat, usage: wgpu::TextureUsages) -> wgpu::Texture {
    gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("web low frame target"),
        size: wgpu::Extent3d {
            width: W,
            height: H,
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

fn read(gpu: &Gpu, target: &wgpu::Texture) -> Vec<[u8; 4]> {
    let row = (W * 4).next_multiple_of(256);
    let out = gpu.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("web low frame readback"),
        size: u64::from(row * H),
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
                rows_per_image: Some(H),
            },
        },
        wgpu::Extent3d {
            width: W,
            height: H,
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
    let mut px = Vec::with_capacity((W * H) as usize);
    for y in 0..H {
        for x in 0..W {
            let at = (y * row + x * 4) as usize;
            px.push([mapped[at], mapped[at + 1], mapped[at + 2], mapped[at + 3]]);
        }
    }
    drop(mapped);
    out.unmap();
    px
}

/// Identity view-projection, camera at the origin, no sun, no lights, zero SH, no fog, exposure 1,
/// white point 1e4, no in-shader sRGB encode. `shadows` turns the cascades on (identity cascade
/// matrices, far 100); the sun stays dark, so the image must not change.
fn frame_uniform(shadows: bool) -> LowFrameUniform {
    let identity = [
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
        [0.0, 0.0, 0.0, 1.0],
    ];
    let mut f: LowFrameUniform = bytemuck::Zeroable::zeroed();
    f.view_proj = identity;
    f.sun_dir_count = [0.0, 1.0, 0.0, 0.0];
    f.sun_color_exposure = [0.0, 0.0, 0.0, 1.0];
    f.fog_height_output = [0.0, 1.0, 1.0e4, 0.0];
    if shadows {
        f.cascade_view_proj = [identity; 2];
        f.cascade_params = [50.0, 100.0, 0.001, 0.0];
    }
    f
}

fn material(alpha: f32) -> LowMaterialUniform {
    LowMaterialUniform {
        base_color: [0.0, 0.0, 0.0, alpha],
        emissive_cutoff: [EMISSIVE[0], EMISSIVE[1], EMISSIVE[2], 0.5],
        params: [0.0, 1.0, 1.0, 0.0],
        flags: [0.0; 4],
        water_deep: [0.1, 0.2, 0.3, 0.5],
    }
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

/// Instance rows: translate by `tx` in x, lightmap rect (1, 1, 0, 0).
fn instance(tx: f32) -> [f32; 16] {
    [
        1.0, 0.0, 0.0, tx, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 1.0, 1.0, 0.0, 0.0,
    ]
}

fn item(center: [f32; 3], class: LowDrawClass, pipeline: u32) -> LowDrawItem {
    LowDrawItem {
        center,
        radius: 1.0,
        class,
        pipeline,
        cull_distance: 0.0,
    }
}

/// A shadow-casting draw of `mesh` without a palette.
fn draw<'a>(
    mesh: LowMesh<'a>,
    item: LowDrawItem,
    instances: &'a wgpu::Buffer,
    count: u32,
    material: &'a wgpu::BindGroup,
) -> LowDraw<'a> {
    LowDraw {
        item,
        mesh,
        instances: instances.slice(..),
        instance_count: count,
        material,
        skin: None,
        casts_shadow: true,
    }
}

fn tone_mapped(alpha: f32, over: [f32; 3]) -> [f32; 3] {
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

fn at(px: &[[u8; 4]], x: u32, y: u32) -> [u8; 4] {
    px[(y * W + x) as usize]
}

/// Record and read back the frames of the suite; returns the Copy-post image for the
/// cross-backend comparison.
fn run_suite(gpu: &Gpu, webgl2: bool) -> Vec<[u8; 4]> {
    let caps = if webgl2 {
        WebCapabilities::from_adapter(WebBackend::WebGl2, &gpu.adapter).clamped_to_webgl2()
    } else {
        WebCapabilities::from_adapter(WebBackend::WebGpu, &gpu.adapter)
    };
    let scope = gpu.device.push_error_scope(wgpu::ErrorFilter::Validation);
    let pipelines = match LowPipelines::new(&gpu.device, &caps, COLOR, DEPTH) {
        Ok(p) => p,
        Err(err) => panic!("{}: the Low pipelines were refused: {err}", gpu.label),
    };
    let mut frame = LowFrame::new(
        &gpu.device,
        &gpu.queue,
        &pipelines,
        LowFrameConfig { shadow_size: 64 },
    );
    assert_eq!(frame.cascade_edge(), 64);
    let opaque = frame.material(
        &gpu.device,
        &pipelines,
        &material(1.0),
        &LowMaterialMaps::default(),
    );
    let glass = frame.material(
        &gpu.device,
        &pipelines,
        &material(0.5),
        &LowMaterialMaps::default(),
    );
    // Alpha 0.25 under the 0.5 cutoff: the alpha-tested card discards every texel, in the
    // forward pass and in the masked shadow pass.
    let cutout = frame.material(
        &gpu.device,
        &pipelines,
        &material(0.25),
        &LowMaterialMaps::default(),
    );
    let mut joints: LowSkinUniform = bytemuck::Zeroable::zeroed();
    // Identity rotation, moved 5 up: the skinned quad is drawn but lands off screen.
    joints
        .joints
        .fill([[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 5.0], [0.0, 0.0, 1.0, 0.0]]);
    let palette = LowSkinPalette::new(&gpu.device, &pipelines, &joints);
    let vertices = vertex_buffer(gpu, &bytes_f32(&quad_vertices()));
    let two = vertex_buffer(gpu, &bytes_f32(&[instance(0.0), instance(1.0)].concat()));
    let middle = vertex_buffer(gpu, &bytes_f32(&instance(0.5)));
    let mut skin_bytes = Vec::new();
    for _ in 0..6 {
        skin_bytes.extend_from_slice(&[0u8; 16]);
        skin_bytes.extend(bytes_f32(&[1.0, 0.0, 0.0, 0.0]));
    }
    let skin_vertices = vertex_buffer(gpu, &skin_bytes);
    let mesh = LowMesh {
        vertices: vertices.slice(..),
        indices: None,
        count: 6,
    };
    let skin = LowSkin {
        palette: palette.bind_group(),
        vertices: skin_vertices.slice(..),
    };
    let draws = [
        // 0: the two opaque squares.
        draw(
            mesh,
            item([0.0, 0.0, 0.5], LowDrawClass::Opaque, 0),
            &two,
            2,
            opaque.bind_group(),
        ),
        // 1: the half-transparent quad over the gap.
        draw(
            mesh,
            item([0.0, 0.0, 0.5], LowDrawClass::Transparent, 1),
            &middle,
            1,
            glass.bind_group(),
        ),
        // 2: outside the frustum.
        draw(
            mesh,
            item([10.0, 0.0, 0.5], LowDrawClass::Opaque, 0),
            &two,
            2,
            opaque.bind_group(),
        ),
        // 3: water carrying a palette: refused.
        LowDraw {
            skin: Some(skin),
            ..draw(
                mesh,
                item([0.0, 0.0, 0.5], LowDrawClass::Water, 2),
                &middle,
                1,
                glass.bind_group(),
            )
        },
        // 4: palette-skinned opaque: drawn (off screen) and cast (skinned shadow pipeline).
        LowDraw {
            skin: Some(skin),
            ..draw(
                mesh,
                item([0.0, 0.0, 0.5], LowDrawClass::Opaque, 3),
                &middle,
                1,
                opaque.bind_group(),
            )
        },
        // 5: an alpha-tested caster that cuts out completely: drawn and cast (masked shadow
        // pipeline), leaves no pixel.
        draw(
            mesh,
            item([0.0, 0.0, 0.5], LowDrawClass::Masked, 4),
            &middle,
            1,
            cutout.bind_group(),
        ),
        // 6: alpha-tested with a palette: refused in the forward pass, cast in the shadow pass
        // (`ShadowSkinnedMasked`, off-screen and fully cut out).
        LowDraw {
            skin: Some(skin),
            ..draw(
                mesh,
                item([0.0, 0.0, 0.5], LowDrawClass::Masked, 5),
                &middle,
                1,
                cutout.bind_group(),
            )
        },
    ];
    let color = target(
        gpu,
        COLOR,
        wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
    );
    let mut render = |shadows: bool, post: LowPost| -> (LowFrameStats, Vec<[u8; 4]>) {
        let uniform = frame_uniform(shadows);
        let mut enc = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        let view = LowView {
            frame: &uniform,
            draws: &draws,
            target: &color,
            clear: CLEAR,
            post,
        };
        let stats = match frame.record(&gpu.device, &gpu.queue, &mut enc, &pipelines, &view) {
            Ok(stats) => stats,
            Err(err) => panic!("{}: frame refused: {err}", gpu.label),
        };
        gpu.queue.submit([enc.finish()]);
        (stats, read(gpu, &color))
    };

    let (stats, copy) = render(false, LowPost::Copy);
    assert_eq!(
        stats,
        LowFrameStats {
            shadows: false,
            shadow_draws: [0, 0],
            shadow_palette_refused: 0,
            opaque_draws: 3,
            blended_draws: 1,
            instances: 5,
            frustum_culled: 1,
            distance_culled: 0,
            unbounded: 0,
            palette_refused: 2,
            post: Some(LowPipelineKind::Copy),
        },
        "{}",
        gpu.label
    );
    // Row 16 crosses the squares; columns: 4 square A only, 12 square A under the glass,
    // 16 the gap under the glass, 28 square B only, 31 clear.
    let solid = tone_mapped(1.0, [0.0; 3]);
    let row = 16;
    for (x, want, what) in [
        (4, solid, "square A"),
        (12, solid, "glass over square A (same color)"),
        (
            16,
            tone_mapped(0.5, [0.0, 0.0, 1.0]),
            "glass over the clear color",
        ),
        (28, solid, "square B"),
        (31, [0.0, 0.0, 1.0], "clear"),
    ] {
        let px = at(&copy, x, row);
        assert!(
            near(px, want, 2),
            "{}: {what} at ({x}, {row}): {px:?} vs {want:?}",
            gpu.label
        );
    }
    assert!(
        near(at(&copy, 16, 2), [0.0, 0.0, 1.0], 0),
        "{}: top row is clear",
        gpu.label
    );

    let (stats_none, direct) = render(false, LowPost::None);
    assert_eq!(stats_none.post, None);
    assert_eq!(direct, copy, "{}: the post copy is exact", gpu.label);

    let (stats_shadow, shadowed) = render(true, LowPost::Copy);
    assert!(stats_shadow.shadows, "{}", gpu.label);
    assert_eq!(
        stats_shadow.shadow_draws,
        [4, 4],
        "{}: the opaque, masked, skinned opaque and skinned masked casters per cascade (the culled draw is outside the identity cascades too)",
        gpu.label
    );
    assert_eq!(stats_shadow.shadow_palette_refused, 0, "{}", gpu.label);
    assert_eq!(stats_shadow.palette_refused, 2, "{}", gpu.label);
    assert_eq!(
        shadowed, copy,
        "{}: a dark sun leaves the image unchanged",
        gpu.label
    );

    let (stats_aa, aa) = render(
        false,
        LowPost::EdgeAa {
            threshold: 0.1,
            strength: 1.0,
        },
    );
    assert_eq!(stats_aa.post, Some(LowPipelineKind::EdgeAa));
    for (x, y) in [(4, 16), (28, 16), (16, 2), (31, 30)] {
        assert_eq!(
            at(&aa, x, y),
            at(&copy, x, y),
            "{}: flat pixel ({x}, {y})",
            gpu.label
        );
    }

    // Refusals record nothing.
    let mut enc = gpu
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    let wrong = target(
        gpu,
        wgpu::TextureFormat::Rgba16Float,
        wgpu::TextureUsages::RENDER_ATTACHMENT,
    );
    let unrenderable = target(gpu, COLOR, wgpu::TextureUsages::TEXTURE_BINDING);
    let uniform = frame_uniform(false);
    for (texture, code) in [
        (&wrong, "web_low_frame_target_format"),
        (&unrenderable, "web_low_frame_target_usage"),
    ] {
        let view = LowView {
            frame: &uniform,
            draws: &draws,
            target: texture,
            clear: CLEAR,
            post: LowPost::Copy,
        };
        match frame.record(&gpu.device, &gpu.queue, &mut enc, &pipelines, &view) {
            Ok(stats) => panic!("{}: {code} not refused: {stats:?}", gpu.label),
            Err(err) => assert_eq!(err.code, code, "{}", gpu.label),
        }
    }
    gpu.queue.submit([enc.finish()]);

    let error = regia_core::tasks::block_on(scope.pop());
    assert!(error.is_none(), "{}: validation error: {error:?}", gpu.label);
    copy
}

#[test]
fn web_low_frame_records_on_gl_under_webgl2_limits_and_matches_the_native_backend() {
    let _gpu_test_guard = GPU_TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let strict = std::env::var("REGIA_GPU_STRICT").is_ok_and(|v| v == "1");
    let Some(gl) = open(wgpu::Backends::GL, "gl webgl2 limits", true) else {
        assert!(
            !strict,
            "REGIA_GPU_STRICT=1 and no GL adapter/device with WebGL2 limits"
        );
        eprintln!("web_low_frame: no GL adapter with WebGL2 limits on this host; not run");
        return;
    };
    let info = gl.adapter.get_info();
    eprintln!("web_low_frame: GL adapter {} ({:?})", info.name, info.device_type);
    let gl_px = run_suite(&gl, true);
    let Some(native) = open(wgpu::Backends::PRIMARY, "native webgpu limits", false) else {
        assert!(!strict, "REGIA_GPU_STRICT=1 and no primary-backend adapter");
        eprintln!("web_low_frame: no primary-backend adapter; GL half only");
        return;
    };
    let info = native.adapter.get_info();
    eprintln!("web_low_frame: native adapter {} ({:?})", info.name, info.backend);
    let native_px = run_suite(&native, false);
    for (i, (a, b)) in gl_px.iter().zip(&native_px).enumerate() {
        let diff = (0..3)
            .map(|c| (i32::from(a[c]) - i32::from(b[c])).abs())
            .max()
            .unwrap_or(0);
        assert!(diff <= 2, "pixel {i}: GL {a:?} vs native {b:?}");
    }
}

/// Regression test for post alpha preservation: `fs_copy` and `fs_edge_aa` must keep scene alpha
/// on an alpha-0 clear and on premultiplied glass pixels.
fn run_alpha_post_suite(gpu: &Gpu, webgl2: bool) -> (Vec<[u8; 4]>, Vec<[u8; 4]>) {
    let caps = if webgl2 {
        WebCapabilities::from_adapter(WebBackend::WebGl2, &gpu.adapter).clamped_to_webgl2()
    } else {
        WebCapabilities::from_adapter(WebBackend::WebGpu, &gpu.adapter)
    };
    let scope = gpu.device.push_error_scope(wgpu::ErrorFilter::Validation);
    let pipelines = LowPipelines::new(&gpu.device, &caps, COLOR, DEPTH).expect("pipelines");
    let mut frame = LowFrame::new(
        &gpu.device,
        &gpu.queue,
        &pipelines,
        LowFrameConfig { shadow_size: 32 },
    );
    let opaque = frame.material(
        &gpu.device,
        &pipelines,
        &material(1.0),
        &LowMaterialMaps::default(),
    );
    let glass = frame.material(
        &gpu.device,
        &pipelines,
        &material(0.5),
        &LowMaterialMaps::default(),
    );
    let vertices = vertex_buffer(gpu, &bytes_f32(&quad_vertices()));
    let left_inst = vertex_buffer(gpu, &bytes_f32(&instance(0.0)));
    let middle_inst = vertex_buffer(gpu, &bytes_f32(&instance(0.5)));
    let mesh = LowMesh {
        vertices: vertices.slice(..),
        indices: None,
        count: 6,
    };
    let draws = [
        draw(
            mesh,
            item([0.0, 0.0, 0.5], LowDrawClass::Opaque, 0),
            &left_inst,
            1,
            opaque.bind_group(),
        ),
        draw(
            mesh,
            item([0.0, 0.0, 0.5], LowDrawClass::Transparent, 1),
            &middle_inst,
            1,
            glass.bind_group(),
        ),
    ];
    let color = target(
        gpu,
        COLOR,
        wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
    );
    let uniform = frame_uniform(false);
    let mut render = |post: LowPost| -> Vec<[u8; 4]> {
        let mut enc = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        let view = LowView {
            frame: &uniform,
            draws: &draws,
            target: &color,
            clear: wgpu::Color::TRANSPARENT,
            post,
        };
        frame
            .record(&gpu.device, &gpu.queue, &mut enc, &pipelines, &view)
            .expect("record");
        gpu.queue.submit([enc.finish()]);
        read(gpu, &color)
    };

    let direct = render(LowPost::None);
    let copy = render(LowPost::Copy);
    let aa = render(LowPost::EdgeAa {
        threshold: 0.1,
        strength: 1.0,
    });

    // Clear pixels must remain alpha 0; glass over clear keeps alpha ~0.5 (128); opaque keeps 255.
    assert_eq!(at(&direct, 31, 16), [0, 0, 0, 0], "{}: direct clear", gpu.label);
    assert_eq!(
        at(&direct, 16, 2),
        [0, 0, 0, 0],
        "{}: direct top clear",
        gpu.label
    );
    assert!(
        (i32::from(at(&direct, 16, 16)[3]) - 128).abs() <= 2,
        "{}: direct glass alpha {:?}",
        gpu.label,
        at(&direct, 16, 16)
    );
    assert_eq!(at(&direct, 4, 16)[3], 255, "{}: direct opaque alpha", gpu.label);

    assert_eq!(
        copy, direct,
        "{}: LowPost::Copy must preserve full RGBA including alpha 0 clear and glass alpha",
        gpu.label
    );

    assert_eq!(
        at(&aa, 31, 16),
        [0, 0, 0, 0],
        "{}: EdgeAa clear pixel must keep alpha 0",
        gpu.label
    );
    assert_eq!(
        at(&aa, 16, 2),
        [0, 0, 0, 0],
        "{}: EdgeAa top clear pixel must keep alpha 0",
        gpu.label
    );
    assert_eq!(
        at(&aa, 16, 16),
        at(&direct, 16, 16),
        "{}: EdgeAa flat glass pixel must keep its premultiplied alpha",
        gpu.label
    );
    assert_eq!(
        at(&aa, 4, 16)[3],
        255,
        "{}: EdgeAa flat opaque pixel keeps alpha 255",
        gpu.label
    );
    for (i, px) in aa.iter().enumerate() {
        let max_rgb = px[0].max(px[1]).max(px[2]);
        assert!(
            max_rgb <= px[3].saturating_add(1),
            "{}: EdgeAa pixel {i} broke premultiplied alpha: {px:?}",
            gpu.label
        );
    }

    let error = regia_core::tasks::block_on(scope.pop());
    assert!(error.is_none(), "{}: validation error: {error:?}", gpu.label);
    (copy, aa)
}

#[test]
fn web_low_post_preserves_scene_alpha_for_transparent_clear_and_glass() {
    let _gpu_test_guard = GPU_TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let strict = std::env::var("REGIA_GPU_STRICT").is_ok_and(|v| v == "1");
    let Some(gl) = open(wgpu::Backends::GL, "gl alpha post", true) else {
        assert!(
            !strict,
            "REGIA_GPU_STRICT=1 and no GL adapter/device with WebGL2 limits"
        );
        return;
    };
    let (gl_copy, gl_aa) = run_alpha_post_suite(&gl, true);
    let Some(native) = open(wgpu::Backends::PRIMARY, "native alpha post", false) else {
        assert!(!strict, "REGIA_GPU_STRICT=1 and no primary-backend adapter");
        return;
    };
    let (nat_copy, nat_aa) = run_alpha_post_suite(&native, false);
    for (label, lhs, rhs) in [("copy", &gl_copy, &nat_copy), ("edge_aa", &gl_aa, &nat_aa)] {
        for (i, (a, b)) in lhs.iter().zip(rhs).enumerate() {
            let diff = (0..4)
                .map(|c| (i32::from(a[c]) - i32::from(b[c])).abs())
                .max()
                .unwrap_or(0);
            assert!(diff <= 2, "{label} pixel {i}: GL {a:?} vs native {b:?}");
        }
    }
}

fn quad_rect(x0: f32, x1: f32, y0: f32, y1: f32, z: f32, nz: f32) -> Vec<f32> {
    let corners = [(x0, y0), (x1, y0), (x1, y1), (x0, y0), (x1, y1), (x0, y1)];
    let mut v = Vec::new();
    for (x, y) in corners {
        v.extend_from_slice(&[x, y, z, 0.0, 0.0, nz, 1.0, 0.0, 0.0, 1.0, 0.5, 0.5, 0.5, 0.5]);
    }
    v
}

/// Lit receiver under three shadow casters: a kept masked caster (casts shadow), a discarded
/// masked caster (stays lit), and a palette-skinned opaque caster with non-unit weights (casts
/// shadow at its normalized skinned pose).
fn run_lit_shadow_suite(gpu: &Gpu, webgl2: bool) -> Vec<[u8; 4]> {
    let caps = if webgl2 {
        WebCapabilities::from_adapter(WebBackend::WebGl2, &gpu.adapter).clamped_to_webgl2()
    } else {
        WebCapabilities::from_adapter(WebBackend::WebGpu, &gpu.adapter)
    };
    let scope = gpu.device.push_error_scope(wgpu::ErrorFilter::Validation);
    let pipelines = LowPipelines::new(&gpu.device, &caps, COLOR, DEPTH).expect("pipelines");
    let mut frame = LowFrame::new(
        &gpu.device,
        &gpu.queue,
        &pipelines,
        LowFrameConfig { shadow_size: 64 },
    );
    let receiver_mat = frame.material(
        &gpu.device,
        &pipelines,
        &LowMaterialUniform {
            base_color: [1.0, 1.0, 1.0, 1.0],
            emissive_cutoff: [0.0, 0.0, 0.0, 0.5],
            params: [0.0, 1.0, 1.0, 0.0],
            flags: [0.0; 4],
            water_deep: [0.0; 4],
        },
        &LowMaterialMaps::default(),
    );
    let kept_mask_mat = frame.material(
        &gpu.device,
        &pipelines,
        &LowMaterialUniform {
            base_color: [1.0, 1.0, 1.0, 0.8],
            emissive_cutoff: [0.0, 0.0, 0.0, 0.5],
            params: [0.0, 1.0, 1.0, 0.0],
            flags: [0.0; 4],
            water_deep: [0.0; 4],
        },
        &LowMaterialMaps::default(),
    );
    let discarded_mask_mat = frame.material(
        &gpu.device,
        &pipelines,
        &LowMaterialUniform {
            base_color: [1.0, 1.0, 1.0, 0.2],
            emissive_cutoff: [0.0, 0.0, 0.0, 0.5],
            params: [0.0, 1.0, 1.0, 0.0],
            flags: [0.0; 4],
            water_deep: [0.0; 4],
        },
        &LowMaterialMaps::default(),
    );

    let receiver_vb = vertex_buffer(gpu, &bytes_f32(&quad_rect(-0.9, 0.9, -0.5, 0.5, 0.7, -1.0)));
    // Casters sit at y in [1.5, 2.5], z = 0.3: outside the main view frustum, sheared into y in
    // [-0.5, 0.5] in cascade 0 so they shadow the receiver without covering it in the main camera.
    let left_caster_vb = vertex_buffer(gpu, &bytes_f32(&quad_rect(-0.85, -0.35, 1.5, 2.5, 0.3, -1.0)));
    let mid_caster_vb = vertex_buffer(gpu, &bytes_f32(&quad_rect(-0.25, 0.25, 1.5, 2.5, 0.3, -1.0)));
    let inst_zero = vertex_buffer(gpu, &bytes_f32(&instance(0.0)));

    // Skinned caster starts over the middle band [-0.25, 0.25]; joints 0 & 1 both translate +0.6
    // in x with non-unit weights [0.25, 0.25, 0, 0], moving its shadow onto the right band
    // [+0.35, +0.85] once `blend_skin` normalizes weights.
    let mut joints: LowSkinUniform = bytemuck::Zeroable::zeroed();
    joints
        .joints
        .fill([[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0]]);
    joints.joints[0][0][3] = 0.6;
    joints.joints[1][0][3] = 0.6;
    let palette = LowSkinPalette::new(&gpu.device, &pipelines, &joints);
    let mut skin_bytes = Vec::new();
    for _ in 0..6 {
        for j in [0u32, 1, 0, 0] {
            skin_bytes.extend_from_slice(&j.to_le_bytes());
        }
        skin_bytes.extend(bytes_f32(&[0.25, 0.25, 0.0, 0.0]));
    }
    let skin_vb = vertex_buffer(gpu, &skin_bytes);
    let skin = LowSkin {
        palette: palette.bind_group(),
        vertices: skin_vb.slice(..),
    };

    let identity = [
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
        [0.0, 0.0, 0.0, 1.0],
    ];
    // Column-major shear: clip.y = y + 5*z - 3.5 -> z=0.7 keeps y unchanged, z=0.3 shifts y by -2.
    let shear_cascade = [
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 5.0, 1.0, 0.0],
        [0.0, -3.5, 0.0, 1.0],
    ];
    let mut uniform: LowFrameUniform = bytemuck::Zeroable::zeroed();
    uniform.view_proj = identity;
    uniform.sun_dir_count = [0.0, 0.0, -1.0, 0.0];
    uniform.sun_color_exposure = [
        std::f32::consts::PI,
        std::f32::consts::PI,
        std::f32::consts::PI,
        1.0,
    ];
    uniform.cascade_view_proj = [shear_cascade, shear_cascade];
    uniform.cascade_params = [50.0, 100.0, 0.001, 0.0];
    uniform.fog_height_output = [0.0, 1.0, 1.0e4, 0.0];

    let draws = [
        LowDraw {
            item: item([0.0, 0.0, 0.7], LowDrawClass::Opaque, 0),
            mesh: LowMesh {
                vertices: receiver_vb.slice(..),
                indices: None,
                count: 6,
            },
            instances: inst_zero.slice(..),
            instance_count: 1,
            material: receiver_mat.bind_group(),
            skin: None,
            casts_shadow: false,
        },
        LowDraw {
            item: LowDrawItem {
                radius: 0.6,
                ..item([-0.6, 2.0, 0.3], LowDrawClass::Masked, 1)
            },
            mesh: LowMesh {
                vertices: left_caster_vb.slice(..),
                indices: None,
                count: 6,
            },
            instances: inst_zero.slice(..),
            instance_count: 1,
            material: kept_mask_mat.bind_group(),
            skin: None,
            casts_shadow: true,
        },
        LowDraw {
            item: LowDrawItem {
                radius: 0.6,
                ..item([0.0, 2.0, 0.3], LowDrawClass::Masked, 2)
            },
            mesh: LowMesh {
                vertices: mid_caster_vb.slice(..),
                indices: None,
                count: 6,
            },
            instances: inst_zero.slice(..),
            instance_count: 1,
            material: discarded_mask_mat.bind_group(),
            skin: None,
            casts_shadow: true,
        },
        LowDraw {
            item: LowDrawItem {
                radius: 0.6,
                ..item([0.6, 2.0, 0.3], LowDrawClass::Opaque, 3)
            },
            mesh: LowMesh {
                vertices: mid_caster_vb.slice(..),
                indices: None,
                count: 6,
            },
            instances: inst_zero.slice(..),
            instance_count: 1,
            material: receiver_mat.bind_group(),
            skin: Some(skin),
            casts_shadow: true,
        },
    ];

    let color = target(
        gpu,
        COLOR,
        wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
    );
    let mut enc = gpu
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    let view = LowView {
        frame: &uniform,
        draws: &draws,
        target: &color,
        clear: CLEAR,
        post: LowPost::Copy,
    };
    let stats = frame
        .record(&gpu.device, &gpu.queue, &mut enc, &pipelines, &view)
        .expect("record");
    gpu.queue.submit([enc.finish()]);
    assert!(stats.shadows, "{}", gpu.label);
    assert_eq!(stats.shadow_draws, [3, 3], "{}", gpu.label);
    assert_eq!(stats.opaque_draws, 1, "only receiver is inside the main frustum");

    let px = read(gpu, &color);
    let under_kept_mask = at(&px, 6, 16);
    let under_discarded_mask = at(&px, 16, 16);
    let under_skinned_caster = at(&px, 25, 16);
    assert!(
        under_kept_mask[0] <= 5 && under_kept_mask[1] <= 5 && under_kept_mask[2] <= 5,
        "{}: receiver under kept masked caster must be shadowed, got {under_kept_mask:?}",
        gpu.label
    );
    assert!(
        under_discarded_mask[0] >= 100 && under_discarded_mask[1] >= 100 && under_discarded_mask[2] >= 100,
        "{}: receiver under discarded masked caster must stay lit, got {under_discarded_mask:?}",
        gpu.label
    );
    assert!(
        under_skinned_caster[0] <= 5 && under_skinned_caster[1] <= 5 && under_skinned_caster[2] <= 5,
        "{}: receiver under palette-skinned caster must be shadowed at normalized pose, got {under_skinned_caster:?}",
        gpu.label
    );
    let error = regia_core::tasks::block_on(scope.pop());
    assert!(error.is_none(), "{}: validation error: {error:?}", gpu.label);
    px
}

#[test]
fn web_low_frame_shadows_distinguish_kept_discarded_and_skinned_casters() {
    let _gpu_test_guard = GPU_TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let strict = std::env::var("REGIA_GPU_STRICT").is_ok_and(|v| v == "1");
    let Some(gl) = open(wgpu::Backends::GL, "gl lit shadows", true) else {
        assert!(
            !strict,
            "REGIA_GPU_STRICT=1 and no GL adapter/device with WebGL2 limits"
        );
        return;
    };
    let gl_px = run_lit_shadow_suite(&gl, true);
    let Some(native) = open(wgpu::Backends::PRIMARY, "native lit shadows", false) else {
        assert!(!strict, "REGIA_GPU_STRICT=1 and no primary-backend adapter");
        return;
    };
    let nat_px = run_lit_shadow_suite(&native, false);
    for (i, (a, b)) in gl_px.iter().zip(&nat_px).enumerate() {
        let diff = (0..4)
            .map(|c| (i32::from(a[c]) - i32::from(b[c])).abs())
            .max()
            .unwrap_or(0);
        assert!(diff <= 2, "lit shadow pixel {i}: GL {a:?} vs native {b:?}");
    }
}

fn quad_rect_uv(x0: f32, x1: f32, y0: f32, y1: f32, z: f32, nz: f32) -> Vec<f32> {
    let corners = [
        (x0, y0, 0.0, 0.0),
        (x1, y0, 1.0, 0.0),
        (x1, y1, 1.0, 1.0),
        (x0, y0, 0.0, 0.0),
        (x1, y1, 1.0, 1.0),
        (x0, y1, 0.0, 1.0),
    ];
    let mut v = Vec::new();
    for (x, y, u, w) in corners {
        v.extend_from_slice(&[x, y, z, 0.0, 0.0, nz, 1.0, 0.0, 0.0, 1.0, u, w, u, w]);
    }
    v
}

fn skin_stream_bytes(joints: [u32; 4], weights: [f32; 4]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for _ in 0..6 {
        for j in joints {
            bytes.extend_from_slice(&j.to_le_bytes());
        }
        bytes.extend(bytes_f32(&weights));
    }
    bytes
}

fn half_cutout_texture(gpu: &Gpu) -> (wgpu::TextureView, wgpu::Sampler) {
    let tex = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("kib half cutout"),
        size: wgpu::Extent3d {
            width: 4,
            height: 1,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: COLOR,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    // Left half opaque (alpha 255), right half cut out (alpha 0).
    let texels: [u8; 16] = [
        255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 255, 255, 255, 0,
    ];
    gpu.queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: &tex,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        &texels,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(16),
            rows_per_image: Some(1),
        },
        wgpu::Extent3d {
            width: 4,
            height: 1,
            depth_or_array_layers: 1,
        },
    );
    let sampler = gpu.device.create_sampler(&wgpu::SamplerDescriptor {
        label: Some("kib nearest clamp"),
        mag_filter: wgpu::FilterMode::Nearest,
        min_filter: wgpu::FilterMode::Nearest,
        ..Default::default()
    });
    (tex.create_view(&wgpu::TextureViewDescriptor::default()), sampler)
}

fn identity_joints() -> LowSkinUniform {
    let mut joints: LowSkinUniform = bytemuck::Zeroable::zeroed();
    joints
        .joints
        .fill([[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0]]);
    joints
}

fn lit_cascade_frame(cascade1_x_offset: f32) -> LowFrameUniform {
    let identity = [
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
        [0.0, 0.0, 0.0, 1.0],
    ];
    let shear_cascade0 = [
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 5.0, 1.0, 0.0],
        [0.0, -3.5, 0.0, 1.0],
    ];
    let mut shear_cascade1 = shear_cascade0;
    shear_cascade1[3][0] = cascade1_x_offset;
    let mut uniform: LowFrameUniform = bytemuck::Zeroable::zeroed();
    uniform.view_proj = identity;
    uniform.sun_dir_count = [0.0, 0.0, -1.0, 0.0];
    uniform.sun_color_exposure = [
        std::f32::consts::PI,
        std::f32::consts::PI,
        std::f32::consts::PI,
        1.0,
    ];
    uniform.cascade_view_proj = [shear_cascade0, shear_cascade1];
    uniform.cascade_params = [50.0, 100.0, 0.001, 0.0];
    uniform.fog_height_output = [0.0, 1.0, 1.0e4, 0.0];
    uniform
}

fn assert_dark(px: [u8; 4], label: &str, what: &str) {
    assert!(
        px[0] <= 5 && px[1] <= 5 && px[2] <= 5,
        "{label}: {what} must be shadowed, got {px:?}"
    );
}

fn assert_lit(px: [u8; 4], label: &str, what: &str) {
    assert!(
        px[0] >= 100 && px[1] >= 100 && px[2] >= 100,
        "{label}: {what} must stay lit, got {px:?}"
    );
}

/// Regression suite for KIF-2478: alpha-tested palette-skinned casters draw into the Low shadow
/// atlas, animated silhouettes and texture cutouts follow the normalized palette pose, out-of-range
/// joints and zero weights fall back to the static bind pose, and both palette-skinned and static
/// CPU-skinned fallback casters respect cascade frustum and unbounded-sphere rules.
fn run_kib_masked_skinned_shadow_suite(gpu: &Gpu, webgl2: bool) -> Vec<[u8; 4]> {
    let caps = if webgl2 {
        WebCapabilities::from_adapter(WebBackend::WebGl2, &gpu.adapter).clamped_to_webgl2()
    } else {
        WebCapabilities::from_adapter(WebBackend::WebGpu, &gpu.adapter)
    };
    let scope = gpu.device.push_error_scope(wgpu::ErrorFilter::Validation);
    let pipelines = LowPipelines::new(&gpu.device, &caps, COLOR, DEPTH).expect("pipelines");
    let mut frame = LowFrame::new(
        &gpu.device,
        &gpu.queue,
        &pipelines,
        LowFrameConfig { shadow_size: 64 },
    );
    let receiver_mat = frame.material(
        &gpu.device,
        &pipelines,
        &LowMaterialUniform {
            base_color: [1.0, 1.0, 1.0, 1.0],
            emissive_cutoff: [0.0, 0.0, 0.0, 0.5],
            params: [0.0, 1.0, 1.0, 0.0],
            flags: [0.0; 4],
            water_deep: [0.0; 4],
        },
        &LowMaterialMaps::default(),
    );
    let (cutout_view, cutout_sampler) = half_cutout_texture(gpu);
    let masked_mat = frame.material(
        &gpu.device,
        &pipelines,
        &LowMaterialUniform {
            base_color: [1.0, 1.0, 1.0, 1.0],
            emissive_cutoff: [0.0, 0.0, 0.0, 0.5],
            params: [0.0, 1.0, 1.0, 0.0],
            flags: [0.0; 4],
            water_deep: [0.0; 4],
        },
        &LowMaterialMaps {
            base_color: Some(&cutout_view),
            sampler: Some(&cutout_sampler),
            ..LowMaterialMaps::default()
        },
    );

    let receiver_vb = vertex_buffer(gpu, &bytes_f32(&quad_rect_uv(-0.9, 0.9, -0.5, 0.5, 0.7, -1.0)));
    // Centered bind-pose quad: [-0.28, +0.28] x [1.5, 2.5], z = 0.3 (outside main view frustum).
    let caster_verts = quad_rect_uv(-0.28, 0.28, 1.5, 2.5, 0.3, -1.0);
    let caster_vb = vertex_buffer(gpu, &bytes_f32(&caster_verts));
    let inst_zero = vertex_buffer(gpu, &bytes_f32(&instance(0.0)));

    // 1. Pose 1: joints 0 & 1 translate -0.56 in x with non-unit weights [0.25, 0.25, 0, 0].
    let mut pose1 = identity_joints();
    pose1.joints[0][0][3] = -0.56;
    pose1.joints[1][0][3] = -0.56;
    let palette = LowSkinPalette::new(&gpu.device, &pipelines, &pose1);
    let skin_pose1_vb = vertex_buffer(gpu, &skin_stream_bytes([0, 1, 0, 0], [0.25, 0.25, 0.0, 0.0]));
    // Joint 63 (upper palette bound) with an ignored OOB joint 64 at weight 0.0.
    let skin_pose2_vb = vertex_buffer(
        gpu,
        &skin_stream_bytes([MAX_LOW_JOINTS - 1, MAX_LOW_JOINTS, 0, 0], [0.4, 0.0, 0.0, 0.0]),
    );
    // Out-of-bounds joint 64 with positive weight: must fall back to static bind pose.
    let skin_oob_vb = vertex_buffer(
        gpu,
        &skin_stream_bytes([MAX_LOW_JOINTS, 0, 0, 0], [1.0, 0.0, 0.0, 0.0]),
    );
    // Zero weights: must fall back to static bind pose.
    let skin_zero_vb = vertex_buffer(gpu, &skin_stream_bytes([0, 1, 0, 0], [0.0, 0.0, 0.0, 0.0]));

    let receiver_draw = LowDraw {
        item: item([0.0, 0.0, 0.7], LowDrawClass::Opaque, 0),
        mesh: LowMesh {
            vertices: receiver_vb.slice(..),
            indices: None,
            count: 6,
        },
        instances: inst_zero.slice(..),
        instance_count: 1,
        material: receiver_mat.bind_group(),
        skin: None,
        casts_shadow: false,
    };
    let color = target(
        gpu,
        COLOR,
        wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
    );
    let mut record = |uniform: &LowFrameUniform, caster: LowDraw<'_>| -> (LowFrameStats, Vec<[u8; 4]>) {
        let draws = [receiver_draw, caster];
        let mut enc = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        let view = LowView {
            frame: uniform,
            draws: &draws,
            target: &color,
            clear: CLEAR,
            post: LowPost::Copy,
        };
        let stats = frame
            .record(&gpu.device, &gpu.queue, &mut enc, &pipelines, &view)
            .expect("record");
        gpu.queue.submit([enc.finish()]);
        (stats, read(gpu, &color))
    };

    // --- Case A: Pose 1 animated cutout silhouette ---
    let uniform_both = lit_cascade_frame(0.0);
    let (stats_p1, px_p1) = record(
        &uniform_both,
        LowDraw {
            item: LowDrawItem {
                radius: 0.6,
                ..item([-0.56, 2.0, 0.3], LowDrawClass::Masked, 1)
            },
            mesh: LowMesh {
                vertices: caster_vb.slice(..),
                indices: None,
                count: 6,
            },
            instances: inst_zero.slice(..),
            instance_count: 1,
            material: masked_mat.bind_group(),
            skin: Some(LowSkin {
                palette: palette.bind_group(),
                vertices: skin_pose1_vb.slice(..),
            }),
            casts_shadow: true,
        },
    );
    assert_eq!(
        stats_p1.shadow_draws,
        [1, 1],
        "{}: pose 1 shadow draws",
        gpu.label
    );
    assert_eq!(
        stats_p1.shadow_palette_refused, 0,
        "{}: pose 1 not refused",
        gpu.label
    );
    // Pose 1 footprint: [-0.84, -0.28] -> opaque x=5, cutout x=9; bind pose x=13 lit; pose 2 x=22 lit.
    assert_dark(at(&px_p1, 5, 16), gpu.label, "pose 1 opaque half");
    assert_lit(at(&px_p1, 9, 16), gpu.label, "pose 1 cutout half");
    assert_lit(at(&px_p1, 13, 16), gpu.label, "pose 1 leaves bind pose lit");
    assert_lit(at(&px_p1, 22, 16), gpu.label, "pose 1 leaves pose 2 band lit");

    // --- Case B: Pose 2 animated move using upper-bound joint 63 (+0.56 in x) ---
    let mut pose2 = identity_joints();
    pose2.joints[0][0][3] = -0.56;
    pose2.joints[(MAX_LOW_JOINTS - 1) as usize][0][3] = 0.56;
    palette.write(&gpu.queue, &pose2);
    let (stats_p2, px_p2) = record(
        &uniform_both,
        LowDraw {
            item: LowDrawItem {
                radius: 0.6,
                ..item([0.56, 2.0, 0.3], LowDrawClass::Masked, 1)
            },
            mesh: LowMesh {
                vertices: caster_vb.slice(..),
                indices: None,
                count: 6,
            },
            instances: inst_zero.slice(..),
            instance_count: 1,
            material: masked_mat.bind_group(),
            skin: Some(LowSkin {
                palette: palette.bind_group(),
                vertices: skin_pose2_vb.slice(..),
            }),
            casts_shadow: true,
        },
    );
    assert_eq!(
        stats_p2.shadow_draws,
        [1, 1],
        "{}: pose 2 shadow draws",
        gpu.label
    );
    assert_eq!(
        stats_p2.shadow_palette_refused, 0,
        "{}: pose 2 not refused",
        gpu.label
    );
    // Pose 2 footprint: [+0.28, +0.84] -> opaque x=22, cutout x=27; pose 1 x=5 and bind x=13 lit.
    assert_lit(at(&px_p2, 5, 16), gpu.label, "pose 2 clears old pose 1 band");
    assert_lit(at(&px_p2, 13, 16), gpu.label, "pose 2 leaves bind pose lit");
    assert_dark(at(&px_p2, 22, 16), gpu.label, "pose 2 joint-63 opaque half");
    assert_lit(at(&px_p2, 27, 16), gpu.label, "pose 2 joint-63 cutout half");

    // --- Case C: Static bind-pose fallback on OOB joint 64 and zero weights ---
    for (tag, vb) in [("oob joint 64", &skin_oob_vb), ("zero weights", &skin_zero_vb)] {
        let (stats_fb, px_fb) = record(
            &uniform_both,
            LowDraw {
                item: LowDrawItem {
                    radius: 0.6,
                    ..item([0.0, 2.0, 0.3], LowDrawClass::Masked, 1)
                },
                mesh: LowMesh {
                    vertices: caster_vb.slice(..),
                    indices: None,
                    count: 6,
                },
                instances: inst_zero.slice(..),
                instance_count: 1,
                material: masked_mat.bind_group(),
                skin: Some(LowSkin {
                    palette: palette.bind_group(),
                    vertices: vb.slice(..),
                }),
                casts_shadow: true,
            },
        );
        assert_eq!(stats_fb.shadow_draws, [1, 1], "{}: {tag}", gpu.label);
        assert_eq!(stats_fb.shadow_palette_refused, 0, "{}: {tag}", gpu.label);
        assert_dark(
            at(&px_fb, 13, 16),
            gpu.label,
            &format!("{tag} bind-pose opaque half"),
        );
        assert_lit(
            at(&px_fb, 18, 16),
            gpu.label,
            &format!("{tag} bind-pose cutout half"),
        );
        assert_lit(
            at(&px_fb, 5, 16),
            gpu.label,
            &format!("{tag} does not read joint 0"),
        );
        assert_lit(
            at(&px_fb, 22, 16),
            gpu.label,
            &format!("{tag} does not clamp to joint 63"),
        );
    }

    // --- Case D: Static CPU-skinned fallback matches palette pose & both respect cascade bounds ---
    let (bind_chunks, _) = caster_verts.as_chunks::<14>();
    let bind_positions: Vec<[f32; 3]> = bind_chunks.iter().map(|v| [v[0], v[1], v[2]]).collect();
    let cpu_positions = cpu_skin_positions(
        &bind_positions,
        &[[(MAX_LOW_JOINTS - 1) as u16, 0, 0, 0]; 6],
        &[[20_000, 0, 0, 0]; 6],
        &pose2.joints,
    );
    let mut cpu_verts = caster_verts.clone();
    for (i, pos) in cpu_positions.iter().enumerate() {
        cpu_verts[i * 14] = pos[0];
        cpu_verts[i * 14 + 1] = pos[1];
        cpu_verts[i * 14 + 2] = pos[2];
    }
    let cpu_caster_vb = vertex_buffer(gpu, &bytes_f32(&cpu_verts));

    // Cascade 1 shifted far away (+20 in x): finite sphere hits cascade 0 only ([1, 0]).
    let uniform_c0_only = lit_cascade_frame(20.0);
    let (stats_pal_c0, px_pal_c0) = record(
        &uniform_c0_only,
        LowDraw {
            item: LowDrawItem {
                radius: 0.6,
                ..item([0.56, 2.0, 0.3], LowDrawClass::Masked, 1)
            },
            mesh: LowMesh {
                vertices: caster_vb.slice(..),
                indices: None,
                count: 6,
            },
            instances: inst_zero.slice(..),
            instance_count: 1,
            material: masked_mat.bind_group(),
            skin: Some(LowSkin {
                palette: palette.bind_group(),
                vertices: skin_pose2_vb.slice(..),
            }),
            casts_shadow: true,
        },
    );
    let (stats_cpu_c0, px_cpu_c0) = record(
        &uniform_c0_only,
        LowDraw {
            item: LowDrawItem {
                radius: 0.6,
                ..item([0.56, 2.0, 0.3], LowDrawClass::Masked, 1)
            },
            mesh: LowMesh {
                vertices: cpu_caster_vb.slice(..),
                indices: None,
                count: 6,
            },
            instances: inst_zero.slice(..),
            instance_count: 1,
            material: masked_mat.bind_group(),
            skin: None,
            casts_shadow: true,
        },
    );
    assert_eq!(
        stats_pal_c0.shadow_draws,
        [1, 0],
        "{}: palette respects cascade 1 cull",
        gpu.label
    );
    assert_eq!(
        stats_cpu_c0.shadow_draws,
        [1, 0],
        "{}: static fallback respects cascade 1 cull",
        gpu.label
    );
    assert_eq!(
        px_pal_c0, px_cpu_c0,
        "{}: palette-skinned shadow must match CPU-skinned static fallback",
        gpu.label
    );

    // Finite sphere outside both cascades: culled in both paths ([0, 0]), receiver stays lit.
    for (tag, skin_opt, vb) in [
        (
            "palette culled",
            Some(LowSkin {
                palette: palette.bind_group(),
                vertices: skin_pose2_vb.slice(..),
            }),
            &caster_vb,
        ),
        ("static fallback culled", None, &cpu_caster_vb),
    ] {
        let (stats_out, px_out) = record(
            &uniform_both,
            LowDraw {
                item: LowDrawItem {
                    radius: 0.6,
                    ..item([10.0, 2.0, 0.3], LowDrawClass::Masked, 1)
                },
                mesh: LowMesh {
                    vertices: vb.slice(..),
                    indices: None,
                    count: 6,
                },
                instances: inst_zero.slice(..),
                instance_count: 1,
                material: masked_mat.bind_group(),
                skin: skin_opt,
                casts_shadow: true,
            },
        );
        assert_eq!(stats_out.shadow_draws, [0, 0], "{}: {tag}", gpu.label);
        assert_lit(
            at(&px_out, 22, 16),
            gpu.label,
            &format!("{tag} leaves receiver lit"),
        );
    }

    // Non-finite or negative radius bounds are treated as unbounded (never silently culled).
    for (tag, center, radius) in [
        ("nan bounds", [f32::NAN, 2.0, 0.3], 0.6),
        ("negative radius", [10.0, 2.0, 0.3], -1.0),
    ] {
        let (stats_unb, px_unb) = record(
            &uniform_both,
            LowDraw {
                item: LowDrawItem {
                    center,
                    radius,
                    class: LowDrawClass::Masked,
                    pipeline: 1,
                    cull_distance: 0.0,
                },
                mesh: LowMesh {
                    vertices: caster_vb.slice(..),
                    indices: None,
                    count: 6,
                },
                instances: inst_zero.slice(..),
                instance_count: 1,
                material: masked_mat.bind_group(),
                skin: Some(LowSkin {
                    palette: palette.bind_group(),
                    vertices: skin_pose2_vb.slice(..),
                }),
                casts_shadow: true,
            },
        );
        assert_eq!(stats_unb.shadow_draws, [1, 1], "{}: {tag}", gpu.label);
        assert_dark(at(&px_unb, 22, 16), gpu.label, &format!("{tag} casts shadow"));
    }

    // Refusal: casts_shadow = false casts nothing and is not counted as refused.
    let (stats_off, px_off) = record(
        &uniform_both,
        LowDraw {
            item: LowDrawItem {
                radius: 0.6,
                ..item([0.56, 2.0, 0.3], LowDrawClass::Masked, 1)
            },
            mesh: LowMesh {
                vertices: caster_vb.slice(..),
                indices: None,
                count: 6,
            },
            instances: inst_zero.slice(..),
            instance_count: 1,
            material: masked_mat.bind_group(),
            skin: Some(LowSkin {
                palette: palette.bind_group(),
                vertices: skin_pose2_vb.slice(..),
            }),
            casts_shadow: false,
        },
    );
    assert_eq!(
        stats_off.shadow_draws,
        [0, 0],
        "{}: casts_shadow=false",
        gpu.label
    );
    assert_eq!(
        stats_off.shadow_palette_refused, 0,
        "{}: casts_shadow=false",
        gpu.label
    );
    assert_lit(
        at(&px_off, 22, 16),
        gpu.label,
        "casts_shadow=false leaves receiver lit",
    );

    let error = regia_core::tasks::block_on(scope.pop());
    assert!(error.is_none(), "{}: validation error: {error:?}", gpu.label);
    px_p2
}

#[test]
fn kib_web_low_skin_shadows_casts_animated_cutout_and_respects_bounds() {
    let _gpu_test_guard = GPU_TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let strict = std::env::var("REGIA_GPU_STRICT").is_ok_and(|v| v == "1");
    let Some(gl) = open(wgpu::Backends::GL, "gl kib masked skin shadow", true) else {
        assert!(
            !strict,
            "REGIA_GPU_STRICT=1 and no GL adapter/device with WebGL2 limits"
        );
        return;
    };
    let gl_px = run_kib_masked_skinned_shadow_suite(&gl, true);
    let Some(native) = open(wgpu::Backends::PRIMARY, "native kib masked skin shadow", false) else {
        assert!(!strict, "REGIA_GPU_STRICT=1 and no primary-backend adapter");
        return;
    };
    let nat_px = run_kib_masked_skinned_shadow_suite(&native, false);
    for (i, (a, b)) in gl_px.iter().zip(&nat_px).enumerate() {
        let diff = (0..4)
            .map(|c| (i32::from(a[c]) - i32::from(b[c])).abs())
            .max()
            .unwrap_or(0);
        assert!(diff <= 2, "kib shadow pixel {i}: GL {a:?} vs native {b:?}");
    }
}
