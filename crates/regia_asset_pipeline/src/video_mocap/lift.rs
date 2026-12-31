// SPDX-License-Identifier: MPL-2.0
//! From 2D points to a 3D pose per frame: the step between tracking and smoothing.
//!
//! [`Lifter::Geometric`] needs no training: it fits the torso to the shoulder, hip and face points
//! ([`super::torso`]), finds each limb from its bone lengths ([`super::limbs`]), and then the floor
//! from the places where the feet are low and slow. The limbs are solved twice, the second time
//! knowing the floor. [`Lifter::Network`] replaces the first two steps.
//!
//! The result stands in a world with +y up and the floor at height 0; the camera's own heading is
//! kept.

use regia_core::glam::{DQuat, DVec3};

use super::body::{Body, joint};
use super::lift_net::LiftNet;
use super::limbs::{Ground, LIMBS, LimbPose, fit_limb_lengths, lift_limb, limb_points};
use super::linalg::solve_spd;
use super::source::{Camera, PersonKeypoints, PoseFrame};
use super::torso::{Torso, TorsoChoice, torso_choices, torso_error, torso_path};
use super::track::PersonTrack;
use super::{MocapError, MocapSettings, Watch};

/// How far an ankle on the floor may be off it, meters, and how far the body's mean direction may
/// be off the vertical, radians.
const FLOOR_SIGMA: f64 = 0.03;
const TILT_SIGMA: f64 = 0.052;
/// Ankles this slow may stand on the floor, m/s.
const SLOW: f64 = 0.6;
/// Fewest frames with neck and ankle for the body to tell what is up.
const MIN_UPRIGHT: usize = 10;

/// How 2D points become 3D poses.
#[derive(Clone, Debug, Default)]
pub enum Lifter {
    /// From bone lengths, joint ranges and the floor.
    #[default]
    Geometric,
    /// With a small network and the user's own weights.
    Network(Box<LiftNet>),
}

/// The pose of the chosen person at one source frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LiftedFrame {
    /// Seconds from the start of the source.
    pub time: f64,
    /// Pelvis, chest and head; `None` when too little of the person was seen.
    pub torso: Option<Torso>,
    /// Left arm, right arm, left leg, right leg.
    pub limbs: [LimbPose; 4],
}

/// The lifted poses of one person: +y up, floor at 0.
#[derive(Clone, Debug, PartialEq)]
pub struct LiftedTrack {
    /// The performer, with limbs fitted when the lengths were not known.
    pub body: Body,
    /// One entry per source frame.
    pub frames: Vec<LiftedFrame>,
    /// Root mean square distance of the fitted shoulders and hips from the seen ones, pixels.
    pub error_px: f64,
}

