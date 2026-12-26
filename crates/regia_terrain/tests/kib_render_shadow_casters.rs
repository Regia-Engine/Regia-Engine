// SPDX-License-Identifier: MPL-2.0
//! Regressions for KIF-0664, KIF-0665, KIF-2280 and KIF-2281 (extra directional shadow casters
//! and caching, terrain underside decal receiver and local-light shadow casting), on lavapipe.

use std::sync::{Arc, OnceLock};

use regia_core::glam::{Vec3, Vec4};
use regia_render::{
    AtmosphereParameters, AtmospherePreset, DirectionalLightUniform, FrameMesh, FrameQuality, FrameRenderer,
    LabLocalLight, LabMaterial, LabMesh, LabPointLight, LabScene, LabVertex, LightsViews, OutdoorParams,
    PostSettings, RenderDevice, RenderProfile, RenderProfilePreset, SharedPassDraw,
};
use regia_terrain::{
    CdlodConfig, GrassLayer, GrassMask, GrassMaskInputs, GrassQuality, GrassRequest, GrassSet, HoleShape,
    HolesMask, LayerDesc, LayerTextures, MaterialParams, Rgba8Image, RockStyle, ScatterField, ScatterLibrary,
    ScatterSet, ScatterSource, ScatterView, TerrainLayers, TerrainMap, TerrainRelief, TerrainSharedDraw,
    procedural_rock,
};

const W: u32 = 192;
const H: u32 = 108;
const FOV: f32 = 0.9;

fn device() -> &'static RenderDevice {
    static DEVICE: OnceLock<RenderDevice> = OnceLock::new();
    DEVICE.get_or_init(|| match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU device (lavapipe?): {err}"),
    })
}

fn high_quality() -> FrameQuality {
    let mut quality =
        FrameQuality::from_profile(&RenderProfile::from_preset(RenderProfilePreset::DesktopHigh));
    quality.taau = false;
    quality.render_scale_permille = 1000;
    quality.gi_probes = false;
    quality.ssao = regia_render::SsaoMode::Off;
    quality.ssr = false;
    quality
}

fn simple_layers() -> TerrainLayers {
    TerrainLayers {
        layers: vec![LayerDesc {
            name: "ground".into(),
            albedo: [0.6, 0.5, 0.4],
            roughness: 1.0,
            tiling: 2.0,
            slope_min: 0.0,
            slope_max: 1.6,
            altitude_min: -500.0,
            altitude_max: 500.0,
            blend_sharpness: 0.15,
            triplanar: false,
            ..LayerDesc::ground()
        }],
        ..Default::default()
    }
}

fn flat_quad(cx: f32, cz: f32, y: f32, half: f32, ny: f32) -> LabMesh {
    let corners = if ny >= 0.0 {
        [
            ([cx - half, y, cz + half], [0.0, 1.0]),
            ([cx + half, y, cz + half], [1.0, 1.0]),
            ([cx + half, y, cz - half], [1.0, 0.0]),
            ([cx - half, y, cz - half], [0.0, 0.0]),
        ]
    } else {
        [
            ([cx - half, y, cz - half], [0.0, 0.0]),
            ([cx + half, y, cz - half], [1.0, 0.0]),
            ([cx + half, y, cz + half], [1.0, 1.0]),
            ([cx - half, y, cz + half], [0.0, 1.0]),
        ]
    };
    LabMesh {
        vertices: corners
            .iter()
            .map(|&(position, uv)| LabVertex::from_pos_normal_uv(position, [0.0, ny, 0.0], uv))
            .collect(),
        indices: vec![0, 1, 2, 0, 2, 3],
        ..LabMesh::unskinned()
    }
}

fn project(eye: [f32; 3], target: [f32; 3], near: f32, far: f32, p: [f32; 3]) -> (u32, u32) {
    let view = regia_core::glam::camera::rh::view::look_at_mat4(
        Vec3::from_array(eye),
        Vec3::from_array(target),
        Vec3::Y,
    );
    let proj = regia_core::glam::camera::rh::proj::directx::perspective(FOV, W as f32 / H as f32, near, far);
    let clip = proj * view * Vec4::new(p[0], p[1], p[2], 1.0);
    let ndc = clip.truncate() / clip.w;
    let x = ((ndc.x * 0.5 + 0.5) * W as f32)
        .round()
        .clamp(0.0, (W - 1) as f32) as u32;
    let y = ((0.5 - ndc.y * 0.5) * H as f32)
        .round()
        .clamp(0.0, (H - 1) as f32) as u32;
    (x, y)
}

