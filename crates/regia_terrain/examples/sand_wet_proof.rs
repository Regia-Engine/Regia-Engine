// SPDX-License-Identifier: MPL-2.0
//! Writes the four shoreline proof images and, when asked, times one compute
//! dispatch of `sand_wet.wgsl`.
//!
//! `SANDWET_OUT` or the first argument is the directory. `SANDWET_GPU=1` or
//! `--gpu` also runs the shader. A missing GPU prints `gpu: skipped` and still
//! leaves the images.

use std::path::PathBuf;
use std::time::Instant;

use regia_terrain::sand_wet::{
    PROOF_H, PROOF_W, ProofKind, SAND_WET_WGSL, proof_rgba, proof_texel_albedo, proof_texel_inputs, write_png,
};

fn main() {
    if let Err(err) = run() {
        eprintln!("sand_wet_proof: {err}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let gpu = wants_gpu()?;
    let dir = out_dir()?;
    std::fs::create_dir_all(&dir).map_err(|err| err.to_string())?;
    for kind in ProofKind::all() {
        let (width, height, rgba) = proof_rgba(kind);
        let path = dir.join(format!("{}.png", kind.file_stem()));
        write_png(&path, width, height, &rgba).map_err(|err| err.to_string())?;
        println!("wrote {}", path.display());
    }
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
    let env = match regia_core::brand::env_var("SANDWET_GPU") {
        Ok(value) => value == "1",
        Err(std::env::VarError::NotPresent) => false,
        Err(err) => return Err(err.to_string()),
    };
    Ok(flag || env)
}

fn out_dir() -> Result<PathBuf, String> {
    if let Ok(dir) = regia_core::brand::env_var("SANDWET_OUT") {
        return Ok(PathBuf::from(dir));
    }
    for arg in std::env::args().skip(1) {
        if arg != "--gpu" {
            return Ok(PathBuf::from(arg));
        }
    }
    Err("pass SANDWET_OUT or a directory".into())
}

fn gpu_dispatch() -> Result<String, String> {
    use wgpu::util::DeviceExt;

    let kind = ProofKind::WetBand;
    let count = PROOF_W * PROOF_H;
    let mut inputs = Vec::with_capacity(count as usize * 6);
    for py in 0..PROOF_H {
        for px in 0..PROOF_W {
            inputs.extend(proof_texel_inputs(kind, px, py));
        }
    }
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
            label: Some("sand wet proof"),
            required_limits: adapter.limits(),
            required_features: wgpu::Features::empty(),
            ..Default::default()
        },
    )
    .map_err(|err| err.to_string())?;
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("sand_wet.wgsl"),
        source: regia_render::wgsl_source(SAND_WET_WGSL),
    });
    let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some("sand wet proof"),
        layout: None,
        module: &module,
        entry_point: Some("sand_wet_main"),
        compilation_options: wgpu::PipelineCompilationOptions::default(),
        cache: None,
    });
    let in_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("sand wet in"),
        contents: bytemuck::cast_slice(&inputs),
        usage: wgpu::BufferUsages::STORAGE,
    });
    let out_size = u64::from(count) * 16;
    let out_buf = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("sand wet out"),
        size: out_size,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
        mapped_at_creation: false,
    });
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("sand wet readback"),
        size: out_size,
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("sand wet"),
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
        ],
    });
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("sand wet"),
    });
    {
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("sand wet"),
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
    let cpu = proof_texel_albedo(kind, 0, 0);
    let compared = if pixels.len() < 4 {
        Err("gpu readback was short".into())
    } else {
        let mut mismatch = None;
        for (i, (gpu, cpu_c)) in pixels[..3].iter().zip(cpu).enumerate() {
            let gap = (*gpu - cpu_c).abs();
            if gap > 1.0e-3 {
                mismatch = Some(format!("texel 0 channel {i} gpu {gpu} cpu {cpu_c} (gap {gap})"));
                break;
            }
        }
        match mismatch {
            Some(text) => Err(text),
            None => Ok(()),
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
