// SPDX-License-Identifier: MPL-2.0
//! `cargo xtask dist-size`: archive bytes, unpacked bytes and the largest files (ADR-16417).
//!
//! The archive is a POSIX ustar of the install tree. `cargo xtask dist` bundles another binary,
//! so this command builds `regia` and `regia-editor` itself, or reads a tree passed with
//! `--from`. The cargo line and the artifact directory are the ones [`crate::dist`] already uses
//! for that target (`x86_64-pc-windows-msvc` for Windows, `aarch64-apple-darwin` for macOS, the
//! host `release` directory for Linux). `--check` does not fail until three recordings exist.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use clap::Args as ClapArgs;
use serde::{Deserialize, Serialize};

use crate::measure::{self, enforced, not_enforced_line, over_budget, record_ceiling};

/// Where the budgets live, relative to the workspace root.
pub const BUDGET_FILE: &str = "docs/ci/dist-size.toml";

/// Arguments of `cargo xtask dist-size`.
#[derive(ClapArgs, Debug, Clone)]
pub struct Args {
    /// `linux`, `windows` or `macos` (default `linux`).
    #[arg(long, default_value = "linux")]
    pub target: String,
    /// Measure this directory instead of building.
    #[arg(long)]
    pub from: Option<PathBuf>,
    /// Print JSON on stdout.
    #[arg(long)]
    pub json: bool,
    /// Compare with [`BUDGET_FILE`]. Exit 0 until three recordings exist.
    #[arg(long)]
    pub check: bool,
    /// Store this measurement. The ceiling stays at the first recording.
    #[arg(long)]
    pub update: bool,
}

/// One target's stored size.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Row {
    /// `linux`, `windows` or `macos`.
    pub target: String,
    /// Percent added to the previous recording once the bar is enforced.
    pub tolerance_percent: u32,
    /// Archive bytes of the first recording. Not raised later.
    pub ceiling_archive_bytes: u64,
    /// Unpacked bytes of the first recording. Not raised later.
    pub ceiling_unpacked_bytes: u64,
    /// How many releases have been stored.
    pub recordings: u32,
    /// The latest archive size.
    pub archive_bytes: u64,
    /// The latest unpacked size.
    pub unpacked_bytes: u64,
}

/// The file `docs/ci/dist-size.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Store {
    /// Schema version.
    pub format_version: u32,
    /// Recordings required before a miss fails.
    pub enforce_after: u32,
    /// One row per target.
    #[serde(default, rename = "row")]
    pub rows: Vec<Row>,
}

impl Default for Store {
    fn default() -> Self {
        Self {
            format_version: 1,
            enforce_after: measure::ENFORCE_AFTER,
            rows: Vec::new(),
        }
    }
}

/// Bytes of one file in the tree, relative path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Largest {
    /// Path relative to the tree root, `/` separated.
    pub path: String,
    /// File length.
    pub bytes: u64,
}

/// What a tree measures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeMeasure {
    /// Ustar archive length, including the two zero blocks.
    pub archive_bytes: u64,
    /// Sum of regular-file lengths.
    pub unpacked_bytes: u64,
    /// Up to 20 files, largest first.
    pub largest: Vec<Largest>,
    /// The ustar bytes.
    pub archive: Vec<u8>,
}

/// Why `host_os` (`std::env::consts::OS`) will not build `target`, as `code: reason`.
///
/// `None` when the release packaging can build that target here. macOS off macOS is
/// `mac_owed` (the Apple target is not cross-compiled). Linux off Linux is
/// `build_unavailable`. Windows is built the way [`crate::dist::build_command`] builds it,
/// including `cargo xwin` off Windows, so this returns `None` for `windows`.
#[must_use]
pub fn install_refusal(target: &str, host_os: &str) -> Option<&'static str> {
    match (target, host_os) {
        ("macos", os) if os != "macos" => {
            Some("mac_owed: the macOS install (aarch64-apple-darwin) is built on macOS")
        }
        ("linux", os) if os != "linux" => Some("build_unavailable: the Linux install is built on Linux"),
        _ => None,
    }
}

