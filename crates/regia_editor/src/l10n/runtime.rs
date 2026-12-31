// SPDX-License-Identifier: MPL-2.0
//! Live editor-language switching (`docs/specs/126-editor-localization.md` § 7.2, § 7.4, § 7.5,
//! § 8): where each catalog came from, the start-up choice, the world resources that connect agent
//! handlers to the drawing thread, the per-pass hook that applies a pending switch, and the
//! missing-key report of § 12.3.
//!
//! Agent handlers may run on another thread than the egui pass, so they never touch the
//! thread-local [`EditorL10n`]. They read the [`EditorLanguageState`] mirror and write an
//! [`EditorLanguageRequest`]; [`begin_pass`] applies the request at the start of the next pass,
//! before any label is drawn, and refreshes the mirror.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use regia_ecs::prelude::*;
use regia_ui::loc_pseudo::{BIDI_PSEUDO_LOCALE, KEY_LOCALE, PSEUDO_LOCALE};
use regia_ui::locale_startup::{match_loaded, normalize_tag};
use regia_ui::localization::Localization;

use super::{Direction, EditorL10n, SHIPPED_CATALOGS, SOURCE_LOCALE, with};

/// The preference holding the editor language: `system` or a language tag (spec § 7.4).
pub const LANGUAGE_PREF: &str = "appearance.language";
/// The preference that lists the test locales in the language picker (spec § 8).
pub const TEST_LOCALES_PREF: &str = "appearance.language_test_locales";
/// The value of [`LANGUAGE_PREF`] that follows the operating system's language.
pub const SYSTEM_LANGUAGE: &str = "system";
/// The environment variable that picks the editor language at start-up (spec § 7.4).
pub const LANGUAGE_ENV: &str = "REGIA_EDITOR_LANGUAGE";
/// The command-line flag that picks the editor language at start-up (spec § 7.4).
pub const LANGUAGE_FLAG: &str = "--editor-language";
/// The sub-directory of the user config directory holding catalog overrides
/// (`<config>/l10n/<tag>/editor.ftl`, spec § 4.2).
pub const OVERRIDE_DIR: &str = "l10n";
/// The file name of an editor catalog.
pub const CATALOG_FILE: &str = "editor.ftl";
/// The longest language tag accepted, in bytes (the preference's limit).
pub const MAX_TAG_LEN: usize = 35;
/// The test locales, always selectable by an agent (spec § 8).
pub const TEST_LOCALES: [&str; 3] = [PSEUDO_LOCALE, KEY_LOCALE, BIDI_PSEUDO_LOCALE];

/// Where a loaded catalog came from (`editor.get_language`'s `origin`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CatalogOrigin {
    /// Compiled into the editor ([`SHIPPED_CATALOGS`]).
    #[default]
    Embedded,
    /// Read from the user config directory's `l10n/<tag>/editor.ftl`.
    Override,
    /// Made at run time from the English catalog (the test locales).
    Generated,
}

impl CatalogOrigin {
    /// The wire name: `embedded`, `override` or `generated`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Embedded => "embedded",
            Self::Override => "override",
            Self::Generated => "generated",
        }
    }
}

/// What chose the current language (`editor.get_language`'s `source`, spec § 7.4). The names match
/// the runtime's start-up sources so one vocabulary covers the game and the editor.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LanguageSource {
    /// `--editor-language` on the command line.
    Flag,
    /// The `REGIA_EDITOR_LANGUAGE` environment variable.
    Environment,
    /// The `appearance.language` preference.
    Settings,
    /// The operating system's language.
    Os,
    /// Nothing named a loaded catalog: the source language.
    #[default]
    Project,
    /// An agent's `editor.set_language`.
    Agent,
}

impl LanguageSource {
    /// The wire name: `flag`, `environment`, `settings`, `os`, `project` or `agent`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Flag => "flag",
            Self::Environment => "environment",
            Self::Settings => "settings",
            Self::Os => "os",
            Self::Project => "project",
            Self::Agent => "agent",
        }
    }
}

/// A catalog that did not load, with the reason (`editor.get_language`'s `failed`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Reflect)]
pub struct FailedCatalog {
    /// The catalog's language tag (the override directory's name).
    pub tag: String,
    /// Why it did not load.
    pub error: String,
}

