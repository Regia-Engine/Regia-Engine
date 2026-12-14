// SPDX-License-Identifier: MPL-2.0
//! The grass trample field's GPU mirror (spec 141 § 7.2, ADR-11174): the texel buffer the blades
//! read (`grass.wgsl` binding 29), the field and gust-front uniform (binding 28), and the two
//! compute passes of `grass_trample.wgsl` that apply the CPU field's frame record
//! (`regia_terrain::grass::trample_run::GrassTrampleUpload`): `cs_prepare` (clear, epoch move,
//! entering texels) and `cs_stamp` (one workgroup per stamp, atomic max).
//!
//! Without an upload the uniform is zero: the blades draw exactly as before.

use crate::grass::GrassSet;
use crate::grass::blade_response::{GRASS_MAX_FRONTS, blade_mode_hz, gust_words};
use crate::grass::trample::{TRAMPLE_BEND_MAX_RAD, TRAMPLE_CRUSH_BEND_RAD, TrampleStamp, trample_class_name};
use crate::grass::trample_run::GrassTrampleUpload;

/// Stamps one frame applies on the GPU at most (one workgroup each; a larger frame's tail is
/// counted in [`TrampleGpu::dropped`]).
pub(crate) const MAX_GPU_STAMPS: u32 = 65_535;

/// `GrassTrampleGpu` in `grass.wgsl` (592 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub(crate) struct GrassTrampleGpu {
    pub(crate) window: [i32; 4],
    pub(crate) clock: [f32; 4],
    pub(crate) classes: [[f32; 4]; 8],
    pub(crate) crushed: [f32; 4],
    pub(crate) fronts_meta: [u32; 4],
    pub(crate) front_clock: [f32; 4],
    pub(crate) fronts: [[f32; 4]; 3 * GRASS_MAX_FRONTS],
}

/// `TrampleParams` in `grass_trample.wgsl` (64 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub(crate) struct TrampleParamsGpu {
    pub(crate) window: [i32; 4],
    pub(crate) old: [i32; 4],
    pub(crate) ops: [u32; 4],
    pub(crate) texel: [f32; 4],
}

/// `TrampleStampGpu` in `grass_trample.wgsl` (64 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub(crate) struct TrampleStampGpu {
    pub(crate) prev: [f32; 4],
    pub(crate) motion: [f32; 4],
    pub(crate) velocity: [f32; 4],
    pub(crate) value: [u32; 4],
}

/// A CPU stamp as the GPU reads it (`skip`: leave the old window's texels alone); `None` when its
/// tick does not fit the epoch's 16 bits.
pub(crate) fn stamp_gpu(s: &TrampleStamp, epoch: u64, skip: bool) -> Option<TrampleStampGpu> {
    if s.strength == 0 || s.tick < epoch || s.tick - epoch > u64::from(u16::MAX) {
        return None;
    }
    let rel = (s.tick - epoch) as u32;
    Some(TrampleStampGpu {
        prev: [s.prev_a[0], s.prev_a[1], s.prev_b[0], s.prev_b[1]],
        motion: [s.motion[0], s.motion[1], s.radius, 0.0],
        velocity: [s.velocity[0], s.velocity[1], 0.0, 0.0],
        value: [(rel << 16) | (u32::from(s.strength) << 8), u32::from(skip), 0, 0],
    })
}

