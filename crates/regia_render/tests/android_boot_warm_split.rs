// SPDX-License-Identifier: MPL-2.0
//! The split Android boot warm (ADR-10551, KI-RB-004): the boot tier builds what the first scene
//! of a Mobile High game draws, and the variants a warm builds for later leave it for their own
//! job, with nothing lost.
//!
//! Before the split, the boot tier's one "canonical frame" job also built the double-sided twins
//! of its forward sets: the full-shader opaque colour pipeline a lite frame never draws (`lab
//! forward`), a second depth, shadow and sky set, and the GPU-driven cull-none variants. They ran
//! serially behind the first-scene set, so a first scene held for the boot tier
//! (`REGIA_BOOT_WARM_HOLD=1`, ADR-10120) waited for them (8.1-8.5 s on the TEST Pixel 9 Pro
//! against the 5 s bar).
//!
//! The queue has one worker and a gate job behind the boot job, so the boot job's creations and
//! the later job's are told apart by order, not by time: the worker reaches the gate only after
//! the boot job returned, and the later job (Optional tier) only after the gate opens.
//!
//! The lite forward tier a phone draws with is forced (`forward_lite::set_recorded_env`). Its own
//! test binary: the create log and the forward-lite override are per process.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, mpsc};

use regia_app::prelude::*;
use regia_core::glam::{Affine3A, Vec3};
use regia_render::forward_lite::ForwardLite;
use regia_render::pipeline_warm::{BOOT_WARM_LATER_LABEL, boot_warm_frame, push_boot_warm};
use regia_render::{
    CpuMaterial, CpuMesh, ExtractedFrame, FrameRenderer, LabVertex, PipelineWarmQueue, RenderDevice,
    RenderProfilePreset, RenderSettings, WarmTier,
};

/// One pipeline creation: label, colour format, depth format, sample count.
type Create = (
    String,
    Option<wgpu::TextureFormat>,
    Option<wgpu::TextureFormat>,
    u32,
);

/// The tests share the process-wide create log, and each opens its own device: one test at a time, held for the
/// whole test body (ADR-1439; named so `cargo xtask check-gpu-devices` sees the serialization, ADR-11276).
static SERIAL_GPU: Mutex<()> = Mutex::new(());

/// The deferred forward variants (`pipeline_warm::DeferredPipeline`): built after the first game
/// frame, never by a boot warm.
const DEFERRED_VARIANTS: [&str; 9] = [
    "lab blend",
    "lab premul",
    "lab additive",
    "lab x-ray",
    "lab transmit multiply",
    "lab transmit add",
    "lab transmit add (depth)",
    "lab transmit front layer",
    "lab transmit refract",
];

/// A pipeline the warm builds for a later double-sided draw: the full-shader opaque colour
/// pipeline (a lite frame draws opaque materials with the lite pipelines, ADR-10120) and the
/// GPU-driven cull-none variants of the double-sided twin set.
fn later_variant(label: &str) -> bool {
    label == "lab forward" || label.contains("cull none")
}

fn creates() -> Vec<Create> {
    regia_render::take_pipeline_creates()
        .into_iter()
        .map(|(label, d)| (label, d.format, d.depth_format, d.samples))
        .collect()
}

fn labels(list: &[Create]) -> Vec<&str> {
    list.iter().map(|c| c.0.as_str()).collect()
}

/// What the boot tier's jobs created, what the jobs after it created, and the boot renderer.
struct BootRun {
    boot: Vec<Create>,
    later: Vec<Create>,
    renderer: FrameRenderer,
}

/// Runs the engine's boot warm of `frame` (`push_boot_warm`, as `start_pipeline_warm` queues it)
/// on a one-worker queue and splits the create log at the boot job's end.
fn run_boot_warm(device: &RenderDevice, frame: &ExtractedFrame, split: bool) -> BootRun {
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let queue = PipelineWarmQueue::new(1);
    push_boot_warm(&queue, frame.clone(), format, split);
    // The gate: queued behind the boot job in the same tier, so the worker starts it once the boot
    // job returned, and holds there until the boot job's creations are taken.
    let (reached_tx, reached_rx) = mpsc::channel::<()>();
    let (open_tx, open_rx) = mpsc::channel::<()>();
    queue.push(WarmTier::Boot, "gate", move |_: &RenderDevice| {
        let _ = reached_tx.send(());
        // A failed test drops the sender: the gate opens as well.
        let _ = open_rx.recv();
        Ok(())
    });
    regia_render::log_pipeline_creates(true);
    queue.start(device);
    reached_rx.recv().expect("the gate job runs after the boot job");
    let boot = creates();
    let _ = open_tx.send(());
    assert!(
        queue.wait_tier(WarmTier::Optional, std::time::Duration::from_secs(600)),
        "the warm queue did not drain: {}",
        queue.describe()
    );
    let later = creates();
    regia_render::log_pipeline_creates(false);
    let progress = queue.progress();
    let failed: u32 = progress.tiers.iter().map(|t| t.jobs_failed).sum();
    assert_eq!(failed, 0, "a warm job failed: {:?}", progress.last_error);
    let optional = &progress.tiers[WarmTier::Optional as usize];
    // Information only (no time bar): worker time per tier, the gate job's wait included in boot.
    eprintln!(
        "split={split}: boot tier {} pipelines in {:.0} ms, optional tier {} pipelines in {:.0} ms",
        progress.tiers[WarmTier::Boot as usize].pipelines,
        progress.tiers[WarmTier::Boot as usize].busy_ms,
        optional.pipelines,
        optional.busy_ms
    );
    assert_eq!(
        optional.jobs_total,
        u32::from(split),
        "the split queues one later job ({BOOT_WARM_LATER_LABEL}), the unsplit warm none"
    );
    let renderer = queue.take_warmed_renderer().expect("handoff renderer");
    queue.shutdown();
    BootRun {
        boot,
        later,
        renderer,
    }
}

