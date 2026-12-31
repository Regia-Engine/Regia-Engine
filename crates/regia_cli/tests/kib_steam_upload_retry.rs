// SPDX-License-Identifier: MPL-2.0
//! `regia steam upload --retries` against a stub `steamcmd`.
//!
//! The stub is the only process that receives the test login. Assertions never print the stub's
//! argv. No partner-site credentials are used.

#[cfg(unix)]
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;
#[cfg(unix)]
use std::process::Output;

use regia_test_utils::{TempDir, write_atomic};

#[cfg(unix)]
const USERNAME: &str = "zq_retry_acct_110";
#[cfg(unix)]
const PASSWORD: &str = "zq_retry_pw_110";
#[cfg(unix)]
const TOTP: &str = "ZQ0110";

fn regia() -> Command {
    Command::new(env!("CARGO_BIN_EXE_regia"))
}

fn staged_project(root: &Path) -> PathBuf {
    let project = root.join("project");
    let staging = project.join("dist").join("linux").join("com.test.retry");
    std::fs::create_dir_all(staging.join("content")).expect("mkdir staging");
    write_atomic(
        &project.join("Regia.toml"),
        br#"
[project]
name = "Retry Proof"
id = "com.test.retry"

[steam]
app_id = 480
branches = ["beta"]

[steam.depots]
linux = 480001
"#,
    )
    .expect("write Regia.toml");
    write_atomic(&staging.join("Retry Proof"), b"elf").expect("write binary placeholder");
    project
}

#[cfg(unix)]
fn run_upload(project: &Path, retries: Option<&str>, envs: &[(&str, &OsStr)]) -> Output {
    let mut cmd = regia();
    cmd.args(["steam", "upload", "--branch", "beta", "--project"])
        .arg(project);
    if let Some(retries) = retries {
        cmd.args(["--retries", retries]);
    }
    cmd.env("STEAM_USERNAME", USERNAME)
        .env("STEAM_PASSWORD", PASSWORD)
        .env("STEAM_TOTP", TOTP)
        .env_remove("REGIA_LOG")
        .env_remove("FERRITE_LOG");
    for (key, value) in envs {
        cmd.env(key, value);
    }
    cmd.output().expect("run regia steam upload")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[cfg(unix)]
fn assert_secrets_absent(label: &str, output: &Output) {
    for (stream, bytes) in [("stdout", &output.stdout), ("stderr", &output.stderr)] {
        let body = text(bytes);
        for secret in [USERNAME, PASSWORD, TOTP] {
            assert!(
                !body.contains(secret),
                "{label} {stream} leaked a credential:\n{body}"
            );
        }
    }
}

#[cfg(unix)]
fn log_lines(path: &Path) -> usize {
    match std::fs::read_to_string(path) {
        Ok(body) => body.lines().filter(|line| !line.is_empty()).count(),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => 0,
        Err(err) => panic!("read {}: {err}", path.display()),
    }
}

#[test]
fn kib_steam_upload_retry_help_lists_the_flag() {
    let output = regia()
        .args(["steam", "upload", "--help"])
        .output()
        .expect("help");
    let stdout = text(&output.stdout);
    let stderr = text(&output.stderr);
    assert!(
        output.status.success(),
        "help failed\nstdout={stdout}\nstderr={stderr}"
    );
    assert!(
        stdout.contains("--retries"),
        "help does not list --retries:\n{stdout}"
    );
}

#[test]
fn kib_steam_upload_retry_zero_refuses_before_a_project_lookup() {
    let missing = PathBuf::from("/no/such/regia-project-kib-steam-upload-retry");
    let output = regia()
        .args([
            "steam",
            "upload",
            "--branch",
            "beta",
            "--retries",
            "0",
            "--project",
        ])
        .arg(&missing)
        .env_remove("STEAM_USERNAME")
        .env_remove("STEAM_PASSWORD")
        .env_remove("STEAM_TOTP")
        .output()
        .expect("run");
    assert!(!output.status.success(), "retries 0 must fail");
    let stderr = text(&output.stderr);
    assert!(stderr.contains("steam_upload_retries_invalid"), "{stderr}");
    assert!(
        !stderr.contains("project directory"),
        "looked up the project before refusing the bound:\n{stderr}"
    );

    let dir = TempDir::new("kib-steam-upload-retry-refuse");
    let project = staged_project(dir.path());
    let output = regia()
        .args([
            "steam",
            "upload",
            "--branch",
            "beta",
            "--retries",
            "9",
            "--dry-run",
            "--project",
        ])
        .arg(&project)
        .output()
        .expect("run");
    assert!(!output.status.success(), "retries 9 must fail");
    let stderr = text(&output.stderr);
    assert!(stderr.contains("steam_upload_retries_invalid"), "{stderr}");
    assert!(
        !project.join("dist").join("steam-upload").exists(),
        "an illegal bound must not write VDFs"
    );
}

#[cfg(unix)]
fn write_stub(path: &Path, body: &str) {
    write_atomic(path, body.as_bytes()).expect("write stub");
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).expect("chmod stub");
}

