// SPDX-License-Identifier: MPL-2.0
//! CPU and GPU particle state for one seeded effect (ADR-16460).
//!
//! The CPU side is [`probe_steps_with_forces`](crate::probe::probe_steps_with_forces): the GPU
//! update, including curl, vortex and attractor. The GPU side is the live pool after the same
//! number of steps. A ground-following
//! emitter reads a flat depth plane on the GPU and a flat analytic plane on the CPU.

use regia_core::math::Vec3;
use regia_render::RenderDevice;
use wgpu::util::DeviceExt;

use crate::art::{ArtImage, VfxTexture};
use crate::format::{RenderMode, VFX_FORMAT_VERSION, VfxSystemDef};
use crate::gpu::events::PoolParticle;
use crate::gpu::layout::MAX_EMITTERS;
use crate::gpu::{VfxCamera, VfxGpu, VfxProfile};
use crate::probe::{ProbeSettings, ProbeState, probe_steps_with_forces};
use crate::scene::{VfxLibrary, VfxScene};
use crate::sim::LodInput;

/// Metres and metres per second. The two sides run the same formulas. A software `pow` and
/// `cos` differ by a few ulps, so a nearest match within this bound is the same particle.
pub const STATE_TOLERANCE: f32 = 5e-3;

/// Metres of height. The GPU reads a depth buffer and the CPU probe uses a flat plane. Half a
/// depth pixel at a slant (the ground-ring tests use the same bound). It applies only to an
/// emitter with `ground_follow`. Every other axis stays at [`STATE_TOLERANCE`].
pub const GROUND_HEIGHT_TOLERANCE: f32 = 0.06;

/// Why [`STATE_TOLERANCE`] and [`GROUND_HEIGHT_TOLERANCE`] are the bounds they are.
pub const TOLERANCE_WHY: &str = "Same update formulas, nearest particle of the same emitter. A software pow and cos differ by a few ulps, so position and velocity match within 5e-3 m and m/s. Ground follow reads a depth buffer on the GPU and a flat plane on the CPU, so that height may differ by half a depth pixel (0.06 m); the other axes stay at 5e-3.";

/// Steps of 1/64 s the catalog checks run. Forty steps is 0.625 s, past the blast smoke delay.
pub const PARITY_STEPS: u32 = 40;

const DT: f32 = 1.0 / 64.0;
const DEPTH_SIZE: u32 = 1024;

/// One catalog effect: where it runs and the bound a check uses.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CatalogEntry {
    /// Effect name (`vfx.parity`).
    pub effect: &'static str,
    /// `"gpu"` when the pool is the draw path.
    pub path: &'static str,
    /// `"cpu_probe"` for [`probe_steps_with_forces`].
    pub reference: &'static str,
    /// [`STATE_TOLERANCE`].
    pub tolerance_m: f32,
    /// [`GROUND_HEIGHT_TOLERANCE`].
    pub ground_height_tolerance_m: f32,
    /// [`TOLERANCE_WHY`].
    pub tolerance_why: &'static str,
}

const CATALOG: &[CatalogEntry] = &[
    row("blast"),
    row("ground_ring"),
    row("textured_billboard"),
    row("flipbook"),
    row("flipbook_frame_blend"),
    row("material_graph"),
];

const fn row(effect: &'static str) -> CatalogEntry {
    CatalogEntry {
        effect,
        path: "gpu",
        reference: "cpu_probe",
        tolerance_m: STATE_TOLERANCE,
        ground_height_tolerance_m: GROUND_HEIGHT_TOLERANCE,
        tolerance_why: TOLERANCE_WHY,
    }
}

/// The effects a CPU and a GPU emitter can both run (ADR-16077 batch, plus textured, flipbook
/// and material-graph billboards).
#[must_use]
pub fn catalog() -> &'static [CatalogEntry] {
    CATALOG
}

/// How one emitter is drawn, and whether the pool check covers it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EmitterPath {
    /// `billboard`, `stretched`, `mesh` or `ribbon`.
    pub render: &'static str,
    /// `gpu` for a pool particle, `cpu` for a ribbon strip.
    pub path: &'static str,
    /// The pool check compares this emitter. A ribbon is built on the CPU and is not in the pool.
    pub compared: bool,
}

