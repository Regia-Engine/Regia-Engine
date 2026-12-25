// SPDX-License-Identifier: MPL-2.0
//! 1440p benchmark and side-by-side comparison plate renderer for the far-field canopy
//! density clipmap (ADR-16450, Addendum B of ADR-16382).
//!
//! Usage:
//! ```text
//! CANOPY_PLATES_DIR=./plates \
//!   cargo run --release -p regia_terrain --example canopy_medium_bench
//! ```

use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;

use regia_render::{
    CANOPY_REBUILD_FRAMES, CanopyMediumSettings, CanopyProxyInstance, CanopySplatVoxel,
    DirectionalLightUniform, FrameQuality, FrameRenderer, FrameTarget, LabScene, PostSettings, RenderDevice,
    RenderProfile, RenderProfilePreset, SharedPassDraw,
};
use regia_terrain::scatter::forest::{ForestSpec, synthetic_forest};
use regia_terrain::{CdlodConfig, LayerDesc, TerrainLayers, TerrainSharedDraw};

fn layers() -> TerrainLayers {
    TerrainLayers {
        layers: vec![
            LayerDesc {
                name: "forest floor".into(),
                albedo: [0.16, 0.14, 0.09],
                roughness: 0.9,
                slope_min: 0.0,
                slope_max: 0.45,
                altitude_min: -1000.0,
                altitude_max: 5000.0,
                blend_sharpness: 0.15,
                triplanar: false,
                ..LayerDesc::ground()
            },
            LayerDesc {
                name: "hillside grass".into(),
                albedo: [0.14, 0.21, 0.08],
                roughness: 0.85,
                slope_min: 0.35,
                slope_max: 1.6,
                altitude_min: -1000.0,
                altitude_max: 5000.0,
                blend_sharpness: 0.15,
                triplanar: false,
                ..LayerDesc::ground()
            },
        ],
        ..TerrainLayers::default()
    }
}

/// Builds deterministic canopy proxies across the 2 km forest terrain, leaving a winding central
/// clearing corridor so forest-floor vs clearing contrast is visible from 400 m out to 2 km.
fn build_forest_canopy_proxies(map: &regia_terrain::TerrainMap) -> Vec<CanopyProxyInstance> {
    let half = (map.world_width() * 0.48).min(1150.0);
    let tile = 128.0f32;
    let fine_cell = 4.0f32;
    let coarse_cell = 16.0f32;
    let mut proxies = Vec::new();
    let tiles_n = ((2.0 * half) / tile).floor() as i32;
    let t_start = -tiles_n / 2;

    for tz in t_start..(t_start + tiles_n) {
        for tx in t_start..(t_start + tiles_n) {
            let x0 = tx as f32 * tile;
            let z0 = tz as f32 * tile;
            let mut fine = Vec::new();
            let mut coarse = Vec::new();
            let fine_steps = (tile / fine_cell) as i32;
            let coarse_steps = (tile / coarse_cell) as i32;

            for cz in 0..coarse_steps {
                let z = z0 + (cz as f32 + 0.5) * coarse_cell;
                let clearing_x = 80.0 * (z * 0.003).sin();
                for cx in 0..coarse_steps {
                    let x = x0 + (cx as f32 + 0.5) * coarse_cell;
                    // Open clearing corridor (140 m wide) plus a side meadow at z = 600 m.
                    let in_corridor = (x - clearing_x).abs() < 70.0;
                    let in_meadow = ((x - 220.0).hypot(z - 600.0)) < 110.0;
                    if in_corridor || in_meadow {
                        continue;
                    }
                    let ground_y = map.sample_bilinear(x, z);
                    // Crown height 18 m, LAI ~3.8 with mild spatial variation.
                    let hash = ((tx.wrapping_mul(73856093) ^ tz.wrapping_mul(19349663) ^ cx ^ (cz << 5))
                        as u32) as f32
                        / u32::MAX as f32;
                    let lai = 3.2 + 1.4 * hash;
                    let rho = lai / 16.0;
                    let albedo = [0.09 + 0.03 * hash, 0.21 + 0.05 * hash, 0.05 + 0.02 * hash];
                    coarse.push(CanopySplatVoxel::from_density(
                        [x, ground_y + 12.0, z],
                        coarse_cell,
                        albedo,
                        rho,
                    ));
                }
            }

            // Fine 4 m voxels for tiles within 768 m of the bench corridor.
            if x0.abs() < 800.0 && z0.abs() < 1200.0 {
                for fz in 0..fine_steps {
                    let z = z0 + (fz as f32 + 0.5) * fine_cell;
                    let clearing_x = 80.0 * (z * 0.003).sin();
                    for fx in 0..fine_steps {
                        let x = x0 + (fx as f32 + 0.5) * fine_cell;
                        let in_corridor = (x - clearing_x).abs() < 70.0;
                        let in_meadow = ((x - 220.0).hypot(z - 600.0)) < 110.0;
                        if in_corridor || in_meadow {
                            continue;
                        }
                        let ground_y = map.sample_bilinear(x, z);
                        let rho = 3.8 / 16.0;
                        let albedo = [0.10, 0.23, 0.05];
                        for iy in 0..4 {
                            let y = ground_y + 6.0 + (iy as f32 + 0.5) * fine_cell;
                            fine.push(CanopySplatVoxel::from_density([x, y, z], fine_cell, albedo, rho));
                        }
                    }
                }
            }

            if coarse.is_empty() && fine.is_empty() {
                continue;
            }
            if fine.is_empty() {
                fine = coarse.clone();
            }
            let base_p = CanopyProxyInstance::from_splats(fine);
            let coarse_arc: Arc<[CanopySplatVoxel]> = Arc::from(coarse);
            proxies.push(CanopyProxyInstance {
                aabb_min: base_p.aabb_min,
                aabb_max: base_p.aabb_max,
                fine: base_p.fine,
                coarse: coarse_arc,
            });
        }
    }
    proxies
}

