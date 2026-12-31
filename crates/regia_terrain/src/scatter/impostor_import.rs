// SPDX-License-Identifier: MPL-2.0
//! Impostor atlases that travel inside a model file.
//!
//! The plant exporter embeds a plant's hemi-octahedral captures as two PNG images and describes
//! them in the `regia_impostor` extras of the last level's node (`docs/formats/gltf-extensions.md`).
//! This module reads that block back into an [`ImpostorCard`], so the scatter layer draws every
//! capture instead of the two crossed quads that stay in the file for other programs.
//!
//! A model file is untrusted input: every field is checked before it sizes an allocation or an
//! index, and a bad one is refused with [`IMPOSTOR_EXTRAS_INVALID`] and the field's name.

use std::collections::HashMap;
use std::io::Cursor;
use std::sync::Arc;

use serde_json::{Value, json};

use super::impostor::{ImpostorCard, ImpostorSettings, card_from_captures, srgb_to_linear};

/// Error code of a `regia_impostor` block that cannot be used.
pub const IMPOSTOR_EXTRAS_INVALID: &str = "impostor_extras_invalid";

/// Version the exporter writes. A block without a `version` field is version 1.
pub const IMPOSTOR_EXTRAS_VERSION: u32 = 2;

/// The one capture layout the engine reads: a square grid of hemi-octahedral directions.
pub const IMPOSTOR_LAYOUT: &str = "hemi_octahedral";

/// Name of the extras block on a node.
pub const IMPOSTOR_EXTRAS_KEY: &str = "regia_impostor";

/// Height of the soft ground contact of an imported plant, bounding radii: its foot fades into the
/// terrain over this height instead of ending in a hard line (`IMP_GROUND_CONTACT_RADII` in
/// `gpu/impostor.wgsl`).
pub const GROUND_CONTACT_RADII: f32 = 0.02;

/// Largest sphere radius or centre height accepted, metres. Past it an `f32` atlas lookup loses
/// whole texels, so a larger value is a broken file and not a plant.
const MAX_BOUND_M: f64 = 1.0e5;

/// Imported atlases by the mesh path the scatter library uses.
pub type ImportedImpostors = HashMap<String, Arc<ImportedImpostor>>;

/// A `regia_impostor` block that cannot be used.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("impostor_extras_invalid: `{field}` {reason}")]
pub struct ImpostorExtrasError {
    /// The field at fault, as the file spells it. `glb` for a broken container.
    pub field: &'static str,
    /// What is wrong with it.
    pub reason: String,
}

impl ImpostorExtrasError {
    fn new(field: &'static str, reason: impl Into<String>) -> Self {
        Self {
            field,
            reason: reason.into(),
        }
    }

    /// The stable error code.
    #[must_use]
    pub fn code(&self) -> &'static str {
        IMPOSTOR_EXTRAS_INVALID
    }
}

/// The checked header of an embedded atlas.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ImpostorExtras {
    /// Block version: 1 for files without the field, [`IMPOSTOR_EXTRAS_VERSION`] for new ones.
    pub version: u32,
    /// Captures per side.
    pub grid: u32,
    /// Texels per capture side.
    pub cell: u32,
    /// Height of the bounding sphere's centre above the plant's base, metres.
    pub centre_y: f32,
    /// Radius of the bounding sphere, metres.
    pub radius: f32,
    /// glTF image index of the albedo and coverage atlas.
    pub albedo_image: usize,
    /// glTF image index of the normal and depth atlas.
    pub normal_depth_image: usize,
    /// Distance at which the plant should be all impostor, metres. `None` in version 1.
    pub switch_distance: Option<f32>,
}

/// Distance at which a plant is all impostor, in bounding radii, when its file does not say. The
/// switch check of the shipped starter plants stays inside its bound from here on
/// (`book/agents/impostor-switch-check.md`).
pub const SWITCH_DISTANCE_RADII: f32 = 20.0;

/// Start of the cross-fade band, as a share of the switch distance.
const FADE_START_SHARE: f32 = 0.8;

impl ImpostorExtras {
    /// Distance at which the plant is all impostor, metres: the file's own value, or
    /// [`SWITCH_DISTANCE_RADII`] radii for a file without one.
    #[must_use]
    pub fn switch_distance_m(&self) -> f32 {
        self.switch_distance
            .unwrap_or(self.radius * SWITCH_DISTANCE_RADII)
    }

    /// The cross-fade band `[start, end]` in metres that ends at [`Self::switch_distance_m`].
    #[must_use]
    pub fn fade_band_m(&self) -> [f32; 2] {
        let end = self.switch_distance_m();
        [end * FADE_START_SHARE, end]
    }

