// SPDX-License-Identifier: MPL-2.0
//! Spec 141 § 14 "Field" bars for the CPU mirror, and the source models' closed forms.

use super::*;

const HZ: f32 = 60.0;

fn gust(spawn_tick: u64, speed: f32) -> GustFront {
    GustFront {
        spawn_tick,
        origin_m: [-50.0, 0.0],
        direction: [1.0, 0.0],
        speed_m_per_s: speed,
        strength_m_per_s: 3.0,
        lateral_extent_m: 200.0,
        rise_m: 15.0,
        decay_m: 60.0,
    }
}

fn instance(id: u64, position: [f32; 3], kind: WindSourceKind) -> WindSourceInstance {
    WindSourceInstance {
        id,
        position,
        source: WindSource {
            kind,
            gameplay: false,
        },
    }
}

/// The first tick (fractional, linearly interpolated) at which `gusting` at `point` reaches
/// half its peak.
fn arrival(field: &WindField, point: [f32; 3], ticks: u64) -> f64 {
    let mut prev = 0.0f32;
    for t in 0..ticks {
        let g = field.sample(point, t).gusting;
        if g >= 0.5 {
            let frac = f64::from((0.5 - prev) / (g - prev));
            return (t as f64 - 1.0) + frac;
        }
        prev = g;
    }
    panic!("the front never reached {point:?}");
}

/// Spec 141 § 14 Field: a gust front's arrival times at points 100 m apart match its travel
/// speed within 2 %.
#[test]
fn gust_front_travels_at_its_speed() {
    let speed = 7.2;
    let mut field = WindField::with_mean([6.5, 0.0]);
    field.gusts.push(gust(30, speed));
    let a = arrival(&field, [0.0, 10.0, 0.0], 6_000);
    let b = arrival(&field, [100.0, 10.0, 0.0], 6_000);
    let measured = (b - a) / f64::from(HZ);
    let expected = 100.0 / f64::from(speed);
    let error = (measured / expected - 1.0).abs();
    println!("gust arrival: measured {measured:.4} s, expected {expected:.4} s, error {error:.5}");
    assert!(error < 0.02, "measured {measured} s, expected {expected} s");
    // The front carries extra wind: at the peak at A the along-wind speed is above the mean.
    let peak = field
        .gusts
        .first()
        .and_then(|g| g.peak_tick_at([0.0, 0.0], HZ))
        .expect("peak tick");
    let mut calm = field.clone();
    calm.turbulence_override = Some(0.0);
    let at_peak = calm.sample([0.0, 10.0, 0.0], peak);
    assert!(at_peak.gusting > 0.95, "{at_peak:?}");
    assert!(
        at_peak.velocity[0] > 6.5 + 0.9 * 3.0,
        "the gust adds its strength on the center line: {at_peak:?}"
    );
    // Off the center line by two lateral extents the front is weak.
    let side = calm.sample([0.0, 10.0, 400.0], peak);
    assert!(side.gusting < 0.15, "{side:?}");
}

fn busy_field(seed: u64) -> WindField {
    let mut field = WindField::with_mean([8.0, 3.0]);
    field.seed = seed;
    field.gustiness = 0.4;
    field.canopy_height_m = 6.0;
    field.roughness = RoughnessMap {
        origin_m: [-256.0, -256.0],
        cell_m: 64.0,
        width: 8,
        depth: 8,
        z0_m: (0..64).map(|i| [0.0002, 0.03, 0.1, 1.0][i % 4]).collect(),
        default_m: WIND_DEFAULT_ROUGHNESS_M,
    };
    field.gusts = vec![gust(0, 8.5), gust(120, 9.0), gust(400, 7.5)];
    field.set_sources(vec![
        instance(
            1,
            [10.0, 2.0, 5.0],
            WindSourceKind::Blast {
                charge_kg: 20.0,
                front_speed_m_per_s: 60.0,
                start_tick: 50,
            },
        ),
        instance(
            2,
            [-30.0, 25.0, 12.0],
            WindSourceKind::Rotor {
                thrust_n: 30_000.0,
                radius_m: 6.0,
            },
        ),
        instance(
            3,
            [40.0, 1.0, -20.0],
            WindSourceKind::Vehicle {
                velocity_m_per_s: Vec3::new(15.0, 0.0, 4.0),
                frontal_area_m2: 4.0,
            },
        ),
        instance(
            4,
            [0.0, 3.0, 40.0],
            WindSourceKind::Directional {
                velocity_m_per_s: Vec3::new(0.0, 0.0, -9.0),
                length_m: 30.0,
                radius_m: 6.0,
                soft_edge_m: 2.0,
            },
        ),
        instance(
            5,
            [-20.0, 0.0, -30.0],
            WindSourceKind::Swirl {
                axis: Vec3::Y,
                core_radius_m: 3.0,
                max_speed_m_per_s: 12.0,
                radius_m: 20.0,
                half_height_m: 15.0,
            },
        ),
        instance(
            6,
            [25.0, 4.0, 25.0],
            WindSourceKind::Radial {
                strength_m_per_s: -6.0,
                radius_m: 15.0,
            },
        ),
    ]);
    field
}

/// 1000 seeded points in a 200 m × 40 m × 200 m box.
fn seeded_points() -> Vec<[f32; 3]> {
    let mut state = 0x1234_5678u32;
    let mut next = || {
        state = lowbias32(state.wrapping_add(0x9e37_79b9));
        (state >> 8) as f32 / 16_777_216.0
    };
    (0..1000)
        .map(|_| {
            [
                next() * 200.0 - 100.0,
                next() * 40.0 + 0.05,
                next() * 200.0 - 100.0,
            ]
        })
        .collect()
}

