// SPDX-License-Identifier: MPL-2.0
//! `field`: the displacement waves, the field's sum, rise rate and slope, and the gradient noise.

use regia_phys_core::field::{
    DisplacementField, DisplacementWave, FrontCut, GradientNoise1d, LatticeGradients, Noise1d, NoiseFade,
    ProfileFn, WaveProfile, gradient_noise_1d,
};
use regia_phys_core::geom::TerrainHeight;
use regia_phys_core::geom::height::{DisplacedGrid, GridFrame, HeightGrid, HeightInterp};

/// The tests' tick rate.
const TICK_HZ: u32 = 50;
/// Its tick length, seconds.
const DT: f32 = 1.0 / TICK_HZ as f32;
/// The test ring's crest band half width, metres.
const HALF_WIDTH: f32 = 7.0;

/// A ring at the origin from tick 0: radius 44 m, 6 m high, a 2.5 s rise and a 1.5 s fall, a 7 m half
/// width and a 6 m start fade (used when it is made a front).
fn ring() -> DisplacementWave {
    DisplacementWave {
        radius: 44.0,
        max_height: 6.0,
        ramp_up: 2.5,
        ramp_down: 1.5,
        half_width: HALF_WIDTH,
        start_fade: 6.0,
        profile: WaveProfile::Bell,
        ..DisplacementWave::default()
    }
}

/// The ring at (100, 200) from tick 10.
fn wave() -> DisplacementWave {
    DisplacementWave {
        centre: [100.0, 200.0],
        start_tick: 10,
        ..ring()
    }
}

/// A travelling front along unit `dir` at `speed` for `life` seconds, with `keys`' shape keys.
fn front(keys: DisplacementWave, dir: [f32; 2], speed: f32, life: f32) -> DisplacementWave {
    DisplacementWave {
        dir: Some(dir),
        speed,
        life,
        ..keys
    }
}

/// A 10 s front with a 5 s rise rises over 5 s, holds until 8.5 s and falls over the last 1.5 s, 6 m at
/// full strength.
#[test]
fn a_front_rises_holds_and_falls_over_its_ramps() {
    let keys = DisplacementWave {
        ramp_up: 5.0,
        ..ring()
    };
    let f = front(keys, [0.0, 1.0], 25.0, 10.0);
    assert_eq!(f.front_amplitude(0.0), 0.0);
    assert!((f.front_amplitude(2.5) - 3.0).abs() < 1e-5);
    assert_eq!(f.front_amplitude(5.0), 6.0);
    assert_eq!(f.front_amplitude(8.5), 6.0);
    assert!((f.front_amplitude(9.25) - 3.0).abs() < 1e-5);
    assert_eq!(f.front_amplitude(10.0), 0.0);
    // Centre 150 m out at 6 s, the start fade long behind it: the crest height at the centre.
    assert!((f.displacement_at_age(0.0, 150.0, 6.0) - 6.0).abs() < 1e-4);
}

/// With a life shorter than both ramps the strength falls from where it got to, not from 1.
#[test]
fn a_short_front_falls_from_the_strength_it_reached() {
    let keys = DisplacementWave {
        ramp_up: 4.0,
        ramp_down: 2.0,
        ..ring()
    };
    let f = front(keys, [1.0, 0.0], 25.0, 4.0);
    // Turns at 2 s, strength 0.5, then falls at 0.5 a second: 0.25 at 2.5 s, 0 at 3 s.
    assert!((f.front_amplitude(2.0) - 3.0).abs() < 1e-5);
    assert!((f.front_amplitude(2.5) - 1.5).abs() < 1e-5);
    assert_eq!(f.front_amplitude(3.0), 0.0);
    assert_eq!(f.front_amplitude(3.5), 0.0);
}

