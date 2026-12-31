// SPDX-License-Identifier: MPL-2.0
//! Moved guides reach the drawn fibers, per groom, and the authored shape comes back exactly.
use std::sync::Arc;

use regia_asset::groom::{GroomAsset, GroomGuideCurve, GroomInterpolation, GroomShading};
use regia_core::math::Vec3;
use regia_render::hair::strands::StrandGroom;
use regia_render::{
    DirectionalLightUniform, FrameRenderer, LabMaterial, LabMesh, LabScene, LabVertex, RenderDevice,
};

fn lock() -> StrandGroom {
    let guides = (-6..=6)
        .map(|col| {
            let x = 0.002 * col as f32;
            GroomGuideCurve {
                group: "lock".into(),
                points: vec![[x, 0.08, 0.0], [x, 0.0, 0.0], [x, -0.08, 0.0]],
                widths: vec![0.002; 3],
                root_binding: None,
            }
        })
        .collect();
    StrandGroom::from_asset(&GroomAsset {
        format_version: 1,
        name: "lock".into(),
        binding_mesh: None,
        guides,
        interpolation: GroomInterpolation::default(),
        shading: GroomShading::default(),
    })
    .expect("valid lock")
}

fn scene(groom: &Arc<StrandGroom>) -> LabScene {
    let vertices = [[-0.1, -0.1, 0.], [0.1, -0.1, 0.], [0., 0.1, 0.]]
        .map(|p| LabVertex::from_pos_normal_uv(p, [0., 0., 1.], [0., 0.]))
        .to_vec();
    LabScene {
        width: 192,
        height: 192,
        eye: [0., 0., 0.4],
        target: [0.; 3],
        fov_y: 0.6,
        near: 0.01,
        far: 6.0,
        depth_prepass: true,
        double_sided: true,
        exposure_ev: 12.0,
        directional: DirectionalLightUniform::new([-0.3, -0.5, -1.0], [1.; 3], 24_000.),
        ibl: false,
        ambient_lux: 12_000.0,
        directional_shadows: false,
        local_lights: vec![],
        post: None,
        meshes: vec![LabMesh {
            vertices,
            indices: vec![0, 1, 2],
            ..LabMesh::unskinned()
        }],
        materials: vec![LabMaterial {
            strands: Some(groom.clone()),
            ..LabMaterial::default()
        }],
    }
}

#[test]
fn moved_guides_change_the_drawn_fibers_and_clearing_restores_them() {
    let device = RenderDevice::shared_headless().expect("headless render device");
    let groom = Arc::new(lock());
    let twin = Arc::new(groom.fork());
    let mut renderer = FrameRenderer::new();
    let mut draw = |groom: &Arc<StrandGroom>| {
        let frame = renderer
            .render_offscreen(&device, &scene(groom).as_frame_scene())
            .expect("fiber frame");
        assert!(renderer.visible_hair_strands() > 0);
        frame.pixels
    };
    // Mean change of the red channel in the columns right of the lock, over the lower half.
    let right_of_lock = |a: &[u8], b: &[u8]| {
        let mut sum = 0.0;
        for row in 110..150 {
            for col in 112..160 {
                let at = 4 * (row * 192 + col);
                sum += f32::from(a[at].abs_diff(b[at]));
            }
        }
        sum / (40.0 * 48.0)
    };
    let rest = draw(&groom);
    assert_eq!(rest, draw(&groom), "the same pose draws the same image");

    let swept: Vec<Vec3> = groom
        .rest_guides()
        .iter()
        .map(|p| *p + Vec3::X * (0.08 - p.y) * 0.5)
        .collect();
    groom.set_guides(&swept).expect("same point count");
    let moved = draw(&groom);
    let change = right_of_lock(&rest, &moved);
    assert!(change > 4.0, "the tips swing into view on the right: {change}");
    assert_eq!(draw(&twin), rest, "a fork keeps its own pose");

    groom.clear_pose();
    assert_eq!(draw(&groom), rest, "the authored shape comes back");
}
