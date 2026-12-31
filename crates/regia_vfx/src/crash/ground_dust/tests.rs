// SPDX-License-Identifier: MPL-2.0
//! CPU checks of the ground dust (ADR-17543): every puff the planner bears is integrated with the
//! particle kernel's own step over test terrain, so the checks see what the GPU draws.

use super::*;

const SHOW: CrashScale = CrashScale::SHOWCASE;
const HZ: f32 = 60.0;
const WIND: Vec3 = Vec3::new(3.0, 0.0, 0.0);

/// Rolling hills, 40 m high and 420 m apart, over a 6 % slope.
fn hills(x: f32, z: f32) -> Option<f32> {
    let (s, _) = det_sin_cos(x * std::f32::consts::TAU / 420.0);
    let (_, c) = det_sin_cos(z * std::f32::consts::TAU / 420.0);
    Some(20.0 * s * c + 0.06 * x)
}

fn flat(_: f32, _: f32) -> Option<f32> {
    Some(0.0)
}

fn origin(height: &dyn Fn(f32, f32) -> Option<f32>) -> Vec3 {
    Vec3::new(0.0, height(0.0, 0.0).unwrap_or(0.0), 0.0)
}

fn medium(wind: Vec3) -> VfxMedium {
    VfxMedium {
        wind,
        ..VfxMedium::default()
    }
}

/// A live puff.
#[derive(Clone, Copy)]
struct Puff {
    stage: GroundDustStage,
    pos: Vec3,
    vel: Vec3,
    age: f32,
    life: f32,
    size: f32,
    alpha: f32,
}

/// The kernel's update on every puff of one run.
struct Play {
    def: VfxSystemDef,
    dust: GroundDust,
    puffs: Vec<Puff>,
    born: Vec<(GroundDustStage, SpawnJob)>,
    elapsed: f64,
    dt: f32,
}

impl Play {
    fn new(
        scale: CrashScale,
        tier: CrashTier,
        height: &dyn Fn(f32, f32) -> Option<f32>,
        wind: Vec3,
        hz: f32,
    ) -> Self {
        Self {
            def: crash_ground_dust(GroundClass::Mud, scale, tier, &medium(wind)),
            dust: GroundDust::new(scale, tier, 7, origin(height), height),
            puffs: Vec::new(),
            born: Vec::new(),
            elapsed: 0.0,
            dt: 1.0 / hz,
        }
    }

    fn step(&mut self, height: &dyn Fn(f32, f32) -> Option<f32>) {
        let mut jobs: [Vec<SpawnJob>; 4] = Default::default();
        self.dust
            .step(self.elapsed, origin(height), &self.def, height, &mut jobs);
        for stage in GroundDustStage::ALL {
            for &job in &jobs[stage as usize] {
                self.born.push((stage, job));
                self.puffs.push(Puff {
                    stage,
                    pos: Vec3::from_array(job.position),
                    vel: Vec3::from_array(job.velocity),
                    age: 0.0,
                    life: job.lifetime,
                    size: job.size,
                    alpha: job.color[3],
                });
            }
        }
        let dt = self.dt;
        for p in &mut self.puffs {
            let u = &self.def.emitters[p.stage as usize].update;
            p.age += dt;
            p.vel = (p.vel + tuple(u.gravity) * dt) / (1.0 + u.drag * dt);
            p.pos += p.vel * dt;
        }
        self.puffs.retain(|p| p.age < p.life);
        self.elapsed += f64::from(dt);
    }

    fn radius(&self, p: &Puff) -> f32 {
        let keys = &self.def.emitters[p.stage as usize].update.size_over_life;
        0.5 * p.size * crate::curves::sample_scalar(keys, p.age / p.life, 1.0)
    }

    fn opacity(&self, p: &Puff) -> f32 {
        let keys = &self.def.emitters[p.stage as usize].update.alpha_over_life;
        p.alpha * crate::curves::sample_scalar(keys, p.age / p.life, 1.0)
    }
}

