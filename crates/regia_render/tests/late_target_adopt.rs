// SPDX-License-Identifier: MPL-2.0
//! A target registered after the warm (KI-RN-019, ADR-10181 (6)): the runtime renderer already
//! draws into one format; a copy renderer warms the new target's format off the frame thread and
//! the runtime adopts the keyed pipelines it lacks (`FrameRenderer::adopt_warm_pipelines`), so its
//! first frames into the new target create no pipeline on the frame thread. A sample count the
//! window switches to after the warm (KI-RN-018) is adopted the same way. Each test counts the
//! pipelines created on its own thread.

use regia_render::forward_lite::ForwardLite;
use regia_render::pipeline_warm::canonical_frame;
use regia_render::{FrameRenderer, FrameScene, FrameTarget, RenderDevice};

const W: u32 = 160;
const H: u32 = 96;

/// Serializes the tests that open their own headless device: concurrent device create-and-drop in one
/// process live-locks some drivers (ADR-1439).
static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn target(device: &RenderDevice, format: wgpu::TextureFormat) -> (wgpu::Texture, wgpu::TextureView) {
    let texture = device.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("late target"),
        size: wgpu::Extent3d {
            width: W,
            height: H,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    (texture, view)
}

/// Draws `scene` into a `format` target the way the warm draws a registered target: twice with
/// the frame's post stack, once without (a render-to-texture camera that skips post, whose forward
/// pass writes the target's format itself).
fn draw(
    renderer: &mut FrameRenderer,
    device: &RenderDevice,
    scene: &FrameScene<'_>,
    (format, samples): (wgpu::TextureFormat, u32),
) {
    let (texture, view) = target(device, format);
    for (n, with_post) in [true, true, false].into_iter().enumerate() {
        let mut scene = scene.clone();
        scene.quality.msaa_samples = samples;
        if !with_post {
            scene.post = None;
        }
        let mut into = FrameTarget::full(&view, format, W, H);
        into.color = Some(&texture);
        renderer
            .render_into(device, &scene, into)
            .unwrap_or_else(|err| panic!("{format:?} frame {n}: {err}"));
    }
    if let Err(err) = device.wait_idle() {
        panic!("wait idle: {err}");
    }
}

/// The runtime renderer draws `scene` at `warmed`; a copy renderer draws it at `late` (off the
/// frame thread in a game, here on the same thread before the counter starts) and the runtime
/// adopts what it lacks. Returns the pipelines the runtime then creates on this thread drawing at
/// `late`, with their labels.
fn adopt_then_draw(
    warmed: (wgpu::TextureFormat, u32),
    late: (wgpu::TextureFormat, u32),
    lite: ForwardLite,
) -> (u64, Vec<String>) {
    let device = match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no GPU adapter (install Mesa lavapipe or use WARP): {err}"),
    };
    let frame = canonical_frame();
    let (view_index, _) = frame.window_views()[0];
    let scene = frame.frame_scene(view_index, W, H);

    let mut runtime = FrameRenderer::new();
    runtime.set_forward_lite(Some(lite));
    draw(&mut runtime, &device, &scene, warmed);
    let mut copy = FrameRenderer::new();
    copy.set_forward_lite(Some(lite));
    draw(&mut copy, &device, &scene, late);
    assert!(
        runtime.adopt_warm_pipelines(&mut copy),
        "a renderer with pipelines adopts the keyed sets it lacks"
    );
    assert!(
        !runtime.adopt_warm_pipelines(&mut copy),
        "adopting the same copy twice moves nothing the second time"
    );

    regia_render::log_pipeline_creates(true);
    let before = regia_render::pipeline_cache::pipelines_created_on_this_thread();
    draw(&mut runtime, &device, &scene, late);
    draw(&mut runtime, &device, &scene, warmed);
    draw(&mut runtime, &device, &scene, late);
    let created = regia_render::pipeline_cache::pipelines_created_on_this_thread() - before;
    let missing: Vec<String> = regia_render::take_pipeline_creates()
        .into_iter()
        .filter(|(_, detail)| !detail.warm_worker)
        .map(|(label, detail)| match detail.site {
            Some(site) => format!("{label} ({}:{})", site.file(), site.line()),
            None => label,
        })
        .collect();
    regia_render::log_pipeline_creates(false);
    (created, missing)
}

#[test]
fn a_target_registered_after_the_warm_draws_with_adopted_pipelines() {
    let _gpu = serial();
    let (created, missing) = adopt_then_draw(
        (wgpu::TextureFormat::Rgba8Unorm, 1),
        (wgpu::TextureFormat::Bgra8UnormSrgb, 1),
        ForwardLite::Off,
    );
    println!("late target frame-thread creates: {created}: {missing:#?}");
    assert_eq!(
        created, 0,
        "drawing into the late target creates no pipeline on the frame thread: {missing:#?}"
    );
}

