// SPDX-License-Identifier: MPL-2.0
//! The modeling document's saved bytes (`.model.ron`, `modeling-document` v1; spec 127 § 4, § 5.9, § 6;
//! ADR-10315): the canonical writer round-trips every bit, unknown fields and other
//! versions are refused with lowercase codes, the § 5.9 primitive seeds stay under 4 096 triangles, and the
//! "from asset" seed refuses skinned and morph-target meshes (`model_skinned_refused`).

use regia_asset_pipeline::modeling_document::{
    MAX_MODELING_NAME_BYTES, MAX_SEED_TRIANGLES, MAX_UV_CHANNELS, MODELING_DOCUMENT_FORMAT,
    MODELING_DOCUMENT_FORMAT_VERSION, MODELING_DOCUMENT_SUFFIX, ModelMesh, ModelSeed, ModelWeldedForm,
    ModelingDocumentError, ModelingDocumentFile, PrimitiveShape, check_export_path, codes,
    migrate_modeling_document_ron, model_glb, model_glb_with_uv_channels, model_material_name,
    modeling_document_schema_fingerprint, seed_from_gltf, seed_from_gltf_with_uv_channels, seed_primitive,
};
use regia_gen::edit::EditMesh;

/// The v1 corpus fixture (`format-corpus/modeling-document/v1.ron`).
const V1: &str = include_str!("../../regia_agent/tests/fixtures/format-corpus/modeling-document/v1.ron");
/// The v2 corpus fixture (`format-corpus/modeling-document/v2.ron`).
const V2: &str = include_str!("../../regia_agent/tests/fixtures/format-corpus/modeling-document/v2.ron");

/// Every code is lowercase ASCII, digits and `_` (the agent protocol's rule).
fn assert_code(err: &ModelingDocumentError, want: &str) {
    let code = err.code();
    assert_eq!(code, want, "{err}");
    assert!(
        code.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
        "{code}"
    );
    let message = err.to_string();
    assert!(
        message.starts_with(|c: char| c.is_ascii_lowercase()),
        "the message starts lowercase: {message}"
    );
}

/// A small document with awkward floats: negative zero, a subnormal, the largest finite value, values with
/// no short decimal form, and UVs.
fn awkward_document() -> ModelingDocumentFile {
    let mesh = EditMesh {
        positions: vec![
            [0.0, -0.0, 1.0],
            [f32::MIN_POSITIVE / 8.0, 0.1, -0.3],
            [f32::MAX, -f32::MAX, 1.0e-7],
            [std::f32::consts::PI, std::f32::consts::E, 16_777_217.0],
        ],
        uvs: vec![
            [0.0, 1.0],
            [0.333_333_34, 0.666_666_7],
            [-0.0, 2.5],
            [1.0e-30, 7.0],
        ],
        triangles: vec![[0, 1, 2], [0, 2, 3]],
        materials: vec![0, 255],
    };
    ModelingDocumentFile::new(
        ModelSeed::Primitive {
            shape: PrimitiveShape::RoundedBox,
            size: [2.0, 0.5, 1.25],
        },
        Some("assets/models/column.glb".to_owned()),
        mesh,
    )
}

fn bits(mesh: &ModelMesh) -> (Vec<u32>, Vec<u32>) {
    (
        mesh.positions
            .as_flattened()
            .iter()
            .map(|v| v.to_bits())
            .collect(),
        mesh.uvs.as_flattened().iter().map(|v| v.to_bits()).collect(),
    )
}

