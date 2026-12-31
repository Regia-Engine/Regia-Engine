// SPDX-License-Identifier: MPL-2.0
//! Reads a plant file of [`crate::plant_export`] back for the scatter layer and its impostor check:
//! the level chain with one part per material, and the embedded capture atlas.
//!
//! The two crossed quads of the last level are left out. They are for programs that do not know the
//! `regia_impostor` extras; the scatter layer draws the atlas itself.

use std::path::Path;

use regia_procgen::plant::SlotKind;
use regia_render::LabMaterial;
use regia_terrain::scatter::impostor_check::{LoadedPlant, PlantLoadError, PlantSlotMesh};
use regia_terrain::scatter::impostor_import::{ImportedImpostor, ImpostorExtrasError};
use regia_terrain::{MAX_SCATTER_LODS, ScatterMeshAsset, ScatterMeshLod, ScatterMeshPart};

use crate::plant_captures::{SlotArrays, SlotMaterials, project_root_of, slot_mesh};

/// A plant file, ready for the scatter layer.
#[derive(Clone, Debug)]
pub struct ImportedPlant {
    /// LOD 0, one mesh per material, as the captures were baked.
    pub slots: Vec<PlantSlotMesh>,
    /// The level chain for a `ScatterLibrary`.
    pub mesh: ScatterMeshAsset,
    /// The embedded atlas (`None` for a plant exported without a billboard).
    pub impostor: Option<ImportedImpostor>,
}

/// A plant file that does not load.
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum PlantImportError {
    /// The file does not read, parse or pass the importer's checks.
    #[error("plant_unreadable: {0}")]
    Unreadable(String),
    /// The file is a model, but not one with `<name>_LOD<n>` levels.
    #[error("plant_invalid: {0}")]
    Invalid(String),
    /// The impostor block is broken.
    #[error(transparent)]
    Impostor(#[from] ImpostorExtrasError),
}

impl PlantImportError {
    /// The stable lowercase code.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Unreadable(_) => "plant_unreadable",
            Self::Invalid(_) => "plant_invalid",
            Self::Impostor(e) => e.code(),
        }
    }
}