fn srgb_to_linear(c: u8) -> f64 {
    let c = f64::from(c) / 255.0;
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn patch_luma(px: &[u8], (cx, cy): (u32, u32), r: u32) -> f64 {
    let mut sum = 0.0;
    let mut n = 0.0;
    for y in cy.saturating_sub(r)..=(cy + r).min(H - 1) {
        for x in cx.saturating_sub(r)..=(cx + r).min(W - 1) {
            let i = ((y * W + x) * 4) as usize;
            let l = 0.2126 * srgb_to_linear(px[i])
                + 0.7152 * srgb_to_linear(px[i + 1])
                + 0.0722 * srgb_to_linear(px[i + 2]);
            sum += l;
            n += 1.0;
        }
    }
    sum / n
}

/// KIF-0664 (terrain) + KIF-0665 (cache): a tall terrain ridge blocks an extra directional light
/// from reaching a flat receiver slab in the valley behind it, and a held frame reuses the cached
/// extra cascades.
#[test]
fn kib_render_shadow_casters_terrain_casts_into_extra_cascade() {
    let n = 65u32;
    let world = 128.0f32;
    let mut heights = Vec::with_capacity((n * n) as usize);
    for row in 0..n {
        for col in 0..n {
            let x = (col as f32 / (n - 1) as f32 - 0.5) * world;
            let _z = (row as f32 / (n - 1) as f32 - 0.5) * world;
            // A 12 m ridge along x in [-10, -2], flat valley at y = 0 elsewhere.
            let h = if (-10.0..=-2.0).contains(&x) { 12.0 } else { 0.0 };
            heights.push(h);
        }
    }
    let map = TerrainMap::from_heights(n, n, heights, world, 1.0, 0.0).expect("ridge map");
    let layers = simple_layers();
    let eye = [4.0, 14.0, 16.0];
    let target = [4.0, 0.5, 0.0];
    let post = PostSettings {
        exposure_ev: 12.0,
        ..PostSettings::golden_deterministic()
    };
    let lab = LabScene {
        width: W,
        height: H,
        eye,
        target,
        fov_y: FOV,
        near: 0.1,
        far: 400.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 12.0,
        ambient_lux: 0.0,
        double_sided: true,
        post: Some(post.clone()),
        directional: DirectionalLightUniform::new([0.0, -1.0, 0.0], [1.0; 3], 0.0),
        local_lights: Vec::new(),
        materials: vec![LabMaterial {
            base_color: [0.7, 0.7, 0.7, 1.0],
            roughness: 1.0,
            metallic: 0.0,
            ..LabMaterial::default()
        }],
        // Receiver slab sitting in the valley at y = 0.5, x in [0, 16].
        meshes: vec![flat_quad(8.0, 0.0, 0.5, 8.0, 1.0)],
    };

    let render = |casts: bool| {
        let mut draw = TerrainSharedDraw::new(device(), map.clone(), &layers, CdlodConfig::default(), 3)
            .expect("terrain");
        draw.set_relief(TerrainRelief::off());
        let mut renderer = FrameRenderer::new();
        renderer.set_shared_draw(Some(Box::new(draw) as Box<dyn SharedPassDraw + Send + Sync>));
        let mut extra_shadows = [false; regia_render::MAX_EXTRA_DIRECTIONAL];
        extra_shadows[0] = casts;
        renderer.set_lights_views(&LightsViews {
            // Light travels along +x and down at 45 degrees: the ridge at x in [-10, -2], y = 12
            // throws its shadow across x in [0, 9.5] at y = 0.5, while x = 14 stays lit.
            extra_directional: vec![DirectionalLightUniform::new([1.0, -1.0, 0.0], [1.0; 3], 30_000.0)],
            extra_shadows,
            ..LightsViews::default()
        });
        let mut frame = lab.as_frame_scene_with_quality(high_quality());
        frame.post = Some(&post);
        let px1 = renderer
            .render_offscreen(device(), &frame)
            .expect("frame 1")
            .pixels;
        let px2 = renderer
            .render_offscreen(device(), &frame)
            .expect("frame 2")
            .pixels;
        let report2 = renderer.shadow_cache_report().clone();
        (px1, px2, report2)
    };

    let (shadowed, shadowed2, report2) = render(true);
    let (unshadowed, _, _) = render(false);
    let in_shadow = project(eye, target, 0.1, 400.0, [4.0, 0.5, 0.0]);
    let in_light = project(eye, target, 0.1, 400.0, [14.0, 0.5, 0.0]);
    let dark = patch_luma(&shadowed, in_shadow, 2);
    let lit_ref = patch_luma(&unshadowed, in_shadow, 2);
    let outside = patch_luma(&shadowed, in_light, 2);
    let outside_ref = patch_luma(&unshadowed, in_light, 2);
    eprintln!(
        "terrain extra shadow: in_shadow {dark:.4} (unshadowed {lit_ref:.4}), outside {outside:.4} ({outside_ref:.4}), frame2 atlas_tiles_drawn={}",
        report2.atlas_tiles_drawn
    );
    assert!(
        lit_ref > 0.05,
        "extra light must light the valley receiver: {lit_ref:.4}"
    );
    assert!(
        dark < 0.25 * lit_ref,
        "terrain ridge must cast into the extra directional cascade: {dark:.4} vs {lit_ref:.4}"
    );
    assert!(
        outside > 0.8 * outside_ref,
        "receiver past the ridge shadow stays lit: {outside:.4} vs {outside_ref:.4}"
    );
    assert_eq!(shadowed, shadowed2, "cached extra cascade must reproduce frame 1");
    assert_eq!(
        report2.atlas_tiles_drawn, 0,
        "held terrain frame must reuse cached extra cascades: {report2:?}"
    );
}

/// KIF-0664 (grass): dense tall grass blades cast into the extra directional light's cascade onto
/// a matte ground/receiver strip beside the grass band.
#[test]
fn kib_render_shadow_casters_grass_casts_into_extra_cascade() {
    let map = TerrainMap::from_heights(65, 65, vec![0.0; 65 * 65], 128.0, 1.0, 0.0).expect("flat map");
    let layers = simple_layers();
    let eye = [4.0, 5.5, 8.0];
    let target = [2.0, 0.2, 0.0];
    let post = PostSettings {
        exposure_ev: 12.0,
        ..PostSettings::golden_deterministic()
    };
    let lab = LabScene {
        width: W,
        height: H,
        eye,
        target,
        fov_y: FOV,
        near: 0.1,
        far: 400.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 12.0,
        ambient_lux: 0.0,
        double_sided: true,
        post: Some(post.clone()),
        directional: DirectionalLightUniform::new([0.0, -1.0, 0.0], [1.0; 3], 0.0),
        local_lights: Vec::new(),
        materials: vec![LabMaterial {
            base_color: [0.75, 0.75, 0.75, 1.0],
            roughness: 1.0,
            metallic: 0.0,
            ..LabMaterial::default()
        }],
        // Receiver strip at y = 0.05 along x in [1, 6] beside grass growing on x < 1.
        meshes: vec![flat_quad(3.5, 0.0, 0.05, 2.5, 1.0)],
    };

    let render = |with_grass: bool| {
        let mut draw = TerrainSharedDraw::new(device(), map.clone(), &layers, CdlodConfig::default(), 3)
            .expect("terrain");
        draw.set_relief(TerrainRelief::off());
        if with_grass {
            let mut set = GrassSet::summer();
            for class in &mut set.classes {
                class.cast_shadows = true;
                class.height_min = 1.6;
                class.height_max = 2.0;
                class.blade_width = 0.12;
                class.density = 64.0;
            }
            let mask = GrassMask::build(
                &set,
                &GrassMaskInputs {
                    layers: Some(&layers),
                    texel_m: 1.0,
                    ..GrassMaskInputs::new(&map)
                },
            )
            .expect("grass mask");
            let layer = GrassLayer::new(&device().device, &device().queue, set, mask).expect("grass");
            layer.handle().set_request(GrassRequest {
                quality: Some(GrassQuality::Ultra),
                shadows: true,
                sway_scale: 0.0,
                ..GrassRequest::default()
            });
            draw.set_grass(Some(layer));
        }
        let mut renderer = FrameRenderer::new();
        renderer.set_shared_draw(Some(Box::new(draw) as Box<dyn SharedPassDraw + Send + Sync>));
        let mut extra_shadows = [false; regia_render::MAX_EXTRA_DIRECTIONAL];
        extra_shadows[0] = true;
        renderer.set_lights_views(&LightsViews {
            // Low-angle extra directional light travelling along +x and down, so grass throws
            // shadows across the receiver slab.
            extra_directional: vec![DirectionalLightUniform::new([3.0, -1.0, 0.0], [1.0; 3], 40_000.0)],
            extra_shadows,
            ..LightsViews::default()
        });
        let mut frame = lab.as_frame_scene_with_quality(high_quality());
        frame.post = Some(&post);
        renderer.render_offscreen(device(), &frame).expect("frame").pixels
    };

    let with_grass = render(true);
    let without_grass = render(false);
    let probe = project(eye, target, 0.1, 400.0, [2.2, 0.05, 0.0]);
    let l_grass = patch_luma(&with_grass, probe, 4);
    let l_bare = patch_luma(&without_grass, probe, 4);
    eprintln!("grass extra shadow: with_grass {l_grass:.4} vs bare {l_bare:.4}");
    assert!(
        l_bare > 0.05,
        "bare receiver must be lit by the extra light: {l_bare:.4}"
    );
    assert!(
        l_grass < 0.75 * l_bare,
        "grass blades must cast shadows into the extra directional cascade: {l_grass:.4} vs {l_bare:.4}"
    );
}

/// KIF-0664 (scatter fields): a ScatterField with shadow-casting rocks casts into the extra
/// directional light's cascade even when the primary sun is off (dark) and the extra light sits at
/// a low elevation off to the side.
#[test]
fn kib_render_shadow_casters_scatter_field_casts_into_extra_cascade() {
    let map = TerrainMap::from_heights(65, 65, vec![0.0; 65 * 65], 128.0, 1.0, 0.0).expect("flat map");
    let layers = simple_layers();
    let set = ScatterSet::from_ron(
        r#"ScatterSet(
            version: 2,
            seed: 7,
            classes: [
                ScatterClass(
                    name: "pillars",
                    meshes: [
                        ScatterMeshRef(mesh: "rock_a", weight: 1.0, min_scale: 3.0, max_scale: 3.5, scale_bias: 1.0),
                    ],
                    cell_size: 8.0,
                    density: 1.0,
                    slope_max: 0.9,
                    contact_ao: 0.0,
                    cast_shadows: true,
                    fade_start: 100.0,
                    fade_end: 140.0,
                ),
            ],
        )"#,
        Some(&layers),
    )
    .expect("scatter set");
    let mut library = ScatterLibrary::new();
    library.insert(
        "rock_a".into(),
        procedural_rock(1, RockStyle::angular([0.4, 0.35, 0.3])),
    );
    let mut field = ScatterField::new(
        &set,
        ScatterSource {
            map: Arc::new(map.clone()),
            holes: None,
            layers: Some(layers.clone()),
            density_maps: regia_terrain::DensityMaps::new(),
        },
        &library,
        0x5CA7,
    )
    .expect("scatter field");
    field.set_background_streaming(false);
    let eye = [0.0, 10.0, 18.0];
    let target = [0.0, 0.0, 0.0];
    field.update(eye);

    let post = PostSettings {
        exposure_ev: 12.0,
        ..PostSettings::golden_deterministic()
    };
    let lab = LabScene {
        width: W,
        height: H,
        eye,
        target,
        fov_y: FOV,
        near: 0.1,
        far: 400.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 12.0,
        ambient_lux: 0.0,
        double_sided: true,
        post: Some(post.clone()),
        directional: DirectionalLightUniform::new([0.0, -1.0, 0.0], [1.0; 3], 0.0),
        local_lights: Vec::new(),
        materials: vec![LabMaterial::default()],
        meshes: Vec::new(),
    };

    let render = |casts: bool| {
        let mut draw = TerrainSharedDraw::new(device(), map.clone(), &layers, CdlodConfig::default(), 3)
            .expect("terrain");
        draw.set_relief(TerrainRelief::off());
        let mut renderer = FrameRenderer::new();
        renderer.set_shared_draw(Some(Box::new(draw) as Box<dyn SharedPassDraw + Send + Sync>));
        let mut extra_shadows = [false; regia_render::MAX_EXTRA_DIRECTIONAL];
        extra_shadows[0] = casts;
        renderer.set_lights_views(&LightsViews {
            extra_directional: vec![DirectionalLightUniform::new([2.5, -1.0, 0.0], [1.0; 3], 30_000.0)],
            extra_shadows,
            ..LightsViews::default()
        });
        let mut frame = lab.as_frame_scene_with_quality(high_quality());
        frame.post = Some(&post);
        let view = ScatterView::look_at(eye, target, FOV, W as f32 / H as f32, 0.1, 400.0);
        let mut meshes: Vec<FrameMesh<'_>> = Vec::new();
        field.collect(&view, &mut meshes);
        assert!(!meshes.is_empty(), "scatter field must emit rocks");
        frame.meshes.extend(meshes);
        let px1 = renderer
            .render_offscreen(device(), &frame)
            .expect("frame 1")
            .pixels;
        let px2 = renderer
            .render_offscreen(device(), &frame)
            .expect("frame 2")
            .pixels;
        let r2 = renderer.shadow_cache_report().clone();
        (px1, px2, r2)
    };

    let (shadowed, shadowed2, r2) = render(true);
    let (unshadowed, _, _) = render(false);
    // Count ground pixels that darkened significantly under the scatter rocks' extra-light shadows.
    let mut darkened = 0u32;
    for y in (H / 3)..H {
        for x in 0..W {
            let l_sh = patch_luma(&shadowed, (x, y), 0);
            let l_un = patch_luma(&unshadowed, (x, y), 0);
            if l_un > 0.04 && l_sh < 0.45 * l_un {
                darkened += 1;
            }
        }
    }
    eprintln!(
        "scatter extra shadow: darkened={darkened} pixels, frame2 atlas_tiles_drawn={}",
        r2.atlas_tiles_drawn
    );
    assert!(
        darkened >= 40,
        "scatter field must cast visible shadows into the extra directional cascade: {darkened} px"
    );
    assert_eq!(shadowed, shadowed2);
    assert_eq!(
        r2.atlas_tiles_drawn, 0,
        "held scatter frame must reuse cached extra cascades: {r2:?}"
    );
}