/// The agent code of [`install_refusal`] for this process's host, or `None` when it will build.
#[must_use]
pub fn host_block(target: &str) -> Option<&'static str> {
    match install_refusal(target, std::env::consts::OS) {
        Some(reason) if reason.starts_with("mac_owed") => Some("mac_owed"),
        Some(_) => Some("build_unavailable"),
        None => None,
    }
}

/// Cargo invocation that produces the `regia` and `regia-editor` install for `target`.
#[derive(Debug)]
struct InstallBuild {
    /// `cargo` or `cargo-xwin`.
    tool: &'static str,
    /// Program to run. Packaging invokes `cargo` for `cargo-xwin` (`cargo xwin ...`).
    program: String,
    /// Arguments, including the `xwin` subcommand when `tool` is `cargo-xwin`.
    args: Vec<String>,
    /// Directory of the binaries, relative to the cargo target directory.
    artifact_rel: String,
    /// File names copied into the measured tree.
    binaries: Vec<String>,
}

impl InstallBuild {
    fn command_line(&self) -> String {
        let mut line = self.program.clone();
        for arg in &self.args {
            line.push(' ');
            line.push_str(arg);
        }
        line
    }
}

/// The editor and engine binaries, in packaging's `<package>:<bin>` form.
fn engine_editor_bins() -> Result<Vec<crate::dist::BinSpec>, String> {
    ["regia_cli:regia", "regia_editor:regia-editor"]
        .into_iter()
        .map(|text| crate::dist::BinSpec::parse(text).map_err(|err| format!("build_unavailable: {err}")))
        .collect()
}

/// Selects the packaging build for `target` on `host_os`.
///
/// Windows uses [`crate::dist::build_command`]. Linux and macOS use [`crate::dist::host_cargo_build`]
/// (no `--target` on Linux; `aarch64-apple-darwin` on macOS). The artifact directory is
/// [`crate::dist::artifact_rel`], the same `<triple>/<profile>` join [`crate::dist::plan`] uses.
///
/// # Errors
///
/// The [`install_refusal`] reason when this host does not build `target`, or
/// `build_unavailable: ...` when the target name is unknown or the Windows command cannot be built.
fn select_install_build(target: &str, host_os: &str) -> Result<InstallBuild, String> {
    if let Some(reason) = install_refusal(target, host_os) {
        return Err(reason.to_string());
    }
    let bins = engine_editor_bins()?;
    let profile = "release";
    match target {
        "linux" => Ok(from_host_cargo(&bins, None, profile)),
        "windows" => {
            let command =
                crate::dist::build_command(crate::dist::Target::Windows, host_os, profile, &bins, false)
                    .map_err(|err| format!("build_unavailable: {err}"))?;
            Ok(InstallBuild {
                tool: command.tool,
                program: command.program,
                args: command.args,
                artifact_rel: crate::dist::artifact_rel(Some(crate::dist::Target::Windows.triple()), profile),
                binaries: bins
                    .iter()
                    .map(|spec| crate::dist::Target::Windows.binary_file(&spec.bin))
                    .collect(),
            })
        }
        "macos" => Ok(from_host_cargo(
            &bins,
            Some(crate::dist::MACOS_INSTALL_TRIPLE),
            profile,
        )),
        other => Err(format!("build_unavailable: unknown target {other}")),
    }
}

/// A host `cargo build` whose binaries land in [`crate::dist::artifact_rel`].
fn from_host_cargo(bins: &[crate::dist::BinSpec], triple: Option<&str>, profile: &str) -> InstallBuild {
    let command = crate::dist::host_cargo_build(profile, triple, bins);
    InstallBuild {
        tool: command.tool,
        program: command.program,
        args: command.args,
        artifact_rel: crate::dist::artifact_rel(triple, profile),
        binaries: bins.iter().map(|spec| spec.bin.clone()).collect(),
    }
}

