// SPDX-License-Identifier: MPL-2.0
//! The disc push response (`collide::response::disc`): its behaviors on synthetic bodies, its
//! records and event stream, the pair filter's spawn grace, and the energy guard.
//!
//! The behavior tests run the compat preset (`DiscPushParams::compat_fixture()`, fixture values),
//! whose numbers they check; the energy tests compare the two response rules.

use regia_phys_core::arena::EntityId;
use regia_phys_core::collide::response::{
    ContactRecord, ContactSolver, DISC_FEATURE_CRUSH, DISC_FEATURE_PUSH, DiscBody, DiscFloorRule,
    DiscPushParams, DiscPushSolver, DiscRole, DiscWorld, PairFilter, ResponseRule, push_disc_events,
};
use regia_phys_core::event::{EventKind, EventSource, TickEvents};
use regia_phys_core::float::det_max_f64;
use regia_phys_core::{DetMath, LibmBare, PinnedLibm, StateHash};

/// Hull disc radius of the fixture (m).
const HULL_R: f32 = 2.5;
/// Building disc radius of the fixture (m).
const BUILDING_R: f32 = 9.0;

fn id(index: u32) -> EntityId {
    EntityId { index, generation: 0 }
}

fn hull(index: u32, x: f32, vx: f32) -> DiscBody {
    DiscBody::new(id(index), [x, 0.0, 0.0], [vx, 0.0, 0.0], HULL_R)
}

fn solver() -> DiscPushSolver<LibmBare> {
    DiscPushSolver::new(LibmBare)
}

fn step(params: &DiscPushParams, bodies: &mut [DiscBody]) -> Vec<ContactRecord> {
    let mut records = Vec::new();
    solver().step(params, bodies, &mut |_, _| true, &mut records);
    records
}

/// Kinetic energy per unit mass on the ground plane, summed in f64.
fn kinetic(bodies: &[DiscBody]) -> f64 {
    bodies
        .iter()
        .map(|b| {
            let (x, z) = (f64::from(b.vel[0]), f64::from(b.vel[2]));
            0.5 * (x * x + z * z)
        })
        .sum()
}

fn integrate(bodies: &mut [DiscBody], dt: f32) {
    for b in bodies {
        b.pos[0] += b.vel[0] * dt;
        b.pos[2] += b.vel[2] * dt;
    }
}

/// A hull ramming a hull at rest keeps a quarter of its speed along the normal and hands three
/// quarters to the other: equal masses, restitution 0.5. A slow graze writes a record with its
/// small closing speed.
#[test]
fn hull_collisions_exchange_speed_as_equal_masses() {
    let params = DiscPushParams::compat_fixture();
    let mut bodies = [hull(10, 0.0, 20.0), hull(11, HULL_R * 2.0 - 0.2, 0.0)];
    let records = step(&params, &mut bodies);
    let (rammer, rammed) = (bodies[0].vel[0], bodies[1].vel[0]);
    assert!((rammer - 0.25 * 20.0).abs() < 0.6, "rammer keeps 0.25: {rammer}");
    assert!((rammed - 0.75 * 20.0).abs() < 0.6, "rammed takes 0.75: {rammed}");
    assert!((rammed - rammer - 0.5 * 20.0).abs() < 1.0, "they part at e * v0");
    // The rammer's blocked speed turns into a slide along the contact, never past its old speed.
    let [sx, _, sz] = bodies[0].vel;
    let speed = PinnedLibm.sqrt(sx * sx + sz * sz);
    assert!(
        bodies[0].vel[2].abs() > 1.0 && speed < 20.0,
        "slide {:?}",
        bodies[0].vel
    );
    assert_eq!(records.len(), 1);
    assert_eq!((records[0].a, records[0].b), (id(10), id(11)));
    assert_eq!(records[0].closing_speed, 20.0);

    let mut graze = [hull(4, 200.0, 1.0), hull(5, 203.0, 0.0)];
    let records = step(&params, &mut graze);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].closing_speed, 1.0);
    assert!(
        graze[1].pos[0] - graze[0].pos[0] >= 2.0 * HULL_R - 1e-3,
        "graze separates"
    );
}