/// The phone's forward tier and the game's Mobile High settings; `None` without an adapter.
fn mobile_high() -> Option<(RenderDevice, RenderSettings)> {
    let device = match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => {
            eprintln!("skip android_boot_warm_split: no adapter ({err})");
            return None;
        }
    };
    let _ = regia_render::forward_lite::set_recorded_env(Some(ForwardLite::High));
    Some((
        device,
        RenderSettings::from_profile(RenderProfilePreset::MobileHigh),
    ))
}

#[test]
fn android_boot_tier_builds_no_later_or_deferred_variants() {
    let _log = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((device, settings)) = mobile_high() else {
        return;
    };
    let frame = boot_warm_frame(&settings, None);
    // Before the split (the boot warm of ADR-10120): the boot job builds the later
    // variants itself. If this stops holding, the test no longer shows the split's effect.
    let whole = run_boot_warm(&device, &frame, false);
    let whole_later: Vec<&str> = labels(&whole.boot)
        .into_iter()
        .filter(|l| later_variant(l))
        .collect();
    assert!(
        !whole_later.is_empty(),
        "the unsplit boot warm built no later variant: {:?}",
        labels(&whole.boot)
    );
    assert!(whole.later.is_empty(), "the unsplit warm queues no later job");

    // A device of its own: the device-shared pipelines (`page clear`, `cluster pipeline`) are
    // built once per device, so on the first run's device the split run would not list them.
    let device = RenderDevice::headless().expect("a second headless device");
    // Again after this device recorded its own adapter answer.
    let _ = regia_render::forward_lite::set_recorded_env(Some(ForwardLite::High));
    let split = run_boot_warm(&device, &frame, true);
    eprintln!(
        "unsplit boot tier ({}): {:?}\nsplit boot tier ({}): {:?}\nsplit later job ({}): {:?}",
        whole.boot.len(),
        labels(&whole.boot),
        split.boot.len(),
        labels(&split.boot),
        split.later.len(),
        labels(&split.later)
    );
    let boot_labels = labels(&split.boot);
    let leaked: Vec<&str> = boot_labels
        .iter()
        .copied()
        .filter(|l| later_variant(l) || DEFERRED_VARIANTS.contains(l))
        .collect();
    assert!(
        leaked.is_empty(),
        "the split boot tier built later or deferred variants {leaked:?}: {boot_labels:?}"
    );
    assert_eq!(
        boot_labels.iter().filter(|l| **l == "lab depth").count(),
        1,
        "one forward set in the boot tier, no double-sided twin: {boot_labels:?}"
    );
    assert!(
        split.boot.len() < whole.boot.len(),
        "the split boot tier creates fewer pipelines ({} vs {})",
        split.boot.len(),
        whole.boot.len()
    );

    // No leftover: every pipeline the unsplit boot warm built is built by the split pair, the
    // later variants by the later job.
    let whole_set: HashSet<&Create> = whole.boot.iter().collect();
    let split_set: HashSet<&Create> = split.boot.iter().chain(&split.later).collect();
    let missing: Vec<&&Create> = whole_set.difference(&split_set).collect();
    assert!(missing.is_empty(), "the split warm never built {missing:?}");
    let later_set: HashSet<&Create> = split.later.iter().collect();
    let not_later: Vec<&&Create> = whole_set
        .iter()
        .filter(|c| later_variant(&c.0) && !later_set.contains(**c))
        .collect();
    assert!(
        not_later.is_empty(),
        "later variants the later job did not build: {not_later:?}"
    );
}