fn run_digest(field: &WindField, points: &[[f32; 3]]) -> (u64, f32) {
    let mut digest = 0xcbf2_9ce4_8422_2325u64;
    let mut peak = 0.0f32;
    for tick in 0..600u64 {
        let frame = field.frame(tick);
        for p in points {
            let s = frame.sample(*p);
            for x in [
                s.velocity[0],
                s.velocity[1],
                s.velocity[2],
                s.turbulence,
                s.gusting,
            ] {
                digest = (digest ^ u64::from(x.to_bits())).wrapping_mul(0x0100_0000_01b3);
            }
            peak = peak.max(s.velocity[0].abs());
        }
    }
    (digest, peak)
}

/// Spec 141 § 14 Field: the CPU mirror equals itself bit for bit over two runs of 600 ticks over
/// 1000 seeded points, with every layer and every source kind active.
#[test]
fn wind_mirror_is_bit_identical() {
    let points = seeded_points();
    let (a, peak) = run_digest(&busy_field(7), &points);
    let (b, _) = run_digest(&busy_field(7), &points);
    // A third run on another thread (another stack, another allocation order).
    let handle = std::thread::spawn({
        let points = points.clone();
        move || run_digest(&busy_field(7), &points).0
    });
    let c = handle.join().expect("thread");
    println!("mirror digest {a:016x}, peak |u_x| {peak:.2} m/s");
    assert_eq!(a, b, "two runs give the same bits");
    assert_eq!(a, c, "a run on another thread gives the same bits");
    assert!(peak > 5.0, "the field is not trivially zero");
    let (other, _) = run_digest(&busy_field(8), &points);
    assert_ne!(a, other, "the seed reaches the bits");
}

/// Spec 141 § 5.1 layer 4: the finite-difference divergence of the turbulence layer is under
/// 1 % of its gradient magnitude.
#[test]
fn turbulence_is_divergence_free() {
    let mut field = WindField::with_mean([10.0, 0.0]);
    field.seed = 99;
    let frame = field.frame(0);
    let h = 0.01f32;
    let mut state = 5u32;
    let mut next = || {
        state = lowbias32(state.wrapping_add(0x9e37_79b9));
        (state >> 8) as f32 / 16_777_216.0
    };
    let (mut sum_div, mut sum_grad, mut max_div) = (0.0f64, 0.0f64, 0.0f64);
    let n = 400;
    for _ in 0..n {
        let p = [next() * 60.0 - 30.0, next() * 30.0 + 1.0, next() * 60.0 - 30.0];
        let mut jac = [[0.0f64; 3]; 3];
        for axis in 0..3 {
            let mut plus = p;
            let mut minus = p;
            plus[axis] += h;
            minus[axis] -= h;
            let a = frame.turbulence_unit(plus);
            let b = frame.turbulence_unit(minus);
            let step = f64::from(plus[axis] - minus[axis]);
            for c in 0..3 {
                jac[c][axis] = (f64::from(a[c]) - f64::from(b[c])) / step;
            }
        }
        let div = (jac[0][0] + jac[1][1] + jac[2][2]).abs();
        let grad = jac.iter().flatten().map(|v| v * v).sum::<f64>().sqrt();
        sum_div += div;
        sum_grad += grad;
        max_div = max_div.max(div);
    }
    let mean_grad = sum_grad / f64::from(n);
    let ratio = sum_div / sum_grad;
    println!(
        "turbulence: mean |div| / mean |grad| = {ratio:.2e}, max |div| / mean |grad| = {:.2e}",
        max_div / mean_grad
    );
    assert!(ratio < 0.01, "mean ratio {ratio}");
    assert!(
        max_div < 0.01 * mean_grad,
        "max |div| {max_div} vs mean |grad| {mean_grad}"
    );
}

/// The turbulence layer has about unit RMS per component (so σ means what it says) and a
/// zero mean.
#[test]
fn turbulence_has_about_unit_rms() {
    let field = WindField::with_mean([10.0, 0.0]);
    let frame = field.frame(0);
    let (mut sum, mut sq) = ([0.0f64; 3], [0.0f64; 3]);
    let n = 20_000;
    let mut state = 11u32;
    let mut next = || {
        state = lowbias32(state.wrapping_add(0x9e37_79b9));
        (state >> 8) as f32 / 16_777_216.0
    };
    for _ in 0..n {
        let p = [next() * 2000.0, next() * 100.0, next() * 2000.0];
        let t = frame.turbulence_unit(p);
        for c in 0..3 {
            sum[c] += f64::from(t[c]);
            sq[c] += f64::from(t[c]) * f64::from(t[c]);
        }
    }
    for c in 0..3 {
        let mean = sum[c] / f64::from(n);
        let rms = (sq[c] / f64::from(n) - mean * mean).sqrt();
        println!("turbulence component {c}: mean {mean:.3}, rms {rms:.3}");
        assert!(mean.abs() < 0.1, "component {c} mean {mean}");
        assert!((0.5..2.0).contains(&rms), "component {c} rms {rms}");
    }
}

fn first_moving_tick(field: &WindField, p: [f32; 3], ticks: u64) -> u64 {
    (0..ticks)
        .find(|t| field.sample(p, *t).velocity_vec3().length() > 0.0)
        .expect("the blast reached the point")
}