/// A hull slamming a building is pushed fully out, loses its closing speed and gets a quarter of it
/// back; the building never moves. Two hulls head-on split the separation and part at half their
/// closing speed. The records carry the pair, the normal, the overlap and the closing speed.
#[test]
fn collisions_block_and_separate_with_records() {
    let params = DiscPushParams::compat_fixture();
    let building = DiscBody {
        tall: true,
        ..DiscBody::new(id(901), [12.0, 0.0, 0.0], [0.0; 3], BUILDING_R).with_role(DiscRole::Building)
    };
    let mut bodies = [hull(900, 8.0, 20.0), building];
    let records = step(&params, &mut bodies);
    let gap = (bodies[1].pos[0] - bodies[0].pos[0]).abs();
    assert!(gap >= HULL_R + BUILDING_R - 1e-3, "hull pushed clear (gap {gap})");
    assert!(
        (bodies[0].vel[0] + 20.0 * 0.25).abs() < 1e-3,
        "rebound {}",
        bodies[0].vel[0]
    );
    assert_eq!(bodies[0].vel[2], 0.0, "no slide off a fixed side");
    assert_eq!(bodies[1].pos[0], 12.0, "building never moves");
    assert_eq!(bodies[1].vel, [0.0; 3]);
    assert_eq!(records.len(), 1);
    let r = records[0];
    assert_eq!((r.a, r.b), (id(900), id(901)));
    assert_eq!((r.normal.x, r.normal.y, r.normal.z), (1.0, 0.0, 0.0));
    assert_eq!((r.point.x, r.point.y, r.point.z), (10.0, 0.0, 0.0));
    assert_eq!(r.penetration, HULL_R + BUILDING_R - 4.0);
    assert_eq!(r.closing_speed, 20.0);
    assert_eq!(r.normal_impulse, 0.0);

    let mut head_on = [hull(902, 100.0, 10.0), hull(903, 103.0, -10.0)];
    let records = step(&params, &mut head_on);
    let gap = head_on[1].pos[0] - head_on[0].pos[0];
    assert!(gap >= 2.0 * HULL_R - 1e-3, "hulls separated (gap {gap})");
    assert!(
        (head_on[0].pos[0] - 99.0).abs() < 1e-4,
        "split separation {}",
        head_on[0].pos[0]
    );
    assert!(
        (head_on[0].vel[0] + 10.0 * 0.5).abs() < 1e-3,
        "{}",
        head_on[0].vel[0]
    );
    assert!(
        (head_on[1].vel[0] - 10.0 * 0.5).abs() < 1e-3,
        "{}",
        head_on[1].vel[0]
    );
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].closing_speed, 20.0);
    assert_eq!(records[0].penetration, 2.0);

    // Separating bodies still separate and still write a record, with closing speed 0.
    let mut parting = [hull(1, 0.0, -3.0), hull(2, 4.0, 3.0)];
    let records = step(&params, &mut parting);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].closing_speed, 0.0);
    assert_eq!(parting[0].vel[0], -3.0);
}

/// A hull over a covered passage does not run over a foot character in the passage under it; on
/// the same level it does, and the record carries the hull's speed.
#[test]
fn hull_above_a_passage_does_not_crush_a_foot_character() {
    let params = DiscPushParams::compat_fixture();
    let solver = solver();
    let moving = DiscBody::new(id(7), [0.0, 0.0, 0.0], [8.0, 0.0, 0.0], HULL_R);
    let below = DiscBody::new(id(1004), [0.2, -30.0, 0.0], [0.0; 3], 0.35).with_role(DiscRole::Foot);
    let mut crushed = Vec::new();
    solver.crush(&params, &[moving, below], &mut |_, _| true, &mut crushed);
    assert!(
        crushed.is_empty(),
        "a foot character on another layer is not crushed"
    );

    let level = DiscBody {
        pos: [0.2, 0.0, 0.0],
        ..below
    };
    solver.crush(&params, &[moving, level], &mut |_, _| true, &mut crushed);
    assert_eq!(crushed.len(), 1);
    let r = crushed[0];
    assert_eq!((r.a, r.b), (id(7), id(1004)));
    assert_eq!(r.closing_speed, 8.0);
    assert_eq!((r.point.x, r.point.y, r.point.z), (0.2, 0.0, 0.0));

    // A stopped hull does not crush; the game's side rule can spare.
    let stopped = DiscBody {
        vel: [0.0; 3],
        ..moving
    };
    let mut none = Vec::new();
    solver.crush(&params, &[stopped, level], &mut |_, _| true, &mut none);
    solver.crush(&params, &[moving, level], &mut |_, _| false, &mut none);
    assert!(none.is_empty());
}

