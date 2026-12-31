// SPDX-License-Identifier: MPL-2.0
//! `regia export usda` through the real binary (ADR-4604, ADR-16844).
//!
//! What the engine's USD importer reads is read back through it. It does not read joint or node
//! rotation and scale samples, blend shapes, or texture color space, scale, bias and wrap; those are
//! compared with a small hand-written piece of the expected stage.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use regia_asset_pipeline::usd_import::{
    UsdExchangeReport, UsdImportSettings, UsdSource, convert_usd_to_glb, import_usd_exchange,
};
use serde_json::{Value, json};

fn regia(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_regia"))
        .args(args)
        .output()
        .expect("run regia")
}

fn pack_glb(json_text: &[u8], bin: &[u8]) -> Vec<u8> {
    let mut json_bytes = json_text.to_vec();
    while !json_bytes.len().is_multiple_of(4) {
        json_bytes.push(b' ');
    }
    let mut bin_bytes = bin.to_vec();
    while !bin_bytes.is_empty() && !bin_bytes.len().is_multiple_of(4) {
        bin_bytes.push(0);
    }
    let mut total = 12 + 8 + json_bytes.len();
    if !bin_bytes.is_empty() {
        total += 8 + bin_bytes.len();
    }
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(b"glTF");
    out.extend_from_slice(&2u32.to_le_bytes());
    out.extend_from_slice(&u32::try_from(total).expect("glb fits").to_le_bytes());
    out.extend_from_slice(&u32::try_from(json_bytes.len()).expect("json fits").to_le_bytes());
    out.extend_from_slice(b"JSON");
    out.extend_from_slice(&json_bytes);
    if !bin_bytes.is_empty() {
        out.extend_from_slice(&u32::try_from(bin_bytes.len()).expect("bin fits").to_le_bytes());
        out.extend_from_slice(b"BIN\0");
        out.extend_from_slice(&bin_bytes);
    }
    out
}

/// One triangle, indices 0, 2, 1, positions (0,0,0) (1,0,0) (0,1,0).
fn triangle_glb() -> Vec<u8> {
    let mut bin = Vec::new();
    for value in [0.0f32, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0] {
        bin.extend_from_slice(&value.to_le_bytes());
    }
    let index_at = bin.len();
    for index in [0u16, 2, 1] {
        bin.extend_from_slice(&index.to_le_bytes());
    }
    let json = serde_json::to_vec(&json!({
        "asset": {"version": "2.0"},
        "scene": 0,
        "scenes": [{"nodes": [0]}],
        "nodes": [{"name": "Tri", "mesh": 0}],
        "meshes": [{"primitives": [{
            "attributes": {"POSITION": 0},
            "indices": 1,
            "mode": 4
        }]}],
        "accessors": [
            {
                "bufferView": 0,
                "componentType": 5126,
                "count": 3,
                "type": "VEC3",
                "min": [0.0, 0.0, 0.0],
                "max": [1.0, 1.0, 0.0]
            },
            {"bufferView": 1, "componentType": 5123, "count": 3, "type": "SCALAR"}
        ],
        "bufferViews": [
            {"buffer": 0, "byteOffset": 0, "byteLength": index_at},
            {"buffer": 0, "byteOffset": index_at, "byteLength": 6}
        ],
        "buffers": [{"byteLength": bin.len()}]
    }))
    .expect("json");
    pack_glb(&json, &bin)
}