/// One selectable language (`editor.get_language`'s `available`).
#[derive(Clone, Debug, Default, PartialEq, Reflect)]
pub struct LanguageEntry {
    /// The language tag.
    pub tag: String,
    /// The language's own name (its `locale-name` message), or the tag when it has none.
    pub name: String,
    /// `ltr` or `rtl`.
    pub direction: String,
    /// `embedded`, `override` or `generated` ([`CatalogOrigin::name`]).
    pub origin: String,
    /// Share of the English messages the catalog translates, 0 to 100.
    pub coverage_percent: f64,
}

/// Why a language could not be selected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LanguageError {
    /// The text is not a language tag.
    BadTag(String),
    /// No loaded catalog matches the tag.
    Unknown(String),
    /// The catalog exists but could not be built or loaded.
    Unloadable {
        /// The tag.
        tag: String,
        /// Why.
        error: String,
    },
}

impl fmt::Display for LanguageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadTag(raw) => write!(f, "`{raw}` is not a language tag"),
            Self::Unknown(tag) => write!(f, "no editor catalog matches `{tag}`"),
            Self::Unloadable { tag, error } => write!(f, "the `{tag}` catalog did not load: {error}"),
        }
    }
}

impl std::error::Error for LanguageError {}

/// The result of [`EditorL10n::select`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SwitchOutcome {
    /// The language now selected ([`EditorL10n::language`]).
    pub language: String,
    /// The language selected before.
    pub previous: String,
    /// Whether anything changed (the revision moved).
    pub changed: bool,
}

/// What a language tag selects: a loaded locale plus the pseudo and key-display switches.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Target {
    locale: String,
    pseudo: bool,
    keys: bool,
}

impl Target {
    fn plain(locale: String) -> Self {
        Self {
            locale,
            pseudo: false,
            keys: false,
        }
    }
}

/// `raw` cleaned into a language tag (`fr_CA.UTF-8` → `fr-CA`), or `None` when it is not one: at
/// most [`MAX_TAG_LEN`] bytes, subtags of 1 to 8 ASCII letters or digits joined by `-`, the first
/// of 2 to 8 letters.
#[must_use]
pub fn language_tag(raw: &str) -> Option<String> {
    let tag = normalize_tag(raw)?;
    if tag.len() > MAX_TAG_LEN {
        return None;
    }
    let mut subtags = tag.split('-');
    let first = subtags.next()?;
    if !(2..=8).contains(&first.len()) || !first.bytes().all(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    subtags
        .all(|s| (1..=8).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric()))
        .then_some(tag)
}

/// Whether `value` is an accepted [`LANGUAGE_PREF`] value: `system` or a language tag.
#[must_use]
pub fn valid_language_pref(value: &str) -> bool {
    value == SYSTEM_LANGUAGE || language_tag(value).is_some()
}

/// The direction of `tag`'s script.
#[must_use]
pub fn direction_of(tag: &str) -> Direction {
    if regia_ui::captions::is_rtl_locale(tag) {
        Direction::Rtl
    } else {
        Direction::Ltr
    }
}

impl Direction {
    /// The wire name: `ltr` or `rtl`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Ltr => "ltr",
            Self::Rtl => "rtl",
        }
    }
}

/// Which of `available` (plus the test locales) `raw` selects, without loading anything: the
/// check `editor.set_language` makes before it queues a switch. `system` resolves to
/// `system_language`. The test locales keep their tag; anything else matches as
/// [`match_loaded`] does (exact tag, script or region equivalents, then parents, ignoring case).
///
/// # Errors
/// [`LanguageError::BadTag`] for text that is not a language tag, [`LanguageError::Unknown`] when
/// nothing matches.
pub fn match_available(
    available: &[String],
    system_language: &str,
    raw: &str,
) -> Result<String, LanguageError> {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case(SYSTEM_LANGUAGE) {
        return Ok(system_language.to_owned());
    }
    let tag = language_tag(trimmed).ok_or_else(|| LanguageError::BadTag(raw.to_owned()))?;
    if let Some(test) = TEST_LOCALES.iter().find(|t| t.eq_ignore_ascii_case(&tag)) {
        return Ok((*test).to_owned());
    }
    let mut probe = Localization::default();
    probe.available = available
        .iter()
        .filter(|t| !TEST_LOCALES.contains(&t.as_str()))
        .cloned()
        .collect();
    match_loaded(&probe, &tag).ok_or(LanguageError::Unknown(tag))
}

