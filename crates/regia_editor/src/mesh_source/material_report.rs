// SPDX-License-Identifier: MPL-2.0
//! Truthful loaded-material map reporting for glTF/GLB models loaded by [`super`].
//!
//! [`crate::model_report::ModelReport::maps`] inspects source glTF JSON slot assignments and
//! source image dimensions. This module reports what the viewer's material loader actually
//! decoded and bound onto each runtime [`regia_render::LabMaterial`]: a JSON reference whose
//! image is missing, uses an unsupported pixel format, mismatches packed ORM dimensions, or was
//! dropped by a base-color neutral fallback is never reported as bound.

use std::collections::HashMap;
use std::sync::Arc;

use regia_render::{CpuMaterial, LabMaterial};
use serde::{Deserialize, Serialize};

use crate::model_report::MapSlot;

use super::{GltfSource, gltf_image_rgba};

/// Actual binding outcome for one material texture slot after the viewer loader runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoadedMapStatus {
    /// No texture was assigned to this slot in the glTF material.
    Unassigned,
    /// The requested image decoded and bound onto the runtime material.
    Bound,
    /// The requested glTF image index was absent from the decoded image table.
    Missing,
    /// The requested image decoded to a pixel format the viewer loader does not bind (the viewer
    /// loader binds 8-bit formats only).
    Unsupported,
    /// The requested image could not be bound onto the runtime material (invalid pixel data,
    /// packed ORM mismatch, base-color fallback, or material unused by visible geometry).
    Failed,
}

impl LoadedMapStatus {
    /// Stable lowercase status name (`unassigned`, `bound`, `missing`, `unsupported`, `failed`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unassigned => "unassigned",
            Self::Bound => "bound",
            Self::Missing => "missing",
            Self::Unsupported => "unsupported",
            Self::Failed => "failed",
        }
    }
}

/// Reason code when a referenced glTF image index is absent from the decoded image table.
pub const MAP_REASON_IMAGE_MISSING: &str = "image_missing";
/// Reason code when a glTF image uses a pixel format the viewer loader does not bind (e.g. 16-bit).
pub const MAP_REASON_UNSUPPORTED_FORMAT: &str = "unsupported_image_format";
/// Reason code when a glTF image has zero dimensions or a mismatched pixel buffer length.
pub const MAP_REASON_INVALID_DATA: &str = "invalid_image_data";
/// Reason code when a separate occlusion map does not match the metallic-roughness map dimensions.
pub const MAP_REASON_OCCLUSION_SIZE_MISMATCH: &str = "occlusion_size_mismatch";
/// Reason code when the metallic-roughness image failed so the packed ORM texture could not be built.
pub const MAP_REASON_ORM_PACK_FAILED: &str = "orm_pack_failed";
/// Reason code when the base-color map failed and the runtime material fell back to neutral grey.
pub const MAP_REASON_BASE_COLOR_FALLBACK: &str = "base_color_fallback";
/// Reason code when no visible kept part of the loaded model uses the material.
pub const MAP_REASON_MATERIAL_UNUSED: &str = "material_unused";
/// Reason code when a requested texture slot is unexpectedly unbound on the runtime material.
pub const MAP_REASON_NOT_BOUND: &str = "not_bound";

/// Loader-side binding report for one texture slot of one glTF material.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoadedMapReport {
    /// Material name (`material <index>` when unnamed in the glTF document).
    pub material: String,
    /// Index of the material in the glTF document.
    pub material_index: usize,
    /// Texture slot on the material.
    pub slot: MapSlot,
    /// Whether the glTF material JSON assigned a texture to this slot.
    pub requested: bool,
    /// Whether the loader actually decoded and bound a texture onto the runtime material.
    pub bound: bool,
    /// Detailed binding status.
    pub status: LoadedMapStatus,
    /// Decoded `(width, height)` of the bound runtime texture (`None` whenever `bound` is false).
    pub size: Option<(u32, u32)>,
    /// glTF image index referenced by the material JSON, when `requested` is true.
    pub image: Option<usize>,
    /// Whether any visible kept part of the loaded model draws with this material.
    pub used: bool,
    /// Lowercase ASCII reason code when `requested` is true and `bound` is false.
    pub reason: Option<String>,
}

impl LoadedMapReport {
    /// Whether a used material requested this slot and the loader failed to bind it.
    #[must_use]
    pub const fn is_failure(&self) -> bool {
        self.used && self.requested && !self.bound
    }

    /// Whether this row reports a normal-map binding failure on a used material.
    #[must_use]
    pub const fn is_normal_failure(&self) -> bool {
        matches!(self.slot, MapSlot::Normal) && self.is_failure()
    }
}

