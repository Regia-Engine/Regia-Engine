// SPDX-License-Identifier: MPL-2.0
//! `.vfx.ron` v10 (ADR-16077): the `Ring` shape on the CPU, and `ground_follow` on the GPU against
//! drawn ground and the CPU reference ([`regia_vfx::probe::probe_steps`]).

use regia_core::math::Vec3;
use regia_render::RenderDevice;
use regia_vfx::format::{VFX_FORMAT_VERSION, VfxFormatError, VfxSystemDef};
use regia_vfx::probe::{ProbeSettings, probe_steps};
use regia_vfx::scene::{VfxLibrary, VfxScene};
use regia_vfx::sim::{LodInput, VfxInstance};
use regia_vfx::{PoolParticle, VfxCamera, VfxGpu, VfxProfile};

const DT: f32 = 1.0 / 64.0;
/// Side of the square depth target, pixels.
const SIZE: u32 = 1024;

fn parse(
    shape: &str,
    speed: f32,
    count: u32,
    update: &str,
    render: &str,
) -> Result<VfxSystemDef, VfxFormatError> {
    VfxSystemDef::from_ron(&format!(
        r#"(
    version: {VFX_FORMAT_VERSION},
    name: "ring",
    system: (budget: 200000),
    emitters: [(
        name: "front",
        spawn: (mode: Burst({count}), lifetime: (min: 5.0, max: 5.0)),
        init: (
            shape: {shape},
            velocity: (mode: Planar(speed: (min: {speed:.1}, max: {speed:.1}))),
            size: (min: 0.2, max: 0.2),
        ),
        update: ({update}),
        render: ({render}),
    )],
)"#
    ))
}

fn ring(update: &str) -> VfxSystemDef {
    parse(
        "Ring(radius: (min: 1.0, max: 1.5))",
        6.0,
        400,
        update,
        "mode: Billboard",
    )
    .expect("test effect parses")
}

/// Points lie on the flat ring across the instance's forward axis, evenly over its area and
/// angle, and planar velocities run outward from the center.
#[test]
fn ring_points_fill_the_annulus_and_move_outward() {
    let def = parse(
        "Ring(radius: (min: 1.0, max: 3.0))",
        5.0,
        40_000,
        "",
        "mode: Billboard",
    )
    .expect("parses");
    let mut instance = VfxInstance::new(0, 9, Vec3::new(4.0, 2.0, -1.0), Vec3::new(0.3, 1.0, -0.2));
    let lod = LodInput {
        camera_pos: Vec3::ZERO,
    };
    let mut jobs = Vec::new();
    instance.schedule(&def, DT, &lod, u32::MAX);
    instance.drain_jobs(&mut jobs);
    assert_eq!(jobs.len(), 40_000);
    let (right, up, forward) = instance.axes();
    let (mut inner, mut quadrants) = (0u32, [0u32; 4]);
    for job in &jobs {
        let offset = Vec3::from_array(job.position) - instance.origin();
        assert!(offset.dot(forward).abs() < 1e-4, "{offset} is off the ring plane");
        let r = offset.length();
        assert!((0.999..=3.001).contains(&r), "radius {r}");
        // Half of the area of the annulus 1..3 lies within sqrt((1 + 9) / 2).
        inner += u32::from(r < 5.0f32.sqrt());
        quadrants[usize::from(offset.dot(right) > 0.0) + 2 * usize::from(offset.dot(up) > 0.0)] += 1;
        let velocity = Vec3::from_array(job.velocity);
        assert!((velocity.length() - 5.0).abs() < 1e-3);
        assert!(velocity.normalize().dot(offset / r) > 0.999, "not outward");
    }
    let share = f64::from(inner) / jobs.len() as f64;
    assert!((share - 0.5).abs() < 0.02, "inner half holds {share}");
    for n in quadrants {
        assert!(n.abs_diff(10_000) < 500, "{quadrants:?}");
    }
}

#[test]
fn bad_rings_and_ground_follows_are_refused() {
    let ok = "Ring(radius: (min: 1.0, max: 1.5))";
    let billboard = "mode: Billboard";
    for (shape, update, render) in [
        ("Ring(radius: (min: -1.0, max: 1.0))", "", billboard),
        ("Ring(radius: (min: 2.0, max: 1.0))", "", billboard),
        (ok, "ground_follow: Some((reach: 0.0))", billboard),
        (ok, "ground_follow: Some((reach: -1.0))", billboard),
        (
            ok,
            "ground_follow: Some((reach: 1.0)), depth_collision: Some((kill: false, offset: 0.1))",
            billboard,
        ),
        (ok, "ground_follow: Some((reach: 1.0))", "mode: Ribbon"),
    ] {
        assert!(
            parse(shape, 1.0, 8, update, render).is_err(),
            "accepted {shape} / {update} / {render}"
        );
    }
}

