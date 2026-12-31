// SPDX-License-Identifier: MPL-2.0
//! The torso fit: where the pelvis, chest and head are and how they are turned, from the shoulder,
//! hip and face points of one frame.
//!
//! A frame's pose minimizes the distance between the projected rest points and the observed ones,
//! with weak priors on how far the spine and neck bend (Levenberg-Marquardt). Four nearly flat
//! torso points often allow two poses, one the mirror of the other in depth, so each frame is
//! solved from several headings and keeps its distinct minima; the path over all frames picks one
//! of them per frame. The face points decide between front and back.

use regia_core::glam::{DQuat, DVec3};

use super::body::{Body, joint};
use super::linalg::{cheapest_path, solve_spd};
use super::source::{Camera, Joint2, KEYPOINTS, PersonKeypoints};

/// How far an observed point may be off, meters at the body's depth.
const POINT_SIGMA: f64 = 0.015;
/// The same for face points, whose place on the head varies between people.
const FACE_SIGMA: f64 = 0.03;
/// Typical bend of the spine and of the neck, radians.
const BEND_SIGMA: f64 = 0.25;
const NECK_SIGMA: f64 = 0.45;
/// Typical lean of the torso away from the camera's vertical, radians. Wide: people bend and lie.
const LEAN_SIGMA: f64 = 1.2;
/// Typical speed and turn rate between frames, m/s and rad/s.
const SPEED_SIGMA: f64 = 2.5;
const TURN_SIGMA: f64 = 4.0;

const PARAMS: usize = 12;
const STARTS: usize = 8;
const MAX_CHOICES: usize = 4;

/// A torso in camera space (later: in the world).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Torso {
    /// The point between the hip joints, meters.
    pub pelvis: DVec3,
    /// Rotation of the pelvis from rest.
    pub hips: DQuat,
    /// Rotation of the chest from rest.
    pub chest: DQuat,
    /// Rotation of the head from rest.
    pub head: DQuat,
}

impl Torso {
    /// Rotations of hips, spine, chest, neck and head: half of a bend sits in each of its joints.
    #[must_use]
    pub fn chain(&self) -> [DQuat; 5] {
        let spine = self.hips.slerp(near(self.hips, self.chest), 0.5);
        let neck = self.chest.slerp(near(self.chest, self.head), 0.5);
        [self.hips, spine, self.chest, neck, self.head]
    }

    /// Positions of the torso joints: spine, chest, neck, head.
    #[must_use]
    pub fn joints(&self, body: &Body) -> [DVec3; 4] {
        let [hips, spine, chest, neck, _] = self.chain();
        let p = &body.rest;
        let at_spine = self.pelvis + hips * (p[joint::SPINE] - body.pelvis());
        let at_chest = at_spine + spine * (p[joint::CHEST] - p[joint::SPINE]);
        let at_neck = at_chest + chest * (p[joint::NECK] - p[joint::CHEST]);
        let at_head = at_neck + neck * (p[joint::HEAD] - p[joint::NECK]);
        [at_spine, at_chest, at_neck, at_head]
    }

    /// Where a limb starts: the shoulder or hip joint.
    #[must_use]
    pub fn limb_root(&self, body: &Body, leg: bool, side: usize) -> DVec3 {
        if leg {
            self.pelvis + self.hips * (body.rest[joint::LEGS[side][0]] - body.pelvis())
        } else {
            self.joints(body)[1] + self.chest * (body.rest[joint::ARMS[side][0]] - body.rest[joint::CHEST])
        }
    }

    /// The nine observed torso and head points.
    fn points(&self, body: &Body) -> [DVec3; 9] {
        let [_, chest, _, head] = self.joints(body);
        let mut out = [DVec3::ZERO; 9];
        for (slot, offset) in out.iter_mut().zip(&body.face) {
            *slot = head + self.head * *offset;
        }
        for side in 0..2 {
            out[5 + side] = chest + self.chest * (body.rest[joint::ARMS[side][0]] - body.rest[joint::CHEST]);
            out[7 + side] = self.pelvis + self.hips * (body.rest[joint::LEGS[side][0]] - body.pelvis());
        }
        out
    }

    /// This torso seen from another space.
    pub(crate) fn turned(&self, turn: DQuat) -> Self {
        Self {
            pelvis: turn * self.pelvis,
            hips: turn * self.hips,
            chest: turn * self.chest,
            head: turn * self.head,
        }
    }
}

/// `b` with the sign that makes it the short way from `a`.
pub(crate) fn near(a: DQuat, b: DQuat) -> DQuat {
    if a.dot(b) < 0.0 { -b } else { b }
}

/// The keypoint behind each of the nine [`Torso::points`].
const OBSERVED: [Joint2; 9] = [
    Joint2::Nose,
    Joint2::LeftEye,
    Joint2::RightEye,
    Joint2::LeftEar,
    Joint2::RightEar,
    Joint2::LeftShoulder,
    Joint2::RightShoulder,
    Joint2::LeftHip,
    Joint2::RightHip,
];

