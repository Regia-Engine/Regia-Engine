// SPDX-License-Identifier: MPL-2.0
//! The starter `core` pack's terrain stack (`docs/specs/61` § 4.1) parses and validates as a
//! `.terrain.layers.ron` and every map it names is in the pack.

use regia_terrain::layers::TerrainLayers;
use std::path::Path;

#[test]
fn starter_core_terrain_layers_parse_and_name_pack_textures() {
    let pack = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../starter-content/core");
    let text =
        std::fs::read_to_string(pack.join("terrain/core.terrain.layers.ron")).expect("read the layer stack");
    let layers = TerrainLayers::from_ron(&text).expect("the starter layer stack parses and validates");
    let names: Vec<&str> = layers.layers.iter().map(|l| l.name.as_str()).collect();
    assert_eq!(names, ["soil", "grass", "rock", "sand", "gravel", "snow"]);
    for layer in &layers.layers {
        for map in [
            &layer.albedo_texture,
            &layer.normal_texture,
            &layer.height_texture,
            &layer.orm_texture,
        ] {
            let path = map
                .as_deref()
                .unwrap_or_else(|| panic!("{}: a map is missing", layer.name));
            let in_pack = path
                .strip_prefix("starter/")
                .unwrap_or_else(|| panic!("{path} is not under starter/"));
            assert!(
                pack.join(in_pack).is_file(),
                "{}: {path} is not in the pack",
                layer.name
            );
        }
    }
}
