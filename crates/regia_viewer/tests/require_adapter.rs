// SPDX-License-Identifier: MPL-2.0
//! `REGIA_REQUIRE_ADAPTER` in `regia_viewer` (KI-TD-017, ADR-12191): `regia_viewer`'s own device
//! creation honors `REGIA_REQUIRE_ADAPTER` (plus its legacy env-var spelling) and fails when a card
//! is requested (`REGIA_REQUIRE_ADAPTER=1`) but the adapter falls back to a CPU/lavapipe driver.

#[cfg(target_os = "linux")]
use std::process::{Command, Output};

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
        "child_opens_viewer_headless_device",
        "--test-threads=1",
    ]);
    command
        .env_remove("REGIA_REQUIRE_ADAPTER")
        .env_remove("FERRITE_REQUIRE_ADAPTER") // rename-keep
        .env_remove("REGIA_VIEWER_REQUIRE_ADAPTER")
        .env_remove("REGIA_GPU_NAME")
        .env_remove("FERRITE_GPU_NAME") // rename-keep
        .env("VK_ICD_FILENAMES", icd)
        .env("VK_DRIVER_FILES", icd)
        .env("VK_LOADER_DRIVERS_SELECT", "*lvp*");
    for (key, value) in extra {
        command.env(key, value);
    }
    command.output().expect("run child")
}

#[cfg(target_os = "linux")]
fn text(out: &Output) -> String {
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[cfg(target_os = "linux")]
#[test]
fn regia_viewer_honors_regia_require_adapter_and_rejects_lavapipe_fallback() {
    let Some(icd) = lavapipe_icd_path() else {
        eprintln!("skipped: no lavapipe ICD file under /usr/share/vulkan/icd.d");
        return;
    };
    let off = child_lavapipe(&icd, &[]);
    assert!(
        off.status.success(),
        "without REGIA_REQUIRE_ADAPTER regia_viewer opens lavapipe:\n{}",
        text(&off)
    );
    let allow_any = child_lavapipe(&icd, &[("REGIA_REQUIRE_ADAPTER", "any")]);
    assert!(
        allow_any.status.success(),
        "with REGIA_REQUIRE_ADAPTER=any regia_viewer allows lavapipe:\n{}",
        text(&allow_any)
    );
    let fail = child_lavapipe(&icd, &[("REGIA_REQUIRE_ADAPTER", "1")]);
    let log = text(&fail);
    assert!(
        !fail.status.success(),
        "with ICD forced to lavapipe and REGIA_REQUIRE_ADAPTER=1 regia_viewer must fail:\n{log}"
    );
    assert!(
        log.contains("REGIA_REQUIRE_ADAPTER") && log.to_ascii_lowercase().contains("cpu"),
        "failure must name REGIA_REQUIRE_ADAPTER and the CPU/lavapipe fallback:\n{log}"
    );
}

#[test]
#[ignore = "run by regia_viewer_honors_regia_require_adapter_and_rejects_lavapipe_fallback"]
fn child_opens_viewer_headless_device() {
    let (adapter, _device, _queue) =
        regia_viewer::gpu::headless_device().expect("lavapipe viewer headless device");
    eprintln!(
        "viewer opened adapter: {} ({:?})",
        adapter.get_info().name,
        adapter.get_info().device_type
    );
}