/// Test 1 (acceptance): save and load the document bytes. The canonical writer's text reads back equal to
/// the bit (every `f32`, including `-0.0` and a subnormal), writing it again gives the same bytes, an unknown
/// field anywhere is refused and named, and another version is refused with a lowercase error that names it.
#[test]
fn modeling_document_v1_round_trips() {
    assert_eq!(MODELING_DOCUMENT_FORMAT, "modeling-document");
    assert_eq!(MODELING_DOCUMENT_FORMAT_VERSION, 2);
    assert_eq!(MODELING_DOCUMENT_SUFFIX, ".model.ron");

    let doc = awkward_document();
    let text = doc.to_ron().expect("writes");
    assert!(text.starts_with('('), "{text}");
    assert!(text.contains("format_version: 2"), "{text}");
    assert!(!text.contains('\r'));
    let back = ModelingDocumentFile::from_ron(&text).expect("reads back");
    assert_eq!(bits(&back.mesh), bits(&doc.mesh), "every float bit survives");
    assert_eq!(back, doc);
    assert_eq!(
        back.to_ron().expect("writes again"),
        text,
        "byte-identical rewrite"
    );
    assert_eq!(back.edit_mesh().hash(), doc.edit_mesh().hash());

    // The v2 corpus fixture is canonical: it reads and writes back byte for byte.
    let fixture_v2 = ModelingDocumentFile::from_ron(V2).expect("the v2 corpus fixture reads");
    assert_eq!(
        fixture_v2.to_ron().expect("writes"),
        V2,
        "the v2 corpus fixture is the canonical text"
    );
    assert_eq!(fixture_v2.extra_uvs.len(), 1);
    assert_eq!(fixture_v2.uv_seams.len(), 2);
    assert_eq!(migrate_modeling_document_ron(V2).expect("v2 is current"), V2);

    // The frozen v1 corpus fixture migrates cleanly to v2 with empty extra_uvs and uv_seams.
    let migrated_v1_doc = ModelingDocumentFile::from_ron(V1).expect("v1 migrates on load");
    assert_eq!(migrated_v1_doc.format_version, 2);
    assert!(migrated_v1_doc.extra_uvs.is_empty());
    assert!(migrated_v1_doc.uv_seams.is_empty());
    let migrated_v1_text = migrate_modeling_document_ron(V1).expect("v1 migrates");
    assert!(migrated_v1_text.contains("format_version: 2"));
    assert_eq!(
        ModelingDocumentFile::from_ron(&migrated_v1_text).expect("migrated reloads"),
        migrated_v1_doc
    );

    // Unknown fields: top level, inside the mesh and inside a seed variant.
    for (from, to, field) in [
        (
            "format_version: 2,",
            "format_version: 2,\n    history: [],",
            "history",
        ),
        ("positions: [", "normals: [],\n        positions: [", "normals"),
        (
            "shape: RoundedBox,",
            "shape: RoundedBox,\n        radius: 0.1,",
            "radius",
        ),
    ] {
        let patched = text.replacen(from, to, 1);
        assert_ne!(patched, text, "the patch applied: {from}");
        let err = ModelingDocumentFile::from_ron(&patched).expect_err("unknown field refused");
        assert_code(&err, codes::PARSE_FAILED);
        assert!(
            matches!(err, ModelingDocumentError::UnknownField { .. }),
            "{err:?}"
        );
        assert!(err.to_string().contains(field), "{err}");
    }

    // A newer version is refused before the body is read (even a body this build cannot parse).
    let newer = text.replacen("format_version: 2", "format_version: 3", 1);
    let err = ModelingDocumentFile::from_ron(&newer).expect_err("newer refused");
    assert_code(&err, codes::NEWER_FORMAT);
    assert!(err.to_string().contains("version 3"), "{err}");
    let newer_shape = newer.replacen("mesh: (", "mesh_v3: (", 1);
    let err = ModelingDocumentFile::from_ron(&newer_shape).expect_err("newer refused first");
    assert_code(&err, codes::NEWER_FORMAT);
    let err = migrate_modeling_document_ron(&newer).expect_err("no migrator from the future");
    assert_code(&err, codes::NEWER_FORMAT);
    // Version 0 was never written.
    let older = text.replacen("format_version: 2", "format_version: 0", 1);
    let err = ModelingDocumentFile::from_ron(&older).expect_err("v0 refused");
    assert_code(&err, codes::PARSE_FAILED);
    assert!(err.to_string().contains("version 0"), "{err}");

    // The document rules hold on load.
    let bad_index = text.replacen("(0, 2, 3)", "(0, 2, 4)", 1);
    assert_ne!(bad_index, text);
    let err = ModelingDocumentFile::from_ron(&bad_index).expect_err("index out of range");
    assert_code(&err, codes::INVALID_INPUT);
    let bad_slot = text.replacen("255", "256", 1);
    let err = ModelingDocumentFile::from_ron(&bad_slot).expect_err("slot above 255");
    assert_code(&err, codes::INVALID_INPUT);
    let outside = text.replacen("assets/models/column.glb", "../column.glb", 1);
    let err = ModelingDocumentFile::from_ron(&outside).expect_err("export outside assets/");
    assert_code(&err, codes::INVALID_INPUT);
    let not_glb = text.replacen("column.glb", "column.gltf", 1);
    let err = ModelingDocumentFile::from_ron(&not_glb).expect_err("export is a .glb");
    assert_code(&err, codes::INVALID_INPUT);
    let bad_size = text.replacen("size: (2.0, 0.5, 1.25)", "size: (2.0, 0.0, 1.25)", 1);
    assert_ne!(bad_size, text);
    let err = ModelingDocumentFile::from_ron(&bad_size).expect_err("a seed size must be > 0");
    assert_code(&err, codes::INVALID_INPUT);

    // Every seed variant round-trips.
    for seed in [
        ModelSeed::Empty,
        ModelSeed::Blockout {
            group: "arcade".to_owned(),
        },
        ModelSeed::Asset {
            asset: "assets/props/crate.glb".to_owned(),
        },
    ] {
        let doc = ModelingDocumentFile::new(seed, None, EditMesh::default());
        let text = doc.to_ron().expect("writes");
        assert_eq!(
            ModelingDocumentFile::from_ron(&text).expect("reads"),
            doc,
            "{text}"
        );
    }
    let blank = ModelingDocumentFile::new(
        ModelSeed::Blockout { group: String::new() },
        None,
        EditMesh::default(),
    );
    assert_code(&blank.validate().expect_err("blank group"), codes::INVALID_INPUT);

    // The schema fingerprint names every field and the element shapes, so a shape change shows in
    // `cargo xtask check-formats`.
    let fp = modeling_document_schema_fingerprint();
    // Printed for the `format-hashes.ron` row (BLAKE3 of this text; `cargo xtask check-formats` recomputes it).
    eprintln!(
        "modeling-document fingerprint: {fp}\nmodeling-document hash: {}",
        blake3::hash(fp.as_bytes()).to_hex()
    );
    for want in [
        "format_version",
        "seed",
        "export",
        "mesh",
        "positions",
        "uvs",
        "triangles",
        "materials",
        "RoundedBox",
        "SweepRoundedRect",
        "Blockout",
        "[f32;3]",
    ] {
        assert!(fp.contains(want), "{want} missing from {fp}");
    }
}

