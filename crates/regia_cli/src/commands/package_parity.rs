// SPDX-License-Identifier: MPL-2.0
//! `regia package parity` (ADR-8428).
//!
//! Offline diff of two access traces, or two scripted runs with
//! `REGIA_ASSET_TRACE` set. `--classify` is the strace open-trace report.
//! `--dev-still` / `--package-still` pairs compare decoded pixels exactly (ADR-11422,
//! KI-TL-010): one differing RGBA8 pixel fails with `parity_pixel_mismatch`.

use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, ExitCode};
use std::sync::atomic::{AtomicU64, Ordering};

use regia_asset::package_parity::{ParityReport, diff_paths_mode, open_trace_main};

static SEQ: AtomicU64 = AtomicU64::new(0);

/// Exit-1 code of a still pair whose decoded pixels differ (KI-TL-010, ADR-11422).
pub(crate) const PIXEL_MISMATCH_CODE: &str = "parity_pixel_mismatch";

/// Exit-2 code of a still that cannot be read or decoded.
pub(crate) const STILL_UNREADABLE_CODE: &str = "parity_still_unreadable";

const HELP: &str = "\
usage: regia package parity [options]

Compare a dev run with an extracted package along one scripted path.

Examples:
  regia package parity --dev-trace dev.log --dev-root . --package-trace pkg.log --package-root out/pkg
  regia package parity --dev-command 'regia run' --package-command './my_game' --dev-root . --package-root out/pkg --json
  regia package parity --classify --trace run.strace --root out/pkg
  regia package parity --dev-still dev/frame_0060.png --package-still pkg/frame_0060.png

Stills (--dev-still and --package-still, repeat for more pairs, matched in order) are
decoded to RGBA8 and compared pixel by pixel with no tolerance. They may be passed alone
or beside traces or commands.

Proof modes (JSON output):
  --pixels --dev-stills DIR --package-stills DIR [--threshold 0.03]
  --pixels --capture-plan PLAN.json --out NEW_DIR --dev-root DIR --package-root DIR
           --dev-command COMMAND --package-command COMMAND [--system-trace] [--timeout-seconds 900] [--width 1280 --height 720]
  --player-bin PLAYER --dev-bin DEV --forbidden LITERAL_RULES.txt

Exit codes:
  0  the package accounts for every dev open and every still pair matches
  1  a dev open is missing from the package (drift does not fail unless --strict-drift),
     or a still pair differs (parity_pixel_mismatch)
  2  usage error, parity_script_missing, parity_run_failed, parity_still_unreadable, or a
     --report-md or --report-json file that cannot be written

CLI exits parity_script_missing, parity_run_failed, parity_pixel_mismatch and
parity_still_unreadable are not agent error codes.
";

struct Args {
    dev_trace: Option<String>,
    dev_root: Option<String>,
    package_trace: Option<String>,
    package_root: Option<String>,
    dev_command: Option<String>,
    package_command: Option<String>,
    script: Option<String>,
    report_md: Option<String>,
    report_json: Option<String>,
    json: bool,
    strict_drift: bool,
    dev_stills: Vec<String>,
    package_stills: Vec<String>,
}

/// `package parity` for the completion scripts and the command reference. [`run`] reads its own
/// arguments, so the parser of `regia` has no such command.
pub fn reference() -> clap::Command {
    let value = |name: &'static str| clap::Arg::new(name).long(name).value_name("VALUE");
    let switch = |name: &'static str| clap::Arg::new(name).long(name).action(clap::ArgAction::SetTrue);
    clap::Command::new("parity")
        .about("Compare a dev run with an extracted package along one scripted path")
        .args(REFERENCE_VALUES.map(value))
        .args(REFERENCE_SWITCHES.map(switch))
}

const REFERENCE_VALUES: [&str; 25] = [
    "capture-plan",
    "dev-bin",
    "dev-command",
    "dev-root",
    "dev-still",
    "dev-stills",
    "dev-trace",
    "forbidden",
    "height",
    "manifest",
    "out",
    "package-command",
    "package-root",
    "package-still",
    "package-stills",
    "package-trace",
    "player-bin",
    "report-json",
    "report-md",
    "root",
    "script",
    "threshold",
    "timeout-seconds",
    "trace",
    "width",
];

const REFERENCE_SWITCHES: [&str; 6] = [
    "classify",
    "json",
    "markdown",
    "pixels",
    "strict-drift",
    "system-trace",
];

