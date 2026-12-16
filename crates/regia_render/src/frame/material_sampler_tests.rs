// SPDX-License-Identifier: MPL-2.0
//! Material samplers on the per-material path and the run-time material anisotropy (ADR-14590).

use crate::texture_table::{MaterialSampler, MaterialSamplers, device_support, frame_tests::pair};
use crate::{
    DirectionalLightUniform, FrameQuality, FrameRenderer, LabMaterial, LabMesh, LabScene, LabTexture,
    LabVertex, MaterialAnisotropy, RenderDevice,
};

const WIDTH: u32 = 64;
const HEIGHT: u32 = 32;

/// A device that binds one material group per material: the table pair's twin, or the shared
/// device when the adapter carries no table at all.
fn classic() -> Option<RenderDevice> {
    if let Some((_, classic)) = pair() {
        return Some(classic);
    }
    let device = RenderDevice::shared_headless().ok()?;
    device_support(&device.device)
        .capacity()
        .is_none()
        .then_some(device)
}

fn lab(material: LabMaterial, mesh: LabMesh, eye: [f32; 3], target: [f32; 3]) -> LabScene {
    LabScene {
        width: WIDTH,
        height: HEIGHT,
        eye,
        target,
        fov_y: 0.9,
        near: 0.1,
        far: 100.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 12.0,
        ambient_lux: 5_000.0,
        double_sided: true,
        post: None,
        directional: DirectionalLightUniform::new([0.0, -0.3, -1.0], [1.0; 3], 20_000.0),
        local_lights: Vec::new(),
        materials: vec![material],
        meshes: vec![mesh],
    }
}

/// Dark on the left half of the texture, light on the right.
fn half_and_half() -> LabTexture {
    const SIZE: u32 = 16;
    let rgba = (0..SIZE * SIZE)
        .flat_map(|i| {
            if i % SIZE < SIZE / 2 {
                [30, 30, 30, 255]
            } else {
                [220, 220, 220, 255]
            }
        })
        .collect();
    LabTexture {
        width: SIZE,
        height: SIZE,
        rgba,
    }
}

/// A quad that overfills the frame with `u` running 0..2 from left to right: the right half of
/// the frame reads past the texture's edge.
fn wide_quad() -> LabMesh {
    let corner =
        |x: f32, y: f32, u: f32, v: f32| LabVertex::from_pos_normal_uv([x, y, 0.0], [0.0, 0.0, 1.0], [u, v]);
    LabMesh {
        vertices: vec![
            corner(-4.0, -2.0, 0.0, 1.0),
            corner(4.0, -2.0, 2.0, 1.0),
            corner(4.0, 2.0, 2.0, 0.0),
            corner(-4.0, 2.0, 0.0, 0.0),
        ],
        indices: vec![0, 1, 2, 0, 2, 3],
        material: 0,
        ..LabMesh::unskinned()
    }
}

fn edge_material(base_color: MaterialSampler) -> LabMaterial {
    LabMaterial {
        albedo: Some(half_and_half()),
        roughness: 1.0,
        samplers: MaterialSamplers {
            base_color,
            ..MaterialSamplers::default()
        },
        ..LabMaterial::default()
    }
}

fn edge_frame(renderer: &mut FrameRenderer, device: &RenderDevice, base_color: MaterialSampler) -> Vec<u8> {
    let lab = lab(
        edge_material(base_color),
        wide_quad(),
        [0.0, 0.0, 3.0],
        [0.0, 0.0, 0.0],
    );
    let scene = lab.as_frame_scene_with_quality(FrameQuality::LAB);
    renderer.render_offscreen(device, &scene).expect("frame").pixels
}

/// The mean of the red channel over rows 12..20 at `column`.
fn red(pixels: &[u8], column: u32) -> f32 {
    let rows = 12..20u32;
    let count = rows.len() as f32;
    rows.map(|row| f32::from(pixels[((row * WIDTH + column) * 4) as usize]))
        .sum::<f32>()
        / count
}

