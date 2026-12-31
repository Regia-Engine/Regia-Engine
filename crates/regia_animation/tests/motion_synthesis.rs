// SPDX-License-Identifier: MPL-2.0
//! Constraint-driven motion synthesis acceptance (gap C59-ML1, ADR-10991): a clip composed from a
//! test motion database hits every path point, reaches a key pose, keeps planted feet still, is
//! byte-identical across runs, and a path faster than the database refuses with the segment index.
//!
//! The test database is built here from analytic clips whose planted feet stay exactly still in
//! the world (a stance foot is pinned, a swing foot travels to the next pin with a lift), so any
//! foot slide in the output comes from the synthesis, not from the data. Everything is
//! deterministic: fixed clips, fixed steps, no clock, no randomness.

use std::f32::consts::PI;

use regia_animation::clip::{AnimationClip, JointTrack, TrackCurve};
use regia_animation::motion_matching::{
    ClipAnnotation, ContactSettings, FeatureSchema, MotionClip, MotionDatabase, PoseJoint, TagTable,
};
use regia_animation::motion_synthesis::{
    KeyPose, KeyPoseTarget, PathPoint, SynthError, SynthRequest, SynthSettings, SynthSource,
    clip_pose_distance, encode_clip_file, foot_skate, median_pose_nn, synthesize,
};
use regia_animation::pose::translated;
use regia_animation::skeleton::Skeleton;
use regia_core::math::{Quat, Vec2, Vec3};

const ROOT: u32 = 0;
const FOOT_L: u32 = 1;
const FOOT_R: u32 = 2;
const HEAD: u32 = 3;

fn skeleton() -> Skeleton {
    Skeleton::from_local_bind(
        vec!["root".into(), "foot_l".into(), "foot_r".into(), "head".into()],
        vec![None, Some(ROOT), Some(ROOT), Some(ROOT)],
        vec![
            translated(Vec3::ZERO),
            translated(Vec3::new(-0.1, 0.0, 0.0)),
            translated(Vec3::new(0.1, 0.0, 0.0)),
            translated(Vec3::new(0.0, 1.6, 0.0)),
        ],
    )
    .expect("valid skeleton")
}

/// One analytic gait: the root moves at `speed` m/s turning at `turn` rad/s (toward +X for a
/// positive turn); each foot is planted for half of `period` and swings for the other half.
#[derive(Clone, Copy)]
struct Gait {
    speed: f32,
    turn: f32,
    period: f32,
    head: f32,
}

impl Gait {
    fn root(&self, t: f32) -> (Vec3, f32) {
        if self.turn.abs() < 1e-6 {
            (Vec3::new(0.0, 0.0, self.speed * t), 0.0)
        } else {
            let r = self.speed / self.turn;
            (
                Vec3::new(r * (1.0 - (self.turn * t).cos()), 0.0, r * (self.turn * t).sin()),
                self.turn * t,
            )
        }
    }

    /// Where a foot stands during the stance that starts at `start`: under its hip at mid-stance.
    fn pin(&self, lateral: f32, start: f32) -> Vec3 {
        let (root, yaw) = self.root(start + 0.25 * self.period);
        root + Quat::from_rotation_y(yaw) * Vec3::new(lateral, 0.0, 0.0)
    }

    fn foot_world(&self, lateral: f32, offset: f32, t: f32) -> Vec3 {
        let phase = (t / self.period + offset).rem_euclid(1.0);
        let start = t - phase * self.period;
        if phase < 0.5 {
            return self.pin(lateral, start);
        }
        let from = self.pin(lateral, start);
        let to = self.pin(lateral, start + self.period);
        let u = (phase - 0.5) / 0.5;
        let s = u * u * (3.0 - 2.0 * u);
        let mut at = from.lerp(to, s);
        let lift = if self.speed > 0.0 { 0.08 } else { 0.0 };
        at.y = lift * (PI * u).sin();
        at
    }

    fn clip(&self, name: &str, duration: f32) -> AnimationClip {
        let keys = (duration * 60.0).round() as usize;
        let times: Vec<f32> = (0..=keys).map(|k| (k as f32 / 60.0).min(duration)).collect();
        let mut clip = AnimationClip::empty(name, duration);
        clip.tracks.push(JointTrack {
            joint: ROOT,
            translations: TrackCurve::Animated {
                times: times.clone(),
                values: times.iter().map(|&t| self.root(t).0).collect(),
                exact_rotation: false,
            },
            rotations: TrackCurve::Animated {
                times: times.clone(),
                values: times
                    .iter()
                    .map(|&t| Quat::from_rotation_y(self.root(t).1))
                    .collect(),
                exact_rotation: true,
            },
            scales: TrackCurve::Static(Vec3::ONE),
        });
        for (joint, lateral, offset) in [(FOOT_L, -0.1f32, 0.0f32), (FOOT_R, 0.1, 0.5)] {
            clip.tracks.push(JointTrack {
                joint,
                translations: TrackCurve::Animated {
                    times: times.clone(),
                    values: times
                        .iter()
                        .map(|&t| {
                            let (root, yaw) = self.root(t);
                            Quat::from_rotation_y(-yaw) * (self.foot_world(lateral, offset, t) - root)
                        })
                        .collect(),
                    exact_rotation: false,
                },
                rotations: TrackCurve::Static(Quat::IDENTITY),
                scales: TrackCurve::Static(Vec3::ONE),
            });
        }
        clip.tracks.push(JointTrack {
            joint: HEAD,
            translations: TrackCurve::Static(Vec3::new(0.0, self.head, 0.0)),
            rotations: TrackCurve::Static(Quat::IDENTITY),
            scales: TrackCurve::Static(Vec3::ONE),
        });
        clip
    }
}

