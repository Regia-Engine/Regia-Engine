// SPDX-License-Identifier: MPL-2.0
//! Spec 141 § 6.4, § 7 acceptance (ADR-11174): grass parts under every pusher and recovers, a
//! vehicle leaves a continuous crushed track, trails come back when the camera returns, gust
//! fronts travel across a meadow, and the field is deterministic. CPU mirror (the authority the
//! GPU stamp pass mirrors); no GPU needed.

use regia_scene::wind_field::GustFront;
use regia_terrain::grass::blade_response::{BladeFront, blade_gust_lean, blade_mode_hz};
use regia_terrain::grass::trample::{
    TRAMPLE_CRUSH_BEND_RAD, TrampleCapsule, TrampleField, TramplePusher, TrampleRecovery,
};

const HZ: f32 = 60.0;

fn capsule_walker(key: u64, x: f32, z: f32, v: [f32; 2], mass: f32, radius: f32) -> TramplePusher {
    TramplePusher {
        key,
        capsules: vec![TrampleCapsule {
            a: [x, radius, z],
            b: [x, 1.8 - radius, z],
            radius,
        }],
        velocity: [v[0], 0.0, v[1]],
        mass_kg: mass,
        strength: 1.0,
        ground_y: 0.0,
    }
}

/// Walks a 70 kg, r 0.3 m capsule at 1.5 m/s from x = −10 to x = 10 along z = 0; returns the
/// field and the last tick.
fn walk(class_total_s: f32) -> (TrampleField, u64) {
    let mut f = TrampleField::new(512, 0.125, class_total_s, HZ);
    f.recenter([0.0, 0.0]);
    let speed = 1.5;
    let ticks = (20.0 / speed * HZ) as u64;
    for k in 0..=ticks {
        let x = -10.0 + speed * k as f32 / HZ;
        f.stamp_tick(k + 1, HZ, &[capsule_walker(1, x, 0.0, [speed, 0.0], 70.0, 0.3)]);
    }
    (f, ticks + 1)
}

#[test]
fn walking_leaves_a_trail() {
    for (name, class) in [
        ("lawn", TrampleRecovery::LAWN),
        ("meadow", TrampleRecovery::MEADOW),
        ("tall_grass", TrampleRecovery::TALL_GRASS),
    ] {
        let (f, last) = walk(class.total_s());
        let t = f.texel_m();
        let mut inside = 0;
        let mut min_bend = f32::INFINITY;
        // Behind the capsule, in a strip of its width (texel centres well inside the radius).
        let mut x = -8.0;
        while x < 9.6 {
            let mut z = -0.3 + t;
            while z <= 0.3 - t {
                let (bend, _) = f
                    .bend_at(x, z, last as f64, HZ, class)
                    .unwrap_or_else(|| panic!("{name}: no trample at ({x}, {z})"));
                let walked_past = (x + 10.0) / 1.5 * HZ;
                let age_s = (last as f32 - walked_past) / HZ;
                if age_s <= class.hold_s {
                    min_bend = min_bend.min(bend);
                    inside += 1;
                }
                z += t;
            }
            x += t;
        }
        // Lawn's hold is short: only the last metres are still held.
        assert!(inside > 0, "{name}: no held texel");
        assert!(
            min_bend > std::f32::consts::FRAC_PI_4,
            "{name}: blades behind the walker bend {:.1}° (> 45° wanted)",
            min_bend.to_degrees()
        );
        // Outside the strip nothing is stamped.
        assert!(
            f.texel_at(0.0, 0.3 + 2.0 * t).is_none(),
            "{name}: stamp outside the capsule"
        );
        // Three recovery times later every blade is back under 10 % of its bend.
        let later = last as f64 + f64::from(3.0 * class.recovery_s * HZ);
        let mut worst = 0.0f32;
        let mut x = -8.0;
        while x < 8.0 {
            if let Some((bend, _)) = f.bend_at(x, 0.0, later, HZ, class) {
                worst = worst.max(bend.abs());
            }
            x += t;
        }
        let ten_percent = 0.1 * min_bend;
        assert!(
            worst < ten_percent,
            "{name}: {:.2}° left three recovery times later (< {:.2}° wanted)",
            worst.to_degrees(),
            ten_percent.to_degrees()
        );
        println!(
            "{name}: held bend >= {:.1}° over {inside} texels; {:.3}° three recovery times later",
            min_bend.to_degrees(),
            worst.to_degrees()
        );
    }
}