/// Floats survive the text for many bit patterns, not only the hand-picked ones (a fixed LCG; no clock).
#[test]
fn modeling_document_floats_round_trip_by_bits() {
    let mut state: u64 = 0x5eed_1234_9abc_def0;
    let mut next = || {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (state >> 32) as u32
    };
    let mut positions = Vec::new();
    while positions.len() < 3000 {
        let p = [
            f32::from_bits(next()),
            f32::from_bits(next()),
            f32::from_bits(next()),
        ];
        if p.iter().all(|v| v.is_finite()) {
            positions.push(p);
        }
    }
    let triangles: Vec<[u32; 3]> = (0..1000u32).map(|t| [3 * t, 3 * t + 1, 3 * t + 2]).collect();
    let mesh = EditMesh {
        materials: vec![7; triangles.len()],
        positions,
        uvs: Vec::new(),
        triangles,
    };
    let doc = ModelingDocumentFile::new(ModelSeed::Empty, None, mesh);
    let text = doc.to_ron().expect("writes");
    let back = ModelingDocumentFile::from_ron(&text).expect("reads");
    assert_eq!(bits(&back.mesh), bits(&doc.mesh));
}

/// Test 3 (acceptance, spec 127 § 5.9): every primitive seed is under 4 096 triangles, validates, has the
/// pinned counts, records its provenance, and round-trips through the saved bytes.
#[test]
fn primitive_seed_stays_under_4096_triangles() {
    assert_eq!(MAX_SEED_TRIANGLES, 4096);
    assert_eq!(PrimitiveShape::ALL.len(), 6);
    let size = [2.0, 1.0, 3.0];
    let mut seen = Vec::new();
    for shape in PrimitiveShape::ALL {
        let doc = seed_primitive(shape, size).expect("seeds");
        let tris = doc.mesh.triangles.len();
        assert!(
            tris > 0 && tris < MAX_SEED_TRIANGLES,
            "{shape:?}: {tris} triangles"
        );
        doc.validate().expect("a seed is a valid document");
        doc.edit_mesh().validate().expect("and a valid kernel mesh");
        assert_eq!(
            doc.seed,
            ModelSeed::Primitive { shape, size },
            "provenance records the shape and size"
        );
        assert!(doc.mesh.materials.iter().all(|&m| m == 0), "{shape:?}: one slot");
        // The seed fits its size box.
        for p in &doc.mesh.positions {
            for k in 0..3 {
                assert!(
                    p[k].abs() <= size[k] / 2.0 + 1e-5,
                    "{shape:?}: {p:?} outside the size box"
                );
            }
        }
        let text = doc.to_ron().expect("writes");
        assert_eq!(ModelingDocumentFile::from_ron(&text).expect("reads"), doc);
        seen.push((shape, doc.mesh.positions.len(), tris));
    }
    // Pinned counts (a change of a seed's segments is a visible change of the seed).
    assert_eq!(
        seen,
        vec![
            (PrimitiveShape::Box, 24, 12),
            (PrimitiveShape::RoundedBox, 486, 768),
            (PrimitiveShape::Cylinder, 134, 128),
            (PrimitiveShape::Annulus, 66, 64),
            (PrimitiveShape::Tube, 153, 256),
            (PrimitiveShape::SweepRoundedRect, 189, 320),
        ]
    );
    // The box is the 8-corner, 12-triangle cube the kernel's examples use (welded).
    let cube = seed_primitive(PrimitiveShape::Box, [1.0, 1.0, 1.0]).expect("cube");
    let mut corners: Vec<[u32; 3]> = cube.mesh.positions.iter().map(|p| p.map(f32::to_bits)).collect();
    corners.sort_unstable();
    corners.dedup();
    assert_eq!(corners.len(), 8);

    for bad in [
        [0.0, 1.0, 1.0],
        [1.0, -1.0, 1.0],
        [f32::NAN, 1.0, 1.0],
        [1.0, 1.0, f32::INFINITY],
    ] {
        let err = seed_primitive(PrimitiveShape::Box, bad).expect_err("bad size refused");
        assert_code(&err, codes::INVALID_INPUT);
    }
}

