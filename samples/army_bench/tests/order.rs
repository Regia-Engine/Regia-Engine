// SPDX-License-Identifier: MIT-0
//! `--check-order` across worker settings on a short contract battle.

use std::process::Command;

#[test]
fn every_exercised_service_keeps_its_order() {
    let dir = std::env::temp_dir().join(format!("army-bench-order-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let base = dir.join("digest");
    let output = Command::new(env!("CARGO_BIN_EXE_army_bench"))
        .args([
            "--headless",
            "--contract",
            "army200",
            "--units",
            "48",
            "--warmup",
            "30",
            "--ticks",
            "60",
        ])
        .arg("--check-order")
        .arg("--digest")
        .arg(&base)
        .output()
        .expect("army_bench starts");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(output.status.success(), "stdout:\n{stdout}\nstderr:\n{stderr}");
    for service in [
        "scheduler",
        "spatial",
        "collision",
        "lua",
        "transforms",
        "audio",
        "effects",
        "snapshot",
    ] {
        let line = stdout
            .lines()
            .find(|l| l.starts_with("  ") && l.trim_start().starts_with(service))
            .unwrap_or_else(|| panic!("no {service} row:\n{stdout}"));
        assert!(line.contains("PASS"), "{line}\n{stdout}");
    }
    assert!(!stdout.contains("FAIL"), "{stdout}");
}

#[test]
fn multi_vm_parallel_lua_keeps_its_order() {
    let dir = regia_test_utils::unique_temp_dir("army_bench_order_lua_par");
    let base = dir.join("digest");
    let output = Command::new(env!("CARGO_BIN_EXE_army_bench"))
        .args([
            "--headless",
            "--contract",
            "army200",
            "--units",
            "48",
            "--lua-vms",
            "4",
            "--lua-parallel",
            "--warmup",
            "20",
            "--ticks",
            "40",
        ])
        .arg("--check-order")
        .arg("--digest")
        .arg(&base)
        .output()
        .expect("army_bench starts");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(output.status.success(), "stdout:\n{stdout}\nstderr:\n{stderr}");
    for service in ["scheduler", "lua"] {
        let line = stdout
            .lines()
            .find(|l| l.starts_with("  ") && l.trim_start().starts_with(service))
            .unwrap_or_else(|| panic!("no {service} row:\n{stdout}"));
        assert!(line.contains("PASS"), "{line}\n{stdout}");
    }
    assert!(!stdout.contains("FAIL"), "{stdout}");
}
