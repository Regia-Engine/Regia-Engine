// SPDX-License-Identifier: MPL-2.0
//! wgpu compute backend for tier-1 GPU physics: SoA buffers, integrate pass, and sleep pass
//! (spec 146 § 3, § 4 items 1 and 5, ADR-15690).
//!
//! All pipelines stay inside WebGPU baseline limits:
//! - `f32` and `u32` only (no 64-bit integers, no 64-bit atomics, no required subgroups).
//! - At most 8 storage buffers per compute stage (`integrate` uses 8, `sleep` uses 4).
//! - Workgroup size 64 (`<= 256` invocations, 0 bytes of workgroup shared memory).

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;

use regia_render::RenderDevice;
use regia_vfx::GpuTimer;

use crate::error::GpuPhysicsError;
use crate::layout::{
    AABB_STRIDE, ANGULAR_VELOCITY_STRIDE, CONVEX_VERTEX_STRIDE, DYNAMICS_STRIDE, FLAGS_STRIDE, GpuAabb,
    GpuFlags, GpuInvMassInertia, GpuQuat, GpuShapeRecord, GpuSleep, GpuVec4, INV_MASS_INERTIA_STRIDE,
    LINEAR_VELOCITY_STRIDE, ORIENTATION_STRIDE, POSITION_STRIDE, SHAPE_STRIDE, SLEEP_STRIDE, SoaHostBuffers,
};
use crate::oracle::IntegrateStepParams;
use crate::picker::{AdapterProbe, ShaderPipelineVariant};

const WORKGROUP_SIZE: u32 = 64;
/// Largest per-body storage buffer stride (`GpuDynamics`, 48 bytes), which bounds `max_bodies`.
const MAX_PER_BODY_STORAGE_STRIDE: u64 = DYNAMICS_STRIDE as u64;
/// Monotonic id assigned to each newly allocated [`GpuBodyBuffers`] so downstream pipelines detect
/// buffer reallocation and rebuild bind groups cleanly.
static NEXT_BODY_BUFFER_ID: AtomicU64 = AtomicU64::new(1);

/// Optional storage-buffer and body-count budget overrides for testing or platform caps.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GpuBudget {
    /// Optional cap on any single storage buffer binding in bytes (clamped to device limits).
    pub max_storage_buffer_bytes: Option<u64>,
    /// Optional explicit body count cap.
    pub max_bodies: Option<u32>,
}

/// Source of timing measurements returned by [`GpuPhysicsDevice::dispatch_frame_timed`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimingSource {
    /// Hardware or ICD GPU compute-pass timestamp queries.
    GpuTimestamp,
    /// Host wall clock around submit + poll when timestamp queries are unsupported.
    CpuElapsed,
}

/// Per-stage milliseconds for one integrate + sleep frame (readback excluded).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CoreStepTimes {
    /// Total integrate pass time across all substeps in milliseconds.
    pub integrate_ms: f32,
    /// Sleep pass time after the last substep in milliseconds.
    pub sleep_ms: f32,
    /// Clock that produced these times.
    pub source: TimingSource,
}

