// SPDX-License-Identifier: MPL-2.0
//! Tests of the strip plan, the rotation of the sets and the blend.

use super::*;
use crate::atmosphere::{build_atmosphere_luts_from, sample_aerial, sample_sky_table};

const HZ: u32 = 8;
const PERIOD: f32 = 1.0 / HZ as f32;
/// Frames per period in the stepped tests.
const FRAMES: u32 = 15;
const DT: f32 = PERIOD / FRAMES as f32;

fn sun(elevation_deg: f32) -> [f32; 3] {
    let (y, x) = elevation_deg.to_radians().sin_cos();
    [x, y, 0.0]
}

fn request(planet: AtmosphereParameters, elevation_deg: f32, height_m: f32) -> SkyRequest {
    let sun = sun(elevation_deg);
    SkyRequest {
        planet,
        sun,
        height_m,
        key: ((sun[1] * 1000.0).round() as i32, (height_m * 0.1).round() as i32),
    }
}

/// An amortiser over whole tables, driven the way `OutdoorState` drives it.
struct Rig {
    amortiser: SkyAmortiser,
    luts: AtmosphereLuts,
    base: Arc<AtmosphereBase>,
    first: SkyRequest,
    worker: bool,
}

impl Rig {
    fn new(first: SkyRequest) -> Self {
        let base = Arc::new(AtmosphereBase::new(&first.planet));
        let mut amortiser = SkyAmortiser::default();
        amortiser.set_rate(HZ);
        Self {
            amortiser,
            luts: whole(&first),
            base,
            first,
            worker: false,
        }
    }

    fn frame(&mut self, wanted: &SkyRequest, dt: f32) -> SkyStep {
        self.amortiser.set_frame_dt(Some(dt));
        self.amortiser.step(
            &mut self.luts,
            (Some(self.first), &self.base),
            wanted,
            10.0,
            self.worker,
        )
    }
}

fn whole(request: &SkyRequest) -> AtmosphereLuts {
    build_atmosphere_luts_from(
        &AtmosphereBase::new(&request.planet),
        request.sun,
        request.height_m,
    )
}

fn assert_same_tables(got: &AtmosphereLuts, want: &AtmosphereLuts, what: &str) {
    assert_eq!(got.transmittance.texels, want.transmittance.texels, "{what}");
    assert_eq!(got.multi_scatter.texels, want.multi_scatter.texels, "{what}");
    assert_eq!(got.sky_view.texels, want.sky_view.texels, "{what}");
    assert_eq!(got.aerial.texels, want.aerial.texels, "{what}");
    assert_eq!(got.aerial_sun.texels, want.aerial_sun.texels, "{what}");
    assert_eq!(got.camera_height_m, want.camera_height_m, "{what}");
    assert_eq!(got.params, want.params, "{what}");
}

fn odd_plans() -> Vec<StripPlan> {
    let plan = |rows: [(u32, u64); 4]| StripPlan {
        tables: rows.map(|(rows, row_cost)| StripTable { rows, row_cost }),
    };
    vec![
        StripPlan::new(true),
        StripPlan::new(false),
        plan([(7, 13), (5, 101), (33, 9), (3, 257)]),
        plan([(1, 1), (0, 5), (17, 3), (1, 1000)]),
        plan([(0, 1), (0, 1), (1, 7), (0, 1)]),
    ]
}

#[test]
fn every_row_of_every_table_is_built_once_per_period() {
    for plan in odd_plans() {
        for frames in [1_u32, 2, 3, 7, 15, 16, 30, 61, 240] {
            let mut built = plan.tables.map(|table| vec![0_u32; table.rows as usize]);
            let mut done = 0;
            for frame in 1..=frames {
                let target = plan.target(frame as f32 / frames as f32);
                for index in done..target {
                    let (table, row) = plan.row(index).expect("a row for every step");
                    built[table][row as usize] += 1;
                }
                done = done.max(target);
            }
            assert_eq!(done, plan.rows());
            assert_eq!(plan.row(done), None);
            assert!(
                built.iter().flatten().all(|&n| n == 1),
                "{plan:?} over {frames} frames: {built:?}"
            );
        }
    }
}

#[test]
fn a_frame_builds_its_share_of_the_work_and_at_most_one_row_more() {
    for plan in odd_plans() {
        let total = plan.cost(plan.rows());
        let row = plan
            .tables
            .iter()
            .filter(|t| t.rows > 0)
            .map(|t| t.row_cost)
            .max()
            .unwrap_or(0);
        for frames in [2_u32, 7, 15, 30, 61] {
            let mut before = 0;
            for frame in 1..=frames {
                let after = plan.cost(plan.target(frame as f32 / frames as f32));
                let bound = total as f64 / f64::from(frames) + row as f64 + 1.0;
                assert!(
                    (after - before) as f64 <= bound,
                    "frame {frame} of {frames}: {} steps, bound {bound}",
                    after - before
                );
                before = after;
            }
            assert_eq!(before, total);
        }
    }
}