/// The overrides under `config_dir` ([`OVERRIDE_DIR`]`/<tag>/`[`CATALOG_FILE`]), sorted by tag:
/// `(tag, text or read error)`. A directory whose name is not a language tag is reported as an
/// error; a directory without the file is skipped.
#[must_use]
pub fn read_overrides(config_dir: &Path) -> Vec<(String, Result<String, String>)> {
    let root = config_dir.join(OVERRIDE_DIR);
    let Ok(entries) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut out: Vec<(String, Result<String, String>)> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let file = entry.path().join(CATALOG_FILE);
            if !file.is_file() {
                return None;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let text = match language_tag(&name) {
                Some(tag) if tag == name => {
                    std::fs::read_to_string(&file).map_err(|e| format!("{}: {e}", file.display()))
                }
                _ => Err(format!("`{name}` is not a language tag")),
            };
            Some((name, text))
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// The tags of the overrides under `config_dir` that hold a catalog file (no file is read).
#[must_use]
pub fn override_tags(config_dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(config_dir.join(OVERRIDE_DIR)) else {
        return Vec::new();
    };
    let mut tags: Vec<String> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.path().join(CATALOG_FILE).is_file())
        .filter_map(|entry| language_tag(&entry.file_name().to_string_lossy()))
        .collect();
    tags.sort();
    tags
}

/// Whether loading the current overrides changes a catalog; refuses a new unloadable selection.
///
/// # Errors
/// [`LanguageError::Unloadable`] when a newly selected override cannot load.
pub(super) fn pending_catalog_change(
    mirror: &EditorLanguageState,
    config_dir: Option<&Path>,
    selected: &str,
) -> Result<bool, LanguageError> {
    let Some(dir) = config_dir else { return Ok(false) };
    let _span = tracing::debug_span!("editor_l10n_override_probe").entered();
    let mut changed = false;
    for (tag, source) in read_overrides(dir) {
        let prior = mirror.catalog_sources.get(&tag);
        let result = source.and_then(|text| {
            if prior.is_some_and(|old| old.as_ref() == text) {
                return Ok(false);
            }
            Localization::default()
                .add_locale(tag.clone(), text)
                .map(|()| true)
                .map_err(|error| error.to_string())
        });
        match result {
            Ok(loaded) => changed |= loaded,
            Err(error)
                if prior.is_none()
                    && language_tag(&tag).is_some_and(|tag| tag.eq_ignore_ascii_case(selected)) =>
            {
                return Err(LanguageError::Unloadable { tag, error });
            }
            Err(_) => {}
        }
    }
    Ok(changed)
}

impl EditorL10n {
    /// Adds or replaces `tag`'s catalog and records where it came from. On failure the tag is
    /// listed in [`EditorL10n::failed`] (the previous catalog of that tag, if any, stays loaded).
    /// Returns whether it loaded; a loaded catalog moves the revision.
    pub fn add_catalog_from(&mut self, tag: &str, text: &str, origin: CatalogOrigin) -> bool {
        match self.localization.add_locale(tag.to_owned(), text.to_owned()) {
            Ok(()) => {
                self.origins.insert(tag.to_owned(), origin);
                self.catalog_sources.insert(tag.to_owned(), Arc::from(text));
                self.failed.retain(|f| f.tag != tag);
                self.revision += 1;
                true
            }
            Err(err) => {
                tracing::warn!(target: "regia_editor", "editor catalog `{tag}` left out: {err}");
                self.record_failure(tag, err.to_string());
                false
            }
        }
    }

    fn record_failure(&mut self, tag: &str, error: String) {
        self.failed.retain(|f| f.tag != tag);
        self.failed.push(FailedCatalog {
            tag: tag.to_owned(),
            error,
        });
        self.failed.sort_by(|a, b| a.tag.cmp(&b.tag));
    }

    /// Loads every override under `config_dir` whose text differs from the loaded one (spec
    /// § 4.3: an override replaces the shipped catalog of its tag). An override that does not
    /// read or parse is listed in [`EditorL10n::failed`]. Returns how many catalogs loaded.
    pub fn load_overrides(&mut self, config_dir: &Path) -> usize {
        let _span = tracing::debug_span!("editor_l10n_overrides").entered();
        let mut loaded = 0;
        for (tag, text) in read_overrides(config_dir) {
            match text {
                Ok(text) => {
                    if self.localization.source_text(&tag) == Some(text.as_str()) {
                        continue;
                    }
                    if self.add_catalog_from(&tag, &text, CatalogOrigin::Override) {
                        loaded += 1;
                    }
                }
                Err(error) => self.record_failure(&tag, error),
            }
        }
        loaded
    }

    /// Where `tag`'s catalog came from; `None` when it is not loaded.
    #[must_use]
    pub fn origin(&self, tag: &str) -> Option<CatalogOrigin> {
        self.origins.get(tag).copied()
    }

    /// The catalogs that did not load, sorted by tag.
    #[must_use]
    pub fn failed(&self) -> &[FailedCatalog] {
        &self.failed
    }

    /// What chose the current language.
    #[must_use]
    pub fn source(&self) -> LanguageSource {
        self.source
    }

    /// Records what chose the current language.
    pub fn set_source(&mut self, source: LanguageSource) {
        self.source = source;
    }

    /// The language-switch revision: moves for catalog changes and switches. A queued language
    /// operation, including its catalog reloads, advances it once (`editor.get_language`'s `generation`).
    #[must_use]
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// The language `system` selects: the operating system's language when a catalog matches it,
    /// else the source language.
    #[must_use]
    pub fn system_language(&self) -> String {
        self.os_language
            .as_deref()
            .and_then(|os| match_loaded(&self.localization, os))
            .filter(|tag| tag != BIDI_PSEUDO_LOCALE)
            .unwrap_or_else(|| SOURCE_LOCALE.to_owned())
    }

    /// Sets the operating system's language that `system` follows.
    pub fn set_os_language(&mut self, os: Option<String>) {
        self.os_language = os;
    }

    /// Loads the generated right-to-left test catalog when it is not loaded yet (spec § 8.3).
    fn ensure_bidi(&mut self) -> Result<(), LanguageError> {
        if self
            .localization
            .available
            .iter()
            .any(|t| t == BIDI_PSEUDO_LOCALE)
        {
            return Ok(());
        }
        let unloadable = |error: String| LanguageError::Unloadable {
            tag: BIDI_PSEUDO_LOCALE.to_owned(),
            error,
        };
        let english = self
            .localization
            .source_text(SOURCE_LOCALE)
            .ok_or_else(|| unloadable("the English catalog is not loaded".to_owned()))?;
        let text = match regia_ui::loc_pseudo::pseudo_bidi_source(english) {
            Ok(text) => text,
            Err(err) => {
                self.record_failure(BIDI_PSEUDO_LOCALE, err.to_string());
                return Err(unloadable(err.to_string()));
            }
        };
        if self.add_catalog_from(BIDI_PSEUDO_LOCALE, &text, CatalogOrigin::Generated) {
            Ok(())
        } else {
            Err(unloadable(
                self.failed
                    .iter()
                    .find(|f| f.tag == BIDI_PSEUDO_LOCALE)
                    .map_or_else(String::new, |f| f.error.clone()),
            ))
        }
    }

    fn target_of(&mut self, raw: &str) -> Result<Target, LanguageError> {
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case(SYSTEM_LANGUAGE) {
            return Ok(Target::plain(self.system_language()));
        }
        let tag = language_tag(trimmed).ok_or_else(|| LanguageError::BadTag(raw.to_owned()))?;
        if tag.eq_ignore_ascii_case(PSEUDO_LOCALE) {
            return Ok(Target {
                locale: SOURCE_LOCALE.to_owned(),
                pseudo: true,
                keys: false,
            });
        }
        if tag.eq_ignore_ascii_case(KEY_LOCALE) {
            return Ok(Target {
                locale: SOURCE_LOCALE.to_owned(),
                pseudo: false,
                keys: true,
            });
        }
        if tag.eq_ignore_ascii_case(BIDI_PSEUDO_LOCALE) {
            self.ensure_bidi()?;
            return Ok(Target::plain(BIDI_PSEUDO_LOCALE.to_owned()));
        }
        match_loaded(&self.localization, &tag)
            .filter(|found| found != BIDI_PSEUDO_LOCALE)
            .map(Target::plain)
            .ok_or(LanguageError::Unknown(tag))
    }

    /// Selects `raw`: a loaded tag or a parent of one (`fr-CA` picks `fr`), `system`, or a test
    /// locale (`en-XA` turns pseudo-localization on, `en-XD` key display, `ar-XB` loads the
    /// generated right-to-left catalog). Every label re-resolves on the next pass (spec § 7.5);
    /// the revision moves by one when anything changed.
    ///
    /// # Errors
    /// [`LanguageError`] when `raw` is not a tag, matches no catalog, or its catalog cannot load;
    /// the selection is then unchanged.
    pub fn select(&mut self, raw: &str) -> Result<SwitchOutcome, LanguageError> {
        let previous = self.language().to_owned();
        let revision = self.revision;
        let target = self.target_of(raw)?;
        let mut changed = self.localization.set_key_display(target.keys);
        changed |= self.localization.set_pseudo(target.pseudo);
        changed |= self.localization.set_locale(&target.locale);
        if changed {
            // Lazy catalog generation belongs to the same language selection.
            self.revision = revision + 1;
        }
        Ok(SwitchOutcome {
            language: self.language().to_owned(),
            previous,
            changed,
        })
    }

    /// Picks the start-up language from `hints` and the preference value `pref` in the order of
    /// spec § 7.4: flag, environment, preference (unless `system`), operating system. The first
    /// that selects a loaded catalog wins and is recorded as the source. When none does, the
    /// selection stays as it is (the source language in a new editor) with source `project`.
    pub fn start(&mut self, hints: &EditorLanguageHints, pref: Option<&str>) {
        self.os_language.clone_from(&hints.os);
        let pref = pref.filter(|p| !p.trim().eq_ignore_ascii_case(SYSTEM_LANGUAGE));
        let candidates = [
            (LanguageSource::Flag, hints.flag.as_deref()),
            (LanguageSource::Environment, hints.env.as_deref()),
            (LanguageSource::Settings, pref),
            (LanguageSource::Os, hints.os.as_deref()),
        ];
        for (source, raw) in candidates {
            let Some(raw) = raw else { continue };
            match self.select(raw) {
                Ok(_) => {
                    self.source = source;
                    return;
                }
                Err(err) => {
                    tracing::info!(target: "regia_editor", "editor language from {}: {err}", source.name());
                }
            }
        }
        self.source = LanguageSource::Project;
    }

    /// The selectable languages: every loaded catalog except the generated right-to-left one,
    /// then the three test locales (spec § 12.2), each with its own name, direction, origin and
    /// coverage.
    #[must_use]
    pub fn available(&self) -> Vec<LanguageEntry> {
        let _span = tracing::debug_span!("editor_l10n_available").entered();
        let mut tags: Vec<&String> = self
            .localization
            .available
            .iter()
            .filter(|t| t.as_str() != BIDI_PSEUDO_LOCALE)
            .collect();
        tags.sort();
        tags.dedup();
        let mut out: Vec<LanguageEntry> = tags
            .into_iter()
            .map(|tag| LanguageEntry {
                tag: tag.clone(),
                name: self.localization.self_name(tag).unwrap_or_else(|| tag.clone()),
                direction: direction_of(tag).name().to_owned(),
                origin: self.origin(tag).unwrap_or_default().name().to_owned(),
                coverage_percent: self.localization.coverage(tag).map_or(100.0, |c| c.percent),
            })
            .collect();
        out.extend(TEST_LOCALES.iter().map(|tag| LanguageEntry {
            tag: (*tag).to_owned(),
            name: (*tag).to_owned(),
            direction: direction_of(tag).name().to_owned(),
            origin: CatalogOrigin::Generated.name().to_owned(),
            coverage_percent: 100.0,
        }));
        out
    }

    /// The world mirror of this state (spec § 7.1).
    #[must_use]
    pub fn mirror(&self, started: bool) -> EditorLanguageState {
        EditorLanguageState {
            language: self.language().to_owned(),
            direction: self.direction().name().to_owned(),
            pseudo: self.localization.pseudo(),
            key_display: self.localization.key_display(),
            generation: self.revision,
            source: self.source.name().to_owned(),
            system_language: self.system_language(),
            started,
            available: self.available(),
            failed: self.failed.clone(),
            unresolved: self.unresolved(),
            seen: self.mirror_key(),
            catalog_sources: self.catalog_sources.clone(),
        }
    }

    fn mirror_key(&self) -> (u64, u64, usize) {
        (
            self.revision,
            self.localization.generation.0,
            self.unresolved.len(),
        )
    }
}

/// The editor language as the drawing thread last saw it, written at the start of each egui pass
/// (spec § 7.1). Agent handlers read it; `play.wait_until` can watch its `generation`.
#[derive(Resource, Reflect, Clone, Debug, Default, PartialEq)]
#[reflect(Resource, Default)]
pub struct EditorLanguageState {
    /// The selected language tag (a test locale's own tag while one is selected).
    pub language: String,
    /// `ltr` or `rtl`.
    pub direction: String,
    /// Whether pseudo-localization is on (`en-XA`).
    pub pseudo: bool,
    /// Whether labels show their keys (`en-XD`).
    pub key_display: bool,
    /// The language-switch revision ([`EditorL10n::revision`]).
    pub generation: u64,
    /// What chose the language ([`LanguageSource::name`]).
    pub source: String,
    /// The language `system` selects.
    pub system_language: String,
    /// Whether the start-up choice has run (an egui pass has started).
    pub started: bool,
    /// The selectable languages.
    pub available: Vec<LanguageEntry>,
    /// The catalogs that did not load.
    pub failed: Vec<FailedCatalog>,
    /// Keys the running code used that no catalog of the chain defines, sorted.
    pub unresolved: Vec<String>,
    /// The state counters this mirror was built from; an unchanged key skips the rebuild.
    #[reflect(ignore)]
    seen: (u64, u64, usize),
    /// Loaded source snapshots; ignored by reflection and shared across mirror clones.
    #[reflect(ignore)]
    catalog_sources: BTreeMap<String, Arc<str>>,
}

impl EditorLanguageState {
    /// The tags of [`EditorLanguageState::available`].
    #[must_use]
    pub fn tags(&self) -> Vec<String> {
        self.available.iter().map(|e| e.tag.clone()).collect()
    }
}

/// A pending language switch; the next egui pass applies it before drawing (spec § 7.1).
#[derive(Resource, Clone, Debug, Default, PartialEq, Eq)]
pub struct EditorLanguageRequest {
    /// The tag as asked for (`system`, a tag, or a test locale).
    pub language: String,
    /// What asked for it.
    pub source: LanguageSource,
}

/// The process's start-up language hints (spec § 7.4). The editor binary inserts
/// [`EditorLanguageHints::from_process`]; without the resource only the preference counts, so
/// headless tests do not depend on the machine's language.
#[derive(Resource, Clone, Debug, Default, PartialEq, Eq)]
pub struct EditorLanguageHints {
    /// The value of `--editor-language`.
    pub flag: Option<String>,
    /// The value of `REGIA_EDITOR_LANGUAGE`.
    pub env: Option<String>,
    /// The operating system's language.
    pub os: Option<String>,
}

impl EditorLanguageHints {
    /// The hints of this process: `--editor-language <tag>` (or `--editor-language=<tag>`) in
    /// `args`, the `REGIA_EDITOR_LANGUAGE` environment variable and the OS language.
    #[must_use]
    pub fn from_process(args: &[String]) -> Self {
        Self {
            flag: flag_value(args),
            env: regia_core::brand::env_var(LANGUAGE_ENV)
                .ok()
                .filter(|v| !v.trim().is_empty()),
            os: regia_platform::system_locale(),
        }
    }
}

/// The value of [`LANGUAGE_FLAG`] in `args` (the last one wins).
#[must_use]
pub fn flag_value(args: &[String]) -> Option<String> {
    let mut found = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == LANGUAGE_FLAG {
            found = iter.next().cloned();
        } else if let Some(value) = arg.strip_prefix(LANGUAGE_FLAG).and_then(|r| r.strip_prefix('=')) {
            found = Some(value.to_owned());
        }
    }
    found
}

