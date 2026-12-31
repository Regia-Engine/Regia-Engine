// SPDX-License-Identifier: MPL-2.0
//! Immutable runtime values and transactional incremental evaluation.

use super::{Field, Graph, GraphError, MAX_ELEMENTS, NodeId, SocketType};
use crate::edit::EditMesh;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// Mesh geometry and named vector point attributes.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Geometry {
    /// Editable triangle topology.
    pub mesh: EditMesh,
    /// Per-position vectors. Every array has exactly one entry per mesh position.
    pub attributes: BTreeMap<String, Vec<[f32; 3]>>,
}
impl Geometry {
    pub(super) fn plain(mesh: EditMesh) -> Self {
        Self {
            mesh,
            attributes: BTreeMap::new(),
        }
    }
    pub(super) fn validate(&self) -> Result<(), GraphError> {
        self.mesh.validate()?;
        if self.mesh.positions.len() > MAX_ELEMENTS
            || self.mesh.triangles.len() > MAX_ELEMENTS
            || self.attributes.len() > 32
        {
            return Err(GraphError::Limit("geometry size or attribute count".into()));
        }
        for (name, values) in &self.attributes {
            if name.is_empty()
                || name.len() > 64
                || values.len() != self.mesh.positions.len()
                || !values.iter().flatten().all(|v| v.is_finite())
            {
                return Err(GraphError::Invalid("invalid point attribute".into()));
            }
        }
        Ok(())
    }
}

/// A typed value on an evaluated node's output.
#[derive(Clone, Debug, PartialEq)]
pub enum GeometryValue {
    /// Editable mesh and attributes.
    Mesh(Geometry),
    /// Ordered polyline positions.
    Curve(Vec<[f32; 3]>),
    /// Ordered scattered positions.
    Points(Vec<[f32; 3]>),
    /// Finite scalar.
    Float(f32),
    /// Finite vector.
    Vector([f32; 3]),
    /// Integer.
    Int(i32),
    /// Boolean.
    Bool(bool),
    /// Lazy vector field.
    Field(Field),
}
impl GeometryValue {
    /// The value's socket type.
    pub fn socket_type(&self) -> SocketType {
        match self {
            Self::Mesh(_) => SocketType::Mesh,
            Self::Curve(_) => SocketType::Curve,
            Self::Points(_) => SocketType::Points,
            Self::Float(_) => SocketType::Float,
            Self::Vector(_) => SocketType::Vector,
            Self::Int(_) => SocketType::Int,
            Self::Bool(_) => SocketType::Bool,
            Self::Field(_) => SocketType::Field,
        }
    }
    /// Content hash including type, attributes, ordering and exact floating-point bits.
    pub fn hash(&self) -> String {
        let mut h = blake3::Hasher::new();
        h.update(b"regia.geometry_graph.value.v1");
        h.update(format!("{:?}", self.socket_type()).as_bytes());
        fn vectors(h: &mut blake3::Hasher, values: &[[f32; 3]]) {
            h.update(&(values.len() as u64).to_le_bytes());
            for v in values.iter().flatten() {
                h.update(&v.to_bits().to_le_bytes());
            }
        }
        match self {
            Self::Mesh(g) => {
                h.update(g.mesh.hash().as_bytes());
                for (name, values) in &g.attributes {
                    h.update(&(name.len() as u64).to_le_bytes());
                    h.update(name.as_bytes());
                    vectors(&mut h, values);
                }
            }
            Self::Curve(v) | Self::Points(v) => vectors(&mut h, v),
            Self::Float(v) => {
                h.update(&v.to_bits().to_le_bytes());
            }
            Self::Vector(v) => vectors(&mut h, &[*v]),
            Self::Int(v) => {
                h.update(&v.to_le_bytes());
            }
            Self::Bool(v) => {
                h.update(&[u8::from(*v)]);
            }
            Self::Field(v) => match v {
                Field::Position => {
                    h.update(&[0]);
                }
                Field::Constant(value) => {
                    h.update(&[1]);
                    vectors(&mut h, &[*value]);
                }
                Field::Attribute(name) => {
                    h.update(&[2]);
                    h.update(name.as_bytes());
                }
                Field::Noise {
                    seed,
                    frequency,
                    amplitude,
                } => {
                    h.update(&[3]);
                    h.update(&seed.to_le_bytes());
                    h.update(&frequency.to_bits().to_le_bytes());
                    vectors(&mut h, &[*amplitude]);
                }
            },
        }
        h.finalize().to_hex().to_string()
    }
    fn elements(&self) -> usize {
        match self {
            Self::Mesh(g) => {
                g.mesh.positions.len().saturating_mul(1 + g.attributes.len()) + g.mesh.triangles.len()
            }
            Self::Curve(v) | Self::Points(v) => v.len(),
            _ => 1,
        }
    }
    fn validate(&self) -> Result<(), GraphError> {
        match self {
            Self::Mesh(g) => g.validate(),
            Self::Curve(v) | Self::Points(v) => {
                if v.len() > MAX_ELEMENTS {
                    return Err(GraphError::Limit("point count".into()));
                }
                if !v.iter().flatten().all(|v| v.is_finite()) {
                    return Err(GraphError::Invalid("non-finite point".into()));
                }
                Ok(())
            }
            Self::Float(v) if !v.is_finite() => {
                Err(GraphError::Invalid("non-finite arithmetic result".into()))
            }
            Self::Vector(v) if !v.iter().all(|v| v.is_finite()) => {
                Err(GraphError::Invalid("non-finite vector".into()))
            }
            _ => Ok(()),
        }
    }
}