#[cfg(unix)]
fn counting_stub(log: &Path, exit_body: &str) -> String {
    format!(
        "#!/bin/sh\nprintf '%s\\n' x >> '{}'\n{exit_body}\n",
        log.display()
    )
}

/// Stub steamcmd: transient, permanent, cancel, the attempt limit, and a dry run that does not spawn.
#[cfg(unix)]
#[test]
fn kib_steam_upload_retry_process_bound() {
    let dir = TempDir::new("kib-steam-upload-retry-proc");
    let project = staged_project(dir.path());

    let once = dir.join("once.log");
    let stub = dir.join("stub-exit7");
    write_stub(&stub, &counting_stub(&once, "exit 7"));
    let output = run_upload(&project, None, &[("REGIA_STEAMCMD", stub.as_os_str())]);
    assert!(
        !output.status.success(),
        "default bound must fail a transient exit"
    );
    assert_eq!(log_lines(&once), 1, "omitted --retries is one steamcmd run");
    let stderr = text(&output.stderr);
    assert!(stderr.contains("steam_upload_retry_limit"), "{stderr}");
    assert!(stderr.contains("[redacted]"), "{stderr}");
    assert_secrets_absent("default", &output);

    let limited = dir.join("limit.log");
    let stub = dir.join("stub-limit");
    write_stub(&stub, &counting_stub(&limited, "exit 7"));
    let output = run_upload(&project, Some("2"), &[("REGIA_STEAMCMD", stub.as_os_str())]);
    assert!(!output.status.success());
    assert_eq!(log_lines(&limited), 2, "retries 2 spends both attempts");
    let stderr = text(&output.stderr);
    assert!(stderr.contains("steam_upload_retry_limit"), "{stderr}");
    assert!(stderr.contains("[redacted]"), "{stderr}");
    assert_secrets_absent("limit", &output);

    let permanent = dir.join("permanent.log");
    let stub = dir.join("stub-exit1");
    write_stub(&stub, &counting_stub(&permanent, "exit 1"));
    let output = run_upload(&project, Some("4"), &[("REGIA_STEAMCMD", stub.as_os_str())]);
    assert!(!output.status.success());
    assert_eq!(log_lines(&permanent), 1, "exit 1 is not retried");
    let stderr = text(&output.stderr);
    assert!(stderr.contains("steam_upload_permanent"), "{stderr}");
    assert!(stderr.contains("[redacted]"), "{stderr}");
    assert!(!stderr.contains("steam_upload_retry_limit"), "{stderr}");
    assert_secrets_absent("permanent", &output);

    let cancelled = dir.join("cancel.log");
    let stub = dir.join("stub-exit130");
    write_stub(&stub, &counting_stub(&cancelled, "exit 130"));
    let output = run_upload(&project, Some("3"), &[("REGIA_STEAMCMD", stub.as_os_str())]);
    assert!(!output.status.success());
    assert_eq!(log_lines(&cancelled), 1, "an interrupt is not retried");
    let stderr = text(&output.stderr);
    assert!(stderr.contains("steam_upload_cancelled"), "{stderr}");
    assert_secrets_absent("cancel", &output);

    let recovered = dir.join("recover.log");
    let stub = dir.join("stub-recover");
    let recover = format!(
        "n=0\nwhile IFS= read -r _; do\n  n=$((n + 1))\ndone < '{}'\nif [ \"$n\" -eq 1 ]; then\n  exit 7\nfi\nexit 0",
        recovered.display()
    );
    write_stub(&stub, &counting_stub(&recovered, &recover));
    let output = run_upload(&project, Some("2"), &[("REGIA_STEAMCMD", stub.as_os_str())]);
    let stdout = text(&output.stdout);
    let stderr = text(&output.stderr);
    assert!(
        output.status.success(),
        "transient then success should upload\nstdout={stdout}\nstderr={stderr}"
    );
    assert_eq!(
        log_lines(&recovered),
        2,
        "the second attempt is the one that commits"
    );
    assert!(
        stdout.contains("uploaded beta build of app 480 after 2 attempts"),
        "{stdout}"
    );
    assert_secrets_absent("recover", &output);

    let dry = dir.join("dry.log");
    let stub = dir.join("stub-dry");
    write_stub(&stub, &counting_stub(&dry, "exit 7"));
    let output = regia()
        .args([
            "steam",
            "upload",
            "--branch",
            "beta",
            "--dry-run",
            "--retries",
            "2",
            "--project",
        ])
        .arg(&project)
        .env("REGIA_STEAMCMD", &stub)
        .env_remove("STEAM_USERNAME")
        .env_remove("STEAM_PASSWORD")
        .env_remove("STEAM_TOTP")
        .env_remove("REGIA_LOG")
        .output()
        .expect("dry run");
    let stdout = text(&output.stdout);
    let stderr = text(&output.stderr);
    assert!(
        output.status.success(),
        "dry run failed\nstdout={stdout}\nstderr={stderr}"
    );
    assert!(
        stdout.contains("retries: 2 (including the first steamcmd run)"),
        "{stdout}"
    );
    assert_eq!(log_lines(&dry), 0, "dry run must not spawn steamcmd");
}