/// Spec 141 § 5.5 Blast: the front reaches each point at `start + distance / speed`, the wind
/// behind it points away from the blast and swings back in the suction phase, and a nearer
/// point gets a stronger pulse.
#[test]
fn blast_front_arrives_by_distance() {
    let mut field = WindField {
        turbulence_override: Some(0.0),
        ..WindField::default()
    };
    let start = 100u64;
    let center = [0.0, 1.0, 0.0];
    field.set_sources(vec![instance(
        1,
        center,
        WindSourceKind::Blast {
            charge_kg: 10.0,
            front_speed_m_per_s: WIND_BLAST_FRONT_SPEED_M_PER_S,
            start_tick: start,
        },
    )]);
    let mut arrivals = Vec::new();
    for r in [10.0f32, 30.0, 60.0] {
        let p = [r, 1.0, 0.0];
        let tick = first_moving_tick(&field, p, 1_000);
        let expected = start as f64 + f64::from(r / WIND_BLAST_FRONT_SPEED_M_PER_S) * f64::from(HZ);
        println!("blast at {r} m: arrival tick {tick}, expected {expected:.2}");
        assert!(
            (tick as f64 - expected).abs() <= 1.0,
            "r = {r}: tick {tick}, expected {expected}"
        );
        let first = field.sample(p, tick).velocity;
        assert!(first[0] > 0.0, "outward at the front: {first:?}");
        let reverse = (tick..tick + 600).any(|t| field.sample(p, t).velocity[0] < 0.0);
        assert!(reverse, "r = {r}: the suction phase reverses the wind");
        let strongest = (tick..tick + 600)
            .map(|t| field.sample(p, t).velocity[0])
            .fold(0.0f32, f32::max);
        arrivals.push((tick, strongest));
    }
    assert!(
        arrivals[0].0 < arrivals[1].0 && arrivals[1].0 < arrivals[2].0,
        "{arrivals:?}"
    );
    assert!(
        arrivals[0].1 > arrivals[2].1,
        "a nearer point gets a stronger pulse: {arrivals:?}"
    );
    // Before the detonation nothing moves.
    assert_eq!(field.sample([10.0, 1.0, 0.0], start - 1).velocity, [0.0; 3]);
}

/// Spec 141 § 5.5 Rotor: the column below a hovering rotor moves down at the momentum-theory
/// induced velocity `sqrt(T / (2 ρ A))` within 2 %, and turns into an outward wall jet at the
/// ground.
#[test]
fn rotor_downwash_matches_momentum_theory() {
    let mut field = WindField {
        turbulence_override: Some(0.0),
        ..WindField::default()
    };
    let (thrust, radius) = (2_000.0 * 9.81f32, 5.0f32);
    field.set_sources(vec![instance(
        1,
        [0.0, 30.0, 0.0],
        WindSourceKind::Rotor {
            thrust_n: thrust,
            radius_m: radius,
        },
    )]);
    let area = std::f64::consts::PI * f64::from(radius) * f64::from(radius);
    let theory = (f64::from(thrust) / (2.0 * 1.225 * area)).sqrt();
    for p in [[0.0, 20.0, 0.0], [1.5, 15.0, -1.0], [0.0, 8.0, 2.0]] {
        let v = field.sample(p, 10).velocity;
        let column = -f64::from(v[1]);
        println!("rotor column at {p:?}: {column:.3} m/s, theory {theory:.3} m/s");
        assert!(
            (column / theory - 1.0).abs() < 0.02,
            "{p:?}: {column} vs {theory}"
        );
        assert!(v[0].abs() < 1.0e-6 && v[2].abs() < 1.0e-6, "{v:?}");
    }
    // Near the ground the flow turns outward and decays with radius.
    let near = field.sample([8.0, 1.0, 0.0], 10).velocity;
    let far = field.sample([20.0, 1.0, 0.0], 10).velocity;
    assert!(
        near[0] > 0.0 && far[0] > 0.0 && near[0] > far[0],
        "{near:?} {far:?}"
    );
    // Above the rotor and outside the column: no downwash.
    assert_eq!(field.sample([0.0, 40.0, 0.0], 10).velocity, [0.0; 3]);
    assert_eq!(field.sample([20.0, 20.0, 0.0], 10).velocity, [0.0; 3]);
}

/// Spec 141 § 14: the seed changes the turbulence and nothing else: with turbulence off two
/// seeds give the same bits, with it on they differ point by point but agree on the average.
#[test]
fn seed_changes_turbulence_not_mean() {
    let mut a = WindField::with_mean([9.0, -4.0]);
    let mut b = a.clone();
    a.seed = 1;
    b.seed = 2;
    a.gusts.push(gust(0, 9.0));
    b.gusts.push(gust(0, 9.0));
    let points = seeded_points();
    let (mut calm_a, mut calm_b) = (a.clone(), b.clone());
    calm_a.turbulence_override = Some(0.0);
    calm_b.turbulence_override = Some(0.0);
    for p in &points {
        assert_eq!(calm_a.sample(*p, 300), calm_b.sample(*p, 300), "{p:?}");
    }
    let mut differ = 0;
    let (mut sum_a, mut sum_b, mut sum_mean) = ([0.0f64; 3], [0.0f64; 3], [0.0f64; 3]);
    for tick in (0..600).step_by(10) {
        for p in &points {
            let sa = a.sample(*p, tick);
            let sb = b.sample(*p, tick);
            let sm = calm_a.sample(*p, tick);
            if sa.velocity != sb.velocity {
                differ += 1;
            }
            assert_eq!(sa.turbulence, sb.turbulence, "σ does not depend on the seed");
            for c in 0..3 {
                sum_a[c] += f64::from(sa.velocity[c]);
                sum_b[c] += f64::from(sb.velocity[c]);
                sum_mean[c] += f64::from(sm.velocity[c]);
            }
        }
    }
    let n = 60.0 * points.len() as f64;
    assert!(
        differ as f64 > 0.99 * n,
        "the seed changes the turbulence ({differ} of {n})"
    );
    let speed = 9.0f64.hypot(4.0);
    for c in 0..3 {
        let (ma, mb, mm) = (sum_a[c] / n, sum_b[c] / n, sum_mean[c] / n);
        println!("component {c}: seed 1 {ma:.3}, seed 2 {mb:.3}, mean layer {mm:.3}");
        assert!(
            (ma - mm).abs() < 0.05 * speed && (mb - mm).abs() < 0.05 * speed,
            "{c}"
        );
    }
}

fn plugin_app(field: WindField) -> App {
    let mut app = App::new();
    app.add_plugins(WindFieldPlugin);
    app.insert_resource(field);
    app
}