/// Measure `dir`: regular files only, symlinks skipped, paths sorted.
///
/// # Errors
///
/// `dist_size_unreadable` when a directory entry cannot be read. `dist_size_empty` when the
/// tree has no files.
pub fn measure_dir(dir: &Path) -> Result<TreeMeasure, String> {
    let mut files = Vec::new();
    collect_files(dir, dir, &mut files)?;
    if files.is_empty() {
        return Err("dist_size_empty".to_string());
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let unpacked_bytes = files.iter().map(|(_, len, _)| *len).sum();
    let mut largest: Vec<Largest> = files
        .iter()
        .map(|(path, len, _)| Largest {
            path: path.clone(),
            bytes: *len,
        })
        .collect();
    largest.sort_by(|a, b| b.bytes.cmp(&a.bytes).then(a.path.cmp(&b.path)));
    largest.truncate(20);
    let archive = pack_ustar(&files)?;
    Ok(TreeMeasure {
        archive_bytes: u64::try_from(archive.len()).unwrap_or(u64::MAX),
        unpacked_bytes,
        largest,
        archive,
    })
}

/// `Ok` while the bar is not enforced or the size is inside it.
pub fn verdict(measured: &TreeMeasure, row: Option<&Row>) -> std::result::Result<String, String> {
    let recordings = row.map(|row| row.recordings).unwrap_or(0);
    if !enforced(recordings) {
        return Ok(not_enforced_line(recordings));
    }
    let Some(row) = row else {
        return Ok(not_enforced_line(0));
    };
    let archive_over = over_budget(
        measured.archive_bytes,
        row.archive_bytes,
        row.tolerance_percent,
        row.ceiling_archive_bytes,
    );
    let unpacked_over = over_budget(
        measured.unpacked_bytes,
        row.unpacked_bytes,
        row.tolerance_percent,
        row.ceiling_unpacked_bytes,
    );
    if archive_over || unpacked_over {
        Err(format!(
            "over_budget: archive {} (recorded {}, ceiling {}), unpacked {} (recorded {}, ceiling {})",
            measured.archive_bytes,
            row.archive_bytes,
            row.ceiling_archive_bytes,
            measured.unpacked_bytes,
            row.unpacked_bytes,
            row.ceiling_unpacked_bytes
        ))
    } else {
        Ok(format!("within_budget ({recordings} recordings)"))
    }
}

/// Store `measured` on `target`. The ceiling is set only when it is still zero.
#[must_use]
pub fn update_row(store: &mut Store, target: &str, measured: &TreeMeasure) -> Row {
    if let Some(row) = store.rows.iter_mut().find(|row| row.target == target) {
        row.ceiling_archive_bytes = record_ceiling(row.ceiling_archive_bytes, measured.archive_bytes);
        row.ceiling_unpacked_bytes = record_ceiling(row.ceiling_unpacked_bytes, measured.unpacked_bytes);
        row.archive_bytes = measured.archive_bytes;
        row.unpacked_bytes = measured.unpacked_bytes;
        row.recordings = row.recordings.saturating_add(1);
        return row.clone();
    }
    let row = Row {
        target: target.to_string(),
        tolerance_percent: 5,
        ceiling_archive_bytes: measured.archive_bytes,
        ceiling_unpacked_bytes: measured.unpacked_bytes,
        recordings: 1,
        archive_bytes: measured.archive_bytes,
        unpacked_bytes: measured.unpacked_bytes,
    };
    store.rows.push(row.clone());
    row
}

/// Read a store file. A missing file is an empty store.
///
/// # Errors
///
/// `dist_size_unreadable` when the file exists and is not the schema.
pub fn load_store(path: &Path) -> Result<Store, String> {
    if !path.exists() {
        return Ok(Store::default());
    }
    let text = std::fs::read_to_string(path).map_err(|err| format!("dist_size_unreadable: {err}"))?;
    toml::from_str(&text).map_err(|err| format!("dist_size_unreadable: {err}"))
}

/// Write `store` atomically.
///
/// # Errors
///
/// The OS error text when the temp file cannot be renamed into place.
pub fn save_store(path: &Path, store: &Store) -> Result<(), String> {
    let text = toml::to_string_pretty(store).map_err(|err| err.to_string())?;
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, text).map_err(|err| err.to_string())?;
    std::fs::rename(&tmp, path).map_err(|err| err.to_string())
}

