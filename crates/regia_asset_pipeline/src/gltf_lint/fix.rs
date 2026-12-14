// SPDX-License-Identifier: MPL-2.0
//! Conservative source repair: exact, same-winding, attribute-identical triangle copies.
//! This is stricter than lint's near-coincidence warning: author-visible differences stay intact.

use super::{GltfLintError, GltfLintSettings};
use base64::Engine;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

/// Repaired glTF JSON with embedded buffers. External image URIs remain relative to the source.
#[derive(Debug)]
pub struct GeometryFix {
    /// Complete UTF-8 `.gltf` document; write next to the source to preserve image URI resolution.
    pub json_bytes: Vec<u8>,
    /// Exact triangle copies removed.
    pub dropped_triangles: usize,
    /// Primitives receiving private replacement index accessors.
    pub changed_primitives: usize,
}

fn invalid(message: impl Into<String>) -> GltfLintError {
    GltfLintError::Geometry(message.into())
}

fn vertex_bytes(
    accessor: &gltf::Accessor<'_>,
    index: usize,
    buffers: &[gltf::buffer::Data],
) -> Result<Vec<u8>, GltfLintError> {
    if accessor.sparse().is_some() {
        return Err(invalid("repair refuses sparse vertex attributes"));
    }
    let view = accessor
        .view()
        .ok_or_else(|| invalid("repair requires a vertex buffer view"))?;
    let size = accessor.size();
    let stride = view.stride().unwrap_or(size);
    let start = index
        .checked_mul(stride)
        .and_then(|n| n.checked_add(accessor.offset()))
        .and_then(|n| n.checked_add(view.offset()))
        .ok_or_else(|| invalid("vertex offset overflow"))?;
    let end = start
        .checked_add(size)
        .ok_or_else(|| invalid("vertex size overflow"))?;
    buffers
        .get(view.buffer().index())
        .and_then(|b| b.0.get(start..end))
        .map(<[u8]>::to_vec)
        .ok_or_else(|| invalid("vertex attribute exceeds its buffer"))
}