#[derive(Default)]
struct ReceiverProbe {
    receiver: std::sync::Mutex<Option<wgpu::Texture>>,
}

impl regia_render::TranslucentLayer for ReceiverProbe {
    fn simulate(
        &self,
        _depth: &wgpu::TextureView,
        _camera: &regia_render::LayerCamera,
        _encoder: &mut wgpu::CommandEncoder,
    ) {
    }
    fn draw(&self, _pass: &mut wgpu::RenderPass<'_>, _format: wgpu::TextureFormat) {}
    fn participates_in_hdr(&self) -> bool {
        true
    }
    fn has_decals(&self) -> bool {
        true
    }
    fn bind_decal_targets(&self, receiver: Option<&wgpu::TextureView>, _scene: Option<&wgpu::TextureView>) {
        *self
            .receiver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = receiver.map(|v| v.texture().clone());
    }
}

fn read_receiver(texture: &wgpu::Texture) -> (Vec<u8>, u32) {
    let (d, q) = (&device().device, &device().queue);
    let (w, h) = (texture.width(), texture.height());
    let row = (w * 4).div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT) * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let readback = d.create_buffer(&wgpu::BufferDescriptor {
        label: Some("kib underside receiver readback"),
        size: u64::from(row * h),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = d.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
    encoder.copy_texture_to_buffer(
        texture.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &readback,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(row),
                rows_per_image: Some(h),
            },
        },
        wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        },
    );
    q.submit([encoder.finish()]);
    let slice = readback.slice(..);
    let (tx, rx) = std::sync::mpsc::channel();
    slice.map_async(wgpu::MapMode::Read, move |r| {
        let _ = tx.send(r);
    });
    d.poll(wgpu::PollType::wait_indefinitely()).expect("poll");
    rx.recv().expect("map cb").expect("map");
    let data = slice.get_mapped_range().expect("mapped");
    let mut out = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        let start = (y * row) as usize;
        out.extend_from_slice(&data[start..start + (w * 4) as usize]);
    }
    drop(data);
    readback.unmap();
    (out, w)
}