/// Column 40 maps to `u` ≈ 1.2: the dark texel when the base colour repeats, the light edge
/// texel when it clamps. Column 60 (`u` ≈ 1.6) is light either way, column 4 (`u` ≈ 0.4) dark.
#[test]
fn a_clamped_base_colour_reads_the_edge_texel_off_the_table() {
    let _complete = crate::pipeline_warm::blocking_scope();
    let Some(device) = classic() else {
        eprintln!("skipping: no per-material device");
        return;
    };
    let mut renderer = FrameRenderer::new();
    let clamp = edge_frame(&mut renderer, &device, MaterialSampler::Clamp);
    let (dark, past_edge, light) = (red(&clamp, 4), red(&clamp, 40), red(&clamp, 60));
    assert!(
        light > dark + 40.0,
        "the texture shows its two halves (dark {dark}, light {light})"
    );
    assert!(
        (past_edge - light).abs() <= 4.0,
        "past the edge a clamped base colour reads the edge texel ({past_edge}), not the wrapped one \
         (dark {dark}, light {light})"
    );
    // The same material key switched back to Repeat rebinds its group: the wrapped texel returns.
    let repeat = edge_frame(&mut renderer, &device, MaterialSampler::Repeat);
    assert!(
        (red(&repeat, 40) - dark).abs() <= 4.0,
        "a repeating base colour wraps past the edge ({} against dark {dark})",
        red(&repeat, 40)
    );
    // The table path draws the same bytes for the same choice.
    if let Some((table, _)) = pair() {
        let on_table = edge_frame(&mut FrameRenderer::new(), &table, MaterialSampler::Clamp);
        assert_eq!(on_table, clamp, "the per-material path clamps as the table does");
    }
}

/// A point-clamped base colour off the table: nearest at the middle seam, clamped past the edge.
#[test]
fn a_point_clamped_base_colour_differs_from_a_linear_clamp_off_the_table() {
    let _complete = crate::pipeline_warm::blocking_scope();
    let Some(device) = classic() else {
        return;
    };
    let clamp = edge_frame(&mut FrameRenderer::new(), &device, MaterialSampler::Clamp);
    let point = edge_frame(&mut FrameRenderer::new(), &device, MaterialSampler::PointClamp);
    assert_ne!(clamp, point, "point sampling is not linear");
    let light = red(&point, 60);
    assert!(
        (red(&point, 40) - light).abs() <= 4.0,
        "point clamp also stops at the edge"
    );
}

/// A fine checker, so the filter's footprint decides what a grazing view shows.
fn fine_checker() -> LabTexture {
    const SIZE: u32 = 64;
    let rgba = (0..SIZE * SIZE)
        .flat_map(|i| {
            let (x, y) = (i % SIZE, i / SIZE);
            if (x / 2 + y / 2).is_multiple_of(2) {
                [240, 240, 240, 255]
            } else {
                [20, 20, 20, 255]
            }
        })
        .collect();
    LabTexture {
        width: SIZE,
        height: SIZE,
        rgba,
    }
}

/// A floor running away from the camera, tiled many times along its length.
fn grazing_floor() -> LabMesh {
    let corner =
        |x: f32, z: f32, u: f32, v: f32| LabVertex::from_pos_normal_uv([x, -0.4, z], [0.0, 1.0, 0.0], [u, v]);
    LabMesh {
        vertices: vec![
            corner(-6.0, 3.0, 0.0, 0.0),
            corner(6.0, 3.0, 4.0, 0.0),
            corner(6.0, -60.0, 4.0, 42.0),
            corner(-6.0, -60.0, 0.0, 42.0),
        ],
        indices: vec![0, 1, 2, 0, 2, 3],
        material: 0,
        ..LabMesh::unskinned()
    }
}

fn grazing_frame(renderer: &mut FrameRenderer, device: &RenderDevice) -> Vec<u8> {
    let material = LabMaterial {
        albedo: Some(fine_checker()),
        roughness: 1.0,
        ..LabMaterial::default()
    };
    let lab = lab(material, grazing_floor(), [0.0, 0.0, 3.0], [0.0, -0.3, 0.0]);
    let scene = lab.as_frame_scene_with_quality(FrameQuality::LAB);
    renderer.render_offscreen(device, &scene).expect("frame").pixels
}

/// Every device the adapter offers: the table pair, or the shared device alone.
fn every_device() -> Vec<RenderDevice> {
    match pair() {
        Some((table, classic)) => vec![table, classic],
        None => RenderDevice::shared_headless().ok().into_iter().collect(),
    }
}

