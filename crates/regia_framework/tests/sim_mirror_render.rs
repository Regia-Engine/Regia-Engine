// SPDX-License-Identifier: MPL-2.0
//! KI-GP-009 (ADR-10139): a mirrored mesh on the headless GPU (lavapipe), with no golden image.
//!
//! A sim that authors meshes in a left-handed frame mirrors them with
//! `SimHandedness::LeftHandedReflectX.mirror_mesh` (ADR-8456): positions and normals reflected
//! across X and every triangle's winding reversed. The camera sits on the mirror plane (on +Z,
//! looking down -Z), so the mirrored mesh must draw the original's pixels flipped left to right.
//! The material is single-sided, so a reflection that forgot the winding flip is culled and draws
//! nothing. Pixels are compared with the flipped original, so no golden is needed;
//! `REGIA_EVIDENCE_DIR=<dir>` writes `sim-mirror-<name>.png` for a golden.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use regia_app::prelude::*;
use regia_core::math::{Affine3A, Vec3};
use regia_ecs::ecs::system::RunSystemOnce;
use regia_framework::sim_coords::SimHandedness;
use regia_render::{
    Camera, CpuMaterial, CpuMesh, ExtractedFrame, FrameRenderer, LabVertex, MeshRenderer, RenderDevice,
};
use regia_scene::{GlobalTransform, Transform};

const SIZE: u32 = 128;
const CAMERA_Z: f32 = 2.0;

/// An asymmetric, single-sided shape facing +Z (counter-clockwise seen from the camera): a large
/// triangle right of center and a small one low on the left, so a flip is not the identity.
fn authored() -> regia_asset::CpuMesh {
    let positions = vec![
        [0.2, -0.2, 0.0],
        [1.3, -0.2, 0.0],
        [0.2, 1.1, 0.0],
        [-1.2, -0.9, 0.0],
        [-0.5, -0.9, 0.0],
        [-1.2, -0.3, 0.0],
    ];
    regia_asset::CpuMesh {
        normals: vec![[0.0, 0.0, 1.0]; positions.len()],
        uvs: vec![[0.0, 0.0]; positions.len()],
        indices: vec![0, 1, 2, 3, 4, 5],
        positions,
        ..regia_asset::CpuMesh::default()
    }
}

/// The asset mesh as the lab vertex mesh the frame draws.
fn lab(mesh: &regia_asset::CpuMesh) -> Arc<CpuMesh> {
    let vertices = mesh
        .positions
        .iter()
        .zip(&mesh.normals)
        .zip(&mesh.uvs)
        .map(|((p, n), uv)| LabVertex::from_pos_normal_uv(*p, *n, *uv))
        .collect();
    Arc::new(CpuMesh {
        vertices,
        indices: mesh.indices.clone(),
    })
}

/// Renders `mesh` alone (unlit red, single-sided) from the camera on the mirror plane and returns
/// the red mask, row-major.
fn render(device: &RenderDevice, mesh: &regia_asset::CpuMesh, name: &str) -> Vec<bool> {
    let mut app = App::new();
    app.add_plugins((regia_app::MinimalPlugins, regia_scene::ScenePlugin));
    let camera_at = Vec3::new(0.0, 0.0, CAMERA_Z);
    app.world_mut().spawn((
        Camera::default(),
        Transform::from_translation(camera_at),
        GlobalTransform(Affine3A::from_translation(camera_at)),
    ));
    let material = Arc::new(CpuMaterial {
        base_color: [1.0, 0.0, 0.0, 1.0],
        unlit: true,
        double_sided: false,
        ..CpuMaterial::default()
    });
    app.world_mut().spawn((
        Transform::IDENTITY,
        GlobalTransform(Affine3A::IDENTITY),
        MeshRenderer::new(lab(mesh), material),
    ));
    app.update();
    let world = app.world_mut();
    world.init_resource::<ExtractedFrame>();
    world
        .run_system_once(regia_render::extract_frame)
        .expect("extract");
    let extracted = world.resource::<ExtractedFrame>().clone();
    let scene = extracted.frame_scene(0, SIZE, SIZE);
    let mut renderer = FrameRenderer::new();
    let pixels = renderer.render_offscreen(device, &scene).expect("frame").pixels;
    if let Ok(dir) = regia_core::brand::env_var("REGIA_EVIDENCE_DIR") {
        std::fs::create_dir_all(&dir).expect("evidence dir");
        let path = std::path::Path::new(&dir).join(format!("sim-mirror-{name}.png"));
        let file = std::io::BufWriter::new(std::fs::File::create(&path).expect("create png"));
        let mut encoder = png::Encoder::new(file, SIZE, SIZE);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().expect("png header");
        writer.write_image_data(&pixels).expect("png data");
    }
    pixels
        .as_chunks::<4>()
        .0
        .iter()
        .map(|[r, g, b, _]| {
            *r > 100 && u32::from(*r) > 2 * u32::from(*g) && u32::from(*r) > 2 * u32::from(*b)
        })
        .collect()
}