/// The ring shape and ground follow are v10: v9 is the shipped, frozen step, whose reader refused
/// both, so a file that says v9 and uses either is still refused, and the same body at v10 loads.
#[test]
fn rings_and_ground_follow_need_version_10() {
    assert_eq!(VFX_FORMAT_VERSION, 10);
    let at = |version: u32, shape: &str, update: &str| {
        VfxSystemDef::from_ron(&format!(
            r#"(
    version: {version},
    name: "ring",
    emitters: [(
        name: "front",
        spawn: (mode: Burst(8), lifetime: (min: 1.0, max: 1.0)),
        init: (shape: {shape}, size: (min: 0.5, max: 0.5)),
        update: ({update}),
        render: (mode: Billboard),
    )],
)"#
        ))
    };
    let ring = "Ring(radius: (min: 1.0, max: 1.5))";
    let follow = "ground_follow: Some((reach: 1.0, height: 0.25))";
    for (shape, update) in [(ring, ""), ("Point", follow), (ring, follow)] {
        for version in [8, 9] {
            let err =
                at(version, shape, update).expect_err("a pre-v10 file with a ring or ground follow loads");
            assert!(err.to_string().contains("need version 10"), "v{version}: {err}");
        }
        let def = at(10, shape, update).expect("v10 loads");
        assert_eq!(def.emitters[0].update.ground_follow.is_some(), !update.is_empty());
        let again = VfxSystemDef::from_ron(&def.to_ron().expect("saves")).expect("reloads");
        assert_eq!(again, def);
    }
    // Without them a v9 file loads and saves as the current version.
    let plain = at(9, "Point", "").expect("plain v9 loads");
    assert_eq!(plain.version, VFX_FORMAT_VERSION);
    assert!(plain.emitters[0].update.ground_follow.is_none());
}

fn device() -> RenderDevice {
    match RenderDevice::shared_headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    }
}

fn camera() -> VfxCamera {
    VfxCamera::looking_at(Vec3::new(0.0, 14.0, 18.0), Vec3::ZERO)
}

/// Draws the ground `y = rise * x` (80 m across) into a depth target as [`camera`] sees it, or
/// leaves the target at the far plane without one.
fn ground_depth(device: &RenderDevice, rise: Option<f32>) -> wgpu::TextureView {
    use wgpu::util::DeviceExt;
    let d = &device.device;
    let view = d
        .create_texture(&wgpu::TextureDescriptor {
            label: Some("ground depth"),
            size: wgpu::Extent3d {
                width: SIZE,
                height: SIZE,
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
        label: Some("ground depth"),
        source: wgpu::ShaderSource::Wgsl(
            "@vertex fn vs(@location(0) clip: vec4<f32>) -> @builtin(position) vec4<f32> { return clip; }"
                .into(),
        ),
    });
    let pipeline = d.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("ground depth"),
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
    let (_, _, view_proj) = camera().matrices(1.0);
    let corner = |x: f32, z: f32| {
        let world = Vec3::new(x * 40.0, x * 40.0 * rise.unwrap_or(0.0), z * 40.0);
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
        label: Some("ground quad"),
        contents: bytemuck::cast_slice(&quad),
        usage: wgpu::BufferUsages::VERTEX,
    });
    let mut encoder = d.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("ground depth"),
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
        if rise.is_some() {
            pass.set_pipeline(&pipeline);
            pass.set_vertex_buffer(0, vertices.slice(..));
            pass.draw(0..6, 0..1);
        }
    }
    device.queue.submit([encoder.finish()]);
    view
}

/// The GPU pool of `def` at the origin, facing up, after `steps` frames over the given ground.
fn play(def: &VfxSystemDef, rise: Option<f32>, steps: u32) -> Vec<PoolParticle> {
    play_scaled(def, rise, steps, 1.0)
}

