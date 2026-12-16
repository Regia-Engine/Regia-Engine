// SPDX-License-Identifier: MPL-2.0
//! Authored glTF dielectric specular (`KHR_materials_specular`) and sheen (`KHR_materials_sheen`) in
//! the forward pass: the Khronos F0/F90 numbers, the draw's response to the factors, the metal and
//! default paths staying put, and the thin film composing with the specular block.

use regia_render::dielectric_response::{dielectric_f0, dielectric_f90, dielectric_weight, ior_f0};
use regia_render::thin_film::{reflectance, spectral_reflectance};
use regia_render::{
    DirectionalLightUniform, FrameMesh, FrameQuality, FrameRenderer, FrameScene, LabMaterial, RenderDevice,
    ShadowCast, SheenFactors, SpecularFactors, ThinFilmFactors, uv_sphere,
};
use regia_test_utils::serial_gpu::{SerialGpu, serial_device};

const WIDTH: u32 = 320;
const HEIGHT: u32 = 160;

fn device() -> SerialGpu {
    serial_device().expect("headless device")
}

fn close(a: f32, b: f32, tolerance: f32) {
    assert!((a - b).abs() <= tolerance, "{a} vs {b}");
}

/// The Khronos table for the dielectric: F0 = min(((ior - 1)/(ior + 1))^2 * colour, 1) * factor and
/// F90 = factor, written out here from the extension text and not from the crate's helper.
fn khronos_f0(ior: f32, colour: [f32; 3], factor: f32) -> [f32; 3] {
    let base = ((ior - 1.0) / (ior + 1.0)).powi(2);
    colour.map(|c| (base * c).min(1.0) * factor)
}

#[test]
fn the_dielectric_f0_follows_the_extension_text() {
    close(ior_f0(1.5), 0.04, 1e-6);
    // specularFactor 0.4 on the default IOR: F0 0.016, F90 0.4.
    let forty = SpecularFactors {
        factor: 0.4,
        ..SpecularFactors::DEFAULT
    };
    let f0 = dielectric_f0(1.5, &forty);
    for c in f0 {
        close(c, 0.016, 1e-6);
    }
    close(dielectric_f90(&forty), 0.4, 0.0);
    // Factors 0 and 1: no dielectric reflection, and the plain IOR one.
    let zero = SpecularFactors {
        factor: 0.0,
        ..SpecularFactors::DEFAULT
    };
    assert_eq!(dielectric_f0(1.5, &zero), [0.0; 3]);
    assert_eq!(dielectric_f90(&zero), 0.0);
    let plain = dielectric_f0(1.5, &SpecularFactors::DEFAULT);
    for c in plain {
        close(c, 0.04, 1e-6);
    }
    // A coloured factor tints F0 per channel, and the F0 clamps at 1 before the factor scales it.
    let tint = SpecularFactors {
        factor: 0.5,
        color: [1.0, 0.5, 40.0],
        map_unsampled: false,
    };
    let got = dielectric_f0(1.8, &tint);
    let want = khronos_f0(1.8, [1.0, 0.5, 40.0], 0.5);
    for (g, w) in got.iter().zip(want) {
        close(*g, w, 1e-6);
    }
    close(got[2], 0.5, 1e-6);
    // A metal keeps its response whatever the dielectric block says.
    close(dielectric_weight(&zero, 1.0), 1.0, 0.0);
    close(dielectric_weight(&zero, 0.0), 0.0, 0.0);
    close(dielectric_weight(&forty, 0.5), 0.7, 1e-6);
}

/// The film's closed form matches the brute-force spectral integral at the extension's example
/// values (IOR 2.24, 132 nm) across view angles; the specular block does not change the film's own
/// reflectance, which is a function of the base F0 alone.
#[test]
fn the_film_formula_holds_at_ior_2_24_and_132_nm_across_view_angles() {
    for cos_i in [1.0f32, 0.8, 0.6, 0.4, 0.2, 0.1] {
        let closed = reflectance(cos_i, 2.24, 132.0, [0.04; 3]);
        let integral = spectral_reflectance(cos_i, 2.24, 132.0, [0.04; 3]);
        for k in 0..3 {
            // The closed form's own bounds: 0.012 off the rim, 0.05 for cos < 0.3.
            close(closed[k], integral[k], if cos_i < 0.3 { 0.05 } else { 0.012 });
        }
    }
}

const FILM: ThinFilmFactors = ThinFilmFactors {
    factor: 1.0,
    ior: 2.24,
    thickness_min: 132.0,
    thickness_max: 132.0,
};

fn dark_gloss() -> LabMaterial {
    LabMaterial {
        base_color: [0.02, 0.02, 0.03, 1.0],
        roughness: 0.25,
        ..LabMaterial::EMPTY
    }
}

fn with_specular(factor: f32, color: [f32; 3]) -> LabMaterial {
    LabMaterial {
        specular: SpecularFactors {
            factor,
            color,
            map_unsampled: false,
        },
        ..dark_gloss()
    }
}

fn frame_of(device: &RenderDevice, material: &LabMaterial) -> Vec<u8> {
    let (verts, idx) = uv_sphere(1.0, 48, 24);
    let mesh = FrameMesh {
        is_static: false,
        mesh_key: 1,
        material_key: 100,
        object_key: 200,
        vertices: &verts,
        indices: &idx,
        material,
        model: regia_core::glam::Mat4::IDENTITY.to_cols_array_2d(),
        joints: &[],
        receiver_layer: 0,
        shadow: ShadowCast::All,
        uv1: &[],
        lod_dither: 0.0,
    };
    let scene = FrameScene {
        width: WIDTH,
        height: HEIGHT,
        eye: [0.0, 0.0, 3.5],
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
        quality: FrameQuality::LAB,
        meshes: vec![mesh],
    };
    let mut renderer = FrameRenderer::new();
    renderer.render_offscreen(device, &scene).expect("frame").pixels
}