/// Run `package parity`. `args` is everything after those two words.
#[must_use]
pub fn run(args: &[String]) -> ExitCode {
    ExitCode::from(run_code(args) as u8)
}

fn run_code(args: &[String]) -> i32 {
    if let Some(code) = super::package_parity_proof::run(args) {
        return code;
    }
    run_with_io(
        args,
        &mut regia_cli::console::stdout(),
        &mut regia_cli::console::stderr(),
    )
}

fn run_with_io(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    if args.iter().any(|arg| arg == "--help" || arg == "-h") && !args.iter().any(|arg| arg == "--classify") {
        let _ = write!(out, "{HELP}");
        return 0;
    }
    if args.iter().any(|arg| arg == "--classify") {
        let rest: Vec<String> = args
            .iter()
            .filter(|arg| arg.as_str() != "--classify")
            .cloned()
            .collect();
        let (code, stdout, stderr) = open_trace_main(&rest);
        let _ = write!(out, "{stdout}");
        let _ = write!(err, "{stderr}");
        return code;
    }
    let args = match parse(args) {
        Ok(args) => args,
        Err(message) => {
            let _ = writeln!(err, "error: {message}");
            return 2;
        }
    };
    if let Some(script) = &args.script
        && !Path::new(script).is_file()
    {
        let _ = writeln!(err, "error: parity_script_missing: {script}");
        return 2;
    }
    if args.dev_stills.len() != args.package_stills.len() {
        let _ = writeln!(
            err,
            "error: {STILL_UNREADABLE_CODE}: --dev-still and --package-still must be passed the same number of times"
        );
        return 2;
    }
    let stills = if args.dev_stills.is_empty() {
        None
    } else {
        match compare_stills(&args.dev_stills, &args.package_stills, err) {
            Ok(result) => Some(result),
            Err(code) => return code,
        }
    };
    let traces = args.dev_trace.is_some()
        || args.package_trace.is_some()
        || args.dev_command.is_some()
        || args.package_command.is_some();
    if !traces && let Some(stills) = stills {
        return emit_stills_only(&args, &stills, out, err);
    }
    run_traces(&args, stills, out, err)
}

fn run_traces(args: &Args, stills: Option<StillsResult>, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let dev_root = match &args.dev_root {
        Some(path) => path.clone(),
        None => {
            let _ = writeln!(err, "error: --dev-root is required");
            return 2;
        }
    };
    let package_root = match &args.package_root {
        Some(path) => path.clone(),
        None => {
            let _ = writeln!(err, "error: --package-root is required");
            return 2;
        }
    };
    let dev_trace = args.dev_trace.clone().unwrap_or_else(|| temp_trace("dev"));
    let package_trace = args.package_trace.clone().unwrap_or_else(|| temp_trace("pkg"));
    if args.dev_command.is_some() || args.package_command.is_some() {
        let (Some(dev_command), Some(package_command)) = (&args.dev_command, &args.package_command) else {
            let _ = writeln!(
                err,
                "error: --dev-command and --package-command are both required"
            );
            return 2;
        };
        if let Err(code) = run_side(
            dev_command,
            &dev_trace,
            &dev_root,
            args.script.as_deref(),
            "dev",
            err,
        ) {
            return code;
        }
        if let Err(code) = run_side(
            package_command,
            &package_trace,
            &package_root,
            args.script.as_deref(),
            "package",
            err,
        ) {
            return code;
        }
    } else if args.dev_trace.is_none() || args.package_trace.is_none() {
        let _ = writeln!(err, "error: pass both traces, or both commands");
        return 2;
    }
    let report = match diff_paths_mode(
        Path::new(&dev_trace),
        Path::new(&dev_root),
        Path::new(&package_trace),
        Path::new(&package_root),
        args.strict_drift,
    ) {
        Ok(report) => report,
        Err(io_err) => {
            let _ = writeln!(err, "error: {io_err}");
            return 2;
        }
    };
    let stills_code = stills.as_ref().map_or(0, |result| result.code);
    let exit_code = if report.exit_code == 2 {
        2
    } else {
        report.exit_code.max(stills_code)
    };
    emit(args, &report, stills, exit_code, out, err)
}

/// Writes a report file. A failure is reported on `err` and answers exit code 2: a caller that
/// asked for the file must not read an old one, or none, as a pass.
fn write_report(kind: &str, path: &str, bytes: &[u8], err: &mut dyn Write) -> Result<(), i32> {
    write_atomic(Path::new(path), bytes).map_err(|write_err| {
        let _ = writeln!(err, "error: report {kind} {path}: {write_err}");
        2
    })
}

