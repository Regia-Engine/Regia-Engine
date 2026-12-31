// SPDX-License-Identifier: MPL-2.0
//! Optional `wgpu` compute pipeline for learned-cloth incremental-potential energy gradients
//! (`cloth-gpu` feature, spec 55 §§ 11.3, 11.4, 11.9).
//!
//! Uses three barrier-separated compute passes (`encode_clear`, `encode_energy_terms`,
//! `encode_resolve`) so contact and friction passes can accumulate into the same
//! `grad_acc` and `status` buffers between `encode_energy_terms` and `encode_resolve`.

use glam::Vec3;
use tracing::debug_span;
use wgpu::util::DeviceExt;

use super::{
    GRAD_ACC_WORDS_PER_VERTEX, GpuEnergyParams, GpuHinge, GpuStitch, GpuTet, GpuTriangle, LearnedEnergyError,
    LearnedEnergyMesh, LearnedEnergyParams, LearnedEnergyState, MAX_STORAGE_BUFFERS_PER_STAGE,
    MAX_WORKGROUP_MEMORY_BYTES, STATUS_WORDS, WORKGROUP_SIZE,
};

const MAX_WORKGROUPS_1D: u32 = 65_535;

const SHADER_CLEAR: &str = include_str!("shaders/energy-clear.wgsl");
const SHADER_NODAL: &str = include_str!("shaders/energy-nodal.wgsl");
const SHADER_STRETCH: &str = include_str!("shaders/energy-stretch.wgsl");
const SHADER_BEND: &str = include_str!("shaders/energy-bend.wgsl");
const SHADER_STITCH: &str = include_str!("shaders/energy-stitch.wgsl");
const SHADER_TET: &str = include_str!("shaders/energy-tet.wgsl");
const SHADER_RESOLVE: &str = include_str!("shaders/energy-resolve.wgsl");

/// Readback result of one GPU energy-gradient evaluation.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GpuEnergyOutput {
    /// Decoded per-vertex `f32` gradients (zeroed for pinned vertices).
    pub gradients: Vec<Vec3>,
    /// Raw `Q31.32` dual-`atomic<u32>` accumulator words (`6 * vertex_count`, `(lo, hi)` per axis).
    pub grad_acc_words: Vec<u32>,
    /// Bitmask read from `status[0]` (`FLAG_NON_FINITE`, `FLAG_ACCUM_CLAMPED`, etc.).
    pub status_flags: u32,
}

/// Checks whether `device` meets the core portability limits of spec 55 § 11.9.
///
/// # Errors
/// Returns [`LearnedEnergyError::DeviceUnsupported`] if any required limit is unmet.
pub fn check_device_limits(device: &wgpu::Device) -> Result<(), LearnedEnergyError> {
    let limits = device.limits();
    if (limits.max_storage_buffers_per_shader_stage as usize) < MAX_STORAGE_BUFFERS_PER_STAGE {
        return Err(LearnedEnergyError::DeviceUnsupported(format!(
            "max_storage_buffers_per_shader_stage {} < required {MAX_STORAGE_BUFFERS_PER_STAGE}",
            limits.max_storage_buffers_per_shader_stage
        )));
    }
    if (limits.max_compute_workgroup_storage_size as usize) < MAX_WORKGROUP_MEMORY_BYTES {
        return Err(LearnedEnergyError::DeviceUnsupported(format!(
            "max_compute_workgroup_storage_size {} < required {MAX_WORKGROUP_MEMORY_BYTES}",
            limits.max_compute_workgroup_storage_size
        )));
    }
    if limits.max_compute_workgroup_size_x < WORKGROUP_SIZE {
        return Err(LearnedEnergyError::DeviceUnsupported(format!(
            "max_compute_workgroup_size_x {} < required {WORKGROUP_SIZE}",
            limits.max_compute_workgroup_size_x
        )));
    }
    Ok(())
}

