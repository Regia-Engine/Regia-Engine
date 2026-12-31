// SPDX-License-Identifier: MPL-2.0
//! The four studio grooms and their display-referred FLIP comparison.

use std::f32::consts::{PI, TAU};
use std::path::Path;
use std::sync::Arc;

use regia_asset::groom::{GroomAsset, GroomGuideCurve, GroomInterpolation, GroomShading};
use regia_core::glam::{Mat4, Vec3};
use regia_render::hair::cards::CardMaps;
use regia_render::hair::strands::StrandGroom;
use regia_render::{
    DirectionalLightUniform, ForwardResult, GraphTexture, HairFactors, LabMaterial, LabMesh, LabScene,
    LabTexture, LabVertex, PostSettings,
};

pub(super) type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

pub(super) const GUIDE_COUNT: usize = 250;

pub(super) fn curve(i: usize, t: f32, long: bool) -> Vec3 {
    // Sunflower roots cover the crown without concentric rings. The path follows an
    // ellipsoid to the temple and continues under gravity at the sides and back.
    let s = (i as f32 + 0.5) / GUIDE_COUNT as f32;
    let theta0 = (1.0 - 0.78 * s).acos();
    let phi0 = i as f32 * 2.3999631;
    let front = phi0.sin().max(0.0).powi(3);
    let length = 1.0 + 0.11 * (1.91 * i as f32).sin() + 0.04 * (3.51 * i as f32).cos();
    let angle = theta0 + t * length * (if long { 2.05 } else { 1.32 }) * (1.0 - 0.66 * front);
    let part = front * (4.0 * (phi0.cos() - 0.2)).tanh();
    let phi = phi0 + (0.36 - 0.57 * part) * t + 0.15 * t * (TAU * t + 2.0 * phi0).sin();
    let theta = angle.min(1.65);
    let drop = (angle - theta).max(0.0);
    let wave = 0.004 * t * (8.0 * t + phi0).sin() + 0.002 * t * t * (14.0 * t + 2.0 * phi0).cos();
    let radius = 0.110 + wave + 0.012 * (PI * t).sin() + 0.009 * drop;
    Vec3::new(
        radius * theta.sin() * phi.cos(),
        0.141 * theta.cos() - 0.16 * drop,
        0.95 * radius * theta.sin() * phi.sin(),
    )
}

fn groom_and_cards(long: bool, dark: bool) -> Result<(LabMesh, LabMaterial)> {
    let mut guides = Vec::new();
    let mut card = LabMesh::unskinned();
    for i in 0..GUIDE_COUNT {
        let mut points = Vec::new();
        let mut widths = Vec::new();
        let base = card.vertices.len() as u32;
        for j in 0..=12 {
            let t = j as f32 / 12.0;
            let p = curve(i, t, long);
            points.push(p.to_array());
            widths.push(0.00018 * (1.0 - 0.82 * t * t));
            let tangent = (curve(i, (t + 0.01).min(1.0), long) - curve(i, (t - 0.01).max(0.0), long))
                .normalize_or_zero();
            let radial = Vec3::new(p.x, 0.15 * p.y, p.z).normalize_or_zero();
            let across = tangent.cross(radial).normalize_or_zero();
            let width = 0.014 * (1.0 - 0.84 * t * t);
            for side in [-1.0, 1.0] {
                let mut vertex = LabVertex::from_pos_normal_uv(
                    (p + side * width * across).to_array(),
                    radial.to_array(),
                    [(side + 1.0) * 0.5, t],
                );
                vertex.tangent = tangent.extend(1.0).to_array();
                card.vertices.push(vertex);
            }
            if j > 0 {
                let prev = base + (j - 1) * 2;
                card.indices
                    .extend_from_slice(&[prev, prev + 1, prev + 2, prev + 2, prev + 1, prev + 3]);
            }
        }
        guides.push(GroomGuideCurve {
            group: String::new(),
            points,
            widths,
            root_binding: None,
        });
    }
    let shading = GroomShading {
        melanin: if dark { 0.92 } else { 0.14 },
        red_melanin: if dark { 0.06 } else { 0.28 },
        roughness: 0.36,
        azimuthal_roughness: 0.48,
        per_strand_variation: 0.28,
        root_color: if dark {
            [0.16, 0.11, 0.09]
        } else {
            [0.62, 0.42, 0.22]
        },
        tip_color: if dark {
            [0.34, 0.24, 0.17]
        } else {
            [0.98, 0.78, 0.48]
        },
        ..Default::default()
    };
    let asset = GroomAsset {
        format_version: 1,
        name: "studio swatch".into(),
        binding_mesh: None,
        guides,
        interpolation: GroomInterpolation {
            strands_per_guide: 100,
            clumping: 0.22,
            seed: 17231,
            root_radius_m: 0.008,
        },
        shading,
    };
    let mut rgba = Vec::new();
    let mut strand = Vec::new();
    for y in 0..32 {
        for x in 0..32 {
            let edge = (PI * (x as f32 + 0.5) / 32.0).sin();
            let fiber = 0.55 + 0.45 * (1.78 * x as f32 + 0.055 * y as f32).sin().abs();
            let tint = (172.0 + 80.0 * fiber) as u8;
            rgba.extend_from_slice(&[tint, tint, tint, (255.0 * edge * fiber) as u8]);
            strand.extend_from_slice(&[
                (y * 255 / 31) as u8,
                (160.0 * (1.0 - y as f32 / 40.0) * edge) as u8,
                (255.0 * fiber) as u8,
                120,
            ]);
        }
    }
    let image = |rgba| LabTexture {
        width: 32,
        height: 32,
        rgba,
    };
    let material = LabMaterial {
        hair: HairFactors {
            primary_strength: if dark { 0.0008 } else { 0.004 },
            secondary_strength: if dark { 0.012 } else { 0.034 },
            transmission: 0.15,
            tip_alpha: 0.65,
            root_color: shading.root_color,
            tip_color: shading.tip_color,
            ..HairFactors::strands()
        },
        base_color: if dark {
            [0.034, 0.020, 0.011, 1.0]
        } else {
            [0.32, 0.19, 0.085, 1.0]
        },
        albedo: Some(image(rgba)),
        alpha_mode: regia_render::ALPHA_MASK,
        alpha_cutoff: 0.31,
        double_sided: true,
        card_maps: CardMaps {
            depth_scale: 2.6,
            strand: Some(GraphTexture::rgba(image(strand), false)),
            ..Default::default()
        },
        strands: Some(Arc::new(StrandGroom::from_asset(&asset)?)),
        ..LabMaterial::default()
    };
    Ok((card, material))
}

