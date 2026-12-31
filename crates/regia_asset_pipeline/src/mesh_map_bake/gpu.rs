// SPDX-License-Identifier: MPL-2.0
//! Ray kernels of the mesh-map baker on wgpu.
//!
//! The kernels follow the CPU tracer step by step, and the texels are shaded and encoded on the
//! CPU for both. The remaining difference is the rounding of the device.
//!
//! Counts and distances are in a storage buffer: some Vulkan implementations read a 16-byte
//! uniform as zeros and then report every ray as a miss.

use super::bvh::Scene;
use super::engine::{Detail, DetailPlan, Point, Progress, RING, Work};
use super::{BakeError, ERR_GPU, ERR_TOO_LARGE, Hit};

const SHADER: &str = include_str!("bake.wgsl");
const MISS: u32 = u32::MAX;
const WORKGROUP: u32 = 64;
/// Hemisphere rays per submit. Short submits stay below the driver's hang timeout and let a
/// cancelled bake stop between them.
const RAYS_PER_SUBMIT: usize = 1 << 20;
/// Binding of the per-dispatch items. The scene buffers come before it.
const ITEMS: usize = 4;

/// Pipelines and scene buffers of one bake.
pub(crate) struct Kernels<'a> {
    device: &'a wgpu::Device,
    queue: &'a wgpu::Queue,
    layout: wgpu::BindGroupLayout,
    primary: wgpu::ComputePipeline,
    hemisphere: wgpu::ComputePipeline,
    probes: wgpu::ComputePipeline,
    /// Triangles, normals, tree nodes and sample directions.
    scene: [wgpu::Buffer; ITEMS],
    /// Hemisphere directions at the start of the direction table.
    hemisphere_rays: usize,
}

/// Fields of the shader's `Params` that change between dispatches.
#[derive(Clone, Copy, Default)]
struct Params {
    items: u32,
    rays: (u32, u32),
    ring_first: u32,
    ao_distance: f32,
    curvature_radius: f32,
    curvature_lift: f32,
    thickness_distance: f32,
}

impl Params {
    fn bytes(&self) -> Vec<u8> {
        let mut b = Bytes::default();
        for v in [self.items, self.rays.0, self.rays.1, self.ring_first, RING as u32] {
            b.u32(v);
        }
        for v in [
            self.ao_distance,
            self.curvature_radius,
            self.curvature_lift,
            self.thickness_distance,
        ] {
            b.f32(v);
        }
        b.0
    }
}

impl<'a> Kernels<'a> {
    /// Compile the kernels and upload the scene.
    pub(crate) fn new(
        device: &'a wgpu::Device,
        queue: &'a wgpu::Queue,
        scene: &Scene,
        plan: &DetailPlan,
    ) -> Result<Self, BakeError> {
        let storage = |binding: u32| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::COMPUTE,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Storage {
                    read_only: binding != 6,
                },
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("mesh bake"),
            entries: &std::array::from_fn::<_, 7, _>(|i| storage(i as u32)),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("mesh bake"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("mesh bake"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let pipeline = |entry: &str| {
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(entry),
                layout: Some(&pipeline_layout),
                module: &module,
                entry_point: Some(entry),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                cache: None,
            })
        };
        let scene_buffer = |label: &str, bytes: &[u8]| {
            let limit = device.limits().max_storage_buffer_binding_size;
            if bytes.len() as u64 > limit {
                return Err(BakeError::new(
                    ERR_TOO_LARGE,
                    format!(
                        "{label} need {} bytes and the GPU binds at most {limit}; bake on the CPU",
                        bytes.len()
                    ),
                ));
            }
            upload(device, label, bytes, wgpu::BufferUsages::STORAGE)
        };
        let mut dirs = Bytes::default();
        for d in &plan.hemisphere {
            dirs.vec3(*d, 0);
        }
        for [cos, sin] in plan.ring {
            dirs.vec3([cos, sin, 0.0], 0);
        }
        let (tris, normals, nodes) = pack_scene(scene);
        Ok(Self {
            device,
            queue,
            primary: pipeline("primary"),
            hemisphere: pipeline("hemisphere"),
            probes: pipeline("probes"),
            layout,
            scene: [
                scene_buffer("mesh bake triangles", &tris)?,
                scene_buffer("mesh bake normals", &normals)?,
                scene_buffer("mesh bake nodes", &nodes)?,
                scene_buffer("mesh bake directions", &dirs.0)?,
            ],
            hemisphere_rays: plan.hemisphere.len(),
        })
    }

