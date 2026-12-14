// SPDX-License-Identifier: MPL-2.0
//! The GPU bounds pass (spec 141 § 8.1, `shaders/foliage_bounds.wgsl`, ADR-10997): per moving
//! instance and cluster, the pose bound of [`ClusterMotionTable`] for the previous and the current
//! tick, read from the bone pass's transforms (`bones_out` of `shaders/foliage_modal.wgsl`: per bone
//! the previous rotation quaternion and pivot, then the current ones). [`mirror_radius`] is the
//! `f32` CPU mirror in the shader's order of operations. The cluster cull and the shadow cull read
//! [`FoliageBoundsGpu::radii_buffer`] (`max(previous, current)` in `.z`).
//!
//! Original code (spec 141 § 8.1).

use super::bounds::ClusterMotionTable;
use super::cooked::PlantDynamics;
use crate::{RenderDevice, RenderError};

/// Output slots (instance and cluster pairs) one pass writes at most.
pub const MAX_BOUNDS_SLOTS: usize = 1 << 22;

/// Invocations per dispatch row (65,535 workgroups of 64).
const ROW: u32 = 65_535 * 64;

/// The flattened cluster tables of every species: `clusters` (`[first sphere, count, 0, 0]` per
/// species cluster, species after species), `spheres` (two `vec4` of `u32` words per sphere:
/// `[e xyz, radius]` as `f32` bits with `e` the center relative to the bone's rest pivot, then
/// `[rest pivot xyz bits, bone]`), `boxes` (three `vec4` of `u32` words per sphere: the oriented
/// bounding box half-extent vectors `[a0 xyz, 0]`, `[a1 xyz, 0]`, `[a2 xyz, 0]` as `f32` bits),
/// plus each species' first cluster index.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PackedClusterTables {
    /// `[first sphere, sphere count, 0, 0]` per species cluster.
    pub clusters: Vec<[u32; 4]>,
    /// Two `vec4` per sphere.
    pub spheres: Vec<[u32; 4]>,
    /// Three `vec4` per sphere: oriented box half-extents `[a0, a1, a2]` (empty falls back to the
    /// enclosing sphere bound).
    pub boxes: Vec<[u32; 4]>,
    /// The index of each species' first cluster in [`Self::clusters`].
    pub species_first_cluster: Vec<u32>,
}

/// Packs the cluster tables of every species (`species[s]` = its model and table).
pub fn pack_cluster_tables(species: &[(&PlantDynamics, &ClusterMotionTable)]) -> PackedClusterTables {
    let mut out = PackedClusterTables::default();
    let f = |x: f32| x.to_bits();
    for (model, table) in species {
        out.species_first_cluster.push(out.clusters.len() as u32);
        for c in 0..table.cluster_count() {
            let spheres = table.spheres(c);
            let boxes = table.boxes(c);
            out.clusters
                .push([(out.spheres.len() / 2) as u32, spheres.len() as u32, 0, 0]);
            for (s, axes) in spheres.iter().zip(boxes) {
                let rest = model.bones.get(usize::from(s.bone)).map_or([0.0; 3], |b| b.pivot);
                let e = [0, 1, 2].map(|k| s.center[k] - rest[k]);
                out.spheres.push([f(e[0]), f(e[1]), f(e[2]), f(s.radius)]);
                out.spheres
                    .push([f(rest[0]), f(rest[1]), f(rest[2]), u32::from(s.bone)]);
                for axis in axes {
                    let a = axis.map(|x| x as f32);
                    out.boxes.push([f(a[0]), f(a[1]), f(a[2]), 0]);
                }
            }
        }
    }
    out
}

fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn dot3(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn len3(v: [f32; 3]) -> f32 {
    dot3(v, v).sqrt()
}

fn obb_radius(q: [f32; 4], d: [f32; 3], axes: [[f32; 3]; 3]) -> f32 {
    let v = axes.map(|a| {
        let r = quat_rotate(q, a);
        [r[0] - a[0], r[1] - a[1], r[2] - a[2]]
    });
    let p01 = [v[0][0] + v[1][0], v[0][1] + v[1][1], v[0][2] + v[1][2]];
    let m01 = [v[0][0] - v[1][0], v[0][1] - v[1][1], v[0][2] - v[1][2]];
    let mut m2 = 0.0f32;
    for base in [
        [d[0] + p01[0], d[1] + p01[1], d[2] + p01[2]],
        [d[0] - p01[0], d[1] - p01[1], d[2] - p01[2]],
        [d[0] + m01[0], d[1] + m01[1], d[2] + m01[2]],
        [d[0] - m01[0], d[1] - m01[1], d[2] - m01[2]],
    ] {
        let plus = [base[0] + v[2][0], base[1] + v[2][1], base[2] + v[2][2]];
        let minus = [base[0] - v[2][0], base[1] - v[2][1], base[2] - v[2][2]];
        m2 = m2.max(dot3(plus, plus)).max(dot3(minus, minus));
    }
    m2.sqrt()
}

fn quat_rotate(q: [f32; 4], v: [f32; 3]) -> [f32; 3] {
    let qv = [q[0], q[1], q[2]];
    let c = cross(qv, v);
    let t = [c[0] * 2.0, c[1] * 2.0, c[2] * 2.0];
    let c2 = cross(qv, t);
    [0, 1, 2].map(|k| v[k] + t[k] * q[3] + c2[k])
}

/// The CPU mirror of one output slot (`f32`, the shader's order): `[previous, current]` radius
/// of species cluster `cluster` (an index into `packed.clusters`) for the instance whose bones
/// start at `bone_base` in `bones` (four `vec4` per bone), plus `extra_m`.
pub fn mirror_radius(
    packed: &PackedClusterTables,
    cluster: usize,
    bones: &[[f32; 4]],
    bone_base: u32,
    extra_m: f32,
) -> [f32; 2] {
    let Some(c) = packed.clusters.get(cluster) else {
        return [f32::INFINITY; 2];
    };
    let mut out = [0.0f32; 2];
    for s in 0..c[1] {
        let sphere_ix = (c[0] + s) as usize;
        let at = 2 * sphere_ix;
        let (Some(e), Some(rb)) = (packed.spheres.get(at), packed.spheres.get(at + 1)) else {
            return [f32::INFINITY; 2];
        };
        let e = e.map(f32::from_bits);
        let rest = [rb[0], rb[1], rb[2]].map(f32::from_bits);
        let box_at = 3 * sphere_ix;
        let obb = match (
            packed.boxes.get(box_at),
            packed.boxes.get(box_at + 1),
            packed.boxes.get(box_at + 2),
        ) {
            (Some(a0), Some(a1), Some(a2)) => Some([
                [a0[0], a0[1], a0[2]].map(f32::from_bits),
                [a1[0], a1[1], a1[2]].map(f32::from_bits),
                [a2[0], a2[1], a2[2]].map(f32::from_bits),
            ]),
            _ => None,
        };
        let record = ((bone_base + rb[3]) * 4) as usize;
        for (slot, o) in [0usize, 2].into_iter().zip(out.iter_mut()) {
            let (Some(q), Some(p)) = (bones.get(record + slot), bones.get(record + slot + 1)) else {
                *o = f32::INFINITY;
                continue;
            };
            let r = quat_rotate(*q, [e[0], e[1], e[2]]);
            let d = [0, 1, 2].map(|k| (r[k] - e[k]) + (p[k] - rest[k]));
            let chord = 2.0 * len3([q[0], q[1], q[2]]);
            let sphere_r = len3(d) + chord * e[3];
            let bound = obb.map_or(sphere_r, |axes| obb_radius(*q, d, axes).min(sphere_r));
            *o = o.max(bound);
        }
    }
    out.map(|r| (r + extra_m) * 1.00001 + 1e-6)
}

/// The pass's uniform, `Params` in `foliage_bounds.wgsl`: the output slot count and the
/// invocations per dispatch row.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct BoundsParams {
    counts: [u32; 4],
}

/// Rust and WGSL struct rows of the bounds pass (`shader_contract`, ADR-3002).
pub(crate) fn contract_rows() -> Vec<crate::ContractRow> {
    vec![crate::contract_row!(
        "foliage_bounds.wgsl",
        "Params",
        BoundsParams { counts }
    )]
}

