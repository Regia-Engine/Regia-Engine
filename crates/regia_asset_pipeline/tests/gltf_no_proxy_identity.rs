// SPDX-License-Identifier: MPL-2.0
//! A glTF without `collision_*` proxies imports exactly as it did before ADR-2341: the digest of
//! every output (the primary mesh, each sub-asset's path, id, type, payload and dependencies, and the
//! `.meta` entries) is pinned. The pin was taken before ADR-2341 with this same file, which uses
//! no API that ADR added. Re-pinned when cooked models gained their node table (cooked-model v2,
//! ADR-13214): the model sub-asset's payload carries it; the vertices are unchanged. Re-pinned when
//! model imports gained a read-only `prefab/model` sub-asset and its `.meta` entry (ADR-13582); the
//! digest with those two skipped still equals the cooked-model v2 pin. Cooked meshes are digested in
//! their version 3 form: version 4 (ADR-16983) only adds two blocks and version 5 (ADR-16822) the
//! curvature stream, all empty for this file.

#[path = "support/collision_glb.rs"]
mod collision_glb;

use collision_glb::{Node, cuboid, glb, octahedron};
use regia_asset::{AssetId, CookedMesh};
use regia_asset_pipeline::{Forward, TextureCookQuality, import_gltf_glb_bytes};

/// The digest of the import of a two-mesh prop with a socket and no proxies (cooked-model v2 and
/// the generated model prefab).
const PINNED: &str = "e59910430532a2ca41a54d130bf7f79bfa56f0ca1ef652600405398f33770d4b/ef00192fe18c7182390d92157b52482f612be78db36421e7b20f906ca1cd7f74";

/// `mesh` as cooked mesh version 3 wrote it, after checking that the version 4 and 5 blocks are empty.
fn v3_bytes(mesh: &CookedMesh) -> Vec<u8> {
    assert!(mesh.stream_uv1.is_empty() && mesh.deform_weights.is_empty());
    assert!(
        mesh.stream_curvature.is_empty(),
        "no curvature was authored or asked for"
    );
    mesh.to_postcard_v3().expect("version 3 mesh")
}

fn digest(forward: Forward) -> String {
    let bytes = glb(&[
        Node {
            name: "Crate",
            translation: [0.0, 0.0, 0.0],
            mesh: Some(cuboid([-0.5, 0.0, -0.5], [0.5, 1.0, 0.5])),
        },
        Node {
            name: "Knob",
            translation: [0.0, 1.2, 0.0],
            mesh: Some(octahedron(0.2)),
        },
        Node {
            name: "socket_top",
            translation: [0.0, 1.5, 0.0],
            mesh: None,
        },
    ]);
    let parent = AssetId::sub_asset(AssetId::default(), "no-proxy-identity");
    let imported =
        import_gltf_glb_bytes(&bytes, parent, forward, "linux", TextureCookQuality::Low).expect("import");
    let mut h = blake3::Hasher::new();
    let mut field = |b: &[u8]| {
        h.update(&(b.len() as u64).to_le_bytes());
        h.update(b);
    };
    field(&v3_bytes(&imported.primary_mesh));
    for sub in &imported.sub_assets {
        field(sub.path.as_bytes());
        field(sub.id.to_string().as_bytes());
        field(sub.type_path.as_bytes());
        if sub.type_path == "regia_asset::CookedMesh" {
            field(&v3_bytes(
                &CookedMesh::from_postcard(&sub.payload).expect("sub mesh"),
            ));
        } else {
            field(&sub.payload);
        }
        for dep in &sub.dependencies {
            field(dep.to_string().as_bytes());
        }
    }
    for entry in &imported.meta_entries {
        field(entry.path.as_bytes());
        field(entry.id.to_string().as_bytes());
        field(entry.type_path.as_bytes());
    }
    h.finalize().to_hex().to_string()
}

#[test]
fn an_import_without_proxies_is_byte_identical_to_the_base() {
    let convert = digest(Forward::Convert);
    let keep = digest(Forward::Keep);
    assert_eq!(
        format!("{convert}/{keep}"),
        PINNED,
        "the import of a file without proxies changed"
    );
}
