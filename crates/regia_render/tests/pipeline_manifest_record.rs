// SPDX-License-Identifier: MPL-2.0
//! A pipeline manifest recorded over a real frame lists every pipeline the frame created
//! (ADR-14654), survives its file round trip, and loads empty on another driver.
//!
//! Recording is process-wide, so the tests here take one lock and each runs on a fresh
//! renderer; pipelines another test creates in parallel would otherwise join a session.

mod pipeline_manifest_raw_site;

use std::sync::{Mutex, PoisonError};

use regia_render::pipeline_cache::pipelines_created;
use regia_render::pipeline_manifest::{self, ManifestReject, PipelineManifest, kinds};
use regia_render::{
    DirectionalLightUniform, FrameQuality, FrameRenderer, LabMaterial, LabMesh, LabScene, LabVertex,
    PostSettings, RenderDevice,
};

static SESSION: Mutex<()> = Mutex::new(());

fn device() -> RenderDevice {
    match RenderDevice::shared_headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    }
}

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

#[test]
fn a_recorded_frame_lists_every_pipeline_it_created_and_round_trips() {
    let _session = SESSION.lock().unwrap_or_else(PoisonError::into_inner);
    let device = device();
    let dir = regia_test_utils::unique_temp_dir("pipeline-manifest-record");
    let path = dir.join("frame.rpman");
    let mut renderer = FrameRenderer::new();

    let before = pipelines_created();
    if let Err(err) = renderer.record_pipeline_manifest(&path) {
        panic!("start: {err}");
    }
    render(&device, &mut renderer);
    let Some(manifest) = renderer.take_pipeline_manifest() else {
        panic!("no session was recording");
    };
    let created = pipelines_created() - before;

    assert!(created > 0, "a fresh renderer's first frame creates pipelines");
    assert_eq!(
        manifest.creations(),
        created,
        "every creation is in the manifest once: {:?}",
        manifest
            .entries
            .iter()
            .map(|e| (e.kind.as_str(), e.site.as_str(), e.created))
            .collect::<Vec<_>>()
    );
    assert!(
        manifest
            .entries
            .iter()
            .all(|e| kinds::ALL.contains(&e.kind.as_str()))
    );
    assert!(
        manifest
            .entries
            .iter()
            .any(|e| e.kind == kinds::FORWARD_SET && !e.key.is_empty()),
        "the forward set's pipelines carry its key"
    );
    assert!(
        manifest
            .entries
            .iter()
            .any(|e| e.desc.starts_with("stage=render;")),
        "descriptor-aware creations carry their description"
    );
    let info = device.adapter.get_info();
    let current = pipeline_manifest::ManifestKey::for_adapter(&info);
    assert_eq!(manifest.key, current, "the key comes from the frame's device");

    let loaded = pipeline_manifest::load_file(&path, Some(&current));
    assert_eq!(loaded.rejected, None);
    assert_eq!(loaded.skipped_unknown, 0);
    assert_eq!(
        loaded.manifest, manifest,
        "the saved file lists the same pipelines"
    );
}

#[test]
fn a_manifest_from_another_driver_version_loads_empty_with_a_reason() {
    let _session = SESSION.lock().unwrap_or_else(PoisonError::into_inner);
    let device = device();
    let dir = regia_test_utils::unique_temp_dir("pipeline-manifest-driver");
    let path = dir.join("frame.rpman");
    let mut renderer = FrameRenderer::new();
    if let Err(err) = renderer.record_pipeline_manifest(&path) {
        panic!("start: {err}");
    }
    render(&device, &mut renderer);
    let recorded = renderer.take_pipeline_manifest().unwrap_or_default();
    assert!(!recorded.entries.is_empty());

    let mut updated = pipeline_manifest::ManifestKey::for_adapter(&device.adapter.get_info());
    updated.driver_info.push_str(" (updated)");
    let loaded = pipeline_manifest::load_file(&path, Some(&updated));
    assert_eq!(loaded.manifest, PipelineManifest::default());
    match loaded.rejected {
        Some(ManifestReject::KeyMismatch { field, .. }) => assert_eq!(field, "driver_info"),
        other => panic!("expected a driver_info key mismatch, got {other:?}"),
    }
}

