// SPDX-License-Identifier: MPL-2.0
//! Terminal seat controls and manifest upgrades.
use std::process::Command;

fn project() -> std::path::PathBuf {
    let root = regia_test_utils::unique_temp_dir("seat-cli");
    std::fs::create_dir_all(&root).expect("project");
    std::fs::write(root.join("Regia.toml"), "[project]\nname = \"Seat\"\n").expect("manifest");
    root
}

#[test]
fn seat_cli_can_raise() {
    let root = project();
    let manifest = "# My game\n[project]\nname = \"Seat\" # menu title\n";
    std::fs::write(root.join("Regia.toml"), manifest).expect("manifest");
    for seat in ["off", "drive", "assist"] {
        let result = Command::new(env!("CARGO_BIN_EXE_regia"))
            .args(["project", "seat", seat, "--project"])
            .arg(&root)
            .output()
            .expect("CLI");
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let text = std::fs::read_to_string(root.join("Regia.toml")).expect("manifest");
        assert!(text.starts_with(manifest), "only the seat changes: {text}");
        let table: toml::Value = toml::from_str(&text).expect("TOML");
        assert_eq!(table["agent"]["seat"].as_str(), Some(seat));
    }
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn upgrade_project_adds_seat_and_gameplay_idempotently() {
    let root = project();
    let run = || {
        let result = Command::new(env!("CARGO_BIN_EXE_regia"))
            .args(["upgrade-project", "--project"])
            .arg(&root)
            .arg("--write")
            .output()
            .expect("CLI");
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        std::fs::read_to_string(root.join("Regia.toml")).expect("manifest")
    };
    let text = run();
    let table: toml::Value = toml::from_str(&text).expect("TOML");
    assert_eq!(table["agent"]["seat"].as_str(), Some("assist"));
    assert_eq!(table["project"]["gameplay"].as_str(), Some("rust"));
    assert_eq!(run(), text);
    std::fs::remove_dir_all(root).expect("cleanup");
}
