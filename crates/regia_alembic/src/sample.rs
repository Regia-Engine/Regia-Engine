// SPDX-License-Identifier: MPL-2.0
//! The values of one sample of each object kind.

/// What one value of a [`GeomParam`] belongs to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum GeomScope {
    /// One value for the whole object.
    Constant,
    /// One value per face or curve.
    Uniform,
    /// One value per point of a mesh or point cloud. On curves, one value per segment end, which for cubic curves is
    /// not the number of positions.
    Varying,
    /// One value per position.
    #[default]
    Vertex,
    /// One value per face corner, in the order of the face indices.
    FaceVarying,
    /// The file names no scope, or one this crate does not know.
    Unknown,
}

const SCOPES: [(GeomScope, &str); 5] = [
    (GeomScope::Constant, "con"),
    (GeomScope::Uniform, "uni"),
    (GeomScope::Varying, "var"),
    (GeomScope::Vertex, "vtx"),
    (GeomScope::FaceVarying, "fvr"),
];

impl GeomScope {
    pub(crate) fn from_code(code: Option<&str>) -> Self {
        SCOPES
            .iter()
            .find(|(_, own)| Some(*own) == code)
            .map_or(GeomScope::Unknown, |(scope, _)| *scope)
    }

    /// The metadata text of the scope; empty for [`GeomScope::Unknown`].
    pub(crate) fn code(self) -> &'static str {
        SCOPES
            .iter()
            .find(|(scope, _)| *scope == self)
            .map_or("", |(_, code)| code)
    }
}

/// An array of values attached to a geometry, such as normals, texture coordinates or widths.
///
/// With `indices`, element `i` of the parameter is `values[indices[i]]`; without, it is `values[i]`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GeomParam<T> {
    /// What each element belongs to.
    pub scope: GeomScope,
    /// The values.
    pub values: Vec<T>,
    /// Which value each element uses, when values are shared.
    pub indices: Option<Vec<u32>>,
}

impl<T: Copy> GeomParam<T> {
    /// A parameter with one stored value per element.
    pub fn new(scope: GeomScope, values: Vec<T>) -> Self {
        GeomParam {
            scope,
            values,
            indices: None,
        }
    }

    /// A parameter whose elements share values through `indices`.
    pub fn indexed(scope: GeomScope, values: Vec<T>, indices: Vec<u32>) -> Self {
        GeomParam {
            scope,
            values,
            indices: Some(indices),
        }
    }

    /// The number of elements.
    pub fn len(&self) -> usize {
        self.indices.as_ref().map_or(self.values.len(), Vec::len)
    }

    /// Whether the parameter has no elements.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The value of element `index`; `None` past the end.
    pub fn get(&self, index: usize) -> Option<T> {
        let value = match &self.indices {
            Some(indices) => *indices.get(index)? as usize,
            None => index,
        };
        self.values.get(value).copied()
    }

    /// The value of every element, with the indices resolved.
    pub fn expanded(&self) -> Vec<T> {
        match &self.indices {
            Some(_) => (0..self.len()).filter_map(|i| self.get(i)).collect(),
            None => self.values.clone(),
        }
    }

    pub(crate) fn check_indices(&self) -> Result<(), String> {
        let bad = self
            .indices
            .iter()
            .flatten()
            .find(|&&index| index as usize >= self.values.len());
        match bad {
            Some(index) => Err(format!(
                "index {index} is out of range of {} values",
                self.values.len()
            )),
            None => Ok(()),
        }
    }

    /// Checks the indices, and the element count where the scope defines one.
    fn check(&self, name: &str, counts: &ScopeCounts) -> Result<(), String> {
        self.check_indices()
            .map_err(|problem| format!("{name}: {problem}"))?;
        let expected = match self.scope {
            GeomScope::Constant => Some(1),
            GeomScope::Uniform => Some(counts.uniform),
            GeomScope::Varying => counts.varying,
            GeomScope::Vertex => Some(counts.vertex),
            GeomScope::FaceVarying => counts.face_varying,
            GeomScope::Unknown => None,
        };
        match expected {
            Some(expected) if expected != self.len() => Err(format!(
                "{name} has {} elements; its scope {:?} needs {expected}",
                self.len(),
                self.scope
            )),
            _ => Ok(()),
        }
    }
}

/// How many elements each scope has on one geometry; `None` where this crate cannot tell.
struct ScopeCounts {
    uniform: usize,
    varying: Option<usize>,
    vertex: usize,
    face_varying: Option<usize>,
}