/// Per-channel sum over the frame.
fn sums(pixels: &[u8]) -> [f64; 3] {
    let mut s = [0.0f64; 3];
    for p in pixels.as_chunks::<4>().0 {
        for k in 0..3 {
            s[k] += f64::from(p[k]);
        }
    }
    s
}

fn luma(pixels: &[u8]) -> f64 {
    sums(pixels).iter().sum()
}

/// The extension's defaults are the plain material bit for bit.
#[test]
fn the_default_specular_block_draws_as_no_block() {
    let device = device();
    let plain = frame_of(&device, &dark_gloss());
    let explicit = frame_of(&device, &with_specular(1.0, [1.0; 3]));
    assert_eq!(plain, explicit);
}

/// A dark glossy dielectric is nearly all specular: factor 0 < 0.4 < 1 < 2 in pixel energy, and
/// the factor-0 frame still draws the sphere (diffuse stays).
#[test]
fn the_specular_factor_scales_the_direct_and_environment_response() {
    let device = device();
    let mut energy = Vec::new();
    for factor in [0.0f32, 0.4, 1.0, 2.0] {
        energy.push(luma(&frame_of(&device, &with_specular(factor, [1.0; 3]))));
    }
    assert!(
        energy.windows(2).all(|w| w[0] < w[1]),
        "pixel energy by factor 0, 0.4, 1, 2: {energy:?}"
    );
}

/// A red-only specular colour keeps the red reflection and takes the F0 share out of green and
/// blue (F90 is the untinted factor, so the grazing rim keeps some). The sky behind the sphere
/// holds most of the frame's energy, so each frame is measured against the factor-0 frame, which
/// draws the same sky and no reflection.
#[test]
fn a_coloured_factor_tints_the_reflection() {
    let device = device();
    let none = sums(&frame_of(&device, &with_specular(0.0, [1.0; 3])));
    let reflection = |s: [f64; 3]| [s[0] - none[0], s[1] - none[1], s[2] - none[2]];
    let plain = reflection(sums(&frame_of(&device, &dark_gloss())));
    let tinted = reflection(sums(&frame_of(&device, &with_specular(1.0, [1.0, 0.0, 0.0]))));
    assert!(
        plain.iter().all(|&e| e > 0.0),
        "the plain sphere reflects: {plain:?}"
    );
    assert!(tinted[1] < plain[1] * 0.8, "green {tinted:?} against {plain:?}");
    assert!(tinted[2] < plain[2] * 0.8, "blue {tinted:?} against {plain:?}");
    assert!(tinted[0] > plain[0] * 0.8, "red {tinted:?} against {plain:?}");
}

/// A metal keeps its response: the dielectric block changes none of its pixels.
#[test]
fn a_metal_ignores_the_dielectric_block() {
    let device = device();
    let metal = |specular: SpecularFactors| LabMaterial {
        base_color: [0.9, 0.6, 0.3, 1.0],
        metallic: 1.0,
        roughness: 0.3,
        specular,
        ..LabMaterial::EMPTY
    };
    let plain = frame_of(&device, &metal(SpecularFactors::DEFAULT));
    let authored = frame_of(
        &device,
        &metal(SpecularFactors {
            factor: 0.0,
            color: [0.0, 1.0, 0.0],
            map_unsampled: false,
        }),
    );
    assert_eq!(plain, authored);
}

/// The film composes with the specular block: the film still shades, and a dimmer block dims it.
#[test]
fn the_film_composes_with_the_specular_block() {
    let device = device();
    let film = |specular: SpecularFactors| LabMaterial {
        thin_film: FILM,
        specular,
        ..dark_gloss()
    };
    let bare = frame_of(&device, &dark_gloss());
    let filmed = frame_of(&device, &film(SpecularFactors::DEFAULT));
    assert_ne!(bare, filmed, "the film shades");
    let dimmer = frame_of(
        &device,
        &film(SpecularFactors {
            factor: 0.4,
            ..SpecularFactors::DEFAULT
        }),
    );
    assert_ne!(filmed, dimmer);
}

/// Sheen adds a lobe to a rough dark cloth; black sheen is the plain material bit for bit.
#[test]
fn sheen_adds_a_lobe_and_black_sheen_adds_none() {
    let device = device();
    let cloth = |sheen: SheenFactors| LabMaterial {
        base_color: [0.05, 0.05, 0.08, 1.0],
        roughness: 0.8,
        sheen,
        ..LabMaterial::EMPTY
    };
    let plain = frame_of(&device, &cloth(SheenFactors::OFF));
    let black = frame_of(
        &device,
        &cloth(SheenFactors {
            color: [0.0; 3],
            roughness: 0.5,
            map_unsampled: false,
        }),
    );
    assert_eq!(plain, black);
    let sheen = frame_of(
        &device,
        &cloth(SheenFactors {
            color: [0.9, 0.9, 0.9],
            roughness: 0.5,
            map_unsampled: false,
        }),
    );
    assert!(
        luma(&sheen) > luma(&plain),
        "{} vs {}",
        luma(&sheen),
        luma(&plain)
    );
}