    /// Closest hit of each cage ray.
    pub(crate) fn primary(
        &self,
        works: &[Work],
        progress: &Progress<'_>,
    ) -> Result<Vec<Option<Hit>>, BakeError> {
        progress.check()?;
        let mut rays = Bytes::default();
        for work in works {
            rays.item(work.origin, work.group, work.dir, work.tmax);
        }
        // Slots that the kernel does not write read back as misses.
        let batch = self.batch(&rays.0, &vec![0xFF; works.len() * 16])?;
        self.submit(
            &self.primary,
            &batch,
            &Params {
                items: works.len() as u32,
                ..Params::default()
            },
        )?;
        let hits = self.read(&batch)?;
        Ok(hits
            .iter()
            .map(|&[tri, u, v, t]| {
                (tri != MISS).then(|| Hit {
                    tri,
                    u: f32::from_bits(u),
                    v: f32::from_bits(v),
                    t: f32::from_bits(t),
                })
            })
            .collect())
    }

    /// Secondary rays of each point.
    pub(crate) fn details(
        &self,
        points: &[Point],
        plan: &DetailPlan,
        progress: &Progress<'_>,
    ) -> Result<Vec<Detail>, BakeError> {
        let wants_rays = self.hemisphere_rays > 0;
        if points.is_empty() || !(wants_rays || plan.wants_probes()) {
            return Ok(Vec::new());
        }
        let mut items = Bytes::default();
        for p in points {
            items.item(p.pos, p.group, p.nrm, 0.0);
        }
        let batch = self.batch(&items.0, &vec![0; points.len() * 32])?;
        let params = Params {
            items: points.len() as u32,
            rays: (0, 0),
            ring_first: self.hemisphere_rays as u32,
            ao_distance: plan.ao_distance,
            curvature_radius: plan.curvature_radius,
            curvature_lift: plan.lift(),
            thickness_distance: plan.thickness_distance,
        };
        let step = (RAYS_PER_SUBMIT / points.len()).max(1);
        for from in (0..self.hemisphere_rays).step_by(step) {
            progress.check()?;
            let to = (from + step).min(self.hemisphere_rays);
            self.submit(
                &self.hemisphere,
                &batch,
                &Params {
                    rays: (from as u32, to as u32),
                    ..params
                },
            )?;
        }
        if plan.wants_probes() {
            progress.check()?;
            self.submit(&self.probes, &batch, &params)?;
        }
        let words = self.read(&batch)?;
        let (pairs, _) = words.as_chunks::<2>();
        Ok(pairs
            .iter()
            .map(|[[open, x, y, z], [curvature, thickness, _, _]]| Detail {
                visibility: if wants_rays {
                    *open as f32 / self.hemisphere_rays as f32
                } else {
                    1.0
                },
                bent: [f32::from_bits(*x), f32::from_bits(*y), f32::from_bits(*z)],
                curvature: f32::from_bits(*curvature),
                thickness: if plan.wants_probes() {
                    f32::from_bits(*thickness)
                } else {
                    1.0
                },
            })
            .collect())
    }

    fn batch(&self, items: &[u8], result: &[u8]) -> Result<Batch, BakeError> {
        Ok(Batch {
            items: upload(self.device, "mesh bake items", items, wgpu::BufferUsages::STORAGE)?,
            result: upload(
                self.device,
                "mesh bake result",
                result,
                wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            )?,
        })
    }

