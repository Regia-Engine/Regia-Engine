// SPDX-License-Identifier: MPL-2.0
//! Saved test presets (`config/test_presets.ron`, format `test-presets` v1;
//! `docs/formats/test-presets-ron.md`).
//!
//! A preset is a named selection of functional tests plus the Tests panel's view of them (filter
//! text, status toggles, grouping) and the run settings (repeat count, stop on the first failure,
//! reload the level before every test). The editor's Tests panel saves and applies presets;
//! `regia test --preset <name>` runs one headless with the same selection rules, so the editor
//! and CI agree on what a preset runs.
//!
//! The file is shared by the project (committed next to the other `config/` files). The version
//! is read before the typed parse, unknown fields are refused and the file is at most
//! [`MAX_TEST_PRESETS_BYTES`] long.
//!
//! ```ron
//! (
//!     format_version: 1,
//!     presets: [
//!         (
//!             name: "Doors",
//!             selection: ["door_opens", "door_locks"],
//!             filter: "door -slow",
//!             statuses: (passed: false, skipped: false, not_run: false),
//!             group: tag,
//!             run: (repeat: 2, stop_on_failure: true, isolated_reload: true),
//!         ),
//!     ],
//! )
//! ```

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::report::TestRecord;
use super::types::Verdict;

/// Current `test-presets` format version.
pub const TEST_PRESETS_FORMAT_VERSION: u32 = 1;

/// Project-relative path of the presets file.
pub const TEST_PRESETS_PATH: &str = "config/test_presets.ron";

/// Largest presets file accepted, in bytes.
pub const MAX_TEST_PRESETS_BYTES: usize = 1 << 20;

/// Longest preset name accepted, in bytes.
pub const MAX_PRESET_NAME: usize = 128;

/// The largest repeat count of a run.
pub const MAX_REPEAT: u32 = 100;

/// The built-in presets, which are never stored and cannot be overwritten or deleted: `All`
/// selects every enabled test, `Failed last run` the failed and errored tests of the last report,
/// `Smoke` the tests tagged `smoke`.
pub const BUILTIN_PRESETS: [&str; 3] = ["All", "Failed last run", "Smoke"];

/// What became of a test in the last run, as the Tests panel's filter and tree name it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RowStatus {
    /// The test passed.
    Passed,
    /// The test failed (or ended without a verdict).
    Failed,
    /// The test could not run to a verdict.
    Errored,
    /// Disabled, or skipped by the run.
    Skipped,
    /// No result in the last report.
    NotRun,
}

impl RowStatus {
    /// Every status, in toggle order.
    pub const ALL: [Self; 5] = [
        Self::Passed,
        Self::Failed,
        Self::Errored,
        Self::Skipped,
        Self::NotRun,
    ];

    /// The name agents and the CSV use.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::Errored => "errored",
            Self::Skipped => "skipped",
            Self::NotRun => "not_run",
        }
    }

    /// Parses [`RowStatus::name`].
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.name() == text)
    }

    /// The status of a test given its enabled flag and its record in the last report.
    #[must_use]
    pub fn of(enabled: bool, record: Option<&TestRecord>) -> Self {
        match record {
            _ if !enabled => Self::Skipped,
            None => Self::NotRun,
            Some(r) if r.skipped => Self::Skipped,
            Some(r) => match r.verdict {
                Verdict::Passed => Self::Passed,
                Verdict::Failed | Verdict::Undecided => Self::Failed,
                Verdict::Aborted => Self::Errored,
                Verdict::Pending | Verdict::Active => Self::NotRun,
            },
        }
    }
}

/// Which statuses the Tests panel shows. A field left out of the file keeps its default.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StatusToggles {
    /// Show passed tests.
    pub passed: bool,
    /// Show failed tests.
    pub failed: bool,
    /// Show errored tests.
    pub errored: bool,
    /// Show skipped tests.
    pub skipped: bool,
    /// Show tests without a result.
    pub not_run: bool,
    /// Show only tests whose last result carries warnings.
    pub has_warnings: bool,
}