// ---------------------------------------------------------------------------------------------
// glTF fixtures for the "from asset" seed.

/// One accessor's data and JSON.
struct Accessor {
    bytes: Vec<u8>,
    component: u32,
    count: usize,
    kind: &'static str,
    minmax: Option<([f32; 3], [f32; 3])>,
}

fn f32s(values: &[f32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_le_bytes()).collect()
}

fn vec3(values: &[[f32; 3]]) -> Accessor {
    let mut min = [f32::MAX; 3];
    let mut max = [f32::MIN; 3];
    for p in values {
        for k in 0..3 {
            min[k] = min[k].min(p[k]);
            max[k] = max[k].max(p[k]);
        }
    }
    Accessor {
        bytes: f32s(values.as_flattened()),
        component: 5126,
        count: values.len(),
        kind: "VEC3",
        minmax: Some((min, max)),
    }
}

fn vec2(values: &[[f32; 2]]) -> Accessor {
    Accessor {
        bytes: f32s(values.as_flattened()),
        component: 5126,
        count: values.len(),
        kind: "VEC2",
        minmax: None,
    }
}

fn indices(values: &[u16]) -> Accessor {
    let mut bytes: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
    while !bytes.len().is_multiple_of(4) {
        bytes.push(0);
    }
    Accessor {
        bytes,
        component: 5123,
        count: values.len(),
        kind: "SCALAR",
        minmax: None,
    }
}

/// A GLB from accessors (one buffer view each) and the rest of the JSON (`meshes`, `nodes`, ...), which refers to
/// accessors by their index in `accessors`.
fn glb(accessors: &[Accessor], rest: &str) -> Vec<u8> {
    let mut bin = Vec::new();
    let mut views = Vec::new();
    let mut accs = Vec::new();
    for (i, a) in accessors.iter().enumerate() {
        let offset = bin.len();
        bin.extend_from_slice(&a.bytes);
        while !bin.len().is_multiple_of(4) {
            bin.push(0);
        }
        views.push(format!(
            r#"{{"buffer":0,"byteOffset":{offset},"byteLength":{}}}"#,
            a.bytes.len()
        ));
        let minmax = a.minmax.map_or_else(String::new, |(min, max)| {
            format!(
                r#","min":[{},{},{}],"max":[{},{},{}]"#,
                min[0], min[1], min[2], max[0], max[1], max[2]
            )
        });
        accs.push(format!(
            r#"{{"bufferView":{i},"componentType":{},"count":{},"type":"{}"{minmax}}}"#,
            a.component, a.count, a.kind
        ));
    }
    let json = format!(
        r#"{{"asset":{{"version":"2.0"}},"buffers":[{{"byteLength":{}}}],"bufferViews":[{}],"accessors":[{}],{rest}}}"#,
        bin.len(),
        views.join(","),
        accs.join(",")
    );
    let mut json = json.into_bytes();
    while !json.len().is_multiple_of(4) {
        json.push(b' ');
    }
    let total = 12 + 8 + json.len() + 8 + bin.len();
    let mut out = Vec::new();
    out.extend_from_slice(b"glTF");
    out.extend_from_slice(&2u32.to_le_bytes());
    out.extend_from_slice(&(total as u32).to_le_bytes());
    out.extend_from_slice(&(json.len() as u32).to_le_bytes());
    out.extend_from_slice(b"JSON");
    out.extend_from_slice(&json);
    out.extend_from_slice(&(bin.len() as u32).to_le_bytes());
    out.extend_from_slice(b"BIN\0");
    out.extend_from_slice(&bin);
    out
}

const TRI: [[f32; 3]; 3] = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]];

fn write_temp(tag: &str, bytes: &[u8]) -> (std::path::PathBuf, std::path::PathBuf) {
    let dir = regia_test_utils::unique_temp_dir(tag);
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join("model.glb");
    std::fs::write(&path, bytes).expect("write glb");
    (dir, path)
}

