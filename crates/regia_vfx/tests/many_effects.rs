// SPDX-License-Identifier: MPL-2.0
//! Many live effects at once (ADR-16077): allocations per spawn, emitter records for every effect,
//! pooled instances that play like new ones, and the crowd caps. Fixed steps and counters, no
//! clock; `many_effects_bench.rs` prints the times.

#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use regia_core::math::Vec3;
use regia_render::RenderDevice;
use regia_vfx::lights::VfxFrameLights;
use regia_vfx::quality::crowd_caps;
use regia_vfx::scene::{VfxLibrary, VfxScene};
use regia_vfx::significance::{SignificanceCaps, SignificanceView};
use regia_vfx::sim::{LodInput, SpawnJob};
use regia_vfx::{VfxCamera, VfxGpu, VfxProfile};

struct Counting;
thread_local! {
    /// Whether this thread's allocations count, and how many did.
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static COUNTED: Cell<bool> = const { Cell::new(false) };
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
    if COUNTED.try_with(Cell::get).unwrap_or(false) {
        let _ = ALLOCS.try_with(|n| n.set(n.get() + 1));
    }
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

const DT: f32 = 1.0 / 64.0;
const CAPACITY: u32 = 100_000;

fn counted<T>(f: impl FnOnce() -> T) -> T {
    COUNTED.with(|c| c.set(true));
    let out = f();
    COUNTED.with(|c| c.set(false));
    out
}

fn device() -> RenderDevice {
    match RenderDevice::shared_headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    }
}

fn scene() -> VfxScene {
    let mut library = VfxLibrary::new();
    for def in regia_vfx::blast_effects() {
        library.add(def).expect("valid preset");
    }
    library.add(regia_vfx::showcase::explosion()).expect("valid");
    VfxScene::new(library)
}

fn camera() -> VfxCamera {
    VfxCamera::looking_at(Vec3::new(0.0, 12.0, 40.0), Vec3::ZERO)
}

fn lod() -> LodInput {
    LodInput {
        camera_pos: camera().eye,
    }
}

/// The `i`-th effect's place, on a spiral of at most 30 m around the origin.
fn place(i: u32) -> Vec3 {
    let (sin, cos) = (i as f32 * 2.399_963).sin_cos();
    let r = 30.0 * ((i % 64) as f32 / 64.0).sqrt();
    Vec3::new(r * cos, 0.0, r * sin)
}

/// Every particle the scene hands over in one update, in slot order.
fn jobs_of_frame(scene: &mut VfxScene) -> Vec<SpawnJob> {
    scene.update(DT, &lod(), CAPACITY);
    let mut jobs = Vec::new();
    for instance in scene.instances_mut() {
        instance.drain_jobs(&mut jobs);
    }
    jobs
}

/// A steady stream of blasts and rings reuses the buffers of the ended ones. Creating them per spawn
/// took more than 30 allocations each; what is left is the rare growth of a shared container.
#[test]
fn a_steady_stream_of_effects_spawns_from_the_pool() {
    let device = device();
    let mut gpu = VfxGpu::new(&device, VfxProfile::desktop_high()).expect("vfx gpu");
    let mut scene = scene();
    let mut lights = VfxFrameLights::default();
    let mut slots: Vec<Option<u64>> = vec![None; 40];
    let (mut next, mut spawned) = (0u32, 0u64);
    for frame in 0..640u32 {
        let measure = frame >= 320;
        if frame == 320 {
            ALLOCS.with(|n| n.set(0));
        }
        // The population grows over the first second, so its ends are spread out later.
        let target = (frame as usize / 2 + 1).min(slots.len());
        for (index, slot) in slots.iter_mut().enumerate().take(target) {
            if slot.is_some_and(|id| scene.instance(id).is_some()) {
                continue;
            }
            let name = ["blast", "ground_ring"][index % 2];
            *slot = counted(|| scene.spawn(name, place(next), Vec3::Y, u64::from(next) + 1));
            next += 1;
            spawned += u64::from(measure);
        }
        counted(|| {
            scene.update(DT, &lod(), CAPACITY);
            scene.gather_lights(&mut lights, 8);
            scene.upload(&mut gpu);
        });
        gpu.set_frame(&camera(), DT, 64, 64);
        let mut encoder = device
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        gpu.simulate(&mut encoder);
        device.queue.submit([encoder.finish()]);
    }
    let allocs = ALLOCS.with(Cell::get);
    assert!(spawned >= 80, "the stream ran dry: {spawned} spawns");
    assert!(
        allocs <= spawned / 8,
        "{allocs} allocations for {spawned} spawns: instances are not pooled"
    );
}

