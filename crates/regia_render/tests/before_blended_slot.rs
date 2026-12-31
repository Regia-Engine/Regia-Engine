// SPDX-License-Identifier: MPL-2.0
//! The `before_blended` frame-graph slot (ADR-16538), on any headless adapter (lavapipe is the
//! reference). No golden image: every check compares pixels of this test's own frames.
//!
//! - A pass at the slot writes the HDR color, and the frame's blended draws composite over it; the
//!   same pass at `after_opaque` covers them.
//! - The depth the pass reads holds the opaque geometry only.
//! - The slot runs before `after_opaque`, on the same HDR image; a pass there that records nothing
//!   leaves the frame byte-identical; with MSAA the pass still runs once per frame.

use std::sync::{Arc, Mutex};

use regia_render::{
    ALPHA_BLEND, DirectionalLightUniform, FramePass, FramePassContext, FrameQuality, FrameRenderer,
    GraphSlot, LabMaterial, LabMesh, LabScene, LabVertex, PostSettings, RenderDevice, SlotColorSpace,
};

static SERIAL_GPU: Mutex<()> = Mutex::new(());

const WIDTH: u32 = 48;
const HEIGHT: u32 = 32;
/// Inside the opaque quad (left).
const OPAQUE_PX: (u32, u32) = (17, 16);
/// Inside the blended quad (right).
const BLENDED_PX: (u32, u32) = (31, 16);
/// Neither quad.
const EMPTY_PX: (u32, u32) = (3, 3);

fn gpu_lock() -> std::sync::MutexGuard<'static, ()> {
    SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn device() -> RenderDevice {
    match RenderDevice::headless() {
        Ok(device) => {
            eprintln!("before_blended_slot adapter: {:?}", device.adapter.get_info());
            device
        }
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    }
}

/// An opaque quad on the left and a half-transparent green quad on the right, both facing the
/// camera, with a deterministic post stack (so the frame has a linear HDR target).
fn lab() -> LabScene {
    let quad = |x: f32, material: usize| LabMesh {
        vertices: vec![
            LabVertex::from_pos_normal_uv([x - 0.5, -0.5, 0.0], [0.0, 0.0, 1.0], [0.0, 1.0]),
            LabVertex::from_pos_normal_uv([x + 0.5, -0.5, 0.0], [0.0, 0.0, 1.0], [1.0, 1.0]),
            LabVertex::from_pos_normal_uv([x + 0.5, 0.5, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0]),
            LabVertex::from_pos_normal_uv([x - 0.5, 0.5, 0.0], [0.0, 0.0, 1.0], [0.0, 0.0]),
        ],
        indices: vec![0, 1, 2, 0, 2, 3],
        material,
        ..LabMesh::unskinned()
    };
    LabScene {
        width: WIDTH,
        height: HEIGHT,
        eye: [0.0, 0.0, 3.0],
        target: [0.0, 0.0, 0.0],
        fov_y: 0.9,
        near: 0.1,
        far: 20.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 12.0,
        ambient_lux: 5_000.0,
        double_sided: false,
        post: Some(PostSettings {
            exposure_ev: 12.0,
            ..PostSettings::golden_deterministic()
        }),
        directional: DirectionalLightUniform::new([0.2, -0.4, -1.0], [1.0; 3], 20_000.0),
        local_lights: Vec::new(),
        materials: vec![
            LabMaterial {
                base_color: [0.7, 0.6, 0.5, 1.0],
                ..LabMaterial::default()
            },
            LabMaterial {
                base_color: [0.05, 0.9, 0.05, 0.6],
                alpha_mode: ALPHA_BLEND,
                ..LabMaterial::default()
            },
        ],
        meshes: vec![quad(-0.6, 0), quad(0.6, 1)],
    }
}

