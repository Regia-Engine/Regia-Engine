// SPDX-License-Identifier: MPL-2.0
//! The network lifter: a small residual network from 17 keypoints to 17 joint positions.
//!
//! After Martinez et al. 2017 (a simple baseline for 3D human pose estimation): one frame at a
//! time, fully connected, rectified, with residual blocks of two layers. The layers are fixed and
//! written out here; there is no inference library behind it. `tools/mocap_lift_train.py` trains the
//! weights on synthetic skeletons only and writes the file this module reads.
//!
//! Input: the camera is turned so that the middle of the shoulders and hips lies straight ahead;
//! each point is then `(x, y, confidence)` with `x` right and `y` up on the plane at distance 1,
//! less that middle, over the root mean square distance of the shoulders and hips from it. A point
//! that was not seen is all 0. Output: joint positions from the middle of the hips, in body
//! heights, in the turned camera's space. The body's place in the world follows from the bone
//! lengths by least squares over the image points.

use regia_core::glam::{DMat3, DQuat, DVec3};

use super::body::Body;
use super::limbs::LimbPose;
use super::linalg::solve_spd;
use super::source::{Camera, Joint2, KEYPOINTS, PersonKeypoints};
use super::torso::Torso;
use super::{MocapError, Watch};

/// The first bytes of a weight file (`docs/formats/mocap-lifter.md`).
pub const MAGIC: [u8; 4] = *b"RGML";
/// The file version written and read.
pub const LIFT_NET_VERSION: u32 = 1;
/// The widest network and the most residual blocks a file may state.
pub const MAX_WIDTH: u32 = 1024;
/// See [`MAX_WIDTH`].
pub const MAX_BLOCKS: u32 = 8;
const VALUES: usize = KEYPOINTS * 3;

/// A fully connected layer, row major.
#[derive(Clone, Debug, PartialEq)]
struct Layer {
    inputs: usize,
    weights: Vec<f32>,
    bias: Vec<f32>,
}

impl Layer {
    fn apply(&self, input: &[f32]) -> Vec<f32> {
        self.weights
            .chunks_exact(self.inputs)
            .zip(&self.bias)
            .map(|(row, bias)| row.iter().zip(input).fold(*bias, |sum, (w, x)| sum + w * x))
            .collect()
    }
}

/// The network with its weights.
#[derive(Clone, Debug, PartialEq)]
pub struct LiftNet {
    first: Layer,
    blocks: Vec<[Layer; 2]>,
    last: Layer,
}

impl LiftNet {
    /// A network of the given size whose weights are all 0, held to [`MAX_WIDTH`] and [`MAX_BLOCKS`].
    #[must_use]
    pub fn zeros(width: u32, blocks: u32) -> Self {
        let width = width.clamp(1, MAX_WIDTH) as usize;
        let layer = |inputs: usize, outputs: usize| Layer {
            inputs,
            weights: vec![0.0; inputs * outputs],
            bias: vec![0.0; outputs],
        };
        Self {
            first: layer(VALUES, width),
            blocks: (0..blocks.min(MAX_BLOCKS))
                .map(|_| [layer(width, width), layer(width, width)])
                .collect(),
            last: layer(width, VALUES),
        }
    }