struct StillsResult {
    code: i32,
    rows: Vec<serde_json::Value>,
}

/// The first difference between two decoded stills, or `None` when every pixel matches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StillDiff {
    /// The two images have different dimensions.
    Size { dev: (u32, u32), package: (u32, u32) },
    /// Same dimensions, `count` pixels differ; `first` is the first in row-major order.
    Pixels { count: u64, first: (u32, u32) },
}

/// Compares two RGBA8 images exactly: any channel difference in any pixel is a mismatch.
pub(crate) fn diff_rgba(dev: &image::RgbaImage, package: &image::RgbaImage) -> Option<StillDiff> {
    if dev.dimensions() != package.dimensions() {
        return Some(StillDiff::Size {
            dev: dev.dimensions(),
            package: package.dimensions(),
        });
    }
    let mut count = 0u64;
    let mut first = None;
    for ((x, y, a), b) in dev.enumerate_pixels().zip(package.pixels()) {
        if a != b {
            count += 1;
            if first.is_none() {
                first = Some((x, y));
            }
        }
    }
    first.map(|first| StillDiff::Pixels { count, first })
}

/// Decodes and compares each still pair. Returns `Ok` with exit 0 on a match or 1 on
/// `parity_pixel_mismatch`, or `Err(2)` on `parity_still_unreadable`.
fn compare_stills(dev: &[String], package: &[String], err: &mut dyn Write) -> Result<StillsResult, i32> {
    let mut rows = Vec::new();
    let mut code = 0;
    for (dev_path, package_path) in dev.iter().zip(package) {
        let decoded = (load_still(dev_path), load_still(package_path));
        let (dev_img, package_img) = match decoded {
            (Ok(a), Ok(b)) => (a, b),
            (Err(load_err), _) | (_, Err(load_err)) => {
                let _ = writeln!(err, "error: {STILL_UNREADABLE_CODE}: {load_err}");
                return Err(2);
            }
        };
        let diff = diff_rgba(&dev_img, &package_img);
        let row = match &diff {
            None => serde_json::json!({"dev": dev_path, "package": package_path, "ok": true}),
            Some(StillDiff::Size { dev: d, package: p }) => {
                let _ = writeln!(
                    err,
                    "error: {PIXEL_MISMATCH_CODE}: {dev_path} is {}x{}, {package_path} is {}x{}",
                    d.0, d.1, p.0, p.1
                );
                serde_json::json!({
                    "dev": dev_path, "package": package_path, "ok": false,
                    "code": PIXEL_MISMATCH_CODE, "reason": "size",
                    "dev_size": [d.0, d.1], "package_size": [p.0, p.1],
                })
            }
            Some(StillDiff::Pixels { count, first }) => {
                let _ = writeln!(
                    err,
                    "error: {PIXEL_MISMATCH_CODE}: {dev_path} and {package_path} differ, differing pixels: {count}, first at ({}, {})",
                    first.0, first.1
                );
                serde_json::json!({
                    "dev": dev_path, "package": package_path, "ok": false,
                    "code": PIXEL_MISMATCH_CODE, "reason": "pixels",
                    "differing_pixels": count, "first": [first.0, first.1],
                })
            }
        };
        if diff.is_some() {
            code = 1;
        }
        rows.push(row);
    }
    Ok(StillsResult { code, rows })
}

/// Prints and writes the report of a run with still pairs only. Answers the exit code.
fn emit_stills_only(args: &Args, stills: &StillsResult, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let render = |code: i32| {
        let body = serde_json::json!({
            "ok": code == 0,
            "exit_code": code,
            "stills": stills.rows,
        });
        serde_json::to_string_pretty(&body).unwrap_or_else(|_| "{}".to_string())
    };
    let mut code = stills.code;
    let mut json = render(code);
    if let Some(path) = &args.report_json
        && let Err(failed) = write_report("json", path, format!("{json}\n").as_bytes(), err)
    {
        code = failed;
        json = render(code);
    }
    if args.json {
        let _ = writeln!(out, "{json}");
    } else if stills.code == 0 {
        let _ = writeln!(
            out,
            "package parity: still pairs matched pixel for pixel: {}",
            stills.rows.len()
        );
    }
    code
}

