// SPDX-License-Identifier: MPL-2.0
//! The materials a plant's impostor captures are baked with (`docs/specs/68-procedural-plants.md`
//! § 6.3): the `.material.ron` each slot names in the project, its base color and normal images,
//! and a neutral tint per slot kind where the project has no such file.
//!
//! Images are reduced before the bake, because a capture of a whole plant holds a few texels per
//! leaf and point samples of a large sheet would alias. The reduction weights color by coverage
//! and then fills uncovered texels from their covered surroundings, so no lookup mixes in the
//! black behind a leaf (pull-push, Gortler et al. 1996).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use regia_asset::{MaterialAssetRon, TextureSlot};
use regia_core::id::Guid;
use regia_procgen::plant::{PlantMesh, PlantMeshSlot, SlotKind};
use regia_render::{ALPHA_BLEND, ALPHA_MASK, LabMaterial, LabTexture, LabVertex};
use regia_terrain::scatter::impostor_check::PlantSlotMesh;

/// Linear base color of a bark slot whose material the project does not have.
pub(crate) const BARK_TINT: [f32; 4] = [0.30, 0.22, 0.15, 1.0];
/// Linear base color of a leaf slot whose material the project does not have.
pub(crate) const LEAF_TINT: [f32; 4] = [0.22, 0.38, 0.12, 1.0];

/// Longest side of an image in the bake, texels.
const MAX_BAKE_SIDE: u32 = 256;
/// Longest side of a source image, texels.
const MAX_SOURCE_SIDE: u32 = 16_384;
/// Largest decode buffer of one source image, bytes.
const MAX_SOURCE_BYTES: u64 = 1 << 30;
/// Alpha cutoff of a blended material in the bake, which has no partial coverage inside a sample.
const BLEND_CUTOFF: f32 = 0.5;

/// The project folder that holds `path`: its nearest parent with a project manifest.
#[must_use]
pub fn project_root_of(path: &Path) -> Option<PathBuf> {
    let absolute = std::path::absolute(path).ok()?;
    absolute
        .ancestors()
        .skip(1)
        .find(|dir| regia_core::brand::is_project_root(dir))
        .map(Path::to_path_buf)
}

/// A slot's material and where it came from.
#[derive(Clone, Debug)]
pub(crate) struct SlotMaterial {
    /// Factors, alpha mode and the reduced images.
    pub material: LabMaterial,
    /// Whether the project has the material file.
    pub found: bool,
}

/// Looks up slot materials in a project.
pub(crate) struct SlotMaterials<'a> {
    root: Option<&'a Path>,
    ids: Option<BTreeMap<Guid, PathBuf>>,
    known: BTreeMap<String, SlotMaterial>,
}

impl<'a> SlotMaterials<'a> {
    /// `root` is the project folder; without one every slot gets its tint.
    pub(crate) fn new(root: Option<&'a Path>) -> Self {
        Self {
            root,
            ids: None,
            known: BTreeMap::new(),
        }
    }

    /// The material slot `name` bakes with. A file that is missing or unreadable is logged and
    /// replaced by the tint of `kind`: a plant without its sheets is still worth exporting.
    pub(crate) fn get(&mut self, name: &str, kind: SlotKind) -> SlotMaterial {
        if let Some(known) = self.known.get(name) {
            return known.clone();
        }
        let out = self.load(name, kind).unwrap_or_else(|| {
            tracing::info!(material = name, "plant captures use a plain tint for this slot");
            SlotMaterial {
                material: LabMaterial {
                    base_color: tint(kind),
                    ..LabMaterial::default()
                },
                found: false,
            }
        });
        self.known.insert(name.to_owned(), out.clone());
        out
    }

