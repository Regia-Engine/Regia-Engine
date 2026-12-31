// SPDX-License-Identifier: MPL-2.0
//! `cargo xtask level-load`: read a sample level-load stamp and print one number (ADR-10505).
//!
//! The file is the JSON object the showcase sample writes (`showcase --level-load-steps N
//! --level-load-out FILE`). The number is the `level_load_ms` field. A missing field is an error
//! with a lowercase code. It is never printed as 0.
//!
//! With no stamp path, the command measures `level_load_wall_ms`: showcase loads the scene with
//! rendering on and writes the monotonic interval from the load request to the first frame whose
//! start-region scatter is resident (ADR-16417). `--runs` defaults to 7 only in that form.

use std::path::Path;
use std::process::ExitCode;

/// JSON field this tool reads.
pub const LEVEL_LOAD_MS_FIELD: &str = "level_load_ms";

/// The object has no `level_load_ms`, or the field is null.
pub const MISSING_LEVEL_LOAD_MS: &str = "missing_level_load_ms";

/// `level_load_ms` is present but not a finite JSON number. A string is not coerced.
pub const LEVEL_LOAD_MS_NOT_A_NUMBER: &str = "level_load_ms_not_a_number";

/// The file is not JSON, or the JSON value is not an object.
pub const LEVEL_LOAD_JSON: &str = "level_load_json";

/// The path could not be read.
pub const LEVEL_LOAD_UNREADABLE: &str = "level_load_unreadable";

/// A measuring stamp has no `level_load_wall_ms`.
pub const LEVEL_LOAD_WALL_MISSING: &str = "level_load_wall_missing";

/// `level_load_wall_ms` is present but not a whole number.
pub const LEVEL_LOAD_WALL_NOT_A_NUMBER: &str = "level_load_wall_not_a_number";

/// The scene directory for a measuring run does not exist.
pub const LEVEL_LOAD_NO_SCENE: &str = "level_load_no_scene";

/// The showcase binary could not be started.
pub const SHOWCASE_MISSING: &str = "showcase_missing";

/// JSON field of the monotonic measuring stamp.
pub const LEVEL_LOAD_WALL_MS_FIELD: &str = "level_load_wall_ms";

/// Desktop bar, milliseconds. Applied only after three recordings.
pub const DESKTOP_MAX_MS: u64 = 1500;

/// Android bar, milliseconds. Stored for a device run; this host does not apply it.
pub const ANDROID_MAX_MS: u64 = 4000;

/// Where measuring recordings live.
pub const BASELINE_FILE: &str = "docs/ci/level-load-baseline.toml";

/// Why a stamp could not be read.
///
/// `code` is lowercase ASCII, digits and `_`, and is what the tool prints on stderr.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LevelLoadError {
    /// Stable lowercase code.
    pub code: &'static str,
    /// What was wrong.
    pub text: String,
}

impl std::fmt::Display for LevelLoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.text)
    }
}

impl std::error::Error for LevelLoadError {}

fn error(code: &'static str, text: impl Into<String>) -> LevelLoadError {
    LevelLoadError {
        code,
        text: text.into(),
    }
}

/// Reads `level_load_ms` from a JSON object.
///
/// A missing key and a null are [`MISSING_LEVEL_LOAD_MS`]. A string, bool, array or object is
/// [`LEVEL_LOAD_MS_NOT_A_NUMBER`]. Invalid JSON and a non-object are [`LEVEL_LOAD_JSON`].
/// An integer JSON number is accepted. This never returns 0 for a missing field.
///
/// # Errors
///
/// See the codes above. The `code` field is the protocol token.
pub fn read_level_load_ms(text: &str) -> Result<f64, LevelLoadError> {
    let value: serde_json::Value = match serde_json::from_str(text) {
        Ok(value) => value,
        Err(err) => return Err(error(LEVEL_LOAD_JSON, err.to_string())),
    };
    let Some(object) = value.as_object() else {
        return Err(error(LEVEL_LOAD_JSON, "level-load stamp is a JSON object"));
    };
    let Some(field) = object.get(LEVEL_LOAD_MS_FIELD) else {
        return Err(error(MISSING_LEVEL_LOAD_MS, "level_load_ms is not in the stamp"));
    };
    if field.is_null() {
        return Err(error(MISSING_LEVEL_LOAD_MS, "level_load_ms is null"));
    }
    let Some(ms) = field.as_f64() else {
        return Err(error(
            LEVEL_LOAD_MS_NOT_A_NUMBER,
            "level_load_ms is not a JSON number",
        ));
    };
    if !ms.is_finite() {
        return Err(error(LEVEL_LOAD_MS_NOT_A_NUMBER, "level_load_ms is not finite"));
    }
    Ok(ms)
}