/// Test 2 (acceptance, spec 127 § 5.9): a skinned mesh (a skin on the node, `JOINTS_0`/`WEIGHTS_0` on the
/// primitive) and a mesh with morph targets are refused with `model_skinned_refused`.
#[test]
fn seed_from_asset_refuses_a_skinned_mesh() {
    let joints = Accessor {
        bytes: vec![0u8; 3 * 4],
        component: 5121,
        count: 3,
        kind: "VEC4",
        minmax: None,
    };
    let weights = Accessor {
        bytes: f32s(&[1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0]),
        component: 5126,
        count: 3,
        kind: "VEC4",
        minmax: None,
    };
    let skinned = glb(
        &[vec3(&TRI), joints, weights],
        r#""meshes":[{"primitives":[{"attributes":{"POSITION":0,"JOINTS_0":1,"WEIGHTS_0":2}}]}],
"skins":[{"joints":[1]}],
"nodes":[{"mesh":0,"skin":0},{"name":"root"}],
"scenes":[{"nodes":[0,1]}],"scene":0"#,
    );
    let (dir, path) = write_temp("model-seed-skinned", &skinned);
    let err = seed_from_gltf("assets/chars/hero.glb", &path).expect_err("a skinned mesh is refused");
    assert_code(&err, codes::SKINNED_REFUSED);
    std::fs::remove_dir_all(&dir).ok();

    // Joint attributes without a skin are a skinned primitive too.
    let joints = Accessor {
        bytes: vec![0u8; 3 * 4],
        component: 5121,
        count: 3,
        kind: "VEC4",
        minmax: None,
    };
    let weights = Accessor {
        bytes: f32s(&[1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0]),
        component: 5126,
        count: 3,
        kind: "VEC4",
        minmax: None,
    };
    let weighted = glb(
        &[vec3(&TRI), joints, weights],
        r#""meshes":[{"primitives":[{"attributes":{"POSITION":0,"JOINTS_0":1,"WEIGHTS_0":2}}]}],
"nodes":[{"mesh":0}],"scenes":[{"nodes":[0]}],"scene":0"#,
    );
    let (dir, path) = write_temp("model-seed-weighted", &weighted);
    let err = seed_from_gltf("assets/chars/hero.glb", &path).expect_err("joint attributes are refused");
    assert_code(&err, codes::SKINNED_REFUSED);
    std::fs::remove_dir_all(&dir).ok();

    let morph = glb(
        &[vec3(&TRI), vec3(&[[0.0, 0.0, 0.1]; 3])],
        r#""meshes":[{"primitives":[{"attributes":{"POSITION":0},"targets":[{"POSITION":1}]}]}],
"nodes":[{"mesh":0}],"scenes":[{"nodes":[0]}],"scene":0"#,
    );
    let (dir, path) = write_temp("model-seed-morph", &morph);
    let err = seed_from_gltf("assets/props/blob.glb", &path).expect_err("morph targets are refused");
    assert_code(&err, codes::SKINNED_REFUSED);
    std::fs::remove_dir_all(&dir).ok();

    // The same triangle without skin or morph targets seeds.
    let rigid = glb(
        &[vec3(&TRI)],
        r#""meshes":[{"primitives":[{"attributes":{"POSITION":0}}]}],
"nodes":[{"mesh":0}],"scenes":[{"nodes":[0]}],"scene":0"#,
    );
    let (dir, path) = write_temp("model-seed-rigid", &rigid);
    let doc = seed_from_gltf("assets/props/tri.glb", &path).expect("a rigid mesh seeds");
    assert_eq!(doc.mesh.positions, TRI.to_vec());
    assert_eq!(doc.mesh.triangles, vec![[0, 1, 2]]);
    assert_eq!(
        doc.seed,
        ModelSeed::Asset {
            asset: "assets/props/tri.glb".to_owned()
        }
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// Spec 127 § 5.9 (job 8181): a two-primitive glTF gives two material slots (the primitives' material indices),
/// node transforms are baked, an indexed and a non-indexed primitive both read, and UV0 fills with zeros on a
/// primitive that has none.
#[test]
fn seed_from_asset_two_primitives_give_two_material_slots() {
    let upper: [[f32; 3]; 3] = [[0.0, 0.0, 1.0], [1.0, 0.0, 1.0], [0.0, 1.0, 1.0]];
    let two = glb(
        &[
            vec3(&TRI),
            vec2(&[[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]]),
            indices(&[0, 1, 2]),
            vec3(&upper),
        ],
        r#""materials":[{"name":"a"},{"name":"b"}],
"meshes":[{"primitives":[{"attributes":{"POSITION":0,"TEXCOORD_0":1},"indices":2,"material":0},{"attributes":{"POSITION":3},"material":1}]}],
"nodes":[{"mesh":0,"translation":[0.0,2.0,0.0]}],"scenes":[{"nodes":[0]}],"scene":0"#,
    );
    let (dir, path) = write_temp("model-seed-two", &two);
    let doc = seed_from_gltf("assets/props/two.glb", &path).expect("seeds");
    assert_eq!(doc.mesh.positions.len(), 6);
    assert_eq!(doc.mesh.triangles, vec![[0, 1, 2], [3, 4, 5]]);
    assert_eq!(doc.mesh.materials, vec![0, 1], "two material slots");
    assert_eq!(
        doc.mesh.positions[0],
        [0.0, 2.0, 0.0],
        "the node translation is baked"
    );
    assert_eq!(doc.mesh.positions[5], [0.0, 3.0, 1.0]);
    assert_eq!(doc.mesh.uvs.len(), 6);
    assert_eq!(doc.mesh.uvs[1], [1.0, 0.0]);
    assert_eq!(
        doc.mesh.uvs[4],
        [0.0, 0.0],
        "no UV0 on the second primitive: zeros"
    );
    doc.validate().expect("valid");
    let text = doc.to_ron().expect("writes");
    assert_eq!(ModelingDocumentFile::from_ron(&text).expect("reads"), doc);
    std::fs::remove_dir_all(&dir).ok();

    // A slot above 255 cannot be a document slot.
    let mats: Vec<String> = (0..257).map(|i| format!(r#"{{"name":"m{i}"}}"#)).collect();
    let many = glb(
        &[vec3(&TRI)],
        &format!(
            r#""materials":[{}],
"meshes":[{{"primitives":[{{"attributes":{{"POSITION":0}},"material":256}}]}}],
"nodes":[{{"mesh":0}}],"scenes":[{{"nodes":[0]}}],"scene":0"#,
            mats.join(",")
        ),
    );
    let (dir, path) = write_temp("model-seed-slot", &many);
    let err = seed_from_gltf("assets/props/many.glb", &path).expect_err("slot 256 refused");
    assert_code(&err, codes::LIMIT_REACHED);
    std::fs::remove_dir_all(&dir).ok();
}

/// A document whose mesh is empty. Name and export checks run before the mesh rules.
fn bare_document(seed: ModelSeed, export: Option<String>) -> ModelingDocumentFile {
    ModelingDocumentFile {
        format_version: MODELING_DOCUMENT_FORMAT_VERSION,
        seed,
        export,
        mesh: ModelMesh::default(),
        extra_uvs: Vec::new(),
        uv_seams: Vec::new(),
    }
}

/// An `assets/….glb` path of exactly `n` bytes. `n` must leave room for the prefix and suffix.
fn export_path_of_len(n: usize) -> String {
    const PREFIX: &str = "assets/";
    const SUFFIX: &str = ".glb";
    let body = n - PREFIX.len() - SUFFIX.len();
    format!("{PREFIX}{}{SUFFIX}", "b".repeat(body))
}

/// `docs/formats/model-ron.md` (rules checked on load): a `group`, `asset` or `export` longer than
/// 1 024 bytes is `model_invalid_input`, the same code as a blank name or a control character.
/// `model_limit_reached` is the 256 MiB text cap, the vertex and triangle caps, and a seed material
/// slot above 255. A name of exactly 1 024 bytes is the longest that loads.
#[test]
fn overlong_group_asset_and_export_are_invalid_input() {
    let cap = "a".repeat(MAX_MODELING_NAME_BYTES);
    let over = "a".repeat(MAX_MODELING_NAME_BYTES + 1);
    let export_cap = export_path_of_len(MAX_MODELING_NAME_BYTES);
    let export_over = export_path_of_len(MAX_MODELING_NAME_BYTES + 1);
    assert_eq!(export_cap.len(), MAX_MODELING_NAME_BYTES);
    assert_eq!(export_over.len(), MAX_MODELING_NAME_BYTES + 1);

    for doc in [
        bare_document(ModelSeed::Blockout { group: cap.clone() }, None),
        bare_document(ModelSeed::Asset { asset: cap }, None),
        bare_document(ModelSeed::Empty, Some(export_cap)),
    ] {
        let text = doc.to_ron().expect("a 1024-byte name writes");
        ModelingDocumentFile::from_ron(&text).expect("1024 bytes is the longest legal name");
    }

    let refused = [
        bare_document(ModelSeed::Blockout { group: over.clone() }, None),
        bare_document(ModelSeed::Asset { asset: over.clone() }, None),
        bare_document(ModelSeed::Empty, Some(export_over)),
    ];
    let mut got = Vec::new();
    for doc in &refused {
        let text = doc.to_ron().expect("the serializer does not apply the name rule");
        let err = ModelingDocumentFile::from_ron(&text).expect_err("an over-long name is refused");
        let message = err.to_string();
        assert!(
            message.contains("1025"),
            "the refusal is the length rule, not a blank name: {message}"
        );
        assert!(message.starts_with(|c: char| c.is_ascii_lowercase()), "{message}");
        let code = err.code();
        assert!(
            code.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
            "{code}"
        );
        got.push(code);
    }

    // The seed entry point applies the same name rule before it opens the file. The file is a
    // legal rigid triangle, so dropping the length check would succeed instead of refusing.
    let (dir, path) = write_temp(
        "model-overlong-asset",
        &glb(
            &[vec3(&TRI)],
            r#""meshes":[{"primitives":[{"attributes":{"POSITION":0}}]}],
"nodes":[{"mesh":0}],"scenes":[{"nodes":[0]}],"scene":0"#,
        ),
    );
    let err = seed_from_gltf(&over, &path).expect_err("an over-long asset id is refused");
    assert!(err.to_string().contains("1025"), "{err}");
    got.push(err.code());
    std::fs::remove_dir_all(&dir).ok();

    assert_eq!(
        got,
        vec![
            codes::INVALID_INPUT,
            codes::INVALID_INPUT,
            codes::INVALID_INPUT,
            codes::INVALID_INPUT,
        ],
        "docs/formats/model-ron.md: an over-long group, asset, export or seed asset id is model_invalid_input"
    );
}

/// Exports `mesh` with [`model_glb`], writes the GLB to a temp file and reopens it with
/// [`seed_from_gltf`] (the document's own "from asset" reader).
fn export_and_reopen(tag: &str, mesh: &EditMesh) -> (Vec<u8>, EditMesh) {
    let bytes = model_glb("column", mesh).expect("export");
    let (dir, path) = write_temp(tag, &bytes);
    let back = seed_from_gltf("assets/models/column.glb", &path).expect("reopen");
    let _ = std::fs::remove_dir_all(dir);
    (bytes, back.edit_mesh())
}

/// A two-quad mesh with sparse slots (3 and 0, out of order) and UVs.
fn sparse_slot_mesh() -> EditMesh {
    EditMesh {
        positions: vec![
            [0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0],
            [1.0, 1.0, 0.0],
            [0.0, 1.0, 0.0],
            [0.0, 0.0, -1.0],
            [0.0, 1.0, -1.0],
            [9.0, 9.0, 9.0], // used by no triangle
        ],
        uvs: vec![
            [0.0, 0.0],
            [1.0, 0.0],
            [1.0, 1.0],
            [0.0, 1.0],
            [0.25, -0.0],
            [0.75, 0.1],
            [0.5, 0.5],
        ],
        triangles: vec![[0, 1, 2], [0, 4, 5], [0, 2, 3], [0, 5, 3]],
        materials: vec![3, 0, 3, 0],
    }
}

/// FX-11 / P-232 (spec 127 § 10.4): exporting a document and reopening the GLB reproduces positions, UVs and
/// material slots bit for bit in welded form, for a seeded primitive, a mesh with sparse slots and an unused
/// vertex, the awkward-float document (`-0.0`, a subnormal, `f32::MAX`) and a mesh without UVs.
#[test]
fn model_export_round_trips_in_welded_form() {
    let rounded = seed_primitive(PrimitiveShape::RoundedBox, [1.0, 2.0, 0.5])
        .expect("seed")
        .edit_mesh();
    let mut no_uvs = sparse_slot_mesh();
    no_uvs.uvs.clear();
    let cases = [
        ("rounded", rounded),
        ("sparse", sparse_slot_mesh()),
        ("awkward", awkward_document().edit_mesh()),
        ("no-uvs", no_uvs),
    ];
    for (tag, mesh) in cases {
        let (bytes, back) = export_and_reopen(&format!("model-round-trip-{tag}"), &mesh);
        let want = ModelWeldedForm::of(&mesh);
        let got = ModelWeldedForm::of(&back);
        assert_eq!(
            got.has_uvs,
            !mesh.uvs.is_empty(),
            "{tag}: UV0 kept only when present"
        );
        assert_eq!(got, want, "{tag}: welded forms differ");
        assert_eq!(got.hash(), want.hash(), "{tag}");
        // Exporting the reopened mesh writes the same bytes: the round trip is a fixed point.
        assert_eq!(model_glb("column", &back).expect("export again"), bytes, "{tag}");
    }
}

/// FX-11 (spec 127 § 10.1): one primitive per used slot in ascending order, each pointing at the glTF material
/// whose index is its slot (dense neutral materials up to the highest slot), with flat normals: every vertex's
/// normal is its triangle's face normal, so a cube re-imports with hard edges instead of smoothed ones.
#[test]
fn model_export_writes_one_primitive_per_slot_with_flat_normals() {
    let mesh = sparse_slot_mesh();
    let bytes = model_glb("column", &mesh).expect("export");
    let glb = gltf::Gltf::from_slice(&bytes).expect("parses");
    let blob = glb.blob.clone().expect("binary chunk");
    let materials: Vec<String> = glb
        .document
        .materials()
        .map(|m| m.name().unwrap_or_default().to_owned())
        .collect();
    assert_eq!(materials, (0..=3).map(model_material_name).collect::<Vec<_>>());
    let gmesh = glb.document.meshes().next().expect("mesh");
    assert_eq!(gmesh.name(), Some("column"));
    let slots: Vec<Option<usize>> = gmesh.primitives().map(|p| p.material().index()).collect();
    assert_eq!(slots, vec![Some(0), Some(3)]);
    for primitive in gmesh.primitives() {
        let reader = primitive.reader(|_| Some(&blob[..]));
        let positions: Vec<[f32; 3]> = reader.read_positions().expect("positions").collect();
        let normals: Vec<[f32; 3]> = reader.read_normals().expect("normals").collect();
        assert_eq!(normals.len(), positions.len());
        assert!(reader.read_tex_coords(0).is_some(), "UV0 written");
        let indices: Vec<u32> = reader.read_indices().expect("indices").into_u32().collect();
        for tri in indices.as_chunks::<3>().0 {
            let [a, b, c] = tri.map(|i| regia_core::math::Vec3::from_array(positions[i as usize]));
            let face = (b - a).cross(c - a).normalize().to_array();
            for &i in tri {
                assert_eq!(normals[i as usize], face, "vertex {i} carries its face normal");
            }
        }
    }
    // The two slot-3 triangles share an edge in one plane: their corners on it share vertices.
    let slot3 = gmesh.primitives().nth(1).expect("slot 3");
    assert_eq!(
        slot3.get(&gltf::Semantic::Positions).expect("positions").count(),
        4
    );
}

/// FX-11 (spec 127 § 10.1, § 11): an empty document is refused with `model_invalid_input` (a glTF mesh needs
/// a primitive), as is a mesh that breaks a document rule; export paths follow the document's rule.
#[test]
fn model_export_refuses_an_empty_or_invalid_document_and_bad_paths() {
    let err = model_glb("empty", &EditMesh::default()).expect_err("empty");
    assert_code(&err, codes::INVALID_INPUT);
    let mut broken = sparse_slot_mesh();
    broken.triangles[0] = [0, 1, 99];
    assert_code(
        &model_glb("broken", &broken).expect_err("broken"),
        codes::INVALID_INPUT,
    );

    check_export_path("assets/models/column.glb").expect("inside assets/");
    for bad in [
        "models/column.glb",
        "assets/../column.glb",
        "assets/models/column.gltf",
        "/assets/column.glb",
        "assets\\column.glb",
        "assets//column.glb",
    ] {
        assert_code(&check_export_path(bad).expect_err(bad), codes::INVALID_INPUT);
    }
}

/// WLD-19 (ADR-14250): exporting and reopening a mesh with multiple UV channels (`TEXCOORD_0`,
/// `TEXCOORD_1`, `TEXCOORD_2`) preserves every channel bit-for-bit across primitives and refuses
/// invalid extra channel lengths, non-finite UVs, missing UV0 or exceeding `MAX_UV_CHANNELS`.
#[test]
fn model_export_round_trips_multiple_uv_channels_and_validates_inputs() {
    let mesh = sparse_slot_mesh();
    let uv1: Vec<[f32; 2]> = mesh
        .uvs
        .iter()
        .map(|&[u, v]| [u * 0.5 + 0.125, v * 0.5 + 0.25])
        .collect();
    let uv2: Vec<[f32; 2]> = mesh
        .uvs
        .iter()
        .enumerate()
        .map(|(i, &[u, v])| [1.0 - v, u + i as f32 * 0.01])
        .collect();
    let bytes = model_glb_with_uv_channels("multi_uv", &mesh, &[uv1.clone(), uv2.clone()]).expect("export");
    let (dir, path) = write_temp("multi-uv-round-trip", &bytes);
    let (doc, extra) = seed_from_gltf_with_uv_channels("assets/models/multi_uv.glb", &path).expect("reopen");
    let _ = std::fs::remove_dir_all(dir);

    let reopened = doc.edit_mesh();
    assert_eq!(ModelWeldedForm::of(&reopened), ModelWeldedForm::of(&mesh));
    assert_eq!(extra.len(), 2, "TEXCOORD_1 and TEXCOORD_2 survive");
    assert_eq!(extra[0].len(), reopened.positions.len());
    assert_eq!(extra[1].len(), reopened.positions.len());
    // Re-exporting the reopened mesh with its extra channels produces identical GLB bytes.
    let bytes_again = model_glb_with_uv_channels("multi_uv", &reopened, &extra).expect("re-export");
    assert_eq!(bytes_again, bytes, "multi-UV GLB round trip is a fixed point");

    // Validation refusals: wrong length, NaN, missing UV0, too many channels.
    assert_code(
        &model_glb_with_uv_channels("short", &mesh, &[vec![[0.0, 0.0]]]).expect_err("short"),
        codes::INVALID_INPUT,
    );
    let mut nan_uv = uv1.clone();
    nan_uv[0][0] = f32::NAN;
    assert_code(
        &model_glb_with_uv_channels("nan", &mesh, &[nan_uv]).expect_err("nan"),
        codes::INVALID_INPUT,
    );
    let mut no_uv0 = mesh.clone();
    no_uv0.uvs.clear();
    assert_code(
        &model_glb_with_uv_channels("no_uv0", &no_uv0, std::slice::from_ref(&uv1)).expect_err("no uv0"),
        codes::INVALID_INPUT,
    );
    let too_many: Vec<Vec<[f32; 2]>> = vec![uv1; MAX_UV_CHANNELS];
    assert_code(
        &model_glb_with_uv_channels("too_many", &mesh, &too_many).expect_err("too many"),
        codes::LIMIT_REACHED,
    );
}