/// The config directory of `world` ([`crate::editor_prefs::EditorConfigPaths`]), if any.
fn config_dir(world: &World) -> Option<PathBuf> {
    world
        .get_resource::<crate::editor_prefs::EditorConfigPaths>()
        .and_then(|paths| paths.dir.clone())
}

/// Runs at the start of every editor egui pass, before any label is drawn: on the first pass
/// loads the overrides and makes the start-up choice (spec § 7.4); then applies a pending
/// [`EditorLanguageRequest`] (reloading changed overrides first) and refreshes the
/// [`EditorLanguageState`] mirror when the state moved. A steady pass compares three counters.
pub fn begin_pass(world: &mut World) {
    let started = world
        .get_resource::<EditorLanguageState>()
        .is_some_and(|s| s.started);
    let request = world.remove_resource::<EditorLanguageRequest>();
    if started && request.is_none() {
        let key = with(|state| state.mirror_key());
        if world
            .get_resource::<EditorLanguageState>()
            .is_some_and(|m| m.seen == key)
        {
            return;
        }
    }
    let dir = config_dir(world);
    let hints = (!started).then(|| {
        world
            .get_resource::<EditorLanguageHints>()
            .cloned()
            .unwrap_or_default()
    });
    let pref = world
        .get_resource::<crate::editor_prefs::EditorPreferences>()
        .map(|prefs| prefs.text(LANGUAGE_PREF));
    let mirror = with(|state| {
        if let Some(hints) = &hints {
            let _span = tracing::debug_span!("editor_l10n_start").entered();
            if let Some(dir) = &dir {
                state.load_overrides(dir);
            }
            state.start(hints, pref.as_deref());
        }
        if let Some(request) = request {
            let _span = tracing::debug_span!("editor_l10n_switch").entered();
            let revision = state.revision;
            if let Some(dir) = &dir {
                state.load_overrides(dir);
            }
            match state.select(&request.language) {
                Ok(_) => state.source = request.source,
                Err(err) => tracing::warn!(target: "regia_editor", "editor language switch: {err}"),
            }
            if state.revision != revision {
                state.revision = revision + 1;
            }
        }
        let _span = tracing::debug_span!("editor_l10n_mirror").entered();
        state.mirror(true)
    });
    world.insert_resource(mirror);
}