fn load_still(path: &str) -> Result<image::RgbaImage, String> {
    image::open(path)
        .map(|img| img.to_rgba8())
        .map_err(|err| format!("{path}: {err}"))
}

/// Prints and writes the report of a trace comparison. Answers the exit code: `exit_code`, or 2
/// when a report file cannot be written.
fn emit(
    args: &Args,
    report: &ParityReport,
    stills: Option<StillsResult>,
    mut exit_code: i32,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    if let Some(path) = &args.report_md
        && let Err(failed) = write_report("markdown", path, report.markdown.as_bytes(), err)
    {
        exit_code = failed;
    }
    let mut value = report.json_value();
    let stills_summary = stills.map(|stills| {
        let summary = (stills.code == 0, stills.rows.len());
        if let Some(obj) = value.as_object_mut() {
            obj.insert("stills".to_string(), serde_json::Value::Array(stills.rows));
        }
        summary
    });
    let mut render = |code: i32| {
        if let Some(obj) = value.as_object_mut() {
            obj.insert("exit_code".to_string(), serde_json::json!(code));
            obj.insert("ok".to_string(), serde_json::json!(code == 0));
        }
        serde_json::to_string_pretty(&value).unwrap_or_else(|_| "{}".to_string())
    };
    let mut json = render(exit_code);
    if let Some(path) = &args.report_json
        && let Err(failed) = write_report("json", path, format!("{json}\n").as_bytes(), err)
    {
        exit_code = failed;
        json = render(exit_code);
    }
    if args.json {
        let _ = writeln!(out, "{json}");
    } else {
        if let Some((true, count)) = stills_summary {
            let _ = writeln!(
                out,
                "package parity: still pairs matched pixel for pixel: {count}"
            );
        }
        let _ = write!(out, "{}", report.markdown);
    }
    exit_code
}

fn run_side(
    command: &str,
    trace: &str,
    root: &str,
    script: Option<&str>,
    side: &str,
    err: &mut dyn Write,
) -> Result<(), i32> {
    if let Some(parent) = Path::new(trace).parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|io_err| {
            let _ = writeln!(err, "error: parity_run_failed: {side} trace dir: {io_err}");
            2
        })?;
    }
    #[cfg(windows)]
    let mut child = {
        use std::os::windows::process::CommandExt;
        // `Command::arg` escapes inner quotes as `\"`, which cmd.exe does not parse. With
        // `/S /C "<command>"` cmd.exe removes only the outer pair and runs the rest as written.
        let mut cmd = Command::new(regia_core::program::system_program("cmd.exe"));
        cmd.raw_arg(format!("/S /C \"{command}\""));
        cmd
    };
    #[cfg(not(windows))]
    let mut child = {
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg(command);
        cmd
    };
    child.env("REGIA_ASSET_TRACE", trace);
    child.env("REGIA_PARITY_ROOT", root);
    if let Some(script) = script {
        child.env("REGIA_PARITY_SCRIPT", script);
    }
    match child.status() {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => {
            let _ = writeln!(err, "error: parity_run_failed: {side} exited {status}");
            Err(2)
        }
        Err(io_err) => {
            let _ = writeln!(err, "error: parity_run_failed: {side}: {io_err}");
            Err(2)
        }
    }
}

fn parse(args: &[String]) -> Result<Args, String> {
    let mut out = Args {
        dev_trace: None,
        dev_root: None,
        package_trace: None,
        package_root: None,
        dev_command: None,
        package_command: None,
        script: None,
        report_md: None,
        report_json: None,
        json: false,
        strict_drift: false,
        dev_stills: Vec::new(),
        package_stills: Vec::new(),
    };
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        let mut take = || -> Result<String, String> {
            i += 1;
            args.get(i).cloned().ok_or_else(|| format!("{arg} needs a value"))
        };
        match arg.as_str() {
            "--dev-trace" => out.dev_trace = Some(take()?),
            "--dev-root" => out.dev_root = Some(take()?),
            "--package-trace" => out.package_trace = Some(take()?),
            "--package-root" => out.package_root = Some(take()?),
            "--dev-command" => out.dev_command = Some(take()?),
            "--package-command" => out.package_command = Some(take()?),
            "--script" => out.script = Some(take()?),
            "--report-md" => out.report_md = Some(take()?),
            "--report-json" => out.report_json = Some(take()?),
            "--json" => out.json = true,
            "--strict-drift" => out.strict_drift = true,
            "--dev-still" => out.dev_stills.push(take()?),
            "--package-still" => out.package_stills.push(take()?),
            other => return Err(format!("unknown argument {other}")),
        }
        i += 1;
    }
    Ok(out)
}