impl Default for StatusToggles {
    fn default() -> Self {
        Self {
            passed: true,
            failed: true,
            errored: true,
            skipped: true,
            not_run: true,
            has_warnings: false,
        }
    }
}

impl StatusToggles {
    /// Whether `status` is shown.
    #[must_use]
    pub fn shows(&self, status: RowStatus) -> bool {
        match status {
            RowStatus::Passed => self.passed,
            RowStatus::Failed => self.failed,
            RowStatus::Errored => self.errored,
            RowStatus::Skipped => self.skipped,
            RowStatus::NotRun => self.not_run,
        }
    }

    /// The flag of `status`.
    pub fn flag_mut(&mut self, status: RowStatus) -> &mut bool {
        match status {
            RowStatus::Passed => &mut self.passed,
            RowStatus::Failed => &mut self.failed,
            RowStatus::Errored => &mut self.errored,
            RowStatus::Skipped => &mut self.skipped,
            RowStatus::NotRun => &mut self.not_run,
        }
    }

    /// The agent's view.
    #[must_use]
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "passed": self.passed,
            "failed": self.failed,
            "errored": self.errored,
            "skipped": self.skipped,
            "not_run": self.not_run,
            "has_warnings": self.has_warnings,
        })
    }
}

/// How the Tests panel's tree groups the visible tests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GroupBy {
    /// By the dotted path, one level a segment.
    #[default]
    Path,
    /// By tag; a test with several tags is under each, an untagged test under "untagged".
    Tag,
    /// By level.
    Level,
    /// By last result.
    Result,
}

impl GroupBy {
    /// Every grouping, in menu order.
    pub const ALL: [Self; 4] = [Self::Path, Self::Tag, Self::Level, Self::Result];

    /// The name agents use.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Path => "path",
            Self::Tag => "tag",
            Self::Level => "level",
            Self::Result => "result",
        }
    }

    /// Parses [`GroupBy::name`].
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|g| g.name() == text)
    }
}

/// Run settings a preset carries. A field left out of the file keeps its default.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RunSettings {
    /// How many times the selection runs, 1 to [`MAX_REPEAT`].
    pub repeat: u32,
    /// End the run after the first failing or errored test.
    pub stop_on_failure: bool,
    /// Reload the level before every test, as the `isolated` tag does for one test
    /// ([`super::RunOptions::reload_each_test`]).
    pub isolated_reload: bool,
}

impl Default for RunSettings {
    fn default() -> Self {
        Self {
            repeat: 1,
            stop_on_failure: false,
            isolated_reload: false,
        }
    }
}

/// One saved preset.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TestPreset {
    /// The name: not blank, at most [`MAX_PRESET_NAME`] bytes, no control characters, not a
    /// [`BUILTIN_PRESETS`] name, unique in the file.
    pub name: String,
    /// The selected test names, in the order they were stored; empty selects every enabled test.
    /// The run order is always the level's discovery order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub selection: Vec<String>,
    /// The Tests panel's filter text.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub filter: String,
    /// Which statuses the panel shows.
    #[serde(default)]
    pub statuses: StatusToggles,
    /// How the panel's tree groups.
    #[serde(default)]
    pub group: GroupBy,
    /// Run settings.
    #[serde(default)]
    pub run: RunSettings,
}

impl TestPreset {
    /// A preset named `name` that selects every enabled test with the default view and settings.
    #[must_use]
    pub fn named(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            selection: Vec::new(),
            filter: String::new(),
            statuses: StatusToggles::default(),
            group: GroupBy::Path,
            run: RunSettings::default(),
        }
    }
}

/// The presets file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TestPresetsFile {
    /// Must be [`TEST_PRESETS_FORMAT_VERSION`].
    pub format_version: u32,
    /// Presets in display order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub presets: Vec<TestPreset>,
}

impl Default for TestPresetsFile {
    fn default() -> Self {
        Self {
            format_version: TEST_PRESETS_FORMAT_VERSION,
            presets: Vec::new(),
        }
    }
}

/// Why a presets file (or a preset) could not be used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PresetsError(pub String);

impl std::fmt::Display for PresetsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PresetsError {}

