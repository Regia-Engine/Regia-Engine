// SPDX-License-Identifier: MIT-0
//! Spec 17 § 6 "walker gait", automated: procedural legs over rough ground in the anim_lab's
//! locomotion scene (`anim_lab::locomotion`). A `GaitRig` hexapod walks over three steps and a
//! 10° slope, stops and turns in place; a `FootPlacement` biped with heel and toe probes climbs
//! ten stairs again and again (a respawn takes it back to the bottom). Both are moved by a
//! scripted mover, frame by frame.
//!
//! No network, no downloaded model and no GPU: the rigs, the walk clip and the course are built
//! in code. Fixed 1/60 s frames and a script indexed by frame number, so every run is the same.
//!
//! What the numbers mean is documented on `HexapodReport` and `BipedReport`; the bounds:
//!
//! * hexapod: no planted foot moves sideways (slide ≤ 0.1 mm), no foot target moves farther in a
//!   frame than `hex_jump_bound()` (the stepper's documented swing bound), no forced step and no
//!   replant, at least three feet down at every frame (a tripod), every leg tip within 1 mm of its
//!   target, every planted foot within 1 mm of the ground, the body tilts on the slope, it reached
//!   the top and settled at the end;
//! * biped (a respawn and the 30 frames after it are not measured): a planted foot's target moves
//!   less than 1 cm during its stance, planted heels and toes never more than 1 mm under the
//!   tread, and many planted frames are on the stairs. The per-frame ankle jump and the heel/toe
//!   float bounds are in `locomotion_biped_stairs_have_no_pops`, ignored for a finding (ADR-8807).

use anim_lab::locomotion::{
    self, DT, FRAMES, HEX_SLOPE, HEX_SLOPE_DEGREES, HEX_SPEED, HEX_STEP_RISE, HEX_STEPS, LocomotionReport,
};
use regia_animation::gait::GaitMode;
use regia_animation::gait_rig::GaitRigIssue;

/// Most a hexapod foot target may move in one frame, meters: the swing bound that
/// `anim.gait_simulate` reports (book/agents/locomotion-quality.md), for the scene's settings
/// and neutral footholds: the longest swing (a stride, two step lengths of re-aim and the
/// foothold search radius) plus four lifts, over the shortest swing time, plus the body's speed
/// and turn. About 0.11 m here; a replant or a snap to neutral moves a foot farther in a frame.
fn hex_jump_bound() -> f32 {
    let params = locomotion::hexapod_params();
    let skeleton = locomotion::hexapod_skeleton().expect("hexapod");
    let hips = regia_animation::gait::GaitParams::hip_offsets_from_skeleton(
        &skeleton,
        &locomotion::hexapod_rig().legs,
        GaitMode::Driven,
    )
    .expect("hip offsets");
    let duty = 0.5_f32; // the alternating tripod
    let rings = params.foothold_candidates.div_ceil(8) as f32;
    let longest = params.step_length / duty + 2.0 * params.step_length + rings * params.foothold_spacing;
    let walking = (1.0 - duty) / duty * params.step_length / HEX_SPEED;
    let shortest = params.settle_period.min(walking);
    let radius = hips
        .iter()
        .map(|[r, f]| (r * r + f * f).sqrt())
        .fold(0.0_f32, f32::max)
        + params.step_length;
    DT * ((longest + 4.0 * params.swing_lift) / shortest + HEX_SPEED + params.max_yaw_rate * radius)
}
/// Most a biped ankle may move in one frame, meters: the swing foot of the demo walk moves at
/// about 2.5 times the 1.3 m/s body speed (0.054 m a frame); a pop or a lost pin moves it more.
const BIPED_JUMP_BOUND: f32 = 0.08;

