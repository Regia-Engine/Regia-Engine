// SPDX-License-Identifier: MPL-2.0
//! A check that could not run is `incomplete` in the text report, the JSON and the outcome, and is
//! never shown as passed (ADR-16774).

use super::*;

/// A Linux machine on which every check of `--platform linux` passes.
fn healthy() -> Fake {
    let mut fake = Fake::new(
        "linux",
        &[
            ("rustc --version", "rustc 1.99.0"),
            ("cargo --version", "cargo 1.99.0"),
            ("rustup --version", "rustup 1.29.0"),
            ("vulkaninfo --summary", "deviceName = NVIDIA GeForce RTX 4070\n"),
            ("spirv-val --version", "SPIRV-Tools v2025.4"),
        ],
    )
    .with_gpus(vec![rtx_4070()], Some(0))
    .var("WAYLAND_DISPLAY", "wayland-1");
    fake.free = Some(200 * GIB);
    fake
}

/// The status label and the fix of the row `code`.
fn row(checks: &[Check], code: &str) -> (&'static str, bool) {
    let found = checks
        .iter()
        .find(|c| c.code == code)
        .unwrap_or_else(|| panic!("no {code} row: {checks:?}"));
    (found.status.label(), found.fix.is_some())
}

#[test]
fn a_machine_that_answers_every_check_passes() {
    let (checks, json, text) = report_of(&healthy(), &json_args(Some("linux")));
    assert_eq!(json["ok"], true, "{json:#}");
    assert_eq!(json["incomplete"], json!([]), "{json:#}");
    assert!(text.contains("All checks passed (0 warning(s))."), "{text}");
    assert!(finish(&checks).is_ok());
}

#[test]
fn an_unreadable_fact_is_incomplete_in_text_json_and_outcome() {
    let mut fake = healthy();
    fake.facts.ram_total = None;
    fake.free = None;
    let args = json_args(Some("linux"));
    let (checks, json, text) = report_of(&fake, &args);
    assert_eq!(row(&checks, "ram_unreadable"), ("incomplete", true));
    assert_eq!(row(&checks, "disk_unreadable"), ("incomplete", true));

    assert_eq!(json["ok"], false, "{json:#}");
    assert_eq!(json["failed"], json!([]), "{json:#}");
    assert_eq!(json["incomplete"], json!(["ram_unreadable", "disk_unreadable"]));

    assert!(text.contains("  ???? memory: "), "{text}");
    assert!(!text.contains("All checks passed"), "{text}");
    assert!(text.contains("2 check(s) could not run"), "{text}");

    let error = finish(&checks).expect_err("a check that could not run is not a pass");
    assert!(error.to_string().contains("ram_unreadable"), "{error}");
    assert!(run_with(&args, &fake, stub_gpu).is_err());
}

#[test]
fn a_missing_probe_tool_is_incomplete() {
    // A driver manifest without vulkaninfo: whether a device answers is not known.
    let mut fake = healthy();
    fake.tools.remove("vulkaninfo --summary");
    fake.dirs.push(PathBuf::from("/usr/share/vulkan/icd.d"));
    let (checks, json, text) = report_of(&fake, &json_args(Some("linux")));
    assert_eq!(row(&checks, "vulkaninfo_missing"), ("incomplete", true));
    assert_eq!(json["incomplete"], json!(["vulkaninfo_missing"]), "{json:#}");
    assert!(!text.contains("All checks passed"), "{text}");
    // The tool is optional and the host section lists the adapters itself, so this row alone does
    // not decide the outcome.
    assert_eq!(json["ok"], true, "{json:#}");
    assert!(finish(&checks).is_ok());

    // No rustup: the installed targets cannot be listed.
    let target = rustup_target(
        "windows",
        &Fake::new("linux", &[]),
        "x86_64-pc-windows-msvc",
        "windows_target_missing",
    );
    assert_eq!(
        row(std::slice::from_ref(&target), "rustup_missing"),
        ("incomplete", true)
    );
}