#[test]
fn the_crest_runs_out_rises_and_dies() {
    let d = ring();
    assert_eq!(d.duration(), 4.0);
    assert_eq!(d.duration_ticks(TICK_HZ), 200);
    assert_eq!(d.ring_front(0.0), 0.0);
    assert_eq!(d.ring_front(4.0), 44.0);
    assert!((d.ring_speed() - 11.0).abs() < 1e-6);
    assert_eq!(d.ring_amplitude(0.0), 0.0);
    assert!((d.ring_amplitude(1.25) - 3.0).abs() < 1e-5);
    assert_eq!(d.ring_amplitude(2.5), 6.0);
    assert!((d.ring_amplitude(3.25) - 3.0).abs() < 1e-5);
    assert_eq!(d.ring_amplitude(4.0), 0.0);
    // On the crest line the rise is the crest height; a half width off it, nothing.
    assert_eq!(d.ring_displacement(d.ring_front(2.5), 2.5), 6.0);
    assert_eq!(d.ring_displacement(d.ring_front(2.5) + HALF_WIDTH, 2.5), 0.0);
    assert_eq!(d.ring_displacement(d.ring_front(2.5) - HALF_WIDTH, 2.5), 0.0);
    assert_eq!(d.reach(), 51.0);
}

#[test]
fn the_field_sums_the_waves_and_ends() {
    let w = wave();
    let field = DisplacementField::new(10 + 125, TICK_HZ, vec![w, w]);
    let at = (w.centre[0] + w.ring_front(2.5), w.centre[1]);
    assert!(
        (field.displacement(at.0, at.1) - 12.0).abs() < 1e-3,
        "{}",
        field.displacement(at.0, at.1)
    );
    assert_eq!(field.displacement(w.centre[0] + 200.0, w.centre[1]), 0.0);
    assert!(w.alive(211, TICK_HZ) && !w.alive(212, TICK_HZ));
    // Before the wave starts, nothing.
    assert_eq!(w.displacement(at.0, at.1, 5, DT), 0.0);
    // Ahead of the crest the ground rises as it comes.
    let ahead = DisplacementField::new(10 + 110, TICK_HZ, vec![w]);
    assert!(
        ahead.rise_rate(w.centre[0] + 27.0, w.centre[1]) > 1.0,
        "{}",
        ahead.rise_rate(w.centre[0] + 27.0, w.centre[1])
    );
}

/// Between two ticks a client draws the ground at a fractional time: on a whole tick that is the sim's
/// own number to the bit, and between ticks it lies between the two ticks' heights.
#[test]
fn the_ground_between_ticks_is_the_ticks_own_on_a_tick_and_between_them_otherwise() {
    for w in [wave(), front(wave(), [0.0, 1.0], 25.0, 12.0)] {
        for tick in [0u64, 9, 10, 11, 60, 190, 311, 400, 731, 800] {
            assert_eq!(
                w.age_at(tick as f64, DT).to_bits(),
                w.age(tick, DT).to_bits(),
                "tick {tick}"
            );
            let [cx, cz] = w.centre;
            for (x, z) in [(cx + 30.0, cz), (cx, cz + 60.0), (cx + 3.0, cz + 100.0)] {
                let on = w.displacement(x, z, tick, DT);
                let at = w.displacement_at_age(x, z, w.age_at(tick as f64, DT));
                assert_eq!(on.to_bits(), at.to_bits(), "tick {tick} at ({x}, {z})");
                let next = w.displacement(x, z, tick + 1, DT);
                let mid = w.displacement_at_age(x, z, w.age_at(tick as f64 + 0.5, DT));
                let (lo, hi) = if on <= next { (on, next) } else { (next, on) };
                // The bell is curved: allow its bend over half a tick.
                assert!(mid >= lo - 0.05 && mid <= hi + 0.05, "{lo} <= {mid} <= {hi}");
            }
        }
    }
}

