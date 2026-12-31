// SPDX-License-Identifier: MPL-2.0
// Rectangular height patches for local terrain detail.

//! Rectangular height patches combined with a base height grid.
//!
//! Local sampled surfaces lower the base ground so collision and terrain consumers share the
//! same height. Upper surfaces remain separate collision geometry.
use std::path::Path;

use regia_phys_core::geom::height::{
    DEFAULT_PATCH_EDGE_RADIUS_SQ, HeightPatch, HeightPatchView, sample_patch_slice,
};
use serde::Deserialize;

/// File name under `assets_regia/maps/<map>/`.
pub const PATCH_FILE: &str = "mouth_surface.json";

/// "No override" cell. A finite sentinel keeps `PartialEq` on the sampler exact.
pub const NONE_M: f32 = -1.0e9;

/// One rectangular grid of ground heights, row-major with `cols` cells per row (a row is a line
/// of constant z). `origin` is the world XZ of cell (0, 0); cell (c, r) is at
/// `origin + (c, r) * spacing`.
#[derive(Debug, Clone, PartialEq)]
pub struct TerrainPatch {
    /// Patch id; a `*_skylight` patch is a skylight collapse.
    pub id: String,
    /// World XZ of cell (0, 0).
    pub origin: [f32; 2],
    /// Cell size, metres.
    pub spacing: f32,
    /// Cells per row.
    pub cols: usize,
    /// Rows.
    pub rows: usize,
    /// Heights, row-major; [`NONE_M`] where the patch leaves the grid alone.
    pub heights: Vec<f32>,
}

#[derive(Deserialize)]
struct PatchFile {
    #[serde(default)]
    spacing_m: f32,
    #[serde(default)]
    patches: Vec<PatchRow>,
}

#[derive(Deserialize)]
struct PatchRow {
    id: String,
    origin: [f32; 2],
    cols: usize,
    rows: usize,
    heights: Vec<Option<f32>>,
    #[serde(default)]
    spacing_m: Option<f32>,
}

impl TerrainPatch {
    /// Convert this patch into the physics core's [`HeightPatch`] with identical samples, sentinel
    /// and ragged-edge threshold.
    #[must_use]
    pub fn to_phys_patch(&self) -> HeightPatch {
        HeightPatch {
            origin: self.origin,
            spacing: self.spacing,
            cols: self.cols,
            rows: self.rows,
            samples: self.heights.clone(),
            unset_sentinel: NONE_M,
            edge_radius_sq: DEFAULT_PATCH_EDGE_RADIUS_SQ,
            is_shaft: self.id.ends_with("_skylight"),
        }
    }

    /// Patched ground at a world point: bilinear where the four cells round it are set, the
    /// nearest set cell at the patch's ragged edge, `None` outside the patch or over unset cells.
    pub fn sample(&self, x: f32, z: f32) -> Option<f32> {
        sample_patch_slice(
            &HeightPatchView {
                origin: self.origin,
                spacing: self.spacing,
                cols: self.cols,
                rows: self.rows,
                samples: &self.heights,
                unset_sentinel: NONE_M,
                edge_radius_sq: DEFAULT_PATCH_EDGE_RADIUS_SQ,
            },
            x,
            z,
        )
    }

    /// The patch's world rectangle `(min_x, min_z, max_x, max_z)`.
    pub fn bounds(&self) -> (f32, f32, f32, f32) {
        (
            self.origin[0],
            self.origin[1],
            self.origin[0] + (self.cols.saturating_sub(1)) as f32 * self.spacing,
            self.origin[1] + (self.rows.saturating_sub(1)) as f32 * self.spacing,
        )
    }
}

/// Parse a patch file. Rows whose `heights` length does not match `cols * rows` are skipped.
pub fn parse_patches(text: &str) -> Result<Vec<TerrainPatch>, String> {
    let file: PatchFile = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for row in file.patches {
        let spacing = row.spacing_m.unwrap_or(file.spacing_m);
        if row.cols.checked_mul(row.rows) != Some(row.heights.len())
            || !(spacing.is_finite() && spacing > 0.0)
            || !row.origin.iter().all(|v| v.is_finite())
        {
            return Err(format!(
                "patch {}: {} heights for {}x{} cells, spacing {spacing}, origin {:?}",
                row.id,
                row.heights.len(),
                row.cols,
                row.rows,
                row.origin
            ));
        }
        out.push(TerrainPatch {
            id: row.id,
            origin: row.origin,
            spacing,
            cols: row.cols,
            rows: row.rows,
            heights: row
                .heights
                .into_iter()
                .map(|h| h.filter(|v| v.is_finite()).unwrap_or(NONE_M))
                .collect(),
        });
    }
    Ok(out)
}