    fn load(&mut self, name: &str, kind: SlotKind) -> Option<SlotMaterial> {
        if !name.to_ascii_lowercase().ends_with(".material.ron") {
            return None;
        }
        let file = self.project_file(name)?;
        let ron = std::fs::read(&file)
            .map_err(|e| e.to_string())
            .and_then(|bytes| MaterialAssetRon::from_ron(&bytes).map_err(|e| e.to_string()))
            .map_err(|error| tracing::warn!(material = name, %error, "plant material does not read"))
            .ok()?;
        let mut material = LabMaterial::from_authored(&ron);
        if let Some(slot) = &ron.base.base_color_map {
            match self.image(slot) {
                Some(image) => material.albedo = Some(reduce_color(image)),
                // The factor of a textured material is usually white; the sheet carried the color.
                None => {
                    let t = tint(kind);
                    material.base_color = std::array::from_fn(|k| material.base_color[k] * t[k]);
                }
            }
        }
        if let Some(slot) = &ron.base.normal_map {
            material.normal_map = self.image(slot).map(reduce_normal);
            if material.normal_map.is_some() && material.normal_scale == 0.0 {
                material.normal_scale = 1.0;
            }
        }
        if material.alpha_mode == ALPHA_BLEND {
            material.alpha_mode = ALPHA_MASK;
            material.alpha_cutoff = BLEND_CUTOFF;
        }
        Some(SlotMaterial {
            material,
            found: true,
        })
    }

    /// A file the project names, relative to its root or its `assets` folder.
    fn project_file(&self, path: &str) -> Option<PathBuf> {
        let root = self.root?;
        let rel = crate::scene_export::safe_relative(path)?;
        let found = [root.join(&rel), root.join("assets").join(&rel)]
            .into_iter()
            .find(|p| p.is_file())?;
        // A link inside the project must not lead the bake to a file outside it.
        regia_core::project_path::check_under_root(root, &found).ok()?;
        Some(found)
    }

    fn image(&mut self, slot: &TextureSlot) -> Option<LabTexture> {
        let file = match slot {
            TextureSlot::Path(path) => self.project_file(path),
            TextureSlot::Asset(id) => {
                let root = self.root?;
                let ids = self
                    .ids
                    .get_or_insert_with(|| crate::scene_export::asset_sources(root));
                let file = ids.get(&id.0).cloned()?;
                regia_core::project_path::check_under_root(root, &file)
                    .ok()
                    .map(|()| file)
            }
        };
        let Some(file) = file else {
            tracing::warn!(?slot, "plant captures: the project has no such image");
            return None;
        };
        decode(&file)
            .map_err(|error| tracing::warn!(file = %file.display(), %error, "plant captures: the image does not decode"))
            .ok()
    }
}

fn tint(kind: SlotKind) -> [f32; 4] {
    match kind {
        SlotKind::Bark => BARK_TINT,
        SlotKind::Leaf => LEAF_TINT,
    }
}

fn decode(file: &Path) -> Result<LabTexture, String> {
    let mut reader = image::ImageReader::open(file)
        .and_then(image::ImageReader::with_guessed_format)
        .map_err(|e| e.to_string())?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_SOURCE_SIDE);
    limits.max_image_height = Some(MAX_SOURCE_SIDE);
    limits.max_alloc = Some(MAX_SOURCE_BYTES);
    reader.limits(limits);
    let rgba = reader.decode().map_err(|e| e.to_string())?.into_rgba8();
    let (width, height) = rgba.dimensions();
    if width == 0 || height == 0 {
        return Err("the image is empty".into());
    }
    Ok(LabTexture {
        width,
        height,
        rgba: rgba.into_raw(),
    })
}

/// Color times coverage, and coverage: the form that averages without edge fringes.
struct Level {
    width: u32,
    height: u32,
    texels: Vec<[f32; 4]>,
}

impl Level {
    /// The mean of each 2×2 block; an odd last row or column stands alone.
    fn half(&self) -> Self {
        let (width, height) = (self.width.div_ceil(2), self.height.div_ceil(2));
        let mut texels = Vec::with_capacity((width * height) as usize);
        for y in 0..height {
            for x in 0..width {
                let mut sum = [0.0f32; 4];
                let mut count = 0.0f32;
                for sy in (2 * y)..(2 * y + 2).min(self.height) {
                    for sx in (2 * x)..(2 * x + 2).min(self.width) {
                        let t = self.texels[(sy * self.width + sx) as usize];
                        sum = std::array::from_fn(|k| sum[k] + t[k]);
                        count += 1.0;
                    }
                }
                texels.push(sum.map(|v| v / count));
            }
        }
        Self {
            width,
            height,
            texels,
        }
    }
}