fn gait(speed: f32, turn: f32, period: f32, head: f32) -> Gait {
    Gait {
        speed,
        turn,
        period,
        head,
    }
}

/// The test database: idle, slow walk, walk, run, walking turns both ways, crouched walk and
/// crouched idle, each one gait cycle long (a clip of several identical cycles would give every
/// frame an exact twin a cycle away and a nearest-neighbor distance of zero); the two crouch clips
/// carry the tag `crouch`.
fn database() -> (MotionDatabase, Skeleton, Vec<AnimationClip>) {
    let clips = vec![
        gait(0.0, 0.0, 1.0, 1.6).clip("idle", 1.0),
        gait(0.8, 0.0, 1.1, 1.6).clip("walk_slow", 1.1),
        gait(1.5, 0.0, 1.0, 1.6).clip("walk", 1.0),
        gait(4.0, 0.0, 0.6, 1.5).clip("run", 0.6),
        gait(1.5, 1.0, 1.0, 1.6).clip("walk_turn_pos", 1.0),
        gait(1.5, -1.0, 1.0, 1.6).clip("walk_turn_neg", 1.0),
        gait(1.0, 0.0, 1.2, 0.9).clip("crouch_walk", 1.2),
        gait(0.0, 0.0, 1.0, 0.9).clip("crouch_idle", 1.0),
    ];
    let skeleton = skeleton();
    let mut schema = FeatureSchema::new(ROOT, vec![FOOT_L, FOOT_R]);
    schema.pose_joints = vec![PoseJoint {
        joint: HEAD,
        position: true,
        velocity: false,
        weight: 1.0,
    }];
    schema.contacts = Some(ContactSettings::default());
    let sources: Vec<MotionClip<'_>> = clips
        .iter()
        .map(|clip| MotionClip { clip, looping: true })
        .collect();
    let mut db = MotionDatabase::build(&skeleton, &sources, schema).expect("database");
    let tags = TagTable::new(vec!["crouch".into()]).expect("tags");
    let annotations: Vec<ClipAnnotation> = clips
        .iter()
        .map(|c| ClipAnnotation {
            tags: u32::from(c.name.starts_with("crouch")),
            spans: Vec::new(),
        })
        .collect();
    db.annotate(tags, &annotations).expect("annotate");
    (db, skeleton, clips)
}

/// A 10 s L-shaped path: 7.5 m straight ahead (+Z) at 1.5 m/s, then 7.5 m toward +X.
fn l_path() -> Vec<PathPoint> {
    (0..=20)
        .map(|k| {
            let t = k as f32 * 0.5;
            let position = if t <= 5.0 {
                Vec2::new(0.0, 1.5 * t)
            } else {
                Vec2::new(1.5 * (t - 5.0), 7.5)
            };
            PathPoint {
                time: t,
                position,
                facing: None,
            }
        })
        .collect()
}

fn request(name: &str, path: Vec<PathPoint>, poses: Vec<KeyPose>) -> SynthRequest {
    SynthRequest {
        name: name.into(),
        path,
        poses,
        seed: 7,
        settings: SynthSettings::default(),
    }
}

/// The root joint's ground position (`x`, `z`) in the clip at `time`.
fn root_at(skeleton: &Skeleton, clip: &AnimationClip, time: f32) -> Vec2 {
    let mut pose = skeleton.bind_pose_pose();
    clip.sample_pose(time, &mut pose);
    let globals = skeleton.globals(&pose, None);
    let p = globals[ROOT as usize].w_axis;
    Vec2::new(p.x, p.z)
}

#[test]
fn synth_hits_path_points() {
    let (db, skeleton, clips) = database();
    let source = SynthSource {
        database: &db,
        skeleton: &skeleton,
        clips: &clips,
    };
    let path = l_path();
    let result = synthesize(&source, &request("l_path", path.clone(), Vec::new()), &mut |_| {
        true
    })
    .expect("synthesis");
    eprintln!("report: {:#?}", result.report);
    assert!((result.clip.duration - 10.0).abs() < 1e-5, "clip spans the path");
    let mut worst = 0.0f32;
    for point in &path {
        let at = root_at(&skeleton, &result.clip, point.time);
        let error = at.distance(point.position);
        worst = worst.max(error);
        assert!(
            error <= 0.05,
            "root {at} at {} s is {error} m from the path point {}",
            point.time,
            point.position
        );
    }
    eprintln!("worst root error at the path points: {worst} m");
    assert!(
        result.report.max_path_error <= 0.05,
        "{}",
        result.report.max_path_error
    );
    // The search itself follows the path (the root warp only removes a small residual), and the
    // corner needs at least one transition out of the straight walk.
    assert!(
        result.report.max_search_path_error < 1.0,
        "search error {}",
        result.report.max_search_path_error
    );
    assert!(result.report.transitions >= 1);
}

