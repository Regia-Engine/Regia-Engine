// SPDX-License-Identifier: MPL-2.0
//! GPU local tone against the CPU reference (ADR-15276).
//!
//! The small image runs on whatever headless device the process has (lavapipe in the lane
//! suite). `REGIA_GRADE_4K=1` also runs a 3840×2160 frame and prints the submit-to-idle
//! milliseconds. That print is not a pass/fail budget.

use regia_render::{PhotographicGrade, RenderDevice, apply_local_tone, run_local_tone};

static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn device() -> Option<RenderDevice> {
    match RenderDevice::shared_headless() {
        Ok(device) => Some(device),
        Err(err) => {
            eprintln!("local tone gpu skipped: {err}");
            None
        }
    }
}

fn ramp(width: usize, height: usize) -> Vec<[f32; 3]> {
    let mut pixels = vec![[0.02, 0.02, 0.02]; width * height];
    let edge = width / 2;
    for y in 0..height {
        for x in edge..width {
            let t = (x - edge) as f32 / (width - edge).max(1) as f32;
            let value = 2.0 + t * 6.0;
            pixels[y * width + x] = [value, value, value];
        }
    }
    pixels
}

fn close_enough(cpu: [f32; 3], gpu: [f32; 3]) -> bool {
    cpu.iter().zip(gpu).all(|(cpu, gpu)| {
        let delta = (cpu - gpu).abs();
        delta <= 0.08 || delta <= 0.08 * cpu.abs()
    })
}

#[test]
fn gpu_matches_the_cpu_reference_on_a_hard_edge() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = device() else {
        return;
    };
    let width = 64usize;
    let height = 32usize;
    let photo = PhotographicGrade {
        local_highlights: -100.0,
        ..PhotographicGrade::default()
    };
    let source = ramp(width, height);
    let mut cpu = source.clone();
    apply_local_tone(&mut cpu, width, height, &photo);
    let gpu = run_local_tone(
        &device.device,
        &device.queue,
        &source,
        width as u32,
        height as u32,
        &photo,
    )
    .expect("local tone");
    assert_eq!(gpu.pixels.len(), cpu.len());
    let mut worst = 0.0f32;
    for (index, (cpu, gpu)) in cpu.iter().zip(&gpu.pixels).enumerate() {
        let delta = (cpu[0] - gpu[0]).abs();
        worst = worst.max(delta);
        assert!(close_enough(*cpu, *gpu), "pixel {index}: cpu {cpu:?} gpu {gpu:?}");
    }
    eprintln!("local_tone_small_worst_abs {worst}");
}

#[test]
fn four_k_prints_submit_time() {
    if regia_core::brand::env_var_os("REGIA_GRADE_4K").is_none() {
        return;
    }
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = device() else {
        return;
    };
    let width = 3840usize;
    let height = 2160usize;
    let photo = PhotographicGrade {
        local_highlights: -100.0,
        ..PhotographicGrade::default()
    };
    let source = ramp(width, height);
    let gpu = run_local_tone(
        &device.device,
        &device.queue,
        &source,
        width as u32,
        height as u32,
        &photo,
    )
    .expect("4k local tone");
    assert_eq!(gpu.pixels.len(), width * height);
    eprintln!("local_tone_4k_ms {}", gpu.milliseconds);
}