/// Checks whether glTF image `index` can be decoded by the viewer loader's 8-bit image path.
fn diagnose_gltf_image(
    images: &[gltf::image::Data],
    index: usize,
) -> Result<(u32, u32), (LoadedMapStatus, &'static str)> {
    use gltf::image::Format;
    let Some(data) = images.get(index) else {
        return Err((LoadedMapStatus::Missing, MAP_REASON_IMAGE_MISSING));
    };
    let supported_format = matches!(
        data.format,
        Format::R8 | Format::R8G8 | Format::R8G8B8 | Format::R8G8B8A8
    );
    if !supported_format {
        return Err((LoadedMapStatus::Unsupported, MAP_REASON_UNSUPPORTED_FORMAT));
    }
    if data.width == 0 || data.height == 0 || gltf_image_rgba(data).is_none() {
        return Err((LoadedMapStatus::Failed, MAP_REASON_INVALID_DATA));
    }
    Ok((data.width, data.height))
}

/// Builds the five-slot [`LoadedMapReport`] rows for one glTF material from the document JSON,
/// the decoded glTF images, and the actual runtime [`LabMaterial`] built for visible parts.
pub(crate) fn report_gltf_material_maps(
    material_name: &str,
    material_index: usize,
    document: &gltf::Document,
    images: &[gltf::image::Data],
    resolved: Option<&LabMaterial>,
    used: bool,
) -> Vec<LoadedMapReport> {
    let gltf_material = document.materials().nth(material_index);
    let base_color_idx = gltf_material.as_ref().and_then(|m| {
        m.pbr_metallic_roughness()
            .base_color_texture()
            .map(|t| t.texture().source().index())
    });
    let normal_idx = gltf_material
        .as_ref()
        .and_then(|m| m.normal_texture().map(|t| t.texture().source().index()));
    let mr_idx = gltf_material.as_ref().and_then(|m| {
        m.pbr_metallic_roughness()
            .metallic_roughness_texture()
            .map(|t| t.texture().source().index())
    });
    let ao_idx = gltf_material
        .as_ref()
        .and_then(|m| m.occlusion_texture().map(|t| t.texture().source().index()));
    let emissive_idx = gltf_material
        .as_ref()
        .and_then(|m| m.emissive_texture().map(|t| t.texture().source().index()));

    let slots = [
        (MapSlot::BaseColor, base_color_idx),
        (MapSlot::Normal, normal_idx),
        (MapSlot::Orm, mr_idx),
        (MapSlot::Occlusion, ao_idx),
        (MapSlot::Emissive, emissive_idx),
    ];

    let base_fallback = resolved.is_some_and(|mat| base_color_idx.is_some() && mat.albedo.is_none());

    let mut out = Vec::with_capacity(slots.len());
    for (slot, image) in slots {
        let Some(img_idx) = image else {
            out.push(LoadedMapReport {
                material: material_name.to_string(),
                material_index,
                slot,
                requested: false,
                bound: false,
                status: LoadedMapStatus::Unassigned,
                size: None,
                image: None,
                used,
                reason: None,
            });
            continue;
        };

        let (bound, status, size, reason) = if !used {
            match diagnose_gltf_image(images, img_idx) {
                Err((err_status, err_reason)) => (false, err_status, None, Some(err_reason)),
                Ok(_) => (
                    false,
                    LoadedMapStatus::Failed,
                    None,
                    Some(MAP_REASON_MATERIAL_UNUSED),
                ),
            }
        } else if let Some(mat) = resolved {
            evaluate_bound_slot(slot, img_idx, mr_idx, base_fallback, images, mat)
        } else {
            (false, LoadedMapStatus::Failed, None, Some(MAP_REASON_NOT_BOUND))
        };

        out.push(LoadedMapReport {
            material: material_name.to_string(),
            material_index,
            slot,
            requested: true,
            bound,
            status,
            size,
            image: Some(img_idx),
            used,
            reason: reason.map(str::to_string),
        });
    }
    out
}

