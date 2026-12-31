// SPDX-License-Identifier: MPL-2.0
//! The impostor atlas of an exported plant, seen from outside: the captures carry the leaf sheet of
//! the project, the header names its layout, and the glTF import refuses a broken header with the
//! field's name.

mod plant_atlas_support;

use plant_atlas_support::{
    as_version_1, export_into, export_job_into, extras_of, json_of, large_leaf_job, project_with_leaf,
    small_plant, with_json,
};
use regia_asset::AssetId;
use regia_asset_pipeline::{Forward, ImportError, TextureCookQuality, import_gltf_glb_bytes};
use serde_json::{Value, json};

fn import(bytes: &[u8]) -> Result<(), ImportError> {
    import_gltf_glb_bytes(
        bytes,
        AssetId::new_random(),
        Forward::Keep,
        "linux",
        TextureCookQuality::Low,
    )
    .map(|_| ())
}

/// The color atlas of the file.
fn albedo(bytes: &[u8]) -> Vec<[u8; 4]> {
    let (_, _, images) = gltf::import_slice(bytes).expect("valid glTF");
    images[0].pixels.as_chunks::<4>().0.to_vec()
}

#[test]
fn exported_extras_name_their_layout() {
    let mut root = json_of(small_plant());
    let extras = extras_of(&mut root);
    assert_eq!(extras["version"], 2);
    assert_eq!(extras["layout"], "hemi_octahedral");
    assert!(extras["switch_distance_m"].as_f64().is_some_and(|d| d > 0.0));
    import(small_plant()).expect("the exporter's own file imports");
}

#[test]
fn impostor_uses_leaf_textures() {
    let root = project_with_leaf(|u, _| {
        if u < 0.5 {
            [220, 10, 10, 255]
        } else {
            [10, 160, 10, 255]
        }
    });
    let texels = albedo(&export_job_into(&large_leaf_job(), &root));
    let covered: Vec<_> = texels.iter().filter(|t| t[3] > 127).collect();
    let red = covered.iter().filter(|t| t[0] / 2 > t[1].max(t[2])).count();
    let green = covered.iter().filter(|t| t[1] / 2 > t[0].max(t[2])).count();
    assert!(
        red * 10 > covered.len() && green * 10 > covered.len(),
        "{red} red and {green} green of {} covered texels",
        covered.len()
    );
}

#[test]
fn leaf_alpha_cuts_the_captures() {
    let covered = |bytes: &[u8]| albedo(bytes).iter().filter(|t| t[3] > 127).count();
    let whole = covered(&export_into(&project_with_leaf(|_, _| [90, 140, 60, 255])));
    // The hidden texels are black: a bake that mixed them in would also darken the leaves.
    let cut = export_into(&project_with_leaf(|u, _| {
        if u < 0.5 { [90, 140, 60, 255] } else { [0, 0, 0, 0] }
    }));
    let half = covered(&cut);
    assert!(half * 10 < whole * 9, "{half} covered texels against {whole}");
}

#[test]
fn old_exports_still_import() {
    import(&as_version_1(small_plant())).expect("a file without a version imports");
}

#[test]
fn broken_extras_are_refused() {
    type Edit = (&'static str, fn(&mut Value));
    let edits: [Edit; 9] = [
        ("grid", |e| e["grid"] = json!(7)),
        ("grid", |e| e["grid"] = json!(4_000_000_000_u64)),
        ("cell", |e| e["cell"] = json!(48)),
        ("albedo_image", |e| e["albedo_image"] = json!(9)),
        ("normal_depth_image", |e| {
            e.as_object_mut().expect("an object").remove("normal_depth_image");
        }),
        // JSON has no NaN: a writer that hits one stores null.
        ("radius", |e| e["radius"] = Value::Null),
        ("centre_y", |e| e["centre_y"] = json!("NaN")),
        ("layout", |e| e["layout"] = json!("lat_long")),
        ("version", |e| e["version"] = json!(99)),
    ];
    for (field, edit) in edits {
        let bytes = with_json(small_plant(), |root| edit(extras_of(root)));
        let err = import(&bytes).expect_err(field);
        assert_eq!(err.code(), Some("impostor_extras_invalid"), "{field}: {err}");
        assert!(
            err.to_string().contains(field)
                // A grid that is in range but wrong shows as an image of the wrong size.
                || err.to_string().contains("grid x cell"),
            "{field}: {err}"
        );
    }
}
