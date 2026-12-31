// SPDX-License-Identifier: MPL-2.0
//! The one-object `--json` mode of `regia cook`, `regia package` and `regia run` through the real
//! binary (`docs/specs/21-tooling-and-packaging.md` § 1, ADR-7217): stdout is exactly one compact
//! JSON object on one line (`ok`, and for package and run the `artifact` path), every other line
//! goes to stderr, and a failure still prints one object with `ok: false` and an `error` code.

use std::path::Path;
use std::process::{Command, Output};

use image::ImageEncoder;

fn regia(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_regia"))
        .args(args)
        .env("REGIA_LOG", "warn")
        .output()
        .expect("run regia")
}

/// Stdout as exactly one JSON object on one line.
fn one_object(out: &Output) -> serde_json::Value {
    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = stdout.lines().filter(|l| !l.trim().is_empty()).collect();
    assert_eq!(
        lines.len(),
        1,
        "stdout must be one line, got {lines:?}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let value: serde_json::Value = serde_json::from_str(lines[0]).unwrap_or_else(|e| {
        panic!(
            "stdout is not JSON ({e}): {stdout}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stderr)
        )
    });
    assert!(value.is_object(), "{value}");
    value
}

fn png() -> Vec<u8> {
    let pixels: Vec<u8> = (0..32 * 32)
        .flat_map(|i| [i as u8, 90, 255 - i as u8, 255])
        .collect();
    let mut out = Vec::new();
    image::codecs::png::PngEncoder::new(&mut out)
        .write_image(&pixels, 32, 32, image::ExtendedColorType::Rgba8)
        .expect("png");
    out
}

fn project(name: &str, cook_table: &str) -> std::path::PathBuf {
    let dir = regia_test_utils::unique_temp_dir(name);
    std::fs::create_dir_all(dir.join("assets")).expect("assets");
    std::fs::write(dir.join("assets/wall_albedo.png"), png()).expect("png");
    std::fs::write(
        dir.join("Regia.toml"),
        format!("[project]\nname = \"Json\"\nid = \"com.example.json\"\n{cook_table}"),
    )
    .expect("manifest");
    dir
}

fn path_str(dir: &Path) -> &str {
    dir.to_str().expect("utf-8 temp path")
}