fn workgroups_1d(count: u32) -> Result<u32, LearnedEnergyError> {
    let groups = count.div_ceil(WORKGROUP_SIZE);
    if groups > MAX_WORKGROUPS_1D {
        return Err(LearnedEnergyError::DispatchTooLarge(groups));
    }
    Ok(groups)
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

fn build_compute_pipeline(
    device: &wgpu::Device,
    label: &str,
    source: &str,
    entry_point: &str,
    entries: &[wgpu::BindGroupLayoutEntry],
) -> (wgpu::BindGroupLayout, wgpu::ComputePipeline) {
    let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some(label),
        entries,
    });
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(label),
        source: wgpu::ShaderSource::Wgsl(source.into()),
    });
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some(label),
        bind_group_layouts: &[Some(&layout)],
        immediate_size: 0,
    });
    let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some(label),
        layout: Some(&pipeline_layout),
        module: &module,
        entry_point: Some(entry_point),
        compilation_options: wgpu::PipelineCompilationOptions::default(),
        cache: None,
    });
    (layout, pipeline)
}

/// Reusable compiled compute pipelines and bind-group layouts for all energy-gradient passes.
#[derive(Debug)]
pub struct GpuEnergyPipelines {
    clear_layout: wgpu::BindGroupLayout,
    clear_pipeline: wgpu::ComputePipeline,
    nodal_layout: wgpu::BindGroupLayout,
    nodal_pipeline: wgpu::ComputePipeline,
    elem_layout: wgpu::BindGroupLayout,
    stretch_pipeline: wgpu::ComputePipeline,
    bend_pipeline: wgpu::ComputePipeline,
    stitch_pipeline: wgpu::ComputePipeline,
    tet_pipeline: wgpu::ComputePipeline,
    resolve_layout: wgpu::BindGroupLayout,
    resolve_pipeline: wgpu::ComputePipeline,
}

impl GpuEnergyPipelines {
    /// Compiles all seven energy-gradient compute pipelines on `device`.
    ///
    /// # Errors
    /// Returns [`LearnedEnergyError::DeviceUnsupported`] if `device` fails [`check_device_limits`].
    pub fn new(device: &wgpu::Device) -> Result<Self, LearnedEnergyError> {
        check_device_limits(device)?;

        let (clear_layout, clear_pipeline) = build_compute_pipeline(
            device,
            "energy-clear.wgsl",
            SHADER_CLEAR,
            "clear_energy",
            &[uniform_entry(0), storage_entry(1, false), storage_entry(2, false)],
        );
        let (nodal_layout, nodal_pipeline) = build_compute_pipeline(
            device,
            "energy-nodal.wgsl",
            SHADER_NODAL,
            "energy_nodal",
            &[
                uniform_entry(0),
                storage_entry(1, true),
                storage_entry(2, true),
                storage_entry(3, true),
                storage_entry(4, false),
                storage_entry(5, false),
            ],
        );

        // Stretch, bend, stitch, and tet all share the exact 5-binding layout:
        // (0: uniform params, 1: read positions, 2: read elements, 3: rw grad_acc, 4: rw status).
        let elem_entries = [
            uniform_entry(0),
            storage_entry(1, true),
            storage_entry(2, true),
            storage_entry(3, false),
            storage_entry(4, false),
        ];
        let elem_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("cloth_learned_elem_layout"),
            entries: &elem_entries,
        });
        let elem_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("cloth_learned_elem_pipeline_layout"),
            bind_group_layouts: &[Some(&elem_layout)],
            immediate_size: 0,
        });
        let make_elem_pipeline = |label: &str, src: &str, entry: &str| {
            let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some(label),
                source: wgpu::ShaderSource::Wgsl(src.into()),
            });
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(label),
                layout: Some(&elem_pipeline_layout),
                module: &module,
                entry_point: Some(entry),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                cache: None,
            })
        };
        let stretch_pipeline = make_elem_pipeline("energy-stretch.wgsl", SHADER_STRETCH, "energy_stretch");
        let bend_pipeline = make_elem_pipeline("energy-bend.wgsl", SHADER_BEND, "energy_bend");
        let stitch_pipeline = make_elem_pipeline("energy-stitch.wgsl", SHADER_STITCH, "energy_stitch");
        let tet_pipeline = make_elem_pipeline("energy-tet.wgsl", SHADER_TET, "energy_tet");

        let (resolve_layout, resolve_pipeline) = build_compute_pipeline(
            device,
            "energy-resolve.wgsl",
            SHADER_RESOLVE,
            "resolve_grad",
            &[
                uniform_entry(0),
                storage_entry(1, true),
                storage_entry(2, false),
                storage_entry(3, false),
            ],
        );

        Ok(Self {
            clear_layout,
            clear_pipeline,
            nodal_layout,
            nodal_pipeline,
            elem_layout,
            stretch_pipeline,
            bend_pipeline,
            stitch_pipeline,
            tet_pipeline,
            resolve_layout,
            resolve_pipeline,
        })
    }
}