fn underside_ground(with_underside: bool) -> TerrainSharedDraw {
    let map = TerrainMap::from_heights(65, 65, vec![0.0; 65 * 65], 64.0, 80.0, -40.0).expect("plane");
    let layers = simple_layers();
    let mut draw =
        TerrainSharedDraw::new(device(), map, &layers, CdlodConfig::default(), 3).expect("terrain");
    draw.set_material(
        &regia_terrain::TerrainMaterial {
            layers: vec![Some(LayerTextures {
                albedo: Rgba8Image::solid(64, 64, [180, 120, 80, 255]),
                normal: Rgba8Image::neutral_normal(64),
                height: Rgba8Image::neutral_height(64),
                orm: Rgba8Image::solid(64, 64, [255, 255, 0, 255]),
                use_orm: false,
            })],
            macro_set: None,
            params: MaterialParams::default(),
        },
        &[],
    )
    .expect("material");
    draw.set_relief(TerrainRelief::off());
    let hole = HolesMask::from_shapes(vec![HoleShape::Rect {
        center: [0.0, 0.0],
        half_extents: [3.0, 3.0],
        rotation_radians: 0.0,
    }])
    .expect("hole");
    draw.set_holes(Some(&hole));
    if with_underside {
        let roof = HolesMask::from_shapes(vec![HoleShape::Rect {
            center: [0.0, 0.0],
            half_extents: [14.0, 14.0],
            rotation_radians: 0.0,
        }])
        .expect("roof");
        draw.set_underside(Some(&roof));
    }
    draw
}

