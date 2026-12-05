// SPDX-License-Identifier: MPL-2.0
//! Portable replay of a pass installed by a host without a level or an extracted map.

use regia_render::prepare::{self, PrepareRecord, PrepareRequest, ScenePrepareRecording};
use regia_render::{FrameQuality, RenderDevice, RenderProfilePreset, pipeline_cache};

const SHADER: &str = "
override scale: f32 = 1.0;
@compute @workgroup_size(1) fn advance() {}
@vertex fn position(@builtin(vertex_index) index: u32) -> @builtin(position) vec4f {
    return vec4f(f32(index) * scale, 0.0, 0.0, 1.0);
}
struct Colors { @location(0) color: vec4f, @location(1) hdr: vec4f }
@fragment fn color() -> Colors { return Colors(vec4f(0.5), vec4f(1.0)); }
";

fn host_pipelines(device: &RenderDevice) {
    let d = &device.device;
    let module = d.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("host pass"),
        source: wgpu::ShaderSource::Wgsl(SHADER.into()),
    });
    let mut entries = vec![wgpu::BindGroupLayoutEntry {
        binding: 3,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
        count: None,
    }];
    if d.features().contains(regia_render::texture_table::TABLE_FEATURES) {
        entries.push(wgpu::BindGroupLayoutEntry {
            binding: 4,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: std::num::NonZeroU32::new(2),
        });
    }
    let groups = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("host group"),
        entries: &entries,
    });
    let layout = d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("host layout"),
        bind_group_layouts: &[Some(&groups)],
        immediate_size: 0,
    });
    let _ = d.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some("host compute"),
        layout: None,
        module: &module,
        entry_point: Some("advance"),
        compilation_options: Default::default(),
        cache: pipeline_cache::cache_for(d).as_deref(),
    });
    let ir = naga::front::wgsl::parse_str("@compute @workgroup_size(1) fn advance_ir() {}")
        .expect("synthetic composed module");
    let composed = d.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("composed module"),
        source: wgpu::ShaderSource::Naga(std::borrow::Cow::Owned(ir)),
    });
    let _ = d.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some("composed pass"),
        layout: None,
        module: &composed,
        entry_point: Some("advance_ir"),
        compilation_options: Default::default(),
        cache: pipeline_cache::cache_for(d).as_deref(),
    });
    let targets = [
        Some(wgpu::TextureFormat::Bgra8UnormSrgb.into()),
        Some(wgpu::TextureFormat::Rgba16Float.into()),
    ];
    for scale in [0.25, 0.75, 0.25] {
        let _ = d.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("host render"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("position"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions {
                    constants: &[("scale", scale)],
                    ..Default::default()
                },
            },
            primitive: Default::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState {
                count: 4,
                ..Default::default()
            },
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("color"),
                compilation_options: Default::default(),
                targets: &targets,
            }),
            multiview_mask: None,
            cache: pipeline_cache::cache_for(d).as_deref(),
        });
    }
}

