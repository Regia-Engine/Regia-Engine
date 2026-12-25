// SPDX-License-Identifier: MPL-2.0
//! The one-object `--json` mode of `regia cook`, `regia package` and `regia run`
//! (`docs/specs/21-tooling-and-packaging.md` § 1, ADR-7217).
//!
//! While the mode is on, everything a command would print for a person goes to stderr
//! ([`crate::json_out::line`]), child processes (cargo, gradle, the game) write their stdout to stderr too
//! ([`child_stdout`]), and the command ends with exactly one compact JSON object on one stdout
//! line ([`emit`]): `ok: true` and the command's result, or `ok: false` and an `error` object
//! with a lowercase `code` and a `message` ([`failure`]). A tool can read stdout whole, or take
//! its last line, as one object; stderr lines are progress.

use std::sync::atomic::{AtomicBool, Ordering};

/// `println!` for a person's line: stdout normally, stderr in the one-object mode ([`crate::json_out::line`]).
macro_rules! outln {
    ($($arg:tt)*) => {
        $crate::json_out::line(format_args!($($arg)*))
    };
}

/// `print!` for a person's text: stdout normally, stderr in the one-object mode ([`text`]).
macro_rules! out {
    ($($arg:tt)*) => {
        $crate::json_out::text(format_args!($($arg)*))
    };
}

static JSON_STDOUT: AtomicBool = AtomicBool::new(false);

/// Turns the one-object mode on or off for this process.
pub fn set(on: bool) {
    JSON_STDOUT.store(on, Ordering::Relaxed);
}

/// Whether the one-object mode is on.
pub fn on() -> bool {
    JSON_STDOUT.load(Ordering::Relaxed)
}

/// Prints one line for a person: stdout normally, stderr in the one-object mode.
pub fn line(text: impl std::fmt::Display) {
    if on() {
        eprintln!("{text}");
    } else {
        println!("{text}");
    }
}

/// Prints text for a person without a newline: stdout normally, stderr in the one-object mode.
pub fn text(text: impl std::fmt::Display) {
    if on() {
        eprint!("{text}");
    } else {
        print!("{text}");
    }
}

/// Where a child process's stdout goes: inherited normally, stderr in the one-object mode.
pub fn child_stdout() -> std::process::Stdio {
    if on() {
        std::io::stderr().into()
    } else {
        std::process::Stdio::inherit()
    }
}

/// Prints `value` as the command's one compact JSON object on one stdout line.
pub fn emit(value: &serde_json::Value) {
    println!("{value}");
}

/// The object of a failed command: `ok: false` and `error: { code, message }`. A typed error that
/// carries its own stable code (a content integrity failure, a `regia setup` / `regia licence`
/// [`crate::commands::setup::SetupError`]) reports that code instead of `code` (ADR-10778).
pub fn failure(code: &str, err: &anyhow::Error) -> serde_json::Value {
    if let Some(setup) = err.downcast_ref::<crate::commands::setup::SetupError>() {
        return serde_json::json!({
            "ok": false,
            "error": { "code": setup.code, "message": format!("{err:#}") },
        });
    }
    if let Some(integrity) = err.downcast_ref::<crate::commands::content::ContentIntegrityError>() {
        return serde_json::json!({
            "ok": false,
            "error": { "code": integrity.reason, "message": format!("{err:#}"),
                "problems": integrity.problems },
        });
    }
    if let Some(steam) = err.downcast_ref::<crate::commands::steam::SteamPackageError>() {
        return serde_json::json!({
            "ok": false,
            "error": { "code": steam.code, "message": format!("{err:#}") },
        });
    }
    let code = ios_code(err)
        .or_else(|| cxx_code(err))
        .unwrap_or_else(|| code.to_owned());
    serde_json::json!({
        "ok": false,
        "error": { "code": code, "message": format!("{err:#}") },
    })
}

/// The documented iOS code (`ios_needs_macos`, `ios_profile_expired`, …; `book/agents/ios-packaging.md`)
/// that starts a message in the error's chain (`ios_profile_expired: …`), if any. The iOS packaging
/// helpers return their codes this way, so `regia package --json` reports the same `error.code` as
/// `regia install-ios --json`.
fn ios_code(err: &anyhow::Error) -> Option<String> {
    err.chain().find_map(|cause| {
        let text = cause.to_string();
        let (code, _) = text.split_once(':')?;
        let valid = code.starts_with("ios_")
            && code.len() > "ios_".len()
            && code
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
        valid.then(|| code.to_owned())
    })
}

/// `cxx_codegen_differs` when a message in the error's chain starts with it: the cook's C++
/// canary gate stopped a ship cook or a package (ADR-14773, `book/agents/cook-package.md`).
fn cxx_code(err: &anyhow::Error) -> Option<String> {
    let code = regia_asset_pipeline::determinism::CXX_CODEGEN_DIFFERS;
    err.chain()
        .any(|cause| {
            cause
                .to_string()
                .strip_prefix(code)
                .is_some_and(|rest| rest.starts_with(':'))
        })
        .then(|| code.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failure_object_names_the_code_and_the_message() {
        let err = anyhow::anyhow!("no Regia.toml").context("package");
        let value = failure("package_failed", &err);
        assert_eq!(value["ok"], false);
        assert_eq!(value["error"]["code"], "package_failed");
        assert_eq!(value["error"]["message"], "package: no Regia.toml");
        // One line: a tool can take the last stdout line as the object.
        assert!(!value.to_string().contains('\n'));
    }

    #[test]
    fn a_canary_refusal_is_the_failure_code() {
        let err =
            anyhow::anyhow!("cxx_codegen_differs: this binary's C++ cook code differs").context("package");
        let value = failure("package_failed", &err);
        assert_eq!(value["error"]["code"], "cxx_codegen_differs");
        // Another message keeps the command's code.
        let err = anyhow::anyhow!("cxx_codegen_differs_not: something else");
        assert_eq!(failure("cook_failed", &err)["error"]["code"], "cook_failed");
    }

    #[test]
    fn an_ios_code_anywhere_in_the_chain_is_the_failure_code() {
        let err = anyhow::anyhow!("ios_profile_expired: the provisioning profile expired")
            .context("signing the bundle")
            .context("package");
        assert_eq!(
            failure("package_failed", &err)["error"]["code"],
            "ios_profile_expired"
        );
        // Not an iOS code: the caller's code stays.
        for text in [
            "ios: no colon code",
            "manifest_ios_team_id: bad",
            "IOS_X: upper",
            "ios_: empty",
        ] {
            let err = anyhow::anyhow!("{text}");
            assert_eq!(
                failure("package_failed", &err)["error"]["code"],
                "package_failed",
                "{text}"
            );
        }
    }
}
