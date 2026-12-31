// SPDX-License-Identifier: MPL-2.0
//! Prints a fold of a tiny default-settings render. The settings use `..PtSettings::default()`
//! so the same source compiles where `pick_light` is absent and where it defaults to power.
//! Hand-run; compare the fold across two builds of this file.

use std::process::ExitCode;

use regia_core::glam::Mat4;
use regia_pt::scenes::quad;
use regia_pt::{PathTracer, PtCamera, PtLight, PtMaterial, PtScene, PtSettings};
use regia_render::RenderDevice;

fn scene() -> PtScene {
    let mut scene = PtScene::new(PtCamera::pinhole([0.0, 2.0, 4.0], [0.0, 0.4, 0.0], 0.7, 16, 16));
    let mesh = scene.add_mesh(quad([
        [-4.0, 0.0, -4.0],
        [-4.0, 0.0, 4.0],
        [4.0, 0.0, 4.0],
        [4.0, 0.0, -4.0],
    ]));
    let material = scene.add_material(PtMaterial::diffuse([0.6, 0.55, 0.5]));
    scene.add_instance(mesh, material, Mat4::IDENTITY);
    scene.lights.push(PtLight::Point {
        position: [-1.0, 2.0, 0.0],
        intensity: [8.0, 6.0, 4.0],
    });
    scene.lights.push(PtLight::Point {
        position: [1.5, 2.2, 1.0],
        intensity: [2.0, 3.0, 8.0],
    });
    scene
}

fn fold(beauty: &[[f32; 3]]) -> u32 {
    let mut fold = 0u32;
    for pixel in beauty {
        for channel in pixel {
            fold = fold.wrapping_mul(16_777_619).wrapping_add(channel.to_bits());
        }
    }
    fold
}

fn main() -> ExitCode {
    let device = match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => {
            eprintln!("power-fingerprint: no device: {err}");
            return ExitCode::from(1);
        }
    };
    let tracer = match PathTracer::new(&device) {
        Ok(tracer) => tracer,
        Err(err) => {
            eprintln!("power-fingerprint: compile: {err}");
            return ExitCode::from(1);
        }
    };
    let settings = PtSettings {
        spp: 4,
        max_bounces: 2,
        seed: 3,
        rr_start: 3,
        jitter: false,
        samples_per_submit: 4,
        ..PtSettings::default()
    };
    let image = match tracer.render(&scene(), &settings) {
        Ok(image) => image,
        Err(err) => {
            eprintln!("power-fingerprint: render: {err}");
            return ExitCode::from(1);
        }
    };
    println!("pixels {} fold {:08x}", image.beauty.len(), fold(&image.beauty));
    ExitCode::SUCCESS
}