#[test]
fn synth_key_pose_reached() {
    let (db, skeleton, clips) = database();
    let source = SynthSource {
        database: &db,
        skeleton: &skeleton,
        clips: &clips,
    };
    let path: Vec<PathPoint> = (0..=8)
        .map(|k| PathPoint {
            time: k as f32,
            position: Vec2::new(0.0, k as f32),
            facing: None,
        })
        .collect();
    let crouch = db
        .clips()
        .iter()
        .find(|c| c.name == "crouch_walk")
        .expect("crouch clip");
    let target_frame = crouch.start + 10;
    let poses = vec![KeyPose {
        time: 4.0,
        target: KeyPoseTarget::Frame {
            clip: "crouch_walk".into(),
            frame: 10,
        },
    }];
    let result = synthesize(&source, &request("crouch_at_4", path, poses), &mut |_| true).expect("synthesis");
    eprintln!("report: {:#?}", result.report);
    let median = median_pose_nn(&db);
    let distance = clip_pose_distance(&source, &result.clip, 4.0, target_frame).expect("pose distance");
    eprintln!("pose distance at 4 s: {distance}, median nearest-neighbor distance: {median}");
    assert!(median > 0.0);
    assert!(
        distance < median,
        "pose distance {distance} at 4 s is not below the median nearest-neighbor distance {median}"
    );
    let key = &result.report.key_poses[0];
    assert!(key.reached, "{key:?}");
    assert!((key.pose_distance - distance).abs() <= 1e-4 * distance.max(1.0));
}

#[test]
fn synth_foot_skate_bound() {
    let (db, skeleton, clips) = database();
    let source = SynthSource {
        database: &db,
        skeleton: &skeleton,
        clips: &clips,
    };
    let result =
        synthesize(&source, &request("l_path", l_path(), Vec::new()), &mut |_| true).expect("synthesis");
    let stats = foot_skate(
        &skeleton,
        &result.clip,
        &[FOOT_L, FOOT_R],
        &result.planted,
        db.schema().sample_rate,
    );
    eprintln!(
        "skate: {stats:?}; report: {:?} cm",
        result.report.foot_skate_mean_cm
    );
    assert!(stats.contacts >= 10, "the walk plants feet: {stats:?}");
    assert!(
        stats.mean_cm <= 1.0,
        "mean foot slide {} cm per contact",
        stats.mean_cm
    );
    assert!((stats.mean_cm - result.report.foot_skate_mean_cm).abs() < 1e-4);
    // Without the foot lock the root warp and the blends slide the feet: the lock is what holds
    // them (the metric is not trivially zero).
    let mut unlocked = request("l_path", l_path(), Vec::new());
    unlocked.settings.foot_lock = false;
    let loose = synthesize(&source, &unlocked, &mut |_| true).expect("synthesis");
    let loose_stats = foot_skate(
        &skeleton,
        &loose.clip,
        &[FOOT_L, FOOT_R],
        &loose.planted,
        db.schema().sample_rate,
    );
    eprintln!("without the lock: {loose_stats:?}");
    assert!(loose_stats.mean_cm > stats.mean_cm);
}

#[test]
fn synth_deterministic() {
    let (db, skeleton, clips) = database();
    let source = SynthSource {
        database: &db,
        skeleton: &skeleton,
        clips: &clips,
    };
    let poses = vec![KeyPose {
        time: 6.0,
        target: KeyPoseTarget::Tag("crouch".into()),
    }];
    let a = synthesize(&source, &request("det", l_path(), poses.clone()), &mut |_| true).expect("first");
    let b = synthesize(&source, &request("det", l_path(), poses), &mut |_| true).expect("second");
    let bytes_a = encode_clip_file(&a.clip).expect("encode");
    let bytes_b = encode_clip_file(&b.clip).expect("encode");
    assert!(!bytes_a.is_empty());
    assert_eq!(bytes_a, bytes_b, "two runs give byte-identical clip files");
    assert_eq!(format!("{:?}", a.report), format!("{:?}", b.report));
    assert_eq!(a.planted, b.planted);
}

#[test]
fn synth_infeasible_reported() {
    let (db, skeleton, clips) = database();
    let source = SynthSource {
        database: &db,
        skeleton: &skeleton,
        clips: &clips,
    };
    // Segment 1 asks for 8 m/s; the fastest clip runs at 4 m/s.
    let path = vec![
        PathPoint {
            time: 0.0,
            position: Vec2::ZERO,
            facing: None,
        },
        PathPoint {
            time: 1.0,
            position: Vec2::new(0.0, 1.5),
            facing: None,
        },
        PathPoint {
            time: 2.0,
            position: Vec2::new(0.0, 9.5),
            facing: None,
        },
    ];
    let error = synthesize(&source, &request("too_fast", path, Vec::new()), &mut |_| true)
        .expect_err("a path faster than the database is refused");
    assert_eq!(error.code(), "synth_infeasible");
    match error {
        SynthError::Infeasible {
            segment,
            speed,
            top_speed,
        } => {
            assert_eq!(segment, 1);
            assert!((speed - 8.0).abs() < 1e-3, "{speed}");
            assert!((top_speed - 4.0).abs() < 0.05, "{top_speed}");
        }
        other => panic!("expected Infeasible, got {other:?}"),
    }
}