type ProbeLog = Arc<Mutex<Vec<(&'static str, SlotColorSpace, wgpu::TextureFormat)>>>;
type DepthCapture = Arc<Mutex<Option<(wgpu::Buffer, u32)>>>;

/// A pass that logs where it ran and optionally clears the slot's color or copies its depth.
struct Probe {
    name: &'static str,
    slot: GraphSlot,
    log: ProbeLog,
    clear: Option<wgpu::Color>,
    depth: Option<DepthCapture>,
}

impl Probe {
    fn new(name: &'static str, slot: GraphSlot, log: &ProbeLog) -> Self {
        Self {
            name,
            slot,
            log: Arc::clone(log),
            clear: None,
            depth: None,
        }
    }
}

impl FramePass for Probe {
    fn name(&self) -> &str {
        self.name
    }
    fn slot(&self) -> GraphSlot {
        self.slot
    }
    fn reads(&self) -> &[&'static str] {
        if self.depth.is_some() { &["depth"] } else { &[] }
    }
    fn writes(&self) -> &[&'static str] {
        if self.clear.is_some() { &["color"] } else { &[] }
    }
    fn record(&mut self, ctx: &mut FramePassContext<'_>) -> Result<(), String> {
        self.log
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((self.name, ctx.color_space, ctx.color_format));
        if let Some(color) = self.clear {
            let _pass = ctx.encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("before_blended probe clear"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: ctx.color,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(color),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
        }
        if let Some(out) = &self.depth {
            if ctx.depth_multisampled {
                return Err("multisampled depth".into());
            }
            let texture = ctx.depth.texture();
            let padded = (texture.width() * 4).div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
                * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
            let buffer = ctx.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("before_blended probe depth"),
                size: u64::from(padded) * u64::from(texture.height()),
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            ctx.encoder.copy_texture_to_buffer(
                wgpu::TexelCopyTextureInfo {
                    texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::DepthOnly,
                },
                wgpu::TexelCopyBufferInfo {
                    buffer: &buffer,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(padded),
                        rows_per_image: None,
                    },
                },
                texture.size(),
            );
            *out.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some((buffer, padded));
        }
        Ok(())
    }
}

fn frame(renderer: &mut FrameRenderer, device: &RenderDevice, lab: &LabScene) -> Vec<u8> {
    renderer
        .render_offscreen(device, &lab.as_frame_scene())
        .expect("offscreen frame")
        .pixels
}

fn pixel(pixels: &[u8], (x, y): (u32, u32)) -> [u8; 4] {
    let i = ((y * WIDTH + x) * 4) as usize;
    [pixels[i], pixels[i + 1], pixels[i + 2], pixels[i + 3]]
}

/// A bright magenta: no draw of the scene makes it.
const FILL: wgpu::Color = wgpu::Color {
    r: 2.0,
    g: 0.0,
    b: 2.0,
    a: 1.0,
};

fn filled(device: &RenderDevice, slot: GraphSlot) -> Vec<u8> {
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut renderer = FrameRenderer::new();
    let mut probe = Probe::new("fill", slot, &log);
    probe.clear = Some(FILL);
    renderer.register_pass(Box::new(probe)).expect("register");
    let pixels = frame(&mut renderer, device, &lab());
    assert_eq!(log.lock().map(|l| l.len()).unwrap_or(0), 1, "{slot:?} ran once");
    pixels
}

#[test]
fn blended_draws_composite_over_a_before_blended_pass() {
    let _gpu = gpu_lock();
    let device = device();
    let plain = frame(&mut FrameRenderer::new(), &device, &lab());
    assert_ne!(
        pixel(&plain, BLENDED_PX),
        pixel(&plain, EMPTY_PX),
        "the blended quad shows in the plain frame"
    );

    let before = filled(&device, GraphSlot::BeforeBlended);
    let fill = pixel(&before, EMPTY_PX);
    assert!(
        fill[0] > fill[1] + 60 && fill[2] > fill[1] + 60,
        "the fill shows where nothing is drawn: {fill:?}"
    );
    assert_eq!(
        pixel(&before, OPAQUE_PX),
        fill,
        "the pass runs after the opaque draws and covers them"
    );
    let over = pixel(&before, BLENDED_PX);
    assert_ne!(over, fill, "the blended quad composites over the pass's color");
    assert!(
        over[1] > fill[1] + 20,
        "the green quad adds green over the fill: {over:?} vs {fill:?}"
    );

    // The control: at `after_opaque` (after the whole forward pass) the same fill covers the
    // blended quad too.
    let after = filled(&device, GraphSlot::AfterOpaque);
    assert_eq!(pixel(&after, EMPTY_PX), fill);
    assert_eq!(
        pixel(&after, BLENDED_PX),
        fill,
        "after_opaque runs after the blended draws"
    );
}

#[test]
fn a_before_blended_pass_reads_opaque_only_depth() {
    let _gpu = gpu_lock();
    let device = device();
    let log = Arc::new(Mutex::new(Vec::new()));
    let copy = Arc::new(Mutex::new(None));
    let mut renderer = FrameRenderer::new();
    let mut probe = Probe::new("depth_probe", GraphSlot::BeforeBlended, &log);
    probe.depth = Some(Arc::clone(&copy));
    renderer.register_pass(Box::new(probe)).expect("register");
    frame(&mut renderer, &device, &lab());
    let (buffer, padded) = copy
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
        .expect("the probe copied the depth");
    let (tx, rx) = std::sync::mpsc::channel();
    buffer.slice(..).map_async(wgpu::MapMode::Read, move |result| {
        let _ = tx.send(result);
    });
    device
        .device
        .poll(wgpu::PollType::wait_indefinitely())
        .expect("poll");
    rx.recv().expect("map callback").expect("map");
    let data = buffer.slice(..).get_mapped_range().expect("mapped");
    let depth = |(x, y): (u32, u32)| {
        let i = (y * padded + x * 4) as usize;
        f32::from_le_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]])
    };
    let (opaque, blended, empty) = (depth(OPAQUE_PX), depth(BLENDED_PX), depth(EMPTY_PX));
    drop(data);
    buffer.unmap();
    assert_ne!(opaque, empty, "the opaque quad is in the depth");
    assert_eq!(
        blended, empty,
        "the blended quad is not in the depth (opaque {opaque}, empty {empty})"
    );
    let report = renderer.graph_report();
    assert!(
        report
            .extensions
            .iter()
            .all(|p| p.runs == 1 && p.wired && p.failures == 0),
        "{:#?}",
        report.extensions
    );
}