#[test]
fn switching_manifests_mid_run_leaves_earlier_creations_in_the_first() {
    let _session = SESSION.lock().unwrap_or_else(PoisonError::into_inner);
    let device = device();
    let dir = regia_test_utils::unique_temp_dir("pipeline-manifest-switch");
    let (first, second) = (dir.join("first.rpman"), dir.join("second.rpman"));

    let start = pipelines_created();
    let mut renderer = FrameRenderer::new();
    if let Err(err) = renderer.record_pipeline_manifest(&first) {
        panic!("start: {err}");
    }
    render(&device, &mut renderer);
    let switch = pipelines_created();
    // Switching ends and saves the first session.
    if let Err(err) = renderer.record_pipeline_manifest(&second) {
        panic!("switch: {err}");
    }
    let mut other = FrameRenderer::new();
    render(&device, &mut other);
    let Some(second_manifest) = other.take_pipeline_manifest() else {
        panic!("the second session was not recording");
    };
    let end = pipelines_created();

    let first_manifest = pipeline_manifest::load_file(&first, None);
    assert_eq!(first_manifest.rejected, None);
    assert_eq!(first_manifest.manifest.creations(), switch - start);
    assert_eq!(
        second_manifest.creations(),
        end - switch,
        "nothing from before the switch"
    );
    assert!(!pipeline_manifest::recording());
}

#[test]
fn rerunning_the_same_frame_while_recording_adds_no_entries() {
    let _session = SESSION.lock().unwrap_or_else(PoisonError::into_inner);
    let device = device();
    let mut renderer = FrameRenderer::new();
    render(&device, &mut renderer);
    let _ = pipeline_manifest::start(None, None);
    render(&device, &mut renderer);
    let after_one = pipeline_manifest::status().entries;
    render(&device, &mut renderer);
    let after_two = pipeline_manifest::status().entries;
    let recorded = pipeline_manifest::take();
    assert_eq!(after_two, after_one, "the same content again records nothing new");
    assert_eq!(recorded.map(|r| r.manifest.entries.len()), Some(after_two));
}

/// The uncached compute pipeline the descriptor test creates.
fn compute_descriptor(module: &wgpu::ShaderModule) -> wgpu::ComputePipelineDescriptor<'_> {
    wgpu::ComputePipelineDescriptor {
        label: Some("manifest descriptor probe"),
        layout: None,
        module,
        entry_point: Some("main"),
        compilation_options: wgpu::PipelineCompilationOptions::default(),
        cache: None,
    }
}