    /// Reads and checks a `regia_impostor` value.
    ///
    /// # Errors
    /// [`ImpostorExtrasError`] naming the first field that is missing, of the wrong type or out
    /// of range.
    pub fn parse(value: &Value) -> Result<Self, ImpostorExtrasError> {
        let Some(map) = value.as_object() else {
            return Err(ImpostorExtrasError::new(IMPOSTOR_EXTRAS_KEY, "is not an object"));
        };
        let version = match map.get("version") {
            None => 1,
            Some(_) => integer(value, "version")?,
        };
        if !(1..=u64::from(IMPOSTOR_EXTRAS_VERSION)).contains(&version) {
            return Err(ImpostorExtrasError::new(
                "version",
                format!("{version} is not supported; this engine reads 1 to {IMPOSTOR_EXTRAS_VERSION}"),
            ));
        }
        if let Some(layout) = map.get("layout")
            && layout.as_str() != Some(IMPOSTOR_LAYOUT)
        {
            return Err(ImpostorExtrasError::new(
                "layout",
                format!("must be \"{IMPOSTOR_LAYOUT}\""),
            ));
        }
        let grid = integer(value, "grid")?;
        if !(2..=16).contains(&grid) {
            return Err(ImpostorExtrasError::new(
                "grid",
                format!("must be 2 to 16, got {grid}"),
            ));
        }
        let cell = integer(value, "cell")?;
        if !(8..=128).contains(&cell) || !cell.is_power_of_two() {
            return Err(ImpostorExtrasError::new(
                "cell",
                format!("must be a power of two from 8 to 128, got {cell}"),
            ));
        }
        let centre_y = number(value, "centre_y")?;
        let radius = number(value, "radius")?;
        if radius <= 0.0 {
            return Err(ImpostorExtrasError::new("radius", "must be above 0"));
        }
        let switch_distance = match map.get("switch_distance_m") {
            None => None,
            Some(_) => {
                let d = number(value, "switch_distance_m")?;
                if d <= 0.0 {
                    return Err(ImpostorExtrasError::new("switch_distance_m", "must be above 0"));
                }
                Some(d)
            }
        };
        Ok(Self {
            version: version as u32,
            grid: grid as u32,
            cell: cell as u32,
            centre_y,
            radius,
            albedo_image: image_index(value, "albedo_image")?,
            normal_depth_image: image_index(value, "normal_depth_image")?,
            switch_distance,
        })
    }

    /// The block as the exporter writes it. Version 1 leaves out the fields it did not have.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut out = json!({
            "grid": self.grid,
            "cell": self.cell,
            "centre_y": self.centre_y,
            "radius": self.radius,
            "albedo_image": self.albedo_image,
            "normal_depth_image": self.normal_depth_image,
        });
        if self.version >= 2 {
            out["version"] = json!(self.version);
            out["layout"] = json!(IMPOSTOR_LAYOUT);
            if let Some(d) = self.switch_distance {
                out["switch_distance_m"] = json!(d);
            }
        }
        out
    }

    /// Texels per side of each atlas image.
    #[must_use]
    pub fn atlas_side(&self) -> u32 {
        self.grid * self.cell
    }

    /// Bake settings with this atlas's grid and cell.
    #[must_use]
    pub fn settings(&self) -> ImpostorSettings {
        ImpostorSettings {
            grid: self.grid,
            cell: self.cell,
            ..ImpostorSettings::default()
        }
    }
}

fn integer(value: &Value, field: &'static str) -> Result<u64, ImpostorExtrasError> {
    match value.get(field) {
        None => Err(ImpostorExtrasError::new(field, "is missing")),
        Some(v) => v
            .as_u64()
            .ok_or_else(|| ImpostorExtrasError::new(field, "is not a whole number of 0 or more")),
    }
}

/// A finite number in range. JSON has no NaN, so writers that hit one store `null`: that is
/// refused here like any other non-number.
fn number(value: &Value, field: &'static str) -> Result<f32, ImpostorExtrasError> {
    let Some(v) = value.get(field) else {
        return Err(ImpostorExtrasError::new(field, "is missing"));
    };
    match v.as_f64() {
        Some(n) if n.is_finite() && n.abs() <= MAX_BOUND_M => Ok(n as f32),
        Some(_) => Err(ImpostorExtrasError::new(field, "is out of range")),
        None => Err(ImpostorExtrasError::new(field, "is not a finite number")),
    }
}

fn image_index(value: &Value, field: &'static str) -> Result<usize, ImpostorExtrasError> {
    usize::try_from(integer(value, field)?).map_err(|_| ImpostorExtrasError::new(field, "is out of range"))
}