/// Why `name` is not a valid stored preset name (`None` when it is): not blank, at most
/// [`MAX_PRESET_NAME`] bytes, no control characters, no surrounding spaces, not a built-in name.
#[must_use]
pub fn preset_name_problem(name: &str) -> Option<&'static str> {
    if name.trim().is_empty() {
        Some("is empty")
    } else if name.len() > MAX_PRESET_NAME {
        Some("is too long")
    } else if name.chars().any(char::is_control) {
        Some("contains a control character")
    } else if name.trim() != name {
        Some("starts or ends with a space")
    } else if BUILTIN_PRESETS.contains(&name) {
        Some("is a built-in preset name")
    } else {
        None
    }
}

impl TestPresetsFile {
    /// Parses a presets file: at most [`MAX_TEST_PRESETS_BYTES`], the version (read before the
    /// typed parse) must be current, unknown fields are refused, names valid and unique, every
    /// selected test name non-empty and the repeat count 1 to [`MAX_REPEAT`].
    ///
    /// # Errors
    ///
    /// [`PresetsError`] naming the problem.
    pub fn from_ron(text: &str) -> Result<Self, PresetsError> {
        if text.len() > MAX_TEST_PRESETS_BYTES {
            return Err(PresetsError(format!(
                "the file is {} bytes; at most {MAX_TEST_PRESETS_BYTES} are read",
                text.len()
            )));
        }
        let version = regia_core::version::peek_ron_version(text).map_err(PresetsError)?;
        if version != TEST_PRESETS_FORMAT_VERSION {
            return Err(PresetsError(format!(
                "format_version {version} is not supported (expected {TEST_PRESETS_FORMAT_VERSION})"
            )));
        }
        let file: Self = ron::from_str(text).map_err(|e| PresetsError(e.to_string()))?;
        file.validate()?;
        Ok(file)
    }

    /// Checks names, selections and run settings (see [`Self::from_ron`]).
    ///
    /// # Errors
    ///
    /// [`PresetsError`] naming the first problem.
    pub fn validate(&self) -> Result<(), PresetsError> {
        if self.format_version != TEST_PRESETS_FORMAT_VERSION {
            return Err(PresetsError(format!(
                "format_version {} is not supported (expected {TEST_PRESETS_FORMAT_VERSION})",
                self.format_version
            )));
        }
        for (i, preset) in self.presets.iter().enumerate() {
            if let Some(problem) = preset_name_problem(&preset.name) {
                return Err(PresetsError(format!(
                    "preset {i}: the name {:?} {problem}",
                    preset.name
                )));
            }
            if self.presets[..i].iter().any(|p| p.name == preset.name) {
                return Err(PresetsError(format!(
                    "preset {i}: the name {:?} is used twice",
                    preset.name
                )));
            }
            if preset.selection.iter().any(String::is_empty) {
                return Err(PresetsError(format!(
                    "preset {:?}: a selected test name is empty",
                    preset.name
                )));
            }
            if !(1..=MAX_REPEAT).contains(&preset.run.repeat) {
                return Err(PresetsError(format!(
                    "preset {:?}: repeat {} is not 1 to {MAX_REPEAT}",
                    preset.name, preset.run.repeat
                )));
            }
        }
        Ok(())
    }

    /// The RON text of this file (pretty, deterministic).
    ///
    /// # Errors
    ///
    /// [`PresetsError`] when serialization fails.
    pub fn to_ron_string(&self) -> Result<String, PresetsError> {
        ron::ser::to_string_pretty(self, regia_core::ron_pretty().struct_names(false))
            .map_err(|e| PresetsError(e.to_string()))
    }

    /// The preset named `name`.
    #[must_use]
    pub fn find(&self, name: &str) -> Option<&TestPreset> {
        self.presets.iter().find(|p| p.name == name)
    }

    /// Adds `preset`, or replaces the preset of the same name in its place. Answers whether one
    /// was replaced.
    ///
    /// # Errors
    ///
    /// [`PresetsError`] when the preset is not valid ([`Self::validate`]'s rules); the file is
    /// unchanged then.
    pub fn upsert(&mut self, preset: TestPreset) -> Result<bool, PresetsError> {
        let mut next = self.clone();
        let replaced = match next.presets.iter_mut().find(|p| p.name == preset.name) {
            Some(existing) => {
                *existing = preset;
                true
            }
            None => {
                next.presets.push(preset);
                false
            }
        };
        next.validate()?;
        *self = next;
        Ok(replaced)
    }

