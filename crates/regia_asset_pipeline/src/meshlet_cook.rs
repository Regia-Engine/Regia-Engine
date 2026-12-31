// SPDX-License-Identifier: MPL-2.0
//! Cooked meshlets (`.fmlt`) for the visibility-buffer path (`docs/specs/27` § 4.2 stage 3).
//!
//! With `meshlets: true` in a glTF's `.meta` settings, `regia cook` writes one
//! [`regia_render::visbuffer::MESHLET_TYPE_PATH`] sub-asset per cooked mesh primitive
//! (`meshlets/<node>/primitive_<i>`, next to `mesh/<node>/primitive_<i>`). The clusters are
//! built over the cooked mesh as the runtime decodes it
//! ([`regia_render::visbuffer::cooked_mesh_lod0`]),
//! so they index the vertex buffer a game uploads. The runtime reads them with
//! [`regia_render::MeshletMesh::from_cooked_file`] and links no cooker.
//!
//! Versioning (`specs/12` § 4a): the payload carries [`regia_render::visbuffer::MESHLET_FORMAT_VERSION`]
//! and loaders reject any other value. Meshlets are derived data, so the migration rule is a
//! recook: the cache key below hashes the cooked mesh bytes, the format version and
//! [`MESHLET_COOK_VERSION`], and a changed key rebuilds the clusters on the next cook.

use std::path::Path;

use regia_asset::{
    AssetId, COOKED_FORMAT_VERSION, CookedHeader, CookedMesh, ManifestEntry, SubAssetEntry, cooked_file_name,
    encode_cooked_file,
};

use crate::meshlet::{MeshletAttributes, MeshletSettings, build_meshlet_mesh_with_attributes};

/// Bumped whenever the meshlet cooker's output changes for the same input.
pub const MESHLET_COOK_VERSION: u32 = 1;

const MESH_TYPE_PATH: &str = "regia_asset::CookedMesh";

/// Why a primitive's meshlets were not cooked.
#[derive(Debug, thiserror::Error)]
pub enum MeshletCookError {
    /// The cooked mesh payload does not decode.
    #[error("{path}: cooked mesh: {reason}")]
    Mesh {
        /// Sub-asset path.
        path: String,
        /// Decoder message.
        reason: String,
    },
    /// The cluster builder failed.
    #[error("{path}: meshlets: {reason}")]
    Build {
        /// Sub-asset path.
        path: String,
        /// Builder message.
        reason: String,
    },
    /// Writing the cooked file failed.
    #[error("writing meshlets: {0}")]
    Io(#[from] std::io::Error),
    /// Encoding the cooked wrapper failed.
    #[error("cooked meshlet wrapper: {0}")]
    Cooked(String),
}

/// What [`cook_meshlet_sub_assets`] produced.
#[derive(Debug, Default)]
pub struct MeshletCookOutput {
    /// Manifest rows (`<source>#meshlets/...`).
    pub manifest: Vec<ManifestEntry>,
    /// `.meta` sub-asset rows.
    pub meta: Vec<SubAssetEntry>,
    /// Primitives whose clusters were rebuilt (the rest were current in the cache).
    pub built: usize,
}

/// Builds the clusters of a cooked mesh payload (postcard [`CookedMesh`]) as the cook does.
///
/// # Errors
///
/// The payload does not decode or the builder fails.
pub fn meshlets_for_cooked_mesh(
    path: &str,
    payload: &[u8],
) -> Result<regia_render::MeshletMesh, MeshletCookError> {
    let cpu = meshlet_source(path, payload)?;
    build_clusters(path, &cpu)
}

fn meshlet_source(path: &str, payload: &[u8]) -> Result<regia_asset::CpuMesh, MeshletCookError> {
    let bad = |reason: String| MeshletCookError::Mesh {
        path: path.to_string(),
        reason,
    };
    let mesh = CookedMesh::from_postcard(payload).map_err(|e| bad(e.to_string()))?;
    regia_render::visbuffer::cooked_mesh_lod0(&mesh).map_err(bad)
}

fn build_clusters(
    path: &str,
    cpu: &regia_asset::CpuMesh,
) -> Result<regia_render::MeshletMesh, MeshletCookError> {
    let attributes = (cpu.normals.len() == cpu.positions.len() && cpu.uvs.len() == cpu.positions.len())
        .then_some(MeshletAttributes {
            normals: &cpu.normals,
            uvs: &cpu.uvs,
        });
    build_meshlet_mesh_with_attributes(
        &cpu.positions,
        attributes,
        &cpu.indices,
        &MeshletSettings::default(),
    )
    .map_err(|e| MeshletCookError::Build {
        path: path.to_string(),
        reason: e.to_string(),
    })
}

fn cache_key(payload: &[u8]) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"fmlt");
    hasher.update(&regia_render::visbuffer::MESHLET_FORMAT_VERSION.to_le_bytes());
    hasher.update(&MESHLET_COOK_VERSION.to_le_bytes());
    hasher.update(payload);
    *hasher.finalize().as_bytes()
}