fn temp_trace(label: &str) -> String {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir()
        .join(format!("regia-parity-{label}-{}-{n}.trace", std::process::id()))
        .display()
        .to_string()
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}-tmp", std::process::id()));
    let tmp = path.with_file_name(name);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let written = fs::write(&tmp, bytes).and_then(|()| fs::rename(&tmp, path));
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written
}

/// Run the offline proof through the same agent handler as package.parity.
pub(super) fn agent_proof(params: &serde_json::Value) -> anyhow::Result<serde_json::Value> {
    regia_agent::package_parity_proof(params).map_err(|error| {
        let code = error
            .data
            .as_ref()
            .and_then(|data| data["code"].as_str())
            .unwrap_or("parity_bad_params");
        anyhow::anyhow!("{code}: {}", error.message)
    })
}

#[cfg(test)]
mod tests {
    use super::{PIXEL_MISMATCH_CODE, STILL_UNREADABLE_CODE, StillDiff, diff_rgba, run_code, run_with_io};

    fn run_captured(args: &[String]) -> (i32, String, String) {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_with_io(args, &mut out, &mut err);
        let stdout = String::from_utf8(out).unwrap_or_else(|e| panic!("{e}"));
        let stderr = String::from_utf8(err).unwrap_or_else(|e| panic!("{e}"));
        (code, stdout, stderr)
    }

    fn still(edit: Option<(u32, u32)>) -> image::RgbaImage {
        let mut img = image::RgbaImage::from_fn(8, 6, |x, y| {
            image::Rgba([(x * 30) as u8, (y * 40) as u8, 128, 255])
        });
        if let Some((x, y)) = edit {
            let px = img.get_pixel_mut(x, y);
            px.0[2] = px.0[2].wrapping_add(1);
        }
        img
    }

    fn write_png(path: &std::path::Path, img: &image::RgbaImage) {
        img.save(path).unwrap_or_else(|err| panic!("{err}"));
    }

    fn stills_args(dev: &std::path::Path, pkg: &std::path::Path) -> Vec<String> {
        vec![
            "--dev-still".to_string(),
            dev.display().to_string(),
            "--package-still".to_string(),
            pkg.display().to_string(),
        ]
    }

