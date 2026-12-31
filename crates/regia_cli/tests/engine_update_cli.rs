// SPDX-License-Identifier: MPL-2.0
//! `regia update --from DIR` end to end (ADR-15344): a release folder whose `SHA256SUMS` carries a minisign
//! signature from a throwaway test key. `--verify-only` checks and changes nothing; a tampered or cut-short archive
//! and a signature from a key that is not trusted are refused before anything is unpacked; a real update swaps
//! `regia` and `regia-editor`, keeps the old ones, and `--rollback` puts them back exactly once. An install folder with
//! a long path is checked and written as one folder, and a named pipe in the release folder is refused at once.
//!
//! ADR-16852: `--generations` installs whole releases side by side from readable or digest-named files and switches one
//! pointer; `--check-url` verifies a published list over HTTP and downloads nothing else.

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

/// A signed release folder whose archive is stored only under its published name, `<sha256>.tar.gz`.
fn published_release(tag: &str, program: &[u8]) -> (PathBuf, String) {
    let dir = unique_temp_dir(tag).join("release");
    std::fs::create_dir_all(&dir).unwrap_or_else(|err| panic!("{err}"));
    let archive = tar_gz(&[(&exe("regia"), program), ("notes.txt", b"notes")]);
    let object = format!("{}.tar.gz", sha256_hex(&archive));
    std::fs::write(dir.join(&object), &archive).unwrap_or_else(|err| panic!("{err}"));
    let sums = format!("{}  {ARCHIVE}\n", sha256_hex(&archive));
    std::fs::write(dir.join("SHA256SUMS"), &sums).unwrap_or_else(|err| panic!("{err}"));
    std::fs::write(
        dir.join("SHA256SUMS.minisig"),
        release_signer().sign(sums.as_bytes(), "t"),
    )
    .unwrap_or_else(|err| panic!("{err}"));
    (dir, object)
}

fn install_generation(from: &Path, root: &Path) -> Output {
    let key = release_signer().public_key();
    regia(&[
        "update",
        "--from",
        path(from),
        "--generations",
        path(root),
        "--trust-key",
        &key,
        "--artifact",
        ARCHIVE,
        "--json",
    ])
}

