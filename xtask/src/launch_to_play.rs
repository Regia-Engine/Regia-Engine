// SPDX-License-Identifier: MPL-2.0
//! `cargo xtask launch-to-play`: median launch-to-play intervals (ADR-16417, spec 21 § 7).
//!
//! One extra run is the warm-up and is dropped. `--cold` asks `regia-editor --evict-pages` to
//! drop the page cache of the editor binary, sibling `*.so` files, the project tree and the
//! engine pipeline cache. Windows and macOS print `cold_unavailable` and record nothing.
//! `--check` does not fail until three warm recordings exist. The 3 second warm bar applies only
//! after that.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use clap::Args as ClapArgs;
use serde::{Deserialize, Serialize};

use crate::measure::{self, Summary, enforced, not_enforced_line, record_ceiling};

/// Where warm recordings live, relative to the workspace root.
pub const BUDGET_FILE: &str = "docs/ci/launch-baseline.toml";

/// Warm first-present bar, milliseconds. Applied only once [`enforced`] is true.
pub const WARM_LIMIT_MS: i64 = 3000;

/// Stamp field names, in report order.
pub const INTERVALS: [&str; 4] = [
    "window_shown_ms",
    "level_loaded_ms",
    "play_started_ms",
    "first_play_present_ms",
];

/// Arguments of `cargo xtask launch-to-play`.
#[derive(ClapArgs, Debug, Clone)]
pub struct Args {
    /// Project directory. Default: `samples/third_person`.
    #[arg(long)]
    pub project: Option<PathBuf>,
    /// Samples kept after the warm-up drop. Default 7. `0` acts as 1.
    #[arg(long, default_value_t = 7)]
    pub runs: u32,
    /// Drop the page cache before each run and set the stamp's `cold` field.
    #[arg(long)]
    pub cold: bool,
    /// Print the median JSON on stdout.
    #[arg(long)]
    pub json: bool,
    /// Compare the warm median with [`BUDGET_FILE`]. Exit 0 until three recordings exist.
    #[arg(long)]
    pub check: bool,
    /// Store this warm measurement. A cold run is stored on its own row and does not move the warm ceiling.
    #[arg(long)]
    pub update: bool,
    /// Present through a window. The default is a headless play frame.
    #[arg(long)]
    pub window: bool,
    /// Editor binary. Default: `REGIA_EDITOR`, else the release `regia-editor`.
    #[arg(long)]
    pub editor_bin: Option<PathBuf>,
    /// Read these stamps instead of launching the editor.
    #[arg(long = "from-stamps", value_name = "FILE")]
    pub from_stamps: Vec<PathBuf>,
}

/// One parsed launch-timing stamp.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedStamp {
    /// `window_shown_ms`.
    pub window_shown_ms: i64,
    /// `level_loaded_ms`.
    pub level_loaded_ms: i64,
    /// `play_started_ms`.
    pub play_started_ms: i64,
    /// `first_play_present_ms`.
    pub first_play_present_ms: i64,
    /// Stamp `cold` field.
    pub cold: bool,
    /// GPU adapter name.
    pub gpu: String,
}

impl ParsedStamp {
    fn interval(&self, name: &str) -> i64 {
        match name {
            "window_shown_ms" => self.window_shown_ms,
            "level_loaded_ms" => self.level_loaded_ms,
            "play_started_ms" => self.play_started_ms,
            "first_play_present_ms" => self.first_play_present_ms,
            _ => 0,
        }
    }
}

/// Median and min-max of each interval after the warm-up drop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntervalReport {
    /// Per-field summaries, in [`INTERVALS`] order.
    pub intervals: Vec<(&'static str, Summary)>,
}

/// `cold_unavailable` when a cold run is asked for off Linux.
#[must_use]
pub fn cold_block(cold: bool) -> Option<&'static str> {
    if cold && !cfg!(target_os = "linux") {
        Some("cold_unavailable")
    } else {
        None
    }
}

/// Launches including the warm-up. `runs` of 0 acts as 1 kept sample.
#[must_use]
pub fn launches_for(runs: u32) -> u32 {
    runs.max(1).saturating_add(1)
}

