// SPDX-License-Identifier: MPL-2.0
//! SP-50 (`docs/specs/lightmaps.md` § 11): authored `TEXCOORD_1` exposed in the CLI bake/inspect
//! path (`regia bake-lightmaps --unwrap uv2` and `--inspect`).
//!
//! Builds a glTF binary (`.glb`) with two distinct UV sets: `TEXCOORD_0` tiles outside `0..1`,
//! while `TEXCOORD_1` carries an authored lightmap UV inside `0..1`. Bakes via the real `regia`
//! CLI and compares the resulting `.flmap` (UV2 stream, `uv2_hash`, and baked texels) against
//! calling `regia_pt::lightmap::bake_mesh_lightmap` directly on the same fixture.

use std::path::{Path, PathBuf};
use std::process::Command;

use regia_asset::lightmap::Lightmap;
use regia_pt::lightmap::{LightmapBakeSettings, LightmapScene, MeshLightmapRequest, bake_mesh_lightmap};
use regia_pt::{PtCamera, PtMaterial, PtMesh, PtScene, PtSky, PtSun};
use serde_json::{Value, json};

struct Cleanup(PathBuf);
impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn regia_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_regia"))
}

/// Deterministic BLAKE3 hash of an entry's UV2 coordinates (little-endian f32 pairs), 16 hex chars.
fn uv2_hash_hex(uv: &[[f32; 2]]) -> String {
    let mut hasher = blake3::Hasher::new();
    for &[u, v] in uv {
        hasher.update(&u.to_le_bytes());
        hasher.update(&v.to_le_bytes());
    }
    let bytes = hasher.finalize();
    let mut out = String::with_capacity(16);
    for b in &bytes.as_bytes()[..8] {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Writes a valid GLB containing one quad mesh with `POSITION`, `NORMAL`, `TEXCOORD_0` (tiling
/// outside `0..1`), and optionally `TEXCOORD_1` (authored lightmap UVs in `0..1`).
fn write_quad_glb(
    path: &Path,
    positions: &[[f32; 3]],
    normals: &[[f32; 3]],
    uv0: &[[f32; 2]],
    uv1: Option<&[[f32; 2]]>,
    indices: &[u32],
) {
    let mut bin = Vec::new();
    let mut views = Vec::new();
    let mut accessors = Vec::new();

    let push_buf = |bin: &mut Vec<u8>, views: &mut Vec<Value>, bytes: &[u8]| -> usize {
        while !bin.len().is_multiple_of(4) {
            bin.push(0);
        }
        let offset = bin.len();
        bin.extend_from_slice(bytes);
        let idx = views.len();
        views.push(json!({
            "buffer": 0,
            "byteOffset": offset,
            "byteLength": bytes.len(),
        }));
        idx
    };

    // Positions
    let mut pos_bytes = Vec::with_capacity(positions.len() * 12);
    let mut min_p = [f32::INFINITY; 3];
    let mut max_p = [f32::NEG_INFINITY; 3];
    for p in positions {
        for c in 0..3 {
            pos_bytes.extend_from_slice(&p[c].to_le_bytes());
            min_p[c] = min_p[c].min(p[c]);
            max_p[c] = max_p[c].max(p[c]);
        }
    }
    let pos_view = push_buf(&mut bin, &mut views, &pos_bytes);
    let pos_acc = accessors.len();
    accessors.push(json!({
        "bufferView": pos_view,
        "componentType": 5126,
        "count": positions.len(),
        "type": "VEC3",
        "min": min_p,
        "max": max_p,
    }));

    // Normals
    let mut nrm_bytes = Vec::with_capacity(normals.len() * 12);
    for n in normals {
        for x in n {
            nrm_bytes.extend_from_slice(&x.to_le_bytes());
        }
    }
    let nrm_view = push_buf(&mut bin, &mut views, &nrm_bytes);
    let nrm_acc = accessors.len();
    accessors.push(json!({
        "bufferView": nrm_view,
        "componentType": 5126,
        "count": normals.len(),
        "type": "VEC3",
    }));

    // TEXCOORD_0
    let mut uv0_bytes = Vec::with_capacity(uv0.len() * 8);
    for t in uv0 {
        uv0_bytes.extend_from_slice(&t[0].to_le_bytes());
        uv0_bytes.extend_from_slice(&t[1].to_le_bytes());
    }
    let uv0_view = push_buf(&mut bin, &mut views, &uv0_bytes);
    let uv0_acc = accessors.len();
    accessors.push(json!({
        "bufferView": uv0_view,
        "componentType": 5126,
        "count": uv0.len(),
        "type": "VEC2",
    }));

    // Optional TEXCOORD_1
    let uv1_acc = uv1.map(|uv1| {
        let mut uv1_bytes = Vec::with_capacity(uv1.len() * 8);
        for t in uv1 {
            uv1_bytes.extend_from_slice(&t[0].to_le_bytes());
            uv1_bytes.extend_from_slice(&t[1].to_le_bytes());
        }
        let uv1_view = push_buf(&mut bin, &mut views, &uv1_bytes);
        let acc = accessors.len();
        accessors.push(json!({
            "bufferView": uv1_view,
            "componentType": 5126,
            "count": uv1.len(),
            "type": "VEC2",
        }));
        acc
    });

    // Indices
    let mut idx_bytes = Vec::with_capacity(indices.len() * 4);
    for &i in indices {
        idx_bytes.extend_from_slice(&i.to_le_bytes());
    }
    let idx_view = push_buf(&mut bin, &mut views, &idx_bytes);
    let idx_acc = accessors.len();
    accessors.push(json!({
        "bufferView": idx_view,
        "componentType": 5125,
        "count": indices.len(),
        "type": "SCALAR",
    }));

    while !bin.len().is_multiple_of(4) {
        bin.push(0);
    }

    let mut attributes = json!({
        "POSITION": pos_acc,
        "NORMAL": nrm_acc,
        "TEXCOORD_0": uv0_acc,
    });
    if let Some(acc) = uv1_acc {
        attributes["TEXCOORD_1"] = json!(acc);
    }

    let gltf_json = json!({
        "asset": { "version": "2.0" },
        "scene": 0,
        "scenes": [{ "nodes": [0] }],
        "nodes": [{ "name": "floor", "mesh": 0 }],
        "materials": [{
            "name": "grey",
            "pbrMetallicRoughness": {
                "baseColorFactor": [0.6, 0.6, 0.6, 1.0],
                "metallicFactor": 0.0,
                "roughnessFactor": 1.0,
            }
        }],
        "meshes": [{
            "name": "floor",
            "primitives": [{
                "attributes": attributes,
                "indices": idx_acc,
                "material": 0,
            }]
        }],
        "buffers": [{ "byteLength": bin.len() }],
        "bufferViews": views,
        "accessors": accessors,
    });

    let mut json_bytes = serde_json::to_vec(&gltf_json).expect("serialize gltf");
    while !json_bytes.len().is_multiple_of(4) {
        json_bytes.push(b' ');
    }

    let total_len = 12 + 8 + json_bytes.len() + 8 + bin.len();
    let mut glb = Vec::with_capacity(total_len);
    glb.extend_from_slice(b"glTF");
    glb.extend_from_slice(&2u32.to_le_bytes());
    glb.extend_from_slice(&(total_len as u32).to_le_bytes());
    glb.extend_from_slice(&(json_bytes.len() as u32).to_le_bytes());
    glb.extend_from_slice(&0x4E4F534Au32.to_le_bytes()); // JSON
    glb.extend_from_slice(&json_bytes);
    glb.extend_from_slice(&(bin.len() as u32).to_le_bytes());
    glb.extend_from_slice(&0x004E4942u32.to_le_bytes()); // BIN
    glb.extend_from_slice(&bin);
    std::fs::write(path, glb).expect("write glb");
}

fn write_bake_ron(path: &Path, glb_name: &str) {
    write_bake_ron_meshes(path, &[("floor", glb_name)]);
}

/// A `.bake.ron` with one identity-placed mesh per `(id, glb)`, the sun and sky of
/// [`write_bake_ron`].
fn write_bake_ron_meshes(path: &Path, meshes: &[(&str, &str)]) {
    let rows: Vec<String> = meshes
        .iter()
        .map(|(id, glb)| {
            format!(
                r#"        (
            id: Some("{id}"),
            source: "{glb}",
            transform: (1.0, 0.0, 0.0, 0.0,  0.0, 1.0, 0.0, 0.0,  0.0, 0.0, 1.0, 0.0,  0.0, 0.0, 0.0, 1.0),
        ),"#
            )
        })
        .collect();
    let ron = format!(
        r#"(
    format_version: 3,
    meshes: [
{}
    ],
    suns: [
        (
            toward: (-0.6, 0.8, 0.0),
            color: (1.0, 1.0, 1.0),
            illuminance: 10.0,
        ),
    ],
    sky: Some((1.0, 1.0, 1.0)),
    layout: (
        bricks: [
            (min: (-2.0, 0.0, -2.0), max: (2.0, 2.0, 2.0), spacing: 2.0),
        ],
    ),
)
"#,
        rows.join("\n")
    );
    std::fs::write(path, ron).expect("write bake.ron");
}

/// SP-50: `regia bake-lightmaps --unwrap uv2` reads `TEXCOORD_1` from a glTF fixture with two UV
/// sets, routes it to `bake_mesh_lightmap`, writes the exact same UV2 hash and baked lightmap as
/// the Rust API, and exposes `uv2_hash` through `--inspect`.
#[test]
fn cli_bake_lightmaps_uses_authored_texcoord1_matching_rust_api() {
    let dir = regia_test_utils::unique_temp_dir("cli-lightmap-texcoord1");
    let _cleanup = Cleanup(dir.clone());

    let positions = [
        [-2.0, 0.0, -2.0],
        [2.0, 0.0, -2.0],
        [2.0, 0.0, 2.0],
        [-2.0, 0.0, 2.0],
    ];
    let normals = [[0.0, 1.0, 0.0]; 4];
    // TEXCOORD_0 tiles wildly outside 0..1 (would be invalid as lightmap UV2).
    let uv0 = [[0.0, 0.0], [6.0, 0.0], [6.0, 6.0], [0.0, 6.0]];
    // TEXCOORD_1 is a distinct, non-trivial sub-rect inside [0, 1]^2 so its hash uniquely proves
    // the second UV set was carried through rather than regenerated or copied from UV0.
    let uv1 = [[0.1, 0.15], [0.85, 0.15], [0.85, 0.9], [0.1, 0.9]];
    let indices = [0u32, 2, 1, 0, 3, 2];

    let glb_path = dir.join("floor.glb");
    let bake_path = dir.join("scene.bake.ron");
    let out_path = dir.join("floor.flmap");
    write_quad_glb(&glb_path, &positions, &normals, &uv0, Some(&uv1), &indices);
    write_bake_ron(&bake_path, "floor.glb");

    // 1. Run `regia bake-lightmaps` with `--unwrap uv2 --atlas-size 36`.
    let bake_str = bake_path.to_str().expect("utf8 bake path");
    let out_str = out_path.to_str().expect("utf8 out path");
    let output = Command::new(regia_bin())
        .args([
            "bake-lightmaps",
            bake_str,
            "--unwrap",
            "uv2",
            "--atlas-size",
            "36",
            "--padding",
            "2",
            "--samples",
            "8",
            "--bounces",
            "2",
            "--seed",
            "7",
            "--denoise",
            "off",
            "--no-filter",
            "--crease",
            "off",
            "--stitch",
            "off",
            "--auto-density",
            "off",
            "--threads",
            "1",
            "--out",
            out_str,
        ])
        .output()
        .expect("run regia bake-lightmaps");

    assert!(
        output.status.success(),
        "regia bake-lightmaps --unwrap uv2 failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let bake_json: Value = serde_json::from_slice(&output.stdout).expect("bake JSON");
    assert_eq!(bake_json["ok"], true);
    assert_eq!(bake_json["settings"]["unwrap"], "uv2");

    // 2. Bake the exact same fixture through the Rust API (`bake_mesh_lightmap`), loading the
    // cooked vertex order from `import_gltf_path` so any vertex-cache remap matches the CLI.
    let imported = regia_asset_pipeline::import_gltf_path(
        &glb_path,
        regia_asset::AssetId::new_random(),
        regia_asset_pipeline::Forward::Keep,
        "linux",
        None,
        regia_asset_pipeline::TextureCookQuality::Low,
    )
    .expect("import glb");
    let cooked_cpu = imported.primary_mesh.to_cpu_mesh().expect("cpu mesh");
    let mut rust_scene = PtScene::new(PtCamera::pinhole([3.0, 4.0, 5.0], [0.0, 0.0, 0.0], 0.9, 64, 64));
    let mesh = rust_scene.add_mesh(PtMesh {
        positions: cooked_cpu.positions.clone(),
        normals: cooked_cpu.normals.clone(),
        uvs: cooked_cpu.uvs.clone(),
        colors: Vec::new(),
        tangents: Vec::new(),
        indices: cooked_cpu.indices.clone(),
        ..PtMesh::default()
    });
    let mat = rust_scene.add_material(PtMaterial::diffuse([0.6, 0.6, 0.6]));
    rust_scene.add_instance(mesh, mat, regia_core::glam::Mat4::IDENTITY);
    rust_scene.sun = Some(PtSun {
        toward: [-0.6, 0.8, 0.0],
        color: [1.0; 3],
        illuminance: 10.0,
        angular_radius: 0.0,
    });
    rust_scene.sky = PtSky::Uniform([1.0; 3]);
    let rust_flat = LightmapScene::from_pt_scene(&rust_scene).expect("rust flat");

    // Map each vertex in the cooked mesh back to its original corner's authored uv1.
    let expected_uv1: Vec<[f32; 2]> = cooked_cpu
        .positions
        .iter()
        .map(|p| {
            let idx = positions
                .iter()
                .position(|orig| {
                    (orig[0] - p[0]).abs() < 1e-5
                        && (orig[1] - p[1]).abs() < 1e-5
                        && (orig[2] - p[2]).abs() < 1e-5
                })
                .expect("vertex matches original corner");
            uv1[idx]
        })
        .collect();

    let req = MeshLightmapRequest {
        instance: 0,
        name: "instance_0",
        uv: &expected_uv1,
        size: [36, 36],
        padding: 2,
    };
    let settings = LightmapBakeSettings {
        samples: 8,
        bounces: 2,
        seed: 7,
        direct_sun: false,
        filter: false,
        threads: 1,
        directional: true,
        denoise: None,
        crease_placement: false,
        stitch_seams: false,
        ..LightmapBakeSettings::default()
    };
    let (rust_map, _) =
        bake_mesh_lightmap(&rust_flat, &req, &settings, |_, _| {}).expect("rust bake_mesh_lightmap");

    // 3. Compare the CLI `.flmap` against the Rust API `.flmap`: UV2, hash, and baked texels match.
    let cli_map = Lightmap::read(&out_path).expect("read CLI .flmap");
    assert_eq!(cli_map.width, rust_map.width);
    assert_eq!(cli_map.height, rust_map.height);
    assert_eq!(cli_map.entries.len(), 1);
    assert_eq!(
        cli_map.unwraps[0].uv, rust_map.unwraps[0].uv,
        "CLI UV2 must match bake_mesh_lightmap UV2"
    );
    assert_eq!(
        cli_map.texels, rust_map.texels,
        "CLI baked texels must match bake_mesh_lightmap"
    );
    assert_eq!(cli_map.coverage, rust_map.coverage);
    let expected_hash = uv2_hash_hex(&rust_map.unwraps[0].uv);
    assert_eq!(uv2_hash_hex(&cli_map.unwraps[0].uv), expected_hash);

    // 4. `--inspect` exposes the same `uv2_hash` for the entry.
    let inspect_out = Command::new(regia_bin())
        .args(["bake-lightmaps", out_str, "--inspect"])
        .output()
        .expect("run regia bake-lightmaps --inspect");
    assert!(
        inspect_out.status.success(),
        "regia bake-lightmaps --inspect failed: {}",
        String::from_utf8_lossy(&inspect_out.stderr)
    );
    let inspect_json: Value = serde_json::from_slice(&inspect_out.stdout).expect("inspect JSON");
    assert_eq!(inspect_json["ok"], true);
    assert_eq!(
        inspect_json["entries"][0]["uv2_hash"],
        json!(expected_hash),
        "inspect entry must report the authored TEXCOORD_1 uv2_hash"
    );
}

/// SP-50: `--unwrap uv2` fails with a structured `lightmap_uv_missing` error when a receiving mesh
/// has no authored `TEXCOORD_1`.
#[test]
fn cli_bake_lightmaps_uv2_refuses_mesh_without_texcoord1() {
    let dir = regia_test_utils::unique_temp_dir("cli-lightmap-no-texcoord1");
    let _cleanup = Cleanup(dir.clone());

    let positions = [
        [-1.0, 0.0, -1.0],
        [1.0, 0.0, -1.0],
        [1.0, 0.0, 1.0],
        [-1.0, 0.0, 1.0],
    ];
    let normals = [[0.0, 1.0, 0.0]; 4];
    let uv0 = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]];
    let indices = [0u32, 2, 1, 0, 3, 2];

    let glb_path = dir.join("plain.glb");
    let bake_path = dir.join("plain.bake.ron");
    write_quad_glb(&glb_path, &positions, &normals, &uv0, None, &indices);
    write_bake_ron(&bake_path, "plain.glb");

    let output = Command::new(regia_bin())
        .args([
            "bake-lightmaps",
            bake_path.to_str().expect("utf8 bake path"),
            "--unwrap",
            "uv2",
            "--dry-run",
        ])
        .output()
        .expect("run regia bake-lightmaps");

    assert!(!output.status.success(), "missing TEXCOORD_1 must fail");
    let err_json: Value = serde_json::from_slice(&output.stdout).expect("error JSON");
    assert_eq!(err_json["ok"], false);
    assert_eq!(err_json["code"], "lightmap_uv_missing");
}