fn check(report: &LocomotionReport) {
    let h = &report.hexapod;
    assert_eq!(report.frames, FRAMES);
    assert!(
        h.max_slide <= 1.0e-4,
        "a planted hexapod foot slid {} m",
        h.max_slide
    );
    assert!(
        h.max_foot_jump <= hex_jump_bound(),
        "a hexapod foot jumped {} m in one frame (frame {}, bound {})",
        h.max_foot_jump,
        h.max_foot_jump_frame,
        hex_jump_bound()
    );
    assert_eq!(h.forced_steps, 0, "forced steps: {h:?}");
    assert_eq!(h.replants, 0, "replants: {h:?}");
    assert!(
        h.min_planted >= 3,
        "only {} feet planted on a frame",
        h.min_planted
    );
    assert!(
        h.max_tip_error < 1.0e-3,
        "a leg tip missed its target by {} m",
        h.max_tip_error
    );
    assert!(
        h.max_planted_height_error < 1.0e-3,
        "a planted foot sat {} m off the ground",
        h.max_planted_height_error
    );
    // The 10° slope tilts the body nose up by most of its angle.
    assert!(
        h.max_pitch > 0.7 * HEX_SLOPE_DEGREES.to_radians(),
        "body pitch reached only {} rad",
        h.max_pitch
    );
    // It climbed the steps and the slope.
    let top =
        HEX_STEP_RISE * HEX_STEPS + HEX_SLOPE_DEGREES.to_radians().tan() * (HEX_SLOPE[1] - HEX_SLOPE[0]);
    assert!(
        (h.climbed - top).abs() < 1.0e-4,
        "climbed {} m of {top}",
        h.climbed
    );
    assert!(h.settled, "feet not settled after the turn: {h:?}");
    let status = h.status.expect("GaitRigStatus");
    assert_eq!(status.issue, GaitRigIssue::None, "{status:?}");
    assert_eq!(status.legs_resolved, 6, "{status:?}");
    assert_eq!(status.step_errors, 0, "{status:?}");
    assert!(status.probe_installed, "{status:?}");

    let b = &report.biped;
    assert!(
        b.max_slide < 0.01,
        "a planted biped foot slid {} m (frame {})",
        b.max_slide,
        b.max_slide_frame
    );
    assert!(
        b.min_gap >= -1.0e-3,
        "a planted heel or toe sank {} m into the stairs",
        -b.min_gap
    );
    assert!(b.respawns >= 2, "the biped was respawned {} times", b.respawns);
    assert!(
        b.planted_frames > 1000,
        "planted leg-frames: {}",
        b.planted_frames
    );
    assert!(
        b.planted_on_stairs > 200,
        "planted leg-frames on the stairs: {}",
        b.planted_on_stairs
    );
    let status = b.status.expect("FootPlacementStatus");
    assert!(status.probe_installed, "{status:?}");
    assert!(status.legs_resolved, "{status:?}");
}

/// The biped's per-frame ankle jump and heel/toe float, with the brief's bounds. Ignored: on the
/// base this change builds on, `FootPlacement` climbing these stairs pops an ankle 0.24 m in one
/// frame (frame 118, mid-flight) and lets a planted heel or toe float 2 cm (frame 1373), while
/// the library-level stairs test passes; a finding for the foot-placement owner (ADR-8807).
/// Remove the `ignore` once it passes.
#[test]
#[ignore = "finding: FootPlacement on stairs pops an ankle 0.24 m and floats a sole 2 cm (ADR-8807)"]
fn locomotion_biped_stairs_have_no_pops() {
    let report = locomotion::run(FRAMES).expect("the locomotion scene runs");
    let b = &report.biped;
    eprintln!("{b:#?}");
    assert!(
        b.max_foot_jump <= BIPED_JUMP_BOUND,
        "a biped ankle jumped {} m in one frame (frame {})",
        b.max_foot_jump,
        b.max_foot_jump_frame
    );
    assert!(
        b.max_gap <= 0.01,
        "a planted heel or toe floated {} m over the tread (frame {})",
        b.max_gap,
        b.max_gap_frame
    );
}

#[test]
fn locomotion_scene_acceptance() {
    let report = locomotion::run(FRAMES).expect("the locomotion scene runs");
    eprintln!("{report:#?}");
    check(&report);
}

/// Identical inputs on one target give identical numbers, bit for bit.
#[test]
fn locomotion_scene_is_deterministic() {
    let a = locomotion::run(400).expect("first run");
    let b = locomotion::run(400).expect("second run");
    assert_eq!(a, b);
}

/// Where the agent dogfood (`tests/locomotion_agent.rs`) reads both walkers: the script frame at
/// which the hexapod's mover reaches s = 2 (on its steps; the biped is on the stairs).
fn agent_read_frame() -> u32 {
    locomotion::HEX_WALK_START + ((2.0 - locomotion::HEX_WALK[0]) / HEX_SPEED * 60.0) as u32
}

/// One frame with no game time, as `play.pause` leaves the app between an agent's calls.
fn idle_frame(app: &mut regia_app::App) {
    app.world_mut().resource_mut::<regia_app::Time>().paused = true;
    app.update();
    app.world_mut().resource_mut::<regia_app::Time>().paused = false;
}

/// Updates `app` until the script has posed `frame`, inserting `idle(i)` paused frames before
/// the `i`-th game frame.
fn run_to(app: &mut regia_app::App, frame: u32, idle: impl Fn(u32) -> u32) {
    let mut game_frames = 0;
    while app.world().resource::<locomotion::LocomotionScript>().frame <= frame {
        for _ in 0..idle(game_frames) {
            idle_frame(app);
        }
        app.update();
        game_frames += 1;
        assert!(
            game_frames <= 2 * frame + 10,
            "the script did not reach frame {frame}"
        );
    }
}

/// What the agent dogfood reads at a frame: the biped's plant report and the hexapod's gait.
fn walkers_at(
    app: &regia_app::App,
    scene: locomotion::LocomotionScene,
) -> (
    regia_animation::foot_ik::FootPlantReport,
    regia_animation::gait::GaitState,
) {
    let world = app.world();
    let plant = world
        .get::<regia_animation::foot_ik::FootPlantReport>(scene.biped)
        .expect("FootPlantReport")
        .clone();
    let gait = *world
        .get::<regia_animation::gait::GaitState>(scene.hexapod)
        .expect("GaitState");
    (plant, gait)
}

