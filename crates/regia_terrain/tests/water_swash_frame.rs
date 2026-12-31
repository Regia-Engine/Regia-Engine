// SPDX-License-Identifier: MPL-2.0
//! End-to-end integration tests for the shallow-water swash solver, surf pass, wetness mask,
//! and crater-flood coupling (ADR-16505).

use std::sync::Arc;

use glam::{Mat4, Vec3};
use regia_render::{
    DirectionalLightUniform, FogSettings, FrameMesh, FrameQuality, FrameRenderer, FrameScene, LabMaterial,
    LabVertex, PostSettings, RenderDevice, ShadowCast,
};
use regia_terrain::water_body::{AnalyticBed, RIM_EDGE_NEG_Z, SwashConfig, SwashSim, SwashWetnessMask};
use regia_terrain::{
    Crater, Swell, TerrainMap, WaterBody, WaterClock, WaterLook, WaterRenderer, WaterTier, apply_crater,
};

fn slope_bed(_x: f32, z: f32) -> f32 {
    0.09 * z
}

fn beach_mesh() -> (Vec<LabVertex>, Vec<u32>) {
    let (nx, nz) = (32u32, 32u32);
    let mut vertices = Vec::with_capacity(((nx + 1) * (nz + 1)) as usize);
    for j in 0..=nz {
        for i in 0..=nx {
            let x = -24.0 + 48.0 * i as f32 / nx as f32;
            let z = -24.0 + 48.0 * j as f32 / nz as f32;
            let n = Vec3::new(0.0, 1.0, -0.09).normalize();
            vertices.push(LabVertex::from_pos_normal_uv(
                [x, slope_bed(x, z), z],
                n.to_array(),
                [x, z],
            ));
        }
    }
    let mut indices = Vec::with_capacity((nx * nz * 6) as usize);
    let row = nx + 1;
    for j in 0..nz {
        for i in 0..nx {
            let a = j * row + i;
            indices.extend_from_slice(&[a, a + row, a + 1, a + 1, a + row, a + row + 1]);
        }
    }
    (vertices, indices)
}