#[test]
fn walking_bend_points_away_from_the_path_and_forward() {
    let (f, _) = walk(TrampleRecovery::MEADOW.total_s());
    let left = f.texel_at(0.0, 0.2).expect("stamped");
    let right = f.texel_at(0.0, -0.2).expect("stamped");
    assert!(
        left.direction[1] > 0.0 && right.direction[1] < 0.0,
        "parted away from the axis"
    );
    assert!(
        left.direction[0] > 0.0 && right.direction[0] > 0.0,
        "blended with the velocity"
    );
}

#[test]
fn vehicle_track_is_continuous() {
    // A 30 m/s body with narrow (0.2 m) wheel capsules moves 0.5 m per tick, more than a
    // wheel's width: only the swept footprint keeps the track closed. Diagonal, so no axis helps.
    let dir = [0.8f32, 0.6f32];
    let speed = 30.0;
    let mut f = TrampleField::new(512, 0.125, TrampleRecovery::CRUSHED.total_s(), HZ);
    f.recenter([0.0, 0.0]);
    let ticks = 60u64;
    let start = [-12.0f32, -9.0f32];
    for k in 0..=ticks {
        let s = speed * k as f32 / HZ;
        let c = [start[0] + dir[0] * s, start[1] + dir[1] * s];
        f.stamp_tick(
            k + 1,
            HZ,
            &[capsule_walker(
                3,
                c[0],
                c[1],
                [dir[0] * speed, dir[1] * speed],
                2000.0,
                0.2,
            )],
        );
    }
    let t = f.texel_m();
    // Walk the centre line in quarter texels; count the longest run of unstamped texels.
    let mut gap = 0u32;
    let mut worst_gap = 0u32;
    let mut last_texel = None;
    let mut s = 0.5;
    while s < speed - 0.5 {
        let p = [start[0] + dir[0] * s, start[1] + dir[1] * s];
        let texel = f.texel_of(p[0], p[1]);
        if Some(texel) != last_texel {
            last_texel = Some(texel);
            if f.texel_at(p[0], p[1]).is_some() {
                gap = 0;
            } else {
                gap += 1;
                worst_gap = worst_gap.max(gap);
            }
        }
        s += 0.25 * t;
    }
    assert!(worst_gap <= 1, "a gap of {worst_gap} texels in the 30 m/s track");
    println!("30 m/s track: longest gap {worst_gap} texels");

    // The 2000 kg body crushes: 60 s later its track is still more than half bent, even on a
    // lawn (whose own class would have recovered within 5 s).
    let last = (ticks + 1) as f64;
    let later = last + 60.0 * f64::from(HZ);
    let mut s = 1.0;
    let mut least = f32::INFINITY;
    while s < speed - 1.0 {
        let p = [start[0] + dir[0] * s, start[1] + dir[1] * s];
        let texel = f.texel_at(p[0], p[1]).expect("stamped");
        assert!(texel.crushed, "a 2000 kg body crushes");
        let (bend, _) = f
            .bend_at(p[0], p[1], later, HZ, TrampleRecovery::LAWN)
            .expect("stamped");
        least = least.min(bend / (texel.strength * TRAMPLE_CRUSH_BEND_RAD));
        s += 0.5;
    }
    assert!(
        least > 0.5,
        "crushed track {least:.3} bent after 60 s (> 0.5 wanted)"
    );
    println!(
        "2000 kg track after 60 s: {:.1} % of its bend left",
        least * 100.0
    );

    // A 70 kg walker on the same lawn does not crush.
    let mut g = TrampleField::new(128, 0.125, 10.0, HZ);
    g.recenter([0.0, 0.0]);
    g.stamp_tick(1, HZ, &[capsule_walker(4, 0.0, 0.0, [1.0, 0.0], 70.0, 0.3)]);
    assert!(!g.texel_at(0.0, 0.0).expect("stamped").crushed);
}