/// Path of one render mode. Billboard, stretched and mesh particles live in the GPU pool. A
/// ribbon is a CPU strip, so the pool check does not cover it.
#[must_use]
pub fn emitter_path(mode: RenderMode) -> EmitterPath {
    match mode {
        RenderMode::Billboard => EmitterPath {
            render: "billboard",
            path: "gpu",
            compared: true,
        },
        RenderMode::Stretched => EmitterPath {
            render: "stretched",
            path: "gpu",
            compared: true,
        },
        RenderMode::Mesh => EmitterPath {
            render: "mesh",
            path: "gpu",
            compared: true,
        },
        RenderMode::Ribbon => EmitterPath {
            render: "ribbon",
            path: "cpu",
            compared: false,
        },
    }
}

/// One seeded effect after [`check_named`] or [`check_def`].
#[derive(Debug, Clone, PartialEq)]
pub struct ParityReport {
    /// Effect or system name.
    pub effect: String,
    /// `"gpu"`.
    pub path: &'static str,
    /// `"cpu_probe"`.
    pub reference: &'static str,
    /// [`STATE_TOLERANCE`].
    pub tolerance_m: f32,
    /// [`GROUND_HEIGHT_TOLERANCE`].
    pub ground_height_tolerance_m: f32,
    /// Largest gap on position (except a ground-follow height), velocity, age and life.
    pub max_error_m: f32,
    /// Largest ground-follow height gap. Zero when no emitter follows the ground.
    pub max_height_error_m: f32,
    /// Live CPU particles.
    pub cpu_live: usize,
    /// Live GPU particles.
    pub gpu_live: usize,
    /// Counts match and both gaps are inside their bounds.
    pub pass: bool,
}

/// Runs a catalog effect on both paths.
///
/// # Errors
///
/// A string when `effect` is not in [`catalog`], `steps` is `0` or above 600, or the GPU or
/// the effect definition refuses the run.
pub fn check_named(device: &RenderDevice, effect: &str, steps: u32) -> Result<ParityReport, String> {
    if !CATALOG.iter().any(|row| row.effect == effect) {
        return Err(format!("unknown parity effect `{effect}`"));
    }
    let (def, setup) = fixture(effect)?;
    run(device, effect, &def, steps, setup)
}

/// Runs `def` on both paths. The caller registers any texture or graph the draw needs; the
/// pool does not read them. An emitter with `ground_follow` is played over a flat depth plane.
///
/// # Errors
///
/// A string when `steps` is `0` or above 600, or the GPU refuses the run.
pub fn check_def(
    device: &RenderDevice,
    effect: &str,
    def: &VfxSystemDef,
    steps: u32,
) -> Result<ParityReport, String> {
    run(device, effect, def, steps, Setup::Plain)
}

#[derive(Clone, Copy)]
enum Setup {
    Plain,
    Texture,
    Graph,
}

fn fixture(effect: &str) -> Result<(VfxSystemDef, Setup), String> {
    match effect {
        "blast" => Ok((crate::blasts::blast(), Setup::Plain)),
        "ground_ring" => Ok((crate::blasts::ground_ring(), Setup::Plain)),
        "textured_billboard" => Ok((
            art_def(
                effect,
                r#"mode: Billboard, blend: Alpha, texture: Some((name: "grid"))"#,
            )?,
            Setup::Texture,
        )),
        "flipbook" => Ok((
            art_def(
                effect,
                r#"mode: Billboard, blend: Alpha, texture: Some((name: "grid")),
                flipbook: Some((cols: 4, rows: 4, frames: 16, mode: Fps(15.0)))"#,
            )?,
            Setup::Texture,
        )),
        "flipbook_frame_blend" => Ok((
            art_def(
                effect,
                r#"mode: Billboard, blend: Alpha, texture: Some((name: "grid")),
                flipbook: Some((cols: 4, rows: 4, frames: 16, mode: Fps(15.0), blend_frames: true))"#,
            )?,
            Setup::Texture,
        )),
        "material_graph" => Ok((
            art_def(effect, r#"mode: Billboard, blend: Alpha, graph: Some("flat")"#)?,
            Setup::Graph,
        )),
        _ => Err(format!("unknown parity effect `{effect}`")),
    }
}

fn art_def(name: &str, render: &str) -> Result<VfxSystemDef, String> {
    let text = format!(
        r#"(
    version: {VFX_FORMAT_VERSION},
    name: "{name}",
    emitters: [(
        name: "e",
        spawn: (mode: Burst(12), lifetime: (min: 1.2, max: 1.2)),
        init: (
            shape: Sphere(radius: (min: 0.2, max: 0.6)),
            velocity: (mode: Radial(speed: (min: 0.5, max: 2.0))),
            size: (min: 0.2, max: 0.4),
        ),
        update: (gravity: (0.0, -3.0, 0.0), drag: 0.2),
        render: ({render}),
    )],
)"#
    );
    VfxSystemDef::from_ron(&text).map_err(|err| err.to_string())
}