#[test]
fn synth_malformed_requests_name_their_code() {
    let (db, skeleton, clips) = database();
    let source = SynthSource {
        database: &db,
        skeleton: &skeleton,
        clips: &clips,
    };
    let point = |time: f32, z: f32| PathPoint {
        time,
        position: Vec2::new(0.0, z),
        facing: None,
    };
    let code = |path: Vec<PathPoint>, poses: Vec<KeyPose>, settings: SynthSettings| {
        let mut r = request("bad", path, poses);
        r.settings = settings;
        synthesize(&source, &r, &mut |_| true)
            .map(|_| "ok")
            .unwrap_or_else(|e| e.code())
    };
    let ok = SynthSettings::default();
    assert_eq!(code(vec![point(0.0, 0.0)], Vec::new(), ok), "synth_bad_request");
    assert_eq!(
        code(vec![point(0.5, 0.0), point(1.0, 1.0)], Vec::new(), ok),
        "synth_bad_path"
    );
    assert_eq!(
        code(vec![point(0.0, 0.0), point(0.0, 1.0)], Vec::new(), ok),
        "synth_bad_path"
    );
    assert_eq!(
        code(vec![point(0.0, 0.0), point(1.0, f32::NAN)], Vec::new(), ok),
        "synth_bad_path"
    );
    let line = || vec![point(0.0, 0.0), point(2.0, 2.0)];
    let frame = |clip: &str, frame: usize, time: f32| KeyPose {
        time,
        target: KeyPoseTarget::Frame {
            clip: clip.into(),
            frame,
        },
    };
    assert_eq!(
        code(line(), vec![frame("swim", 0, 1.0)], ok),
        "synth_unknown_clip"
    );
    assert_eq!(code(line(), vec![frame("walk", 999, 1.0)], ok), "synth_bad_frame");
    assert_eq!(code(line(), vec![frame("walk", 0, 5.0)], ok), "synth_bad_request");
    let tag = KeyPose {
        time: 1.0,
        target: KeyPoseTarget::Tag("prone".into()),
    };
    assert_eq!(code(line(), vec![tag], ok), "synth_unknown_tag");
    let mut narrow = ok;
    narrow.beam_width = 0;
    assert_eq!(code(line(), Vec::new(), narrow), "synth_bad_request");
    let mut negative = ok;
    negative.blend_time = -1.0;
    assert_eq!(code(line(), Vec::new(), negative), "synth_bad_request");
    // The source must carry the clips the database samples.
    let short = SynthSource {
        database: &db,
        skeleton: &skeleton,
        clips: &clips[..2],
    };
    let error = synthesize(&short, &request("bad", line(), Vec::new()), &mut |_| true).expect_err("mismatch");
    assert_eq!(error.code(), "synth_source_mismatch");
}

#[test]
fn synth_facing_and_tag_constraints_hold() {
    let (db, skeleton, clips) = database();
    let source = SynthSource {
        database: &db,
        skeleton: &skeleton,
        clips: &clips,
    };
    // Walk 6 m ahead, then stand and arrive facing +X (a quarter turn) at 6 s.
    let path = vec![
        PathPoint {
            time: 0.0,
            position: Vec2::ZERO,
            facing: None,
        },
        PathPoint {
            time: 4.0,
            position: Vec2::new(0.0, 6.0),
            facing: None,
        },
        PathPoint {
            time: 6.0,
            position: Vec2::new(0.0, 6.0),
            facing: Some(std::f32::consts::FRAC_PI_2),
        },
    ];
    let poses = vec![KeyPose {
        time: 5.5,
        target: KeyPoseTarget::Tag("crouch".into()),
    }];
    let result = synthesize(&source, &request("arrive", path, poses), &mut |_| true).expect("synthesis");
    eprintln!("report: {:#?}", result.report);
    assert!(
        result.report.max_facing_error < 0.02,
        "{}",
        result.report.max_facing_error
    );
    assert!(result.report.max_path_error <= 0.05);
    let key = &result.report.key_poses[0];
    assert_eq!(key.tag_present, Some(true), "{key:?}");
    assert!(key.reached);
}

#[test]
fn synth_cancel_stops_without_a_clip() {
    let (db, skeleton, clips) = database();
    let source = SynthSource {
        database: &db,
        skeleton: &skeleton,
        clips: &clips,
    };
    let mut calls = 0u32;
    let error = synthesize(&source, &request("cancel", l_path(), Vec::new()), &mut |_| {
        calls += 1;
        calls < 3
    })
    .expect_err("cancelled");
    assert_eq!(error.code(), "synth_cancelled");
    assert_eq!(calls, 3, "the search stops at the first refusal");
    // A different seed may pick another clip of equal cost, but still meets the bars.
    let mut other = request("seeded", l_path(), Vec::new());
    other.seed = 12345;
    let result = synthesize(&source, &other, &mut |_| true).expect("synthesis");
    assert!(result.report.max_path_error <= 0.05);
}

fn root_yaw_at(skeleton: &Skeleton, clip: &AnimationClip, time: f32) -> f32 {
    let mut pose = skeleton.bind_pose_pose();
    clip.sample_pose(time, &mut pose);
    let globals = skeleton.globals(&pose, None);
    let forward = globals[ROOT as usize].transform_vector3(Vec3::Z);
    forward.x.atan2(forward.z)
}

fn foot_xz_at(skeleton: &Skeleton, clip: &AnimationClip, foot: u32, time: f32) -> Vec2 {
    let mut pose = skeleton.bind_pose_pose();
    clip.sample_pose(time, &mut pose);
    let globals = skeleton.globals(&pose, None);
    let p = globals[foot as usize].w_axis;
    Vec2::new(p.x, p.z)
}

