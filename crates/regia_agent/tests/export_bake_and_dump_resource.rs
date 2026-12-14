// SPDX-License-Identifier: MPL-2.0
//! Headless end-to-end tests for `level.export_bake` on a live level and `seeing.dump_resource`
//! on a headless/software render device (KI61-8, ADR-12191).
//!
//! Both go through the real agent dispatcher (`regia_agent::call_local`) with
//! `AgentSettings::project_dir` set and a distinct process working directory, verifying both
//! real outputs and project-path confinement end to end.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use regia_agent::protocol::RpcError;
use regia_agent::{AgentSettings, LocalReply, call_local};
use regia_app::prelude::*;
use regia_core::id::Guid;
use regia_core::math::{Affine3A, Vec3};
use regia_render::{
    DirectionalLightUniform, FrameQuality, FrameRenderer, LabMaterial, LabMesh, LabScene, MeshSource,
    PostSettings, RenderDevice, RenderProfile, RenderProfilePreset, box_mesh, set_debug_readback,
};
use regia_scene::components::{EntityGuid, GiMobility};
use regia_scene::level::{AtmospherePreset as ScenePreset, LevelBakedGi, LevelSettings, LevelTimeOfDay};
use regia_scene::transform::GlobalTransform;
use serde_json::{Value, json};

static CWD_LOCK: Mutex<()> = Mutex::new(());

struct Sandbox {
    project: PathBuf,
    cwd: PathBuf,
    prev: PathBuf,
    _lock: MutexGuard<'static, ()>,
}

impl Sandbox {
    fn enter(tag: &str) -> Self {
        let lock = CWD_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let project = regia_test_utils::unique_temp_dir(&format!("agent-e2e-project-{tag}"));
        let cwd = regia_test_utils::unique_temp_dir(&format!("agent-e2e-cwd-{tag}"));
        let prev = std::env::current_dir().expect("cwd");
        std::env::set_current_dir(&cwd).expect("chdir into private cwd");
        Self {
            project,
            cwd,
            prev,
            _lock: lock,
        }
    }

    fn world(&self) -> World {
        let mut world = World::new();
        world.insert_resource(AgentSettings {
            project_dir: Some(self.project.clone()),
        });
        world.insert_resource(Time::default());
        world
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::env::set_current_dir(&self.prev);
        let _ = fs::remove_dir_all(&self.project);
        let _ = fs::remove_dir_all(&self.cwd);
    }
}

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
    match call_local(world, method, params, None) {
        LocalReply::Done(result) => result,
        LocalReply::Pending(_) => panic!("{method} deferred unexpectedly"),
    }
}

fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(entries) = fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_symlink() || !kind.is_dir() {
                out.push(path);
            } else {
                stack.push(path);
            }
        }
    }
    out.sort();
    out
}