/// What the solver moves: the pose, with bends as rotation vectors.
#[derive(Clone, Copy)]
struct State {
    pelvis: DVec3,
    hips: DQuat,
    bend: DVec3,
    neck: DVec3,
}

impl State {
    fn torso(&self) -> Torso {
        let chest = self.hips * DQuat::from_scaled_axis(self.bend);
        Torso {
            pelvis: self.pelvis,
            hips: self.hips,
            chest,
            head: chest * DQuat::from_scaled_axis(self.neck),
        }
    }

    fn moved(&self, step: &[f64; PARAMS]) -> Self {
        let v = |i: usize| DVec3::new(step[i], step[i + 1], step[i + 2]);
        Self {
            pelvis: self.pelvis + v(0),
            hips: (DQuat::from_scaled_axis(v(3)) * self.hips).normalize(),
            bend: self.bend + v(6),
            neck: self.neck + v(9),
        }
    }
}

const RESIDUALS: usize = 18 + 6 + 1;

struct Problem<'a> {
    body: &'a Body,
    camera: Camera,
    /// Observed pixel and weight (residual units per pixel) of each point.
    points: [([f64; 2], f64); 9],
}

impl Problem<'_> {
    fn residuals(&self, state: &State) -> [f64; RESIDUALS] {
        let torso = state.torso();
        let mut out = [0.0; RESIDUALS];
        for (i, (p, (seen, weight))) in torso.points(self.body).into_iter().zip(self.points).enumerate() {
            let at = self.camera.project(p);
            out[2 * i] = (at[0] - seen[0]) * weight;
            out[2 * i + 1] = (at[1] - seen[1]) * weight;
        }
        for k in 0..3 {
            out[18 + k] = state.bend[k] / BEND_SIGMA;
            out[21 + k] = state.neck[k] / NECK_SIGMA;
        }
        out[24] = (state.hips * DVec3::Y).angle_between(DVec3::Y) / LEAN_SIGMA;
        out
    }

    fn solve(&self, start: State) -> (State, f64) {
        let cost = |r: &[f64; RESIDUALS]| r.iter().map(|v| v * v).sum::<f64>();
        let mut state = start;
        let mut r = self.residuals(&state);
        let mut best = cost(&r);
        let mut damping = 1e-2;
        for _ in 0..40 {
            let mut jacobian = [[0.0; PARAMS]; RESIDUALS];
            for k in 0..PARAMS {
                const STEP: f64 = 1e-6;
                let mut step = [0.0; PARAMS];
                step[k] = STEP;
                let ahead = self.residuals(&state.moved(&step));
                step[k] = -STEP;
                let behind = self.residuals(&state.moved(&step));
                for (row, (a, b)) in jacobian.iter_mut().zip(ahead.iter().zip(&behind)) {
                    row[k] = (a - b) / (2.0 * STEP);
                }
            }
            let mut normal = [0.0; PARAMS * PARAMS];
            let mut gradient = [0.0; PARAMS];
            for (row, value) in jacobian.iter().zip(&r) {
                for i in 0..PARAMS {
                    gradient[i] -= row[i] * value;
                    for j in 0..PARAMS {
                        normal[i * PARAMS + j] += row[i] * row[j];
                    }
                }
            }
            let mut improved = false;
            for _ in 0..6 {
                let mut a = normal;
                for i in 0..PARAMS {
                    a[i * PARAMS + i] += damping * (normal[i * PARAMS + i] + 1e-6);
                }
                let mut step = gradient;
                if solve_spd(&mut a, &mut step) {
                    let next = state.moved(&step);
                    let next_r = self.residuals(&next);
                    let next_cost = cost(&next_r);
                    if next_cost < best {
                        improved = best - next_cost > 1e-10 * best.max(1e-12);
                        (state, r, best) = (next, next_r, next_cost);
                        damping = (damping * 0.2).max(1e-9);
                        break;
                    }
                }
                damping = (damping * 6.0).min(1e8);
            }
            if !improved {
                break;
            }
        }
        (state, best)
    }
}

/// One possible torso of a frame.
#[derive(Clone, Copy, Debug)]
pub(crate) struct TorsoChoice {
    pub(crate) torso: Torso,
    pub(crate) cost: f64,
}