#[test]
fn synth_interior_facing_is_exact_and_planted_foot_holds() {
    let (db, skeleton, clips) = database();
    let source = SynthSource {
        database: &db,
        skeleton: &skeleton,
        clips: &clips,
    };
    // At 30 Hz, t = 0.05 s sits halfway between sample 1 (1/30 s) and sample 2 (2/30 s).
    // A sharp interior facing corner there must be met exactly, and any foot planted across
    // that corner must stay pinned at t = 0.05 s too.
    let target_yaw = std::f32::consts::FRAC_PI_2;
    let path = vec![
        PathPoint {
            time: 0.0,
            position: Vec2::ZERO,
            facing: None,
        },
        PathPoint {
            time: 0.05,
            position: Vec2::ZERO,
            facing: Some(target_yaw),
        },
        PathPoint {
            time: 1.0,
            position: Vec2::ZERO,
            facing: None,
        },
    ];
    let result = synthesize(
        &source,
        &request("interior_facing", path, Vec::new()),
        &mut |_| true,
    )
    .expect("synthesis");
    let yaw = root_yaw_at(&skeleton, &result.clip, 0.05);
    let yaw_err = (yaw - target_yaw).abs();
    assert!(
        yaw_err < 0.02,
        "interior facing at 0.05 s sampled to {yaw} rad (expected {target_yaw}, err {yaw_err})"
    );
    assert!(
        result.report.max_facing_error < 0.02,
        "report max_facing_error {}",
        result.report.max_facing_error
    );

    // Every foot planted across frames 0..=2 (spanning t = 0.05 s) must stay pinned at t = 0.05 s.
    let mut checked_foot = false;
    for (foot_idx, &foot) in [FOOT_L, FOOT_R].iter().enumerate() {
        if result.planted.len() >= 3
            && result.planted[0][foot_idx]
            && result.planted[1][foot_idx]
            && result.planted[2][foot_idx]
        {
            checked_foot = true;
            let start = foot_xz_at(&skeleton, &result.clip, foot, 0.0);
            let mid = foot_xz_at(&skeleton, &result.clip, foot, 0.05);
            let slide_cm = start.distance(mid) * 100.0;
            assert!(
                slide_cm <= 1.0,
                "planted foot {foot} slid {slide_cm} cm at interior facing corner t = 0.05 s"
            );
        }
    }
    assert!(
        checked_foot,
        "expected at least one foot planted across t = 0.05 s"
    );
    assert!(
        result.report.foot_skate_max_cm <= 1.0,
        "foot_skate_max_cm {} cm",
        result.report.foot_skate_max_cm
    );

    // Explicit sharp interior yaw corner: facing 0 at t = 0 s, FRAC_PI_2 at t = 0.05 s
    // (halfway between 30 Hz samples 1 and 2), and unconstrained at t = 1.0 s. Without an exact
    // root rotation key at t = 0.05 s, slerp between samples 1 and 2 misses by ~0.28 rad.
    let sharp_yaw_path = vec![
        PathPoint {
            time: 0.0,
            position: Vec2::ZERO,
            facing: Some(0.0),
        },
        PathPoint {
            time: 0.05,
            position: Vec2::ZERO,
            facing: Some(target_yaw),
        },
        PathPoint {
            time: 1.0,
            position: Vec2::ZERO,
            facing: None,
        },
    ];
    let sharp_yaw = synthesize(
        &source,
        &request("interior_sharp_yaw", sharp_yaw_path, Vec::new()),
        &mut |_| true,
    )
    .expect("sharp yaw synthesis");
    let start_yaw = root_yaw_at(&skeleton, &sharp_yaw.clip, 0.0);
    assert!(
        start_yaw.abs() < 0.02,
        "start facing at 0.0 s sampled to {start_yaw} rad (expected 0.0)"
    );
    let corner_yaw = root_yaw_at(&skeleton, &sharp_yaw.clip, 0.05);
    let corner_yaw_err = (corner_yaw - target_yaw).abs();
    assert!(
        corner_yaw_err < 0.02,
        "sharp interior facing at 0.05 s sampled to {corner_yaw} rad (expected {target_yaw}, err {corner_yaw_err})"
    );
    assert!(
        sharp_yaw.report.max_facing_error < 0.02,
        "sharp yaw report max_facing_error {}",
        sharp_yaw.report.max_facing_error
    );
    let mut checked_sharp_foot = false;
    for (foot_idx, &foot) in [FOOT_L, FOOT_R].iter().enumerate() {
        if sharp_yaw.planted.len() >= 3
            && sharp_yaw.planted[0][foot_idx]
            && sharp_yaw.planted[1][foot_idx]
            && sharp_yaw.planted[2][foot_idx]
        {
            checked_sharp_foot = true;
            let start = foot_xz_at(&skeleton, &sharp_yaw.clip, foot, 0.0);
            let mid = foot_xz_at(&skeleton, &sharp_yaw.clip, foot, 0.05);
            let slide_cm = start.distance(mid) * 100.0;
            assert!(
                slide_cm <= 1.0,
                "planted foot {foot} slid {slide_cm} cm at sharp yaw corner t = 0.05 s"
            );
        }
    }
    assert!(
        checked_sharp_foot,
        "expected at least one foot planted across sharp yaw corner t = 0.05 s"
    );
    assert!(
        sharp_yaw.report.foot_skate_max_cm <= 1.0,
        "sharp yaw foot_skate_max_cm {} cm",
        sharp_yaw.report.foot_skate_max_cm
    );

    // Also verify an interior translation corner at t = 0.05 s keeps planted feet pinned,
    // and that foot_skate itself detects an off-grid key slide inside a planted span.
    let corner_path = vec![
        PathPoint {
            time: 0.0,
            position: Vec2::ZERO,
            facing: None,
        },
        PathPoint {
            time: 0.05,
            position: Vec2::new(0.0, 0.12),
            facing: None,
        },
        PathPoint {
            time: 1.0,
            position: Vec2::new(0.0, 0.12),
            facing: None,
        },
    ];
    let corner = synthesize(
        &source,
        &request("interior_corner", corner_path, Vec::new()),
        &mut |_| true,
    )
    .expect("corner synthesis");
    assert!(
        root_at(&skeleton, &corner.clip, 0.05).distance(Vec2::new(0.0, 0.12)) < 1e-3,
        "interior translation corner must be exact"
    );
    for (foot_idx, &foot) in [FOOT_L, FOOT_R].iter().enumerate() {
        if corner.planted.len() >= 3
            && corner.planted[0][foot_idx]
            && corner.planted[1][foot_idx]
            && corner.planted[2][foot_idx]
        {
            let start = foot_xz_at(&skeleton, &corner.clip, foot, 0.0);
            let mid = foot_xz_at(&skeleton, &corner.clip, foot, 0.05);
            let slide_cm = start.distance(mid) * 100.0;
            assert!(
                slide_cm <= 1.0,
                "planted foot {foot} slid {slide_cm} cm at interior translation corner t = 0.05 s"
            );
        }
    }

    // Synthetic clip: root is zero at every 30 Hz sample, but an extra key at t = 0.05 s
    // shifts the root (and child foot) by 5 cm. foot_skate must report that slide.
    let mut synthetic = AnimationClip::empty("off_grid_slide", 0.1);
    synthetic.tracks.push(JointTrack {
        joint: ROOT,
        translations: TrackCurve::Animated {
            times: vec![0.0, 1.0 / 30.0, 0.05, 2.0 / 30.0, 0.1],
            values: vec![
                Vec3::ZERO,
                Vec3::ZERO,
                Vec3::new(0.0, 0.0, 0.05),
                Vec3::ZERO,
                Vec3::ZERO,
            ],
            exact_rotation: false,
        },
        rotations: TrackCurve::Static(Quat::IDENTITY),
        scales: TrackCurve::Static(Vec3::ONE),
    });
    let planted = vec![vec![true]; 4];
    let skate = foot_skate(&skeleton, &synthetic, &[FOOT_L], &planted, 30.0);
    assert!(
        skate.max_cm >= 4.5,
        "foot_skate missed a 5 cm between-sample root corner slide: {skate:?}"
    );
}