/// Output and exact cache activity of one successful evaluation.
#[derive(Clone, Debug)]
pub struct Evaluation {
    /// Immutable selected output.
    pub value: Arc<GeometryValue>,
    /// Output content hash.
    pub hash: String,
    /// Node IDs executed, in deterministic topological order.
    pub executed: Vec<NodeId>,
    /// Node IDs reused, in deterministic topological order.
    pub cached: Vec<NodeId>,
    /// Dependency fingerprints of the reachable nodes.
    pub node_hashes: BTreeMap<NodeId, String>,
}
impl Evaluation {
    /// Mesh result, or `None` when inspecting another output type.
    pub fn mesh(&self) -> Option<&EditMesh> {
        match self.value.as_ref() {
            GeometryValue::Mesh(g) => Some(&g.mesh),
            _ => None,
        }
    }
}

#[derive(Clone)]
struct Entry {
    key: [u8; 32],
    value: Arc<GeometryValue>,
    // A cache hit can report statistics without hashing the vertex buffers again.
    hash: String,
}

/// Per-instance cache. No global state, wall clock, platform random source or editor dependency.
#[derive(Default)]
pub struct Evaluator {
    cache: BTreeMap<NodeId, Entry>,
}
impl Evaluator {
    /// Release all cached geometry.
    pub fn clear(&mut self) {
        self.cache.clear();
    }
    /// Evaluate the selected output and its ancestors. Errors leave the previous cache intact.
    ///
    /// Node keys hash the operator's canonical JSON and ordered input names plus upstream keys.
    /// Canvas positions are excluded. Changing a parameter invalidates exactly its reachable
    /// descendants, even if the new parameter happens to produce equal output geometry.
    pub fn evaluate(&mut self, graph: &Graph) -> Result<Evaluation, GraphError> {
        let _span = tracing::info_span!("geometry_graph.evaluate", nodes = graph.nodes.len()).entered();
        let order = graph.validate()?;
        let mut needed = BTreeSet::new();
        let mut stack = vec![graph.output];
        while let Some(id) = stack.pop() {
            if needed.insert(id) {
                stack.extend(graph.nodes[&id].inputs.values().copied());
            }
        }
        let mut next: BTreeMap<NodeId, Entry> = BTreeMap::new();
        let mut executed = Vec::new();
        let mut cached = Vec::new();
        let mut total_elements = 0usize;
        for id in order.into_iter().filter(|id| needed.contains(id)) {
            let node = &graph.nodes[&id];
            let mut h = blake3::Hasher::new();
            h.update(b"regia.geometry_graph.node.v1");
            h.update(&serde_json::to_vec(&node.op).map_err(|e| GraphError::Invalid(e.to_string()))?);
            let mut inputs = BTreeMap::new();
            for (name, source) in &node.inputs {
                let upstream = next
                    .get(source)
                    .ok_or_else(|| GraphError::Connection("missing dependency".into()))?;
                h.update(&(name.len() as u64).to_le_bytes());
                h.update(name.as_bytes());
                h.update(&upstream.key);
                inputs.insert(name.as_str(), Arc::clone(&upstream.value));
            }
            let key = *h.finalize().as_bytes();
            let (value, cached_hash) =
                if let Some(entry) = self.cache.get(&id).filter(|entry| entry.key == key) {
                    cached.push(id);
                    (Arc::clone(&entry.value), Some(entry.hash.clone()))
                } else {
                    let value = super::operations::run(&node.op, &inputs)?;
                    value.validate()?;
                    executed.push(id);
                    (Arc::new(value), None)
                };
            total_elements = total_elements.saturating_add(value.elements());
            if total_elements > 4 * MAX_ELEMENTS {
                return Err(GraphError::Limit("aggregate cached geometry".into()));
            }
            let hash = cached_hash.unwrap_or_else(|| value.hash());
            next.insert(id, Entry { key, value, hash });
        }
        let output = next
            .get(&graph.output)
            .ok_or_else(|| GraphError::Connection("missing output".into()))?;
        let result = Evaluation {
            hash: output.hash.clone(),
            value: Arc::clone(&output.value),
            executed,
            cached,
            node_hashes: next
                .iter()
                .map(|(&id, e)| (id, blake3::Hash::from_bytes(e.key).to_hex().to_string()))
                .collect(),
        };
        self.cache = next;
        Ok(result)
    }
}