/// KIF-2280 (decals): the terrain underside stamps the decal receiver pass with layer 0 and its
/// flipped (downward) world normal, while keeping the hole open and top-side receiver unchanged.
#[test]
fn kib_render_shadow_casters_underside_receives_decals() {
    let eye = [0.0, -6.0, -10.0];
    let target = [0.0, 0.0, 2.0];
    let post = PostSettings {
        exposure_ev: 8.0,
        ..PostSettings::golden_deterministic()
    };
    let probe = Arc::new(ReceiverProbe::default());
    let mut renderer = FrameRenderer::new();
    renderer.set_outdoor(OutdoorParams {
        planet: AtmosphereParameters::from_preset(AtmospherePreset::Airless),
        ..OutdoorParams::default()
    });
    renderer.set_shared_draw(Some(
        Box::new(underside_ground(true)) as Box<dyn SharedPassDraw + Send + Sync>
    ));
    renderer.set_translucent_layers(vec![probe.clone()]);

    let scene = LabScene {
        width: W,
        height: H,
        eye,
        target,
        fov_y: FOV,
        near: 0.1,
        far: 500.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 8.0,
        ambient_lux: 0.0,
        double_sided: false,
        post: Some(post.clone()),
        directional: DirectionalLightUniform::new([0.0, -1.0, 0.0], [1.0; 3], 0.0),
        local_lights: Vec::new(),
        materials: vec![LabMaterial::default()],
        meshes: Vec::new(),
    };
    let mut frame = scene.as_frame_scene_with_quality(high_quality());
    frame.post = Some(&post);
    renderer
        .render_offscreen(device(), &frame)
        .expect("underside frame");

    let tex = probe
        .receiver
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
        .expect("decal receiver bound");
    let (texels, rw) = read_receiver(&tex);
    let (rx, ry) = project(eye, target, 0.1, 500.0, [5.0, 0.0, 0.0]);
    let idx = ((ry * rw + rx) * 4) as usize;
    let layer = texels[idx];
    let ny = (f32::from(texels[idx + 2]) / 255.0) * 2.0 - 1.0;
    eprintln!(
        "underside decal receiver at ({rx},{ry}): rgba={:?} -> layer={layer}, ny={ny:.3}",
        &texels[idx..idx + 4]
    );
    assert_eq!(layer, 0, "underside must write terrain decal layer 0");
    assert!(
        ny < -0.8,
        "underside decal receiver must write downward normal (-Y), got ny={ny:.3}"
    );
    // Inside the hole: no roof receiver overwrite (keeps clear +Y).
    let (hx, hy) = project(eye, target, 0.1, 500.0, [0.0, 0.0, 0.0]);
    let hidx = ((hy * rw + hx) * 4) as usize;
    let h_ny = (f32::from(texels[hidx + 2]) / 255.0) * 2.0 - 1.0;
    assert!(
        h_ny > 0.8,
        "hole must stay open in the underside decal receiver: got ny={h_ny:.3}"
    );

    // Top-side camera with underside enabled must still write upward normal (+Y).
    let top_eye = [0.0, 8.0, 12.0];
    let top_target = [5.0, 0.0, 0.0];
    let top_probe = Arc::new(ReceiverProbe::default());
    let mut top_renderer = FrameRenderer::new();
    top_renderer.set_outdoor(OutdoorParams {
        planet: AtmosphereParameters::from_preset(AtmospherePreset::Airless),
        ..OutdoorParams::default()
    });
    top_renderer.set_shared_draw(Some(
        Box::new(underside_ground(true)) as Box<dyn SharedPassDraw + Send + Sync>
    ));
    top_renderer.set_translucent_layers(vec![top_probe.clone()]);
    let top_scene = LabScene {
        eye: top_eye,
        target: top_target,
        ..scene
    };
    let mut top_frame = top_scene.as_frame_scene_with_quality(high_quality());
    top_frame.post = Some(&post);
    top_renderer
        .render_offscreen(device(), &top_frame)
        .expect("top frame");
    let top_tex = top_probe
        .receiver
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
        .expect("top receiver bound");
    let (top_texels, tw) = read_receiver(&top_tex);
    let (tx, ty) = project(top_eye, top_target, 0.1, 500.0, [5.0, 0.0, 0.0]);
    let tidx = ((ty * tw + tx) * 4) as usize;
    let top_ny = (f32::from(top_texels[tidx + 2]) / 255.0) * 2.0 - 1.0;
    assert!(
        top_ny > 0.8,
        "top-side decal receiver must remain upward (+Y) when underside is active: got ny={top_ny:.3}"
    );
}

