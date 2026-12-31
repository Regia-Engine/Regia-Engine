// SPDX-License-Identifier: MPL-2.0
//! Time: evenly spaced frames, gaps, smoothing, and feet that stay where they are planted.
//!
//! Every channel (pelvis position, the axes of pelvis, chest and head, limb directions in the body)
//! goes through a penalized least-squares smoother, which also fills short gaps. The smoothed
//! ankles say when a foot is on the floor; there the foot is pinned to one spot, the whole body
//! shifts a little to agree with its planted feet, and the legs are solved again to reach them.

use regia_animation::motion_matching::contacts::{ContactSettings, label_contacts};
use regia_core::glam::{DMat3, DQuat, DVec3};

use super::body::{Body, joint, limb_joints};
use super::lift::LiftedTrack;
use super::limbs::{LIMBS, limb_points, rest_bones};
use super::linalg::{Penalty, Smoother, lambda_for_cutoff};
use super::torso::Torso;
use super::{MocapError, MocapSettings};

/// The shortest stretch that becomes a clip, seconds.
const MIN_SECTION: f64 = 0.5;
/// The frame rates a clip may have; the source's own rate when it lies in between.
const RATE_RANGE: (f64, f64) = (10.0, 60.0);
/// How long a limb takes to come back from a held pose, seconds, and what a held sample weighs.
const RETURN_TIME: f64 = 0.25;
const HELD_WEIGHT: f64 = 0.05;
/// The most the body shifts to agree with its planted feet, meters.
const MAX_SHIFT: f64 = 0.15;
/// Contacts and lifts shorter than this are noise, seconds.
const MIN_CONTACT: f64 = 0.07;
/// Foot height and speed at which a foot plants and lifts. Wider than for clean clips: a lifted
/// ankle carries a few centimeters of depth noise.
const CONTACTS: (f32, f32, f32, f32) = (0.045, 0.075, 0.40, 0.65);

/// A stretch of time in which something was not seen.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct Gap {
    /// What was missing: `body`, or a limb such as `left_arm`.
    pub part: &'static str,
    /// Last time it was seen, seconds of the source.
    pub from: f64,
    /// Next time it was seen.
    pub to: f64,
}

/// One stretch of motion at an even frame rate, in the world of the lift.
#[derive(Clone, Debug, PartialEq)]
pub struct Section {
    /// Source time of the first frame, seconds.
    pub start: f64,
    /// Frames per second.
    pub rate: f64,
    /// Pelvis positions (between the hip joints).
    pub pelvis: Vec<DVec3>,
    /// Object-space rotations of the body's joints.
    pub rotations: Vec<[DQuat; joint::COUNT]>,
    /// Whether the left and the right foot stand on the floor.
    pub contacts: [Vec<bool>; 2],
}

impl Section {
    /// How many times a foot is planted.
    #[must_use]
    pub fn steps(&self) -> usize {
        self.contacts.iter().map(|c| spans(c).len()).sum()
    }
}

/// What [`refine`] returns.
#[derive(Clone, Debug, PartialEq)]
pub struct Refined {
    /// The stretches, in time order; at least one.
    pub sections: Vec<Section>,
    /// Gaps that were filled in.
    pub filled: Vec<Gap>,
    /// Gaps that were not.
    pub long: Vec<Gap>,
}

