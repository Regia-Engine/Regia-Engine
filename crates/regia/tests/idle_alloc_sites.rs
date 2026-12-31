// SPDX-License-Identifier: MPL-2.0
//! Diagnostic, not a gate (`#[ignore]`): where the heap allocations of a whole engine's idle frame
//! come from, on every thread (ADR-10801).
//!
//! `startup_idle_ratchet` counts `idle_heap_allocations` (every thread, 120 idle frames) for the
//! `DefaultPlugins` app with one texture camera; this probe builds the same app (`hello_window` or
//! `template_character`, `REGIA_IDLE_PROBE_CASE`), runs it untouched to a steady state, and then,
//! for `REGIA_IDLE_PROBE_FRAMES` frames, stores for each allocation and reallocation of any thread
//! the frame number, a small thread number, the size and up to `DEPTH` raw return addresses from
//! glibc's `backtrace()`, into a buffer reserved before recording starts (the hook never allocates
//! through the Rust allocator while it records).
//!
//! It writes `records.txt` (one line per allocation: frame, thread, realloc, size, addresses in
//! hex), `counts.txt` (frame, allocations), `threads.txt` (thread number, name), `maps.txt`
//! (`/proc/self/maps`) and `exe.txt` to `REGIA_IDLE_PROBE_OUT` (default: a fresh temp dir,
//! printed). Resolve an address with `addr2line -f -i -C -e <exe> <address - load base>` (the load
//! base is the exe's first mapping in `maps.txt`) and group by the first frame outside the
//! allocator and `alloc::`.
//!
//! ```text
//! REGIA_IDLE_PROBE_FRAMES=60 cargo test -p regia --test idle_alloc_sites -- --ignored --nocapture
//! ```
//!
//! Linux with glibc only (`backtrace()`); the other targets build an empty test binary.

#![cfg(all(
    target_os = "linux",
    target_env = "gnu",
    feature = "client",
    feature = "agent"
))]
#![allow(unsafe_code)]

use std::cell::Cell;
use std::ffi::{c_int, c_void};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

use regia::prelude::*;
use regia_render::{
    Camera, CpuMaterial, CpuMesh, LabVertex, MeshRenderer, RenderDevice, RenderTarget, TextureViewSettings,
};
use regia_scene::{GlobalTransform, Transform};
use regia_test_utils::alloc_counter::{AllocEvent, AllocHook, AllocKind, CountingAlloc};

// SAFETY: the declaration matches glibc's `int backtrace(void **buffer, int size)` from
// `execinfo.h`, and the file only builds on Linux with glibc (`#![cfg]` above), where libc is
// always linked. The call site states why its arguments are valid.
unsafe extern "C" {
    /// glibc `execinfo.h`: fills `buffer` with up to `size` return addresses of the calling stack.
    fn backtrace(buffer: *mut *mut c_void, size: c_int) -> c_int;
}

/// Return addresses kept per allocation (the allocator's own frames included).
const DEPTH: usize = 40;
/// Records reserved per recorded frame.
const RESERVE_PER_FRAME: usize = 4000;
/// Threads whose names are kept.
const MAX_THREADS: usize = 256;

#[derive(Clone, Copy)]
struct Record {
    frame: u32,
    thread: u16,
    realloc: bool,
    size: usize,
    depth: u8,
    addrs: [usize; DEPTH],
}

struct Probe;
thread_local! {
    /// This thread's number, 0 until the thread's first recorded allocation.
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static TID: Cell<u16> = const { Cell::new(0) };
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static IN_HOOK: Cell<bool> = const { Cell::new(false) };
}
static FRAME: AtomicU32 = AtomicU32::new(0);
static RECORDING: AtomicBool = AtomicBool::new(false);
static ALLOCS: AtomicU64 = AtomicU64::new(0);
static DROPPED: AtomicU64 = AtomicU64::new(0);
static NEXT_TID: AtomicU16 = AtomicU16::new(1);
static RECORDS: Mutex<Vec<Record>> = Mutex::new(Vec::new());
/// Thread names by number, filled outside the hook (names are read without allocating: a fixed
/// buffer from `pthread_getname_np`).
static NAMES: Mutex<Vec<(u16, [u8; 32])>> = Mutex::new(Vec::new());

