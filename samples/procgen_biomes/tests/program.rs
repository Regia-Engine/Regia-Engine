// SPDX-License-Identifier: MIT-0
//! The sample's own program runs its headless script to the end and writes its picture.

use std::process::Command;

use regia_test_utils::unique_temp_dir;

#[test]
fn the_headless_program_runs_its_script_to_the_end() {
    let out = unique_temp_dir("procgen-biomes-program");
    let run = Command::new(env!("CARGO_BIN_EXE_procgen_biomes"))
        .arg("--out")
        .arg(&out)
        .output()
        .expect("start the sample program");
    let said = String::from_utf8_lossy(&run.stderr);
    if !run.status.success() && said.contains("no render device") {
        return; // no Vulkan device at all
    }
    assert!(run.status.success(), "{said}");
    assert!(
        out.join("overview.png").is_file(),
        "no picture in {}",
        out.display()
    );
    let _ = std::fs::remove_dir_all(&out);
}