/// Turns lifted poses into smooth motion.
///
/// # Errors
///
/// [`MocapError::NoMotion`] when no stretch is long enough.
pub fn refine(track: &LiftedTrack, settings: &MocapSettings) -> Result<Refined, MocapError> {
    let _span = tracing::info_span!("mocap_refine", frames = track.frames.len()).entered();
    let frames = &track.frames;
    let mut steps: Vec<f64> = frames.windows(2).map(|w| w[1].time - w[0].time).collect();
    steps.sort_by(f64::total_cmp);
    let step = steps.get(steps.len() / 2).copied().unwrap_or(1.0 / 30.0);
    let limit = settings.max_gap.max(1.5 * step);
    let (mut filled, mut long) = (Vec::new(), Vec::new());
    let mut note = |part: &'static str, from: f64, to: f64| {
        if to - from > 1.5 * step {
            let gaps = if to - from > limit + 1e-9 {
                &mut long
            } else {
                &mut filled
            };
            gaps.push(Gap { part, from, to });
        }
    };
    let posed: Vec<usize> = (0..frames.len()).filter(|&f| frames[f].torso.is_some()).collect();
    let mut runs: Vec<Vec<usize>> = Vec::new();
    for &f in &posed {
        let before = runs
            .last()
            .and_then(|r| r.last())
            .map(|&b: &usize| frames[b].time);
        match (before, runs.last_mut()) {
            (Some(t), Some(run)) => {
                note("body", t, frames[f].time);
                if frames[f].time - t > limit + 1e-9 {
                    runs.push(vec![f]);
                } else {
                    run.push(f);
                }
            }
            _ => runs.push(vec![f]),
        }
    }
    if let (Some(first), Some(last), Some(&a), Some(&b)) =
        (frames.first(), frames.last(), posed.first(), posed.last())
    {
        note("body", first.time, frames[a].time);
        note("body", frames[b].time, last.time);
    }
    let rate = (1.0 / step).clamp(RATE_RANGE.0, RATE_RANGE.1);
    let long_enough = |run: &Vec<usize>| {
        run.len() >= 4 && frames[run[run.len() - 1]].time - frames[run[0]].time >= MIN_SECTION - 1e-9
    };
    let sections: Vec<Section> = runs
        .iter()
        .filter(|r| long_enough(r))
        .map(|run| section(track, run, rate, step, limit, settings.smooth_hz, &mut note))
        .collect();
    if sections.is_empty() {
        return Err(MocapError::NoMotion(format!(
            "the person is never seen for {MIN_SECTION} s without a gap longer than {limit:.2} s"
        )));
    }
    filled.sort_by(|a: &Gap, b: &Gap| a.from.total_cmp(&b.from));
    long.sort_by(|a: &Gap, b: &Gap| a.from.total_cmp(&b.from));
    Ok(Refined {
        sections,
        filled,
        long,
    })
}

/// The value of a channel on the even frames and how much each sample counts.
struct Samples {
    values: Vec<DVec3>,
    weights: Vec<f64>,
}

/// Puts observations on even frames. Between two observations at most `dense` apart the value is
/// interpolated; in a gap up to `limit` the smoother decides; a longer one holds the last value and
/// eases into the next.
fn resample(seen: &[(f64, DVec3)], times: &[f64], dense: f64, limit: f64) -> Samples {
    let mut at = 0;
    let mut out = Samples {
        values: Vec::with_capacity(times.len()),
        weights: Vec::with_capacity(times.len()),
    };
    for &t in times {
        while at < seen.len() && seen[at].0 < t - 1e-9 {
            at += 1;
        }
        let (value, weight) = match (at.checked_sub(1).map(|i| seen[i]), seen.get(at)) {
            (_, Some(&(b, value))) if b - t <= 1e-9 => (value, 1.0),
            (Some((a, from)), Some(&(b, to))) => {
                let span = b - a;
                if span <= dense {
                    (from.lerp(to, (t - a) / span), 1.0)
                } else if span <= limit + 1e-9 {
                    (from.lerp(to, (t - a) / span), 0.0)
                } else {
                    let back = ((t - (b - RETURN_TIME)) / RETURN_TIME).clamp(0.0, 1.0);
                    (from.lerp(to, back), HELD_WEIGHT)
                }
            }
            (Some((_, value)), None) | (None, Some(&(_, value))) => (value, HELD_WEIGHT),
            (None, None) => (DVec3::ZERO, 0.0),
        };
        out.values.push(value);
        out.weights.push(weight);
    }
    out
}