/// Prepare exact duplicate-triangle repair without writing any source file.
///
/// All attributes (including colors, tangents, skin and morph streams) must match byte for byte.
/// Reverse winding is retained. Each primitive gets its own new index accessor, so shared
/// accessors, materials and vertex buffers are never edited. Non-triangle topology is retained.
///
/// # Errors
/// Checked-loader limits/errors, malformed vertex/index data, sparse attributes or primitive
/// extensions whose per-triangle semantics cannot be preserved. Never returns a partial repair.
pub fn drop_coincident(path: &Path, settings: &GltfLintSettings) -> Result<GeometryFix, GltfLintError> {
    settings.validate()?;
    let _span = tracing::info_span!("gltf.drop_coincident").entered();
    let mut budget = crate::content_lint::ContentBudget::new(settings.input_limits.clone(), &|| false);
    // Preserve raw authoring metadata that glTF's typed Document can legitimately ignore.
    // Reject geometry normalization here: raw accessor/view references must remain unchanged.
    let snapshot = crate::content_lint::io::metadata(path, &mut budget)?;
    crate::content_lint::json::admit(&snapshot.json, &mut budget)?;
    let mut root: Value = serde_json::from_slice(&snapshot.json).map_err(|e| invalid(e.to_string()))?;
    if root.get("accessors").and_then(Value::as_array).is_some_and(|a| {
        a.iter()
            .any(|a| a.get("sparse").is_some() || a.get("bufferView").is_none())
    }) {
        return Err(invalid("repair refuses sparse or implicit accessor data"));
    }
    for key in ["extensionsUsed", "extensionsRequired"] {
        if root
            .get(key)
            .and_then(Value::as_array)
            .is_some_and(|v| v.iter().any(|v| v == "KHR_mesh_quantization"))
        {
            return Err(invalid("repair refuses quantized geometry"));
        }
    }
    for key in ["buffers", "bufferViews", "accessors"] {
        if root.get(key).and_then(Value::as_array).is_some_and(|v| {
            v.iter().any(|v| {
                v.get("extensions")
                    .and_then(Value::as_object)
                    .is_some_and(|e| !e.is_empty())
            })
        }) {
            return Err(invalid("repair refuses buffer/view/accessor extensions"));
        }
    }
    let (document, buffers) = crate::open_gltf_bounded(path, &mut budget)?;
    snapshot.source.verify()?;
    if buffers.len() != root.get("buffers").and_then(Value::as_array).map_or(0, Vec::len) {
        return Err(invalid("repair refuses normalized buffer layouts"));
    }
    let mut replacements = Vec::new();
    let (mut vertices, mut triangles, mut dropped) = (0usize, 0usize, 0usize);
    for mesh in document.meshes() {
        for primitive in mesh.primitives() {
            budget.checkpoint()?;
            if primitive.mode() != gltf::mesh::Mode::Triangles {
                continue;
            }
            if root["meshes"][mesh.index()]["primitives"][primitive.index()]
                .get("extensions")
                .and_then(Value::as_object)
                .is_some_and(|m| !m.is_empty())
            {
                return Err(invalid("repair refuses primitive extensions"));
            }
            if root["meshes"][mesh.index()]["primitives"][primitive.index()]["targets"]
                .as_array()
                .is_some_and(|targets| {
                    targets.iter().any(|target| {
                        target.as_object().is_none_or(|attributes| {
                            attributes
                                .keys()
                                .any(|key| !matches!(key.as_str(), "POSITION" | "NORMAL" | "TANGENT"))
                        })
                    })
                })
            {
                return Err(invalid("repair refuses unknown morph target streams"));
            }
            let vertex_count = primitive
                .get(&gltf::Semantic::Positions)
                .ok_or_else(|| invalid("missing POSITION"))?
                .count();
            super::charge(&mut vertices, vertex_count, settings.max_vertices, "max_vertices")?;
            let index_count = primitive.indices().map_or(vertex_count, |a| a.count());
            if !index_count.is_multiple_of(3) {
                return Err(invalid("incomplete triangle"));
            }
            super::charge(
                &mut triangles,
                index_count / 3,
                settings.max_triangles,
                "max_triangles",
            )?;
            budget.decoded(crate::content_lint::product(vertex_count as u64, 12)?)?;
            budget.decoded(crate::content_lint::product(index_count as u64, 8)?)?;
            let reader = primitive.reader(|b| buffers.get(b.index()).map(|v| v.0.as_slice()));
            let positions = reader
                .read_positions()
                .ok_or_else(|| invalid("missing POSITION"))?
                .collect::<Vec<_>>();
            if positions.iter().flatten().any(|v| !v.is_finite()) {
                return Err(invalid("non-finite POSITION"));
            }
            let indices: Vec<u32> = match reader.read_indices() {
                Some(i) => i.into_u32().collect(),
                None if primitive.indices().is_none() => (0..u32::try_from(positions.len())
                    .map_err(|_| invalid("vertex count overflow"))?)
                    .collect(),
                None => return Err(invalid("unreadable indices")),
            };
            let (faces, tail) = indices.as_chunks::<3>();
            if !tail.is_empty() {
                return Err(invalid("incomplete triangle"));
            }
            let mut streams: Vec<_> = primitive.attributes().map(|(_, a)| a).collect();
            for target in primitive.morph_targets() {
                streams.extend(target.positions());
                streams.extend(target.normals());
                streams.extend(target.tangents());
            }
            if streams.iter().any(|a| a.count() != positions.len()) {
                return Err(invalid("vertex stream count mismatch"));
            }
            let stride = streams.iter().try_fold(0_u64, |n, a| {
                n.checked_add(a.size() as u64)
                    .ok_or_else(|| invalid("attribute size overflow"))
            })?;
            budget.decoded(crate::content_lint::product(vertex_count as u64, stride)?)?;
            budget.work(crate::content_lint::product(
                vertex_count as u64,
                streams.len() as u64,
            )?)?;
            let mut vertex_keys = BTreeMap::new();
            let mut ids = Vec::with_capacity(positions.len());
            for i in 0..positions.len() {
                let mut key = Vec::new();
                for a in &streams {
                    key.extend(vertex_bytes(a, i, &buffers)?);
                }
                let next = vertex_keys.len();
                let id = *vertex_keys.entry(key).or_insert(next);
                ids.push(id);
            }
            let mut seen = BTreeSet::new();
            let mut keep = Vec::with_capacity(indices.len());
            for &face in faces {
                if face.iter().any(|&i| i as usize >= ids.len()) {
                    return Err(invalid("index exceeds vertex count"));
                }
                let [a, b, c] = face.map(|i| ids[i as usize]);
                let [p, q, r] = face.map(|i| positions[i as usize].map(f64::from));
                let u = [0, 1, 2].map(|i| q[i] - p[i]);
                let v = [0, 1, 2].map(|i| r[i] - p[i]);
                let zero_area = [
                    u[1] * v[2] - u[2] * v[1],
                    u[2] * v[0] - u[0] * v[2],
                    u[0] * v[1] - u[1] * v[0],
                ]
                .iter()
                .all(|n| *n == 0.0);

                // Cyclic permutations preserve winding. Sorting all three would delete back faces.
                let key = [[a, b, c], [b, c, a], [c, a, b]]
                    .into_iter()
                    .min()
                    .ok_or_else(|| invalid("empty face"))?;
                if zero_area || a == b || b == c || a == c || seen.insert(key) {
                    keep.extend_from_slice(&face);
                } else {
                    dropped += 1;
                }
            }
            if keep.len() != indices.len() {
                replacements.push((mesh.index(), primitive.index(), keep));
            }
        }
    }
    // Embed the normalized loader's buffers, including an original GLB's BIN chunk.
    for data in &buffers {
        budget.decoded(crate::content_lint::product(
            (data.0.len() as u64).div_ceil(3),
            4,
        )?)?;
    }
    for (i, data) in buffers.iter().enumerate() {
        root["buffers"][i]["uri"] = json!(format!(
            "data:application/octet-stream;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&data.0)
        ));
        root["buffers"][i]["byteLength"] = json!(data.0.len());
    }
    let changed = replacements.len();
    for (mesh, primitive, indices) in replacements {
        let byte_count = crate::content_lint::product(indices.len() as u64, 4)?;
        budget.decoded(byte_count)?;
        budget.decoded(crate::content_lint::product(byte_count.div_ceil(3), 4)?)?;
        let bytes: Vec<u8> = indices.iter().flat_map(|i| i.to_le_bytes()).collect();
        let buffer = array(&mut root, "buffers")?.len();
        array(&mut root,"buffers")?.push(json!({"byteLength":bytes.len(),"uri":format!("data:application/octet-stream;base64,{}",base64::engine::general_purpose::STANDARD.encode(&bytes))}));
        let view = array(&mut root, "bufferViews")?.len();
        array(&mut root, "bufferViews")?
            .push(json!({"buffer":buffer,"byteOffset":0,"byteLength":bytes.len(),"target":34963}));
        let accessor = array(&mut root, "accessors")?.len();
        array(&mut root, "accessors")?
            .push(json!({"bufferView":view,"componentType":5125,"count":indices.len(),"type":"SCALAR"}));
        root["meshes"][mesh]["primitives"][primitive]["indices"] = json!(accessor);
    }
    let json_bytes = serde_json::to_vec_pretty(&root).map_err(|e| invalid(e.to_string()))?;
    if json_bytes.len() as u64 > settings.input_limits.max_json_bytes {
        return Err(GltfLintError::Limit(
            "repaired embedded JSON exceeds max_json_bytes".into(),
        ));
    }
    Ok(GeometryFix {
        json_bytes,
        dropped_triangles: dropped,
        changed_primitives: changed,
    })
}

