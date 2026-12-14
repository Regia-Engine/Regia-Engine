// SPDX-License-Identifier: MPL-2.0
//! A plant mesh read from a glTF or GLB file for the auto-rig and `regia foliage adopt` (spec 141
//! § 9.1, § 11.2, ADR-10995): every triangle primitive of the default scene in scene space (node
//! transforms applied), LOD 0 only (nodes named `<name>_LOD<n>` with `n` ≥ 1 are skipped, as the
//! plant export writes them), and the plant-export wind attributes `_WIND` / `_WIND_PIVOT` when
//! every primitive read carries them and its mesh says `regia_wind_layout: 1`
//! (`docs/formats/plant-wind.md`). The file is opened through the importer's checked open (hostile
//! headers, accessor ranges, URIs outside the file's folder).

use std::path::Path;

use regia_core::glam::{Mat4, Vec3};

use super::{PlantDynCookError, PlantMeshInput};
use crate::plant_export::WIND_LAYOUT;

/// A plant mesh from a file.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PlantMeshFile {
    /// Positions and triangles (no leaf flags: a glTF has none; the auto-rig finds the leaves).
    pub mesh: PlantMeshInput,
    /// `_WIND` per vertex, when the file carries layout 1 on every primitive.
    pub wind: Option<Vec<[f32; 4]>>,
    /// `_WIND_PIVOT` per vertex, with `wind`.
    pub wind_pivot: Option<Vec<[f32; 3]>>,
    /// Triangle primitives read.
    pub primitives: usize,
}

/// `<name>_LOD<n>` with `n` ≥ 1.
fn lower_lod(name: Option<&str>) -> bool {
    name.and_then(|n| n.rsplit_once("_LOD"))
        .filter(|(_, n)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        .is_some_and(|(_, n)| n.bytes().any(|b| b != b'0'))
}

/// Whether a mesh's extras say `regia_wind_layout: 1`.
fn wind_layout_1(mesh: &gltf::Mesh<'_>) -> bool {
    mesh.extras()
        .as_ref()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw.get()).ok())
        .and_then(|v| v.get("regia_wind_layout").and_then(serde_json::Value::as_u64))
        == Some(u64::from(WIND_LAYOUT))
}

struct Walk {
    depth: usize,
    visits: usize,
    /// Every primitive so far carried layout-1 wind attributes.
    wind_ok: bool,
}

/// The depth and visit limits of the importer's node walk.
const MAX_DEPTH: usize = 256;
const MAX_VISITS: usize = 1 << 20;