/// The clock this change reads, against the values it was handed for 8 t.
#[test]
fn the_shared_clock_reads_as_expected() {
    let front = CrashScale::from_tonnes(8.0).front();
    // The handed values are for 4 °C; the clock runs at 20 °C, and arrival scales with the speed of
    // sound, `√T`.
    let warm = (277.15f64 / 293.15).sqrt();
    for (distance, cold) in [(500.0, 1.31), (1_000.0, 2.79), (2_000.0, 5.78), (3_000.0, 8.76)] {
        let got = front.arrival_seconds(distance);
        println!("8 t surface burst: {distance} m at {got:.3} s (4 °C: {cold})");
        assert!(
            (got - cold * warm).abs() < 0.01,
            "{distance} m: {got}, want {}",
            cold * warm
        );
    }
}

/// The dust and the front reach a place on the same step, for two charges and in the inner wall,
/// the outer wall and the skirt: the effect's front input passes the place, and the puff whose far
/// edge lies nearest it is born, on the step the clock of the crash's own charge gives.
#[test]
fn the_dust_and_the_front_arrive_on_one_step() {
    for tonnes in [8.0f32, 250.0] {
        let scale = CrashScale::from_tonnes(tonnes);
        let c = scale.cbrt_kg();
        let clock = BlastFront::surface_burst(tonnes * 1_000.0);
        let places = [2.5 * c, 5.0 * c, 9.0 * c];
        let last = clock.arrival_step(f64::from(places[2]), HZ) + 10;
        let mut play = Play::new(scale, CrashTier::Full, &flat, Vec3::ZERO, HZ);
        let mut passed = [None; 3];
        // Far edge at birth, and the step of birth.
        let mut births: Vec<(f32, u64)> = Vec::new();
        for step in 0..=last {
            let known = play.born.len();
            play.step(&flat);
            for (seen, place) in passed.iter_mut().zip(places) {
                if seen.is_none() && play.dust.inputs().front_radius_m >= place {
                    *seen = Some(step);
                }
            }
            for (stage, job) in &play.born[known..] {
                if matches!(stage, GroundDustStage::Wall | GroundDustStage::Front) {
                    let keys = &play.def.emitters[*stage as usize].update.size_over_life;
                    let radius = 0.5 * job.size * crate::curves::sample_scalar(keys, 0.0, 1.0);
                    births.push((Vec3::from_array(job.position).length() + radius, step));
                }
            }
        }
        for (place, passed) in places.into_iter().zip(passed) {
            let want = crate::crash::blast_arrival_step(scale, place, HZ);
            assert_eq!(
                want,
                clock.arrival_step(f64::from(place), HZ),
                "{tonnes} t, {place} m"
            );
            assert!(
                want < (place / SHOCK_FRONT_SPEED * HZ).ceil() as u64,
                "{tonnes} t, {place} m: a front at the speed of sound would pass this test"
            );
            assert_eq!(passed, Some(want), "front input: {tonnes} t, {place} m");
            let &(edge, born) = births
                .iter()
                .min_by(|a, b| (a.0 - place).abs().total_cmp(&(b.0 - place).abs()))
                .expect("puffs");
            assert!(
                (edge - place).abs() < 0.1 * c,
                "{tonnes} t: no puff near {place} m"
            );
            assert_eq!(
                born,
                clock.arrival_step(f64::from(edge), HZ),
                "puff: {tonnes} t, {edge} m"
            );
        }
    }
}