/// Full readback of the GPU SoA buffers for tests and diagnostics (never used on the draw path).
#[derive(Clone, Debug, Default)]
pub struct SoaReadback {
    /// World center-of-mass positions (`[x, y, z, 0]`).
    pub position: Vec<GpuVec4>,
    /// Raw byte length read back from `position`.
    pub position_bytes: usize,
    /// Body-to-world unit quaternions (`[x, y, z, w]`).
    pub orientation: Vec<GpuQuat>,
    /// Raw byte length read back from `orientation`.
    pub orientation_bytes: usize,
    /// World linear velocities (`[vx, vy, vz, 0]`).
    pub linear_velocity: Vec<GpuVec4>,
    /// Raw byte length read back from `linear_velocity`.
    pub linear_velocity_bytes: usize,
    /// Body-frame angular velocities (`[wx, wy, wz, 0]`).
    pub angular_velocity: Vec<GpuVec4>,
    /// Raw byte length read back from `angular_velocity`.
    pub angular_velocity_bytes: usize,
    /// Inverse mass and diagonal body-frame inverse inertia.
    pub inv_mass_inertia: Vec<GpuInvMassInertia>,
    /// Raw byte length read back from `inv_mass_inertia`.
    pub inv_mass_inertia_bytes: usize,
    /// Flags (`body_type`, `shape_kind`, `sleep_state`, `color_hint`).
    pub flags: Vec<GpuFlags>,
    /// Raw byte length read back from `flags`.
    pub flags_bytes: usize,
    /// Shape parameter records.
    pub shape: Vec<GpuShapeRecord>,
    /// Raw byte length read back from `shape`.
    pub shape_bytes: usize,
    /// World AABBs (32-byte stride).
    pub aabb: Vec<GpuAabb>,
    /// Raw byte length read back from `aabb`.
    pub aabb_bytes: usize,
    /// Per-slot sleep records.
    pub sleep: Vec<GpuSleep>,
    /// Per-slot integrate move counters (0 for skipped kinematic or sleeping slots).
    pub move_counts: Vec<u32>,
    /// Convex vertex heap entries.
    pub convex_vertices: Vec<GpuVec4>,
    /// Raw byte length read back from `convex_vertices`.
    pub convex_vertices_bytes: usize,
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct IntegrateUniform {
    body_count: u32,
    h: f32,
    inv_dt: f32,
    max_linear_speed: f32,
    gravity: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct SleepUniform {
    body_count: u32,
    dt: f32,
    time_to_sleep: f32,
    world_enable_sleep: u32,
}

const _: () = {
    assert!(core::mem::size_of::<IntegrateUniform>() == 32);
    assert!(core::mem::size_of::<SleepUniform>() == 16);
};

/// The Rust side of each struct the integrate and sleep shaders bind.
#[cfg(test)]
pub(crate) fn contract_rows() -> Vec<regia_render::ContractRow> {
    use crate::layout::{GpuDynamics, GpuSleep};
    use regia_render::contract_row;
    vec![
        contract_row!(
            "integrate.wgsl",
            "IntegrateParams",
            IntegrateUniform {
                body_count,
                h,
                inv_dt,
                max_linear_speed,
                gravity
            }
        ),
        contract_row!(
            "integrate.wgsl,post_solve.wgsl",
            "GpuDynamics",
            GpuDynamics {
                force_gravity_scale,
                torque_linear_damping,
                angular_damping_extra
            }
        ),
        contract_row!(
            "sleep.wgsl",
            "SleepParams",
            SleepUniform {
                body_count,
                dt,
                time_to_sleep,
                world_enable_sleep
            }
        ),
        contract_row!(
            "sleep.wgsl",
            "GpuSleep",
            GpuSleep {
                threshold,
                time,
                wake_flags,
                enable_sleep,
                max_extent
            }
        ),
    ]
}

/// GPU-resident SoA body buffers for one tier-1 simulation.
pub struct GpuBodyBuffers {
    buffer_id: u64,
    body_capacity: u32,
    convex_capacity: u32,
    position: wgpu::Buffer,
    orientation: wgpu::Buffer,
    linear_velocity: wgpu::Buffer,
    angular_velocity: wgpu::Buffer,
    inv_mass_inertia: wgpu::Buffer,
    flags: wgpu::Buffer,
    shape: wgpu::Buffer,
    aabb: wgpu::Buffer,
    convex_vertices: wgpu::Buffer,
    dynamics: wgpu::Buffer,
    sleep: wgpu::Buffer,
    move_counts: wgpu::Buffer,
    integrate_params: wgpu::Buffer,
    sleep_params: wgpu::Buffer,
    integrate_bind: wgpu::BindGroup,
    sleep_bind: wgpu::BindGroup,
}

impl GpuBodyBuffers {
    /// Monotonic identifier unique to this allocation (changes on resize/reallocation).
    #[must_use]
    pub const fn buffer_id(&self) -> u64 {
        self.buffer_id
    }

    /// Allocated body slot capacity.
    #[must_use]
    pub const fn body_capacity(&self) -> u32 {
        self.body_capacity
    }

    /// Allocated convex vertex heap capacity.
    #[must_use]
    pub const fn convex_capacity(&self) -> u32 {
        self.convex_capacity
    }

    /// World center-of-mass position storage buffer (16-byte stride).
    #[must_use]
    pub const fn position(&self) -> &wgpu::Buffer {
        &self.position
    }

    /// Body-to-world unit quaternion storage buffer (16-byte stride).
    #[must_use]
    pub const fn orientation(&self) -> &wgpu::Buffer {
        &self.orientation
    }

    /// World linear velocity storage buffer (16-byte stride).
    #[must_use]
    pub const fn linear_velocity(&self) -> &wgpu::Buffer {
        &self.linear_velocity
    }

    /// Body-frame angular velocity storage buffer (16-byte stride).
    #[must_use]
    pub const fn angular_velocity(&self) -> &wgpu::Buffer {
        &self.angular_velocity
    }

    /// Inverse mass and diagonal body-frame inverse inertia storage buffer (16-byte stride).
    #[must_use]
    pub const fn inv_mass_inertia(&self) -> &wgpu::Buffer {
        &self.inv_mass_inertia
    }

    /// Body/shape/sleep/color flags storage buffer (16-byte stride).
    #[must_use]
    pub const fn flags(&self) -> &wgpu::Buffer {
        &self.flags
    }

    /// Shape parameter storage buffer (16-byte stride).
    #[must_use]
    pub const fn shape(&self) -> &wgpu::Buffer {
        &self.shape
    }

    /// World AABB storage buffer (32-byte stride).
    #[must_use]
    pub const fn aabb(&self) -> &wgpu::Buffer {
        &self.aabb
    }

    /// Convex hull vertex heap storage buffer (16-byte stride).
    #[must_use]
    pub const fn convex_vertices(&self) -> &wgpu::Buffer {
        &self.convex_vertices
    }

    /// Per-slot force, torque, damping, and motion-lock storage buffer (48-byte stride).
    #[must_use]
    pub const fn dynamics(&self) -> &wgpu::Buffer {
        &self.dynamics
    }

    /// Per-slot sleep threshold, time, wake flags, and extent storage buffer (32-byte stride).
    #[must_use]
    pub const fn sleep(&self) -> &wgpu::Buffer {
        &self.sleep
    }

    /// Per-slot integrate move counter storage buffer (4-byte stride).
    #[must_use]
    pub const fn move_counts(&self) -> &wgpu::Buffer {
        &self.move_counts
    }
}

/// Compact pose and velocity readback used only during a GPU → CPU mode transition (spec 146 § 7).
#[derive(Clone, Debug, Default)]
pub struct PoseVelocityReadback {
    /// World center-of-mass positions (`[x, y, z, 0]`).
    pub position: Vec<GpuVec4>,
    /// Body-to-world unit quaternions (`[x, y, z, w]`).
    pub orientation: Vec<GpuQuat>,
    /// World linear velocities (`[vx, vy, vz, 0]`).
    pub linear_velocity: Vec<GpuVec4>,
    /// Body-frame angular velocities (`[wx, wy, wz, 0]`).
    pub angular_velocity: Vec<GpuVec4>,
}

/// Headless wgpu compute device and compiled integrate + sleep pipelines.
pub struct GpuPhysicsDevice {
    render: RenderDevice,
    probe: AdapterProbe,
    bound_pipeline: ShaderPipelineVariant,
    integrate_layout: wgpu::BindGroupLayout,
    sleep_layout: wgpu::BindGroupLayout,
    integrate_pipe: wgpu::ComputePipeline,
    sleep_pipe: wgpu::ComputePipeline,
    timer: Option<GpuTimer>,
    timing: TimingSource,
    storage_budget_bytes: u64,
    max_bodies_cap: u32,
    max_convex_vertices_cap: u32,
    max_workgroups_x: u32,
    buffer_creations: Arc<AtomicU64>,
    pose_readback_copies: Arc<AtomicU64>,
}

impl GpuPhysicsDevice {
    /// Open a headless compute device with default limits.
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::ComputeUnavailable`] if no device opens or pipelines fail to compile.
    pub fn open() -> Result<Self, GpuPhysicsError> {
        Self::open_with_budget(GpuBudget::default())
    }

    /// Open a headless compute device with optional storage/body budget caps.
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::ComputeUnavailable`] if device or pipeline creation fails.
    pub fn open_with_budget(budget: GpuBudget) -> Result<Self, GpuPhysicsError> {
        let render = RenderDevice::headless().map_err(|_| GpuPhysicsError::ComputeUnavailable)?;
        Self::from_render_device(render, budget)
    }

    /// Build a tier-1 GPU physics device sharing an existing [`RenderDevice`] so GPU pose buffers
    /// bind directly into `regia_render` without cross-device copies or CPU readback.
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::ComputeUnavailable`] if the device fails baseline compute limits
    /// or pipeline compilation fails.
    pub fn from_render_device(render: RenderDevice, budget: GpuBudget) -> Result<Self, GpuPhysicsError> {
        let probe = AdapterProbe::from_wgpu(&render.adapter, &render.device);
        let device = &render.device;
        let limits = device.limits();
        if limits.max_storage_buffers_per_shader_stage < 8
            || limits.max_compute_invocations_per_workgroup < WORKGROUP_SIZE
            || limits.max_compute_workgroups_per_dimension == 0
        {
            return Err(GpuPhysicsError::ComputeUnavailable);
        }

        let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let integrate_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("phys_gpu integrate"),
            source: wgpu::ShaderSource::Wgsl(include_str!("integrate.wgsl").into()),
        });
        let sleep_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("phys_gpu sleep"),
            source: wgpu::ShaderSource::Wgsl(include_str!("sleep.wgsl").into()),
        });

        let integrate_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("phys_gpu integrate bindings"),
            entries: &[
                uniform_entry(0),
                storage_entry(1, false),
                storage_entry(2, false),
                storage_entry(3, false),
                storage_entry(4, false),
                storage_entry(5, true),
                storage_entry(6, true),
                storage_entry(7, true),
                storage_entry(8, false),
            ],
        });
        let integrate_pipe_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("phys_gpu integrate layout"),
            bind_group_layouts: &[Some(&integrate_layout)],
            immediate_size: 0,
        });
        let integrate_pipe = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("phys_gpu integrate"),
            layout: Some(&integrate_pipe_layout),
            module: &integrate_module,
            entry_point: Some("integrate"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            cache: None,
        });

        let sleep_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("phys_gpu sleep bindings"),
            entries: &[
                uniform_entry(0),
                storage_entry(1, true),
                storage_entry(2, true),
                storage_entry(3, false),
                storage_entry(4, false),
            ],
        });
        let sleep_pipe_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("phys_gpu sleep layout"),
            bind_group_layouts: &[Some(&sleep_layout)],
            immediate_size: 0,
        });
        let sleep_pipe = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("phys_gpu sleep"),
            layout: Some(&sleep_pipe_layout),
            module: &sleep_module,
            entry_point: Some("sleep_pass"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            cache: None,
        });
        pop_validation_scope(scope)?;

        let device_storage_limit = limits.max_storage_buffer_binding_size.min(limits.max_buffer_size);
        let storage_budget_bytes = budget
            .max_storage_buffer_bytes
            .map_or(device_storage_limit, |cap| cap.min(device_storage_limit));
        let max_by_storage =
            u32::try_from(storage_budget_bytes / MAX_PER_BODY_STORAGE_STRIDE).unwrap_or(u32::MAX);
        let max_by_dispatch = limits
            .max_compute_workgroups_per_dimension
            .saturating_mul(WORKGROUP_SIZE);
        let mut max_bodies_cap = max_by_storage.min(max_by_dispatch);
        if let Some(explicit_cap) = budget.max_bodies {
            max_bodies_cap = max_bodies_cap.min(explicit_cap);
        }
        let max_convex_vertices_cap =
            u32::try_from(storage_budget_bytes / (CONVEX_VERTEX_STRIDE as u64)).unwrap_or(u32::MAX);

        let timer = if device.features().contains(wgpu::Features::TIMESTAMP_QUERY) {
            GpuTimer::new(device, 4)
        } else {
            None
        };
        let timing = if timer.is_some() {
            TimingSource::GpuTimestamp
        } else {
            TimingSource::CpuElapsed
        };

        Ok(Self {
            render,
            probe,
            bound_pipeline: ShaderPipelineVariant::Baseline,
            integrate_layout,
            sleep_layout,
            integrate_pipe,
            sleep_pipe,
            timer,
            timing,
            storage_budget_bytes,
            max_bodies_cap,
            max_convex_vertices_cap,
            max_workgroups_x: limits.max_compute_workgroups_per_dimension,
            buffer_creations: Arc::new(AtomicU64::new(0)),
            pose_readback_copies: Arc::new(AtomicU64::new(0)),
        })
    }

    /// Underlying [`RenderDevice`] shared with `regia_render` for zero-readback pose binding.
    #[must_use]
    pub const fn render_device(&self) -> &RenderDevice {
        &self.render
    }

    /// Hardware and driver capability snapshot probed from this device.
    #[must_use]
    pub const fn adapter_probe(&self) -> &AdapterProbe {
        &self.probe
    }

    /// Pipeline permutation bound by this device (`Baseline` for WebGPU baseline tier-1 shaders).
    #[must_use]
    pub const fn bound_pipeline_variant(&self) -> ShaderPipelineVariant {
        self.bound_pipeline
    }

    /// Shared atomic counter incremented on every GPU→CPU pose/SoA staging readback copy.
    #[must_use]
    pub fn pose_readback_counter(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.pose_readback_copies)
    }

    /// Total GPU→CPU pose/SoA readback copies performed by this device (always `0` on steady draw).
    #[must_use]
    pub fn pose_readback_copies(&self) -> u64 {
        self.pose_readback_copies.load(Ordering::Relaxed)
    }

    /// Adapter name, backend, device type, and driver string from wgpu.
    #[must_use]
    pub fn adapter_line(&self) -> String {
        let info = self.render.adapter.get_info();
        format!(
            "{} backend={:?} type={:?} driver={} {}",
            info.name, info.backend, info.device_type, info.driver, info.driver_info
        )
    }

    /// Adapter selection diagnostic string (`REGIA_GPU_INDEX` / `REGIA_GPU_NAME`).
    #[must_use]
    pub fn selection_line(&self) -> String {
        format!("{:?}", self.render.adapter_selection())
    }

    /// Timing source available on this device.
    #[must_use]
    pub const fn timing_source(&self) -> TimingSource {
        self.timing
    }

    /// Returns `true` when the opened adapter is a CPU/software rasterizer (such as lavapipe).
    #[must_use]
    pub fn is_software_adapter(&self) -> bool {
        let info = self.render.adapter.get_info();
        info.device_type == wgpu::DeviceType::Cpu
            || info.name.to_ascii_lowercase().contains("llvmpipe")
            || info.name.to_ascii_lowercase().contains("lavapipe")
    }

    /// Effective maximum number of bodies allowed by the device and configured storage budget.
    #[must_use]
    pub const fn max_bodies_cap(&self) -> u32 {
        self.max_bodies_cap
    }

    /// Effective maximum convex vertices allowed by the storage-buffer budget.
    #[must_use]
    pub const fn max_convex_vertices_cap(&self) -> u32 {
        self.max_convex_vertices_cap
    }

    /// Effective storage-buffer binding budget in bytes.
    #[must_use]
    pub const fn storage_buffer_budget(&self) -> u64 {
        self.storage_budget_bytes
    }

    /// Shared atomic counter incremented on every GPU buffer created by this device.
    #[must_use]
    pub fn buffer_creation_counter(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.buffer_creations)
    }

    /// Allocate GPU SoA buffers for up to `capacity` bodies and `convex_cap` convex vertices.
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::BodyCap`] if the request exceeds device or budget limits or if
    /// buffer allocation fails out of memory.
    pub fn allocate_buffers(
        &self,
        capacity: u32,
        convex_cap: u32,
    ) -> Result<GpuBodyBuffers, GpuPhysicsError> {
        if capacity > self.max_bodies_cap || convex_cap > self.max_convex_vertices_cap {
            return Err(GpuPhysicsError::BodyCap);
        }
        let slots = capacity.max(1);
        let convex_slots = convex_cap.max(1);
        let checks = [
            u64::from(slots) * (POSITION_STRIDE as u64),
            u64::from(slots) * (AABB_STRIDE as u64),
            u64::from(slots) * (DYNAMICS_STRIDE as u64),
            u64::from(slots) * (SLEEP_STRIDE as u64),
            u64::from(convex_slots) * (CONVEX_VERTEX_STRIDE as u64),
        ];
        if checks.iter().any(|&bytes| bytes > self.storage_budget_bytes) {
            return Err(GpuPhysicsError::BodyCap);
        }
        if workgroups(slots) > self.max_workgroups_x {
            return Err(GpuPhysicsError::BodyCap);
        }

        let device = &self.render.device;
        let oom_scope = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
        let val_scope = device.push_error_scope(wgpu::ErrorFilter::Validation);

        let usage = wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::COPY_SRC;
        let position = self.create_buffer(
            "phys_gpu position",
            u64::from(slots) * (POSITION_STRIDE as u64),
            usage,
        );
        let orientation = self.create_buffer(
            "phys_gpu orientation",
            u64::from(slots) * (ORIENTATION_STRIDE as u64),
            usage,
        );
        let linear_velocity = self.create_buffer(
            "phys_gpu linear_velocity",
            u64::from(slots) * (LINEAR_VELOCITY_STRIDE as u64),
            usage,
        );
        let angular_velocity = self.create_buffer(
            "phys_gpu angular_velocity",
            u64::from(slots) * (ANGULAR_VELOCITY_STRIDE as u64),
            usage,
        );
        let inv_mass_inertia = self.create_buffer(
            "phys_gpu inv_mass_inertia",
            u64::from(slots) * (INV_MASS_INERTIA_STRIDE as u64),
            usage,
        );
        let flags = self.create_buffer("phys_gpu flags", u64::from(slots) * (FLAGS_STRIDE as u64), usage);
        let shape = self.create_buffer("phys_gpu shape", u64::from(slots) * (SHAPE_STRIDE as u64), usage);
        let aabb = self.create_buffer("phys_gpu aabb", u64::from(slots) * (AABB_STRIDE as u64), usage);
        let convex_vertices = self.create_buffer(
            "phys_gpu convex_vertices",
            u64::from(convex_slots) * (CONVEX_VERTEX_STRIDE as u64),
            usage,
        );
        let dynamics = self.create_buffer(
            "phys_gpu dynamics",
            u64::from(slots) * (DYNAMICS_STRIDE as u64),
            usage,
        );
        let sleep = self.create_buffer("phys_gpu sleep", u64::from(slots) * (SLEEP_STRIDE as u64), usage);
        let move_counts = self.create_buffer("phys_gpu move_counts", (u64::from(slots) * 4).max(16), usage);
        let uniform_usage = wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST;
        let integrate_params = self.create_buffer(
            "phys_gpu integrate_params",
            core::mem::size_of::<IntegrateUniform>() as u64,
            uniform_usage,
        );
        let sleep_params = self.create_buffer(
            "phys_gpu sleep_params",
            core::mem::size_of::<SleepUniform>() as u64,
            uniform_usage,
        );

        let integrate_bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("phys_gpu integrate bind"),
            layout: &self.integrate_layout,
            entries: &[
                bind(0, &integrate_params),
                bind(1, &position),
                bind(2, &orientation),
                bind(3, &linear_velocity),
                bind(4, &angular_velocity),
                bind(5, &inv_mass_inertia),
                bind(6, &flags),
                bind(7, &dynamics),
                bind(8, &move_counts),
            ],
        });
        let sleep_bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("phys_gpu sleep bind"),
            layout: &self.sleep_layout,
            entries: &[
                bind(0, &sleep_params),
                bind(1, &linear_velocity),
                bind(2, &angular_velocity),
                bind(3, &flags),
                bind(4, &sleep),
            ],
        });

        let val_err = regia_core::tasks::block_on(val_scope.pop());
        let oom_err = regia_core::tasks::block_on(oom_scope.pop());
        if oom_err.is_some() || val_err.is_some() {
            return Err(GpuPhysicsError::BodyCap);
        }

        Ok(GpuBodyBuffers {
            buffer_id: NEXT_BODY_BUFFER_ID.fetch_add(1, Ordering::Relaxed),
            body_capacity: capacity,
            convex_capacity: convex_cap,
            position,
            orientation,
            linear_velocity,
            angular_velocity,
            inv_mass_inertia,
            flags,
            shape,
            aabb,
            convex_vertices,
            dynamics,
            sleep,
            move_counts,
            integrate_params,
            sleep_params,
            integrate_bind,
            sleep_bind,
        })
    }

    /// Upload all dense SoA arrays and convex vertices from `host` into `gpu`, growing GPU buffers
    /// when needed within the storage-buffer cap.
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::BodyCap`] if resizing exceeds device or budget limits.
    pub fn upload_all(&self, host: &SoaHostBuffers, gpu: &mut GpuBodyBuffers) -> Result<(), GpuPhysicsError> {
        let count = u32::try_from(host.len()).map_err(|_| GpuPhysicsError::BodyCap)?;
        let convex_count = u32::try_from(host.convex_vertex_count()).map_err(|_| GpuPhysicsError::BodyCap)?;
        if count > gpu.body_capacity || convex_count > gpu.convex_capacity {
            let new_body_cap = count.max(gpu.body_capacity);
            let new_convex_cap = convex_count.max(gpu.convex_capacity);
            *gpu = self.allocate_buffers(new_body_cap, new_convex_cap)?;
        }
        if count == 0 {
            return Ok(());
        }
        let queue = &self.render.queue;
        queue.write_buffer(&gpu.position, 0, bytemuck::cast_slice(&host.position));
        queue.write_buffer(&gpu.orientation, 0, bytemuck::cast_slice(&host.orientation));
        queue.write_buffer(
            &gpu.linear_velocity,
            0,
            bytemuck::cast_slice(&host.linear_velocity),
        );
        queue.write_buffer(
            &gpu.angular_velocity,
            0,
            bytemuck::cast_slice(&host.angular_velocity),
        );
        queue.write_buffer(
            &gpu.inv_mass_inertia,
            0,
            bytemuck::cast_slice(&host.inv_mass_inertia),
        );
        queue.write_buffer(&gpu.flags, 0, bytemuck::cast_slice(&host.flags));
        queue.write_buffer(&gpu.shape, 0, bytemuck::cast_slice(&host.shape));
        queue.write_buffer(&gpu.aabb, 0, bytemuck::cast_slice(&host.aabb));
        queue.write_buffer(&gpu.dynamics, 0, bytemuck::cast_slice(&host.dynamics));
        queue.write_buffer(&gpu.sleep, 0, bytemuck::cast_slice(&host.sleep));
        let zeros = vec![0u32; count as usize];
        queue.write_buffer(&gpu.move_counts, 0, bytemuck::cast_slice(&zeros));
        if !host.convex_vertices.is_empty() {
            queue.write_buffer(
                &gpu.convex_vertices,
                0,
                bytemuck::cast_slice(&host.convex_vertices),
            );
        }
        Ok(())
    }

    /// Upload only CPU-computed positions and orientations (`CPU → GPU`, zero GPU→CPU readback)
    /// so CPU fallback bodies render through the same instanced draw path.
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::BodyCap`] if buffer growth exceeds device limits.
    pub fn upload_poses_only(
        &self,
        host: &SoaHostBuffers,
        gpu: &mut GpuBodyBuffers,
    ) -> Result<(), GpuPhysicsError> {
        let count = u32::try_from(host.len()).map_err(|_| GpuPhysicsError::BodyCap)?;
        let convex_count = u32::try_from(host.convex_vertex_count()).map_err(|_| GpuPhysicsError::BodyCap)?;
        if count > gpu.body_capacity || convex_count > gpu.convex_capacity {
            let new_body_cap = count.max(gpu.body_capacity);
            let new_convex_cap = convex_count.max(gpu.convex_capacity);
            *gpu = self.allocate_buffers(new_body_cap, new_convex_cap)?;
        }
        if count == 0 {
            return Ok(());
        }
        let queue = &self.render.queue;
        queue.write_buffer(&gpu.position, 0, bytemuck::cast_slice(&host.position));
        queue.write_buffer(&gpu.orientation, 0, bytemuck::cast_slice(&host.orientation));
        Ok(())
    }

    /// Overwrites a single slot's GPU linear velocity without modifying the CPU core body.
    pub fn write_slot_linear_velocity(&self, gpu: &GpuBodyBuffers, slot: u32, velocity: [f32; 3]) {
        if slot >= gpu.body_capacity {
            return;
        }
        let offset = u64::from(slot) * (LINEAR_VELOCITY_STRIDE as u64);
        let value = GpuVec4::from_xyz(velocity);
        self.render
            .queue
            .write_buffer(&gpu.linear_velocity, offset, bytemuck::bytes_of(&value));
    }

    /// Read back only poses and velocities for a GPU → CPU mode transition (spec 146 § 7).
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::ComputeUnavailable`] if mapping or copy fails.
    pub fn readback_poses_and_velocities(
        &self,
        gpu: &GpuBodyBuffers,
        active_count: u32,
    ) -> Result<PoseVelocityReadback, GpuPhysicsError> {
        let device = &self.render.device;
        let queue = &self.render.queue;
        let n = u64::from(active_count);
        let pos_bytes = self.copy_out(device, queue, &gpu.position, n * (POSITION_STRIDE as u64))?;
        let ori_bytes = self.copy_out(device, queue, &gpu.orientation, n * (ORIENTATION_STRIDE as u64))?;
        let lin_bytes = self.copy_out(
            device,
            queue,
            &gpu.linear_velocity,
            n * (LINEAR_VELOCITY_STRIDE as u64),
        )?;
        let ang_bytes = self.copy_out(
            device,
            queue,
            &gpu.angular_velocity,
            n * (ANGULAR_VELOCITY_STRIDE as u64),
        )?;
        Ok(PoseVelocityReadback {
            position: cast_pod_vec(&pos_bytes)?,
            orientation: cast_pod_vec(&ori_bytes)?,
            linear_velocity: cast_pod_vec(&lin_bytes)?,
            angular_velocity: cast_pod_vec(&ang_bytes)?,
        })
    }

    /// Write wake flags for a single slot into the GPU `flags` and `sleep` buffers without
    /// modifying any other slot's GPU-resident pose, velocity, or sleep timer.
    pub fn upload_slot_wake_flags(
        &self,
        gpu: &GpuBodyBuffers,
        slot: u32,
        sleep_state_bits: u32,
        wake_flags: u32,
    ) {
        if slot >= gpu.body_capacity {
            return;
        }
        let flags_offset = u64::from(slot) * (FLAGS_STRIDE as u64) + 8;
        let sleep_offset = u64::from(slot) * (SLEEP_STRIDE as u64) + 8;
        self.render
            .queue
            .write_buffer(&gpu.flags, flags_offset, bytemuck::bytes_of(&sleep_state_bits));
        self.render
            .queue
            .write_buffer(&gpu.sleep, sleep_offset, bytemuck::bytes_of(&wake_flags));
    }

    /// Upload all pending wake flags from `host` without overwriting GPU poses or velocities.
    pub fn upload_wake_flags(&self, host: &SoaHostBuffers, gpu: &GpuBodyBuffers) {
        for (idx, (sleep, flags)) in host.sleep.iter().zip(host.flags.iter()).enumerate() {
            if (sleep.wake_flags != 0 || (flags.sleep_state & 6) != 0)
                && let Ok(slot) = u32::try_from(idx)
            {
                self.upload_slot_wake_flags(gpu, slot, flags.sleep_state, sleep.wake_flags);
            }
        }
    }

    /// Dispatch one integrate substep pass.
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::ComputeUnavailable`] if submission or validation fails.
    pub fn dispatch_integrate(
        &self,
        gpu: &GpuBodyBuffers,
        active_count: u32,
        params: &IntegrateStepParams,
    ) -> Result<(), GpuPhysicsError> {
        let _span = tracing::trace_span!("phys_gpu.integrate", bodies = active_count).entered();
        if active_count == 0 {
            return Ok(());
        }
        let uniform = IntegrateUniform {
            body_count: active_count,
            h: params.h,
            inv_dt: params.inv_dt,
            max_linear_speed: params.max_linear_speed,
            gravity: [params.gravity[0], params.gravity[1], params.gravity[2], 0.0],
        };
        self.render
            .queue
            .write_buffer(&gpu.integrate_params, 0, bytemuck::bytes_of(&uniform));
        let mut encoder = self
            .render
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("phys_gpu integrate encoder"),
            });
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("phys_gpu integrate"),
                timestamp_writes: None,
            });
            pass.set_pipeline(&self.integrate_pipe);
            pass.set_bind_group(0, &gpu.integrate_bind, &[]);
            pass.dispatch_workgroups(workgroups(active_count), 1, 1);
        }
        submit(&self.render.device, &self.render.queue, encoder)
    }

    /// Dispatch one sleep pass (runs after the last substep of a frame).
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::ComputeUnavailable`] if submission or validation fails.
    pub fn dispatch_sleep(
        &self,
        gpu: &GpuBodyBuffers,
        active_count: u32,
        dt: f32,
        time_to_sleep: f32,
        world_enable_sleep: bool,
    ) -> Result<(), GpuPhysicsError> {
        let _span = tracing::trace_span!("phys_gpu.sleep", bodies = active_count).entered();
        if active_count == 0 {
            return Ok(());
        }
        let uniform = SleepUniform {
            body_count: active_count,
            dt,
            time_to_sleep,
            world_enable_sleep: u32::from(world_enable_sleep),
        };
        self.render
            .queue
            .write_buffer(&gpu.sleep_params, 0, bytemuck::bytes_of(&uniform));
        let mut encoder = self
            .render
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("phys_gpu sleep encoder"),
            });
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("phys_gpu sleep"),
                timestamp_writes: None,
            });
            pass.set_pipeline(&self.sleep_pipe);
            pass.set_bind_group(0, &gpu.sleep_bind, &[]);
            pass.dispatch_workgroups(workgroups(active_count), 1, 1);
        }
        submit(&self.render.device, &self.render.queue, encoder)
    }

    /// Run `substeps` integrate passes followed by one sleep pass, timing each stage with GPU
    /// timestamps (readback excluded).
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::BadParams`] if `substeps == 0`, or
    /// [`GpuPhysicsError::ComputeUnavailable`] if submission or timestamp readback fails.
    pub fn dispatch_frame_timed(
        &self,
        gpu: &GpuBodyBuffers,
        active_count: u32,
        params: &IntegrateStepParams,
        substeps: u32,
        time_to_sleep: f32,
        world_enable_sleep: bool,
    ) -> Result<CoreStepTimes, GpuPhysicsError> {
        if substeps == 0 {
            return Err(GpuPhysicsError::BadParams);
        }
        if active_count == 0 {
            return Ok(CoreStepTimes {
                integrate_ms: 0.0,
                sleep_ms: 0.0,
                source: self.timing,
            });
        }
        let dt = params.h * (substeps as f32);
        let int_uniform = IntegrateUniform {
            body_count: active_count,
            h: params.h,
            inv_dt: params.inv_dt,
            max_linear_speed: params.max_linear_speed,
            gravity: [params.gravity[0], params.gravity[1], params.gravity[2], 0.0],
        };
        let sleep_uniform = SleepUniform {
            body_count: active_count,
            dt,
            time_to_sleep,
            world_enable_sleep: u32::from(world_enable_sleep),
        };
        self.render
            .queue
            .write_buffer(&gpu.integrate_params, 0, bytemuck::bytes_of(&int_uniform));
        self.render
            .queue
            .write_buffer(&gpu.sleep_params, 0, bytemuck::bytes_of(&sleep_uniform));

        let groups = workgroups(active_count);
        if let Some(timer) = self.timer.as_ref() {
            let mut encoder = self
                .render
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("phys_gpu timed frame"),
                });
            {
                let _span =
                    tracing::trace_span!("phys_gpu.integrate", bodies = active_count, substeps).entered();
                for step in 0..substeps {
                    let begin = (step == 0).then_some(0);
                    let end = (step + 1 == substeps).then_some(1);
                    let timestamp_writes =
                        (begin.is_some() || end.is_some()).then(|| wgpu::ComputePassTimestampWrites {
                            query_set: timer.query_set(),
                            beginning_of_pass_write_index: begin,
                            end_of_pass_write_index: end,
                        });
                    let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                        label: Some("phys_gpu integrate"),
                        timestamp_writes,
                    });
                    pass.set_pipeline(&self.integrate_pipe);
                    pass.set_bind_group(0, &gpu.integrate_bind, &[]);
                    pass.dispatch_workgroups(groups, 1, 1);
                }
            }
            {
                let _span = tracing::trace_span!("phys_gpu.sleep", bodies = active_count).entered();
                let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                    label: Some("phys_gpu sleep"),
                    timestamp_writes: Some(wgpu::ComputePassTimestampWrites {
                        query_set: timer.query_set(),
                        beginning_of_pass_write_index: Some(2),
                        end_of_pass_write_index: Some(3),
                    }),
                });
                pass.set_pipeline(&self.sleep_pipe);
                pass.set_bind_group(0, &gpu.sleep_bind, &[]);
                pass.dispatch_workgroups(groups, 1, 1);
            }
            timer.resolve(&mut encoder, 4);
            submit(&self.render.device, &self.render.queue, encoder)?;
            let ms = timer
                .read_ms(&self.render.device, &self.render.queue)
                .ok_or(GpuPhysicsError::ComputeUnavailable)?;
            let [integrate_ms, sleep_ms] = ms.as_slice() else {
                return Err(GpuPhysicsError::ComputeUnavailable);
            };
            Ok(CoreStepTimes {
                integrate_ms: *integrate_ms,
                sleep_ms: *sleep_ms,
                source: TimingSource::GpuTimestamp,
            })
        } else {
            let t0 = std::time::Instant::now();
            for _ in 0..substeps {
                self.dispatch_integrate(gpu, active_count, params)?;
            }
            let integrate_ms = t0.elapsed().as_secs_f32() * 1_000.0;
            let t1 = std::time::Instant::now();
            self.dispatch_sleep(gpu, active_count, dt, time_to_sleep, world_enable_sleep)?;
            let sleep_ms = t1.elapsed().as_secs_f32() * 1_000.0;
            Ok(CoreStepTimes {
                integrate_ms,
                sleep_ms,
                source: TimingSource::CpuElapsed,
            })
        }
    }

    /// Read back all SoA buffers for `active_count` slots and `convex_count` convex vertices.
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::ComputeUnavailable`] if mapping or copy fails.
    pub fn readback_soa(
        &self,
        gpu: &GpuBodyBuffers,
        active_count: u32,
        convex_count: u32,
    ) -> Result<SoaReadback, GpuPhysicsError> {
        let device = &self.render.device;
        let queue = &self.render.queue;
        let n = u64::from(active_count);
        let c = u64::from(convex_count);

        let pos_bytes = self.copy_out(device, queue, &gpu.position, n * (POSITION_STRIDE as u64))?;
        let ori_bytes = self.copy_out(device, queue, &gpu.orientation, n * (ORIENTATION_STRIDE as u64))?;
        let lin_bytes = self.copy_out(
            device,
            queue,
            &gpu.linear_velocity,
            n * (LINEAR_VELOCITY_STRIDE as u64),
        )?;
        let ang_bytes = self.copy_out(
            device,
            queue,
            &gpu.angular_velocity,
            n * (ANGULAR_VELOCITY_STRIDE as u64),
        )?;
        let inv_bytes = self.copy_out(
            device,
            queue,
            &gpu.inv_mass_inertia,
            n * (INV_MASS_INERTIA_STRIDE as u64),
        )?;
        let flg_bytes = self.copy_out(device, queue, &gpu.flags, n * (FLAGS_STRIDE as u64))?;
        let shp_bytes = self.copy_out(device, queue, &gpu.shape, n * (SHAPE_STRIDE as u64))?;
        let aab_bytes = self.copy_out(device, queue, &gpu.aabb, n * (AABB_STRIDE as u64))?;
        let slp_bytes = self.copy_out(device, queue, &gpu.sleep, n * (SLEEP_STRIDE as u64))?;
        let mov_bytes = self.copy_out(device, queue, &gpu.move_counts, n * 4)?;
        let cvx_bytes = self.copy_out(
            device,
            queue,
            &gpu.convex_vertices,
            c * (CONVEX_VERTEX_STRIDE as u64),
        )?;

        Ok(SoaReadback {
            position_bytes: pos_bytes.len(),
            position: cast_pod_vec(&pos_bytes)?,
            orientation_bytes: ori_bytes.len(),
            orientation: cast_pod_vec(&ori_bytes)?,
            linear_velocity_bytes: lin_bytes.len(),
            linear_velocity: cast_pod_vec(&lin_bytes)?,
            angular_velocity_bytes: ang_bytes.len(),
            angular_velocity: cast_pod_vec(&ang_bytes)?,
            inv_mass_inertia_bytes: inv_bytes.len(),
            inv_mass_inertia: cast_pod_vec(&inv_bytes)?,
            flags_bytes: flg_bytes.len(),
            flags: cast_pod_vec(&flg_bytes)?,
            shape_bytes: shp_bytes.len(),
            shape: cast_pod_vec(&shp_bytes)?,
            aabb_bytes: aab_bytes.len(),
            aabb: cast_pod_vec(&aab_bytes)?,
            sleep: cast_pod_vec(&slp_bytes)?,
            move_counts: cast_pod_vec(&mov_bytes)?,
            convex_vertices_bytes: cvx_bytes.len(),
            convex_vertices: cast_pod_vec(&cvx_bytes)?,
        })
    }

    /// Read back only world center-of-mass positions (`16` bytes/body) for `active_count` slots.
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::ComputeUnavailable`] if staging copy or mapping fails.
    pub fn readback_positions(
        &self,
        gpu: &GpuBodyBuffers,
        active_count: u32,
    ) -> Result<Vec<GpuVec4>, GpuPhysicsError> {
        if active_count == 0 {
            return Ok(Vec::new());
        }
        let bytes = self.copy_out(
            &self.render.device,
            &self.render.queue,
            &gpu.position,
            u64::from(active_count) * (POSITION_STRIDE as u64),
        )?;
        cast_pod_vec(&bytes)
    }

    /// Read back world positions and orientations (`32` bytes/body total) for `active_count` slots
    /// in a single staging transfer and queue submission.
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::ComputeUnavailable`] if staging copy or mapping fails.
    pub fn readback_poses(
        &self,
        gpu: &GpuBodyBuffers,
        active_count: u32,
    ) -> Result<(Vec<GpuVec4>, Vec<GpuQuat>), GpuPhysicsError> {
        if active_count == 0 {
            return Ok((Vec::new(), Vec::new()));
        }
        let device = &self.render.device;
        let queue = &self.render.queue;
        let pos_size = u64::from(active_count) * (POSITION_STRIDE as u64);
        let ori_size = u64::from(active_count) * (ORIENTATION_STRIDE as u64);
        let total_size = pos_size + ori_size;
        let staging = self.create_buffer(
            "phys_gpu pose readback",
            total_size,
            wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        );
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("phys_gpu pose readback copy"),
        });
        encoder.copy_buffer_to_buffer(&gpu.position, 0, &staging, 0, pos_size);
        encoder.copy_buffer_to_buffer(&gpu.orientation, 0, &staging, pos_size, ori_size);
        submit(device, queue, encoder)?;
        let (tx, rx) = mpsc::channel();
        staging
            .slice(..total_size)
            .map_async(wgpu::MapMode::Read, move |res| {
                let _ = tx.send(res);
            });
        wait_device(device)?;
        match rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(_)) | Err(_) => return Err(GpuPhysicsError::ComputeUnavailable),
        }
        let bytes = match staging.slice(..total_size).get_mapped_range() {
            Ok(range) => range.to_vec(),
            Err(_) => {
                staging.unmap();
                return Err(GpuPhysicsError::ComputeUnavailable);
            }
        };
        staging.unmap();
        let split = pos_size as usize;
        let positions = cast_pod_vec(&bytes[..split])?;
        let orientations = cast_pod_vec(&bytes[split..])?;
        Ok((positions, orientations))
    }

    /// Flush pending queue writes and wait until all submitted GPU work completes.
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::ComputeUnavailable`] if polling the device fails.
    pub fn flush_and_wait(&self) -> Result<(), GpuPhysicsError> {
        self.render.queue.submit([]);
        wait_device(&self.render.device)
    }

    pub(crate) fn write_integrate_uniform(
        &self,
        gpu: &GpuBodyBuffers,
        active_count: u32,
        params: &IntegrateStepParams,
    ) {
        let uniform = IntegrateUniform {
            body_count: active_count,
            h: params.h,
            inv_dt: params.inv_dt,
            max_linear_speed: params.max_linear_speed,
            gravity: [params.gravity[0], params.gravity[1], params.gravity[2], 0.0],
        };
        self.render
            .queue
            .write_buffer(&gpu.integrate_params, 0, bytemuck::bytes_of(&uniform));
    }

    pub(crate) fn write_sleep_uniform(
        &self,
        gpu: &GpuBodyBuffers,
        active_count: u32,
        dt: f32,
        time_to_sleep: f32,
        world_enable_sleep: bool,
    ) {
        let uniform = SleepUniform {
            body_count: active_count,
            dt,
            time_to_sleep,
            world_enable_sleep: u32::from(world_enable_sleep),
        };
        self.render
            .queue
            .write_buffer(&gpu.sleep_params, 0, bytemuck::bytes_of(&uniform));
    }

    pub(crate) fn record_integrate_pass(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        gpu: &GpuBodyBuffers,
        active_count: u32,
        timestamp_writes: Option<wgpu::ComputePassTimestampWrites<'_>>,
    ) {
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("phys_gpu integrate"),
            timestamp_writes,
        });
        if active_count > 0 {
            pass.set_pipeline(&self.integrate_pipe);
            pass.set_bind_group(0, &gpu.integrate_bind, &[]);
            pass.dispatch_workgroups(workgroups(active_count), 1, 1);
        }
    }

    pub(crate) fn record_sleep_pass(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        gpu: &GpuBodyBuffers,
        active_count: u32,
        timestamp_writes: Option<wgpu::ComputePassTimestampWrites<'_>>,
    ) {
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("phys_gpu sleep"),
            timestamp_writes,
        });
        if active_count > 0 {
            pass.set_pipeline(&self.sleep_pipe);
            pass.set_bind_group(0, &gpu.sleep_bind, &[]);
            pass.dispatch_workgroups(workgroups(active_count), 1, 1);
        }
    }

    pub(crate) const fn max_workgroups_x(&self) -> u32 {
        self.max_workgroups_x
    }

    pub(crate) fn alloc_buffer(&self, label: &str, size: u64, usage: wgpu::BufferUsages) -> wgpu::Buffer {
        self.create_buffer(label, size, usage)
    }

    pub(crate) fn record_external_buffers(&self, count: u64) {
        self.buffer_creations.fetch_add(count, Ordering::Relaxed);
    }

    pub(crate) fn submit_encoder(&self, encoder: wgpu::CommandEncoder) -> Result<(), GpuPhysicsError> {
        submit(&self.render.device, &self.render.queue, encoder)
    }

    pub(crate) fn readback_bytes(&self, src: &wgpu::Buffer, size: u64) -> Result<Vec<u8>, GpuPhysicsError> {
        self.copy_out(&self.render.device, &self.render.queue, src, size)
    }

    pub(crate) fn validate_scope(scope: wgpu::ErrorScopeGuard) -> Result<(), GpuPhysicsError> {
        pop_validation_scope(scope)
    }

    fn create_buffer(&self, label: &str, size: u64, usage: wgpu::BufferUsages) -> wgpu::Buffer {
        self.buffer_creations.fetch_add(1, Ordering::Relaxed);
        self.render.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(label),
            size: size.max(16),
            usage,
            mapped_at_creation: false,
        })
    }

    fn copy_out(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        src: &wgpu::Buffer,
        size: u64,
    ) -> Result<Vec<u8>, GpuPhysicsError> {
        if size == 0 {
            return Ok(Vec::new());
        }
        self.pose_readback_copies.fetch_add(1, Ordering::Relaxed);
        let aligned = size.next_multiple_of(4);
        let staging = self.create_buffer(
            "phys_gpu readback",
            aligned,
            wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        );
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("phys_gpu readback copy"),
        });
        encoder.copy_buffer_to_buffer(src, 0, &staging, 0, aligned);
        submit(device, queue, encoder)?;
        let (tx, rx) = mpsc::channel();
        staging
            .slice(..aligned)
            .map_async(wgpu::MapMode::Read, move |res| {
                let _ = tx.send(res);
            });
        wait_device(device)?;
        match rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(_)) | Err(_) => return Err(GpuPhysicsError::ComputeUnavailable),
        }
        let bytes = match staging.slice(..size).get_mapped_range() {
            Ok(range) => range.to_vec(),
            Err(_) => {
                staging.unmap();
                return Err(GpuPhysicsError::ComputeUnavailable);
            }
        };
        staging.unmap();
        Ok(bytes)
    }
}

