// SPDX-License-Identifier: MPL-2.0
//! The voxel volumes of a `<map>.meshlayers.ron` (spec 122 § 11.1, ADR-16872): a box of diggable ground, its
//! materials, its authored ops and its look. [`crate::voxel_cook`] cooks them.

use std::collections::BTreeSet;

use regia_voxel_core::{MAX_COORD_MM, VOXEL_MM_ALLOWED};
use serde::{Deserialize, Serialize};

use crate::meshlayers::{MeshLayersError, valid_layer_id};

/// The largest ground-to-field step at a volume's ring a document gets when it names none, millimetres.
pub const DEFAULT_VOXEL_SEAM_MM: u32 = 10;
/// The largest `voxel_seam_mm` a document may ask for, millimetres: one coarse voxel.
pub const MAX_VOXEL_SEAM_MM: u32 = 1000;

/// One authored voxel volume (spec 122 § 11.1).
///
/// ```ron
/// (id: "quarry", min_mm: (-40000, -20000, -40000), max_mm: (40000, 12000, 40000),
///  strata: [(1500, 1), (4000, 2), (1, 3)])
/// ```
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VoxelVolumeSource {
    /// 1 to 64 ASCII letters, digits, `_`, `-` or `.`; unique in the document. The cook numbers the volumes in
    /// document order from 0 (`regia_voxel_core::VolumeId`).
    pub id: String,
    /// The low corner of the box, world millimetres. The cook snaps the box outward to whole bricks.
    pub min_mm: [i32; 3],
    /// The high corner of the box, world millimetres, over `min_mm` on every axis.
    pub max_mm: [i32; 3],
    /// Voxel edge, millimetres: 125, 250 (default), 500 or 1000.
    #[serde(default = "default_voxel_mm")]
    pub voxel_mm: u32,
    /// Solid materials by depth under the cooked ground: `(thickness_mm, material)` bands, top first. The last band
    /// continues down whatever its thickness. Default: one band of material 1.
    #[serde(default = "default_strata")]
    pub strata: Vec<(i32, u8)>,
    /// Material of the solid side of the mesh-layer surfaces inside the box (default 1).
    #[serde(default = "default_layer_material")]
    pub layer_material: u8,
    /// A file of authored ops in the op-log encoding of spec 122 § 7.1, applied to this volume by the cook. The
    /// path is relative to the project folder, as a layer's source path.
    #[serde(default)]
    pub ops: Option<String>,
    /// The named hole the volume fills in the drawn ground; `None` is the volume's id.
    #[serde(default)]
    pub hole: Option<String>,
    /// How the volume is drawn. No field of it reaches the sim.
    #[serde(default)]
    pub look: VoxelLook,
}

/// How a volume is drawn (spec 122 § 11.1). Presentation only.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VoxelLook {
    /// The render material of each voxel material: `(voxel material, material path)`, each voxel material once.
    pub materials: Vec<(u8, String)>,
    /// The render material of every voxel material `materials` does not name; empty is the renderer's default.
    pub default_material: String,
    /// The map layer the volume is listed under (default 0).
    pub map_layer: u8,
    /// The volume casts shadows (default true).
    pub cast_shadows: bool,
    /// Skirt under the finest ground level at the ring, metres (default 0.25, as a mouth band's).
    pub skirt_m: f32,
}

impl Default for VoxelLook {
    fn default() -> Self {
        Self {
            materials: Vec::new(),
            default_material: String::new(),
            map_layer: 0,
            cast_shadows: true,
            skirt_m: 0.25,
        }
    }
}

fn default_voxel_mm() -> u32 {
    250
}

fn default_strata() -> Vec<(i32, u8)> {
    vec![(1, 1)]
}

fn default_layer_material() -> u8 {
    1
}

/// serde default of `MeshLayersDocument::voxel_seam_mm`.
pub(crate) fn default_voxel_seam_mm() -> u32 {
    DEFAULT_VOXEL_SEAM_MM
}

/// serde `skip_serializing_if` of `MeshLayersDocument::voxel_seam_mm`.
pub(crate) fn is_default_voxel_seam_mm(mm: &u32) -> bool {
    *mm == DEFAULT_VOXEL_SEAM_MM
}

impl VoxelVolumeSource {
    /// A volume over `min_mm..max_mm` with every default.
    #[must_use]
    pub fn new(id: &str, min_mm: [i32; 3], max_mm: [i32; 3]) -> Self {
        Self {
            id: id.to_string(),
            min_mm,
            max_mm,
            voxel_mm: default_voxel_mm(),
            strata: default_strata(),
            layer_material: default_layer_material(),
            ops: None,
            hole: None,
            look: VoxelLook::default(),
        }
    }