/// Run the command.
pub fn run(root: &Path, args: &Args) -> ExitCode {
    if args.from.is_none()
        && let Some(reason) = install_refusal(&args.target, std::env::consts::OS)
    {
        let code = reason.split_once(':').map(|(code, _)| code).unwrap_or(reason);
        eprintln!("{code}");
        eprintln!("dist-size: {reason}");
        return ExitCode::SUCCESS;
    }
    let dir = if let Some(from) = &args.from {
        from.clone()
    } else {
        match build_install(root, &args.target) {
            Ok(dir) => dir,
            Err(err) => {
                eprintln!("{err}");
                return ExitCode::from(1);
            }
        }
    };
    let measured = match measure_dir(&dir) {
        Ok(measured) => measured,
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::from(1);
        }
    };
    let budget = root.join(BUDGET_FILE);
    let mut store = match load_store(&budget) {
        Ok(store) => store,
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::from(1);
        }
    };
    let row = store.rows.iter().find(|row| row.target == args.target).cloned();
    if args.check {
        match verdict(&measured, row.as_ref()) {
            Ok(line) => println!("{line}"),
            Err(err) => {
                eprintln!("{err}");
                return ExitCode::from(1);
            }
        }
    }
    if args.update {
        let _row = update_row(&mut store, &args.target, &measured);
        if let Err(err) = save_store(&budget, &store) {
            eprintln!("dist_size_unreadable");
            eprintln!("dist-size: {err}");
            return ExitCode::from(1);
        }
    }
    if args.json {
        let largest: Vec<_> = measured
            .largest
            .iter()
            .map(|file| serde_json::json!({"path": file.path, "bytes": file.bytes}))
            .collect();
        println!(
            "{}",
            serde_json::json!({
                "target": args.target,
                "archive_bytes": measured.archive_bytes,
                "unpacked_bytes": measured.unpacked_bytes,
                "largest": largest,
            })
        );
    } else if !args.check {
        println!(
            "dist-size: archive {} unpacked {}",
            measured.archive_bytes, measured.unpacked_bytes
        );
        for file in &measured.largest {
            println!("  {} {}", file.bytes, file.path);
        }
    }
    ExitCode::SUCCESS
}

fn build_install(root: &Path, target: &str) -> Result<PathBuf, String> {
    let build = select_install_build(target, std::env::consts::OS)?;
    if let Some(reason) = cross_tool_missing(&build) {
        return Err(reason);
    }
    // The cargo that runs xtask (`CARGO`), so a nested build uses the same toolchain.
    let program = std::env::var_os("CARGO").unwrap_or_else(|| build.program.clone().into());
    let mut command = Command::new(program);
    command.args(&build.args).current_dir(root);
    if target == "macos" {
        // Same minimum the macOS package exports, so the measured binary is that build.
        command.env("MACOSX_DEPLOYMENT_TARGET", crate::dist::MACOS_DEPLOYMENT_TARGET);
    }
    let status = command
        .status()
        .map_err(|err| format!("build_unavailable: {err}"))?;
    if !status.success() {
        let code = status
            .code()
            .map(|code| code.to_string())
            .unwrap_or_else(|| "signal".to_string());
        return Err(format!(
            "build_unavailable: {} exited {code}",
            build.command_line()
        ));
    }
    let target_dir = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("target"));
    // Same directory `dist` reads: `<target-dir>/<triple>/<profile>`, or `<target-dir>/release`
    // for a host build that passes no `--target`.
    let release = target_dir.join(&build.artifact_rel);
    let stage = stage_dir()?;
    for name in &build.binaries {
        let from = release.join(name);
        std::fs::copy(&from, stage.join(name))
            .map_err(|err| format!("dist_size_unreadable: {}: {err}", from.display()))?;
    }
    Ok(stage)
}