    #[test]
    fn ki_tl_010_a_one_pixel_difference_fails_with_parity_pixel_mismatch() {
        let tmp = regia_test_utils::TempDir::new("cli-parity-pixels");
        let dev = tmp.join("dev.png");
        let pkg = tmp.join("pkg.png");
        write_png(&dev, &still(None));
        write_png(&pkg, &still(Some((5, 3))));
        assert_eq!(
            diff_rgba(&still(None), &still(Some((5, 3)))),
            Some(StillDiff::Pixels {
                count: 1,
                first: (5, 3)
            })
        );
        assert_eq!(run_code(&stills_args(&dev, &pkg)), 1);
        let mut json = stills_args(&dev, &pkg);
        json.push("--json".to_string());
        assert_eq!(run_code(&json), 1);
        // The code is lowercase ascii, digits and `_`, and the book page documents it.
        assert!(
            PIXEL_MISMATCH_CODE
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        );
        let page = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../book/agents/package-parity.md"),
        )
        .unwrap_or_else(|err| panic!("{err}"));
        assert!(
            page.contains(PIXEL_MISMATCH_CODE),
            "book page must document the code"
        );
        assert!(
            page.contains(STILL_UNREADABLE_CODE),
            "book page must document the code"
        );
    }

    #[test]
    fn ki_tl_010_a_byte_identical_still_pair_passes() {
        let tmp = regia_test_utils::TempDir::new("cli-parity-pixels-same");
        let dev = tmp.join("dev.png");
        let pkg = tmp.join("pkg.png");
        write_png(&dev, &still(None));
        std::fs::copy(&dev, &pkg).unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(run_code(&stills_args(&dev, &pkg)), 0);
    }

    #[test]
    fn ki_tl_010_a_size_change_or_an_unreadable_still_is_not_a_pass() {
        let tmp = regia_test_utils::TempDir::new("cli-parity-pixels-size");
        let dev = tmp.join("dev.png");
        let pkg = tmp.join("pkg.png");
        write_png(&dev, &still(None));
        write_png(&pkg, &image::RgbaImage::new(8, 7));
        assert_eq!(run_code(&stills_args(&dev, &pkg)), 1);
        std::fs::write(&pkg, b"not a png").unwrap_or_else(|err| panic!("{err}"));
        let (code, _, stderr) = run_captured(&stills_args(&dev, &pkg));
        assert_eq!(code, 2);
        assert!(stderr.contains(STILL_UNREADABLE_CODE), "{stderr}");
        let mut unpaired = stills_args(&dev, &pkg);
        unpaired.truncate(2);
        let (code, _, stderr) = run_captured(&unpaired);
        assert_eq!(code, 2);
        assert!(stderr.contains(STILL_UNREADABLE_CODE), "{stderr}");
    }

    #[test]
    fn ki_tl_010_combined_stills_and_traces_json_is_one_object() {
        let tmp = regia_test_utils::TempDir::new("cli-parity-combined-json");
        let dev = tmp.join("dev");
        let pkg = tmp.join("pkg");
        std::fs::create_dir_all(dev.join("assets")).unwrap_or_else(|err| panic!("{err}"));
        std::fs::create_dir_all(pkg.join("assets")).unwrap_or_else(|err| panic!("{err}"));
        std::fs::write(dev.join("assets/ok.txt"), b"ok").unwrap_or_else(|err| panic!("{err}"));
        std::fs::write(pkg.join("assets/ok.txt"), b"ok").unwrap_or_else(|err| panic!("{err}"));
        let dev_trace = tmp.join("dev.trace");
        let pkg_trace = tmp.join("pkg.trace");
        std::fs::write(&dev_trace, format!("ok open {}/assets/ok.txt\n", dev.display()))
            .unwrap_or_else(|err| panic!("{err}"));
        std::fs::write(&pkg_trace, format!("ok open {}/assets/ok.txt\n", pkg.display()))
            .unwrap_or_else(|err| panic!("{err}"));
        let dev_still = tmp.join("dev.png");
        let pkg_still = tmp.join("pkg.png");
        let report_json = tmp.join("report.json");
        write_png(&dev_still, &still(None));
        write_png(&pkg_still, &still(Some((5, 3))));

        let args = vec![
            "--dev-still".to_string(),
            dev_still.display().to_string(),
            "--package-still".to_string(),
            pkg_still.display().to_string(),
            "--dev-trace".to_string(),
            dev_trace.display().to_string(),
            "--dev-root".to_string(),
            dev.display().to_string(),
            "--package-trace".to_string(),
            pkg_trace.display().to_string(),
            "--package-root".to_string(),
            pkg.display().to_string(),
            "--report-json".to_string(),
            report_json.display().to_string(),
            "--json".to_string(),
        ];
        let (code, stdout, stderr) = run_captured(&args);
        assert_eq!(code, 1, "{stderr}");
        let parsed: serde_json::Value = serde_json::from_str(&stdout)
            .unwrap_or_else(|err| panic!("expected one JSON object ({err}):\n{stdout}"));
        assert_eq!(parsed["ok"], false, "{parsed}");
        assert_eq!(parsed["exit_code"], 1, "{parsed}");
        assert_eq!(parsed["missing"], serde_json::json!([]), "{parsed}");
        assert_eq!(parsed["stills"][0]["ok"], false, "{parsed}");
        assert_eq!(parsed["stills"][0]["code"], PIXEL_MISMATCH_CODE, "{parsed}");
        let written: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&report_json).unwrap_or_else(|err| panic!("{err}")),
        )
        .unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(written, parsed);

        // Exit 2 (unreadable still beside traces) returns immediately with empty stdout.
        std::fs::write(&pkg_still, b"not a png").unwrap_or_else(|err| panic!("{err}"));
        let (code, stdout, stderr) = run_captured(&args);
        assert_eq!(code, 2);
        assert!(stdout.is_empty(), "exit 2 must emit no JSON on stdout: {stdout}");
        assert!(stderr.contains(STILL_UNREADABLE_CODE), "{stderr}");
    }

    /// A report the caller asked for and did not get is a failed run, not a pass, in every mode;
    /// a failed write leaves no temporary file.
    #[test]
    fn a_report_that_cannot_be_written_exits_2() {
        let tmp = regia_test_utils::TempDir::new("cli-parity-report");
        let image = tmp.join("still.png");
        write_png(&image, &still(None));
        let trace = tmp.join("empty.trace");
        std::fs::write(&trace, b"").unwrap_or_else(|err| panic!("{err}"));
        // A folder at the report's name: the temporary file is written, the rename fails.
        let target = tmp.join("report");
        std::fs::create_dir_all(target.join("held")).unwrap_or_else(|err| panic!("{err}"));
        let text = |path: &std::path::Path| path.display().to_string();
        let traces: Vec<String> = [
            ("--dev-trace", text(&trace)),
            ("--dev-root", text(tmp.path())),
            ("--package-trace", text(&trace)),
            ("--package-root", text(tmp.path())),
        ]
        .into_iter()
        .flat_map(|(flag, value)| [flag.to_string(), value])
        .collect();
        let stills = stills_args(&image, &image);
        for (mode, flag) in [
            (&stills, "--report-json"),
            (&stills, "--report-md"),
            (&traces, "--report-json"),
            (&traces, "--report-md"),
        ] {
            let mut args = mode.clone();
            args.push("--json".to_string());
            assert_eq!(run_captured(&args).0, 0, "the comparison itself passes");
            args.extend([flag.to_string(), text(&target)]);
            let (code, stdout, stderr) = run_captured(&args);
            if mode.len() == stills.len() && flag == "--report-md" {
                // Stills alone have no markdown report to write.
                continue;
            }
            assert_eq!(code, 2, "{flag}: {stderr}");
            assert!(stderr.contains("report"), "{stderr}");
            let body: serde_json::Value =
                serde_json::from_str(&stdout).unwrap_or_else(|err| panic!("{err}: {stdout}"));
            assert_eq!(body["exit_code"], 2, "{body}");
            assert_eq!(body["ok"], false, "{body}");
        }
        let left: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap_or_else(|err| panic!("{err}"))
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with("-tmp"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    #[test]
    fn help_lists_usage_examples_and_exit_codes() {
        let code = run_code(&["--help".to_string()]);
        assert_eq!(code, 0);
    }

    #[test]
    fn offline_diff_exits_when_a_dev_open_is_missing() {
        let tmp = regia_test_utils::TempDir::new("cli-parity");
        let dev = tmp.join("dev");
        let pkg = tmp.join("pkg");
        std::fs::create_dir_all(dev.join("assets")).unwrap_or_else(|err| panic!("{err}"));
        std::fs::create_dir_all(&pkg).unwrap_or_else(|err| panic!("{err}"));
        std::fs::write(dev.join("assets/needed.txt"), b"needed").unwrap_or_else(|err| panic!("{err}"));
        let dev_trace = tmp.join("dev.trace");
        let pkg_trace = tmp.join("pkg.trace");
        std::fs::write(
            &dev_trace,
            format!("ok open {}/assets/needed.txt\n", dev.display()),
        )
        .unwrap_or_else(|err| panic!("{err}"));
        std::fs::write(&pkg_trace, b"").unwrap_or_else(|err| panic!("{err}"));
        let code = run_code(&[
            "--dev-trace".to_string(),
            dev_trace.display().to_string(),
            "--dev-root".to_string(),
            dev.display().to_string(),
            "--package-trace".to_string(),
            pkg_trace.display().to_string(),
            "--package-root".to_string(),
            pkg.display().to_string(),
            "--json".to_string(),
        ]);
        assert_eq!(code, 1);
    }

    /// A side command with inner quotes (a quoted assignment and a quoted path containing a
    /// space) reaches the platform shell unchanged.
    #[test]
    fn scripted_side_keeps_inner_quotes_of_the_command() {
        let tmp = regia_test_utils::TempDir::new("cli-parity-side");
        let marker = tmp.join("with space").join("ran.txt");
        std::fs::create_dir_all(tmp.join("with space")).unwrap_or_else(|err| panic!("{err}"));
        let command = if cfg!(windows) {
            format!("set \"PARITY_SIDE=1\" && echo ok> \"{}\"", marker.display())
        } else {
            format!("PARITY_SIDE=1 && echo ok > '{}'", marker.display())
        };
        let trace = tmp.join("side.trace").display().to_string();
        let root = tmp.display().to_string();
        let mut err = Vec::new();
        assert_eq!(
            super::run_side(&command, &trace, &root, None, "dev", &mut err),
            Ok(()),
            "{}",
            String::from_utf8_lossy(&err)
        );
        assert!(marker.is_file(), "the quoted command did not run as written");
    }
}
