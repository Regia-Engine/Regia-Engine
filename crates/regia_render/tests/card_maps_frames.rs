// SPDX-License-Identifier: MPL-2.0
//! Generated baked-map lab frames, with numeric controls and no golden images.
use regia_core::glam::{Mat4, Vec3};
use regia_render::hair::cards::{CardMaps, DEPTH, ID, ROOT, ROUGHNESS, deformed_frame};
use regia_render::{
    ALPHA_MASK, DirectionalLightUniform, FoliageSway, FrameQuality, FrameRenderer, GraphTexture, HairFactors,
    LabMaterial, LabMesh, LabScene, LabTexture, LabVertex, PostSettings, RenderDevice,
};

const SIZE: u32 = 128;

fn solid(bytes: [u8; 4]) -> GraphTexture {
    GraphTexture::rgba(
        LabTexture {
            width: 4,
            height: 4,
            rgba: bytes.repeat(16),
        },
        false,
    )
}

fn material() -> LabMaterial {
    LabMaterial {
        base_color: [0.42, 0.19, 0.07, 1.0],
        roughness: 0.6,
        double_sided: true,
        alpha_mode: ALPHA_MASK,
        hair: HairFactors {
            shift_noise: 0.0,
            ..HairFactors::strands()
        },
        ..LabMaterial::default()
    }
}

fn card() -> LabMesh {
    let mut mesh = LabMesh::unskinned();
    for row in 0..=16 {
        let v = row as f32 / 16.0;
        for (x, u) in [(-0.45, 0.0), (0.45, 1.0)] {
            let mut vertex = LabVertex::from_pos_normal_uv([x, v * 1.6, 0.0], [0.0, 0.0, 1.0], [u, v]);
            vertex.tangent = [0.0, 1.0, 0.0, 1.0];
            mesh.vertices.push(vertex);
        }
        if row < 16 {
            let a = row * 2;
            mesh.indices
                .extend_from_slice(&[a, a + 1, a + 2, a + 1, a + 3, a + 2]);
        }
    }
    mesh
}

fn lab(material: LabMaterial) -> LabScene {
    LabScene {
        width: SIZE,
        height: SIZE,
        eye: [0.0, 0.8, 3.0],
        target: [0.0, 0.8, 0.0],
        fov_y: 0.7,
        near: 0.1,
        far: 20.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 12.0,
        ambient_lux: 1000.0,
        double_sided: true,
        post: Some(PostSettings {
            enabled: true,
            bloom: false,
            auto_exposure: false,
            taa: false,
            exposure_ev: 12.0,
            ..Default::default()
        }),
        directional: DirectionalLightUniform::new([0.4, -0.2, -0.9], [1.0; 3], 50_000.0),
        local_lights: vec![],
        materials: vec![material],
        meshes: vec![card()],
    }
}

fn render(renderer: &mut FrameRenderer, device: &RenderDevice, lab: &LabScene) -> Vec<[f32; 3]> {
    render_keyed(renderer, device, lab, None)
}

fn render_keyed(
    renderer: &mut FrameRenderer,
    device: &RenderDevice,
    lab: &LabScene,
    key: Option<u64>,
) -> Vec<[f32; 3]> {
    let mut scene = lab.as_frame_scene_with_quality(FrameQuality::LAB);
    if let Some(key) = key {
        for mesh in &mut scene.meshes {
            mesh.material_key = key;
        }
    }
    renderer.request_hdr_capture();
    renderer.render_offscreen(device, &scene).expect("lab frame");
    renderer
        .take_hdr_capture(device)
        .expect("readback")
        .expect("HDR capture")
        .rgb
}

fn mean(pixels: &[[f32; 3]]) -> f32 {
    let mut sum = 0.0;
    for y in 35..93 {
        for x in 50..78 {
            let p = pixels[(y * SIZE + x) as usize];
            sum += p.iter().sum::<f32>();
        }
    }
    sum / (58.0 * 28.0)
}

fn change(a: &[[f32; 3]], b: &[[f32; 3]]) -> f32 {
    a.iter()
        .zip(b)
        .flat_map(|(a, b)| a.iter().zip(b).map(|(a, b)| (a - b).abs()))
        .sum()
}