/// An effect without emitter records draws nothing. 128 seven-emitter explosions need 896 records.
#[test]
fn every_effect_of_a_large_crowd_gets_emitter_records() {
    let device = device();
    let mut gpu = VfxGpu::new(&device, VfxProfile::desktop_high()).expect("vfx gpu");
    let mut scene = scene();
    let ids: Vec<u64> = (0..128)
        .map(|i| {
            scene
                .spawn("explosion", place(i), Vec3::Y, u64::from(i) + 1)
                .expect("known effect")
        })
        .collect();
    scene.update(DT, &lod(), CAPACITY);
    scene.upload(&mut gpu);
    let mut runs: Vec<(u32, u32)> = ids
        .iter()
        .map(|&id| scene.gpu_emitter_run(id).expect("every effect holds records"))
        .collect();
    runs.sort_unstable();
    assert!(
        runs.windows(2).all(|w| w[0].0 + w[0].1 <= w[1].0),
        "emitter runs overlap"
    );
    let queued = scene.container_sizes().pending_jobs;
    assert_eq!(queued, 0, "every scheduled particle was handed over");
}

/// Past 256 emitters the ranks of a profile without the alpha sort share steps but still order
/// every pair of effects by depth, so a nearer effect never draws under a farther one.
#[test]
fn ranks_of_a_large_crowd_stay_ordered_by_depth() {
    let device = device();
    let profile = VfxProfile {
        sort: false,
        ..VfxProfile::desktop_high()
    };
    let mut gpu = VfxGpu::new(&device, profile).expect("vfx gpu");
    let mut scene = scene();
    let ids: Vec<(u64, f32)> = (0..128u32)
        .map(|i| {
            // Shuffled along the view axis: 37 and 128 have no common factor.
            let z = ((i * 37) % 128) as f32 * -0.5;
            let at = Vec3::new(0.0, 0.0, z);
            let id = scene.spawn("explosion", at, Vec3::Y, u64::from(i) + 1);
            (id.expect("known effect"), z)
        })
        .collect();
    scene.update(DT, &lod(), CAPACITY);
    scene.upload(&mut gpu);
    gpu.set_frame(
        &VfxCamera::looking_at(Vec3::new(0.0, 0.0, 40.0), Vec3::ZERO),
        DT,
        64,
        64,
    );
    let mut ranks: Vec<(f32, u32, u32)> = ids
        .iter()
        .map(|&(id, z)| {
            let (start, n) = scene.gpu_emitter_run(id).expect("records");
            let of = |slot| gpu.emitter_rank(slot).expect("slot in the table");
            let run = (start..start + n).map(of);
            (
                z,
                run.clone().min().expect("emitters"),
                run.max().expect("emitters"),
            )
        })
        .collect();
    // The camera looks along -z: the smallest z is farthest and draws first.
    ranks.sort_by(|a, b| a.0.total_cmp(&b.0));
    assert!(ranks.windows(2).all(|w| w[0].2 <= w[1].1), "{ranks:?}");
    assert_eq!(ranks[0].1, 0);
    assert!(ranks[127].2 > 250 && ranks[127].2 < 256, "{ranks:?}");
}