/// Headless end-to-end test of `level.export_bake` on a live level through `call_local`:
/// exports the bake description and stamp inside `AgentSettings::project_dir`, keeps `cwd`
/// empty, round-trips through `level.get_baked_gi`, and refuses escaping paths and symlinks.
#[test]
fn level_export_bake_headless_e2e_on_live_level() {
    let sandbox = Sandbox::enter("export-bake");
    fs::create_dir_all(sandbox.project.join("assets/meshes")).expect("meshes dir");
    regia_test_utils::write_atomic(
        &sandbox.project.join("assets/meshes/crate.gltf"),
        br#"{"asset":{"version":"2.0"}}"#,
    )
    .expect("mesh fixture");

    let mut world = sandbox.world();
    let mut settings = LevelSettings::default();
    settings.atmosphere.preset = ScenePreset::Airless;
    settings.atmosphere.sun_illuminance_lux = Some(4_400.0);
    settings.atmosphere.time_of_day = Some(LevelTimeOfDay::default());
    settings.look.baked_gi = Some(LevelBakedGi {
        volume: "maps/courtyard.fgiv".into(),
        ..LevelBakedGi::default()
    });
    world.insert_resource(settings);
    world.spawn((
        EntityGuid(Guid::from_u128(101)),
        GiMobility::Static,
        MeshSource::new("assets/meshes/crate.gltf", ""),
        GlobalTransform(Affine3A::from_translation(Vec3::new(1.5, 0.5, -2.0))),
    ));
    world.spawn((
        EntityGuid(Guid::from_u128(102)),
        GiMobility::Dynamic,
        MeshSource::new("assets/meshes/crate.gltf", ""),
        GlobalTransform(Affine3A::IDENTITY),
    ));

    let out = call(&mut world, "level.export_bake", json!({})).expect("level.export_bake");
    assert_eq!(out["ok"], true, "{out}");
    assert_eq!(out["desc"], "bake/courtyard.bake.ron", "{out}");
    assert_eq!(out["statics"], 1, "{out}");
    assert_eq!(out["skipped"], 1, "{out}");
    let desc = sandbox.project.join("bake/courtyard.bake.ron");
    let stamp = sandbox.project.join("bake/courtyard.bake.stamp.json");
    assert!(desc.is_file(), "expected {}", desc.display());
    assert!(stamp.is_file(), "expected {}", stamp.display());
    assert!(
        files_under(&sandbox.cwd).is_empty(),
        "export must not touch cwd: {:?}",
        files_under(&sandbox.cwd)
    );

    let status = call(&mut world, "level.get_baked_gi", json!({})).expect("level.get_baked_gi");
    assert_eq!(status["bake_input_stale"], false, "{status}");
    assert_eq!(status["bake_input_hash"], out["hash"], "{status}");

    let custom = call(
        &mut world,
        "level.export_bake",
        json!({ "path": "bake/custom.bake.ron" }),
    )
    .expect("custom path");
    assert_eq!(custom["desc"], "bake/custom.bake.ron");
    assert!(sandbox.project.join("bake/custom.bake.ron").is_file());

    // Lexical escapes must be refused without touching cwd.
    for bad in ["../escape.bake.ron", "/tmp/escape.bake.ron", "bake/NUL.bake.ron"] {
        let err = call(&mut world, "level.export_bake", json!({ "path": bad })).expect_err(bad);
        assert_eq!(
            err.data.as_ref().and_then(|d| d["reason"].as_str()),
            Some("export_path_invalid"),
            "{bad}: {err:?}"
        );
    }

    #[cfg(unix)]
    {
        let outside = regia_test_utils::unique_temp_dir("agent-e2e-export-bake-out");
        std::os::unix::fs::symlink(&outside, sandbox.project.join("link_out")).expect("dir symlink");
        let err = call(
            &mut world,
            "level.export_bake",
            json!({ "path": "link_out/escaped.bake.ron" }),
        )
        .expect_err("symlink dir escape");
        assert_eq!(
            err.data.as_ref().and_then(|d| d["reason"].as_str()),
            Some("export_path_invalid")
        );
        assert!(files_under(&outside).is_empty());

        std::os::unix::fs::symlink(
            outside.join("dangling.bake.ron"),
            sandbox.project.join("bake/dangling.bake.ron"),
        )
        .expect("dangling symlink");
        let err = call(
            &mut world,
            "level.export_bake",
            json!({ "path": "bake/dangling.bake.ron" }),
        )
        .expect_err("dangling symlink target");
        assert_eq!(
            err.data.as_ref().and_then(|d| d["reason"].as_str()),
            Some("export_path_invalid")
        );
        assert!(files_under(&outside).is_empty());
        let _ = fs::remove_dir_all(&outside);
    }

    assert!(files_under(&sandbox.cwd).is_empty());
}