#[test]
fn baked_card_inputs_change_the_intended_terms_and_disabled_maps_are_identity() {
    let device = RenderDevice::shared_headless().expect("headless device");
    let mut renderer = FrameRenderer::new();
    let mut scene = lab(material());
    let plain = render(&mut renderer, &device, &scene);
    scene.materials[0].card_maps.strand = Some(solid([0, 255, 0, 255]));
    scene.materials[0].card_maps.channels = 0;
    assert_eq!(
        plain,
        render(&mut renderer, &device, &scene),
        "disabled channels preserve every pixel"
    );

    scene.materials[0].card_maps.channels = DEPTH;
    scene.materials[0].card_maps.depth_scale = 2.0;
    let occluded = render(&mut renderer, &device, &scene);
    let ratio = mean(&occluded) / mean(&plain);
    assert!(
        (ratio - (-2.0f32).exp()).abs() < 0.003,
        "depth visibility CPU/GPU: {ratio}"
    );

    scene.materials[0].card_maps.channels = ROOT;
    scene.materials[0].hair.primary_strength = 0.0;
    scene.materials[0].hair.secondary_strength = 0.0;
    scene.materials[0].hair.root_color = [0.1; 3];
    scene.materials[0].hair.tip_color = [1.0; 3];
    scene.materials[0].card_maps.root_darkening = 0.5;
    let root = render(&mut renderer, &device, &scene);
    scene.materials[0].card_maps.strand = Some(solid([255, 255, 0, 255]));
    let tip = render(&mut renderer, &device, &scene);
    assert!(mean(&root) < mean(&tip) * 0.5, "R replaces v and darkens roots");

    scene.materials[0] = material();
    scene.materials[0].card_maps.channels = ID;
    scene.materials[0].card_maps.hue_variation = 0.8;
    scene.materials[0].card_maps.value_variation = 0.5;
    scene.materials[0].card_maps.strand = Some(solid([128, 0, 0, 128]));
    let id_a = render(&mut renderer, &device, &scene);
    scene.materials[0].card_maps.strand = Some(solid([128, 0, 255, 128]));
    let id_b = render(&mut renderer, &device, &scene);
    assert!(change(&id_a, &id_b) > 10.0, "B drives per-strand hue and value");
    scene.materials[0].card_maps.hue_variation = 0.0;
    scene.materials[0].card_maps.value_variation = 0.0;
    scene.materials[0].hair.shift_noise = 0.6;
    let id_shift_b = render(&mut renderer, &device, &scene);
    scene.materials[0].card_maps.strand = Some(solid([128, 0, 0, 128]));
    let id_shift_a = render(&mut renderer, &device, &scene);
    assert!(
        change(&id_shift_a, &id_shift_b) > 10.0,
        "B replaces procedural shift jitter"
    );

    scene.materials[0] = material();
    scene.materials[0].card_maps.channels = ROUGHNESS;
    scene.materials[0].card_maps.strand = Some(solid([128, 0, 128, 40]));
    let smooth = render(&mut renderer, &device, &scene);
    scene.materials[0].card_maps.strand = Some(solid([128, 0, 128, 220]));
    let rough = render(&mut renderer, &device, &scene);
    assert!(change(&smooth, &rough) > 10.0, "A changes lobe widths");

    scene.materials[0] = material();
    scene.materials[0].card_maps.flow = Some(solid([255, 128, 0, 255]));
    let along = render(&mut renderer, &device, &scene);
    scene.materials[0].card_maps.flow = Some(solid([128, 255, 0, 255]));
    let across = render(&mut renderer, &device, &scene);
    assert!(
        change(&along, &across) > 10.0,
        "flow replaces the mesh strand tangent"
    );

    scene.materials[0].hair.enabled = false;
    let off_maps = render(&mut renderer, &device, &scene);
    scene.materials[0].card_maps = CardMaps::EMPTY;
    assert_eq!(
        off_maps,
        render(&mut renderer, &device, &scene),
        "hair off ignores maps"
    );
}