// SAFETY: matches glibc's `int pthread_getname_np(pthread_t, char *, size_t)` and
// `pthread_t pthread_self(void)` (pthread_t is `unsigned long` on Linux glibc).
unsafe extern "C" {
    fn pthread_self() -> std::ffi::c_ulong;
    fn pthread_getname_np(thread: std::ffi::c_ulong, name: *mut std::ffi::c_char, len: usize) -> c_int;
}

fn thread_number() -> u16 {
    TID.try_with(|t| {
        if t.get() == 0 {
            let n = NEXT_TID.fetch_add(1, Ordering::Relaxed);
            t.set(n);
            let mut name = [0u8; 32];
            // SAFETY: `name` has 32 writable bytes; glibc writes a NUL-terminated name of at most
            // 16 bytes.
            let _ = unsafe { pthread_getname_np(pthread_self(), name.as_mut_ptr().cast(), name.len()) };
            let mut names = NAMES.lock().unwrap_or_else(PoisonError::into_inner);
            if names.len() < names.capacity() {
                names.push((n, name));
            }
        }
        t.get()
    })
    .unwrap_or(u16::MAX)
}

/// Counts one allocation while recording and stores its stack without allocating.
fn note(realloc: bool, size: usize) {
    if !RECORDING.load(Ordering::Relaxed) {
        return;
    }
    if IN_HOOK.try_with(|h| h.replace(true)).unwrap_or(true) {
        return;
    }
    ALLOCS.fetch_add(1, Ordering::Relaxed);
    let thread = thread_number();
    let mut buf = [std::ptr::null_mut::<c_void>(); DEPTH];
    // SAFETY: `buf` holds `DEPTH` pointers; glibc writes at most that many.
    let n = unsafe { backtrace(buf.as_mut_ptr(), DEPTH as c_int) };
    let depth = usize::try_from(n).unwrap_or(0).min(DEPTH);
    let mut addrs = [0usize; DEPTH];
    for (dst, src) in addrs.iter_mut().zip(&buf[..depth]) {
        *dst = *src as usize;
    }
    let frame = FRAME.load(Ordering::Relaxed);
    let mut records = RECORDS.lock().unwrap_or_else(PoisonError::into_inner);
    if records.len() < records.capacity() {
        records.push(Record {
            frame,
            thread,
            realloc,
            size,
            depth: depth as u8,
            addrs,
        });
    } else {
        DROPPED.fetch_add(1, Ordering::Relaxed);
    }
    drop(records);
    let _ = IN_HOOK.try_with(|h| h.set(false));
}

impl AllocHook for Probe {
    fn on_request(&self, event: AllocEvent) {
        note(event.kind == AllocKind::Realloc, event.size);
    }
}

#[global_allocator]
static A: CountingAlloc<Probe> = CountingAlloc::with_hook(Probe);

fn env_u32(name: &str, default: u32) -> u32 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