#[test]
fn replay_recreates_host_descriptors_on_a_fresh_device_and_keys_the_stamp_by_contents() {
    let root = regia_test_utils::unique_temp_dir("window-prepare-record");
    let path = root.join("host-low.json");
    let cache = root.join("installation");
    let package = root.join("packaging");
    pipeline_cache::set_directory(Some(package));
    let mut capture = ScenePrepareRecording::new("courtyard", RenderProfilePreset::DesktopLow, "Low", &path)
        .expect("start before creating packaging device");
    let format = wgpu::TextureFormat::Bgra8UnormSrgb;
    let quality = FrameQuality {
        hdr_target: regia_render::HdrTarget::Rgba16f,
        msaa_samples: 4,
        ..FrameQuality::LAB
    };
    let flags = wgpu::InstanceFlags::from_build_config() | wgpu::InstanceFlags::DEBUG;
    regia_render::texture_table::set_device_level_request(regia_render::texture_table::TEXTURE_TABLE_LEVEL);
    let first = RenderDevice::headless_with_flags(flags).expect("packaging device");
    let backend = first.adapter.get_info().backend;
    let persistent_cache =
        first.device.features().contains(wgpu::Features::PIPELINE_CACHE) || backend == wgpu::Backend::Dx12;
    host_pipelines(&first);
    let count = capture.write(&first, format, &quality).expect("package record");
    assert_eq!(capture.result(), Some(Ok(count)));
    drop(first);

    let bytes = std::fs::read(&path).expect("open package artifact");
    let mut file: serde_json::Value = serde_json::from_slice(&bytes).expect("record");
    assert_eq!(file["msaa_samples"], 4);
    assert!(
        file["shaders"]
            .as_object()
            .expect("shaders")
            .values()
            .any(|s| s["Wgsl"]["source"] == SHADER && s["Wgsl"]["label"] == "host pass")
    );
    assert!(
        file["shaders"]
            .as_object()
            .expect("shaders")
            .values()
            .any(|s| s["Naga"].is_string())
    );
    let color_format = serde_json::to_value(format).expect("surface format");
    let hdr_format = serde_json::to_value(wgpu::TextureFormat::Rgba16Float).expect("HDR format");
    assert_eq!(file["window_format"], color_format);
    assert_eq!(file["prepare_format"], color_format);
    assert_eq!(file["hdr_format"], hdr_format);
    let pipelines = file["pipelines"].as_array().expect("pipeline descriptors");
    assert!(
        pipelines
            .iter()
            .any(|p| p["kind"]["Compute"]["stage"]["entry"] == "advance")
    );
    let stages: Vec<_> = file["pipelines"]
        .as_array()
        .expect("pipelines")
        .iter()
        .filter_map(|p| p["kind"].get("Render"))
        .filter(|p| p["vertex"]["entry"] == "position")
        .collect();
    assert_eq!(
        stages.len(),
        2,
        "same label with distinct specialization constants, duplicate removed"
    );
    let mut scales: Vec<_> = stages
        .iter()
        .map(|s| {
            s["vertex"]["constants"]["scale"]
                .as_f64()
                .expect("vertex override")
        })
        .collect();
    scales.sort_by(f64::total_cmp);
    assert_eq!(scales, [0.25, 0.75]);
    for stage in stages {
        assert_eq!(stage["targets"].as_array().expect("MRT targets").len(), 2);
        assert_eq!(stage["targets"][0]["format"], color_format);
        assert_eq!(stage["targets"][1]["format"], hdr_format);
        assert_eq!(stage["multisample"]["count"], 4);
    }
    assert!(
        pipelines
            .iter()
            .any(|p| p["kind"]["Render"]["vertex"]["entry"] == "position"
                && p["layout"]["groups"][0][0]["binding"] == 3)
    );
    let record = PrepareRecord::read(&path).expect("read shipped record");
    assert_eq!(
        (record.scene(), record.tier(), record.pipeline_count()),
        ("courtyard", "Low", count)
    );
    let mut request = PrepareRequest::new(&cache);
    request.nice = false;
    let mut records = vec![record];
    assert_eq!(records[0].profile(), RenderProfilePreset::DesktopLow.name());
    request.profile = Some(RenderProfilePreset::DesktopHigh);
    let mismatch = prepare::run_with_records(&request, &records, |_| {})
        .expect_err("explicit profile must match the recording");
    assert!(mismatch.to_string().contains("recorded for"));
    request.profile = None;
    let units = request.units_with_records(&records);
    assert!(!cache.exists(), "package capture cannot seed the installer cache");
    let replay_path = root.join("observed-install.json");
    let mut observer = ScenePrepareRecording::new(
        "installation",
        RenderProfilePreset::DesktopLow,
        "Low",
        &replay_path,
    )
    .expect("observe the installer device independently");
    pipeline_cache::set_directory(Some(cache.clone()));
    let installed = RenderDevice::headless_with_flags(flags).expect("installer device");
    if !persistent_cache {
        let error = prepare::run_on_with_records(&installed, &request, &records, |_| {})
            .expect_err("a record needs persistent cache support");
        assert!(error.to_string().contains("persistent"));
        assert!(!prepare::stamp_path(&cache).exists());
        std::fs::remove_dir_all(root).expect("cleanup");
        return;
    }
    let report = prepare::run_on_with_records(&installed, &request, &records, |_| {})
        .expect("prepare on a new device, no host loader");
    observer
        .write(&installed, format, &quality)
        .expect("observe actual installer creations");
    let actual: serde_json::Value =
        serde_json::from_slice(&std::fs::read(replay_path).expect("installed artifact"))
            .expect("installed descriptors");
    let installed_pipelines = actual["pipelines"].as_array().expect("installed pipelines");
    for pipeline in file["pipelines"].as_array().expect("packaging pipelines") {
        assert!(
            installed_pipelines.contains(pipeline),
            "installer never built {pipeline}"
        );
    }
    assert!(
        !prepare::host_status_with_records(&request, &records, &installed.adapter.get_info())
            .expect("read installed scene status")
            .needed
    );
    drop(installed);
    regia_render::texture_table::set_device_level_request(0);
    assert!(!report.skipped);
    assert_eq!(report.units, units);
    if backend == wgpu::Backend::Vulkan {
        let cache_file = report.cache_path.as_ref().expect("Vulkan pipeline cache enabled");
        assert!(std::fs::metadata(cache_file).expect("local cache").len() > 0);
        let stamp_path = prepare::stamp_path(&cache);
        let original = std::fs::read(&stamp_path).expect("record stamp");
        let mut stamp: serde_json::Value = serde_json::from_slice(&original).expect("valid stamp");
        let key = stamp["key"].as_str().expect("device key");
        let uuid = key
            .lines()
            .find_map(|l| l.strip_prefix("pipeline_cache_uuid="))
            .expect("the record stamp identifies the native Vulkan cache implementation");
        assert_eq!(uuid.len(), 32);
        stamp["key"] = key.replace(uuid, "different-driver-cache-uuid").into();
        regia_test_utils::write_atomic(&stamp_path, &serde_json::to_vec(&stamp).expect("new stamp"))
            .expect("simulate another display session");
        assert!(
            !prepare::stamp_is_current_with_records(&request, &records)
                .expect("another Vulkan UUID must replay")
        );
        regia_test_utils::write_atomic(&stamp_path, &original).expect("restore stamp");
    } else {
        let dxil = pipeline_cache::dxil_cache_report().expect("DX12 compiler cache enabled");
        assert!(dxil.writes > 0);
    }
    assert!(prepare::stamp_is_current_with_records(&request, &records).expect("check cache and stamp"));
    assert!(
        prepare::run_with_records(&request, &records, |_| {})
            .expect("headless installer rerun")
            .skipped
    );
    if let Some(path) = &report.cache_path {
        let path = std::path::Path::new(path);
        let saved = std::fs::read(path).expect("read the installer cache");
        regia_test_utils::write_atomic(path, b"damaged cache").expect("replace cache");
        assert!(
            !prepare::stamp_is_current_with_records(&request, &records)
                .expect("a damaged cache invalidates its stamp")
        );
        regia_test_utils::write_atomic(path, &saved).expect("restore cache");
        assert!(
            prepare::stamp_is_current_with_records(&request, &records)
                .expect("restored cache and stamp match")
        );
    }
    file["tier"] = "customized-low".into();
    regia_test_utils::write_atomic(&path, &serde_json::to_vec(&file).expect("changed tier"))
        .expect("replace");
    records = vec![PrepareRecord::read(&path).expect("changed record")];
    assert!(
        !prepare::stamp_is_current_with_records(&request, &records).expect("changed bytes invalidate stamp")
    );
    assert!(
        !prepare::run_with_records(&request, &records, |_| {})
            .expect("installer requests the recorded texture-array feature on its own device")
            .skipped
    );
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn rejects_incompatible_and_incomplete_scene_records_before_replay() {
    let root = regia_test_utils::unique_temp_dir("prepare-record-input");
    let path = root.join("host.json");
    let mut file = serde_json::json!({
        "version": 1,
        "engine_shaders": pipeline_cache::engine_shader_hash(),
        "scene": "courtyard",
        "profile": RenderProfilePreset::DesktopLow.name(),
        "tier": "Low",
        "window_format": "bgra8unorm-srgb",
        "prepare_format": "bgra8unorm-srgb",
        "hdr_format": "rgba16float",
        "msaa_samples": 1,
        "ray_queries": false,
        "shaders": {},
        "pipelines": []
    });
    let rejected = |file: &serde_json::Value, why: &str| {
        regia_test_utils::write_atomic(&path, &serde_json::to_vec(file).expect("fixture JSON"))
            .expect("write fixture");
        let error = PrepareRecord::read(&path)
            .expect_err("invalid capture must fail")
            .to_string();
        assert!(error.contains("host.json") && error.contains(why), "{error}");
    };
    file["version"] = 2.into();
    rejected(&file, "version or engine shader build differs");
    file["version"] = 1.into();
    rejected(&file, "no scene, tier or pipelines");
    file["pipelines"] = serde_json::json!([{
        "label": "custom compute",
        "layout": {"groups": [], "immediate_size": 0},
        "kind": {"Compute": {"stage": {
            "shader": "host-compute", "entry": "main", "constants": {}, "zero_initialize": true
        }}}
    }]);
    rejected(&file, "references an absent shader");
    file["shaders"]["host-compute"] = serde_json::json!({
        "Wgsl": {"label": "host", "source": "@compute @workgroup_size(1) fn main() {}"}
    });
    rejected(&file, "shader digest mismatch");
    std::fs::remove_dir_all(root).expect("remove fixture");
}