#[test]
fn swaying_flow_highlight_matches_the_cpu_deformed_card() {
    let device = RenderDevice::shared_headless().expect("headless device");
    let mut renderer = FrameRenderer::new();
    let sway = FoliageSway {
        stiffness: 0.08,
        height_m: 1.6,
        flutter_m: 0.0,
        ..Default::default()
    };
    let wind = [4.0, 0.0];
    let time = 0.75;
    let mut base = material();
    base.card_maps.flow = Some(solid([220, 200, 0, 255]));
    let mut scene = lab(sway.adopt(&base).expect("adopt card"));
    renderer.set_foliage_wind(Some(wind));
    renderer.set_material_clock(time, time);
    let gpu = render(&mut renderer, &device, &scene);
    for vertex in &mut scene.meshes[0].vertices {
        let position = vertex.position;
        let normal = vertex.normal;
        let offset = |p| sway.offset(p, normal, 1.0, [0.0; 3], time, wind);
        let (t, n) = deformed_frame(position, [0.0, 1.0, 0.0], normal, 1.0, offset);
        vertex.position = (Vec3::from_array(position) + Vec3::from_array(offset(position))).to_array();
        vertex.tangent = [t[0], t[1], t[2], 1.0];
        vertex.normal = n;
    }
    scene.materials[0] = FoliageSway::still(&scene.materials[0]);
    let cpu = render(&mut renderer, &device, &scene);
    let error = change(&gpu, &cpu) / (SIZE * SIZE) as f32;
    if error >= 0.01 {
        let mut differences: Vec<_> = gpu
            .iter()
            .zip(&cpu)
            .enumerate()
            .map(|(index, (a, b))| (index, a.iter().zip(b).map(|(a, b)| (a - b).abs()).sum::<f32>()))
            .collect();
        differences.sort_by(|a, b| b.1.total_cmp(&a.1));
        eprintln!(
            "flow comparison: gpu_mean={} cpu_mean={} changed_pixels={} largest={:?}",
            mean(&gpu),
            mean(&cpu),
            differences.iter().filter(|(_, error)| *error > 0.01).count(),
            &differences[..8]
        );
    }
    assert!(
        error < 0.01,
        "WPO flow frame must match CPU displacement and frame: {error}"
    );
    assert!(mean(&gpu) > 0.01, "comparison must contain lit card pixels");
}

