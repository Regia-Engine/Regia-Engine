// SPDX-License-Identifier: MPL-2.0
//! Writes the beach wetness plates and, when asked, times one compute dispatch
//! of `wave_wet.wgsl`.
//!
//! `WAVEWET_OUT` or the first argument is the directory. `WAVEWET_GPU=1` or
//! `--gpu` also runs the shader. A missing GPU prints `gpu: skipped` and still
//! leaves the images. The dispatch is 256 by 256 texels of water cover. The
//! first texel's wetness must match `step_point` within 1e-3.

use std::path::PathBuf;
use std::time::Instant;

use regia_terrain::wave_wet::{WAVE_WET_WGSL, WetStep, step_point, write_proofs};

const DISPATCH_SIDE: u32 = 256;

fn main() {
    if let Err(err) = run() {
        eprintln!("wave_wet_proof: {err}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let gpu = wants_gpu()?;
    let dir = out_dir()?;
    write_proofs(&dir).map_err(|err| err.to_string())?;
    println!("wrote {}", dir.display());
    if !gpu {
        println!("gpu: skipped");
        return Ok(());
    }
    match gpu_dispatch() {
        Ok(line) => println!("{line}"),
        Err(err) => return Err(format!("gpu: {err}")),
    }
    Ok(())
}

fn wants_gpu() -> Result<bool, String> {
    let flag = std::env::args().skip(1).any(|arg| arg == "--gpu");
    let env = match regia_core::brand::env_var("WAVEWET_GPU") {
        Ok(value) => value == "1",
        Err(std::env::VarError::NotPresent) => false,
        Err(err) => return Err(err.to_string()),
    };
    Ok(flag || env)
}

fn out_dir() -> Result<PathBuf, String> {
    if let Ok(dir) = regia_core::brand::env_var("WAVEWET_OUT") {
        return Ok(PathBuf::from(dir));
    }
    for arg in std::env::args().skip(1) {
        if arg != "--gpu" {
            return Ok(PathBuf::from(arg));
        }
    }
    Err("pass WAVEWET_OUT or a directory".into())
}

fn gpu_dispatch() -> Result<String, String> {
    use wgpu::util::DeviceExt;

    // depth 2 m, flat normal, in the rain, film starts dry. Rain is off, so
    // coverage alone raises the film.
    let depth = 2.0f32;
    let normal_y = 1.0f32;
    let occlusion = 1.0f32;
    let current = 0.0f32;
    let step = WetStep {
        dt_s: 1.0 / 60.0,
        rain: 0.0,
        weather: 0.0,
        soften_m: 0.25,
    };
    let count = DISPATCH_SIDE * DISPATCH_SIDE;
    let texel = [depth, normal_y, occlusion, current];
    let inputs = vec![texel; count as usize];
    let params = [step.dt_s, step.rain, step.weather, step.soften_m];
    let started = Instant::now();
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = regia_render::instance_backends();
    let instance = regia_render::create_window_instance(descriptor);
    let adapter =
        regia_core::tasks::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default()))
            .map_err(|err| err.to_string())?;
    let info = adapter.get_info();
    let (device, queue) = regia_render::request_device_locked(
        &adapter,
        &wgpu::DeviceDescriptor {
            label: Some("wave wet proof"),
            required_limits: adapter.limits(),
            required_features: wgpu::Features::empty(),
            ..Default::default()
        },
    )
    .map_err(|err| err.to_string())?;
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("wave_wet.wgsl"),
        source: regia_render::wgsl_source(WAVE_WET_WGSL),
    });
    let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some("wave wet proof"),
        layout: None,
        module: &module,
        entry_point: Some("wave_wet_main"),
        compilation_options: wgpu::PipelineCompilationOptions::default(),
        cache: None,
    });
    let in_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("wave wet in"),
        contents: bytemuck::cast_slice(&inputs),
        usage: wgpu::BufferUsages::STORAGE,
    });
    let params_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("wave wet params"),
        contents: bytemuck::cast_slice(&params),
        usage: wgpu::BufferUsages::UNIFORM,
    });
    let out_size = u64::from(count) * 16;
    let out_buf = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("wave wet out"),
        size: out_size,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
        mapped_at_creation: false,
    });
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("wave wet readback"),
        size: out_size,
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("wave wet"),
        layout: &pipeline.get_bind_group_layout(0),
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: in_buf.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: out_buf.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: params_buf.as_entire_binding(),
            },
        ],
    });
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("wave wet"),
    });
    {
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("wave wet"),
            timestamp_writes: None,
        });
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.dispatch_workgroups(count.div_ceil(64), 1, 1);
    }
    encoder.copy_buffer_to_buffer(&out_buf, 0, &readback, 0, out_size);
    let dispatched = Instant::now();
    queue.submit([encoder.finish()]);
    let (tx, rx) = std::sync::mpsc::channel();
    readback.slice(..).map_async(wgpu::MapMode::Read, move |result| {
        let _ = tx.send(result);
    });
    device
        .poll(wgpu::PollType::wait_indefinitely())
        .map_err(|err| err.to_string())?;
    rx.recv()
        .map_err(|err| err.to_string())?
        .map_err(|err| err.to_string())?;
    let elapsed = dispatched.elapsed();
    let view = readback
        .slice(..)
        .get_mapped_range()
        .map_err(|err| err.to_string())?;
    let pixels: &[f32] = bytemuck::cast_slice(&view);
    let cpu = step_point(current, depth, normal_y, occlusion, step);
    let compared = if pixels.is_empty() {
        Err("gpu readback was short".into())
    } else {
        let gpu = pixels[0];
        let gap = (gpu - cpu).abs();
        if gap > 1.0e-3 {
            Err(format!("texel 0 wetness gpu {gpu} cpu {cpu} (gap {gap})"))
        } else {
            Ok(())
        }
    };
    drop(view);
    readback.unmap();
    compared?;
    Ok(format!(
        "gpu: device {} texels {count} dispatch_us {} total_us {}",
        info.name,
        elapsed.as_micros(),
        started.elapsed().as_micros(),
    ))
}