#[test]
fn material_anisotropy_changes_at_run_time_and_back_bit_equal() {
    let _complete = crate::pipeline_warm::blocking_scope();
    for device in every_device() {
        let scope = device.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let mut renderer = FrameRenderer::new();
        assert_eq!(renderer.material_anisotropy_setting(), MaterialAnisotropy::X8);
        grazing_frame(&mut renderer, &device);
        let eight = grazing_frame(&mut renderer, &device);
        renderer.set_material_anisotropy(&device, MaterialAnisotropy::X1);
        assert_eq!(renderer.material_anisotropy_setting(), MaterialAnisotropy::X1);
        grazing_frame(&mut renderer, &device);
        let one = grazing_frame(&mut renderer, &device);
        renderer.set_material_anisotropy(&device, MaterialAnisotropy::X8);
        grazing_frame(&mut renderer, &device);
        let back = grazing_frame(&mut renderer, &device);
        let error = regia_core::tasks::block_on(scope.pop());
        assert!(
            error.is_none(),
            "anisotropy changes draw without a validation error: {error:?}"
        );
        let differing = eight.iter().zip(&one).filter(|(a, b)| a != b).count();
        assert!(
            differing > 0,
            "a grazing floor reads differently at 1x than at 8x"
        );
        assert_eq!(back, eight, "returning to 8x restores the first image");
    }
}

#[test]
fn a_renderer_built_at_one_matches_one_switched_to_one() {
    let _complete = crate::pipeline_warm::blocking_scope();
    for device in every_device() {
        let mut switched = FrameRenderer::new();
        grazing_frame(&mut switched, &device);
        switched.set_material_anisotropy(&device, MaterialAnisotropy::X1);
        grazing_frame(&mut switched, &device);
        let switched = grazing_frame(&mut switched, &device);
        let mut fresh = FrameRenderer::new();
        fresh.set_material_anisotropy(&device, MaterialAnisotropy::X1);
        grazing_frame(&mut fresh, &device);
        let fresh = grazing_frame(&mut fresh, &device);
        assert_eq!(
            switched, fresh,
            "a run-time change equals a renderer built at that setting"
        );
    }
}

#[test]
fn off_and_one_share_the_isotropic_sampler() {
    assert_eq!(MaterialAnisotropy::Off.clamp(), 1);
    assert_eq!(MaterialAnisotropy::X1.clamp(), 1);
    assert_eq!(MaterialAnisotropy::X2.clamp(), 2);
    assert_eq!(MaterialAnisotropy::X4.clamp(), 4);
    assert_eq!(MaterialAnisotropy::X8.clamp(), 8);
    assert_eq!(MaterialAnisotropy::default(), MaterialAnisotropy::X8);
    for setting in MaterialAnisotropy::ALL {
        assert_eq!(MaterialAnisotropy::parse(setting.as_str()), Some(setting));
    }
    assert_eq!(MaterialAnisotropy::parse("3"), None);
}

/// One `x` on one side of a number names a setting; repeated or doubled `x`s, and an `x` on
/// `off`, are not names the agent method documents.
#[test]
fn anisotropy_names_take_one_x_on_a_number() {
    assert_eq!(MaterialAnisotropy::parse("x8"), Some(MaterialAnisotropy::X8));
    assert_eq!(MaterialAnisotropy::parse("16x"), Some(MaterialAnisotropy::X16));
    assert_eq!(MaterialAnisotropy::parse(" X4 "), Some(MaterialAnisotropy::X4));
    assert_eq!(MaterialAnisotropy::parse("OFF"), Some(MaterialAnisotropy::Off));
    for refused in ["xx8", "8xx", "x8x", "xoff", "offx", "x", ""] {
        assert_eq!(MaterialAnisotropy::parse(refused), None, "{refused:?}");
    }
}

#[test]
fn the_shared_sampler_is_the_first_non_repeat_slot() {
    use MaterialSampler::{Clamp, PointClamp, Repeat};
    assert_eq!(MaterialSamplers::default().shared(), Repeat);
    let pick = |base_color, normal, orm, emissive| {
        MaterialSamplers {
            base_color,
            normal,
            orm,
            emissive,
        }
        .shared()
    };
    assert_eq!(pick(Clamp, Repeat, Repeat, Repeat), Clamp);
    assert_eq!(pick(Repeat, PointClamp, Clamp, Repeat), PointClamp);
    assert_eq!(pick(Repeat, Repeat, Repeat, Clamp), Clamp);
    assert_eq!(pick(PointClamp, Clamp, Clamp, Clamp), PointClamp);
}