/// Arguments of `cargo xtask level-load`.
///
/// A positional `path` keeps the stamp reader. The measure flags apply only when `path` is absent.
#[derive(clap::Args, Debug, Clone)]
pub struct Args {
    /// Stamp JSON. When set, print `level_load_ms` and ignore the measure flags.
    pub path: Option<std::path::PathBuf>,
    /// Scene directory. Default `samples/showcase/example_scene`.
    #[arg(long, value_name = "DIR")]
    pub level: Option<std::path::PathBuf>,
    /// Samples kept after the warm-up drop. Default 7 when measuring. `0` acts as 1.
    #[arg(long)]
    pub runs: Option<u32>,
    /// Print JSON on stdout.
    #[arg(long)]
    pub json: bool,
    /// Compare with [`BASELINE_FILE`]. Exit 0 until three recordings exist.
    #[arg(long)]
    pub check: bool,
    /// Read these wall stamps instead of launching showcase.
    #[arg(long = "from-stamps", value_name = "FILE")]
    pub from_stamps: Vec<std::path::PathBuf>,
    /// Store this measurement. The ceiling stays at the first recording.
    #[arg(long)]
    pub update: bool,
}

/// `level_load_wall_ms` from a JSON object. A whole `f64` is accepted. The scripted
/// `level_load_ms` field is ignored here.
///
/// # Errors
///
/// [`LEVEL_LOAD_JSON`], [`LEVEL_LOAD_WALL_MISSING`] or [`LEVEL_LOAD_WALL_NOT_A_NUMBER`].
pub fn read_level_load_wall_ms(text: &str) -> Result<u64, LevelLoadError> {
    let value: serde_json::Value = match serde_json::from_str(text) {
        Ok(value) => value,
        Err(err) => return Err(error(LEVEL_LOAD_JSON, err.to_string())),
    };
    let Some(object) = value.as_object() else {
        return Err(error(LEVEL_LOAD_JSON, "level-load stamp is a JSON object"));
    };
    let Some(field) = object.get(LEVEL_LOAD_WALL_MS_FIELD) else {
        return Err(error(
            LEVEL_LOAD_WALL_MISSING,
            "level_load_wall_ms is not in the stamp",
        ));
    };
    if let Some(ms) = field.as_u64() {
        return Ok(ms);
    }
    if let Some(ms) = field.as_f64()
        && ms.is_finite()
        && ms >= 0.0
        && ms.fract() == 0.0
        && let Ok(value) = format!("{ms:.0}").parse::<u64>()
    {
        return Ok(value);
    }
    Err(error(
        LEVEL_LOAD_WALL_NOT_A_NUMBER,
        "level_load_wall_ms is not a whole number",
    ))
}

/// Reader when `path` is set, otherwise a measuring run.
pub fn dispatch(root: &std::path::Path, args: &Args) -> ExitCode {
    if let Some(path) = &args.path {
        return run(path);
    }
    match measure(root, args) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("{}", err.code);
            eprintln!("level-load: {}", err.text);
            ExitCode::from(1)
        }
    }
}

