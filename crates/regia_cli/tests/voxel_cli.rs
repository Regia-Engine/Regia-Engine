// SPDX-License-Identifier: MPL-2.0
//! Black-box tests of `regia voxel` (spec 122 § 15): both commands print the library's values, and a malformed
//! input exits 1 with its code.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::num::NonZeroUsize;
use std::path::Path;
use std::process::{Command, Output};

use regia_test_utils::unique_temp_dir;
use regia_voxel_core::{CsgMode, Material, Op, OpLog, Shape, VolumeId, VolumeSpec, VoxelField, replay};

fn regia(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_regia"))
        .args(args)
        .output()
        .expect("spawn the regia binary")
}

fn s(path: &Path) -> &str {
    path.to_str().expect("utf-8 temp path")
}

fn stdout(out: &Output) -> String {
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout.clone()).expect("utf-8 output")
}

/// The code of a failing run, from its error text.
fn failure(args: &[&str]) -> String {
    let out = regia(args);
    assert_eq!(out.status.code(), Some(1), "{args:?}");
    assert!(out.stdout.is_empty(), "a failing run prints no result");
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// One 8 m x 6 m x 8 m volume of rock.
fn rock() -> VoxelField {
    let spec = VolumeSpec {
        id: VolumeId(7),
        voxel_mm: 250,
        origin_mm: [0, 0, 0],
        bricks: [4, 3, 4],
        rim: 4,
        below: Material(1),
        above: Material::AIR,
    };
    VoxelField::new(&[spec], Material(1)).expect("a valid volume")
}

fn sphere(mode: CsgMode, x: i32) -> Op {
    Op {
        mode,
        shape: Shape::Sphere {
            center_mm: [x, 3_000, 4_000],
            radius_mm: 1_500,
        },
    }
}

fn log() -> OpLog {
    [
        sphere(CsgMode::Carve, 3_000),
        sphere(CsgMode::Fill(Material(2)), 4_000),
        sphere(CsgMode::Paint(Material(3)), 5_000),
    ]
    .into_iter()
    .collect()
}

fn write_field(path: &Path, field: &VoxelField) {
    let mut bytes = Vec::new();
    field.encode(&mut bytes);
    std::fs::write(path, bytes).unwrap();
}

#[test]
fn regia_voxel_hash_prints_the_field_hash() {
    let dir = unique_temp_dir("voxel-cli-hash");
    let file = dir.join("dug.voxfield");
    let field = replay(&rock(), &log(), NonZeroUsize::MIN).unwrap();
    write_field(&file, &field);

    let counts = field.brick_counts()[0].1;
    assert!(counts.dense > 0, "the ops cut dense bricks");
    // The file holds no free pool entry, so the loaded field is what the command measures.
    let loaded = VoxelField::decode(&std::fs::read(&file).unwrap()).unwrap();
    assert_eq!(
        stdout(&regia(&["voxel", "hash", s(&file)])),
        format!(
            "field_hash {}\nvolume 7 air {} solid {} dense {}\nresident_bytes {}\n",
            hex(&field.field_hash()),
            counts.air,
            counts.solid,
            counts.dense,
            loaded.resident_bytes()
        )
    );

    let mut bytes = std::fs::read(&file).unwrap();
    bytes.pop();
    std::fs::write(&file, &bytes).unwrap();
    let error = failure(&["voxel", "hash", s(&file)]);
    assert!(error.contains("voxfield_corrupt"), "{error}");
    let error = failure(&["voxel", "hash", s(&dir.join("missing.voxfield"))]);
    assert!(error.contains("missing.voxfield"), "{error}");
}

#[test]
fn regia_voxel_replay_matches_the_library() {
    let dir = unique_temp_dir("voxel-cli-replay");
    let (base, ops) = (dir.join("base.voxfield"), dir.join("dig.vxol"));
    write_field(&base, &rock());
    let mut bytes = Vec::new();
    log().encode(&mut bytes);
    std::fs::write(&ops, &bytes).unwrap();

    let field = replay(&rock(), &log(), NonZeroUsize::MIN).unwrap();
    let expected = format!(
        "field_hash {}\nstate_term {:016x}\n",
        hex(&field.field_hash()),
        field.state_term()
    );
    assert_ne!(field.state_term(), 0, "the ops changed voxels");
    for threads in ["1", "3", "8"] {
        let out = regia(&["voxel", "replay", s(&base), s(&ops), "--threads", threads]);
        assert_eq!(stdout(&out), expected, "{threads} threads");
    }
    assert_eq!(stdout(&regia(&["voxel", "replay", s(&base), s(&ops)])), expected);

    bytes.push(0);
    std::fs::write(&ops, &bytes).unwrap();
    let error = failure(&["voxel", "replay", s(&base), s(&ops)]);
    assert!(error.contains("oplog_corrupt"), "{error}");
    let out = regia(&["voxel", "replay", s(&base), s(&ops), "--threads", "0"]);
    assert_eq!(out.status.code(), Some(2), "0 threads is a usage error");
}
