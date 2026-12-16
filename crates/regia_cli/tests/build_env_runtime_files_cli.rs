// SPDX-License-Identifier: MPL-2.0
//! `regia build-env` and `regia runtime-files` through the real binary, on a `partner-game`
//! fixture that builds with its own scripts (ADR-14831).

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// A game crate outside the engine workspace: its own `Cargo.toml` workspace and `Regia.toml`.
fn partner_game(tag: &str) -> PathBuf {
    let dir = regia_test_utils::unique_temp_dir(tag);
    std::fs::write(
        dir.join("Regia.toml"),
        "[project]\nname = \"Partner Game\"\nid = \"com.partner.game\"\nversion = \"0.3.0\"\n",
    )
    .expect("manifest");
    std::fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"partner-game\"\nversion = \"0.3.0\"\nedition = \"2024\"\n\n[workspace]\n",
    )
    .expect("cargo manifest");
    std::fs::create_dir_all(dir.join("src")).expect("src");
    std::fs::write(dir.join("src/main.rs"), "fn main() {}\n").expect("main");
    dir
}

/// The engine binary with no packaging opt-ins from the calling environment.
fn regia(project: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_regia"));
    command.current_dir(project);
    for name in [
        "REGIA_PACKAGE_DXC",
        "REGIA_DXC_DIR",
        "REGIA_PACKAGE_DLSS",
        "REGIA_PACKAGE_XESS",
        "STEAM_SDK_LOCATION",
        "CARGO_TARGET_DIR",
    ] {
        command.env_remove(name);
    }
    command
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// A minimal x86-64 PE image: the DOS stub, `PE\0\0` at 0x40 and the AMD64 machine type.
fn x64_pe(tag: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0u8; 0x40];
    bytes[..2].copy_from_slice(b"MZ");
    bytes[0x3c..0x40].copy_from_slice(&0x40u32.to_le_bytes());
    bytes.extend_from_slice(b"PE\0\0");
    bytes.extend_from_slice(&0x8664u16.to_le_bytes());
    bytes.extend_from_slice(tag);
    bytes
}

#[test]
fn build_env_prints_the_macos_shipping_lines() {
    let game = partner_game("build-env-cli-mac");
    let out = regia(&game)
        .args([
            "build-env",
            "--profile",
            "shipping",
            "--target",
            "aarch64-apple-darwin",
            "--format",
            "kv",
        ])
        .env("REGIA_GIT_HASH", "abc1234")
        .output()
        .expect("run regia build-env");
    let printed = text(&out);
    assert!(out.status.success(), "{printed}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        lines,
        [
            "REGIA_GIT_HASH=abc1234",
            "REGIA_BUILD_VERSION=0.3.0",
            "REGIA_BUILD_PROFILE=shipping",
            "MACOSX_DEPLOYMENT_TARGET=13.0",
        ],
        "{printed}"
    );
    let json = regia(&game)
        .args(["build-env", "--target", "x86_64-pc-windows-msvc", "--json"])
        .env("REGIA_GIT_HASH", "abc1234")
        .output()
        .expect("run regia build-env --json");
    assert!(json.status.success(), "{}", text(&json));
    let value: serde_json::Value = serde_json::from_slice(&json.stdout).expect("one JSON object");
    assert_eq!(value["ok"], true);
    assert_eq!(value["env"].as_array().map(Vec::len), Some(3));
    assert!(
        value["cargo_args"]
            .as_array()
            .is_some_and(|args| args.iter().any(|arg| arg
                .as_str()
                .is_some_and(|a| a.starts_with("target.x86_64-pc-windows-msvc.rustflags=")))),
        "{value}"
    );
    let _ = std::fs::remove_dir_all(game);
}

