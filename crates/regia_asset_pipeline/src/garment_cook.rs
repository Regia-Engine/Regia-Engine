// SPDX-License-Identifier: MPL-2.0
//! Loads a `.garment.ron` with every file it names (spec 55 § 11.3): the sim and visible meshes of its layers and
//! LODs, the volumetric part, the body collision mesh, the skeleton and the trained cloth model.
//!
//! Meshes go through the cloth cooker's glTF reader, so they weld and stay inside the project the same way. The
//! texture coordinates of a sim mesh come from the set its layer's sewing pattern names.

use std::path::Path;

use regia_core::math::{Affine3A, Mat4};
use regia_physics::cloth::garment::build::GarmentSkeleton;
use regia_physics::cloth::garment::lod::{GarmentAsset, GarmentLayerMesh, GarmentMeshes};
use regia_physics::cloth::garment::{GarmentError, GarmentSource, ModelRef, PatternRestKind};
use regia_physics::cloth::learned::weights::{ClothNetError, ClothNetWeights};

use crate::cloth_cook::{ClothCookError, SourceBound, gltf_err, read};

/// Why a garment did not load.
#[derive(Debug, thiserror::Error)]
pub enum GarmentCookError {
    /// A file is missing, or a glTF lacks what the garment names in it.
    #[error(transparent)]
    File(#[from] ClothCookError),
    /// The garment breaks a rule of its format.
    #[error(transparent)]
    Garment(#[from] GarmentError),
    /// The trained model is not valid.
    #[error(transparent)]
    Model(ClothNetError),
}

impl GarmentCookError {
    /// Stable lowercase code: the garment's own, or the cloth cooker's for a file.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::File(error) => error.code(),
            Self::Garment(error) => error.code(),
            Self::Model(error) => error.code(),
        }
    }
}

/// The trained model a garment names.
#[derive(Debug, Clone)]
pub struct GarmentModelFile {
    /// The path as the garment writes it.
    pub path: String,
    /// The weights, or why the file is refused: a garment without its model still runs on XPBD.
    pub weights: Result<ClothNetWeights, ClothNetError>,
}

/// A garment and the files it names.
#[derive(Debug, Clone)]
pub struct LoadedGarmentFile {
    /// The source as written.
    pub source: GarmentSource,
    /// The garment, ready to put on a body.
    pub asset: GarmentAsset,
    /// The meshes the garment was cooked from, to cook it again after an edit of the source.
    pub meshes: GarmentMeshes,
    /// The skeleton, when the garment names one.
    pub skeleton: Option<GarmentSkeleton>,
    /// The model, when the garment names one.
    pub model: Option<GarmentModelFile>,
}

/// Reads the garment at `source_path` and everything it names, relative to it.
///
/// # Errors
/// [`GarmentCookError`]: a file that cannot be read or is outside the project, a missing glTF node, or a rule of
/// the garment format. A trained model that is missing or damaged is not an error; it is in
/// [`LoadedGarmentFile::model`].
pub fn load_garment(source_path: &Path) -> Result<LoadedGarmentFile, GarmentCookError> {
    let text = String::from_utf8(read(source_path)?).map_err(|_| GarmentError::AssetInvalid {
        reason: "the file is not UTF-8".to_owned(),
    })?;
    let source = GarmentSource::from_ron_str(&text)?;
    let refs = SourceBound::of(source_path)?;
    let meshes = meshes(&source, &refs)?;
    let skeleton = source
        .skeleton
        .as_deref()
        .map(|file| skeleton(&refs, file))
        .transpose()?;
    let asset = GarmentAsset::cook(&source, &meshes, skeleton.as_ref())?;
    let model = source.model.as_ref().map(|model| GarmentModelFile {
        path: model.path.clone(),
        weights: weights(&refs, &model.path, &model.blake3),
    });
    Ok(LoadedGarmentFile {
        source,
        asset,
        meshes,
        skeleton,
        model,
    })
}

/// Reads the trained model at `model`, a path relative to the garment at `source_path`, and returns it with the
/// reference the garment stores for it.
///
/// # Errors
/// [`GarmentCookError`]: a file that cannot be read or is outside the project, or one that is not a valid model.
pub fn load_model(source_path: &Path, model: &str) -> Result<(ModelRef, ClothNetWeights), GarmentCookError> {
    let refs = SourceBound::of(source_path)?;
    let bytes = read(&refs.mesh_path(model)?)?;
    let weights = ClothNetWeights::from_bytes(&bytes).map_err(GarmentCookError::Model)?;
    let reference = ModelRef {
        path: model.to_owned(),
        blake3: ClothNetWeights::file_hash_hex(&bytes),
    };
    Ok((reference, weights))
}

