// SPDX-License-Identifier: MPL-2.0
//! Windows half of the plain-cargo account remap (ADR-10606).
//!
//! Unix cargo runs `.cargo/remap-rustc` (the shell script). Windows cargo runs
//! `.cargo/remap-rustc.exe`, built from this file, because the configured wrapper
//! path has no `.exe` suffix and Rust tries that name first when the file exists.
//! Keep the prefix rules in step with the shell script: last matching
//! `--remap-path-prefix` wins, and a from-prefix already on the command line is
//! not appended again.
//!
//! Build (do not add this file to the workspace; it must exist before cargo runs):
//! `rustc --edition 2024 --target x86_64-pc-windows-gnu -C opt-level=z -C panic=abort -C lto=true --out-dir .cargo tools/remap-rustc/main.rs`
//! then name the output `.cargo/remap-rustc.exe`.

use std::ffi::{OsStr, OsString};
use std::process::Command;

fn main() {
    let mut args: Vec<OsString> = std::env::args_os().skip(1).collect();
    if args.is_empty() {
        eprintln!("remap-rustc: missing rustc path");
        std::process::exit(2);
    }
    let rustc = args.remove(0);
    if let Some(home) = std::env::var_os("HOME") {
        append_home(&mut args, &home);
    }
    if let Some(profile) = std::env::var_os("USERPROFILE") {
        append_home(&mut args, &profile);
        if let Some(text) = profile.to_str()
            && text.contains('\\')
        {
            append_home(&mut args, OsStr::new(&text.replace('\\', "/")));
        }
    }
    if std::env::var_os("REGIA_REMAP_RUSTC_DRY_RUN").is_some_and(|value| value == "1") {
        let mut out = Vec::new();
        write_cstr(&mut out, &rustc);
        for arg in &args {
            write_cstr(&mut out, arg);
        }
        let mut stdout = std::io::stdout().lock();
        let _ = std::io::Write::write_all(&mut stdout, &out);
        std::process::exit(0);
    }
    exec_rustc(&rustc, &args);
}

/// Append `--remap-path-prefix=<dir>=/builder` when `dir` is not already a from-prefix.
fn append_home(args: &mut Vec<OsString>, raw: &OsStr) {
    let Some(text) = raw.to_str() else {
        return;
    };
    let Some(dir) = normalize_dir(text) else {
        return;
    };
    if has_from(args, &dir) {
        return;
    }
    args.push(OsString::from(format!("--remap-path-prefix={dir}=/builder")));
}

/// Strip trailing slashes. Root `/` and `\` are not prefixes.
fn normalize_dir(raw: &str) -> Option<String> {
    if raw.is_empty() {
        return None;
    }
    let mut dir = raw.to_string();
    while dir.len() > 1 && (dir.ends_with('/') || dir.ends_with('\\')) {
        dir.pop();
    }
    if dir.is_empty() || dir == "/" || dir == "\\" {
        return None;
    }
    Some(dir)
}

fn has_from(args: &[OsString], dir: &str) -> bool {
    args.iter().any(|arg| prefix_from(arg).as_deref() == Some(dir))
}

fn prefix_from(arg: &OsStr) -> Option<String> {
    let text = arg.to_str()?;
    let rest = text.strip_prefix("--remap-path-prefix=")?;
    let (from, _) = rest.split_once('=')?;
    normalize_dir(from)
}

fn write_cstr(out: &mut Vec<u8>, value: &OsStr) {
    out.extend_from_slice(value.to_string_lossy().as_bytes());
    out.push(0);
}

fn exec_rustc(rustc: &OsStr, args: &[OsString]) -> ! {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = Command::new(rustc).args(args).exec();
        eprintln!("remap-rustc: exec {}: {err}", rustc.to_string_lossy());
        std::process::exit(127);
    }
    #[cfg(not(unix))]
    {
        match Command::new(rustc).args(args).status() {
            Ok(status) => std::process::exit(status.code().unwrap_or(1)),
            Err(err) => {
                eprintln!("remap-rustc: spawn {}: {err}", rustc.to_string_lossy());
                std::process::exit(127);
            }
        }
    }
}