/// One step of a transform. Angles are in degrees.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum XformOp {
    /// Scale per axis.
    Scale([f64; 3]),
    /// Move by a vector.
    Translate([f64; 3]),
    /// Rotate about an axis through the origin, counterclockwise when the axis points at the viewer.
    Rotate {
        /// The rotation axis; it need not have unit length.
        axis: [f64; 3],
        /// The angle.
        degrees: f64,
    },
    /// Multiply by a matrix in the convention of [`XformSample::matrix`].
    Matrix([[f64; 4]; 4]),
    /// Rotate about the X axis.
    RotateX(f64),
    /// Rotate about the Y axis.
    RotateY(f64),
    /// Rotate about the Z axis.
    RotateZ(f64),
}

const IDENTITY: [[f64; 4]; 4] = [
    [1.0, 0.0, 0.0, 0.0],
    [0.0, 1.0, 0.0, 0.0],
    [0.0, 0.0, 1.0, 0.0],
    [0.0, 0.0, 0.0, 1.0],
];

impl XformOp {
    /// The operation number of the format.
    pub(crate) fn code(&self) -> u8 {
        match self {
            XformOp::Scale(_) => 0,
            XformOp::Translate(_) => 1,
            XformOp::Rotate { .. } => 2,
            XformOp::Matrix(_) => 3,
            XformOp::RotateX(_) => 4,
            XformOp::RotateY(_) => 5,
            XformOp::RotateZ(_) => 6,
        }
    }

    /// How many numbers the operation `code` stores; `None` for an unknown code.
    pub(crate) fn channel_count(code: u8) -> Option<usize> {
        [3, 3, 4, 16, 1, 1, 1].get(usize::from(code)).copied()
    }

    pub(crate) fn put_channels(&self, into: &mut Vec<f64>) {
        match self {
            XformOp::Scale(v) | XformOp::Translate(v) => into.extend_from_slice(v),
            XformOp::Rotate { axis, degrees } => {
                into.extend_from_slice(axis);
                into.push(*degrees);
            }
            XformOp::Matrix(m) => into.extend_from_slice(m.as_flattened()),
            XformOp::RotateX(degrees) | XformOp::RotateY(degrees) | XformOp::RotateZ(degrees) => {
                into.push(*degrees);
            }
        }
    }

    /// The operation `code` with its numbers. `None` if the code is unknown or the count is wrong.
    pub(crate) fn from_channels(code: u8, channels: &[f64]) -> Option<Self> {
        Some(match (code, channels) {
            (0, &[x, y, z]) => XformOp::Scale([x, y, z]),
            (1, &[x, y, z]) => XformOp::Translate([x, y, z]),
            (2, &[x, y, z, degrees]) => XformOp::Rotate {
                axis: [x, y, z],
                degrees,
            },
            (3, values) if values.len() == 16 => XformOp::Matrix(std::array::from_fn(|row| {
                std::array::from_fn(|column| values[row * 4 + column])
            })),
            (4, &[degrees]) => XformOp::RotateX(degrees),
            (5, &[degrees]) => XformOp::RotateY(degrees),
            (6, &[degrees]) => XformOp::RotateZ(degrees),
            _ => return None,
        })
    }

    /// The operation `code` that changes nothing; `None` for an unknown code.
    pub(crate) fn identity(code: u8) -> Option<Self> {
        Some(match code {
            0 => XformOp::Scale([1.0; 3]),
            1 => XformOp::Translate([0.0; 3]),
            2 => XformOp::Rotate {
                axis: [1.0, 0.0, 0.0],
                degrees: 0.0,
            },
            3 => XformOp::Matrix(IDENTITY),
            4 => XformOp::RotateX(0.0),
            5 => XformOp::RotateY(0.0),
            6 => XformOp::RotateZ(0.0),
            _ => return None,
        })
    }

    fn matrix(&self) -> [[f64; 4]; 4] {
        let mut m = IDENTITY;
        match self {
            XformOp::Scale(v) => {
                for axis in 0..3 {
                    m[axis][axis] = v[axis];
                }
            }
            XformOp::Translate(v) => m[3][..3].copy_from_slice(v),
            XformOp::Rotate { axis, degrees } => m = rotation(*axis, *degrees),
            XformOp::Matrix(own) => m = *own,
            XformOp::RotateX(degrees) => m = rotation([1.0, 0.0, 0.0], *degrees),
            XformOp::RotateY(degrees) => m = rotation([0.0, 1.0, 0.0], *degrees),
            XformOp::RotateZ(degrees) => m = rotation([0.0, 0.0, 1.0], *degrees),
        }
        m
    }
}