/// The mirror for an agent handler: the world's, or (before any egui pass) one built from a fresh
/// state with the overrides of the config directory, stored with `started: false` so the first
/// pass still makes the start-up choice.
pub fn current_state(world: &mut World) -> EditorLanguageState {
    if let Some(state) = world.get_resource::<EditorLanguageState>() {
        return state.clone();
    }
    let mut fresh = EditorL10n::default();
    if let Some(dir) = config_dir(world) {
        fresh.load_overrides(&dir);
    }
    let mirror = fresh.mirror(false);
    world.insert_resource(mirror.clone());
    mirror
}

/// Applies a changed [`LANGUAGE_PREF`] value (spec § 7.5): once the start-up choice has run, a
/// value that selects another language queues a switch with source `settings`. Before that the
/// start-up choice reads the preference itself; a value equal to a pending request's is left alone
/// so `editor.set_language` with `persist: true` keeps its `agent` source.
pub fn apply_pref(world: &mut World, value: &str) {
    let Some(mirror) = world
        .get_resource::<EditorLanguageState>()
        .filter(|m| m.started)
        .map(|m| (m.tags(), m.system_language.clone(), m.language.clone()))
    else {
        return;
    };
    let (tags, system_language, current) = mirror;
    if world
        .get_resource::<EditorLanguageRequest>()
        .is_some_and(|r| r.language.eq_ignore_ascii_case(value.trim()))
    {
        return;
    }
    match match_available(&tags, &system_language, value) {
        Ok(language) if language != current => world.insert_resource(EditorLanguageRequest {
            language: value.trim().to_owned(),
            source: LanguageSource::Settings,
        }),
        Ok(_) => {}
        Err(err) => tracing::warn!(target: "regia_editor", "{LANGUAGE_PREF}: {err}"),
    }
}

