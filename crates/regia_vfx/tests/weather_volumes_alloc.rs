// SPDX-License-Identifier: MPL-2.0
//! Heap allocations of a frame inside weather volumes (ADR-14625; spec 99 § 12: "no per-frame
//! allocation"). With the camera standing in overlapping volumes, steady frames of
//! [`blend_weather_volumes`] and of the readings every weather driver takes each frame
//! ([`Weather::current`], [`Weather::rates`], [`Weather::apply`]) make no heap allocation, both
//! while the shares hold still and while the camera walks through a blend band (the shares change
//! every frame, so the [`Weather`] is rewritten each one).
//!
//! Its own test binary: it installs a counting global allocator (the pattern of
//! `precip_alloc.rs`). Fixed frame counts, no wall clock.

#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use regia_core::math::Vec3;
use regia_ecs::ecs::system::{IntoSystem, System as EcsSystem};
use regia_ecs::prelude::*;
use regia_render::{Camera, CloudSettings, RenderTarget};
use regia_scene::{GlobalTransform, Transform};
use regia_vfx::weather::{
    WeatherConfig, WeatherVolume, WeatherVolumeProbe, WeatherVolumeShape, blend_weather_volumes,
};
use regia_vfx::{Weather, WeatherState};

struct Counting;
thread_local! {
    /// Whether this thread's allocations are being counted.
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static COUNTING: Cell<bool> = const { Cell::new(false) };
    /// Allocations counted on this thread.
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static COUNT: Cell<u64> = const { Cell::new(0) };
}

fn note() {
    if COUNTING.try_with(Cell::get).unwrap_or(false) {
        let _ = COUNT.try_with(|c| c.set(c.get() + 1));
    }
}

// SAFETY: every call forwards to the system allocator unchanged; counting only touches
// thread-local cells, which never allocate.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        note();
        // SAFETY: the caller upholds `GlobalAlloc::alloc`'s contract, passed through as is.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        note();
        // SAFETY: as `alloc`.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        note();
        // SAFETY: `ptr` and `layout` come from this allocator, which is the system one.
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` and `layout` come from this allocator, which is the system one.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

/// Heap allocations `f` makes on this thread.
fn allocations(f: impl FnOnce()) -> u64 {
    COUNT.with(|c| c.set(0));
    COUNTING.with(|c| c.set(true));
    f();
    COUNTING.with(|c| c.set(false));
    COUNT.with(Cell::get)
}

fn at(x: f32) -> GlobalTransform {
    GlobalTransform::IDENTITY.mul_transform(&Transform::from_translation(Vec3::new(x, 0.0, 0.0)))
}

/// One frame's weather work: the volume system, then the readings the drivers take.
fn frame(
    system: &mut impl EcsSystem<In = (), Out = ()>,
    world: &mut World,
    config: &WeatherConfig,
    clouds: &mut CloudSettings,
) {
    system.run((), world).expect("blend_weather_volumes runs");
    let weather = world.resource::<Weather>();
    std::hint::black_box(weather.current());
    std::hint::black_box(weather.rates(config));
    std::hint::black_box(weather.apply(clouds));
}

#[test]
fn frames_inside_weather_volumes_do_not_allocate() {
    let mut world = World::new();
    world.insert_resource(Weather::new(WeatherState::FAIR));
    world.insert_resource(WeatherVolumeProbe::default());
    // A level-wide tier, two overlapping boxes sharing a tier, and a sphere above them.
    let volumes = [
        (WeatherVolumeShape::Unbound, WeatherState::CLOUDY, 0),
        (
            WeatherVolumeShape::Box {
                half_extents: [50.0, 20.0, 50.0],
            },
            WeatherState::RAIN,
            1,
        ),
        (
            WeatherVolumeShape::Box {
                half_extents: [30.0, 20.0, 30.0],
            },
            WeatherState::OVERCAST,
            1,
        ),
        (WeatherVolumeShape::Sphere { radius: 40.0 }, WeatherState::SNOW, 2),
    ];
    for (shape, state, priority) in volumes {
        world.spawn((
            WeatherVolume {
                shape,
                blend_m: 10.0,
                state,
                priority,
                ..WeatherVolume::default()
            },
            GlobalTransform::IDENTITY,
        ));
    }
    let camera = world
        .spawn((
            Camera {
                target: RenderTarget::Window,
                ..Camera::default()
            },
            at(0.0),
        ))
        .id();
    let config = WeatherConfig::default();
    let mut clouds = CloudSettings::default();
    let mut system = IntoSystem::into_system(blend_weather_volumes);
    system.initialize(&mut world);
    // Warm frames: the system's scratch list, the probe and the weather's share list grow once.
    for _ in 0..3 {
        frame(&mut system, &mut world, &config, &mut clouds);
    }
    assert_eq!(
        world.resource::<Weather>().volume_shares().len(),
        4,
        "every volume reaches the centre"
    );

    let still = allocations(|| {
        for _ in 0..10 {
            frame(&mut system, &mut world, &config, &mut clouds);
        }
    });
    assert_eq!(still, 0, "steady frames inside four volumes allocate");

    // Walking out through the blend bands: the shares change every frame.
    let mut walked = 0;
    for step in 0..20 {
        *world
            .get_mut::<GlobalTransform>(camera)
            .expect("camera transform") = at(20.0 + step as f32);
        walked += allocations(|| frame(&mut system, &mut world, &config, &mut clouds));
    }
    let probe = world.resource::<WeatherVolumeProbe>();
    assert!(
        probe.reached.iter().any(|(_, w)| *w < 1.0),
        "the walk ends in a blend band: {:?}",
        probe.reached
    );
    assert_eq!(walked, 0, "frames walking through blend bands allocate");
}
