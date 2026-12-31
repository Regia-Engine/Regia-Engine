// SPDX-License-Identifier: MPL-2.0
//! Mesh layers as GI bake inputs (spec 26 § 2a.6 "Bake", ADR-10060).
//!
//! `.bake.ron` v1 mesh sources are files, and the bake already loads cooked meshes (`.fckd`). So
//! the layers join the bake without a description shape change:
//! - every chunk's LOD 0 is the cooked `CookedMesh` sub-asset the level cook wrote
//!   (`meshlayers/<layer>/<x>_<z>/lod0` under the map id, [`super::stream::chunk_lod_asset_id`]),
//!   read from the cooked directory: [`TerrainMeshLayers::bake_chunks`];
//! - the open mouths' bands and collars are built at load from the canonical section and the
//!   heights, so they are not cook products: the exporter writes each one as a cooked mesh file
//!   ([`reference_piece_cooked_file`]) next to the description and names it.

use std::path::{Path, PathBuf};

use regia_asset::{
    AssetId, AssetTypeTag, COOKED_FORMAT_VERSION, COOKED_MESH_FORMAT_VERSION, CookedHeader, CookedIndexWidth,
    CookedMesh, CookedMeshLod, CookedSubmesh, DEFAULT_SKIN_INFLUENCES, LOD_METRIC_ERROR, encode_cooked_file,
    pack_importer_version,
};

use super::{LayerReferencePiece, TerrainMeshLayers};

/// The importer version written into a [`reference_piece_cooked_file`] header (the piece
/// encoding's version: bump it when the encoding changes).
pub const REFERENCE_PIECE_IMPORTER: (u32, u32, u32) = (1, 0, 0);

/// One layer chunk's LOD 0 as a bake input (ADR-10060).
#[derive(Clone, Debug, PartialEq)]
pub struct LayerBakeChunk {
    /// The layer's id.
    pub layer: String,
    /// Chunk column.
    pub x: u32,
    /// Chunk row.
    pub z: u32,
    /// The sub-asset path under the map id (`meshlayers/<layer>/<x>_<z>/lod0`).
    pub asset_path: String,
    /// The cooked LOD 0 mesh id.
    pub mesh: AssetId,
    /// The cooked file (`<dir>/<id>.fckd`), or `None` when no cooked directory is known.
    pub file: Option<PathBuf>,
    /// The chunk's world bounds, meters (`[min, max]`).
    pub bounds: [[f32; 3]; 2],
    /// LOD 0 triangles.
    pub triangles: u32,
    /// Linear albedo of the default rock when the layer names no material, else `None` (the
    /// bake's default albedo applies: it samples no textures).
    pub albedo: Option<[f32; 3]>,
}

/// Linear albedo of the engine's default rock (the layer chunk material of a layer that names
/// none), for the bake, which samples no textures.
#[must_use]
pub fn layer_rock_albedo() -> [f32; 3] {
    let c = super::stream::layer_chunk_material().base_color;
    [c[0], c[1], c[2]]
}

impl TerrainMeshLayers {
    /// Every chunk of every layer at LOD 0, in layer order then the cooked `(z, x)` order, as bake
    /// inputs (ADR-10060). The whole map, not the drawn set: a bake has no eye. Files are under
    /// the layers' own `chunk_dir` when they have one (the level loader's cooked directory), else
    /// under `fallback_dir` (the asset server's cache). Empty without a presentation section; a
    /// chunk without a LOD is left out.
    #[must_use]
    pub fn bake_chunks(&self, fallback_dir: Option<&Path>) -> Vec<LayerBakeChunk> {
        let Some(cooked) = self.presentation() else {
            return Vec::new();
        };
        let dir = self.chunk_dir().or(fallback_dir);
        let rock = layer_rock_albedo();
        let mut out = Vec::new();
        for layer in &cooked.layers {
            let albedo = layer.material.trim().is_empty().then_some(rock);
            for chunk in &layer.chunks {
                let Some(lod0) = chunk.lods.first() else {
                    continue;
                };
                out.push(LayerBakeChunk {
                    layer: layer.id.clone(),
                    x: chunk.x,
                    z: chunk.z,
                    asset_path: super::stream::chunk_lod_asset_path(&layer.id, chunk.x, chunk.z, 0),
                    mesh: lod0.mesh,
                    file: dir.map(|d| {
                        regia_asset::cook_set::resolve(&d.join(regia_asset::cooked_file_name(lod0.mesh)))
                    }),
                    bounds: chunk.bounds,
                    triangles: lod0.triangles,
                    albedo,
                });
            }
        }
        out
    }
}

fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

