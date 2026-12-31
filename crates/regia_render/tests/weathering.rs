// SPDX-License-Identifier: MPL-2.0
//! Runtime weathering and the material bent normal in the forward pass (ADR-16670,
//! `regia_render::weathering`) end to end on the GPU: scalars at 0 draw the plain material, a full
//! weight draws the layer, an entity's own scalars replace its material's without new GPU objects,
//! and a bent normal blocks the reflection its cone does not contain.

use regia_core::glam::{Mat4, Vec3};
use regia_render::{
    DirectionalLightUniform, FrameMesh, FrameQuality, FrameRenderer, FrameScene, HardSurfaceFactors,
    LabMaterial, LabTexture, LabVertex, RenderDevice, ShadowCast, Weathering, WeatheringFactors,
    WeatheringInstance, forward_permutation_report, uv_sphere,
};
use regia_test_utils::serial_gpu::{SerialGpu, serial_device};

const WIDTH: u32 = 320;
const HEIGHT: u32 = 160;
const LEFT: u64 = 200;

/// The binary's one shared device, one test at a time (ADR-7483).
fn device() -> SerialGpu {
    serial_device().expect("headless device")
}

fn paint() -> LabMaterial {
    LabMaterial {
        base_color: [0.05, 0.2, 0.5, 1.0],
        roughness: 0.6,
        ..LabMaterial::EMPTY
    }
}

fn texture(width: u32, texels: &[[u8; 4]]) -> LabTexture {
    LabTexture {
        width,
        height: texels.len() as u32 / width,
        rgba: texels.concat(),
    }
}

/// Paint with a mask of one texel everywhere.
fn masked(texel: [u8; 4], weathering: WeatheringFactors) -> LabMaterial {
    LabMaterial {
        weathering,
        weathering_mask: Some(texture(4, &[texel; 16])),
        ..paint()
    }
}

/// The material a layer at full weight is.
fn layer(rgb: [f32; 3], metallic: f32, roughness: f32) -> LabMaterial {
    LabMaterial {
        base_color: [rgb[0], rgb[1], rgb[2], 1.0],
        metallic,
        roughness,
        ..paint()
    }
}

fn mesh<'a>(
    shape: &'a (Vec<LabVertex>, Vec<u32>),
    material: &'a LabMaterial,
    model: Mat4,
    slot: u64,
) -> FrameMesh<'a> {
    FrameMesh {
        is_static: false,
        mesh_key: 1,
        material_key: 100 + slot,
        object_key: LEFT + slot,
        vertices: &shape.0,
        indices: &shape.1,
        material,
        model: model.to_cols_array_2d(),
        joints: &[],
        receiver_layer: 0,
        shadow: ShadowCast::All,
        uv1: &[],
        lod_dither: 0.0,
    }
}