/// SP-50: two glTF receivers with different authored `TEXCOORD_1` layouts bake through the real
/// CLI into one atlas, each into a tile fitted to the bounding box of its authored coordinates:
/// the floor fills its unit square (a 20x20 tile at 4 texels/m on 16 m²), the wall's coordinates
/// are a box twice as high as wide (a 10x16 tile for the square tile's texel count on 4 m²).
/// Every texel the baker lit lies inside a tile interior, both tile interiors are lit across
/// their whole width, and `--inspect` reports the bake JSON's `uv2_hash` for each entry.
#[test]
fn cli_bake_lightmaps_uv2_bakes_two_receivers_into_fitted_tiles() {
    use regia_asset::lightmap::Coverage;

    let dir = regia_test_utils::unique_temp_dir("cli-lightmap-texcoord1-two");
    let _cleanup = Cleanup(dir.clone());

    // A 4x4 m floor facing +Y whose TEXCOORD_1 fills the unit square.
    let floor = (
        [
            [-2.0, 0.0, -2.0],
            [2.0, 0.0, -2.0],
            [2.0, 0.0, 2.0],
            [-2.0, 0.0, 2.0],
        ],
        [[0.0, 1.0, 0.0]; 4],
        [[0.0f32, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]],
    );
    // A 2x2 m wall facing -Z whose TEXCOORD_1 is a tall box: u in 0.25..0.75, v in 0..1.
    let wall = (
        [
            [1.0, 0.0, -1.0],
            [3.0, 0.0, -1.0],
            [3.0, 2.0, -1.0],
            [1.0, 2.0, -1.0],
        ],
        [[0.0, 0.0, -1.0]; 4],
        [[0.25f32, 0.0], [0.75, 0.0], [0.75, 1.0], [0.25, 1.0]],
    );
    let uv0 = [[0.0f32, 0.0], [2.0, 0.0], [2.0, 2.0], [0.0, 2.0]];
    let indices = [0u32, 2, 1, 0, 3, 2];
    let floor_glb = dir.join("floor.glb");
    let wall_glb = dir.join("wall.glb");
    write_quad_glb(&floor_glb, &floor.0, &floor.1, &uv0, Some(&floor.2), &indices);
    write_quad_glb(&wall_glb, &wall.0, &wall.1, &uv0, Some(&wall.2), &indices);
    let bake_path = dir.join("scene.bake.ron");
    let out_path = dir.join("scene.flmap");
    write_bake_ron_meshes(&bake_path, &[("floor", "floor.glb"), ("wall", "wall.glb")]);
    let out_str = out_path.to_str().expect("utf8 out path");

    let output = Command::new(regia_bin())
        .args([
            "bake-lightmaps",
            bake_path.to_str().expect("utf8 bake path"),
            "--unwrap",
            "uv2",
            "--density",
            "4",
            "--padding",
            "2",
            "--samples",
            "4",
            "--bounces",
            "1",
            "--seed",
            "3",
            "--denoise",
            "off",
            "--no-filter",
            "--crease",
            "off",
            "--stitch",
            "off",
            "--auto-density",
            "off",
            "--threads",
            "1",
            "--out",
            out_str,
        ])
        .output()
        .expect("run regia bake-lightmaps");
    assert!(
        output.status.success(),
        "regia bake-lightmaps --unwrap uv2 (two receivers) failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let bake_json: Value = serde_json::from_slice(&output.stdout).expect("bake JSON");
    assert_eq!(bake_json["ok"], true);
    assert_eq!(bake_json["settings"]["unwrap"], "uv2");
    assert_eq!(bake_json["atlas"]["generator"], "uv2");
    assert_eq!(bake_json["atlas"]["charts"], 2);
    assert_eq!(bake_json["atlas"]["width"], 30);
    assert_eq!(bake_json["atlas"]["height"], 20);

    let entries = bake_json["entries"].as_array().expect("entries");
    assert_eq!(entries.len(), 2);
    let rect_of = |e: &Value| -> [u32; 4] {
        let part = |k: usize| e["rect"][k].as_u64().expect("rect component") as u32;
        [part(0), part(1), part(2), part(3)]
    };
    assert_eq!(entries[0]["name"], "instance_0");
    assert_eq!(entries[1]["name"], "instance_1");
    // 4 texels/m: 16 m² is a 16x16 interior, 4 m² is 8x8's worth (6x12 in the box's 1:2 aspect),
    // plus the 2-texel gutters; the tallest tile opens the row.
    assert_eq!(rect_of(&entries[0]), [0, 0, 20, 20]);
    assert_eq!(rect_of(&entries[1]), [20, 0, 10, 16]);
    for (e, area) in entries.iter().zip([16.0f64, 4.0]) {
        let tpm = e["texels_per_metre"].as_f64().expect("texels_per_metre");
        assert!((tpm - 4.0).abs() < 0.5, "{area} m² entry got {tpm} texels/m");
    }
    let hashes: Vec<String> = entries
        .iter()
        .map(|e| e["uv2_hash"].as_str().expect("uv2_hash").to_string())
        .collect();
    assert_ne!(hashes[0], hashes[1], "each entry has its own UV2");
    assert!(hashes.iter().all(|h| h.len() == 16), "{hashes:?}");

    // The file: every baked texel lies in a tile interior, and each interior is lit across its
    // whole width (the authored coordinates reach both sides of their box).
    let map = Lightmap::read(&out_path).expect("read .flmap");
    assert_eq!((map.width, map.height), (30, 20));
    assert_eq!(map.entries.len(), 2);
    let inside = |r: [u32; 4], x: u32, y: u32, inset: u32| {
        x >= r[0] + inset && x < r[0] + r[2] - inset && y >= r[1] + inset && y < r[1] + r[3] - inset
    };
    let (mut baked, mut stray, mut lit) = (0usize, 0usize, [0usize; 2]);
    let mut edge_columns = [false; 2];
    for y in 0..map.height {
        for x in 0..map.width {
            if map.coverage[map.texel_index(0, x, y).expect("texel")] != Coverage::BAKED {
                continue;
            }
            baked += 1;
            match (0..2).find(|&e| inside(rect_of(&entries[e]), x, y, 2)) {
                Some(e) => {
                    lit[e] += 1;
                    let r = rect_of(&entries[e]);
                    if x == r[0] + 2 || x + 3 == r[0] + r[2] {
                        edge_columns[e] = true;
                    }
                }
                None => stray += 1,
            }
        }
    }
    assert_eq!(stray, 0, "a baked texel outside every tile interior");
    for e in 0..2 {
        let r = rect_of(&entries[e]);
        let interior = (r[2] - 4) as usize * (r[3] - 4) as usize;
        assert!(
            lit[e] * 2 > interior,
            "tile {e}: {} of {interior} interior texels baked",
            lit[e]
        );
        assert!(
            edge_columns[e],
            "tile {e}: its leftmost or rightmost interior column is baked"
        );
    }
    assert!(baked > 0);

    // `--inspect` reports each entry's `uv2_hash` as the bake did.
    let inspect_out = Command::new(regia_bin())
        .args(["bake-lightmaps", out_str, "--inspect"])
        .output()
        .expect("run regia bake-lightmaps --inspect");
    assert!(
        inspect_out.status.success(),
        "regia bake-lightmaps --inspect failed: {}",
        String::from_utf8_lossy(&inspect_out.stderr)
    );
    let inspect_json: Value = serde_json::from_slice(&inspect_out.stdout).expect("inspect JSON");
    assert_eq!(inspect_json["ok"], true);
    for (e, hash) in hashes.iter().enumerate() {
        assert_eq!(
            inspect_json["entries"][e]["uv2_hash"],
            json!(hash),
            "inspect entry {e} reports the bake's uv2_hash"
        );
    }
}