/// Lifts one tracked person.
///
/// # Errors
///
/// [`MocapError::NoMotion`] when no frame can be posed, [`MocapError::Cancelled`].
pub fn lift_track(
    frames: &[PoseFrame],
    track: &PersonTrack,
    camera: Camera,
    lifter: &Lifter,
    settings: &MocapSettings,
    watch: Watch<'_>,
) -> Result<LiftedTrack, MocapError> {
    let _span = tracing::info_span!("mocap_lift", frames = frames.len()).entered();
    (watch.progress)(0.55, "posing the body");
    let times: Vec<f64> = frames.iter().map(|f| f.time).collect();
    let people: Vec<Option<&PersonKeypoints>> = frames
        .iter()
        .zip(&track.at)
        .map(|(f, at)| at.and_then(|i| f.people.get(i)))
        .collect();
    let mut body = settings.body.clone();
    let min = settings.min_confidence;
    let (torsos, limbs, ground) = match lifter {
        Lifter::Geometric => {
            let choices = all_choices(&body, camera, &people, min, watch)?;
            let torsos = torso_path(&times, &choices);
            watch.check()?;
            (watch.progress)(0.75, "posing arms and legs");
            if !body.exact {
                for leg in [false, true] {
                    fit_limb_lengths(&mut body, leg, camera, &people, &torsos, min);
                }
            }
            let solve = |ground: Option<Ground>| {
                LIMBS.map(|limb| lift_limb(limb, &body, camera, &times, &people, &torsos, ground, min))
            };
            let first = solve(None);
            watch.check()?;
            let ground = find_ground(&body, &times, &torsos, &first);
            let second = solve(Some(ground));
            let ground = find_ground(&body, &times, &torsos, &second);
            (torsos, second, ground)
        }
        Lifter::Network(net) => {
            let (torsos, limbs) = net.lift(&body, camera, &people, min, watch)?;
            let ground = find_ground(&body, &times, &torsos, &limbs);
            (torsos, limbs, ground)
        }
    };
    if torsos.iter().all(Option::is_none) {
        return Err(MocapError::NoMotion(
            "no frame shows three of the shoulders and hips of this person".into(),
        ));
    }
    let (mut sum, mut count) = (0.0, 0.0);
    for (person, torso) in people.iter().zip(&torsos) {
        if let (Some(person), Some(torso)) = (person, torso)
            && let Some(e) = torso_error(&body, camera, person, torso, min)
        {
            sum += e * e;
            count += 1.0;
        }
    }
    let turn = DQuat::from_rotation_arc(ground.up, DVec3::Y);
    let lifted = (0..frames.len())
        .map(|f| LiftedFrame {
            time: times[f],
            torso: torsos[f].map(|t| {
                let mut t = t.turned(turn);
                t.pelvis.y -= ground.height;
                t
            }),
            limbs: [0, 1, 2, 3].map(|l: usize| {
                let mut pose = limbs[l][f];
                pose.bones = pose.bones.map(|b| b.map(|b| turn * b));
                pose
            }),
        })
        .collect();
    Ok(LiftedTrack {
        body,
        frames: lifted,
        error_px: if count > 0.0 { f64::sqrt(sum / count) } else { 0.0 },
    })
}

/// The torso candidates of every frame, on a few threads. Each frame is solved on its own, so the
/// result does not depend on their number.
fn all_choices(
    body: &Body,
    camera: Camera,
    people: &[Option<&PersonKeypoints>],
    min_confidence: f64,
    watch: Watch<'_>,
) -> Result<Vec<Vec<TorsoChoice>>, MocapError> {
    let threads = std::thread::available_parallelism().map_or(1, |n| (n.get() / 2).clamp(1, 8));
    let share = people.len().div_ceil(threads).max(1);
    let mut out: Vec<Vec<TorsoChoice>> = vec![Vec::new(); people.len()];
    let cancelled = watch.cancelled;
    std::thread::scope(|scope| {
        for (people, out) in people.chunks(share).zip(out.chunks_mut(share)) {
            scope.spawn(move || {
                for (person, out) in people.iter().zip(out) {
                    if cancelled() {
                        return;
                    }
                    if let Some(person) = person {
                        *out = torso_choices(body, camera, person, min_confidence);
                    }
                }
            });
        }
    });
    watch.check()?;
    Ok(out)
}