fn run(
    device: &RenderDevice,
    effect: &str,
    def: &VfxSystemDef,
    steps: u32,
    setup: Setup,
) -> Result<ParityReport, String> {
    if !(1..=600).contains(&steps) {
        return Err(format!("steps must be 1..=600, not {steps}"));
    }
    let follow = def
        .emitters
        .iter()
        .any(|emitter| emitter.update.ground_follow.is_some());
    let settings = ProbeSettings {
        dt: DT,
        seed: 7,
        ground: follow.then_some(0.0),
        wind: Vec3::ZERO,
        event_capacity: 4096,
        child_capacity: 8192,
        ..ProbeSettings::default()
    };
    let (cpu, _) = probe_steps_with_forces(def, Vec3::ZERO, Vec3::Y, settings, steps);
    let gpu = gpu_pool(device, def, steps, follow, setup)?;
    let diff = diff_states(def, &gpu, &cpu);
    Ok(ParityReport {
        effect: effect.to_string(),
        path: "gpu",
        reference: "cpu_probe",
        tolerance_m: STATE_TOLERANCE,
        ground_height_tolerance_m: GROUND_HEIGHT_TOLERANCE,
        max_error_m: diff.max_error,
        max_height_error_m: diff.max_height,
        cpu_live: cpu.len(),
        gpu_live: gpu.len(),
        pass: diff.pass,
    })
}

fn gpu_pool(
    device: &RenderDevice,
    def: &VfxSystemDef,
    steps: u32,
    follow: bool,
    setup: Setup,
) -> Result<Vec<PoolParticle>, String> {
    let profile = VfxProfile {
        particle_capacity: 8192,
        event_capacity: 4096,
        child_capacity: 8192,
        ..VfxProfile::desktop_high()
    };
    let mut gpu = VfxGpu::new(device, profile).map_err(|err| err.to_string())?;
    let depth = follow.then(|| ground_depth(device));
    if let Some(depth) = &depth {
        gpu.set_depth_view(Some(depth));
    }
    let mut library = VfxLibrary::new();
    match setup {
        Setup::Plain => {}
        Setup::Texture => {
            let image = ArtImage::from_rgba8(4, 4, vec![255; 64]).map_err(|err| err.to_string())?;
            library.add_texture("grid", VfxTexture::single(image));
        }
        Setup::Graph => {
            let graph = regia_matgraph::MaterialGraph::from_ron(
                r#"(format_version: 8, name: "flat", domain: Particle,
                    nodes: { "c": Vec3((0.8, 0.5, 0.2)), "a": Float(0.5) },
                    output: (base_color: Some("c"), alpha: Some("a")))"#,
            )
            .map_err(|err| err.to_string())?;
            library
                .add_material_graph("flat", &graph)
                .map_err(|err| err.to_string())?;
        }
    }
    library.add(def.clone()).map_err(|err| err.to_string())?;
    let mut scene = VfxScene::new(library);
    if scene.spawn(&def.name, Vec3::ZERO, Vec3::Y, 7).is_none() {
        return Err(format!("spawn of `{}` was refused", def.name));
    }
    let camera = if follow {
        VfxCamera::looking_at(Vec3::new(0.0, 14.0, 18.0), Vec3::ZERO)
    } else {
        VfxCamera::looking_at(Vec3::new(0.0, 40.0, -60.0), Vec3::ZERO)
    };
    let lod_pos = if follow { camera.eye } else { Vec3::ZERO };
    let (width, height) = if follow {
        (DEPTH_SIZE, DEPTH_SIZE)
    } else {
        (64, 64)
    };
    for _ in 0..steps {
        scene.update(DT, &LodInput { camera_pos: lod_pos }, gpu.capacity());
        scene.upload(&mut gpu);
        gpu.set_frame(&camera, DT, width, height);
        let mut encoder = device
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        gpu.simulate(&mut encoder);
        device.queue.submit([encoder.finish()]);
    }
    Ok(gpu.read_particles())
}