fn measure(root: &std::path::Path, args: &Args) -> Result<ExitCode, LevelLoadError> {
    let samples = if args.from_stamps.is_empty() {
        launch_samples(root, args)?
    } else {
        let mut samples = Vec::new();
        for path in &args.from_stamps {
            let text =
                std::fs::read_to_string(path).map_err(|err| error(LEVEL_LOAD_UNREADABLE, err.to_string()))?;
            samples.push(i64::try_from(read_level_load_wall_ms(&text)?).unwrap_or(i64::MAX));
        }
        samples
    };
    let Some(summary) = crate::measure::summarize(&samples) else {
        return Err(error(LEVEL_LOAD_WALL_MISSING, "no wall stamps"));
    };
    let median = u64::try_from(summary.median).unwrap_or(0);
    let budget = root.join(BASELINE_FILE);
    let mut store = load_store(&budget)?;
    let host = host_name();
    let scene = args
        .level
        .clone()
        .unwrap_or_else(|| root.join("samples/showcase/example_scene"));
    let scene_text = scene.display().to_string();
    let row = store
        .rows
        .iter()
        .find(|row| row.host == host && row.scene == scene_text)
        .cloned();
    if args.check {
        println!("{}", load_verdict(median, row.as_ref())?);
    }
    if args.update {
        update_load_row(&mut store, &host, &scene_text, median, summary.min, summary.max);
        save_store(&budget, &store)?;
    }
    if args.json {
        println!(
            "{}",
            serde_json::json!({
                "runs": summary.kept,
                "dropped_warmup": summary.dropped_warmup,
                "median_ms": summary.median,
                "min_ms": summary.min,
                "max_ms": summary.max,
            })
        );
    } else if !args.check {
        println!(
            "level-load: level_load_wall_ms median {} min {} max {}",
            summary.median, summary.min, summary.max
        );
    }
    Ok(ExitCode::SUCCESS)
}

fn launch_samples(root: &std::path::Path, args: &Args) -> Result<Vec<i64>, LevelLoadError> {
    let scene = args
        .level
        .clone()
        .unwrap_or_else(|| root.join("samples/showcase/example_scene"));
    if !scene.is_dir() {
        return Err(error(LEVEL_LOAD_NO_SCENE, scene.display().to_string()));
    }
    let showcase = ensure_showcase(root)?;
    let runs = args.runs.unwrap_or(7).max(1);
    let launches = runs.saturating_add(1);
    let scratch = scratch_dir().map_err(|err| error(LEVEL_LOAD_UNREADABLE, err))?;
    let mut samples = Vec::new();
    for index in 0..launches {
        let stamp = scratch.join(format!("wall-{index}.json"));
        let status = std::process::Command::new(&showcase)
            .arg(&scene)
            .arg("--headless")
            .arg("--exit-after-frames")
            .arg("2")
            .arg("--level-load-wall-out")
            .arg(&stamp)
            .status()
            .map_err(|err| error(SHOWCASE_MISSING, err.to_string()))?;
        if !status.success() {
            return Err(error(SHOWCASE_MISSING, format!("showcase status {status}")));
        }
        let text =
            std::fs::read_to_string(&stamp).map_err(|err| error(LEVEL_LOAD_WALL_MISSING, err.to_string()))?;
        samples.push(i64::try_from(read_level_load_wall_ms(&text)?).unwrap_or(i64::MAX));
    }
    Ok(samples)
}

fn ensure_showcase(root: &std::path::Path) -> Result<std::path::PathBuf, LevelLoadError> {
    if let Some(path) = find_showcase(root) {
        return Ok(path);
    }
    let status = std::process::Command::new("cargo")
        .args(["build", "-p", "showcase", "--release"])
        .current_dir(root)
        .status()
        .map_err(|err| error(SHOWCASE_MISSING, err.to_string()))?;
    if !status.success() {
        return Err(error(SHOWCASE_MISSING, "showcase build failed"));
    }
    find_showcase(root).ok_or_else(|| error(SHOWCASE_MISSING, "showcase binary was not produced"))
}

fn find_showcase(root: &std::path::Path) -> Option<std::path::PathBuf> {
    let name = format!("showcase{}", std::env::consts::EXE_SUFFIX);
    let release = std::env::var_os("CARGO_TARGET_DIR")
        .map(|dir| std::path::PathBuf::from(dir).join("release"))
        .unwrap_or_else(|| root.join("target/release"));
    let candidate = release.join(&name);
    if candidate.is_file() {
        return Some(candidate);
    }
    let debug = release.parent()?.join("debug").join(&name);
    debug.is_file().then_some(debug)
}

fn scratch_dir() -> Result<std::path::PathBuf, String> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("regia-level-load-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).map_err(|err| err.to_string())?;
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

/// One host's stored level-load median.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LoadRow {
    /// Host name.
    pub host: String,
    /// Scene directory.
    pub scene: String,
    /// Latest median, milliseconds.
    pub median_ms: u64,
    /// Latest minimum.
    pub min_ms: i64,
    /// Latest maximum.
    pub max_ms: i64,
    /// First recording. Not raised later.
    pub ceiling_ms: u64,
    /// How many releases have been stored.
    pub recordings: u32,
}