#[test]
fn trail_restamps_on_return() {
    let class = TrampleRecovery::TALL_GRASS;
    let mut f = TrampleField::new(256, 0.125, class.total_s(), HZ);
    f.recenter([0.0, 0.0]);
    // A walk with a turn and a speed change (several trail runs).
    let mut tick = 0u64;
    let mut pos = [-6.0f32, -2.0f32];
    for (v, n) in [([1.5f32, 0.0f32], 120u32), ([1.0, 1.0], 90), ([0.6, -0.2], 60)] {
        for _ in 0..n {
            tick += 1;
            pos = [pos[0] + v[0] / HZ, pos[1] + v[1] / HZ];
            f.stamp_tick(tick, HZ, &[capsule_walker(11, pos[0], pos[1], v, 80.0, 0.35)]);
        }
    }
    let region: Vec<[f32; 2]> = (0..160)
        .flat_map(|i| (0..80).map(move |j| [-8.0 + i as f32 * 0.1, -4.0 + j as f32 * 0.1]))
        .collect();
    let before: Vec<_> = region.iter().map(|p| f.texel_at(p[0], p[1])).collect();
    let stamped = before.iter().filter(|t| t.is_some()).count();
    assert!(stamped > 300, "the walk stamped {stamped} sample points");
    // The camera leaves (the window no longer covers the trail) for 5 s, then comes back.
    f.recenter([300.0, 0.0]);
    for _ in 0..300 {
        tick += 1;
        f.stamp_tick(tick, HZ, &[]);
    }
    assert!(
        region.iter().all(|p| f.texel_at(p[0], p[1]).is_none()),
        "trail left the window"
    );
    let _ = f.take_frame();
    f.recenter([0.0, 0.0]);
    let frame = f.take_frame();
    assert!(
        !frame.restamps.is_empty(),
        "the return re-stamps from the trail list"
    );
    // Re-stamping replays each run's per-tick stamps from its first position and constant motion;
    // the walk accumulated its positions tick by tick, so a texel centre within float error of a
    // capsule's edge (or of a direction byte's rounding) may read differently: at most 0.5 %.
    let mut worst_tick = 0u64;
    let mut edge = 0usize;
    for (b, a) in before.iter().zip(region.iter().map(|p| f.texel_at(p[0], p[1]))) {
        match (b, a) {
            (None, None) => {}
            (Some(b), Some(a)) => {
                worst_tick = worst_tick.max(a.tick.abs_diff(b.tick));
                assert_eq!(a.crushed, b.crushed);
                assert!((a.strength - b.strength).abs() < 1e-6);
                let dot = a.direction[0] * b.direction[0] + a.direction[1] * b.direction[1];
                if dot < 0.9999 {
                    // One direction byte apart (1.4°) at most.
                    assert!(dot > 0.999, "directions {:?} vs {:?}", a.direction, b.direction);
                    edge += 1;
                }
            }
            _ => edge += 1,
        }
    }
    assert!(
        edge * 200 <= stamped,
        "{edge} of {stamped} sample points differ after the re-stamp"
    );
    // Within one tick's recovery: the stamp tick of every texel matches to one tick.
    assert!(worst_tick <= 1, "re-stamped ticks differ by {worst_tick}");
    println!(
        "restamp: {stamped} sample points, worst tick difference {worst_tick}, {edge} edge points, {} trail runs",
        f.counts().trails
    );
}

#[test]
fn gust_front_crosses_the_meadow() {
    let front = GustFront {
        spawn_tick: 0,
        origin_m: [0.0, 0.0],
        direction: [0.6, 0.8],
        speed_m_per_s: 12.0,
        strength_m_per_s: 5.0,
        lateral_extent_m: 300.0,
        rise_m: 15.0,
        decay_m: 60.0,
    };
    let fronts = [BladeFront::from_gust(&front, HZ, 0)];
    let hz = blade_mode_hz(0.5);
    // Blades along the front's path, 50 m apart.
    let peaks: Vec<(f32, f32)> = (0..5)
        .map(|i| {
            let d = 20.0 + 50.0 * i as f32;
            let pos = [0.6 * d, 0.8 * d];
            let mut best = (0.0f32, 0.0f32);
            let mut t = 0.0f32;
            while t < 40.0 {
                let l = blade_gust_lean(&fronts, pos, t, hz);
                let m = (l[0] * l[0] + l[1] * l[1]).sqrt();
                if m > best.1 {
                    best = (t, m);
                }
                t += 0.001;
            }
            assert!(
                best.1 > 0.05,
                "the front bends the blade at {d} m: {:.3} rad",
                best.1
            );
            (d, best.0)
        })
        .collect();
    for w in peaks.windows(2) {
        let speed = (w[1].0 - w[0].0) / (w[1].1 - w[0].1);
        assert!(
            (speed - 12.0).abs() / 12.0 < 0.05,
            "peaks travel at {speed:.2} m/s between {} m and {} m (12 m/s ± 5 % wanted)",
            w[0].0,
            w[1].0
        );
    }
    let all = (peaks[4].0 - peaks[0].0) / (peaks[4].1 - peaks[0].1);
    println!("tip deflection peaks travel at {all:.3} m/s (front 12 m/s); peaks {peaks:?}");
    // The blade leans downwind.
    let l = blade_gust_lean(&fronts, [0.6 * 70.0, 0.8 * 70.0], peaks[1].1, hz);
    assert!(l[0] > 0.0 && l[1] > 0.0);
}