    /// Run one kernel over the batch and wait for it, so submits do not pile up.
    fn submit(
        &self,
        pipeline: &wgpu::ComputePipeline,
        batch: &Batch,
        params: &Params,
    ) -> Result<(), BakeError> {
        let param_buffer = upload(
            self.device,
            "mesh bake params",
            &params.bytes(),
            wgpu::BufferUsages::STORAGE,
        )?;
        let [tris, normals, nodes, dirs] = &self.scene;
        let buffers = [
            tris,
            normals,
            nodes,
            dirs,
            &batch.items,
            &param_buffer,
            &batch.result,
        ];
        let entries: [_; 7] = std::array::from_fn(|i| wgpu::BindGroupEntry {
            binding: i as u32,
            resource: buffers[i].as_entire_binding(),
        });
        let bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("mesh bake"),
            layout: &self.layout,
            entries: &entries,
        });
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("mesh bake"),
            });
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor::default());
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, &bind, &[]);
            pass.dispatch_workgroups(params.items.div_ceil(WORKGROUP), 1, 1);
        }
        self.queue.submit([encoder.finish()]);
        self.wait()
    }

    fn wait(&self) -> Result<(), BakeError> {
        self.device
            .poll(wgpu::PollType::wait_indefinitely())
            .map(|_| ())
            .map_err(|e| BakeError::new(ERR_GPU, format!("poll failed: {e}")))
    }

    fn read(&self, batch: &Batch) -> Result<Vec<[u32; 4]>, BakeError> {
        let size = batch.result.size();
        let staging = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("mesh bake readback"),
            size,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("mesh bake readback"),
            });
        encoder.copy_buffer_to_buffer(&batch.result, 0, &staging, 0, size);
        self.queue.submit([encoder.finish()]);
        let (tx, rx) = std::sync::mpsc::channel();
        staging.slice(..).map_async(wgpu::MapMode::Read, move |result| {
            // The receiver is gone only when the wait below already failed.
            let _ = tx.send(result);
        });
        self.wait()?;
        rx.recv()
            .map_err(|_| BakeError::new(ERR_GPU, "map callback dropped"))?
            .map_err(|e| BakeError::new(ERR_GPU, format!("map failed: {e}")))?;
        let data = staging
            .slice(..)
            .get_mapped_range()
            .map_err(|e| BakeError::new(ERR_GPU, format!("mapped range: {e}")))?;
        let (words, _) = data.as_chunks::<4>();
        let words: Vec<u32> = words.iter().map(|w| u32::from_le_bytes(*w)).collect();
        let (records, _) = words.as_chunks::<4>();
        Ok(records.to_vec())
    }
}

struct Batch {
    items: wgpu::Buffer,
    result: wgpu::Buffer,
}

/// Triangles, vertex normals and nodes in the shader's layout, triangles in leaf order.
fn pack_scene(scene: &Scene) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let mut tris = Bytes(Vec::with_capacity(scene.tris.len() * 48));
    let mut normals = Bytes(Vec::with_capacity(scene.tris.len() * 48));
    for &id in &scene.order {
        let tri = &scene.tris[id as usize];
        tris.tri(tri.pos, id, scene.group(id));
        for n in tri.nrm {
            normals.vec3(n, 0);
        }
    }
    let mut nodes = Bytes(Vec::with_capacity(scene.nodes.len() * 32));
    for node in &scene.nodes {
        nodes.node(node.min, node.first, node.max, node.count);
    }
    (tris.0, normals.0, nodes.0)
}