/// Spec 141 § 14: `SceneWind` `Off` gives zero everywhere, gusts and sources included; a calm
/// mean keeps the sources.
#[test]
fn calm_weather_gives_calm_field() {
    let mut app = plugin_app(busy_field(3));
    app.world_mut().spawn((
        Transform::from_translation(Vec3::new(0.0, 5.0, 0.0)),
        WindSource {
            kind: WindSourceKind::Radial {
                strength_m_per_s: 8.0,
                radius_m: 30.0,
            },
            gameplay: true,
        },
    ));
    app.insert_resource(SceneWind {
        mode: SceneWindMode::Off,
        ..SceneWind::manual([12.0, 5.0])
    });
    app.world_mut().run_schedule(FixedUpdate);
    let field = app.world().resource::<WindField>().clone();
    assert!(field.off);
    let points = seeded_points();
    for tick in [field.tick, field.tick + 100, field.tick + 500] {
        let frame = field.frame(tick);
        for p in &points {
            assert_eq!(frame.sample(*p), WindSample::ZERO, "{p:?} at {tick}");
        }
    }
    // Calm (a held zero) is not off: the radial source still pushes.
    app.insert_resource(SceneWind::manual([0.0, 0.0]));
    app.world_mut().run_schedule(FixedUpdate);
    let field = app.world().resource::<WindField>().clone();
    assert!(!field.off);
    assert_eq!(field.mean_m_per_s, [0.0, 0.0]);
    assert_eq!(
        field.sources[0].position,
        [0.0, 5.0, 0.0],
        "a root source sits at its Transform before any PostUpdate propagated it"
    );
    let v = field.sample([10.0, 5.0, 0.0], field.tick).velocity;
    assert!(v[0] > 1.0, "{v:?}");
    // Without a SceneWind the mean is calm.
    app.world_mut().remove_resource::<SceneWind>();
    app.world_mut().run_schedule(FixedUpdate);
    let field = app.world().resource::<WindField>();
    assert_eq!(field.mean_m_per_s, [0.0, 0.0]);
    assert!(!field.off);
}

/// The weather's mean reaches the field each tick and the tick advances by one.
#[test]
fn the_field_follows_the_scene_wind_mean() {
    let mut app = plugin_app(WindField::default());
    let mut wind = SceneWind::manual([5.0, 2.0]);
    wind.velocity_m_per_s = [9.0, 2.0];
    app.insert_resource(wind);
    app.world_mut().run_schedule(FixedUpdate);
    app.world_mut().run_schedule(FixedUpdate);
    let field = app.world().resource::<WindField>();
    assert_eq!(field.tick, 2);
    assert_eq!(field.mean_m_per_s, [5.0, 2.0], "the mean, not the old sine gusts");
    let s = field.sample([0.0, WIND_REFERENCE_HEIGHT_M, 0.0], 2);
    assert!((s.velocity[0] - 5.0).abs() < 4.0 && s.turbulence > 0.0, "{s:?}");
}

/// Spec 141 § 5.5: past the tier's limit, sources are dropped gameplay-first then by strength
/// over distance, and counted.
#[test]
fn sources_over_the_limit_are_dropped_by_priority_and_counted() {
    let mut field = WindField {
        max_sources: 3,
        ..WindField::default()
    };
    let radial = |s: f32| WindSourceKind::Radial {
        strength_m_per_s: s,
        radius_m: 10.0,
    };
    let mut all = vec![
        instance(10, [100.0, 0.0, 0.0], radial(1.0)),
        instance(11, [5.0, 0.0, 0.0], radial(8.0)),
        instance(12, [50.0, 0.0, 0.0], radial(8.0)),
        instance(13, [2.0, 0.0, 0.0], radial(2.0)),
        instance(14, [500.0, 0.0, 0.0], radial(0.5)),
    ];
    all[4].source.gameplay = true;
    field.set_sources(all.clone());
    let kept: Vec<u64> = field.sources.iter().map(|s| s.id).collect();
    assert_eq!(
        kept,
        vec![14, 11, 13],
        "gameplay first, then strength over distance"
    );
    assert_eq!(field.dropped_sources_last_tick, 2);
    assert_eq!(field.dropped_sources, 2);
    all.reverse();
    field.set_sources(all);
    let again: Vec<u64> = field.sources.iter().map(|s| s.id).collect();
    assert_eq!(again, kept, "the input order does not matter");
    assert_eq!(field.dropped_sources, 4, "the counter sums over ticks");
}

/// A spent blast source is despawned by the advance; a live one is kept.
#[test]
fn spent_blasts_are_despawned() {
    let mut app = plugin_app(WindField::default());
    let blast = app
        .world_mut()
        .spawn((
            Transform::default(),
            WindSource {
                kind: WindSourceKind::Blast {
                    charge_kg: 1.0,
                    front_speed_m_per_s: 60.0,
                    start_tick: 1,
                },
                gameplay: false,
            },
        ))
        .id();
    app.world_mut().run_schedule(FixedUpdate);
    assert!(app.world().get_entity(blast).is_ok());
    assert_eq!(app.world().resource::<WindField>().sources.len(), 1);
    let spent = blast_spent_tick(1.0, 60.0, 1, 60.0);
    app.world_mut().resource_mut::<WindField>().tick = spent;
    app.world_mut().run_schedule(FixedUpdate);
    assert!(app.world().get_entity(blast).is_err(), "despawned after {spent}");
}

/// The gust list holds at most eight fronts, and fronts long past the focus retire.
#[test]
fn gusts_are_capped_and_retire() {
    let mut field = WindField::with_mean([8.0, 0.0]);
    for i in 0..10 {
        field.push_gust(gust(i, 8.0));
    }
    assert_eq!(field.gusts.len(), WIND_GUSTS_MAX);
    assert_eq!(field.dropped_gusts, 2);
    field.tick = 1_000_000;
    field.retire_spent_gusts();
    assert!(field.gusts.is_empty());
}