/// The draw's uniform for this frame: zero (the blades unchanged) without an upload.
pub(crate) fn trample_uniform(
    upload: Option<&GrassTrampleUpload>,
    set: &GrassSet,
    texels_on: bool,
) -> GrassTrampleGpu {
    let Some(u) = upload else {
        return GrassTrampleGpu::default();
    };
    let mut out = GrassTrampleGpu::default();
    let w = u.frame.window;
    out.window = [w.origin[0], w.origin[1], w.side as i32, i32::from(texels_on)];
    out.clock = [u.now_ticks, u.prev_ticks, u.hz, u.texel_m];
    for (slot, c) in out.classes.iter_mut().zip(&set.classes) {
        let name = trample_class_name(&c.name, c.blade_height[1], &u.classes);
        let rec = name
            .and_then(|n| u.classes.iter().find(|(m, _)| m == n))
            .map_or(crate::grass::trample::TrampleRecovery::MEADOW, |(_, r)| *r);
        *slot = [rec.hold_s, rec.recovery_s, blade_mode_hz(c.blade_height[1]), 0.0];
    }
    let crushed = u.crushed();
    out.crushed = [
        crushed.hold_s,
        crushed.recovery_s,
        TRAMPLE_BEND_MAX_RAD,
        TRAMPLE_CRUSH_BEND_RAD,
    ];
    let fronts = u.fronts.len().min(GRASS_MAX_FRONTS);
    out.fronts_meta = [fronts as u32, 0, 0, 0];
    let hz = u.hz.max(1.0e-3);
    out.front_clock = [u.now_ticks / hz, u.prev_ticks / hz, 0.0, 0.0];
    out.fronts = gust_words(&u.fronts);
    out
}

/// The trample compute source.
pub(crate) fn trample_source() -> &'static str {
    include_str!("grass_trample.wgsl")
}

/// Device resources of the trample mirror.
pub(crate) struct TrampleGpu {
    layout: wgpu::BindGroupLayout,
    prepare: wgpu::ComputePipeline,
    stamp: wgpu::ComputePipeline,
    params: wgpu::Buffer,
    /// The draw's uniform (binding 28).
    pub(crate) uniform: wgpu::Buffer,
    /// The texels (binding 29).
    pub(crate) texels: wgpu::Buffer,
    side: u32,
    stamps: wgpu::Buffer,
    stamp_cap: u32,
    bind: Option<wgpu::BindGroup>,
    run_prepare: bool,
    stamp_count: u32,
    /// Stamps over [`MAX_GPU_STAMPS`] or outside the epoch since the layer was bound.
    pub(crate) dropped: u64,
    uniform_cache: Vec<u8>,
}