/// `cargo-xwin` is how packaging builds Windows off Windows. A host without it cannot build
/// that target; say so instead of starting a cargo error with no reason.
fn cross_tool_missing(build: &InstallBuild) -> Option<String> {
    if build.tool != "cargo-xwin" {
        return None;
    }
    let program = std::env::var_os("CARGO").unwrap_or_else(|| build.program.clone().into());
    let probe = Command::new(program).args(["xwin", "--version"]).output();
    match probe {
        Ok(output) if output.status.success() => None,
        Ok(output) => Some(format!(
            "build_unavailable: cargo-xwin is not available (status {}); the Windows install ({}) is built with cargo xwin off Windows",
            output.status,
            crate::dist::Target::Windows.triple()
        )),
        Err(err) => Some(format!(
            "build_unavailable: cargo-xwin is not available ({err}); the Windows install ({}) is built with cargo xwin off Windows",
            crate::dist::Target::Windows.triple()
        )),
    }
}

fn collect_files(root: &Path, dir: &Path, out: &mut Vec<(String, u64, Vec<u8>)>) -> Result<(), String> {
    let entries = std::fs::read_dir(dir).map_err(|err| format!("dist_size_unreadable: {err}"))?;
    for entry in entries {
        let entry = entry.map_err(|err| format!("dist_size_unreadable: {err}"))?;
        let path = entry.path();
        let kind = entry
            .file_type()
            .map_err(|err| format!("dist_size_unreadable: {err}"))?;
        if kind.is_symlink() {
            continue;
        }
        if kind.is_dir() {
            collect_files(root, &path, out)?;
            continue;
        }
        if !kind.is_file() {
            continue;
        }
        let rel = path
            .strip_prefix(root)
            .map_err(|err| err.to_string())?
            .components()
            .map(|component| component.as_os_str().to_string_lossy().to_string())
            .collect::<Vec<_>>()
            .join("/");
        let mut body = Vec::new();
        File::open(&path)
            .and_then(|mut file| file.read_to_end(&mut body))
            .map_err(|err| format!("dist_size_unreadable: {err}"))?;
        let len = u64::try_from(body.len()).unwrap_or(u64::MAX);
        out.push((rel, len, body));
    }
    Ok(())
}

/// Pack `(relative path, length, bytes)` as ustar. `length` must match `bytes.len()`.
fn pack_ustar(files: &[(String, u64, Vec<u8>)]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    for (name, len, body) in files {
        if u64::try_from(body.len()).unwrap_or(u64::MAX) != *len {
            return Err("dist_size_unreadable".to_string());
        }
        out.extend(ustar_header(name, *len)?);
        out.extend(body);
        let pad = (512 - (body.len() % 512)) % 512;
        out.extend(std::iter::repeat_n(0u8, pad));
    }
    out.extend(std::iter::repeat_n(0u8, 1024));
    Ok(out)
}

fn ustar_header(path: &str, size: u64) -> Result<[u8; 512], String> {
    let (name, prefix) = split_name(path)?;
    let mut header = [0u8; 512];
    header[..name.len()].copy_from_slice(name.as_bytes());
    put_octal(&mut header[100..108], 0o644, 7);
    put_octal(&mut header[108..116], 0, 7);
    put_octal(&mut header[116..124], 0, 7);
    put_octal(&mut header[124..136], size, 11);
    put_octal(&mut header[136..148], 0, 11);
    header[148..156].fill(b' ');
    header[156] = b'0';
    header[257..262].copy_from_slice(b"ustar");
    header[263..265].copy_from_slice(b"00");
    if !prefix.is_empty() {
        header[345..345 + prefix.len()].copy_from_slice(prefix.as_bytes());
    }
    let sum: u32 = header.iter().map(|byte| u32::from(*byte)).sum();
    let digits = format!("{sum:06o}");
    header[148..154].copy_from_slice(digits.as_bytes());
    header[154] = 0;
    header[155] = b' ';
    Ok(header)
}

fn put_octal(buf: &mut [u8], value: u64, digits: usize) {
    let mut rest = value;
    let mut left = digits;
    while left > 0 {
        left -= 1;
        let digit = u8::try_from(rest & 7).unwrap_or(0);
        rest >>= 3;
        buf[left] = b'0' + digit;
    }
    if digits < buf.len() {
        buf[digits] = 0;
    }
}