/// The log law gives 1 at the reference height and 0 at the roughness length; the canopy
/// profile joins it continuously at the canopy top and falls off inside.
#[test]
fn the_profile_follows_the_log_law_and_the_canopy() {
    for z0 in [0.0002, 0.03, 0.1, 1.0] {
        assert!((mean_profile_factor(WIND_REFERENCE_HEIGHT_M, z0, 0.0, 2.5) - 1.0).abs() < 1.0e-6);
        assert_eq!(mean_profile_factor(z0 * 0.5, z0, 0.0, 2.5), 0.0);
        assert!(mean_profile_factor(40.0, z0, 0.0, 2.5) > 1.0);
    }
    let top = mean_profile_factor(8.0, 0.1, 8.0, 2.5);
    let just_below = mean_profile_factor(7.999, 0.1, 8.0, 2.5);
    assert!((top - just_below).abs() < 1.0e-3, "{top} {just_below}");
    let floor = mean_profile_factor(1.0, 0.1, 8.0, 2.5);
    assert!(floor < 0.2 * top, "the forest floor is calm: {floor} vs {top}");
    // Water is windier than forest at 2 m.
    let field = |z0: f32| {
        let mut f = WindField::with_mean([10.0, 0.0]);
        f.turbulence_override = Some(0.0);
        f.roughness.default_m = z0;
        f.sample([0.0, 2.0, 0.0], 0).velocity[0]
    };
    assert!(field(0.0002) > field(1.0));
}

/// The roughness map gives each cell its value and the default outside.
#[test]
fn the_roughness_map_reads_its_cells() {
    let map = RoughnessMap {
        origin_m: [-100.0, -100.0],
        cell_m: 100.0,
        width: 2,
        depth: 2,
        z0_m: vec![0.0002, 0.03, 0.1, 1.0],
        default_m: 0.05,
    };
    assert_eq!(map.z0_at(-50.0, -50.0), 0.0002);
    assert_eq!(map.z0_at(50.0, -50.0), 0.03);
    assert_eq!(map.z0_at(-50.0, 50.0), 0.1);
    assert_eq!(map.z0_at(50.0, 50.0), 1.0);
    assert_eq!(map.z0_at(150.0, 0.0), 0.05);
    assert_eq!(map.z0_at(f32::NAN, 0.0), 0.05);
}

/// Swirl is tangential (solid-body inside the core, `1/r` outside); radial pushes outward and
/// pulls inward; a directional box blows only inside; a vehicle drags air behind it.
#[test]
fn source_shapes() {
    let mut field = WindField {
        turbulence_override: Some(0.0),
        ..WindField::default()
    };
    let one = |field: &mut WindField, kind| {
        field.set_sources(vec![instance(1, [0.0, 10.0, 0.0], kind)]);
    };
    one(
        &mut field,
        WindSourceKind::Swirl {
            axis: Vec3::Y,
            core_radius_m: 2.0,
            max_speed_m_per_s: 10.0,
            radius_m: 50.0,
            half_height_m: 20.0,
        },
    );
    let inside = field.sample([1.0, 10.0, 0.0], 0).velocity;
    let core = field.sample([2.0, 10.0, 0.0], 0).velocity;
    let outside = field.sample([4.0, 10.0, 0.0], 0).velocity;
    assert!((inside[2].abs() - 5.0).abs() < 1.0e-4, "{inside:?}");
    assert!((core[2].abs() - 10.0).abs() < 1.0e-4, "{core:?}");
    assert!((outside[2].abs() - 5.0).abs() < 1.0e-4, "{outside:?}");
    assert!(inside[0].abs() < 1.0e-6 && inside[1].abs() < 1.0e-6);
    one(
        &mut field,
        WindSourceKind::Radial {
            strength_m_per_s: -4.0,
            radius_m: 10.0,
        },
    );
    assert!(field.sample([5.0, 10.0, 0.0], 0).velocity[0] < 0.0, "a pull");
    one(
        &mut field,
        WindSourceKind::Directional {
            velocity_m_per_s: Vec3::new(6.0, 0.0, 0.0),
            length_m: 20.0,
            radius_m: 3.0,
            soft_edge_m: 1.0,
        },
    );
    assert_eq!(field.sample([10.0, 10.0, 0.0], 0).velocity, [6.0, 0.0, 0.0]);
    assert_eq!(field.sample([10.0, 10.0, 5.0], 0).velocity, [0.0; 3]);
    assert_eq!(field.sample([-5.0, 10.0, 0.0], 0).velocity, [0.0; 3]);
    one(
        &mut field,
        WindSourceKind::Vehicle {
            velocity_m_per_s: Vec3::new(20.0, 0.0, 0.0),
            frontal_area_m2: 3.0,
        },
    );
    let wake = field.sample([-5.0, 10.0, 0.0], 0).velocity;
    assert!(wake[0] > 1.0, "the wake follows the body: {wake:?}");
    one(
        &mut field,
        WindSourceKind::Vehicle {
            velocity_m_per_s: Vec3::new(0.5, 0.0, 0.0),
            frontal_area_m2: 3.0,
        },
    );
    assert_eq!(
        field.sample([-1.0, 10.0, 0.0], 0).velocity,
        [0.0; 3],
        "below 1 m/s"
    );
}

/// Below the ground and for non-finite points the field is zero; non-finite inputs never
/// reach the output.
#[test]
fn bad_points_and_bad_inputs_give_zero_not_nan() {
    let mut field = busy_field(1);
    assert_eq!(field.sample([0.0, -1.0, 0.0], 10), WindSample::ZERO);
    assert_eq!(field.sample([f32::NAN, 5.0, 0.0], 10), WindSample::ZERO);
    field.mean_m_per_s = [f32::NAN, 1.0];
    field.gusts.push(GustFront {
        strength_m_per_s: f32::INFINITY,
        ..gust(0, 5.0)
    });
    field.turbulence_override = Some(f32::NAN);
    for p in seeded_points().iter().take(100) {
        let s = field.sample(*p, 200);
        assert!(s.velocity.iter().all(|v| v.is_finite()), "{p:?} {s:?}");
    }
}

