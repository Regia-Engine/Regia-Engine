// SPDX-License-Identifier: MPL-2.0
//! Arms and legs: from two seen points and known bone lengths to two bone directions.
//!
//! A bone of known length that starts at a known point ends where the camera ray through its seen
//! end meets a sphere, which happens at two depths. Two bones give up to four poses per frame. The
//! cheapest path over all frames chooses between them by how a knee or elbow bends, how far a hip
//! or shoulder turns, how fast the limb would move, and whether a foot goes through the ground.

use regia_core::glam::DVec3;

use super::body::{Body, limb_joints};
use super::linalg::cheapest_path;
use super::source::{Camera, Joint2, Keypoint2, PersonKeypoints};
use super::torso::Torso;

/// How far a ray may pass a bone's reach, meters.
const MISS_SIGMA: f64 = 0.03;
/// Turn rate of a limb bone, rad/s.
const LIMB_TURN_SIGMA: f64 = 7.0;
/// How far below the ground an ankle may come out, meters.
const GROUND_SIGMA: f64 = 0.03;
/// Speed at which an ankle half counts as moving, m/s, and the cost of moving.
const PLANT_SPEED: f64 = 0.4;
const PLANT_COST: f64 = 1.0;

/// The bones of one limb at one frame: unit directions of the upper and the lower bone.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LimbPose {
    /// Upper arm and forearm, or thigh and calf; `None` where the end point was not seen.
    pub bones: [Option<DVec3>; 2],
    /// Confidence of each bone's end point.
    pub confidence: [f64; 2],
}

/// The ground in the space of the lift: the unit up direction and its height along it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Ground {
    /// Unit up direction.
    pub up: DVec3,
    /// `up · p` of every ground point.
    pub height: f64,
}

/// A limb to solve.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Limb {
    pub(crate) leg: bool,
    pub(crate) side: usize,
}

/// Left arm, right arm, left leg, right leg.
pub(crate) const LIMBS: [Limb; 4] = [
    Limb { leg: false, side: 0 },
    Limb { leg: false, side: 1 },
    Limb { leg: true, side: 0 },
    Limb { leg: true, side: 1 },
];

impl Limb {
    /// The keypoints at the end of the upper and the lower bone.
    pub(crate) fn seen(self, person: &PersonKeypoints) -> [Keypoint2; 2] {
        let first = if self.leg {
            Joint2::LeftKnee
        } else {
            Joint2::LeftElbow
        } as usize
            + self.side;
        [person.points[first], person.points[first + 2]]
    }
}

struct Choice {
    bones: [DVec3; 2],
    /// The limb's end point.
    end: DVec3,
    cost: f64,
}

/// Where a ray from the camera meets the sphere around `from`: the two directions from `from`, or
/// the closest one, and by how much the ray misses.
fn reach(ray: DVec3, from: DVec3, length: f64) -> ([DVec3; 2], f64) {
    let along = ray.dot(from);
    let foot = ray * along - from;
    let miss2 = foot.length_squared();
    let inside = length * length - miss2;
    if inside <= 0.0 {
        let d = foot.normalize_or(DVec3::NEG_Y);
        return ([d, d], miss2.sqrt() - length);
    }
    let half = ray * inside.sqrt();
    ([(foot - half) / length, (foot + half) / length], 0.0)
}

fn square_over(value: f64, limit: f64, sigma: f64) -> f64 {
    ((value - limit).max(0.0) / sigma).powi(2)
}

/// What a pose of this limb costs on its own: ranges of the hip or shoulder and of the hinge.
fn anatomy(limb: Limb, torso: &Torso, bones: [DVec3; 2]) -> f64 {
    let frame = if limb.leg { torso.hips } else { torso.chest };
    let [upper, lower] = bones.map(|b| frame.inverse() * b);
    let outward = if limb.side == 0 { DVec3::NEG_X } else { DVec3::X };
    let forward = DVec3::NEG_Z;
    if limb.leg {
        // The knee turns about the axis to the performer's right; positive bends the calf back.
        let bend = upper.cross(lower);
        let flex = -bend.x;
        let twist = (bend.y * bend.y + bend.z * bend.z).sqrt();
        square_over(-flex, 0.0, 0.08)
            + (twist / 0.35).powi(2)
            + square_over(-upper.dot(lower), 0.8, 0.1)
            + square_over(-upper.dot(forward), 0.5, 0.15)
            + square_over(upper.y, 0.6, 0.15)
            + (upper.dot(outward) / 0.45).powi(2)
            + square_over(-upper.dot(outward), 0.2, 0.15)
    } else {
        // An elbow points back, down or out, not forward: that is the side away from the hand.
        let elbow = (upper - lower) * 0.5;
        square_over(elbow.dot(forward), 0.0, 0.25)
            + square_over(-upper.dot(lower), 0.85, 0.1)
            + square_over(-upper.dot(forward), 0.6, 0.12)
            + square_over(-upper.dot(outward), 0.45, 0.12)
            + 0.1 * (1.0 - upper.dot(outward).max(-upper.y)).powi(2)
    }
}