/// No part of any puff is ever outside the front, on level ground and over hills, at a coarse and
/// a fine step.
#[test]
fn the_dust_never_leads_the_front() {
    for (tier, height, hz) in [
        (CrashTier::Full, &hills as &dyn Fn(f32, f32) -> Option<f32>, 60.0),
        (CrashTier::Lite, &flat, 30.0),
    ] {
        let mut play = Play::new(SHOW, tier, height, WIND, hz);
        let at = origin(height);
        while play.elapsed < 8.0 {
            play.step(height);
            // The puffs have moved to the end of the step, where the front is now.
            let front = SHOW.front().radius(play.elapsed) as f32;
            for p in &play.puffs {
                let edge = p.pos.distance(at) + play.radius(p);
                assert!(edge <= front + 0.5, "{:?} at {edge} m, front {front} m", p.stage);
            }
        }
        assert!(play.born.len() > 500, "{}", play.born.len());
    }
}

/// Puff frames seen and off the hills per stage, of dust planned over `height`: off is a center
/// higher than its lift plus its own radius over the ground under it, or deeper than its radius.
fn off_the_hills(height: &dyn Fn(f32, f32) -> Option<f32>) -> [(u32, u32); 4] {
    let mut play = Play::new(SHOW, CrashTier::Full, height, WIND, 30.0);
    let mut out = [(0u32, 0u32); 4];
    while play.elapsed < 40.0 {
        play.step(height);
        for p in play.puffs.iter().filter(|p| play.opacity(p) > 0.05) {
            let over = p.pos.y - hills(p.pos.x, p.pos.z).expect("ground");
            let r = play.radius(p);
            let lift = match p.stage {
                GroundDustStage::Wall => wall_height(SHOW, p.pos.length()) * 1.3,
                GroundDustStage::Surge => 0.6 * SURGE_DEPTH * SHOW.cbrt_kg() * 1.3,
                _ => 0.1 * SHOW.cbrt_kg(),
            };
            let (seen, off) = &mut out[p.stage as usize];
            *seen += 1;
            *off += u32::from(over > lift + r || over < -r);
        }
    }
    out
}

/// Over hills every puff stays on the ground for as long as it shows. The same dust planned over a
/// level plane, as the flat layers are, fails the check.
#[test]
fn the_dust_follows_hills_and_valleys() {
    let followed = off_the_hills(&hills);
    let level = off_the_hills(&flat);
    for stage in GroundDustStage::ALL {
        let ((seen, off), (level_seen, level_off)) = (followed[stage as usize], level[stage as usize]);
        println!("{stage:?}: {off} of {seen} puff frames off the ground; level {level_off} of {level_seen}");
        assert!(seen > 1_000, "{stage:?} seen {seen}");
        assert!(
            f64::from(off) < 0.01 * f64::from(seen),
            "{stage:?}: {off} of {seen}"
        );
    }
    let sum = |rows: [(u32, u32); 4]| rows.iter().fold((0, 0), |(a, b), r| (a + r.0, b + r.1));
    let (seen, off) = sum(level);
    assert!(off * 10 > seen, "the check sees level dust: {off} of {seen}");
}

/// Low and fast near the impact, taller farther out, then thin.
#[test]
fn the_dust_is_low_near_the_impact_and_taller_farther_out() {
    let mut play = Play::new(SHOW, CrashTier::Full, &flat, Vec3::ZERO, HZ);
    let c = SHOW.cbrt_kg();
    // p90 height of a stage between two radii.
    let top = |play: &Play, stage, from: f32, to: f32| {
        let mut y: Vec<f32> = play
            .puffs
            .iter()
            .filter(|p| p.stage == stage && (from..to).contains(&(p.pos.with_y(0.0).length() / c)))
            .map(|p| p.pos.y)
            .collect();
        y.sort_by(f32::total_cmp);
        assert!(y.len() > 10, "{stage:?} {from}..{to}: {}", y.len());
        y[y.len() * 9 / 10]
    };
    while play.elapsed < 4.5 {
        play.step(&flat);
    }
    let surge = top(&play, GroundDustStage::Surge, 0.8, 3.0);
    let near = top(&play, GroundDustStage::Wall, 2.0, 3.2);
    let far = top(&play, GroundDustStage::Wall, 5.0, 7.6);
    println!("surge {surge} m, wall near {near} m, wall far {far} m");
    assert!(surge < near && near < 0.8 * far, "{surge} {near} {far}");
    while play.elapsed < 25.0 {
        play.step(&flat);
    }
    let layer = top(&play, GroundDustStage::Linger, 0.0, 9.0);
    assert!(layer < 0.25 * far, "the layer is thin: {layer}");
    // Fast: the head starts well over the wind and slows as 1/r.
    let march = march_surge(SHOW, SURGE_STEP * c, &|_| Some(0.0));
    let (first, last) = (march.steps[0], march.steps[march.steps.len() - 1]);
    println!("surge head {first:?} to {last:?}");
    assert!(first.2 > 60.0 && last.2 < 0.25 * first.2);
    assert!((last.0 - SURGE_RUN.1 * c).abs() < SURGE_STEP * c);
    // The box model's own radius: r² = r₀² + 2 K t.
    let want = (first.0 * first.0 + 2.0 * surge_run_rate(SHOW) * (last.1 - first.1)).sqrt();
    assert!(
        (last.0 / want - 1.0).abs() < 0.03,
        "{} m, box model {want} m",
        last.0
    );
}