    /// Reads a weight file: [`MAGIC`], then [`LIFT_NET_VERSION`], width and block count as
    /// little-endian `u32`, then per layer its weights and its bias as little-endian `f32`: input
    /// layer, blocks, output layer.
    ///
    /// # Errors
    ///
    /// [`MocapError::Weights`] when the header, the length or a value is not as described.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, MocapError> {
        let bad = |why: String| MocapError::Weights(format!("lifter weights: {why}"));
        let rest = bytes
            .strip_prefix(&MAGIC)
            .ok_or_else(|| bad("this is not a lifter weight file".into()))?;
        let (header, body) = rest
            .split_first_chunk::<12>()
            .ok_or_else(|| bad("the header is cut off".into()))?;
        let word =
            |at: usize| u32::from_le_bytes([header[at], header[at + 1], header[at + 2], header[at + 3]]);
        let (version, width, blocks) = (word(0), word(4), word(8));
        if version != LIFT_NET_VERSION {
            return Err(bad(format!(
                "file version {version} is not supported (this build reads {LIFT_NET_VERSION})"
            )));
        }
        if !(1..=MAX_WIDTH).contains(&width) || blocks > MAX_BLOCKS {
            return Err(bad(format!(
                "width {width} or block count {blocks} is out of range"
            )));
        }
        let (width, blocks) = (width as usize, blocks as usize);
        let layer = |inputs: usize, outputs: usize| (inputs + 1) * outputs;
        let expected = 4 * (layer(VALUES, width) + 2 * blocks * layer(width, width) + layer(width, VALUES));
        if body.len() != expected {
            return Err(bad(format!("{} weight bytes, expected {expected}", body.len())));
        }
        let (values, _) = body.as_chunks::<4>();
        let values: Vec<f32> = values.iter().map(|b| f32::from_le_bytes(*b)).collect();
        if let Some(at) = values.iter().position(|v| !v.is_finite()) {
            return Err(bad(format!("value {at} is not finite")));
        }
        let mut at = 0;
        let mut take = |inputs: usize, outputs: usize| {
            let (w, b) = (at + inputs * outputs, at + (inputs + 1) * outputs);
            let layer = Layer {
                inputs,
                weights: values[at..w].to_vec(),
                bias: values[w..b].to_vec(),
            };
            at = b;
            layer
        };
        Ok(Self {
            first: take(VALUES, width),
            blocks: (0..blocks)
                .map(|_| [take(width, width), take(width, width)])
                .collect(),
            last: take(width, VALUES),
        })
    }

    /// The file bytes [`Self::from_bytes`] reads.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = MAGIC.to_vec();
        out.extend(LIFT_NET_VERSION.to_le_bytes());
        out.extend((self.first.bias.len() as u32).to_le_bytes());
        out.extend((self.blocks.len() as u32).to_le_bytes());
        let layers = std::iter::once(&self.first)
            .chain(self.blocks.iter().flatten())
            .chain(std::iter::once(&self.last));
        for value in layers.flat_map(|l| l.weights.iter().chain(&l.bias)) {
            out.extend(value.to_le_bytes());
        }
        out
    }

    /// Runs the network on one prepared input.
    #[must_use]
    pub fn run(&self, input: &[f32; VALUES]) -> [f32; VALUES] {
        let rectified = |mut v: Vec<f32>| {
            for x in &mut v {
                *x = x.max(0.0);
            }
            v
        };
        let mut state = rectified(self.first.apply(input));
        for [a, b] in &self.blocks {
            let change = rectified(b.apply(&rectified(a.apply(&state))));
            for (s, c) in state.iter_mut().zip(change) {
                *s += c;
            }
        }
        let mut out = [0.0; VALUES];
        for (slot, v) in out.iter_mut().zip(self.last.apply(&state)) {
            *slot = v;
        }
        out
    }

    /// Lifts every frame.
    #[allow(clippy::type_complexity)]
    pub(crate) fn lift(
        &self,
        body: &Body,
        camera: Camera,
        people: &[Option<&PersonKeypoints>],
        min_confidence: f64,
        watch: Watch<'_>,
    ) -> Result<(Vec<Option<Torso>>, [Vec<LimbPose>; 4]), MocapError> {
        let mut torsos = vec![None; people.len()];
        let mut limbs = [0; 4].map(|_: u8| vec![LimbPose::default(); people.len()]);
        for (f, person) in people.iter().enumerate() {
            watch.check()?;
            let Some(person) = person else { continue };
            let Some(prepared) = Prepared::new(camera, person, min_confidence) else {
                continue;
            };
            let out = self.run(&prepared.input);
            let joints = prepared.joints(body, &out);
            let Some(joints) = joints else { continue };
            let seen = |j: usize| {
                let c = person.points[j].confidence;
                if c >= min_confidence { c } else { 0.0 }
            };
            torsos[f] = Some(torso_of(&joints));
            // Shoulders, elbows, wrists are 5..=10 and hips, knees, ankles 11..=16, left first.
            for (l, first) in [5, 6, 11, 12].into_iter().enumerate() {
                let [a, b, c] = [first, first + 2, first + 4].map(|j| joints[j]);
                let confidence = [seen(first + 2), seen(first + 4)];
                let bone =
                    |from: DVec3, to: DVec3, c: f64| (c > 0.0).then(|| (to - from).try_normalize()).flatten();
                limbs[l][f] = LimbPose {
                    bones: [bone(a, b, confidence[0]), bone(b, c, confidence[1])],
                    confidence,
                };
            }
        }
        Ok((torsos, limbs))
    }
}

