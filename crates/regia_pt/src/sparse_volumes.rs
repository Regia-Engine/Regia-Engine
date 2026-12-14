// SPDX-License-Identifier: MPL-2.0
//! Independent GPU ratio-tracking transmittance reference for sparse volumes (ADR-11222).
//! Uses the runtime field's sample values, with a separate dense interpolator and random free
//! flights. Novák et al., Residual ratio tracking (2014), and Monte Carlo methods for volumetric
//! light transport (2018); PCG RXS-M-XS, O'Neill (2014). Original code, no port.
use crate::PtError;
use regia_core::math::Vec3;
use regia_render::sparse_volumes::{SparseVolume, VolumeLighting, VolumeRay};
use regia_render::{RenderDevice, TrackedDevice};
use wgpu::util::DeviceExt;

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct ReferenceParams {
    dims: [u32; 4],
    origin: [f32; 4],
    ray: [f32; 4],
    settings: [u32; 4],
    extinction: [f32; 4],
    toward_sun: [f32; 4],
    sun_rgb: [f32; 4],
    albedo: [f32; 4],
}

/// Traces a beam through the exact runtime trilinear field, returning mean transmittance.
/// `samples` is 1..1,048,576; `seed` makes every ray's random sequence repeatable.
///
/// # Errors
/// Invalid ray, sample count, optical depth above 1024, GPU failure or failed readback.
#[tracing::instrument(skip_all)]
pub fn trace_transmittance(
    device: &RenderDevice,
    field: &SparseVolume,
    origin: Vec3,
    direction: Vec3,
    limit: f32,
    samples: u32,
    seed: u32,
) -> Result<f32, PtError> {
    Ok(trace_transport(
        device,
        field,
        VolumeRay {
            origin,
            direction,
            limit,
        },
        samples,
        seed,
        None,
    )?
    .transmittance)
}

/// Transmittance and direct single-scatter AOV of the GPU reference. Emission is excluded.
#[derive(Debug, Clone, Copy)]
pub struct VolumeReference {
    /// Mean ratio-tracked beam transmittance.
    pub transmittance: f32,
    /// Mean direct singly scattered sun radiance.
    pub inscatter: [f32; 3],
}

/// Delta tracking of the first real scattering event, with ratio tracking toward the sun.
///
/// # Errors
/// Invalid ray, light, sample count, optical depth above 1024, or failed GPU readback.
#[tracing::instrument(skip_all)]
pub fn trace_sun(
    device: &RenderDevice,
    field: &SparseVolume,
    ray: VolumeRay,
    samples: u32,
    seed: u32,
    light: VolumeLighting,
) -> Result<VolumeReference, PtError> {
    if !light.toward_sun.is_finite()
        || light.toward_sun.normalize_or_zero() == Vec3::ZERO
        || !light.asymmetry.is_finite()
        || light
            .sun_rgb
            .iter()
            .chain(&light.albedo)
            .any(|v| !v.is_finite() || *v < 0.0)
    {
        return Err(PtError::Scene("sparse reference: invalid light".into()));
    }
    trace_transport(device, field, ray, samples, seed, Some(light))
}

