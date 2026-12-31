// SPDX-License-Identifier: MPL-2.0
//! `setup-state.json` (spec 125 § 6.3, schema 1): the answers, each step's last result, the
//! licence record and what setup itself installed or wrote (for uninstall).
//!
//! A per-user tool file, not a frozen content format: read leniently (unknown keys are kept and
//! written back), refused when its schema is newer than this reader (`setup_state_newer`), and
//! written atomically (a temporary file in the same folder, then a rename) after every step.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::SetupError;

/// The schema this reader writes and the newest it reads.
pub const STATE_SCHEMA: u32 = 1;

/// The file name inside the config folder.
pub const STATE_FILE: &str = "setup-state.json";

/// One step's last recorded result.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StepRecord {
    /// `done`, `failed` or `needs_user`.
    pub state: String,
    /// When it ended, seconds since the Unix epoch.
    pub at: u64,
    /// One line: what the step did or why it failed.
    #[serde(default)]
    pub result: String,
    /// The error code of a failure (`None` when done).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// Keys a later reader added.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// One thing setup installed or wrote, for `regia setup uninstall` (spec 125 § 10).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InstalledItem {
    /// `rustup`, `toolchain`, `rust_target`, `profile_line`, `engine_dir`, `project`, `cargo_tool`,
    /// `download`.
    pub kind: String,
    /// The step that made it.
    pub step: String,
    /// The file or folder (absent for a toolchain or target).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    /// The toolchain, target, tool name or profile line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// When, seconds since the Unix epoch.
    pub at: u64,
    /// Keys a later reader added.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// The whole file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SetupState {
    /// Always [`STATE_SCHEMA`] when written by this version.
    pub schema: u32,
    /// `"regia_setup_state"`.
    #[serde(default = "kind")]
    pub kind: String,
    /// The absolute path of the `regia` that last wrote the file; assistants call `regia` by it
    /// until `PATH` knows it (spec 125 § 6.1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub regia_path: Option<PathBuf>,
    /// The engine version that last wrote the file.
    #[serde(default)]
    pub engine_version: String,
    /// Saved answers (`regia setup answers set`), by key.
    #[serde(default)]
    pub answers: BTreeMap<String, Value>,
    /// Each step's last result, by step id.
    #[serde(default)]
    pub steps: BTreeMap<String, StepRecord>,
    /// The licence record `regia licence accept` writes (work item 42); kept as is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub licence: Option<Value>,
    /// What setup itself installed or wrote.
    #[serde(default)]
    pub installed: Vec<InstalledItem>,
    /// Keys a later reader added.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

fn kind() -> String {
    "regia_setup_state".into()
}

impl Default for SetupState {
    fn default() -> Self {
        Self {
            schema: STATE_SCHEMA,
            kind: kind(),
            regia_path: None,
            engine_version: regia_core::engine_version::CURRENT.to_string(),
            answers: BTreeMap::new(),
            steps: BTreeMap::new(),
            licence: None,
            installed: Vec::new(),
            extra: Map::new(),
        }
    }
}

/// Seconds since the Unix epoch.
pub fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

impl SetupState {
    /// The state file in `dir`.
    pub fn path_in(dir: &Path) -> PathBuf {
        dir.join(STATE_FILE)
    }

    /// Parses the file's text.
    ///
    /// # Errors
    ///
    /// `setup_state_newer` for a newer schema, `setup_state_unreadable` for text that is not a
    /// state document.
    pub fn parse(text: &str) -> Result<Self, SetupError> {
        let value: Value = serde_json::from_str(text).map_err(|err| unreadable(&err.to_string()))?;
        let schema = value.get("schema").and_then(Value::as_u64).unwrap_or(0);
        if schema > u64::from(STATE_SCHEMA) {
            return Err(SetupError::new(
                "setup_state_newer",
                format!(
                    "setup-state.json has schema {schema}; this regia reads schema {STATE_SCHEMA} and older"
                ),
                "use the newer regia that wrote it, or move the file away to start over",
            ));
        }
        serde_json::from_value(value).map_err(|err| unreadable(&err.to_string()))
    }

    /// Reads the file in `dir`; a missing file is a fresh state.
    ///
    /// # Errors
    ///
    /// As [`SetupState::parse`], or the file exists and cannot be read.
    pub fn load(dir: &Path) -> Result<Self, SetupError> {
        let path = Self::path_in(dir);
        match std::fs::read_to_string(&path) {
            Ok(text) => Self::parse(&text),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(unreadable(&format!("{}: {err}", path.display()))),
        }
    }

    /// The document as pretty JSON.
    pub fn to_text(&self) -> String {
        let mut text = serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}".into());
        text.push('\n');
        text
    }

    /// Writes the file into `dir` atomically. Writes nothing when the bytes would not change, so
    /// a run that changes nothing leaves the file alone.
    ///
    /// # Errors
    ///
    /// `setup_state_write_failed`.
    pub fn save(&self, dir: &Path) -> Result<(), SetupError> {
        let path = Self::path_in(dir);
        let text = self.to_text();
        if std::fs::read_to_string(&path).is_ok_and(|old| old == text) {
            return Ok(());
        }
        write_atomic(&path, text.as_bytes()).map_err(|err| {
            SetupError::new(
                "setup_state_write_failed",
                format!("cannot write {}: {err}", path.display()),
                "check that the configuration folder is writable (REGIA_EDITOR_CONFIG_DIR overrides it)",
            )
        })
    }

    /// Records a step's result.
    pub fn record(&mut self, step: &str, state: &str, result: &str, code: Option<&str>) {
        let entry = self.steps.entry(step.to_string()).or_default();
        entry.state = state.to_string();
        entry.at = now();
        entry.result = result.to_string();
        entry.code = code.map(str::to_string);
    }

    /// Whether `step`'s last recorded result is `done` with `result`.
    pub fn done_with(&self, step: &str, result: &str) -> bool {
        self.steps
            .get(step)
            .is_some_and(|r| r.state == "done" && r.result == result)
    }

    /// Records something setup installed or wrote (once per kind, path and value).
    pub fn installed(&mut self, kind: &str, step: &str, path: Option<&Path>, value: Option<&str>) {
        let path = path.map(Path::to_path_buf);
        let value = value.map(str::to_string);
        if self
            .installed
            .iter()
            .any(|i| i.kind == kind && i.path == path && i.value == value)
        {
            return;
        }
        self.installed.push(InstalledItem {
            kind: kind.to_string(),
            step: step.to_string(),
            path,
            value,
            at: now(),
            extra: Map::new(),
        });
    }
}

fn unreadable(detail: &str) -> SetupError {
    SetupError::new(
        "setup_state_unreadable",
        format!("setup-state.json is not a setup state document: {detail}"),
        "move the file away to start over (regia setup status shows where it is)",
    )
}

/// Writes `bytes` to `path` through a temporary sibling and a rename.
///
/// # Errors
///
/// Any IO failure (the temporary file is removed).
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".{}.tmp", std::process::id()));
    let tmp = PathBuf::from(tmp);
    if let Err(err) = std::fs::write(&tmp, bytes).and_then(|()| std::fs::rename(&tmp, path)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

/// The engine folder the state file records (`answers.engine_dir`), for `regia new`'s engine
/// resolution; `None` when there is no readable state or no such answer.
pub fn recorded_engine_dir() -> Option<PathBuf> {
    let config = regia_core::user_config::resolve_user_config_dir().ok()?;
    let state = SetupState::load(&config).ok()?;
    state
        .answers
        .get("engine_dir")
        .and_then(Value::as_str)
        .map(PathBuf::from)
}