fn array<'a>(root: &'a mut Value, key: &str) -> Result<&'a mut Vec<Value>, GltfLintError> {
    if root.get(key).is_none() {
        root[key] = json!([]);
    }
    root[key]
        .as_array_mut()
        .ok_or_else(|| invalid(format!("{key} must be an array")))
}

impl GeometryFix {
    /// Atomically publish a new `.gltf` next to its source, preserving relative image URIs.
    /// Existing output paths are refused, including the input itself and symbolic links.
    ///
    /// # Errors
    /// Invalid output extension/directory, IO failure, or an existing destination.
    pub fn write_new_next_to(&self, source: &Path, output: &Path) -> std::io::Result<()> {
        use std::io::{Error, ErrorKind, Write};
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let source = std::fs::canonicalize(source)?;
        let parent = output
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let parent = std::fs::canonicalize(parent)?;
        if output.extension().and_then(|v| v.to_str()) != Some("gltf")
            || source.parent() != Some(parent.as_path())
        {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "output must be a .gltf file next to the source",
            ));
        }
        let tmp = parent.join(format!(
            ".regia-geometry-{}-{}.tmp",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        let result = file
            .write_all(&self.json_bytes)
            .and_then(|()| file.sync_all())
            .and_then(|()| std::fs::hard_link(&tmp, output));
        drop(file);
        let cleanup = std::fs::remove_file(&tmp);
        result.and(cleanup)
    }
}
