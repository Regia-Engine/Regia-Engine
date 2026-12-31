// SPDX-License-Identifier: MPL-2.0
//! The ground dust (ADR-17543) drawn on the offscreen harness: a hillside next to level ground, seen
//! from outside and from inside the dust, and the camera fade that keeps a puff from vanishing at
//! the near plane.
//!
//! Lavapipe (or any Vulkan adapter). `REGIA_GROUND_DUST_SHEETS=<dir>` also writes the frames as
//! PNGs at six times from both cameras. `REGIA_GROUND_DUST_COST=1` prints the pass times.

use std::path::PathBuf;
use std::sync::OnceLock;

use regia_core::math::{Vec3, det_sin_cos};
use regia_vfx::crash::{
    CrashBurst, CrashScale, CrashSequence, CrashTier, GroundClass, GroundDustLook, GroundHeight,
    advance_crash_sequence,
};
use regia_vfx::offscreen::VfxHarness;
use regia_vfx::scene::VfxLibrary;
use regia_vfx::sim::{LodInput, SpawnJob};
use regia_vfx::{VfxCamera, VfxProfile, VfxScene};

const DT: f32 = 1.0 / 30.0;

fn device() -> &'static regia_render::RenderDevice {
    static DEVICE: OnceLock<regia_render::RenderDevice> = OnceLock::new();
    DEVICE.get_or_init(|| match regia_render::RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    })
}

/// Level ground to the west (`x < 0`), rolling hills climbing to the east.
fn terrain(x: f32, z: f32) -> f32 {
    let east = (x / 60.0).clamp(0.0, 1.0);
    let (s, _) = det_sin_cos((x - 60.0) * std::f32::consts::TAU / 160.0);
    let (_, c) = det_sin_cos(z * std::f32::consts::TAU / 200.0);
    east * (0.12 * x + 9.0 * s * c)
}

fn camera(eye: Vec3, target: Vec3) -> VfxCamera {
    VfxCamera {
        eye,
        target,
        up: Vec3::Y,
        fov_y: 55.0f32.to_radians(),
        near: 0.1,
        far: 5_000.0,
    }
}

/// South of the crash and above it: level ground on the left, hills on the right.
fn outside() -> VfxCamera {
    camera(Vec3::new(20.0, 95.0, 330.0), Vec3::new(20.0, 5.0, 0.0))
}

/// Standing 70 m from the crash on the hillside, inside the wall and the layer.
fn inside() -> VfxCamera {
    let (x, z) = (62.0, 30.0);
    let eye = Vec3::new(x, terrain(x, z) + 1.7, z);
    camera(eye, eye + Vec3::new(1.0, -0.05, 0.6))
}

fn profile(tier: CrashTier) -> VfxProfile {
    let mut p = match tier {
        CrashTier::Full => VfxProfile::desktop_high(),
        CrashTier::Lite => VfxProfile::mobile_high(),
    };
    p.particle_capacity = p.particle_capacity.min(16_384);
    p.sort = true;
    p
}

/// An 8 t blast on soil in a 3 m/s wind, its dust layers only.
fn blast(ground_dust: bool) -> CrashSequence {
    let crash = CrashBurst {
        scale: CrashScale::from_tonnes(8.0),
        ground: GroundClass::Grass,
        fireball: false,
        ejecta: false,
        column: false,
        fires: false,
        contact: false,
        gust: false,
        ..CrashBurst::default()
    };
    let mut seq = CrashSequence::new(crash, 0.0);
    seq.ground = Some(GroundHeight::new(|x, z| Some(terrain(x, z))));
    seq.ground_dust_wind = Some(Vec3::new(3.0, 0.0, 0.0));
    seq.ground_dust = ground_dust.then(GroundDustLook::default);
    seq
}

/// The frames of one run at `times` (seconds, increasing), from `cam`.
fn play(tier: CrashTier, cam: &VfxCamera, times: &[f32], size: [u32; 2], dust: bool) -> Vec<Vec<u8>> {
    let mut scene = VfxScene::new(VfxLibrary::new());
    let mut seq = blast(dust);
    let mut harness = VfxHarness::new(device(), profile(tier)).expect("harness");
    harness.set_ground(device(), 1_600.0, 200, 0.0004, &terrain);
    let mut out = Vec::new();
    let mut t = 0.0f32;
    for &want in times {
        loop {
            advance_crash_sequence(&mut scene, &mut seq, DT, tier, None);
            scene.update(DT, &LodInput { camera_pos: cam.eye }, 16_384);
            scene.upload(harness.gpu());
            let frame = harness
                .render(device(), cam, size[0], size[1], DT)
                .expect("frame");
            t += DT;
            if t + 1e-4 >= want {
                out.push(frame.pixels);
                break;
            }
        }
    }
    out
}