/// A ridge stops the surge, a gentle rise slows it, and a valley leads it on.
#[test]
fn the_surge_is_stopped_by_a_ridge_and_led_by_a_valley() {
    let c = SHOW.cbrt_kg();
    let run = |height: &dyn Fn(f32) -> Option<f32>| march_surge(SHOW, SURGE_STEP * c, height);
    let level = run(&|_| Some(5.0));
    let ridge = run(&|r| {
        Some(if r > 200.0 {
            ((r - 200.0) * 0.5).min(40.0)
        } else {
            0.0
        })
    });
    let up = run(&|r| Some(0.08 * r));
    let down = run(&|r| Some(-0.15 * r));
    assert!(ridge.reach() < 260.0, "{}", ridge.reach());
    assert!(level.reach() > 380.0);
    let time = |s: &SurgeSector| s.steps.last().map_or(0.0, |s| s.1);
    assert!(time(&up) > 1.1 * time(&level), "{} {}", time(&up), time(&level));
    assert!(
        time(&down) < 0.9 * time(&level),
        "{} {}",
        time(&down),
        time(&level)
    );
}

/// The lingering layer runs downhill into a hollow and drifts with the wind.
#[test]
fn the_layer_settles_in_low_ground_and_drifts_with_the_wind() {
    // A bowl 25 m deep and about 150 m across, 200 m east of the crash.
    let bowl = |x: f32, z: f32| {
        let d2 = ((x - 200.0).powi(2) + z * z) / (90.0 * 90.0);
        Some(-25.0 * det_exp(-d2))
    };
    let share = |height: &dyn Fn(f32, f32) -> Option<f32>, wind: Vec3, at: f32| {
        let mut play = Play::new(SHOW, CrashTier::Full, height, wind, 20.0);
        while play.elapsed < f64::from(at) {
            play.step(height);
        }
        let layer: Vec<(Vec3, f32)> = play
            .puffs
            .iter()
            .filter(|p| p.stage == GroundDustStage::Linger)
            .map(|p| (p.pos, play.opacity(p)))
            .collect();
        let all: f32 = layer.iter().map(|l| l.1).sum();
        let inside: f32 = layer
            .iter()
            .filter(|l| (l.0 - Vec3::X * 200.0).with_y(0.0).length() < 90.0)
            .map(|l| l.1)
            .sum();
        let mean = layer.iter().map(|l| l.0 * l.1).sum::<Vec3>() / all;
        (inside / all, mean)
    };
    let (level, still) = share(&flat, Vec3::ZERO, 25.0);
    let (early, _) = share(&bowl, Vec3::ZERO, 8.0);
    let (late, _) = share(&bowl, Vec3::ZERO, 35.0);
    println!("in the bowl's circle: level {level:.3}, 8 s {early:.3}, 35 s {late:.3}");
    assert!(late > 1.5 * level && late > early, "{level} {early} {late}");
    let (_, blown) = share(&flat, WIND, 25.0);
    let drift = blown - still;
    println!("drift at 25 s in 3 m/s: {drift:?}");
    // About 0.72 of the wind over the 15 to 25 s since the layer formed.
    assert!(
        (15.0..60.0).contains(&drift.x) && drift.z.abs() < 5.0,
        "{drift:?}"
    );
}

