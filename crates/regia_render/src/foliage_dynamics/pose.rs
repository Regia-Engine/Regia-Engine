// SPDX-License-Identifier: MPL-2.0
//! Pose reconstruction (spec 141 § 4.3): each bone's rotation is the composition along its chain
//! of the joint rotations by the accumulated angles (axis-angle, the exponential map), so bones
//! keep their length and a bent branch arcs. Rotations are about the rest-frame joint axes; a
//! bone's world transform is its parent's transform after its own joint rotation about its rest
//! pivot. `f64` throughout (the CPU mirror and the cook's bounds tests).

/// Two unit axes perpendicular to the unit direction `dir` (and to each other), chosen the same
/// way by the cook and the run time: `a0 = normalize(dir × h)` with `h` the world axis least
/// aligned with `dir` (+X unless `|dir.x| ≥ 0.9`, then +Z), `a1 = dir × a0`.
pub fn perpendicular_axes(dir: [f64; 3]) -> ([f64; 3], [f64; 3]) {
    let h = if dir[0].abs() < 0.9 {
        [1.0, 0.0, 0.0]
    } else {
        [0.0, 0.0, 1.0]
    };
    let a0 = normalize(cross(dir, h));
    let a1 = cross(dir, a0);
    (a0, a1)
}

/// One bone's rigid transform: `x ↦ rotation · (x − rest_pivot) + pivot`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BonePose {
    /// Row-major rotation matrix.
    pub rotation: [[f64; 3]; 3],
    /// The bone's pivot at rest.
    pub rest_pivot: [f64; 3],
    /// The bone's pivot in the pose.
    pub pivot: [f64; 3],
}

impl BonePose {
    /// The rest pose of a bone with pivot `rest_pivot`.
    pub fn identity(rest_pivot: [f64; 3]) -> Self {
        Self {
            rotation: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            rest_pivot,
            pivot: rest_pivot,
        }
    }

    /// Moves a rest-space point rigidly attached to this bone.
    pub fn transform(&self, p: [f64; 3]) -> [f64; 3] {
        let d = sub(p, self.rest_pivot);
        add(mat_vec(&self.rotation, d), self.pivot)
    }

    /// This pose followed by a rotation `local` about the rest point `rest_pivot` applied first
    /// (the child joint): the child's transform `T_parent ∘ Rot(rest_pivot, local)`.
    pub fn child(&self, local: &[[f64; 3]; 3], rest_pivot: [f64; 3]) -> Self {
        Self {
            rotation: mat_mul(&self.rotation, local),
            rest_pivot,
            pivot: self.transform(rest_pivot),
        }
    }
}

/// The rotation matrix of the rotation vector `v` (axis `v / |v|`, angle `|v|`; Rodrigues).
pub(crate) fn rotation_matrix(v: [f64; 3]) -> [[f64; 3]; 3] {
    let angle = dot(v, v).sqrt();
    if angle < 1e-300 {
        return [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
    }
    let [x, y, z] = v.map(|c| c / angle);
    let (s, c) = angle.sin_cos();
    let t = 1.0 - c;
    [
        [t * x * x + c, t * x * y - s * z, t * x * z + s * y],
        [t * x * y + s * z, t * y * y + c, t * y * z - s * x],
        [t * x * z - s * y, t * y * z + s * x, t * z * z + c],
    ]
}

pub(crate) fn add(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

pub(crate) fn sub(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

pub(crate) fn scale(a: [f64; 3], s: f64) -> [f64; 3] {
    [a[0] * s, a[1] * s, a[2] * s]
}

pub(crate) fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

pub(crate) fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

pub(crate) fn normalize(a: [f64; 3]) -> [f64; 3] {
    let l = dot(a, a).sqrt();
    if l > 0.0 { scale(a, 1.0 / l) } else { a }
}

fn mat_vec(m: &[[f64; 3]; 3], v: [f64; 3]) -> [f64; 3] {
    [dot(m[0], v), dot(m[1], v), dot(m[2], v)]
}

fn mat_mul(a: &[[f64; 3]; 3], b: &[[f64; 3]; 3]) -> [[f64; 3]; 3] {
    let col = |j: usize| [b[0][j], b[1][j], b[2][j]];
    let (c0, c1, c2) = (col(0), col(1), col(2));
    a.map(|row| [dot(row, c0), dot(row, c1), dot(row, c2)])
}