/// Finds the floor. The first guess of what is up is the mean direction from the ankles to the
/// neck, or the camera's own up when they are rarely seen together. The plane through the low, slow
/// ankle positions then corrects it, with a prior that keeps a performer who never leaves one
/// place, whose steps cannot tell the tilt, close to the first guess.
fn find_ground(body: &Body, times: &[f64], torsos: &[Option<Torso>], limbs: &[Vec<LimbPose>; 4]) -> Ground {
    let ankles = |f: usize| -> [Option<DVec3>; 2] {
        let Some(torso) = torsos[f] else { return [None; 2] };
        [2, 3].map(|l: usize| {
            let [Some(a), Some(b)] = limbs[l][f].bones else {
                return None;
            };
            let start = torso.limb_root(body, true, LIMBS[l].side);
            Some(limb_points(body, LIMBS[l], start, [a, b])[2])
        })
    };
    let seen: Vec<[Option<DVec3>; 2]> = (0..times.len()).map(ankles).collect();
    let (mut sum, mut count) = (DVec3::ZERO, 0usize);
    for (f, pair) in seen.iter().enumerate() {
        if let ([Some(a), Some(b)], Some(torso)) = (pair, &torsos[f]) {
            sum += torso.joints(body)[2] - (*a + *b) * 0.5;
            count += 1;
        }
    }
    let first = if count >= MIN_UPRIGHT {
        sum.normalize_or(DVec3::Y)
    } else {
        DVec3::Y
    };
    let slow = |f: usize, side: usize| -> Option<DVec3> {
        let here = seen[f][side]?;
        let near = [f.checked_sub(1), Some(f + 1).filter(|&g| g < seen.len())];
        near.into_iter()
            .flatten()
            .filter_map(|g| Some((seen[g][side]?, (times[g] - times[f]).abs())))
            .all(|(p, dt)| (p - here).length() <= SLOW * dt)
            .then_some(here)
    };
    let mut points: Vec<DVec3> = (0..seen.len())
        .flat_map(|f| [slow(f, 0), slow(f, 1)])
        .flatten()
        .collect();
    if points.len() < 4 {
        points = seen.iter().flatten().flatten().copied().collect();
    }
    if points.is_empty() {
        // No ankle at all: stand the pelvis at its rest height.
        let mut heights: Vec<f64> = torsos.iter().flatten().map(|t| first.dot(t.pelvis)).collect();
        heights.sort_by(f64::total_cmp);
        let middle = heights.get(heights.len() / 2).copied().unwrap_or(0.0);
        return Ground {
            up: first,
            height: middle - body.pelvis().y,
        };
    }
    let duration = times.last().zip(times.first()).map_or(0.0, |(b, a)| b - a);
    // Neighboring frames repeat the same step, so the evidence grows with time, not with frames.
    let evidence = (4.0 * duration).clamp(2.0, 40.0);
    let mut up = first;
    let mut level = 0.0;
    for _ in 0..4 {
        let mut heights: Vec<f64> = points.iter().map(|p| up.dot(*p)).collect();
        heights.sort_by(f64::total_cmp);
        let low = heights[heights.len() / 5];
        let on_floor: Vec<DVec3> = points
            .iter()
            .copied()
            .filter(|p| (up.dot(*p) - low).abs() < 0.07)
            .collect();
        let count = on_floor.len().max(1) as f64;
        let mean = on_floor.iter().sum::<DVec3>() / count;
        let weight = evidence / count / (FLOOR_SIGMA * FLOOR_SIGMA);
        let (a, b) = first.any_orthonormal_pair();
        let prior = 1.0 / (TILT_SIGMA * TILT_SIGMA);
        let mut m = [prior, 0.0, 0.0, prior];
        let mut r = [0.0; 2];
        for p in &on_floor {
            let q = *p - mean;
            let (x, y, z) = (a.dot(q), b.dot(q), first.dot(q));
            m[0] += weight * x * x;
            m[1] += weight * x * y;
            m[2] += weight * x * y;
            m[3] += weight * y * y;
            r[0] -= weight * x * z;
            r[1] -= weight * y * z;
        }
        if solve_spd(&mut m, &mut r) {
            up = (first + a * r[0] + b * r[1]).normalize();
        }
        level = up.dot(mean);
    }
    Ground {
        up,
        height: level - body.ankle_height(),
    }
}

/// Object positions of the lifted joints a preview draws, in the order of
/// [`super::source::Joint2`] from the shoulders on (12 points); `None` for what was not seen.
#[must_use]
pub fn preview_points(body: &Body, frame: &LiftedFrame) -> Option<[Option<DVec3>; 12]> {
    let torso = frame.torso?;
    let mut out = [None; 12];
    for (pose, limb) in frame.limbs.iter().zip(LIMBS) {
        let start = torso.limb_root(body, limb.leg, limb.side);
        let first = if limb.leg { 6 } else { 0 } + limb.side;
        out[first] = Some(start);
        let lengths = body.limb_lengths(limb.leg, limb.side);
        let Some(upper) = pose.bones[0] else { continue };
        let mid = start + upper * lengths[0];
        out[first + 2] = Some(mid);
        out[first + 4] = pose.bones[1].map(|lower| mid + lower * lengths[1]);
    }
    Some(out)
}

/// Rest height of the neck, for tests and previews that scale a view to the body.
#[must_use]
pub fn neck_height(body: &Body) -> f64 {
    body.rest[joint::NECK].y
}
