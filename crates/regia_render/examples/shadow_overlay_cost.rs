// SPDX-License-Identifier: MPL-2.0
//! Sun shadow cost with the dynamic caster overlay on and off (ADR-10118, KI-RN-002): a field of
//! static boxes on a ground slab under the sun, with a few boxes driving circles through it every
//! frame. Two renderers on one device draw the same frames, in alternating blocks so drift hits
//! both alike: one with the overlay (the default), one with it off (every caster on a moved page is
//! redrawn, the v0.7 behavior). Prints the GPU shadow section (all cascades, and per cascade),
//! the CPU frame time with the readback wait, and the caster draws per frame of each.
//!
//! ```text
//! cargo run --release -p regia_render --example shadow_overlay_cost -- [width] [height] [frames] [field] [movers] [csm]
//! ```
//!
//! Defaults: 1280 720 240 40 8 2048 (a 40 x 40 field = 1600 static boxes). Select the card with
//! `REGIA_GPU_INDEX` / `REGIA_GPU_NAME`. GPU times need timestamp queries (0 without them).

use std::time::Instant;

use regia_core::math::{Mat4, Vec3};
use regia_render::{
    DirectionalLightUniform, FogSettings, FrameMesh, FrameQuality, FrameRenderer, FrameScene, LabMaterial,
    LabVertex, RenderDevice, RenderProfile, RenderProfilePreset, ShadowCast, box_mesh,
};

fn arg<T: std::str::FromStr>(i: usize, default: T) -> T {
    std::env::args()
        .nth(i)
        .and_then(|a| a.parse().ok())
        .unwrap_or(default)
}

struct Geometry {
    ground: (Vec<LabVertex>, Vec<u32>),
    cube: (Vec<LabVertex>, Vec<u32>),
    unit: (Vec<LabVertex>, Vec<u32>),
    material: LabMaterial,
}

fn mesh<'g>(
    material: &'g LabMaterial,
    key: u64,
    mesh_key: u64,
    geometry: &'g (Vec<LabVertex>, Vec<u32>),
    at: Vec3,
) -> FrameMesh<'g> {
    FrameMesh {
        is_static: false,
        mesh_key,
        material_key: 1,
        object_key: key,
        vertices: geometry.0.as_slice(),
        indices: geometry.1.as_slice(),
        material,
        model: Mat4::from_translation(at).to_cols_array_2d(),
        joints: &[],
        receiver_layer: 0,
        shadow: ShadowCast::All,
        uv1: &[],
        lod_dither: 0.0,
    }
}

/// The ground, `field` x `field` static boxes, and `movers` units on circles at `frame`.
fn meshes(g: &Geometry, field: usize, movers: usize, frame: usize) -> Vec<FrameMesh<'_>> {
    let mut out = vec![mesh(&g.material, 1, 1, &g.ground, Vec3::new(0.0, -0.1, 0.0))];
    let half = field as f32 * 1.25;
    for i in 0..field * field {
        let (col, row) = ((i % field) as f32, (i / field) as f32);
        let at = Vec3::new(-half + col * 2.5, 0.6 + (i % 5) as f32 * 0.4, -half + row * 2.5);
        out.push(mesh(&g.material, 100 + i as u64, 2, &g.cube, at));
    }
    for m in 0..movers {
        // 0.2 m per frame along a circle: a vehicle at 12 m/s at 60 Hz.
        let radius = 6.0 + 3.0 * m as f32;
        let angle = m as f32 * 0.7 + frame as f32 * 0.2 / radius;
        let at = Vec3::new(radius * angle.cos(), 1.2, radius * angle.sin());
        out.push(mesh(&g.material, 10 + m as u64, 3, &g.unit, at));
    }
    out
}

fn scene<'a>(meshes: Vec<FrameMesh<'a>>, width: u32, height: u32, quality: FrameQuality) -> FrameScene<'a> {
    FrameScene {
        width,
        height,
        eye: [0.0, 22.0, 34.0],
        target: [0.0, 0.0, 0.0],
        fov_y: 0.9,
        near: 0.1,
        far: 400.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: false,
        exposure_ev: 12.0,
        ambient_lux: 2_000.0,
        double_sided: false,
        post: None,
        fog: FogSettings::default(),
        directional: DirectionalLightUniform::new([-0.35, -1.0, -0.25], [1.0, 0.98, 0.94], 60_000.0),
        local_lights: &[],
        quality,
        meshes,
    }
}