/// The GPU parameter block has its documented size and carries the counts.
#[test]
fn the_pack_has_its_layout() {
    let field = busy_field(5);
    let frame = field.frame(200);
    let words = frame.pack();
    assert_eq!(words.len(), WIND_PACK_WORDS);
    assert_eq!(words[14] as usize, frame.gusts.len());
    assert_eq!(words[15] as usize, frame.sources.len());
    assert_eq!(f32::from_bits(words[0]), 8.0);
    assert_eq!(words[12], 8, "the roughness map's width");
    let off = WindField {
        off: true,
        ..busy_field(5)
    };
    let words = off.frame(200).pack();
    assert_eq!(words[3], 1);
    assert_eq!((words[14], words[15]), (0, 0));
}

/// The Kaimal weights fall with frequency and are normalized.
#[test]
fn kaimal_weights_fall_with_frequency() {
    let w = kaimal_octave_weights();
    assert!(w[0] > w[1] && w[1] > w[2] && w[2] > 0.0, "{w:?}");
    assert!((w[0] * w[0] + w[1] * w[1] + w[2] * w[2] - 1.0).abs() < 1.0e-5);
}

/// A child `WindSource` must be gathered at its current world pose on the
/// spawn frame (before `PostUpdate` propagation) and after its parent moves in `FixedUpdate`, not
/// at the origin or last frame's stale `GlobalTransform`.
#[test]
fn child_wind_source_uses_current_world_pose_before_post_update() {
    use regia_core::math::Quat;
    let mut app = plugin_app(WindField {
        turbulence_override: Some(0.0),
        ..WindField::default()
    });
    // Parent at (100, 5, 0) with unpropagated GlobalTransform::IDENTITY; child has identity local Transform.
    let parent = app
        .world_mut()
        .spawn(Transform::from_translation(Vec3::new(100.0, 5.0, 0.0)))
        .id();
    let child = app
        .world_mut()
        .spawn((
            Transform::IDENTITY,
            ChildOf(parent),
            WindSource {
                kind: WindSourceKind::Radial {
                    strength_m_per_s: 10.0,
                    radius_m: 20.0,
                },
                gameplay: true,
            },
        ))
        .id();
    // Second hierarchy: rotated & scaled parent + intermediate transform-less group + offset child.
    // Local (4, 0, 0) scaled by 2 -> (8, 0, 0), rotated +90 deg about +Y -> (0, 0, -8), translated -> (-60, 5, -8).
    let rotated_parent = app
        .world_mut()
        .spawn(Transform {
            translation: Vec3::new(-60.0, 5.0, 0.0),
            rotation: Quat::from_rotation_y(std::f32::consts::FRAC_PI_2),
            scale: Vec3::splat(2.0),
        })
        .id();
    let group = app.world_mut().spawn(ChildOf(rotated_parent)).id();
    let offset_child = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(4.0, 0.0, 0.0)),
            ChildOf(group),
            WindSource {
                kind: WindSourceKind::Radial {
                    strength_m_per_s: 6.0,
                    radius_m: 15.0,
                },
                gameplay: true,
            },
        ))
        .id();

    // Spawn frame: no PostUpdate has run, so every GlobalTransform is still IDENTITY.
    app.world_mut().run_schedule(FixedUpdate);
    let field = app.world().resource::<WindField>().clone();
    let pos_of = |e: Entity| {
        field
            .sources
            .iter()
            .find(|s| s.id == e.to_bits())
            .expect("source gathered")
            .position
    };
    assert_eq!(
        pos_of(child),
        [100.0, 5.0, 0.0],
        "spawn-frame child source must sit at its parent's world pose, not the origin"
    );
    let offset_pos = Vec3::from_array(pos_of(offset_child));
    let expected_offset = Vec3::new(-60.0, 5.0, -8.0);
    assert!(
        offset_pos.distance(expected_offset) < 1.0e-4,
        "rotated/scaled child source got {offset_pos:?}, expected {expected_offset:?}"
    );
    assert_eq!(
        field.sample([5.0, 5.0, 0.0], field.tick).velocity,
        [0.0; 3],
        "origin must not feel the source parented at (100, 5, 0)"
    );
    assert!(
        field.sample([105.0, 5.0, 0.0], field.tick).velocity[0] > 1.0,
        "points near the parent must feel the child source"
    );

    // Simulate a previous frame's propagation to (100, 5, 0), then move the parent in FixedUpdate
    // before PostUpdate runs again.
    let stale = GlobalTransform(Transform::from_translation(Vec3::new(100.0, 5.0, 0.0)).compute_affine());
    app.world_mut().entity_mut(parent).insert(stale);
    app.world_mut().entity_mut(child).insert(stale);
    app.world_mut()
        .get_mut::<Transform>(parent)
        .expect("parent transform")
        .translation = Vec3::new(200.0, 5.0, 0.0);
    app.world_mut().run_schedule(FixedUpdate);
    let moved_pos = app
        .world()
        .resource::<WindField>()
        .sources
        .iter()
        .find(|s| s.id == child.to_bits())
        .expect("moved child gathered")
        .position;
    assert_eq!(
        moved_pos,
        [200.0, 5.0, 0.0],
        "child source must track a same-frame parent move, not last frame's GlobalTransform"
    );

    // A malformed `ChildOf` cycle must not hang source gathering.
    let cyc_a = app.world_mut().spawn(Transform::from_translation(Vec3::X)).id();
    let cyc_b = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::Y),
            ChildOf(cyc_a),
            WindSource::default(),
        ))
        .id();
    app.world_mut().entity_mut(cyc_a).insert(ChildOf(cyc_b));
    app.world_mut().run_schedule(FixedUpdate);
    assert!(
        app.world()
            .resource::<WindField>()
            .sources
            .iter()
            .any(|s| s.id == cyc_b.to_bits()),
        "cyclic hierarchy still terminates cleanly"
    );
}