    /// Removes the preset named `name`. Answers whether one was there.
    pub fn remove(&mut self, name: &str) -> bool {
        let before = self.presets.len();
        self.presets.retain(|p| p.name != name);
        self.presets.len() != before
    }
}

/// `<project_root>/config/test_presets.ron`.
#[must_use]
pub fn presets_path(project_root: &Path) -> PathBuf {
    project_root.join(TEST_PRESETS_PATH)
}

/// Reads the project's presets file; a project without one has no saved presets.
///
/// # Errors
///
/// [`PresetsError`] when the file exists but cannot be read or parsed (it must then not be
/// overwritten: a caller reports it).
pub fn load(project_root: &Path) -> Result<TestPresetsFile, PresetsError> {
    let path = presets_path(project_root);
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            TestPresetsFile::from_ron(&text).map_err(|e| PresetsError(format!("{}: {e}", path.display())))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(TestPresetsFile::default()),
        Err(e) => Err(PresetsError(format!("{}: {e}", path.display()))),
    }
}

/// Writes the project's presets file atomically (a temporary file in `config/`, then a rename),
/// creating `config/` when needed.
///
/// # Errors
///
/// [`PresetsError`] when the file is not valid or cannot be written.
pub fn save(project_root: &Path, file: &TestPresetsFile) -> Result<(), PresetsError> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    file.validate()?;
    let text = file.to_ron_string()?;
    let path = presets_path(project_root);
    let io = |e: std::io::Error| PresetsError(format!("{}: {e}", path.display()));
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(io)?;
    }
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = path.with_extension(format!("ron.tmp{}-{n}", std::process::id()));
    std::fs::write(&tmp, text.as_bytes()).map_err(io)?;
    std::fs::rename(&tmp, &path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        io(e)
    })
}

/// The serde shape of `test_presets.ron` for `cargo xtask check-formats`.
#[must_use]
pub fn test_presets_schema_fingerprint() -> String {
    use regia_core::schema::{join_field_lists, serde_field_names, serde_variant_names};
    join_field_lists(&[
        serde_field_names::<TestPresetsFile>(),
        serde_field_names::<TestPreset>(),
        serde_field_names::<StatusToggles>(),
        serde_variant_names::<GroupBy>(),
        serde_field_names::<RunSettings>(),
    ])
}

