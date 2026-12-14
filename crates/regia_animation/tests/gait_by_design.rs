// SPDX-License-Identifier: MPL-2.0
//! KI-AN-005 and KI-AN-006 are accepted by design (ADR-11361, ADR-10625): gait math stays
//! presentation only. Two kinds of check live here:
//!
//! - contract checks: the book's "Accepted gait limits" section and ADR-11361 state each accepted
//!   behavior and name the same issue;
//! - behavior pins: the accepted behavior is what the stepper does, so a change to it cannot land
//!   without the book and the decision moving too.
//!
//! The second part of KI-AN-005 (a yaw written on only some steps stepped the feet more often)
//! was fixed by ADR-10130; `gait_followups a_yaw_updated_every_third_step_steps_no_more_often`
//! proves it and is not repeated here.

use regia_animation::gait::{
    GaitBody, GaitParams, GaitPatternSet, GaitPosture, GaitState, MAX_LEGS, leg_array, step_gait,
    step_gait_driven,
};

const BOOK: &str = include_str!("../../../book/agents/procedural-gait.md");
const DECISIONS: &str = "";
const ADR: &str = "ADR-11361";
const DT: f32 = 1.0 / 60.0;

/// The book section that holds the accepted gait limits, up to the next `## ` heading.
fn book_section() -> &'static str {
    let (_, rest) = BOOK
        .split_once("\n## Accepted gait limits")
        .unwrap_or_else(|| panic!("procedural-gait.md has no \"Accepted gait limits\" section"));
    rest.split("\n## ").next().unwrap_or(rest)
}

/// The text of ADR-11361, up to the next ADR heading.
fn decision() -> &'static str {
    let (_, rest) = DECISIONS
        .split_once(&format!("\n## {ADR}:"))
        .unwrap_or_else(|| panic!("docs/decisions.md has no {ADR}"));
    rest.split("\n## ADR-").next().unwrap_or(rest)
}

/// Book and decision state the same accepted limit `id` with every term of `book_terms`.
fn contract(id: &str, book_terms: &[&str]) {
    let section = book_section();
    let block = section
        .split_once(&format!("### {id}:"))
        .unwrap_or_else(|| panic!("{id}: no \"### {id}:\" block in the book section"))
        .1;
    let block = block.split("\n### ").next().unwrap_or(block);
    assert!(block.contains(ADR), "{id}: the book block does not link {ADR}");
    for term in book_terms {
        assert!(block.contains(term), "{id}: the book block omits {term:?}");
    }
    let adr = decision();
    assert!(adr.contains(id), "{ADR} does not name {id}");
    assert!(adr.contains("ADR-10625"), "{ADR} does not cite the O-BD ruling");
    assert!(adr.contains("2026-11-23"), "{ADR} does not date the O-BD ruling");
    assert!(
        adr.contains("book/agents/procedural-gait.md"),
        "{ADR} does not link the book page"
    );
}

#[test]
fn ki_an_005_refused_neutral_settles_is_documented() {
    contract(
        "KI-AN-005",
        &[
            "max_slope",
            "settle_distance",
            "counts as settled",
            "no valid foothold",
            "ADR-10130",
            "a_yaw_updated_every_third_step_steps_no_more_often",
            "ki_an_005_a_refused_neutral_foot_stays_and_counts_as_settled",
        ],
    );
    // The release note's text is quoted in the decision, so the closure names what it closes.
    assert!(decision().contains(
        "a foot whose neutral spot is too steep stays and counts as settled, and a body yaw \
         updated on only some frames steps feet more often (ADR-8539)"
    ));
}

#[test]
fn ki_an_006_refused_step_blocks_or_is_documented() {
    // Gait is presentation only (no step simulation), so the book states that a refused footstep
    // does not block body travel.
    contract(
        "KI-AN-006",
        &[
            "does not block body travel",
            "cross-slope",
            "collision",
            "GaitPosture::UPRIGHT",
            "presentation only",
            "ki_an_006_refused_footsteps_do_not_change_body_travel",
        ],
    );
    assert!(decision().contains(
        "Gait math is presentation only: no cross-slope body tilt or collision response, and a \
         refused footstep does not block body travel."
    ));
}