fn write_png(path: &std::path::Path, pixels: &[u8], [w, h]: [u32; 2]) {
    let file = std::fs::File::create(path).expect("sheet file");
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.write_header()
        .and_then(|mut w| w.write_image_data(pixels))
        .expect("sheet");
}

/// Mean absolute difference per channel.
fn change(a: &[u8], b: &[u8]) -> f64 {
    let sum: u64 = a.iter().zip(b).map(|(a, b)| u64::from(a.abs_diff(*b))).sum();
    sum as f64 / a.len() as f64
}

/// Both cameras see the dust, a run repeats byte for byte, and inside the dust no two frames in a
/// row differ by a jump.
#[test]
fn the_dust_draws_outside_and_inside_without_a_jump() {
    let size = [240, 135];
    let still = |cam: &VfxCamera| {
        let mut harness = VfxHarness::new(device(), profile(CrashTier::Lite)).expect("harness");
        harness.set_ground(device(), 1_600.0, 200, 0.0004, &terrain);
        harness
            .render(device(), cam, size[0], size[1], DT)
            .expect("frame")
            .pixels
    };
    for cam in [outside(), inside()] {
        let bare = still(&cam);
        let frames = play(CrashTier::Lite, &cam, &[1.5], size, true);
        let seen = frames[0]
            .as_chunks::<4>()
            .0
            .iter()
            .zip(bare.as_chunks::<4>().0)
            .filter(|(a, b)| (0..3).any(|c| a[c].abs_diff(b[c]) > 8))
            .count();
        println!("{seen} of {} pixels show dust", bare.len() / 4);
        assert!(seen > bare.len() / 4 / 50, "{seen} pixels");
        assert_eq!(
            frames,
            play(CrashTier::Lite, &cam, &[1.5], size, true),
            "a run repeats"
        );
    }
    // Every frame of two seconds of the settling layer around the camera.
    let times: Vec<f32> = (0..60).map(|i| 4.0 + i as f32 * DT).collect();
    let frames = play(CrashTier::Lite, &inside(), &times, size, true);
    let steps: Vec<f64> = frames.windows(2).map(|w| change(&w[0], &w[1])).collect();
    let worst = steps.iter().copied().fold(0.0, f64::max);
    let mean = steps.iter().sum::<f64>() / steps.len() as f64;
    println!("inside, frame to frame: mean {mean:.3}, worst {worst:.3} of 255");
    assert!(worst < 3.0, "a jump of {worst} between two frames (mean {mean})");
}

/// A camera flying through one still puff: with the fade no step is a jump; without it the puff
/// vanishes in one frame as its center passes the camera.
#[test]
fn a_puff_fades_before_the_camera_passes_it() {
    let worst = |fade: f32| {
        let mut scene = VfxScene::new(VfxLibrary::new());
        let def = regia_vfx::crash::crash_ground_dust(
            GroundClass::Grass,
            CrashScale::VEHICLE,
            CrashTier::Full,
            &regia_vfx::VfxMedium::default(),
        );
        let name = def.name.clone();
        scene.library_mut().add(def).expect("valid");
        let id = scene.spawn(&name, Vec3::ZERO, Vec3::Y, 1).expect("spawned");
        scene.instance_mut(id).expect("live").set_camera_fade(fade);
        let job = SpawnJob {
            position: [0.0, 6.0, 0.0],
            velocity: [0.0; 3],
            lifetime: 600.0,
            size: 8.0,
            rotation: 0.0,
            spin: 0.0,
            color: [0.4, 0.35, 0.3, 1.0],
            phase: 0.0,
            // Past the fade in, where the size and the opacity hardly move.
            initial_age: 90.0,
        };
        assert_eq!(scene.push_direct_jobs(id, 2, &[job]), 1);
        let mut harness = VfxHarness::new(device(), profile(CrashTier::Full)).expect("harness");
        let mut last: Option<Vec<u8>> = None;
        let mut worst = 0.0f64;
        for i in 0..80 {
            let z = 6.0 - 0.1 * i as f32;
            let eye = Vec3::new(0.0, 6.0, z);
            // Level at the horizon: the backdrop barely moves.
            let cam = camera(eye, eye - Vec3::Z);
            scene.update(1.0 / 240.0, &LodInput { camera_pos: eye }, 1_024);
            scene.upload(harness.gpu());
            let frame = harness
                .render(device(), &cam, 160, 90, 1.0 / 240.0)
                .expect("frame")
                .pixels;
            if let Some(last) = &last {
                worst = worst.max(change(last, &frame));
            }
            last = Some(frame);
        }
        worst
    };
    let (faded, cut) = (worst(1.0), worst(0.0));
    println!("largest step flying through a puff: {faded:.2} with the fade, {cut:.2} without");
    assert!(cut > 3.0 * faded, "{faded} {cut}");
}