/// A flat ground `y = 0`, 80 m across, as [`VfxCamera::looking_at`] from `(0, 14, 18)` sees it.
fn ground_depth(device: &RenderDevice) -> wgpu::TextureView {
    let d = &device.device;
    let view = d
        .create_texture(&wgpu::TextureDescriptor {
            label: Some("parity ground depth"),
            size: wgpu::Extent3d {
                width: DEPTH_SIZE,
                height: DEPTH_SIZE,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Depth32Float,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        })
        .create_view(&wgpu::TextureViewDescriptor::default());
    let shader = d.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("parity ground depth"),
        source: wgpu::ShaderSource::Wgsl(
            "@vertex fn vs(@location(0) clip: vec4<f32>) -> @builtin(position) vec4<f32> { return clip; }"
                .into(),
        ),
    });
    let pipeline = d.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("parity ground depth"),
        layout: None,
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vs"),
            compilation_options: Default::default(),
            buffers: &[Some(wgpu::VertexBufferLayout {
                array_stride: 16,
                step_mode: wgpu::VertexStepMode::Vertex,
                attributes: &wgpu::vertex_attr_array![0 => Float32x4],
            })],
        },
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: Some(wgpu::DepthStencilState {
            format: wgpu::TextureFormat::Depth32Float,
            depth_write_enabled: Some(true),
            depth_compare: Some(wgpu::CompareFunction::Always),
            stencil: Default::default(),
            bias: Default::default(),
        }),
        multisample: Default::default(),
        fragment: None,
        multiview_mask: None,
        cache: None,
    });
    let camera = VfxCamera::looking_at(Vec3::new(0.0, 14.0, 18.0), Vec3::ZERO);
    let (_, _, view_proj) = camera.matrices(1.0);
    let corner = |x: f32, z: f32| {
        let world = Vec3::new(x * 40.0, 0.0, z * 40.0);
        (view_proj * world.extend(1.0)).to_array()
    };
    let quad = [
        corner(-1.0, -1.0),
        corner(1.0, -1.0),
        corner(1.0, 1.0),
        corner(-1.0, -1.0),
        corner(1.0, 1.0),
        corner(-1.0, 1.0),
    ];
    let vertices = d.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("parity ground quad"),
        contents: bytemuck::cast_slice(&quad),
        usage: wgpu::BufferUsages::VERTEX,
    });
    let mut encoder = d.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("parity ground depth"),
            color_attachments: &[],
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: &view,
                depth_ops: Some(wgpu::Operations {
                    load: wgpu::LoadOp::Clear(1.0),
                    store: wgpu::StoreOp::Store,
                }),
                stencil_ops: None,
            }),
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        pass.set_pipeline(&pipeline);
        pass.set_vertex_buffer(0, vertices.slice(..));
        pass.draw(0..6, 0..1);
    }
    device.queue.submit([encoder.finish()]);
    view
}

struct Sample {
    emitter: u32,
    position: [f32; 3],
    velocity: [f32; 3],
    age: f32,
    life: f32,
    ground_follow: bool,
}

struct Diff {
    max_error: f32,
    max_height: f32,
    pass: bool,
}