fn scene(meshes: Vec<FrameMesh<'_>>, quality: FrameQuality) -> FrameScene<'_> {
    FrameScene {
        width: WIDTH,
        height: HEIGHT,
        eye: [0.0, 0.0, 6.5],
        target: [0.0, 0.0, 0.0],
        fov_y: 0.62,
        near: 0.1,
        far: 100.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: true,
        exposure_ev: 13.0,
        ambient_lux: 0.0,
        double_sided: false,
        post: None,
        fog: regia_render::FogSettings::default(),
        directional: DirectionalLightUniform::new([-0.35, -0.5, -0.8], [1.0, 0.98, 0.95], 20_000.0),
        local_lights: &[],
        quality,
        meshes,
    }
}

/// Two spheres side by side.
fn frame(
    device: &RenderDevice,
    renderer: &mut FrameRenderer,
    left: &LabMaterial,
    right: &LabMaterial,
    quality: FrameQuality,
) -> Vec<u8> {
    let sphere = uv_sphere(1.0, 48, 24);
    let at = |x: f32| Mat4::from_translation(Vec3::new(x, 0.0, 0.0));
    let meshes = vec![mesh(&sphere, left, at(-1.3), 0), mesh(&sphere, right, at(1.3), 1)];
    renderer
        .render_offscreen(device, &scene(meshes, quality))
        .expect("frame")
        .pixels
}

fn once(device: &RenderDevice, left: &LabMaterial, right: &LabMaterial) -> Vec<u8> {
    frame(device, &mut FrameRenderer::new(), left, right, FrameQuality::LAB)
}

/// Pixels of the left and the right half whose largest channel difference is above `levels`.
fn differing(a: &[u8], b: &[u8], levels: u8) -> (usize, usize) {
    let (mut left, mut right) = (0, 0);
    for (i, (pa, pb)) in a.as_chunks::<4>().0.iter().zip(b.as_chunks::<4>().0).enumerate() {
        if pa.iter().zip(pb).any(|(x, y)| x.abs_diff(*y) > levels) {
            if (i % WIDTH as usize) < WIDTH as usize / 2 {
                left += 1;
            } else {
                right += 1;
            }
        }
    }
    (left, right)
}

const FULL: WeatheringFactors = WeatheringFactors {
    wear: 1.0,
    dirt: 1.0,
    age: 1.0,
    ..WeatheringFactors::OFF
};

/// All three scalars at 0 draw the plain material, through the variant, under a mask that covers
/// everything.
#[test]
fn zero_scalars_draw_the_plain_material() {
    let device = device();
    let plain = paint();
    let new = masked([255; 4], WeatheringFactors::OFF);
    let base = once(&device, &plain, &plain);
    let mut renderer = FrameRenderer::new();
    let weathered = frame(&device, &mut renderer, &new, &plain, FrameQuality::LAB);
    let stats = renderer.weathering_stats();
    assert_eq!(
        (stats.materials, stats.drawn, stats.fallback, stats.unsupported),
        (1, 1, 0, 0),
        "{stats:?}"
    );
    assert_eq!(differing(&base, &weathered, 1), (0, 0), "within 1/255");
}

/// Each mask channel at full weight is its layer's surface, and the plain neighbor does not move.
#[test]
fn each_channel_at_one_draws_its_layer() {
    let device = device();
    let plain = paint();
    let base = once(&device, &plain, &plain);
    let worn = FULL.worn;
    for (name, texel, expected) in [
        (
            "wear",
            [255, 0, 0, 0],
            layer(worn.metal_color, 1.0, worn.worn_roughness),
        ),
        (
            "dirt",
            [0, 255, 0, 0],
            layer(worn.grime_color, 0.0, worn.grime_roughness),
        ),
        (
            "age",
            [0, 0, 255, 0],
            layer(worn.dust_color, 0.0, worn.dust_roughness),
        ),
    ] {
        let image = once(&device, &masked(texel, FULL), &plain);
        let (left, right) = differing(&base, &image, 1);
        assert!(left > 1000, "{name}: only {left} pixels of the sphere changed");
        assert_eq!(right, 0, "{name}: the plain sphere moved");
        let layer = once(&device, &expected, &plain);
        assert_eq!(
            differing(&layer, &image, 1),
            (0, 0),
            "{name}: not the layer's surface"
        );
    }
    // The reserved channel does nothing.
    let reserved = once(&device, &masked([0, 0, 0, 255], FULL), &plain);
    assert_eq!(differing(&base, &reserved, 1), (0, 0), "mask A is reserved");
}

/// Under a mask that is worn on one half, that half shows the metal and the other the paint.
#[test]
fn only_the_masked_texels_wear() {
    let device = device();
    let plain = paint();
    let worn = FULL.worn;
    // The camera sees every v of the sphere, so split v. Sixteen rows keep the filtered boundary
    // between the halves to one row's height.
    let mut rows = [[0; 4]; 16];
    rows[..8].fill([255, 0, 0, 0]);
    let split = LabMaterial {
        weathering: FULL,
        weathering_mask: Some(texture(1, &rows)),
        ..paint()
    };
    let base = once(&device, &plain, &plain);
    let metal = once(
        &device,
        &layer(worn.metal_color, 1.0, worn.worn_roughness),
        &plain,
    );
    let image = once(&device, &split, &plain);
    let half = WIDTH as usize / 2;
    let (mut as_metal, mut as_paint) = (0, 0);
    for (i, ((b, m), p)) in (base.as_chunks::<4>().0.iter())
        .zip(metal.as_chunks::<4>().0)
        .zip(image.as_chunks::<4>().0)
        .enumerate()
    {
        let close = |q: &[u8; 4]| p.iter().zip(q).all(|(x, y)| x.abs_diff(*y) <= 1);
        if i % WIDTH as usize >= half || b == m {
            continue;
        }
        as_metal += usize::from(close(m) && !close(b));
        as_paint += usize::from(close(b) && !close(m));
    }
    assert!(as_metal > 300, "{as_metal} pixels show the worn metal");
    assert!(as_paint > 300, "{as_paint} pixels keep the paint");
}

/// An entity's scalars replace the material's, and changing them rewrites its one block.
#[test]
fn an_entity_ages_on_its_own_without_new_gpu_objects() {
    let device = device();
    let new = masked([255, 0, 0, 0], WeatheringFactors::OFF);
    let old = masked(
        [255, 0, 0, 0],
        WeatheringFactors {
            wear: 1.0,
            ..WeatheringFactors::OFF
        },
    );
    let expected_new = once(&device, &new, &new);
    let expected_old = once(&device, &old, &new);
    let mut renderer = FrameRenderer::new();
    let aged = |renderer: &mut FrameRenderer, wear: f32| {
        renderer.set_weathering(&[WeatheringInstance {
            object_key: LEFT,
            weathering: Weathering {
                wear,
                ..Weathering::default()
            },
        }]);
        frame(&device, renderer, &new, &new, FrameQuality::LAB)
    };
    assert_eq!(
        differing(&aged(&mut renderer, 0.0), &expected_new, 1),
        (0, 0),
        "wear 0"
    );
    let first = renderer.weathering_stats();
    assert_eq!((first.instances, first.gpu_entries), (1, 1), "{first:?}");
    let mut last = Vec::new();
    for step in 1..=4u8 {
        last = aged(&mut renderer, f32::from(step) / 4.0);
        assert_eq!(renderer.weathering_stats().block_writes, 1, "step {step}");
    }
    assert_eq!(
        differing(&last, &expected_old, 1),
        (0, 0),
        "wear 1 is the worn material"
    );
    aged(&mut renderer, 1.0);
    let settled = renderer.weathering_stats();
    assert_eq!(settled.block_writes, 0, "an unchanged value uploads nothing");
    assert_eq!(settled.blocks_created, 1, "one block for the entity's lifetime");
    renderer.set_weathering(&[]);
    let back = frame(&device, &mut renderer, &new, &new, FrameQuality::LAB);
    assert_eq!(
        differing(&back, &expected_new, 1),
        (0, 0),
        "the material's own again"
    );
    assert_eq!(renderer.weathering_stats().gpu_entries, 0);
}

/// A glossy metal plate at the foot of a wall: tilted to the right, so it reflects what is on its
/// right, with an occlusion map that leaves 30 % open.
fn plate(device: &RenderDevice, bent: Option<[f32; 3]>) -> f64 {
    let corner = |x: f32, y: f32| {
        LabVertex::from_pos_normal_uv([x, y, 0.0], [0.0, 0.0, 1.0], [x * 0.5 + 0.5, 0.5 - y * 0.5])
    };
    let shape = (
        vec![
            corner(-1.0, -1.0),
            corner(1.0, -1.0),
            corner(1.0, 1.0),
            corner(-1.0, 1.0),
        ],
        vec![0, 1, 2, 0, 2, 3],
    );
    let encode = |v: f32| ((v * 0.5 + 0.5) * 255.0).round() as u8;
    let material = LabMaterial {
        base_color: [0.9, 0.9, 0.9, 1.0],
        metallic: 1.0,
        roughness: 0.3,
        occlusion_map: Some(texture(1, &[[77, 77, 77, 255]])),
        bent_normal_map: bent.map(|b| texture(1, &[[encode(b[0]), encode(b[1]), encode(b[2]), 255]])),
        ..LabMaterial::EMPTY
    };
    let model = Mat4::from_rotation_y(35f32.to_radians());
    let mut renderer = FrameRenderer::new();
    let pixels = renderer
        .render_offscreen(
            device,
            &scene(vec![mesh(&shape, &material, model, 0)], FrameQuality::LAB),
        )
        .expect("frame")
        .pixels;
    let stats = renderer.weathering_stats();
    assert_eq!(stats.drawn, usize::from(bent.is_some()), "{stats:?}");
    // The middle of the plate.
    let (mut sum, mut count) = (0.0, 0.0);
    for y in HEIGHT / 2 - 15..HEIGHT / 2 + 15 {
        for x in WIDTH / 2 - 15..WIDTH / 2 + 15 {
            let i = ((y * WIDTH + x) * 4) as usize;
            sum += pixels[i..i + 3].iter().map(|c| f64::from(*c)).sum::<f64>();
            count += 3.0;
        }
    }
    sum / count
}

/// The occlusion map says how much is blocked, the bent normal says from where: with the opening
/// on the far side of the reflection the crevice's specular goes dark, with the opening around it
/// the specular stays.
#[test]
fn a_bent_normal_blocks_the_reflection_outside_its_cone() {
    let device = device();
    let none = plate(&device, None);
    let away = plate(&device, Some([-0.82, 0.0, 0.57]));
    let toward = plate(&device, Some([0.57, 0.0, 0.82]));
    assert!(none > 8.0, "the plate reflects something: {none:.1}");
    assert!(
        away < none * 0.85,
        "opening away from the reflection: {away:.1} against {none:.1}"
    );
    assert!(
        toward > away * 1.15,
        "opening around the reflection: {toward:.1} against {away:.1}"
    );
}

/// The variant is its own declared permutation.
#[test]
fn the_variant_is_a_declared_axis() {
    let device = device();
    let worn = masked([255; 4], FULL);
    once(&device, &worn, &worn);
    let report = forward_permutation_report();
    assert!(report.undeclared.is_empty(), "{:?}", report.undeclared);
    assert!(
        report
            .permutations
            .iter()
            .any(|defines| defines.iter().any(|d| d == "WEATHERING")),
        "{:?}",
        report.permutations
    );
}

/// A weathered draw leaves the GPU-driven batches and draws as the CPU path does.
#[test]
fn a_weathered_draw_is_the_same_beside_gpu_driven_batches() {
    let device = device();
    let plain = paint();
    let worn = masked([255, 0, 0, 0], FULL);
    let cpu = once(&device, &worn, &plain);
    let driven = FrameQuality {
        gpu_driven: true,
        ..FrameQuality::LAB
    };
    let mut renderer = FrameRenderer::new();
    let gpu = frame(&device, &mut renderer, &worn, &plain, driven);
    assert_eq!(renderer.weathering_stats().drawn, 1);
    // Metal builds with fast math, so grazing rim pixels round differently there (ADR-3373).
    let (levels, allowed) = if device.capabilities.backend == wgpu::Backend::Metal {
        (4, 64)
    } else {
        (0, 16)
    };
    let (left, right) = differing(&cpu, &gpu, levels);
    assert!(left + right < allowed, "{left} + {right} pixels differ");
}

/// A transmissive material keeps its glass and counts as unsupported.
#[test]
fn a_surface_the_variant_cannot_draw_is_counted() {
    let device = device();
    let glass = LabMaterial {
        transmission: 0.5,
        ..masked([255; 4], FULL)
    };
    let mut renderer = FrameRenderer::new();
    frame(&device, &mut renderer, &glass, &paint(), FrameQuality::LAB);
    let stats = renderer.weathering_stats();
    assert_eq!((stats.drawn, stats.unsupported), (0, 1), "{stats:?}");
}

/// Silhouette parallax writes a displaced depth prepass that only its own variant matches, so such a
/// draw keeps that variant: the frame is the unweathered one, and the skip is counted.
#[test]
fn silhouette_parallax_keeps_its_own_variant() {
    let device = device();
    if device.capabilities.backend == wgpu::Backend::Metal {
        // The silhouette pipelines may not link there.
        return;
    }
    let relief = |material: LabMaterial| LabMaterial {
        height_map: Some(texture(4, &[[96, 255, 0, 255]; 16])),
        hard_surface: HardSurfaceFactors {
            pom_scale: 0.05,
            pom_min_steps: 8.0,
            pom_max_steps: 16.0,
            pom_opt_in: true,
            ..HardSurfaceFactors::OFF
        },
        ..material
    };
    let plain = paint();
    let unworn = relief(paint());
    let worn = relief(masked([255; 4], FULL));
    let expected = once(&device, &unworn, &plain);
    let mut renderer = FrameRenderer::new();
    let pixels = frame(&device, &mut renderer, &worn, &plain, FrameQuality::LAB);
    let stats = renderer.weathering_stats();
    assert_eq!((stats.drawn, stats.unsupported), (0, 1), "{stats:?}");
    assert_eq!(differing(&expected, &pixels, 0), (0, 0));
}
