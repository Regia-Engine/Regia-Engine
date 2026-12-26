// SPDX-License-Identifier: MPL-2.0
//! The `_DEFORM` vertex attribute (ADR-15400): read, quantized, kept per vertex through the cook,
//! counted in the import report, and refused when unreadable.

use regia_asset::{AssetId, CookedMesh, DeformWeightCounts};

use crate::gltf_write::GlbScalar;
use crate::gltf_write::pin_scene::deform_scene;
use crate::texture_compress::TextureCookQuality;
use crate::{DEFORM_WEIGHT_INVALID_CODE, Forward, GltfImportResult, ImportError, import_gltf_glb_bytes};

fn import(weights: Option<GlbScalar>) -> Result<GltfImportResult, ImportError> {
    let glb = deform_scene(weights).to_glb().expect("the fixture writes");
    import_gltf_glb_bytes(
        &glb,
        AssetId::new_random(),
        Forward::Keep,
        "linux",
        TextureCookQuality::Low,
    )
}

/// The cooked weights in ascending order (the cook renumbers vertices).
fn sorted_weights(mesh: &CookedMesh) -> Vec<u8> {
    let mut weights = mesh
        .deform_weights(0)
        .expect("the mesh has deform weights")
        .to_vec();
    weights.sort_unstable();
    weights
}

const WANT: [u8; 8] = [0, 0, 0, 0, 128, 128, 255, 255];

fn want_counts() -> DeformWeightCounts {
    DeformWeightCounts {
        rigid: 4,
        partial: 2,
        free: 2,
    }
}

fn assert_imported(result: &GltfImportResult) {
    let mesh = &result.primary_mesh;
    assert_eq!(mesh.vertex_count, 8);
    assert_eq!(mesh.deform_weights.len(), 8);
    assert_eq!(sorted_weights(mesh), WANT);
    assert_eq!(mesh.deform_weight_counts(0), Some(want_counts()));
    assert_eq!(result.mesh_deform.len(), 1);
    assert_eq!(result.mesh_deform.values().next(), Some(&want_counts()));
    mesh.validate().expect("a cooked mesh with weights validates");
}

#[test]
fn float_weights_import_quantized_and_counted() {
    let result = import(Some(GlbScalar::F32(vec![0.0, 0.0, 0.0, 0.0, 0.5, 0.5, 1.0, 1.0])))
        .expect("FLOAT _DEFORM imports");
    assert_imported(&result);
}

#[test]
fn normalized_u8_weights_import() {
    let result = import(Some(GlbScalar::U8 {
        values: vec![0, 0, 0, 0, 128, 128, 255, 255],
        normalized: true,
    }))
    .expect("normalized UNSIGNED_BYTE _DEFORM imports");
    assert_imported(&result);
}

#[test]
fn normalized_u16_weights_import() {
    let result = import(Some(GlbScalar::U16 {
        values: vec![0, 0, 0, 0, 32768, 32768, 65535, 65535],
        normalized: true,
    }))
    .expect("normalized UNSIGNED_SHORT _DEFORM imports");
    assert_imported(&result);
}

#[test]
fn no_attribute_stores_no_channel() {
    let result = import(None).expect("a mesh without _DEFORM imports");
    let mesh = &result.primary_mesh;
    assert!(mesh.deform_weights.is_empty());
    assert_eq!(mesh.deform_weights(0), None);
    assert_eq!(mesh.deform_weight_counts(0), None);
    assert!(result.mesh_deform.is_empty());
}

#[test]
fn out_of_range_weights_are_clamped() {
    let result = import(Some(GlbScalar::F32(vec![
        -3.0, -0.25, 0.0, 0.0, 0.5, 0.5, 1.0, 7.5,
    ])))
    .expect("out-of-range weights clamp, they do not fail the import");
    assert_imported(&result);
}

#[test]
fn a_nan_weight_is_refused() {
    let err = import(Some(GlbScalar::F32(vec![
        0.0,
        0.0,
        f32::NAN,
        0.0,
        0.5,
        0.5,
        1.0,
        1.0,
    ])))
    .expect_err("a NaN weight must not import");
    assert!(matches!(err, ImportError::DeformWeightInvalid(_)), "{err:?}");
    assert_eq!(err.code(), Some(DEFORM_WEIGHT_INVALID_CODE));
    assert!(err.to_string().contains("NaN"), "{err}");
}

#[test]
fn unnormalized_integer_weights_are_refused() {
    for weights in [
        GlbScalar::U8 {
            values: vec![0; 8],
            normalized: false,
        },
        GlbScalar::U16 {
            values: vec![0; 8],
            normalized: false,
        },
    ] {
        let err = import(Some(weights)).expect_err("an unnormalized integer _DEFORM must not import");
        assert_eq!(err.code(), Some(DEFORM_WEIGHT_INVALID_CODE), "{err}");
    }
}

#[test]
fn a_short_weight_list_is_refused() {
    let err = import(Some(GlbScalar::F32(vec![0.0; 5]))).expect_err("5 weights for 8 vertices");
    assert_eq!(err.code(), Some(DEFORM_WEIGHT_INVALID_CODE), "{err}");
    assert!(err.to_string().contains("5 entries for 8 vertices"), "{err}");
}

/// The two quads share an edge whose corners are duplicated with identical position, normal and
/// UV; only the weight differs (rigid on the left, free on the right). The cook keeps both copies,
/// each with its own weight, and never blends them.
#[test]
fn coincident_vertices_keep_their_own_weights() {
    let result = import(Some(GlbScalar::F32(vec![0.0, 0.0, 0.0, 0.0, 1.0, 1.0, 1.0, 1.0]))).expect("imports");
    let mesh = &result.primary_mesh;
    assert_eq!(mesh.vertex_count, 8, "the duplicated seam vertices stay distinct");
    assert_eq!(sorted_weights(mesh), [0, 0, 0, 0, 255, 255, 255, 255]);
    // Every triangle is all-rigid or all-free: no vertex moved across the seam.
    let weights = mesh.deform_weights(0).expect("weights");
    let indices = mesh.lod_indices(0).expect("LOD0 decodes");
    let (triangles, _) = indices.as_chunks::<3>();
    assert_eq!(triangles.len(), 4);
    for triangle in triangles {
        let corners = triangle.map(|i| weights[i as usize]);
        assert!(
            corners.iter().all(|w| *w == corners[0]),
            "mixed triangle {corners:?}"
        );
    }
}