/// A fresh directory for the release binaries this command copies. Not a test helper: the
/// command runs outside `cargo test`.
fn stage_dir() -> Result<PathBuf, String> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("regia-dist-size-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).map_err(|err| format!("dist_size_unreadable: {err}"))?;
    Ok(dir)
}

fn split_name(path: &str) -> Result<(String, String), String> {
    if path.len() <= 100 {
        return Ok((path.to_string(), String::new()));
    }
    let (prefix, name) = path
        .rsplit_once('/')
        .ok_or_else(|| format!("dist_size_unreadable: {path} does not fit a ustar name"))?;
    if name.len() > 100 || prefix.len() > 155 {
        return Err(format!("dist_size_unreadable: {path} does not fit a ustar name"));
    }
    Ok((name.to_string(), prefix.to_string()))
}

/// Read back file bodies from an archive this module wrote. Used by the tests.
pub fn unpack_ustar(archive: &[u8]) -> Result<Vec<(String, Vec<u8>)>, String> {
    let mut out = Vec::new();
    let mut at = 0;
    while at + 512 <= archive.len() {
        let header = &archive[at..at + 512];
        if header.iter().all(|byte| *byte == 0) {
            break;
        }
        let name_end = header[..100].iter().position(|byte| *byte == 0).unwrap_or(100);
        let mut name = String::from_utf8_lossy(&header[..name_end]).to_string();
        let prefix_end = header[345..500].iter().position(|byte| *byte == 0).unwrap_or(155);
        let prefix = String::from_utf8_lossy(&header[345..345 + prefix_end]).to_string();
        if !prefix.is_empty() {
            name = format!("{prefix}/{name}");
        }
        let size = parse_octal(&header[124..136])?;
        at += 512;
        let size_usize = usize::try_from(size).map_err(|_| "dist_size_unreadable".to_string())?;
        if at + size_usize > archive.len() {
            return Err("dist_size_unreadable".to_string());
        }
        out.push((name, archive[at..at + size_usize].to_vec()));
        let pad = (512 - (size_usize % 512)) % 512;
        at += size_usize + pad;
    }
    Ok(out)
}