/// Equal-score sources past `max_sources` (and below the cap, for float-sum
/// order) must break ties on replay-stable source data rather than `Entity::to_bits()`.
#[test]
fn tied_sources_keep_same_winners_when_order_and_entity_bits_reverse() {
    let radial = WindSourceKind::Radial {
        strength_m_per_s: 8.0,
        radius_m: 20.0,
    };
    let pos_left = [-10.0, 2.0, 0.0];
    let pos_right = [10.0, 2.0, 0.0];

    // 1) Past max_sources = 1: two identical mirrored vents have equal strength / distance.
    let mut a = WindField {
        max_sources: 1,
        ..WindField::default()
    };
    a.set_sources(vec![
        instance(10, pos_left, radial),
        instance(20, pos_right, radial),
    ]);
    let mut b = WindField {
        max_sources: 1,
        ..WindField::default()
    };
    // Reverse both the input order and the entity bits (left gets 999 > right's 1).
    b.set_sources(vec![
        instance(1, pos_right, radial),
        instance(999, pos_left, radial),
    ]);
    assert_eq!(a.sources.len(), 1);
    assert_eq!(b.sources.len(), 1);
    assert_eq!(
        a.sources[0].position, b.sources[0].position,
        "tied mirrored sources must keep the same physical vent when order and entity bits reverse"
    );
    assert_eq!(
        a.sources[0].source, b.sources[0].source,
        "tied mirrored sources must keep the same source parameters"
    );

    // 2) Same position and equal score, different kind: kind breaks the tie, not entity bits.
    let directional = WindSourceKind::Directional {
        velocity_m_per_s: Vec3::new(8.0, 0.0, 0.0),
        length_m: 10.0,
        radius_m: 2.0,
        soft_edge_m: 0.5,
    };
    a.set_sources(vec![
        instance(10, pos_right, radial),
        instance(20, pos_right, directional),
    ]);
    b.set_sources(vec![
        instance(999, pos_right, directional),
        instance(1, pos_right, radial),
    ]);
    assert_eq!(
        a.sources[0].source.kind, b.sources[0].source.kind,
        "tied co-located sources must break ties by kind, not entity bits"
    );

    // 3) Below the cap: evaluation order (float sum order) is independent of entity bits too.
    let mut below_a = WindField::default();
    below_a.set_sources(vec![
        instance(10, pos_left, radial),
        instance(20, pos_right, radial),
    ]);
    let mut below_b = WindField::default();
    below_b.set_sources(vec![
        instance(1, pos_right, radial),
        instance(999, pos_left, radial),
    ]);
    let order_a: Vec<[f32; 3]> = below_a.sources.iter().map(|s| s.position).collect();
    let order_b: Vec<[f32; 3]> = below_b.sources.iter().map(|s| s.position).collect();
    assert_eq!(
        order_a, order_b,
        "below-cap evaluation order must not depend on entity bits"
    );

    // 4) End-to-end through ECS `advance_wind_field`: two clients spawning mirrored vents in
    // opposite order (producing inverted `Entity::to_bits()` order) must keep the same vent and
    // sample bit-identical wind.
    let mut app_a = plugin_app(WindField {
        max_sources: 1,
        turbulence_override: Some(0.0),
        ..WindField::default()
    });
    let a_left = app_a
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::from_array(pos_left)),
            WindSource {
                kind: radial,
                gameplay: false,
            },
        ))
        .id();
    let a_right = app_a
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::from_array(pos_right)),
            WindSource {
                kind: radial,
                gameplay: false,
            },
        ))
        .id();

    let mut app_b = plugin_app(WindField {
        max_sources: 1,
        turbulence_override: Some(0.0),
        ..WindField::default()
    });
    let b_right = app_b
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::from_array(pos_right)),
            WindSource {
                kind: radial,
                gameplay: false,
            },
        ))
        .id();
    let b_left = app_b
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::from_array(pos_left)),
            WindSource {
                kind: radial,
                gameplay: false,
            },
        ))
        .id();
    assert_ne!(
        a_left.to_bits() < a_right.to_bits(),
        b_left.to_bits() < b_right.to_bits(),
        "test setup must flip entity-bit ordering between the two worlds"
    );

    app_a.world_mut().run_schedule(FixedUpdate);
    app_b.world_mut().run_schedule(FixedUpdate);
    let fa = app_a.world().resource::<WindField>();
    let fb = app_b.world().resource::<WindField>();
    assert_eq!(fa.sources[0].position, fb.sources[0].position);
    let sa = fa.sample([0.0, 2.0, 0.0], fa.tick);
    let sb = fb.sample([0.0, 2.0, 0.0], fb.tick);
    assert_eq!(
        sa.velocity.map(f32::to_bits),
        sb.velocity.map(f32::to_bits),
        "both worlds must compute bit-identical wind at the focus"
    );
}