/// A paired output satisfies native-only requests. A native key cannot vouch for a pack
/// left beside the meshlets by a previous cook of different mesh bytes.
fn paired_cache_key(native: &[u8; 32]) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(&regia_render::visbuffer::WEBVG_PACK_MAGIC);
    hasher.update(&regia_render::visbuffer::WEBVG_PACK_FORMAT_VERSION.to_le_bytes());
    hasher.update(native);
    *hasher.finalize().as_bytes()
}

/// Writes a meshlet sub-asset for every cooked mesh primitive in `sub_assets` (path, id,
/// type path, payload) into `cache_dir`. A primitive whose cached clusters were built from the
/// same mesh bytes by the same cooker is not rebuilt (a `<cooked file>.key` beside it holds the
/// key).
///
/// # Errors
///
/// A mesh fails to decode or to cluster, or a write fails.
pub fn cook_meshlet_sub_assets<'a>(
    cache_dir: &Path,
    rel_path: &str,
    importer_version: u32,
    parent: AssetId,
    sub_assets: impl Iterator<Item = (&'a str, AssetId, &'a str, &'a [u8])>,
) -> Result<MeshletCookOutput, MeshletCookError> {
    cook_meshlet_sub_assets_with_options(cache_dir, rel_path, importer_version, parent, sub_assets, false)
}