fn empty_glb() -> Vec<u8> {
    let json = serde_json::to_vec(&json!({
        "asset": {"version": "2.0"},
        "scene": 0,
        "scenes": [{"nodes": [0]}],
        "nodes": [{"name": "Empty"}]
    }))
    .expect("json");
    pack_glb(&json, &[])
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn export_usda_writes_the_triangle_and_lists_in_help() {
    let dir = regia_test_utils::unique_temp_dir("usda-cli");
    let glb = dir.join("tri.glb");
    let out = dir.join("tri.usda");
    std::fs::write(&glb, triangle_glb()).expect("glb");
    let ran = Command::new(env!("CARGO_BIN_EXE_regia"))
        .args(["export", "usda", "--glb"])
        .arg(&glb)
        .arg("--out")
        .arg(&out)
        .output()
        .expect("run");
    assert!(ran.status.success(), "{}", stderr(&ran));
    let text = std::fs::read_to_string(&out).expect("usda");
    assert!(
        text.contains("point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]"),
        "{text}"
    );
    assert!(text.contains("int[] faceVertexCounts = [3]"), "{text}");
    assert!(text.contains("int[] faceVertexIndices = [0, 2, 1]"), "{text}");
    assert!(!text.contains("normal3f[] normals"), "this glb has no normals");
    assert!(
        !text.contains("format_version"),
        "an exchange file has no format version"
    );

    let help = regia(&["export", "--help"]);
    assert!(help.status.success(), "{}", stderr(&help));
    let help_text = String::from_utf8_lossy(&help.stdout);
    assert!(help_text.contains("usda"), "{help_text}");

    let usda_help = regia(&["export", "usda", "--help"]);
    assert!(usda_help.status.success(), "{}", stderr(&usda_help));
    assert!(String::from_utf8_lossy(&usda_help.stdout).contains("--glb"));

    let glb_help = regia(&["export", "glb", "--help"]);
    assert!(glb_help.status.success(), "{}", stderr(&glb_help));
    assert!(String::from_utf8_lossy(&glb_help.stdout).contains("--level"));
}

#[test]
fn export_usda_refusals_come_from_the_binary() {
    let dir = regia_test_utils::unique_temp_dir("usda-cli-err");
    let out = dir.join("out.usda");
    let missing = Command::new(env!("CARGO_BIN_EXE_regia"))
        .args(["export", "usda", "--glb"])
        .arg(dir.join("missing.glb"))
        .arg("--out")
        .arg(&out)
        .output()
        .expect("run");
    assert!(!missing.status.success());
    assert!(
        stderr(&missing).contains("usda_glb_missing"),
        "{}",
        stderr(&missing)
    );
    assert!(!out.exists());

    let bad = dir.join("bad.glb");
    std::fs::write(&bad, b"hello").expect("bad");
    let invalid = Command::new(env!("CARGO_BIN_EXE_regia"))
        .args(["export", "usda", "--glb"])
        .arg(&bad)
        .arg("--out")
        .arg(&out)
        .output()
        .expect("run");
    assert!(
        stderr(&invalid).contains("usda_glb_invalid"),
        "{}",
        stderr(&invalid)
    );
    assert!(!out.exists());

    let glb = dir.join("empty.glb");
    std::fs::write(&glb, empty_glb()).expect("empty");
    std::fs::write(&out, b"keep").expect("seed");
    let empty = Command::new(env!("CARGO_BIN_EXE_regia"))
        .args(["export", "usda", "--glb"])
        .arg(&glb)
        .arg("--out")
        .arg(&out)
        .output()
        .expect("run");
    assert!(stderr(&empty).contains("usda_empty"), "{}", stderr(&empty));
    assert_eq!(std::fs::read(&out).expect("kept"), b"keep");

    let blocked = dir.join("not-dir");
    std::fs::write(&blocked, b"x").expect("blocker");
    std::fs::write(dir.join("ok.glb"), triangle_glb()).expect("ok");
    let write = Command::new(env!("CARGO_BIN_EXE_regia"))
        .args(["export", "usda", "--glb"])
        .arg(dir.join("ok.glb"))
        .arg("--out")
        .arg(blocked.join("stage.usda"))
        .output()
        .expect("run");
    assert!(stderr(&write).contains("usda_write"), "{}", stderr(&write));
    assert!(std::fs::read_dir(&dir).expect("dir").all(|entry| {
        !entry
            .expect("entry")
            .file_name()
            .to_string_lossy()
            .contains(".tmp")
    }));
}

#[test]
fn top_level_help_still_parses() {
    let help = regia(&["-h"]);
    assert!(help.status.success(), "{}", stderr(&help));
    assert!(String::from_utf8_lossy(&help.stdout).contains("export"));
}

/// `export glb` still reaches its own command after `usda` is attached.
#[test]
fn export_glb_still_runs_for_a_missing_level() {
    let dir = regia_test_utils::unique_temp_dir("usda-glb-still");
    let level = dir.join("missing-level.level.ron");
    let out = dir.join("out.glb");
    let ran = Command::new(env!("CARGO_BIN_EXE_regia"))
        .args(["export", "glb", "--level"])
        .arg(&level)
        .arg("--out")
        .arg(&out)
        .output()
        .expect("run");
    assert_eq!(ran.status.code(), Some(1), "{}", stderr(&ran));
    let err = stderr(&ran);
    assert!(err.contains("glb_read_failed"), "{err}");
    assert!(err.contains("missing-level.level.ron"), "{err}");
    assert!(!err.contains("usda_"), "{err}");
}

// ---------------------------------------------------------------------------------------------
// Materials, textures, skins, animation, blend shapes, cameras and lights (ADR-16844)
// ---------------------------------------------------------------------------------------------

/// A glTF document under construction: the JSON arrays and the binary chunk.
struct Doc {
    json: Value,
    bin: Vec<u8>,
}

impl Doc {
    fn new(nodes: Value, roots: Value) -> Self {
        Self {
            json: json!({
                "asset": {"version": "2.0"},
                "scene": 0,
                "scenes": [{"nodes": roots}],
                "nodes": nodes,
                "accessors": [],
                "bufferViews": [],
            }),
            bin: Vec::new(),
        }
    }

    fn view(&mut self, bytes: &[u8]) -> usize {
        while !self.bin.len().is_multiple_of(4) {
            self.bin.push(0);
        }
        let views = self.json["bufferViews"].as_array_mut().expect("views");
        views.push(json!({"buffer": 0, "byteOffset": self.bin.len(), "byteLength": bytes.len()}));
        let index = views.len() - 1;
        self.bin.extend_from_slice(bytes);
        index
    }

    fn accessor(&mut self, view: usize, component: u32, kind: &str, count: usize) -> usize {
        let accessors = self.json["accessors"].as_array_mut().expect("accessors");
        accessors.push(json!({"bufferView": view, "componentType": component, "type": kind, "count": count}));
        accessors.len() - 1
    }

    fn floats<const N: usize>(&mut self, rows: &[[f32; N]]) -> usize {
        let bytes: Vec<u8> = rows.iter().flatten().flat_map(|v| v.to_le_bytes()).collect();
        let view = self.view(&bytes);
        let kind = ["SCALAR", "VEC2", "VEC3", "VEC4"][N - 1];
        let index = self.accessor(view, 5126, kind, rows.len());
        // POSITION and animation input accessors must carry their bounds.
        let bound = |pick: fn(f32, f32) -> f32| -> Vec<f32> {
            (0..N)
                .map(|axis| rows.iter().map(|row| row[axis]).reduce(pick).expect("a row"))
                .collect()
        };
        let (min, max) = (bound(f32::min), bound(f32::max));
        let accessor = &mut self.json["accessors"][index];
        accessor["min"] = json!(min);
        accessor["max"] = json!(max);
        index
    }

    fn matrices(&mut self, rows: &[[f32; 16]]) -> usize {
        let bytes: Vec<u8> = rows.iter().flatten().flat_map(|v| v.to_le_bytes()).collect();
        let view = self.view(&bytes);
        self.accessor(view, 5126, "MAT4", rows.len())
    }

    fn joints(&mut self, rows: &[[u8; 4]]) -> usize {
        let view = self.view(rows.as_flattened());
        self.accessor(view, 5121, "VEC4", rows.len())
    }

    /// The attributes of one upright triangle with UVs in glTF's upper-left convention.
    fn triangle(&mut self) -> Value {
        let points = self.floats(&TRI_POINTS);
        let uvs = self.floats(&TRI_UVS);
        json!({"POSITION": points, "TEXCOORD_0": uvs})
    }

    fn glb(mut self) -> Vec<u8> {
        self.json["buffers"] = json!([{"byteLength": self.bin.len()}]);
        pack_glb(&serde_json::to_vec(&self.json).expect("json"), &self.bin)
    }
}

const TRI_POINTS: [[f32; 3]; 3] = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]];
const TRI_UVS: [[f32; 2]; 3] = [[0.0, 1.0], [1.0, 1.0], [0.25, 0.0]];