/// The cooked `CookedMesh` file of one reference piece (an open mouth's band and throat, or its
/// collar), as a bake input (ADR-10060): three vertices per triangle in world meters with the
/// triangle's flat normal (its winding's), zero UVs, one LOD and one submesh, under `id`. The
/// bytes depend only on the triangles and `id`, so an unchanged piece writes the same file.
///
/// # Errors
///
/// A piece without triangles, or one whose mesh does not validate or encode.
pub fn reference_piece_cooked_file(piece: &LayerReferencePiece, id: AssetId) -> Result<Vec<u8>, String> {
    if piece.triangles.is_empty() {
        return Err(format!("mouth {:?}: the piece has no triangles", piece.hole));
    }
    let vertices = piece.triangles.len() * 3;
    let mut positions = Vec::with_capacity(vertices * 12);
    let mut normals = Vec::with_capacity(vertices * 8);
    let mut min = [f32::INFINITY; 3];
    let mut max = [f32::NEG_INFINITY; 3];
    for t in &piece.triangles {
        let mut n = cross(sub(t[1], t[0]), sub(t[2], t[0]));
        let l = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
        n = if l > 0.0 && l.is_finite() {
            [n[0] / l, n[1] / l, n[2] / l]
        } else {
            [0.0, 1.0, 0.0]
        };
        let (ex, ey) = regia_asset::encode_octahedral_normal(n);
        for p in t {
            for (i, c) in p.iter().enumerate() {
                positions.extend_from_slice(&c.to_le_bytes());
                min[i] = min[i].min(*c);
                max[i] = max[i].max(*c);
            }
            for w in [ex, ey, 0, 1] {
                normals.extend_from_slice(&w.to_le_bytes());
            }
        }
    }
    let wide = vertices > usize::from(u16::MAX);
    let mut indices = Vec::with_capacity(vertices * if wide { 4 } else { 2 });
    for i in 0..vertices {
        if wide {
            indices.extend_from_slice(&(i as u32).to_le_bytes());
        } else {
            indices.extend_from_slice(&(i as u16).to_le_bytes());
        }
    }
    let center = [
        (min[0] + max[0]) * 0.5,
        (min[1] + max[1]) * 0.5,
        (min[2] + max[2]) * 0.5,
    ];
    let half = sub(max, center);
    let radius = (half[0] * half[0] + half[1] * half[1] + half[2] * half[2]).sqrt();
    let length = indices.len() as u32;
    let mesh = CookedMesh {
        aabb_min: min,
        aabb_max: max,
        bounding_sphere: [center[0], center[1], center[2], radius],
        stream_positions: positions,
        stream_normals_tangents: normals,
        stream_uv0: vec![0; vertices * 4],
        indices,
        index_width: if wide {
            CookedIndexWidth::U32
        } else {
            CookedIndexWidth::U16
        },
        vertex_count: vertices as u32,
        lods: vec![CookedMeshLod {
            screen_relative_size: 0.0,
            index_byte_offset: 0,
            index_byte_length: length,
        }],
        submeshes: vec![CookedSubmesh {
            index_byte_offset: 0,
            index_byte_length: length,
            material_slot: 0,
        }],
        lod_metric: LOD_METRIC_ERROR,
        format_version: COOKED_MESH_FORMAT_VERSION,
        skin: None,
        stream_color0: Vec::new(),
        morph_targets: Vec::new(),
        skin_influences: DEFAULT_SKIN_INFLUENCES,
        stream_uv1: Vec::new(),
        deform_weights: Vec::new(),
        stream_curvature: Vec::new(),
    };
    mesh.validate()
        .map_err(|e| format!("mouth {:?}: {e}", piece.hole))?;
    let payload = mesh
        .to_postcard()
        .map_err(|e| format!("mouth {:?}: {e}", piece.hole))?;
    let (major, minor, patch) = REFERENCE_PIECE_IMPORTER;
    let header = CookedHeader {
        format_version: COOKED_FORMAT_VERSION,
        type_tag: AssetTypeTag::mesh().0,
        asset_id: id,
        importer_version: pack_importer_version(major, minor, patch),
        dependencies: Vec::new(),
        payload_len: payload.len() as u64,
    };
    encode_cooked_file(&header, &payload).map_err(|e| format!("mouth {:?}: {e}", piece.hole))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn piece(triangles: Vec<[[f32; 3]; 3]>) -> LayerReferencePiece {
        LayerReferencePiece {
            key: super::super::REFERENCE_PIECE_TAG,
            hole: "m".into(),
            collar: false,
            triangles,
        }
    }

    /// The written file loads back through the cooked mesh loader the bake uses
    /// (`regia_asset::load_mesh_bytes`) with the same triangles, bit for bit, and normals that
    /// agree with the winding (the bake re-winds a part against its normals).
    #[test]
    fn a_piece_file_loads_back_with_its_triangles() {
        let tris = vec![
            [[0.0, 1.0, 0.0], [0.0, 1.0, 2.0], [3.0, 1.0, 0.0]],
            [[-1.5, -2.25, 4.0], [7.0, 0.5, -3.0], [2.0, 9.0, 1.0]],
        ];
        let id = AssetId::sub_asset(AssetId::NIL, "meshlayers/bake/0/band");
        let bytes = reference_piece_cooked_file(&piece(tris.clone()), id).expect("encode");
        assert_eq!(
            bytes,
            reference_piece_cooked_file(&piece(tris.clone()), id).expect("again"),
            "deterministic bytes"
        );
        let loaded = regia_asset::load_mesh_bytes(&bytes).expect("the bake's loader reads it");
        assert_eq!(loaded.header.asset_id, id);
        let m = &loaded.mesh;
        assert_eq!(m.indices.len(), 6);
        for (t, tri) in tris.iter().enumerate() {
            let face = cross(sub(tri[1], tri[0]), sub(tri[2], tri[0]));
            for (k, p) in tri.iter().enumerate() {
                let v = m.indices[t * 3 + k] as usize;
                assert_eq!(m.positions[v], *p, "triangle {t} corner {k}");
                let n = m.normals[v];
                let d = n[0] * face[0] + n[1] * face[1] + n[2] * face[2];
                assert!(d > 0.0, "triangle {t}: normal {n:?} against the winding {face:?}");
            }
        }
        assert!(reference_piece_cooked_file(&piece(Vec::new()), id).is_err());
    }
}