/// The Rodrigues rotation for row vectors. A zero axis gives the identity.
fn rotation(axis: [f64; 3], degrees: f64) -> [[f64; 4]; 4] {
    let length = axis.iter().map(|v| v * v).sum::<f64>().sqrt();
    if length == 0.0 {
        return IDENTITY;
    }
    let [x, y, z] = axis.map(|v| v / length);
    let (sin, cos) = degrees.to_radians().sin_cos();
    let t = 1.0 - cos;
    [
        [t * x * x + cos, t * x * y + sin * z, t * x * z - sin * y, 0.0],
        [t * x * y - sin * z, t * y * y + cos, t * y * z + sin * x, 0.0],
        [t * x * z + sin * y, t * y * z - sin * x, t * z * z + cos, 0.0],
        [0.0, 0.0, 0.0, 1.0],
    ]
}

fn multiply(a: &[[f64; 4]; 4], b: &[[f64; 4]; 4]) -> [[f64; 4]; 4] {
    std::array::from_fn(|row| std::array::from_fn(|column| (0..4).map(|k| a[row][k] * b[k][column]).sum()))
}

/// The transform of an object relative to its parent.
///
/// Every sample of one object has the same operations in the same order; only their numbers change.
#[derive(Debug, Clone, PartialEq)]
pub struct XformSample {
    /// The operations, outermost first: a point goes through the last one first.
    pub ops: Vec<XformOp>,
    /// Whether the transform is relative to the parent object. If not, it is relative to the world.
    pub inherits: bool,
}

impl Default for XformSample {
    fn default() -> Self {
        XformSample {
            ops: Vec::new(),
            inherits: true,
        }
    }
}

impl XformSample {
    /// A transform that inherits from its parent.
    pub fn new(ops: Vec<XformOp>) -> Self {
        XformSample { ops, inherits: true }
    }

    /// All operations as one matrix `m[row][column]` for row vectors: a point `p` maps to `p * m`, and the translation
    /// is in `m[3]`. The transpose is the matrix for column vectors.
    pub fn matrix(&self) -> [[f64; 4]; 4] {
        self.ops
            .iter()
            .fold(IDENTITY, |outer, op| multiply(&op.matrix(), &outer))
    }
}

/// The geometry of a polygon mesh.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PolyMeshSample {
    /// The position of every point.
    pub positions: Vec<[f32; 3]>,
    /// The number of corners of every face.
    pub face_counts: Vec<u32>,
    /// The position index of every corner, face after face. Alembic lists the corners of a face clockwise as seen from
    /// its front.
    pub face_indices: Vec<u32>,
    /// Normals.
    pub normals: Option<GeomParam<[f32; 3]>>,
    /// Texture coordinates.
    pub uvs: Option<GeomParam<[f32; 2]>>,
}

impl PolyMeshSample {
    pub(crate) fn check_topology(&self) -> Result<(), String> {
        check_sum(
            "face counts",
            &self.face_counts,
            "face indices",
            self.face_indices.len(),
        )?;
        match self
            .face_indices
            .iter()
            .find(|&&index| index as usize >= self.positions.len())
        {
            Some(index) => Err(format!(
                "face index {index} is out of range of {} positions",
                self.positions.len()
            )),
            None => Ok(()),
        }
    }

    pub(crate) fn check(&self) -> Result<(), String> {
        self.check_topology()?;
        let counts = ScopeCounts {
            uniform: self.face_counts.len(),
            varying: Some(self.positions.len()),
            vertex: self.positions.len(),
            face_varying: Some(self.face_indices.len()),
        };
        check_param("normals", self.normals.as_ref(), &counts)?;
        check_param("uvs", self.uvs.as_ref(), &counts)
    }
}

/// How the positions of a curve are joined.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum CurveType {
    /// Straight segments.
    #[default]
    Linear,
    /// Cubic segments of the sample's [`CurveBasis`].
    Cubic,
    /// Every curve has its own order. The reader reports it without the orders and knots; the writer refuses it.
    VariableOrder,
}

/// Whether curves are open or closed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CurvePeriodicity {
    /// Open curves.
    #[default]
    NonPeriodic,
    /// Closed curves; the first position is not repeated at the end.
    Periodic,
}

/// The basis of cubic curves.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CurveBasis {
    /// None, for linear curves.
    #[default]
    None,
    /// Bezier: every third position is on the curve.
    Bezier,
    /// Uniform cubic B-spline.
    BSpline,
    /// Catmull-Rom.
    CatmullRom,
    /// Hermite.
    Hermite,
    /// Power basis.
    Power,
}