/// `docs/ci/level-load-baseline.toml`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LoadStore {
    /// Schema version.
    pub format_version: u32,
    /// Recordings required before the desktop bar fails.
    pub enforce_after: u32,
    /// Desktop bar. Applied once `enforce_after` recordings exist.
    pub desktop_max_ms: u64,
    /// Android bar. Stored, not applied on a desktop host.
    pub android_max_ms: u64,
    /// One row per host and scene.
    #[serde(default, rename = "row")]
    pub rows: Vec<LoadRow>,
}

impl Default for LoadStore {
    fn default() -> Self {
        Self {
            format_version: 1,
            enforce_after: crate::measure::ENFORCE_AFTER,
            desktop_max_ms: DESKTOP_MAX_MS,
            android_max_ms: ANDROID_MAX_MS,
            rows: Vec::new(),
        }
    }
}

fn load_store(path: &std::path::Path) -> Result<LoadStore, LevelLoadError> {
    if !path.exists() {
        return Ok(LoadStore::default());
    }
    let text = std::fs::read_to_string(path).map_err(|err| error(LEVEL_LOAD_UNREADABLE, err.to_string()))?;
    toml::from_str(&text).map_err(|err| error(LEVEL_LOAD_JSON, err.to_string()))
}

fn save_store(path: &std::path::Path, store: &LoadStore) -> Result<(), LevelLoadError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|err| error(LEVEL_LOAD_UNREADABLE, err.to_string()))?;
    }
    let text = toml::to_string_pretty(store).map_err(|err| error(LEVEL_LOAD_JSON, err.to_string()))?;
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, text).map_err(|err| error(LEVEL_LOAD_UNREADABLE, err.to_string()))?;
    std::fs::rename(&tmp, path).map_err(|err| error(LEVEL_LOAD_UNREADABLE, err.to_string()))
}

/// `Ok` until three recordings exist. Then the median must be within the desktop bar and the ceiling.
pub fn load_verdict(median_ms: u64, row: Option<&LoadRow>) -> Result<String, LevelLoadError> {
    let recordings = row.map(|row| row.recordings).unwrap_or(0);
    if !crate::measure::enforced(recordings) {
        return Ok(crate::measure::not_enforced_line(recordings));
    }
    let ceiling = row.map(|row| row.ceiling_ms).unwrap_or(0);
    if median_ms > DESKTOP_MAX_MS || (ceiling > 0 && median_ms > ceiling) {
        Err(error(
            "over_budget",
            format!("level_load_wall_ms {median_ms} (desktop {DESKTOP_MAX_MS}, ceiling {ceiling})"),
        ))
    } else {
        Ok(format!("within_budget ({recordings} recordings)"))
    }
}

fn update_load_row(store: &mut LoadStore, host: &str, scene: &str, median: u64, min: i64, max: i64) {
    if let Some(row) = store
        .rows
        .iter_mut()
        .find(|row| row.host == host && row.scene == scene)
    {
        row.ceiling_ms = crate::measure::record_ceiling(row.ceiling_ms, median);
        row.median_ms = median;
        row.min_ms = min;
        row.max_ms = max;
        row.recordings = row.recordings.saturating_add(1);
        return;
    }
    store.rows.push(LoadRow {
        host: host.to_string(),
        scene: scene.to_string(),
        median_ms: median,
        min_ms: min,
        max_ms: max,
        ceiling_ms: median,
        recordings: 1,
    });
}