/// A parcel's puffs overlap so that together they hold one opacity: nothing pops in or out.
#[test]
fn a_parcels_puffs_add_up_to_a_steady_layer() {
    let def = crash_ground_dust(GroundClass::Mud, SHOW, CrashTier::Full, &VfxMedium::default());
    let e = &def.emitters[GroundDustStage::Linger as usize];
    assert_eq!(e.spawn.lifetime.min, e.spawn.lifetime.max);
    let mut lut = crate::curves::CurveLut::default();
    lut.bake_scalar(&e.update.alpha_over_life, 1.0);
    let baked = &lut.scalars()[lut.scalars().len() - 8..];
    let at = |t: f32| {
        let x = t * 7.0;
        let i = (x as usize).min(6);
        baked[i] + (baked[i + 1] - baked[i]) * (x - i as f32)
    };
    let sums: Vec<f32> = (0..=50)
        .map(|i| at(0.01 * i as f32) + at(0.01 * i as f32 + 0.5))
        .collect();
    let (lo, hi) = sums
        .iter()
        .fold((f32::MAX, 0.0f32), |(l, h), &s| (l.min(s), h.max(s)));
    assert!(lo > 0.85 * hi, "{lo}..{hi}");
    for p in &def.emitters {
        let ends = p.update.alpha_over_life.last().expect("keys");
        assert_eq!((ends.t, ends.v), (1.0, 0.0), "{} ends clear", p.name);
    }
}

/// The same puffs are born whatever the frame rate, and a run repeats bit for bit.
#[test]
fn the_plan_is_deterministic_and_frame_rate_free() {
    let run = |hz: f32| {
        let mut play = Play::new(SHOW, CrashTier::Lite, &hills, WIND, hz);
        while !play.dust.finished() {
            play.step(&hills);
            assert!(play.elapsed < 120.0, "never finishes");
        }
        play.born
    };
    let (a, b, slow) = (run(60.0), run(60.0), run(24.0));
    assert_eq!(a, b);
    assert_eq!(a.len(), slow.len());
    let sorted = |v: &[(GroundDustStage, SpawnJob)]| {
        let mut bits: Vec<[u32; 3]> = v
            .iter()
            .filter(|(s, _)| *s != GroundDustStage::Linger)
            .map(|(_, j)| {
                [
                    j.position[0].to_bits(),
                    j.position[1].to_bits(),
                    j.position[2].to_bits(),
                ]
            })
            .collect();
        bits.sort_unstable();
        bits
    };
    assert_eq!(sorted(&a), sorted(&slow));
}

