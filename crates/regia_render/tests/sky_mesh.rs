// SPDX-License-Identifier: MPL-2.0
//! Sky meshes (`LabMaterial::sky_mesh`, `LabMaterial::as_sky_mesh`, the `SkyMesh` component;
//! ADR-16538), on lavapipe:
//!
//! - an opaque dome made a sky mesh draws under the sky-layer stars even when submitted after them;
//! - opaque terrain covers the dome and the stars, though both stand nearer the camera;
//! - dense fog leaves the dome's color as it is in a frame without fog.

use regia_core::glam::Mat4;
use regia_render::shading_model::MaterialShading;
use regia_render::{
    ALPHA_BLEND, DirectionalLightUniform, FogSettings, FrameMesh, FrameQuality, FrameRenderer, FrameScene,
    LabMaterial, LabVertex, RenderDevice,
};

const SIZE: u32 = 64;

/// A 4 x 4 m quad in the XZ plane, facing +Y.
fn quad() -> Vec<LabVertex> {
    [[-2.0f32, -2.0], [2.0, -2.0], [2.0, 2.0], [-2.0, 2.0]]
        .into_iter()
        .map(|[x, z]| LabVertex {
            position: [x, 0.0, z],
            normal: [0.0, 1.0, 0.0],
            uv: [(x + 2.0) / 4.0, (z + 2.0) / 4.0],
            tangent: [1.0, 0.0, 0.0, 1.0],
            color: [1.0; 4],
            joints: [0; 4],
            weights: [0.0; 4],
        })
        .collect()
}

/// One draw: a material at a translation, keyed `key`.
struct Item<'a> {
    key: u64,
    material: &'a LabMaterial,
    at: [f32; 3],
}

/// Renders `items` from 3 m above the origin, looking down; `fog` is the frame's fog.
fn render(
    renderer: &mut FrameRenderer,
    device: &RenderDevice,
    items: &[Item<'_>],
    fog: FogSettings,
) -> Vec<u8> {
    const INDICES: [u32; 6] = [0, 2, 1, 0, 3, 2];
    let vertices = quad();
    let meshes = items
        .iter()
        .map(|item| FrameMesh {
            is_static: false,
            mesh_key: item.key,
            material_key: item.key,
            object_key: item.key,
            vertices: &vertices,
            indices: &INDICES,
            material: item.material,
            model: Mat4::from_translation(item.at.into()).to_cols_array_2d(),
            joints: &[],
            receiver_layer: 0,
            shadow: regia_render::ShadowCast::Off,
            uv1: &[],
            lod_dither: 0.0,
        })
        .collect();
    let frame = FrameScene {
        width: SIZE,
        height: SIZE,
        eye: [0.0, 3.0, 0.01],
        target: [0.0, 0.0, 0.0],
        fov_y: 1.1,
        near: 0.05,
        far: 50.0,
        depth_prepass: false,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 0.0,
        ambient_lux: 0.0,
        double_sided: true,
        post: None,
        fog,
        directional: DirectionalLightUniform::new([0.0, -1.0, 0.0], [1.0, 1.0, 1.0], 0.0),
        local_lights: &[],
        quality: FrameQuality::LAB,
        meshes,
    };
    renderer.render_offscreen(device, &frame).expect("frame").pixels
}

/// Pixels whose `channel` dominates the other two by a clear margin.
fn dominated_by(pixels: &[u8], channel: usize) -> usize {
    pixels
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|p| {
            let c = i32::from(p[channel]);
            c > 120 && (0..3).filter(|&k| k != channel).all(|k| c > i32::from(p[k]) + 60)
        })
        .count()
}

fn center(pixels: &[u8]) -> [u8; 4] {
    let i = ((SIZE / 2 * SIZE + SIZE / 2) * 4) as usize;
    [pixels[i], pixels[i + 1], pixels[i + 2], pixels[i + 3]]
}

fn device() -> RenderDevice {
    RenderDevice::headless().expect("headless device (lavapipe)")
}

/// Serializes device creation and teardown across this binary's test threads (ADR-1438).
static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn gpu_lock() -> std::sync::MutexGuard<'static, ()> {
    SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn unlit(color: [f32; 3]) -> LabMaterial {
    LabMaterial {
        base_color: [color[0], color[1], color[2], 1.0],
        unlit: true,
        ..LabMaterial::default()
    }
}