fn trace_transport(
    device: &RenderDevice,
    field: &SparseVolume,
    ray: VolumeRay,
    samples: u32,
    seed: u32,
    light: Option<VolumeLighting>,
) -> Result<VolumeReference, PtError> {
    let VolumeRay {
        origin,
        direction,
        limit,
    } = ray;
    let dir = direction.normalize_or_zero();
    if !origin.is_finite()
        || !dir.is_finite()
        || dir == Vec3::ZERO
        || !limit.is_finite()
        || limit <= 0.0
        || !(1..=1_048_576).contains(&samples)
    {
        return Err(PtError::Scene(
            "sparse reference: invalid ray or sample count".into(),
        ));
    }
    let dims = field.dimensions();
    let mut dense = Vec::with_capacity(dims.into_iter().map(|d| d as usize).product());
    let mut majorant = 0.0f32;
    for z in 0..dims[2] {
        for y in 0..dims[1] {
            for x in 0..dims[0] {
                let rho = field.sample(Vec3::new(x as f32, y as f32, z as f32))[0];
                majorant = majorant.max(rho);
                dense.push(rho);
            }
        }
    }
    let shadow_limit = Vec3::from_array(dims.map(|d| d as f32)).length() * field.voxel_size() * 2.0;
    if majorant * limit.max(shadow_limit) > 1024.0 {
        return Err(PtError::Scene(
            "sparse reference: majorant optical depth exceeds 1024".into(),
        ));
    }
    let o = (origin - field.origin()) / field.voxel_size();
    let d = dir / field.voxel_size();
    let toward_sun = light.map_or(Vec3::Y, |l| l.toward_sun.normalize_or_zero());
    let sun_rgb = light.map_or([0.0; 3], |l| l.sun_rgb);
    let albedo = light.map_or([0.0; 3], |l| l.albedo.map(|v| v.clamp(0.0, 1.0)));
    let params = ReferenceParams {
        dims: [dims[0], dims[1], dims[2], 0],
        origin: [o.x, o.y, o.z, 0.0],
        ray: [d.x, d.y, d.z, limit],
        settings: [samples, seed, u32::from(light.is_some()), 0],
        extinction: [majorant, field.voxel_size(), shadow_limit, 0.0],
        toward_sun: [
            toward_sun.x,
            toward_sun.y,
            toward_sun.z,
            light.map_or(0.0, |l| l.asymmetry.clamp(-0.99, 0.99)),
        ],
        sun_rgb: [sun_rgb[0], sun_rgb[1], sun_rgb[2], 0.0],
        albedo: [albedo[0], albedo[1], albedo[2], 0.0],
    };
    let d = &device.device;
    let uniform = d.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("sparse PT reference params"),
        contents: bytemuck::bytes_of(&params),
        usage: wgpu::BufferUsages::UNIFORM,
    });
    let field = d.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("sparse PT reference field"),
        contents: bytemuck::cast_slice(&dense),
        usage: wgpu::BufferUsages::STORAGE,
    });
    let bytes = u64::from(samples) * 16;
    let output = d.create_buffer(&wgpu::BufferDescriptor {
        label: Some("sparse PT transmittance"),
        size: bytes,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
        mapped_at_creation: false,
    });
    let readback = d.create_buffer(&wgpu::BufferDescriptor {
        label: Some("sparse PT readback"),
        size: bytes,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let shader = d.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("sparse PT reference"),
        source: wgpu::ShaderSource::Wgsl(include_str!("sparse_volumes/reference.wgsl").into()),
    });
    let pipeline = TrackedDevice::observe(d).create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some("sparse PT reference"),
        layout: None,
        module: &shader,
        entry_point: Some("trace"),
        compilation_options: Default::default(),
        cache: None,
    });
    let group = d.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("sparse PT reference"),
        layout: &pipeline.get_bind_group_layout(0),
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: field.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: output.as_entire_binding(),
            },
        ],
    });
    let mut encoder = d.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("sparse PT reference"),
    });
    {
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("sparse PT reference"),
            timestamp_writes: None,
        });
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.dispatch_workgroups(samples.div_ceil(64), 1, 1);
    }
    encoder.copy_buffer_to_buffer(&output, 0, &readback, 0, bytes);
    device.queue.submit([encoder.finish()]);
    let (tx, rx) = std::sync::mpsc::channel();
    readback.slice(..).map_async(wgpu::MapMode::Read, move |r| {
        let _ = tx.send(r);
    });
    d.poll(wgpu::PollType::wait_indefinitely())
        .map_err(|e| PtError::Gpu(e.to_string()))?;
    rx.recv()
        .map_err(|e| PtError::Gpu(e.to_string()))?
        .map_err(|e| PtError::Gpu(e.to_string()))?;
    let mapped = readback
        .slice(..)
        .get_mapped_range()
        .map_err(|e| PtError::Gpu(e.to_string()))?;
    let mut sum = [0.0f64; 4];
    for sample in bytemuck::cast_slice::<u8, [f32; 4]>(&mapped) {
        for (sum, value) in sum.iter_mut().zip(sample) {
            *sum += f64::from(*value);
        }
    }
    let mean = sum.map(|v| (v / f64::from(samples)) as f32);
    drop(mapped);
    readback.unmap();
    Ok(VolumeReference {
        transmittance: mean[0],
        inscatter: [mean[1], mean[2], mean[3]],
    })
}

pub(crate) fn contract_rows() -> Vec<regia_render::ContractRow> {
    vec![regia_render::contract_row!(
        "reference.wgsl",
        "ReferenceParams",
        ReferenceParams {
            dims,
            origin,
            ray,
            settings,
            extinction,
            toward_sun,
            sun_rgb,
            albedo
        }
    )]
}