#[test]
fn synth_exact_key_pose_reached_when_median_pose_nn_is_zero() {
    let skeleton = skeleton();
    let clips = vec![gait(0.0, 0.0, 1.0, 1.6).clip("idle", 1.0)];
    let mut schema = FeatureSchema::new(ROOT, vec![FOOT_L, FOOT_R]);
    schema.pose_joints = vec![PoseJoint {
        joint: HEAD,
        position: true,
        velocity: false,
        weight: 1.0,
    }];
    schema.contacts = Some(ContactSettings::default());
    let sources = vec![MotionClip {
        clip: &clips[0],
        looping: true,
    }];
    let db = MotionDatabase::build(&skeleton, &sources, schema).expect("idle db");
    assert_eq!(
        median_pose_nn(&db),
        0.0,
        "idle-only database must have median_pose_nn == 0"
    );
    let source = SynthSource {
        database: &db,
        skeleton: &skeleton,
        clips: &clips,
    };
    let path = vec![
        PathPoint {
            time: 0.0,
            position: Vec2::ZERO,
            facing: None,
        },
        PathPoint {
            time: 1.0,
            position: Vec2::ZERO,
            facing: None,
        },
    ];
    let poses = vec![KeyPose {
        time: 0.5,
        target: KeyPoseTarget::Frame {
            clip: "idle".into(),
            frame: 0,
        },
    }];
    let result = synthesize(&source, &request("idle_exact", path, poses), &mut |_| true).expect("synthesis");
    assert_eq!(result.report.median_pose_nn, 0.0);
    let key = &result.report.key_poses[0];
    assert!(
        key.pose_distance <= 1e-6,
        "expected exact match (distance ~0), got {key:?}"
    );
    assert!(
        key.reached,
        "an exact key-pose match must report reached: true even when median_pose_nn is 0: {key:?}"
    );
}