impl Samples {
    fn smooth(mut self, lambda: f64, penalty: Penalty) -> Vec<DVec3> {
        smooth3(&Smoother::new(&self.weights, lambda, penalty), &mut self.values);
        self.values
    }
}

fn smooth3(smoother: &Smoother, values: &mut [DVec3]) {
    for axis in 0..3 {
        let mut channel: Vec<f64> = values.iter().map(|v| v[axis]).collect();
        smoother.apply(&mut channel);
        for (v, c) in values.iter_mut().zip(channel) {
            v[axis] = c;
        }
    }
}

/// The rotation whose up is `up` and whose forward (−z) is as close to `forward` as that allows.
fn frame_from(up: DVec3, forward: DVec3) -> DQuat {
    let up = up.normalize_or(DVec3::Y);
    let right = forward.cross(up).normalize_or(up.any_orthonormal_vector());
    DQuat::from_mat3(&DMat3::from_cols(right, up, right.cross(up)))
}

const LIMB_NAMES: [&str; 4] = ["left_arm", "right_arm", "left_leg", "right_leg"];

fn section(
    track: &LiftedTrack,
    run: &[usize],
    rate: f64,
    step: f64,
    limit: f64,
    smooth_hz: f64,
    note: &mut dyn FnMut(&'static str, f64, f64),
) -> Section {
    let body = &track.body;
    let frame = |f: usize| &track.frames[f];
    let (start, end) = (frame(run[0]).time, frame(run[run.len() - 1]).time);
    let count = ((end - start) * rate + 1e-6).floor() as usize + 1;
    let times: Vec<f64> = (0..count).map(|i| start + i as f64 / rate).collect();
    let lambda = lambda_for_cutoff(smooth_hz, rate);
    let dense = 1.5 * step.max(1.0 / rate);
    let torso_channel = |pick: &dyn Fn(&Torso) -> DVec3| {
        let seen: Vec<(f64, DVec3)> = run
            .iter()
            .filter_map(|&f| frame(f).torso.as_ref().map(|t| (frame(f).time, pick(t))))
            .collect();
        resample(&seen, &times, dense, limit).smooth(lambda, Penalty::Second)
    };
    let pelvis = torso_channel(&|t| t.pelvis);
    let turned = |pick: &dyn Fn(&Torso) -> DQuat| -> Vec<DQuat> {
        let up = torso_channel(&|t| pick(t) * DVec3::Y);
        let forward = torso_channel(&|t| pick(t) * DVec3::NEG_Z);
        up.into_iter()
            .zip(forward)
            .map(|(u, f)| frame_from(u, f))
            .collect()
    };
    let (hips, chest, head) = (turned(&|t| t.hips), turned(&|t| t.chest), turned(&|t| t.head));
    let mut torsos: Vec<Torso> = (0..count)
        .map(|i| Torso {
            pelvis: pelvis[i],
            hips: hips[i],
            chest: chest[i],
            head: head[i],
        })
        .collect();

    // Limb directions live in the smoothed pelvis or chest, so a limb that is not seen moves on
    // with the body.
    let mut bones: [Vec<[DVec3; 2]>; 4] = [const { Vec::new() }; 4];
    for (l, limb) in LIMBS.into_iter().enumerate() {
        let host = if limb.leg { &hips } else { &chest };
        let local = |f: usize, world: DVec3| {
            let i = ((frame(f).time - start) * rate).round() as usize;
            host[i.min(count - 1)].inverse() * world
        };
        let mut channels: [Vec<DVec3>; 2] = [const { Vec::new() }; 2];
        for (b, channel) in channels.iter_mut().enumerate() {
            let seen: Vec<(f64, DVec3)> = run
                .iter()
                .filter_map(|&f| frame(f).limbs[l].bones[b].map(|d| (frame(f).time, local(f, d))))
                .collect();
            if b == 1 {
                let ends = [start, end];
                let known = ends[..1]
                    .iter()
                    .copied()
                    .chain(seen.iter().map(|s| s.0))
                    .chain(ends[1..].iter().copied());
                let known: Vec<f64> = known.collect();
                for w in known.windows(2) {
                    note(LIMB_NAMES[l], w[0], w[1]);
                }
            }
            let mut samples = resample(&seen, &times, dense, limit);
            if seen.is_empty() {
                // Never seen: the limb hangs down.
                samples.values.fill(DVec3::NEG_Y);
                samples.weights.fill(1.0);
            }
            *channel = samples.smooth(lambda, Penalty::Second);
        }
        let [upper, lower] = channels;
        bones[l] = upper
            .into_iter()
            .zip(lower)
            .enumerate()
            .map(|(i, (a, b))| [a, b].map(|d| host[i] * d.normalize_or(DVec3::NEG_Y)))
            .collect();
    }
    let contacts = plant(body, &mut torsos, &mut bones, rate);
    let feet = [0, 1].map(|side: usize| foot_turns(&torsos, &bones[2 + side], &contacts[side]));
    let rotations = (0..count)
        .map(|i| {
            let limbs = [0, 1, 2, 3].map(|l: usize| bones[l][i]);
            rotations(body, &torsos[i], limbs, [feet[0][i], feet[1][i]])
        })
        .collect();
    Section {
        start,
        rate,
        pelvis: torsos.iter().map(|t| t.pelvis).collect(),
        rotations,
        contacts,
    }
}

/// The `[first, last]` frames of every run of `true`.
fn spans(labels: &[bool]) -> Vec<[usize; 2]> {
    let mut out: Vec<[usize; 2]> = Vec::new();
    for (i, _) in labels.iter().enumerate().filter(|(_, on)| **on) {
        match out.last_mut() {
            Some(span) if span[1] + 1 == i => span[1] = i,
            _ => out.push([i, i]),
        }
    }
    out
}

/// Finds when each foot stands on the floor, pins it there, and moves pelvis and legs to agree.
fn plant(body: &Body, torsos: &mut [Torso], bones: &mut [Vec<[DVec3; 2]>; 4], rate: f64) -> [Vec<bool>; 2] {
    let count = torsos.len();
    let floor = body.ankle_height();
    let ankle = |torso: &Torso, side: usize, bones: [DVec3; 2]| {
        limb_points(body, LIMBS[2 + side], torso.limb_root(body, true, side), bones)[2]
    };
    let ankles = |torsos: &[Torso], bones: &[Vec<[DVec3; 2]>; 4]| {
        [0, 1].map(|side: usize| -> Vec<DVec3> {
            torsos
                .iter()
                .zip(&bones[2 + side])
                .map(|(t, b)| ankle(t, side, *b))
                .collect()
        })
    };
    let first = ankles(torsos, bones);
    let settings = ContactSettings {
        height_on: CONTACTS.0,
        height_off: CONTACTS.1,
        speed_on: CONTACTS.2,
        speed_off: CONTACTS.3,
        ..ContactSettings::default()
    };
    let shortest = (MIN_CONTACT * rate).ceil() as usize;
    let contacts = [0, 1].map(|side: usize| {
        let path = &first[side];
        let heights: Vec<f32> = path.iter().map(|p| (p.y - floor) as f32).collect();
        let speeds: Vec<f32> = (0..count)
            .map(|i| {
                let (a, b) = (i.saturating_sub(1), (i + 1).min(count - 1));
                ((path[b] - path[a]).length() * rate / (b - a).max(1) as f64) as f32
            })
            .collect();
        let mut labels = label_contacts(&heights, &speeds, false, &settings);
        // Close short lifts first, so that a noisy stance does not fall apart into short contacts.
        let lifted: Vec<bool> = labels.iter().map(|on| !on).collect();
        for [a, b] in spans(&lifted) {
            if a > 0 && b + 1 < count && b + 1 - a < shortest {
                labels[a..=b].fill(true);
            }
        }
        for [a, b] in spans(&labels) {
            if b + 1 - a < shortest {
                labels[a..=b].fill(false);
            }
        }
        labels
    });
    let spans_of = [spans(&contacts[0]), spans(&contacts[1])];
    let weight = |on: &[bool]| -> Vec<f64> { on.iter().map(|&c| f64::from(u8::from(c))).collect() };
    let either: Vec<bool> = contacts[0]
        .iter()
        .zip(&contacts[1])
        .map(|(a, b)| *a || *b)
        .collect();
    let ease = (rate / 30.0).powi(2);
    let body_smoother = Smoother::new(&weight(&either), 6.0 * ease, Penalty::First);
    let pins = |paths: &[Vec<DVec3>; 2]| {
        [0, 1].map(|side: usize| {
            let mut pins: Vec<Option<DVec3>> = vec![None; count];
            for &[a, b] in &spans_of[side] {
                let mut spot = paths[side][a..=b].iter().sum::<DVec3>() / (b + 1 - a) as f64;
                spot.y = floor;
                pins[a..=b].fill(Some(spot));
            }
            pins
        })
    };
    if spans_of.iter().any(|s| !s.is_empty()) {
        for _ in 0..3 {
            let paths = ankles(torsos, bones);
            let pinned = pins(&paths);
            let mut shift: Vec<DVec3> = (0..count)
                .map(|i| {
                    let offsets = [0, 1].map(|s: usize| pinned[s][i].map(|p| p - paths[s][i]));
                    let found = offsets.iter().flatten().count().max(1) as f64;
                    offsets.into_iter().flatten().sum::<DVec3>() / found
                })
                .collect();
            smooth3(&body_smoother, &mut shift);
            for (torso, shift) in torsos.iter_mut().zip(shift) {
                torso.pelvis += shift.clamp_length_max(MAX_SHIFT);
            }
        }
    }
    let paths = ankles(torsos, bones);
    let pinned = pins(&paths);
    for side in 0..2 {
        // In the swing the correction ramps from one step's to the next step's.
        let mut offsets: Vec<DVec3> = (0..count)
            .map(|i| pinned[side][i].map_or(DVec3::ZERO, |p| p - paths[side][i]))
            .collect();
        if !spans_of[side].is_empty() {
            let smoother = Smoother::new(&weight(&contacts[side]), 1e-3, Penalty::First);
            smooth3(&smoother, &mut offsets);
        }
        for i in 0..count {
            let mut target = pinned[side][i].unwrap_or(paths[side][i] + offsets[i]);
            target.y = target.y.max(floor);
            bones[2 + side][i] = reach_with_leg(body, &torsos[i], side, bones[2 + side][i], target);
        }
    }
    contacts
}

/// Bends a leg so that its ankle is at `target`, keeping the plane the knee bends in.
fn reach_with_leg(body: &Body, torso: &Torso, side: usize, bones: [DVec3; 2], target: DVec3) -> [DVec3; 2] {
    let [a, b] = body.limb_lengths(true, side);
    let hip = torso.limb_root(body, true, side);
    let to = target - hip;
    let reach = to.length().clamp((a - b).abs() * 1.01 + 1e-4, (a + b) * 0.9995);
    let along = to.normalize_or(DVec3::NEG_Y);
    // The knee's own side, blended with straight ahead for a leg that is almost straight.
    let knee = bones[0] * a;
    let ahead = torso.hips * DVec3::NEG_Z;
    let out = (knee - along * knee.dot(along)) + ahead.reject_from_normalized(along) * 0.02;
    let out = out.normalize_or(along.any_orthonormal_vector());
    let cos = ((a * a + reach * reach - b * b) / (2.0 * a * reach)).clamp(-1.0, 1.0);
    let upper = along * cos + out * (1.0 - cos * cos).sqrt();
    let lower = (along * reach - upper * a).normalize_or(along);
    [upper, lower]
}

/// The turn of one foot over time: flat and still while planted, following the calf in the swing.
fn foot_turns(torsos: &[Torso], bones: &[[DVec3; 2]], planted: &[bool]) -> Vec<DQuat> {
    let level = |v: DVec3| DVec3::new(v.x, 0.0, v.z);
    let mut heading: Vec<DVec3> = torsos
        .iter()
        .map(|t| level(t.hips * DVec3::NEG_Z).normalize_or(DVec3::NEG_Z))
        .collect();
    let spans = spans(planted);
    for &[a, b] in &spans {
        let mean = heading[a..=b].iter().sum::<DVec3>().normalize_or(heading[a]);
        heading[a..=b].fill(mean);
    }
    let weights: Vec<f64> = planted.iter().map(|&on| if on { 1.0 } else { 0.05 }).collect();
    let own = heading.clone();
    smooth3(&Smoother::new(&weights, 0.5, Penalty::First), &mut heading);
    let mut lift: Vec<f64> = planted.iter().map(|&on| f64::from(u8::from(!on))).collect();
    Smoother::new(&vec![1.0; lift.len()], 2.0, Penalty::First).apply(&mut lift);
    (0..torsos.len())
        .map(|i| {
            if planted[i] {
                return frame_from(DVec3::Y, own[i]);
            }
            let yaw = frame_from(DVec3::Y, heading[i]);
            let calf = DQuat::from_rotation_arc(DVec3::NEG_Y, bones[i][1]);
            // Lift starts at 0 on the planted side, so the foot leaves the floor without a jump.
            DQuat::IDENTITY.slerp(calf, 0.5 * lift[i].clamp(0.0, 1.0)) * yaw
        })
        .collect()
}

/// Object rotations of all joints. A limb bone turns so that it points the right way and so that
/// its elbow or knee bends about the joint's own axis; a straight limb keeps the least twist.
fn rotations(body: &Body, torso: &Torso, limbs: [[DVec3; 2]; 4], feet: [DQuat; 2]) -> [DQuat; joint::COUNT] {
    let mut out = [DQuat::IDENTITY; joint::COUNT];
    let chain = torso.chain();
    for (slot, q) in [joint::HIPS, joint::SPINE, joint::CHEST, joint::NECK, joint::HEAD]
        .into_iter()
        .zip(chain)
    {
        out[slot] = q;
    }
    for (limb, [upper, lower]) in LIMBS.into_iter().zip(limbs) {
        let host = if limb.leg { torso.hips } else { torso.chest };
        let rest = rest_bones(body, limb);
        // The rest axis of the hinge: a knee turns about x, an elbow with the palms down about y.
        let (axis, sign) = match (limb.leg, limb.side) {
            (true, _) => (DVec3::X, -1.0),
            (false, 0) => (DVec3::Y, -1.0),
            (false, _) => (DVec3::Y, 1.0),
        };
        let straight = host * DQuat::from_rotation_arc(rest[0], host.inverse() * upper) * axis;
        let hinge = straight * 0.15 + upper.cross(lower) * sign;
        let turn = |rest: DVec3, now: DVec3| basis(now, hinge) * basis(rest, axis).inverse();
        let [a, b, c] = limb_joints(limb.leg, limb.side);
        out[a] = turn(rest[0], upper);
        out[b] = turn(rest[1], lower);
        out[c] = if limb.leg { feet[limb.side] } else { out[b] };
        if limb.leg {
            out[joint::LEGS[limb.side][3]] = feet[limb.side];
        }
    }
    out
}

/// The rotation whose x axis is `along` and whose y axis is as close to `side` as that allows.
fn basis(along: DVec3, side: DVec3) -> DQuat {
    let x = along.normalize_or(DVec3::X);
    let z = x.cross(side).normalize_or(x.any_orthonormal_vector());
    DQuat::from_mat3(&DMat3::from_cols(x, z.cross(x), z))
}
