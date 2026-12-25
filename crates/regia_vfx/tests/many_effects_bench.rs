// SPDX-License-Identifier: MPL-2.0
//! CPU cost of many live effects: blasts with sparks and debris, ground dust rings and smoke,
//! spawned and retired the way a game does it, through the scene and the GPU context.
//!
//! Ignored by default (it prints wall-clock times and judges none of them). Run it in release:
//! `cargo test -p regia_vfx --release --test many_effects_bench -- --ignored --nocapture`.
//! The allocation and record counts it prints are exact; the counters that gate them live in
//! `many_effects.rs`.

#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::time::Instant;

use regia_core::math::Vec3;
use regia_render::RenderDevice;
use regia_vfx::format::{VFX_FORMAT_VERSION, VfxSystemDef};
use regia_vfx::lights::VfxFrameLights;
use regia_vfx::scene::{VfxLibrary, VfxScene};
use regia_vfx::significance::SignificanceView;
use regia_vfx::sim::LodInput;
use regia_vfx::{VfxCamera, VfxGpu, VfxProfile};

struct Counting;
thread_local! {
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static ALLOCS: Cell<u64> = const { Cell::new(0) };
}

fn note() {
    // `try_with`: the allocator also runs while a thread's locals are torn down.
    let _ = ALLOCS.try_with(|n| n.set(n.get() + 1));
}

// SAFETY: forwards to the system allocator; only counts.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        note();
        // SAFETY: same contract as the caller's.
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: same contract as the caller's.
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        note();
        // SAFETY: same contract as the caller's.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static A: Counting = Counting;

const DT: f32 = 1.0 / 60.0;
const WARM_FRAMES: u32 = 360;
const FRAMES: u32 = 600;

/// A dust ring as a game authors it from the general modules: puffs and grit that start on a small
/// sphere, run outward in the ground plane and slide on the depth buffer.
fn dust_ring() -> VfxSystemDef {
    VfxSystemDef::from_ron(&format!(
        r##"(
    version: {VFX_FORMAT_VERSION},
    name: "dust_ring",
    system: (budget: 512),
    emitters: [
        (
            name: "dust",
            spawn: (mode: Burst(48), lifetime: (min: 1.0, max: 1.6)),
            init: (
                shape: Sphere(radius: (min: 0.8, max: 1.0), surface: true),
                velocity: (mode: Planar(speed: (min: 9.0, max: 12.0))),
                size: (min: 0.9, max: 1.6),
                color: [(t: 0.0, color: "#a08d70")],
            ),
            update: (drag: 1.8, depth_collision: Some((kill: false, offset: 0.1))),
            render: (mode: Billboard, blend: Alpha),
        ),
        (
            name: "grit",
            spawn: (mode: Burst(24), lifetime: (min: 0.4, max: 0.8)),
            init: (
                shape: Sphere(radius: (min: 0.5, max: 1.0), surface: true),
                velocity: (mode: Planar(speed: (min: 10.0, max: 16.0))),
                size: (min: 0.04, max: 0.08),
            ),
            update: (gravity: (0.0, -9.8, 0.0)),
            render: (mode: Stretched),
        ),
    ],
)"##
    ))
    .expect("fixture parses")
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

fn mean(v: &[f64]) -> f64 {
    v.iter().sum::<f64>() / v.len() as f64
}

/// The `i`-th effect's place on a 200 m field in front of the camera.
fn place(i: u32) -> Vec3 {
    let a = i as f32 * 2.399_963;
    let r = 100.0 * ((i % 300) as f32 / 300.0).sqrt();
    Vec3::new(r * a.cos(), 0.0, r * a.sin())
}

/// What one run measures.
#[derive(Clone, Copy, PartialEq)]
enum Case {
    /// The stock explosion, a hand-authored ring and the stock smoke, on a bare scene.
    Stock,
    /// The same effects under the plugin's default crowd caps.
    StockCrowd,
    /// The many-explosions presets and the stock smoke under the default crowd caps.
    Presets,
}