/// Device buffers shared by the energy, contact, and network compute passes for one garment.
#[derive(Debug)]
pub struct LearnedEnergyBuffers {
    /// Uniform `EnergyParams` buffer.
    pub params: wgpu::Buffer,
    /// Current vertex positions (`array<vec4<f32>>`).
    pub positions: wgpu::Buffer,
    /// Static vertex properties (`array<VertexStatic>`).
    pub vertex_static: wgpu::Buffer,
    /// Per-substep kinematics (`array<VertexKinematics>`).
    pub vertex_kinematics: wgpu::Buffer,
    /// Cooked membrane triangles (`array<TriangleElem>`).
    pub triangles: wgpu::Buffer,
    /// Cooked interior dihedral hinges (`array<HingeElem>`).
    pub hinges: wgpu::Buffer,
    /// Cooked runtime stitch springs (`array<StitchElem>`).
    pub stitches: wgpu::Buffer,
    /// Cooked Stable Neo-Hookean tetrahedra (`array<TetElem>`).
    pub tets: wgpu::Buffer,
    /// Fixed-point `Q31.32` gradient accumulator (`6 * N` `atomic<u32>` words).
    pub grad_acc: wgpu::Buffer,
    /// Decoded per-vertex gradients (`array<vec4<f32>>`, pinned vertices zeroed).
    pub grad_out: wgpu::Buffer,
    /// Shared 4-word atomic status buffer (`status[0]` = status bitmask).
    pub status: wgpu::Buffer,
    /// Vertex count `N`.
    pub vertex_count: u32,
    /// Triangle count.
    pub triangle_count: u32,
    /// Hinge count.
    pub hinge_count: u32,
    /// Stitch count.
    pub stitch_count: u32,
    /// Tetrahedron count.
    pub tet_count: u32,
}

fn create_storage_or_placeholder<T: bytemuck::Pod + Default>(
    device: &wgpu::Device,
    label: &str,
    data: &[T],
) -> wgpu::Buffer {
    if data.is_empty() {
        let placeholder = [T::default()];
        device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some(label),
            contents: bytemuck::cast_slice(&placeholder),
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        })
    } else {
        device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some(label),
            contents: bytemuck::cast_slice(data),
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        })
    }
}