/// Reduces an sRGB color image to [`MAX_BAKE_SIDE`] in linear light, and gives every texel
/// without coverage the color of the covered texels around it.
fn reduce_color(image: LabTexture) -> LabTexture {
    let mut level = Level {
        width: image.width,
        height: image.height,
        texels: image
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .map(|t| {
                let a = f32::from(t[3]) / 255.0;
                let [r, g, b] = [t[0], t[1], t[2]].map(|c| to_linear(f32::from(c) / 255.0) * a);
                [r, g, b, a]
            })
            .collect(),
    };
    while level.width.max(level.height) > MAX_BAKE_SIDE {
        level = level.half();
    }
    let color = filled(&level);
    let rgba = color
        .iter()
        .zip(&level.texels)
        .flat_map(|(c, t)| {
            let [r, g, b] = c.map(|v| byte(to_srgb(v)));
            [r, g, b, byte(t[3])]
        })
        .collect();
    LabTexture {
        width: level.width,
        height: level.height,
        rgba,
    }
}

/// Straight color per texel: its own where it has coverage, else that of the nearest coarser
/// level that has some.
fn filled(level: &Level) -> Vec<[f32; 3]> {
    let coarse = (level.width.max(level.height) > 1 && level.texels.iter().any(|t| t[3] <= 0.0)).then(|| {
        let half = level.half();
        (half.width, filled(&half))
    });
    level
        .texels
        .iter()
        .enumerate()
        .map(|(i, t)| {
            if t[3] > 0.0 {
                return [t[0] / t[3], t[1] / t[3], t[2] / t[3]];
            }
            let (x, y) = (i as u32 % level.width, i as u32 / level.width);
            coarse
                .as_ref()
                .map_or([0.0; 3], |(width, c)| c[((y / 2) * width + x / 2) as usize])
        })
        .collect()
}

/// Reduces a normal map to [`MAX_BAKE_SIDE`] by averaging its vectors.
fn reduce_normal(image: LabTexture) -> LabTexture {
    let mut level = Level {
        width: image.width,
        height: image.height,
        texels: image
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .map(|t| t.map(|c| f32::from(c) / 255.0 * 2.0 - 1.0))
            .collect(),
    };
    if level.width.max(level.height) <= MAX_BAKE_SIDE {
        return image;
    }
    while level.width.max(level.height) > MAX_BAKE_SIDE {
        level = level.half();
    }
    let rgba = level
        .texels
        .iter()
        .flat_map(|t| {
            let length = (t[0] * t[0] + t[1] * t[1] + t[2] * t[2]).sqrt().max(1.0e-6);
            let [x, y, z] = [t[0], t[1], t[2]].map(|v| byte(v / length * 0.5 + 0.5));
            [x, y, z, byte(t[3] * 0.5 + 0.5)]
        })
        .collect();
    LabTexture {
        width: level.width,
        height: level.height,
        rgba,
    }
}