#[test]
fn runtime_files_stages_the_dxc_pair_and_licences() {
    let game = partner_game("runtime-files-cli-dxc");
    let sdk = regia_test_utils::unique_temp_dir("runtime-files-cli-sdk");
    for dll in ["dxcompiler.dll", "dxil.dll"] {
        std::fs::write(sdk.join(dll), x64_pe(dll.as_bytes())).expect("dll");
    }
    std::fs::write(sdk.join("LICENSE-MIT.txt"), "stand-in licence text").expect("licence");
    std::fs::write(sdk.join("LICENSE-LLVM.txt"), "stand-in licence text").expect("licence");
    let out_dir = game.join("dist/windows");
    let out = regia(&game)
        .args(["runtime-files", "--platform", "windows", "--out"])
        .arg(&out_dir)
        .env("REGIA_DXC_DIR", &sdk)
        .output()
        .expect("run regia runtime-files");
    assert!(out.status.success(), "{}", text(&out));
    for file in [
        "dxcompiler.dll",
        "dxil.dll",
        "DXC-LICENSE-MIT.txt",
        "DXC-LICENSE-LLVM.txt",
    ] {
        assert!(out_dir.join(file).is_file(), "{file} not staged: {}", text(&out));
    }
    assert_eq!(
        std::fs::read(out_dir.join("dxil.dll")).ok(),
        Some(x64_pe(b"dxil.dll")),
        "the DLL is copied byte for byte"
    );

    let json = regia(&game)
        .args(["runtime-files", "--platform", "windows", "--json", "--out"])
        .arg(game.join("dist/json"))
        .env("REGIA_DXC_DIR", &sdk)
        .output()
        .expect("run regia runtime-files --json");
    let value: serde_json::Value = serde_json::from_slice(&json.stdout).expect("one JSON object");
    assert_eq!(value["ok"], true, "{value}");
    assert!(
        value["files"]
            .as_array()
            .is_some_and(|files| files.iter().any(|f| f == "dxil.dll")),
        "{value}"
    );

    // Linux has no DXC pair: nothing staged, nothing required.
    let linux_dir = game.join("dist/linux");
    let linux = regia(&game)
        .args(["runtime-files", "--platform", "linux", "--out"])
        .arg(&linux_dir)
        .env("REGIA_DXC_DIR", &sdk)
        .output()
        .expect("run regia runtime-files linux");
    assert!(linux.status.success(), "{}", text(&linux));
    assert!(!linux_dir.join("dxil.dll").exists());
    let _ = std::fs::remove_dir_all(game);
    let _ = std::fs::remove_dir_all(sdk);
}

/// A Windows host may find an installed SDK's pair on its own, so the missing case runs elsewhere.
#[cfg(not(windows))]
#[test]
fn a_missing_pair_fails_with_the_package_fix() {
    let game = partner_game("runtime-files-cli-missing");
    let empty = regia_test_utils::unique_temp_dir("runtime-files-cli-empty");
    let out_dir = game.join("dist/windows");
    let out = regia(&game)
        .args(["runtime-files", "--platform", "windows", "--out"])
        .arg(&out_dir)
        .env("REGIA_DXC_DIR", &empty)
        .output()
        .expect("run regia runtime-files");
    assert!(!out.status.success(), "{}", text(&out));
    let printed = text(&out);
    assert!(printed.contains("dxc_pair_missing"), "{printed}");
    assert!(printed.contains("REGIA_DXC_DIR"), "{printed}");
    assert!(!out_dir.join("dxil.dll").exists());

    let json = regia(&game)
        .args(["runtime-files", "--platform", "windows", "--json", "--out"])
        .arg(&out_dir)
        .env("REGIA_DXC_DIR", &empty)
        .output()
        .expect("run regia runtime-files --json");
    let value: serde_json::Value = serde_json::from_slice(&json.stdout).expect("one JSON object");
    assert_eq!(value["ok"], false, "{value}");
    assert_eq!(value["error"]["code"], "dxc_pair_missing", "{value}");
    let _ = std::fs::remove_dir_all(game);
    let _ = std::fs::remove_dir_all(empty);
}