/// The live count stays inside the effect's budget (so no puff is refused) and under half the
/// profile's smoke budget on Lite, and the whole crash still fits the particle ring.
#[test]
fn the_dust_fits_each_tiers_budget() {
    let profiles = [
        crate::VfxProfile::desktop_high(),
        crate::VfxProfile::mobile_high(),
    ];
    for (tier, profile) in CrashTier::ALL.into_iter().zip(profiles) {
        for scale in [CrashScale::VEHICLE, SHOW, CrashScale::LARGEST] {
            let mut play = Play::new(scale, tier, &flat, WIND, 30.0);
            let mut most = 0;
            while !play.dust.finished() {
                play.step(&flat);
                most = most.max(play.puffs.len());
            }
            let slots = ground_dust_slots(scale, tier);
            // The ground dust takes the flat dust effect's place.
            let flat_dust: u32 =
                super::super::crash_dust(GroundClass::Snow, scale, tier, &VfxMedium::default())
                    .emitters
                    .iter()
                    .map(|e| match e.spawn.mode {
                        SpawnMode::Burst(n) => n,
                        _ => panic!("{}: a flat dust layer is a burst", e.name),
                    })
                    .sum();
            let ring = super::super::crash_ring_slots(scale, tier, &VfxMedium::default()) - flat_dust + slots;
            let before = ring + flat_dust - slots;
            println!(
                "{} {}: {most} live, {} born, {slots} slots, ring {ring} (flat {before})",
                tier.name(),
                scale.tag(),
                play.born.len()
            );
            assert!(most as u32 <= play.def.system.budget, "{most}");
            assert!(play.def.system.budget <= profile.smoke_budget);
            assert!(play.born.len() as u32 <= slots, "{} {slots}", play.born.len());
            // Where a crash with the flat dust fits the ring, it fits with this dust too. (On Lite
            // the 1 kt crash needs more than the ring with either.)
            assert!(
                ring <= profile.particle_capacity || before > profile.particle_capacity,
                "{ring}, flat {before}"
            );
        }
    }
}

/// The effect declares the two inputs, the dust writes them, and a look can bind one.
#[test]
fn the_effect_reads_the_front_radius_and_the_strength() {
    let mut play = Play::new(SHOW, CrashTier::Lite, &flat, Vec3::ZERO, HZ);
    play.def.validate().expect("valid");
    let names: Vec<&str> = play
        .def
        .system
        .parameters
        .iter()
        .map(|p| p.name.as_str())
        .collect();
    assert_eq!(names, [FRONT_RADIUS_INPUT, STRENGTH_INPUT]);
    let mut last = 1.0;
    while !play.dust.finished() {
        let elapsed = play.elapsed;
        play.step(&flat);
        let inputs = play.dust.inputs();
        assert_eq!(inputs.front_radius_m, SHOW.front().radius(elapsed) as f32);
        assert!((0.0..=1.0).contains(&inputs.strength) && inputs.strength <= last + 1e-6);
        last = inputs.strength;
    }
    assert!(last < 1e-3, "{last}");

    // A look: another picture and size bound to the strength; the launch is untouched.
    let base = crash_ground_dust(GroundClass::Mud, SHOW, CrashTier::Lite, &VfxMedium::default());
    let mut look = base.clone();
    look.name = "dust_look".into();
    look.emitters[2].render.sprite = crate::format::SpriteId::SoftDisc;
    look.emitters[2].update.drag = 99.0;
    look.system.param_bindings = vec![crate::format::VfxParamBinding {
        param: STRENGTH_INPUT.into(),
        emitter: WALL_EMITTER.into(),
        target: "init.size".into(),
    }];
    let drawn = with_ground_dust_look(base.clone(), &look);
    drawn.validate().expect("valid with the look");
    assert_eq!(drawn.emitters[2].render.sprite, crate::format::SpriteId::SoftDisc);
    assert_eq!(drawn.emitters[2].update.drag, base.emitters[2].update.drag);
    assert_eq!(drawn.system.param_bindings, look.system.param_bindings);
    assert_eq!(drawn.name, base.name);
    let sizes = |def: &VfxSystemDef| {
        let mut dust = GroundDust::new(SHOW, CrashTier::Lite, 7, Vec3::ZERO, &flat);
        let mut jobs: [Vec<SpawnJob>; 4] = Default::default();
        dust.step(1.0, Vec3::ZERO, def, &flat, &mut jobs);
        jobs[2].iter().map(|j| j.size).collect::<Vec<_>>()
    };
    let (plain, bound) = (sizes(&base), sizes(&drawn));
    assert!(!plain.is_empty() && !bound.is_empty());
    assert_ne!(plain, bound, "the bound input reaches the puffs born");
}