/// Solves one limb over all frames.
#[allow(clippy::too_many_arguments)]
pub(crate) fn lift_limb(
    limb: Limb,
    body: &Body,
    camera: Camera,
    times: &[f64],
    people: &[Option<&PersonKeypoints>],
    torsos: &[Option<Torso>],
    ground: Option<Ground>,
    min_confidence: f64,
) -> Vec<LimbPose> {
    let mut out = vec![LimbPose::default(); times.len()];
    let lengths = body.limb_lengths(limb.leg, limb.side);
    let mut frames: Vec<usize> = Vec::new();
    let mut layers: Vec<Vec<Choice>> = Vec::new();
    for (f, (person, torso)) in people.iter().zip(torsos).enumerate() {
        let (Some(person), Some(torso)) = (person, torso) else {
            continue;
        };
        let [a, b] = limb.seen(person);
        if a.confidence < min_confidence {
            continue;
        }
        let lower_seen = b.confidence >= min_confidence;
        out[f].confidence = [a.confidence, if lower_seen { b.confidence } else { 0.0 }];
        let start = torso.limb_root(body, limb.leg, limb.side);
        let (uppers, miss) = reach(camera.ray(a.x, a.y), start, lengths[0]);
        let mut layer = Vec::with_capacity(4);
        for upper in uppers {
            let joint = start + upper * lengths[0];
            let (lowers, lower_miss) = if lower_seen {
                reach(camera.ray(b.x, b.y), joint, lengths[1])
            } else {
                ([upper; 2], 0.0)
            };
            for lower in lowers {
                let end = joint + lower * lengths[1];
                let mut cost = anatomy(limb, torso, [upper, lower])
                    + (miss / MISS_SIGMA).powi(2).min(9.0)
                    + (lower_miss / MISS_SIGMA).powi(2).min(9.0);
                if let (Some(g), true) = (ground, limb.leg && lower_seen) {
                    let low = g.height + body.ankle_height() - g.up.dot(end);
                    cost += square_over(low, 0.0, GROUND_SIGMA).min(25.0);
                }
                layer.push(Choice {
                    bones: [upper, lower],
                    end,
                    cost,
                });
            }
        }
        frames.push(f);
        layers.push(layer);
    }
    let unary: Vec<Vec<f64>> = layers
        .iter()
        .map(|l| l.iter().map(|c| c.cost).collect())
        .collect();
    let path = cheapest_path(&unary, |t, i, j| {
        let (a, b) = (&layers[t - 1][i], &layers[t][j]);
        let dt = (times[frames[t]] - times[frames[t - 1]]).max(1e-3);
        let turned: f64 = (0..2)
            .map(|k| ((a.bones[k] - b.bones[k]).length() / (LIMB_TURN_SIGMA * dt)).powi(2))
            .sum();
        // A saturating cost: a foot that can be read as standing still is, one that cannot be is
        // not held back.
        let speed2 = ((a.end - b.end).length() / dt).powi(2);
        let moving = if limb.leg {
            PLANT_COST * speed2 / (speed2 + PLANT_SPEED * PLANT_SPEED)
        } else {
            0.0
        };
        turned + moving
    });
    for ((&f, layer), k) in frames.iter().zip(&layers).zip(path) {
        let Some(choice) = layer.get(k) else { continue };
        out[f].bones[0] = Some(choice.bones[0]);
        out[f].bones[1] = (out[f].confidence[1] > 0.0).then_some(choice.bones[1]);
    }
    out
}

/// Lengthens a limb whose rays keep passing outside its reach: a performer whose limbs are longer
/// than average for the stated height. At most 20 %.
pub(crate) fn fit_limb_lengths(
    body: &mut Body,
    leg: bool,
    camera: Camera,
    people: &[Option<&PersonKeypoints>],
    torsos: &[Option<Torso>],
    min_confidence: f64,
) {
    let mut lengths = body.limb_lengths(leg, 0);
    for bone in 0..2 {
        let mut spans: Vec<f64> = Vec::new();
        for (person, torso) in people.iter().zip(torsos) {
            let (Some(person), Some(torso)) = (person, torso) else {
                continue;
            };
            for side in 0..2 {
                let limb = Limb { leg, side };
                let [a, b] = limb.seen(person);
                if a.confidence < min_confidence || (bone == 1 && b.confidence < min_confidence) {
                    continue;
                }
                let start = torso.limb_root(body, leg, side);
                let gap = |from: DVec3, p: Keypoint2| {
                    let ray = camera.ray(p.x, p.y);
                    (ray * ray.dot(from) - from).length()
                };
                spans.push(if bone == 0 {
                    gap(start, a)
                } else {
                    let (uppers, _) = reach(camera.ray(a.x, a.y), start, lengths[0]);
                    uppers
                        .into_iter()
                        .map(|u| gap(start + u * lengths[0], b))
                        .fold(f64::INFINITY, f64::min)
                });
            }
        }
        if spans.len() < 10 {
            continue;
        }
        spans.sort_by(f64::total_cmp);
        let long = spans[(spans.len() - 1) * 95 / 100];
        lengths[bone] = long.clamp(lengths[bone], lengths[bone] * 1.2);
    }
    if lengths != body.limb_lengths(leg, 0) {
        body.set_limb_lengths(leg, lengths);
    }
}

/// The three joint positions of a limb.
pub(crate) fn limb_points(body: &Body, limb: Limb, start: DVec3, bones: [DVec3; 2]) -> [DVec3; 3] {
    let [a, b] = body.limb_lengths(limb.leg, limb.side);
    let mid = start + bones[0] * a;
    [start, mid, mid + bones[1] * b]
}

/// Rest directions of a limb's two bones.
pub(crate) fn rest_bones(body: &Body, limb: Limb) -> [DVec3; 2] {
    let [a, b, c] = limb_joints(limb.leg, limb.side).map(|i| body.rest[i]);
    [
        (b - a).normalize_or(DVec3::NEG_Y),
        (c - b).normalize_or(DVec3::NEG_Y),
    ]
}