fn write_png(path: &Path, width: u32, height: u32, pixels: &[u8]) {
    let Ok(file) = std::fs::File::create(path) else {
        eprintln!("cannot create {}", path.display());
        return;
    };
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    if let Ok(mut writer) = encoder.write_header() {
        let _ = writer.write_image_data(pixels);
    }
}

fn side_by_side(w: u32, h: u32, left: &[u8], right: &[u8]) -> Vec<u8> {
    let out_w = w * 2 + 4;
    let mut out = vec![255u8; (out_w * h * 4) as usize];
    for y in 0..h {
        let l_src = (y * w * 4) as usize;
        let l_dst = (y * out_w * 4) as usize;
        out[l_dst..l_dst + (w * 4) as usize].copy_from_slice(&left[l_src..l_src + (w * 4) as usize]);
        let r_dst = ((y * out_w + w + 4) * 4) as usize;
        out[r_dst..r_dst + (w * 4) as usize].copy_from_slice(&right[l_src..l_src + (w * 4) as usize]);
    }
    out
}

struct BenchCtx<'a> {
    device: &'a RenderDevice,
    target: &'a wgpu::TextureView,
    format: wgpu::TextureFormat,
    scene: &'a LabScene,
    quality: FrameQuality,
    post: &'a PostSettings,
    map: &'a regia_terrain::TerrainMap,
}

struct BenchStats {
    fill_ms: f32,
    derive_ms: f32,
    fwd_ms: f32,
    frame_ms: f32,
    cut_worst_ms: f32,
    bytes: u64,
}