#[test]
fn strips_build_the_same_tables_as_a_whole_build() {
    let to = request(AtmosphereParameters::mars(), 21.0, 37.0);
    let plan = StripPlan::new(true);
    let mut build = SkyBuild {
        request: to,
        plan,
        base: BaseRows::Own(AtmosphereBase::unfilled(&to.planet)),
        images: SunImages::new(),
        done: 0,
    };
    for frame in 1..=11 {
        build.advance(plan.target(frame as f32 / 11.0));
    }
    let set = build.finish();
    let built = AtmosphereLuts::from_set(&set.base, &set.images, to.sun, to.height_m);
    assert_same_tables(&built, &whole(&to), "strips against whole");
}

#[test]
fn a_blend_samples_as_the_lerp_of_its_two_sets() {
    let from = request(AtmosphereParameters::earth(), 20.0, 2.0);
    let to = request(AtmosphereParameters::earth(), 22.0, 60.0);
    let (a, b) = (whole(&from), whole(&to));
    let mut rig = Rig::new(from);
    // One period builds the set, then the blend runs `part` of the next.
    let part = 4;
    for _ in 0..=FRAMES + part {
        rig.frame(&to, DT);
    }
    let t = part as f32 / FRAMES as f32;
    let state = rig.amortiser.state();
    assert_eq!(state.sets_completed, 1);
    assert!((state.blend - t).abs() < 1.0e-3, "{state:?}");
    let sun = to.sun;
    let tables = |mut luts: AtmosphereLuts| {
        luts.sun_direction = sun;
        luts
    };
    let (a, b, mix) = (tables(a), tables(b), tables(rig.luts.clone()));
    let close = |got: f32, a: f32, b: f32, what: &str| {
        let want = a + (b - a) * state.blend;
        assert!(
            (got - want).abs() <= 2.0e-5 * a.abs().max(b.abs()).max(1.0e-3),
            "{what}: {got} against {want}"
        );
    };
    let close_rgb = |got: [f32; 3], a: [f32; 3], b: [f32; 3], what: &str| {
        for ((got, a), b) in got.into_iter().zip(a).zip(b) {
            close(got, a, b, what);
        }
    };
    for dir in [
        [0.31, 0.52, 0.79],
        [-0.83, 0.08, 0.41],
        [0.05, 0.99, -0.1],
        [0.6, -0.02, -0.8],
    ] {
        let sky = [&a, &b, &mix].map(|luts| sample_sky_table(luts, dir));
        let air = [&a, &b, &mix].map(|luts| sample_aerial(luts, dir, 7_300.0));
        close_rgb(sky[2], sky[0], sky[1], "sky view");
        close_rgb(air[2].0, air[0].0, air[1].0, "aerial");
        close(air[2].1, air[0].1, air[1].1, "aerial transmittance");
    }
}

#[test]
fn a_change_is_complete_after_one_period_and_a_frame_and_exact_after_the_blend() {
    let from = request(AtmosphereParameters::earth(), 20.0, 2.0);
    let mut hazy = AtmosphereParameters::earth();
    hazy.mie_scattering = hazy.mie_scattering.map(|c| c * 1.1);
    for (to, what) in [
        (request(from.planet, 21.0, 2.0), "sun"),
        (request(from.planet, 20.0, 45.0), "height"),
        (request(hazy, 20.0, 2.0), "planet"),
    ] {
        let mut rig = Rig::new(from);
        for frame in 0..FRAMES {
            assert_eq!(rig.frame(&to, DT), SkyStep::Unchanged, "{what}, frame {frame}");
        }
        assert_eq!(rig.amortiser.state().sets_completed, 0, "{what}");
        assert_eq!(rig.frame(&to, DT), SkyStep::Changed, "{what}");
        assert_eq!(rig.amortiser.state().sets_completed, 1, "{what}");
        for _ in 0..FRAMES {
            rig.frame(&to, DT);
        }
        assert!(!rig.amortiser.is_busy(), "{what}");
        assert_same_tables(&rig.luts, &whole(&to), what);
        assert_eq!(rig.frame(&to, DT), SkyStep::Unchanged, "{what} at rest");
        assert_eq!(rig.amortiser.state().frame_steps, 0, "{what} at rest");
    }
}

#[test]
fn a_moving_sun_never_costs_a_frame_more_than_its_share() {
    let from = request(AtmosphereParameters::earth(), 20.0, 2.0);
    let mut rig = Rig::new(from);
    let row = TABLE_ROWS[2].1.max(TABLE_ROWS[3].1);
    let mut blended = 0;
    for frame in 0..6 * FRAMES {
        let to = request(from.planet, 20.0 + 0.02 * frame as f32, 2.0);
        assert_ne!(rig.frame(&to, DT), SkyStep::Rebuild);
        let state = rig.amortiser.state();
        assert!(
            state.frame_steps <= state.full_steps / u64::from(FRAMES) + row + 1,
            "frame {frame}: {state:?}"
        );
        blended += u32::from(state.blend < 1.0);
    }
    let state = rig.amortiser.state();
    assert!(state.sets_completed >= 4, "{state:?}");
    assert!(blended > 4 * FRAMES, "blended {blended} frames");
    assert_eq!(state.jumps, 0);
}