fn median(mut values: Vec<f32>) -> f32 {
    values.sort_by(f32::total_cmp);
    values.get(values.len() / 2).copied().unwrap_or(0.0)
}

#[derive(Default)]
struct Run {
    frame: usize,
    shadows: Vec<f32>,
    kinds: [Vec<f32>; 4],
    wall: Vec<f32>,
    static_draws: u64,
    overlay_draws: u64,
    measured: u64,
}

fn main() {
    let (w, h, frames, field, movers, csm) = (
        arg(1, 1280u32),
        arg(2, 720u32),
        arg(3, 240usize).max(8),
        arg(4, 40usize),
        arg(5, 8usize),
        arg(6, 2048u32),
    );
    let device = match RenderDevice::headless() {
        Ok(d) => d,
        Err(err) => {
            eprintln!("no GPU adapter: {err}");
            std::process::exit(2);
        }
    };
    println!("adapter: {}", device.adapter.get_info().name);
    let g = Geometry {
        ground: box_mesh([200.0, 0.1, 200.0]),
        cube: box_mesh([0.5, 0.6, 0.5]),
        unit: box_mesh([1.2, 0.8, 2.0]),
        material: LabMaterial {
            base_color: [0.55, 0.52, 0.48, 1.0],
            roughness: 0.7,
            ..LabMaterial::default()
        },
    };
    let base = FrameQuality::from_profile(&RenderProfile::from_preset(RenderProfilePreset::DesktopHigh));
    let quality = FrameQuality {
        csm_resolution: csm,
        paged_sun_shadows: true,
        taau: false,
        ..base
    };
    let mut runs = [
        (true, FrameRenderer::new(), Run::default()),
        (false, FrameRenderer::new(), Run::default()),
    ];
    for (on, renderer, _) in &mut runs {
        renderer.set_shadow_caster_overlay(*on);
        renderer.set_gpu_timing(&device, true);
    }
    let warm = 16;
    let block = 8;
    let mut done = 0;
    while done < frames + warm {
        for (_, renderer, run) in &mut runs {
            for _ in 0..block {
                let s = scene(meshes(&g, field, movers, run.frame), w, h, quality);
                let start = Instant::now();
                if let Err(err) = renderer.render_offscreen(&device, &s) {
                    eprintln!("frame failed: {err}");
                    std::process::exit(1);
                }
                let wall = start.elapsed().as_secs_f32() * 1000.0;
                run.frame += 1;
                if run.frame <= warm {
                    continue;
                }
                let t = renderer.gpu_timings();
                run.shadows.push(t.shadows_ms);
                for (k, list) in run.kinds.iter_mut().enumerate() {
                    list.push(t.shadow_kind_ms[k]);
                }
                run.wall.push(wall);
                let report = renderer.shadow_cache_report();
                run.static_draws += u64::from(report.sun_static_caster_draws.iter().sum::<u32>());
                run.overlay_draws += u64::from(report.sun_overlay_caster_draws.iter().sum::<u32>());
                run.measured += 1;
            }
        }
        done += block;
    }
    println!(
        "{w}x{h}, csm {csm}, {} static boxes, {movers} movers, {} measured frames each",
        field * field,
        runs[0].2.measured
    );
    for (on, renderer, run) in runs {
        let n = run.measured.max(1);
        let kinds: Vec<String> = run
            .kinds
            .into_iter()
            .map(|list| format!("{:.3}", median(list)))
            .collect();
        println!(
            "overlay {}: shadows median {:.3} ms (cascades {}), frame wall median {:.3} ms, static caster draws/frame {:.1}, overlay caster draws/frame {:.1}, static layer {} bytes",
            if on { "on " } else { "off" },
            median(run.shadows),
            kinds.join(" / "),
            median(run.wall),
            run.static_draws as f64 / n as f64,
            run.overlay_draws as f64 / n as f64,
            renderer.shadow_cache_report().overlay_static_bytes,
        );
    }
}