fn evaluate_bound_slot(
    slot: MapSlot,
    img_idx: usize,
    mr_idx: Option<usize>,
    base_fallback: bool,
    images: &[gltf::image::Data],
    mat: &LabMaterial,
) -> (bool, LoadedMapStatus, Option<(u32, u32)>, Option<&'static str>) {
    let fallback_or_image_err =
        |idx: usize| -> (bool, LoadedMapStatus, Option<(u32, u32)>, Option<&'static str>) {
            match diagnose_gltf_image(images, idx) {
                Err((status, reason)) => (false, status, None, Some(reason)),
                Ok(_) if base_fallback => (
                    false,
                    LoadedMapStatus::Failed,
                    None,
                    Some(MAP_REASON_BASE_COLOR_FALLBACK),
                ),
                Ok(_) => (false, LoadedMapStatus::Failed, None, Some(MAP_REASON_NOT_BOUND)),
            }
        };

    match slot {
        MapSlot::BaseColor => match mat.albedo.as_ref() {
            Some(tex) => (true, LoadedMapStatus::Bound, Some((tex.width, tex.height)), None),
            None => match diagnose_gltf_image(images, img_idx) {
                Err((status, reason)) => (false, status, None, Some(reason)),
                Ok(_) => (false, LoadedMapStatus::Failed, None, Some(MAP_REASON_NOT_BOUND)),
            },
        },
        MapSlot::Normal => match mat.normal_map.as_ref().filter(|_| mat.normal_scale > 0.0) {
            Some(tex) => (true, LoadedMapStatus::Bound, Some((tex.width, tex.height)), None),
            None => fallback_or_image_err(img_idx),
        },
        MapSlot::Orm => match mat.occlusion_map.as_ref().filter(|_| mat.orm_packed) {
            Some(tex) => (true, LoadedMapStatus::Bound, Some((tex.width, tex.height)), None),
            None => fallback_or_image_err(img_idx),
        },
        MapSlot::Occlusion => match mr_idx {
            None => match mat.occlusion_map.as_ref() {
                Some(tex) => (true, LoadedMapStatus::Bound, Some((tex.width, tex.height)), None),
                None => fallback_or_image_err(img_idx),
            },
            Some(mr) if mr == img_idx => match mat.occlusion_map.as_ref() {
                Some(tex) => (true, LoadedMapStatus::Bound, Some((tex.width, tex.height)), None),
                None => fallback_or_image_err(img_idx),
            },
            Some(mr) => {
                // Separate AO image must decode and match the metallic-roughness dimensions to pack into ORM R.
                let ao_dims = match diagnose_gltf_image(images, img_idx) {
                    Ok(dims) => dims,
                    Err((status, reason)) => return (false, status, None, Some(reason)),
                };
                if base_fallback {
                    return (
                        false,
                        LoadedMapStatus::Failed,
                        None,
                        Some(MAP_REASON_BASE_COLOR_FALLBACK),
                    );
                }
                let mr_dims = match diagnose_gltf_image(images, mr) {
                    Ok(dims) => dims,
                    Err(_) => {
                        return (
                            false,
                            LoadedMapStatus::Failed,
                            None,
                            Some(MAP_REASON_ORM_PACK_FAILED),
                        );
                    }
                };
                if ao_dims != mr_dims {
                    return (
                        false,
                        LoadedMapStatus::Failed,
                        None,
                        Some(MAP_REASON_OCCLUSION_SIZE_MISMATCH),
                    );
                }
                match mat.occlusion_map.as_ref() {
                    Some(tex) => (true, LoadedMapStatus::Bound, Some((tex.width, tex.height)), None),
                    None => (
                        false,
                        LoadedMapStatus::Failed,
                        None,
                        Some(MAP_REASON_ORM_PACK_FAILED),
                    ),
                }
            }
        },
        MapSlot::Emissive => match mat.emissive_map.as_ref() {
            Some(tex) => (true, LoadedMapStatus::Bound, Some((tex.width, tex.height)), None),
            None => fallback_or_image_err(img_idx),
        },
    }
}

