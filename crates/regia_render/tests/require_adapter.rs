// SPDX-License-Identifier: MPL-2.0
//! `REGIA_REQUIRE_ADAPTER` (ADR-7613): a GPU test that skips when no device opens
//! (`let Ok(device) = RenderDevice::headless() else { return }`) counts as passed. On a card run that
//! lost its card, every later test then passed unseen (one binary after about 18 device
//! creations). With the flag set, the device creation panics, so the skip fails the test.
//!
//! The variables are process-wide, so the parent re-runs this binary's ignored child with a strict
//! selection that names no adapter (the card-loss case: `GPU selection failed`), once without and
//! once with the flag, and reads the child's exit status.

use std::process::{Command, Output};

/// Runs the ignored child with a strict selection of a GPU that does not exist, plus `extra`.
fn child(extra: &[(&str, &str)]) -> Output {
    let exe = std::env::current_exe().expect("test binary");
    let mut command = Command::new(exe);
    command.args([
        "--ignored",
        "--exact",
        "child_skips_without_a_device",
        "--test-threads=1",
    ]);
    for suffix in ["INDEX", "NAME", "PCI", "UUID", "STRICT"] {
        command
            .env_remove(format!("REGIA_GPU_{suffix}"))
            .env_remove(format!("FERRITE_GPU_{suffix}"));
    }
    command
        .env_remove("REGIA_REQUIRE_ADAPTER")
        .env_remove("FERRITE_REQUIRE_ADAPTER")
        .env("REGIA_GPU_NAME", "no such gpu anywhere")
        .env("REGIA_GPU_STRICT", "1");
    for (key, value) in extra {
        command.env(key, value);
    }
    command.output().expect("run child")
}

fn text(out: &Output) -> String {
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// Without the flag the child's skip passes (the old, silent behavior); with it the same child
/// fails and names the flag.
#[test]
fn a_skipped_device_fails_the_test_when_the_run_requires_an_adapter() {
    let quiet = child(&[]);
    assert!(
        quiet.status.success(),
        "without REGIA_REQUIRE_ADAPTER the skip passes:\n{}",
        text(&quiet)
    );
    for value in ["0", ""] {
        let off = child(&[("REGIA_REQUIRE_ADAPTER", value)]);
        assert!(
            off.status.success(),
            "REGIA_REQUIRE_ADAPTER={value:?} leaves the guard off:\n{}",
            text(&off)
        );
    }
    let loud = child(&[("REGIA_REQUIRE_ADAPTER", "1")]);
    let log = text(&loud);
    assert!(
        !loud.status.success(),
        "with REGIA_REQUIRE_ADAPTER=1 a skipped device must fail the test:\n{log}"
    );
    assert!(
        log.contains("REGIA_REQUIRE_ADAPTER is set") && log.contains("no such gpu"),
        "the failure names the flag and the refused selection:\n{log}"
    );
}

/// The skip pattern GPU tests use; run only by the parent above with the variables set.
#[test]
#[ignore = "run by a_skipped_device_fails_the_test_when_the_run_requires_an_adapter"]
fn child_skips_without_a_device() {
    if regia_core::brand::env_var_os("REGIA_GPU_STRICT").is_none() {
        return;
    }
    let Ok(device) = regia_render::RenderDevice::headless() else {
        eprintln!("skipping: no GPU device");
        return;
    };
    panic!(
        "a strict selection of a GPU that does not exist came up on {:?}",
        device.adapter.get_info().name
    );
}

#[cfg(target_os = "linux")]
fn lavapipe_icd_path() -> Option<std::path::PathBuf> {
    [
        "/usr/share/vulkan/icd.d/lvp_icd.json",
        "/usr/share/vulkan/icd.d/lvp_icd.x86_64.json",
        "/usr/share/vulkan/icd.d/lvp_icd.aarch64.json",
    ]
    .into_iter()
    .map(std::path::PathBuf::from)
    .find(|p| p.is_file())
}

#[cfg(target_os = "linux")]
fn child_lavapipe(icd: &std::path::Path, extra: &[(&str, &str)]) -> Output {
    let exe = std::env::current_exe().expect("test binary");
    let mut command = Command::new(exe);
    command.args([
        "--ignored",
        "--exact",
        "child_opens_headless_device",
        "--test-threads=1",
    ]);
    for suffix in ["INDEX", "NAME", "PCI", "UUID", "STRICT"] {
        command
            .env_remove(format!("REGIA_GPU_{suffix}"))
            .env_remove(format!("FERRITE_GPU_{suffix}"));
    }
    command
        .env_remove("REGIA_REQUIRE_ADAPTER")
        .env_remove("FERRITE_REQUIRE_ADAPTER")
        .env("VK_ICD_FILENAMES", icd)
        .env("VK_DRIVER_FILES", icd)
        .env("VK_LOADER_DRIVERS_SELECT", "*lvp*");
    for (key, value) in extra {
        command.env(key, value);
    }
    command.output().expect("run child")
}

/// KI-TD-017 (ADR-12191): forcing the Vulkan ICD to lavapipe while `REGIA_REQUIRE_ADAPTER=1`
/// asks for a hardware card must fail the run instead of silently passing on software fallback.
/// `REGIA_REQUIRE_ADAPTER=any` (or unset / `0`) still allows lavapipe.
#[cfg(target_os = "linux")]
#[test]
fn lavapipe_fallback_fails_when_hardware_adapter_is_required() {
    let Some(icd) = lavapipe_icd_path() else {
        eprintln!("skipped: no lavapipe ICD file under /usr/share/vulkan/icd.d");
        return;
    };
    let off = child_lavapipe(&icd, &[]);
    assert!(
        off.status.success(),
        "without REGIA_REQUIRE_ADAPTER lavapipe opens normally:\n{}",
        text(&off)
    );
    let allow_any = child_lavapipe(&icd, &[("REGIA_REQUIRE_ADAPTER", "any")]);
    assert!(
        allow_any.status.success(),
        "with REGIA_REQUIRE_ADAPTER=any lavapipe is allowed:\n{}",
        text(&allow_any)
    );
    let fail = child_lavapipe(&icd, &[("REGIA_REQUIRE_ADAPTER", "1")]);
    let log = text(&fail);
    assert!(
        !fail.status.success(),
        "with ICD forced to lavapipe and REGIA_REQUIRE_ADAPTER=1 device creation must fail:\n{log}"
    );
    assert!(
        log.contains("REGIA_REQUIRE_ADAPTER") && log.to_ascii_lowercase().contains("cpu"),
        "failure must name REGIA_REQUIRE_ADAPTER and the CPU/lavapipe fallback:\n{log}"
    );
}

#[test]
#[ignore = "run by lavapipe_fallback_fails_when_hardware_adapter_is_required"]
fn child_opens_headless_device() {
    let device = regia_render::RenderDevice::headless().expect("lavapipe headless device");
    eprintln!(
        "opened adapter: {} ({:?})",
        device.adapter.get_info().name,
        device.adapter.get_info().device_type
    );
}