/// KIF-2281 (local shadows): the terrain underside shadows a local light positioned below the
/// roof so light cannot leak through solid ceiling rock while still shining through the hole, and
/// top-side rendering stays unchanged.
#[test]
fn kib_render_shadow_casters_underside_shadows_local_lights() {
    let eye = [3.5, 2.5, 10.0];
    let target = [3.5, 2.5, -1.5];
    let post = PostSettings {
        exposure_ev: 8.0,
        ..PostSettings::golden_deterministic()
    };
    let d = 3.0f32;
    let below_lamp = LabLocalLight::Point(LabPointLight {
        position: [0.0, -d, 1.0],
        color: [1.0, 1.0, 1.0],
        intensity: 4.0 * std::f32::consts::PI * 30_000.0 * d * d,
        radius: 40.0,
        cast_shadows: true,
        source_radius: None,
    });
    // Vertical receiver wall ABOVE the terrain at z = -1.5, x in [-2, 10], y in [0.5, 5.0],
    // normal +Z facing both the camera and the below-ground lamp at (0, -3, 1).
    let wall = LabMesh {
        vertices: vec![
            LabVertex::from_pos_normal_uv([-2.0, 0.5, -1.5], [0.0, 0.0, 1.0], [0.0, 1.0]),
            LabVertex::from_pos_normal_uv([10.0, 0.5, -1.5], [0.0, 0.0, 1.0], [1.0, 1.0]),
            LabVertex::from_pos_normal_uv([10.0, 5.0, -1.5], [0.0, 0.0, 1.0], [1.0, 0.0]),
            LabVertex::from_pos_normal_uv([-2.0, 5.0, -1.5], [0.0, 0.0, 1.0], [0.0, 0.0]),
        ],
        indices: vec![0, 1, 2, 0, 2, 3],
        ..LabMesh::unskinned()
    };
    let scene = LabScene {
        width: W,
        height: H,
        eye,
        target,
        fov_y: FOV,
        near: 0.1,
        far: 500.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 8.0,
        ambient_lux: 0.0,
        double_sided: false,
        post: Some(post.clone()),
        directional: DirectionalLightUniform::new([0.0, -1.0, 0.0], [1.0; 3], 0.0),
        local_lights: vec![below_lamp],
        materials: vec![LabMaterial {
            base_color: [0.8, 0.8, 0.8, 1.0],
            roughness: 1.0,
            metallic: 0.0,
            ..LabMaterial::default()
        }],
        meshes: vec![wall],
    };

    let render = |with_underside: bool| {
        let mut renderer = FrameRenderer::new();
        renderer.set_outdoor(OutdoorParams {
            planet: AtmosphereParameters::from_preset(AtmospherePreset::Airless),
            ..OutdoorParams::default()
        });
        renderer.set_shared_draw(Some(
            Box::new(underside_ground(with_underside)) as Box<dyn SharedPassDraw + Send + Sync>
        ));
        let mut frame = scene.as_frame_scene_with_quality(high_quality());
        frame.post = Some(&post);
        renderer.render_offscreen(device(), &frame).expect("frame").pixels
    };

    let shadowed = render(true);
    let no_underside = render(false);
    // Ray (0, -3, 1) -> (0, 2, -1.5) crosses y = 0 at (0, -0.5) inside the [-3, 3] hole.
    let over_hole = project(eye, target, 0.1, 500.0, [0.0, 2.0, -1.5]);
    // Ray (0, -3, 1) -> (8, 2, -1.5) crosses y = 0 at (4.8, -0.5) inside the solid [-14, 14] roof.
    let over_roof = project(eye, target, 0.1, 500.0, [8.0, 2.0, -1.5]);
    let hole_luma = patch_luma(&shadowed, over_hole, 2);
    let roof_luma = patch_luma(&shadowed, over_roof, 2);
    let roof_unblocked = patch_luma(&no_underside, over_roof, 2);
    eprintln!(
        "underside local shadow: over_hole {hole_luma:.4}, over_roof {roof_luma:.4} (no underside {roof_unblocked:.4})"
    );
    assert!(
        hole_luma > 0.05,
        "below-ground lamp must shine through the hole: {hole_luma:.4}"
    );
    assert!(
        roof_unblocked > 0.02,
        "without underside shadow caster the lamp reaches above the roof: {roof_unblocked:.4}"
    );
    assert!(
        roof_luma < 0.2 * roof_unblocked,
        "underside roof must shadow the below-ground local light: {roof_luma:.4} vs unblocked {roof_unblocked:.4}"
    );

    // Top-side rendering invariance: a camera above ground lit by the sun produces identical
    // pixels whether `set_underside` is on or off.
    let top_scene = LabScene {
        width: W,
        height: H,
        eye: [0.0, 10.0, 14.0],
        target: [0.0, 0.0, 0.0],
        fov_y: FOV,
        near: 0.1,
        far: 500.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: false,
        exposure_ev: 12.0,
        ambient_lux: 0.0,
        double_sided: false,
        post: Some(PostSettings {
            exposure_ev: 12.0,
            ..PostSettings::golden_deterministic()
        }),
        directional: DirectionalLightUniform::new([-0.3, -1.0, -0.2], [1.0; 3], 30_000.0),
        local_lights: Vec::new(),
        materials: vec![LabMaterial::default()],
        meshes: Vec::new(),
    };
    let render_top = |with_underside: bool| {
        let mut renderer = FrameRenderer::new();
        renderer.set_shared_draw(Some(
            Box::new(underside_ground(with_underside)) as Box<dyn SharedPassDraw + Send + Sync>
        ));
        let mut frame = top_scene.as_frame_scene_with_quality(high_quality());
        frame.post = top_scene.post.as_ref();
        renderer.render_offscreen(device(), &frame).expect("top").pixels
    };
    assert_eq!(
        render_top(false),
        render_top(true),
        "top-side rendering must be unchanged when underside is enabled"
    );
}

