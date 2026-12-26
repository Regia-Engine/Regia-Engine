// SPDX-License-Identifier: MPL-2.0
//! Versioned graph model, typed ports and bounded validation.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Current additive geometry graph asset version.
pub const FORMAT_VERSION: u32 = 1;
/// Maximum encoded asset size, before deserialization.
pub const MAX_ASSET_BYTES: usize = 2 * 1024 * 1024;
/// Maximum graph nodes, including disconnected nodes.
pub const MAX_NODES: usize = 256;
/// Maximum positions or triangles in one geometry value.
pub const MAX_ELEMENTS: usize = 262_144;
/// Stable node identifier within a graph.
pub type NodeId = u32;

/// Stable graph errors shared by runtime and agent clients.
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum GraphError {
    /// Malformed or invalid parameters.
    #[error("invalid geometry graph: {0}")]
    Invalid(String),
    /// A connection uses an unknown node or port, or incompatible types.
    #[error("invalid connection: {0}")]
    Connection(String),
    /// A directed cycle prevents evaluation.
    #[error("geometry graph contains a cycle")]
    Cycle,
    /// A configured resource limit was exceeded.
    #[error("geometry graph limit: {0}")]
    Limit(String),
    /// The asset uses an unsupported version.
    #[error("unsupported geometry graph version {0}")]
    Version(u32),
    /// The mesh kernel refused an operation.
    #[error("geometry operation: {0}")]
    Geometry(#[from] crate::GenError),
}
impl GraphError {
    /// Lowercase stable protocol error code.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Invalid(_) => "geonodes_invalid",
            Self::Connection(_) => "geonodes_connection",
            Self::Cycle => "geonodes_cycle",
            Self::Limit(_) => "geonodes_limit",
            Self::Version(_) => "geonodes_version",
            Self::Geometry(_) => "geonodes_geometry",
        }
    }
}

/// A socket's exact type; connections never perform implicit conversions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SocketType {
    /// An editable mesh and point attributes.
    Mesh,
    /// An ordered polyline.
    Curve,
    /// An ordered point cloud.
    Points,
    /// A finite scalar.
    Float,
    /// A finite three-component vector.
    Vector,
    /// A signed integer.
    Int,
    /// A Boolean value.
    Bool,
    /// A vector expression sampled in a mesh's point domain.
    Field,
}

/// An input socket in the node catalog.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Socket {
    /// Stable machine-readable name.
    pub name: &'static str,
    /// Exact accepted value type.
    pub ty: SocketType,
    /// Whether evaluation requires a connection.
    pub required: bool,
}

/// Solid combination operation using the existing bounded BSP kernel.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BooleanOp {
    /// Retain either solid's volume.
    Union,
    /// Remove the second solid from the first.
    Difference,
    /// Retain only shared volume.
    Intersection,
}

/// A lazy vector field evaluated at each original mesh position.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Field {
    /// The point's current object-space position.
    Position,
    /// A constant vector.
    Constant([f32; 3]),
    /// Existing named vector point attribute.
    Attribute(String),
    /// Seeded continuous value noise, one independent channel per component.
    Noise {
        /// Integer hash seed.
        seed: u64,
        /// Lattice cells per meter.
        frequency: f32,
        /// Component displacement amplitudes.
        amplitude: [f32; 3],
    },
}