/// Builds the full loaded-map report for every glTF material in `source`, using the runtime
/// materials actually built by [`super::PartMaterials`] for visible parts.
pub(crate) fn report_gltf_source_maps(
    source: &GltfSource,
    built: &HashMap<Option<usize>, (Arc<CpuMaterial>, String)>,
) -> Vec<LoadedMapReport> {
    let document = &source.opened.document;
    let images = &source.opened.images;
    let mut rows = Vec::with_capacity(document.materials().len() * MapSlot::ALL.len());
    for (index, material) in document.materials().enumerate() {
        let name = material
            .name()
            .map(str::to_string)
            .unwrap_or_else(|| format!("material {index}"));
        let resolved = built.get(&Some(index)).map(|(mat, _)| mat.as_ref());
        let used = resolved.is_some();
        rows.extend(report_gltf_material_maps(
            &name, index, document, images, resolved, used,
        ));
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh_source::gltf_lab_material;
    use regia_asset::{MaterialAssetRon, TextureSlot};

    fn minimal_document(material_json: serde_json::Value, image_count: usize) -> gltf::Document {
        let images: Vec<serde_json::Value> = (0..image_count)
            .map(|_| serde_json::json!({ "uri": "data:image/png;base64," }))
            .collect();
        let textures: Vec<serde_json::Value> = (0..image_count)
            .map(|i| serde_json::json!({ "source": i }))
            .collect();
        let doc_json = serde_json::json!({
            "asset": { "version": "2.0" },
            "materials": [material_json],
            "textures": textures,
            "images": images,
        });
        let bytes = serde_json::to_vec(&doc_json).expect("json");
        gltf::Gltf::from_slice(&bytes).expect("gltf doc").document
    }

    fn rgba8_image(width: u32, height: u32) -> gltf::image::Data {
        gltf::image::Data {
            pixels: vec![128u8; (width * height * 4) as usize],
            format: gltf::image::Format::R8G8B8A8,
            width,
            height,
        }
    }

    fn rgba16_image(width: u32, height: u32) -> gltf::image::Data {
        gltf::image::Data {
            pixels: vec![0u8; (width * height * 8) as usize],
            format: gltf::image::Format::R16G16B16A16,
            width,
            height,
        }
    }

    #[test]
    fn missing_image_index_is_reported_as_missing_not_bound() {
        let doc = minimal_document(
            serde_json::json!({
                "name": "Hull",
                "pbrMetallicRoughness": { "baseColorTexture": { "index": 0 } },
                "normalTexture": { "index": 1 }
            }),
            2,
        );
        // Only image 0 is present; image 1 (normal) is missing from the decoded image table.
        let images = vec![rgba8_image(8, 8)];
        let mut asset = MaterialAssetRon::default_standard();
        asset.base.base_color_map = Some(TextureSlot::Path("image/0".into()));
        asset.base.normal_map = Some(TextureSlot::Path("image/1".into()));
        let mat = gltf_lab_material("test#Hull", &asset, &doc, 0, &images);

        let rows = report_gltf_material_maps("Hull", 0, &doc, &images, Some(&mat), true);
        let base = rows.iter().find(|r| r.slot == MapSlot::BaseColor).expect("base");
        assert!(base.requested && base.bound);
        assert_eq!(base.status, LoadedMapStatus::Bound);
        assert_eq!(base.size, Some((8, 8)));

        let normal = rows.iter().find(|r| r.slot == MapSlot::Normal).expect("normal");
        assert!(normal.requested && !normal.bound);
        assert!(normal.is_normal_failure());
        assert_eq!(normal.status, LoadedMapStatus::Missing);
        assert_eq!(normal.size, None);
        assert_eq!(normal.reason.as_deref(), Some(MAP_REASON_IMAGE_MISSING));
    }

    #[test]
    fn base_color_failure_reports_neutral_fallback_on_other_slots() {
        let doc = minimal_document(
            serde_json::json!({
                "name": "Paint",
                "pbrMetallicRoughness": { "baseColorTexture": { "index": 0 } },
                "normalTexture": { "index": 1 }
            }),
            2,
        );
        let images = vec![rgba16_image(8, 8), rgba8_image(8, 8)];
        let mut asset = MaterialAssetRon::default_standard();
        asset.base.base_color_map = Some(TextureSlot::Path("image/0".into()));
        asset.base.normal_map = Some(TextureSlot::Path("image/1".into()));
        let mat = gltf_lab_material("test#Paint", &asset, &doc, 0, &images);

        let rows = report_gltf_material_maps("Paint", 0, &doc, &images, Some(&mat), true);
        let base = rows.iter().find(|r| r.slot == MapSlot::BaseColor).expect("base");
        assert!(!base.bound);
        assert_eq!(base.status, LoadedMapStatus::Unsupported);
        assert_eq!(base.reason.as_deref(), Some(MAP_REASON_UNSUPPORTED_FORMAT));

        let normal = rows.iter().find(|r| r.slot == MapSlot::Normal).expect("normal");
        assert!(!normal.bound, "neutral fallback dropped normal map too");
        assert_eq!(normal.status, LoadedMapStatus::Failed);
        assert_eq!(normal.reason.as_deref(), Some(MAP_REASON_BASE_COLOR_FALLBACK));
    }

    #[test]
    fn separate_occlusion_size_mismatch_against_orm_is_reported() {
        let doc = minimal_document(
            serde_json::json!({
                "name": "Metal",
                "pbrMetallicRoughness": { "metallicRoughnessTexture": { "index": 0 } },
                "occlusionTexture": { "index": 1 }
            }),
            2,
        );
        let images = vec![rgba8_image(16, 16), rgba8_image(8, 8)];
        let mut asset = MaterialAssetRon::default_standard();
        asset.base.orm_map = Some(TextureSlot::Path("image/0".into()));
        let mat = gltf_lab_material("test#Metal", &asset, &doc, 0, &images);

        let rows = report_gltf_material_maps("Metal", 0, &doc, &images, Some(&mat), true);
        let orm = rows.iter().find(|r| r.slot == MapSlot::Orm).expect("orm");
        assert!(orm.bound);
        assert_eq!(orm.size, Some((16, 16)));

        let ao = rows.iter().find(|r| r.slot == MapSlot::Occlusion).expect("ao");
        assert!(ao.requested && !ao.bound);
        assert_eq!(ao.status, LoadedMapStatus::Failed);
        assert_eq!(ao.size, None);
        assert_eq!(ao.reason.as_deref(), Some(MAP_REASON_OCCLUSION_SIZE_MISMATCH));
    }
}
