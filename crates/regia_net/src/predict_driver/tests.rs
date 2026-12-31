// SPDX-License-Identifier: MPL-2.0
//! Unit tests of the ECS-free prediction driver on a small deterministic sim.

use super::*;

/// A 1-D body: the input is an acceleration, the state position and velocity. `first_runs` and
/// `reruns` count the step calls by kind.
#[derive(Debug, Default)]
struct Line {
    first_runs: u64,
    reruns: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
struct Body {
    x: f32,
    v: f32,
}

impl PredictedSim for Line {
    type State = Body;
    type Input = f32;

    fn step(&mut self, s: &mut Body, _tick: u64, a: &f32, first_run: bool) {
        if first_run {
            self.first_runs += 1;
        } else {
            self.reruns += 1;
        }
        s.v += a * 0.1;
        s.x += s.v * 0.1;
    }

    fn matches(&self, p: &Body, s: &Body) -> bool {
        p.x.to_bits() == s.x.to_bits() && p.v.to_bits() == s.v.to_bits()
    }

    fn error_m(&self, p: &Body, s: &Body) -> f32 {
        (p.x - s.x).abs()
    }

    fn pose(&self, s: &Body) -> (Vec3, Quat) {
        (Vec3::new(s.x, 0.0, 0.0), Quat::IDENTITY)
    }