/// KIF-2280 (underside scatter): scatter placed onto the terrain underside appears only inside
/// the underside mask (outside holes), hangs downward below the roof (`up.y < 0`, `normal.y < 0`,
/// `centre.y < roof_y`), is visible to a below-ground camera, leaves top-side placement bit-for-bit
/// identical, and clears cleanly when `set_underside(None)` is called.
#[test]
fn kib_render_shadow_casters_underside_scatter_hangs_below_roof() {
    let map = TerrainMap::from_heights(65, 65, vec![0.0; 65 * 65], 64.0, 80.0, -40.0).expect("plane");
    let layers = simple_layers();
    let hole = HolesMask::from_shapes(vec![HoleShape::Rect {
        center: [0.0, 0.0],
        half_extents: [3.0, 3.0],
        rotation_radians: 0.0,
    }])
    .expect("hole");
    let roof = HolesMask::from_shapes(vec![HoleShape::Rect {
        center: [0.0, 0.0],
        half_extents: [14.0, 14.0],
        rotation_radians: 0.0,
    }])
    .expect("roof");
    let set = ScatterSet::from_ron(
        r#"ScatterSet(
            version: 2,
            seed: 42,
            classes: [
                ScatterClass(
                    name: "stalactites",
                    meshes: [
                        ScatterMeshRef(mesh: "stalactite", weight: 1.0, min_scale: 1.2, max_scale: 1.8, scale_bias: 1.0),
                    ],
                    cell_size: 4.0,
                    density: 2.0,
                    slope_max: 0.9,
                    avoid_holes: true,
                    contact_ao: 0.0,
                    cast_shadows: true,
                    fade_start: 80.0,
                    fade_end: 120.0,
                ),
            ],
        )"#,
        Some(&layers),
    )
    .expect("set");

    // Pure placement check: underside instances strictly inside roof, outside hole, inverted normal/up.
    let inputs = regia_terrain::PlacementInputs {
        map: &map,
        holes: Some(&hole),
        layers: Some(&layers),
        density_maps: None,
    };
    let top_before = regia_terrain::place_set(&set, inputs).expect("top before");
    let under = regia_terrain::place_underside_set(&set, inputs, &roof).expect("underside");
    let top_after = regia_terrain::place_set(&set, inputs).expect("top after");
    assert_eq!(top_before, top_after, "top-side placement must stay identical");
    assert!(
        !under.is_empty(),
        "underside placement must produce hanging instances"
    );
    for inst in &under {
        assert!(
            roof.contains(inst.position[0], inst.position[2]),
            "underside instance outside roof mask: {:?}",
            inst.position
        );
        assert!(
            !hole.contains(inst.position[0], inst.position[2]),
            "underside instance inside hole: {:?}",
            inst.position
        );
        assert!(
            inst.normal[1] < -0.5,
            "underside normal must point down: {:?}",
            inst.normal
        );
        assert!(
            inst.up[1] < -0.5,
            "underside up axis must point down: {:?}",
            inst.up
        );
    }

    // Legacy v1 underside placement check (drives `scatter.wgsl`).
    let v1_rule = regia_terrain::ScatterRule {
        cell_size: 4.0,
        instances_per_cell: 2.0,
        avoid_holes: true,
        ..regia_terrain::ScatterRule::default()
    };
    let v1_under = regia_terrain::place_underside(&map, Some(&hole), Some(&layers), &v1_rule, &roof);
    assert!(
        !v1_under.is_empty(),
        "legacy underside scatter must place instances"
    );
    for inst in &v1_under {
        assert!(roof.contains(inst.position[0], inst.position[2]));
        assert!(!hole.contains(inst.position[0], inst.position[2]));
        assert!(inst.normal[1] < -0.5, "legacy underside normal must point down");
    }

    // Streamed ScatterField underside check + below-ground render check.
    let mut library = ScatterLibrary::new();
    library.insert(
        "stalactite".into(),
        procedural_rock(7, RockStyle::angular([0.75, 0.72, 0.68])),
    );
    let source = ScatterSource {
        map: Arc::new(map),
        holes: Some(hole),
        layers: Some(layers),
        density_maps: regia_terrain::DensityMaps::new(),
    };
    let mut field =
        ScatterField::new_underside(&set, source, roof.clone(), &library, 0xCA7E).expect("underside field");
    field.set_background_streaming(false);
    let eye = [0.0, -6.0, -10.0];
    let target = [0.0, -1.0, 2.0];
    field.update(eye);
    let spheres = field.instance_spheres();
    assert!(
        !spheres.is_empty(),
        "underside ScatterField must populate instances"
    );
    for (centre, _) in &spheres {
        assert!(
            centre[1] < 0.0,
            "underside scatter instance centre must hang below y=0 roof: {centre:?}"
        );
    }

    // Below-ground render: lamp below the roof lights both the underside roof and hanging scatter,
    // and the hanging scatter measurably changes the below-ground frame.
    let d = 2.0f32;
    let lamp = LabLocalLight::Point(LabPointLight {
        position: [0.0, -d, 0.0],
        color: [1.0, 1.0, 1.0],
        intensity: 4.0 * std::f32::consts::PI * 8000.0 * d * d,
        radius: 30.0,
        cast_shadows: true,
        source_radius: None,
    });
    let post = PostSettings {
        exposure_ev: 8.0,
        ..PostSettings::golden_deterministic()
    };
    let scene = LabScene {
        width: W,
        height: H,
        eye,
        target,
        fov_y: FOV,
        near: 0.1,
        far: 500.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 8.0,
        ambient_lux: 0.0,
        double_sided: false,
        post: Some(post.clone()),
        directional: DirectionalLightUniform::new([0.0, -1.0, 0.0], [1.0; 3], 0.0),
        local_lights: vec![lamp],
        materials: vec![LabMaterial::default()],
        meshes: Vec::new(),
    };
    let render_below = |with_scatter: bool| {
        let mut renderer = FrameRenderer::new();
        renderer.set_outdoor(OutdoorParams {
            planet: AtmosphereParameters::from_preset(AtmospherePreset::Airless),
            ..OutdoorParams::default()
        });
        renderer.set_shared_draw(Some(
            Box::new(underside_ground(true)) as Box<dyn SharedPassDraw + Send + Sync>
        ));
        let mut frame = scene.as_frame_scene_with_quality(high_quality());
        frame.post = Some(&post);
        if with_scatter {
            let view = ScatterView::look_at(eye, target, FOV, W as f32 / H as f32, 0.1, 500.0);
            let mut meshes: Vec<FrameMesh<'_>> = Vec::new();
            field.collect(&view, &mut meshes);
            assert!(!meshes.is_empty(), "underside field must emit hanging meshes");
            frame.meshes.extend(meshes);
        }
        renderer
            .render_offscreen(device(), &frame)
            .expect("below frame")
            .pixels
    };
    let with_scatter = render_below(true);
    let without_scatter = render_below(false);
    let diff_px = with_scatter
        .as_chunks::<4>()
        .0
        .iter()
        .zip(without_scatter.as_chunks::<4>().0.iter())
        .filter(|(a, b)| {
            (i32::from(a[0]) - i32::from(b[0])).abs()
                + (i32::from(a[1]) - i32::from(b[1])).abs()
                + (i32::from(a[2]) - i32::from(b[2])).abs()
                > 15
        })
        .count();
    eprintln!("underside scatter visual diff pixels: {diff_px}");
    assert!(
        diff_px >= 20,
        "underside scatter must render hanging geometry below the roof: only {diff_px} pixels differed"
    );

    // Rollback/clear: clearing underside mask empties the underside field.
    field.set_underside(None);
    field.update(eye);
    assert!(
        field.instance_spheres().is_empty(),
        "clearing underside mask must clear underside scatter instances"
    );
}
