// SPDX-License-Identifier: MPL-2.0
//! `regia update --from DIR` end to end (ADR-15344): a release folder whose `SHA256SUMS` carries a minisign
//! signature from a throwaway test key. `--verify-only` checks and changes nothing; a tampered or cut-short archive
//! and a signature from a key that is not trusted are refused before anything is unpacked; a real update swaps
//! `regia` and `regia-editor`, keeps the old ones, and `--rollback` puts them back exactly once.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use regia_test_utils::unique_temp_dir;
use regia_update::sums::test_signer::TestSigner;
use serde_json::Value;

const ARCHIVE: &str = "regia-v9.9.9-test-x86_64.tar.gz";

fn regia(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_regia"))
        .args(args)
        .output()
        .unwrap_or_else(|err| panic!("spawn the regia binary: {err}"))
}

fn path(p: &Path) -> &str {
    p.to_str().unwrap_or_else(|| panic!("utf-8 temp path"))
}

fn json(out: &Output) -> Value {
    let stdout = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str(stdout.trim()).unwrap_or_else(|err| {
        panic!(
            "not JSON ({err}): {stdout}\nstderr: {}",
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

fn code(out: &Output) -> String {
    assert!(
        !out.status.success(),
        "expected a refusal: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let value = json(out);
    assert_eq!(value["ok"], false);
    value["error"]["code"].as_str().unwrap_or_default().to_owned()
}

fn exe(base: &str) -> String {
    format!("{base}{}", std::env::consts::EXE_SUFFIX)
}

/// One ustar header block for a regular file.
fn tar_header(name: &str, size: usize, mode: u32) -> [u8; 512] {
    let mut header = [0u8; 512];
    header[..name.len()].copy_from_slice(name.as_bytes());
    let mut field = |at: usize, len: usize, value: u64| {
        let text = format!("{value:0width$o}\0", width = len - 1);
        header[at..at + len].copy_from_slice(text.as_bytes());
    };
    field(100, 8, u64::from(mode));
    field(108, 8, 0);
    field(116, 8, 0);
    field(124, 12, size as u64);
    field(136, 12, 0);
    header[156] = b'0';
    header[257..263].copy_from_slice(b"ustar\0");
    header[263..265].copy_from_slice(b"00");
    header[148..156].copy_from_slice(b"        ");
    let sum: u32 = header.iter().map(|&byte| u32::from(byte)).sum();
    let text = format!("{sum:06o}\0 ");
    header[148..156].copy_from_slice(text.as_bytes());
    header
}

/// A `.tar.gz` holding `files` under one top folder, as the release archives do.
fn tar_gz(files: &[(&str, &[u8])]) -> Vec<u8> {
    use std::io::Write;
    let mut tar = Vec::new();
    for (name, data) in files {
        tar.extend_from_slice(&tar_header(&format!("regia-v9.9.9/{name}"), data.len(), 0o755));
        tar.extend_from_slice(data);
        tar.resize(tar.len().div_ceil(512) * 512, 0);
    }
    tar.extend_from_slice(&[0u8; 1024]);
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(&tar).unwrap_or_else(|err| panic!("{err}"));
    gz.finish().unwrap_or_else(|err| panic!("{err}"))
}

fn sha256_hex(data: &[u8]) -> String {
    let (hash, _) = regia_update::digest::sha256_reader(data).unwrap_or_else(|err| panic!("{err}"));
    regia_update::hex::encode(&hash)
}

struct Release {
    dir: PathBuf,
    archive: Vec<u8>,
    signer: TestSigner,
}

/// A release folder signed by `signer`, its archive holding new `regia` and `regia-editor` binaries.
fn release(tag: &str, signer: TestSigner) -> Release {
    let dir = unique_temp_dir(tag).join("release");
    std::fs::create_dir_all(&dir).unwrap_or_else(|err| panic!("{err}"));
    let regia = exe("regia");
    let editor = exe("regia-editor");
    let archive = tar_gz(&[(&regia, b"new regia"), (&editor, b"new editor")]);
    std::fs::write(dir.join(ARCHIVE), &archive).unwrap_or_else(|err| panic!("{err}"));
    let sums = format!(
        "{}  {ARCHIVE}\n{}  regia-v9.9.9-other.zip\n",
        sha256_hex(&archive),
        sha256_hex(b"other")
    );
    std::fs::write(dir.join("SHA256SUMS"), &sums).unwrap_or_else(|err| panic!("{err}"));
    let signature = signer.sign(sums.as_bytes(), "timestamp:0\tfile:SHA256SUMS");
    std::fs::write(dir.join("SHA256SUMS.minisig"), signature).unwrap_or_else(|err| panic!("{err}"));
    Release { dir, archive, signer }
}

fn release_signer() -> TestSigner {
    TestSigner::new([7; 32], *b"releaseK")
}

fn install_dir(release: &Release) -> PathBuf {
    let dir = release.dir.with_file_name("install");
    std::fs::create_dir_all(&dir).unwrap_or_else(|err| panic!("{err}"));
    std::fs::write(dir.join(exe("regia")), b"old regia").unwrap_or_else(|err| panic!("{err}"));
    std::fs::write(dir.join(exe("regia-editor")), b"old editor").unwrap_or_else(|err| panic!("{err}"));
    dir
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|err| panic!("{}: {err}", path.display()))
}

#[test]
fn verify_only_checks_the_signature_and_hash_and_changes_nothing() {
    let release = release("engine-update-verify", release_signer());
    let install = install_dir(&release);
    let key = release.signer.public_key();
    let out = regia(&[
        "update",
        "--from",
        path(&release.dir),
        "--verify-only",
        "--trust-key",
        &key,
        "--artifact",
        ARCHIVE,
        "--install-dir",
        path(&install),
        "--json",
    ]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let value = json(&out);
    assert_eq!(value["ok"], true);
    assert_eq!(value["verified"], true);
    assert_eq!(value["installed"], false);
    assert_eq!(value["artifact"], ARCHIVE);
    assert_eq!(value["sha256"], sha256_hex(&release.archive));
    // minisign prints a key id as the little-endian u64 of its 8 bytes, in upper-case hex.
    assert_eq!(
        value["signer"],
        format!("{:016X}", u64::from_le_bytes(*b"releaseK"))
    );
    assert_eq!(read(&install.join(exe("regia"))), "old regia");
    assert!(
        !install.join(".regia-update").exists(),
        "verify-only writes nothing"
    );

    // The whole `.pub` file works as a trusted key too.
    let pub_file = release.dir.with_file_name("release.pub");
    std::fs::write(&pub_file, release.signer.public_key_file()).unwrap_or_else(|err| panic!("{err}"));
    let out = regia(&[
        "update",
        "--from",
        path(&release.dir),
        "--verify-only",
        "--trust-key",
        path(&pub_file),
        "--artifact",
        ARCHIVE,
        "--json",
    ]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
}

#[test]
fn a_tampered_or_truncated_archive_is_refused_before_anything_changes() {
    let release = release("engine-update-tamper", release_signer());
    let install = install_dir(&release);
    let key = release.signer.public_key();
    let archive = release.dir.join(ARCHIVE);
    let run = |verify_only: bool| {
        let mut args = vec![
            "update",
            "--from",
            path(&release.dir),
            "--trust-key",
            &key,
            "--artifact",
            ARCHIVE,
            "--install-dir",
            path(&install),
            "--json",
        ];
        if verify_only {
            args.push("--verify-only");
        }
        regia(&args)
    };

    let mut tampered = release.archive.clone();
    let last = tampered.len() - 1;
    tampered[last] ^= 1;
    std::fs::write(&archive, &tampered).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(code(&run(true)), "hash_mismatch");
    assert_eq!(code(&run(false)), "hash_mismatch");

    std::fs::write(&archive, &release.archive[..release.archive.len() / 2])
        .unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(code(&run(true)), "hash_mismatch");
    assert_eq!(code(&run(false)), "hash_mismatch");

    assert_eq!(read(&install.join(exe("regia"))), "old regia");
    assert_eq!(read(&install.join(exe("regia-editor"))), "old editor");
    assert!(
        !install.join(".regia-update").exists(),
        "nothing staged for a refused archive"
    );
}

#[test]
fn a_signature_from_a_key_that_is_not_trusted_is_refused() {
    let release = release("engine-update-signer", release_signer());
    let install = install_dir(&release);
    let stranger = TestSigner::new([9; 32], *b"strangeK").public_key();
    let out = regia(&[
        "update",
        "--from",
        path(&release.dir),
        "--trust-key",
        &stranger,
        "--artifact",
        ARCHIVE,
        "--install-dir",
        path(&install),
        "--json",
    ]);
    assert_eq!(code(&out), "wrong_signer");
    assert_eq!(read(&install.join(exe("regia"))), "old regia");

    // A changed `SHA256SUMS` under a good signature does not verify.
    let sums = release.dir.join("SHA256SUMS");
    let changed = read(&sums).replace("other.zip", "other2.zip");
    std::fs::write(&sums, changed).unwrap_or_else(|err| panic!("{err}"));
    let key = release.signer.public_key();
    let out = regia(&[
        "update",
        "--from",
        path(&release.dir),
        "--verify-only",
        "--trust-key",
        &key,
        "--artifact",
        ARCHIVE,
        "--json",
    ]);
    assert_eq!(code(&out), "bad_signature");
}

#[test]
fn an_update_swaps_the_binaries_keeps_the_old_ones_and_rolls_back_once() {
    let release = release("engine-update-swap", release_signer());
    let install = install_dir(&release);
    let key = release.signer.public_key();
    let out = regia(&[
        "update",
        "--from",
        path(&release.dir),
        "--trust-key",
        &key,
        "--artifact",
        ARCHIVE,
        "--install-dir",
        path(&install),
        "--json",
    ]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let value = json(&out);
    assert_eq!(value["installed"], true);
    assert_eq!(value["replaced"].as_array().map(Vec::len), Some(2));
    assert_eq!(value["scheduled"].as_array().map(Vec::len), Some(0));
    assert_eq!(read(&install.join(exe("regia"))), "new regia");
    assert_eq!(read(&install.join(exe("regia-editor"))), "new editor");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(install.join("regia"))
            .unwrap_or_else(|err| panic!("{err}"))
            .permissions()
            .mode();
        assert_ne!(mode & 0o111, 0, "the new regia is executable");
    }

    let status = regia(&["update", "--install-dir", path(&install), "--json"]);
    assert!(
        status.status.success(),
        "{}",
        String::from_utf8_lossy(&status.stderr)
    );
    let status = json(&status);
    assert_eq!(status["previous"]["to"], ARCHIVE);
    assert_eq!(status["pending"].as_array().map(Vec::len), Some(0));

    let out = regia(&["update", "--rollback", "--install-dir", path(&install), "--json"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(read(&install.join(exe("regia"))), "old regia");
    assert_eq!(read(&install.join(exe("regia-editor"))), "old editor");

    let again = regia(&["update", "--rollback", "--install-dir", path(&install), "--json"]);
    assert_eq!(code(&again), "no_previous");
}

#[test]
fn an_archive_without_the_engine_binary_is_refused_and_nothing_changes() {
    let signer = release_signer();
    let dir = unique_temp_dir("engine-update-empty").join("release");
    std::fs::create_dir_all(&dir).unwrap_or_else(|err| panic!("{err}"));
    let archive = tar_gz(&[("README.txt", b"no binaries")]);
    std::fs::write(dir.join(ARCHIVE), &archive).unwrap_or_else(|err| panic!("{err}"));
    let sums = format!("{}  {ARCHIVE}\n", sha256_hex(&archive));
    std::fs::write(dir.join("SHA256SUMS"), &sums).unwrap_or_else(|err| panic!("{err}"));
    std::fs::write(dir.join("SHA256SUMS.minisig"), signer.sign(sums.as_bytes(), "t"))
        .unwrap_or_else(|err| panic!("{err}"));
    let release = Release { dir, archive, signer };
    let install = install_dir(&release);
    let key = release.signer.public_key();
    let out = regia(&[
        "update",
        "--from",
        path(&release.dir),
        "--trust-key",
        &key,
        "--install-dir",
        path(&install),
        "--artifact",
        ARCHIVE,
        "--json",
    ]);
    assert_eq!(code(&out), "binary_missing");
    assert_eq!(read(&install.join(exe("regia"))), "old regia");
}