    /// The named hole the volume fills.
    #[must_use]
    pub fn hole_id(&self) -> &str {
        self.hole.as_deref().unwrap_or(&self.id)
    }

    /// The material `depth_mm` under the ground: the band the depth falls in, the last one below them all.
    pub(crate) fn stratum(&self, depth_mm: f64) -> u8 {
        let mut bottom = 0i64;
        for &(thickness, material) in &self.strata {
            bottom += i64::from(thickness);
            if depth_mm < bottom as f64 {
                return material;
            }
        }
        self.strata.last().map_or(1, |&(_, material)| material)
    }

    /// The first problem of the volume itself (the document checks what is between volumes).
    fn problem(&self) -> Option<String> {
        if !VOXEL_MM_ALLOWED.contains(&self.voxel_mm) {
            return Some(format!(
                "voxel_mm {} is not one of {VOXEL_MM_ALLOWED:?}",
                self.voxel_mm
            ));
        }
        for axis in 0..3 {
            let (lo, hi) = (self.min_mm[axis], self.max_mm[axis]);
            if lo >= hi {
                return Some(format!(
                    "min_mm {:?} is not under max_mm {:?}",
                    self.min_mm, self.max_mm
                ));
            }
            if lo < -MAX_COORD_MM || hi > MAX_COORD_MM {
                return Some(format!("the box leaves +-{MAX_COORD_MM} mm"));
            }
        }
        if self.strata.is_empty() {
            return Some("strata is empty".into());
        }
        if let Some((mm, material)) = self
            .strata
            .iter()
            .find(|&&(mm, material)| mm < 1 || material == 0)
        {
            return Some(format!(
                "stratum ({mm}, {material}) needs a thickness of 1 mm or more and a material of 1 to 255"
            ));
        }
        if self.layer_material == 0 {
            return Some("layer_material 0 is air".into());
        }
        if self.ops.as_deref().is_some_and(str::is_empty) {
            return Some("ops is an empty path".into());
        }
        if !valid_layer_id(self.hole_id()) {
            return Some(format!("hole `{}` is not a valid hole id", self.hole_id()));
        }
        if !self.look.skirt_m.is_finite() || self.look.skirt_m < 0.0 {
            return Some("look.skirt_m must be a finite number of 0 or more".into());
        }
        let mut named = BTreeSet::new();
        for (material, path) in &self.look.materials {
            if *material == 0 || path.is_empty() || !named.insert(*material) {
                return Some(format!(
                    "look.materials entry ({material}, `{path}`) needs a material of 1 to 255, once, and a path"
                ));
            }
        }
        None
    }
}

/// Checks a document's volumes: ids, holes (`holes` holds the ones the layers fill) and each volume's own fields.
/// How many there are, how big and where are cook checks (spec 122 § 11.5), not parse errors.
pub(crate) fn validate_volumes(
    volumes: &[VoxelVolumeSource],
    seam_mm: u32,
    holes: &BTreeSet<&str>,
) -> Result<(), MeshLayersError> {
    if seam_mm == 0 || seam_mm > MAX_VOXEL_SEAM_MM {
        return Err(MeshLayersError::Invalid(format!(
            "voxel_seam_mm {seam_mm} is not within 1..={MAX_VOXEL_SEAM_MM}"
        )));
    }
    let mut ids = BTreeSet::new();
    let mut filled = holes.clone();
    for volume in volumes {
        let id = &volume.id;
        if !valid_layer_id(id) {
            return Err(MeshLayersError::Invalid(format!(
                "voxel volume id `{id}` must be 1-64 ASCII letters, digits, `_`, `-` or `.`"
            )));
        }
        if !ids.insert(id.as_str()) {
            return Err(MeshLayersError::Invalid(format!(
                "voxel volume id `{id}` is listed twice"
            )));
        }
        if let Some(problem) = volume.problem() {
            return Err(MeshLayersError::Invalid(format!(
                "voxel volume `{id}`: {problem}"
            )));
        }
        if !filled.insert(volume.hole_id()) {
            return Err(MeshLayersError::Invalid(format!(
                "voxel volume `{id}`: hole `{}` is already filled",
                volume.hole_id()
            )));
        }
    }
    Ok(())
}
