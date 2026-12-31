// SPDX-License-Identifier: MPL-2.0
//! Gaussian-splat captures from glTF (`KHR_gaussian_splatting`) and SPZ files.
//!
//! Both readers produce the [`SplatAsset`] the 3DGS PLY importer produces ([`crate::ply_import::gaussian`]):
//! linear opacity, positive standard deviations, unit XYZW rotations and spherical harmonics with the
//! Condon–Shortley phase, in the source's world axes. [`import_splat_file`] reads any of the three.
use crate::ImportError;
use crate::mesh_convert::UpAxis;
use crate::ply_import::PlyImportSettings;
use regia_asset::gaussian_splats::SplatAsset;
use std::path::Path;

#[doc(hidden)]
pub mod fixture;
mod gltf;
mod spz;
#[cfg(test)]
mod tests;
mod transform;

pub(crate) use self::gltf::strip_splat_primitives;
pub use self::gltf::{import_gaussian_gltf, is_gaussian_gltf};
pub use self::spz::import_spz;

/// Largest splat source read, in bytes.
const MAX_FILE_BYTES: usize = 512 * 1024 * 1024;

/// Most warnings kept for one file: a hostile file can earn one per primitive.
const MAX_WARNINGS: usize = 16;

/// Why a splat source was refused.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct SplatSourceError {
    /// The agent error code: `splat_gltf_invalid`, `splat_gltf_unsupported`, `splat_spz_invalid`,
    /// `splat_spz_unsupported`, `splat_limit`, `splat_settings` or `splat_io`.
    pub code: &'static str,
    /// What is wrong, with the place in the file.
    pub message: String,
}

impl SplatSourceError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// The container a capture came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SplatSourceFormat {
    /// A plain 3DGS PLY.
    Ply,
    /// glTF 2.0 with `KHR_gaussian_splatting`.
    Gltf,
    /// SPZ.
    Spz,
}

impl SplatSourceFormat {
    /// The name in agent results: `ply`, `gltf` or `spz`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Ply => "ply",
            Self::Gltf => "gltf",
            Self::Spz => "spz",
        }
    }
}

/// What a source says about itself besides its splats.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SplatSourceInfo {
    /// The container.
    pub format: SplatSourceFormat,
    /// The SPZ version, 1 to 4.
    pub version: Option<u32>,
    /// The glTF `colorSpace`. The coefficients are stored as the file has them.
    pub color_space: Option<String>,
    /// Whether an SPZ file says its splats were trained for antialiased rendering.
    pub antialiased: bool,
    /// Parts of the file the importer left out, at most sixteen.
    pub warnings: Vec<String>,
}

impl SplatSourceInfo {
    fn new(format: SplatSourceFormat) -> Self {
        Self {
            format,
            version: None,
            color_space: None,
            antialiased: false,
            warnings: Vec::new(),
        }
    }
}

/// An imported capture.
#[derive(Clone, Debug)]
pub struct SplatImport {
    /// The splats, ready to cook.
    pub asset: SplatAsset,
    /// What the source says about itself.
    pub info: SplatSourceInfo,
}

/// Adds a warning once, up to [`MAX_WARNINGS`].
fn warn(warnings: &mut Vec<String>, text: String) {
    if warnings.len() < MAX_WARNINGS && !warnings.contains(&text) {
        warnings.push(text);
    }
}

/// A name from the file, short enough for a message.
fn clip(name: &str) -> String {
    name.chars().take(80).collect()
}

fn too_large() -> SplatSourceError {
    SplatSourceError::new("splat_limit", "the splat source is larger than 512 MiB")
}

/// Reads a `.ply`, `.gltf`, `.glb` or `.spz` capture from disk. `settings` is the `.meta` settings
/// string: a glTF takes `scale` and `forward`, the other two keep the file's own.
///
/// # Errors
/// The importer's error, or `splat_io` for a file that cannot be read or has another extension.
pub fn import_splat_file(path: &Path, settings: Option<&str>) -> Result<SplatImport, ImportError> {
    let bytes = crate::mesh_convert::read_capped(path, MAX_FILE_BYTES as u64)
        .map_err(|_| too_large())?
        .map_err(|message| SplatSourceError::new("splat_io", message))?;
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    import_splat_bytes(&bytes, &ext, path.parent(), settings)
}

/// [`import_splat_file`] for bytes in memory. `extension` is lowercase without the dot; `base` is the
/// folder relative glTF buffers are read from.
///
/// # Errors
/// As [`import_splat_file`].
pub fn import_splat_bytes(
    bytes: &[u8],
    extension: &str,
    base: Option<&Path>,
    settings: Option<&str>,
) -> Result<SplatImport, ImportError> {
    match extension {
        "gltf" | "glb" => import_gaussian_gltf(bytes, base, settings),
        "spz" => {
            check_no_settings(settings)?;
            Ok(import_spz(bytes)?)
        }
        "ply" => {
            let settings = PlyImportSettings::try_from_meta_string(settings)?;
            if settings.scale != 1.0 || settings.up_axis != UpAxis::Y {
                return Err(SplatSourceError::new(
                    "splat_settings",
                    "a 3DGS PLY keeps the file's scale and axes: transform the capture before import",
                )
                .into());
            }
            Ok(SplatImport {
                asset: crate::ply_import::gaussian::import_gaussian_ply(bytes)?,
                info: SplatSourceInfo::new(SplatSourceFormat::Ply),
            })
        }
        other => Err(SplatSourceError::new(
            "splat_io",
            format!(".{} is not a splat source (.ply, .gltf, .glb, .spz)", clip(other)),
        )
        .into()),
    }
}

/// An SPZ source has no import settings: a scale or an axis there would be ignored silently.
pub(crate) fn check_no_settings(settings: Option<&str>) -> Result<(), SplatSourceError> {
    match settings.map_or("", str::trim) {
        "" | "()" => Ok(()),
        _ => Err(SplatSourceError::new(
            "splat_settings",
            "an SPZ file takes no .meta settings: the import keeps the file's scale and axes",
        )),
    }
}