fn history(order: bool) -> TrampleField {
    let mut f = TrampleField::new(256, 0.125, 200.0, HZ);
    f.recenter([0.0, 0.0]);
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut rnd = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 40) as f32 / (1u64 << 24) as f32
    };
    let mut pos: Vec<[f32; 2]> = (0..6).map(|i| [-10.0 + 3.0 * i as f32, -5.0]).collect();
    for tick in 1..=400u64 {
        let mut pushers: Vec<TramplePusher> = pos
            .iter_mut()
            .enumerate()
            .map(|(i, p)| {
                let v = [rnd() * 4.0 - 1.0, rnd() * 4.0 - 1.0];
                *p = [p[0] + v[0] / HZ, p[1] + v[1] / HZ];
                let mass = [70.0, 20.0, 900.0, 70.0, 5.0, 2000.0][i];
                capsule_walker(i as u64 + 100, p[0], p[1], v, mass, 0.25 + 0.1 * i as f32)
            })
            .collect();
        if !order {
            pushers.reverse();
        }
        if tick == 200 {
            f.recenter([20.0, 10.0]);
        }
        f.stamp_tick(tick, HZ, &pushers);
    }
    f
}

#[test]
fn trample_is_deterministic() {
    let a = history(true);
    let b = history(true);
    let c = history(false);
    assert_eq!(a.texels(), b.texels(), "two runs of one history");
    assert_eq!(
        a.texels(),
        c.texels(),
        "the order pushers are listed in does not matter"
    );
    assert_eq!(a.trails().collect::<Vec<_>>(), c.trails().collect::<Vec<_>>());
    assert_eq!(a.coarse(), c.coarse());
    let stamped = a.texels().iter().filter(|t| **t != 0).count();
    assert!(stamped > 1000, "the history stamped {stamped} texels");
}

#[test]
fn coarse_grid_sees_trails_outside_the_window() {
    let tall = TrampleRecovery::TALL_GRASS;
    let (mut f, last) = walk(tall.total_s());
    f.recenter([500.0, 500.0]);
    assert!(f.texel_at(0.0, 0.0).is_none());
    // The walker crossed this cell about 6 s before the last tick: tall grass still holds.
    let share = f.coarse().bend_share(0.0, 0.0, last, HZ, tall);
    assert!(share > 0.5, "an AI still sees the trail: {share}");
    assert_eq!(f.coarse().bend_share(0.0, 5.0, last, HZ, tall), 0.0);
}

#[test]
fn clear_removes_everything() {
    let (mut f, _) = walk(TrampleRecovery::MEADOW.total_s());
    f.clear();
    assert!(f.texels().iter().all(|t| *t == 0));
    assert_eq!(f.counts().trails, 0);
    assert!(f.coarse().is_empty());
    assert!(f.take_frame().cleared);
}

