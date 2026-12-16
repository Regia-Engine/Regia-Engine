// SPDX-License-Identifier: MPL-2.0
//! A pipeline manifest recorded over a game's opening frames, replayed on a device opened
//! before the window (ADR-14836), leaves the first real frame nothing to compile; entries the
//! current renderer cannot build are skipped with a reason, never an error.
//!
//! Recording and the pipeline counter are process-wide, so the tests here take one lock.

use std::sync::{Mutex, PoisonError};

use regia_render::pipeline_cache::pipelines_created;
use regia_render::pipeline_manifest::{self, ManifestKey, PipelineManifest, kinds};
use regia_render::pipeline_replay::skip_codes;
use regia_render::{
    DirectionalLightUniform, FrameQuality, FrameRenderer, LabMaterial, LabMesh, LabScene, LabVertex,
    PostSettings, RenderDevice, RenderSettings, ReplaySettings, replay_pipeline_manifest,
    replay_pipeline_manifest_with,
};

static SESSION: Mutex<()> = Mutex::new(());

fn quad() -> LabMesh {
    let corners = [
        ([-1.0, -1.0, 0.0], [0.0, 1.0]),
        ([1.0, -1.0, 0.0], [1.0, 1.0]),
        ([1.0, 1.0, 0.0], [1.0, 0.0]),
        ([-1.0, 1.0, 0.0], [0.0, 0.0]),
    ];
    LabMesh {
        vertices: corners
            .iter()
            .map(|&(position, uv)| LabVertex::from_pos_normal_uv(position, [0.0, 0.0, 1.0], uv))
            .collect(),
        indices: vec![0, 1, 2, 0, 2, 3],
        ..LabMesh::unskinned()
    }
}

/// The opening frame both runs draw: a lit quad with sun shadows and the deterministic post.
fn scene() -> LabScene {
    LabScene {
        width: 64,
        height: 48,
        eye: [0.0, 0.0, 3.0],
        target: [0.0, 0.0, 0.0],
        fov_y: 0.8,
        near: 0.05,
        far: 100.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: false,
        exposure_ev: 12.0,
        ambient_lux: 0.0,
        double_sided: false,
        post: Some(PostSettings {
            exposure_ev: 12.0,
            ..PostSettings::golden_deterministic()
        }),
        directional: DirectionalLightUniform::new([-0.5, -0.3, -0.8], [1.0, 1.0, 1.0], 20_000.0),
        local_lights: Vec::new(),
        materials: vec![LabMaterial::default()],
        meshes: vec![quad()],
    }
}

fn render(device: &RenderDevice, renderer: &mut FrameRenderer) {
    // Deferred pipelines build on the frame thread, so the frame's creations end with it.
    let _blocking = regia_render::pipeline_warm::blocking_scope();
    let scene = scene();
    let frame = scene.as_frame_scene_with_quality(FrameQuality::LAB);
    if let Err(err) = renderer.render_offscreen(device, &frame) {
        panic!("frame failed: {err}");
    }
}

/// Run 1: a fresh renderer draws the opening frame while recording; the saved manifest.
fn record_opening(dir: &std::path::Path) -> std::path::PathBuf {
    let device = match RenderDevice::shared_headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    };
    let path = dir.join("opening.rpman");
    let mut renderer = FrameRenderer::new();
    if let Err(err) = renderer.record_pipeline_manifest(&path) {
        panic!("start: {err}");
    }
    render(&device, &mut renderer);
    // Ending the session saves the file.
    let Some(recorded) = renderer.take_pipeline_manifest() else {
        panic!("no session was recording");
    };
    assert!(
        recorded.entries.iter().any(|e| e.kind == kinds::FRAME),
        "the recorded frame is in the manifest: {:#?}",
        recorded.entries
    );
    path
}

fn early_device() -> RenderDevice {
    match RenderDevice::early(&RenderSettings::default()) {
        Ok(device) => device,
        Err(err) => panic!("no early device (lavapipe?): {err}"),
    }
}

fn load(path: &std::path::Path, device: &RenderDevice) -> PipelineManifest {
    let current = ManifestKey::for_adapter(&device.adapter.get_info());
    let loaded = pipeline_manifest::load_file(path, Some(&current));
    assert_eq!(loaded.rejected, None, "the manifest loads on the same driver");
    loaded.manifest
}

