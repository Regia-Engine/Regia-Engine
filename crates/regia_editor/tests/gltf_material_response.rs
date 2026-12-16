// SPDX-License-Identifier: MPL-2.0
//! `KHR_materials_specular` and `KHR_materials_sheen` through the editor's glTF loader
//! ([`load_gltf_model_with_options`]): the authored factors land on the loaded part's material,
//! beside the thin film the file also carries, and a file without the extensions loads the plain
//! material.

use std::sync::Arc;

use regia_editor::mesh_source::{GltfLoadOptions, load_gltf_model_with_options};
use regia_render::{CpuMaterial, SheenFactors, SpecularFactors};
use serde_json::json;

fn glb(material: serde_json::Value) -> Vec<u8> {
    let tri: [f32; 9] = [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0];
    let mut bin: Vec<u8> = tri.iter().flat_map(|v| v.to_le_bytes()).collect();
    let json = json!({
        "asset": { "version": "2.0" },
        "extensionsUsed": ["KHR_materials_specular", "KHR_materials_sheen", "KHR_materials_iridescence", "KHR_materials_ior"],
        "scene": 0,
        "scenes": [{ "nodes": [0] }],
        "nodes": [{ "mesh": 0 }],
        "materials": [material],
        "meshes": [{ "primitives": [{ "attributes": { "POSITION": 0 }, "material": 0 }] }],
        "buffers": [{ "byteLength": 36 }],
        "bufferViews": [{ "buffer": 0, "byteOffset": 0, "byteLength": 36 }],
        "accessors": [
            { "bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3", "min": [0.0, 0.0, 0.0], "max": [1.0, 1.0, 0.0] }
        ]
    });
    let mut json_bytes = serde_json::to_vec(&json).expect("fixture json");
    while !json_bytes.len().is_multiple_of(4) {
        json_bytes.push(b' ');
    }
    while !bin.len().is_multiple_of(4) {
        bin.push(0);
    }
    let total = 12 + 8 + json_bytes.len() + 8 + bin.len();
    let mut out = Vec::with_capacity(total);
    out.extend(b"glTF");
    out.extend(2u32.to_le_bytes());
    out.extend((total as u32).to_le_bytes());
    out.extend((json_bytes.len() as u32).to_le_bytes());
    out.extend(b"JSON");
    out.extend(&json_bytes);
    out.extend((bin.len() as u32).to_le_bytes());
    out.extend(b"BIN\0");
    out.extend(&bin);
    out
}

fn load(material: serde_json::Value) -> Arc<CpuMaterial> {
    let dir = regia_test_utils::unique_temp_dir("gltf-material-response");
    let path = dir.join("model.glb");
    std::fs::write(&path, glb(material)).expect("write fixture");
    let model = load_gltf_model_with_options(
        &path,
        &Arc::new(CpuMaterial::default()),
        &|_| true,
        GltfLoadOptions::default(),
    )
    .expect("load");
    assert_eq!(model.parts.len(), 1);
    Arc::clone(&model.parts[0].material)
}

#[test]
fn authored_specular_sheen_and_film_reach_the_loaded_material() {
    let material = load(json!({
        "name": "Satin",
        "pbrMetallicRoughness": { "baseColorFactor": [0.5, 0.4, 0.3, 1.0], "metallicFactor": 0.0 },
        "extensions": {
            "KHR_materials_ior": { "ior": 2.24 },
            "KHR_materials_specular": { "specularFactor": 0.4, "specularColorFactor": [1.0, 0.9, 0.8] },
            "KHR_materials_sheen": {
                "sheenColorFactor": [0.6, 0.5, 0.4],
                "sheenRoughnessFactor": 0.35
            },
            "KHR_materials_iridescence": {
                "iridescenceFactor": 1.0,
                "iridescenceIor": 2.24,
                "iridescenceThicknessMinimum": 132.0,
                "iridescenceThicknessMaximum": 132.0
            }
        }
    }));
    assert_eq!(
        material.specular,
        SpecularFactors {
            factor: 0.4,
            color: [1.0, 0.9, 0.8],
            map_unsampled: false,
        }
    );
    assert_eq!(
        material.sheen,
        SheenFactors {
            color: [0.6, 0.5, 0.4],
            roughness: 0.35,
            map_unsampled: false,
        }
    );
    assert_eq!(material.thin_film.factor, 1.0);
    assert_eq!(material.thin_film.ior, 2.24);
    assert_eq!(material.thin_film.thickness_min, 132.0);
    assert_eq!(material.thin_film.thickness_max, 132.0);
}

#[test]
fn a_file_without_the_extensions_loads_the_plain_response() {
    let material = load(json!({
        "name": "Plain",
        "pbrMetallicRoughness": { "baseColorFactor": [0.5, 0.4, 0.3, 1.0] }
    }));
    assert_eq!(material.specular, SpecularFactors::DEFAULT);
    assert_eq!(material.sheen, SheenFactors::OFF);
}

#[test]
fn a_specular_factor_of_zero_survives_the_load() {
    let material = load(json!({
        "pbrMetallicRoughness": {},
        "extensions": { "KHR_materials_specular": { "specularFactor": 0.0 } }
    }));
    assert_eq!(material.specular.factor, 0.0);
    assert_eq!(material.specular.color, [1.0; 3]);
}