#[test]
fn ff_grass_trample_positive_bend_with_fractional_clock() {
    use regia_app::prelude::*;
    use regia_core::math::Vec3;
    use regia_render::Camera;
    use regia_render::foliage_dynamics::FoliageClock;
    use regia_render::foliage_dynamics::contact::{
        FoliagePusher, FoliagePushers, PusherCapsule, PusherDrive, PusherRank,
    };
    use regia_scene::propagate::propagate_transforms;
    use regia_scene::{GlobalTransform, Transform};
    use regia_terrain::grass::TerrainGrassHandle;
    use regia_terrain::grass::trample::bend_envelope;
    use regia_terrain::grass::trample_run::{GrassTrample, GrassTramplePlugin};

    let mut app = App::new();
    app.add_systems(PostUpdate, propagate_transforms);
    app.add_plugins(GrassTramplePlugin);
    app.insert_resource(TerrainGrassHandle::new_linked());
    app.init_resource::<FoliagePushers>();
    app.world_mut().spawn((
        Transform::default(),
        GlobalTransform::default(),
        Camera::default(),
    ));

    let stand = || FoliagePusher {
        key: 42,
        rank: PusherRank::Player,
        drive: PusherDrive::Driven,
        capsules: vec![PusherCapsule::new(
            Vec3::new(0.0, 0.25, 0.0),
            Vec3::new(0.0, 1.5, 0.0),
            0.3,
        )],
        velocity: Vec3::ZERO,
        center: Vec3::new(0.0, 0.9, 0.0),
        mass_kg: 70.0,
        strength: 1.0,
        gameplay: true,
        ..FoliagePusher::default()
    };

    for (tick, fraction) in [(10u64, 0.5f32), (10, 1.0), (11, 0.25), (11, 0.5)] {
        app.insert_resource(FoliageClock {
            tick,
            fraction,
            hz: 60.0,
            auto_advance: false,
        });
        app.world_mut().resource_mut::<FoliagePushers>().pushers = vec![stand()];
        app.update();
        let upload = app
            .world()
            .resource::<TerrainGrassHandle>()
            .take_trample()
            .expect("trample upload");
        let trample = app.world().resource::<GrassTrample>();
        let raw = trample.field.raw_at(0.0, 0.0);
        assert_ne!(
            raw, 0,
            "tick {tick} frac {fraction}: standing pusher must stamp (0, 0)"
        );
        let rel_tick = (raw >> 16) as f32;
        let gpu_age_s = (upload.now_ticks - rel_tick) / upload.hz;
        let gpu_env = bend_envelope(gpu_age_s, TrampleRecovery::MEADOW);
        assert!(
            gpu_age_s >= 0.0 && gpu_env > 0.5,
            "tick {tick} frac {fraction}: GPU age must be non-negative and bent (now_ticks={}, rel_tick={rel_tick}, age_s={gpu_age_s}, env={gpu_env})",
            upload.now_ticks
        );
        let (cpu_bend, _) = trample
            .field
            .bend_at(
                0.0,
                0.0,
                upload.epoch as f64 + f64::from(upload.now_ticks),
                upload.hz,
                TrampleRecovery::MEADOW,
            )
            .expect("CPU bend");
        assert!(
            cpu_bend > 0.5,
            "tick {tick} frac {fraction}: CPU bend must be positive, got {cpu_bend}"
        );
    }
}

/// Spec 141 § 15 item 2: in the app's real frame (the foliage plugin and the trample plugin
/// together), the trample pass stamps the probe frame the foliage passes ran in, with stamps.
#[test]
fn trample_pass_runs_in_the_probe_frame() {
    use regia_app::prelude::*;
    use regia_core::math::Vec3;
    use regia_render::Camera;
    use regia_render::foliage_dynamics::contact::{
        FoliagePusher, FoliagePushers, PusherCapsule, PusherDrive,
    };
    use regia_render::foliage_dynamics::{FoliageDynamicsPlugin, FoliagePassProbe};
    use regia_scene::propagate::propagate_transforms;
    use regia_scene::{GlobalTransform, Transform};
    use regia_terrain::grass::trample_run::GrassTramplePlugin;

    let mut app = App::new();
    app.add_systems(PostUpdate, propagate_transforms);
    app.add_plugins(FoliageDynamicsPlugin);
    app.add_plugins(GrassTramplePlugin);
    regia_app::enable_fixed_step(&mut app, 60.0);
    app.world_mut().spawn((
        Transform::default(),
        GlobalTransform::default(),
        Camera::default(),
    ));
    let mut stamped = 0u32;
    for frame in 0..10u32 {
        let x = -1.0 + frame as f32 / 60.0;
        app.world_mut().resource_mut::<FoliagePushers>().pushers = vec![FoliagePusher {
            key: 7,
            drive: PusherDrive::Driven,
            capsules: vec![PusherCapsule::new(
                Vec3::new(x, 0.25, 0.0),
                Vec3::new(x, 1.5, 0.0),
                0.3,
            )],
            velocity: Vec3::new(1.0, 0.0, 0.0),
            center: Vec3::new(x, 0.9, 0.0),
            mass_kg: 70.0,
            strength: 1.0,
            gameplay: true,
            ..FoliagePusher::default()
        }];
        app.update();
        let probe = *app.world().resource::<FoliagePassProbe>();
        assert_eq!(probe.frame, u64::from(frame) + 1, "one probe frame per update");
        assert!(
            probe.trample.ran_in(probe.frame),
            "frame {frame}: the trample pass ran this frame: {probe:?}"
        );
        assert!(
            probe.pushers.ran_in(probe.frame),
            "frame {frame}: the foliage update ran in the same probe frame: {probe:?}"
        );
        stamped += probe.trample.changed;
    }
    assert!(stamped > 0, "the walker's stamps reached the trample field");
}