/// Geometry operators and their literal parameters. Connected optional inputs override literals.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum NodeOp {
    /// An XY grid facing +Z.
    Grid {
        /// Full XY extent in meters.
        size: [f32; 2],
        /// Quad count along X and Y.
        cells: [u32; 2],
    },
    /// A centered box.
    Cube {
        /// Full XYZ extents.
        size: [f32; 3],
    },
    /// A latitude/longitude sphere.
    Sphere {
        /// Radius in meters; optional radius input overrides it.
        radius: f32,
        /// Longitudinal segments (at least three).
        segments: u32,
        /// Pole-to-pole latitude intervals (at least two).
        rings: u32,
    },
    /// A closed cylinder along +Z, base at the origin.
    Cylinder {
        /// Radius in meters.
        radius: f32,
        /// Length in meters.
        depth: f32,
        /// Circumferential facets.
        sides: u32,
    },
    /// An ordered straight polyline.
    Line {
        /// Start position.
        start: [f32; 3],
        /// End position.
        end: [f32; 3],
        /// Number of segments.
        segments: u32,
    },
    /// Scale, then XYZ Euler rotation in radians, then translation.
    Transform {
        /// Translation, optionally supplied by a vector socket.
        translation: [f32; 3],
        /// XYZ Euler radians.
        rotation: [f32; 3],
        /// Per-axis scale.
        scale: [f32; 3],
    },
    /// Concatenate two meshes and shared point attributes.
    Merge,
    /// Extrude selected triangles using the editable mesh kernel.
    Extrude {
        /// Triangle indices; empty selects all triangles.
        faces: Vec<u32>,
        /// Extrusion vector.
        offset: [f32; 3],
    },
    /// Inset each selected triangle toward its centroid, inserting a border strip.
    Inset {
        /// Triangle indices; empty selects all triangles.
        faces: Vec<u32>,
        /// Fraction toward the centroid, strictly between zero and one.
        fraction: f32,
    },
    /// Bevel selected sharp mesh edges using the editable mesh kernel.
    Bevel {
        /// Vertex index pairs.
        edges: Vec<[u32; 2]>,
        /// Bevel width in meters.
        width: f32,
        /// Arc segments.
        segments: u32,
    },
    /// Split each triangle into four without smoothing.
    Subdivide {
        /// Number of midpoint subdivision levels, at most six.
        levels: u32,
    },
    /// Combine two closed solids.
    Boolean {
        /// Solid operation.
        operation: BooleanOp,
    },
    /// Area-weighted seeded points on a mesh surface.
    Scatter {
        /// Number of points, optionally supplied by an integer socket.
        count: u32,
        /// Random seed.
        seed: u64,
    },
    /// Realize copies of a mesh translated to each point.
    Instance,
    /// Replace positions with a field, or add the field as a displacement.
    SetPosition {
        /// Add to the original position when true.
        offset: bool,
    },
    /// A seeded continuous three-dimensional vector noise field.
    NoiseField {
        /// Seed.
        seed: u64,
        /// Lattice cells per meter.
        frequency: f32,
        /// Per-component amplitude.
        amplitude: [f32; 3],
    },
    /// A field returning the current position.
    PositionField,
    /// A constant vector field.
    ConstantField {
        /// Vector value.
        value: [f32; 3],
    },
    /// Scalar constant.
    Float {
        /// Scalar value.
        value: f32,
    },
    /// Vector constant.
    Vector {
        /// Vector value.
        value: [f32; 3],
    },
    /// Integer constant.
    Int {
        /// Integer value.
        value: i32,
    },
    /// Boolean constant.
    Bool {
        /// Boolean value.
        value: bool,
    },
    /// Add two scalar inputs in a fixed order.
    Add,
    /// Multiply two scalar inputs.
    Multiply,
    /// Compare two scalar inputs with a strict less-than test.
    Compare,
    /// Store a vector field as a named point attribute.
    AttributeSet {
        /// Attribute name, at most 64 bytes.
        name: String,
    },
    /// Read a named point attribute as a field in the consumer's domain.
    AttributeGet {
        /// Attribute name.
        name: String,
    },
    /// Delete selected triangles. A false optional selection input makes this a no-op.
    Delete {
        /// Triangle indices; empty selects all triangles.
        faces: Vec<u32>,
    },
    /// Reflect across an axis plane and optionally keep the original.
    Mirror {
        /// Coordinate axis, 0 through 2.
        axis: u32,
        /// Plane coordinate.
        offset: f32,
        /// Concatenate the original and reflected mesh.
        keep_original: bool,
    },
    /// Realize a regularly translated array, including the original at index zero.
    Array {
        /// Copy count, optionally supplied by an integer input.
        count: u32,
        /// Offset between copies.
        offset: [f32; 3],
    },
    /// Sweep a circular section along a curve with the existing tube kernel.
    CurveToMesh {
        /// Section radius.
        radius: f32,
        /// Section facets.
        sides: u32,
    },
    /// Designated mesh output.
    Output,
}