impl LearnedEnergyBuffers {
    /// Allocates GPU buffers for `mesh` and uploads static topology and vertex material records.
    ///
    /// # Errors
    /// Returns [`LearnedEnergyError::InvalidMesh`] if `mesh` fails validation.
    pub fn from_mesh(device: &wgpu::Device, mesh: &LearnedEnergyMesh) -> Result<Self, LearnedEnergyError> {
        mesh.validate()?;
        let n = mesh.vertices.len();
        let params_init = GpuEnergyParams {
            counts0: [
                n as u32,
                mesh.triangles.len() as u32,
                mesh.hinges.len() as u32,
                mesh.stitches.len() as u32,
            ],
            counts1: [mesh.tets.len() as u32, 0, 0, 0],
            ..GpuEnergyParams::default()
        };
        let params = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("cloth_learned_params"),
            contents: bytemuck::bytes_of(&params_init),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });

        let zero_pos = vec![[0.0_f32; 4]; n];
        let positions = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("cloth_learned_positions"),
            contents: bytemuck::cast_slice(&zero_pos),
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::COPY_SRC,
        });

        let gpu_verts = mesh.gpu_vertices();
        let vertex_static = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("cloth_learned_vertex_static"),
            contents: bytemuck::cast_slice(&gpu_verts),
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        });

        let zero_kin = vec![super::GpuVertexKinematics::default(); n];
        let vertex_kinematics = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("cloth_learned_vertex_kinematics"),
            contents: bytemuck::cast_slice(&zero_kin),
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        });

        let gpu_tris: Vec<GpuTriangle> = mesh.gpu_triangles();
        let gpu_hinges: Vec<GpuHinge> = mesh.gpu_hinges();
        let gpu_stitches: Vec<GpuStitch> = mesh.gpu_stitches();
        let gpu_tets: Vec<GpuTet> = mesh.gpu_tets();

        let triangles = create_storage_or_placeholder(device, "cloth_learned_triangles", &gpu_tris);
        let hinges = create_storage_or_placeholder(device, "cloth_learned_hinges", &gpu_hinges);
        let stitches = create_storage_or_placeholder(device, "cloth_learned_stitches", &gpu_stitches);
        let tets = create_storage_or_placeholder(device, "cloth_learned_tets", &gpu_tets);

        let acc_words = vec![0u32; n * GRAD_ACC_WORDS_PER_VERTEX];
        let grad_acc = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("cloth_learned_grad_acc"),
            contents: bytemuck::cast_slice(&acc_words),
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::COPY_SRC,
        });

        let grad_out = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("cloth_learned_grad_out"),
            contents: bytemuck::cast_slice(&zero_pos),
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::COPY_SRC,
        });

        let status_words = [0u32; STATUS_WORDS];
        let status = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("cloth_learned_status"),
            contents: bytemuck::cast_slice(&status_words),
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::COPY_SRC,
        });

        Ok(Self {
            params,
            positions,
            vertex_static,
            vertex_kinematics,
            triangles,
            hinges,
            stitches,
            tets,
            grad_acc,
            grad_out,
            status,
            vertex_count: n as u32,
            triangle_count: mesh.triangles.len() as u32,
            hinge_count: mesh.hinges.len() as u32,
            stitch_count: mesh.stitches.len() as u32,
            tet_count: mesh.tets.len() as u32,
        })
    }
}

/// Pre-built bind groups binding [`LearnedEnergyBuffers`] to [`GpuEnergyPipelines`].
#[derive(Debug)]
pub struct GpuEnergyBindGroups {
    clear: wgpu::BindGroup,
    nodal: wgpu::BindGroup,
    stretch: wgpu::BindGroup,
    bend: wgpu::BindGroup,
    stitch: wgpu::BindGroup,
    tet: wgpu::BindGroup,
    resolve: wgpu::BindGroup,
}

impl GpuEnergyBindGroups {
    /// Creates all seven bind groups for `buffers` against `pipelines`.
    #[must_use]
    pub fn new(
        device: &wgpu::Device,
        pipelines: &GpuEnergyPipelines,
        buffers: &LearnedEnergyBuffers,
    ) -> Self {
        let clear = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("cloth_learned_clear_bg"),
            layout: &pipelines.clear_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: buffers.params.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: buffers.grad_acc.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: buffers.status.as_entire_binding(),
                },
            ],
        });

        let nodal = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("cloth_learned_nodal_bg"),
            layout: &pipelines.nodal_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: buffers.params.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: buffers.positions.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: buffers.vertex_static.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: buffers.vertex_kinematics.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: buffers.grad_acc.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 5,
                    resource: buffers.status.as_entire_binding(),
                },
            ],
        });

        let make_elem_bg = |label: &str, elem_buf: &wgpu::Buffer| {
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some(label),
                layout: &pipelines.elem_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: buffers.params.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: buffers.positions.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: elem_buf.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: buffers.grad_acc.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 4,
                        resource: buffers.status.as_entire_binding(),
                    },
                ],
            })
        };

        let stretch = make_elem_bg("cloth_learned_stretch_bg", &buffers.triangles);
        let bend = make_elem_bg("cloth_learned_bend_bg", &buffers.hinges);
        let stitch = make_elem_bg("cloth_learned_stitch_bg", &buffers.stitches);
        let tet = make_elem_bg("cloth_learned_tet_bg", &buffers.tets);

        let resolve = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("cloth_learned_resolve_bg"),
            layout: &pipelines.resolve_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: buffers.params.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: buffers.vertex_static.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: buffers.grad_acc.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: buffers.grad_out.as_entire_binding(),
                },
            ],
        });

        Self {
            clear,
            nodal,
            stretch,
            bend,
            stitch,
            tet,
            resolve,
        }
    }
}