fn run_ab_series(
    ctx: &BenchCtx<'_>,
    renderer: &mut FrameRenderer,
    settings: CanopyMediumSettings,
    frames: usize,
) -> BenchStats {
    let BenchCtx {
        device,
        target,
        format,
        scene,
        quality,
        post,
        map,
    } = *ctx;
    renderer.set_canopy_medium(settings);
    let mut in_flight = VecDeque::new();
    let mut fill_vals = Vec::new();
    let mut derive_vals = Vec::new();
    let mut fwd_vals = Vec::new();
    let mut frame_vals = Vec::new();
    let mut cut_worst_total = 0.0f32;

    // 1) Camera cut phase: measure worst frame across the 8-frame spread rebuild.
    renderer.camera_cut();
    for k in 0..(CANOPY_REBUILD_FRAMES as usize + 6) {
        let z = -700.0 + k as f32 * 0.5;
        let eye = [0.0, map.sample_bilinear(0.0, z) + 120.0, z];
        let look = [0.0, map.sample_bilinear(0.0, z + 600.0), z + 600.0];
        let mut frame = scene.as_frame_scene_with_quality(quality);
        frame.post = Some(post);
        frame.eye = eye;
        frame.target = look;
        renderer
            .render_into(
                device,
                &frame,
                FrameTarget::full(target, format, scene.width, scene.height),
            )
            .expect("cut frame");
        if let Some(sub) = renderer.take_submission() {
            in_flight.push_back(sub);
        }
        if in_flight.len() >= 3
            && let Some(old) = in_flight.pop_front()
        {
            let _ = device.device.poll(wgpu::PollType::Wait {
                submission_index: Some(old),
                timeout: None,
            });
        }
        let t = renderer.gpu_timings();
        let sum = t.canopy_medium_fill_ms + t.canopy_medium_derive_ms;
        if settings.enabled && k >= 2 {
            println!(
                "  cut_frame[{k:02}] (lvl={}): fill={:.4} ms, derive={:.4} ms, sum={:.4} ms",
                settings.levels, t.canopy_medium_fill_ms, t.canopy_medium_derive_ms, sum
            );
        }
        cut_worst_total = cut_worst_total.max(sum);
    }

    // 2) Steady elevated camera moving at 30 m/s over 2 km of forest.
    for k in 0..frames {
        let z = -650.0 + k as f32 * 0.5;
        let eye = [0.0, map.sample_bilinear(0.0, z) + 120.0, z];
        let look = [0.0, map.sample_bilinear(0.0, z + 600.0), z + 600.0];
        let mut frame = scene.as_frame_scene_with_quality(quality);
        frame.post = Some(post);
        frame.eye = eye;
        frame.target = look;
        renderer
            .render_into(
                device,
                &frame,
                FrameTarget::full(target, format, scene.width, scene.height),
            )
            .expect("bench frame");
        if let Some(sub) = renderer.take_submission() {
            in_flight.push_back(sub);
        }
        if in_flight.len() >= 3
            && let Some(old) = in_flight.pop_front()
        {
            let _ = device.device.poll(wgpu::PollType::Wait {
                submission_index: Some(old),
                timeout: None,
            });
        }
        if k >= frames / 4 {
            let t = renderer.gpu_timings();
            fill_vals.push(t.canopy_medium_fill_ms);
            derive_vals.push(t.canopy_medium_derive_ms);
            fwd_vals.push(t.forward_ms);
            frame_vals.push(t.frame_ms);
        }
    }
    let _ = device.device.poll(wgpu::PollType::wait_indefinitely());

    let mean = |v: &[f32]| {
        if v.is_empty() {
            0.0
        } else {
            v.iter().sum::<f32>() / v.len() as f32
        }
    };
    let bytes = renderer.canopy_medium_state().bytes;
    BenchStats {
        fill_ms: mean(&fill_vals),
        derive_ms: mean(&derive_vals),
        fwd_ms: mean(&fwd_vals),
        frame_ms: mean(&frame_vals),
        cut_worst_ms: cut_worst_total,
        bytes,
    }
}