impl NodeOp {
    /// Stable operator identifier for menus and automation.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Grid { .. } => "grid",
            Self::Cube { .. } => "cube",
            Self::Sphere { .. } => "sphere",
            Self::Cylinder { .. } => "cylinder",
            Self::Line { .. } => "line",
            Self::Transform { .. } => "transform",
            Self::Merge => "merge",
            Self::Extrude { .. } => "extrude",
            Self::Inset { .. } => "inset",
            Self::Bevel { .. } => "bevel",
            Self::Subdivide { .. } => "subdivide",
            Self::Boolean { .. } => "boolean",
            Self::Scatter { .. } => "scatter",
            Self::Instance => "instance",
            Self::SetPosition { .. } => "set_position",
            Self::NoiseField { .. } => "noise_field",
            Self::PositionField => "position_field",
            Self::ConstantField { .. } => "constant_field",
            Self::Float { .. } => "float",
            Self::Vector { .. } => "vector",
            Self::Int { .. } => "int",
            Self::Bool { .. } => "bool",
            Self::Add => "add",
            Self::Multiply => "multiply",
            Self::Compare => "compare",
            Self::AttributeSet { .. } => "attribute_set",
            Self::AttributeGet { .. } => "attribute_get",
            Self::Delete { .. } => "delete",
            Self::Mirror { .. } => "mirror",
            Self::Array { .. } => "array",
            Self::CurveToMesh { .. } => "curve_to_mesh",
            Self::Output => "output",
        }
    }
    /// Output socket type.
    pub fn output_type(&self) -> SocketType {
        use SocketType as T;
        match self {
            Self::Line { .. } => T::Curve,
            Self::Scatter { .. } => T::Points,
            Self::NoiseField { .. }
            | Self::PositionField
            | Self::ConstantField { .. }
            | Self::AttributeGet { .. } => T::Field,
            Self::Float { .. } | Self::Add | Self::Multiply => T::Float,
            Self::Vector { .. } => T::Vector,
            Self::Int { .. } => T::Int,
            Self::Bool { .. } | Self::Compare => T::Bool,
            _ => T::Mesh,
        }
    }
    /// Ordered socket catalog, shared by validation and authoring UI.
    pub fn inputs(&self) -> Vec<Socket> {
        use SocketType as T;
        let required = |name, ty| Socket {
            name,
            ty,
            required: true,
        };
        let optional = |name, ty| Socket {
            name,
            ty,
            required: false,
        };
        match self {
            Self::Sphere { .. } => vec![optional("radius", T::Float)],
            Self::Transform { .. } => vec![required("mesh", T::Mesh), optional("translation", T::Vector)],
            Self::Merge | Self::Boolean { .. } => vec![required("a", T::Mesh), required("b", T::Mesh)],
            Self::Scatter { .. } | Self::Array { .. } => {
                vec![required("mesh", T::Mesh), optional("count", T::Int)]
            }
            Self::Instance => vec![required("mesh", T::Mesh), required("points", T::Points)],
            Self::SetPosition { .. } | Self::AttributeSet { .. } => {
                vec![required("mesh", T::Mesh), required("field", T::Field)]
            }
            Self::Add | Self::Multiply | Self::Compare => {
                vec![required("a", T::Float), required("b", T::Float)]
            }
            Self::CurveToMesh { .. } => vec![required("curve", T::Curve)],
            Self::Delete { .. } => vec![required("mesh", T::Mesh), optional("selection", T::Bool)],
            Self::Extrude { .. }
            | Self::Inset { .. }
            | Self::Bevel { .. }
            | Self::Subdivide { .. }
            | Self::Mirror { .. }
            | Self::Output => vec![required("mesh", T::Mesh)],
            _ => vec![],
        }
    }
    /// All supported operators with useful authoring defaults.
    pub fn catalog() -> Vec<Self> {
        vec![
            Self::Grid {
                size: [4.0; 2],
                cells: [4; 2],
            },
            Self::Cube { size: [1.0; 3] },
            Self::Sphere {
                radius: 1.0,
                segments: 12,
                rings: 6,
            },
            Self::Cylinder {
                radius: 0.5,
                depth: 1.0,
                sides: 12,
            },
            Self::Line {
                start: [0.0; 3],
                end: [0.0, 0.0, 2.0],
                segments: 4,
            },
            Self::Transform {
                translation: [0.0; 3],
                rotation: [0.0; 3],
                scale: [1.0; 3],
            },
            Self::Merge,
            Self::Extrude {
                faces: vec![],
                offset: [0.0, 0.0, 0.5],
            },
            Self::Inset {
                faces: vec![],
                fraction: 0.2,
            },
            Self::Bevel {
                edges: vec![[0, 1]],
                width: 0.05,
                segments: 1,
            },
            Self::Subdivide { levels: 1 },
            Self::Boolean {
                operation: BooleanOp::Union,
            },
            Self::Scatter { count: 16, seed: 1 },
            Self::Instance,
            Self::SetPosition { offset: true },
            Self::NoiseField {
                seed: 1,
                frequency: 1.0,
                amplitude: [0.0, 0.0, 0.2],
            },
            Self::PositionField,
            Self::ConstantField { value: [0.0; 3] },
            Self::Float { value: 1.0 },
            Self::Vector { value: [0.0; 3] },
            Self::Int { value: 4 },
            Self::Bool { value: true },
            Self::Add,
            Self::Multiply,
            Self::Compare,
            Self::AttributeSet {
                name: "offset".into(),
            },
            Self::AttributeGet {
                name: "offset".into(),
            },
            Self::Delete { faces: vec![0] },
            Self::Mirror {
                axis: 0,
                offset: 0.0,
                keep_original: true,
            },
            Self::Array {
                count: 3,
                offset: [2.0, 0.0, 0.0],
            },
            Self::CurveToMesh {
                radius: 0.1,
                sides: 8,
            },
            Self::Output,
        ]
    }
    pub(super) fn validate(&self) -> Result<(), GraphError> {
        // JSON cannot represent non-finite numbers. Reject them before canonical encoding.
        let raw = serde_json::to_value(self).map_err(|e| GraphError::Invalid(e.to_string()))?;
        fn has_null(v: &serde_json::Value) -> bool {
            match v {
                serde_json::Value::Null => true,
                serde_json::Value::Array(a) => a.iter().any(has_null),
                serde_json::Value::Object(o) => o.values().any(has_null),
                _ => false,
            }
        }
        if has_null(&raw) {
            return Err(GraphError::Invalid("non-finite parameter".into()));
        }
        if serde_json::to_vec(&raw)
            .map_err(|e| GraphError::Invalid(e.to_string()))?
            .len()
            > MAX_ASSET_BYTES / 4
        {
            return Err(GraphError::Limit("node parameters".into()));
        }
        match self {
            Self::AttributeGet { name } | Self::AttributeSet { name }
                if name.is_empty() || name.len() > 64 =>
            {
                Err(GraphError::Invalid(
                    "attribute name must contain 1..=64 bytes".into(),
                ))
            }
            Self::Mirror { axis, .. } if *axis > 2 => {
                Err(GraphError::Invalid("mirror axis must be 0, 1 or 2".into()))
            }
            Self::Subdivide { levels } if *levels > 6 => {
                Err(GraphError::Limit("subdivision levels must be at most six".into()))
            }
            _ => Ok(()),
        }
    }
}