#[test]
fn synth_refuses_uncapped_output_frame_budget_up_front() {
    let skeleton = skeleton();
    let clips = vec![gait(0.0, 0.0, 1.0, 1.6).clip("idle", 0.05)];
    let mut schema = FeatureSchema::new(ROOT, vec![FOOT_L, FOOT_R]);
    schema.sample_rate = 10_000.0;
    let sources = vec![MotionClip {
        clip: &clips[0],
        looping: true,
    }];
    let db = MotionDatabase::build(&skeleton, &sources, schema).expect("high-rate db");
    let source = SynthSource {
        database: &db,
        skeleton: &skeleton,
        clips: &clips,
    };
    // 10 s at 10,000 Hz = 100,001 frames, exceeding the fixed synthesis frame budget.
    // Cancel on the first progress tick so an uncapped implementation cannot stall or OOM.
    let path = vec![
        PathPoint {
            time: 0.0,
            position: Vec2::ZERO,
            facing: None,
        },
        PathPoint {
            time: 10.0,
            position: Vec2::ZERO,
            facing: None,
        },
    ];
    let mut progress_calls = 0u32;
    let error = synthesize(
        &source,
        &request("too_many_frames", path, Vec::new()),
        &mut |_| {
            progress_calls += 1;
            false
        },
    )
    .expect_err("excessive output frame count must be refused up front");
    assert_eq!(
        error.code(),
        "synth_bad_request",
        "expected synth_bad_request up front, got {error:?} (progress_calls={progress_calls})"
    );
    assert_eq!(
        progress_calls, 0,
        "frame budget refusal must happen before search starts"
    );
}

#[test]
fn kib_sequence_path_authoring_speed_profile_retimes_and_splits_segments() {
    use regia_animation::motion_synthesis::{SpeedPoint, SpeedProfile, segment_speeds};

    let raw = vec![
        PathPoint {
            time: 0.0,
            position: Vec2::new(0.0, 0.0),
            facing: Some(0.0),
        },
        PathPoint {
            time: 2.0,
            position: Vec2::new(0.0, 6.0),
            facing: Some(0.25),
        },
    ];

    // Constant 1.5 m/s over 6 m -> 4.0 s duration.
    let constant = SpeedProfile {
        points: vec![
            SpeedPoint {
                progress: 0.0,
                speed: 1.5,
            },
            SpeedPoint {
                progress: 1.0,
                speed: 1.5,
            },
        ],
    };
    let retimed = constant.retime_path(&raw).expect("constant retime");
    assert_eq!(retimed.len(), 2);
    assert!((retimed[1].time - 4.0).abs() < 1e-4);
    assert_eq!(retimed[0].facing, Some(0.0));
    assert_eq!(retimed[1].facing, Some(0.25));
    let speeds = segment_speeds(&retimed);
    assert!((speeds[0] - 1.5).abs() < 1e-4);

    // Interior knot at progress = 0.5 splits the 6 m segment into two 3 m sub-segments:
    // first at mean 1.0 m/s (3.0 s), second accelerating 1.0 -> 3.0 m/s (mean 2.0 m/s -> 1.5 s).
    let ramp = SpeedProfile {
        points: vec![
            SpeedPoint {
                progress: 0.0,
                speed: 1.0,
            },
            SpeedPoint {
                progress: 0.5,
                speed: 1.0,
            },
            SpeedPoint {
                progress: 1.0,
                speed: 3.0,
            },
        ],
    };
    let split = ramp.retime_path(&raw).expect("ramp retime");
    assert_eq!(split.len(), 3, "interior profile knot splits long segment");
    assert!((split[1].position.y - 3.0).abs() < 1e-4);
    assert!((split[1].time - 3.0).abs() < 1e-4);
    assert!((split[2].time - 4.5).abs() < 1e-4);
    assert_eq!(split[1].facing, None);
    assert_eq!(split[2].facing, Some(0.25));

    // Stationary path keeps its timestamps.
    let stationary = vec![
        PathPoint {
            time: 0.0,
            position: Vec2::ZERO,
            facing: None,
        },
        PathPoint {
            time: 3.0,
            position: Vec2::ZERO,
            facing: None,
        },
    ];
    let kept = constant.retime_path(&stationary).expect("stationary");
    assert_eq!(kept, stationary);

    // Invalid profiles refuse with synth_bad_speed_profile.
    for bad in [
        SpeedProfile {
            points: vec![
                SpeedPoint {
                    progress: 0.6,
                    speed: 1.5,
                },
                SpeedPoint {
                    progress: 0.4,
                    speed: 1.5,
                },
            ],
        },
        SpeedProfile {
            points: vec![SpeedPoint {
                progress: -0.1,
                speed: 1.5,
            }],
        },
        SpeedProfile {
            points: vec![SpeedPoint {
                progress: 0.5,
                speed: 0.0,
            }],
        },
        SpeedProfile {
            points: vec![SpeedPoint {
                progress: 0.5,
                speed: f32::NAN,
            }],
        },
    ] {
        let err = bad.retime_path(&raw).expect_err("invalid profile");
        assert_eq!(err.code(), "synth_bad_speed_profile");
    }
}