#[test]
#[ignore = "diagnostic: records a backtrace per allocation of every thread; run by hand"]
fn record_the_allocation_sites_of_idle_frames() {
    let frames = env_u32("REGIA_IDLE_PROBE_FRAMES", 60);
    let warm_frames = env_u32("REGIA_IDLE_PROBE_WARM", 300);
    let case = std::env::var("REGIA_IDLE_PROBE_CASE").unwrap_or_else(|_| "hello_window".to_owned());
    let out = std::env::var_os("REGIA_IDLE_PROBE_OUT")
        .map(PathBuf::from)
        .unwrap_or_else(|| regia_test_utils::unique_temp_dir("idle-alloc-probe"));
    std::fs::create_dir_all(&out).expect("probe output dir");
    // The ratchet's pool sizes, so the work split matches its idle count.
    regia_core::tasks::init(regia_core::tasks::TaskPoolOptions {
        compute_threads: Some(2),
        async_compute_threads: Some(1),
        io_threads: Some(1),
        ..regia_core::tasks::TaskPoolOptions::default()
    });
    let device = match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => {
            println!("idle probe skipped: no GPU adapter ({err})");
            return;
        }
    };
    let mut app = build_app(&case, device);
    spawn_view(app.world_mut());
    let step = app.world().resource::<FixedTime>().step();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(step));
    let device = app.world().resource::<RenderDevice>().clone();
    let tick = |app: &mut App| {
        app.update();
        if let Err(err) = device.wait_idle() {
            panic!("waiting for the GPU failed: {err}");
        }
    };
    for _ in 0..warm_frames {
        tick(&mut app);
    }
    // `REGIA_IDLE_PROBE_TIME=N`: the CPU time of `N` idle `App::update` calls (the GPU wait after
    // each is not timed), printed as median and p95 in microseconds, before anything is recorded.
    // A diagnostic for A/B runs of two builds on one host; nothing here is asserted.
    let timed = env_u32("REGIA_IDLE_PROBE_TIME", 0);
    if timed > 0 {
        let mut us: Vec<u128> = Vec::with_capacity(timed as usize);
        for _ in 0..timed {
            let start = std::time::Instant::now();
            app.update();
            us.push(start.elapsed().as_micros());
            if let Err(err) = device.wait_idle() {
                panic!("waiting for the GPU failed: {err}");
            }
        }
        us.sort_unstable();
        println!(
            "idle probe {case}: update time over {timed} frames: median {} us, p95 {} us",
            us[us.len() / 2],
            us[us.len() * 95 / 100]
        );
    }

    RECORDS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .reserve_exact(frames as usize * RESERVE_PER_FRAME);
    NAMES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .reserve_exact(MAX_THREADS);
    // glibc loads its unwinder on the first `backtrace()` call: do that before recording.
    let mut buf = [std::ptr::null_mut::<c_void>(); 4];
    // SAFETY: `buf` holds 4 pointers.
    let _ = unsafe { backtrace(buf.as_mut_ptr(), 4) };
    let mut counts: Vec<u64> = Vec::with_capacity(frames as usize);
    for f in 0..frames {
        FRAME.store(f, Ordering::Relaxed);
        let before = ALLOCS.load(Ordering::Relaxed);
        RECORDING.store(true, Ordering::Relaxed);
        tick(&mut app);
        RECORDING.store(false, Ordering::Relaxed);
        counts.push(ALLOCS.load(Ordering::Relaxed) - before);
    }

    let records = std::mem::take(&mut *RECORDS.lock().unwrap_or_else(PoisonError::into_inner));
    let dropped = DROPPED.load(Ordering::Relaxed);
    let mut file =
        std::io::BufWriter::new(std::fs::File::create(out.join("records.txt")).expect("records file"));
    for r in &records {
        let _ = write!(
            file,
            "{} {} {} {}",
            r.frame,
            r.thread,
            u8::from(r.realloc),
            r.size
        );
        for a in &r.addrs[..r.depth as usize] {
            let _ = write!(file, " {a:x}");
        }
        let _ = writeln!(file);
    }
    let _ = file.flush();
    let mut file =
        std::io::BufWriter::new(std::fs::File::create(out.join("counts.txt")).expect("counts file"));
    for (f, n) in counts.iter().enumerate() {
        let _ = writeln!(file, "{f} {n}");
    }
    let _ = file.flush();
    let names = std::mem::take(&mut *NAMES.lock().unwrap_or_else(PoisonError::into_inner));
    let mut file =
        std::io::BufWriter::new(std::fs::File::create(out.join("threads.txt")).expect("threads file"));
    for (n, name) in &names {
        let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
        let _ = writeln!(file, "{n} {}", String::from_utf8_lossy(&name[..end]));
    }
    let _ = file.flush();
    std::fs::copy("/proc/self/maps", out.join("maps.txt")).expect("maps");
    let exe = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    std::fs::write(out.join("exe.txt"), &exe).expect("exe");
    let mut sorted = counts.clone();
    sorted.sort_unstable();
    println!(
        "idle probe {case}: {frames} frames after {warm_frames} warm; allocations per frame (every \
         thread): median {}, min {}, max {}; {} records ({dropped} dropped); out {} exe {exe}",
        sorted[sorted.len() / 2],
        sorted[0],
        sorted[sorted.len() - 1],
        records.len(),
        out.display()
    );
    assert_eq!(dropped, 0, "raise RESERVE_PER_FRAME");
}