/// Parse a launch-timing JSON object.
///
/// # Errors
///
/// `launch_stamp_json` when the text is not an object. `launch_stamp_field` when a required
/// interval is missing, not an integer, or out of order (`window <= level <= play <= present`).
pub fn parse_stamp(text: &str) -> Result<ParsedStamp, String> {
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|err| format!("launch_stamp_json: {err}"))?;
    let Some(object) = value.as_object() else {
        return Err("launch_stamp_json: stamp is a JSON object".to_string());
    };
    let window = field_i64(object, "window_shown_ms")?;
    let level = field_i64(object, "level_loaded_ms")?;
    let play = field_i64(object, "play_started_ms")?;
    let present = field_i64(object, "first_play_present_ms")?;
    if window > level || level > play || play > present {
        return Err("launch_stamp_field: intervals".to_string());
    }
    let cold = object
        .get("cold")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let gpu = object
        .get("gpu")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("unavailable")
        .to_string();
    Ok(ParsedStamp {
        window_shown_ms: window,
        level_loaded_ms: level,
        play_started_ms: play,
        first_play_present_ms: present,
        cold,
        gpu,
    })
}

fn field_i64(object: &serde_json::Map<String, serde_json::Value>, name: &str) -> Result<i64, String> {
    let Some(value) = object.get(name) else {
        return Err(format!("launch_stamp_field: {name}"));
    };
    if let Some(number) = value.as_i64() {
        return Ok(number);
    }
    if let Some(number) = value.as_u64() {
        return i64::try_from(number).map_err(|_| format!("launch_stamp_field: {name}"));
    }
    Err(format!("launch_stamp_field: {name}"))
}

/// Summarize stamps. The first is the warm-up when more than one stamp is present.
#[must_use]
pub fn report_stamps(stamps: &[ParsedStamp]) -> Option<IntervalReport> {
    let mut intervals = Vec::new();
    for name in INTERVALS {
        let samples: Vec<i64> = stamps.iter().map(|stamp| stamp.interval(name)).collect();
        intervals.push((name, measure::summarize(&samples)?));
    }
    Some(IntervalReport { intervals })
}

/// One stored host and GPU.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Row {
    /// Host name.
    pub host: String,
    /// GPU adapter name from the stamp.
    pub gpu: String,
    /// `true` for a cold-cache row. The warm bar ignores these.
    pub cold: bool,
    /// Latest warm (or cold) median of `first_play_present_ms`.
    pub warm_median_ms: i64,
    /// Latest minimum.
    pub min_ms: i64,
    /// Latest maximum.
    pub max_ms: i64,
    /// First recording's median. Not raised later.
    pub ceiling_ms: i64,
    /// How many releases have been stored.
    pub recordings: u32,
}

/// `docs/ci/launch-baseline.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Store {
    /// Schema version.
    pub format_version: u32,
    /// Recordings required before the warm bar fails.
    pub enforce_after: u32,
    /// One row per host, GPU and cold flag.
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

/// `Ok` with the not-enforced line, or an error once the warm bar applies and the median misses it.
pub fn verdict(cold: bool, median_ms: i64, row: Option<&Row>) -> std::result::Result<String, String> {
    if cold {
        return Ok(not_enforced_line(row.map(|row| row.recordings).unwrap_or(0)));
    }
    let recordings = row.map(|row| row.recordings).unwrap_or(0);
    if !enforced(recordings) {
        return Ok(not_enforced_line(recordings));
    }
    let ceiling = row.map(|row| row.ceiling_ms).unwrap_or(0);
    if median_ms > WARM_LIMIT_MS || (ceiling > 0 && median_ms > ceiling) {
        Err(format!(
            "over_budget: first_play_present_ms {median_ms} (limit {WARM_LIMIT_MS}, ceiling {ceiling})"
        ))
    } else {
        Ok(format!("within_budget ({recordings} recordings)"))
    }
}

/// Store `median`/`min`/`max` for `host` and `gpu`. A zero ceiling becomes the median.
#[must_use]
pub fn update_row(
    store: &mut Store,
    host: &str,
    gpu: &str,
    cold: bool,
    median: i64,
    min: i64,
    max: i64,
) -> Row {
    if let Some(row) = store
        .rows
        .iter_mut()
        .find(|row| row.host == host && row.gpu == gpu && row.cold == cold)
    {
        let ceiling = record_ceiling(
            u64::try_from(row.ceiling_ms).unwrap_or(0),
            u64::try_from(median).unwrap_or(0),
        );
        row.ceiling_ms = i64::try_from(ceiling).unwrap_or(median);
        row.warm_median_ms = median;
        row.min_ms = min;
        row.max_ms = max;
        row.recordings = row.recordings.saturating_add(1);
        return row.clone();
    }
    let row = Row {
        host: host.to_string(),
        gpu: gpu.to_string(),
        cold,
        warm_median_ms: median,
        min_ms: min,
        max_ms: max,
        ceiling_ms: median.max(0),
        recordings: 1,
    };
    store.rows.push(row.clone());
    row
}