#[test]
fn kib_sequence_path_authoring_verb_table_roundtrip_and_validation() {
    use regia_animation::motion_synthesis::{VerbEntry, VerbTable};

    let mut table = VerbTable::default();
    assert_eq!(table.resolve("walk").map(|e| e.tag.as_str()), Some("walk"));
    assert_eq!(table.resolve("run").map(|e| e.tag.as_str()), Some("run"));
    assert_eq!(table.resolve("crouch").map(|e| e.tag.as_str()), Some("crouch"));
    assert_eq!(table.resolve("turn").map(|e| e.tag.as_str()), Some("turn"));

    assert!(
        table
            .set_entry(VerbEntry {
                verb: "sneak".into(),
                tag: "crouch".into(),
                default_speed: Some(0.9),
            })
            .expect("insert sneak")
    );
    assert!(
        !table
            .set_entry(VerbEntry {
                verb: "sneak".into(),
                tag: "crouch".into(),
                default_speed: Some(0.85),
            })
            .expect("update sneak")
    );
    let ron = table.to_ron().expect("serialize");
    let reloaded = VerbTable::from_ron(&ron).expect("parse");
    assert_eq!(reloaded, table);

    assert!(table.remove_verb("sneak"));
    assert!(!table.remove_verb("sneak"));

    // Invalid verb entries are refused.
    let bad_verb = table
        .set_entry(VerbEntry {
            verb: "Bad Verb".into(),
            tag: "walk".into(),
            default_speed: None,
        })
        .expect_err("bad verb name");
    assert_eq!(bad_verb.code(), "synth_bad_verb_table");

    let bad_ver = VerbTable::from_ron("(version: 42, entries: [])").expect_err("bad version");
    assert_eq!(bad_ver.code(), "synth_constraint_version");

    let dup = VerbTable::from_ron(
        "(version: 1, entries: [(verb: \"walk\", tag: \"walk\"), (verb: \"walk\", tag: \"run\")])",
    )
    .expect_err("duplicate verb");
    assert_eq!(dup.code(), "synth_bad_verb_table");
}

#[test]
fn kib_sequence_path_authoring_constraint_asset_roundtrip_and_synthesis() {
    use regia_animation::motion_synthesis::{
        SYNTH_CONSTRAINT_FORMAT_VERSION, SavedPathPoint, SavedSynthSettings, SpeedPoint, SpeedProfile,
        SynthConstraintAsset, VerbCue, VerbEntry, VerbTable, synthesize_with_constraints,
    };

    let (db, skeleton, clips) = database();
    let source = SynthSource {
        database: &db,
        skeleton: &skeleton,
        clips: &clips,
    };
    let mut verb_table = VerbTable::default();
    verb_table
        .set_entry(VerbEntry {
            verb: "stealth".into(),
            tag: "crouch".into(),
            default_speed: Some(1.0),
        })
        .expect("stealth verb");

    let asset = SynthConstraintAsset {
        version: SYNTH_CONSTRAINT_FORMAT_VERSION,
        name: "stealth_walk".into(),
        database: "anim/hero.motiondb.ron".into(),
        sequence: Some("cine/intro.seq.ron".into()),
        track: Some("hero_path".into()),
        path: vec![
            SavedPathPoint {
                time: 0.0,
                position: [0.0, 0.0],
                facing: None,
            },
            SavedPathPoint {
                time: 1.0,
                position: [0.0, 6.0],
                facing: None,
            },
        ],
        speed_profile: SpeedProfile {
            points: vec![
                SpeedPoint {
                    progress: 0.0,
                    speed: 1.2,
                },
                SpeedPoint {
                    progress: 1.0,
                    speed: 1.2,
                },
            ],
        },
        verb_table,
        verbs: vec![VerbCue {
            time: 2.5,
            verb: "stealth".into(),
        }],
        poses: Vec::new(),
        seed: 7,
        settings: SavedSynthSettings::default(),
    };

    let ron = asset.to_ron().expect("to_ron");
    let roundtrip = SynthConstraintAsset::from_ron(&ron).expect("from_ron");
    assert_eq!(roundtrip, asset);

    let (compiled, result) =
        synthesize_with_constraints(&source, &roundtrip, None, &mut |_| true).expect("synthesize");
    assert!((compiled.path.last().expect("end").time - 5.0).abs() < 1e-4);
    assert!((result.clip.duration - 5.0).abs() < 1e-4);
    assert!(result.report.max_path_error <= 0.05);
    assert_eq!(result.report.key_poses.len(), 1);
    assert_eq!(result.report.key_poses[0].target, "tag:crouch");
    assert!(result.report.key_poses[0].reached);

    // Deterministic across runs.
    let (_, again) =
        synthesize_with_constraints(&source, &roundtrip, None, &mut |_| true).expect("synthesize again");
    assert_eq!(
        encode_clip_file(&result.clip).expect("enc1"),
        encode_clip_file(&again.clip).expect("enc2")
    );

    // Unknown verb refuses with synth_unknown_verb.
    let mut bad_verb = asset.clone();
    bad_verb.verbs = vec![VerbCue {
        time: 1.0,
        verb: "fly".into(),
    }];
    assert_eq!(
        bad_verb.compile_request(None).expect_err("unknown verb").code(),
        "synth_unknown_verb"
    );

    // Infeasible speed profile refuses with synth_infeasible.
    let mut too_fast = asset.clone();
    too_fast.verbs.clear();
    too_fast.speed_profile = SpeedProfile {
        points: vec![
            SpeedPoint {
                progress: 0.0,
                speed: 25.0,
            },
            SpeedPoint {
                progress: 1.0,
                speed: 25.0,
            },
        ],
    };
    let infeasible =
        synthesize_with_constraints(&source, &too_fast, None, &mut |_| true).expect_err("infeasible");
    assert_eq!(infeasible.code(), "synth_infeasible");

    // Unsupported version refuses with synth_constraint_version.
    let bad_ver = SynthConstraintAsset::from_ron(
        "(version: 99, name: \"x\", database: \"anim/hero.motiondb.ron\", future_field: 1)",
    )
    .expect_err("bad version");
    assert_eq!(bad_ver.code(), "synth_constraint_version");
}