/// The shock ring over a hillside: off, it is the flat ring it always was; on, its cards sit on the
/// ground at the front's distance, never past it.
#[test]
fn the_shock_ring_runs_over_the_ground_when_asked() {
    use regia_vfx::impact_fx::{ShockFrontRingSpec, ShockFrontRings};
    let slope = |x: f32, _: f32| Some(0.4 * x);
    let run = |follow: bool| {
        let mut scene = VfxScene::new(VfxLibrary::new());
        let mut rings = ShockFrontRings::default();
        rings.follow_ground = follow;
        rings.set_ground(Some(GroundHeight::new(slope)));
        let id = rings.spawn(ShockFrontRingSpec {
            max_radius_m: 150.0,
            ..ShockFrontRingSpec::default()
        });
        let mut landed = Vec::new();
        for _ in 0..12 {
            let dt = 1.0 / 60.0;
            rings.step(&mut scene, dt);
            let radius = rings.get(id).expect("running").radius_m();
            let instance = scene.instances_mut().next().expect("ring effect");
            let mut jobs = Vec::new();
            instance.drain_emitter_jobs(0, &mut jobs);
            landed.extend(jobs.iter().map(|j| {
                let at = Vec3::from_array(j.position) + Vec3::from_array(j.velocity) * dt;
                (at, radius)
            }));
        }
        assert!(landed.len() > 200);
        landed
    };
    let card_height = 1.25;
    for (at, radius) in run(false) {
        assert!((at.y - card_height).abs() < 1e-3, "level: {at}");
        assert!((at.with_y(0.0).length() - radius).abs() < 0.01);
    }
    for (at, radius) in run(true) {
        let ground = slope(at.x, at.z).expect("ground");
        let over = at.y - ground;
        assert!(
            (over - card_height).abs() < 0.02 * radius + 0.1,
            "{over} m over the ground at {at}"
        );
        let far = (at - Vec3::Y * card_height).length();
        assert!(far <= radius + 0.01, "{far} m, front {radius} m");
        assert!(far > 0.97 * radius, "{far} m, front {radius} m");
    }
}

/// Evidence, on request: the sheets and the cost.
#[test]
fn sheets_and_cost() {
    use regia_vfx::timing::GpuTimer;
    if let Some(dir) = regia_core::brand::env_var_os("REGIA_GROUND_DUST_SHEETS").map(PathBuf::from) {
        std::fs::create_dir_all(&dir).expect("sheet folder");
        let size = [640, 360];
        let times = [0.3, 0.8, 1.6, 4.0, 9.0, 18.0];
        for (view, cam) in [("outside", outside()), ("inside", inside())] {
            for (look, dust) in [("terrain", true), ("flat", false)] {
                for (t, pixels) in times.iter().zip(play(CrashTier::Full, &cam, &times, size, dust)) {
                    write_png(&dir.join(format!("{view}_{look}_{t:04.1}s.png")), &pixels, size);
                }
            }
        }
    }
    if regia_core::brand::env_var_os("REGIA_GROUND_DUST_COST").is_some() {
        for tier in CrashTier::ALL {
            for (view, cam) in [("outside", outside()), ("inside", inside())] {
                let mut scene = VfxScene::new(VfxLibrary::new());
                let mut seq = blast(true);
                let mut harness = VfxHarness::new(device(), profile(tier)).expect("harness");
                harness.set_ground(device(), 1_600.0, 200, 0.0004, &terrain);
                let timer = GpuTimer::new(&device().device, 4);
                let (mut worst_cpu, mut plan, mut worst_gpu) = (0.0f64, 0.0f64, [0.0f64; 2]);
                for i in 0..(12.0 / DT) as u32 {
                    let started = std::time::Instant::now();
                    advance_crash_sequence(&mut scene, &mut seq, DT, tier, None);
                    let ms = started.elapsed().as_secs_f64() * 1e3;
                    if i == 0 {
                        plan = ms;
                    } else {
                        worst_cpu = worst_cpu.max(ms);
                    }
                    scene.update(DT, &LodInput { camera_pos: cam.eye }, 16_384);
                    scene.upload(harness.gpu());
                    if let Some(timer) = &timer {
                        // Full size only on the frames read back; the others just simulate.
                        let sampled = i % 45 == 20;
                        let (w, h) = if sampled { (1_920, 1_080) } else { (64, 36) };
                        harness
                            .render_timed(device(), &cam, w, h, DT, timer)
                            .expect("frame");
                        if sampled && let Some(ms) = timer.read_ms(&device().device, &device().queue) {
                            worst_gpu[0] = worst_gpu[0].max(f64::from(ms[0]));
                            worst_gpu[1] = worst_gpu[1].max(f64::from(ms[1]));
                        }
                    }
                }
                println!(
                    "{} {view}: plan {plan:.3} ms, worst step {worst_cpu:.3} ms CPU; compute {:.3} ms, draw {:.3} ms GPU ({})",
                    tier.name(),
                    worst_gpu[0],
                    worst_gpu[1],
                    device().adapter.get_info().name
                );
            }
        }
    }
}
