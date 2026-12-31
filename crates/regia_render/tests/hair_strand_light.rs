// SPDX-License-Identifier: MPL-2.0
//! Directional opacity and pigment controls on a receiver lock with a separate light blocker.
use std::sync::Arc;

use regia_asset::groom::{GroomAsset, GroomGuideCurve, GroomInterpolation, GroomShading};
use regia_render::hair::strands::StrandGroom;
use regia_render::{
    DirectionalLightUniform, FrameRenderer, LabMaterial, LabMesh, LabScene, LabVertex, PostSettings,
    RenderDevice,
};

fn sheet(blocks_light: bool, pigment: f32) -> LabScene {
    let mut guides = Vec::new();
    for layer in 0..5 {
        // Layers away from the receiver project to a different column for the camera.
        // Along the oblique light ray they either coincide with it, or miss it completely.
        let dz = if layer == 0 {
            0.0
        } else {
            0.032 + 0.004 * layer as f32
        };
        let dx = dz * 1.5 * if blocks_light { 1.0 } else { -1.0 };
        for col in -8..=8 {
            let x = dx + 0.002 * col as f32;
            guides.push(GroomGuideCurve {
                group: format!("sheet{layer}"),
                points: vec![[x, -0.105, dz], [x, 0.105, dz]],
                widths: vec![0.0036; 2],
                root_binding: None,
            });
        }
    }
    let groom = StrandGroom::from_asset(&GroomAsset {
        format_version: 1,
        name: String::new(),
        binding_mesh: None,
        guides,
        interpolation: GroomInterpolation {
            root_radius_m: 0.0003,
            strands_per_guide: 2,
            ..Default::default()
        },
        shading: GroomShading {
            melanin: pigment,
            per_strand_variation: 0.0,
            roughness: 0.44,
            cuticle_tilt: 0.025,
            ..Default::default()
        },
    })
    .expect("valid receiver and blockers");
    let vertices = [[-0.1, -0.1, 0.], [0.1, -0.1, 0.], [0., 0.1, 0.]]
        .map(|p| LabVertex::from_pos_normal_uv(p, [0., 0., 1.], [0., 0.]))
        .to_vec();
    LabScene {
        width: 192,
        height: 256,
        eye: [0., 0., 0.40],
        target: [0.; 3],
        fov_y: 0.46,
        near: 0.01,
        far: 6.0,
        depth_prepass: true,
        double_sided: true,
        ibl: false,
        exposure_ev: 12.0,
        ambient_lux: 0.0,
        directional_shadows: false,
        directional: DirectionalLightUniform::new([-1.5, 0., -1.], [1.; 3], 24_000.),
        local_lights: vec![],
        post: Some(PostSettings {
            enabled: true,
            exposure_ev: 12.,
            auto_exposure: false,
            bloom: false,
            taa: false,
            ..Default::default()
        }),
        meshes: vec![LabMesh {
            vertices,
            indices: vec![0, 1, 2],
            ..LabMesh::unskinned()
        }],
        materials: vec![LabMaterial {
            strands: Some(Arc::new(groom)),
            ..LabMaterial::default()
        }],
    }
}

#[test]
fn a_blocker_outside_the_camera_ray_shadows_fibers_and_melanin_attenuates_transmission() {
    let device = RenderDevice::shared_headless().expect("headless render device");
    let mut renderer = FrameRenderer::new();
    let mut measure = |scene: &LabScene| {
        renderer.request_hdr_capture();
        renderer
            .render_offscreen(&device, &scene.as_frame_scene())
            .expect("fiber frame");
        assert_eq!(renderer.visible_hair_strands(), 170);
        let hdr = renderer
            .take_hdr_capture(&device)
            .expect("read HDR")
            .expect("linear image");
        let mut sum = 0.0;
        for y in 108..148 {
            for x in 88..104 {
                let c = hdr.rgb[(y * scene.width + x) as usize];
                assert!(c.iter().all(|v| v.is_finite()));
                sum += 0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2];
            }
        }
        sum / (40 * 16) as f32
    };
    let open = measure(&sheet(false, 0.28));
    let blocked = measure(&sheet(true, 0.28));
    assert!(
        blocked < 0.90 * open,
        "light-ray blocker: open {open}, blocked {blocked}"
    );
    let mut back = sheet(false, 0.02);
    back.directional = DirectionalLightUniform::new([0.35, 0., 1.], [1.; 3], 24_000.);
    let pale = measure(&back);
    let mut pigmented = sheet(false, 0.92);
    pigmented.directional = back.directional;
    let dark = measure(&pigmented);
    assert!(
        dark < 0.8 * pale,
        "pigment under backlighting: pale {pale}, dark {dark}"
    );
    println!(
        "receiver luminance: open={open:.2}, shadow={blocked:.2}, backlit pale={pale:.2}, backlit dark={dark:.2}"
    );
}

#[test]
fn neighboring_guides_interpolate_lengths_without_sliding_zero_radius_roots() {
    let device = RenderDevice::shared_headless().expect("headless render device");
    let mut scene = sheet(false, 0.12);
    let guides = [-0.04, 0.04]
        .into_iter()
        .map(|x| GroomGuideCurve {
            group: "part".into(),
            points: vec![[x, 0.07, 0.], [x, -0.07, 0.]],
            widths: vec![0.001, 0.001],
            root_binding: None,
        })
        .collect();
    let groom = StrandGroom::from_asset(&GroomAsset {
        format_version: 1,
        name: "root separation".into(),
        binding_mesh: None,
        guides,
        interpolation: GroomInterpolation {
            root_radius_m: 0.0,
            strands_per_guide: 256,
            clumping: 0.0,
            ..Default::default()
        },
        shading: GroomShading::default(),
    })
    .expect("two parallel guides");
    scene.materials[0].strands = Some(Arc::new(groom));
    scene.ambient_lux = 8_000.0;
    let mut renderer = FrameRenderer::new();
    let fibers = renderer
        .render_offscreen(&device, &scene.as_frame_scene())
        .expect("fiber image");
    scene.meshes.clear();
    let empty = renderer
        .render_offscreen(&device, &scene.as_frame_scene())
        .expect("background");
    let difference = |first_row: usize| {
        let mut sum = 0.0;
        for row in first_row..first_row + 6 {
            for col in 63..81 {
                let offset = 4 * (row * scene.width as usize + col);
                sum += fibers.pixels[offset].abs_diff(empty.pixels[offset]) as f32;
            }
        }
        sum / (6.0 * 18.0)
    };
    let root = difference(38);
    let tip = difference(202);
    assert!(tip > 8.0, "neighboring tips must fill the gap: {tip}");
    assert!(
        root < 0.05 * tip,
        "fibers crossed the root part: root {root}, tip {tip}"
    );
}