/// `test_presets.ron` is at its first version: no migration steps.
#[must_use]
pub fn test_presets_migration_sources() -> Vec<u32> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOC_EXAMPLE: &str = r#"(
        format_version: 1,
        presets: [
            (
                name: "Doors",
                selection: ["door_opens", "door_locks"],
                filter: "door -slow",
                statuses: (passed: false, skipped: false, not_run: false),
                group: tag,
                run: (repeat: 2, stop_on_failure: true, isolated_reload: true),
            ),
        ],
    )"#;

    #[test]
    fn prf_16_the_documented_example_round_trips() {
        let file = TestPresetsFile::from_ron(DOC_EXAMPLE).expect("parse");
        let doors = file.find("Doors").expect("Doors");
        assert_eq!(doors.selection, ["door_opens", "door_locks"]);
        assert_eq!(doors.group, GroupBy::Tag);
        assert!(
            !doors.statuses.passed && doors.statuses.failed,
            "left-out toggles keep defaults"
        );
        assert_eq!(
            doors.run,
            RunSettings {
                repeat: 2,
                stop_on_failure: true,
                isolated_reload: true
            }
        );
        let text = file.to_ron_string().expect("ron");
        assert!(text.contains("format_version: 1"), "{text}");
        assert_eq!(TestPresetsFile::from_ron(&text).expect("reparse"), file);
        // A bare preset keeps every default.
        let bare =
            TestPresetsFile::from_ron(r#"(format_version: 1, presets: [(name: "Any")])"#).expect("bare");
        assert_eq!(bare.presets[0], TestPreset::named("Any"));
        assert_eq!(
            TestPresetsFile::from_ron("(format_version: 1)").expect("empty"),
            TestPresetsFile::default()
        );
    }

    #[test]
    fn prf_16_bad_files_are_refused_with_the_problem() {
        let refused = |text: &str| TestPresetsFile::from_ron(text).expect_err(text).0;
        assert!(refused("(format_version: 2)").contains("not supported"));
        assert!(
            TestPresetsFile::from_ron("(presets: [])").is_err(),
            "the version is required"
        );
        assert!(refused(r#"(format_version: 1, extra: 1)"#).contains("extra"));
        assert!(refused(r#"(format_version: 1, presets: [(name: "a", colour: 1)])"#).contains("colour"));
        assert!(
            refused(r#"(format_version: 1, presets: [(name: "a", run: (repeat: 1, turbo: true))])"#)
                .contains("turbo")
        );
        assert!(refused(r#"(format_version: 1, presets: [(name: " ")])"#).contains("is empty"));
        assert!(refused(r#"(format_version: 1, presets: [(name: "Smoke")])"#).contains("built-in"));
        assert!(
            refused(r#"(format_version: 1, presets: [(name: "a"), (name: "a")])"#).contains("used twice")
        );
        assert!(refused(r#"(format_version: 1, presets: [(name: "a", selection: [""])])"#).contains("empty"));
        assert!(
            refused(r#"(format_version: 1, presets: [(name: "a", run: (repeat: 0))])"#).contains("repeat")
        );
        assert!(
            refused(r#"(format_version: 1, presets: [(name: "a", run: (repeat: 101))])"#).contains("repeat")
        );
        let huge = format!(
            "(format_version: 1, presets: [(name: \"a\", filter: \"{}\")])",
            "x".repeat(MAX_TEST_PRESETS_BYTES)
        );
        assert!(refused(&huge).contains("at most"));
    }

    #[test]
    fn prf_16_upsert_replaces_by_name_and_remove_drops() {
        let mut file = TestPresetsFile::default();
        let mut doors = TestPreset::named("Doors");
        doors.selection = vec!["door_opens".into()];
        assert_eq!(file.upsert(doors.clone()), Ok(false));
        doors.selection.push("door_locks".into());
        assert_eq!(file.upsert(doors.clone()), Ok(true));
        assert_eq!(file.presets.len(), 1);
        assert_eq!(file.presets[0].selection.len(), 2);
        assert!(
            file.upsert(TestPreset::named("All")).is_err(),
            "built-in names are refused"
        );
        assert_eq!(
            file.presets.len(),
            1,
            "a refused upsert leaves the file as it was"
        );
        assert!(file.remove("Doors"));
        assert!(!file.remove("Doors"));
    }

    #[test]
    fn prf_16_load_and_save_through_the_project_config_folder() {
        let root = regia_test_utils::unique_temp_dir("test_presets_io");
        assert_eq!(load(&root).expect("missing file"), TestPresetsFile::default());
        let mut file = TestPresetsFile::default();
        file.upsert(TestPreset::named("Nightly")).expect("valid");
        save(&root, &file).expect("save");
        assert!(presets_path(&root).is_file());
        assert_eq!(load(&root).expect("load"), file);
        let leftovers: Vec<_> = std::fs::read_dir(root.join("config"))
            .expect("config dir")
            .flatten()
            .filter(|e| e.file_name() != "test_presets.ron")
            .collect();
        assert!(leftovers.is_empty(), "no temporary file is left: {leftovers:?}");
        std::fs::write(presets_path(&root), "(format_version: 9)").expect("write");
        assert!(load(&root).expect_err("newer").0.contains("test_presets.ron"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn prf_16_the_fingerprint_lists_every_part_of_the_shape() {
        let print = test_presets_schema_fingerprint();
        assert!(
            print.starts_with("format_version,presets;name,selection,filter,statuses,group,run;"),
            "{print}"
        );
        assert!(print.contains("path,tag,level,result"), "{print}");
        assert!(
            print.ends_with("repeat,stop_on_failure,isolated_reload"),
            "{print}"
        );
    }
}