/// [`play`] with the instance at `scale`.
fn play_scaled(def: &VfxSystemDef, rise: Option<f32>, steps: u32, scale: f32) -> Vec<PoolParticle> {
    let device = device();
    let profile = VfxProfile {
        particle_capacity: 8192,
        ..VfxProfile::desktop_high()
    };
    let mut gpu = VfxGpu::new(&device, profile).expect("vfx gpu");
    let depth = ground_depth(&device, rise);
    gpu.set_depth_view(Some(&depth));
    let mut library = VfxLibrary::new();
    library.add(def.clone()).expect("valid def");
    let mut scene = VfxScene::new(library);
    let id = scene.spawn(&def.name, Vec3::ZERO, Vec3::Y, 7).expect("spawned");
    scene.instance_mut(id).expect("live").set_scale(scale);
    for _ in 0..steps {
        let lod = LodInput {
            camera_pos: camera().eye,
        };
        scene.update(DT, &lod, gpu.capacity());
        scene.upload(&mut gpu);
        gpu.set_frame(&camera(), DT, SIZE, SIZE);
        let mut encoder = device
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        gpu.simulate(&mut encoder);
        gpu.record_stats_copy(&mut encoder);
        device.queue.submit([encoder.finish()]);
    }
    gpu.read_particles()
}

/// Height error allowed on drawn ground, meters: half a depth pixel seen at a slant.
const HEIGHT_ERROR: f32 = 0.06;

/// On a slope every particle keeps its height over the ground below it, up and down the slope,
/// and keeps the horizontal motion it had. Without the module the ring stays level.
#[test]
fn a_ring_rides_the_slope() {
    for rise in [0.35f32, -0.2] {
        let pool = play(
            &ring("ground_follow: Some((reach: 1.0, height: 0.25))"),
            Some(rise),
            60,
        );
        assert_eq!(pool.len(), 400);
        let mut widest = 0.0f32;
        for p in &pool {
            let [x, y, z] = p.position;
            widest = widest.max(x.abs());
            let want = rise * x + 0.25;
            assert!((y - want).abs() < HEIGHT_ERROR, "({x}, {y}, {z}) wants {want}");
            let r = x.hypot(z);
            assert!((6.0..8.0).contains(&r), "radius {r}");
            assert_eq!(p.velocity[1], 0.0);
        }
        assert!(widest > 6.0, "the ring covers the slope: {widest}");
    }
    let level = play(&ring(""), Some(0.35), 60);
    assert!(level.iter().all(|p| p.position[1].abs() < 1e-3));
}

/// The authored height and reach are lengths of the effect, so they grow with its scale. At twice
/// the scale the first step finds the ground up to 1.1 m from the level ring: past the authored
/// reach of 0.6 m, inside twice that.
#[test]
fn height_and_reach_follow_the_scale_of_the_effect() {
    let def = ring("ground_follow: Some((reach: 0.6, height: 0.25))");
    for scale in [1.0f32, 2.0] {
        let pool = play_scaled(&def, Some(0.35), 20, scale);
        assert_eq!(pool.len(), 400);
        for p in &pool {
            let want = 0.35 * p.position[0] + 0.25 * scale;
            assert!(
                (p.position[1] - want).abs() < HEIGHT_ERROR,
                "scale {scale}: {:?} wants a height of {want}",
                p.position
            );
        }
    }
}

/// Level ground: the CPU reference and the GPU agree.
#[test]
fn gpu_and_cpu_agree_on_level_ground() {
    let def = ring("drag: 0.8, ground_follow: Some((reach: 1.0, height: 0.25))");
    let settings = ProbeSettings {
        dt: DT,
        seed: 7,
        ground: Some(0.0),
        ..ProbeSettings::default()
    };
    let (cpu, _) = probe_steps(&def, Vec3::ZERO, Vec3::Y, settings, 50);
    let gpu = play(&def, Some(0.0), 50);
    assert_eq!(cpu.len(), gpu.len());
    for p in &gpu {
        let near = cpu
            .iter()
            .map(|c| (c.position.x - p.position[0]).hypot(c.position.z - p.position[2]))
            .fold(f32::MAX, f32::min);
        assert!(near < 5e-3, "{:?} has no CPU particle", p.position);
        assert!((p.position[1] - 0.25).abs() < HEIGHT_ERROR, "{:?}", p.position);
    }
    assert!(cpu.iter().all(|c| (c.position.y - 0.25).abs() < 1e-5));
}

/// With no ground in view, or ground out of reach, the particles keep the height they had.
#[test]
fn a_ring_keeps_its_height_where_it_finds_no_ground() {
    let def = ring("ground_follow: Some((reach: 1.0, height: 0.25))");
    let sky = play(&def, None, 40);
    assert_eq!(sky.len(), 400);
    assert!(sky.iter().all(|p| p.position[1].abs() < 1e-3));
    // The ground falls away faster than a reach of 1 cm a step follows (6 m/s on 0.35 is 3 cm).
    let short = ring("ground_follow: Some((reach: 0.01, height: 0.0))");
    let pool = play(&short, Some(0.35), 40);
    let left_behind = pool.iter().filter(|p| p.position[1].abs() < 1e-3).count();
    assert!(left_behind > 300, "only {left_behind} of 400 stayed level");
}
