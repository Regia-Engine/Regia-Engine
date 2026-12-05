// SPDX-License-Identifier: MPL-2.0
//! Deterministic synthetic inputs for the scale ladder (CT-32). Every generator is a pure function
//! of its size arguments, so a rerun produces byte-identical inputs and identical counters. The
//! content is original and synthetic (grids of triangles, numbered props, ramps); no game data.

use std::path::{Path, PathBuf};

use regia_asset::AssetId;
use regia_asset::registry::RegistryEntry;
use regia_core::id::Guid;

/// Dependencies per generated closure asset (the spec 40 § 10 ratio: 100k assets, 500k edges).
pub const CLOSURE_FAN_OUT: u64 = 5;
/// Offsets of a generated asset's dependencies. Every asset is reached through up to five
/// parents, so a walk without a visited set expands it once per path (exponential in depth).
const CLOSURE_OFFSETS: [u64; CLOSURE_FAN_OUT as usize] = [1, 2, 3, 5, 8];

/// A GLB with one mesh of `triangles` separate triangles on a 1 m grid (each 0.5 m wide, no shared
/// corners), whose first `coincident` triangles are repeated at the end with fresh vertices: the
/// robust lint must report exactly `coincident` pairs, and an all-pairs search would examine
/// `n (n - 1) / 2` candidates where a spatial one examines about `n`.
///
/// With `stacked` every triangle sits on the same spot instead (the adversarial pile): any search
/// must examine all pairs, so a candidate cap must refuse it.
pub fn geometry_glb(triangles: u64, coincident: u64, stacked: bool) -> Vec<u8> {
    let coincident = coincident.min(triangles);
    let total = triangles + coincident;
    let side = (triangles as f64).sqrt().ceil().max(1.0) as u64;
    let corner = |i: u64| -> [f32; 2] {
        if stacked {
            [0.0, 0.0]
        } else {
            [(i % side) as f32, (i / side) as f32]
        }
    };
    let mut bin = Vec::with_capacity(total as usize * 36);
    let (mut min, mut max) = ([f32::MAX; 3], [f32::MIN; 3]);
    for t in 0..total {
        let i = if t < triangles { t } else { t - triangles };
        let [x, z] = corner(i);
        for p in [[x, 0.0, z], [x + 0.5, 0.0, z], [x, 0.0, z + 0.5]] {
            for (axis, v) in p.into_iter().enumerate() {
                min[axis] = min[axis].min(v);
                max[axis] = max[axis].max(v);
                bin.extend_from_slice(&v.to_le_bytes());
            }
        }
    }
    if total == 0 {
        (min, max) = ([0.0; 3], [0.0; 3]);
    }
    let json = serde_json::json!({
        "asset": {"version": "2.0", "generator": "regia content_scale"},
        "scene": 0,
        "scenes": [{"nodes": [0]}],
        "nodes": [{"mesh": 0}],
        "meshes": [{"primitives": [{"attributes": {"POSITION": 0}}]}],
        "accessors": [{"bufferView": 0, "componentType": 5126, "count": total * 3, "type": "VEC3",
            "min": min, "max": max}],
        "bufferViews": [{"buffer": 0, "byteOffset": 0, "byteLength": bin.len()}],
        "buffers": [{"byteLength": bin.len()}],
    });
    glb(&json, bin)
}

/// Encodes a glTF document and its binary chunk as a GLB (padded JSON and BIN chunks).
pub fn glb(json: &serde_json::Value, mut bin: Vec<u8>) -> Vec<u8> {
    let mut text = json.to_string().into_bytes();
    text.resize(text.len().next_multiple_of(4), b' ');
    bin.resize(bin.len().next_multiple_of(4), 0);
    let mut out = Vec::with_capacity(28 + text.len() + bin.len());
    out.extend_from_slice(b"glTF");
    out.extend_from_slice(&2_u32.to_le_bytes());
    out.extend_from_slice(&((28 + text.len() + bin.len()) as u32).to_le_bytes());
    out.extend_from_slice(&(text.len() as u32).to_le_bytes());
    out.extend_from_slice(b"JSON");
    out.extend_from_slice(&text);
    out.extend_from_slice(&(bin.len() as u32).to_le_bytes());
    out.extend_from_slice(b"BIN\0");
    out.extend_from_slice(&bin);
    out
}