fn workgroups(threads: u32) -> u32 {
    threads.div_ceil(WORKGROUP_SIZE).max(1)
}

fn uniform_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

fn storage_entry(binding: u32, read_only: bool) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Storage { read_only },
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

fn bind(binding: u32, buffer: &wgpu::Buffer) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: buffer.as_entire_binding(),
    }
}

fn submit(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    encoder: wgpu::CommandEncoder,
) -> Result<(), GpuPhysicsError> {
    let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
    queue.submit([encoder.finish()]);
    wait_device(device)?;
    pop_validation_scope(scope)
}

fn wait_device(device: &wgpu::Device) -> Result<(), GpuPhysicsError> {
    device
        .poll(wgpu::PollType::wait_indefinitely())
        .map(|_| ())
        .map_err(|_| GpuPhysicsError::ComputeUnavailable)
}

fn pop_validation_scope(scope: wgpu::ErrorScopeGuard) -> Result<(), GpuPhysicsError> {
    match regia_core::tasks::block_on(scope.pop()) {
        None => Ok(()),
        Some(err) => {
            tracing::error!("phys_gpu wgpu validation error: {err}");
            Err(GpuPhysicsError::ComputeUnavailable)
        }
    }
}

fn cast_pod_vec<T: bytemuck::Pod>(bytes: &[u8]) -> Result<Vec<T>, GpuPhysicsError> {
    let elem = core::mem::size_of::<T>();
    if elem == 0 || !bytes.len().is_multiple_of(elem) {
        return Err(GpuPhysicsError::ComputeUnavailable);
    }
    let count = bytes.len() / elem;
    let mut out = vec![T::zeroed(); count];
    bytemuck::cast_slice_mut(&mut out).copy_from_slice(bytes);
    Ok(out)
}