/// The six-leg walker `anim.gait_simulate` steps by default, with one foothold ring.
fn walker() -> GaitParams {
    GaitParams {
        forward_speed: 2.4,
        reverse_speed: 1.1,
        strafe_speed: 0.8,
        acceleration: 3.0,
        step_length: 0.6,
        clearance: 0.7,
        swing_lift: 0.18,
        max_slope: 0.9,
        idle_speed: 0.02,
        max_yaw_rate: 0.8,
        hip_offsets: leg_array(
            [
                [-0.4, 0.5],
                [0.4, 0.5],
                [-0.5, 0.0],
                [0.5, 0.0],
                [-0.4, -0.5],
                [0.4, -0.5],
            ],
            [0.0; 2],
        ),
        settle_distance: 0.05,
        settle_period: 0.3,
        turn_step_distance: 0.15,
        turn_step_angle: 0.35,
        ground_band: 2.0,
        foothold_candidates: 8,
        foothold_spacing: 0.25,
        max_reach: [1.2; MAX_LEGS],
        hang_drop: 0.3,
        patterns: GaitPatternSet::tripod(),
        posture: GaitPosture::UPRIGHT,
    }
}

fn flat(_x: f32, _z: f32) -> f32 {
    0.0
}

fn xz_distance(a: [f32; 3], b: [f32; 3]) -> f32 {
    ((a[0] - b[0]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

/// KI-AN-005, part one, kept by design: a driven body shifts 0.2 m at rest, so every foot is off
/// its neutral. Foot 0's neutral and its whole foothold ring sit on a 0.6 m ledge (steeper than
/// `max_slope` from where the foot stands): it has no valid foothold. The other feet settle to
/// neutral; foot 0 stays where it stands, off neutral, and the gait reports `settled`.
#[test]
fn ki_an_005_a_refused_neutral_foot_stays_and_counts_as_settled() {
    let params = walker();
    let start = GaitBody {
        position: [0.0, params.clearance, 0.0],
        yaw: 0.0,
        velocity: [0.0; 3],
    };
    let mut state = GaitState::at_rest_driven(&params, start, flat).expect("stance");
    let stand = state.feet[0].position;
    let moved = GaitBody {
        position: [0.2, params.clearance, 0.0],
        ..start
    };
    let neutral = GaitState::at_rest_driven(&params, moved, flat).expect("neutral stance");
    let target = neutral.feet[0].position;
    let ledge = move |x: f32, z: f32| {
        let p = [x, 0.0, z];
        if xz_distance(p, stand) < 0.03 {
            0.0
        } else if xz_distance(p, target) < 0.35 {
            0.6
        } else {
            0.0
        }
    };
    for _ in 0..120 {
        step_gait_driven(&params, &mut state, moved, DT, ledge).expect("step");
    }
    assert_eq!(state.replants, 0, "a 0.2 m shift never replants");
    assert!(state.settled, "the gait counts as settled with foot 0 refused");
    let foot = state.feet[0].position;
    assert!(state.feet[0].planted);
    assert_eq!(
        [foot[0], foot[2]],
        [stand[0], stand[2]],
        "foot 0 holds where it stood"
    );
    assert!(
        xz_distance(foot, target) > params.settle_distance,
        "foot 0 stays off its neutral ({} m)",
        xz_distance(foot, target)
    );
    for (i, (foot, neutral)) in state.feet().iter().zip(neutral.feet()).enumerate().skip(1) {
        assert!(
            xz_distance(foot.position, neutral.position) <= params.settle_distance,
            "foot {i} settles to its neutral"
        );
    }
}

/// KI-AN-006, kept by design: a ledge refuses landings (`max_slope` 0.01 against a 0.5 m
/// rise), yet the integrating body travels horizontally exactly as it does on flat ground.
/// Refusals change only what the feet do (hold, forced steps, hanging); they never feed back
/// into the body.
#[test]
fn ki_an_006_refused_footsteps_do_not_change_body_travel() {
    let mut params = walker();
    params.max_slope = 0.01;
    let initial = GaitState::at_rest(&params, [0.0; 3], 0.0, flat).expect("stance");
    let mut free = initial;
    let mut blocked = initial;
    let cliff = |x: f32, z: f32| {
        if initial
            .feet()
            .iter()
            .any(|f| f.position[0] == x && f.position[2] == z)
        {
            0.0
        } else {
            0.5
        }
    };
    for tick in 0..120 {
        step_gait(&params, &mut free, [1.0, 0.0, 0.0], DT, flat).expect("flat step");
        step_gait(&params, &mut blocked, [1.0, 0.0, 0.0], DT, cliff).expect("cliff step");
        assert_eq!(
            [blocked.position[0], blocked.position[2]],
            [free.position[0], free.position[2]],
            "tick {tick}: refused footsteps moved the body"
        );
        assert_eq!(blocked.velocity, free.velocity, "tick {tick}: velocity");
        assert_eq!(blocked.yaw, free.yaw, "tick {tick}: yaw");
    }
    assert!(
        free.position[2] > 2.0,
        "the walker traveled {} m",
        free.position[2]
    );
    assert!(blocked.refused > 0, "the cliff refused the landings");
    assert!(
        blocked.forced_steps > 0,
        "the body outran the held feet, so they were forced"
    );
}