#[test]
fn a_hitch_does_not_build_a_whole_set_in_one_frame() {
    let from = request(AtmosphereParameters::earth(), 20.0, 2.0);
    let to = request(from.planet, 21.0, 2.0);
    let mut rig = Rig::new(from);
    rig.frame(&to, DT);
    rig.frame(&to, 10.0);
    let state = rig.amortiser.state();
    assert_eq!(state.sets_completed, 0);
    assert!(state.frame_steps * 2 < state.full_steps, "{state:?}");
}

#[test]
fn large_changes_are_jumps_and_small_ones_are_not() {
    let earth = AtmosphereParameters::earth();
    let from = request(earth, 20.0, 2.0);
    let mut hazy = earth;
    hazy.mie_scattering = hazy.mie_scattering.map(|c| c * 1.1);
    let mut thick = earth;
    thick.mie_scattering = thick.mie_scattering.map(|c| c * 2.0);
    for (to, jump) in [
        (request(earth, 24.0, 2.0), false),
        (request(earth, 26.0, 2.0), true),
        (request(earth, 14.0, 2.0), true),
        (request(earth, 20.0, 400.0), false),
        (request(earth, 20.0, 600.0), true),
        (request(hazy, 20.0, 2.0), false),
        (request(thick, 20.0, 2.0), true),
        (request(AtmosphereParameters::mars(), 20.0, 2.0), true),
    ] {
        let mut rig = Rig::new(from);
        assert_eq!(rig.frame(&to, DT) == SkyStep::Rebuild, jump, "{to:?}");
        assert_eq!(rig.amortiser.is_busy(), !jump, "{to:?}");
    }
}

#[test]
fn the_worker_builds_the_same_tables_as_the_frame() {
    let from = request(AtmosphereParameters::earth(), 20.0, 2.0);
    let to = request(from.planet, 21.0, 2.0);
    let mut rig = Rig::new(from);
    rig.worker = true;
    rig.frame(&to, DT);
    let state = rig.amortiser.state();
    assert!(state.strips_total > 0 && state.sets_completed == 0, "{state:?}");
    // Settling waits for the worker.
    assert!(rig.amortiser.settle(&mut rig.luts));
    assert!(!rig.amortiser.is_busy());
    assert_same_tables(&rig.luts, &whole(&to), "worker");
}

#[test]
fn turning_the_rate_off_reports_an_unfinished_blend() {
    let from = request(AtmosphereParameters::earth(), 20.0, 2.0);
    let to = request(from.planet, 21.0, 2.0);
    let mut rig = Rig::new(from);
    rig.frame(&to, DT);
    assert!(
        !rig.amortiser.set_rate(0),
        "a build alone leaves the screen as it was"
    );
    assert!(!rig.amortiser.is_busy());
    rig.amortiser.set_rate(HZ);
    for _ in 0..FRAMES + 3 {
        rig.frame(&to, DT);
    }
    assert!(rig.amortiser.is_blending());
    assert!(rig.amortiser.set_rate(0));
    assert_eq!(rig.amortiser.state().rate_hz, 0);
}

/// Prints what a frame pays on the CPU for a steadily moving sun: the step with its strips in
/// the frame, the step with a worker, and the whole rebuild both replace. Only the work is
/// asserted; the times depend on the machine.
#[test]
fn print_the_frame_cost_of_a_moving_sun() {
    let from = request(AtmosphereParameters::earth(), 20.0, 2.0);
    let base = AtmosphereBase::new(&from.planet);
    let mut rebuilds: Vec<f64> = (0..5)
        .map(|index| {
            let to = request(from.planet, 20.0 + 0.1 * index as f32, 2.0);
            let start = Instant::now();
            std::hint::black_box(build_atmosphere_luts_from(&base, to.sun, to.height_m));
            start.elapsed().as_secs_f64() * 1e3
        })
        .collect();
    rebuilds.sort_by(f64::total_cmp);
    println!("whole rebuild: median {:.3} ms", rebuilds[rebuilds.len() / 2]);
    for fps in [60_u32, 120] {
        for worker in [false, true] {
            let mut rig = Rig::new(from);
            rig.worker = worker;
            let dt = 1.0 / fps as f32;
            let mut times = Vec::new();
            for frame in 0..fps {
                let to = request(from.planet, 20.0 + 2.0 * frame as f32 / fps as f32, 2.0);
                let start = Instant::now();
                assert_ne!(rig.frame(&to, dt), SkyStep::Rebuild);
                times.push(start.elapsed().as_secs_f64() * 1e3);
                if worker {
                    // The worker gets the rest of the frame, as it does in an app.
                    std::thread::sleep(std::time::Duration::from_secs_f32(dt));
                }
            }
            let mean = times.iter().sum::<f64>() / times.len() as f64;
            times.sort_by(f64::total_cmp);
            println!(
                "{fps} fps, strips {}: mean {mean:.3} ms, median {:.3} ms, slowest {:.3} ms, {} sets",
                if worker { "on the worker" } else { "in the frame" },
                times[times.len() / 2],
                times[times.len() - 1],
                rig.amortiser.state().sets_completed
            );
        }
    }
}