/// The floor rule: under the band rule two bodies on open ground always meet whatever their
/// heights, and a body in a covered passage meets only bodies whose band overlaps its own.
#[test]
fn bodies_on_different_floors_never_meet() {
    let params = DiscPushParams::compat_fixture();
    let deep = DiscBody {
        layer: 1,
        pos: [0.0, -30.0, 0.0],
        ..hull(1, 0.0, 5.0)
    };
    let mut bodies = [deep, hull(2, 1.0, 0.0)];
    assert!(step(&params, &mut bodies).is_empty());
    let mut open = [
        DiscBody {
            pos: [0.0, -30.0, 0.0],
            ..hull(1, 0.0, 5.0)
        },
        hull(2, 1.0, 0.0),
    ];
    assert_eq!(step(&params, &mut open).len(), 1);
    let mut close = [
        DiscBody {
            pos: [0.0, -8.0, 0.0],
            ..deep
        },
        hull(2, 1.0, 0.0),
    ];
    assert_eq!(step(&params, &mut close).len(), 1, "bands overlap");

    let regia = DiscPushParams::default();
    let mut layered = [
        DiscBody {
            pos: [0.0, 0.0, 0.0],
            ..deep
        },
        hull(2, 1.0, 0.0),
    ];
    assert!(
        step(&regia, &mut layered).is_empty(),
        "the default rule compares layers"
    );
}

/// The pair filter's spawn grace: a body younger than `min_age_ticks` takes no push and writes no
/// record; at that age it does. `min_age_ticks = 0` (the compat preset) passes every pair.
#[test]
fn pair_filter_age_grace() {
    let mut params = DiscPushParams::compat_fixture();
    assert_eq!(params.filter.min_age_ticks, 0);
    params.filter = PairFilter {
        min_age_ticks: 5,
        ..PairFilter::default()
    };
    let fresh = DiscBody {
        age_ticks: 4,
        ..hull(1, 0.0, 6.0)
    };
    let old = DiscBody {
        age_ticks: 1000,
        ..hull(2, 3.0, 0.0)
    };
    let mut bodies = [fresh, old];
    assert!(step(&params, &mut bodies).is_empty(), "inside the grace");
    assert_eq!(bodies, [fresh, old], "nothing moved");

    let mut bodies = [
        DiscBody {
            age_ticks: 5,
            ..fresh
        },
        old,
    ];
    assert_eq!(step(&params, &mut bodies).len(), 1, "grace over");
    assert!(bodies[0].pos[0] < 0.0);

    let mut bodies = [fresh, old];
    assert_eq!(
        step(&DiscPushParams::compat_fixture(), &mut bodies).len(),
        1,
        "no grace in compat"
    );

    // The layer mask is the same filter.
    params.filter = PairFilter {
        layer_mask: 0,
        ..PairFilter::default()
    };
    let mut bodies = [old, DiscBody { id: id(3), ..old }];
    assert!(step(&params, &mut bodies).is_empty());
}

/// The game callback runs last and can veto any pair.
#[test]
fn game_callback_vetoes_pairs() {
    let params = DiscPushParams::compat_fixture();
    let mut bodies = [hull(1, 0.0, 6.0), hull(2, 3.0, 0.0), hull(3, 6.0, 0.0)];
    let mut seen = Vec::new();
    let mut records = Vec::new();
    solver().step(
        &params,
        &mut bodies,
        &mut |a, b| {
            seen.push((a.id.index, b.id.index));
            a.id.index != 1
        },
        &mut records,
    );
    assert_eq!(
        seen,
        [(1, 2), (2, 3)],
        "only overlapping pairs reach the callback"
    );
    assert_eq!(records.len(), 1);
    assert_eq!((records[0].a, records[0].b), (id(2), id(3)));
}