/// A mound standing still for 100 s, pointing along +z: 6 m, a 1 s rise and a 2 s fall over `radius`.
fn mound(radius: f32, profile: WaveProfile) -> DisplacementWave {
    let keys = DisplacementWave {
        radius,
        ramp_up: 1.0,
        ramp_down: 2.0,
        profile,
        ..ring()
    };
    front(keys, [0.0, 1.0], 0.0, 100.0)
}

#[test]
fn the_raised_cosine_mound_is_a_hann_window_round_its_centre() {
    let d = mound(40.0, WaveProfile::RaisedCosine);
    let at = |x: f32, z: f32| d.displacement_at_age(x, z, 5.0);
    assert!((at(0.0, 0.0) - 6.0).abs() < 1e-4, "centre {}", at(0.0, 0.0));
    assert!(
        (at(0.0, 20.0) - 3.0).abs() < 1e-3,
        "half radius {}",
        at(0.0, 20.0)
    );
    assert!(
        (at(20.0, 0.0) - 3.0).abs() < 1e-3,
        "half radius across {}",
        at(20.0, 0.0)
    );
    assert!((at(0.0, -20.0) - 3.0).abs() < 1e-3, "behind the start point too");
    assert_eq!(at(0.0, 40.0), 0.0, "0 at the radius");
    assert_eq!(at(0.0, 41.0), 0.0);
    assert!(
        (at(0.0, 10.0) - 6.0 * 0.853_553).abs() < 1e-3,
        "(1 + cos(pi/4)) / 2 at a quarter"
    );
    let bell = mound(40.0, WaveProfile::Bell);
    assert_eq!(
        bell.displacement_at_age(0.0, -20.0, 5.0),
        0.0,
        "the bell cuts behind"
    );
    // Half way up the 1 s rise, half the height.
    let half = d.displacement_at_age(0.0, 0.0, 0.5);
    assert!((half - 3.0).abs() < 1e-3, "{half}");
}

/// A permutation of 0..=255 shuffled by a small LCG (Fisher-Yates).
fn shuffled() -> [u8; 256] {
    let mut perm: [u8; 256] = core::array::from_fn(|i| i as u8);
    let mut s = 0x1234_5678u32;
    for i in (1..256).rev() {
        s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        perm.swap(i, (s >> 8) as usize % (i + 1));
    }
    perm
}

#[test]
fn the_noise_is_zero_on_integers_bounded_and_varied() {
    let perm = shuffled();
    for i in -50..50 {
        assert_eq!(gradient_noise_1d(i as f64, &perm), 0.0, "at {i}");
    }
    let mut peak = 0.0f32;
    for k in 0..20_000 {
        let v = gradient_noise_1d(k as f64 * 0.013_7 - 100.0, &perm);
        assert!((-1.0..=1.0).contains(&v), "{v}");
        if v.abs() > peak {
            peak = v.abs();
        }
    }
    assert!(peak > 0.5, "peak {peak}");
    // It repeats every 256 units.
    for k in 0..500 {
        let x = k as f64 * 0.731 - 180.0;
        assert_eq!(
            gradient_noise_1d(x, &perm).to_bits(),
            gradient_noise_1d(x + 256.0, &perm).to_bits(),
            "{x}"
        );
    }
}

/// Forty rings started together on one point all move the ground: no cap on the waves a field sums.
#[test]
fn forty_rings_are_not_silently_dropped() {
    let w = DisplacementWave {
        centre: [640.0, 640.0],
        ..ring()
    };
    let field = DisplacementField::new(125, TICK_HZ, vec![w; 40]);
    assert_eq!(field.waves().len(), 40);
    assert!(field.waves().iter().all(|w| w.alive(125, TICK_HZ)));
    let h = field.displacement(670.0, 640.0);
    assert!(h > 150.0, "{h}");
    assert_eq!(
        h.to_bits(),
        field.displacement_unindexed(670.0, 640.0, 125).to_bits()
    );
    assert!(field.index().is_some());
}