/// A frame-level key change (KI-RN-018, ADR-10181 (5)): the window switches to 4x MSAA after the
/// warm. A copy renderer warms the new sample count and the runtime adopts it before applying the
/// change, so the first 4x frames create no pipeline on the frame thread.
#[test]
fn a_sample_count_warmed_on_a_copy_draws_with_adopted_pipelines() {
    let _gpu = serial();
    let (created, missing) = adopt_then_draw(
        (wgpu::TextureFormat::Rgba8Unorm, 1),
        (wgpu::TextureFormat::Rgba8Unorm, 4),
        ForwardLite::Off,
    );
    println!("4x MSAA frame-thread creates: {created}: {missing:#?}");
    assert_eq!(
        created, 0,
        "the adopted sample count creates no pipeline on the frame thread: {missing:#?}"
    );
}

#[test]
fn lite_targets_and_sample_counts_survive_keyed_adoption() {
    let _gpu = serial();
    for lite in [ForwardLite::Low, ForwardLite::High] {
        let (created, missing) = adopt_then_draw(
            (wgpu::TextureFormat::Rgba8Unorm, 1),
            (wgpu::TextureFormat::Bgra8UnormSrgb, 4),
            lite,
        );
        assert_eq!(
            created, 0,
            "{lite:?} creates no pipeline while alternating old and adopted targets: {missing:#?}"
        );
    }
}

#[test]
fn adopting_a_sample_count_preserves_the_rendered_pixels() {
    let _gpu = serial();
    let device = RenderDevice::headless().expect("headless adapter");
    let frame = canonical_frame();
    let (view_index, _) = frame.window_views()[0];
    let mut scene = frame.frame_scene(view_index, W, H);
    scene.post = None;
    // The canonical sun is 100,000 lux; the no-post path needs a daylight EV100 to avoid clipping.
    scene.exposure_ev = 14.0;
    let mut runtime = FrameRenderer::new();
    draw(
        &mut runtime,
        &device,
        &scene,
        (wgpu::TextureFormat::Rgba8Unorm, 1),
    );
    scene.quality.msaa_samples = 4;
    let mut copy = FrameRenderer::new();
    draw(&mut copy, &device, &scene, (wgpu::TextureFormat::Rgba8Unorm, 4));
    let expected = copy.render_offscreen(&device, &scene).expect("reference frame");
    assert!(
        expected
            .pixels
            .as_chunks::<4>()
            .0
            .windows(2)
            .any(|pair| pair[0] != pair[1]),
        "the reference contains geometry, not only a uniform clear"
    );
    assert!(runtime.adopt_warm_pipelines(&mut copy));
    let actual = runtime.render_offscreen(&device, &scene).expect("adopted frame");
    assert_eq!(actual.pixels, expected.pixels, "keyed adoption preserves pixels");
}

/// The Low preset's frame runs ambient occlusion, contact shadows and the temporal upscale. Their
/// pipelines move with their parameter buffers, which hold the warm frame's values (another size),
/// so an adopter that skipped its first upload would draw with those.
#[test]
fn adopting_the_low_tier_boot_warm_preserves_the_rendered_pixels() {
    let _gpu = serial();
    let device = RenderDevice::headless().expect("headless adapter");
    let mut settings = regia_render::RenderSettings::default();
    regia_render::QualityTier::Low.apply(&mut settings);
    let frame = regia_render::pipeline_warm::boot_warm_frame(&settings, None);
    let (view_index, _) = frame.window_views()[0];
    let scene = frame.frame_scene(view_index, W, H);

    let mut warmed = FrameRenderer::new();
    warmed
        .warm_extracted(&device, &frame, wgpu::TextureFormat::Rgba8Unorm, false)
        .expect("boot warm");
    let mut adopted = FrameRenderer::new();
    assert!(adopted.adopt_warm_pipelines(&mut warmed));
    let mut cold = FrameRenderer::new();
    // The later frames read the temporal history, which adoption must leave empty.
    for n in 0..3 {
        let expected = cold.render_offscreen(&device, &scene).expect("cold frame").pixels;
        let actual = adopted
            .render_offscreen(&device, &scene)
            .expect("adopted frame")
            .pixels;
        assert!(
            expected
                .as_chunks::<4>()
                .0
                .windows(2)
                .any(|pair| pair[0] != pair[1]),
            "frame {n} contains geometry, not only a uniform clear"
        );
        assert!(actual == expected, "frame {n}: adoption changed the image");
    }
}
