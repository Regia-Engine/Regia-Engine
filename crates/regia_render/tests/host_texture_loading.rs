// SPDX-License-Identifier: MPL-2.0
//! Reloadable material images under a CPU budget before the renderer exists.

mod host_mesh_support;

use regia_render::host_memory::{HostMemoryBudget, set_host_budget_override};
use regia_render::{CpuRetention, LabMaterial, MaterialImage, MaterialImages, ReloadedImage, SharedImage};

static BUDGET: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn run_scene(side: u32, count: usize, cap: u64) {
    let _lock = BUDGET.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let size = side as usize * side as usize * 4;
    set_host_budget_override(Some(HostMemoryBudget {
        cpu_mesh_bytes: u64::MAX,
        cpu_texture_bytes: cap,
    }));
    let mut scene = Vec::new();
    for index in 0..count {
        let texel = (96 + index % 128) as u8;
        let image = SharedImage::rgba(side, side, vec![texel; size], true)
            .expect("valid RGBA image")
            .with_reload(move || {
                Ok(ReloadedImage {
                    rgba: vec![texel; size],
                    compressed: None,
                })
            })
            .cpu_retention(CpuRetention::AfterUpload);
        scene.push(LabMaterial {
            unlit: true,
            images: MaterialImages {
                albedo: Some(MaterialImage::Shared(image)),
                ..MaterialImages::EMPTY
            },
            ..LabMaterial::default()
        });
        if side > 256 {
            eprintln!(
                "loaded={} rss={:?} peak_rss={:?}",
                index + 1,
                regia_render::process_rss_bytes(),
                regia_render::process_peak_rss_bytes()
            );
        }
    }
    let images = scene.iter().map(|material| match &material.images.albedo {
        Some(MaterialImage::Shared(image)) => image,
        _ => panic!("missing scene albedo"),
    });
    let retained: usize = images.map(SharedImage::source_bytes).sum();
    assert!(
        retained as u64 <= cap,
        "scene retains {retained} bytes under {cap} byte cap"
    );
    if std::env::var_os("REGIA_DRAW_TEXTURE_SCENE").is_some() {
        draw_grid(&scene);
    }
    let mut restored = 0;
    for (index, material) in scene.into_iter().enumerate() {
        let Some(MaterialImage::Shared(image)) = material.images.albedo else {
            panic!("missing scene albedo");
        };
        restored += usize::from(image.reload_source().expect("backing source"));
        assert_eq!(image.pixels()[size - 1], (96 + index % 128) as u8);
    }
    if side > 256 {
        eprintln!(
            "finished={count} restored={restored} retained_at_load={retained} peak_rss={:?}",
            regia_render::process_peak_rss_bytes()
        );
    }
    assert!(restored > 0, "an evicted source must be usable again");
    set_host_budget_override(None);
}

/// The complete material set sampled by one tile per texture, compared with one-texel controls.
fn draw_grid(materials: &[LabMaterial]) {
    let device = regia_render::RenderDevice::headless().expect("headless device");
    let mut grid = host_mesh_support::grid_scene();
    grid.exposure_ev = 0.0;
    grid.double_sided = true;
    grid.meshes = (0..materials.len())
        .map(|i| regia_render::LabMesh {
            vertices: host_mesh_support::tile_vertices(i as u32, 4),
            indices: host_mesh_support::TILE_INDICES.to_vec(),
            material: i,
            ..regia_render::LabMesh::unskinned()
        })
        .collect();
    grid.materials = materials.to_vec();
    let render = |scene: &regia_render::LabScene| {
        regia_render::FrameRenderer::new()
            .render_offscreen(&device, &scene.as_frame_scene())
            .expect("grid frame")
            .pixels
    };
    let actual = render(&grid);
    for (i, mat) in grid.materials.iter_mut().enumerate() {
        let value = (96 + i % 128) as u8;
        mat.images.albedo = Some(MaterialImage::Shared(
            SharedImage::rgba(1, 1, vec![value; 4], true).expect("reference texel"),
        ));
    }
    let expected = render(&grid);
    assert!(expected.as_chunks::<4>().0.iter().any(|pixel| pixel[0] > 40));
    assert!(
        actual == expected,
        "every reloaded tile matches its uniform-color control"
    );
    eprintln!(
        "first_frame_tiles={} peak_rss={:?}",
        materials.len(),
        regia_render::process_peak_rss_bytes()
    );
}

#[test]
fn reloadable_scene_fits_before_the_first_upload() {
    run_scene(32, 12, 2 * 32 * 32 * 4);
}

#[test]
#[ignore = "run in a 2500 MiB cgroup with swap disabled"]
fn texture_heavy_scene_loads_within_2500_mib() {
    run_scene(4096, 48, 256 << 20);
}