/// Records come out sorted by `(a, b)`, are the same on every run, flip to the lower id first when
/// the slice is not in id order, and enter the event stream as disc hits.
#[test]
fn records_are_sorted_deterministic_and_stream_as_hits() {
    let params = DiscPushParams::compat_fixture();
    let scene = || {
        let mut v = Vec::new();
        for k in 0..24u32 {
            let (s, c) = PinnedLibm.sin_cos(k as f32 * 0.7);
            v.push(DiscBody::new(
                id(100 - k * 3),
                [c * 4.0, 0.0, s * 4.0],
                [-c * 6.0, 0.0, -s * 5.0],
                1.0 + (k % 3) as f32 * 0.5,
            ));
        }
        v
    };
    let mut first = scene();
    let records = step(&params, &mut first);
    assert!(records.len() > 10);
    assert!(
        records.windows(2).all(|w| (w[0].a, w[0].b) <= (w[1].a, w[1].b)),
        "sorted"
    );
    assert!(records.iter().all(|r| r.a < r.b), "lower id first");
    let mut second = scene();
    let again = step(&params, &mut second);
    assert_eq!(records, again);
    assert_eq!(first, second);

    let mut crushed = Vec::new();
    let walker = DiscBody::new(id(500), [0.0, 0.0, 0.0], [0.0; 3], 0.35).with_role(DiscRole::Foot);
    let runner = DiscBody::new(id(501), [0.5, 0.0, 0.0], [9.0, 0.0, 0.0], HULL_R);
    solver().crush(&params, &[walker, runner], &mut |_, _| true, &mut crushed);
    let mut events = TickEvents::new();
    events.begin_tick(1);
    push_disc_events(&mut events, &records, &crushed);
    events.finish();
    let hits = records.iter().filter(|r| r.closing_speed > 0.0).count();
    assert_eq!(events.len(), hits + 1);
    assert!(
        events
            .events()
            .iter()
            .all(|e| e.kind == EventKind::Hit && e.source == EventSource::Disc)
    );
    let crush = events
        .events()
        .iter()
        .filter(|e| e.feature == DISC_FEATURE_CRUSH)
        .count();
    let push = events
        .events()
        .iter()
        .filter(|e| e.feature == DISC_FEATURE_PUSH)
        .count();
    assert_eq!((crush, push), (1, hits));
}

/// The solver is a `ContactSolver` variant: `solve` is `step`.
#[test]
fn contact_solver_seam_runs_the_pass() {
    let params = DiscPushParams::compat_fixture();
    let mut bodies = [hull(1, 0.0, 6.0), hull(2, 3.0, 0.0)];
    let mut allow = |_: &DiscBody, _: &DiscBody| true;
    let mut events = Vec::new();
    let mut s = solver();
    let stats = s
        .solve(
            DiscWorld {
                bodies: &mut bodies,
                allow: &mut allow,
            },
            &params,
            &mut events,
        )
        .unwrap_or_default();
    assert_eq!((stats.overlapping, stats.pushed), (1, 1));
    assert_eq!(events.len(), 1);
}

/// The pass reads [`DiscBody::layer`] as given and never writes it. Two hulls overlap in plan, one
/// 30 m under the other: with the layer of open ground they meet, with the lower one marked as under
/// cover they do not, so a caller that keeps a layer from an earlier position gets the wrong pairs.
#[test]
fn a_pass_reads_the_layer_it_is_given() {
    let params = DiscPushParams::compat_fixture();
    let mut lower = hull(11, HULL_R, 0.0);
    lower.pos[1] = -30.0;
    let mut stale = [hull(10, 0.0, 5.0), lower];
    assert_eq!(step(&params, &mut stale).len(), 1);
    assert_eq!([stale[0].layer, stale[1].layer], [0, 0]);

    lower.layer = 1;
    let mut refreshed = [hull(10, 0.0, 5.0), lower];
    let before = refreshed;
    assert!(step(&params, &mut refreshed).is_empty());
    assert_eq!(refreshed, before);
}