/// Read a store. A missing file is empty.
///
/// # Errors
///
/// `launch_stamp_unreadable` when the file exists and is not the schema.
pub fn load_store(path: &Path) -> Result<Store, String> {
    if !path.exists() {
        return Ok(Store::default());
    }
    let text = std::fs::read_to_string(path).map_err(|err| format!("launch_stamp_unreadable: {err}"))?;
    toml::from_str(&text).map_err(|err| format!("launch_stamp_unreadable: {err}"))
}

/// Write `store` through a temp file in the same directory.
///
/// # Errors
///
/// The OS error text when the rename fails.
pub fn save_store(path: &Path, store: &Store) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|err| err.to_string())?;
    }
    let text = toml::to_string_pretty(store).map_err(|err| err.to_string())?;
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, text).map_err(|err| err.to_string())?;
    std::fs::rename(&tmp, path).map_err(|err| err.to_string())
}

/// `true` when `name` is a sibling `*.so` or `*.so.*` file.
#[must_use]
pub fn is_sibling_library(name: &str) -> bool {
    name.ends_with(".so") || name.contains(".so.")
}

/// Run the command.
pub fn run(root: &Path, args: &Args) -> ExitCode {
    if let Some(code) = cold_block(args.cold) {
        eprintln!("{code}");
        return ExitCode::SUCCESS;
    }
    let stamps = if args.from_stamps.is_empty() {
        match launch_all(root, args) {
            Ok(stamps) => stamps,
            Err(err) => {
                eprintln!("{err}");
                return ExitCode::from(1);
            }
        }
    } else {
        match read_stamps(&args.from_stamps) {
            Ok(stamps) => stamps,
            Err(err) => {
                eprintln!("{err}");
                return ExitCode::from(1);
            }
        }
    };
    let Some(report) = report_stamps(&stamps) else {
        eprintln!("launch_stamp_field");
        eprintln!("launch-to-play: no stamps");
        return ExitCode::from(1);
    };
    let present = report
        .intervals
        .iter()
        .find(|(name, _)| *name == "first_play_present_ms")
        .map(|(_, summary)| *summary);
    let Some(present) = present else {
        eprintln!("launch_stamp_field");
        return ExitCode::from(1);
    };
    let gpu = stamps
        .last()
        .map(|stamp| stamp.gpu.clone())
        .unwrap_or_else(|| "unavailable".to_string());
    let budget = root.join(BUDGET_FILE);
    let mut store = match load_store(&budget) {
        Ok(store) => store,
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::from(1);
        }
    };
    let host = host_name();
    let row = store
        .rows
        .iter()
        .find(|row| row.host == host && row.gpu == gpu && row.cold == args.cold)
        .cloned();
    if args.check {
        match verdict(args.cold, present.median, row.as_ref()) {
            Ok(line) => println!("{line}"),
            Err(err) => {
                eprintln!("{err}");
                return ExitCode::from(1);
            }
        }
    }
    if args.update {
        let _row = update_row(
            &mut store,
            &host,
            &gpu,
            args.cold,
            present.median,
            present.min,
            present.max,
        );
        if let Err(err) = save_store(&budget, &store) {
            eprintln!("launch_stamp_unreadable");
            eprintln!("launch-to-play: {err}");
            return ExitCode::from(1);
        }
    }
    if args.json {
        println!("{}", report_json(args, &report));
    } else if !args.check {
        println!(
            "launch-to-play: first_play_present_ms median {} min {} max {}",
            present.median, present.min, present.max
        );
    }
    ExitCode::SUCCESS
}

fn report_json(args: &Args, report: &IntervalReport) -> String {
    let mut median = serde_json::Map::new();
    let mut min = serde_json::Map::new();
    let mut max = serde_json::Map::new();
    let mut dropped = false;
    let mut runs = 0u32;
    for (name, summary) in &report.intervals {
        median.insert((*name).to_string(), serde_json::json!(summary.median));
        min.insert((*name).to_string(), serde_json::json!(summary.min));
        max.insert((*name).to_string(), serde_json::json!(summary.max));
        dropped = summary.dropped_warmup;
        runs = u32::try_from(summary.kept).unwrap_or(0);
    }
    serde_json::json!({
        "runs": runs,
        "dropped_warmup": dropped,
        "cold": args.cold,
        "present": if args.window { "window" } else { "headless_play_frame" },
        "median": median,
        "min": min,
        "max": max,
    })
    .to_string()
}