/// GPU evaluator for all incremental-potential energy gradients of one garment.
#[derive(Debug)]
pub struct GpuEnergyEvaluator {
    pipelines: GpuEnergyPipelines,
    buffers: LearnedEnergyBuffers,
    bind_groups: GpuEnergyBindGroups,
}

impl GpuEnergyEvaluator {
    /// Allocates GPU buffers and compiles all energy-gradient compute pipelines for `mesh`.
    ///
    /// # Errors
    /// Returns [`LearnedEnergyError`] if `mesh` is invalid or `device` lacks the required compute
    /// limits.
    pub fn new(device: &wgpu::Device, mesh: &LearnedEnergyMesh) -> Result<Self, LearnedEnergyError> {
        let pipelines = GpuEnergyPipelines::new(device)?;
        let buffers = LearnedEnergyBuffers::from_mesh(device, mesh)?;
        let bind_groups = GpuEnergyBindGroups::new(device, &pipelines, &buffers);
        Ok(Self {
            pipelines,
            buffers,
            bind_groups,
        })
    }

    /// Borrows the underlying GPU buffers shared with the contact and network stages.
    #[must_use]
    pub fn buffers(&self) -> &LearnedEnergyBuffers {
        &self.buffers
    }

    /// Uploads dynamic per-vertex positions, kinematics, and scalar substep parameters.
    ///
    /// # Errors
    /// Returns [`LearnedEnergyError`] if dynamic slice lengths do not match the mesh vertex count
    /// or scalar parameters are invalid.
    pub fn update_state(
        &self,
        queue: &wgpu::Queue,
        state: &LearnedEnergyState,
        params: &LearnedEnergyParams,
    ) -> Result<(), LearnedEnergyError> {
        let n = self.buffers.vertex_count as usize;
        state.validate_len(n)?;
        if !params.dt.is_finite() || params.dt <= 0.0 {
            return Err(LearnedEnergyError::InvalidMesh(format!(
                "dt must be finite and positive, got {}",
                params.dt
            )));
        }
        if !params.gravity.is_finite()
            || !params.attach_stiffness.is_finite()
            || !params.wind_scale.is_finite()
        {
            return Err(LearnedEnergyError::InvalidMesh(
                "energy scalar parameters must be finite".into(),
            ));
        }
        let inv_dt_sq = (1.0_f64 / (f64::from(params.dt) * f64::from(params.dt))) as f32;
        let gpu_params = GpuEnergyParams {
            counts0: [
                self.buffers.vertex_count,
                self.buffers.triangle_count,
                self.buffers.hinge_count,
                self.buffers.stitch_count,
            ],
            counts1: [self.buffers.tet_count, 0, 0, 0],
            gravity_inv_dt_sq: [params.gravity.x, params.gravity.y, params.gravity.z, inv_dt_sq],
            scalar_params: [params.attach_stiffness, params.dt, params.wind_scale, 0.0],
        };
        let pos = state.gpu_positions();
        let kin = state.gpu_kinematics();
        queue.write_buffer(&self.buffers.params, 0, bytemuck::bytes_of(&gpu_params));
        queue.write_buffer(&self.buffers.positions, 0, bytemuck::cast_slice(&pos));
        queue.write_buffer(&self.buffers.vertex_kinematics, 0, bytemuck::cast_slice(&kin));
        Ok(())
    }

