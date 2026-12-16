// SPDX-License-Identifier: MPL-2.0
//! Fixed-root, two-joint panels for held-screen regression checks.

use regia_core::glam::{Mat4, Vec3};
use regia_render::{
    DirectionalLightUniform, FrameQuality, FrameRenderer, FrameScene, JointMatrix, LabMaterial, LabMesh,
    LabScene, LabVertex, PostSettings, RenderDevice, SsaoMode,
};

/// More than the renderer's 32-frame temporal convergence window.
pub const HOLD: usize = 40;

pub fn fixture(single_joint: bool) -> LabScene {
    let vertices: Vec<_> = [
        ([-0.9, -0.3, 0.0], 0),
        ([-0.1, -0.3, 0.0], 1),
        ([-0.1, 0.3, 0.0], 1),
        ([-0.9, 0.3, 0.0], 0),
    ]
    .into_iter()
    .map(|(p, joint)| {
        let mut v = LabVertex::from_pos_normal_uv(p, [0.0, 0.0, 1.0], [0.0; 2]);
        v.joints = [if single_joint { 0 } else { joint }, 0, 0, 0];
        v.weights = [1.0, 0.0, 0.0, 0.0];
        v
    })
    .collect();
    let panel = LabMesh {
        vertices,
        indices: vec![0, 1, 2, 0, 2, 3],
        material: 0,
        joints: vec![JointMatrix::identity(); if single_joint { 1 } else { 2 }],
        ..LabMesh::unskinned()
    };
    let mut other = panel.clone();
    other.model = Mat4::from_translation(Vec3::new(1.0, 0.0, -0.1)).to_cols_array_2d();
    LabScene {
        width: 96,
        height: 64,
        eye: [0.0, 0.0, 3.0],
        target: [0.0; 3],
        fov_y: 0.9,
        near: 0.05,
        far: 20.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 12.0,
        ambient_lux: 2000.0,
        double_sided: false,
        post: Some(PostSettings {
            exposure_ev: 12.0,
            bloom: false,
            ..PostSettings::golden_deterministic()
        }),
        directional: DirectionalLightUniform::new([0.0, -0.3, -1.0], [1.0; 3], 20000.0),
        local_lights: vec![],
        materials: vec![LabMaterial {
            base_color: [0.8, 0.2, 0.1, 1.0],
            roughness: 0.3,
            ..LabMaterial::default()
        }],
        meshes: vec![panel, other],
    }
}

pub fn quality(taa: bool, reuse: bool) -> FrameQuality {
    FrameQuality {
        screen_space_gi: true,
        paged_sun_shadows: reuse,
        ssr: true,
        ssao: SsaoMode::GtaoHalfRes,
        taau: taa,
        ..FrameQuality::LAB
    }
}

pub fn frame(scene: &LabScene, taa: bool, reuse: bool) -> FrameScene<'_> {
    let mut frame = scene.as_frame_scene_with_quality(quality(taa, reuse));
    // The lab's content-derived keys must not hide a missing palette invalidation.
    for (i, mesh) in frame.meshes.iter_mut().enumerate() {
        mesh.mesh_key = 100 + i as u64;
        mesh.material_key = 200;
        mesh.object_key = 300 + i as u64;
    }
    frame
}

pub fn render(
    renderer: &mut FrameRenderer,
    device: &RenderDevice,
    scene: &LabScene,
    taa: bool,
    reuse: bool,
) -> Vec<u8> {
    renderer
        .render_offscreen(device, &frame(scene, taa, reuse))
        .expect("fixture frame")
        .pixels
}

pub fn hold(renderer: &mut FrameRenderer, device: &RenderDevice, scene: &LabScene, taa: bool) -> Vec<u8> {
    let mut image = Vec::new();
    for _ in 0..HOLD {
        image = render(renderer, device, scene, taa, true);
    }
    image
}

pub fn assert_passes_refresh(renderer: &FrameRenderer) {
    let r = renderer.screen_pass_report();
    assert!(!r.screen_cache_hit, "changed pose reused composite: {r:?}");
    assert!(
        r.ssao && r.ssgi_gather && r.ssgi_composite && r.ssr,
        "changed pose must refresh AO, SSGI and SSR: {r:?}"
    );
}

/// Saves optional comparison artifacts outside the source tree; never creates a golden.
pub fn capture(name: &str, scene: &LabScene, pixels: &[u8]) {
    let Some(root) = std::env::var_os("REGIA_HELD_SKIN_CAPTURE_DIR") else {
        return;
    };
    let root = std::path::PathBuf::from(root);
    std::fs::create_dir_all(&root).expect("capture directory");
    let mut bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut bytes, scene.width, scene.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .write_header()
            .expect("PNG header")
            .write_image_data(pixels)
            .expect("PNG pixels");
    }
    regia_test_utils::write_atomic(&root.join(format!("{name}.png")), &bytes).expect("capture artifact");
}

/// The left half contains the animated panel; the right panel cannot satisfy this check.
pub fn assert_posed_region_changed(before: &[u8], after: &[u8], scene: &LabScene) {
    let stride = scene.width as usize * 4;
    let changed = before
        .chunks_exact(stride)
        .zip(after.chunks_exact(stride))
        .flat_map(|(a, b)| {
            a[..stride / 2]
                .as_chunks::<4>()
                .0
                .iter()
                .zip(b[..stride / 2].as_chunks::<4>().0)
        })
        .filter(|(a, b)| a != b)
        .count();
    eprintln!(
        "posed region: {changed} changed pixels in left half of {}x{}",
        scene.width, scene.height
    );
    assert!(changed > 0, "posed region froze after convergence");
}