fn png(rgba: [u8; 4]) -> Vec<u8> {
    let mut out = std::io::Cursor::new(Vec::new());
    image::RgbaImage::from_pixel(2, 2, image::Rgba(rgba))
        .write_to(&mut out, image::ImageFormat::Png)
        .expect("png");
    out.into_inner()
}

/// Runs the command on `glb` and returns its output with the stage path.
fn export(dir: &Path, name: &str, glb: &[u8]) -> (Output, PathBuf) {
    let source = dir.join("source.glb");
    std::fs::write(&source, glb).expect("glb");
    let out = dir.join(name);
    let ran = Command::new(env!("CARGO_BIN_EXE_regia"))
        .args(["export", "usda", "--glb"])
        .arg(&source)
        .arg("--out")
        .arg(&out)
        .output()
        .expect("run regia");
    (ran, out)
}

/// Exports and returns the stage path, its text and the command's standard output.
fn export_ok(dir: &Path, name: &str, glb: &[u8]) -> (PathBuf, String, String) {
    let (ran, out) = export(dir, name, glb);
    assert!(ran.status.success(), "{}", stderr(&ran));
    let text = std::fs::read_to_string(&out).expect("stage");
    (out, text, String::from_utf8_lossy(&ran.stdout).into_owned())
}

/// The stage converted back to glTF by the engine's USD importer: the JSON and the report.
fn import(stage: &Path) -> (Value, regia_asset_pipeline::usd_import::UsdImportReport) {
    let read = convert_usd_to_glb(UsdSource::File(stage), &UsdImportSettings::default()).expect("import");
    let length = u32::from_le_bytes(read.glb[12..16].try_into().expect("length")) as usize;
    let json = serde_json::from_slice(&read.glb[20..20 + length]).expect("json");
    (json, read.report)
}

fn exchange(stage: &Path) -> UsdExchangeReport {
    import_usd_exchange(UsdSource::File(stage), &UsdImportSettings::default()).expect("exchange")
}

/// Asserts that `text` holds every line of `expected` in order, next to each other, ignoring indentation.
fn assert_block(text: &str, expected: &str) {
    let squash = |s: &str| -> String {
        s.lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    };
    let (text, expected) = (squash(text), squash(expected));
    assert!(text.contains(&expected), "expected\n{expected}\n\nin\n{text}");
}

fn close(a: &Value, b: f64) -> bool {
    a.as_f64()
        .is_some_and(|a| (a - b).abs() <= 1e-4 * b.abs().max(1.0))
}

fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .expect("dir")
        .map(|entry| entry.expect("entry").file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// One mesh with a textured material: base color, normal, metallic-roughness, occlusion, emissive.
fn textured_glb() -> Vec<u8> {
    let mut doc = Doc::new(json!([{"name": "Crate", "mesh": 0}]), json!([0]));
    let attributes = doc.triangle();
    let mut images = Vec::new();
    for (name, rgba) in [
        ("wood color", [200, 100, 50, 128]),
        ("wood normal", [128, 128, 255, 255]),
        ("wood orm", [255, 128, 64, 255]),
    ] {
        let view = doc.view(&png(rgba));
        images.push(json!({"name": name, "bufferView": view, "mimeType": "image/png"}));
    }
    doc.json["images"] = json!(images);
    doc.json["samplers"] = json!([{"wrapS": 33071, "wrapT": 33648}]);
    doc.json["textures"] = json!([{"source": 0, "sampler": 0}, {"source": 1}, {"source": 2}]);
    doc.json["materials"] = json!([{
        "name": "Wood",
        "alphaMode": "MASK",
        "alphaCutoff": 0.25,
        "doubleSided": true,
        "pbrMetallicRoughness": {
            "baseColorFactor": [0.5, 1.0, 1.0, 0.5],
            "baseColorTexture": {"index": 0},
            "metallicFactor": 0.25,
            "roughnessFactor": 0.75,
            "metallicRoughnessTexture": {"index": 2}
        },
        "normalTexture": {"index": 1, "scale": 0.5},
        "occlusionTexture": {"index": 2, "strength": 0.25},
    }]);
    doc.json["meshes"] =
        json!([{"name": "Crate", "primitives": [{"attributes": attributes, "material": 0}]}]);
    doc.glb()
}

#[test]
fn usda_writes_preview_materials() {
    let mut doc = Doc::new(
        json!([{"name": "A", "mesh": 0}, {"name": "B", "mesh": 1}]),
        json!([0, 1]),
    );
    let attributes = doc.triangle();
    doc.json["extensionsUsed"] = json!(["KHR_materials_ior", "KHR_materials_emissive_strength"]);
    doc.json["materials"] = json!([
        {
            "name": "Red Paint",
            "pbrMetallicRoughness": {
                "baseColorFactor": [0.8, 0.1, 0.05, 1.0],
                "metallicFactor": 0.25,
                "roughnessFactor": 0.5
            },
            "emissiveFactor": [0.5, 0.25, 0.0],
            "extensions": {
                "KHR_materials_ior": {"ior": 1.25},
                "KHR_materials_emissive_strength": {"emissiveStrength": 4.0}
            }
        },
        {
            "name": "Glass",
            "alphaMode": "BLEND",
            "doubleSided": true,
            "pbrMetallicRoughness": {"baseColorFactor": [1.0, 1.0, 1.0, 0.25], "metallicFactor": 0.0}
        }
    ]);
    doc.json["meshes"] = json!([
        {"name": "A", "primitives": [{"attributes": attributes, "material": 0}]},
        {"name": "B", "primitives": [{"attributes": attributes, "material": 1}]}
    ]);
    let dir = regia_test_utils::unique_temp_dir("usda-materials");
    let (stage, text, _) = export_ok(&dir, "paint.usda", &doc.glb());

    // The exchange reader: names, bindings and the preview constants.
    let scene = exchange(&stage).scene;
    let bound: Vec<_> = scene.meshes.iter().map(|mesh| mesh.material.as_deref()).collect();
    assert_eq!(bound, [Some("Red_Paint"), Some("Glass")]);
    assert_eq!(scene.materials.len(), 2);
    assert_eq!(scene.materials[0].diffuse_color, [0.8, 0.1, 0.05]);
    assert_eq!(scene.materials[0].metallic, 0.25);
    assert_eq!(scene.materials[0].roughness, 0.5);
    assert_eq!(scene.materials[1].opacity, 0.25);

    // The importer: emissive, alpha mode and sidedness.
    let (json, _) = import(&stage);
    let find = |name: &str| {
        json["materials"]
            .as_array()
            .expect("materials")
            .iter()
            .find(|material| material["name"].as_str().is_some_and(|n| n.contains(name)))
            .unwrap_or_else(|| panic!("no material {name} in {json}"))
            .clone()
    };
    assert_eq!(find("Glass")["alphaMode"], "BLEND");
    assert_eq!(find("Glass")["doubleSided"], true);
    // It does not read `ior`, and it splits emission its own way, so compare those with the text.
    assert_block(
        &text,
        r"color3f inputs:emissiveColor = (2, 1, 0)
        float inputs:metallic = 0.25
        float inputs:roughness = 0.5
        float inputs:ior = 1.25",
    );
}

#[test]
fn usda_writes_textures_beside_the_stage() {
    let dir = regia_test_utils::unique_temp_dir("usda-textures");
    let (stage, text, _) = export_ok(&dir, "crate.usda", &textured_glb());
    assert_eq!(
        names_in(&dir),
        [
            "crate.usda",
            "crate.wood_color.png",
            "crate.wood_normal.png",
            "crate.wood_orm.png",
            "source.glb"
        ]
    );
    // The bytes are the glTF image's own bytes, not a re-encoded copy.
    assert_eq!(
        std::fs::read(dir.join("crate.wood_color.png")).expect("texture"),
        png([200, 100, 50, 128])
    );

    let (json, report) = import(&stage);
    assert_eq!(report.textures.len(), 3, "{report:?}");
    let material = &json["materials"][0];
    assert!(
        material["pbrMetallicRoughness"]["baseColorTexture"].is_object(),
        "{material}"
    );
    assert!(
        material["pbrMetallicRoughness"]["metallicRoughnessTexture"].is_object(),
        "{material}"
    );
    assert!(material["normalTexture"].is_object(), "{material}");
    assert!(material["occlusionTexture"].is_object(), "{material}");
    assert_eq!(material["alphaMode"], "MASK");
    assert!(close(&material["alphaCutoff"], 0.25), "{material}");

    // The importer ignores the color space, scale, bias and wrap inputs: compare them as text.
    assert_block(
        &text,
        r#"uniform token info:id = "UsdUVTexture"
        asset inputs:file = @./crate.wood_color.png@
        float2 inputs:st.connect = </World/Materials/Wood/st.outputs:result>
        token inputs:sourceColorSpace = "sRGB"
        token inputs:wrapS = "clamp"
        token inputs:wrapT = "mirror"
        float4 inputs:scale = (0.5, 1, 1, 0.5)"#,
    );
    assert_block(
        &text,
        r#"asset inputs:file = @./crate.wood_normal.png@
        float2 inputs:st.connect = </World/Materials/Wood/st.outputs:result>
        token inputs:sourceColorSpace = "raw"
        token inputs:wrapS = "repeat"
        token inputs:wrapT = "repeat"
        float4 inputs:scale = (1, 1, 2, 1)
        float4 inputs:bias = (-0.5, -0.5, -1, 0)"#,
    );
    assert_block(&text, "float4 inputs:scale = (1, 0.75, 0.25, 1)");
    assert_block(
        &text,
        "float4 inputs:scale = (0.25, 0.25, 0.25, 1)\nfloat4 inputs:bias = (0.75, 0.75, 0.75, 0)",
    );
}

#[test]
fn usda_flips_the_uv_origin() {
    let mut doc = Doc::new(json!([{"name": "Tri", "mesh": 0}]), json!([0]));
    let attributes = doc.triangle();
    doc.json["meshes"] = json!([{"primitives": [{"attributes": attributes}]}]);
    let dir = regia_test_utils::unique_temp_dir("usda-uv");
    let (stage, text, _) = export_ok(&dir, "tri.usda", &doc.glb());
    // glTF (0, 1) is the lower left corner of the image; that corner is `st` (0, 0).
    assert_block(&text, "texCoord2f[] primvars:st = [(0, 0), (1, 0), (0.25, 1)] (");

    // The importer turns `st` back into glTF's origin, so the round trip gives the source UVs.
    let read = convert_usd_to_glb(UsdSource::File(&stage), &UsdImportSettings::default()).expect("import");
    let (document, buffers, _) = gltf::import_slice(&read.glb).expect("glb");
    let primitive = document
        .meshes()
        .next()
        .expect("mesh")
        .primitives()
        .next()
        .expect("primitive");
    let reader = primitive.reader(|buffer| Some(&buffers[buffer.index()]));
    let points: Vec<[f32; 3]> = reader.read_positions().expect("positions").collect();
    let uvs: Vec<[f32; 2]> = reader.read_tex_coords(0).expect("uvs").into_f32().collect();
    for (point, uv) in TRI_POINTS.iter().zip(&TRI_UVS) {
        let at = points.iter().position(|p| p == point).expect("point");
        assert_eq!(uvs[at], *uv, "at {point:?}");
    }
}

const QUARTER_TURN: f32 = std::f32::consts::FRAC_1_SQRT_2;

/// A two-joint skin. The skin lists the child joint first, and the clip moves, turns and scales it.
fn skinned_glb() -> Vec<u8> {
    let mut doc = Doc::new(
        json!([
            {"name": "Body", "mesh": 0, "skin": 0, "translation": [9.0, 9.0, 9.0]},
            {"name": "Hips", "translation": [0.0, 1.0, 0.0], "children": [2]},
            {"name": "Spine", "translation": [0.0, 2.0, 0.0]}
        ]),
        json!([0, 1]),
    );
    let mut attributes = doc.triangle();
    // glTF joint 0 is the Spine, 1 the Hips.
    attributes["JOINTS_0"] = json!(doc.joints(&[[1, 0, 0, 0], [0, 0, 0, 0], [1, 0, 0, 0]]));
    attributes["WEIGHTS_0"] =
        json!(doc.floats(&[[1.0, 0.0, 0.0, 0.0], [1.0, 0.0, 0.0, 0.0], [0.25, 0.75, 0.0, 0.0]]));
    let inverse = |y: f32| {
        let mut m = [0.0; 16];
        (m[0], m[5], m[10], m[15], m[13]) = (1.0, 1.0, 1.0, 1.0, -y);
        m
    };
    let binds = doc.matrices(&[inverse(3.0), inverse(1.0)]);
    doc.json["skins"] = json!([{"name": "Rig", "joints": [2, 1], "inverseBindMatrices": binds}]);
    let times = doc.floats(&[[0.0], [0.5], [1.0]]);
    let moves = doc.floats(&[[0.0, 2.0, 0.0], [0.0, 2.5, 0.0], [0.0, 3.0, 0.0]]);
    let ends = doc.floats(&[[0.0], [1.0]]);
    let turns = doc.floats(&[[0.0, 0.0, 0.0, 1.0], [0.0, 0.0, 1.0, 0.0]]);
    let scales = doc.floats(&[[1.0, 1.0, 1.0], [2.0, 2.0, 2.0]]);
    doc.json["animations"] = json!([{
        "name": "Wave",
        "samplers": [
            {"input": times, "output": moves},
            {"input": ends, "output": turns},
            {"input": ends, "output": scales, "interpolation": "STEP"}
        ],
        "channels": [
            {"sampler": 0, "target": {"node": 2, "path": "translation"}},
            {"sampler": 1, "target": {"node": 2, "path": "rotation"}},
            {"sampler": 2, "target": {"node": 2, "path": "scale"}}
        ]
    }]);
    doc.json["meshes"] = json!([{"name": "Body", "primitives": [{"attributes": attributes}]}]);
    doc.glb()
}

#[test]
fn usda_round_trips_a_skin() {
    let dir = regia_test_utils::unique_temp_dir("usda-skin");
    let (stage, text, _) = export_ok(&dir, "body.usda", &skinned_glb());
    let read = exchange(&stage);
    let skeleton = &read.scene.skeletons[0];
    // Parents come first, so the joints are not in the glTF skin's order.
    let joints: Vec<_> = skeleton
        .joints
        .iter()
        .map(|j| (j.name.as_str(), j.rest_translation))
        .collect();
    assert_eq!(
        joints,
        [("Hips", [0.0, 1.0, 0.0]), ("Hips/Spine", [0.0, 2.0, 0.0])]
    );
    let skin = &read.scene.skins[0];
    assert_eq!(skin.element_size, 4);
    assert_eq!(skin.joint_indices, [0, 1, 1, 1, 1, 1, 1, 1, 0, 1, 1, 1]);
    assert_eq!(
        skin.joint_weights,
        [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.25, 0.75, 0.0, 0.0]
    );
    // The step in the scale adds a held key just before the last one.
    let samples: Vec<_> = skeleton
        .samples
        .iter()
        .map(|s| (s.time, s.translations[1]))
        .collect();
    assert_eq!(samples.first(), Some(&(0.0, [0.0, 2.0, 0.0])));
    assert_eq!(samples.last(), Some(&(1.0, [0.0, 3.0, 0.0])));
    assert!(samples.contains(&(0.5, [0.0, 2.5, 0.0])), "{samples:?}");
    let clip = read.clip.expect("a clip");
    assert_eq!(clip.duration, 1.0);

    // The reader takes only the translation of joints: rotation, scale and binds are compared as text.
    assert_block(
        &text,
        r#"def SkelRoot "Rig"
        {
        def Skeleton "Skeleton" (
        prepend apiSchemas = ["SkelBindingAPI"]
        )
        {
        uniform token[] joints = ["Hips", "Hips/Spine"]
        uniform matrix4d[] bindTransforms = [( (1, 0, 0, 0), (0, 1, 0, 0), (0, 0, 1, 0), (0, 1, 0, 1) ), ( (1, 0, 0, 0), (0, 1, 0, 0), (0, 0, 1, 0), (0, 3, 0, 1) )]
        uniform matrix4d[] restTransforms = [( (1, 0, 0, 0), (0, 1, 0, 0), (0, 0, 1, 0), (0, 1, 0, 1) ), ( (1, 0, 0, 0), (0, 1, 0, 0), (0, 0, 1, 0), (0, 2, 0, 1) )]
        rel skel:animationSource = </World/Rig/Wave>
        }"#,
    );
    let half = format!("({QUARTER_TURN}, 0, 0, {QUARTER_TURN})");
    let rotations = text
        .split("quatf[] rotations.timeSamples = {")
        .nth(1)
        .expect("rotations");
    let rotations = &rotations[..rotations.find('}').expect("end")];
    assert!(
        rotations.contains("0: [(1, 0, 0, 0), (1, 0, 0, 0)],"),
        "{rotations}"
    );
    assert!(
        rotations.contains(&format!("0.5: [(1, 0, 0, 0), {half}],")),
        "{rotations}"
    );
    assert!(
        rotations.contains("1: [(1, 0, 0, 0), (0, 0, 0, 1)],"),
        "{rotations}"
    );
    let scales = text
        .split("half3[] scales.timeSamples = {")
        .nth(1)
        .expect("scales");
    let scales = &scales[..scales.find('}').expect("end")];
    assert!(scales.contains("0.5: [(1, 1, 1), (1, 1, 1)],"), "{scales}");
    assert!(scales.contains("0.99999994: [(1, 1, 1), (1, 1, 1)],"), "{scales}");
    assert!(scales.contains("1: [(1, 1, 1), (2, 2, 2)],"), "{scales}");
    assert_block(
        &text,
        r"rel skel:skeleton = </World/Rig/Skeleton>
        matrix4d primvars:skel:geomBindTransform = ( (1, 0, 0, 0), (0, 1, 0, 0), (0, 0, 1, 0), (0, 0, 0, 1) )",
    );
}

/// A node that moves, turns and scales, beside a still one.
fn moving_glb() -> Vec<u8> {
    let mut doc = Doc::new(
        json!([{"name": "Door", "mesh": 0, "translation": [1.0, 0.0, 0.0]}, {"name": "Wall", "mesh": 0}]),
        json!([0, 1]),
    );
    let attributes = doc.triangle();
    doc.json["meshes"] = json!([{"primitives": [{"attributes": attributes}]}]);
    let times = doc.floats(&[[0.0], [2.0]]);
    let moves = doc.floats(&[[1.0, 0.0, 0.0], [1.0, 4.0, 0.0]]);
    let turns = doc.floats(&[[0.0, 0.0, 0.0, 1.0], [0.0, 1.0, 0.0, 0.0]]);
    let scales = doc.floats(&[[1.0, 1.0, 1.0], [1.0, 3.0, 1.0]]);
    doc.json["animations"] = json!([{
        "name": "Open",
        "samplers": [
            {"input": times, "output": moves},
            {"input": times, "output": turns},
            {"input": times, "output": scales}
        ],
        "channels": [
            {"sampler": 0, "target": {"node": 0, "path": "translation"}},
            {"sampler": 1, "target": {"node": 0, "path": "rotation"}},
            {"sampler": 2, "target": {"node": 0, "path": "scale"}}
        ]
    }]);
    doc.glb()
}

#[test]
fn usda_round_trips_node_animation() {
    let dir = regia_test_utils::unique_temp_dir("usda-node-anim");
    let (stage, text, _) = export_ok(&dir, "door.usda", &moving_glb());
    let read = exchange(&stage);
    let door = read.scene.xforms.iter().find(|x| x.name == "Door").expect("Door");
    assert_eq!(door.translation, [1.0, 0.0, 0.0]);
    let samples: Vec<_> = door.samples.iter().map(|s| (s.time, s.translation)).collect();
    assert_eq!(samples, [(0.0, [1.0, 0.0, 0.0]), (2.0, [1.0, 4.0, 0.0])]);
    assert!(read.node_animation.is_some());
    // The reader takes only the translation samples: rotation and scale are compared as text.
    assert_block(
        &text,
        r#"quatf xformOp:orient = (1, 0, 0, 0)
        quatf xformOp:orient.timeSamples = {
        0: (1, 0, 0, 0),
        2: (0, 0, 1, 0),
        }
        float3 xformOp:scale = (1, 1, 1)
        float3 xformOp:scale.timeSamples = {
        0: (1, 1, 1),
        2: (1, 3, 1),
        }
        uniform token[] xformOpOrder = ["xformOp:translate", "xformOp:orient", "xformOp:scale"]"#,
    );
    assert_block(
        &text,
        "metersPerUnit = 1.0\nstartTimeCode = 0\nendTimeCode = 2\ntimeCodesPerSecond = 1\nupAxis = \"Y\"",
    );
}

#[test]
fn usda_writes_blend_shapes() {
    let mut doc = Doc::new(json!([{"name": "Face", "mesh": 0}]), json!([0]));
    let attributes = doc.triangle();
    let smile = doc.floats(&[[0.0, 0.0, 0.0], [0.0, 0.5, 0.0], [0.0, 0.0, 0.0]]);
    let blink = doc.floats(&[[0.0, 0.0, 0.25], [0.0, 0.0, 0.0], [0.0, 0.0, 0.0]]);
    let blink_normals = doc.floats(&[[0.0, 0.0, 1.0], [0.0, 0.0, 0.0], [0.0, 0.0, 0.0]]);
    doc.json["meshes"] = json!([{
        "name": "Face",
        "weights": [0.25, 0.0],
        "extras": {"targetNames": ["smile", "blink"]},
        "primitives": [{
            "attributes": attributes,
            "targets": [{"POSITION": smile}, {"POSITION": blink, "NORMAL": blink_normals}]
        }]
    }]);
    let times = doc.floats(&[[0.0], [1.0]]);
    let weights = doc.floats(&[[0.0], [1.0], [0.5], [0.0]]);
    doc.json["animations"] = json!([{
        "name": "Talk",
        "samplers": [{"input": times, "output": weights}],
        "channels": [{"sampler": 0, "target": {"node": 0, "path": "weights"}}]
    }]);
    let dir = regia_test_utils::unique_temp_dir("usda-blend");
    let (stage, text, _) = export_ok(&dir, "face.usda", &doc.glb());
    // The engine reads the mesh at rest; it does not read blend shapes, so they are compared as text.
    assert_eq!(exchange(&stage).scene.meshes[0].points, TRI_POINTS);
    assert_block(
        &text,
        r#"def SkelAnimation "Talk"
        {
        uniform token[] blendShapes = ["smile", "blink"]
        float[] blendShapeWeights = [0.25, 0]
        float[] blendShapeWeights.timeSamples = {
        0: [0, 1],
        1: [0.5, 0],
        }
        }"#,
    );
    assert_block(
        &text,
        r#"uniform token[] skel:blendShapes = ["smile", "blink"]
        rel skel:blendShapeTargets = [</World/Face/Face_Skel/Face/smile>, </World/Face/Face_Skel/Face/blink>]
        def BlendShape "smile"
        {
        uniform vector3f[] offsets = [(0, 0, 0), (0, 0.5, 0), (0, 0, 0)]
        }
        def BlendShape "blink"
        {
        uniform vector3f[] offsets = [(0, 0, 0.25), (0, 0, 0), (0, 0, 0)]
        uniform vector3f[] normalOffsets = [(0, 0, 1), (0, 0, 0), (0, 0, 0)]
        }"#,
    );
}

#[test]
fn usda_writes_cameras_and_lights() {
    let light = |index: usize| json!({"KHR_lights_punctual": {"light": index}});
    let mut doc = Doc::new(
        json!([
            {"name": "Tri", "mesh": 0},
            {"name": "View", "camera": 0, "translation": [0.0, 0.0, 5.0]},
            {"name": "Plan", "camera": 1},
            {"name": "Sun", "extensions": light(0)},
            {"name": "Bulb", "extensions": light(1)},
            {"name": "Torch", "extensions": light(2)}
        ]),
        json!([0, 1, 2, 3, 4, 5]),
    );
    let attributes = doc.triangle();
    doc.json["meshes"] = json!([{"primitives": [{"attributes": attributes}]}]);
    doc.json["cameras"] = json!([
        {"name": "Main", "type": "perspective",
         "perspective": {"yfov": 0.9, "aspectRatio": 1.5, "znear": 0.1, "zfar": 200.0}},
        {"name": "Top", "type": "orthographic",
         "orthographic": {"xmag": 8.0, "ymag": 4.0, "znear": 0.5, "zfar": 50.0}}
    ]);
    doc.json["extensionsUsed"] = json!(["KHR_lights_punctual"]);
    doc.json["extensions"] = json!({"KHR_lights_punctual": {"lights": [
        {"name": "Sun", "type": "directional", "intensity": 1000.0, "color": [1.0, 0.5, 0.25]},
        {"name": "Bulb", "type": "point", "intensity": 80.0},
        {"name": "Torch", "type": "spot", "intensity": 500.0,
         "spot": {"innerConeAngle": 0.25, "outerConeAngle": 0.5}}
    ]}});
    let dir = regia_test_utils::unique_temp_dir("usda-cameras");
    let (stage, text, _) = export_ok(&dir, "set.usda", &doc.glb());
    let (json, report) = import(&stage);
    assert_eq!((report.cameras, report.lights), (2, 3), "{report:?}");
    let cameras = json["cameras"].as_array().expect("cameras");
    let perspective = cameras
        .iter()
        .find(|c| c["type"] == "perspective")
        .expect("perspective");
    assert!(close(&perspective["perspective"]["yfov"], 0.9), "{perspective}");
    assert!(close(&perspective["perspective"]["znear"], 0.1), "{perspective}");
    assert!(close(&perspective["perspective"]["zfar"], 200.0), "{perspective}");
    let orthographic = cameras
        .iter()
        .find(|c| c["type"] == "orthographic")
        .expect("orthographic");
    assert!(
        close(&orthographic["orthographic"]["xmag"], 8.0),
        "{orthographic}"
    );
    assert!(
        close(&orthographic["orthographic"]["ymag"], 4.0),
        "{orthographic}"
    );
    let lights = json["extensions"]["KHR_lights_punctual"]["lights"]
        .as_array()
        .expect("lights");
    let of = |kind: &str| {
        lights
            .iter()
            .find(|l| l["type"] == kind)
            .unwrap_or_else(|| panic!("{kind}"))
    };
    assert!(close(&of("directional")["intensity"], 1000.0));
    assert!(close(&of("directional")["color"][1], 0.5));
    assert!(close(&of("point")["intensity"], 80.0));
    let spot = of("spot");
    assert!(close(&spot["intensity"], 500.0));
    assert!(close(&spot["spot"]["innerConeAngle"], 0.25), "{spot}");
    assert!(close(&spot["spot"]["outerConeAngle"], 0.5), "{spot}");

    // The reader ignores the horizontal aperture, the radius and the angle: compare them as text.
    assert_block(
        &text,
        "float horizontalAperture = 0.36\nfloat verticalAperture = 0.24",
    );
    assert_block(&text, "float inputs:angle = 0");
    assert_block(&text, "float inputs:radius = 0.5641896\nbool treatAsPoint = 1");
}

#[test]
fn usda_names_what_it_skips() {
    let mut doc = Doc::new(
        json!([
            {"name": "Tri", "mesh": 0},
            {"name": "Lamp", "extensions": {"KHR_lights_punctual": {"light": 0}}}
        ]),
        json!([0, 1]),
    );
    let mut attributes = doc.triangle();
    attributes["COLOR_0"] = json!(doc.floats(&[[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]));
    let line = doc.floats(&[[0.0, 0.0, 0.0], [1.0, 0.0, 0.0]]);
    doc.json["extensionsUsed"] = json!(["KHR_lights_punctual", "KHR_materials_clearcoat"]);
    doc.json["extensions"] = json!({"KHR_lights_punctual": {"lights": [
        {"name": "Lamp", "type": "point", "range": 12.0}
    ]}});
    doc.json["materials"] = json!([{
        "name": "Coat",
        "extensions": {"KHR_materials_clearcoat": {"clearcoatFactor": 1.0}}
    }]);
    doc.json["meshes"] = json!([{"name": "Tri", "primitives": [
        {"attributes": attributes, "material": 0},
        {"attributes": {"POSITION": line}, "mode": 1}
    ]}]);
    // The second clip also moves a node, and one stage has one timeline.
    let times = doc.floats(&[[0.0], [1.0]]);
    let moves = doc.floats(&[[0.0, 0.0, 0.0], [1.0, 0.0, 0.0]]);
    let clip = |name: &str| {
        json!({
            "name": name,
            "samplers": [{"input": times, "output": moves}],
            "channels": [{"sampler": 0, "target": {"node": 0, "path": "translation"}}]
        })
    };
    doc.json["animations"] = json!([clip("Open"), clip("Shut")]);
    let dir = regia_test_utils::unique_temp_dir("usda-skips");
    let (stage, text, stdout) = export_ok(&dir, "skips.usda", &doc.glb());
    for (subject, reason) in [
        ("mesh \"Tri\" primitive 1", "Lines"),
        ("mesh \"Tri\" primitive 0", "COLOR_0"),
        ("material \"Coat\"", "KHR_materials_clearcoat"),
        ("light \"Lamp\"", "range"),
        ("animation \"Shut\"", "timeline"),
    ] {
        assert!(
            stdout
                .lines()
                .any(|l| l.starts_with("not copied: ") && l.contains(subject) && l.contains(reason)),
            "{subject} / {reason} is not named in\n{stdout}"
        );
        let quoted = subject.replace('"', "\\\"");
        assert!(text.contains(&quoted), "{quoted} is not named in\n{text}");
    }
    // The layer metadata that lists them is still a stage the engine reads.
    assert_eq!(exchange(&stage).scene.meshes.len(), 1);

    // A file that loses nothing says nothing.
    let (_, text, stdout) = export_ok(&dir, "plain.usda", &triangle_glb());
    assert!(!stdout.contains("not copied"), "{stdout}");
    assert!(!text.contains("customLayerData"), "{text}");
}

#[test]
fn usda_export_is_deterministic() {
    for (name, glb) in [
        ("textured", textured_glb()),
        ("skinned", skinned_glb()),
        ("moving", moving_glb()),
    ] {
        let first = regia_test_utils::unique_temp_dir("usda-same-a");
        let second = regia_test_utils::unique_temp_dir("usda-same-b");
        export_ok(&first, "same.usda", &glb);
        export_ok(&second, "same.usda", &glb);
        // A second run over its own output changes nothing and leaves no temporary file.
        export_ok(&second, "same.usda", &glb);
        let names = names_in(&first);
        assert_eq!(names, names_in(&second), "{name}");
        // The stage must hold more than geometry, or equal bytes would prove nothing here.
        let text = std::fs::read_to_string(first.join("same.usda")).expect("stage");
        assert!(
            text.contains("UsdPreviewSurface") || text.contains("timeSamples"),
            "{name}"
        );
        for file in names {
            let read = |dir: &Path| std::fs::read(dir.join(&file)).expect("file");
            assert!(
                read(&first) == read(&second),
                "{name}: {file} differs between runs"
            );
        }
    }
}

#[test]
fn usda_failed_run_leaves_no_files() {
    // The run works when the destination is free, and writes textures.
    let good = regia_test_utils::unique_temp_dir("usda-fail-good");
    export_ok(&good, "crate.usda", &textured_glb());
    assert!(good.join("crate.wood_color.png").is_file());

    // A folder in the stage's place fails the last step, after the textures are in place.
    let dir = regia_test_utils::unique_temp_dir("usda-fail");
    std::fs::create_dir(dir.join("crate.usda")).expect("folder");
    std::fs::write(dir.join("crate.wood_normal.png"), b"mine").expect("older file");
    let (ran, _) = export(&dir, "crate.usda", &textured_glb());
    assert!(!ran.status.success());
    assert!(stderr(&ran).contains("usda_write"), "{}", stderr(&ran));
    assert_eq!(
        names_in(&dir),
        ["crate.usda", "crate.wood_normal.png", "source.glb"]
    );
    // A file that was there before the run has its old bytes back.
    assert_eq!(
        std::fs::read(dir.join("crate.wood_normal.png")).expect("older file"),
        b"mine"
    );

    // A refused input writes nothing at all.
    let refused = regia_test_utils::unique_temp_dir("usda-refused");
    let (ran, _) = export(&refused, "none.usda", &empty_glb());
    assert!(stderr(&ran).contains("usda_empty"), "{}", stderr(&ran));
    assert_eq!(names_in(&refused), ["source.glb"]);
}