#[test]
fn before_blended_runs_before_after_opaque_and_a_no_op_keeps_the_frame() {
    let _gpu = gpu_lock();
    let device = device();
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut observed = FrameRenderer::new();
    // Registered out of frame order: the slots order the passes.
    observed
        .register_pass(Box::new(Probe::new("b_opaque", GraphSlot::AfterOpaque, &log)))
        .expect("register");
    observed
        .register_pass(Box::new(Probe::new("a_blended", GraphSlot::BeforeBlended, &log)))
        .expect("register");
    let mut plain = FrameRenderer::new();
    let lab = lab();
    // Three frames each: temporal state evolves the same way in both.
    for index in 0..3 {
        let a = frame(&mut plain, &device, &lab);
        let b = frame(&mut observed, &device, &lab);
        assert!(
            a == b,
            "frame {index}: a no-op before_blended pass changed the frame"
        );
    }
    let seen = log
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let names: Vec<&str> = seen.iter().map(|s| s.0).collect();
    assert_eq!(names, ["a_blended", "b_opaque"].repeat(3), "{seen:#?}");
    assert_eq!(seen[0].1, SlotColorSpace::SceneLinearHdr);
    assert_eq!(seen[0].2, seen[1].2, "both slots see the same HDR target");

    let report = observed.graph_report();
    let order = &report.graph.order;
    let at = |name: &str| order.iter().position(|n| n == name).expect(name);
    assert!(at("forward") < at("a_blended"), "{order:?}");
    assert!(at("a_blended") < at("b_opaque"), "{order:?}");
    let slots: Vec<&str> = regia_render::FRAME_STEPS
        .iter()
        .filter_map(|step| match step {
            regia_render::FrameStep::Slot(slot) => Some(regia_render::slot_name(*slot)),
            _ => None,
        })
        .collect();
    assert_eq!(slots.first(), Some(&"before_blended"), "{slots:?}");
}

#[test]
fn with_msaa_a_before_blended_pass_runs_once_per_frame() {
    let _gpu = gpu_lock();
    let device = device();
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut renderer = FrameRenderer::new();
    renderer
        .register_pass(Box::new(Probe::new("msaa_probe", GraphSlot::BeforeBlended, &log)))
        .expect("register");
    let lab = lab();
    let quality = FrameQuality {
        msaa_samples: 4,
        ..FrameQuality::LAB
    };
    for _ in 0..2 {
        renderer
            .render_offscreen(&device, &lab.as_frame_scene_with_quality(quality))
            .expect("msaa frame");
    }
    let runs = log.lock().map(|l| l.len()).unwrap_or(0);
    assert_eq!(runs, 2, "one run per multisampled frame");
}

#[test]
fn msaa_blended_draws_composite_over_the_host_pass() {
    let _gpu = gpu_lock();
    let device = device();
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut renderer = FrameRenderer::new();
    let mut probe = Probe::new("msaa_fill", GraphSlot::BeforeBlended, &log);
    probe.clear = Some(FILL);
    renderer.register_pass(Box::new(probe)).expect("register");
    let lab = lab();
    let quality = FrameQuality {
        msaa_samples: 4,
        ..FrameQuality::LAB
    };
    let pixels = renderer
        .render_offscreen(&device, &lab.as_frame_scene_with_quality(quality))
        .expect("MSAA frame")
        .pixels;
    let fill = pixel(&pixels, EMPTY_PX);
    let over = pixel(&pixels, BLENDED_PX);
    assert_eq!(pixel(&pixels, OPAQUE_PX), fill, "host covers opaque draws");
    assert!(
        over[1] > fill[1] + 20,
        "MSAA transparency must draw over the host: {over:?} vs {fill:?}"
    );
}