#[test]
fn a_platform_this_host_cannot_check_is_incomplete() {
    let mut fake = healthy();
    fake.os = "linux";
    for (platform, code) in [("macos", "macos_needs_mac"), ("ios", "ios_needs_macos")] {
        let (checks, json, text) = report_of(&fake, &json_args(Some(platform)));
        assert_eq!(row(&checks, code), ("incomplete", true));
        assert_eq!(json["incomplete"], json!([code]), "{json:#}");
        assert!(!text.contains("All checks passed"), "{text}");
        assert!(finish(&checks).is_err());
    }
}

#[test]
fn an_unknown_macos_version_is_incomplete() {
    for version in ["", "macOS", "macOS beta"] {
        let mut fake = Fake::new("macos", &[]);
        fake.facts.arch = "aarch64".into();
        fake.facts.os_version = version.into();
        assert_eq!(
            row(&host_checks(&fake), "os_version_unknown"),
            ("incomplete", true),
            "{version:?}"
        );
    }
}

#[test]
fn the_ray_tracing_probe_without_an_adapter_is_incomplete() {
    let checks = ray_tracing_checks(&[]);
    assert_eq!(row(&checks, "ray_tracing_no_adapter"), ("incomplete", true));
}

#[test]
fn a_mac_whose_tools_do_not_answer_has_incomplete_ios_rows() {
    let bare = Fake::new("macos", &[]).var("HOME", "/Users/jane");
    let checks = ios::check_ios(&bare, None, 0);
    for code in [
        "ios_runtime_missing",
        "ios_identity_missing",
        "ios_devicectl_failed",
    ] {
        assert_eq!(row(&checks, code), ("incomplete", true), "{code}");
    }
}

#[test]
fn a_failure_outranks_an_incomplete_check() {
    let mut fake = healthy();
    fake.tools.remove("rustc --version");
    fake.facts.ram_total = None;
    let (checks, json, text) = report_of(&fake, &json_args(Some("linux")));
    assert_eq!(json["failed"], json!(["rustc_missing"]));
    assert_eq!(json["incomplete"], json!(["ram_unreadable"]));
    assert!(
        text.contains("1 check(s) failed, 1 could not run, 0 warning(s)."),
        "{text}"
    );
    let error = finish(&checks).expect_err("a failed check");
    assert!(
        error
            .to_string()
            .contains("1 doctor check(s) failed: rustc_missing"),
        "{error}"
    );
}

/// Without `--platform` the Android section is a courtesy: its incomplete rows keep their status and
/// do not decide the outcome, as its failures do not.
#[test]
fn a_courtesy_android_row_stays_incomplete_without_deciding_the_outcome() {
    let mut fake = healthy();
    // The rust section still warns about rustup; the Android targets cannot be listed without it.
    fake.tools.remove("rustup --version");
    let (checks, json, text) = report_of(&fake, &json_args(None));
    let android: Vec<&Check> = checks
        .iter()
        .filter(|c| c.section == "android" && c.status.label() == "incomplete")
        .collect();
    assert!(!android.is_empty(), "{checks:?}");
    let rows = json["checks"].as_array().expect("rows");
    assert!(
        rows.iter()
            .filter(|r| r["status"] == "incomplete")
            .all(|r| r["section"] == "android" && r["required"] == false),
        "{json:#}"
    );
    assert_eq!(json["ok"], true, "{json:#}");
    assert!(
        json["incomplete"]
            .as_array()
            .is_some_and(|codes| codes.len() == android.len()),
        "{json:#}"
    );
    assert!(!text.contains("All checks passed"), "{text}");
    assert!(finish(&checks).is_ok());

    // Asked for by name, the same row decides.
    let (checks, json, _) = report_of(&fake, &json_args(Some("android")));
    assert_eq!(json["ok"], false);
    assert!(finish(&checks).is_err());
}