/// The first scene as the extract system produces it under `settings`: a camera, a lit quad and
/// the sun with shadows (as in `android_first_scene_warm`). `double_sided` is the material flag
/// (the environment stays culled, so the draw is per-material cull-none).
fn first_scene(settings: &RenderSettings, double_sided: bool) -> ExtractedFrame {
    let mut app = App::new();
    app.init_resource::<ExtractedFrame>();
    app.insert_resource(settings.clone());
    app.add_systems(Render, regia_render::runtime::extract_frame);
    let view =
        regia_core::glam::camera::rh::view::look_at_mat4(Vec3::new(0.0, 3.0, 4.0), Vec3::ZERO, Vec3::Y);
    let camera = regia_scene::Transform::from_affine(Affine3A::from_mat4(view.inverse()));
    app.world_mut().spawn((
        camera,
        regia_scene::GlobalTransform(camera.compute_affine()),
        regia_render::Camera::default(),
    ));
    let corners = [
        [-1.0, 0.0, -1.0],
        [1.0, 0.0, -1.0],
        [1.0, 0.0, 1.0],
        [-1.0, 0.0, 1.0],
    ];
    let uvs = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]];
    let mesh = Arc::new(CpuMesh {
        vertices: corners
            .into_iter()
            .zip(uvs)
            .map(|(p, uv)| LabVertex::from_pos_normal_uv(p, [0.0, 1.0, 0.0], uv))
            .collect(),
        indices: vec![0, 2, 1, 0, 3, 2],
    });
    let material = CpuMaterial {
        double_sided,
        ..CpuMaterial::default()
    };
    let quad = regia_scene::Transform::default();
    app.world_mut().spawn((
        quad,
        regia_scene::GlobalTransform(quad.compute_affine()),
        regia_render::MeshRenderer::new(mesh, Arc::new(material)),
    ));
    app.world_mut().spawn(regia_render::DirectionalLight {
        direction: [0.3, -0.9, 0.2],
        color: [1.0; 3],
        illuminance: 100_000.0,
        cast_shadows: true,
        static_shadow: false,
    });
    app.update();
    let frame = app.world().resource::<ExtractedFrame>().clone();
    assert!(
        frame.is_renderable(),
        "the first scene extracts a camera and a mesh"
    );
    assert_eq!(
        frame.meshes.iter().any(|mesh| mesh.material.double_sided),
        double_sided,
        "the extracted material keeps the double-sided flag"
    );
    frame
}

/// Pipelines `runtime` creates on this thread while drawing `frame` (warm-worker creates excluded).
fn frame_thread_labels(
    device: &RenderDevice,
    runtime: &mut FrameRenderer,
    frame: &ExtractedFrame,
) -> Vec<String> {
    let (view_index, _) = frame.window_views()[0];
    let scene = frame.frame_scene(view_index, 160, 96);
    assert!(
        !scene.double_sided,
        "the environment stays culled; cull-none comes from the material"
    );
    regia_render::log_pipeline_creates(true);
    for n in 0..3 {
        runtime
            .render_offscreen(device, &scene)
            .unwrap_or_else(|err| panic!("frame {n}: {err}"));
    }
    let created: Vec<String> = regia_render::take_pipeline_creates()
        .into_iter()
        .filter(|(_, detail)| !detail.warm_worker)
        .map(|(label, _)| label)
        .collect();
    regia_render::log_pipeline_creates(false);
    created
}

#[test]
fn split_boot_warm_still_covers_the_first_scene() {
    let _log = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((device, settings)) = mobile_high() else {
        return;
    };
    let mut split = run_boot_warm(&device, &boot_warm_frame(&settings, None), true);
    let mut runtime = FrameRenderer::new();
    assert!(
        runtime.adopt_warm_pipelines(&mut split.renderer),
        "a fresh renderer adopts"
    );
    let frame = first_scene(&settings, false);
    let (view_index, _) = frame.window_views()[0];
    let before = regia_render::pipeline_cache::pipelines_created_on_this_thread();
    regia_render::log_pipeline_creates(true);
    for n in 0..3 {
        let scene = frame.frame_scene(view_index, 160, 96);
        runtime
            .render_offscreen(&device, &scene)
            .unwrap_or_else(|err| panic!("first scene frame {n}: {err}"));
    }
    let created = regia_render::pipeline_cache::pipelines_created_on_this_thread() - before;
    let missing: Vec<String> = regia_render::take_pipeline_creates()
        .into_iter()
        .filter(|(_, detail)| !detail.warm_worker)
        .map(|(label, _)| label)
        .collect();
    regia_render::log_pipeline_creates(false);
    assert_eq!(
        created, 0,
        "the first scene created {created} pipeline(s) on the frame thread after the split boot warm: {missing:?}"
    );
}