/// The byte layout of a weight file, for `cargo xtask check-formats`.
#[must_use]
pub fn lift_net_schema_fingerprint() -> String {
    format!(
        "magic RGML; u32le version, width 1..={MAX_WIDTH}, blocks 0..={MAX_BLOCKS}; f32le finite; \
         layers {VALUES}>width, blocks*2 width>width, width>{VALUES}; each layer: weights row major by output, bias"
    )
}

/// Older weight-file versions that still load: none.
#[must_use]
pub fn lift_net_migration_sources() -> Vec<u32> {
    Vec::new()
}

/// One person made ready for the network.
struct Prepared {
    input: [f32; VALUES],
    /// From the turned camera's space to the camera's.
    turn: DQuat,
    /// The seen points on the plane at distance 1 of the turned camera, with confidence.
    plane: [[f64; 3]; KEYPOINTS],
}

const CORNERS: [Joint2; 4] = [
    Joint2::LeftShoulder,
    Joint2::RightShoulder,
    Joint2::LeftHip,
    Joint2::RightHip,
];

impl Prepared {
    fn new(camera: Camera, person: &PersonKeypoints, min_confidence: f64) -> Option<Self> {
        let mut middle = DVec3::ZERO;
        for j in CORNERS {
            let p = person.points[j as usize];
            if p.confidence < min_confidence {
                return None;
            }
            middle += camera.ray(p.x, p.y);
        }
        let turn = DQuat::from_rotation_arc(DVec3::NEG_Z, middle.try_normalize()?);
        let mut plane = [[0.0; 3]; KEYPOINTS];
        for (slot, p) in plane.iter_mut().zip(&person.points) {
            let ray = turn.inverse() * camera.ray(p.x, p.y);
            if p.confidence >= min_confidence && ray.z < -0.05 {
                *slot = [ray.x / -ray.z, ray.y / -ray.z, p.confidence];
            }
        }
        let corner = |axis: usize| CORNERS.map(|j| plane[j as usize][axis]);
        let mean = [0, 1].map(|axis| corner(axis).iter().sum::<f64>() / 4.0);
        let spread = [0, 1]
            .map(|axis| corner(axis).iter().map(|v| (v - mean[axis]).powi(2)).sum::<f64>() / 4.0)
            .iter()
            .sum::<f64>()
            .sqrt();
        if spread < 1e-6 {
            return None;
        }
        let mut input = [0.0; VALUES];
        let (slots, _) = input.as_chunks_mut::<3>();
        for (slot, p) in slots.iter_mut().zip(&plane) {
            if p[2] > 0.0 {
                *slot = [
                    ((p[0] - mean[0]) / spread) as f32,
                    ((p[1] - mean[1]) / spread) as f32,
                    p[2] as f32,
                ];
            }
        }
        Some(Self { input, turn, plane })
    }