fn run(device: &RenderDevice, live: usize, case: Case) {
    let mut gpu = VfxGpu::new(device, VfxProfile::desktop_high()).expect("vfx gpu");
    let mut library = VfxLibrary::new();
    library.add(regia_vfx::showcase::explosion()).expect("valid");
    library.add(regia_vfx::showcase::smoke()).expect("valid");
    library.add(dust_ring()).expect("valid");
    for def in regia_vfx::blast_effects() {
        library.add(def).expect("valid");
    }
    let names = match case {
        Case::Presets => ["blast", "ground_ring", "smoke"],
        _ => ["explosion", "dust_ring", "smoke"],
    };
    let mut scene = VfxScene::new(library);
    let camera = VfxCamera::looking_at(Vec3::new(0.0, 30.0, 130.0), Vec3::ZERO);
    if case != Case::Stock {
        let caps = regia_vfx::quality::crowd_caps(&VfxProfile::desktop_high());
        scene.significance_mut().set_crowd_caps(Some(caps));
    }
    let lod = LodInput {
        camera_pos: camera.eye,
    };
    let profile = VfxProfile::desktop_high();
    let mut lights = VfxFrameLights::default();
    // [spawn, update, lights, upload, set_frame, record]
    let mut us: [Vec<f64>; 6] = Default::default();
    let mut total = Vec::new();
    let mut per_spawn = Vec::new();
    let (mut steady_allocs, mut spawn_allocs, mut spawns) = (0u64, 0u64, 0u64);
    let mut next = 0u32;
    let mut slots: Vec<Option<(u64, u32)>> = vec![None; live];
    let mut without_records = 0usize;
    for frame in 0..WARM_FRAMES + FRAMES {
        let measure = frame >= WARM_FRAMES;
        // Every slot replays one kind of effect: find the ones that ended. A plume has no end of its
        // own, so the game stops it after three seconds.
        for slot in &mut slots {
            if let Some((id, since)) = *slot {
                if frame - since == 180 {
                    scene.stop(id);
                }
                if scene.instance(id).is_none() {
                    *slot = None;
                }
            }
        }
        let mut t = [0.0f64; 6];
        let mut mark = Instant::now();
        let mut lap = |slot: usize, t: &mut [f64; 6]| {
            let now = Instant::now();
            t[slot] = now.duration_since(mark).as_secs_f64() * 1e6;
            mark = now;
        };
        // Warm-up staggers the population so the steady state has no synchronised bursts.
        let target = if measure {
            live
        } else {
            (live * frame as usize / 180).min(live)
        };
        let a0 = ALLOCS.with(Cell::get);
        let mut spawned = 0u64;
        for (index, slot) in slots.iter_mut().enumerate().take(target) {
            if slot.is_none() {
                let id = scene
                    .spawn(
                        names[index % names.len()],
                        place(next),
                        Vec3::Y,
                        u64::from(next) + 1,
                    )
                    .expect("known effect");
                *slot = Some((id, frame));
                next += 1;
                spawned += 1;
            }
        }
        lap(0, &mut t);
        let a1 = ALLOCS.with(Cell::get);
        if case != Case::Stock {
            let view = SignificanceView::from_camera(&camera, 1920, 1080);
            scene.significance_mut().set_view(Some(view));
        }
        scene.update_budgets(DT, &lod, profile.particle_capacity, profile.smoke_budget);
        lap(1, &mut t);
        scene.gather_lights(&mut lights, profile.light_budget);
        lap(2, &mut t);
        scene.upload(&mut gpu);
        lap(3, &mut t);
        let a2 = ALLOCS.with(Cell::get);
        gpu.set_frame(&camera, DT, 1920, 1080);
        lap(4, &mut t);
        let mut encoder = device
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        gpu.simulate(&mut encoder);
        lap(5, &mut t);
        device.queue.submit([encoder.finish()]);
        let _ = device.device.poll(wgpu::PollType::wait_indefinitely());
        if measure {
            for (slot, v) in us.iter_mut().zip(t) {
                slot.push(v);
            }
            total.push(t.iter().sum());
            if spawned > 0 {
                per_spawn.push((t[0] + t[1]) / spawned as f64);
                spawns += spawned;
                spawn_allocs += a2 - a0;
            } else {
                steady_allocs += a2 - a1;
            }
            without_records = without_records.max(
                scene
                    .instances()
                    .filter(|i| scene.gpu_emitter_run(i.id()).is_none())
                    .count(),
            );
        }
    }
    let names = ["spawn", "update", "lights", "upload", "set_frame", "record"];
    let label = match case {
        Case::Stock => "stock",
        Case::StockCrowd => "stock+crowd",
        Case::Presets => "presets+crowd",
    };
    let mut line = format!("{label} live={live}");
    for (name, v) in names.iter().zip(&us) {
        line.push_str(&format!(" {name}={:.1}/{:.1}", median(v.clone()), mean(v)));
    }
    println!("{line} us (median/mean)");
    println!(
        "{label} live={live} total median={:.1} mean={:.1} p99={:.1} us; spawns={spawns} frame-with-spawn (spawn+update)/spawn={:.1} us; \
         allocs/frame-without-spawn total={steady_allocs} allocs/spawn={:.1}; live particles={} without records={without_records}",
        median(total.clone()),
        mean(&total),
        {
            let mut v = total.clone();
            v.sort_by(f64::total_cmp);
            v[v.len() * 99 / 100]
        },
        median(per_spawn),
        spawn_allocs as f64 / spawns.max(1) as f64,
        scene.estimated_live(),
    );
}

#[test]
#[ignore = "prints wall-clock times; run it in release with --nocapture"]
fn many_effects_cpu() {
    let device = match RenderDevice::shared_headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU: {err}"),
    };
    for _ in 0..5 {
        for case in [Case::Stock, Case::StockCrowd, Case::Presets] {
            for live in [100, 300] {
                run(&device, live, case);
            }
        }
    }
}