fn to_linear(c: f32) -> f32 {
    if c <= 0.040_45 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn to_srgb(c: f32) -> f32 {
    if c <= 0.003_130_8 {
        c * 12.92
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    }
}

fn byte(v: f32) -> u8 {
    (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
}

/// The bake input of `mesh`: one mesh per slot that has triangles, with its material.
pub(crate) fn slot_meshes(mesh: &PlantMesh, materials: &mut SlotMaterials<'_>) -> Vec<PlantSlotMesh> {
    mesh.slots
        .iter()
        .filter(|slot| !slot.indices.is_empty())
        .map(|slot| {
            let material = materials.get(&slot.material, slot.kind).material;
            slot_mesh(&SlotArrays::of(slot), material)
        })
        .collect()
}

/// Vertex arrays of one slot, from the generator or from a file.
pub(crate) struct SlotArrays<'a> {
    pub positions: &'a [[f32; 3]],
    pub normals: &'a [[f32; 3]],
    pub uvs: &'a [[f32; 2]],
    pub colors: &'a [[f32; 4]],
    pub indices: &'a [u32],
}

impl<'a> SlotArrays<'a> {
    fn of(slot: &'a PlantMeshSlot) -> Self {
        Self {
            positions: &slot.positions,
            normals: &slot.normals,
            uvs: &slot.uvs,
            colors: &slot.colors,
            indices: &slot.indices,
        }
    }
}

/// Renderer vertices of a slot, with tangents for its normal map. The alpha of a plant's vertex
/// color is its sky visibility and not coverage, so the captures take the color without it.
pub(crate) fn slot_mesh(slot: &SlotArrays<'_>, material: LabMaterial) -> PlantSlotMesh {
    let count = slot.positions.len();
    let normals: Vec<[f32; 3]> = (0..count)
        .map(|k| slot.normals.get(k).copied().unwrap_or([0.0, 1.0, 0.0]))
        .collect();
    let uvs: Vec<[f32; 2]> = (0..count)
        .map(|k| slot.uvs.get(k).copied().unwrap_or([0.0, 0.0]))
        .collect();
    let mut tangents = vec![[1.0, 0.0, 0.0, 1.0]; count];
    if material.normal_map.is_some() {
        // Degenerate texture coordinates leave the plain tangent, which only turns the relief.
        regia_render::generate_vertex_tangents(slot.positions, &normals, &uvs, slot.indices, &mut tangents);
    }
    let vertices = slot
        .positions
        .iter()
        .enumerate()
        .map(|(k, &position)| LabVertex {
            position,
            normal: normals[k],
            uv: uvs[k],
            tangent: tangents[k],
            color: slot.colors.get(k).map_or([1.0; 4], |c| [c[0], c[1], c[2], 1.0]),
            joints: [0; 4],
            weights: [1.0, 0.0, 0.0, 0.0],
        })
        .collect();
    PlantSlotMesh {
        vertices,
        indices: slot.indices.to_vec(),
        material,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(width: u32, height: u32, texel: impl Fn(u32, u32) -> [u8; 4]) -> LabTexture {
        LabTexture {
            width,
            height,
            rgba: (0..height)
                .flat_map(|y| (0..width).map(move |x| (x, y)))
                .flat_map(|(x, y)| texel(x, y))
                .collect(),
        }
    }

    #[test]
    fn uncovered_texels_take_the_color_around_them() {
        // One green texel in a black, uncovered sheet.
        let out = reduce_color(image(8, 8, |x, y| {
            if (x, y) == (3, 3) {
                [40, 200, 60, 255]
            } else {
                [0, 0, 0, 0]
            }
        }));
        for t in out.rgba.as_chunks::<4>().0 {
            assert!(
                t[0].abs_diff(40) <= 1 && t[1].abs_diff(200) <= 1 && t[2].abs_diff(60) <= 1,
                "{t:?}"
            );
        }
        let covered = out.rgba.as_chunks::<4>().0.iter().filter(|t| t[3] == 255).count();
        assert_eq!(covered, 1, "coverage itself does not grow");
    }

    #[test]
    fn a_large_sheet_is_reduced_without_dark_fringes() {
        // Covered and uncovered columns alternate, so every block of the reduction mixes them.
        let out = reduce_color(image(1024, 512, |x, _| {
            if x % 2 == 0 {
                [180, 180, 180, 255]
            } else {
                [0, 0, 0, 0]
            }
        }));
        assert_eq!((out.width, out.height), (256, 128));
        for t in out.rgba.as_chunks::<4>().0 {
            assert!(t[0].abs_diff(180) <= 1 && t[3].abs_diff(128) <= 1, "{t:?}");
        }
    }

    #[test]
    fn an_empty_or_odd_sheet_reduces() {
        let out = reduce_color(image(5, 3, |_, _| [9, 9, 9, 0]));
        assert_eq!((out.width, out.height, out.rgba.len()), (5, 3, 60));
        let out = reduce_color(image(517, 3, |_, _| [90, 90, 90, 255]));
        assert_eq!((out.width, out.height), (130, 1));
        assert!(out.rgba.as_chunks::<4>().0.iter().all(|t| t[0].abs_diff(90) <= 1));
    }

    #[test]
    fn a_plant_without_a_project_gets_its_tints() {
        let mut materials = SlotMaterials::new(None);
        let bark = materials.get("materials/default_bark.material.ron", SlotKind::Bark);
        let leaf = materials.get("materials/default_leaf.material.ron", SlotKind::Leaf);
        assert_eq!(bark.material.base_color, BARK_TINT);
        assert_eq!(leaf.material.base_color, LEAF_TINT);
        assert!(!bark.found && !leaf.found);
    }
}