fn walk(
    node: &gltf::Node<'_>,
    parent: Mat4,
    buffers: &[gltf::buffer::Data],
    out: &mut PlantMeshFile,
    wind: &mut (Vec<[f32; 4]>, Vec<[f32; 3]>),
    state: &mut Walk,
) -> Result<(), String> {
    if state.depth > MAX_DEPTH {
        return Err(format!(
            "node {} is nested deeper than {MAX_DEPTH} levels (or is its own ancestor)",
            node.index()
        ));
    }
    state.visits += 1;
    if state.visits > MAX_VISITS {
        return Err(format!(
            "the node hierarchy is walked more than {MAX_VISITS} times"
        ));
    }
    if lower_lod(node.name()) {
        return Ok(());
    }
    let world = parent * Mat4::from_cols_array_2d(&node.transform().matrix());
    if let Some(mesh) = node.mesh() {
        let layout = wind_layout_1(&mesh);
        for primitive in mesh
            .primitives()
            .filter(|p| p.mode() == gltf::mesh::Mode::Triangles)
        {
            let get = |b: gltf::Buffer<'_>| buffers.get(b.index()).map(|d| &d.0[..]);
            let reader = primitive.reader(get);
            let Some(positions) = reader.read_positions() else {
                continue;
            };
            out.primitives += 1;
            let before = out.mesh.positions.len();
            out.mesh
                .positions
                .extend(positions.map(|p| world.transform_point3(Vec3::from_array(p)).to_array()));
            let too_many = || format!("mesh {}: more than u32::MAX vertices", mesh.index());
            let base = u32::try_from(before).map_err(|_| too_many())?;
            let count = u32::try_from(out.mesh.positions.len() - before).map_err(|_| too_many())?;
            base.checked_add(count).ok_or_else(too_many)?;
            let first_index = out.mesh.indices.len();
            match reader.read_indices() {
                Some(indices) => {
                    for i in indices.into_u32() {
                        if i >= count {
                            return Err(format!(
                                "mesh {} primitive {}: index {i} past its {count} vertices",
                                mesh.index(),
                                primitive.index()
                            ));
                        }
                        out.mesh.indices.push(base + i);
                    }
                }
                None => out.mesh.indices.extend(base..base + count),
            }
            let added = out.mesh.indices.len() - first_index;
            if !added.is_multiple_of(3) {
                return Err(format!(
                    "mesh {} primitive {}: {added} indices is not a whole number of triangles",
                    mesh.index(),
                    primitive.index()
                ));
            }
            // The wind attributes, when this primitive has both in layout 1.
            let w = primitive
                .get(&gltf::Semantic::Extras("WIND".into()))
                .and_then(|a| gltf::accessor::Iter::<[f32; 4]>::new(a, get));
            let pv = primitive
                .get(&gltf::Semantic::Extras("WIND_PIVOT".into()))
                .and_then(|a| gltf::accessor::Iter::<[f32; 3]>::new(a, get));
            match (layout, w, pv) {
                (true, Some(w), Some(pv)) if state.wind_ok => {
                    let w: Vec<[f32; 4]> = w.collect();
                    let pv: Vec<[f32; 3]> = pv
                        .map(|p| world.transform_point3(Vec3::from_array(p)).to_array())
                        .collect();
                    if w.len() == count as usize && pv.len() == count as usize {
                        wind.0.extend(w);
                        wind.1.extend(pv);
                    } else {
                        state.wind_ok = false;
                    }
                }
                _ => state.wind_ok = false,
            }
        }
    }
    state.depth += 1;
    for child in node.children() {
        walk(&child, world, buffers, out, wind, state)?;
    }
    state.depth -= 1;
    Ok(())
}

/// Reads a plant mesh from a `.gltf` or `.glb` file.
///
/// # Errors
///
/// [`PlantDynCookError::NotAPlant`] when the file does not open as a glTF, fails the importer's
/// checks, or holds no triangle; the message names the file.
pub fn load_plant_mesh(path: &Path) -> Result<PlantMeshFile, PlantDynCookError> {
    let _span = tracing::info_span!("plant_dynamics::load_mesh").entered();
    let not_a_plant = |m: String| PlantDynCookError::NotAPlant(format!("{}: {m}", path.display()));
    let (doc, buffers) = crate::gltf_import::open_gltf_checked(path).map_err(not_a_plant)?;
    let mut out = PlantMeshFile::default();
    let mut wind = (Vec::new(), Vec::new());
    let mut state = Walk {
        depth: 0,
        visits: 0,
        wind_ok: true,
    };
    if let Some(scene) = doc.default_scene().or_else(|| doc.scenes().next()) {
        for node in scene.nodes() {
            walk(&node, Mat4::IDENTITY, &buffers, &mut out, &mut wind, &mut state).map_err(not_a_plant)?;
        }
    }
    if out.mesh.indices.is_empty() {
        return Err(not_a_plant("no triangle primitive in the default scene".into()));
    }
    if state.wind_ok && wind.0.len() == out.mesh.positions.len() {
        out.wind = Some(wind.0);
        out.wind_pivot = Some(wind.1);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::lower_lod;

    #[test]
    fn lod_names() {
        assert!(lower_lod(Some("tree_LOD1")));
        assert!(lower_lod(Some("tree_LOD12")));
        assert!(!lower_lod(Some("tree_LOD0")));
        assert!(!lower_lod(Some("tree_LOD")));
        assert!(!lower_lod(Some("tree")));
        assert!(!lower_lod(None));
    }
}
