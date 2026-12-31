// SPDX-License-Identifier: MPL-2.0
//! Regression tests for Steam upload username redaction:
//! `regia steam upload` must redact the Steam account name alongside the password and TOTP in its
//! log and error output, and `tools/store-proofs/store-proofs.sh upload-send` must never write the
//! raw steamcmd stream or the account name into any session file.

#[cfg(unix)]
mod unix_tests {
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use regia_test_utils::{TempDir, write_atomic};

    const USERNAME: &str = "zq_owner_acct_9941";
    const PASSWORD: &str = "zq_secret_pw_9941";
    const TOTP: &str = "ZQ9941";

    fn repo_root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
    }

    fn write_executable(path: &Path, body: &str) {
        write_atomic(path, body.as_bytes()).expect("write executable stub");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).expect("make stub executable");
    }

    fn create_staged_project(root: &Path) -> PathBuf {
        let project = root.join("project");
        let staging = project.join("dist").join("linux").join("com.test.redaction");
        std::fs::create_dir_all(staging.join("content")).expect("mkdir staging");
        write_atomic(
            &project.join("Regia.toml"),
            br#"
[project]
name = "Redaction Proof"
id = "com.test.redaction"

[steam]
app_id = 480
branches = ["beta"]

[steam.depots]
linux = 480001
"#,
        )
        .expect("write Regia.toml");
        write_atomic(&staging.join("Redaction Proof"), b"elf").expect("write binary placeholder");
        project
    }

    fn files_under(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            match entry.file_type() {
                Ok(t) if t.is_dir() => files_under(&path, out),
                Ok(t) if t.is_file() => out.push(path),
                _ => {}
            }
        }
    }

    #[test]
    fn steam_upload_redacts_username_in_logs_and_errors() {
        let dir = TempDir::new("steam-upload-redact-cli");
        let project = create_staged_project(dir.path());
        let stub = dir.join("steamcmd-stub");
        write_executable(
            &stub,
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$REGIA_STUB_ARGS\"\nexit \"${REGIA_STUB_EXIT:-0}\"\n",
        );

        for exit_code in ["0", "7"] {
            let args_file = dir.join(format!("args-{exit_code}.txt"));
            let output = Command::new(env!("CARGO_BIN_EXE_regia"))
                .args(["steam", "upload", "--branch", "beta", "--project"])
                .arg(&project)
                .env("REGIA_STEAMCMD", &stub)
                .env("REGIA_STUB_ARGS", &args_file)
                .env("REGIA_STUB_EXIT", exit_code)
                .env("STEAM_USERNAME", USERNAME)
                .env("STEAM_PASSWORD", PASSWORD)
                .env("STEAM_TOTP", TOTP)
                .env_remove("REGIA_LOG")
                .env_remove("FERRITE_LOG") // rename-keep: legacy spelling the log filter still reads
                .output()
                .expect("run regia steam upload");

            if exit_code == "0" {
                assert!(
                    output.status.success(),
                    "exit 0 stub should succeed:\nstdout={}\nstderr={}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            } else {
                assert!(!output.status.success(), "non-zero stub should fail");
            }

            let recorded_args = std::fs::read_to_string(&args_file).expect("read stub args");
            assert!(
                recorded_args.contains(USERNAME) && recorded_args.contains(PASSWORD),
                "steamcmd itself still receives the credentials from env: {recorded_args}"
            );

            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            for (stream_name, text) in [("stdout", stdout.as_ref()), ("stderr", stderr.as_ref())] {
                for secret in [USERNAME, PASSWORD, TOTP] {
                    assert!(
                        !text.contains(secret),
                        "exit={exit_code} {stream_name} leaked `{secret}`:\n{text}"
                    );
                }
            }
            assert!(
                stderr.contains("[redacted]"),
                "expected redacted running line in stderr (exit={exit_code}):\n{stderr}"
            );
        }
    }

    #[test]
    fn store_proofs_upload_send_keeps_username_out_of_session_files() {
        if !regia_test_utils::process::installed("bash") {
            eprintln!("skipped: store-proofs.sh is a bash script and bash is not installed");
            return;
        }
        let dir = TempDir::new("store-proofs-upload-send");
        let project = create_staged_project(dir.path());
        let bin_dir = dir.join("bin");
        std::fs::create_dir_all(&bin_dir).expect("mkdir bin");

        // Stub steamcmd that prints the username to both stdout and stderr, as real steamcmd does.
        let steamcmd_stub = bin_dir.join("steamcmd-stub");
        write_executable(
            &steamcmd_stub,
            "#!/bin/sh\n\
             echo \"Logging in user '$STEAM_USERNAME' to Steam Public...\"\n\
             echo \"steamcmd stderr account=$STEAM_USERNAME\" >&2\n\
             exit \"${REGIA_STUB_EXIT:-0}\"\n",
        );

        // Stub cargo that forwards `run -q -p regia_cli --bin regia -- <args...>` to the real binary.
        let cargo_stub = bin_dir.join("cargo");
        let regia_bin = env!("CARGO_BIN_EXE_regia");
        write_executable(
            &cargo_stub,
            &format!(
                "#!/bin/sh\n\
                 while [ \"$#\" -gt 0 ]; do\n\
                     if [ \"$1\" = \"--\" ]; then\n\
                         shift\n\
                         exec '{regia_bin}' \"$@\"\n\
                     fi\n\
                     shift\n\
                 done\n\
                 exit 99\n"
            ),
        );

        let mut paths = vec![bin_dir];
        paths.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        let path_env = std::env::join_paths(paths).expect("join PATH");
        let script = repo_root().join("tools/store-proofs/store-proofs.sh");

        let pty_driver = "\
import os, pty, subprocess, sys
master, slave = pty.openpty()
proc = subprocess.Popen(
    sys.argv[1:],
    stdin=slave,
    stdout=subprocess.PIPE,
    stderr=subprocess.PIPE,
    close_fds=True,
)
os.close(slave)
os.write(master, b'SEND beta\\n')
out, err = proc.communicate(timeout=30)
os.close(master)
sys.stdout.buffer.write(out)
sys.stderr.buffer.write(err)
sys.exit(proc.returncode)
";

        for exit_code in ["0", "1"] {
            let session = dir.join(format!("session-{exit_code}"));
            std::fs::create_dir_all(&session).expect("mkdir session");

            let output = Command::new("python3")
                .args(["-c", pty_driver, "bash"])
                .arg(&script)
                .args(["upload-send"])
                .arg(&project)
                .arg("beta")
                .current_dir(repo_root())
                .env("PATH", &path_env)
                .env("REGIA_SESSION_DIR", &session)
                .env("REGIA_STEAMCMD", &steamcmd_stub)
                .env("REGIA_STUB_EXIT", exit_code)
                .env("STEAM_USERNAME", USERNAME)
                .env("STEAM_PASSWORD", PASSWORD)
                .env("STEAM_TOTP", TOTP)
                .env_remove("REGIA_LOG")
                .env_remove("FERRITE_LOG") // rename-keep: legacy spelling the log filter still reads
                .output()
                .expect("run store-proofs upload-send under pty");

            if exit_code == "0" {
                assert!(
                    output.status.success(),
                    "upload-send should succeed for exit 0 stub:\nstdout={}\nstderr={}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            } else {
                assert!(
                    !output.status.success(),
                    "upload-send should fail for exit 1 stub"
                );
            }

            let upload_send =
                std::fs::read_to_string(session.join("upload-send.txt")).expect("read upload-send.txt");
            let upload_txt = std::fs::read_to_string(session.join("upload.txt")).expect("read upload.txt");
            assert_eq!(
                upload_send.lines().count(),
                1,
                "upload-send.txt must be the one-line record, not the raw child stream:\n{upload_send}"
            );
            if exit_code == "0" {
                assert!(
                    upload_send.contains("upload send: sent to branch beta"),
                    "upload-send.txt missing sent record: {upload_send}"
                );
                assert!(
                    upload_txt.contains("upload send: sent to branch beta"),
                    "upload.txt missing sent record: {upload_txt}"
                );
            } else {
                assert!(
                    upload_send.contains("not sent"),
                    "upload-send.txt missing not sent record: {upload_send}"
                );
                assert!(
                    upload_txt.contains("not sent"),
                    "upload.txt missing not sent record: {upload_txt}"
                );
            }

            let mut session_files = Vec::new();
            files_under(&session, &mut session_files);
            assert!(!session_files.is_empty());
            for file in &session_files {
                let text = std::fs::read_to_string(file).expect("read session file");
                for forbidden in [USERNAME, PASSWORD, TOTP, "Logging in user"] {
                    assert!(
                        !text.contains(forbidden),
                        "session file {} (exit={exit_code}) leaked `{forbidden}`:\n{text}",
                        file.display()
                    );
                }
            }
        }
    }
}