/// One authored node, its connections and canvas position.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Node {
    /// Operator and literal parameters.
    pub op: NodeOp,
    /// Input socket name to source node (each node has one output).
    #[serde(default)]
    pub inputs: BTreeMap<String, NodeId>,
    /// Canvas coordinates, excluded from evaluation cache keys.
    #[serde(default)]
    pub position: [f32; 2],
}

/// Editable and cooked graph document. Cooking validates this data; no editor metadata is required.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Graph {
    /// Format version, currently one.
    pub version: u32,
    /// Stable IDs in sorted order.
    pub nodes: BTreeMap<NodeId, Node>,
    /// Node to evaluate; may be any type for intermediate inspection.
    pub output: NodeId,
}
impl Default for Graph {
    fn default() -> Self {
        Self {
            version: FORMAT_VERSION,
            nodes: BTreeMap::new(),
            output: 0,
        }
    }
}
impl Graph {
    /// Add a disconnected node. Required sockets can be connected in later authoring steps.
    pub fn add(&mut self, op: NodeOp, position: [f32; 2]) -> Result<NodeId, GraphError> {
        if self.nodes.len() >= MAX_NODES {
            return Err(GraphError::Limit("node count".into()));
        }
        op.validate()?;
        if !position.iter().all(|v| v.is_finite()) {
            return Err(GraphError::Invalid("canvas position must be finite".into()));
        }
        let id = self
            .nodes
            .last_key_value()
            .map_or(Some(1), |(&id, _)| id.checked_add(1))
            .ok_or_else(|| GraphError::Limit("node ids exhausted".into()))?;
        self.nodes.insert(
            id,
            Node {
                op,
                inputs: BTreeMap::new(),
                position,
            },
        );
        self.output = id;
        Ok(id)
    }
    /// Connect an input transactionally, rejecting type mismatches and cycles.
    pub fn connect(&mut self, from: NodeId, to: NodeId, input: &str) -> Result<(), GraphError> {
        let mut candidate = self.clone();
        candidate
            .nodes
            .get_mut(&to)
            .ok_or_else(|| GraphError::Connection(format!("unknown target {to}")))?
            .inputs
            .insert(input.into(), from);
        candidate.validate_structure(false)?;
        *self = candidate;
        Ok(())
    }
    /// Validate the complete graph, including disconnected nodes, and return topological order.
    pub fn validate(&self) -> Result<Vec<NodeId>, GraphError> {
        self.validate_structure(true)
    }
    /// Validate an incomplete authoring graph without requiring every input socket to be wired.
    pub fn validate_authoring(&self) -> Result<(), GraphError> {
        self.validate_structure(false).map(drop)
    }
    fn validate_structure(&self, complete: bool) -> Result<Vec<NodeId>, GraphError> {
        if self.version != FORMAT_VERSION {
            return Err(GraphError::Version(self.version));
        }
        if self.nodes.len() > MAX_NODES {
            return Err(GraphError::Limit("node count".into()));
        }
        if complete && !self.nodes.contains_key(&self.output) {
            return Err(GraphError::Connection("missing output node".into()));
        }
        let mut indegree = BTreeMap::new();
        let mut children: BTreeMap<NodeId, Vec<NodeId>> = BTreeMap::new();
        for (&id, node) in &self.nodes {
            node.op.validate()?;
            if !node.position.iter().all(|v| v.is_finite()) {
                return Err(GraphError::Invalid("canvas position must be finite".into()));
            }
            let sockets = node.op.inputs();
            for (name, source) in &node.inputs {
                let socket = sockets
                    .iter()
                    .find(|s| s.name == name)
                    .ok_or_else(|| GraphError::Connection(format!("unknown socket {id}.{name}")))?;
                let upstream = self
                    .nodes
                    .get(source)
                    .ok_or_else(|| GraphError::Connection(format!("unknown source {source}")))?;
                if upstream.op.output_type() != socket.ty {
                    return Err(GraphError::Connection(format!("type mismatch at {id}.{name}")));
                }
                children.entry(*source).or_default().push(id);
            }
            if complete
                && sockets
                    .iter()
                    .any(|s| s.required && !node.inputs.contains_key(s.name))
            {
                return Err(GraphError::Connection(format!(
                    "missing required input on node {id}"
                )));
            }
            indegree.insert(id, node.inputs.len());
        }
        let mut ready: BTreeSet<NodeId> = indegree
            .iter()
            .filter_map(|(&id, &n)| (n == 0).then_some(id))
            .collect();
        let mut order = Vec::new();
        while let Some(id) = ready.pop_first() {
            order.push(id);
            for child in children.get(&id).into_iter().flatten() {
                if let Some(n) = indegree.get_mut(child) {
                    *n -= 1;
                    if *n == 0 {
                        ready.insert(*child);
                    }
                }
            }
        }
        if order.len() != self.nodes.len() {
            return Err(GraphError::Cycle);
        }
        Ok(order)
    }
    /// Encode a validated authoring document; incomplete connections are allowed for saving.
    pub fn to_json(&self) -> Result<String, GraphError> {
        self.validate_authoring()?;
        let text = serde_json::to_string_pretty(self).map_err(|e| GraphError::Invalid(e.to_string()))?;
        if text.len() > MAX_ASSET_BYTES {
            return Err(GraphError::Limit("asset bytes".into()));
        }
        Ok(text)
    }
    /// Decode and migrate a bounded authoring asset, rejecting unknown fields and versions.
    pub fn from_json(text: &str) -> Result<Self, GraphError> {
        if text.len() > MAX_ASSET_BYTES {
            return Err(GraphError::Limit("asset bytes".into()));
        }
        let mut raw: serde_json::Value =
            serde_json::from_str(text).map_err(|e| GraphError::Invalid(e.to_string()))?;
        let version = raw
            .get("version")
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| GraphError::Invalid("version must be an unsigned integer".into()))?;
        if version > u64::from(FORMAT_VERSION) {
            return Err(GraphError::Version(u32::try_from(version).unwrap_or(u32::MAX)));
        }
        if version == 0 {
            raw["version"] = FORMAT_VERSION.into();
        }
        let graph: Self = serde_json::from_value(raw).map_err(|e| GraphError::Invalid(e.to_string()))?;
        graph.validate_authoring()?;
        Ok(graph)
    }
}
/// Rewrite a version-zero geometry graph to version one, retaining all node data.
pub fn migrate_json(text: &str) -> Result<String, GraphError> {
    Graph::from_json(text)?.to_json()
}
/// BLAKE3 fingerprint of the version-one schema and operator catalog.
pub fn schema_fingerprint() -> String {
    use regia_core::schema::{serde_field_names, serde_variant_names, serde_variant_shapes};
    let mut h = blake3::Hasher::new();
    for fields in [
        serde_field_names::<Graph>(),
        serde_field_names::<Node>(),
        serde_variant_names::<NodeOp>(),
        serde_variant_shapes::<NodeOp>(),
        serde_variant_names::<BooleanOp>(),
    ] {
        for field in fields {
            h.update(&(field.len() as u64).to_le_bytes());
            h.update(field.as_bytes());
        }
    }
    h.update(b"geonodes.json/v1:version:u32,nodes:map<u32,{op,inputs:map<string,u32>,position:[f32;2]}>,output:u32;socket:mesh,curve,points,float,vector,int,bool,field");
    for op in NodeOp::catalog() {
        h.update(op.kind().as_bytes());
        if let Ok(bytes) = serde_json::to_vec(&op) {
            h.update(&bytes);
        }
        for socket in op.inputs() {
            h.update(format!("{}:{:?}:{}", socket.name, socket.ty, socket.required).as_bytes());
        }
    }
    h.finalize().to_hex().to_string()
}
