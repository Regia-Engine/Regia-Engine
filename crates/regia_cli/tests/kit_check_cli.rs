// SPDX-License-Identifier: MPL-2.0
//! `regia assets kit-check`: exit status, the JSON report and the text table.

use std::path::Path;
use std::process::{Command, Output};

use serde_json::{Value, json};

fn png(edge: u32) -> Vec<u8> {
    let mut out = std::io::Cursor::new(Vec::new());
    image::RgbaImage::from_pixel(edge, edge, image::Rgba([90, 120, 30, 255]))
        .write_to(&mut out, image::ImageFormat::Png)
        .expect("png");
    out.into_inner()
}

/// A project with a 32-pixel texture budget.
fn project(root: &Path) {
    std::fs::create_dir_all(root.join("project/assets")).expect("dir");
    std::fs::create_dir_all(root.join("project/config")).expect("dir");
    std::fs::create_dir_all(root.join("kit")).expect("dir");
    std::fs::write(root.join("project/Regia.toml"), "[project]\nname = \"kit\"\n").expect("manifest");
    std::fs::write(
        root.join("project/config/validation.ron"),
        "(format_version: 1, limits: (max_texture_dimension: 32))",
    )
    .expect("budgets");
}

fn kit_check(root: &Path, folder: &str, extra: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_regia"))
        .env("REGIA_LOG", "warn")
        .args(["assets", "kit-check"])
        .arg(root.join(folder))
        .arg("--project")
        .arg(root.join("project"))
        .args(extra)
        .output()
        .expect("run")
}

fn json_of(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "stdout is not JSON ({e}): {}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

#[test]
fn the_exit_status_follows_the_rows() {
    let root = regia_test_utils::unique_temp_dir("cli-kit-check");
    project(&root);
    std::fs::write(root.join("kit/good.png"), png(16)).expect("good");
    let out = kit_check(&root, "kit", &["--json", "--strict"]);
    assert_eq!(out.status.code(), Some(0), "{}", json_of(&out));
    assert_eq!(json_of(&out)["clean"], true);

    std::fs::write(root.join("kit/large.png"), png(64)).expect("large");
    let out = kit_check(&root, "kit", &["--json"]);
    assert_eq!(out.status.code(), Some(0), "a broken budget is a warning");
    let report = json_of(&out);
    assert_eq!(
        report["assets"][1]["limits"],
        json!([{ "limit": "texture_size", "value": 64, "max": 32 }])
    );
    assert_eq!(kit_check(&root, "kit", &["--strict"]).status.code(), Some(1));

    std::fs::write(root.join("kit/broken.png"), b"not a picture").expect("broken");
    let out = kit_check(&root, "kit", &["--json"]);
    assert_eq!(out.status.code(), Some(1));
    let report = json_of(&out);
    assert_eq!(report["ok"], false);
    assert_eq!(report["totals"]["errors"], 1);

    let text = String::from_utf8(kit_check(&root, "kit", &[]).stdout).expect("utf-8");
    assert!(text.contains("over budget: texture_size 64 (max 32)"), "{text}");
    assert!(text.contains("3 file(s): 1 ok, 1 warning, 1 error"), "{text}");

    let out = kit_check(&root, "kit", &["--dry-run", "--json"]);
    assert_eq!(out.status.code(), Some(0), "a dry run imports nothing");
    assert_eq!(json_of(&out)["dry_run"], true);
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn an_empty_and_a_missing_folder_exit_2_with_their_code() {
    let root = regia_test_utils::unique_temp_dir("cli-kit-check-errors");
    project(&root);
    for (folder, code) in [("kit", "kit_folder_empty"), ("none", "kit_folder_missing")] {
        let out = kit_check(&root, folder, &["--json"]);
        assert_eq!(out.status.code(), Some(2), "{folder}");
        let answer = json_of(&out);
        assert_eq!(
            (&answer["ok"], &answer["error"]["code"]),
            (&json!(false), &json!(code))
        );
        assert!(String::from_utf8_lossy(&out.stderr).contains(code));
    }
    std::fs::remove_dir_all(root).expect("cleanup");
}