/// The scene copy for heat haze is asked for while a haze card holds a record, and only then.
#[test]
fn heat_haze_is_wanted_until_its_effects_end() {
    let device = device();
    let mut gpu = VfxGpu::new(&device, VfxProfile::desktop_high()).expect("vfx gpu");
    let mut library = VfxLibrary::new();
    let mut haze = regia_vfx::blast();
    haze.name = "haze".into();
    haze.emitters.truncate(1);
    haze.emitters[0].render.heat_haze = 4.0;
    haze.emitters[0].render.light = None;
    library.add(haze).expect("valid");
    library.add(regia_vfx::blast()).expect("valid");
    let mut scene = VfxScene::new(library);
    let spawn =
        |scene: &mut VfxScene, name: &str| scene.spawn(name, Vec3::ZERO, Vec3::Y, 1).expect("known effect");
    spawn(&mut scene, "blast");
    scene.update(DT, &lod(), CAPACITY);
    scene.upload(&mut gpu);
    assert!(!gpu.wants_haze());
    for _ in 0..3 {
        spawn(&mut scene, "haze");
    }
    scene.update(DT, &lod(), CAPACITY);
    scene.upload(&mut gpu);
    assert!(gpu.wants_haze());
    for _ in 0..640 {
        scene.update(DT, &lod(), CAPACITY);
        scene.upload(&mut gpu);
    }
    assert_eq!(scene.live_effects(), 0);
    assert!(!gpu.wants_haze());
}

/// A spawn into pooled buffers plays bit for bit like the first spawn of a new scene.
#[test]
fn a_pooled_instance_plays_like_a_new_one() {
    for name in ["blast", "ground_ring", "explosion"] {
        let play = |scene: &mut VfxScene| -> Vec<Vec<SpawnJob>> {
            let at = Vec3::new(3.0, 1.0, -2.0);
            let id = scene
                .spawn(name, at, Vec3::new(0.2, 1.0, 0.1), 77)
                .expect("known effect");
            let mut frames = Vec::new();
            while scene.instance(id).is_some() {
                frames.push(jobs_of_frame(scene));
                assert!(frames.len() < 2000, "{name} never ends");
            }
            frames
        };
        let fresh = play(&mut scene());
        assert!(fresh.iter().map(Vec::len).sum::<usize>() > 20, "{name} is empty");
        let mut used = scene();
        // Several instances of different ages, some cut short, fill the pool.
        for i in 0..6u32 {
            used.spawn(name, place(i), Vec3::Y, u64::from(i) + 1)
                .expect("known effect");
            for _ in 0..3 {
                jobs_of_frame(&mut used);
            }
        }
        let ids: Vec<u64> = used.instances().map(regia_vfx::sim::VfxInstance::id).collect();
        for id in ids {
            assert!(used.remove(id));
        }
        assert_eq!(play(&mut used), fresh, "{name}: the pool leaks state");
    }
}

/// Four effects at full rate, eight at all.
fn small_crowd_caps() -> SignificanceCaps {
    SignificanceCaps {
        max_instances: Some(8),
        full_instances: Some(4),
        ..Default::default()
    }
}

/// Up to `full_instances` effects the crowd caps change nothing, and the host sees no ranking.
#[test]
fn crowd_caps_change_nothing_below_the_crowd() {
    let mut plain = scene();
    let mut capped = scene();
    capped.significance_mut().set_crowd_caps(Some(small_crowd_caps()));
    for i in 0..4 {
        for s in [&mut plain, &mut capped] {
            s.spawn("explosion", place(i), Vec3::Y, u64::from(i) + 1)
                .expect("known effect");
        }
    }
    for frame in 0..200 {
        assert_eq!(
            jobs_of_frame(&mut plain),
            jobs_of_frame(&mut capped),
            "frame {frame}"
        );
        assert!(!capped.significance().crowd_engaged());
        assert!(!capped.significance().stats().enabled);
    }
}