/// Like [`cook_meshlet_sub_assets`], and when `emit_webvg_pack` is `true`, also writes
/// `<id>.vgpack` beside each cooked `.fmlt` sub-asset (`docs/specs/147-web-virtual-geometry.md`
/// § 3).
///
/// An opt-in cook reuses the cache only when the key covers both outputs and both files
/// exist. A native-only cook can reuse either key. Changing the mesh in native-only mode
/// leaves earlier packs on disk, but the next opt-in cook rebuilds them.
///
/// # Errors
///
/// A mesh fails to decode or cluster, `.vgpack` encoding fails, or an atomic file write fails.
pub fn cook_meshlet_sub_assets_with_options<'a>(
    cache_dir: &Path,
    rel_path: &str,
    importer_version: u32,
    parent: AssetId,
    sub_assets: impl Iterator<Item = (&'a str, AssetId, &'a str, &'a [u8])>,
    emit_webvg_pack: bool,
) -> Result<MeshletCookOutput, MeshletCookError> {
    let mut out = MeshletCookOutput::default();
    for (sub_path, mesh_id, type_path, payload) in sub_assets {
        if type_path != MESH_TYPE_PATH {
            continue;
        }
        let Some(path) = regia_render::visbuffer::meshlet_sub_path(sub_path) else {
            continue;
        };
        let id = AssetId::sub_asset(parent, &path);
        let file = cache_dir.join(cooked_file_name(id));
        let vgpack_file = cache_dir.join(format!("{id}.{}", regia_render::visbuffer::WEBVG_PACK_EXTENSION));
        let key_file = cache_dir.join(format!("{}.key", cooked_file_name(id)));
        let key = cache_key(payload);
        let paired_key = paired_cache_key(&key);
        let current = regia_asset::cook_set::is_file(&file)
            && regia_asset::cook_set::read(&key_file).is_ok_and(|cached| {
                if emit_webvg_pack {
                    cached == paired_key && regia_asset::cook_set::is_file(&vgpack_file)
                } else {
                    cached == key || cached == paired_key
                }
            });
        if !current {
            let _span = tracing::info_span!("cook_meshlets", path = %path).entered();
            let cpu = meshlet_source(&path, payload)?;
            let mesh = build_clusters(&path, &cpu)?;
            let bytes = mesh.to_bytes();
            let header = CookedHeader {
                format_version: COOKED_FORMAT_VERSION,
                type_tag: regia_core::id::TypePathHash::of(regia_render::visbuffer::MESHLET_TYPE_PATH),
                asset_id: id,
                importer_version,
                dependencies: vec![mesh_id],
                payload_len: bytes.len() as u64,
            };
            let cooked =
                encode_cooked_file(&header, &bytes).map_err(|e| MeshletCookError::Cooked(e.to_string()))?;
            // Invalidate the old key before replacing either file. A failed second write
            // must force a rebuild even if the next request restores the previous input.
            match regia_asset::cook_set::remove(&key_file) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            crate::cook_ledger::write_atomic(&file, &cooked)?;
            if emit_webvg_pack {
                let attrs = regia_render::visbuffer::WebvgPackAttributes {
                    normals: (cpu.normals.len() == cpu.positions.len()).then_some(cpu.normals.as_slice()),
                    uvs: (cpu.uvs.len() == cpu.positions.len()).then_some(cpu.uvs.as_slice()),
                    cavity: None,
                };
                let vgpack_bytes = regia_render::visbuffer::encode_webvg_pack(&mesh, &cpu.positions, attrs)
                    .map_err(|e| MeshletCookError::Build {
                    path: path.clone(),
                    reason: e.to_string(),
                })?;
                crate::cook_ledger::write_atomic(&vgpack_file, &vgpack_bytes)?;
            }
            let written_key = if emit_webvg_pack { &paired_key } else { &key };
            crate::cook_ledger::write_atomic(&key_file, written_key)?;
            out.built += 1;
        }
        out.manifest.push(ManifestEntry {
            path: format!("{rel_path}#{path}"),
            id,
            type_path: regia_render::visbuffer::MESHLET_TYPE_PATH.to_string(),
        });
        out.meta.push(SubAssetEntry {
            path,
            id,
            type_path: regia_render::visbuffer::MESHLET_TYPE_PATH.to_string(),
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cooked_sphere() -> Vec<u8> {
        cooked_sphere_grid(12, 24)
    }

    fn cooked_sphere_grid(rings: u32, segments: u32) -> Vec<u8> {
        // A UV sphere through the mesh cook, as a glTF primitive would be.
        let mut positions = Vec::new();
        let mut normals = Vec::new();
        let mut uvs = Vec::new();
        for r in 0..=rings {
            let phi = std::f32::consts::PI * r as f32 / rings as f32;
            for s in 0..=segments {
                let theta = std::f32::consts::TAU * s as f32 / segments as f32;
                let n = [phi.sin() * theta.cos(), phi.cos(), phi.sin() * theta.sin()];
                positions.push(n);
                normals.push(n);
                uvs.push([s as f32 / segments as f32, r as f32 / rings as f32]);
            }
        }
        let mut indices = Vec::new();
        for r in 0..rings {
            for s in 0..segments {
                let a = r * (segments + 1) + s;
                let b = a + segments + 1;
                indices.extend_from_slice(&[a, b, a + 1, a + 1, b, b + 1]);
            }
        }
        let cpu = regia_asset::CpuMesh {
            positions,
            normals,
            uvs,
            tangents: Vec::new(),
            indices,
            ..Default::default()
        };
        let cooked =
            crate::mesh_cook::pack_cooked_mesh(&crate::mesh_cook::cook_mesh(cpu), None).expect("pack");
        cooked.to_postcard().expect("postcard")
    }

    #[test]
    fn cooked_meshlets_index_the_runtime_mesh_and_round_trip() {
        let dir = std::env::temp_dir().join(format!("regia-meshlet-cook-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let payload = cooked_sphere();
        let parent = AssetId::new_random();
        let mesh_id = AssetId::sub_asset(parent, "mesh/Rock/primitive_0");
        let subs = [(
            "mesh/Rock/primitive_0",
            mesh_id,
            MESH_TYPE_PATH,
            payload.as_slice(),
        )];
        let first =
            cook_meshlet_sub_assets(&dir, "assets/rock.gltf", 1, parent, subs.iter().copied()).expect("cook");
        assert_eq!(first.built, 1);
        assert_eq!(first.manifest.len(), 1);
        assert_eq!(
            first.manifest[0].path,
            "assets/rock.gltf#meshlets/Rock/primitive_0"
        );
        // Same mesh bytes: the cached clusters are reused.
        let again = cook_meshlet_sub_assets(&dir, "assets/rock.gltf", 1, parent, subs.iter().copied())
            .expect("recook");
        assert_eq!(again.built, 0);
        // The runtime reads the cooked file with no cooker and it matches the runtime mesh.
        let bytes = std::fs::read(dir.join(cooked_file_name(first.manifest[0].id))).expect("read");
        let meshlets = regia_render::MeshletMesh::from_cooked_file(&bytes).expect("load");
        let cpu =
            regia_render::visbuffer::cooked_mesh_lod0(&CookedMesh::from_postcard(&payload).expect("mesh"))
                .expect("lod0");
        assert_eq!(meshlets.source_vertex_count as usize, cpu.positions.len());
        assert_eq!(meshlets.source_index_count as usize, cpu.indices.len());
        assert!(meshlets.level_count() > 1, "a simplification DAG, not one level");
        // Another asset type is refused.
        let header = CookedHeader {
            format_version: COOKED_FORMAT_VERSION,
            type_tag: regia_core::id::TypePathHash::of(MESH_TYPE_PATH),
            asset_id: mesh_id,
            importer_version: 1,
            dependencies: Vec::new(),
            payload_len: payload.len() as u64,
        };
        let wrong = encode_cooked_file(&header, &payload).expect("encode");
        assert!(matches!(
            regia_render::MeshletMesh::from_cooked_file(&wrong),
            Err(regia_render::visbuffer::MeshletFormatError::WrongType)
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cook_meshlet_sub_assets_emits_vgpack_only_when_enabled() {
        let dir = regia_test_utils::unique_temp_dir("regia-meshlet-cook-vgpack");
        let payload = cooked_sphere();
        let parent = AssetId::new_random();
        let mesh_id = AssetId::sub_asset(parent, "mesh/Rock/primitive_0");
        let subs = [(
            "mesh/Rock/primitive_0",
            mesh_id,
            MESH_TYPE_PATH,
            payload.as_slice(),
        )];
        let default_out =
            cook_meshlet_sub_assets(&dir, "assets/rock.gltf", 1, parent, subs.iter().copied()).expect("cook");
        let id = default_out.manifest[0].id;
        let vgpack_path = dir.join(format!("{id}.vgpack"));
        assert!(!vgpack_path.exists(), "default cook must not emit .vgpack");

        let opt_in = cook_meshlet_sub_assets_with_options(
            &dir,
            "assets/rock.gltf",
            1,
            parent,
            subs.iter().copied(),
            true,
        )
        .expect("cook with vgpack");
        assert_eq!(opt_in.built, 1);
        assert!(
            vgpack_path.is_file(),
            "opt-in cook must emit <id>.vgpack beside .fmlt"
        );
        let bytes = std::fs::read(&vgpack_path).expect("read vgpack");
        let decoded = regia_render::visbuffer::decode_webvg_pack(&bytes).expect("decode vgpack");
        assert!(decoded.header.page_count >= 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_native_recook_cannot_mark_an_older_web_pack_current() {
        let dir = regia_test_utils::TempDir::new("meshlet-webvg-recook");
        let parent = AssetId::new_random();
        let path = "mesh/Rock/primitive_0";
        let mesh_id = AssetId::sub_asset(parent, path);
        let cook = |payload: &[u8], web| {
            cook_meshlet_sub_assets_with_options(
                &dir,
                "assets/rock.gltf",
                1,
                parent,
                std::iter::once((path, mesh_id, MESH_TYPE_PATH, payload)),
                web,
            )
            .expect("cook")
        };
        let first = cooked_sphere();
        let second = cooked_sphere_grid(8, 16);
        let id = cook(&first, true).manifest[0].id;
        let pack = dir.join(format!("{id}.vgpack"));
        let read = || {
            let bytes = std::fs::read(&pack).expect("read pack");
            regia_render::visbuffer::decode_webvg_pack(&bytes).expect("decode pack")
        };
        let old = read();
        assert_eq!(cook(&first, true).built, 0);
        assert_eq!(cook(&first, false).built, 0);
        assert_eq!(cook(&second, false).built, 1);
        let native = std::fs::read(dir.join(cooked_file_name(id))).expect("read native meshlets");
        let mesh = regia_render::MeshletMesh::from_cooked_file(&native).expect("load native meshlets");
        assert_ne!(old.header.source_vertex_count, mesh.source_vertex_count);
        assert_eq!(cook(&second, true).built, 1);
        let new = read();
        assert_eq!(new.header.source_vertex_count, mesh.source_vertex_count);
        assert_eq!(new.header.source_index_count, mesh.source_index_count);
        assert_eq!(cook(&second, true).built, 0);
    }

    #[test]
    fn a_failed_web_pack_write_cannot_validate_the_wrong_native_mesh() {
        let dir = regia_test_utils::TempDir::new("meshlet-webvg-failed-write");
        let parent = AssetId::new_random();
        let path = "mesh/Rock/primitive_0";
        let mesh_id = AssetId::sub_asset(parent, path);
        let cook = |payload: &[u8], web| {
            cook_meshlet_sub_assets_with_options(
                &dir,
                "assets/rock.gltf",
                1,
                parent,
                std::iter::once((path, mesh_id, MESH_TYPE_PATH, payload)),
                web,
            )
        };
        let first = cooked_sphere();
        let id = cook(&first, false).expect("native cook").manifest[0].id;
        let file = dir.join(cooked_file_name(id));
        let expected = std::fs::read(&file).expect("native meshlets");
        std::fs::create_dir(dir.join(format!("{id}.vgpack"))).expect("block pack rename");
        let failed = cook(&cooked_sphere_grid(8, 16), true);
        assert!(matches!(failed, Err(MeshletCookError::Io(_))));
        cook(&first, false).expect("restore first mesh");
        assert_eq!(std::fs::read(&file).expect("read restored meshlets"), expected);
    }
}