/// An atlas read from a model file, ready for the scatter layer.
#[derive(Clone, Debug)]
pub struct ImportedImpostor {
    /// The checked header.
    pub extras: ImpostorExtras,
    /// The captures with their mip chains.
    pub card: ImpostorCard,
}

impl ImportedImpostor {
    /// Decodes the two PNG images and builds the mip chain.
    ///
    /// The file stores mip 0 only. The smaller levels are rebuilt capture by capture, so no level
    /// mixes texels of neighboring captures, and mip 0 stays byte for byte what the file holds.
    ///
    /// # Errors
    /// [`ImpostorExtrasError`] naming the image that does not decode or does not match the header.
    pub fn from_images(
        extras: ImpostorExtras,
        albedo_png: &[u8],
        normal_depth_png: &[u8],
    ) -> Result<Self, ImpostorExtrasError> {
        let _span = tracing::info_span!("impostor_import", grid = extras.grid, cell = extras.cell).entered();
        let side = extras.atlas_side();
        let albedo = decode_png(albedo_png, side, "albedo_image")?;
        let normal_depth = decode_png(normal_depth_png, side, "normal_depth_image")?;
        let (side, cell) = (side as usize, extras.cell as usize);
        let texel = |image: &[u8], i: u32, j: u32, x: usize, y: usize| -> [f32; 4] {
            let o = ((j as usize * cell + y) * side + i as usize * cell + x) * 4;
            [0, 1, 2, 3].map(|k| f32::from(image[o + k]) / 255.0)
        };
        let card = card_from_captures(extras.centre_y, extras.radius, &extras.settings(), |i, j| {
            let mut a = Vec::with_capacity(cell * cell);
            let mut n = Vec::with_capacity(cell * cell);
            for y in 0..cell {
                for x in 0..cell {
                    let c = texel(&albedo, i, j, x, y);
                    a.push([
                        srgb_to_linear(c[0]) * 2.0,
                        srgb_to_linear(c[1]) * 2.0,
                        srgb_to_linear(c[2]) * 2.0,
                        c[3],
                    ]);
                    n.push(texel(&normal_depth, i, j, x, y).map(|v| v * 2.0 - 1.0));
                }
            }
            (a, n)
        });
        Ok(Self { extras, card })
    }

    /// Reads the atlas of a binary glTF file. `Ok(None)` when no node carries a `regia_impostor`
    /// block, which is every model that is not an exported plant.
    ///
    /// # Errors
    /// [`ImpostorExtrasError`] for a broken container, header or image.
    pub fn from_glb(bytes: &[u8]) -> Result<Option<Self>, ImpostorExtrasError> {
        let (root, bin) = split_glb(bytes)?;
        let Some(extras) = find_extras(&root)? else {
            return Ok(None);
        };
        let albedo = embedded_image(&root, bin, extras.albedo_image, "albedo_image")?;
        let normal_depth = embedded_image(&root, bin, extras.normal_depth_image, "normal_depth_image")?;
        Self::from_images(extras, albedo, normal_depth).map(Some)
    }

    /// The card for a layer with these `settings`: the captures without their finest mips when the
    /// layer's cell is smaller, in the first columns and rows of the layer's atlas when the layer's
    /// grid is larger. `None` when the layer's grid is smaller or its cell larger, because captures
    /// cannot be dropped and a missing level cannot be made up.
    #[must_use]
    pub fn card_at(&self, settings: &ImpostorSettings) -> Option<ImpostorCard> {
        if settings.grid < self.extras.grid
            || settings.cell > self.extras.cell
            || !settings.cell.is_power_of_two()
        {
            return None;
        }
        let skip = (self.extras.cell / settings.cell).ilog2() as usize;
        let placed = |levels: &[Vec<u8>]| -> Option<Vec<Vec<u8>>> {
            let levels = levels.get(skip..)?;
            if settings.grid == self.extras.grid {
                return Some(levels.to_vec());
            }
            let place = |(k, level): (usize, &Vec<u8>)| {
                let row = |grid: u32| ((grid * settings.cell) >> k).max(1) as usize * 4;
                let (from, to) = (row(self.extras.grid), row(settings.grid));
                let mut out = vec![0u8; to * to / 4];
                for (source, target) in level.chunks_exact(from).zip(out.chunks_exact_mut(to)) {
                    target[..from].copy_from_slice(source);
                }
                out
            };
            Some(levels.iter().enumerate().map(place).collect())
        };
        Some(ImpostorCard {
            centre_y: self.card.centre_y,
            radius: self.card.radius,
            albedo: placed(&self.card.albedo)?,
            normal_depth: placed(&self.card.normal_depth)?,
        })
    }

    /// GPU bytes of both images with their mips.
    #[must_use]
    pub fn bytes(&self) -> usize {
        self.card
            .albedo
            .iter()
            .chain(&self.card.normal_depth)
            .map(Vec::len)
            .sum()
    }
}