/// The asset id of generated closure asset `n`.
pub fn closure_id(n: u64) -> AssetId {
    AssetId(Guid::from_u128(
        0x5ca1_e000_0000_0000_0000_0000_0000_0000 | u128::from(n),
    ))
}

/// A registry of `assets` records: record 0 is `assets/levels/root.level.ron`, the others are
/// `assets/props/pNNNNNN.glb`; record `i` depends on `i + 1, i + 2, i + 3, i + 5, i + 8` (those
/// that exist), so the level reaches every record and the edge count is about five per asset.
pub fn closure_registry(assets: u64) -> Vec<RegistryEntry> {
    (0..assets)
        .map(|i| RegistryEntry {
            id: closure_id(i),
            path: if i == 0 {
                "assets/levels/root.level.ron".to_owned()
            } else {
                format!("assets/props/p{i:06}.glb")
            },
            type_path: "regia_asset::CpuMesh".into(),
            dependencies: CLOSURE_OFFSETS
                .iter()
                .map(|d| i + d)
                .filter(|&d| d < assets)
                .map(closure_id)
                .collect(),
            tags: Default::default(),
            size: 0,
        })
        .collect()
}

/// Total dependency edges of [`closure_registry`]`(assets)`.
pub fn closure_edges(assets: u64) -> u64 {
    CLOSURE_OFFSETS.iter().map(|d| assets.saturating_sub(*d)).sum()
}

/// The `Regia.toml` chunk rules of the closure workload: closure content, one entry glob.
pub const CLOSURE_RULES: &str = r#"
[cook.chunk_options]
content = "closure"
[cook.chunks.level]
entry = ["levels/*.level.ron"]
"#;

/// Grid of a terrain workload of about `samples` samples: a square, `side * side >= samples`.
pub fn terrain_side(samples: u64) -> u32 {
    let side = (samples as f64).sqrt().ceil().max(2.0) as u64;
    side.min(u64::from(u32::MAX)) as u32
}

/// A schema-2 terrain JSON source of `side * side` samples: a ramp with a checker so the overview
/// has relief; cell 2 m, 0.125 m per count, datum 1000 counts.
pub fn terrain_json(side: u32) -> Vec<u8> {
    let n = u64::from(side) * u64::from(side);
    let mut out = Vec::with_capacity(n as usize * 6 + 256);
    out.extend_from_slice(
        format!(
            "{{\"schema\":2,\"grid\":{{\"cols\":{side},\"rows\":{side},\"cell_m\":2.0}},\
             \"units\":{{\"kind\":\"counts\",\"meters_per_count\":0.125,\"zero_counts\":1000}},\"counts\":["
        )
        .as_bytes(),
    );
    for i in 0..n {
        let (x, z) = (i % u64::from(side), i / u64::from(side));
        let count = 1000 + (x + z) % 4096 + ((x / 32 + z / 32) % 2) * 100;
        if i > 0 {
            out.push(b',');
        }
        out.extend_from_slice(count.to_string().as_bytes());
    }
    out.extend_from_slice(b"]}");
    out
}

/// Deterministic human log lines: event `i` of peer `peer`.
pub fn log_line(peer: u32, i: u64) -> String {
    format!("peer {peer} event {i:06} state ok")
}

/// Writes `sources` generated GLBs (16 triangles each, one coincident pair) under
/// `root/assets/scale/` and returns their paths. Existing files with the same bytes are kept, so a
/// second call leaves the sources unchanged for a warm scan.
///
/// # Errors
/// The directory or a file cannot be written.
pub fn write_lint_sources(root: &Path, sources: u64) -> std::io::Result<Vec<PathBuf>> {
    let dir = root.join("assets/scale");
    std::fs::create_dir_all(&dir)?;
    let bytes = geometry_glb(16, 1, false);
    let mut out = Vec::with_capacity(sources as usize);
    for i in 0..sources {
        let path = dir.join(format!("s{i:05}.glb"));
        if std::fs::read(&path).ok().as_deref() != Some(bytes.as_slice()) {
            let tmp = path.with_extension("glb.tmp");
            std::fs::write(&tmp, &bytes)?;
            std::fs::rename(&tmp, &path)?;
        }
        out.push(path);
    }
    Ok(out)
}