    /// The joints in camera space: the network's shape at the body's size, moved to where it
    /// projects closest to the seen points.
    fn joints(&self, body: &Body, out: &[f32; VALUES]) -> Option<[DVec3; KEYPOINTS]> {
        let (values, _) = out.as_chunks::<3>();
        let mut shape = [DVec3::ZERO; KEYPOINTS];
        for (p, v) in shape.iter_mut().zip(values) {
            *p = DVec3::new(f64::from(v[0]), f64::from(v[1]), f64::from(v[2]));
        }
        // The body's own size comes from its torso, whatever unit the network learned.
        let middle = |a: Joint2, b: Joint2| (shape[a as usize] + shape[b as usize]) * 0.5;
        let torso =
            middle(Joint2::LeftShoulder, Joint2::RightShoulder) - middle(Joint2::LeftHip, Joint2::RightHip);
        let own = (body.rest[super::body::joint::ARMS[0][0]] + body.rest[super::body::joint::ARMS[1][0]])
            * 0.5
            - body.pelvis();
        let scale = own.length() / torso.length().max(1e-6);
        for p in &mut shape {
            *p *= scale;
        }
        // For a point p of the shape at translation t: x = (p + t).x / -(p + t).z, linear in t.
        let (mut a, mut b) = ([0.0; 9], [0.0; 3]);
        for (p, [u, v, c]) in shape.iter().zip(self.plane) {
            for (row, right) in [
                ([1.0, 0.0, u], -(p.x + u * p.z)),
                ([0.0, 1.0, v], -(p.y + v * p.z)),
            ] {
                for i in 0..3 {
                    for j in 0..3 {
                        a[i * 3 + j] += c * c * row[i] * row[j];
                    }
                    b[i] += c * c * row[i] * right;
                }
            }
        }
        if !solve_spd(&mut a, &mut b) {
            return None;
        }
        let shift = DVec3::from_array(b);
        let joints = shape.map(|p| self.turn * (p + shift));
        (joints.iter().all(|p| p.is_finite()) && shift.z < -0.1).then_some(joints)
    }
}

/// The torso of 17 joint positions.
fn torso_of(joints: &[DVec3; KEYPOINTS]) -> Torso {
    let at = |j: Joint2| joints[j as usize];
    let pelvis = (at(Joint2::LeftHip) + at(Joint2::RightHip)) * 0.5;
    let shoulders = (at(Joint2::LeftShoulder) + at(Joint2::RightShoulder)) * 0.5;
    let up = shoulders - pelvis;
    let hips = turn_of(at(Joint2::RightHip) - at(Joint2::LeftHip), up);
    let chest = turn_of(at(Joint2::RightShoulder) - at(Joint2::LeftShoulder), up);
    let ears = at(Joint2::RightEar) - at(Joint2::LeftEar);
    let ahead = at(Joint2::Nose) - (at(Joint2::LeftEar) + at(Joint2::RightEar)) * 0.5;
    let head = if ears.length() > 1e-3 && ahead.length() > 1e-3 {
        turn_of(ears, ears.cross(ahead))
    } else {
        chest
    };
    Torso {
        pelvis,
        hips,
        chest,
        head,
    }
}