/// The catalog-quality lists of spec § 12.3 for one language (`editor.l10n_missing_keys`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MissingKeys {
    /// The language checked.
    pub language: String,
    /// The number of English keys.
    pub keys: usize,
    /// English keys the language has no message for (they show the fallback).
    pub missing: Vec<String>,
    /// Translations whose recorded source hash no longer matches the English text.
    pub stale: Vec<String>,
    /// Keys whose `$variables` differ from the English message.
    pub placeholder_mismatch: Vec<String>,
    /// Keys defined more than once in the language's catalog.
    pub duplicates: Vec<String>,
    /// Keys the running code used that no catalog of the chain defines.
    pub unresolved: Vec<String>,
    /// Keys in the language's catalog that English does not have.
    pub unknown: Vec<String>,
}

/// Compares `target` (the language's catalog text) with `english` (spec § 12.3). `unresolved` is
/// passed through sorted.
#[must_use]
pub fn missing_keys(language: &str, english: &str, target: &str, unresolved: &[String]) -> MissingKeys {
    use regia_ui::{loc_check, loc_po};
    let _span = tracing::debug_span!("editor_l10n_missing_keys").entered();
    let en = loc_check::parse_locale(SOURCE_LOCALE, &[(CATALOG_FILE.to_owned(), english.to_owned())]);
    let tr = loc_check::parse_locale(language, &[(CATALOG_FILE.to_owned(), target.to_owned())]);
    let missing = en
        .messages
        .keys()
        .filter(|k| !tr.messages.contains_key(*k))
        .cloned()
        .collect();
    let unknown = tr
        .messages
        .keys()
        .filter(|k| !en.messages.contains_key(*k))
        .cloned()
        .collect();
    let placeholder_mismatch = en
        .messages
        .iter()
        .filter(|(key, info)| {
            tr.messages
                .get(*key)
                .is_some_and(|t| t.variables != info.variables)
        })
        .map(|(key, _)| key.clone())
        .collect();
    let duplicates: BTreeSet<String> = tr
        .findings
        .iter()
        .filter(|f| f.code == "loc_duplicate_key")
        .filter_map(|f| f.key.clone())
        .collect();
    let en_hashes: BTreeMap<String, String> = loc_po::ftl_blocks(english)
        .into_iter()
        .map(|b| (b.key, loc_po::source_hash(&b.pattern)))
        .collect();
    let stale: BTreeSet<String> = loc_po::ftl_blocks(target)
        .into_iter()
        .filter(|b| {
            b.source_hash
                .as_deref()
                .is_some_and(|h| en_hashes.get(&b.key).is_some_and(|en| en != h))
        })
        .map(|b| b.key)
        .collect();
    let mut unresolved = unresolved.to_vec();
    unresolved.sort();
    unresolved.dedup();
    MissingKeys {
        language: language.to_owned(),
        keys: en.messages.len(),
        missing,
        stale: stale.into_iter().collect(),
        placeholder_mismatch,
        duplicates: duplicates.into_iter().collect(),
        unresolved,
        unknown,
    }
}