#[test]
fn a_sky_mesh_lies_under_its_stars_and_behind_the_terrain() {
    let _gpu = gpu_lock();
    let device = device();
    // Red opaque terrain under the left half of the view, on the ground.
    let terrain = unlit([1.0, 0.0, 0.0]);
    // Green sky-layer stars over the top half of the view, 1 m above the ground.
    let stars = LabMaterial {
        alpha_mode: ALPHA_BLEND,
        sky_layer: true,
        ..unlit([0.0, 1.0, 0.0])
    };
    // A blue opaque dome over the whole view, nearest the camera.
    let dome = unlit([0.0, 0.0, 1.0]).as_sky_mesh();
    // The dome is submitted last: the sky-mesh order, not the submission order, puts it first.
    let items = [
        Item {
            key: 1,
            material: &terrain,
            at: [-2.0, 0.0, 0.0],
        },
        Item {
            key: 2,
            material: &stars,
            at: [0.0, 1.0, 2.0],
        },
        Item {
            key: 3,
            material: &dome,
            at: [0.0, 1.5, 0.0],
        },
    ];
    let mut renderer = FrameRenderer::new();
    let pixels = render(&mut renderer, &device, &items, FogSettings::default());
    let n = (SIZE * SIZE) as usize;
    let (red, green, blue) = (
        dominated_by(&pixels, 0),
        dominated_by(&pixels, 1),
        dominated_by(&pixels, 2),
    );
    // Terrain: the left half, over the nearer stars and dome. Stars: the right half's top
    // quarter, over the dome. Dome: the rest of the right half.
    assert!(
        red > n * 45 / 100 && green > n * 20 / 100 && blue > n * 20 / 100,
        "terrain covers both, stars cover the dome (red {red}, green {green}, blue {blue} of {n})"
    );
    assert!(
        red < n * 55 / 100 && green < n * 30 / 100 && blue < n * 30 / 100,
        "each region keeps its share (red {red}, green {green}, blue {blue} of {n})"
    );
    let stats = renderer.sky_layer_stats();
    assert_eq!(
        (stats.drawn, stats.ignored),
        (2, 0),
        "dome and stars both join the sky layer"
    );

    // Control: the same dome as a plain sky-layer draw keeps the submission order and covers
    // the stars it follows.
    let plain_dome = LabMaterial {
        sky_mesh: false,
        ..dome.clone()
    };
    let control_items = [
        Item {
            key: 1,
            material: &terrain,
            at: [-2.0, 0.0, 0.0],
        },
        Item {
            key: 2,
            material: &stars,
            at: [0.0, 1.0, 2.0],
        },
        Item {
            key: 3,
            material: &plain_dome,
            at: [0.0, 1.5, 0.0],
        },
    ];
    let control = render(
        &mut FrameRenderer::new(),
        &device,
        &control_items,
        FogSettings::default(),
    );
    assert_eq!(
        dominated_by(&control, 1),
        0,
        "control: a later sky-layer draw covers the stars"
    );
}

#[test]
fn fog_leaves_a_sky_mesh_untouched() {
    let _gpu = gpu_lock();
    let device = device();
    // An emissive red dome, lit by nothing but its emission, so only the fog could change it.
    let glowing = LabMaterial {
        base_color: [1.0, 1.0, 1.0, 1.0],
        emissive: [0.6, 0.0, 0.0],
        emissive_intensity: 1.0,
        roughness: 1.0,
        ..LabMaterial::default()
    };
    let dome = glowing.as_sky_mesh();
    let fog = FogSettings {
        enabled: true,
        mode: regia_render::FogMode::Exponential,
        density: 1.5,
        height_falloff: 0.0,
        base_height: 0.0,
        color: [0.0, 0.3, 1.0],
        sky_inscatter: false,
        ..FogSettings::default()
    };
    let frame = |material: &LabMaterial, fog: FogSettings| {
        let mut renderer = FrameRenderer::new();
        renderer.set_material_shading([(1, MaterialShading::emissive())]);
        center(&render(
            &mut renderer,
            &device,
            &[Item {
                key: 1,
                material,
                at: [0.0, 1.5, 0.0],
            }],
            fog,
        ))
    };
    // Control: the same emission as an ordinary surface is hidden by 1.5 m of dense blue fog.
    let surface_in_fog = frame(&glowing, fog);
    assert!(
        surface_in_fog[2] > surface_in_fog[0],
        "dense blue fog hides an ordinary surface's red: {surface_in_fog:?}"
    );
    let dome_clear = frame(&dome, FogSettings::default());
    assert!(
        dome_clear[0] > dome_clear[2] + 60,
        "the dome is red: {dome_clear:?}"
    );
    let dome_in_fog = frame(&dome, fog);
    assert_eq!(dome_in_fog, dome_clear, "the fog leaves the sky mesh as it is");
}