const BASES: [CurveBasis; 6] = [
    CurveBasis::None,
    CurveBasis::Bezier,
    CurveBasis::BSpline,
    CurveBasis::CatmullRom,
    CurveBasis::Hermite,
    CurveBasis::Power,
];

/// A set of curves, for example hair strands or strokes. All curves share one type, periodicity and basis.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CurvesSample {
    /// The positions of all curves, one curve after the other.
    pub positions: Vec<[f32; 3]>,
    /// The number of positions of every curve.
    pub vertex_counts: Vec<u32>,
    /// How positions are joined.
    pub curve_type: CurveType,
    /// Open or closed curves.
    pub periodicity: CurvePeriodicity,
    /// The basis; must be set for [`CurveType::Cubic`].
    pub basis: CurveBasis,
    /// Diameters.
    pub widths: Option<GeomParam<f32>>,
    /// Normals.
    pub normals: Option<GeomParam<[f32; 3]>>,
    /// Texture coordinates.
    pub uvs: Option<GeomParam<[f32; 2]>>,
}

impl CurvesSample {
    /// The positions of every curve in turn.
    pub fn curves(&self) -> impl Iterator<Item = &[[f32; 3]]> {
        let mut rest = self.positions.as_slice();
        self.vertex_counts.iter().map_while(move |&count| {
            let (curve, after) = rest.split_at_checked(count as usize)?;
            rest = after;
            Some(curve)
        })
    }

    pub(crate) fn check_topology(&self) -> Result<(), String> {
        check_sum(
            "vertex counts",
            &self.vertex_counts,
            "positions",
            self.positions.len(),
        )
    }

    pub(crate) fn check(&self) -> Result<(), String> {
        self.check_topology()?;
        match (self.curve_type, self.basis) {
            (CurveType::VariableOrder, _) => {
                return Err("writing curves of variable order is not supported".to_owned());
            }
            (CurveType::Cubic, CurveBasis::None) => return Err("cubic curves need a basis".to_owned()),
            _ => {}
        }
        let counts = ScopeCounts {
            uniform: self.vertex_counts.len(),
            varying: None,
            vertex: self.positions.len(),
            face_varying: None,
        };
        check_param("widths", self.widths.as_ref(), &counts)?;
        check_param("normals", self.normals.as_ref(), &counts)?;
        check_param("uvs", self.uvs.as_ref(), &counts)
    }

    /// The four bytes of the file: type, periodicity, and the basis twice.
    pub(crate) fn basis_and_type(&self) -> [u8; 4] {
        let curve_type = match self.curve_type {
            CurveType::Cubic => 0,
            CurveType::Linear => 1,
            CurveType::VariableOrder => 2,
        };
        [
            curve_type,
            self.periodicity as u8,
            self.basis as u8,
            self.basis as u8,
        ]
    }

    /// Takes the type, periodicity and basis from the four bytes of the file. `None` if one is unknown.
    pub(crate) fn set_basis_and_type(&mut self, [curve_type, wrap, basis, _]: [u8; 4]) -> Option<()> {
        self.curve_type = match curve_type {
            0 => CurveType::Cubic,
            1 => CurveType::Linear,
            2 => CurveType::VariableOrder,
            _ => return None,
        };
        self.periodicity = match wrap {
            0 => CurvePeriodicity::NonPeriodic,
            1 => CurvePeriodicity::Periodic,
            _ => return None,
        };
        self.basis = *BASES.get(usize::from(basis))?;
        Some(())
    }
}

/// The values of a named attribute of a point cloud.
#[derive(Debug, Clone, PartialEq)]
pub enum AttributeValues {
    /// One number per element.
    Float(GeomParam<f32>),
    /// Two numbers per element.
    Float2(GeomParam<[f32; 2]>),
    /// Three numbers per element.
    Float3(GeomParam<[f32; 3]>),
}

/// A point cloud.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PointsSample {
    /// The position of every point.
    pub positions: Vec<[f32; 3]>,
    /// An identity per point that is stable over time.
    pub ids: Option<Vec<u64>>,
    /// The velocity of every point, in units per second.
    pub velocities: Option<Vec<[f32; 3]>>,
    /// Diameters.
    pub widths: Option<GeomParam<f32>>,
    /// Further attributes by name, in file order.
    pub attributes: Vec<(String, AttributeValues)>,
}

