// SPDX-License-Identifier: MPL-2.0
//! Per-view material level (`TextureViewSettings::material_level`, ADR-16463).
//!
//! One lit floor carries a `MaterialScheme` with a red high slot and a green low slot. Two texture
//! cameras look at it in the same frame: the plain one draws the window's level (high, red), the
//! low-detail one draws the low slot (green). The extracted frame, and so the window, keeps the high
//! material, and a view whose level equals the window's swaps nothing.

use std::sync::Arc;

use regia_app::prelude::*;
use regia_render::{
    Camera, CpuMaterial, DirectionalLightUniform, ExtractedFrame, LabMaterial, LabMesh, LabScene, LabVertex,
    MaterialQualityLevel, MaterialQualityStats, MaterialScheme, MeshRenderer, PostSettings, RenderDevice,
    RenderTarget, RuntimeRenderer, TextureViewSettings, apply_material_schemes, extract_frame,
    render_texture_views, spawn_lab_scene,
};
use regia_scene::{GlobalTransform, Transform};

/// Asset id of the view that keeps the window's materials.
const PLAIN: u64 = 0x71;
/// Asset id of the low-detail view.
const LENS: u64 = 0x72;
/// Asset id of a view that asks for the window's own level.
const SAME: u64 = 0x73;
const EDGE: u32 = 32;

/// Serializes device creation and teardown across this binary's test threads (ADR-1438).
static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn floor() -> LabMesh {
    let corner = |x: f32, z: f32| LabVertex::from_pos_normal_uv([x, 0.0, z], [0.0, 1.0, 0.0], [0.0; 2]);
    LabMesh {
        vertices: vec![
            corner(-20.0, 20.0),
            corner(20.0, 20.0),
            corner(20.0, -20.0),
            corner(-20.0, -20.0),
        ],
        indices: vec![0, 1, 2, 0, 2, 3],
        material: 0,
        ..LabMesh::unskinned()
    }
}

fn scene() -> LabScene {
    LabScene {
        width: EDGE,
        height: EDGE,
        eye: [0.0, 6.0, 0.01],
        target: [0.0, 0.0, 0.0],
        fov_y: 0.9,
        near: 0.1,
        far: 100.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 14.5,
        ambient_lux: 12_000.0,
        double_sided: false,
        post: Some(PostSettings {
            exposure_ev: 14.5,
            auto_exposure: false,
            bloom: false,
            taa: false,
            ..PostSettings::default()
        }),
        directional: DirectionalLightUniform::new([0.2, -1.0, -0.1], [1.0, 1.0, 1.0], 100_000.0),
        local_lights: Vec::new(),
        materials: vec![LabMaterial {
            base_color: [0.5, 0.5, 0.5, 1.0],
            roughness: 0.9,
            ..LabMaterial::default()
        }],
        meshes: vec![floor()],
    }
}

fn colored(rgb: [f32; 3]) -> Arc<CpuMaterial> {
    Arc::new(CpuMaterial {
        base_color: [rgb[0], rgb[1], rgb[2], 1.0],
        roughness: 0.9,
        ..CpuMaterial::default()
    })
}

/// A texture camera 6 m above the floor looking straight down.
fn spawn_view(app: &mut App, asset_id: u64, settings: TextureViewSettings) {
    use regia_core::math::{Quat, Vec3};
    let transform = Transform {
        translation: Vec3::new(0.0, 6.0, 0.0),
        rotation: Quat::from_rotation_x(-std::f32::consts::FRAC_PI_2),
        scale: Vec3::ONE,
    };
    app.world_mut().spawn((
        transform,
        GlobalTransform(transform.compute_affine()),
        Camera {
            target: RenderTarget::Texture { asset_id },
            ..Camera::default()
        },
        TextureViewSettings {
            size: [EDGE, EDGE],
            ..settings
        },
    ));
}

/// Mean (red, green) of a view's image.
fn red_green(app: &mut App, device: &RenderDevice, asset_id: u64) -> (f32, f32) {
    let mut runtime = app.world_mut().resource_mut::<RuntimeRenderer>();
    let image = runtime
        .0
        .read_texture_target(device, asset_id)
        .unwrap_or_else(|err| panic!("read view {asset_id:#x}: {err}"));
    let (texels, _) = image.pixels.as_chunks::<4>();
    let count = texels.len().max(1) as f32;
    let (r, g) = texels.iter().fold((0.0f32, 0.0f32), |(r, g), px| {
        (r + f32::from(px[0]), g + f32::from(px[1]))
    });
    (r / count, g / count)
}

#[test]
fn a_low_detail_view_draws_the_low_slot_beside_a_plain_view() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => {
            eprintln!("skip texture_view_low_detail: {err}");
            return;
        }
    };
    let mut app = App::new();
    app.init_resource::<ExtractedFrame>();
    app.init_resource::<MaterialQualityStats>();
    app.insert_resource(device.clone());
    app.init_resource::<RuntimeRenderer>();
    spawn_lab_scene(app.world_mut(), &scene());
    let floor = {
        let world = app.world_mut();
        let mut query = world.query_filtered::<Entity, With<MeshRenderer>>();
        let floors: Vec<Entity> = query.iter(world).collect();
        assert_eq!(floors.len(), 1, "one floor mesh");
        floors[0]
    };
    let red = colored([0.9, 0.05, 0.03]);
    let green = colored([0.03, 0.9, 0.05]);
    app.world_mut().entity_mut(floor).insert(
        MaterialScheme::default()
            .with(MaterialQualityLevel::High, Arc::clone(&red))
            .with(MaterialQualityLevel::Low, Arc::clone(&green)),
    );
    spawn_view(&mut app, PLAIN, TextureViewSettings::default());
    spawn_view(&mut app, LENS, TextureViewSettings::default().low_detail());
    spawn_view(
        &mut app,
        SAME,
        TextureViewSettings {
            material_level: Some(MaterialQualityLevel::High),
            ..TextureViewSettings::default()
        },
    );
    app.add_systems(
        Render,
        (extract_frame, apply_material_schemes, render_texture_views).chain(),
    );
    for _ in 0..3 {
        app.update();
    }

    let views = regia_render::texture_view_stats();
    assert_eq!(
        (views.views, views.rendered),
        (3, 3),
        "all three views render each frame"
    );
    assert_eq!(
        views.material_swaps, 1,
        "only the low-detail view swaps the floor; the view asking for the window's level swaps nothing"
    );
    let stats = app.world().resource::<MaterialQualityStats>().clone();
    assert_eq!(
        stats.level,
        MaterialQualityLevel::High,
        "the window keeps its level"
    );
    assert_eq!(stats.meshes_swapped, 1);
    let extracted = app.world().resource::<ExtractedFrame>();
    assert!(
        extracted
            .meshes
            .iter()
            .all(|mesh| Arc::ptr_eq(&mesh.material, &red)),
        "the extracted frame keeps the high material"
    );

    let (plain_r, plain_g) = red_green(&mut app, &device, PLAIN);
    let (lens_r, lens_g) = red_green(&mut app, &device, LENS);
    let (same_r, same_g) = red_green(&mut app, &device, SAME);
    eprintln!(
        "plain r {plain_r:.1} g {plain_g:.1}; lens r {lens_r:.1} g {lens_g:.1}; same r {same_r:.1} g {same_g:.1}"
    );
    assert!(
        plain_r > plain_g + 20.0,
        "the plain view draws the high (red) slot"
    );
    assert!(
        lens_g > lens_r + 20.0,
        "the low-detail view draws the low (green) slot"
    );
    assert!(
        same_r > same_g + 20.0,
        "a view at the window's level draws the high slot"
    );
}