/// The catalog text `editor.l10n_missing_keys` checks for `tag` (already matched): the override
/// when the config directory has one, else the shipped catalog; the test locales are built from
/// the English text. `None` when there is none.
#[must_use]
pub fn catalog_text(tag: &str, config_dir: Option<&Path>) -> Option<String> {
    let english = english_text(config_dir);
    if tag == PSEUDO_LOCALE || tag == KEY_LOCALE {
        return Some(english);
    }
    if tag == BIDI_PSEUDO_LOCALE {
        return regia_ui::loc_pseudo::pseudo_bidi_source(&english).ok();
    }
    if let Some(dir) = config_dir {
        let file = dir.join(OVERRIDE_DIR).join(tag).join(CATALOG_FILE);
        if let Ok(text) = std::fs::read_to_string(file) {
            return Some(text);
        }
    }
    SHIPPED_CATALOGS
        .iter()
        .find(|(t, _)| *t == tag)
        .map(|(_, text)| (*text).to_owned())
}

/// The English catalog text: the config directory's `en` override when present, else the shipped one.
#[must_use]
pub fn english_text(config_dir: Option<&Path>) -> String {
    config_dir
        .and_then(|dir| {
            regia_core::regular_file::read_to_string(
                dir.join(OVERRIDE_DIR).join(SOURCE_LOCALE).join(CATALOG_FILE),
            )
            .ok()
        })
        .or_else(|| {
            SHIPPED_CATALOGS
                .iter()
                .find(|(t, _)| *t == SOURCE_LOCALE)
                .map(|(_, text)| (*text).to_owned())
        })
        .unwrap_or_default()
}

/// Registers the reflected language types so `play.wait_until` can read [`EditorLanguageState`].
pub fn register(world: &mut World) {
    let registry = world
        .get_resource_or_insert_with(regia_ecs::reflect::AppTypeRegistry::default)
        .clone();
    let mut registry = registry.write();
    registry.register::<EditorLanguageState>();
    registry.register::<LanguageEntry>();
    registry.register::<FailedCatalog>();
}
