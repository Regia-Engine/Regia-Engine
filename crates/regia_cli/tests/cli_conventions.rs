// SPDX-License-Identifier: MPL-2.0
//! The command line conventions through the real binary: exit codes, streams and the completion
//! scripts (`docs/specs/21-tooling-and-packaging.md` § 11, ADR-16920). `src/main.rs` tests every
//! command in-process.

use std::process::{Command, Output};

fn regia(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_regia"))
        .args(args)
        .output()
        .expect("spawn the regia binary")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn an_unknown_flag_exits_with_the_usage_code_and_names_the_flag_on_stderr() {
    for args in [
        &["--no-such-flag"][..],
        &["doctor", "--no-such-flag"],
        &["logs", "triage", "--no-such-flag"],
        &["export", "usda", "--no-such-flag"],
        &["package", "parity", "--no-such-flag"],
        &["completions", "bash", "--no-such-flag"],
    ] {
        let out = regia(args);
        let err = text(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {err}");
        assert!(err.contains("--no-such-flag"), "{args:?}: {err}");
        assert_eq!(text(&out.stdout), "", "{args:?}");
    }
}

#[test]
fn help_and_the_version_exit_0_on_stdout() {
    for args in [&["--help"][..], &["--version"], &["completions", "--help"]] {
        let out = regia(args);
        assert_eq!(out.status.code(), Some(0), "{args:?}: {}", text(&out.stderr));
        assert!(!out.stdout.is_empty(), "{args:?}");
        assert_eq!(text(&out.stderr), "", "{args:?}");
    }
}

#[test]
fn completions_prints_a_script_for_each_shell_and_refuses_an_unknown_one() {
    for (shell, mark) in [
        ("bash", "complete -F"),
        ("zsh", "#compdef regia"),
        ("fish", "complete -c regia"),
        ("powershell", "Register-ArgumentCompleter"),
        ("elvish", "edit:completion:arg-completer"),
    ] {
        let out = regia(&["completions", shell]);
        assert_eq!(out.status.code(), Some(0), "{shell}: {}", text(&out.stderr));
        let script = text(&out.stdout);
        assert!(
            script.contains(mark),
            "{shell}: {}",
            &script[..script.len().min(400)]
        );
        for command in ["install-android", "completions", "crash-triage"] {
            assert!(script.contains(command), "{shell}: {command}");
        }
    }
    let unknown = regia(&["completions", "tcsh"]);
    assert_eq!(unknown.status.code(), Some(2));
    assert!(text(&unknown.stderr).contains("tcsh"));
}