#[test]
fn plain_cook_json_prints_one_object_naming_the_paks() {
    let dir = project("json-cli-cook", "[cook]\ntexture_quality = \"draft\"\n");
    let out = regia(&[
        "cook",
        "--project",
        path_str(&dir),
        "--platform",
        "linux",
        "--quality",
        "fast",
        "--json",
    ]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let value = one_object(&out);
    assert_eq!(value["ok"], true, "{value}");
    assert_eq!(value["platform"], "linux");
    assert_eq!(value["quality"], "fast");
    assert_eq!(value["texture_quality"], "draft");
    let pak_dir = value["pak_dir"].as_str().expect("pak_dir");
    assert!(Path::new(pak_dir).is_dir(), "{pak_dir}");
    let paks = value["paks"].as_array().expect("paks");
    assert!(!paks.is_empty(), "{value}");
    for pak in paks {
        assert!(Path::new(pak.as_str().expect("path")).is_file(), "{pak}");
    }
    assert!(value["cooked"].as_u64().is_some_and(|n| n >= 1), "{value}");
    // The human summary still goes out, on stderr.
    assert!(String::from_utf8_lossy(&out.stderr).contains("cook:"));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_failed_cook_json_prints_one_failure_object() {
    let dir = project("json-cli-cook-bad", "");
    let out = regia(&[
        "cook",
        "--project",
        path_str(&dir),
        "--platform",
        "linux",
        "--quality",
        "best",
        "--json",
    ]);
    assert!(!out.status.success());
    let value = one_object(&out);
    assert_eq!(value["ok"], false, "{value}");
    assert_eq!(value["error"]["code"], "cook_failed");
    assert!(
        value["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("--quality")),
        "{value}"
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// `--dry-run` cooks and prints the size report without building a game: with `--json` the report
/// goes to stderr and the object names the would-be package directory as `artifact`.
#[test]
fn package_dry_run_json_prints_one_object_with_the_artifact() {
    let dir = project("json-cli-package-dry", "");
    let out = regia(&[
        "package",
        "--platform",
        "linux",
        "--project",
        path_str(&dir),
        "--dry-run",
        "--json",
    ]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let value = one_object(&out);
    assert_eq!(value["ok"], true, "{value}");
    assert_eq!(value["platform"], "linux");
    assert_eq!(value["profile"], "dev");
    assert_eq!(value["dry_run"], true);
    let artifact = value["artifact"].as_str().expect("artifact");
    assert!(Path::new(artifact).is_absolute(), "{artifact}");
    assert!(artifact.ends_with("linux"), "{artifact}");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn package_json_outside_a_project_prints_one_failure_object() {
    let dir = regia_test_utils::unique_temp_dir("json-cli-package-none");
    let out = regia(&[
        "package",
        "--platform",
        "linux",
        "--project",
        path_str(&dir),
        "--json",
    ]);
    assert!(!out.status.success());
    let value = one_object(&out);
    assert_eq!(value["ok"], false, "{value}");
    // Package hygiene validates the manifest before general project loading (ADR-8062).
    // The failure retains its specific code and only the fixed, privacy-safe field name.
    assert_eq!(value["error"]["code"], "package_hygiene_io");
    assert_eq!(value["error"]["message"], "Regia.toml");
    assert!(value["error"]["location_id"].is_null());
    assert!(value["hygiene"].is_null());
    assert!(String::from_utf8_lossy(&out.stderr).contains("error:"));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn run_json_outside_a_project_prints_one_failure_object() {
    let dir = regia_test_utils::unique_temp_dir("json-cli-run-none");
    let out = regia(&["run", "--project", path_str(&dir), "--json"]);
    assert!(!out.status.success());
    let value = one_object(&out);
    assert_eq!(value["ok"], false, "{value}");
    assert_eq!(value["error"]["code"], "run_failed");
    assert!(
        value["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("not a Regia Engine project")),
        "{value}"
    );
    let _ = std::fs::remove_dir_all(dir);
}

fn write_parity_still(path: &Path, edit: Option<(u32, u32)>) {
    let mut img = image::RgbaImage::from_fn(8, 6, |x, y| {
        image::Rgba([(x * 30) as u8, (y * 40) as u8, 128, 255])
    });
    if let Some((x, y)) = edit {
        let px = img.get_pixel_mut(x, y);
        px.0[2] = px.0[2].wrapping_add(1);
    }
    img.save(path).expect("save parity still");
}

#[test]
fn package_parity_stills_and_traces_json_prints_one_object_with_worse_verdict() {
    let dir = regia_test_utils::unique_temp_dir("json-cli-parity-combined");
    let dev = dir.join("dev");
    let pkg = dir.join("pkg");
    std::fs::create_dir_all(dev.join("assets")).expect("dev assets");
    std::fs::create_dir_all(pkg.join("assets")).expect("pkg assets");
    std::fs::write(dev.join("assets/ok.txt"), b"ok").expect("dev file");
    std::fs::write(pkg.join("assets/ok.txt"), b"ok").expect("pkg file");
    let dev_trace = dir.join("dev.trace");
    let pkg_trace = dir.join("pkg.trace");
    std::fs::write(&dev_trace, format!("ok open {}/assets/ok.txt\n", dev.display())).expect("dev trace");
    std::fs::write(&pkg_trace, format!("ok open {}/assets/ok.txt\n", pkg.display())).expect("pkg trace");
    let dev_still = dir.join("dev.png");
    let pkg_still = dir.join("pkg.png");
    write_parity_still(&dev_still, None);
    write_parity_still(&pkg_still, Some((5, 3)));

    // Differing still beside a clean trace pair: one JSON object with ok=false and exit_code=1.
    let out = regia(&[
        "package",
        "parity",
        "--dev-still",
        path_str(&dev_still),
        "--package-still",
        path_str(&pkg_still),
        "--dev-trace",
        path_str(&dev_trace),
        "--dev-root",
        path_str(&dev),
        "--package-trace",
        path_str(&pkg_trace),
        "--package-root",
        path_str(&pkg),
        "--json",
    ]);
    assert_eq!(
        out.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let value: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|err| panic!("combined parity --json must print one JSON object ({err}):\n{stdout}"));
    assert!(value.is_object(), "{value}");
    assert_eq!(value["ok"], false, "{value}");
    assert_eq!(value["exit_code"], 1, "{value}");
    assert_eq!(value["missing"], serde_json::json!([]), "{value}");
    let stills = value["stills"].as_array().expect("stills array");
    assert_eq!(stills.len(), 1, "{value}");
    assert_eq!(stills[0]["ok"], false, "{value}");
    assert_eq!(stills[0]["code"], "parity_pixel_mismatch", "{value}");
    assert_eq!(stills[0]["differing_pixels"], 1, "{value}");
    assert_eq!(stills[0]["first"], serde_json::json!([5, 3]), "{value}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("parity_pixel_mismatch"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Identical stills beside a clean trace pair: one JSON object with ok=true and exit_code=0.
    write_parity_still(&pkg_still, None);
    let clean = regia(&[
        "package",
        "parity",
        "--dev-still",
        path_str(&dev_still),
        "--package-still",
        path_str(&pkg_still),
        "--dev-trace",
        path_str(&dev_trace),
        "--dev-root",
        path_str(&dev),
        "--package-trace",
        path_str(&pkg_trace),
        "--package-root",
        path_str(&pkg),
        "--json",
    ]);
    assert_eq!(
        clean.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&clean.stderr)
    );
    let clean_stdout = String::from_utf8_lossy(&clean.stdout);
    let clean_value: serde_json::Value = serde_json::from_str(&clean_stdout).unwrap_or_else(|err| {
        panic!("clean combined parity --json must print one JSON object ({err}):\n{clean_stdout}")
    });
    assert_eq!(clean_value["ok"], true, "{clean_value}");
    assert_eq!(clean_value["exit_code"], 0, "{clean_value}");
    assert_eq!(clean_value["stills"][0]["ok"], true, "{clean_value}");

    // Identical stills beside a failing trace pair: one JSON object with ok=false and exit_code=1.
    std::fs::write(&pkg_trace, b"").expect("empty pkg trace");
    let trace_fail = regia(&[
        "package",
        "parity",
        "--dev-still",
        path_str(&dev_still),
        "--package-still",
        path_str(&pkg_still),
        "--dev-trace",
        path_str(&dev_trace),
        "--dev-root",
        path_str(&dev),
        "--package-trace",
        path_str(&pkg_trace),
        "--package-root",
        path_str(&pkg),
        "--json",
    ]);
    assert_eq!(
        trace_fail.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&trace_fail.stderr)
    );
    let trace_fail_stdout = String::from_utf8_lossy(&trace_fail.stdout);
    let trace_fail_value: serde_json::Value =
        serde_json::from_str(&trace_fail_stdout).unwrap_or_else(|err| {
            panic!(
                "trace-failing combined parity --json must print one JSON object ({err}):\n\
                 {trace_fail_stdout}"
            )
        });
    assert_eq!(trace_fail_value["ok"], false, "{trace_fail_value}");
    assert_eq!(trace_fail_value["exit_code"], 1, "{trace_fail_value}");
    assert_eq!(trace_fail_value["stills"][0]["ok"], true, "{trace_fail_value}");
    assert_eq!(
        trace_fail_value["missing"],
        serde_json::json!(["assets/ok.txt"]),
        "{trace_fail_value}"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn package_parity_unpaired_stills_exits_2_with_parity_still_unreadable() {
    let dir = regia_test_utils::unique_temp_dir("json-cli-parity-unpaired");
    let dev_still = dir.join("dev.png");
    let pkg_still = dir.join("pkg.png");
    write_parity_still(&dev_still, None);
    write_parity_still(&pkg_still, None);

    let one_side = regia(&["package", "parity", "--dev-still", path_str(&dev_still)]);
    assert_eq!(one_side.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&one_side.stderr);
    assert!(
        stderr.contains("parity_still_unreadable"),
        "unpaired --dev-still must include parity_still_unreadable in stderr: {stderr}"
    );

    let uneven = regia(&[
        "package",
        "parity",
        "--dev-still",
        path_str(&dev_still),
        "--package-still",
        path_str(&pkg_still),
        "--package-still",
        path_str(&pkg_still),
    ]);
    assert_eq!(uneven.status.code(), Some(2));
    let uneven_stderr = String::from_utf8_lossy(&uneven.stderr);
    assert!(
        uneven_stderr.contains("parity_still_unreadable"),
        "uneven still counts must include parity_still_unreadable in stderr: {uneven_stderr}"
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// `regia loc dialogue-sheet import --json` keeps stdout for its one report; the recordings a row
/// names and the project lacks are warnings on stderr.
#[test]
fn a_sheet_import_with_missing_recordings_prints_one_object() {
    let project = regia_test_utils::unique_temp_dir("json_cli_sheet");
    for (path, text) in [
        ("Regia.toml", "[project]\nname = \"G\"\nid = \"com.test.game\"\n"),
        ("assets/localization/en/main.ftl", "dlg-intro-hello = Hello.\n"),
        ("assets/localization/fr/main.ftl", ""),
        (
            "assets/dialogue/intro.dialogue.ron",
            r#"(format_version: 1, name: "intro", lines: [
                (id: "hello", speaker: "ranger", variants: [(sound: "audio/hello.ogg")]),
            ])"#,
        ),
    ] {
        let path = project.join(path);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
        std::fs::write(path, text).expect("fixture");
    }
    let csv = project.join("sheet.csv");
    let out = regia(&[
        "loc",
        "dialogue-sheet",
        "export",
        "--project",
        path_str(&project),
        "--locale",
        "fr",
        "--csv",
        path_str(&csv),
    ]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let sheet = std::fs::read_to_string(&csv).expect("sheet");
    let mut rows = regia_asset::csv::parse(&sheet).expect("rows");
    let column = rows[0]
        .fields
        .iter()
        .position(|c| c == "recording")
        .expect("recording");
    rows[1].fields[column] = "assets/localized/fr/audio/none.ogg".into();
    std::fs::write(
        &csv,
        regia_asset::csv::to_string(&rows.into_iter().map(|r| r.fields).collect::<Vec<_>>()),
    )
    .expect("sheet");
    let out = regia(&[
        "loc",
        "dialogue-sheet",
        "import",
        "--project",
        path_str(&project),
        "--locale",
        "fr",
        "--csv",
        path_str(&csv),
        "--json",
    ]);
    one_object(&out);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("loc_sheet_missing_recording") && stderr.contains("none.ogg"),
        "{stderr}"
    );
    let _ = std::fs::remove_dir_all(&project);
}