fn read_stamps(paths: &[PathBuf]) -> Result<Vec<ParsedStamp>, String> {
    let mut stamps = Vec::new();
    for path in paths {
        let text = std::fs::read_to_string(path).map_err(|err| format!("launch_stamp_unreadable: {err}"))?;
        stamps.push(parse_stamp(&text)?);
    }
    Ok(stamps)
}

fn launch_all(root: &Path, args: &Args) -> Result<Vec<ParsedStamp>, String> {
    let project = args
        .project
        .clone()
        .unwrap_or_else(|| root.join("samples/third_person"));
    if !project.is_dir() {
        return Err(format!(
            "launch_editor_missing: project {} is not a directory",
            project.display()
        ));
    }
    let editor = ensure_editor(root, args.editor_bin.as_deref())?;
    let scratch = scratch_dir()?;
    let launches = launches_for(args.runs);
    let mut stamps = Vec::new();
    for index in 0..launches {
        if args.cold {
            evict_cold(&editor, &project)?;
        }
        let stamp_path = scratch.join(format!("stamp-{index}.json"));
        launch_once(&editor, &project, &stamp_path, args.cold, args.window)?;
        let text =
            std::fs::read_to_string(&stamp_path).map_err(|err| format!("launch_stamp_unreadable: {err}"))?;
        stamps.push(parse_stamp(&text)?);
    }
    Ok(stamps)
}

fn launch_once(editor: &Path, project: &Path, stamp: &Path, cold: bool, window: bool) -> Result<(), String> {
    let mut cmd = Command::new(editor);
    cmd.arg("--project").arg(project);
    cmd.arg("--play-on-start");
    cmd.arg("--exit-after-play-frames").arg("1");
    cmd.arg("--timing-stamp").arg(stamp);
    if !window {
        cmd.arg("--headless");
    }
    if cold {
        cmd.arg("--timing-cold");
    }
    let status = cmd
        .status()
        .map_err(|err| format!("launch_editor_missing: {err}"))?;
    if !status.success() {
        return Err(format!("launch_editor_missing: editor status {status}"));
    }
    if !stamp.is_file() {
        return Err("launch_stamp_unreadable".to_string());
    }
    Ok(())
}

fn evict_cold(editor: &Path, project: &Path) -> Result<(), String> {
    let mut paths = vec![editor.to_path_buf(), project.to_path_buf()];
    if let Some(dir) = editor.parent()
        && let Ok(entries) = std::fs::read_dir(dir)
    {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if is_sibling_library(&name) {
                paths.push(entry.path());
            }
        }
    }
    if let Some(cache) = regia_render::pipeline_cache::directory() {
        let dxil = cache.join("dxil");
        if cache.is_dir() {
            paths.push(cache);
        }
        if dxil.is_dir() {
            paths.push(dxil);
        }
    }
    for path in paths {
        if !path.exists() {
            continue;
        }
        let status = Command::new(editor)
            .arg("--evict-pages")
            .arg(&path)
            .status()
            .map_err(|err| format!("launch_editor_missing: {err}"))?;
        if !status.success() {
            return Err("cold_unavailable".to_string());
        }
    }
    Ok(())
}

fn ensure_editor(root: &Path, explicit: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(path) = find_editor(root, explicit) {
        return Ok(path);
    }
    if explicit.is_some() {
        return Err("launch_editor_missing".to_string());
    }
    let status = Command::new("cargo")
        .args(["build", "-p", "regia_editor", "--release"])
        .current_dir(root)
        .status()
        .map_err(|err| format!("launch_editor_missing: {err}"))?;
    if !status.success() {
        return Err("launch_editor_missing".to_string());
    }
    find_editor(root, None).ok_or_else(|| "launch_editor_missing".to_string())
}

fn find_editor(root: &Path, explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = explicit {
        return path.is_file().then(|| path.to_path_buf());
    }
    if let Some(path) = std::env::var_os("REGIA_EDITOR").map(PathBuf::from)
        && path.is_file()
    {
        return Some(path);
    }
    let name = format!("regia-editor{}", std::env::consts::EXE_SUFFIX);
    let release = std::env::var_os("CARGO_TARGET_DIR")
        .map(|dir| PathBuf::from(dir).join("release"))
        .unwrap_or_else(|| root.join("target/release"));
    let candidate = release.join(&name);
    if candidate.is_file() {
        return Some(candidate);
    }
    let debug = release.parent().map(|dir| dir.join("debug").join(&name))?;
    debug.is_file().then_some(debug)
}