/// The rotation whose x axis is `right` and whose y axis is as close to `up` as that allows.
fn turn_of(right: DVec3, up: DVec3) -> DQuat {
    let x = right.normalize_or(DVec3::X);
    let z = x.cross(up).normalize_or(x.any_orthonormal_vector());
    DQuat::from_mat3(&DMat3::from_cols(x, z.cross(x), z))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::super::body::joint;
    use super::super::source::Keypoint2;
    use super::*;

    fn rest_points(body: &Body) -> [DVec3; KEYPOINTS] {
        let mut out = [DVec3::ZERO; KEYPOINTS];
        for (slot, p) in out.iter_mut().zip(body.face) {
            *slot = body.rest[joint::HEAD] + p;
        }
        for k in 0..3 {
            for side in 0..2 {
                out[5 + 2 * k + side] = body.rest[joint::ARMS[side][k]];
                out[11 + 2 * k + side] = body.rest[joint::LEGS[side][k]];
            }
        }
        out.map(|p| p - body.pelvis())
    }

    /// A network that answers `shape` whatever it is given.
    fn constant(shape: &[DVec3; KEYPOINTS]) -> LiftNet {
        let layer = |inputs: usize, outputs: usize| Layer {
            inputs,
            weights: vec![0.0; inputs * outputs],
            bias: vec![0.0; outputs],
        };
        let mut last = layer(4, VALUES);
        for (slot, v) in last.bias.iter_mut().zip(shape.iter().flat_map(|p| p.to_array())) {
            *slot = v as f32;
        }
        LiftNet {
            first: layer(VALUES, 4),
            blocks: vec![[layer(4, 4), layer(4, 4)]],
            last,
        }
    }

    #[test]
    fn weight_files_round_trip_and_bad_ones_are_refused() {
        let net = constant(&[DVec3::splat(0.25); KEYPOINTS]);
        let bytes = net.to_bytes();
        assert_eq!(LiftNet::from_bytes(&bytes).unwrap(), net);
        let mut nan = bytes.clone();
        nan[20..24].copy_from_slice(&f32::NAN.to_le_bytes());
        let mut wide = bytes.clone();
        wide[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        for bad in [&bytes[..10], &bytes[..bytes.len() - 1], b"nonsense", &nan, &wide] {
            assert_eq!(LiftNet::from_bytes(bad).unwrap_err().code(), "mocap_weights");
        }
    }

    #[test]
    fn layers_compute_a_known_sum() {
        // Output 0 = relu(x0 - 1) + block, where the block adds relu(relu(s) * 2 - 1).
        let single = |w: f32, b: f32| Layer {
            inputs: 1,
            weights: vec![w],
            bias: vec![b],
        };
        let mut first = Layer {
            inputs: VALUES,
            weights: vec![0.0; VALUES],
            bias: vec![-1.0],
        };
        first.weights[0] = 1.0;
        let mut last = Layer {
            inputs: 1,
            weights: vec![0.0; VALUES],
            bias: vec![0.0; VALUES],
        };
        last.weights[0] = 1.0;
        let net = LiftNet {
            first,
            blocks: vec![[single(1.0, 0.0), single(2.0, -1.0)]],
            last,
        };
        let mut input = [0.0; VALUES];
        input[0] = 4.0;
        assert_eq!(net.run(&input)[0], 3.0 + 5.0);
        input[0] = 0.5;
        assert_eq!(net.run(&input)[0], 0.0);
    }

    #[test]
    fn a_known_shape_is_placed_where_it_was_seen() {
        let body = Body::from_height(1.8).unwrap();
        let camera = Camera {
            focal: 900.0,
            center: [640.0, 360.0],
        };
        let shape = rest_points(&body);
        let place = DVec3::new(0.9, -0.2, -4.0);
        let mut person = PersonKeypoints::default();
        let middle: DVec3 = CORNERS
            .iter()
            .map(|j| (shape[*j as usize] + place).normalize())
            .sum();
        let turn = DQuat::from_rotation_arc(DVec3::NEG_Z, middle.normalize());
        for (slot, p) in person.points.iter_mut().zip(shape) {
            let [x, y] = camera.project(p + place);
            *slot = Keypoint2 {
                x,
                y,
                confidence: 1.0,
            };
        }
        // The network answers in the turned camera and in body heights.
        let net = constant(&shape.map(|p| turn.inverse() * p / 1.8));
        let (torsos, limbs) = net
            .lift(&body, camera, &[Some(&person)], 0.3, Watch::NONE)
            .unwrap();
        let torso = torsos[0].unwrap();
        assert!((torso.pelvis - place).length() < 0.03, "{}", torso.pelvis);
        assert!(torso.hips.angle_between(DQuat::IDENTITY) < 0.02);
        assert!(limbs[2][0].bones[0].unwrap().dot(DVec3::NEG_Y) > 0.999);
        assert!(limbs[0][0].bones[1].unwrap().dot(DVec3::NEG_X) > 0.999);
    }
}