#[test]
fn generated_hair_and_grass_card_lab_sample() {
    let device = RenderDevice::shared_headless().expect("headless device");
    let mut hair = material();
    hair.hair.primary_strength = 0.005;
    hair.hair.secondary_strength = 0.12;
    hair.card_maps.root_darkening = 0.25;
    let mut rgba = Vec::new();
    let mut color = Vec::new();
    let mut flow = Vec::new();
    for y in 0..32u32 {
        for x in 0..32u32 {
            rgba.extend_from_slice(&[
                (y * 255 / 31) as u8,
                ((x / 4) * 24) as u8,
                ((x / 4) * 32) as u8,
                100,
            ]);
            color.extend_from_slice(&[150, 95, 45, if x.is_multiple_of(4) { 0 } else { 255 }]);
            flow.extend_from_slice(&[220, (160 + y * 2) as u8, 0, 255]);
        }
    }
    hair.albedo = Some(LabTexture {
        width: 32,
        height: 32,
        rgba: color,
    });
    hair.card_maps.strand = Some(GraphTexture::rgba(
        LabTexture {
            width: 32,
            height: 32,
            rgba,
        },
        false,
    ));
    hair.card_maps.flow = Some(GraphTexture::rgba(
        LabTexture {
            width: 32,
            height: 32,
            rgba: flow,
        },
        false,
    ));
    let mut grass = hair.clone();
    grass.base_color = [0.2, 0.9, 0.13, 1.0];
    if let Some(albedo) = grass.albedo.as_mut() {
        for pixel in albedo.rgba.as_chunks_mut::<4>().0 {
            pixel[..3].copy_from_slice(&[80, 180, 40]);
        }
    }
    grass.hair.transmission = 0.6;
    grass.hair.primary_strength = 0.1;
    let sway = FoliageSway {
        height_m: 1.6,
        flutter_m: 0.0,
        ..Default::default()
    };
    let mut scene = lab(hair);
    scene.materials.push(sway.adopt(&grass).expect("grass sway"));
    scene.width = 256;
    scene.eye = [0.0, 0.8, 3.8];
    scene.meshes[0].model = Mat4::from_translation(Vec3::new(-0.65, 0.0, 0.0)).to_cols_array_2d();
    let mut grass_mesh = card();
    grass_mesh.material = 1;
    grass_mesh.model = Mat4::from_translation(Vec3::new(0.65, 0.0, 0.0)).to_cols_array_2d();
    scene.meshes.push(grass_mesh);
    for (offset, yaw) in [(-0.12, -0.3), (0.12, 0.3)] {
        for (center, material_index) in [(-0.65, 0), (0.65, 1)] {
            let mut layer = card();
            layer.material = material_index;
            layer.model = (Mat4::from_translation(Vec3::new(center + offset, 0.0, 0.08))
                * Mat4::from_rotation_y(yaw))
            .to_cols_array_2d();
            scene.meshes.push(layer);
        }
    }
    let mut renderer = FrameRenderer::new();
    renderer.set_foliage_wind(Some([3.0, 0.0]));
    renderer.set_material_clock(0.75, 0.75);
    let frame = renderer
        .render_offscreen(&device, &scene.as_frame_scene())
        .expect("sample");
    let pixels = frame.pixels.as_chunks::<4>().0;
    assert!(
        pixels.iter().any(|p| u16::from(p[1]) > u16::from(p[0]) * 3 / 2),
        "grass card is visible"
    );
    assert!(
        pixels.iter().any(|p| u16::from(p[0]) > u16::from(p[1]) * 5 / 4),
        "hair card is visible"
    );
    if let Some(directory) = std::env::var_os("REGIA_CARD_MAP_PREVIEW") {
        let directory = std::path::PathBuf::from(directory);
        std::fs::create_dir_all(&directory).expect("preview directory");
        let file = std::fs::File::create(directory.join("hair-grass-card-maps.png")).expect("preview");
        let mut encoder = png::Encoder::new(file, scene.width, scene.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().expect("header");
        writer.write_image_data(&frame.pixels).expect("pixels");
        writer.finish().expect("finish PNG");
    }
}

#[test]
fn temporal_hair_preserves_minified_strands_with_general_hashing_disabled() {
    let device = RenderDevice::shared_headless().expect("headless device");
    let mut renderer = FrameRenderer::new();
    renderer.set_taa_hashed_alpha(false);
    let mut base = material();
    let mut rgba = Vec::new();
    for _y in 0..128 {
        for x in 0..128u32 {
            rgba.extend_from_slice(&[180, 110, 60, if x.is_multiple_of(4) { 255 } else { 0 }]);
        }
    }
    base.albedo = Some(LabTexture {
        width: 128,
        height: 128,
        rgba,
    });
    let mut scene = lab(base.clone());
    scene.post.as_mut().expect("post").taa = true;
    let mut energy = 0.0;
    for _ in 0..16 {
        energy += mean(&render(&mut renderer, &device, &scene));
    }
    let hair_mean = energy / 16.0;
    scene.materials[0].hair.enabled = false;
    let mut fixed_renderer = FrameRenderer::new();
    fixed_renderer.set_taa_hashed_alpha(false);
    let fixed = mean(&render(&mut fixed_renderer, &device, &scene));
    assert!(
        hair_mean > fixed + 0.01,
        "temporal alpha keeps thin mip coverage: hair {hair_mean}, fixed {fixed}"
    );

    let sway = FoliageSway {
        height_m: 1.6,
        flutter_m: 0.0,
        ..Default::default()
    };
    scene.materials[0] = sway.adopt(&base).expect("graph hair");
    let mut graph_renderer = FrameRenderer::new();
    graph_renderer.set_taa_hashed_alpha(false);
    let graph = mean(&render(&mut graph_renderer, &device, &scene));
    assert!(
        graph > fixed + 0.01,
        "graph depth/color agree on the hair alpha strategy"
    );
}

#[test]
fn per_frame_card_variant_matches_full_and_leaves_unmapped_frames_small() {
    use regia_render::{ForwardExtras, ForwardVariantMode};
    let device = RenderDevice::shared_headless().expect("headless device");
    let mut scene = lab(material());
    scene.materials[0].card_maps.strand = Some(solid([96, 80, 180, 160]));
    scene.materials[0].card_maps.flow = Some(solid([220, 200, 0, 255]));
    let full = render(&mut FrameRenderer::new(), &device, &scene);
    let mut renderer = FrameRenderer::new();
    renderer.set_forward_variant_mode(Some(ForwardVariantMode::PerFrame));
    let small = render(&mut renderer, &device, &scene);
    assert!(
        renderer
            .forward_variants_report()
            .composed
            .contains(ForwardExtras::CARD_MAPS)
    );
    assert!(
        change(&full, &small) / ((SIZE * SIZE) as f32) < 0.001,
        "card variant preserves full-mode pixels"
    );
    scene.materials[0].card_maps = CardMaps::EMPTY;
    render(&mut renderer, &device, &scene);
    assert!(
        !renderer
            .forward_variants_report()
            .composed
            .contains(ForwardExtras::CARD_MAPS)
    );
}

#[test]
fn activating_card_slots_under_a_stable_host_key_rebinds_the_maps() {
    let device = RenderDevice::shared_headless().expect("headless device");
    let mut renderer = FrameRenderer::new();
    let mut scene = lab(material());
    scene.materials[0].card_maps.strand = Some(solid([128, 255, 128, 128]));
    scene.materials[0].card_maps.depth_scale = 2.0;
    scene.materials[0].card_maps.channels = 0;
    let plain = render_keyed(&mut renderer, &device, &scene, Some(0xCA4D));
    scene.materials[0].card_maps.channels = DEPTH;
    let dark = render_keyed(&mut renderer, &device, &scene, Some(0xCA4D));
    assert!((mean(&dark) / mean(&plain) - (-2.0f32).exp()).abs() < 0.003);
    scene.materials[0].card_maps.channels = 0;
    assert_eq!(plain, render_keyed(&mut renderer, &device, &scene, Some(0xCA4D)));
}