#[test]
fn a_pipeline_without_a_cache_is_recorded_at_its_own_site() {
    let _session = SESSION.lock().unwrap_or_else(PoisonError::into_inner);
    let device = device();
    let module = device.device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("manifest descriptor probe"),
        source: wgpu::ShaderSource::Wgsl("@compute @workgroup_size(1) fn main() {}".into()),
    });
    let _ = pipeline_manifest::start(None, None);
    // A raw-device creation in another source file: a call site, then a pipeline the engine's
    // descriptor hook never sees.
    let _raw = pipeline_manifest_raw_site::create_raw_compute(&device.device, &module);
    // A site that passes no pipeline cache, through the engine's creation path.
    let _uncached = regia_render::TrackedDevice::observe(&device.device)
        .create_compute_pipeline(&compute_descriptor(&module));
    let Some(recorded) = pipeline_manifest::take() else {
        panic!("no session");
    };
    let entries = &recorded.manifest.entries;
    let (here, raw_file) = (file!(), pipeline_manifest_raw_site::FILE);
    let uncached: Vec<_> = entries
        .iter()
        .filter(|e| e.kind == kinds::COMPUTE && e.desc.contains("label=manifest descriptor probe"))
        .collect();
    assert_eq!(
        uncached.len(),
        1,
        "the uncached creation is one entry: {entries:#?}"
    );
    assert!(
        uncached[0].site.starts_with(here) && uncached[0].key.is_empty(),
        "it names the line that created it: {entries:#?}"
    );
    // Background warm threads may add their own entries; only the two probe files' sites count.
    let raw: Vec<_> = entries.iter().filter(|e| e.site.starts_with(raw_file)).collect();
    assert_eq!(raw.len(), 1, "the raw creation is one entry: {entries:#?}");
    assert!(
        raw[0].kind == kinds::PIPELINE && raw[0].desc.is_empty(),
        "the raw creation keeps its site only, with no other creation's descriptor: {entries:#?}"
    );
    let probe_creations: u64 = entries
        .iter()
        .filter(|e| e.site.starts_with(here) || e.site.starts_with(raw_file))
        .map(|e| u64::from(e.created))
        .sum();
    assert_eq!(probe_creations, 2, "two creations, each once: {entries:#?}");
}

#[test]
fn tags_mark_the_entries_created_under_them() {
    let _session = SESSION.lock().unwrap_or_else(PoisonError::into_inner);
    let device = device();
    let _ = pipeline_manifest::start(None, None);
    pipeline_manifest::set_tags(&["level-one"]);
    let mut renderer = FrameRenderer::new();
    render(&device, &mut renderer);
    let Some(recorded) = pipeline_manifest::take() else {
        panic!("no session");
    };
    let tagged = recorded.manifest.with_tag("level-one");
    assert_eq!(tagged.entries.len(), recorded.manifest.entries.len());
    assert!(recorded.manifest.with_tag("menu").entries.is_empty());
}

#[test]
fn material_aniso_calibration_probe_does_not_move_pipeline_counters_or_manifest() {
    use regia_render::material_aniso_calibration::{ProbeTexture, measure_anisotropy_blend_on};
    use regia_render::pipeline_cache::pipelines_created_on_this_thread;
    use regia_render::{FramePathKind, take_frame_path_events, trace_frame_path};

    let _session = SESSION.lock().unwrap_or_else(PoisonError::into_inner);
    let device = match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    };
    let _ = pipeline_manifest::start(None, None);
    let before = pipelines_created_on_this_thread();
    trace_frame_path(true);
    let d2 = measure_anisotropy_blend_on(&device.device, &device.queue, 8, ProbeTexture::D2);
    let d2_array = measure_anisotropy_blend_on(&device.device, &device.queue, 16, ProbeTexture::D2Array);
    let events = take_frame_path_events();
    trace_frame_path(false);
    let after = pipelines_created_on_this_thread();
    let Some(recorded) = pipeline_manifest::take() else {
        panic!("no session");
    };

    assert!(d2.is_some(), "D2 anisotropy probe should run on headless adapter");
    assert!(
        d2_array.is_some(),
        "D2Array anisotropy probe should run on headless adapter"
    );
    assert_eq!(
        after - before,
        0,
        "anisotropy calibration probe must not increment pipelines_created"
    );
    let pipeline_events: Vec<_> = events
        .into_iter()
        .filter(|e| e.kind == FramePathKind::Pipeline)
        .collect();
    assert!(
        pipeline_events.is_empty(),
        "anisotropy calibration probe must not emit FramePathKind::Pipeline events: {pipeline_events:?}"
    );
    let probe_entries: Vec<_> = recorded
        .manifest
        .entries
        .iter()
        .filter(|e| e.site.contains("material_aniso_calibration"))
        .collect();
    assert!(
        probe_entries.is_empty(),
        "anisotropy calibration probe must not record pipeline manifest entries: {probe_entries:?}"
    );
}