fn meshes(source: &GarmentSource, refs: &SourceBound) -> Result<GarmentMeshes, GarmentCookError> {
    let mut layers = Vec::with_capacity(source.layers.len());
    for layer in &source.layers {
        layers.push(GarmentLayerMesh {
            sim: refs.sim_mesh_uv(&layer.sim_mesh, uv_set(layer.pattern_rest))?,
            render: layer
                .render_mesh
                .as_ref()
                .map(|mesh| refs.render_mesh(mesh))
                .transpose()?,
        });
    }
    let mut lods = Vec::with_capacity(source.lods.len());
    for lod in &source.lods {
        let mut meshes = Vec::with_capacity(lod.layers.len());
        for layer in &lod.layers {
            // The format's own check has already refused a LOD of a layer that does not exist.
            let set = source
                .layers
                .iter()
                .find(|l| l.name == layer.name)
                .map_or(0, |l| uv_set(l.pattern_rest));
            meshes.push(GarmentLayerMesh {
                sim: refs.sim_mesh_uv(&layer.sim_mesh, set)?,
                render: layer
                    .render_mesh
                    .as_ref()
                    .map(|mesh| refs.render_mesh(mesh))
                    .transpose()?,
            });
        }
        lods.push(meshes);
    }
    Ok(GarmentMeshes {
        layers,
        lods,
        trim: source
            .tets
            .as_ref()
            .map(|part| refs.sim_mesh_uv(&part.source, 0))
            .transpose()?,
        body: source
            .collision
            .body_mesh
            .as_ref()
            .map(|body| refs.sim_mesh_uv(&body.mesh, 0))
            .transpose()?,
    })
}

fn uv_set(pattern: PatternRestKind) -> u32 {
    match pattern {
        PatternRestKind::UvPattern { uv_set, .. } => u32::from(uv_set),
        PatternRestKind::RestMesh3d => 0,
    }
}

/// The joints of the first skin in the glTF `file`, in the skin's order. A skin without inverse bind matrices uses
/// the identity for every joint (glTF 2.0 § 3.7.3.1).
fn skeleton(refs: &SourceBound, file: &str) -> Result<GarmentSkeleton, GarmentCookError> {
    let path = refs.mesh_path(file)?;
    let bytes = read(&path)?;
    let (gltf, _) = crate::gltf_import::checked_parse_any_nodes(&bytes)
        .map_err(|error| gltf_err(&path, error.to_string()))?;
    crate::gltf_import::reject_hostile_uris_within(&gltf.document, path.parent(), &refs.bound)
        .map_err(|error| gltf_err(&path, error.to_string()))?;
    let (document, buffers) =
        crate::gltf_import::open_gltf_checked_any_nodes(&path).map_err(|error| gltf_err(&path, error))?;
    let skin = document
        .skins()
        .next()
        .ok_or_else(|| gltf_err(&path, "the file has no skin"))?;
    let inverse_binds: Vec<Mat4> = skin
        .reader(|buffer| buffers.get(buffer.index()).map(|data| &data.0[..]))
        .read_inverse_bind_matrices()
        .map(|matrices| matrices.map(|m| Mat4::from_cols_array_2d(&m)).collect())
        .unwrap_or_default();
    let joints = skin
        .joints()
        .enumerate()
        .map(|(index, joint)| {
            let name = joint
                .name()
                .ok_or_else(|| gltf_err(&path, format!("joint {index} of the skin has no name")))?;
            let inverse_bind = match inverse_binds.get(index) {
                Some(matrix) => Affine3A::from_mat4(*matrix),
                None if inverse_binds.is_empty() => Affine3A::IDENTITY,
                None => {
                    return Err(gltf_err(
                        &path,
                        format!("the skin has no inverse bind matrix for joint {name:?}"),
                    ));
                }
            };
            Ok((name.to_owned(), inverse_bind))
        })
        .collect::<Result<Vec<_>, ClothCookError>>()?;
    Ok(GarmentSkeleton::new(joints)?)
}

fn weights(refs: &SourceBound, file: &str, blake3: &str) -> Result<ClothNetWeights, ClothNetError> {
    let unreadable = |error: ClothCookError| ClothNetError::Invalid(error.to_string());
    let path = refs.mesh_path(file).map_err(unreadable)?;
    let bytes = read(&path).map_err(unreadable)?;
    ClothNetWeights::from_bytes_with_hash(&bytes, blake3)
}

#[cfg(test)]
mod tests;