/// The checked `regia_impostor` header in a glTF document, or `None` when no node has one.
///
/// # Errors
/// [`ImpostorExtrasError`] when the block is there and wrong.
pub fn find_extras(root: &Value) -> Result<Option<ImpostorExtras>, ImpostorExtrasError> {
    let nodes = root.get("nodes").and_then(Value::as_array);
    nodes
        .into_iter()
        .flatten()
        .find_map(|node| node.get("extras")?.get(IMPOSTOR_EXTRAS_KEY))
        .map(ImpostorExtras::parse)
        .transpose()
}

/// Splits a GLB container into its JSON document and its binary chunk (glTF 2.0 § 4.4).
fn split_glb(bytes: &[u8]) -> Result<(Value, &[u8]), ImpostorExtrasError> {
    let broken = |reason: &str| ImpostorExtrasError::new("glb", reason);
    let word = |at: usize| -> Option<u32> {
        let b = bytes.get(at..at.checked_add(4)?)?;
        Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    };
    if bytes.get(..4) != Some(b"glTF") || word(4) != Some(2) {
        return Err(broken("is not a binary glTF 2.0 file"));
    }
    let mut document = None;
    let mut bin: &[u8] = &[];
    let mut at = 12usize;
    while let (Some(len), Some(kind)) = (word(at), word(at.saturating_add(4))) {
        let start = at + 8;
        let chunk = start
            .checked_add(len as usize)
            .and_then(|end| bytes.get(start..end))
            .ok_or_else(|| broken("ends inside a chunk"))?;
        match &kind.to_le_bytes() {
            b"JSON" if document.is_none() => {
                document = Some(
                    serde_json::from_slice(chunk)
                        .map_err(|e| broken(&format!("has a broken document: {e}")))?,
                );
            }
            b"BIN\0" if bin.is_empty() => bin = chunk,
            _ => {}
        }
        at = start + chunk.len();
    }
    let document = document.ok_or_else(|| broken("has no document"))?;
    Ok((document, bin))
}

/// Bytes of the image `index`, which must live in the file's own binary chunk.
fn embedded_image<'a>(
    root: &Value,
    bin: &'a [u8],
    index: usize,
    field: &'static str,
) -> Result<&'a [u8], ImpostorExtrasError> {
    let image = root
        .get("images")
        .and_then(|images| images.get(index))
        .ok_or_else(|| {
            ImpostorExtrasError::new(
                field,
                format!("names image {index}, which the file does not have"),
            )
        })?;
    let view = image
        .get("bufferView")
        .and_then(Value::as_u64)
        .and_then(|v| usize::try_from(v).ok())
        .and_then(|v| root.get("bufferViews")?.get(v))
        .ok_or_else(|| {
            ImpostorExtrasError::new(field, format!("names image {index}, which is not embedded"))
        })?;
    let size = |key: &str| {
        view.get(key)
            .map_or(Some(0), Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
    };
    size("byteOffset")
        .zip(size("byteLength"))
        .and_then(|(start, len)| bin.get(start..start.checked_add(len)?))
        .filter(|bytes| !bytes.is_empty() && view.get("buffer").and_then(Value::as_u64) == Some(0))
        .ok_or_else(|| {
            ImpostorExtrasError::new(
                field,
                format!("names image {index}, whose bytes are not in the file"),
            )
        })
}

/// Decodes an 8-bit RGBA PNG of exactly `side` × `side`. The size is checked on the header, before
/// any pixel buffer exists.
fn decode_png(bytes: &[u8], side: u32, field: &'static str) -> Result<Vec<u8>, ImpostorExtrasError> {
    let broken = |e: png::DecodingError| ImpostorExtrasError::new(field, format!("does not decode: {e}"));
    let mut decoder = png::Decoder::new(Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::IDENTITY);
    let mut reader = decoder.read_info().map_err(broken)?;
    let info = reader.info();
    if (info.width, info.height) != (side, side) {
        return Err(ImpostorExtrasError::new(
            field,
            format!(
                "is {}x{} texels, but grid x cell is {side}x{side}",
                info.width, info.height
            ),
        ));
    }
    if info.color_type != png::ColorType::Rgba || info.bit_depth != png::BitDepth::Eight {
        return Err(ImpostorExtrasError::new(field, "is not an 8-bit RGBA image"));
    }
    let mut pixels = vec![0u8; side as usize * side as usize * 4];
    if reader.output_buffer_size() != Some(pixels.len()) {
        return Err(ImpostorExtrasError::new(field, "has an unexpected size"));
    }
    reader.next_frame(&mut pixels).map_err(broken)?;
    Ok(pixels)
}