#[test]
fn the_tick_rate_sets_the_age() {
    let w = DisplacementWave {
        start_tick: 100,
        ..ring()
    };
    // 100 ticks at 50 Hz and 200 at 100 Hz are both 2 s.
    let at50 = DisplacementField::new(200, 50, vec![w]);
    let at100 = DisplacementField::new(300, 100, vec![w]);
    assert_eq!(at50.dt(), 1.0 / 50.0);
    assert_eq!(at100.tick_hz(), 100);
    let x = w.ring_front(2.0);
    assert!((at50.displacement(x, 0.0) - at100.displacement(x, 0.0)).abs() < 1e-4);
    assert_eq!(w.duration_ticks(100), 400);
    // A rate of 0 is taken as 1.
    assert_eq!(
        DisplacementField::new(0, 0, Vec::<DisplacementWave>::new()).tick_hz(),
        1
    );
}

#[test]
fn the_neutral_default_moves_nothing() {
    let w = DisplacementWave::default();
    assert_eq!(w.dir, None);
    assert_eq!(w.profile, WaveProfile::Bell);
    let field = DisplacementField::new(30, TICK_HZ, vec![w; 3]);
    for (x, z) in [(0.0, 0.0), (1.0, -1.0), (-30.0, 12.0)] {
        assert_eq!(field.displacement(x, z).to_bits(), 0.0f32.to_bits());
        assert_eq!(field.rise_rate(x, z).to_bits(), 0.0f32.to_bits());
    }
}

#[test]
fn a_ring_can_take_the_raised_cosine_profile() {
    let w = DisplacementWave {
        profile: WaveProfile::RaisedCosine,
        ..ring()
    };
    let crest = w.ring_front(2.5);
    assert_eq!(w.ring_displacement(crest, 2.5), 6.0);
    assert!((w.ring_displacement(crest + HALF_WIDTH * 0.5, 2.5) - 3.0).abs() < 1e-3);
    assert_eq!(w.ring_displacement(crest + HALF_WIDTH, 2.5), 0.0);
}

#[test]
fn a_front_without_a_start_fade_is_full_height_at_once() {
    let faded = front(ring(), [1.0, 0.0], 0.0, 10.0);
    let sharp = DisplacementWave {
        start_fade: 0.0,
        ..faded
    };
    // 2 m ahead of the start: 3t² - 2t³ of a third under a 6 m fade, nothing under none.
    let full = sharp.displacement_at_age(2.0, 0.0, 4.0);
    let fade = faded.displacement_at_age(2.0, 0.0, 4.0);
    let t = 1.0f32 / 3.0;
    assert!(
        (fade - full * (3.0 * t * t - 2.0 * t * t * t)).abs() < 1e-4,
        "{fade} {full}"
    );
    assert_eq!(sharp.displacement_at_age(-2.0, 0.0, 4.0), 0.0, "still cut behind");
}