/// Read `path` and print `level_load_ms` on stdout.
///
/// On failure the error code is the first line on stderr and stdout is left alone, so a missing
/// field cannot be read as 0.
pub fn run(path: &Path) -> ExitCode {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) => {
            eprintln!("{LEVEL_LOAD_UNREADABLE}");
            eprintln!("level-load: {}: {err}", path.display());
            return ExitCode::from(1);
        }
    };
    match read_level_load_ms(&text) {
        Ok(ms) => {
            println!("{ms}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("{}", err.code);
            eprintln!("level-load: {}", err.text);
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = include_str!("fixtures/level_load.json");

    fn code_is_protocol(code: &str) {
        assert!(!code.is_empty());
        assert!(
            code.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        );
    }

    #[test]
    fn fixture_returns_the_stamped_number() {
        let ms = match read_level_load_ms(FIXTURE) {
            Ok(ms) => ms,
            Err(err) => panic!("fixture: {err}"),
        };
        assert_eq!(ms, 1500.0);
        assert_eq!(format!("{ms}"), "1500");
    }

    #[test]
    fn a_missing_field_is_an_error_not_zero() {
        for text in ["{}", "{\"other\": 1}"] {
            match read_level_load_ms(text) {
                Ok(ms) => panic!("missing field returned {ms}, not an error"),
                Err(err) => {
                    assert_eq!(err.code, MISSING_LEVEL_LOAD_MS, "{text}");
                    code_is_protocol(err.code);
                }
            }
        }
        // A stamped zero is a real measurement. A missing field must not become one.
        match read_level_load_ms("{\"level_load_ms\": 0}") {
            Ok(ms) => assert_eq!(ms, 0.0),
            Err(err) => panic!("stamped zero: {err}"),
        }
    }

    #[test]
    fn null_is_a_missing_field() {
        match read_level_load_ms("{\"level_load_ms\": null}") {
            Err(err) => {
                assert_eq!(err.code, MISSING_LEVEL_LOAD_MS);
                code_is_protocol(err.code);
            }
            Ok(ms) => panic!("null was {ms}"),
        }
    }

    #[test]
    fn a_string_is_not_coerced() {
        for text in [
            "{\"level_load_ms\": \"1500\"}",
            "{\"level_load_ms\": \"0\"}",
            "{\"level_load_ms\": true}",
            "{\"level_load_ms\": [1500]}",
        ] {
            match read_level_load_ms(text) {
                Err(err) => {
                    assert_eq!(err.code, LEVEL_LOAD_MS_NOT_A_NUMBER, "{text}");
                    code_is_protocol(err.code);
                }
                Ok(ms) => panic!("{text} was coerced to {ms}"),
            }
        }
    }

    #[test]
    fn invalid_json_and_a_non_object_have_their_own_code() {
        for text in ["not json", "null", "1500", "[1]"] {
            match read_level_load_ms(text) {
                Err(err) => {
                    assert_eq!(err.code, LEVEL_LOAD_JSON, "{text}");
                    code_is_protocol(err.code);
                }
                Ok(ms) => panic!("{text} was {ms}"),
            }
        }
    }

    #[test]
    fn an_integer_a_fraction_and_extra_fields_read() {
        match read_level_load_ms("{\"level_load_ms\": 90}") {
            Ok(ms) => assert_eq!(ms, 90.0),
            Err(err) => panic!("{err}"),
        }
        match read_level_load_ms("{\"host\": \"lab\", \"level_load_ms\": 12.5}") {
            Ok(ms) => assert_eq!(ms, 12.5),
            Err(err) => panic!("{err}"),
        }
    }

    #[test]
    fn a_wall_field_does_not_replace_the_scripted_number() {
        let both = "{\"level_load_ms\": 1500, \"level_load_wall_ms\": 40}";
        assert_eq!(read_level_load_ms(both).expect("scripted"), 1500.0);
        assert_eq!(read_level_load_wall_ms(both).expect("wall"), 40);
        assert_eq!(
            read_level_load_wall_ms("{\"level_load_wall_ms\": 12.0}").expect("whole"),
            12
        );
        match read_level_load_ms("{\"level_load_wall_ms\": 40}") {
            Err(err) => assert_eq!(err.code, MISSING_LEVEL_LOAD_MS),
            Ok(ms) => panic!("wall-only stamp returned {ms}"),
        }
        match read_level_load_wall_ms("{\"level_load_ms\": 1500}") {
            Err(err) => {
                assert_eq!(err.code, LEVEL_LOAD_WALL_MISSING);
                code_is_protocol(err.code);
            }
            Ok(ms) => panic!("scripted stamp returned wall {ms}"),
        }
        match read_level_load_wall_ms("{\"level_load_wall_ms\": 1.5}") {
            Err(err) => assert_eq!(err.code, LEVEL_LOAD_WALL_NOT_A_NUMBER),
            Ok(ms) => panic!("fraction was {ms}"),
        }
        assert_eq!(
            load_verdict(100, None).expect("open"),
            "recorded, not enforced (0/3)"
        );
        let row = LoadRow {
            host: "lab".into(),
            scene: "scene".into(),
            median_ms: 800,
            min_ms: 700,
            max_ms: 900,
            ceiling_ms: 800,
            recordings: 3,
        };
        assert!(load_verdict(900, Some(&row)).is_err());
        assert!(load_verdict(700, Some(&row)).is_ok());
    }
}
