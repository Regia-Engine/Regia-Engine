// SPDX-License-Identifier: MPL-2.0
//! `regia assets texture-pack` and `texture-effects` as a subprocess (ADR-16020).
use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;

fn regia(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_regia"))
        .arg("assets")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("run regia")
}

fn gray(path: &Path, value: impl Fn(u32, u32) -> u8) {
    image::GrayImage::from_fn(8, 4, |x, y| image::Luma([value(x, y)]))
        .save(path)
        .expect("write the source");
}

fn texels(path: &Path) -> Vec<u8> {
    image::open(path)
        .expect("decode the output")
        .into_rgba8()
        .into_raw()
}

#[test]
fn texture_pack_writes_the_orm_map() {
    let root = regia_test_utils::unique_temp_dir("cli-texture-pack");
    std::fs::create_dir_all(&root).expect("root");
    gray(&root.join("ao.png"), |x, _| 200 + x as u8);
    gray(&root.join("rough.png"), |x, y| (x * 16 + y) as u8);
    std::fs::write(
        root.join("orm.texpack.ron"),
        r#"(format_version: 1, sources: {"ao": "ao.png", "rough": "rough.png"},
            r: Source(source: "ao", channel: "r"), g: Source(source: "rough", channel: "r"),
            b: Constant(1.0), a: Constant(1.0))"#,
    )
    .expect("recipe");

    let cpu = regia(
        &root,
        &[
            "texture-pack",
            "orm.texpack.ron",
            "--out",
            "cpu.png",
            "--backend",
            "cpu",
            "--json",
        ],
    );
    assert!(cpu.status.success(), "{}", String::from_utf8_lossy(&cpu.stderr));
    let report: Value = serde_json::from_slice(&cpu.stdout).expect("JSON");
    assert_eq!(report["backend"], "cpu");
    assert_eq!((&report["width"], &report["height"]), (&8.into(), &4.into()));
    let packed = texels(&root.join("cpu.png"));
    let (px, _) = packed.as_chunks::<4>();
    assert_eq!(
        px[8 * 2 + 3],
        [203, 50, 255, 255],
        "occlusion, roughness, metallic"
    );

    // Whatever `auto` finds on this machine, the file is the same.
    let auto = regia(&root, &["texture-pack", "orm.texpack.ron", "--out", "auto.png"]);
    assert!(auto.status.success(), "{}", String::from_utf8_lossy(&auto.stderr));
    let read = |name: &str| std::fs::read(root.join(name)).expect("read");
    assert_eq!(read("auto.png"), read("cpu.png"));

    let onto_source = regia(&root, &["texture-pack", "orm.texpack.ron", "--out", "ao.png"]);
    assert!(!onto_source.status.success());
    assert!(String::from_utf8_lossy(&onto_source.stderr).contains("texture_gpu_bad_output"));
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn texture_effects_write_each_output() {
    let root = regia_test_utils::unique_temp_dir("cli-texture-effects");
    std::fs::create_dir_all(&root).expect("root");
    gray(&root.join("gloss.png"), |x, y| (x * 16 + y) as u8);
    let done = regia(
        &root,
        &[
            "texture-effects",
            "gloss.png",
            "--output",
            r#"rough.png=[{"effect":"invert"}]"#,
            "--output",
            "copy.png=[]",
            "--backend",
            "cpu",
            "--json",
        ],
    );
    assert!(done.status.success(), "{}", String::from_utf8_lossy(&done.stderr));
    let report: Value = serde_json::from_slice(&done.stdout).expect("JSON");
    assert_eq!(report["files"].as_array().map(Vec::len), Some(2));
    assert_eq!(report["transfers"]["uploads"], 0, "the CPU uploads nothing");
    let source = texels(&root.join("gloss.png"));
    assert_eq!(texels(&root.join("copy.png")), source);
    let inverted: Vec<u8> = source
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|[r, g, b, a]| [255 - r, 255 - g, 255 - b, *a])
        .collect();
    assert_eq!(texels(&root.join("rough.png")), inverted);

    let bad = regia(
        &root,
        &[
            "texture-effects",
            "gloss.png",
            "--output",
            r#"x.png=[{"effect":"sharpen"}]"#,
        ],
    );
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("sharpen"));
    assert!(!root.join("x.png").exists());
    std::fs::remove_dir_all(root).expect("cleanup");
}