#[test]
fn swash_offscreen_frame_renders_runup_and_exports_wetness_mask() {
    let device = RenderDevice::shared_headless().expect("headless GPU device");
    let (vertices, indices) = beach_mesh();
    let sand = LabMaterial {
        base_color: [0.76, 0.70, 0.58, 1.0],
        roughness: 0.88,
        ..LabMaterial::EMPTY
    };
    let model = Mat4::IDENTITY.to_cols_array_2d();
    let post = PostSettings {
        enabled: true,
        bloom: false,
        auto_exposure: false,
        exposure_ev: 14.0,
        fxaa: false,
        taa: false,
        ..PostSettings::default()
    };
    let sun = [0.4, -0.55, -0.72];
    let frame = FrameScene {
        width: 160,
        height: 90,
        eye: [-14.0, 6.0, -14.0],
        target: [0.0, 0.0, 1.0],
        fov_y: 0.8,
        near: 0.2,
        far: 200.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: true,
        exposure_ev: 14.0,
        ambient_lux: 20_000.0,
        double_sided: false,
        post: Some(&post),
        fog: FogSettings::default(),
        directional: DirectionalLightUniform::new(sun, [1.0, 0.95, 0.85], 80_000.0),
        local_lights: &[],
        quality: FrameQuality::LAB,
        meshes: vec![FrameMesh {
            is_static: false,
            mesh_key: 1,
            material_key: 1,
            object_key: 1,
            vertices: &vertices,
            indices: &indices,
            material: &sand,
            model,
            joints: &[],
            receiver_layer: 0,
            shadow: ShadowCast::Off,
            uv1: &[],
            lod_dither: 0.0,
        }],
    };

    let mut body = WaterBody::plane([0.0, 0.0, -30.0], [80.0, 40.0], WaterLook::ocean());
    body.swell = Some(Swell::open_sea([0.0, 1.0], 0.2, 6.0, 6));
    let sky = ([4200.0, 5200.0, 6900.0], [900.0, 850.0, 700.0]);

    // Baseline frame with swash disabled.
    let mut renderer_off = FrameRenderer::new();
    renderer_off.set_studio_sky(&device, Some(sky));
    let water_off = WaterRenderer::new(&device);
    water_off.set_tier(WaterTier::High);
    water_off.set_bodies(&[&body]);
    water_off.set_clock(WaterClock {
        tick: 120,
        ..WaterClock::default()
    });
    renderer_off.set_translucent_layers(vec![water_off.layer()]);
    let px_off = renderer_off
        .render_offscreen(&device, &frame)
        .expect("off frame")
        .pixels;
    assert!(water_off.swash_wetness_mask().texture_view.is_none());

    // Frame with swash enabled and warmed up so waves run up the slope.
    let mut renderer_on = FrameRenderer::new();
    renderer_on.set_studio_sky(&device, Some(sky));
    let water_on = WaterRenderer::new(&device);
    water_on.set_tier(WaterTier::High);
    water_on.set_bodies(&[&body]);
    water_on.set_clock(WaterClock {
        tick: 120,
        ..WaterClock::default()
    });
    let cfg = SwashConfig {
        origin: [0.0, 0.0],
        strip_size: [24.0, 24.0],
        cell_size: 0.5,
        sea_level: 0.0,
        rim_width: 4.0,
        rim_edges: RIM_EDGE_NEG_Z,
        wave_amplitude: 0.35,
        wave_period: 5.0,
        wave_dir: [0.0, 1.0],
        ..SwashConfig::default()
    };
    let bed = AnalyticBed::new(slope_bed);
    water_on.enable_swash(cfg, &bed).expect("enable swash");
    for _ in 0..90 {
        water_on.step_swash_once(1.0 / 30.0);
    }
    let mask: SwashWetnessMask = water_on.swash_wetness_mask();
    assert_eq!(mask.format, wgpu::TextureFormat::Rg32Float);
    assert_eq!(mask.grid_size, [48, 48]);
    assert!(
        mask.texture_view.is_some(),
        "active swash exports Rg32Float wetness texture view"
    );

    renderer_on.set_translucent_layers(vec![water_on.layer()]);
    let px_on = renderer_on
        .render_offscreen(&device, &frame)
        .expect("on frame")
        .pixels;
    assert_eq!(px_off.len(), px_on.len());

    let changed_pixels = px_off
        .as_chunks::<4>()
        .0
        .iter()
        .zip(px_on.as_chunks::<4>().0.iter())
        .filter(|(a, b)| a[0].abs_diff(b[0]) > 4 || a[1].abs_diff(b[1]) > 4 || a[2].abs_diff(b[2]) > 4)
        .count();
    assert!(
        changed_pixels > 50,
        "expected swash sheet and foam to visibly alter beach slope pixels, got {changed_pixels}"
    );
}