#[test]
fn a_replayed_manifest_leaves_the_first_frame_nothing_to_create() {
    let _session = SESSION.lock().unwrap_or_else(PoisonError::into_inner);
    let dir = regia_test_utils::unique_temp_dir("pipeline-manifest-replay");
    let path = record_opening(&dir);

    // Run 2: the device opens before the window and the manifest replays during the splash.
    let device = early_device();
    assert!(device.is_early());
    let manifest = load(&path, &device);
    // The game replays with its own post stack among the candidates, as
    // `ReplaySettings::for_render_settings` adds it: the opening frame's stack (the deterministic
    // one at another exposure) is not one of the default candidates.
    let mut settings = ReplaySettings::default();
    if let Some(post) = scene().post {
        settings = settings.with_post(post);
    }
    let mut replay = replay_pipeline_manifest_with(&device, &manifest, &settings);
    assert!(replay.replayed >= 1, "the opening frame replays: {replay:?}");
    assert!(replay.skipped.is_empty(), "nothing skipped: {replay:?}");
    assert!(
        replay.pipelines_created > 0,
        "the replay built the pipelines: {replay:?}"
    );

    // The window's renderer takes the replayed pipelines, as the runtime does with warmed ones.
    let mut renderer = FrameRenderer::new();
    let Some(mut warmed) = replay.take_renderer() else {
        panic!("the replay kept no renderer: {replay:?}");
    };
    assert!(renderer.adopt_warm_pipelines(&mut warmed));
    drop(warmed);

    let before = pipelines_created();
    let _ = pipeline_manifest::start(None, None);
    render(&device, &mut renderer);
    let leftover = pipeline_manifest::take().map(|r| r.manifest).unwrap_or_default();
    let created = pipelines_created() - before;
    assert_eq!(
        created,
        0,
        "the first frame after the replay creates no pipeline; it created: {:#?}",
        leftover
            .entries
            .iter()
            .filter(|e| e.created > 0)
            .map(|e| (&e.kind, &e.site, &e.key))
            .collect::<Vec<_>>()
    );
}

#[test]
fn a_manifest_from_another_device_is_skipped_not_failed() {
    let _session = SESSION.lock().unwrap_or_else(PoisonError::into_inner);
    let dir = regia_test_utils::unique_temp_dir("pipeline-manifest-replay-other");
    let path = record_opening(&dir);
    let device = early_device();
    let mut manifest = load(&path, &device);
    manifest.key.driver_info.push_str(" (another driver)");

    let before = pipelines_created();
    let replay = replay_pipeline_manifest(&device, &manifest);
    assert_eq!(replay.replayed, 0);
    assert_eq!(replay.skipped.len(), manifest.entries.len());
    assert!(replay.skipped.iter().all(|s| s.code == skip_codes::OTHER_DEVICE));
    assert_eq!(
        pipelines_created() - before,
        0,
        "nothing was built for another device"
    );
}

#[test]
fn a_frame_from_other_settings_is_skipped_with_a_reason() {
    let _session = SESSION.lock().unwrap_or_else(PoisonError::into_inner);
    let dir = regia_test_utils::unique_temp_dir("pipeline-manifest-replay-settings");
    let path = record_opening(&dir);
    let device = early_device();
    let manifest = load(&path, &device);

    // A game whose settings cannot produce the recorded frame's quality.
    let settings = ReplaySettings {
        qualities: Vec::new(),
        ..ReplaySettings::default()
    };
    let replay = replay_pipeline_manifest_with(&device, &manifest, &settings);
    assert_eq!(replay.replayed, 0);
    assert!(
        replay.skipped.iter().any(|s| s.code == skip_codes::SETTINGS),
        "{replay:?}"
    );
    assert!(replay.skipped_by_code().contains_key(skip_codes::SETTINGS));
}

#[test]
fn an_empty_manifest_replays_nothing() {
    let _session = SESSION.lock().unwrap_or_else(PoisonError::into_inner);
    let device = early_device();
    let manifest = PipelineManifest {
        key: ManifestKey::for_adapter(&device.adapter.get_info()),
        ..PipelineManifest::default()
    };
    let mut replay = replay_pipeline_manifest(&device, &manifest);
    assert_eq!((replay.replayed, replay.skipped.len()), (0, 0));
    assert!(replay.take_renderer().is_none());
}

#[test]
fn a_replayed_renderer_is_taken_only_for_the_device_it_was_drawn_on() {
    let queue = regia_render::PipelineWarmQueue::default();
    assert!(queue.push_replayed_renderer(FrameRenderer::new(), 7));
    assert!(queue.push_replayed_renderer(FrameRenderer::new(), 9));
    // The window opened its own device (9): the renderer of device 7 is dropped on the way.
    assert!(queue.take_replayed_renderer(9).is_some());
    assert!(queue.take_replayed_renderer(9).is_none());
    assert!(
        queue.take_replayed_renderer(7).is_none(),
        "dropped, not kept for later"
    );
}