pub(super) fn lab() -> Result<LabScene> {
    let mut meshes = Vec::new();
    let mut materials = vec![LabMaterial {
        base_color: [0.21, 0.20, 0.19, 1.0],
        roughness: 0.82,
        ..Default::default()
    }];
    for (slot, (long, dark)) in [(true, false), (true, true), (false, false), (false, true)]
        .into_iter()
        .enumerate()
    {
        let (mut card, material) = groom_and_cards(long, dark)?;
        let offset = Vec3::new(
            if dark { 0.145 } else { -0.145 },
            if long { 0.224 } else { -0.224 },
            0.0,
        );
        let (vertices, indices) = regia_render::uv_sphere(1.0, 32, 24);
        meshes.push(LabMesh {
            vertices,
            indices,
            model: (Mat4::from_translation(offset - Vec3::Y * 0.012)
                * Mat4::from_scale(Vec3::new(0.095, 0.138, 0.092)))
            .to_cols_array_2d(),
            ..LabMesh::unskinned()
        });
        card.material = slot + 1;
        card.model = Mat4::from_translation(offset).to_cols_array_2d();
        meshes.push(card);
        materials.push(material);
    }
    let backdrop_slot = materials.len();
    materials.push(LabMaterial {
        unlit: true,
        base_color: [0.075, 0.084, 0.098, 1.0],
        ..LabMaterial::default()
    });
    let backdrop = |x, y| LabVertex::from_pos_normal_uv([x, y, -0.55], [0., 0., 1.], [0., 0.]);
    meshes.push(LabMesh {
        material: backdrop_slot,
        vertices: vec![
            backdrop(-2., -2.),
            backdrop(2., -2.),
            backdrop(2., 2.),
            backdrop(-2., 2.),
        ],
        indices: vec![0, 1, 2, 0, 2, 3],
        ..LabMesh::unskinned()
    });
    Ok(LabScene {
        width: 640,
        height: 768,
        eye: [0.05, 0.025, 1.17],
        target: [0.0, 0.0, 0.0],
        fov_y: 0.77,
        near: 0.01,
        far: 50.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 12.0,
        ambient_lux: 1600.0,
        double_sided: true,
        directional: DirectionalLightUniform::new([0.60, -0.46, -0.65], [1.0, 0.95, 0.87], 34000.0),
        local_lights: Vec::new(),
        post: Some(PostSettings {
            enabled: true,
            taa: false,
            bloom: false,
            auto_exposure: false,
            exposure_ev: 12.0,
            ..Default::default()
        }),
        materials,
        meshes,
    })
}

pub(super) fn compare(path: &Path, img: &ForwardResult) -> Result<()> {
    let mut reference = png::Decoder::new(std::io::BufReader::new(std::fs::File::open(path)?)).read_info()?;
    if reference.info().width != img.width
        || reference.info().height != img.height
        || reference.info().color_type != png::ColorType::Rgba
        || reference.info().bit_depth != png::BitDepth::Eight
    {
        return Err("expected an RGBA8 reference of the lab dimensions".into());
    }
    let mut pixels = vec![0; img.pixels.len()];
    reference.next_frame(&mut pixels)?;
    let (result, _) = regia_render::compare::compare_srgb8(
        &pixels,
        &img.pixels,
        img.width,
        img.height,
        regia_render::compare::DEFAULT_PPD,
    );
    println!("FLIP mean {:.6}, p95 {:.6}", result.flip_mean, result.flip_p95);
    if result.flip_mean > 0.025 || result.flip_p95 > 0.1 {
        return Err("hair strand FLIP exceeds the mean or p95 threshold".into());
    }
    Ok(())
}
