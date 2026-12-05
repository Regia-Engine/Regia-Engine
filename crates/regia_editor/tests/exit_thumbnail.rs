// SPDX-License-Identifier: MPL-2.0
//! The exit's project thumbnail under ADR-8886 (amending ADR-8190 (4)): it is the main viewport's
//! last presented frame read back (no renderer, no pipeline), the fallback render runs only when
//! the project has no picture yet, and a folder without `Regia.toml` gets nothing written into it.
//!
//! Regression: every exit rendered the thumbnail through the screenshot renderer slot, which
//! built every pipeline again (3.6-16.5 s on a Windows RTX 3080 Ti), and wrote
//! `.regia/project_thumbnail.png` into folders that were not projects. "No pipeline" is measured
//! with `pipelines_created_on_this_thread` (every engine creation site counts itself), not with a
//! clock.

use regia_ecs::prelude::*;
use regia_editor::recent_meta;
use regia_editor::samples_browser::{self, Roots};
use regia_editor::shell::EditorShell;
use regia_render::{OffscreenTarget, RenderDevice, pipeline_cache};

/// Serialises GPU use across this binary's test threads (ADR-1438).
static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn device() -> RenderDevice {
    match RenderDevice::shared_headless() {
        Ok(device) => device,
        Err(err) => panic!("no GPU adapter (install Mesa lavapipe or use WARP): {err}"),
    }
}

fn project(label: &str) -> (std::path::PathBuf, World) {
    let parent = regia_test_utils::unique_temp_dir(label);
    let mut world = World::new();
    let (created, _) = samples_browser::create_and_open(
        &mut world,
        &Roots::default(),
        "template/blank",
        &parent,
        Some("thumb_game"),
        true,
    )
    .expect("the template is copied and opened");
    let root = created.root.canonicalize().expect("root");
    (root, world)
}

fn capture_file(root: &std::path::Path) -> std::path::PathBuf {
    regia_core::brand::project_state_dir(root).join(recent_meta::VIEWPORT_THUMBNAIL)
}

/// A viewport-like LDR target (RGBA8, `COPY_SRC`) filled with one color.
fn solid_target(device: &RenderDevice, size: [u32; 2], rgba: [u8; 4]) -> OffscreenTarget {
    let texture = device.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("exit_thumbnail test frame"),
        size: wgpu::Extent3d {
            width: size[0],
            height: size[1],
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT
            | wgpu::TextureUsages::COPY_SRC
            | wgpu::TextureUsages::COPY_DST
            | wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    });
    let pixels: Vec<u8> = (0..size[0] * size[1]).flat_map(|_| rgba).collect();
    device.queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: &texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        &pixels,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(size[0] * 4),
            rows_per_image: Some(size[1]),
        },
        wgpu::Extent3d {
            width: size[0],
            height: size[1],
            depth_or_array_layers: 1,
        },
    );
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    OffscreenTarget {
        texture,
        view,
        width: size[0],
        height: size[1],
    }
}

#[test]
fn the_exit_thumbnail_is_the_last_presented_frame_and_builds_no_pipeline() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let (root, mut world) = project("exit-thumb-frame");
    let color = [200, 40, 10, 255];
    let target = solid_target(&device, [320, 180], color);
    regia_editor::last_viewport_frame::note(&mut world, &device, &target);
    assert!(regia_editor::last_viewport_frame::presented(&world));

    let mut shell = EditorShell::new(Some(device), Some(root.clone()));
    let before = pipeline_cache::pipelines_created_on_this_thread();
    shell.exit_cleanup_with(&mut world);
    assert_eq!(
        pipeline_cache::pipelines_created_on_this_thread(),
        before,
        "the exit thumbnail is a readback: no renderer, no pipeline"
    );
    let file = capture_file(&root);
    assert_eq!(
        recent_meta::thumbnail_source(&root).as_deref(),
        Some(file.as_path())
    );
    let picture = image::open(&file).expect("a PNG").to_rgba8();
    assert!(picture.width() <= recent_meta::THUMBNAIL_PX && picture.height() <= recent_meta::THUMBNAIL_PX);
    assert!(
        picture.width() > picture.height(),
        "the frame's aspect is kept: {}x{}",
        picture.width(),
        picture.height()
    );
    assert!(
        picture
            .pixels()
            .all(|p| p.0.iter().zip(color).all(|(a, b)| a.abs_diff(b) <= 1)),
        "the picture is the presented frame"
    );

    regia_editor::last_viewport_frame::clear(&mut world);
    assert!(!regia_editor::last_viewport_frame::presented(&world));
}

#[test]
fn a_frame_from_another_device_is_not_read() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let mut world = World::new();
    let target = solid_target(&device, [32, 32], [1, 2, 3, 255]);
    world.insert_resource(regia_editor::last_viewport_frame::LastViewportFrame {
        target,
        device_id: device.device_id().wrapping_add(1),
    });
    assert_eq!(
        regia_editor::last_viewport_frame::read(&world, &device).map(|frame| frame.is_some()),
        Ok(false)
    );
}

#[test]
fn an_exit_without_a_frame_keeps_the_existing_picture_and_renders_nothing() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let (root, mut world) = project("exit-thumb-kept");
    let earlier =
        recent_meta::save_viewport_thumbnail(&root, 16, 9, &[90u8; 16 * 9 * 4]).expect("an earlier picture");
    let bytes = std::fs::read(&earlier).expect("read");

    let mut shell = EditorShell::new(Some(device), Some(root.clone()));
    let before = pipeline_cache::pipelines_created_on_this_thread();
    shell.exit_cleanup_with(&mut world);
    assert_eq!(
        pipeline_cache::pipelines_created_on_this_thread(),
        before,
        "no frame and a picture already there: the exit renders nothing"
    );
    assert_eq!(
        std::fs::read(&earlier).expect("read"),
        bytes,
        "the picture is kept"
    );

    // Control: Save all (the explicit save) still renders when no frame was presented, and the
    // counter sees that render.
    let saved = shell
        .save_project_thumbnail(&mut world)
        .expect("the fallback render saves");
    assert_eq!(saved, earlier);
    assert!(
        pipeline_cache::pipelines_created_on_this_thread() > before,
        "the fallback render builds its renderer's pipelines"
    );
    assert_ne!(
        std::fs::read(&earlier).expect("read"),
        bytes,
        "the render replaced the picture"
    );
}

#[test]
fn a_folder_without_a_manifest_gets_no_thumbnail() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let folder = regia_test_utils::unique_temp_dir("exit-thumb-noproject")
        .canonicalize()
        .expect("folder");
    assert!(!regia_core::brand::is_project_root(&folder));
    let mut world = World::new();
    let target = solid_target(&device, [32, 32], [9, 9, 9, 255]);
    regia_editor::last_viewport_frame::note(&mut world, &device, &target);

    let mut shell = EditorShell::new(Some(device), Some(folder.clone()));
    let err = shell
        .save_project_thumbnail(&mut world)
        .expect_err("not a project");
    assert!(err.contains("Regia.toml"), "{err}");
    let before = pipeline_cache::pipelines_created_on_this_thread();
    shell.exit_cleanup_with(&mut world);
    assert_eq!(pipeline_cache::pipelines_created_on_this_thread(), before);
    assert!(
        !capture_file(&folder).exists(),
        "nothing is written into a non-project folder"
    );
}
