// SPDX-License-Identifier: MPL-2.0
//! The voxel half of the mesh-layer cook (spec 122 § 11.2 item 7, ADR-16872): where `<map>.voxfield` goes, whether
//! the one on disk is the cook's, and the project's field cap.

use std::path::{Path, PathBuf};

use regia_voxel_core::{DEFAULT_FIELD_CAP_BYTES, VoxelField};
use regia_world_geom::cook::CookError;
use regia_world_geom::cooked::decode_canonical;
use regia_world_geom::meshlayers::{LayerSource, MeshLayersDocument, MeshLayersError};

use super::MeshLayersCookError;

/// The largest `voxel_field_cap_mib`: 1 TiB, far above any field the volume limits allow.
const MAX_CAP_MIB: i64 = 1 << 20;

fn parse(document: &[u8]) -> Result<MeshLayersDocument, MeshLayersCookError> {
    let text = std::str::from_utf8(document)
        .map_err(|e| CookError::Document(MeshLayersError::Parse(format!("not UTF-8: {e}"))))?;
    Ok(MeshLayersDocument::from_ron(text).map_err(CookError::Document)?)
}

/// The voxel field file of the cooked file `out_file`: the same path with the extension `voxfield`.
#[must_use]
pub fn voxfield_path(out_file: &Path) -> PathBuf {
    out_file.with_extension("voxfield")
}

/// The voxel field file the cook of `document` into `out_file` writes, `None` for a document without volumes.
///
/// # Errors
///
/// `meshlayers_invalid` when a `Volume` layer's `sdf` has that file name: the cooked files of a map lie beside its
/// sources, so the cook could write over its own input. The document's own parse errors.
pub fn voxfield_output(document: &[u8], out_file: &Path) -> Result<Option<PathBuf>, MeshLayersCookError> {
    output_of(&parse(document)?, out_file)
}

pub(super) fn output_of(
    doc: &MeshLayersDocument,
    out_file: &Path,
) -> Result<Option<PathBuf>, MeshLayersCookError> {
    if doc.voxel_volumes.is_empty() {
        return Ok(None);
    }
    let path = voxfield_path(out_file);
    for layer in &doc.layers {
        let LayerSource::Volume { sdf, .. } = &layer.source else {
            continue;
        };
        let same = match (Path::new(sdf).file_name(), path.file_name()) {
            (Some(source), Some(output)) => source.eq_ignore_ascii_case(output),
            _ => false,
        };
        if same {
            return Err(CookError::Document(MeshLayersError::Invalid(format!(
                "layer `{}`: the source `{sdf}` has the name of the map's cooked voxel field; rename the source",
                layer.id
            )))
            .into());
        }
    }
    Ok(Some(path))
}

/// Whether the file at `path` is the field the canonical section `canonical` names: it decodes, its volumes and hash
/// are the table's, and it is within the cap.
pub(super) fn field_matches(path: &Path, canonical: &[u8], cap_bytes: u64) -> bool {
    // A file over the cap cannot hold a field within it, so it is not read into memory.
    if std::fs::metadata(path).map_or(true, |m| m.len() > cap_bytes) {
        return false;
    }
    let (Ok(bytes), Ok(cooked)) = (std::fs::read(path), decode_canonical(canonical)) else {
        return false;
    };
    let Ok(field) = VoxelField::decode(&bytes) else {
        return false;
    };
    let hash = field.field_hash();
    field.resident_bytes() <= cap_bytes
        && field.volumes().len() == cooked.voxels.len()
        && field
            .volumes()
            .iter()
            .zip(&cooked.voxels)
            .all(|(spec, row)| *spec == row.spec && hash == row.field_hash)
}

/// The voxel field cap, bytes, for the cook of `document`, whose file is `source`: `[terrain] voxel_field_cap_mib` of
/// the nearest `Regia.toml` in the folders above `source` (spec 122 § 14.4), else [`DEFAULT_FIELD_CAP_BYTES`]. A
/// document without volumes reads no file.
///
/// # Errors
///
/// [`MeshLayersCookError::VoxelCap`] when that file does not read or parse, or the value is not a whole number of MiB
/// from 1 to 1048576; the document's own parse errors.
pub fn project_voxel_cap(document: &[u8], source: &Path) -> Result<u64, MeshLayersCookError> {
    if parse(document)?.voxel_volumes.is_empty() {
        return Ok(DEFAULT_FIELD_CAP_BYTES);
    }
    let full = std::path::absolute(source).unwrap_or_else(|_| source.to_path_buf());
    let Some(manifest) = full
        .ancestors()
        .skip(1)
        .map(|dir| dir.join("Regia.toml"))
        .find(|p| p.is_file())
    else {
        return Ok(DEFAULT_FIELD_CAP_BYTES);
    };
    std::fs::read_to_string(&manifest)
        .map_err(|e| e.to_string())
        .and_then(|text| cap_of_manifest(&text))
        .map_err(|reason| MeshLayersCookError::VoxelCap {
            path: manifest,
            reason,
        })
}