/// Layout rows of the structs `bake.wgsl` binds. The host writes bytes, so each row encodes one
/// record of distinct values with the writer the bake uses and reads the offsets back from it.
pub(super) fn contract_rows() -> Vec<regia_render::ContractRow> {
    fn row(
        wgsl_struct: &'static str,
        bytes: &[u8],
        members: &[(&'static str, u32)],
    ) -> regia_render::ContractRow {
        let (words, _) = bytes.as_chunks::<4>();
        let offset = |value: u32| {
            words
                .iter()
                .position(|w| u32::from_le_bytes(*w) == value)
                // Matches no shader offset, so the check reports a member the writer left out.
                .map_or(usize::MAX, |i| i * 4)
        };
        regia_render::ContractRow::new(
            "mesh_map_bake bake.wgsl",
            wgsl_struct,
            bytes.len(),
            members
                .iter()
                .map(|&(name, value)| (name, offset(value)))
                .collect(),
        )
    }
    let bits = f32::to_bits;
    let (a, b, c) = ([1.0, 2.0, 3.0], [4.0, 5.0, 6.0], [7.0, 8.0, 9.0]);
    let (mut tri, mut node, mut item) = (Bytes::default(), Bytes::default(), Bytes::default());
    tri.tri([a, b, c], 101, 102);
    node.node(a, 101, b, 102);
    item.item(a, 101, b, 10.0);
    let params = Params {
        items: 101,
        rays: (102, 103),
        ring_first: 104,
        ao_distance: 1.0,
        curvature_radius: 2.0,
        curvature_lift: 3.0,
        thickness_distance: 4.0,
    };
    vec![
        row(
            "Tri",
            &tri.0,
            &[
                ("p0", bits(1.0)),
                ("id", 101),
                ("p1", bits(4.0)),
                ("group", 102),
                ("p2", bits(7.0)),
                ("pad", 0),
            ],
        ),
        row(
            "Node",
            &node.0,
            &[
                ("lo", bits(1.0)),
                ("first", 101),
                ("hi", bits(4.0)),
                ("count", 102),
            ],
        ),
        row(
            "Item",
            &item.0,
            &[
                ("a", bits(1.0)),
                ("group", 101),
                ("b", bits(4.0)),
                ("tmax", bits(10.0)),
            ],
        ),
        row(
            "Params",
            &params.bytes(),
            &[
                ("items", 101),
                ("ray_from", 102),
                ("ray_to", 103),
                ("ring_first", 104),
                ("ring_count", RING as u32),
                ("ao_distance", bits(1.0)),
                ("curvature_radius", bits(2.0)),
                ("curvature_lift", bits(3.0)),
                ("thickness_distance", bits(4.0)),
            ],
        ),
    ]
}

/// Little-endian buffer contents.
#[derive(Default)]
struct Bytes(Vec<u8>);

impl Bytes {
    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }

    fn f32(&mut self, v: f32) {
        self.u32(v.to_bits());
    }

    /// A `vec3<f32>` and the scalar in its fourth slot.
    fn vec3(&mut self, v: [f32; 3], fourth: u32) {
        for c in v {
            self.f32(c);
        }
        self.u32(fourth);
    }

    /// The shader's `Tri`.
    fn tri(&mut self, pos: [[f32; 3]; 3], id: u32, group: u32) {
        self.vec3(pos[0], id);
        self.vec3(pos[1], group);
        self.vec3(pos[2], 0);
    }

    /// The shader's `Node`.
    fn node(&mut self, lo: [f32; 3], first: u32, hi: [f32; 3], count: u32) {
        self.vec3(lo, first);
        self.vec3(hi, count);
    }

    /// The shader's `Item`.
    fn item(&mut self, a: [f32; 3], group: u32, b: [f32; 3], tmax: f32) {
        self.vec3(a, group);
        self.vec3(b, tmax.to_bits());
    }
}

/// Create a buffer that holds `contents` before any command is recorded.
fn upload(
    device: &wgpu::Device,
    label: &str,
    contents: &[u8],
    usage: wgpu::BufferUsages,
) -> Result<wgpu::Buffer, BakeError> {
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size: contents.len() as u64,
        usage,
        mapped_at_creation: true,
    });
    buffer
        .slice(..)
        .get_mapped_range_mut()
        .map_err(|e| BakeError::new(ERR_GPU, format!("{label}: map for upload failed: {e}")))?
        .copy_from_slice(contents);
    buffer.unmap();
    Ok(buffer)
}