#[test]
fn the_displaced_grid_adds_the_field_and_answers_the_trait() {
    let samples: Vec<f32> = (0..33 * 33).map(|i| (i % 33) as f32 * 0.25).collect();
    let frame = GridFrame {
        spacing: 4.0,
        ..GridFrame::default()
    };
    let grid = HeightGrid::new(frame, HeightInterp::Bilinear, 33, 33, samples).expect("grid");
    let w = DisplacementWave {
        centre: [64.0, 64.0],
        ..ring()
    };
    let field = DisplacementField::new(125, TICK_HZ, vec![w]);
    let ground = DisplacedGrid {
        grid: &grid,
        field: &field,
    };
    assert!(ground.displaced());
    let (x, z) = (64.0 + w.ring_front(2.5), 64.0);
    let base = grid.base_height(x, z);
    assert_eq!(ground.base_height(x, z), Some(base));
    assert_eq!(ground.height(x, z), Some(base + field.displacement(x, z)));
    assert!(ground.height(x, z).expect("ground") > base + 5.0);
    assert_eq!(
        ground.gradient(x, z),
        Some(grid.gradient_with(x, z, Some(&field)))
    );
    let [fx, fz] = grid.footprint_gradient(x, z);
    let [wx, wz] = field.gradient(x, z, 4.0);
    assert_eq!(ground.footprint_gradient(x, z), [fx + wx, fz + wz]);
    assert_eq!(ground.rise_rate(x, z), field.rise_rate(x, z));
    // The peak tiles do not bound a displaced surface, so no run is skipped while a wave is in.
    assert!(grid.above_run([10.0, 500.0, 10.0], [10.0, 0.0, 10.0], 0, 16, 16));
    assert!(!ground.above_run([10.0, 500.0, 10.0], [10.0, 0.0, 10.0], 0, 16, 16));
    // The field on its own is the displacement over flat ground.
    assert_eq!(
        TerrainHeight::height(&field, x, z),
        Some(field.displacement(x, z))
    );
    assert_eq!(TerrainHeight::base_height(&field, x, z), Some(0.0));
    assert_eq!(
        TerrainHeight::gradient(&field, x, z),
        Some(field.gradient(x, z, 1.0))
    );
    assert!(TerrainHeight::displaced(&field));
    assert!(!TerrainHeight::displaced(&DisplacementField::new(
        0,
        TICK_HZ,
        Vec::<DisplacementWave>::new()
    )));
}

#[test]
fn the_profile_family_meets_at_the_ends_and_the_two_hann_forms_agree() {
    for u in [-1.5, -1.0, 1.0, 2.0, f32::NAN] {
        for p in [
            WaveProfile::Bell,
            WaveProfile::RaisedCosine,
            WaveProfile::CosineSquared,
        ] {
            assert_eq!(p.shape(u), 0.0, "{p:?} at {u}");
        }
    }
    for p in [
        WaveProfile::Bell,
        WaveProfile::RaisedCosine,
        WaveProfile::CosineSquared,
    ] {
        assert!((p.shape(0.0) - 1.0).abs() < 1e-6, "{p:?} centre");
    }
    for k in -99..=99 {
        let u = k as f32 / 100.0;
        let (a, b) = (
            WaveProfile::RaisedCosine.shape(u),
            WaveProfile::CosineSquared.shape(u),
        );
        assert!((a - b).abs() < 1e-5, "{u}: {a} vs {b}");
        assert_eq!(a, WaveProfile::RaisedCosine.shape(-u), "symmetric at {u}");
    }
}

fn tent(u: f32) -> f32 {
    1.0 - u.abs()
}

fn below_zero(_: f32) -> f32 {
    -3.0
}

#[test]
fn a_custom_profile_is_called_inside_the_radius_and_kept_non_negative() {
    let p = WaveProfile::Custom(ProfileFn(tent));
    assert_eq!(p.shape(0.25), 0.75);
    assert_eq!(p.shape(-0.5), 0.5);
    assert_eq!(p.shape(1.0), 0.0);
    assert_eq!(WaveProfile::Custom(ProfileFn(below_zero)).shape(0.5), 0.0);
    assert_eq!(p, WaveProfile::Custom(ProfileFn(tent)));
    // A mound under it peaks at its centre with the profile's value times the height.
    let d = mound(40.0, p);
    assert!((d.displacement_at_age(0.0, 0.0, 5.0) - 6.0).abs() < 1e-4);
    assert!((d.displacement_at_age(0.0, 10.0, 5.0) - 4.5).abs() < 1e-3);
}