fn diff_states(def: &VfxSystemDef, gpu: &[PoolParticle], cpu: &[ProbeState]) -> Diff {
    let follow = |emitter: usize| {
        def.emitters
            .get(emitter)
            .is_some_and(|emitter| emitter.update.ground_follow.is_some())
    };
    let base = MAX_EMITTERS.saturating_sub(def.emitters.len() as u32);
    let gpu: Vec<Sample> = gpu
        .iter()
        .map(|particle| {
            let emitter = particle.emitter_slot.wrapping_sub(base);
            Sample {
                emitter,
                position: particle.position,
                velocity: particle.velocity,
                age: particle.age,
                life: particle.life,
                ground_follow: follow(emitter as usize),
            }
        })
        .collect();
    let cpu: Vec<Sample> = cpu
        .iter()
        .map(|particle| Sample {
            emitter: particle.emitter as u32,
            position: particle.position.to_array(),
            velocity: particle.velocity.to_array(),
            age: particle.age,
            life: particle.life,
            ground_follow: follow(particle.emitter),
        })
        .collect();
    if gpu.len() != cpu.len() {
        return Diff {
            max_error: f32::MAX,
            max_height: f32::MAX,
            pass: false,
        };
    }
    let mut unmatched: Vec<Sample> = cpu;
    let mut max_error = 0.0f32;
    let mut max_height = 0.0f32;
    for row in &gpu {
        let distance = |other: &Sample| -> f32 {
            if row.emitter != other.emitter {
                return f32::INFINITY;
            }
            let mut gap = (row.position[0] - other.position[0]).abs();
            gap = gap.max((row.position[2] - other.position[2]).abs());
            for axis in 0..3 {
                gap = gap.max((row.velocity[axis] - other.velocity[axis]).abs());
            }
            gap = gap.max((row.age - other.age).abs());
            gap = gap.max((row.life - other.life).abs());
            let height = (row.position[1] - other.position[1]).abs();
            if row.ground_follow {
                gap.max(height * STATE_TOLERANCE / GROUND_HEIGHT_TOLERANCE)
            } else {
                gap.max(height)
            }
        };
        let nearest = unmatched
            .iter()
            .enumerate()
            .min_by(|(_, left), (_, right)| distance(left).total_cmp(&distance(right)));
        let Some((index, _)) = nearest else {
            return Diff {
                max_error: f32::MAX,
                max_height: f32::MAX,
                pass: false,
            };
        };
        if !distance(&unmatched[index]).is_finite() {
            return Diff {
                max_error: f32::MAX,
                max_height: f32::MAX,
                pass: false,
            };
        }
        let other = unmatched.swap_remove(index);
        max_error = max_error.max((row.position[0] - other.position[0]).abs());
        max_error = max_error.max((row.position[2] - other.position[2]).abs());
        if row.ground_follow {
            max_height = max_height.max((row.position[1] - other.position[1]).abs());
        } else {
            max_error = max_error.max((row.position[1] - other.position[1]).abs());
        }
        for axis in 0..3 {
            max_error = max_error.max((row.velocity[axis] - other.velocity[axis]).abs());
        }
        max_error = max_error.max((row.age - other.age).abs());
        max_error = max_error.max((row.life - other.life).abs());
    }
    Diff {
        pass: max_error <= STATE_TOLERANCE && max_height <= GROUND_HEIGHT_TOLERANCE,
        max_error,
        max_height,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_catalog_names_each_shared_path() {
        let names: Vec<_> = catalog().iter().map(|row| row.effect).collect();
        assert_eq!(
            names,
            [
                "blast",
                "ground_ring",
                "textured_billboard",
                "flipbook",
                "flipbook_frame_blend",
                "material_graph",
            ]
        );
        assert!(
            catalog()
                .iter()
                .all(|row| row.path == "gpu" && row.tolerance_m == STATE_TOLERANCE)
        );
        assert!(!emitter_path(RenderMode::Ribbon).compared);
        assert!(emitter_path(RenderMode::Mesh).compared);
    }

    #[test]
    fn a_gap_past_the_bound_does_not_pass() {
        let def = art_def("gap", "mode: Billboard").expect("def");
        let gpu = PoolParticle {
            slot: 0,
            emitter_slot: MAX_EMITTERS - 1,
            position: [0.0, 0.0, 0.0],
            velocity: [0.0, 1.0, 0.0],
            age: 0.1,
            life: 1.0,
            size: 0.2,
        };
        let mut cpu = ProbeState {
            emitter: 0,
            position: Vec3::ZERO,
            velocity: Vec3::Y,
            age: 0.1,
            life: 1.0,
        };
        assert!(diff_states(&def, &[gpu], &[cpu]).pass);
        cpu.position.x = 0.02;
        let diff = diff_states(&def, &[gpu], &[cpu]);
        assert!(!diff.pass);
        assert!(diff.max_error > STATE_TOLERANCE);
    }

    #[test]
    fn identical_samples_are_a_zero_gap() {
        let def = art_def("same", "mode: Billboard").expect("def");
        let gpu = PoolParticle {
            slot: 0,
            emitter_slot: MAX_EMITTERS - 1,
            position: [1.0, 2.0, 3.0],
            velocity: [0.0, 1.0, 0.0],
            age: 0.1,
            life: 1.0,
            size: 0.2,
        };
        let cpu = ProbeState {
            emitter: 0,
            position: Vec3::new(1.0, 2.0, 3.0),
            velocity: Vec3::Y,
            age: 0.1,
            life: 1.0,
        };
        let diff = diff_states(&def, &[gpu], &[cpu]);
        assert!(diff.pass);
        assert_eq!(diff.max_error, 0.0);
    }
}