    fn checksum(&self, s: &Body) -> Option<u64> {
        Some((u64::from(s.x.to_bits()) << 32) | u64::from(s.v.to_bits()))
    }
}

fn settings(history: u32, depth: u32) -> DriverSettings {
    DriverSettings {
        history_ticks: history,
        resim_depth: depth,
        ..DriverSettings::default()
    }
}

/// The server's run of the same sim from `from` at `start` through `to` with `input(tick)`.
fn server_run(from: Body, start: u64, to: u64, input: impl Fn(u64) -> f32) -> Body {
    let mut sim = Line::default();
    let mut s = from;
    for t in start + 1..=to {
        sim.step(&mut s, t, &input(t), true);
    }
    s
}

fn started(history: u32, depth: u32) -> PredictionDriver<Line> {
    let mut d = PredictionDriver::new(Line::default(), settings(history, depth), Body::default());
    d.start(0, &Body::default());
    d
}

#[test]
fn defaults_match_the_ecs_prediction_settings() {
    let p = crate::settings::PredictionSettings::default();
    let d = DriverSettings::default();
    assert_eq!(d.resim_depth, p.max_resim_ticks);
    assert_eq!(d.smooth_half_life_ms.to_bits(), p.smooth_half_life_ms.to_bits());
    assert_eq!(d.snap_distance_m.to_bits(), p.snap_distance_m.to_bits());
    assert_eq!(
        d.max_correction_speed_mps.to_bits(),
        p.max_correction_speed_mps.to_bits()
    );
}

#[test]
fn not_started_compares_nothing() {
    let mut d = PredictionDriver::new(Line::default(), settings(8, 4), Body::default());
    assert_eq!(d.predict(&1.0), 0);
    assert_eq!(d.on_server_state(3, &Body::default()), Reconcile::NotStarted);
    assert_eq!(d.stats().predicted_ticks, 0);
}

#[test]
fn a_matching_server_state_confirms() {
    let mut d = started(16, 8);
    for _ in 0..5 {
        d.predict(&1.0);
    }
    let server = server_run(Body::default(), 0, 3, |_| 1.0);
    assert_eq!(d.on_server_state(3, &server), Reconcile::Confirmed);
    assert_eq!(d.confirmed_through(), Some(3));
    assert!(d.visual_offset().is_zero());
    assert_eq!(d.stats().confirmed, 1);
    assert_eq!(d.stats().corrections, 0);
    assert_eq!(d.sim().reruns, 0);
}

#[test]
fn a_mismatch_rolls_back_and_reruns_with_the_held_inputs() {
    let mut d = started(16, 8);
    let input = |t: u64| if t.is_multiple_of(3) { -1.0 } else { 2.0 };
    for t in 1..=10 {
        d.predict(&input(t));
    }
    let pre = d.drawn_pose().0;
    // The server saw a different input at tick 4: its state at 6 disagrees.
    let server_input = |t: u64| if t == 4 { 0.0 } else { input(t) };
    let server = server_run(Body::default(), 0, 6, server_input);
    let r = d.on_server_state(6, &server);
    let Reconcile::Corrected { resim_ticks, error_m } = r else {
        panic!("expected a correction, got {r:?}");
    };
    assert_eq!(resim_ticks, 4);
    assert!(error_m > 0.0);
    // The client tick's state is the server's state re-run with the client's inputs, bit for bit.
    let expected = server_run(server, 6, 10, input);
    assert_eq!(*d.state(), expected);
    assert_eq!(d.predicted(6), Some(&server));
    assert_eq!(d.input(7), Some(&input(7)));
    assert_eq!(d.sim().reruns, 4);
    assert_eq!(d.stats().corrections, 1);
    assert_eq!(d.stats().resim_ticks_last, 4);
    // The drawn pose has not moved: the offset holds the jump.
    let drawn = d.drawn_pose().0;
    assert_eq!(drawn.x.to_bits(), (expected.x + (pre.x - expected.x)).to_bits());
    assert!(!d.visual_offset().is_zero());
}

#[test]
fn stale_and_duplicate_states_are_not_compared_again() {
    let mut d = started(16, 8);
    for _ in 0..6 {
        d.predict(&1.0);
    }
    let s4 = server_run(Body::default(), 0, 4, |_| 1.0);
    assert_eq!(d.on_server_state(4, &s4), Reconcile::Confirmed);
    assert_eq!(
        d.on_server_state(4, &Body { x: 9.0, v: 0.0 }),
        Reconcile::Duplicate
    );
    assert_eq!(d.on_server_state(2, &Body { x: 9.0, v: 0.0 }), Reconcile::Stale);
    assert_eq!(d.stats().duplicates, 1);
    assert_eq!(d.stats().stale, 1);
    assert_eq!(d.stats().server_states, 1);
    assert_eq!(d.stats().resets + d.stats().corrections, 0);
}

#[test]
fn a_rollback_over_the_depth_reruns_and_counts_as_a_reset() {
    let mut d = started(32, 4);
    for _ in 0..12 {
        d.predict(&1.0);
    }
    let server = Body { x: 0.5, v: 0.0 };
    let r = d.on_server_state(2, &server);
    assert_eq!(
        r,
        Reconcile::Reset {
            resim_ticks: 10,
            cleared: false
        }
    );
    assert_eq!(*d.state(), server_run(server, 2, 12, |_| 1.0));
    assert_eq!(d.stats().resets, 1);
    assert_eq!(d.stats().corrections, 0);
    assert_eq!(d.stats().max_resim_ticks, 10);
}

#[test]
fn a_tick_the_ring_no_longer_holds_clears_and_snaps() {
    let mut d = started(8, 4);
    for _ in 0..20 {
        d.predict(&1.0);
    }
    assert_eq!(d.held_ticks(), 8);
    assert_eq!(d.predicted(12), None, "ticks before the ring are gone");
    assert!(d.predicted(13).is_some());
    let server = Body { x: 100.0, v: 0.0 };
    let r = d.on_server_state(5, &server);
    assert_eq!(
        r,
        Reconcile::Reset {
            resim_ticks: 0,
            cleared: true
        }
    );
    assert_eq!(d.client_tick(), 20);
    assert_eq!(*d.state(), server);
    assert!(d.visual_offset().is_zero(), "a cleared history snaps");
    assert_eq!(d.stats().snaps, 1);
    assert_eq!(d.held_ticks(), 1);
    // Prediction goes on from the server's state.
    d.predict(&0.0);
    assert_eq!(*d.state(), server_run(server, 20, 21, |_| 0.0));
}

#[test]
fn a_server_state_ahead_of_the_client_moves_the_client_tick() {
    let mut d = started(8, 4);
    d.predict(&1.0);
    let server = Body { x: 3.0, v: 1.0 };
    let r = d.on_server_state(6, &server);
    assert_eq!(
        r,
        Reconcile::Reset {
            resim_ticks: 0,
            cleared: true
        }
    );
    assert_eq!(d.client_tick(), 6);
    assert_eq!(d.predicted(6), Some(&server));
}

#[test]
fn a_full_ring_rolls_back_to_its_oldest_tick() {
    let mut d = started(8, 8);
    for _ in 0..20 {
        d.predict(&1.0);
    }
    // need == 7: the oldest held tick, re-run through the client tick.
    let server = Body { x: 1.0, v: 0.0 };
    let r = d.on_server_state(13, &server);
    assert!(matches!(r, Reconcile::Corrected { resim_ticks: 7, .. }), "{r:?}");
    assert_eq!(*d.state(), server_run(server, 13, 20, |_| 1.0));
    assert_eq!(d.held_ticks(), 8);
    for t in 13..=20 {
        assert!(d.predicted(t).is_some(), "tick {t} held");
    }
}

#[test]
fn catch_up_runs_reruns_with_the_default_input() {
    let mut d = PredictionDriver::new(Line::default(), settings(16, 8), Body::default());
    let s = Body { x: 1.0, v: 1.0 };
    d.start(10, &s);
    assert_eq!(d.catch_up(14), 4);
    assert_eq!(d.catch_up(12), 0);
    assert_eq!(d.client_tick(), 14);
    assert_eq!(d.sim().reruns, 4);
    assert_eq!(d.sim().first_runs, 0);
    assert_eq!(*d.state(), server_run(s, 10, 14, |_| 0.0));
    assert_eq!(d.input(12), Some(&0.0));
}

#[test]
fn the_offset_decays_with_the_shared_bit_stable_helpers() {
    let mut d = started(16, 8);
    for _ in 0..4 {
        d.predict(&10.0);
    }
    let server = Body { x: 0.0, v: 0.0 };
    d.on_server_state(2, &server);
    let mut o = d.visual_offset();
    assert!(!o.is_zero());
    let s = *d.settings();
    let keep = smoothing_keep(s.step_ms, s.smooth_half_life_ms);
    let cap = max_correction_step_for(s.max_correction_speed_mps, s.step_ms);
    let mut steps = 0;
    while !d.visual_offset().is_zero() {
        d.advance_visual();
        o = decayed_pose_offset(o, keep, cap);
        assert_eq!(d.visual_offset(), o);
        steps += 1;
        assert!(steps < 1000, "the offset settles");
    }
    assert!(d.stats().max_pop_m > 0.0);
    assert!(d.stats().max_pop_m <= cap.unwrap_or(f32::MAX) * 1.001);
}

#[test]
fn a_jump_over_the_snap_distance_snaps() {
    let mut d = started(16, 8);
    for _ in 0..4 {
        d.predict(&1.0);
    }
    d.on_server_state(2, &Body { x: 50.0, v: 0.0 });
    assert!(d.visual_offset().is_zero());
    assert_eq!(d.stats().snaps, 1);
    assert!(d.stats().max_pop_m > 40.0);
}

#[test]
fn checksums_follow_the_held_predictions() {
    let mut d = started(4, 4);
    for _ in 0..6 {
        d.predict(&1.0);
    }
    let s = server_run(Body::default(), 0, 5, |_| 1.0);
    assert_eq!(d.checksum(5), d.sim().checksum(&s));
    assert_eq!(d.checksum(1), None);
}

#[test]
fn a_zero_half_life_clears_the_offset_in_one_step() {
    let mut d = PredictionDriver::new(
        Line::default(),
        DriverSettings {
            smooth_half_life_ms: 0.0,
            ..settings(16, 8)
        },
        Body::default(),
    );
    d.start(0, &Body::default());
    for _ in 0..4 {
        d.predict(&5.0);
    }
    d.on_server_state(2, &Body::default());
    assert!(!d.visual_offset().is_zero());
    d.advance_visual();
    assert!(d.visual_offset().is_zero());
}

#[test]
fn replay_from_reproduces_exact_state_for_identical_inputs() {
    let mut d = started(32, 16);
    for t in 1..=12 {
        d.predict(&(t as f32 * 0.25));
    }
    let before = *d.state();
    let at_two = *d.predicted(2).expect("tick 2 is held in history");
    assert_eq!(d.replay_from(2, &at_two), Some(10));
    assert_eq!(d.sim().reruns, 10);
    assert_eq!(d.sim().first_runs, 12);
    assert_eq!(d.state(), &before);
    assert_eq!(d.replay_from(99, &at_two), None);
    assert_eq!(d.state(), &before, "a refused replay changes nothing");
}

#[test]
fn replay_at_last_tick_installs_authority_without_stepping() {
    let mut d = started(8, 4);
    d.start(u64::MAX, &Body::default());
    let corrected = Body { x: 4.25, v: -1.5 };
    assert_eq!(d.replay_from(u64::MAX, &corrected), Some(0));
    assert_eq!(d.predicted(u64::MAX), Some(&corrected));
    assert_eq!(d.state(), &corrected);
    assert_eq!(d.sim().reruns, 0);
    assert_eq!(d.replay_from(u64::MAX - 1, &Body::default()), None);
    assert_eq!(d.state(), &corrected);
}

#[test]
fn body_prediction_policy_validation_and_error_codes() {
    assert!(BodyPredictionPolicy::default().validate().is_ok());
    assert!(BodyPredictionPolicy::disabled().validate().is_ok());

    let bad_cap = BodyPredictionPolicy {
        cap: MAX_BODY_PREDICTION_CAP + 1,
        ..BodyPredictionPolicy::default()
    };
    let err = bad_cap.validate().expect_err("cap over max");
    assert_eq!(err.code(), "net_body_prediction_out_of_range");

    let bad_depth = BodyPredictionPolicy {
        depth: MAX_BODY_PREDICTION_DEPTH + 1,
        ..BodyPredictionPolicy::default()
    };
    assert_eq!(
        bad_depth.validate().expect_err("depth over max").code(),
        "net_body_prediction_out_of_range"
    );

    let zero_quiet = BodyPredictionPolicy {
        quiet_ticks: 0,
        ..BodyPredictionPolicy::default()
    };
    assert_eq!(
        zero_quiet.validate().expect_err("zero quiet").code(),
        "net_body_prediction_out_of_range"
    );

    let high_quiet = BodyPredictionPolicy {
        quiet_ticks: MAX_BODY_PREDICTION_QUIET_TICKS + 1,
        ..BodyPredictionPolicy::default()
    };
    assert_eq!(
        high_quiet.validate().expect_err("high quiet").code(),
        "net_body_prediction_out_of_range"
    );
}

#[test]
fn select_body_prediction_set_expands_stack_and_respects_depth_and_quiet_exit() {
    let policy = BodyPredictionPolicy {
        cap: 16,
        depth: 2,
        quiet_ticks: 3,
    };
    // Four stacked props 1-2-3-4; pusher touches prop 1. Depth 2 admits 1, 2, 3 and refuses 4.
    let cands = vec![
        BodyPredictionCandidate {
            id: 1,
            dist_sq: 1.0,
            direct_touched: true,
            is_quiet: false,
        },
        BodyPredictionCandidate {
            id: 2,
            dist_sq: 2.0,
            direct_touched: false,
            is_quiet: true,
        },
        BodyPredictionCandidate {
            id: 3,
            dist_sq: 3.0,
            direct_touched: false,
            is_quiet: true,
        },
        BodyPredictionCandidate {
            id: 4,
            dist_sq: 4.0,
            direct_touched: false,
            is_quiet: true,
        },
    ];
    let edges = vec![(1, 2), (2, 3), (3, 4)];
    let s1 = select_body_prediction_set(&policy, &BTreeMap::new(), &cands, &edges, &[99], &[100]);
    assert_eq!(s1.entered, vec![1, 2, 3]);
    assert_eq!(s1.members.len(), 3);
    assert_eq!(s1.refused.get(&4), Some(&BodyPredictionRefusal::DepthExceeded));
    assert_eq!(s1.refused.get(&99), Some(&BodyPredictionRefusal::OptOut));
    assert_eq!(s1.refused.get(&100), Some(&BodyPredictionRefusal::NoShape));

    // Release pusher and step 3 quiet ticks: props stay for 2 quiet ticks and exit on tick 3.
    let quiet_cands: Vec<BodyPredictionCandidate> = cands
        .into_iter()
        .map(|c| BodyPredictionCandidate {
            direct_touched: false,
            is_quiet: true,
            ..c
        })
        .collect();
    let s2 = select_body_prediction_set(&policy, &s1.members, &quiet_cands, &edges, &[], &[]);
    assert_eq!(s2.members.len(), 3);
    assert_eq!(s2.members[&1].quiet_ticks, 1);
    let s3 = select_body_prediction_set(&policy, &s2.members, &quiet_cands, &edges, &[], &[]);
    assert_eq!(s3.members.len(), 3);
    assert_eq!(s3.members[&1].quiet_ticks, 2);
    let s4 = select_body_prediction_set(&policy, &s3.members, &quiet_cands, &edges, &[], &[]);
    assert!(s4.members.is_empty());
    assert_eq!(s4.left, vec![1, 2, 3]);
}

#[test]
fn select_body_prediction_set_enforces_cap_evicting_farthest_deterministically() {
    let policy = BodyPredictionPolicy {
        cap: 16,
        depth: 8,
        quiet_ticks: 20,
    };
    let mut cands = Vec::new();
    let mut edges = Vec::new();
    for i in 0..40u64 {
        cands.push(BodyPredictionCandidate {
            id: 1000 + i,
            dist_sq: (i as f32 + 1.0) * (i as f32 + 1.0),
            direct_touched: i == 0,
            is_quiet: false,
        });
        if i > 0 {
            edges.push((1000 + i - 1, 1000 + i));
        }
    }
    // Reverse input order to verify deterministic output regardless of input order.
    let mut cands_rev = cands.clone();
    cands_rev.reverse();
    let a = select_body_prediction_set(&policy, &BTreeMap::new(), &cands, &edges, &[], &[]);
    let b = select_body_prediction_set(&policy, &BTreeMap::new(), &cands_rev, &edges, &[], &[]);
    assert_eq!(a, b);
    // Note: chain of length 40 has depth up to 39, so connect as star/cluster within depth 8.
    let star_edges: Vec<(u64, u64)> = (1..40u64).map(|i| (1000, 1000 + i)).collect();
    let capped = select_body_prediction_set(&policy, &BTreeMap::new(), &cands, &star_edges, &[], &[]);
    assert_eq!(capped.members.len(), 16);
    assert_eq!(capped.refused.len(), 24);
    for i in 0..16u64 {
        assert!(capped.members.contains_key(&(1000 + i)));
    }
    for i in 16..40u64 {
        assert_eq!(
            capped.refused.get(&(1000 + i)),
            Some(&BodyPredictionRefusal::CapExceeded)
        );
    }

    // Disabled policy (`cap == 0`) refuses touched props with `Disabled` and evicts existing.
    let disabled = select_body_prediction_set(
        &BodyPredictionPolicy::disabled(),
        &capped.members,
        &cands,
        &star_edges,
        &[],
        &[],
    );
    assert!(disabled.members.is_empty());
    assert_eq!(disabled.left.len(), 16);
    assert_eq!(
        disabled.refused.get(&1000),
        Some(&BodyPredictionRefusal::Disabled)
    );
}

/// The server's tick comes off the wire, so it can be the last one there is. The driver then stands
/// at that tick instead of overflowing, on every path that takes a tick.
#[test]
fn the_last_tick_does_not_overflow() {
    for back in 0..4u64 {
        let near = u64::MAX - back;
        // Started there.
        let mut d = started(16, 8);
        d.start(near, &Body::default());
        for _ in 0..6 {
            d.predict(&1.0);
        }
        assert_eq!(d.client_tick(), u64::MAX);
        d.on_server_state(u64::MAX, &Body { x: 9.0, v: 0.0 });
        d.on_server_teleport(u64::MAX, &Body::default());
        assert_eq!(d.catch_up(u64::MAX), 0);
        // Moved there by a state, by a teleport and by a catch-up.
        let mut d = started(16, 8);
        d.on_server_state(near, &Body::default());
        assert_eq!(d.replay_from(near, &Body::default()), Some(0));
        d.predict(&1.0);
        d.on_server_state(near, &Body { x: 1.0, v: 0.0 });
        let mut d = started(16, 8);
        d.on_server_teleport(near, &Body::default());
        for _ in 0..6 {
            d.predict(&1.0);
        }
        assert_eq!(d.client_tick(), u64::MAX);
        let mut d = started(16, 8);
        d.start(near, &Body::default());
        assert_eq!(d.catch_up(u64::MAX), back);
        assert_eq!(d.client_tick(), u64::MAX);
    }
}