/// The owned half of the strip shows no swash; the other half does not change.
#[test]
fn swash_is_not_drawn_where_another_surface_owns_the_shore() {
    let device = RenderDevice::shared_headless().expect("headless GPU device");
    let (vertices, indices) = beach_mesh();
    let sand = LabMaterial {
        base_color: [0.76, 0.70, 0.58, 1.0],
        roughness: 0.88,
        ..LabMaterial::EMPTY
    };
    let model = Mat4::IDENTITY.to_cols_array_2d();
    let post = PostSettings {
        enabled: true,
        bloom: false,
        auto_exposure: false,
        exposure_ev: 14.0,
        fxaa: false,
        taa: false,
        ..PostSettings::default()
    };
    let sun = [0.4, -0.55, -0.72];
    let frame = FrameScene {
        width: 160,
        height: 90,
        eye: [0.0, 8.0, -16.0],
        target: [0.0, 0.0, 1.0],
        fov_y: 0.8,
        near: 0.2,
        far: 200.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: true,
        exposure_ev: 14.0,
        ambient_lux: 20_000.0,
        double_sided: false,
        post: Some(&post),
        fog: FogSettings::default(),
        directional: DirectionalLightUniform::new(sun, [1.0, 0.95, 0.85], 80_000.0),
        local_lights: &[],
        quality: FrameQuality::LAB,
        meshes: vec![FrameMesh {
            is_static: false,
            mesh_key: 1,
            material_key: 1,
            object_key: 1,
            vertices: &vertices,
            indices: &indices,
            material: &sand,
            model,
            joints: &[],
            receiver_layer: 0,
            shadow: ShadowCast::Off,
            uv1: &[],
            lod_dither: 0.0,
        }],
    };

    let mut body = WaterBody::plane([0.0, 0.0, -30.0], [80.0, 40.0], WaterLook::ocean());
    body.swell = Some(Swell::open_sea([0.0, 1.0], 0.2, 6.0, 6));
    let sky = ([4200.0, 5200.0, 6900.0], [900.0, 850.0, 700.0]);

    let render = |owned: Option<[f32; 4]>| {
        let mut renderer = FrameRenderer::new();
        renderer.set_studio_sky(&device, Some(sky));
        let water = WaterRenderer::new(&device);
        water.set_tier(WaterTier::High);
        water.set_bodies(&[&body]);
        water.set_clock(WaterClock {
            tick: 120,
            ..WaterClock::default()
        });
        let config = SwashConfig {
            origin: [0.0, 0.0],
            strip_size: [24.0, 24.0],
            cell_size: 0.5,
            rim_width: 4.0,
            rim_edges: RIM_EDGE_NEG_Z,
            wave_amplitude: 0.35,
            wave_period: 5.0,
            wave_dir: [0.0, 1.0],
            ..SwashConfig::default()
        };
        let bed = AnalyticBed::new(slope_bed);
        water.enable_swash(config, &bed).expect("enable swash");
        for _ in 0..90 {
            water.step_swash_once(1.0 / 30.0);
        }
        water.set_swash_owned(owned);
        renderer.set_translucent_layers(vec![water.layer()]);
        renderer.render_offscreen(&device, &frame).expect("frame").pixels
    };
    let whole = render(None);
    let half = render(Some([-100.0, -100.0, 0.0, 100.0]));
    // The camera looks along +Z, so -X lies right of the middle column.
    let mut changed = [0u32; 2];
    for (i, (a, b)) in whole
        .as_chunks::<4>()
        .0
        .iter()
        .zip(half.as_chunks::<4>().0)
        .enumerate()
    {
        let column = i as i32 % 160 - 80;
        if column.abs() > 4 && (0..3).any(|c| a[c].abs_diff(b[c]) > 4) {
            changed[usize::from(column > 0)] += 1;
        }
    }
    assert!(changed[1] > 50, "the owned half still shows swash: {changed:?}");
    assert_eq!(changed[0], 0, "the other half changed");
}

#[test]
fn crater_dig_on_terrain_map_floods_and_updates_wetness_mask() {
    let n = 49u32;
    let span = 24.0f32;
    let mut heights = Vec::with_capacity((n * n) as usize);
    for row in 0..n {
        let z = (row as f32 / (n - 1) as f32 - 0.5) * span;
        let h = if z < -0.5 {
            -0.5
        } else if z < 0.5 {
            -0.5 + (z + 0.5) * 0.7
        } else {
            0.2
        };
        for _ in 0..n {
            heights.push(h);
        }
    }
    let mut map = TerrainMap::from_heights(n, n, heights, span, 1.0, 0.0).expect("map");
    let cfg = SwashConfig {
        origin: [0.0, 0.0],
        strip_size: [20.0, 20.0],
        cell_size: 0.5,
        sea_level: 0.0,
        rim_width: 0.0,
        rim_edges: 0,
        ..SwashConfig::default()
    };
    let mut sim = SwashSim::new(cfg, &map).expect("sim");
    let vol0 = sim.total_volume();

    apply_crater(
        &mut map,
        &Crater {
            center: [0.0, 1.0],
            radius: 3.0,
            depth: 0.9,
            rim_height: 0.0,
        },
    )
    .expect("crater");
    sim.sync_bed(&map);
    for _ in 0..240 {
        sim.step(1.0 / 30.0);
    }

    let mask = sim.wetness_mask();
    let sample = mask.sample_cpu(0.0, 1.5).expect("crater center inside mask");
    assert!(
        sample.wetness > 0.95 && sample.last_wet_time_s > 0.0,
        "flooded crater must mark wetness mask wet: {sample:?}"
    );
    let rel_err = (sim.total_volume() - vol0).abs() / vol0;
    assert!(rel_err < 1.0e-4, "volume drift {rel_err}");
    let _ = Arc::new(mask);
}