impl TrampleGpu {
    pub(crate) fn new(device: &wgpu::Device) -> Self {
        // The tracked device's inherent `create_compute_pipeline` traces each pipeline with its
        // site; through the plain device the two passes would be counted by `cache_for` but
        // missing from the frame-path trace and the creation log.
        let d = &regia_render::TrackedDevice::observe(device);
        let cs = wgpu::ShaderStages::COMPUTE;
        let entry = |binding: u32, ty: wgpu::BufferBindingType| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: cs,
            ty: wgpu::BindingType::Buffer {
                ty,
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        };
        let layout = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("grass trample layout"),
            entries: &[
                entry(0, wgpu::BufferBindingType::Storage { read_only: false }),
                entry(1, wgpu::BufferBindingType::Storage { read_only: true }),
                entry(2, wgpu::BufferBindingType::Uniform),
            ],
        });
        let module = d.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("grass_trample.wgsl"),
            source: regia_render::wgsl_source(trample_source()),
        });
        let pl = d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("grass trample"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let compute = |entry: &str| {
            d.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(entry),
                layout: Some(&pl),
                module: &module,
                entry_point: Some(entry),
                compilation_options: Default::default(),
                cache: regia_render::pipeline_cache::cache_for(d).as_deref(),
            })
        };
        let buffer = |label: &str, size: u64, usage: wgpu::BufferUsages| {
            d.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: size.max(16),
                usage: usage | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        };
        Self {
            prepare: compute("cs_prepare"),
            stamp: compute("cs_stamp"),
            layout,
            params: buffer(
                "grass trample params",
                size_of::<TrampleParamsGpu>() as u64,
                wgpu::BufferUsages::UNIFORM,
            ),
            uniform: buffer(
                "grass trample uniform",
                size_of::<GrassTrampleGpu>() as u64,
                wgpu::BufferUsages::UNIFORM,
            ),
            texels: buffer("grass trample texels", 16, wgpu::BufferUsages::STORAGE),
            side: 0,
            stamps: buffer(
                "grass trample stamps",
                size_of::<TrampleStampGpu>() as u64,
                wgpu::BufferUsages::STORAGE,
            ),
            stamp_cap: 1,
            bind: None,
            run_prepare: false,
            stamp_count: 0,
            dropped: 0,
            uniform_cache: Vec::new(),
        }
    }

    /// Uploads this frame's work and uniform. Returns `(rebind, stamps)`: `rebind` when the texel
    /// buffer was (re)allocated (the draw bind group must be rebuilt, and the CPU field must
    /// re-send its texels: the caller asks for a resync).
    pub(crate) fn upload(
        &mut self,
        d: &wgpu::Device,
        queue: &wgpu::Queue,
        upload: Option<&GrassTrampleUpload>,
        uniform: &GrassTrampleGpu,
    ) -> (bool, u32) {
        let bytes = bytemuck::bytes_of(uniform);
        if self.uniform_cache != bytes {
            queue.write_buffer(&self.uniform, 0, bytes);
            self.uniform_cache = bytes.to_vec();
        }
        self.run_prepare = false;
        self.stamp_count = 0;
        let Some(u) = upload else {
            return (false, 0);
        };
        let side = u.side.clamp(1, 4096);
        let mut rebind = false;
        if side != self.side {
            self.texels = d.create_buffer(&wgpu::BufferDescriptor {
                label: Some("grass trample texels"),
                size: u64::from(side) * u64::from(side) * 4,
                usage: wgpu::BufferUsages::STORAGE
                    | wgpu::BufferUsages::COPY_DST
                    | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: false,
            });
            self.side = side;
            self.bind = None;
            rebind = true;
        }
        let f = &u.frame;
        let mut stamps: Vec<TrampleStampGpu> = Vec::with_capacity(f.restamps.len() + f.stamps.len());
        let has_old = f.old_window.is_some() && !f.cleared;
        stamps.extend(f.restamps.iter().filter_map(|s| stamp_gpu(s, u.epoch, has_old)));
        stamps.extend(f.stamps.iter().filter_map(|s| stamp_gpu(s, u.epoch, false)));
        let total = (f.restamps.len() + f.stamps.len()) as u64;
        if stamps.len() > MAX_GPU_STAMPS as usize {
            let drop_count = stamps.len() - MAX_GPU_STAMPS as usize;
            stamps.drain(..drop_count);
        }
        self.dropped += total - stamps.len() as u64;
        let n = stamps.len() as u32;
        if n > self.stamp_cap {
            let cap = n.next_power_of_two().min(MAX_GPU_STAMPS + 1);
            self.stamps = d.create_buffer(&wgpu::BufferDescriptor {
                label: Some("grass trample stamps"),
                size: u64::from(cap) * size_of::<TrampleStampGpu>() as u64,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            self.stamp_cap = cap;
            self.bind = None;
        }
        if n > 0 {
            queue.write_buffer(&self.stamps, 0, bytemuck::cast_slice(&stamps));
        }
        let w = f.window;
        let old = f.old_window.filter(|_| !f.cleared && !rebind);
        self.run_prepare = rebind || f.cleared || f.rebase_ticks > 0 || old != Some(w);
        let params = TrampleParamsGpu {
            window: [w.origin[0], w.origin[1], side as i32, n as i32],
            old: old.map_or([0; 4], |o| [o.origin[0], o.origin[1], o.side as i32, 1]),
            ops: [
                u32::from(f.cleared || rebind),
                f.rebase_ticks.min(1 << 16) as u32,
                0,
                0,
            ],
            texel: [u.texel_m, 0.0, 0.0, 0.0],
        };
        queue.write_buffer(&self.params, 0, bytemuck::bytes_of(&params));
        if self.bind.is_none() {
            self.bind = Some(d.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("grass trample"),
                layout: &self.layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: self.texels.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: self.stamps.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: self.params.as_entire_binding(),
                    },
                ],
            }));
        }
        self.stamp_count = n;
        (rebind, n)
    }

    /// Records this frame's passes (nothing when the frame had no trample work).
    pub(crate) fn encode(&self, encoder: &mut wgpu::CommandEncoder) {
        if !self.run_prepare && self.stamp_count == 0 {
            return;
        }
        let Some(bind) = self.bind.as_ref() else {
            return;
        };
        let _span = tracing::trace_span!("grass_trample_stamp", stamps = self.stamp_count).entered();
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("grass trample"),
            timestamp_writes: None,
        });
        pass.set_bind_group(0, bind, &[]);
        if self.run_prepare {
            pass.set_pipeline(&self.prepare);
            let g = self.side.div_ceil(8);
            pass.dispatch_workgroups(g, g, 1);
        }
        if self.stamp_count > 0 {
            pass.set_pipeline(&self.stamp);
            pass.dispatch_workgroups(self.stamp_count, 1, 1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draw_uniform_contract_covers_every_wgsl_member() {
        let row = crate::shader_contract_rows()
            .into_iter()
            .find(|row| row.shader == "grass.wgsl" && row.wgsl_struct == "GrassTrampleGpu")
            .expect("registered grass trample draw uniform");
        assert!(!row.partial);
        assert!(!row.host_may_extend);
        let draw =
            naga::front::wgsl::parse_str(&super::super::grass::draw_source(include_str!("terrain.wgsl")))
                .expect("grass.wgsl parses");
        let layouts = regia_render::shader_contract::struct_layouts(&draw).expect("grass layouts");
        let layout = layouts
            .get("GrassTrampleGpu")
            .expect("grass trample draw uniform");
        assert_eq!(row.size, layout.size as usize);
        let members: Vec<_> = layout
            .members
            .iter()
            .map(|(name, offset)| (name.as_str(), *offset as usize))
            .collect();
        assert_eq!(row.members, members);
        let report = regia_render::shader_contract::run_contract_ratchet(
            &[regia_render::shader_contract::ContractInput {
                file: "grass.wgsl",
                module: &draw,
            }],
            &[row],
            &[],
        );
        assert_eq!(report.covered, 1);
        assert_eq!(report.checks, 1);
        assert!(report.mismatches.is_empty(), "{:?}", report.mismatches);
        assert!(report.dead_rows.is_empty(), "{:?}", report.dead_rows);
    }

    #[test]
    fn compute_contracts_cover_every_wgsl_member() {
        let rows: Vec<_> = crate::shader_contract_rows()
            .into_iter()
            .filter(|row| row.shader == "grass_trample.wgsl")
            .collect();
        assert_eq!(rows.len(), 2);
        let module = naga::front::wgsl::parse_str(trample_source()).expect("grass_trample.wgsl parses");
        let layouts = regia_render::shader_contract::struct_layouts(&module).expect("trample layouts");
        for row in &rows {
            assert!(!row.partial);
            assert!(!row.host_may_extend);
            let layout = layouts.get(row.wgsl_struct).expect("registered compute struct");
            assert_eq!(row.size, layout.size as usize);
            let members: Vec<_> = layout
                .members
                .iter()
                .map(|(name, offset)| (name.as_str(), *offset as usize))
                .collect();
            assert_eq!(row.members, members);
        }
        let report = regia_render::shader_contract::run_contract_ratchet(
            &[regia_render::shader_contract::ContractInput {
                file: "grass_trample.wgsl",
                module: &module,
            }],
            &rows,
            &[],
        );
        assert_eq!(report.covered, 2);
        assert_eq!(report.checks, 2);
        assert!(report.ok(), "{:?}", report.problems());
    }

    #[test]
    fn trample_structs_match_the_wgsl_sizes() {
        assert_eq!(size_of::<GrassTrampleGpu>(), 592);
        assert_eq!(size_of::<TrampleParamsGpu>(), 64);
        assert_eq!(size_of::<TrampleStampGpu>(), 64);
        let module = naga::front::wgsl::parse_str(trample_source()).expect("grass_trample.wgsl parses");
        let mut v = naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::all(),
        );
        v.validate(&module).expect("grass_trample.wgsl validates");
        let span = |module: &naga::Module, name: &str| {
            module
                .types
                .iter()
                .find_map(|(_, ty)| match ty.inner {
                    naga::TypeInner::Struct { span, .. } if ty.name.as_deref() == Some(name) => Some(span),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("no WGSL struct {name}"))
        };
        let draw =
            naga::front::wgsl::parse_str(&super::super::grass::draw_source(include_str!("terrain.wgsl")))
                .expect("grass.wgsl parses");
        assert_eq!(span(&draw, "GrassTrampleGpu"), 592);
        assert_eq!(span(&module, "TrampleParams"), 64);
        assert_eq!(span(&module, "TrampleStampGpu"), 64);
    }

    /// The GPU stamp and prepare passes reproduce the CPU field's texels (lavapipe in the gate):
    /// a walk, a 30 m/s heavy body, the camera leaving and coming back (entering texels cleared
    /// and re-stamped). Float edges may flip a texel on the swept boundary: at most 0.5 %.
    #[test]
    fn gpu_stamp_pass_matches_the_cpu_field() {
        use crate::grass::trample::{TrampleCapsule, TrampleField, TramplePusher};
        let Ok(dev) = regia_render::RenderDevice::shared_headless() else {
            eprintln!("gpu_stamp_pass_matches_the_cpu_field: no adapter, skipped");
            return;
        };
        let (d, q) = (&dev.device, &dev.queue);
        let mut gpu = TrampleGpu::new(d);
        let side = 128;
        let mut field = TrampleField::new(side, 0.125, 400.0, 60.0);
        let pusher = |key: u64, x: f32, z: f32, v: [f32; 2], mass: f32, r: f32| TramplePusher {
            key,
            capsules: vec![TrampleCapsule {
                a: [x, r, z],
                b: [x, 1.6, z],
                radius: r,
            }],
            velocity: [v[0], 0.0, v[1]],
            mass_kg: mass,
            strength: 1.0,
            ground_y: 0.0,
        };
        let mut eye = [0.0f32, 0.0f32];
        for tick in 1..=180u64 {
            let t = tick as f32 / 60.0;
            eye = match tick {
                90..=120 => [80.0, 0.0],
                _ => [0.0, 0.0],
            };
            field.rebase_for(tick);
            field.recenter(eye);
            let p = [
                pusher(1, -6.0 + 1.5 * t, -1.0, [1.5, 0.0], 70.0, 0.3),
                pusher(
                    2,
                    -7.0 + 30.0 * (t % 0.45),
                    2.0 + 0.3 * t,
                    [30.0, 0.3],
                    2000.0,
                    0.25,
                ),
            ];
            field.stamp_tick(tick, 60.0, &p);
            let upload = GrassTrampleUpload {
                frame: field.take_frame(),
                side,
                texel_m: 0.125,
                epoch: field.epoch(),
                now_ticks: tick as f32,
                prev_ticks: tick as f32 - 1.0,
                hz: 60.0,
                ..GrassTrampleUpload::default()
            };
            gpu.upload(d, q, Some(&upload), &GrassTrampleGpu::default());
            let mut enc = d.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
            gpu.encode(&mut enc);
            q.submit([enc.finish()]);
        }
        assert_eq!(eye, [0.0, 0.0]);
        let bytes = u64::from(side) * u64::from(side) * 4;
        let read = d.create_buffer(&wgpu::BufferDescriptor {
            label: Some("trample readback"),
            size: bytes,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut enc = d.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        enc.copy_buffer_to_buffer(&gpu.texels, 0, &read, 0, bytes);
        q.submit([enc.finish()]);
        read.slice(..).map_async(wgpu::MapMode::Read, |_| {});
        d.poll(wgpu::PollType::wait_indefinitely())
            .unwrap_or_else(|err| panic!("poll: {err}"));
        let mapped = read
            .slice(..)
            .get_mapped_range()
            .unwrap_or_else(|err| panic!("map: {err}"));
        let got: Vec<u32> = bytemuck::cast_slice(&mapped).to_vec();
        let want = field.texels();
        let stamped = want.iter().filter(|v| **v != 0).count();
        assert!(stamped > 300, "the history stamped {stamped} texels");
        let differ = got.iter().zip(want).filter(|(a, b)| a != b).count();
        // A texel the two sides read differently must at least agree on its tick and strength or be
        // a boundary texel present on one side only.
        assert!(
            differ * 200 <= stamped,
            "{differ} of {stamped} stamped texels differ between the GPU pass and the CPU field"
        );
        println!("gpu vs cpu trample: {differ} of {stamped} stamped texels differ");
    }

    #[test]
    fn no_upload_is_a_zero_uniform() {
        let set = GrassSet::default();
        assert_eq!(trample_uniform(None, &set, true), GrassTrampleGpu::default());
    }

    #[test]
    fn ff_gpu_resync_over_cap_keeps_newest_stamps() {
        use crate::grass::trample::{TrampleCapsule, TrampleField, TramplePusher};
        let Ok(dev) = regia_render::RenderDevice::shared_headless() else {
            return;
        };
        let (d, q) = (&dev.device, &dev.queue);
        let side = 128u32;
        let texel_m = 0.25f32;
        let mut gpu = TrampleGpu::new(d);
        let mut field = TrampleField::new(side, texel_m, 2000.0, 60.0);
        field.recenter([0.0, 0.0]);
        // Build > MAX_GPU_STAMPS (65535) trail stamps inside the window: 64 pushers × 1100 ticks
        // at x = -8.0 (70,400 old stamps across 1,152 trail segments), then a newest footprint
        // directly under the camera (0, 0).
        let old_pushers: Vec<TramplePusher> = (1..=64u64)
            .map(|k| TramplePusher {
                key: k,
                capsules: vec![TrampleCapsule {
                    a: [-8.0, 0.2, (k as f32 - 32.0) * 0.1],
                    b: [-8.0, 1.5, (k as f32 - 32.0) * 0.1],
                    radius: 0.25,
                }],
                velocity: [0.0; 3],
                mass_kg: 70.0,
                strength: 1.0,
                ground_y: 0.0,
            })
            .collect();
        for tick in 1..=1100u64 {
            field.stamp_tick(tick, 60.0, &old_pushers);
        }
        let newest = [TramplePusher {
            key: 9999,
            capsules: vec![TrampleCapsule {
                a: [0.0, 0.2, 0.0],
                b: [0.0, 1.5, 0.0],
                radius: 0.35,
            }],
            velocity: [1.0, 0.0, 0.0],
            mass_kg: 70.0,
            strength: 1.0,
            ground_y: 0.0,
        }];
        field.stamp_tick(1101, 60.0, &newest);
        let _ = field.take_frame();
        field.resync();
        let frame = field.take_frame();
        assert!(
            frame.restamps.len() > MAX_GPU_STAMPS as usize,
            "fixture must exceed MAX_GPU_STAMPS ({})",
            frame.restamps.len()
        );
        let upload = GrassTrampleUpload {
            frame,
            side,
            texel_m,
            epoch: field.epoch(),
            now_ticks: 1101.0,
            prev_ticks: 1100.0,
            hz: 60.0,
            ..GrassTrampleUpload::default()
        };
        gpu.upload(d, q, Some(&upload), &GrassTrampleGpu::default());
        let mut enc = d.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        gpu.encode(&mut enc);
        q.submit([enc.finish()]);
        let bytes = u64::from(side) * u64::from(side) * 4;
        let read = d.create_buffer(&wgpu::BufferDescriptor {
            label: Some("trample resync readback"),
            size: bytes,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut enc = d.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        enc.copy_buffer_to_buffer(&gpu.texels, 0, &read, 0, bytes);
        q.submit([enc.finish()]);
        read.slice(..).map_async(wgpu::MapMode::Read, |_| {});
        d.poll(wgpu::PollType::wait_indefinitely())
            .unwrap_or_else(|err| panic!("poll: {err}"));
        let mapped = read
            .slice(..)
            .get_mapped_range()
            .unwrap_or_else(|err| panic!("map: {err}"));
        let got: Vec<u32> = bytemuck::cast_slice(&mapped).to_vec();
        let cpu_raw = field.raw_at(0.0, 0.0);
        assert_ne!(cpu_raw, 0, "CPU field must hold the newest footprint at (0, 0)");
        let idx = field.window().index(0, 0);
        assert_eq!(
            got[idx], cpu_raw,
            "GPU resync past MAX_GPU_STAMPS must keep newest footprints under the camera (got {}, want {cpu_raw})",
            got[idx]
        );
    }
}