fn main() {
    let width = 2560u32;
    let height = 1440u32;
    let device = RenderDevice::headless().expect("GPU device");
    let info = device.adapter.get_info();
    println!(
        "canopy_medium_bench: {} ({:?}), {width}x{height}",
        info.name, info.backend
    );

    let forest = synthetic_forest(&ForestSpec::default()).expect("synthetic forest");
    let map = Arc::clone(&forest.source.map);
    let proxies = build_forest_canopy_proxies(&map);
    println!("proxies: {} tiles", proxies.len());

    let draw = TerrainSharedDraw::new(&device, (*map).clone(), &layers(), CdlodConfig::default(), 5)
        .expect("terrain");
    let post = PostSettings {
        exposure_ev: 14.0,
        ..PostSettings::golden_deterministic()
    };
    let scene = LabScene {
        width,
        height,
        eye: [0.0, 120.0, -700.0],
        target: [0.0, 0.0, 0.0],
        fov_y: 50f32.to_radians(),
        near: 0.5,
        far: 6000.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: true,
        exposure_ev: 14.0,
        ambient_lux: 9_000.0,
        double_sided: false,
        post: Some(post.clone()),
        directional: DirectionalLightUniform::new([0.35, -0.78, -0.52], [1.0, 0.95, 0.88], 70_000.0),
        local_lights: Vec::new(),
        materials: Vec::new(),
        meshes: Vec::new(),
    };
    let mut quality =
        FrameQuality::from_profile(&RenderProfile::from_preset(RenderProfilePreset::DesktopHigh));
    quality.render_scale_permille = 1000;
    quality.taau = false;

    let mut renderer = FrameRenderer::new();
    renderer.set_gpu_timing(&device, true);
    renderer.set_sun_shadow_range(Some(300.0));
    renderer.set_shared_draw(Some(Box::new(draw) as Box<dyn SharedPassDraw + Send + Sync>));
    renderer.set_canopy_proxies(proxies);

    let format = wgpu::TextureFormat::Rgba8UnormSrgb;
    let tex = device.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("canopy bench target"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    });
    let target = tex.create_view(&wgpu::TextureViewDescriptor::default());

    let frames = 160usize;
    let ctx = BenchCtx {
        device: &device,
        target: &target,
        format,
        scene: &scene,
        quality,
        post: &post,
        map: &map,
    };
    // Interleaved A/B/C on one card: off, on (2 levels), on (1 level), off2, on2 (2 levels).
    let off1 = run_ab_series(
        &ctx,
        &mut renderer,
        CanopyMediumSettings {
            enabled: false,
            levels: 2,
        },
        frames,
    );
    let on2_a = run_ab_series(
        &ctx,
        &mut renderer,
        CanopyMediumSettings {
            enabled: true,
            levels: 2,
        },
        frames,
    );
    let on1 = run_ab_series(
        &ctx,
        &mut renderer,
        CanopyMediumSettings {
            enabled: true,
            levels: 1,
        },
        frames,
    );
    let off2 = run_ab_series(
        &ctx,
        &mut renderer,
        CanopyMediumSettings {
            enabled: false,
            levels: 2,
        },
        frames,
    );
    let on2_b = run_ab_series(
        &ctx,
        &mut renderer,
        CanopyMediumSettings {
            enabled: true,
            levels: 2,
        },
        frames,
    );

    let off_fwd = 0.5 * (off1.fwd_ms + off2.fwd_ms);
    let off_frame = 0.5 * (off1.frame_ms + off2.frame_ms);
    let on2_fill = 0.5 * (on2_a.fill_ms + on2_b.fill_ms);
    let on2_derive = 0.5 * (on2_a.derive_ms + on2_b.derive_ms);
    let on2_fwd = 0.5 * (on2_a.fwd_ms + on2_b.fwd_ms);
    let on2_frame = 0.5 * (on2_a.frame_ms + on2_b.frame_ms);
    let on2_cut = on2_a.cut_worst_ms.max(on2_b.cut_worst_ms);
    let apply_2_ms = (on2_fwd - off_fwd).max(0.0);
    let apply_1_ms = (on1.fwd_ms - off_fwd).max(0.0);

    println!("mode,fill_ms,derive_ms,apply_ms,total_canopy_ms,cut_worst_ms,forward_ms,frame_ms,vram_bytes");
    println!(
        "off,0.000,0.000,0.000,0.000,0.000,{off_fwd:.4},{off_frame:.4},{}",
        off1.bytes
    );
    println!(
        "on_2lvl,{on2_fill:.4},{on2_derive:.4},{apply_2_ms:.4},{:.4},{on2_cut:.4},{on2_fwd:.4},{on2_frame:.4},{}",
        on2_fill + on2_derive + apply_2_ms,
        on2_a.bytes
    );
    println!(
        "on_1lvl,{:.4},{:.4},{apply_1_ms:.4},{:.4},{:.4},{:.4},{:.4},{}",
        on1.fill_ms,
        on1.derive_ms,
        on1.fill_ms + on1.derive_ms + apply_1_ms,
        on1.cut_worst_ms,
        on1.fwd_ms,
        on1.frame_ms,
        on1.bytes
    );

    // Side-by-side off | on comparison plates: 400 m, 1 km, and 2 km; low sun and noon.
    if let Ok(dir) = std::env::var("CANOPY_PLATES_DIR") {
        let dir = Path::new(&dir);
        let _ = std::fs::create_dir_all(dir);
        let plate_w = 1280u32;
        let plate_h = 720u32;
        let views = [
            ("400m", 400.0f32, 85.0f32),
            ("1km", 1000.0f32, 160.0f32),
            ("2km", 2000.0f32, 260.0f32),
        ];
        let suns = [
            ("low_sun", [0.88f32, -0.26, -0.40], [1.0, 0.80, 0.62], 35_000.0f32),
            ("noon", [0.15f32, -0.94, -0.30], [1.0, 0.97, 0.92], 85_000.0f32),
        ];
        for (v_name, dist, height_m) in views {
            let eye_z = 600.0 - dist;
            let eye = [0.0, map.sample_bilinear(0.0, eye_z) + height_m, eye_z];
            let target_pt = [0.0, map.sample_bilinear(0.0, 600.0), 600.0];
            for (s_name, s_dir, s_col, s_lux) in suns {
                let mut p_scene = scene.clone();
                p_scene.width = plate_w;
                p_scene.height = plate_h;
                p_scene.eye = eye;
                p_scene.target = target_pt;
                p_scene.directional = DirectionalLightUniform::new(s_dir, s_col, s_lux);
                let mut f = p_scene.as_frame_scene_with_quality(quality);
                f.post = Some(&post);

                renderer.set_canopy_medium(CanopyMediumSettings {
                    enabled: false,
                    levels: 2,
                });
                let off_img = renderer.render_offscreen(&device, &f).expect("plate off");

                renderer.set_canopy_medium(CanopyMediumSettings {
                    enabled: true,
                    levels: 2,
                });
                let mut on_img = off_img.clone();
                for _ in 0..=CANOPY_REBUILD_FRAMES {
                    on_img = renderer.render_offscreen(&device, &f).expect("plate on");
                }
                let pair = side_by_side(plate_w, plate_h, &off_img.pixels, &on_img.pixels);
                let out_path = dir.join(format!("canopy_{v_name}_{s_name}_off_vs_on.png"));
                write_png(&out_path, plate_w * 2 + 4, plate_h, &pair);
                println!("wrote plate: {}", out_path.display());
            }
        }

        // 8-frame moving-camera sequence sliding across both a 4 m (L0) and a 16 m (L1)
        // clipmap snap boundary at the 1 km low-sun angle to prove zero rim pop in motion.
        let slide_w = 640u32;
        let slide_h = 360u32;
        let slide_dir = dir.join("slide_8frame");
        let _ = std::fs::create_dir_all(&slide_dir);
        let low_sun_dir = [0.88f32, -0.26, -0.40];
        let low_sun_col = [1.0f32, 0.80, 0.62];
        let low_sun_lux = 35_000.0f32;
        let start_z = -408.0f32;
        let start_eye = [0.0, map.sample_bilinear(0.0, start_z) + 160.0, start_z];
        let start_target = [0.0, map.sample_bilinear(0.0, start_z + 1000.0), start_z + 1000.0];
        let mut s_scene = scene.clone();
        s_scene.width = slide_w;
        s_scene.height = slide_h;
        s_scene.eye = start_eye;
        s_scene.target = start_target;
        s_scene.directional = DirectionalLightUniform::new(low_sun_dir, low_sun_col, low_sun_lux);
        renderer.set_canopy_medium(CanopyMediumSettings {
            enabled: true,
            levels: 2,
        });
        let settle_f = s_scene.as_frame_scene_with_quality(quality);
        for _ in 0..=CANOPY_REBUILD_FRAMES {
            let _ = renderer
                .render_offscreen(&device, &settle_f)
                .expect("slide settle");
        }
        let mut strip_frames: Vec<Vec<u8>> = Vec::with_capacity(8);
        for step in 0..8u32 {
            let ez = start_z + step as f32 * 3.0;
            s_scene.eye = [0.0, map.sample_bilinear(0.0, ez) + 160.0, ez];
            s_scene.target = [0.0, map.sample_bilinear(0.0, ez + 1000.0), ez + 1000.0];
            let mut f = s_scene.as_frame_scene_with_quality(quality);
            f.post = Some(&post);
            let img = renderer.render_offscreen(&device, &f).expect("slide frame");
            let frame_path = slide_dir.join(format!("canopy_slide_f{step:02}.png"));
            write_png(&frame_path, slide_w, slide_h, &img.pixels);
            println!("wrote slide frame: {}", frame_path.display());
            strip_frames.push(img.pixels);
        }
        // Pack 4x2 contact sheet for fast visual review of all 8 moving frames together.
        let cols = 4u32;
        let rows = 2u32;
        let pad = 4u32;
        let sheet_w = cols * slide_w + (cols - 1) * pad;
        let sheet_h = rows * slide_h + (rows - 1) * pad;
        let mut sheet = vec![255u8; (sheet_w * sheet_h * 4) as usize];
        for (idx, pixels) in strip_frames.iter().enumerate() {
            let cx = (idx as u32) % cols;
            let cy = (idx as u32) / cols;
            let ox = cx * (slide_w + pad);
            let oy = cy * (slide_h + pad);
            for y in 0..slide_h {
                let src = (y * slide_w * 4) as usize;
                let dst = (((oy + y) * sheet_w + ox) * 4) as usize;
                sheet[dst..dst + (slide_w * 4) as usize]
                    .copy_from_slice(&pixels[src..src + (slide_w * 4) as usize]);
            }
        }
        let sheet_path = dir.join("canopy_slide_8frame_strip.png");
        write_png(&sheet_path, sheet_w, sheet_h, &sheet);
        println!("wrote slide strip: {}", sheet_path.display());
    }
}