/// ADR-16528: A horizontal GPU scanline crossing the swash strip's `-X` side edge over both
/// shallow water and shoreline shows zero spillover outside the strip, visible swash inside the
/// strip interior, and no luminance step above threshold across the side-edge boundary.
#[test]
fn swash_side_edge_scanline_has_no_step_discontinuity() {
    use regia_terrain::water_body::{ShoreBakeDesc, ShoreField};

    let device = RenderDevice::shared_headless().expect("headless GPU device");
    // Wide beach slope spanning x in [-48, +48], z in [-32, +32]; shoreline at z = 0.
    let (nx, nz) = (48u32, 32u32);
    let mut vertices = Vec::with_capacity(((nx + 1) * (nz + 1)) as usize);
    for j in 0..=nz {
        for i in 0..=nx {
            let x = -48.0 + 96.0 * i as f32 / nx as f32;
            let z = -32.0 + 64.0 * j as f32 / nz as f32;
            let n = Vec3::new(0.0, 1.0, -0.09).normalize();
            vertices.push(LabVertex::from_pos_normal_uv(
                [x, slope_bed(x, z), z],
                n.to_array(),
                [x * 0.1, z * 0.1],
            ));
        }
    }
    let mut indices = Vec::with_capacity((nx * nz * 6) as usize);
    let row = nx + 1;
    for j in 0..nz {
        for i in 0..nx {
            let a = j * row + i;
            indices.extend_from_slice(&[a, a + row, a + 1, a + 1, a + row, a + row + 1]);
        }
    }
    let sand = LabMaterial {
        base_color: [0.76, 0.70, 0.58, 1.0],
        roughness: 0.88,
        ..LabMaterial::EMPTY
    };
    let model = Mat4::IDENTITY.to_cols_array_2d();
    let post = PostSettings {
        enabled: true,
        bloom: false,
        auto_exposure: false,
        exposure_ev: 14.0,
        fxaa: false,
        taa: false,
        ..PostSettings::default()
    };
    let sun = [0.4, -0.55, -0.72];
    let (width, height) = (256u32, 128u32);
    // Camera faces straight across the -X strip edge at world x = 0 (viewport center col 128).
    let frame = FrameScene {
        width,
        height,
        eye: [0.0, 11.0, -24.0],
        target: [0.0, 0.0, 0.0],
        fov_y: 0.78,
        near: 0.2,
        far: 200.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: true,
        exposure_ev: 14.0,
        ambient_lux: 20_000.0,
        double_sided: false,
        post: Some(&post),
        fog: FogSettings::default(),
        directional: DirectionalLightUniform::new(sun, [1.0, 0.95, 0.85], 80_000.0),
        local_lights: &[],
        quality: FrameQuality::LAB,
        meshes: vec![FrameMesh {
            is_static: false,
            mesh_key: 1,
            material_key: 1,
            object_key: 1,
            vertices: &vertices,
            indices: &indices,
            material: &sand,
            model,
            joints: &[],
            receiver_layer: 0,
            shadow: ShadowCast::Off,
            uv1: &[],
            lod_dither: 0.0,
        }],
    };

    let mut body = WaterBody::plane([0.0, 0.0, -30.0], [100.0, 50.0], WaterLook::ocean());
    body.swell = Some(Swell::open_sea([0.0, 1.0], 0.18, 6.0, 6));
    let field = Arc::new(
        ShoreField::bake(
            &ShoreBakeDesc {
                level: 0.0,
                min: [-64.0, -48.0],
                max: [64.0, 48.0],
                cell: 1.0,
                period: 6.0,
            },
            slope_bed,
        )
        .expect("shore field"),
    );
    let sky = ([4200.0, 5200.0, 6900.0], [900.0, 850.0, 700.0]);

    let render = |swash_on: bool| -> Vec<u8> {
        let mut renderer = FrameRenderer::new();
        renderer.set_studio_sky(&device, Some(sky));
        let water = WaterRenderer::new(&device);
        water.set_tier(WaterTier::High);
        water.set_bodies(&[&body]);
        water.set_shores(&[Some(Arc::clone(&field))]);
        water.set_clock(WaterClock {
            tick: 180,
            ..WaterClock::default()
        });
        if swash_on {
            // Camera at (0, 11, -24) looking toward +Z has right = -X (RH Y-up).
            // Strip covers x in [-28.0, 0.0], z in [-14.0, +14.0]: its +X side edge sits at
            // world x = 0.0 (viewport center col 128), with outside on the left (x > 0) and
            // active swash on the right (x < 0).
            let cfg = SwashConfig {
                origin: [-14.0, 0.0],
                strip_size: [28.0, 28.0],
                cell_size: 0.5,
                edge_margin: [8.0, 6.0],
                sea_level: 0.0,
                rim_width: 4.0,
                rim_edges: RIM_EDGE_NEG_Z,
                wave_amplitude: 0.36,
                wave_period: 5.0,
                wave_dir: [0.0, 1.0],
                ..SwashConfig::default()
            };
            let bed = AnalyticBed::new(slope_bed);
            water.enable_swash(cfg, &bed).expect("enable swash");
            for _ in 0..120 {
                water.step_swash_once(1.0 / 30.0);
            }
            water.set_swash_paused(true);
        }
        renderer.set_translucent_layers(vec![water.layer()]);
        renderer.render_offscreen(&device, &frame).expect("render").pixels
    };

    let px_off = render(false);
    let px_on = render(true);
    let luma = |buf: &[u8], x: u32, y: u32| -> f32 {
        let i = ((y * width + x) * 4) as usize;
        (0.2126 * f32::from(buf[i]) + 0.7152 * f32::from(buf[i + 1]) + 0.0722 * f32::from(buf[i + 2])) / 255.0
    };

    // 1. Left side strictly outside the strip (x_px in 10..112) must remain identical to off.
    let mut outside_max_diff = 0u8;
    for y in 48..112 {
        for x in 10..112 {
            let i = ((y * width + x) * 4) as usize;
            for c in 0..3 {
                outside_max_diff = outside_max_diff.max(px_on[i + c].abs_diff(px_off[i + c]));
            }
        }
    }
    assert_eq!(
        outside_max_diff, 0,
        "swash leaked outside strip side edge: max_diff={outside_max_diff}"
    );

    // 2. Right side inside the strip interior must exhibit active swash/foam difference.
    let mut interior_changed = 0usize;
    for y in 48..112 {
        for x in 164..242 {
            let i = ((y * width + x) * 4) as usize;
            if px_on[i].abs_diff(px_off[i]) > 5
                || px_on[i + 1].abs_diff(px_off[i + 1]) > 5
                || px_on[i + 2].abs_diff(px_off[i + 2]) > 5
            {
                interior_changed += 1;
            }
        }
    }
    assert!(
        interior_changed > 80,
        "expected visible swash inside strip interior, got {interior_changed} changed pixels"
    );

    // 3. Scanlines crossing the +X side edge (x_px in 118..146 around center 128) must have no
    // step discontinuity in the swash delta (`on - off`) or added luminance step above baseline.
    let max_delta_step_threshold = 6.0 / 255.0;
    let max_added_edge_luma_step = 4.0 / 255.0;
    let mut worst_delta_step = 0.0f32;
    let mut worst_edge_luma_on = 0.0f32;
    let mut worst_edge_luma_off = 0.0f32;
    let mut worst_coord = (0u32, 0u32);
    for y in 52..108 {
        for x in 118..146 {
            let d0 = luma(&px_on, x, y) - luma(&px_off, x, y);
            let d1 = luma(&px_on, x + 1, y) - luma(&px_off, x + 1, y);
            let step = (d1 - d0).abs();
            if step > worst_delta_step {
                worst_delta_step = step;
                worst_coord = (x, y);
            }
            if (122..134).contains(&x) {
                worst_edge_luma_on =
                    worst_edge_luma_on.max((luma(&px_on, x + 1, y) - luma(&px_on, x, y)).abs());
                worst_edge_luma_off =
                    worst_edge_luma_off.max((luma(&px_off, x + 1, y) - luma(&px_off, x, y)).abs());
            }
        }
    }
    eprintln!(
        "side-edge scanline: outside_max_diff={outside_max_diff}, interior_changed={interior_changed}, worst_delta_step={worst_delta_step:.4} (limit {max_delta_step_threshold:.4}) at {worst_coord:?}, edge_luma_on={worst_edge_luma_on:.4}, edge_luma_off={worst_edge_luma_off:.4}"
    );
    assert!(
        worst_delta_step < max_delta_step_threshold,
        "side-edge swash delta step {worst_delta_step:.4} exceeded {max_delta_step_threshold:.4} at {worst_coord:?}"
    );
    assert!(
        worst_edge_luma_on <= worst_edge_luma_off + max_added_edge_luma_step,
        "side-edge raw luminance step {worst_edge_luma_on:.4} exceeded baseline {worst_edge_luma_off:.4} + {max_added_edge_luma_step:.4}"
    );
}