/// The program in the folder the pointer names.
fn current_program(root: &Path) -> String {
    let out = regia(&["update", "--generations", path(root), "--json"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let value = json(&out);
    let dir = value["current_dir"]
        .as_str()
        .unwrap_or_else(|| panic!("no current_dir: {value}"));
    read(&Path::new(dir).join(exe("regia")))
}

#[test]
fn generations_install_side_by_side_and_roll_back() {
    let (first, _) = published_release("engine-update-gen-1", b"program one");
    let (second, object) = published_release("engine-update-gen-2", b"program two");
    let root = unique_temp_dir("engine-update-gen-root").join("regia");

    let empty = regia(&["update", "--generations", path(&root), "--json"]);
    assert!(
        empty.status.success(),
        "{}",
        String::from_utf8_lossy(&empty.stderr)
    );
    assert!(json(&empty)["current"].is_null());
    assert!(!root.exists(), "asking for the state creates nothing");

    let out = install_generation(&first, &root);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(current_program(&root), "program one");
    let out = install_generation(&second, &root);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let value = json(&out);
    assert_eq!(value["installed"], true);
    assert_eq!(value["current"]["name"], ARCHIVE);
    assert_eq!(
        format!("{}.tar.gz", value["sha256"].as_str().unwrap_or_default()),
        object
    );
    assert!(value["previous"].is_object());
    assert_eq!(current_program(&root), "program two");
    let again = json(&install_generation(&second, &root));
    assert_eq!(again["installed"], false, "the same release is current already");

    let back = regia(&["update", "--generations", path(&root), "--rollback", "--json"]);
    assert!(back.status.success(), "{}", String::from_utf8_lossy(&back.stderr));
    assert_eq!(current_program(&root), "program one");
}

#[test]
fn a_published_file_whose_name_is_not_its_digest_is_refused() {
    let (good, _) = published_release("engine-update-misnamed-good", b"program one");
    let (bad, object) = published_release("engine-update-misnamed-bad", b"program two");
    std::fs::write(bad.join(object), b"other content").unwrap_or_else(|err| panic!("{err}"));
    let root = unique_temp_dir("engine-update-misnamed-root").join("regia");
    let out = install_generation(&good, &root);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    assert_eq!(code(&install_generation(&bad, &root)), "name_not_digest");
    assert_eq!(current_program(&root), "program one");
    let key = release_signer().public_key();
    let out = regia(&[
        "update",
        "--from",
        path(&bad),
        "--verify-only",
        "--trust-key",
        &key,
        "--artifact",
        ARCHIVE,
        "--json",
    ]);
    assert_eq!(code(&out), "name_not_digest");
}

#[test]
fn a_published_list_is_verified_over_http_and_nothing_else_is_fetched() {
    use regia_update::test_server::TestServer;

    let (dir, object) = published_release("engine-update-url", b"program one");
    let server = TestServer::start().unwrap_or_else(|err| panic!("{err}"));
    let url = server.url("/api/updates");
    let key = release_signer().public_key();
    let check = |extra: &[&str]| {
        let mut args = vec!["update", "--check-url", &url, "--trust-key", &key, "--json"];
        args.extend_from_slice(extra);
        regia(&args)
    };
    assert_eq!(code(&check(&[])), "not_published");
    for file in ["SHA256SUMS", "SHA256SUMS.minisig"] {
        let bytes = std::fs::read(dir.join(file)).unwrap_or_else(|err| panic!("{err}"));
        server.put(&format!("/api/updates/{file}"), bytes);
    }
    let out = check(&["--artifact", ARCHIVE]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let value = json(&out);
    assert_eq!(value["artifact"], ARCHIVE);
    assert_eq!(value["object"], object);
    // The test archive's name fits no platform, so the list has nothing for this one: an answer, not an error.
    let out = check(&[]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(json(&out)["artifact"].is_null());
    assert_eq!(code(&check(&["--artifact", "absent.zip"])), "not_listed");
    assert!(
        server
            .requests()
            .iter()
            .all(|request| request.contains("SHA256SUMS")),
        "{:?}",
        server.requests()
    );

    server.put("/api/updates/SHA256SUMS", b"changed".to_vec());
    assert_eq!(code(&check(&[])), "bad_signature");
}

/// An install folder whose path is longer than the 260 characters some Windows calls stop at. The hash check, the
/// unpacking, the swap, the status and the rollback all have to reach the same folder (ADR-16830).
#[test]
fn a_long_install_path_is_checked_and_written_as_one_folder() {
    let release = release("engine-update-long", release_signer());
    let mut install = release.dir.with_file_name("long");
    while install.as_os_str().len() < 330 {
        install.push("a-folder-with-a-rather-long-name");
    }
    // Created through the verbatim spelling, so the fixture itself does not depend on the long-path setting.
    let on_disk = regia_core::project_path::verbatim(&install);
    std::fs::create_dir_all(&on_disk).unwrap_or_else(|err| panic!("{err}"));
    for (name, old) in [("regia", "old regia"), ("regia-editor", "old editor")] {
        std::fs::write(on_disk.join(exe(name)), old).unwrap_or_else(|err| panic!("{err}"));
    }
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
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let value = json(&out);
    assert_eq!(value["installed"], true);
    assert_eq!(
        value["install_dir"],
        path(&install),
        "shown in its plain spelling"
    );
    assert_eq!(read(&on_disk.join(exe("regia"))), "new regia");
    assert_eq!(read(&on_disk.join(exe("regia-editor"))), "new editor");

    // The verbatim spelling given by hand names the same install.
    let status = regia(&["update", "--install-dir", path(&on_disk), "--json"]);
    assert!(
        status.status.success(),
        "{}",
        String::from_utf8_lossy(&status.stderr)
    );
    let status = json(&status);
    assert_eq!(status["install_dir"], path(&install));
    assert_eq!(status["previous"]["to"], ARCHIVE);

    let out = regia(&["update", "--rollback", "--install-dir", path(&install), "--json"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(read(&on_disk.join(exe("regia"))), "old regia");
    let _ = std::fs::remove_dir_all(regia_core::project_path::verbatim(
        &release.dir.with_file_name("long"),
    ));
}

#[cfg(windows)]
#[test]
fn a_device_name_is_not_an_install_folder() {
    for device in [r"\\.\C:\regia", r"\\.\pipe\regia", r"\\?\GLOBALROOT\Device\Null"] {
        let out = regia(&["update", "--install-dir", device, "--json"]);
        assert_eq!(code(&out), "bad_install_dir", "{device}");
    }
}

/// A named pipe nobody writes to, in the place of the list or of the archive, is an answer and not a wait.
#[cfg(unix)]
#[test]
fn a_pipe_in_the_release_folder_is_refused_at_once() {
    for name in ["SHA256SUMS", "SHA256SUMS.minisig", ARCHIVE] {
        let release = release("engine-update-pipe", release_signer());
        let install = install_dir(&release);
        let file = release.dir.join(name);
        std::fs::remove_file(&file).unwrap_or_else(|err| panic!("{err}"));
        let made = Command::new("mkfifo")
            .arg(&file)
            .status()
            .unwrap_or_else(|err| panic!("run mkfifo: {err}"));
        assert!(made.success(), "mkfifo {name}");
        let key = release.signer.public_key();
        let args = [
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
        ]
        .map(str::to_owned);
        let out = regia_test_utils::path_escapes::answers_at_once(name, move || {
            regia(&args.each_ref().map(String::as_str))
        });
        let refusal = code(&out);
        assert!(
            ["bad_sums", "bad_signature_file", "io"].contains(&refusal.as_str()),
            "{name}: {refusal}"
        );
        assert_eq!(read(&install.join(exe("regia"))), "old regia");
    }
}