impl PointsSample {
    pub(crate) fn check(&self) -> Result<(), String> {
        let points = self.positions.len();
        let counts = ScopeCounts {
            uniform: 1,
            varying: Some(points),
            vertex: points,
            face_varying: Some(points),
        };
        let per_point = [
            ("ids", self.ids.as_ref().map(Vec::len)),
            ("velocities", self.velocities.as_ref().map(Vec::len)),
        ];
        for (name, len) in per_point {
            if let Some(len) = len.filter(|&len| len != points) {
                return Err(format!("{name} has {len} elements for {points} points"));
            }
        }
        check_param("widths", self.widths.as_ref(), &counts)?;
        for (name, values) in &self.attributes {
            match values {
                AttributeValues::Float(param) => param.check(name, &counts)?,
                AttributeValues::Float2(param) => param.check(name, &counts)?,
                AttributeValues::Float3(param) => param.check(name, &counts)?,
            }
        }
        Ok(())
    }
}

fn check_param<T: Copy>(
    name: &str,
    param: Option<&GeomParam<T>>,
    counts: &ScopeCounts,
) -> Result<(), String> {
    param.map_or(Ok(()), |param| param.check(name, counts))
}

fn check_sum(counts_name: &str, counts: &[u32], total_name: &str, total: usize) -> Result<(), String> {
    let sum: u64 = counts.iter().map(|&count| u64::from(count)).sum();
    if sum == total as u64 {
        Ok(())
    } else {
        Err(format!(
            "the {counts_name} add up to {sum} for {total} {total_name}"
        ))
    }
}

/// The box around `positions` as minimum then maximum. Without positions the minimum is above the maximum.
pub(crate) fn bounds(positions: &[[f32; 3]]) -> [f64; 6] {
    let mut bounds = [f64::MAX, f64::MAX, f64::MAX, f64::MIN, f64::MIN, f64::MIN];
    for position in positions {
        for (axis, &value) in position.iter().enumerate() {
            bounds[axis] = bounds[axis].min(f64::from(value));
            bounds[axis + 3] = bounds[axis + 3].max(f64::from(value));
        }
    }
    bounds
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn apply(m: &[[f64; 4]; 4], p: [f64; 3]) -> [f64; 3] {
        std::array::from_fn(|column| (0..3).map(|row| p[row] * m[row][column]).sum::<f64>() + m[3][column])
    }

    #[test]
    fn the_last_operation_reaches_a_point_first() {
        let sample = XformSample::new(vec![
            XformOp::Translate([10.0, 0.0, 0.0]),
            XformOp::RotateZ(90.0),
            XformOp::Scale([2.0, 1.0, 1.0]),
        ]);
        let moved = apply(&sample.matrix(), [1.0, 0.0, 0.0]);
        let expected = [10.0, 2.0, 0.0];
        assert!(
            moved.iter().zip(expected).all(|(a, b)| (a - b).abs() < 1e-12),
            "{moved:?}"
        );
    }

    #[test]
    fn channels_round_trip_for_every_operation() {
        for code in 0..7 {
            let op = XformOp::identity(code).unwrap();
            assert_eq!(op.code(), code);
            let mut channels = Vec::new();
            op.put_channels(&mut channels);
            assert_eq!(Some(channels.len()), XformOp::channel_count(code));
            assert_eq!(XformOp::from_channels(code, &channels), Some(op));
            assert_eq!(op.matrix(), IDENTITY);
        }
        assert_eq!(XformOp::identity(7), None);
        assert_eq!(XformOp::channel_count(7), None);
        assert_eq!(XformOp::from_channels(1, &[0.0; 2]), None);
    }

    #[test]
    fn curves_split_by_count() {
        let sample = CurvesSample {
            positions: vec![[0.0; 3], [1.0; 3], [2.0; 3]],
            vertex_counts: vec![2, 0, 1],
            ..Default::default()
        };
        let lens: Vec<usize> = sample.curves().map(<[_]>::len).collect();
        assert_eq!(lens, [2, 0, 1]);
        assert_eq!(sample.check(), Ok(()));
    }

    #[test]
    fn contradicting_samples_are_refused() {
        let base = CurvesSample {
            positions: vec![[0.0; 3]; 4],
            vertex_counts: vec![4],
            ..Default::default()
        };
        let short = CurvesSample {
            vertex_counts: vec![3],
            ..base.clone()
        };
        assert!(short.check().is_err());
        let no_basis = CurvesSample {
            curve_type: CurveType::Cubic,
            ..base.clone()
        };
        assert!(no_basis.check().is_err());
        let widths = CurvesSample {
            widths: Some(GeomParam::new(GeomScope::Vertex, vec![1.0; 3])),
            ..base.clone()
        };
        assert!(widths.check().is_err());
        let index = CurvesSample {
            widths: Some(GeomParam::indexed(GeomScope::Uniform, vec![1.0], vec![1])),
            ..base
        };
        assert!(index.check().is_err());
    }
}