/// Headless end-to-end test of `seeing.dump_resource` on a software/headless render device
/// (`RenderDevice::shared_headless()`, no display): renders one offscreen frame with debug
/// readback enabled, lists and dumps the HDR target through `call_local`, checks EXR magic
/// bytes and `project_dir` confinement, and refuses escaping `out_dir` paths.
#[test]
fn seeing_dump_resource_headless_e2e_on_software_device() {
    let Ok(device) = RenderDevice::shared_headless() else {
        eprintln!("skipped seeing_dump_resource_headless_e2e: no headless adapter");
        return;
    };
    let sandbox = Sandbox::enter("dump-resource");
    set_debug_readback(true);

    let (vertices, indices) = box_mesh([1.0, 1.0, 1.0]);
    let lab = LabScene {
        width: 64,
        height: 48,
        eye: [0.0, 1.5, 4.5],
        target: [0.0, 0.0, 0.0],
        fov_y: 0.9,
        near: 0.1,
        far: 100.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 14.0,
        ambient_lux: 8_000.0,
        double_sided: false,
        post: Some(PostSettings {
            auto_exposure: false,
            exposure_ev: 14.0,
            ..PostSettings::default()
        }),
        directional: DirectionalLightUniform::new([-0.4, -0.8, -0.3], [1.0; 3], 60_000.0),
        local_lights: Vec::new(),
        materials: vec![LabMaterial::default()],
        meshes: vec![LabMesh {
            vertices,
            indices,
            material: 0,
            ..LabMesh::unskinned()
        }],
    };
    let quality = FrameQuality::from_profile(&RenderProfile::from_preset(RenderProfilePreset::DesktopHigh));
    let frame = lab.as_frame_scene_with_quality(quality);
    let mut renderer = FrameRenderer::new();
    renderer
        .render_offscreen(&device, &frame)
        .expect("headless offscreen frame");

    let mut world = sandbox.world();
    world.insert_resource(device);

    let listed = call(
        &mut world,
        "seeing.list_resources",
        json!({ "label": "frame hdr" }),
    )
    .expect("seeing.list_resources");
    let resources = listed["resources"].as_array().expect("resources array");
    assert!(
        resources
            .iter()
            .any(|r| r["label"] == "frame hdr" && r["copyable"] == true),
        "expected copyable frame hdr in {listed}"
    );

    let dumped = call(
        &mut world,
        "seeing.dump_resource",
        json!({ "label": "frame hdr", "out_dir": "dumps" }),
    )
    .expect("seeing.dump_resource");
    assert_eq!(dumped["label"], "frame hdr", "{dumped}");
    assert_eq!(dumped["format"], "exr", "{dumped}");
    assert_eq!(dumped["width"], 64, "{dumped}");
    assert_eq!(dumped["height"], 48, "{dumped}");
    assert!(dumped["bytes"].as_u64().unwrap_or(0) > 4, "{dumped}");

    let written = PathBuf::from(dumped["path"].as_str().expect("path string"));
    assert!(written.is_file(), "dumped file missing: {}", written.display());
    assert!(
        written.starts_with(&sandbox.project),
        "dumped file {} must stay under project {}",
        written.display(),
        sandbox.project.display()
    );
    let bytes = fs::read(&written).expect("read dumped EXR");
    assert_eq!(
        &bytes[..4],
        &20_000_630u32.to_le_bytes(),
        "dumped HDR resource must carry EXR magic bytes"
    );
    assert!(
        files_under(&sandbox.cwd).is_empty(),
        "dump_resource must not touch cwd: {:?}",
        files_under(&sandbox.cwd)
    );

    let err = call(
        &mut world,
        "seeing.dump_resource",
        json!({ "label": "frame hdr", "out_dir": "../escape" }),
    )
    .expect_err("lexical out_dir escape");
    assert_eq!(err.data.as_ref().and_then(|d| d["code"].as_str()), Some("F0002"));

    #[cfg(unix)]
    {
        // `seeing.dump_resource` uses `allowed_path` (project_dir, temp_dir, or output_roots),
        // so test a symlink escaping outside every allowed root (same rule as `req_path.rs`).
        std::os::unix::fs::symlink("/", sandbox.project.join("dump_link")).expect("symlink");
        let err = call(
            &mut world,
            "seeing.dump_resource",
            json!({ "label": "frame hdr", "out_dir": "dump_link/etc/regia-escape" }),
        )
        .expect_err("symlink out_dir escape");
        assert_eq!(err.data.as_ref().and_then(|d| d["code"].as_str()), Some("F0002"));
        assert_eq!(
            err.data.as_ref().and_then(|d| d["path_reason"].as_str()),
            Some("path_escapes")
        );
    }

    assert!(files_under(&sandbox.cwd).is_empty());
}