/// The ratchet's app for `case` (`startup_idle_ratchet::build_app`, the two cases kept here).
fn build_app(case: &str, device: RenderDevice) -> App {
    use regia_framework::camera::CameraPlugin;
    use regia_framework::character::{CharacterPlugin, use_physics_character_controller};
    use regia_framework::character_control::CharacterControlPlugin;
    use regia_framework::save_flow::SaveFlowPlugin;
    use regia_framework::save_game::SavePlugin;
    use regia_framework::script::ScriptPlugin;

    let mut app = App::new();
    app.insert_resource(device);
    app.add_plugins(DefaultPlugins);
    match case {
        "hello_window" => {
            app.add_systems(Update, animate_clear_color);
        }
        "template_character" => {
            add_unique(&mut app, regia_scene::ScenePlugin);
            add_unique(&mut app, regia::physics::PhysicsPlugin);
            add_unique(&mut app, CharacterPlugin);
            add_unique(&mut app, CharacterControlPlugin);
            add_unique(&mut app, CameraPlugin);
            add_unique(&mut app, ScriptPlugin);
            add_unique(
                &mut app,
                regia_input::InputPlugin::new(regia_input::InputConfig::default()),
            );
            add_unique(&mut app, SavePlugin::default());
            add_unique(&mut app, SaveFlowPlugin);
            use_physics_character_controller(&mut app);
        }
        other => panic!("unknown case {other} (hello_window, template_character)"),
    }
    app.finish_plugins();
    app
}

/// Adds `plugin` unless a plugin of its type is already in the app.
fn add_unique<P: Plugin>(app: &mut App, plugin: P) {
    if !app.has_plugin(std::any::type_name::<P>()) {
        app.add_plugins(plugin);
    }
}

/// The sample's system: cycles the clear color with time.
fn animate_clear_color(time: Res<Time>, mut clear: ResMut<regia_render::ClearColor>) {
    let t = f64::from(time.elapsed_secs());
    clear.0 = [0.5 + 0.3 * t.sin(), 0.4, 0.6, 1.0];
}

/// The ratchet's floor quad and 320x180 texture camera.
fn spawn_view(world: &mut World) {
    let vertex = |x: f32, z: f32| LabVertex {
        position: [x, 0.0, z],
        normal: [0.0, 1.0, 0.0],
        uv: [x / 20.0 + 0.5, z / 20.0 + 0.5],
        tangent: [1.0, 0.0, 0.0, 1.0],
        color: [1.0; 4],
        joints: [0; 4],
        weights: [0.0; 4],
    };
    let mesh = std::sync::Arc::new(CpuMesh {
        vertices: vec![
            vertex(-10.0, -10.0),
            vertex(10.0, -10.0),
            vertex(10.0, 10.0),
            vertex(-10.0, 10.0),
        ],
        indices: vec![0, 1, 2, 2, 3, 0],
    });
    let material = std::sync::Arc::new(CpuMaterial {
        base_color: [0.35, 0.38, 0.42, 1.0],
        roughness: 0.9,
        ..CpuMaterial::default()
    });
    let floor = Transform::default();
    world.spawn((
        floor,
        GlobalTransform(floor.compute_affine()),
        MeshRenderer::new(mesh, material),
    ));
    let eye = Transform::from_translation(regia_core::math::Vec3::new(0.0, 3.0, 12.0));
    world.spawn((
        eye,
        GlobalTransform(eye.compute_affine()),
        Camera {
            target: RenderTarget::Texture { asset_id: 1 },
            ..Camera::default()
        },
        TextureViewSettings {
            size: [320, 180],
            ..TextureViewSettings::default()
        },
    ));
}