fn at(mask: &[bool], x: i64, y: i64) -> Option<bool> {
    let size = i64::from(SIZE);
    if x < 0 || y < 0 || x >= size || y >= size {
        return None;
    }
    mask.get(usize::try_from(y * size + x).ok()?).copied()
}

/// The mask flipped left to right.
fn flipped(mask: &[bool]) -> Vec<bool> {
    let size = SIZE as usize;
    (0..size * size)
        .map(|i| {
            let (x, y) = (i % size, i / size);
            mask[y * size + (size - 1 - x)]
        })
        .collect()
}

/// Whether a pixel of `mask` touches a pixel of the other value (its edge, where the rasterizer's
/// tie rule may pick either side).
fn on_edge(mask: &[bool], x: i64, y: i64) -> bool {
    let here = at(mask, x, y);
    [(-1, 0), (1, 0), (0, -1), (0, 1)]
        .iter()
        .any(|(dx, dy)| at(mask, x + dx, y + dy).is_some_and(|v| Some(v) != here))
}

#[test]
fn a_mirrored_sim_mesh_draws_the_flipped_image() {
    let device = match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    };
    let original = authored();
    let mut mirrored = original.clone();
    SimHandedness::LeftHandedReflectX.mirror_mesh(&mut mirrored);
    // The same reflection without the winding flip: what a sim that converted positions only
    // would hand the renderer.
    let mut reflected_only = original.clone();
    for p in &mut reflected_only.positions {
        p[0] = -p[0];
    }

    let a = render(&device, &original, "original");
    let b = render(&device, &mirrored, "mirrored");
    let c = render(&device, &reflected_only, "reflected-only");

    let drawn = a.iter().filter(|v| **v).count();
    assert!(drawn > 400, "the original covers {drawn} pixels");
    // The shape is asymmetric, so the check below is not trivially true.
    let expected = flipped(&a);
    assert_ne!(a, expected, "the test shape must not be mirror-symmetric");
    let size = i64::from(SIZE);
    let mut interior_mismatch = Vec::new();
    let mut edge_mismatch = 0usize;
    for y in 0..size {
        for x in 0..size {
            if at(&b, x, y) == at(&expected, x, y) {
                continue;
            }
            if on_edge(&expected, x, y) {
                edge_mismatch += 1;
            } else {
                interior_mismatch.push((x, y));
            }
        }
    }
    assert!(
        interior_mismatch.is_empty(),
        "the mirrored mesh differs from the flipped original away from its edges at {} pixels, first {:?} \
         (did the winding flip reach the renderer?)",
        interior_mismatch.len(),
        interior_mismatch.first()
    );
    let mirrored_drawn = b.iter().filter(|v| **v).count();
    assert!(
        mirrored_drawn.abs_diff(drawn) <= edge_mismatch,
        "coverage {mirrored_drawn} vs {drawn}, {edge_mismatch} edge pixels differ"
    );
    // A reflection without the winding flip turns every triangle away from the camera, and a
    // single-sided material culls it: that is the mistake this test catches.
    let culled = c.iter().filter(|v| **v).count();
    assert_eq!(
        culled, 0,
        "a reflection that keeps the winding is back-facing and culled"
    );
}
