// SPDX-License-Identifier: MPL-2.0
//! Writing packed recipes and effect results as PNG files.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use image::ImageEncoder;
use serde::{Deserialize, Serialize};

use super::{
    ProcessedImage, SourceImage, TextureBackend, TextureEffect, TextureEncoding, TextureGpuError,
    TextureProcessor, TransferStats, codes,
};
use crate::texture_pack::{TexPackError, decode_image, pack_rgba8_with};

/// What [`export_texpack`] wrote.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TexpackExport {
    /// The PNG.
    pub out: PathBuf,
    /// Its width, texels.
    pub width: u32,
    /// Its height, texels.
    pub height: u32,
    /// Where the channels were packed.
    pub backend: TextureBackend,
    /// Every file the recipe read.
    pub inputs: Vec<PathBuf>,
}

/// One file of [`export_effects`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EffectOutput {
    /// The PNG to write.
    pub out: PathBuf,
    /// The effects, in order. Empty converts the source to `encoding`.
    #[serde(default)]
    pub effects: Vec<TextureEffect>,
    /// How the written R, G and B store their values.
    #[serde(default)]
    pub encoding: TextureEncoding,
}

/// One file [`export_effects`] wrote.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextureFile {
    /// The PNG.
    pub out: PathBuf,
    /// Where its last step ran.
    pub backend: TextureBackend,
}

/// What [`export_effects`] wrote.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectsExport {
    /// The source's width, texels, and every output's.
    pub width: u32,
    /// The source's height, texels, and every output's.
    pub height: u32,
    /// The files, in the order asked for.
    pub files: Vec<TextureFile>,
    /// The processor's transfers after the work.
    pub transfers: TransferStats,
}

fn bad_output(message: String) -> TextureGpuError {
    TextureGpuError::new(codes::BAD_OUTPUT, message)
}

/// One spelling per file, for a file that may not exist yet: its directory's canonical path and
/// its name.
fn identity(path: &Path) -> PathBuf {
    if let Ok(path) = std::fs::canonicalize(path) {
        return path;
    }
    let dir = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    match (std::fs::canonicalize(dir), path.file_name()) {
        (Ok(dir), Some(name)) => dir.join(name),
        _ => std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()),
    }
}

/// Checks that each of `outputs` is a `.png` that is neither one of `inputs` nor named twice.
fn check_outputs<'a>(
    outputs: impl Iterator<Item = &'a Path>,
    inputs: &[PathBuf],
) -> Result<(), TextureGpuError> {
    let inputs: Vec<PathBuf> = inputs.iter().map(|p| identity(p)).collect();
    let mut seen = Vec::new();
    for out in outputs {
        let png = out
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("png"));
        if !png {
            return Err(bad_output(format!(
                "{}: the output must be a .png",
                out.display()
            )));
        }
        let id = identity(out);
        if inputs.contains(&id) {
            return Err(bad_output(format!(
                "{}: the output is one of the files it is made from",
                out.display()
            )));
        }
        if seen.contains(&id) {
            return Err(bad_output(format!("{}: named by two outputs", out.display())));
        }
        seen.push(id);
    }
    Ok(())
}

fn png_bytes(out: &Path, image: (u32, u32, &[u8])) -> Result<Vec<u8>, TextureGpuError> {
    let (width, height, rgba8) = image;
    let mut bytes = Vec::new();
    image::codecs::png::PngEncoder::new(&mut bytes)
        .write_image(rgba8, width, height, image::ExtendedColorType::Rgba8)
        .map_err(|e| TextureGpuError::new(codes::WRITE, format!("{}: {e}", out.display())))?;
    Ok(bytes)
}

fn write(out: &Path, bytes: &[u8]) -> Result<(), TextureGpuError> {
    crate::cook_ledger::write_atomic(out, bytes)
        .map_err(|e| TextureGpuError::new(codes::WRITE, format!("{}: {e}", out.display())))
}

/// Packs the `.texpack.ron` at `recipe` with `processor` and writes the RGBA8 result to the PNG
/// `out`. The file is the same on both backends.
///
/// # Errors
/// Any [`crate::texture_pack::codes`] value, [`codes::BAD_OUTPUT`], [`codes::WRITE`], or the GPU's
/// reason when `processor` requires it.
pub fn export_texpack(
    recipe: &Path,
    out: &Path,
    processor: &TextureProcessor,
) -> Result<TexpackExport, TexPackError> {
    let _span = tracing::info_span!("texpack_export").entered();
    let mut reads = vec![recipe.to_path_buf()];
    check_outputs(std::iter::once(out), &reads)?;
    let (image, backend) = pack_rgba8_with(recipe, processor)?;
    reads.extend(image.inputs.iter().cloned());
    check_outputs(std::iter::once(out), &reads)?;
    write(out, &png_bytes(out, (image.width, image.height, &image.rgba8))?)?;
    Ok(TexpackExport {
        out: out.to_path_buf(),
        width: image.width,
        height: image.height,
        backend,
        inputs: image.inputs,
    })
}

/// Runs each of `outputs` on the image file `source`, whose R, G and B are stored as `encoding`,
/// and writes the results as PNGs. The source is decoded and uploaded once for all of them, and
/// each output is read back once. No file is written unless every output was computed, and a write
/// that fails leaves every output as it was.
///
/// # Errors
/// [`codes::BAD_OUTPUT`], [`codes::BAD_EFFECT`], [`codes::WRITE`], a source that is missing or does
/// not decode (`texpack_missing_source`, `texpack_decode`), or the GPU's reason when `processor`
/// requires it.
pub fn export_effects(
    source: &Path,
    encoding: TextureEncoding,
    outputs: &[EffectOutput],
    processor: &TextureProcessor,
) -> Result<EffectsExport, TextureGpuError> {
    let _span = tracing::info_span!("texture_effects_export", outputs = outputs.len()).entered();
    if outputs.is_empty() {
        return Err(bad_output("name at least one output".into()));
    }
    check_outputs(outputs.iter().map(|o| o.out.as_path()), &[source.to_path_buf()])?;
    for output in outputs {
        super::effects::passes(&output.effects)?;
    }
    let (width, height, rgba8) = decode_image(source).map_err(|e| TextureGpuError::new(e.code, e.message))?;
    let source: Arc<SourceImage> = SourceImage::new(width, height, rgba8)?;
    let mut encoded = Vec::with_capacity(outputs.len());
    for output in outputs {
        let image = processor.apply(&source, encoding, &output.effects)?;
        let ProcessedImage { rgba8, backend, .. } = processor.read(&image, output.encoding)?;
        encoded.push((png_bytes(&output.out, (width, height, &rgba8))?, backend));
    }
    let writes: Vec<(&Path, &[u8])> = outputs
        .iter()
        .zip(&encoded)
        .map(|(output, (bytes, _))| (output.out.as_path(), bytes.as_slice()))
        .collect();
    crate::cook_ledger::write_all_atomic(&regia_core::atomic_file::HostFileOps, &writes).map_err(
        |(index, e)| TextureGpuError::new(codes::WRITE, format!("{}: {e}", outputs[index].out.display())),
    )?;
    let files = outputs
        .iter()
        .zip(&encoded)
        .map(|(output, (_, backend))| TextureFile {
            out: output.out.clone(),
            backend: *backend,
        })
        .collect();
    Ok(EffectsExport {
        width,
        height,
        files,
        transfers: processor.stats(),
    })
}
