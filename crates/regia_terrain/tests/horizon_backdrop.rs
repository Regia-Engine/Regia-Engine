// SPDX-License-Identifier: MPL-2.0
//! GPU bake of a small horizon strip against the CPU trace (ADR-16492).

use regia_render::RenderDevice;
use regia_terrain::gpu::horizon::{HorizonBakeGpu, HorizonBakeRequest};
use regia_terrain::{
    HorizonGround, HorizonImpostor, HorizonProxy, HorizonScene, HorizonSettings, HorizonTexel, trace_index,
};

fn scene() -> HorizonScene {
    HorizonScene {
        ground: HorizonGround::Plane {
            height: 0.0,
            albedo: [0.3, 0.32, 0.28],
        },
        proxies: vec![HorizonProxy {
            center: [0.0, 6.0, 80.0],
            radius: 8.0,
            albedo: [0.6, 0.2, 0.15],
        }],
        impostors: vec![HorizonImpostor {
            position: [12.0, 8.0, 70.0],
            half_w: 4.0,
            half_h: 6.0,
            albedo: [0.15, 0.4, 0.2],
        }],
    }
}

fn settings() -> HorizonSettings {
    HorizonSettings {
        columns: 8,
        rows: 4,
        radius_m: 40.0,
        ..HorizonSettings::default()
    }
}

fn close(label: &str, index: usize, got: f32, want: f32) -> Result<(), String> {
    let gap = (got - want).abs();
    if gap <= 1.0e-2 {
        Ok(())
    } else {
        Err(format!("{label} texel {index}: gpu {got} cpu {want} gap {gap}"))
    }
}

fn compare(got: &HorizonTexel, want: &HorizonTexel, index: usize) -> Result<(), String> {
    close("albedo.r", index, got.albedo[0], want.albedo[0])?;
    close("albedo.g", index, got.albedo[1], want.albedo[1])?;
    close("albedo.b", index, got.albedo[2], want.albedo[2])?;
    close("normal.x", index, got.normal[0], want.normal[0])?;
    close("normal.y", index, got.normal[1], want.normal[1])?;
    close("normal.z", index, got.normal[2], want.normal[2])?;
    close("depth", index, got.depth, want.depth)?;
    close("height", index, got.height, want.height)?;
    close("coverage", index, got.coverage, want.coverage)?;
    Ok(())
}

#[test]
fn gpu_bake_matches_the_cpu_trace() -> Result<(), String> {
    let device = RenderDevice::shared_headless().map_err(|err| err.to_string())?;
    let scene = scene();
    let settings = settings();
    let center = [0.0, 10.0, 0.0];
    let bake = HorizonBakeGpu::new(&device.device);
    let request = HorizonBakeRequest {
        scene: &scene,
        settings: &settings,
        center,
        ray_begin: 0,
        ray_count: settings.texel_count(),
        sentinel: None,
    };
    let gpu = bake.bake_readback(&device, &request)?;
    let count = settings.texel_count() as usize;
    if gpu.len() != count {
        return Err(format!("gpu returned {} texels, want {count}", gpu.len()));
    }
    for (index, texel) in gpu.iter().enumerate() {
        let cpu = trace_index(&scene, &settings, center, index as u32);
        compare(texel, &cpu, index)?;
    }
    Ok(())
}

#[test]
fn partial_gpu_bake_leaves_the_sentinel() -> Result<(), String> {
    let device = RenderDevice::shared_headless().map_err(|err| err.to_string())?;
    let scene = scene();
    let settings = settings();
    let center = [0.0, 10.0, 0.0];
    let sentinel = HorizonTexel {
        albedo: [2.0, 2.0, 2.0],
        normal: [0.0, 1.0, 0.0],
        depth: 3.0,
        height: 4.0,
        coverage: 0.5,
    };
    let bake = HorizonBakeGpu::new(&device.device);
    let request = HorizonBakeRequest {
        scene: &scene,
        settings: &settings,
        center,
        ray_begin: 0,
        ray_count: 7,
        sentinel: Some(sentinel),
    };
    let gpu = bake.bake_readback(&device, &request)?;
    for index in 0..7 {
        let cpu = trace_index(&scene, &settings, center, index);
        compare(&gpu[index as usize], &cpu, index as usize)?;
    }
    compare(&gpu[7], &sentinel, 7)?;
    Ok(())
}