/// The distinct torso poses that fit one person, best first; empty when fewer than three of the
/// shoulders and hips were seen.
pub(crate) fn torso_choices(
    body: &Body,
    camera: Camera,
    person: &PersonKeypoints,
    min_confidence: f64,
) -> Vec<TorsoChoice> {
    let seen = |j: Joint2| {
        let p = person.points[j as usize];
        (p.confidence >= min_confidence).then_some(p)
    };
    let corners = [
        Joint2::LeftShoulder,
        Joint2::RightShoulder,
        Joint2::LeftHip,
        Joint2::RightHip,
    ]
    .map(seen);
    if corners.iter().flatten().count() < 3 {
        return Vec::new();
    }
    // First distance: the farthest-apart pair of torso corners, in pixels, against its rest length.
    let rest = [
        joint::ARMS[0][0],
        joint::ARMS[1][0],
        joint::LEGS[0][0],
        joint::LEGS[1][0],
    ]
    .map(|i| body.rest[i]);
    let mut depth = f64::INFINITY;
    for i in 0..4 {
        for j in 0..i {
            if let (Some(a), Some(b)) = (corners[i], corners[j]) {
                let pixels = (a.x - b.x).hypot(a.y - b.y).max(1e-3);
                depth = depth.min(camera.focal * (rest[i] - rest[j]).length() / pixels);
            }
        }
    }
    let depth = depth.clamp(0.3, 500.0);
    let mut points = [([0.0; 2], 0.0); 9];
    for (slot, j) in points.iter_mut().zip(OBSERVED) {
        if let Some(p) = seen(j) {
            let sigma = if (j as usize) < 5 { FACE_SIGMA } else { POINT_SIGMA };
            *slot = ([p.x, p.y], p.confidence * depth / (camera.focal * sigma));
        }
    }
    let problem = Problem { body, camera, points };
    let found: Vec<_> = corners.iter().flatten().collect();
    let count = found.len() as f64;
    let middle = [
        found.iter().map(|p| p.x).sum::<f64>() / count,
        found.iter().map(|p| p.y).sum::<f64>() / count,
    ];
    let ray = camera.ray(middle[0], middle[1]);
    let center = ray * (depth / -ray.z);
    let half = DVec3::Y * (rest[0].y - rest[2].y) * 0.5;
    let mut choices: Vec<TorsoChoice> = Vec::new();
    for k in 0..STARTS {
        let turn = std::f64::consts::TAU * k as f64 / STARTS as f64;
        let (state, cost) = problem.solve(State {
            pelvis: center - half,
            hips: DQuat::from_rotation_y(turn),
            bend: DVec3::ZERO,
            neck: DVec3::ZERO,
        });
        let torso = state.torso();
        if !(cost.is_finite() && torso.pelvis.is_finite() && torso.pelvis.z < -0.1) {
            continue;
        }
        let same = choices
            .iter_mut()
            .find(|c| c.torso.hips.angle_between(near(c.torso.hips, torso.hips)) < 0.15);
        match same {
            Some(c) if cost < c.cost => *c = TorsoChoice { torso, cost },
            Some(_) => {}
            None => choices.push(TorsoChoice { torso, cost }),
        }
    }
    choices.sort_by(|a, b| a.cost.total_cmp(&b.cost));
    choices.truncate(MAX_CHOICES);
    choices
}

/// Picks one torso per frame: the cheapest path over the frames that have any, by fit and by how
/// far the body would have to move and turn in between.
pub(crate) fn torso_path(times: &[f64], choices: &[Vec<TorsoChoice>]) -> Vec<Option<Torso>> {
    let present: Vec<usize> = (0..choices.len()).filter(|&i| !choices[i].is_empty()).collect();
    let unary: Vec<Vec<f64>> = present
        .iter()
        .map(|&i| choices[i].iter().map(|c| c.cost).collect())
        .collect();
    let path = cheapest_path(&unary, |t, i, j| {
        let (before, now) = (present[t - 1], present[t]);
        let dt = (times[now] - times[before]).max(1e-3);
        let (a, b) = (&choices[before][i].torso, &choices[now][j].torso);
        let moved = (a.pelvis - b.pelvis).length() / (SPEED_SIGMA * dt);
        let turned = a.hips.angle_between(near(a.hips, b.hips)) / (TURN_SIGMA * dt);
        moved * moved + turned * turned
    });
    let mut out = vec![None; choices.len()];
    for (&i, k) in present.iter().zip(path) {
        out[i] = choices[i].get(k).map(|c| c.torso);
    }
    out
}

/// Pixel distance between the fitted and the seen torso points, root mean square.
pub(crate) fn torso_error(
    body: &Body,
    camera: Camera,
    person: &PersonKeypoints,
    torso: &Torso,
    min_confidence: f64,
) -> Option<f64> {
    let (mut sum, mut count) = (0.0, 0.0);
    for (p, j) in torso.points(body).into_iter().zip(OBSERVED) {
        let seen = person.points[j as usize];
        if (j as usize) >= 5 && (j as usize) < KEYPOINTS && seen.confidence >= min_confidence {
            let at = camera.project(p);
            sum += (at[0] - seen.x).powi(2) + (at[1] - seen.y).powi(2);
            count += 1.0;
        }
    }
    (count > 0.0).then(|| (sum / count).sqrt())
}