#[test]
fn the_split_is_androids_default_and_the_environment_overrides() {
    use regia_render::pipeline_warm::boot_warm_split_policy;
    assert!(boot_warm_split_policy(None, true), "Android splits");
    assert!(!boot_warm_split_policy(None, false), "desktop keeps one job");
    assert!(!boot_warm_split_policy(Some("0"), true));
    assert!(boot_warm_split_policy(Some(" 1 "), false));
    assert!(
        boot_warm_split_policy(Some("auto"), true) && !boot_warm_split_policy(Some("auto"), false),
        "anything else is the platform default"
    );
}

/// A single-sided Mobile High scene draws one culled lite colour pipeline. The cull-none twin
/// (`lite forward` again, plus `lite forward tested`) is a later variant: `frame/steps/pipelines.rs`
/// sets `lite_ds` from `may_block()`, and a warm may block, so the split boot tier still builds it.
/// Spec 13 § 2b and `book/agents/instant-load.md` say the Android boot tier builds only what the
/// scene draws.
#[test]
fn split_boot_tier_builds_one_lite_forward_for_a_single_sided_scene() {
    let _log = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((device, settings)) = mobile_high() else {
        return;
    };
    let split = run_boot_warm(&device, &boot_warm_frame(&settings, None), true);
    let boot_labels = labels(&split.boot);
    let lite_forward = boot_labels
        .iter()
        .filter(|label| **label == "lite forward")
        .count();
    assert_eq!(
        lite_forward, 1,
        "a single-sided scene draws one culled `lite forward`; the boot tier built {lite_forward} \
         (the cull-none twin from `lite_ds = any_cull_off || may_block()`): {boot_labels:?}"
    );
}

/// The unsplit handoff leaves the cull-none forward set on the renderer the game adopts
/// (`prewarm_double_sided_sets` on that renderer). The split's later job is `frame_job`, which
/// drops its renderer, and `adopt_warm_pipelines` only moves the first-scene renderer. After both
/// jobs have finished, a double-sided material in a culled frame must still create nothing on the
/// frame thread. There is no pipeline cache on a test device (spec 13 § 2b).
#[test]
fn a_double_sided_draw_creates_nothing_after_the_split_warm() {
    let _log = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((device, settings)) = mobile_high() else {
        return;
    };
    let warm = boot_warm_frame(&settings, None);
    let scene = first_scene(&settings, true);

    let mut whole = run_boot_warm(&device, &warm, false);
    let mut unsplit_runtime = FrameRenderer::new();
    assert!(
        unsplit_runtime.adopt_warm_pipelines(&mut whole.renderer),
        "a fresh renderer adopts the unsplit handoff"
    );
    let unsplit = frame_thread_labels(&device, &mut unsplit_runtime, &scene);

    let device = RenderDevice::headless().expect("a second headless device");
    let _ = regia_render::forward_lite::set_recorded_env(Some(ForwardLite::High));
    let mut split = run_boot_warm(&device, &warm, true);
    let mut split_runtime = FrameRenderer::new();
    assert!(
        split_runtime.adopt_warm_pipelines(&mut split.renderer),
        "a fresh renderer adopts the split handoff"
    );
    let split_labels = frame_thread_labels(&device, &mut split_runtime, &scene);
    assert!(
        unsplit.is_empty() && split_labels.is_empty(),
        "unsplit frame-thread creates: {unsplit:?}\n\
         split frame-thread creates: {split_labels:?}\n\
         the later job is frame_job and drops the renderer that built the cull-none set; \
         the adopted renderer does not have it"
    );
}

/// `cargo xtask check-provenance` (`xtask::provenance::check_text`) requires a `[class: …]`
/// prefix in every Source cell and reports `source_class` without one. The ADR-10120 row came
/// in with the start-pss merge; ADR-10551 copied it.
#[test]
fn pipeline_warm_provenance_declares_a_source_class() {
    let text = include_str!("../../../docs/provenance.md");
    let mut found: Vec<(usize, String)> = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let row = line.trim();
        if !(row.starts_with("| Rendering / pipeline warm (ADR-10120)")
            || row.starts_with("| Rendering / pipeline warm (ADR-10551)"))
        {
            continue;
        }
        let cells: Vec<&str> = row.trim_matches('|').split('|').map(str::trim).collect();
        assert_eq!(cells.len(), 4, "line {}: expected four cells in {row}", index + 1);
        found.push((index + 1, cells[2].to_string()));
    }
    assert_eq!(
        found.len(),
        2,
        "expected the ADR-10120 and ADR-10551 provenance rows, found {found:?}"
    );
    let bare: Vec<_> = found
        .iter()
        .filter(|(_, source)| !source.starts_with("[class: "))
        .collect();
    assert!(
        bare.is_empty(),
        "check-provenance reports source_class when the Source cell has no [class: …] prefix: {bare:?}"
    );
}