fn scratch_dir() -> Result<PathBuf, String> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("regia-launch-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).map_err(|err| format!("launch_stamp_unreadable: {err}"))?;
    Ok(dir)
}

fn host_name() -> String {
    if let Ok(name) = std::env::var("REGIA_PERF_HOST")
        && !name.is_empty()
    {
        return name;
    }
    #[cfg(target_os = "linux")]
    if let Ok(text) = std::fs::read_to_string("/etc/hostname") {
        let name = text.trim();
        if !name.is_empty() {
            return name.to_string();
        }
    }
    "unknown".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    const CANONICAL: &str = concat!(
        r#"{"format":"launch-timing","version":1,"process_start_unix_ms":1700000000000,"#,
        r#""window_shown_ms":10,"level_loaded_ms":20,"play_started_ms":30,"first_play_present_ms":40,"#,
        r#""binary":"/bin/regia-editor","binary_hash":"abc","project":"/proj","gpu":"adapter","cold":false}"#,
        "\n"
    );

    #[test]
    fn a_stamp_parses_and_the_median_drops_the_warmup() {
        let one = parse_stamp(CANONICAL).expect("canonical");
        assert_eq!(one.first_play_present_ms, 40);
        assert!(!one.cold);
        assert_eq!(one.gpu, "adapter");
        let late = parse_stamp(
            &CANONICAL
                .replace("\"window_shown_ms\":10", "\"window_shown_ms\":12")
                .replace("\"level_loaded_ms\":20", "\"level_loaded_ms\":22")
                .replace("\"play_started_ms\":30", "\"play_started_ms\":32")
                .replace("\"first_play_present_ms\":40", "\"first_play_present_ms\":80"),
        )
        .expect("late");
        let early = parse_stamp(
            &CANONICAL
                .replace("\"window_shown_ms\":10", "\"window_shown_ms\":8")
                .replace("\"level_loaded_ms\":20", "\"level_loaded_ms\":18")
                .replace("\"play_started_ms\":30", "\"play_started_ms\":19")
                .replace("\"first_play_present_ms\":40", "\"first_play_present_ms\":20"),
        )
        .expect("early");
        let report = report_stamps(&[one, early, late]).expect("report");
        let present = report
            .intervals
            .iter()
            .find(|(name, _)| *name == "first_play_present_ms")
            .expect("present")
            .1;
        assert!(present.dropped_warmup);
        assert_eq!(present.median, 50);
        assert_eq!((present.min, present.max), (20, 80));
        assert!(
            parse_stamp(&CANONICAL.replace("\"first_play_present_ms\":40", "\"first_play_present_ms\":5"))
                .is_err()
        );
        assert!(parse_stamp("[]").is_err());
        assert_eq!(launches_for(7), 8);
        assert_eq!(launches_for(0), 2);
        assert!(is_sibling_library("libregia.so"));
        assert!(is_sibling_library("libregia.so.1"));
        assert!(!is_sibling_library("regia-editor"));
        if cfg!(target_os = "linux") {
            assert!(cold_block(true).is_none());
        } else {
            assert_eq!(cold_block(true), Some("cold_unavailable"));
        }
        assert!(cold_block(false).is_none());
    }

    #[test]
    fn the_warm_bar_waits_and_a_cold_row_does_not_fail() {
        assert_eq!(
            verdict(false, 2500, None).expect("open"),
            "recorded, not enforced (0/3)"
        );
        let row = Row {
            host: "lab".into(),
            gpu: "adapter".into(),
            cold: false,
            warm_median_ms: 2000,
            min_ms: 1800,
            max_ms: 2200,
            ceiling_ms: 2000,
            recordings: 3,
        };
        assert!(verdict(false, 2500, Some(&row)).is_err());
        assert!(verdict(false, 1900, Some(&row)).is_ok());
        assert!(verdict(true, 9000, Some(&row)).is_ok());
        let mut store = Store::default();
        let first = update_row(&mut store, "lab", "adapter", false, 2000, 1800, 2200);
        assert_eq!(first.ceiling_ms, 2000);
        let second = update_row(&mut store, "lab", "adapter", false, 2400, 1800, 2400);
        assert_eq!(second.ceiling_ms, 2000);
        assert_eq!(second.recordings, 2);
    }
}