/// The patches for map `id` under `root` (`assets_regia/maps/<id>/mouth_surface.json`,
/// or `maps/<id>/mouth_surface.json` in the dedicated-server package), or an
/// empty list when the file is absent. A file that does not parse is reported on stderr and
/// ignored, so a bad bake never changes the ground under a match.
pub fn load_patches(root: &Path, id: &str) -> Vec<TerrainPatch> {
    let packaged = root.join("maps").join(id).join(PATCH_FILE);
    let path = if packaged.is_file() {
        packaged
    } else {
        root.join("assets_regia/maps").join(id).join(PATCH_FILE)
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    match parse_patches(&text) {
        Ok(patches) => patches,
        Err(err) => {
            eprintln!("terrain patches: {} ignored ({err})", path.display());
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn patch() -> TerrainPatch {
        // 3 x 3 cells, 2 m apart, a bowl 10 m deep in the middle; one corner unset.
        TerrainPatch {
            id: "t".into(),
            origin: [10.0, 20.0],
            spacing: 2.0,
            cols: 3,
            rows: 3,
            heights: vec![0.0, 0.0, 0.0, 0.0, -10.0, 0.0, 0.0, 0.0, NONE_M],
        }
    }

    #[test]
    fn samples_bilinear_inside_and_none_outside() {
        let p = patch();
        assert_eq!(p.sample(12.0, 22.0), Some(-10.0));
        assert_eq!(p.sample(11.0, 22.0), Some(-5.0));
        assert_eq!(p.sample(10.0, 20.0), Some(0.0));
        assert_eq!(p.sample(9.9, 20.0), None);
        assert_eq!(p.sample(14.1, 24.0), None);
    }

    #[test]
    fn a_ragged_edge_uses_the_nearest_set_cell_and_a_far_unset_cell_is_none() {
        let p = patch();
        // The unset corner (14, 24): close to the set cell (12, 24) answers, the corner itself does not.
        assert_eq!(p.sample(12.5, 24.0), Some(0.0));
        assert_eq!(p.sample(13.9, 23.9), None);
    }

    #[test]
    fn parses_the_file_format_and_rejects_a_short_row() {
        let text = r#"{"spacing_m": 0.5, "patches": [{"id": "west", "origin": [-1.0, 2.0], "cols": 2, "rows": 2, "heights": [1.0, null, 3.0, 4.0]}]}"#;
        let p = parse_patches(text).unwrap();
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].spacing, 0.5);
        assert_eq!(p[0].heights[1], NONE_M);
        assert_eq!(p[0].sample(-1.0, 2.0), Some(1.0));
        let bad = r#"{"spacing_m": 0.5, "patches": [{"id": "w", "origin": [0, 0], "cols": 2, "rows": 2, "heights": [1.0]}]}"#;
        assert!(parse_patches(bad).is_err());
        // A file cannot contain the directory hierarchy needed by a map package.
        let file_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        assert!(load_patches(&file_root, "missing-map").is_empty());
    }

    #[test]
    fn a_patch_with_unusable_numbers_is_refused() {
        let file = |spacing: &str, origin: &str, cols: u64, heights: &str| {
            parse_patches(&format!(
                r#"{{"spacing_m": {spacing}, "patches": [{{"id": "w", "origin": [{origin}, 0], "cols": {cols}, "rows": {cols}, "heights": [{heights}]}}]}}"#
            ))
        };
        assert!(file("0.5", "0", 2, "1, 1, 1, 1").is_ok());
        // 2^32 squared is 2^64: the count must not wrap to the empty list's 0.
        assert!(file("0.5", "0", 1 << 32, "").is_err());
        // 1e39 does not fit an f32 and reads as infinity.
        assert!(file("1e39", "0", 2, "1, 1, 1, 1").is_err());
        assert!(file("0.5", "1e39", 2, "1, 1, 1, 1").is_err());
    }
}