/// The two parameter sets hash differently and each hashes the same twice.
#[test]
fn params_hash() {
    let (a, b) = (DiscPushParams::default(), DiscPushParams::compat_fixture());
    assert_eq!(a.state_hash(), DiscPushParams::default().state_hash());
    assert_ne!(a.state_hash(), b.state_hash());
    assert_eq!(a.rule, ResponseRule::EnergySafe, "Regia's default is energy-safe");
}

/// A named edit of one `DiscPushParams` field.
type FieldEdit = (&'static str, fn(&mut DiscPushParams));

/// Every parameter, each band of the floor rule, the floor rule's kind and each pair-filter field
/// take part in the hash.
#[test]
fn params_hash_covers_every_field() {
    let base = DiscPushParams::compat_fixture();
    assert!(
        matches!(base.floor, DiscFloorRule::Bands { .. }),
        "the fixture uses the band rule"
    );
    let edits: [FieldEdit; 20] = [
        ("push_share", |p| p.push_share += 0.125),
        ("degenerate_dist_m", |p| p.degenerate_dist_m += 0.125),
        ("exchange_restitution", |p| p.exchange_restitution += 0.125),
        ("slide_keep", |p| p.slide_keep += 0.125),
        ("slide_sign_min_m_s", |p| p.slide_sign_min_m_s += 0.125),
        ("static_restitution", |p| p.static_restitution += 0.125),
        ("bounce_min_m_s", |p| p.bounce_min_m_s += 0.125),
        ("pair_speed_ceiling_m_s", |p| p.pair_speed_ceiling_m_s += 0.125),
        ("airborne_clear_mover_m", |p| p.airborne_clear_mover_m += 0.125),
        ("airborne_clear_fixed_m", |p| p.airborne_clear_fixed_m += 0.125),
        ("floor below_m", |p| p.floor = shift_band(p.floor, 0)),
        ("floor above_m", |p| p.floor = shift_band(p.floor, 1)),
        ("floor tall_above_m", |p| p.floor = shift_band(p.floor, 2)),
        ("floor flat", |p| p.floor = DiscFloorRule::Flat),
        ("crush_speed_m_s", |p| p.crush_speed_m_s += 0.125),
        ("crush_layer_gap_m", |p| p.crush_layer_gap_m += 0.125),
        ("crush_foot_reach_m", |p| p.crush_foot_reach_m += 0.125),
        ("rule", |p| p.rule = ResponseRule::EnergySafe),
        ("filter layer_mask", |p| p.filter.layer_mask ^= 1),
        ("filter min_age_ticks", |p| p.filter.min_age_ticks += 1),
    ];
    for (name, edit) in edits {
        let mut p = base;
        edit(&mut p);
        assert_ne!(p.state_hash(), base.state_hash(), "{name} is not in the hash");
    }
    let flat = DiscPushParams {
        floor: DiscFloorRule::Flat,
        ..base
    };
    let same_layer = DiscPushParams {
        floor: DiscFloorRule::SameLayer,
        ..base
    };
    assert_ne!(
        flat.state_hash(),
        same_layer.state_hash(),
        "the floor rule's kind is not in the hash"
    );
}

/// The band floor rule with band `which` (0 below, 1 above, 2 tall above) raised by 0.125 m; any
/// other rule unchanged.
fn shift_band(floor: DiscFloorRule, which: usize) -> DiscFloorRule {
    let step = |band: usize| if band == which { 0.125 } else { 0.0 };
    match floor {
        DiscFloorRule::Bands {
            below_m,
            above_m,
            tall_above_m,
        } => DiscFloorRule::Bands {
            below_m: below_m + step(0),
            above_m: above_m + step(1),
            tall_above_m: tall_above_m + step(2),
        },
        other => other,
    }
}

/// A convoy of hulls in a row, each a little faster than the one ahead, in contact.
fn convoy(rule: ResponseRule) -> (DiscPushParams, Vec<DiscBody>) {
    let params = DiscPushParams {
        rule,
        ..DiscPushParams::compat_fixture()
    };
    let bodies = (0..8u32)
        .map(|i| {
            DiscBody::new(
                id(i + 1),
                [i as f32 * 1.8, 0.0, 0.0],
                [10.0 + 0.3 * (7 - i) as f32, 0.0, 0.0],
                1.0,
            )
        })
        .collect();
    (params, bodies)
}

/// The known stack pump: under `Legacy` hulls in contact moving the same way gain energy (the slide
/// is driven by each hull's own speed, not the closing speed); under `EnergySafe` no pass adds
/// kinetic energy.
#[test]
fn convoy_pumps_energy_under_legacy_only() {
    let dt = 1.0 / 60.0;
    let (params, mut bodies) = convoy(ResponseRule::Legacy);
    let start = kinetic(&bodies);
    let mut peak = start;
    for _ in 0..600 {
        step(&params, &mut bodies);
        integrate(&mut bodies, dt);
        peak = det_max_f64(peak, kinetic(&bodies));
    }
    assert!(peak > start * 1.1, "Legacy pumps: {start} -> peak {peak}");

    let (params, mut bodies) = convoy(ResponseRule::EnergySafe);
    let mut limited = 0;
    for tick in 0..600 {
        let before = kinetic(&bodies);
        let mut records = Vec::new();
        limited += solver()
            .step(&params, &mut bodies, &mut |_, _| true, &mut records)
            .energy_limited;
        let after = kinetic(&bodies);
        assert!(after <= before * (1.0 + 1e-6), "tick {tick}: {before} -> {after}");
        integrate(&mut bodies, dt);
    }
    assert!(limited > 0, "the guard ran");
}

/// The disc version of the converging crowd: sixteen hulls on a ring closing on its center.
fn crowd(rule: ResponseRule) -> (DiscPushParams, Vec<DiscBody>) {
    let params = DiscPushParams {
        rule,
        ..DiscPushParams::compat_fixture()
    };
    let bodies = (0..16u32)
        .map(|i| {
            let a = i as f32 / 16.0 * std::f32::consts::TAU;
            let (s, c) = PinnedLibm.sin_cos(a);
            DiscBody::new(
                id(i + 1),
                [4.0 * c, 0.0, 4.0 * s],
                [-3.0 * c - 0.8 * s, 0.0, -3.0 * s + 0.8 * c],
                0.5,
            )
        })
        .collect();
    (params, bodies)
}

fn run_crowd(rule: ResponseRule) -> (f64, f64, f64) {
    let (params, mut bodies) = crowd(rule);
    let start = kinetic(&bodies);
    let mut peak = start;
    for _ in 0..240 {
        step(&params, &mut bodies);
        integrate(&mut bodies, 1.0 / 60.0);
        peak = det_max_f64(peak, kinetic(&bodies));
    }
    (start, peak, kinetic(&bodies))
}

/// The converging crowd under `Legacy` (the compat preset): the energy change is recorded, not
/// judged; this is the partner game's behavior. `EnergySafe` never ends above its start.
#[test]
fn converging_crowd_energy() {
    let (start, peak, end) = run_crowd(ResponseRule::Legacy);
    eprintln!(
        "DISC_CROWD_LEGACY start {start:.6} peak {peak:.6} end {end:.6} change {:+.3} %",
        (end - start) / start * 100.0
    );
    let (start, peak, end) = run_crowd(ResponseRule::EnergySafe);
    eprintln!("DISC_CROWD_ENERGY_SAFE start {start:.6} peak {peak:.6} end {end:.6}");
    assert!(
        peak <= start * (1.0 + 1e-6),
        "EnergySafe gained: {start} -> {peak}"
    );
}

/// `EnergySafe` limits the response numbers to `[0, 1]`; `Legacy` keeps them.
#[test]
fn energy_safe_clamps_numbers() {
    let wild = DiscPushParams {
        exchange_restitution: 3.0,
        slide_keep: f32::NAN,
        static_restitution: -1.0,
        rule: ResponseRule::EnergySafe,
        ..DiscPushParams::default()
    };
    let r = wild.ruled();
    assert_eq!(
        (r.exchange_restitution, r.slide_keep, r.static_restitution),
        (1.0, 0.0, 0.0)
    );
    let legacy = DiscPushParams {
        rule: ResponseRule::Legacy,
        ..wild
    }
    .ruled();
    assert_eq!(legacy.exchange_restitution, 3.0);
}