#[test]
fn the_front_cut_rule_decides_what_happens_behind_the_start() {
    let with = |profile, front_cut| {
        let mut d = mound(40.0, profile);
        d.front_cut = front_cut;
        d
    };
    // Behind the start (negative z along the +z heading) a round mound still stands; a cut one does not.
    for profile in [
        WaveProfile::Bell,
        WaveProfile::RaisedCosine,
        WaveProfile::CosineSquared,
    ] {
        let cut = with(profile, FrontCut::Cut);
        let round = with(profile, FrontCut::Round);
        assert_eq!(cut.displacement_at_age(0.0, -5.0, 5.0), 0.0, "{profile:?} cut");
        assert!(
            round.displacement_at_age(0.0, -5.0, 5.0) > 0.1,
            "{profile:?} round"
        );
        let by = with(profile, FrontCut::ByProfile).displacement_at_age(0.0, -5.0, 5.0);
        let want = if profile == WaveProfile::Bell {
            0.0
        } else {
            round.displacement_at_age(0.0, -5.0, 5.0)
        };
        assert_eq!(by, want, "{profile:?} by profile");
        // A cut front also fades in over its start fade, so it is lower just ahead of the start.
        assert!(cut.displacement_at_age(0.0, 2.0, 5.0) < round.displacement_at_age(0.0, 2.0, 5.0));
    }
    assert_eq!(FrontCut::default(), FrontCut::ByProfile);
}

#[test]
fn the_noise_family_takes_its_table_fade_period_and_amplitude() {
    let perm = shuffled();
    let regia = GradientNoise1d::regia(&perm);
    for k in 0..4000 {
        let x = -900.0 + f64::from(k) * 0.4517;
        assert_eq!(regia.sample(x).to_bits(), gradient_noise_1d(x, &perm).to_bits());
    }
    // A 97-entry table repeats every 97 units.
    let short: [u8; 97] = core::array::from_fn(|i| ((i * 31 + 5) % 97) as u8);
    let n = GradientNoise1d::regia(&short);
    for k in 0..500 {
        let x = f64::from(k) * 0.193;
        assert_eq!(n.sample(x), n.sample(x + 97.0), "period at {x}");
        assert_eq!(n.sample(f64::from(k)), 0.0);
    }
    // Twice the amplitude doubles every value.
    let loud = GradientNoise1d {
        amplitude: 4.0,
        ..regia
    };
    for k in 0..500 {
        let x = f64::from(k) * 0.377;
        assert_eq!(loud.sample(x), 2.0 * regia.sample(x));
    }
    // A table of gradients: one constant slope g makes the linear fade `g * t + (g * (t - 1) - g * t) * t`.
    let table = [0.5f64; 256];
    let flat = GradientNoise1d {
        gradients: LatticeGradients::Table(&table),
        fade: NoiseFade::Linear,
        amplitude: 1.0,
        ..regia
    };
    for k in 0..400 {
        let x = f64::from(k) * 0.113;
        let t = x - x.floor();
        let want = 0.5 * t + t * (0.5 * (t - 1.0) - 0.5 * t);
        assert_eq!(flat.sample(x), want as f32, "{x}");
    }
    // Fades differ inside a cell and agree on the lattice.
    let cubic = GradientNoise1d {
        fade: NoiseFade::Cubic,
        ..regia
    };
    assert_ne!(cubic.sample(10.3), regia.sample(10.3));
    assert_eq!(cubic.sample(10.0), 0.0);
    // Entries past a short gradient table read 0; an empty permutation and a non-finite x give 0.
    let short_table = [1.0f64; 4];
    let sparse = GradientNoise1d {
        gradients: LatticeGradients::Table(&short_table),
        ..regia
    };
    assert!(sparse.sample(3.5).is_finite());
    assert_eq!(GradientNoise1d::regia(&[]).sample(3.5), 0.0);
    assert_eq!(regia.sample(f64::NAN), 0.0);
    assert_eq!(regia.sample(f64::INFINITY), 0.0);
    // Any noise plugs in behind the trait.
    let dynamic: [&dyn Noise1d; 2] = [&regia, &cubic];
    assert_eq!(dynamic[0].sample(7.25), regia.sample(7.25));
}