fn cap_of_manifest(text: &str) -> Result<u64, String> {
    let root: toml::Table = text.parse().map_err(|e: toml::de::Error| e.to_string())?;
    let Some(terrain) = root.get("terrain") else {
        return Ok(DEFAULT_FIELD_CAP_BYTES);
    };
    let terrain = terrain.as_table().ok_or("`terrain` is not a table")?;
    let Some(value) = terrain.get("voxel_field_cap_mib") else {
        return Ok(DEFAULT_FIELD_CAP_BYTES);
    };
    value
        .as_integer()
        .filter(|mib| (1..=MAX_CAP_MIB).contains(mib))
        .map(|mib| mib.unsigned_abs() << 20)
        .ok_or_else(|| {
            format!("`[terrain] voxel_field_cap_mib` is {value}, not a whole number from 1 to {MAX_CAP_MIB}")
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const WITH_VOLUME: &str = r#"(version: 1, layers: [], voxel_volumes: [(id: "pit", min_mm: (0, 0, 0), max_mm: (8000, 8000, 8000))])"#;

    #[test]
    fn a_field_file_over_the_cap_is_not_read() {
        let dir = regia_test_utils::temp::unique_temp_dir("voxel-cap");
        std::fs::write(dir.join("pit.voxfield"), [0_u8; 65]).expect("file");
        assert!(!field_matches(&dir.join("pit.voxfield"), &[], 64));
        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    #[test]
    fn the_cap_is_the_projects_or_the_default() {
        assert_eq!(cap_of_manifest(""), Ok(DEFAULT_FIELD_CAP_BYTES));
        assert_eq!(cap_of_manifest("[terrain]\n"), Ok(DEFAULT_FIELD_CAP_BYTES));
        assert_eq!(
            cap_of_manifest("[terrain]\nvoxel_field_cap_mib = 512\n"),
            Ok(512 << 20)
        );
        for bad in ["0", "-1", "1048577", "1.5", "\"512\""] {
            let text = format!("[terrain]\nvoxel_field_cap_mib = {bad}\n");
            let reason = cap_of_manifest(&text).expect_err(bad);
            assert!(reason.contains("voxel_field_cap_mib"), "{reason}");
        }
        assert!(cap_of_manifest("terrain = 3").is_err());
        assert!(cap_of_manifest("[terrain").is_err());
    }

    #[test]
    fn the_nearest_project_file_above_the_source_gives_the_cap() {
        let dir = regia_test_utils::temp::unique_temp_dir("voxel-cap");
        let maps = dir.join("assets/maps");
        std::fs::create_dir_all(&maps).expect("folders");
        let source = maps.join("m.meshlayers.ron");
        std::fs::write(dir.join("Regia.toml"), "[terrain]\nvoxel_field_cap_mib = 3\n").expect("manifest");
        assert_eq!(
            project_voxel_cap(WITH_VOLUME.as_bytes(), &source).expect("cap"),
            3 << 20
        );
        std::fs::write(dir.join("Regia.toml"), "[terrain]\nvoxel_field_cap_mib = 0\n").expect("manifest");
        let e = project_voxel_cap(WITH_VOLUME.as_bytes(), &source).expect_err("bad cap");
        assert_eq!(e.code(), "voxel_field_cap_invalid");
        // A map without volumes does not read the setting.
        assert_eq!(
            project_voxel_cap(b"(version: 1, layers: [])", &source).expect("no volumes"),
            DEFAULT_FIELD_CAP_BYTES
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_field_file_lies_beside_the_cooked_file_and_never_over_a_source() {
        let out = Path::new("maps/m.meshlayers");
        assert_eq!(
            voxfield_output(b"(version: 1, layers: [])", out).expect("none"),
            None
        );
        assert_eq!(
            voxfield_output(WITH_VOLUME.as_bytes(), out).expect("path"),
            Some(PathBuf::from("maps/m.voxfield"))
        );
        let mut doc = parse(WITH_VOLUME.as_bytes()).expect("parses");
        doc.layers = parse(
            br#"(version: 1, layers: [(id: "cave", source: Volume(sdf: "sub/M.voxfield", iso: 0.0, cell_m: 0.25))])"#,
        )
        .expect("parses")
        .layers;
        let e = output_of(&doc, out).expect_err("the source has the output's name");
        assert_eq!(e.code(), "meshlayers_invalid");
    }
}