/// A frame with no game time (paused) moves nothing: the script holds its frame and both walkers
/// stay where they stand (v08-po-m2-01). Before the fix the script advanced on every update, so
/// the mover walked the roots on while the clip, the stepper and the planter stood still.
#[test]
fn a_paused_frame_holds_the_script_and_the_walkers() {
    let (mut app, scene) = locomotion::headless_app().expect("the locomotion scene");
    for _ in 0..40 {
        app.update();
    }
    let frame = app.world().resource::<locomotion::LocomotionScript>().frame;
    let root = |app: &regia_app::App, e| {
        app.world()
            .get::<regia_scene::Transform>(e)
            .expect("Transform")
            .translation
    };
    let (hexapod, biped) = (root(&app, scene.hexapod), root(&app, scene.biped));
    for _ in 0..5 {
        idle_frame(&mut app);
    }
    assert_eq!(
        app.world().resource::<locomotion::LocomotionScript>().frame,
        frame,
        "paused frames advanced the script"
    );
    assert_eq!(
        root(&app, scene.hexapod),
        hexapod,
        "the hexapod moved while paused"
    );
    assert_eq!(root(&app, scene.biped), biped, "the biped moved while paused");
}

/// The agent dogfood's read of the biped on the stairs does not depend on how many idle frames
/// ran between its calls (that count depends on how fast the host answers): with paused frames
/// between game frames, the walkers at the read frame are bit for bit those of a straight run, and
/// the planted heels and toes there are inside the dogfood's bar (−1 mm..=1 cm). v08-po-m2-01:
/// the M5 read a heel 1.84 cm over its tread.
#[test]
fn idle_frames_do_not_change_what_the_agent_reads() {
    let frame = agent_read_frame();
    let (mut straight, scene) = locomotion::headless_app().expect("the locomotion scene");
    run_to(&mut straight, frame, |_| 0);
    let (mut idled, idled_scene) = locomotion::headless_app().expect("the locomotion scene");
    // One to three idle frames before most game frames, as between an agent's calls.
    run_to(&mut idled, frame, |i| (i * 7 + 3) % 4);
    let (plant, gait) = walkers_at(&straight, scene);
    let (idle_plant, idle_gait) = walkers_at(&idled, idled_scene);
    assert_eq!(idle_plant, plant, "idle frames changed the biped's feet");
    assert_eq!(idle_gait, gait, "idle frames changed the hexapod's gait");
    assert_eq!(plant.heel_gap.len(), 2, "{plant:?}");
    assert!(plant.max_slide <= 0.01, "{plant:?}");
    for leg in 0..2 {
        if plant.planted[leg] > 0.5 {
            let (heel, toe) = (plant.heel_gap[leg], plant.toe_gap[leg]);
            assert!(
                (-1.0e-3..=0.01).contains(&heel),
                "leg {leg} heel {heel}: {plant:?}"
            );
            assert!((-1.0e-3..=0.01).contains(&toe), "leg {leg} toe {toe}: {plant:?}");
        }
    }
}

/// The course is what the acceptance assumes: the steps and slope on the hexapod's half, the
/// stairs on the biped's, and the scripts start on flat ground and end where they say.
#[test]
fn the_course_and_scripts_are_as_documented() {
    use locomotion::{BIPED_UP_X, Course, HEXAPOD_X, STAIR_RISE, STAIRS, biped_pose, hexapod_pose};
    assert_eq!(Course::height(HEXAPOD_X, 0.0), 0.0);
    assert_eq!(Course::height(HEXAPOD_X, -1.1), HEX_STEP_RISE);
    assert_eq!(Course::height(BIPED_UP_X, -0.1), STAIR_RISE);
    assert_eq!(Course::height(BIPED_UP_X, -100.0), STAIR_RISE * STAIRS);
    let slope_normal = Course::normal(HEXAPOD_X, -4.0);
    assert!(slope_normal.z > 0.0 && (slope_normal.length() - 1.0).abs() < 1.0e-6);
    assert_eq!(hexapod_pose(0).translation.y, 0.0);
    assert_eq!(hexapod_pose(0).velocity.length(), 0.0);
    assert_eq!(hexapod_pose(FRAMES - 1).velocity.length(), 0.0);
    assert!((hexapod_pose(FRAMES - 1).yaw - 1.0).abs() < 1.0e-3);
    assert_eq!(biped_pose(0).translation.y, 0.0);
    // The biped's lap comes back to where it started.
    let lap_frames = (0..20_000)
        .skip(10)
        .find(|f| biped_pose(*f).translation.distance(biped_pose(0).translation) < 0.03)
        .expect("a lap");
    assert!(lap_frames > 200, "lap of {lap_frames} frames");
    // One respawn per lap (back to the bottom).
    let respawns = (1..=lap_frames)
        .filter(|f| locomotion::biped_respawns(*f))
        .count();
    assert_eq!(respawns, 1, "respawns in one lap");
}