/// The caps engage above `full_instances`, keep ranking until a quarter of it has gone, and hand
/// the scene back unranked.
#[test]
fn crowd_caps_engage_above_the_limit_and_let_go_below_it() {
    let mut scene = scene();
    let sig = scene.significance_mut();
    sig.set_crowd_caps(Some(small_crowd_caps()));
    sig.set_view(Some(SignificanceView::from_camera(&camera(), 1280, 720)));
    let mut ids: Vec<u64> = (0..12)
        .map(|i| {
            scene
                .spawn("explosion", place(i), Vec3::Y, u64::from(i) + 1)
                .expect("known effect")
        })
        .collect();
    jobs_of_frame(&mut scene);
    let stats = scene.significance().stats();
    assert!(scene.significance().crowd_engaged() && stats.enabled, "{stats:?}");
    assert_eq!((stats.full, stats.reduced, stats.culled), (4, 4, 4), "{stats:?}");
    let mut engaged_at = |keep: usize| {
        while ids.len() > keep {
            scene.remove(ids.pop().expect("an effect is left"));
        }
        jobs_of_frame(&mut scene);
        let sig = scene.significance();
        assert_eq!(sig.crowd_engaged(), sig.stats().enabled);
        sig.crowd_engaged()
    };
    assert!(engaged_at(5), "still crowded");
    assert!(engaged_at(4), "at the limit the ranking holds");
    assert!(!engaged_at(3), "three quarters of the limit lets go");
}

/// A scene that set caps of its own keeps them: the crowd caps neither replace nor add to them.
#[test]
fn the_caps_of_the_host_replace_the_crowd_caps() {
    let host = SignificanceCaps {
        max_instances: Some(10),
        ..Default::default()
    };
    let run = |crowd: Option<SignificanceCaps>| {
        let mut scene = scene();
        scene.significance_mut().set_caps(host.clone());
        scene.significance_mut().set_crowd_caps(crowd);
        for i in 0..12 {
            scene
                .spawn("explosion", place(i), Vec3::Y, u64::from(i) + 1)
                .expect("known effect");
        }
        let jobs = jobs_of_frame(&mut scene);
        assert!(!scene.significance().crowd_engaged());
        assert_eq!(scene.significance().active_caps().max_instances, Some(10));
        jobs
    };
    assert_eq!(run(None), run(Some(small_crowd_caps())));
}

/// The default caps grow with the particle pool, and a per-system cap never refuses a spawn.
#[test]
fn default_crowd_caps_fit_the_profile_and_refuse_no_spawn() {
    let caps = crowd_caps(&VfxProfile::desktop_high());
    assert_eq!((caps.full_instances, caps.max_instances), (Some(128), Some(256)));
    let small = crowd_caps(&VfxProfile {
        particle_capacity: 8_192,
        ..VfxProfile::desktop_high()
    });
    assert!(small.full_instances < caps.full_instances);
    assert!(small.max_spawns_per_frame < caps.max_spawns_per_frame);

    let mut scene = scene();
    let mut with_system = small_crowd_caps();
    with_system.per_system = vec![regia_vfx::significance::SystemCap {
        system: "blast".into(),
        max_instances: 1,
        steal: regia_vfx::significance::StealPolicy::Reject,
    }];
    scene.significance_mut().set_crowd_caps(Some(with_system));
    for i in 0..20 {
        assert!(scene.spawn("blast", place(i), Vec3::Y, 1).is_some(), "spawn {i}");
        jobs_of_frame(&mut scene);
    }
}

/// The readout counts what happened: live effects, the spawns of the frame, and a closed total.
#[test]
fn the_cpu_readout_covers_the_frame() {
    let device = device();
    let mut gpu = VfxGpu::new(&device, VfxProfile::desktop_high()).expect("vfx gpu");
    let mut scene = scene();
    assert_eq!(scene.cpu_times(), Default::default());
    for i in 0..5 {
        scene.spawn("blast", place(i), Vec3::Y, 1).expect("known effect");
    }
    assert_eq!(scene.live_effects(), 5);
    scene.update(DT, &lod(), CAPACITY);
    scene.note_lights_ms(2.0);
    scene.upload(&mut gpu);
    let t = scene.cpu_times();
    assert_eq!((t.spawned, t.lights_ms), (5, 2.0));
    let sum = t.spawn_ms + t.update_ms + t.lights_ms + t.upload_ms + t.record_ms;
    assert!((t.total_ms - sum).abs() < 1e-4 && t.total_ms >= 2.0, "{t:?}");
    assert_eq!(t.average_ms, t.total_ms, "the first frame starts the average");
    scene.update(DT, &lod(), CAPACITY);
    scene.upload(&mut gpu);
    let t = scene.cpu_times();
    assert_eq!((t.spawned, t.lights_ms), (0, 0.0), "each frame starts over");
}