/// Loads the plant at `path`, with the slot materials of the project that holds it. A slot the
/// project has no material for takes the file's own base color.
///
/// # Errors
///
/// [`PlantImportError`].
pub fn load_plant(path: &Path) -> Result<ImportedPlant, PlantImportError> {
    let _span = tracing::info_span!("plant_import", path = %path.display()).entered();
    let (document, buffers) = crate::gltf_import::open_gltf_checked(path)
        .map_err(|e| PlantImportError::Unreadable(format!("{}: {e}", path.display())))?;
    let bytes =
        std::fs::read(path).map_err(|e| PlantImportError::Unreadable(format!("{}: {e}", path.display())))?;
    // A `.gltf` text file has no binary chunk, and the exporter does not write one.
    let impostor = if bytes.starts_with(b"glTF") {
        ImportedImpostor::from_glb(&bytes)?
    } else {
        None
    };
    let root = project_root_of(path);
    let mut materials = SlotMaterials::new(root.as_deref());

    let mut levels: Vec<(u32, gltf::Node<'_>)> = document
        .nodes()
        .filter_map(|node| {
            let level = node.name()?.rsplit_once("_LOD")?.1.parse().ok()?;
            node.mesh().map(|_| (level, node))
        })
        .collect();
    levels.sort_by_key(|(level, _)| *level);
    levels.truncate(MAX_SCATTER_LODS);
    if levels.first().is_none_or(|(level, _)| *level != 0) {
        return Err(PlantImportError::Invalid(
            "the file has no `<name>_LOD0` node, so it is not an exported plant".into(),
        ));
    }

    // One entry per material of LOD 0, each with one mesh per level.
    let mut parts: Vec<(Option<usize>, LabMaterial, Vec<ScatterMeshLod>)> = Vec::new();
    let mut slots = Vec::new();
    for (k, (level, node)) in levels.iter().enumerate() {
        let screen_size = screen_size(node, *level);
        for (_, _, lods) in &mut parts {
            lods.push(empty_lod(screen_size));
        }
        for primitive in node.mesh().iter().flat_map(gltf::Mesh::primitives) {
            let source = primitive.material();
            let name = source.name().unwrap_or_default();
            if name.ends_with("_billboard") || primitive.mode() != gltf::mesh::Mode::Triangles {
                continue;
            }
            let at = parts.iter().position(|(m, _, _)| *m == source.index());
            let at = match at {
                Some(at) => at,
                None if k == 0 => {
                    let kind = if source.double_sided() {
                        SlotKind::Leaf
                    } else {
                        SlotKind::Bark
                    };
                    let mut slot = materials.get(name, kind);
                    if !slot.found {
                        slot.material.base_color = source.pbr_metallic_roughness().base_color_factor();
                    }
                    parts.push((source.index(), slot.material, vec![empty_lod(screen_size)]));
                    parts.len() - 1
                }
                // A material LOD 0 does not have was made up by another program for a far level.
                None => continue,
            };
            let (_, material, lods) = &mut parts[at];
            let slot = read_primitive(&primitive, &buffers, material.clone())?;
            if let Some(lod) = lods.last_mut() {
                let base = u32::try_from(lod.vertices.len())
                    .ok()
                    .filter(|base| base.checked_add(slot.vertices.len() as u32).is_some())
                    .ok_or_else(|| PlantImportError::Invalid("a level has too many vertices".into()))?;
                lod.indices.extend(slot.indices.iter().map(|i| base + i));
                lod.vertices.extend_from_slice(&slot.vertices);
            }
            if k == 0 {
                slots.push(slot);
            }
        }
    }
    if let Some(last) = levels.len().checked_sub(1) {
        for (_, _, lods) in &mut parts {
            lods[last].screen_size = 0.0;
        }
    }
    let mut parts = parts.into_iter();
    let Some((_, material, lods)) = parts.next() else {
        return Err(PlantImportError::Invalid("LOD 0 has no triangles".into()));
    };
    let mesh = ScatterMeshAsset {
        lods,
        material,
        parts: parts
            .map(|(_, material, lods)| ScatterMeshPart { lods, material })
            .collect(),
        shadow_lod: 0,
    };
    mesh.validate(&path.display().to_string())
        .map_err(|e| PlantImportError::Invalid(e.to_string()))?;
    Ok(ImportedPlant {
        slots,
        mesh,
        impostor,
    })
}

/// [`load_plant`] in the shape the agent's `PlantExportHook` takes: LOD 0 and the atlas.
///
/// # Errors
///
/// [`PlantImportError`]'s code, message and header field.
pub fn host_load_plant(path: &Path) -> Result<LoadedPlant, PlantLoadError> {
    load_plant(path)
        .map(|plant| (plant.slots, plant.impostor))
        .map_err(|e| PlantLoadError {
            code: e.code(),
            field: match &e {
                PlantImportError::Impostor(header) => Some(header.field),
                _ => None,
            },
            message: e.to_string(),
        })
}

fn empty_lod(screen_size: f32) -> ScatterMeshLod {
    ScatterMeshLod {
        vertices: Vec::new(),
        indices: Vec::new(),
        screen_size,
    }
}

/// The node's `lod_screen_size` extra, or the importer's default for the level.
fn screen_size(node: &gltf::Node<'_>, level: u32) -> f32 {
    node.extras()
        .as_ref()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw.get()).ok())
        .and_then(|extras| extras.get("lod_screen_size")?.as_f64())
        .map(|v| v as f32)
        .filter(|v| v.is_finite() && *v >= 0.0)
        .unwrap_or_else(|| crate::gltf_conventions::default_lod_screen_size(level))
}

fn read_primitive(
    primitive: &gltf::Primitive<'_>,
    buffers: &[gltf::buffer::Data],
    material: LabMaterial,
) -> Result<PlantSlotMesh, PlantImportError> {
    let reader = primitive.reader(|b| buffers.get(b.index()).map(|d| &d.0[..]));
    let positions: Vec<[f32; 3]> = reader
        .read_positions()
        .ok_or_else(|| PlantImportError::Invalid("a primitive has no positions".into()))?
        .collect();
    let normals: Vec<[f32; 3]> = reader.read_normals().into_iter().flatten().collect();
    let uvs: Vec<[f32; 2]> = reader
        .read_tex_coords(0)
        .map(|uv| uv.into_f32().collect())
        .unwrap_or_default();
    let colors: Vec<[f32; 4]> = reader
        .read_colors(0)
        .map(|c| c.into_rgba_f32().collect())
        .unwrap_or_default();
    let indices: Vec<u32> = match reader.read_indices() {
        Some(indices) => indices.into_u32().collect(),
        None => (0..positions.len() as u32).collect(),
    };
    if !indices.len().is_multiple_of(3) || indices.iter().any(|&i| i as usize >= positions.len()) {
        return Err(PlantImportError::Invalid(
            "a primitive's indices are not a triangle list of its vertices".into(),
        ));
    }
    Ok(slot_mesh(
        &SlotArrays {
            positions: &positions,
            normals: &normals,
            uvs: &uvs,
            colors: &colors,
            indices: &indices,
        },
        material,
    ))
}