/// One output slot of the pass: an instance's cluster.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BoundsSlot {
    /// The instance's first bone in the bone buffer.
    pub bone_base: u32,
    /// The species cluster (an index into [`PackedClusterTables::clusters`]).
    pub cluster: u32,
    /// The instance (an index into the pass's extras).
    pub instance: u32,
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

fn bytes_of(words: impl Iterator<Item = u32>) -> Vec<u8> {
    words.flat_map(u32::to_le_bytes).collect()
}

/// The bounds pass for one set of species tables and output slots.
pub struct FoliageBoundsGpu {
    pipeline: wgpu::ComputePipeline,
    layout: wgpu::BindGroupLayout,
    params: wgpu::Buffer,
    clusters: wgpu::Buffer,
    spheres: wgpu::Buffer,
    boxes: wgpu::Buffer,
    work: wgpu::Buffer,
    extras: wgpu::Buffer,
    radii: wgpu::Buffer,
    slots: u32,
}

impl FoliageBoundsGpu {
    /// Builds the pass for `packed` tables, `slots` output slots and `instances` instances.
    ///
    /// # Errors
    ///
    /// [`RenderError::UploadTooLarge`] past [`MAX_BOUNDS_SLOTS`]; a shader compose error.
    pub fn new(
        device: &RenderDevice,
        packed: &PackedClusterTables,
        slots: &[BoundsSlot],
        instances: usize,
    ) -> Result<Self, RenderError> {
        let _span = tracing::info_span!("foliage_dynamics::bounds_gpu_new", slots = slots.len()).entered();
        if slots.len() > MAX_BOUNDS_SLOTS {
            return Err(RenderError::UploadTooLarge(format!(
                "{} foliage bounds slots, at most {MAX_BOUNDS_SLOTS}",
                slots.len()
            )));
        }
        let d = &device.device;
        let module = crate::lens::shader_module(
            &device.tracked(),
            "foliage bounds",
            include_str!("../../shaders/foliage_bounds.wgsl"),
            "foliage_bounds.wgsl",
            &[],
        )?;
        let layout = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("foliage bounds bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                storage_entry(1, true),
                storage_entry(2, true),
                storage_entry(3, true),
                storage_entry(4, true),
                storage_entry(5, true),
                storage_entry(6, false),
                storage_entry(7, true),
            ],
        });
        let pl = d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("foliage bounds"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = d.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("foliage bounds"),
            layout: Some(&pl),
            module: &module,
            entry_point: Some("bounds_pass"),
            compilation_options: Default::default(),
            cache: None,
        });
        let buffer = |label: &str, bytes: &[u8], usage: wgpu::BufferUsages| {
            let b = d.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: (bytes.len() as u64).max(16),
                usage: usage | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            if !bytes.is_empty() {
                device.queue.write_buffer(&b, 0, bytes);
            }
            b
        };
        let storage = wgpu::BufferUsages::STORAGE;
        let n = slots.len() as u32;
        let uniform = BoundsParams {
            counts: [n, ROW, (packed.boxes.len() / 3) as u32, 0],
        };
        let params = buffer(
            "foliage bounds params",
            &bytes_of(uniform.counts.into_iter()),
            wgpu::BufferUsages::UNIFORM,
        );
        let clusters = buffer(
            "foliage bounds clusters",
            &bytes_of(packed.clusters.iter().flatten().copied()),
            storage,
        );
        let spheres = buffer(
            "foliage bounds spheres",
            &bytes_of(packed.spheres.iter().flatten().copied()),
            storage,
        );
        let boxes = buffer(
            "foliage bounds boxes",
            &bytes_of(packed.boxes.iter().flatten().copied()),
            storage,
        );
        let work = buffer(
            "foliage bounds work",
            &bytes_of(slots.iter().flat_map(|s| [s.bone_base, s.cluster, s.instance, 0])),
            storage,
        );
        let extras = buffer(
            "foliage bounds extras",
            &vec![0u8; instances.max(1) * 16],
            storage,
        );
        let radii = d.create_buffer(&wgpu::BufferDescriptor {
            label: Some("foliage bounds radii"),
            size: (u64::from(n) * 16).max(16),
            usage: storage | wgpu::BufferUsages::COPY_SRC | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Ok(Self {
            pipeline,
            layout,
            params,
            clusters,
            spheres,
            boxes,
            work,
            extras,
            radii,
            slots: n,
        })
    }

    /// Sets each instance's extra radius (flutter amplitude plus the ground wave, metres).
    pub fn set_extras(&self, device: &RenderDevice, extras_m: &[f32]) {
        let words: Vec<u32> = extras_m.iter().flat_map(|x| [x.to_bits(), 0, 0, 0]).collect();
        let max = (self.extras.size() / 4) as usize;
        device
            .queue
            .write_buffer(&self.extras, 0, &bytes_of(words.into_iter().take(max)));
    }

    /// Records the pass reading `bones` (the bone pass's output) into `encoder`.
    pub fn record(&self, device: &RenderDevice, encoder: &mut wgpu::CommandEncoder, bones: &wgpu::Buffer) {
        let _span = tracing::trace_span!("foliage_dynamics::bounds_pass", slots = self.slots).entered();
        if self.slots == 0 {
            return;
        }
        let group = device.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("foliage bounds"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: self.params.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: self.clusters.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: self.spheres.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: self.work.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: self.extras.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 5,
                    resource: bones.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 6,
                    resource: self.radii.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 7,
                    resource: self.boxes.as_entire_binding(),
                },
            ],
        });
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("foliage bounds"),
            timestamp_writes: None,
        });
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, &group, &[]);
        let groups = self.slots.div_ceil(64);
        let x = groups.min(ROW / 64);
        let y = groups.div_ceil(x);
        pass.dispatch_workgroups(x, y, 1);
    }

    /// The radii buffer: per slot `[previous, current, max(previous, current), 0]`.
    pub fn radii_buffer(&self) -> &wgpu::Buffer {
        &self.radii
    }

    /// Reads the radii back (tests and the agent).
    ///
    /// # Errors
    ///
    /// [`RenderError::Poll`] or [`RenderError::Readback`] when the readback fails.
    pub fn read_radii(&self, device: &RenderDevice) -> Result<Vec<[f32; 4]>, RenderError> {
        let d = &device.device;
        let size = self.radii.size();
        let staging = d.create_buffer(&wgpu::BufferDescriptor {
            label: Some("foliage bounds readback"),
            size,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut encoder = d.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("foliage bounds readback"),
        });
        encoder.copy_buffer_to_buffer(&self.radii, 0, &staging, 0, size);
        device.queue.submit([encoder.finish()]);
        let (tx, rx) = std::sync::mpsc::channel();
        staging.slice(..).map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        device
            .tracked()
            .poll(wgpu::PollType::wait_indefinitely())
            .map_err(RenderError::Poll)?;
        rx.recv()
            .map_err(|_| RenderError::Readback("map callback dropped".into()))?
            .map_err(|e| RenderError::Readback(e.to_string()))?;
        let bytes = staging
            .slice(..)
            .get_mapped_range()
            .map_err(|e| RenderError::Readback(e.to_string()))?
            .to_vec();
        staging.unmap();
        let (words, _) = bytes.as_chunks::<4>();
        let floats: Vec<f32> = words.iter().map(|b| f32::from_le_bytes(*b)).collect();
        let (radii, _) = floats.as_chunks::<4>();
        Ok(radii.iter().take(self.slots as usize).copied().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::foliage_dynamics::{
        ClusterGroupBounds, NO_PARENT, PlantBone, PlantCylinder, PlantRuntimeParams, VertexBinding,
    };

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> f32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 40) as f32 / (1u64 << 24) as f32
        }
        fn signed(&mut self) -> f32 {
            2.0 * self.next() - 1.0
        }
    }

    /// A five-bone chain with a side branch, 40 vertices per bone (a third of them blended to the
    /// parent) and six clusters that mix bones.
    fn plant(rng: &mut Rng) -> (PlantDynamics, Vec<[f32; 3]>, Vec<Vec<u32>>) {
        let parents = [NO_PARENT, 0, 1, 2, 1];
        let pivots = [
            [0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0],
            [0.0, 2.0, 0.0],
            [0.0, 3.0, 0.0],
            [0.0, 2.0, 0.0],
        ];
        let tips = [
            [0.0, 1.0, 0.0],
            [0.0, 2.0, 0.0],
            [0.0, 3.0, 0.0],
            [0.0, 4.0, 0.0],
            [1.0, 2.5, 0.0],
        ];
        let bones: Vec<PlantBone> = (0..5)
            .map(|b| PlantBone {
                parent: parents[b],
                pivot: pivots[b],
                tip: tips[b],
                axis0: [1.0, 0.0, 0.0],
                radius_m: 0.05,
                capsule_radius_m: 0.1,
                mass_kg: 1.0,
                stiffness: 100.0,
                drag_area_m2: 0.1,
                center_of_pressure: tips[b],
                section_modulus_m3: 1e-4,
                sample: 0,
                depth: b.min(3) as u8,
            })
            .collect();
        let mut positions = Vec::new();
        let mut binding = Vec::new();
        for (b, bone) in bones.iter().enumerate() {
            for _ in 0..40 {
                let t = rng.next();
                let p =
                    [0, 1, 2].map(|k| bone.pivot[k] + t * (bone.tip[k] - bone.pivot[k]) + 0.3 * rng.signed());
                positions.push(p);
                let blend = b > 0 && rng.next() < 0.33;
                binding.push(VertexBinding {
                    bone: b as u16,
                    parent_weight: if blend { (rng.next() * 255.0) as u8 } else { 0 },
                });
            }
        }
        let nv = positions.len() as u32;
        let clusters: Vec<Vec<u32>> = (0..6)
            .map(|c| (0..nv).filter(|v| (v * 7 + c) % 6 == 0 || v / 40 == c).collect())
            .collect();
        let model = PlantDynamics {
            preset: "shrub".into(),
            params: PlantRuntimeParams {
                drag_coefficient: 1.0,
                reconfiguration_exponent: -0.5,
                leaf_width_m: 0.05,
                alpha_max_rad: 1.2,
                modulus_of_rupture_pa: 5e7,
                breakable: false,
            },
            bones,
            total_mass_kg: 5.0,
            cylinder: PlantCylinder {
                base: [0.0; 3],
                radius: 1.5,
                height: 4.0,
            },
            sample_points: vec![[0.0; 3]],
            modes: Vec::new(),
            angle_shapes: Vec::new(),
            displacement_shapes: Vec::new(),
            wind_projections: Vec::new(),
            residual: vec![[[0.0; 3]; 2]; 5],
            cluster_groups: ClusterGroupBounds::default(),
            binding,
        };
        (model, positions, clusters)
    }

    fn random_quat(rng: &mut Rng, max_angle: f32) -> [f32; 4] {
        let axis = [rng.signed(), rng.signed(), rng.signed()];
        let l = len3(axis).max(1e-6);
        let half = 0.5 * max_angle * rng.next();
        let s = half.sin() / l;
        [axis[0] * s, axis[1] * s, axis[2] * s, half.cos()]
    }

    /// Spec 141 § 8.1 on the GPU (lavapipe): the bounds pass equals its `f32` CPU mirror, and every
    /// blended vertex of every instance lies within its cluster's radius on both ticks, for random
    /// bone rotations up to 1.5 rad and pivots moved up to 0.5 m.
    #[test]
    fn gpu_bounds_match_mirror_and_contain_vertices() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let (model, positions, clusters) = plant(&mut rng);
        let refs: Vec<&[u32]> = clusters.iter().map(Vec::as_slice).collect();
        let table = ClusterMotionTable::new(&model, &positions, &refs).expect("table");
        let packed = pack_cluster_tables(&[(&model, &table)]);
        let nb = model.bones.len();
        let instances = 7usize;
        let mut bones: Vec<[f32; 4]> = Vec::new();
        for _ in 0..instances * nb {
            for _ in 0..2 {
                bones.push(random_quat(&mut rng, 1.5));
                bones.push([0.5 * rng.signed(), 0.5 * rng.signed(), 0.5 * rng.signed(), 1.0]);
            }
        }
        // Pivots are stored absolute: add each bone's rest pivot.
        for i in 0..instances {
            for b in 0..nb {
                let rest = model.bones[b].pivot;
                for slot in [1usize, 3] {
                    let p = &mut bones[(i * nb + b) * 4 + slot];
                    for (pk, rk) in p.iter_mut().zip(rest) {
                        *pk += rk;
                    }
                }
            }
        }
        let slots: Vec<BoundsSlot> = (0..instances)
            .flat_map(|i| {
                (0..clusters.len()).map(move |c| BoundsSlot {
                    bone_base: (i * nb) as u32,
                    cluster: c as u32,
                    instance: i as u32,
                })
            })
            .collect();
        let extras: Vec<f32> = (0..instances).map(|i| 0.01 * i as f32).collect();
        let device = crate::device::test_device();
        let pass = FoliageBoundsGpu::new(&device, &packed, &slots, instances).expect("pass");
        pass.set_extras(&device, &extras);
        let bone_bytes: Vec<u8> = bones.iter().flatten().flat_map(|x| x.to_le_bytes()).collect();
        let bone_buffer = device.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("test bones"),
            size: bone_bytes.len() as u64,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        device.queue.write_buffer(&bone_buffer, 0, &bone_bytes);
        let mut encoder = device
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("bounds test"),
            });
        pass.record(&device, &mut encoder, &bone_buffer);
        device.queue.submit([encoder.finish()]);
        let radii = pass.read_radii(&device).expect("radii");
        assert_eq!(radii.len(), slots.len());
        let mut checked = 0;
        for (slot, got) in slots.iter().zip(&radii) {
            let want = mirror_radius(
                &packed,
                slot.cluster as usize,
                &bones,
                slot.bone_base,
                extras[slot.instance as usize],
            );
            for t in 0..2 {
                assert!(
                    (got[t] - want[t]).abs() <= 1e-5 * want[t].max(1.0),
                    "{slot:?} tick {t}: gpu {} mirror {}",
                    got[t],
                    want[t]
                );
            }
            assert_eq!(got[2], got[0].max(got[1]));
            // Every vertex of the cluster, posed in f64 from the same quaternions.
            for &v in &clusters[slot.cluster as usize] {
                let v = v as usize;
                let bind = model.binding[v];
                let b = usize::from(bind.bone);
                let w = f64::from(bind.parent_weight) / 255.0;
                let x = positions[v].map(f64::from);
                for (t, slot_q) in [(0usize, 0usize), (1, 2)] {
                    let moved = |bone: usize| {
                        let rec = (slot.bone_base as usize + bone) * 4 + slot_q;
                        let q = bones[rec].map(f64::from);
                        let p = bones[rec + 1].map(f64::from);
                        let rest = model.bones[bone].pivot.map(f64::from);
                        let e = [0, 1, 2].map(|k| x[k] - rest[k]);
                        let r = quat_rotate(q.map(|c| c as f32), e.map(|c| c as f32)).map(f64::from);
                        [0, 1, 2].map(|k| r[k] + p[k] - x[k])
                    };
                    let own = moved(b);
                    let parent = model.bones[b].parent;
                    let d = if parent != NO_PARENT && w > 0.0 {
                        let par = moved(usize::from(parent));
                        [0, 1, 2].map(|k| (1.0 - w) * own[k] + w * par[k])
                    } else {
                        own
                    };
                    let dist = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt();
                    assert!(
                        dist <= f64::from(got[t]),
                        "{slot:?} tick {t}: vertex {v} moved {dist}, radius {}",
                        got[t]
                    );
                    checked += 1;
                }
            }
        }
        assert!(checked > 1000);
    }

    #[test]
    fn packing_names_every_sphere_once() {
        let mut rng = Rng(7);
        let (model, positions, clusters) = plant(&mut rng);
        let refs: Vec<&[u32]> = clusters.iter().map(Vec::as_slice).collect();
        let table = ClusterMotionTable::new(&model, &positions, &refs).expect("table");
        let packed = pack_cluster_tables(&[(&model, &table), (&model, &table)]);
        assert_eq!(packed.species_first_cluster, vec![0, clusters.len() as u32]);
        assert_eq!(packed.clusters.len(), 2 * clusters.len());
        let spheres: u32 = packed.clusters.iter().map(|c| c[1]).sum();
        assert_eq!(2 * spheres as usize, packed.spheres.len());
        // Rest bones give a zero radius plus the margin.
        let mut rest_bones = Vec::new();
        for b in &model.bones {
            for _ in 0..2 {
                rest_bones.push([0.0, 0.0, 0.0, 1.0]);
                rest_bones.push([b.pivot[0], b.pivot[1], b.pivot[2], 1.0]);
            }
        }
        for c in 0..clusters.len() {
            let r = mirror_radius(&packed, c, &rest_bones, 0, 0.0);
            assert!(r[0] < 1e-5 && r[1] < 1e-5, "{r:?}");
        }
        assert!(mirror_radius(&packed, 999, &rest_bones, 0, 0.0)[0].is_infinite());
    }

    /// Spec 141 § 14 on the GPU: a 2 m × 1 cm leaf aligned with the bone's rotation axis (both
    /// axis-aligned and 45° rotated in XZ) stays within 2× of true max in both the GPU pass and
    /// `mirror_radius`, while containing every vertex.
    #[test]
    fn thin_leaf_gpu_bounds_match_mirror_and_stay_within_two_x() {
        let mut rng = Rng(0x1234_5678);
        let (mut model, _, _) = plant(&mut rng);
        for (label, rot_angle) in [
            ("axis-aligned", 0.0f32),
            ("diagonal-45deg", std::f32::consts::FRAC_PI_4),
        ] {
            let (s, c) = rot_angle.sin_cos();
            let rot_y = |p: [f32; 3]| [c * p[0] + s * p[2], p[1], -s * p[0] + c * p[2]];
            let positions = [
                rot_y([-1.0, 0.0, 0.0]),
                rot_y([1.0, 0.0, 0.0]),
                rot_y([0.0, 0.01, 0.0]),
            ];
            model.binding = vec![
                VertexBinding {
                    bone: 0,
                    parent_weight: 0,
                };
                3
            ];
            let cluster = [0u32, 1, 2];
            let table = ClusterMotionTable::new(&model, &positions, &[&cluster[..]]).expect("table");
            let packed = pack_cluster_tables(&[(&model, &table)]);
            // Rotate by 0.1 rad about the leaf's long axis `rot_y([1, 0, 0])`.
            let axis = rot_y([1.0, 0.0, 0.0]);
            let half = 0.05f32;
            let q = [
                axis[0] * half.sin(),
                axis[1] * half.sin(),
                axis[2] * half.sin(),
                half.cos(),
            ];
            let mut bones = Vec::new();
            for b in &model.bones {
                for _ in 0..2 {
                    bones.push(q);
                    bones.push([b.pivot[0], b.pivot[1], b.pivot[2], 1.0]);
                }
            }
            let mirror = mirror_radius(&packed, 0, &bones, 0, 0.0);
            let actual = positions
                .iter()
                .map(|&p| {
                    let r = quat_rotate(q, p);
                    len3([r[0] - p[0], r[1] - p[1], r[2] - p[2]])
                })
                .fold(0.0f32, f32::max);
            assert!(actual > 1e-4, "{label}: actual {actual}");
            assert!(
                mirror[0] >= actual,
                "{label}: mirror {} < actual {actual}",
                mirror[0]
            );
            assert!(
                mirror[0] <= 2.0 * actual,
                "{label}: mirror {} / actual {actual} = {:.2}x",
                mirror[0],
                mirror[0] / actual
            );
            let device = crate::device::test_device();
            let slot = [BoundsSlot {
                bone_base: 0,
                cluster: 0,
                instance: 0,
            }];
            let pass = FoliageBoundsGpu::new(&device, &packed, &slot, 1).expect("pass");
            let bone_bytes: Vec<u8> = bones.iter().flatten().flat_map(|x| x.to_le_bytes()).collect();
            let bone_buffer = device.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("thin leaf test bones"),
                size: bone_bytes.len() as u64,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            device.queue.write_buffer(&bone_buffer, 0, &bone_bytes);
            let mut encoder = device
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("thin leaf bounds"),
                });
            pass.record(&device, &mut encoder, &bone_buffer);
            device.queue.submit([encoder.finish()]);
            let radii = pass.read_radii(&device).expect("radii");
            assert!(
                (radii[0][0] - mirror[0]).abs() <= 1e-5,
                "{label}: gpu {:?} mirror {:?}",
                radii[0],
                mirror
            );
            assert!(
                radii[0][2] >= actual && radii[0][2] <= 2.0 * actual,
                "{label}: gpu {:?}",
                radii[0]
            );
        }
    }
}