/// ADR-11142: the advection offset splits into whole lattice cells (exact) and a fraction in
/// `0..1`, the split noise equals the noise at the unsplit coordinate (computed in f64 and
/// rounded once), and the f32 lattice coordinate no longer carries the period-sized constant.
#[test]
fn octave_offset_splits_into_lattice_shift_and_fraction() {
    let mut field = WindField::with_mean([10.0, -3.0]);
    field.seed = 0x5be1_7e12;
    for tick in [0u64, 1, 300, 1_300, 360_000] {
        let frame = field.frame(tick);
        for (o, oct) in frame.octaves.iter().enumerate() {
            for axis in [0, 2] {
                assert!(
                    (0.0..1.0).contains(&oct.offset[axis]),
                    "tick {tick} octave {o} axis {axis}: fraction {}",
                    oct.offset[axis]
                );
                assert!((0..NOISE_PERIOD as i32).contains(&oct.lattice_shift[axis]));
            }
            assert_eq!((oct.offset[1], oct.lattice_shift[1]), (0.0, 0));
            for p in [[3.0f32, 4.0, -7.0], [60.0, 4.0, -16.0], [250.0, 12.0, 90.0]] {
                let q = [
                    p[0] * oct.inv_wavelength + oct.offset[0],
                    p[1] * oct.inv_wavelength + oct.offset[1],
                    p[2] * oct.inv_wavelength + oct.offset[2],
                ];
                let split = value_noise_gradient_shifted(q, oct.lattice_shift, oct.keys_a[0]);
                // The same point with the whole offset folded back into the coordinate, in f64
                // and rounded once: the old representation. The noise is the same up to that
                // coordinate's own f32 rounding (one ulp near 1024 is 1.2e-4 lattice units, times
                // a gradient slope of at most ~50); a wrong shift differs by O(1).
                let full = [
                    (f64::from(q[0]) + f64::from(oct.lattice_shift[0])) as f32,
                    q[1],
                    (f64::from(q[2]) + f64::from(oct.lattice_shift[2])) as f32,
                ];
                let unsplit = value_noise_gradient(full, oct.keys_a[0]);
                for k in 0..3 {
                    assert!(
                        (split[k] - unsplit[k]).abs() <= 2.0e-2,
                        "tick {tick} octave {o} at {p:?}: split {split:?} vs unsplit {unsplit:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn trade_is_a_steady_mean_with_a_slower_gust_than_the_default() {
    let bare = WindField::default();
    assert_eq!(bare.mean_m_per_s, [0.0, 0.0]);
    assert!((bare.gustiness - 0.15).abs() < 1.0e-6);
    let trade = WindField::trade();
    assert_eq!(trade.mean_m_per_s, [6.0, 0.0]);
    assert!((trade.gustiness - 0.08).abs() < 1.0e-6);
    assert!(trade.gustiness < bare.gustiness);
    assert_eq!(trade.seed, bare.seed);
}

/// Rotation and scale of the parents reach the child, before `GlobalTransform` is propagated.
#[test]
fn world_affine_composes_rotation_and_scale_up_the_parents() {
    use regia_core::math::Quat;
    use regia_ecs::ecs::system::SystemState;

    let mut world = World::new();
    let head = world
        .spawn(Transform {
            translation: Vec3::new(1.0, 2.0, 3.0),
            rotation: Quat::from_rotation_y(core::f32::consts::FRAC_PI_2),
            scale: Vec3::splat(2.0),
        })
        .id();
    let hair = world
        .spawn((
            Transform::from_translation(Vec3::new(0.5, 0.0, 0.0)),
            ChildOf(head),
        ))
        .id();
    let mut state = SystemState::<PoseNodeQuery<'_, '_>>::new(&mut world);
    let nodes = state.get(&world).expect("a query is always valid");
    let affine = world_affine(hair, &nodes);
    assert!(
        affine
            .transform_point3(Vec3::X)
            .distance(Vec3::new(1.0, 2.0, 0.0))
            < 1.0e-5
    );
    assert_eq!(world_translation(hair, &nodes), Vec3::from(affine.translation));
}

/// A tick near the end of the counter saturates: the front never arrives, instead of wrapping to a
/// tick in the past (or stopping a build with overflow checks).
#[test]
fn arrival_and_spent_ticks_saturate_at_the_end_of_the_counter() {
    let front = gust(u64::MAX - 1, 7.2);
    assert_eq!(front.peak_tick_at([500.0, 0.0], HZ), Some(u64::MAX));
    assert_eq!(front.spent_tick_at([500.0, 0.0], 60.0, HZ), u64::MAX);
    assert_eq!(blast_spent_tick(10.0, 340.0, u64::MAX - 1, HZ), u64::MAX);
}

/// A blast with [`WIND_BLAST_DECAYING_FRONT`] arrives on its charge's clock, and the pulse behind
/// it is timed on that clock to 2 % of its positive phase (the shader integrates the same
/// expression, so the bound holds there too). It lives until its far tail is spent.
#[test]
fn a_decaying_blast_runs_on_the_shared_clock() {
    let charge_kg = 450_000.0f32;
    let front = regia_core::blast_front::BlastFront::new(charge_kg);
    let cbrt = det_cbrt(charge_kg);
    for d in [40.0f32, 139.0, 500.0, 1_000.0, 3_308.9, 9_000.0] {
        let t_plus = blast_duration_ms(d / cbrt) * cbrt * 1.0e-3;
        for phases in [0.0f32, 0.25, 0.5, 1.0, 2.0, 4.0] {
            let since = f64::from(phases * t_plus);
            let radius = front.radius(front.arrival_seconds(f64::from(d)) + since) as f32;
            let got = decaying_front_seconds(d, radius, cbrt);
            let error = (f64::from(got) - since).abs() / f64::from(t_plus);
            assert!(error < 0.02, "{d} m, {phases} phases: {error}");
        }
    }
    let spent = blast_spent_tick(charge_kg, WIND_BLAST_DECAYING_FRONT, 7, HZ);
    let reach = front.arrival_seconds(f64::from(BLAST_SPENT_SCALED_DISTANCE * cbrt));
    assert!(spent > 7 + (reach * f64::from(HZ)) as u64);
    assert!(spent < blast_spent_tick(charge_kg, 343.0, 7, HZ));
}

/// The pulse of a small charge (5 kg on the ground) lasts milliseconds, less than a step. The
/// step its front arrives on blows outward at every distance and rate all the same, so a body's
/// push does not depend on where the pulse falls between two steps.
#[test]
fn a_small_decaying_blast_is_never_missed_between_steps() {
    let charge_kg = 9.0f32;
    let front = regia_core::blast_front::BlastFront::new(charge_kg);
    for hz in [30.0f32, 60.0, 120.0] {
        let mut field = WindField {
            turbulence_override: Some(0.0),
            tick_hz: hz,
            ..WindField::default()
        };
        field.set_sources(vec![instance(
            1,
            [0.0, 2.0, 0.0],
            WindSourceKind::Blast {
                charge_kg,
                front_speed_m_per_s: WIND_BLAST_DECAYING_FRONT,
                start_tick: 0,
            },
        )]);
        for i in 0..200u16 {
            let d = 3.0 + 0.2 * f32::from(i);
            let step = front.arrival_step(f64::from(d), hz);
            let wind = field.sample([d, 2.0, 0.0], step).velocity_vec3();
            assert!(wind.x > 0.0, "{d} m, {hz} Hz: {wind:?}");
        }
    }
}
