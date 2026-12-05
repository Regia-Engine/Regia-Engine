// SPDX-License-Identifier: MIT-0
//! Windowed cold-start acceptance for the CPU splash and swapchain handoff.

use std::process::Command;

#[test]
#[ignore = "requires a visible X11, Wayland or Windows desktop"]
fn native_splash_precedes_instance_and_swapchain() {
    let root = regia_test_utils::TempDir::new("native-splash");
    let output = Command::new(env!("CARGO_BIN_EXE_boot_probe"))
        .current_dir(root.path())
        .env("REGIA_AGENT_DIR", root.join("agent"))
        .env("XDG_CACHE_HOME", root.join("cache"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("MESA_SHADER_CACHE_DIR", root.join("mesa"))
        .env("__GL_SHADER_DISK_CACHE_PATH", root.join("driver"))
        .env("REGIA_AUDIO", "off")
        .env("REGIA_PIPELINE_CACHE_DIR", root.path().join("pipelines"))
        .args(["--exit", "--exit-on-first-present", "--profile", "low"])
        .output()
        .expect("launch the windowed probe");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let report = stdout
        .lines()
        .find_map(|line| line.strip_prefix("BOOT_PROBE "))
        .unwrap_or_else(|| {
            panic!(
                "probe report missing: {stdout}\n{}",
                String::from_utf8_lossy(&output.stderr)
            )
        });
    let report: serde_json::Value = serde_json::from_str(report).expect("probe JSON");
    let marks = report["marks"].as_array().expect("boot marks");
    eprintln!("cold cache={} marks={marks:?}", report["cache"]["load"]);
    assert_eq!(report["cache"]["load"], "Missing");
    let names: Vec<_> = marks.iter().filter_map(|row| row["mark"].as_str()).collect();
    let order = [
        "resumed",
        "native_splash_present",
        "instance_start",
        "instance",
        "device",
        "surface",
        "first_present",
    ];
    let mut observed = names.iter().copied();
    for mark in order {
        assert!(
            observed.any(|name| name == mark),
            "missing or late {mark} in {names:?}"
        );
    }
    assert!(output.status.success(), "probe exit: {}", output.status);
}
