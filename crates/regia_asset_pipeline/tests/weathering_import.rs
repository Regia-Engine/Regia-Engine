// SPDX-License-Identifier: MPL-2.0
//! `extras.regia_weathering` and `extras.regia_bent_normal` import (ADR-16670): the blocks reach the
//! cooked material with their scalars, look, mask and bent-normal map; the maps are dependencies and
//! keep the channels the shader reads. A file without the extras, or with a version this importer
//! does not read, cooks as before. The fixture is `tests/fixtures/gltf/weathered_panel.gltf`: one
//! triangle, four materials (full blocks, a bare block, no extras, a later version).

use regia_asset::{AssetId, CookedStandardMaterial, TextureCookUsage, TextureSlot, WornSurfaceParams};
use regia_asset_pipeline::gltf_extensions::{GltfExtensionRegistry, GltfExtensionTable};
use regia_asset_pipeline::{Forward, GltfImportResult, TextureCookQuality, import_gltf_path};
use regia_test_utils::fuzz::fuzz_loader;

const FIXTURE: &str = include_str!("fixtures/gltf/weathered_panel.gltf");

fn import(json: &str) -> GltfImportResult {
    let dir = regia_test_utils::unique_temp_dir("weathering_import");
    let path = dir.join("panel.gltf");
    std::fs::write(&path, json).expect("write the glTF");
    let result = import_gltf_path(
        &path,
        AssetId::new_random(),
        Forward::Keep,
        "desktop",
        None,
        TextureCookQuality::High,
    )
    .expect("import");
    let _ = std::fs::remove_dir_all(&dir);
    result
}

fn material(result: &GltfImportResult, name: &str) -> (CookedStandardMaterial, Vec<AssetId>) {
    let asset = result
        .sub_assets
        .iter()
        .find(|s| s.path == format!("material/{name}"))
        .unwrap_or_else(|| panic!("material {name}"));
    (
        CookedStandardMaterial::from_postcard(&asset.payload).expect("cooked material"),
        asset.dependencies.clone(),
    )
}

fn table(json: &str) -> GltfExtensionTable {
    GltfExtensionTable::from_bytes(json.as_bytes(), &mut GltfExtensionRegistry::new())
}

#[test]
fn both_extras_reach_the_cooked_material_with_their_maps_as_dependencies() {
    let result = import(FIXTURE);
    let (cooked, deps) = material(&result, "M_Worn");
    let weathering = cooked.authored.weathering.as_ref().expect("weathering");
    assert_eq!(
        (weathering.wear, weathering.age, weathering.dirt),
        (0.75, 0.25, 0.5)
    );
    assert_eq!(
        weathering.worn,
        WornSurfaceParams {
            metal_color: [0.9, 0.6, 0.3],
            grime_color: [0.05, 0.04, 0.03],
            dust_color: [0.5, 0.45, 0.4],
            worn_roughness: 0.25,
            grime_roughness: 0.8,
            dust_roughness: 0.9,
        }
    );
    for (name, slot) in [
        ("mask", &weathering.mask),
        ("bent normal", &cooked.authored.bent_normal_map),
    ] {
        let Some(TextureSlot::Asset(id)) = slot else {
            panic!("the {name} is not a cooked slot: {slot:?}");
        };
        assert!(deps.contains(id), "the {name} is a dependency of the material");
    }
    assert_ne!(weathering.mask, cooked.authored.bent_normal_map);
}

/// Scalars of 0 keep the block, because a game raises them at run time.
#[test]
fn a_bare_block_keeps_the_mask_and_takes_the_defaults() {
    let (cooked, _) = material(&import(FIXTURE), "M_Defaults");
    let weathering = cooked.authored.weathering.as_ref().expect("weathering");
    assert_eq!(
        (weathering.wear, weathering.age, weathering.dirt),
        (0.0, 0.0, 0.0)
    );
    assert_eq!(weathering.worn, WornSurfaceParams::default());
    assert!(weathering.mask.is_some());
    assert_eq!(cooked.authored.bent_normal_map, None);
}

#[test]
fn no_extras_and_a_later_version_cook_exactly_alike() {
    let result = import(FIXTURE);
    let (bare, _) = material(&result, "M_Bare");
    let (future, _) = material(&result, "M_Future");
    assert_eq!(bare.authored.weathering, None);
    assert_eq!(bare.authored.bent_normal_map, None);
    let mut renamed = future.authored.clone();
    renamed.name = bare.authored.name.clone();
    assert_eq!(renamed, bare.authored);
}

#[test]
fn the_mask_cooks_linear_with_every_channel_and_the_bent_normal_as_a_normal_map() {
    let usages = table(FIXTURE).extension_texture_usages();
    assert!(usages.contains(&(0, TextureCookUsage::ColorLinear)), "{usages:?}");
    assert!(usages.contains(&(1, TextureCookUsage::NormalMap)), "{usages:?}");
}

#[test]
fn hostile_values_clamp_or_read_as_the_defaults() {
    let one = |extras: &str| {
        table(&format!(
            r#"{{"textures":[{{"source":0}}],"images":[{{}}],"materials":[{{"extras":{extras}}}]}}"#
        ))
    };
    let t = one(
        r#"{"regia_weathering":{"version":1,"wear":7,"age":-1,"dirt":"much",
             "mask":{"index":99},"worn":{"metal_color":[2,-1,"x"],"dust_roughness":null}}}"#,
    );
    let m = t.material(0).expect("material");
    let w = m.weathering.expect("block");
    assert_eq!((w.wear, w.age, w.dirt), (1.0, 0.0, 0.0));
    assert_eq!(
        w.worn.metal_color,
        [1.0, 0.0, WornSurfaceParams::default().metal_color[2]]
    );
    assert_eq!(w.worn.dust_roughness, WornSurfaceParams::default().dust_roughness);
    assert!(m.textures.is_empty(), "an index past the list is no texture");
    // Not an object, no version, a version of the wrong type.
    for extras in [
        r#"{"regia_weathering":3,"regia_bent_normal":[]}"#,
        r#"{"regia_weathering":{"wear":1},"regia_bent_normal":{"index":0}}"#,
        r#"{"regia_weathering":{"version":"1"},"regia_bent_normal":{"version":1.5,"index":0}}"#,
        "7",
    ] {
        assert!(one(extras).material(0).is_none(), "{extras}");
    }
}

/// Mutated extras never panic the parser, and every value it returns stays in range.
#[test]
fn mutated_extras_never_panic_and_stay_in_range() {
    fuzz_loader(FIXTURE.as_bytes(), 0x1667_0001, 400, |bytes: &[u8]| {
        let table = GltfExtensionTable::from_bytes(bytes, &mut GltfExtensionRegistry::new());
        for w in table.materials.iter().filter_map(|m| m.weathering) {
            let values = [
                w.wear,
                w.age,
                w.dirt,
                w.worn.worn_roughness,
                w.worn.grime_roughness,
                w.worn.dust_roughness,
            ];
            assert!(values.iter().all(|v| (0.0..=1.0).contains(v)), "{w:?}");
        }
        serde_json::from_slice::<serde_json::Value>(bytes).map(|_| ())
    });
}