/// The dust look's share of the particle art array is a budget, not a claim: nothing uses it.
#[test]
fn half_the_art_array_is_left_for_the_look() {
    assert_eq!(DUST_LOOK_ART_LAYERS, 4 * 16 / 4 * 2);
    const { assert!(DUST_LOOK_ART_LAYERS * 2 <= crate::art::ART_MAX_LAYERS) };
    let def = crash_ground_dust(GroundClass::Mud, SHOW, CrashTier::Full, &VfxMedium::default());
    assert!(def.emitters.iter().all(|e| e.render.texture.is_none()));
}

/// Opt-in: a sequence without it fires exactly the layers it always did, and with it the flat
/// dust effect is replaced and stopped cleanly once the layer is over.
#[test]
fn a_sequence_draws_the_ground_dust_only_when_asked() {
    use crate::scene::VfxLibrary;
    use crate::sim::LodInput;
    let crash = CrashBurst {
        scale: CrashScale::VEHICLE,
        ..CrashBurst::default()
    };
    let run = |on: bool, seconds: f32| {
        let mut scene = VfxScene::new(VfxLibrary::new());
        let mut seq = super::super::CrashSequence::new(crash, 0.0);
        if on {
            seq.ground_dust = Some(GroundDustLook::default());
            seq.ground = Some(GroundHeight::new(hills));
        }
        let mut out = Vec::new();
        for _ in 0..(seconds * HZ) as u32 {
            super::super::advance_crash_sequence(&mut scene, &mut seq, 1.0 / HZ, CrashTier::Full, None);
            scene.update(
                1.0 / HZ,
                &LodInput {
                    camera_pos: Vec3::ZERO,
                },
                100_000,
            );
            for instance in scene.instances_mut() {
                instance.drain_jobs(&mut out);
            }
        }
        (scene, seq, out.len())
    };
    let flat_name = crash.ground.dust_effect(crash.scale);
    let ours = ground_dust_effect(crash.ground, crash.scale);
    let has = |seq: &super::super::CrashSequence, name: &str| seq.instances().iter().any(|(n, _)| n == name);
    let (_, off, _) = run(false, 0.5);
    assert!(has(&off, &flat_name) && !has(&off, &ours) && off.ground_dust_state().is_none());
    let (scene, on, _) = run(true, 24.0);
    assert!(!has(&on, &flat_name) && has(&on, &ours));
    let dust = on.ground_dust_state().expect("running");
    assert!(dust.finished() && dust.puffs() > 1_000, "{} puffs", dust.puffs());
    let id = on
        .instances()
        .iter()
        .find(|(n, _)| *n == ours)
        .expect("instance")
        .1;
    assert!(
        scene.instance(id).is_none(),
        "the effect retires with its last puff"
    );
    assert!(crash_effect_named(&ours).is_some(), "the effect is found by name");
}

fn crash_effect_named(name: &str) -> Option<VfxSystemDef> {
    super::super::crash_effect(name, CrashTier::Full, &VfxMedium::default())
}

/// A cliff, a hole in the terrain and a degenerate host function neither panic nor give a
/// non-finite puff.
#[test]
fn broken_ground_is_survived() {
    let grounds: [&dyn Fn(f32, f32) -> Option<f32>; 4] = [
        &|x, _| Some(if x > 80.0 { 600.0 } else { 0.0 }),
        &|x, z| (x * x + z * z < 100.0 * 100.0).then_some(0.0),
        &|_, _| None,
        &|x, _| GroundHeight::new(|x, _| Some(if x > 0.0 { f32::NAN } else { 1.0 })).at(x, 0.0),
    ];
    for height in grounds {
        let mut play = Play::new(SHOW, CrashTier::Lite, height, WIND, 20.0);
        while !play.dust.finished() {
            play.step(height);
            assert!(play.elapsed < 120.0);
        }
        for (_, job) in &play.born {
            assert!(
                job.position.iter().chain(&job.velocity).all(|v| v.is_finite()),
                "{job:?}"
            );
        }
    }
}
