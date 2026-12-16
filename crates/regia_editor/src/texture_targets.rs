// SPDX-License-Identifier: MPL-2.0
//! The texture viewer's per-target readout: one row for each platform target the project
//! enables (`[platforms.<os>]` in the manifest) with the format the cook picks there, the cooked
//! size after `max_size`, the GPU memory of the mip chain and the cooked file size
//! (`regia_asset_pipeline::texture_target_size`).
//!
//! The rows are estimated from the source size, its alpha, the `.meta` import settings and the
//! manifest, without encoding, and cached until the asset, an import-settings write or a manifest
//! write changes them, so drawing them costs nothing per frame.

use std::path::Path;

use regia_asset_pipeline::texture_target_size::{TextureTargetSize, texture_target_sizes};
use regia_render::LabTexture;

/// What a readout was computed for: the asset path, the import-settings write count and the
/// manifest revision.
type ReadoutKey = (String, u64, u64);

/// The cached rows of the open texture.
pub struct TextureTargetReadout {
    key: Option<ReadoutKey>,
    rows: Result<Vec<TextureTargetSize>, String>,
}

impl Default for TextureTargetReadout {
    fn default() -> Self {
        Self {
            key: None,
            rows: Ok(Vec::new()),
        }
    }
}

impl TextureTargetReadout {
    /// The rows for `path` (whose level 0 is `base`) under `root`, recomputed only when the
    /// asset, an import-settings write or a manifest write moved since the last call.
    pub fn rows(
        &mut self,
        root: Option<&Path>,
        path: &str,
        base: &LabTexture,
    ) -> &Result<Vec<TextureTargetSize>, String> {
        let key = (
            path.to_owned(),
            crate::asset_ops_agent::IMPORT_SETTINGS_WRITES.load(std::sync::atomic::Ordering::Relaxed),
            crate::closure_settings::manifest_revision(),
        );
        if self.key.as_ref() != Some(&key) {
            self.rows = readout(root, path, base);
            self.key = Some(key);
        }
        &self.rows
    }
}

/// The per-target rows for the texture at project-relative `path` whose level 0 is `base`.
///
/// # Errors
/// The manifest is unreadable or has invalid `[cook]` texture keys, or the source is an HDR or
/// container texture (no estimate).
pub fn readout(root: Option<&Path>, path: &str, base: &LabTexture) -> Result<Vec<TextureTargetSize>, String> {
    let manifest = match root {
        Some(root) => {
            let manifest_path = crate::project_settings::manifest_path(root);
            match std::fs::read_to_string(&manifest_path) {
                Ok(text) => Some(text),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(format!("{}: {e}", manifest_path.display())),
            }
        }
        None => None,
    };
    let platforms = match manifest.as_deref() {
        Some(text) => {
            let table: toml::Table = text.parse().map_err(|e| format!("Regia.toml: {e}"))?;
            crate::project_settings_ext::platform_targets_in(&table)
        }
        None => Vec::new(),
    };
    let source = crate::mesh_source::resolve_asset_path(root, path);
    let has_alpha = base.rgba.iter().skip(3).step_by(4).any(|&a| a < 255);
    texture_target_sizes(
        manifest.as_deref(),
        &source,
        base.width,
        base.height,
        has_alpha,
        &platforms,
    )
}

/// A byte count for the readout: B, KiB or MiB with one decimal.
#[must_use]
pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    let b = bytes as f64;
    if b < KIB {
        format!("{bytes} B")
    } else if b < KIB * KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{:.1} MiB", b / (KIB * KIB))
    }
}

/// Draws the readout: a grid with one row per enabled target, or a note when none is enabled
/// or the source has no estimate.
pub fn readout_ui(ui: &mut egui::Ui, rows: &Result<Vec<TextureTargetSize>, String>) {
    ui.label(egui::RichText::new(tr!("ed-texture-targets-heading", "Size per platform target")).strong());
    let rows = match rows {
        Ok(rows) => rows,
        Err(err) => {
            ui.weak(err.as_str());
            return;
        }
    };
    if rows.is_empty() {
        ui.weak(tr!(
            "ed-texture-targets-none",
            "No platform targets are enabled (Project settings ▸ Platforms)."
        ));
        return;
    }
    egui::Grid::new("asset-viewer-texture-targets")
        .striped(true)
        .num_columns(5)
        .show(ui, |ui| {
            ui.strong(tr!("ed-texture-targets-target", "Target"));
            ui.strong(tr!("ed-texture-targets-format", "Format"));
            ui.strong(tr!("ed-texture-targets-size", "Size"));
            ui.strong(tr!("ed-texture-targets-memory", "In memory"));
            ui.strong(tr!("ed-texture-targets-disk", "On disk"));
            ui.end_row();
            for row in rows {
                let memory = format_bytes(row.memory_bytes);
                let disk = format_bytes(row.disk_bytes);
                let target = ui.label(row.platform.as_str());
                crate::a11y_audit::name(
                    target,
                    egui::WidgetType::Label,
                    &tr!(
                        "ed-texture-targets-row",
                        "{ $target }: { $format }, { $width }×{ $height }, { $memory } in memory, { $disk } on disk",
                        target = row.platform.as_str(),
                        format = row.format.as_str(),
                        width = row.width,
                        height = row.height,
                        memory = memory.as_str(),
                        disk = disk.as_str()
                    ),
                );
                ui.label(row.format.as_str());
                ui.label(tr!(
                    "ed-texture-targets-dims",
                    "{ $width }×{ $height } · { $mips } mips",
                    width = row.width,
                    height = row.height,
                    mips = row.mips
                ));
                ui.label(memory);
                ui.label(disk);
                ui.end_row();
            }
        });
}

/// A scratch project enabling the `linux` and `android` targets and holding an opaque 256×128
/// `assets/wall.png`.
#[cfg(test)]
pub(crate) fn test_project(label: &str) -> std::path::PathBuf {
    let root = regia_test_utils::unique_temp_dir(label);
    std::fs::create_dir_all(root.join("assets")).expect("assets");
    std::fs::write(
        crate::project_settings::manifest_path(&root),
        "[project]\nname = \"T\"\n\n[platforms.linux]\n\n[platforms.android]\n",
    )
    .expect("manifest");
    let mut png = Vec::new();
    image::RgbaImage::from_pixel(256, 128, image::Rgba([180, 90, 40, 255]))
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .expect("png");
    std::fs::write(root.join("assets/wall.png"), &png).expect("write png");
    root
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_read_in_binary_units() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1536), "1.5 KiB");
        assert_eq!(format_bytes(22_369_621), "21.3 MiB");
    }
}
