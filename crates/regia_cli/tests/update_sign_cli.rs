// SPDX-License-Identifier: MPL-2.0
//! `regia update keygen`, `manifest` and `verify` end to end: a new key signs a manifest that verifies with the
//! printed public key; without `--local-test` only `https` archive URLs are signed, with it also
//! `http://127.0.0.1:PORT/`; the key comes from a file or a named environment variable and is never printed.

use std::path::Path;
use std::process::{Command, Output};

use regia_test_utils::unique_temp_dir;

fn regia(args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_regia"));
    command.args(args);
    for (name, value) in env {
        command.env(name, value);
    }
    command.output().expect("spawn the regia binary")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn path(p: &Path) -> &str {
    p.to_str().expect("utf-8 temp path")
}

/// Runs `keygen` and returns the printed `ed25519:` public key.
fn keygen(key: &Path) -> String {
    let out = regia(&["update", "keygen", "--out", path(key)], &[]);
    assert!(out.status.success(), "keygen: {}", text(&out.stderr));
    let printed = text(&out.stdout);
    let public = printed
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("ed25519:"))
        .unwrap_or_else(|| panic!("no public key printed: {printed}"))
        .to_owned();
    let seed = std::fs::read_to_string(key).expect("read the key file");
    assert!(!printed.contains(seed.trim()), "the private key is never printed");
    public
}

#[test]
fn keygen_manifest_verify_round_trip_and_url_rules() {
    let dir = unique_temp_dir("update-sign-cli");
    let key = dir.join("release.key");
    let public = keygen(&key);
    let again = regia(&["update", "keygen", "--out", path(&key)], &[]);
    assert!(
        !again.status.success(),
        "an existing key file is never overwritten"
    );
    let archive = dir.join("partner-game.zip");
    std::fs::write(&archive, b"not really a zip").expect("write archive");
    // (url, accepted without --local-test, accepted with it). The https case is last: the manifest it leaves in
    // `stable.json` is the one the key checks below read.
    let cases = [
        ("http://127.0.0.1:8931/partner-game.zip", false, true),
        ("http://example.com/partner-game.zip", false, false),
        ("http://localhost:8931/partner-game.zip", false, false),
        ("ftp://example.com/partner-game.zip", false, false),
        ("https://example.com/partner-game.zip", true, true),
    ];
    for (url, plain, local) in cases {
        for (local_test, accepted) in [(false, plain), (true, local)] {
            let out = dir.join("stable.json");
            let _ = std::fs::remove_file(&out);
            let mut args = vec!["update", "manifest", "--version", "0.2.0", "--protocol", "17"];
            if local_test {
                args.push("--local-test");
            }
            args.extend(["--asset", "windows-x86_64", url, path(&archive)]);
            args.extend(["--key-file", path(&key), "--out", path(&out)]);
            let signed = regia(&args, &[]);
            let what = format!("{url} (--local-test {local_test})");
            assert_eq!(
                signed.status.success(),
                accepted,
                "{what}: {}",
                text(&signed.stderr)
            );
            assert_eq!(out.exists(), accepted, "{what}: manifest written");
            if accepted {
                let verified = regia(&["update", "verify", path(&out), "--public-key", &public], &[]);
                let printed = text(&verified.stdout);
                assert!(verified.status.success(), "{what}: {}", text(&verified.stderr));
                assert!(
                    printed.contains(url) && printed.contains("version 0.2.0"),
                    "{what}: {printed}"
                );
            } else {
                assert!(
                    text(&signed.stderr).contains("https"),
                    "{what}: {}",
                    text(&signed.stderr)
                );
            }
        }
    }
    // Another key does not verify it.
    let other = keygen(&dir.join("other.key"));
    let out = dir.join("stable.json");
    let refused = regia(&["update", "verify", path(&out), "--public-key", &other], &[]);
    assert!(
        !refused.status.success(),
        "a manifest verifies only with its own key"
    );
    // During a rotation either trusted key verifies it.
    let rotated = regia(
        &[
            "update",
            "verify",
            path(&out),
            "--public-key",
            &other,
            "--public-key",
            &public,
            "--json",
        ],
        &[],
    );
    assert!(rotated.status.success(), "{}", text(&rotated.stderr));
    let value: serde_json::Value = serde_json::from_slice(&rotated.stdout).expect("verify --json");
    assert_eq!(value["version"], "0.2.0");
    assert_eq!(value["platforms"]["windows-x86_64"]["size"], 16);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_key_comes_from_a_named_variable_and_a_halt_needs_no_archive() {
    let dir = unique_temp_dir("update-sign-cli-env");
    let key = dir.join("release.key");
    let public = keygen(&key);
    let seed = std::fs::read_to_string(&key).expect("read key");
    let out = dir.join("halt.json");
    let args = [
        "update",
        "manifest",
        "--version",
        "v0.3.0",
        "--protocol",
        "1",
        "--halt",
        "--message",
        "a save bug, fixed soon",
        "--key-env",
        "PARTNER_GAME_UPDATE_KEY",
        "--out",
        path(&out),
    ];
    let missing = regia(&args, &[]);
    assert!(!missing.status.success(), "an unset variable is an error");
    assert!(
        text(&missing.stderr).contains("PARTNER_GAME_UPDATE_KEY"),
        "{}",
        text(&missing.stderr)
    );
    let signed = regia(&args, &[("PARTNER_GAME_UPDATE_KEY", seed.trim())]);
    assert!(signed.status.success(), "{}", text(&signed.stderr));
    assert!(
        !text(&signed.stdout).contains(seed.trim()),
        "the private key is never printed"
    );
    let verified = regia(&["update", "verify", path(&out), "--public-key", &public], &[]);
    assert!(
        text(&verified.stdout).contains("halt true"),
        "{}",
        text(&verified.stdout)
    );
    let unkeyed = regia(
        &[
            "update",
            "manifest",
            "--version",
            "0.3.0",
            "--protocol",
            "1",
            "--halt",
            "--out",
            path(&out),
        ],
        &[],
    );
    assert!(!unkeyed.status.success(), "no key, no manifest");
    let _ = std::fs::remove_dir_all(&dir);
}