    /// Encodes the accumulator and status clear pass.
    ///
    /// # Errors
    /// Returns [`LearnedEnergyError::DispatchTooLarge`] if workgroup count exceeds `65,535`.
    pub fn encode_clear(&self, encoder: &mut wgpu::CommandEncoder) -> Result<(), LearnedEnergyError> {
        let total_words = self
            .buffers
            .vertex_count
            .saturating_mul(GRAD_ACC_WORDS_PER_VERTEX as u32)
            .max(STATUS_WORDS as u32);
        let groups = workgroups_1d(total_words)?;
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("cloth_learned_clear"),
            timestamp_writes: None,
        });
        pass.set_pipeline(&self.pipelines.clear_pipeline);
        pass.set_bind_group(0, Some(&self.bind_groups.clear), &[]);
        pass.dispatch_workgroups(groups, 1, 1);
        Ok(())
    }

    /// Encodes the nodal, stretch, bend, stitch, and tet gradient accumulation dispatches into
    /// `grad_acc` and `status`.
    ///
    /// # Errors
    /// Returns [`LearnedEnergyError::DispatchTooLarge`] if any dispatch exceeds `65,535` groups.
    pub fn encode_energy_terms(&self, encoder: &mut wgpu::CommandEncoder) -> Result<(), LearnedEnergyError> {
        let _span = debug_span!(
            target: "regia_physics",
            "cloth_learned_energy_terms",
            verts = self.buffers.vertex_count,
            tris = self.buffers.triangle_count,
            hinges = self.buffers.hinge_count,
            stitches = self.buffers.stitch_count,
            tets = self.buffers.tet_count
        )
        .entered();

        let g_verts = workgroups_1d(self.buffers.vertex_count)?;
        let g_tris = workgroups_1d(self.buffers.triangle_count)?;
        let g_hinges = workgroups_1d(self.buffers.hinge_count)?;
        let g_stitches = workgroups_1d(self.buffers.stitch_count)?;
        let g_tets = workgroups_1d(self.buffers.tet_count)?;

        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("cloth_learned_energy_accumulate"),
            timestamp_writes: None,
        });

        pass.set_pipeline(&self.pipelines.nodal_pipeline);
        pass.set_bind_group(0, Some(&self.bind_groups.nodal), &[]);
        pass.dispatch_workgroups(g_verts, 1, 1);

        if self.buffers.triangle_count > 0 {
            pass.set_pipeline(&self.pipelines.stretch_pipeline);
            pass.set_bind_group(0, Some(&self.bind_groups.stretch), &[]);
            pass.dispatch_workgroups(g_tris, 1, 1);
        }
        if self.buffers.hinge_count > 0 {
            pass.set_pipeline(&self.pipelines.bend_pipeline);
            pass.set_bind_group(0, Some(&self.bind_groups.bend), &[]);
            pass.dispatch_workgroups(g_hinges, 1, 1);
        }
        if self.buffers.stitch_count > 0 {
            pass.set_pipeline(&self.pipelines.stitch_pipeline);
            pass.set_bind_group(0, Some(&self.bind_groups.stitch), &[]);
            pass.dispatch_workgroups(g_stitches, 1, 1);
        }
        if self.buffers.tet_count > 0 {
            pass.set_pipeline(&self.pipelines.tet_pipeline);
            pass.set_bind_group(0, Some(&self.bind_groups.tet), &[]);
            pass.dispatch_workgroups(g_tets, 1, 1);
        }
        Ok(())
    }

    /// Encodes the `Q31.32` resolve pass decoding `grad_acc` into `grad_out` with pin masking.
    ///
    /// # Errors
    /// Returns [`LearnedEnergyError::DispatchTooLarge`] if workgroup count exceeds `65,535`.
    pub fn encode_resolve(&self, encoder: &mut wgpu::CommandEncoder) -> Result<(), LearnedEnergyError> {
        let groups = workgroups_1d(self.buffers.vertex_count)?;
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("cloth_learned_resolve"),
            timestamp_writes: None,
        });
        pass.set_pipeline(&self.pipelines.resolve_pipeline);
        pass.set_bind_group(0, Some(&self.bind_groups.resolve), &[]);
        pass.dispatch_workgroups(groups, 1, 1);
        Ok(())
    }

    /// Encodes clear, all energy-gradient terms, and resolve in barrier-separated compute passes.
    ///
    /// # Errors
    /// Returns [`LearnedEnergyError::DispatchTooLarge`] if any dispatch exceeds `65,535` groups.
    pub fn encode_all(&self, encoder: &mut wgpu::CommandEncoder) -> Result<(), LearnedEnergyError> {
        self.encode_clear(encoder)?;
        self.encode_energy_terms(encoder)?;
        self.encode_resolve(encoder)?;
        Ok(())
    }

    /// Uploads dynamic state, executes all energy-gradient compute passes on GPU, and reads back
    /// decoded gradients, raw `Q31.32` words, and status flags.
    ///
    /// # Errors
    /// Returns [`LearnedEnergyError`] on state mismatch, invalid parameters, dispatch overflow,
    /// or staging readback failure.
    pub fn evaluate_gradients(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        state: &LearnedEnergyState,
        params: &LearnedEnergyParams,
    ) -> Result<GpuEnergyOutput, LearnedEnergyError> {
        let _span = debug_span!(target: "regia_physics", "cloth_learned_energy_evaluate_gpu").entered();
        self.update_state(queue, state, params)?;

        let n = self.buffers.vertex_count as usize;
        let grad_out_bytes = (n * 16) as u64;
        let grad_acc_bytes = (n * GRAD_ACC_WORDS_PER_VERTEX * 4) as u64;
        let status_bytes = (STATUS_WORDS * 4) as u64;
        let total_bytes = grad_out_bytes + grad_acc_bytes + status_bytes;

        let staging = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("cloth_learned_energy_readback"),
            size: total_bytes,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("cloth_learned_energy_encoder"),
        });
        self.encode_all(&mut encoder)?;
        encoder.copy_buffer_to_buffer(&self.buffers.grad_out, 0, &staging, 0, grad_out_bytes);
        encoder.copy_buffer_to_buffer(
            &self.buffers.grad_acc,
            0,
            &staging,
            grad_out_bytes,
            grad_acc_bytes,
        );
        encoder.copy_buffer_to_buffer(
            &self.buffers.status,
            0,
            &staging,
            grad_out_bytes + grad_acc_bytes,
            status_bytes,
        );
        queue.submit([encoder.finish()]);

        let (tx, rx) = std::sync::mpsc::channel();
        let slice = staging.slice(..);
        slice.map_async(wgpu::MapMode::Read, move |res| {
            let _ = tx.send(res);
        });
        let output = (|| {
            device
                .poll(wgpu::PollType::wait_indefinitely())
                .map_err(|e| LearnedEnergyError::ReadBack(e.to_string()))?;
            rx.recv()
                .map_err(|e| LearnedEnergyError::ReadBack(e.to_string()))?
                .map_err(|e| LearnedEnergyError::ReadBack(e.to_string()))?;
            let view = slice
                .get_mapped_range()
                .map_err(|e| LearnedEnergyError::ReadBack(e.to_string()))?;
            let bytes = &view[..];
            let grad_out_end = grad_out_bytes as usize;
            let grad_acc_end = grad_out_end + grad_acc_bytes as usize;

            let grad_vec4: &[[f32; 4]] = bytemuck::cast_slice(&bytes[..grad_out_end]);
            let gradients = grad_vec4.iter().map(|g| Vec3::new(g[0], g[1], g[2])).collect();
            let grad_acc_words: Vec<u32> = bytemuck::cast_slice(&bytes[grad_out_end..grad_acc_end]).to_vec();
            let status: &[u32] = bytemuck::cast_slice(&bytes[grad_acc_end..]);
            let status_flags = status.first().copied().unwrap_or(0);

            Ok(GpuEnergyOutput {
                gradients,
                grad_acc_words,
                status_flags,
            })
        })();
        staging.unmap();
        output
    }
}