#[test]
fn oit_composites_over_the_host_pass() {
    let _gpu = gpu_lock();
    let device = device();
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut renderer = FrameRenderer::new();
    let mut probe = Probe::new("oit_fill", GraphSlot::BeforeBlended, &log);
    probe.clear = Some(FILL);
    renderer.register_pass(Box::new(probe)).expect("register");
    let lab = lab();
    let quality = FrameQuality {
        order_independent_transparency: true,
        ..FrameQuality::LAB
    };
    let scene = lab.as_frame_scene_with_quality(quality);
    let pixels = renderer
        .render_offscreen(&device, &scene)
        .expect("OIT frame")
        .pixels;
    let stats = renderer.oit_stats();
    assert!(
        stats.drawn > 0 && stats.reason.is_none(),
        "OIT must run: {stats:?}"
    );
    let fill = pixel(&pixels, EMPTY_PX);
    let over = pixel(&pixels, BLENDED_PX);
    assert_eq!(pixel(&pixels, OPAQUE_PX), fill);
    assert!(
        over[1] > fill[1] + 20,
        "OIT must composite over host color: {over:?} vs {fill:?}"
    );
}

#[test]
fn before_blended_capture_preserves_frames_and_precedes_transparency() {
    let _gpu = gpu_lock();
    let device = device();
    for samples in [1, 4] {
        let lab = lab();
        let quality = FrameQuality {
            msaa_samples: samples,
            ..FrameQuality::LAB
        };
        let scene = lab.as_frame_scene_with_quality(quality);
        let mut renderer = FrameRenderer::new();
        let plain = renderer
            .render_offscreen(&device, &scene)
            .expect("control")
            .pixels;
        let capture = regia_render::frame_capture::CaptureSession::arm(&mut renderer).expect("arm");
        let observed = renderer
            .render_offscreen(&device, &scene)
            .expect("observed")
            .pixels;
        let capture = capture.finish(&mut renderer, &device).expect("finish");
        assert_eq!(
            plain, observed,
            "read-only capture must preserve {samples}x color samples"
        );
        let checkpoint = |name: &str| {
            capture
                .targets
                .iter()
                .find(|t| t.checkpoint == name && t.resource == "color")
                .expect(name)
        };
        let before = checkpoint("frame_capture_before_blended");
        let after = checkpoint("frame_capture_after_opaque");
        assert_ne!(
            before.pixels, after.pixels,
            "checkpoints straddle transparent draws"
        );
        assert!(
            renderer.registered_passes().is_empty(),
            "capture removes all six observers"
        );
    }
}

#[test]
fn host_color_and_transparent_surface_follow_source_over_in_linear_hdr() {
    let _gpu = gpu_lock();
    let device = device();
    for samples in [1, 4] {
        let render = |alpha: f32| {
            let log = Arc::new(Mutex::new(Vec::new()));
            let mut renderer = FrameRenderer::new();
            let mut probe = Probe::new("linear_fill", GraphSlot::BeforeBlended, &log);
            probe.clear = Some(FILL);
            renderer.register_pass(Box::new(probe)).expect("register");
            let mut lab = lab();
            lab.materials[1].base_color[3] = alpha;
            let quality = FrameQuality {
                msaa_samples: samples,
                ..FrameQuality::LAB
            };
            renderer.request_hdr_capture();
            renderer
                .render_offscreen(&device, &lab.as_frame_scene_with_quality(quality))
                .expect("frame");
            renderer
                .take_hdr_capture(&device)
                .expect("readback")
                .expect("HDR capture")
                .rgb
        };
        let opaque = render(1.0);
        let blended = render(0.6);
        let source = opaque[(BLENDED_PX.1 * WIDTH + BLENDED_PX.0) as usize];
        let background = blended[(EMPTY_PX.1 * WIDTH + EMPTY_PX.0) as usize];
        let actual = blended[(BLENDED_PX.1 * WIDTH + BLENDED_PX.0) as usize];
        for ((source, background), actual) in source.into_iter().zip(background).zip(actual) {
            let expected = source * 0.6 + background * 0.4;
            // Two half-float stores and the blend arithmetic round the result.
            let tolerance = 0.005 * expected.abs().max(1.0);
            assert!(
                (actual - expected).abs() <= tolerance,
                "{samples}x linear source-over: got {actual}, expected {expected} ± {tolerance}"
            );
        }
    }
}