fn parse_octal(bytes: &[u8]) -> Result<u64, String> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| "dist_size_unreadable".to_string())?
        .trim_matches(|ch: char| ch == '\0' || ch.is_whitespace());
    u64::from_str_radix(text, 8).map_err(|_| "dist_size_unreadable".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tree_of_25_files_packs_and_lists_20() {
        let dir = regia_test_utils::unique_temp_dir("dist-size");
        let nested = dir.join("bin");
        std::fs::create_dir_all(&nested).expect("dir");
        for index in 0..25 {
            let name = format!("f{index:02}");
            let body = vec![u8::try_from(index).unwrap_or(0); 10 + index];
            std::fs::write(nested.join(&name), &body).expect("write");
        }
        let measured = measure_dir(&dir).expect("measure");
        assert_eq!(measured.largest.len(), 20);
        assert!(measured.largest[0].bytes >= measured.largest[19].bytes);
        let unpacked: u64 = (0..25).map(|index| u64::try_from(10 + index).unwrap_or(0)).sum();
        assert_eq!(measured.unpacked_bytes, unpacked);
        let files = unpack_ustar(&measured.archive).expect("unpack");
        assert_eq!(files.len(), 25);
        let sum: u64 = files
            .iter()
            .map(|(_, body)| u64::try_from(body.len()).unwrap_or(0))
            .sum();
        assert_eq!(sum, unpacked);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_ceiling_is_the_first_recording_and_check_waits() {
        let measured = TreeMeasure {
            archive_bytes: 100,
            unpacked_bytes: 80,
            largest: Vec::new(),
            archive: Vec::new(),
        };
        let mut store = Store::default();
        let first = update_row(&mut store, "linux", &measured);
        assert_eq!(first.ceiling_archive_bytes, 100);
        assert_eq!(
            verdict(&measured, Some(&first)).expect("open"),
            "recorded, not enforced (1/3)"
        );
        let later = TreeMeasure {
            archive_bytes: 140,
            unpacked_bytes: 80,
            largest: Vec::new(),
            archive: Vec::new(),
        };
        let second = update_row(&mut store, "linux", &later);
        assert_eq!(second.ceiling_archive_bytes, 100);
        assert_eq!(second.archive_bytes, 140);
        assert_eq!(second.recordings, 2);
        assert_eq!(host_block("linux").is_none(), cfg!(target_os = "linux"));
        assert_eq!(host_block("macos").is_none(), cfg!(target_os = "macos"));
        // Windows follows the packaging build, including cargo-xwin off Windows.
        assert!(host_block("windows").is_none());
    }

    #[test]
    fn install_builds_use_the_packaging_triples_and_name_the_refusal() {
        let linux = select_install_build("linux", "linux").expect("linux");
        assert_eq!(linux.tool, "cargo");
        assert_eq!(linux.artifact_rel, "release");
        assert!(!linux.args.iter().any(|arg| arg == "--target"));
        assert_eq!(
            linux.binaries,
            vec!["regia".to_string(), "regia-editor".to_string()]
        );
        assert!(linux.command_line().contains("-p regia_cli"));
        assert!(linux.command_line().contains("--bin regia-editor"));

        let macos = select_install_build("macos", "macos").expect("macos");
        assert_eq!(
            macos.artifact_rel,
            crate::dist::artifact_rel(Some(crate::dist::MACOS_INSTALL_TRIPLE), "release")
        );
        let macos_bins = engine_editor_bins().expect("bins");
        assert_eq!(
            macos.command_line(),
            crate::dist::host_cargo_build("release", Some(crate::dist::MACOS_INSTALL_TRIPLE), &macos_bins)
                .display()
        );
        assert_eq!(macos.binaries, linux.binaries);

        let windows = select_install_build("windows", "windows").expect("windows");
        assert_eq!(windows.tool, "cargo");
        assert_eq!(windows.artifact_rel, "x86_64-pc-windows-msvc/release");
        assert!(
            windows
                .args
                .windows(2)
                .any(|pair| pair == ["--target", "x86_64-pc-windows-msvc"])
        );
        assert_eq!(
            windows.binaries,
            vec!["regia.exe".to_string(), "regia-editor.exe".to_string()]
        );
        assert_eq!(windows.args.first().map(String::as_str), Some("build"));

        let cross = select_install_build("windows", "linux").expect("xwin");
        assert_eq!(cross.tool, "cargo-xwin");
        assert_eq!(cross.artifact_rel, windows.artifact_rel);
        assert_eq!(
            cross.command_line(),
            "cargo xwin build --profile release --target x86_64-pc-windows-msvc -p regia_cli -p regia_editor --bin regia --bin regia-editor"
        );

        let macos_off = select_install_build("macos", "linux").expect_err("no apple cross");
        assert!(macos_off.starts_with("mac_owed:"), "{macos_off}");
        assert!(macos_off.contains("aarch64-apple-darwin"), "{macos_off}");
        let linux_off = select_install_build("linux", "macos").expect_err("no linux cross");
        assert!(linux_off.starts_with("build_unavailable:"), "{linux_off}");
        assert!(linux_off.contains("Linux"), "{linux_off}");
        let unknown = select_install_build("deck", "linux").expect_err("unknown");
        assert_eq!(unknown, "build_unavailable: unknown target deck");

        let owed = install_refusal("macos", "linux").expect("owed");
        assert!(owed.starts_with("mac_owed:"), "{owed}");
        assert!(owed.contains("aarch64-apple-darwin"), "{owed}");
        let linux_block = install_refusal("linux", "windows").expect("linux elsewhere");
        assert!(linux_block.starts_with("build_unavailable:"), "{linux_block}");
        assert!(install_refusal("windows", "linux").is_none());
        assert!(install_refusal("windows", "windows").is_none());
        assert!(install_refusal("macos", "macos").is_none());
        assert!(install_refusal("linux", "linux").is_none());
    }
}
