// SPDX-License-Identifier: MPL-2.0
//! Editor UI localization (`docs/specs/126-editor-localization.md`, ADR-10171).
//!
//! Every string the editor draws for a person to read goes through `tr!` (a call site with a
//! stable key and its English source text) or `ed_str!` (a table entry or constant that is not
//! shown yet). The editor owns one [`regia_ui::localization::Localization`] of its own, kept in a
//! thread-local of the thread that draws the egui pass; it is never the editor world's project
//! `Localization` resource (that one holds the game's text).
//!
//! The English catalog `l10n/en/editor.ftl` is generated from the call sites by
//! `REGIA_L10N_UPDATE=1 cargo test -p regia_editor --test l10n_catalog` and is never edited by
//! hand. A key that no catalog of the chain defines shows its source text, so the editor never
//! shows a key marker to a person (spec § 7.3).

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::{Display, Write as _};
use std::sync::Arc;

use regia_ui::loc_pseudo::{KEY_LOCALE, PSEUDO_LOCALE};
use regia_ui::localization::Localization;

pub mod agent;
pub mod runtime;

pub use agent::methods;
pub use runtime::{
    CatalogOrigin, EditorLanguageHints, EditorLanguageRequest, EditorLanguageState, FailedCatalog,
    LanguageEntry, LanguageError, LanguageSource, MissingKeys, SwitchOutcome, begin_pass,
};

/// The source locale of every editor string.
pub const SOURCE_LOCALE: &str = "en";

/// The message every catalog defines with the language's own name (`locale-name = Deutsch`): the
/// runtime's `Localization::self_name` reads it, and the language picker and `editor.get_language`
/// show it (spec 126 § 4.1). The generator writes it into the English catalog.
pub const LOCALE_NAME_KEY: &str = "locale-name";

/// The catalogs compiled into the editor: `(tag, text of its one `editor.ftl`)` (spec § 4.2).
/// A test checks the table lists exactly the directories under `crates/regia_editor/l10n/`.
/// `de` is a machine translation of the English catalog that records each message's English
/// source hash (spec § 6.3), so `editor.l10n_missing_keys` reports the messages English changed.
pub const SHIPPED_CATALOGS: &[(&str, &str)] = &[
    (SOURCE_LOCALE, include_str!("../l10n/en/editor.ftl")),
    ("de", include_str!("../l10n/de/editor.ftl")),
];

/// The longest key the catalog accepts, in bytes (spec § 5.3).
pub const MAX_KEY_LEN: usize = 64;

/// Whether `key` follows the key grammar `^ed-[a-z0-9]+(-[a-z0-9]+)*$`, at most [`MAX_KEY_LEN`] bytes.
#[must_use]
pub const fn key_is_well_formed(key: &str) -> bool {
    let bytes = key.as_bytes();
    if bytes.len() > MAX_KEY_LEN || bytes.len() < 4 {
        return false;
    }
    if bytes[0] != b'e' || bytes[1] != b'd' || bytes[2] != b'-' {
        return false;
    }
    let mut i = 3;
    let mut word_len = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'-' {
            if word_len == 0 {
                return false;
            }
            word_len = 0;
        } else if b.is_ascii_lowercase() || b.is_ascii_digit() {
            word_len += 1;
        } else {
            return false;
        }
        i += 1;
    }
    word_len > 0
}

/// A compile-time key check for `tr!` and `ed_str!`: a malformed key fails the build.
pub const fn assert_key(key: &str) {
    assert!(
        key_is_well_formed(key),
        "an editor l10n key is `ed-` then lowercase words joined by `-`, at most 64 bytes"
    );
}

/// One editor string: its key and its English source text. `Copy`, usable in `const` tables.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EdStr {
    /// The catalog key (`ed-outliner-empty`).
    pub key: &'static str,
    /// The English source text (Fluent pattern syntax).
    pub en: &'static str,
}

impl EdStr {
    /// The text in the editor's language (spec § 7.3).
    #[must_use]
    pub fn text(self) -> String {
        self.text_with(&[])
    }

    /// The text in the editor's language with Fluent variables; each value is formatted with
    /// `Display`. Served from a per-generation cache: by key without arguments, by key and
    /// formatted values with them.
    #[must_use]
    pub fn text_with(self, args: &[(&str, &dyn Display)]) -> String {
        with(|state| state.resolve(self.key, self.en, args))
    }
}

/// Resolves an editor string now, in the editor's language: `tr!("ed-outliner-empty", "No
/// entities")`, or with arguments `tr!("ed-outliner-selected", "{ $count } selected", count = n)`.
///
/// Both the key and the English text are string literals; the key must follow the grammar of
/// [`key_is_well_formed`] (checked at compile time). The result is a `String`, which every egui
/// text-taking call accepts.
#[macro_export]
macro_rules! tr {
    ($key:literal, $en:literal $(, $name:ident = $value:expr)* $(,)?) => {{
        const _: () = $crate::l10n::assert_key($key);
        $crate::l10n::EdStr { key: $key, en: $en }
            .text_with(&[$((stringify!($name), &($value) as &dyn ::std::fmt::Display)),*])
    }};
}

/// A string that is not shown yet (a table entry, a constant): `ed_str!("ed-prefs-reset", "Reset")`.
/// Read it with [`EdStr::text`] or [`EdStr::text_with`].
#[macro_export]
macro_rules! ed_str {
    ($key:literal, $en:literal) => {{
        const _: () = $crate::l10n::assert_key($key);
        $crate::l10n::EdStr { key: $key, en: $en }
    }};
}

/// The text direction of the editor's language (spec § 9.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    /// Left to right.
    Ltr,
    /// Right to left (`ar`, `he`, `fa`, `ur`).
    Rtl,
}

/// The most texts with arguments kept per generation; the cache is emptied when it would grow
/// past this (a value that changes every frame, such as a timing, must not grow it without bound).
const ARGS_CACHE_CAP: usize = 1024;

/// The editor's localization state: its own `Localization`, the text caches and the counters.
pub struct EditorL10n {
    localization: Localization,
    cache: HashMap<String, String>,
    /// Texts with arguments, keyed by `args_key`'s encoding of the key and the formatted values.
    args_cache: HashMap<String, String>,
    /// Scratch for the `args_cache` lookup key, reused so a cache hit allocates only its result.
    args_key: String,
    /// Scratch for [`table_text_for`] key normalization, reused across lookups.
    table_key_scratch: String,
    cache_generation: u64,
    fluent_formats: u64,
    unresolved: BTreeSet<String>,
    /// Keys resolved in this generation by a catalog further down the chain than the selected one
    /// (a German label that showed the English text), sorted.
    fell_back: BTreeSet<String>,
    /// Where each loaded catalog came from.
    origins: BTreeMap<String, runtime::CatalogOrigin>,
    /// Shared source snapshots keep world mirrors cheap to clone.
    catalog_sources: BTreeMap<String, Arc<str>>,
    /// Catalogs that did not load, sorted by tag.
    failed: Vec<runtime::FailedCatalog>,
    /// What chose the current language.
    source: runtime::LanguageSource,
    /// Moves by one for each switch or catalog change that took effect.
    revision: u64,
    /// The operating system's language, which `system` follows.
    os_language: Option<String>,
}

impl Default for EditorL10n {
    fn default() -> Self {
        Self::new(SHIPPED_CATALOGS)
    }
}

impl EditorL10n {
    /// A state over `catalogs` (`(tag, ftl)`), selecting [`SOURCE_LOCALE`]. A catalog that does
    /// not parse is left out with a warning; `en` always loads (a test generates and checks it).
    #[must_use]
    pub fn new(catalogs: &[(&str, &str)]) -> Self {
        let mut failed = Vec::new();
        let localization = catalogs
            .iter()
            .find(|(tag, _)| *tag == SOURCE_LOCALE)
            .and_then(|(tag, text)| load_source_catalog(tag, text, &mut failed))
            .unwrap_or_default();
        let mut origins = BTreeMap::new();
        if !failed
            .iter()
            .any(|f: &runtime::FailedCatalog| f.tag == SOURCE_LOCALE)
        {
            origins.insert(SOURCE_LOCALE.to_owned(), runtime::CatalogOrigin::Embedded);
        }
        let catalog_sources = localization
            .available
            .iter()
            .filter_map(|tag| {
                localization
                    .source_text(tag)
                    .map(|text| (tag.clone(), Arc::from(text)))
            })
            .collect();
        let mut this = Self {
            localization,
            catalog_sources,
            cache: HashMap::new(),
            args_cache: HashMap::new(),
            args_key: String::new(),
            table_key_scratch: String::new(),
            cache_generation: 0,
            fluent_formats: 0,
            unresolved: BTreeSet::new(),
            fell_back: BTreeSet::new(),
            origins,
            failed,
            source: runtime::LanguageSource::default(),
            revision: 0,
            os_language: None,
        };
        for (tag, text) in catalogs.iter().filter(|(tag, _)| *tag != SOURCE_LOCALE) {
            this.add_catalog_from(tag, text, runtime::CatalogOrigin::Embedded);
        }
        this.localization.set_locale(SOURCE_LOCALE);
        this.revision = 0;
        this
    }

    /// Adds or replaces one locale's catalog (an override replaces the shipped one, spec § 4.3).
    /// Returns `false` and logs when the tag or the text does not load.
    pub fn add_catalog(&mut self, tag: &str, text: &str) -> bool {
        self.add_catalog_from(tag, text, runtime::CatalogOrigin::Embedded)
    }

    /// Selects `tag` (or its nearest loaded parent) as a plain catalog; [`EditorL10n::select`]
    /// also takes `system` and the test locales. Returns whether the selection changed; the
    /// generation moves and the cache clears on the next resolve.
    pub fn set_language(&mut self, tag: &str) -> bool {
        let changed = self.localization.set_locale(tag);
        if changed {
            self.revision += 1;
        }
        changed
    }

    /// The selected language tag: `en-XD` while labels show their keys, `en-XA` while English is
    /// pseudo-localized, else the selected catalog's tag.
    #[must_use]
    pub fn language(&self) -> &str {
        if self.localization.key_display() {
            KEY_LOCALE
        } else if self.localization.pseudo() && self.localization.locale() == SOURCE_LOCALE {
            PSEUDO_LOCALE
        } else {
            self.localization.locale()
        }
    }

    /// The direction of the selected language.
    #[must_use]
    pub fn direction(&self) -> Direction {
        runtime::direction_of(self.language())
    }

    /// Bumped whenever the selected language or a catalog changes.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.localization.generation.0
    }

    /// How many times this state formatted a message with Fluent (monotonic). A steady frame
    /// leaves it unchanged, with or without arguments (spec § 7.3).
    #[must_use]
    pub fn fluent_formats(&self) -> u64 {
        self.fluent_formats
    }

    /// The keys that resolved nowhere in the chain and showed their source text, sorted.
    #[must_use]
    pub fn unresolved(&self) -> Vec<String> {
        self.unresolved.iter().cloned().collect()
    }

    /// The keys drawn since the language last changed that the selected catalog lacks and a
    /// catalog further down its chain supplied (English text under German), sorted. Empty in `en`
    /// and the test locales built from it.
    #[must_use]
    pub fn fell_back(&self) -> Vec<String> {
        self.fell_back.iter().cloned().collect()
    }

    /// The editor's localization (read-only).
    #[must_use]
    pub fn localization(&self) -> &Localization {
        &self.localization
    }

    /// The editor's localization (mutable), for the pseudo-locale and key-display switches.
    pub fn localization_mut(&mut self) -> &mut Localization {
        &mut self.localization
    }

    fn resolve(&mut self, key: &str, en: &str, args: &[(&str, &dyn Display)]) -> String {
        self.resolve_as(key, en, args, false)
    }

    /// [`EditorL10n::resolve`]; `plain` says `en` is plain text (a table entry), not a Fluent
    /// pattern, so the source-text fallback shows it as written.
    fn resolve_as(&mut self, key: &str, en: &str, args: &[(&str, &dyn Display)], plain: bool) -> String {
        if self.cache_generation != self.generation() {
            self.cache.clear();
            self.args_cache.clear();
            self.fell_back.clear();
            self.cache_generation = self.generation();
        }
        if args.is_empty() {
            if let Some(hit) = self.cache.get(key) {
                return hit.clone();
            }
        } else {
            // The same key with the same formatted values gives the same text in one generation:
            // a label redrawn every frame formats once (spec § 7.3). Each value is followed by
            // its byte length, so no two argument lists share an encoding.
            self.args_key.clear();
            self.args_key.push_str(key);
            for (name, value) in args {
                self.args_key.push('\u{1f}');
                self.args_key.push_str(name);
                self.args_key.push('=');
                let start = self.args_key.len();
                let _ = write!(self.args_key, "{value}");
                let len = self.args_key.len() - start;
                let _ = write!(self.args_key, "\u{1f}{len}");
            }
            if let Some(hit) = self.args_cache.get(self.args_key.as_str()) {
                return hit.clone();
            }
        }
        let _span = (!args.is_empty()).then(|| tracing::trace_span!("editor_l10n_resolve_args").entered());
        let owned: Vec<(String, String)> = args
            .iter()
            .map(|(name, value)| ((*name).to_owned(), value.to_string()))
            .collect();
        self.fluent_formats += 1;
        let text = if self.localization.has(key) {
            // A key that fell back earlier and now has a message is no longer missing (spec
            // § 7.3, § 12.3). Only a cache miss reaches here: once per key per generation.
            self.unresolved.remove(key);
            let selected = self.localization.locale();
            if selected != SOURCE_LOCALE && !self.localization.has_in(selected, key) {
                self.fell_back.insert(key.to_owned());
            }
            self.localization.resolve(key, &owned)
        } else {
            self.unresolved.insert(key.to_owned());
            if plain {
                en.to_owned()
            } else {
                source_text(en, &owned)
            }
        };
        if args.is_empty() {
            self.cache.insert(key.to_owned(), text.clone());
        } else {
            if self.args_cache.len() >= ARGS_CACHE_CAP {
                self.args_cache.clear();
            }
            self.args_cache.insert(self.args_key.clone(), text.clone());
        }
        text
    }
}

/// A `Localization` holding only the source catalog; `None` (with a warning, and an entry in
/// `failed`) when it does not load.
fn load_source_catalog(
    tag: &str,
    text: &str,
    failed: &mut Vec<runtime::FailedCatalog>,
) -> Option<Localization> {
    match Localization::new(
        vec![(tag.to_owned(), text.to_owned())],
        Some(SOURCE_LOCALE.to_owned()),
    ) {
        Ok(localization) => Some(localization),
        Err(err) => {
            tracing::warn!(target: "regia_editor", "editor catalog `{tag}` left out: {err}");
            failed.push(runtime::FailedCatalog {
                tag: tag.to_owned(),
                error: err.to_string(),
            });
            None
        }
    }
}

thread_local! {
    static STATE: RefCell<EditorL10n> = RefCell::new(EditorL10n::default());
}

/// Runs `f` on this thread's editor localization (the thread that draws the egui pass; every test
/// thread starts in `en`).
pub fn with<R>(f: impl FnOnce(&mut EditorL10n) -> R) -> R {
    STATE.with(|state| f(&mut state.borrow_mut()))
}

/// The selected language tag of this thread.
#[must_use]
pub fn language() -> String {
    with(|state| state.language().to_owned())
}

/// The direction of this thread's language.
#[must_use]
pub fn direction() -> Direction {
    with(|state| state.direction())
}

/// Whether this thread's language reads right to left, so the shell mirrors (spec § 9.2).
#[must_use]
pub fn mirrored() -> bool {
    direction() == Direction::Rtl
}

/// The arrow that means "forward" or "open" in the reading direction: `▸` (or `→` when `arrow`)
/// left to right, `◂` (or `←`) right to left (spec § 9.2).
#[must_use]
pub fn forward_glyph(arrow: bool) -> &'static str {
    match (mirrored(), arrow) {
        (false, false) => "▸",
        (false, true) => "→",
        (true, false) => "◂",
        (true, true) => "←",
    }
}

/// The layout of a shell panel's body: top to bottom, left-aligned left to right and
/// right-aligned right to left. egui lays every `ui.horizontal` inside a right-aligned vertical
/// layout from the right edge, so rows, labels and toolbars mirror with it (spec § 9.2).
#[must_use]
pub fn panel_layout() -> egui::Layout {
    if mirrored() {
        egui::Layout::top_down(egui::Align::Max)
    } else {
        egui::Layout::top_down(egui::Align::Min)
    }
}

/// The layout of a row's leading items: from the left edge left to right, from the right edge
/// right to left.
#[must_use]
pub fn leading_layout() -> egui::Layout {
    if mirrored() {
        egui::Layout::right_to_left(egui::Align::Center)
    } else {
        egui::Layout::left_to_right(egui::Align::Center)
    }
}

/// The layout of a row's trailing items (status text, close buttons): the opposite end from
/// [`leading_layout`].
#[must_use]
pub fn trailing_layout() -> egui::Layout {
    if mirrored() {
        egui::Layout::left_to_right(egui::Align::Center)
    } else {
        egui::Layout::right_to_left(egui::Align::Center)
    }
}

/// Draws `add` mirrored when the language reads right to left: inside [`panel_layout`], so every
/// `ui.horizontal` row in it starts at the right edge and labels align right. Left to right it
/// calls `add` on `ui` unchanged (no extra layout scope, so nothing moves).
pub fn mirror_scope<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    if mirrored() {
        ui.with_layout(panel_layout(), add).inner
    } else {
        add(ui)
    }
}

/// `ui.horizontal` whose row starts at the leading edge: under a right-to-left language egui
/// lays a horizontal row out from the right when its parent is right-aligned top-down.
pub fn horizontal<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> egui::InnerResponse<R> {
    mirror_scope(ui, |ui| ui.horizontal(add))
}

/// `ui.horizontal_wrapped` whose rows start at the leading edge (see [`horizontal`]).
pub fn horizontal_wrapped<R>(
    ui: &mut egui::Ui,
    add: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::InnerResponse<R> {
    mirror_scope(ui, |ui| ui.horizontal_wrapped(add))
}

/// The popup and tooltip anchor alignment for the current reading direction: anchored to the right
/// edge (`BOTTOM_END`, extending leftward) under a right-to-left language, and to the left edge
/// (`BOTTOM_START`, extending rightward) left to right (spec § 9.2).
#[must_use]
pub fn popup_align() -> egui::RectAlign {
    if mirrored() {
        egui::RectAlign::BOTTOM_END
    } else {
        egui::RectAlign::BOTTOM_START
    }
}

/// Builds a hover tooltip for `response` anchored and laid out in the current reading direction
/// (spec § 9.2).
#[must_use]
pub fn tooltip_for(response: &egui::Response) -> egui::Tooltip<'_> {
    let mut tip = egui::Tooltip::for_enabled(response);
    tip.popup = tip.popup.align(popup_align()).layout(panel_layout());
    tip
}

/// Shows a hover tooltip for `response` using [`tooltip_for`], anchored to the right edge under a
/// right-to-left language and to the left edge left to right.
pub fn show_tooltip_ui(response: &egui::Response, add: impl FnOnce(&mut egui::Ui)) {
    let _ = tooltip_for(response).show(add);
}

/// Shows a plain text hover tooltip for `response` using [`show_tooltip_ui`].
pub fn show_tooltip_text(response: &egui::Response, text: impl Into<egui::WidgetText>) {
    let text = text.into();
    show_tooltip_ui(response, |ui| {
        ui.label(text);
    });
}

/// The keys this thread drew since its language last changed that the selected catalog lacks
/// ([`EditorL10n::fell_back`]).
#[must_use]
pub fn fell_back() -> Vec<String> {
    with(|state| state.fell_back())
}

/// This thread's localization generation.
#[must_use]
pub fn generation() -> u64 {
    with(|state| state.generation())
}

/// This thread's monotonic count of Fluent formats (a steady frame adds none).
#[must_use]
pub fn fluent_formats() -> u64 {
    with(|state| state.fluent_formats())
}

/// Resolves a string whose key is known only at run time (a table entry): `key` in the editor's
/// language, `en` when no catalog of the chain has it. Behaves as `tr!` without arguments.
#[must_use]
pub fn table_text(key: &str, en: &'static str) -> String {
    with(|state| state.resolve_as(key, en, &[], true))
}

/// Like [`table_text`] over [`table_key`], reusing the thread-local scratch buffer to build the
/// normalized key without allocating.
#[must_use]
pub(crate) fn table_text_for(prefix: &str, id: &str, en: &'static str) -> String {
    with(|state| {
        let mut scratch = std::mem::take(&mut state.table_key_scratch);
        write_table_key(&mut scratch, prefix, id);
        let text = state.resolve_as(&scratch, en, &[], true);
        state.table_key_scratch = scratch;
        text
    })
}

/// `text` as a Fluent pattern that shows it literally (`{` and `}` become string placeables): how
/// the catalog stores a table entry's plain English.
#[must_use]
pub fn escape_pattern(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '{' => out.push_str("{\"{\"}"),
            '}' => out.push_str("{\"}\"}"),
            c => out.push(c),
        }
    }
    out
}

fn write_table_key(out: &mut String, prefix: &str, id: &str) {
    out.clear();
    out.reserve(prefix.len() + 1 + id.len());
    out.push_str(prefix);
    let mut pending_dash = true;
    for c in id.chars() {
        if c.is_ascii_alphanumeric() {
            if pending_dash {
                out.push('-');
                pending_dash = false;
            }
            out.push(c.to_ascii_lowercase());
        } else {
            pending_dash = true;
        }
    }
}

/// `prefix` + `-` + `id` with every character that is not `[a-z0-9]` replaced by `-` (runs of
/// them collapse to one, the ends are trimmed) and the rest lowercased: the table key scheme of
/// spec § 5.2 (`view.show_navigation` → `ed-panel-view-show-navigation` with prefix `ed-panel`).
#[must_use]
pub fn table_key(prefix: &str, id: &str) -> String {
    let mut out = String::with_capacity(prefix.len() + 1 + id.len());
    write_table_key(&mut out, prefix, id);
    out
}

/// One message of an `.ftl` file: `key = text`, with continuation lines indented four spaces and
/// a leading or trailing space kept through `{" "}` placeables (spec § 6.2). The generator and the
/// source-text fallback share it.
#[must_use]
pub fn ftl_message(key: &str, en: &str) -> String {
    let mut text = en.to_owned();
    let mut prefix = String::new();
    let mut suffix = String::new();
    while text.starts_with(' ') {
        text.remove(0);
        prefix.push_str("{\" \"}");
    }
    while text.ends_with(' ') {
        text.pop();
        suffix.push_str("{\" \"}");
    }
    let mut out = format!("{key} = {prefix}");
    let mut lines = text.split('\n');
    out.push_str(lines.next().unwrap_or_default());
    for line in lines {
        out.push('\n');
        if !line.is_empty() {
            out.push_str("    ");
            out.push_str(line);
        }
    }
    out.push_str(&suffix);
    out
}

/// The source text formatted with `args`, through a scratch English bundle (the fallback of a key
/// no catalog has). A text that does not parse comes back as written.
fn source_text(en: &str, args: &[(String, String)]) -> String {
    const SCRATCH: &str = "ed-scratch";
    let source = format!("{}\n", ftl_message(SCRATCH, en));
    match Localization::new(
        vec![(SOURCE_LOCALE.to_owned(), source)],
        Some(SOURCE_LOCALE.to_owned()),
    ) {
        Ok(scratch) => scratch.resolve(SCRATCH, args),
        Err(_) => en.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FR: &str = "ed-test-save = Enregistrer\ned-test-count = { $count ->\n    [one] { $count } entité\n   *[other] { $count } entités\n}\n";

    fn fresh() -> EditorL10n {
        EditorL10n::new(&[(SOURCE_LOCALE, "ed-test-save = Save\n"), ("fr", FR)])
    }

    /// A key resolves in the selected language and returns to English with it.
    #[test]
    fn tr_resolves_the_selected_language() {
        let mut state = fresh();
        let save = EdStr {
            key: "ed-test-save",
            en: "Save",
        };
        assert_eq!(state.resolve(save.key, save.en, &[]), "Save");
        assert!(state.set_language("fr"));
        assert_eq!(state.language(), "fr");
        assert_eq!(state.resolve(save.key, save.en, &[]), "Enregistrer");
        let count = EdStr {
            key: "ed-test-count",
            en: "{ $count } entities",
        };
        let one: &dyn Display = &1;
        let three: &dyn Display = &3;
        assert_eq!(state.resolve(count.key, count.en, &[("count", one)]), "1 entité");
        assert_eq!(
            state.resolve(count.key, count.en, &[("count", three)]),
            "3 entités"
        );
        assert!(state.set_language("en"));
        assert_eq!(state.resolve(save.key, save.en, &[]), "Save");
    }

    /// A key no catalog has shows its source text (formatted with the arguments), never a marker,
    /// and is listed as unresolved.
    #[test]
    fn tr_falls_back_to_source_text() {
        let mut state = fresh();
        let two: &dyn Display = &2;
        let text = state.resolve("ed-test-missing", "{ $n } files", &[("n", two)]);
        assert_eq!(text, "2 files");
        assert_eq!(state.resolve("ed-test-gap", "  padded  ", &[]), "  padded  ");
        assert_eq!(state.unresolved(), ["ed-test-gap", "ed-test-missing"]);
        // The thread-local state does the same through the macro (the real catalog lacks the key).
        assert_eq!(
            crate::tr!("ed-l10n-test-unlisted", "Not in the catalog"),
            "Not in the catalog"
        );
    }

    /// A key that fell back to its source text and then gained a message leaves `unresolved`
    /// (spec § 7.3, § 12.3); one that still resolves nowhere stays.
    #[test]
    fn unresolved_shrinks_when_a_catalog_defines_the_key() {
        let mut state = fresh();
        assert_eq!(state.resolve("ed-test-late", "Late", &[]), "Late");
        assert_eq!(state.resolve("ed-test-never", "Never", &[]), "Never");
        assert_eq!(state.unresolved(), ["ed-test-late", "ed-test-never"]);
        assert!(state.add_catalog(SOURCE_LOCALE, "ed-test-save = Save\ned-test-late = Arrived\n"));
        assert_eq!(state.resolve("ed-test-late", "Late", &[]), "Arrived");
        assert_eq!(state.resolve("ed-test-never", "Never", &[]), "Never");
        assert_eq!(state.unresolved(), ["ed-test-never"]);
    }

    /// A count is one Fluent select in the English source text (spec § 11): the fallback and the
    /// catalog pick the word form from the number, with no `(s)` and no suffix chosen in Rust.
    #[test]
    fn a_plural_select_picks_the_english_word_form() {
        let mut state = fresh();
        let en = "{ $count ->\n    [one] { $count } panel\n   *[other] { $count } panels\n} docked back";
        let one: &dyn Display = &1;
        let three: &dyn Display = &3;
        assert_eq!(
            state.resolve("ed-test-plural", en, &[("count", one)]),
            "1 panel docked back"
        );
        assert_eq!(
            state.resolve("ed-test-plural", en, &[("count", three)]),
            "3 panels docked back"
        );
        let catalog = format!("ed-test-save = Save\n{}\n", ftl_message("ed-test-plural", en));
        assert!(state.add_catalog(SOURCE_LOCALE, &catalog));
        assert_eq!(
            state.resolve("ed-test-plural", en, &[("count", one)]),
            "1 panel docked back"
        );
        assert_eq!(
            state.resolve("ed-test-plural", en, &[("count", three)]),
            "3 panels docked back"
        );
    }

    /// A steady frame of argument-free labels formats nothing with Fluent; a language switch
    /// formats each label once more.
    #[test]
    fn steady_frame_formats_nothing() {
        let mut state = fresh();
        let save = EdStr {
            key: "ed-test-save",
            en: "Save",
        };
        let frame = |state: &mut EditorL10n| {
            for _ in 0..50 {
                let _ = state.resolve(save.key, save.en, &[]);
            }
        };
        frame(&mut state);
        let after_first = state.fluent_formats();
        assert_eq!(after_first, 1);
        frame(&mut state);
        frame(&mut state);
        assert_eq!(
            state.fluent_formats(),
            after_first,
            "a steady frame must not format"
        );
        state.set_language("fr");
        frame(&mut state);
        assert_eq!(state.fluent_formats(), after_first + 1);
        // Table texts with a run-time key are cached the same way.
        let before = state.fluent_formats();
        for _ in 0..10 {
            let _ = state.resolve("ed-test-save", "Save", &[]);
        }
        assert_eq!(state.fluent_formats(), before);
    }

    /// A label with arguments redrawn with the same values formats once per generation; a new
    /// value formats again, and so does a language switch (spec § 7.3, ADR-10833).
    #[test]
    fn steady_arguments_format_once() {
        let mut state = fresh();
        let en = "{ $count } entities";
        let one: &dyn Display = &1;
        let three: &dyn Display = &3;
        assert_eq!(
            state.resolve("ed-test-count", en, &[("count", three)]),
            "3 entities"
        );
        let after_first = state.fluent_formats();
        for _ in 0..20 {
            assert_eq!(
                state.resolve("ed-test-count", en, &[("count", three)]),
                "3 entities"
            );
        }
        assert_eq!(state.fluent_formats(), after_first, "same values: no new format");
        assert_eq!(
            state.resolve("ed-test-count", en, &[("count", one)]),
            "1 entities"
        );
        assert_eq!(state.fluent_formats(), after_first + 1, "a new value formats");
        // Two argument lists that would read the same if joined naively stay apart.
        let ab: &dyn Display = &"a=b";
        let a: &dyn Display = &"a";
        let b: &dyn Display = &"b";
        let joined = state.resolve("ed-test-pair", "{ $x }|{ $y }", &[("x", ab), ("y", a)]);
        let split = state.resolve("ed-test-pair", "{ $x }|{ $y }", &[("x", a), ("y", b)]);
        assert_eq!((joined.as_str(), split.as_str()), ("a=b|a", "a|b"));
        assert!(state.set_language("fr"));
        assert_eq!(
            state.resolve("ed-test-count", en, &[("count", three)]),
            "3 entités"
        );
        assert_eq!(state.resolve("ed-test-count", en, &[("count", one)]), "1 entité");
    }

    /// A value that changes every frame (a timing) cannot grow the argument cache without bound.
    #[test]
    fn the_argument_cache_stays_bounded() {
        let mut state = fresh();
        for i in 0..(ARGS_CACHE_CAP * 3) {
            let value: &dyn Display = &i;
            let _ = state.resolve("ed-test-tick", "{ $i } ms", &[("i", value)]);
            assert!(state.args_cache.len() <= ARGS_CACHE_CAP);
        }
        let last: &dyn Display = &(ARGS_CACHE_CAP * 3 - 1);
        assert_eq!(
            state.resolve("ed-test-tick", "{ $i } ms", &[("i", last)]),
            format!("{} ms", ARGS_CACHE_CAP * 3 - 1)
        );
    }

    /// `ed_str!` is usable in a `const` table and keeps its key and English.
    #[test]
    fn ed_str_is_const() {
        const TABLE: &[EdStr] = &[
            crate::ed_str!("ed-l10n-test-first", "First"),
            crate::ed_str!("ed-l10n-test-second", "Second"),
        ];
        assert_eq!(TABLE[1].key, "ed-l10n-test-second");
        assert_eq!(TABLE[0].text(), "First");
        assert!(key_is_well_formed("ed-outliner-empty"));
        for bad in ["outliner-empty", "ed-", "ed--x", "ed-Upper", "ed-a_b", "ed-x-"] {
            assert!(!key_is_well_formed(bad), "{bad}");
        }
        assert!(!key_is_well_formed(&format!("ed-{}", "a".repeat(MAX_KEY_LEN))));
    }

    /// Numbers reach Fluent as numbers but print as written: no grouping, no rounding.
    #[test]
    fn numbers_print_as_written() {
        let mut state = fresh();
        let (a, b, c): (&dyn Display, &dyn Display, &dyn Display) = (&1_234_567, &1.234_567_9_f32, &-0.5);
        let text = state.resolve(
            "ed-test-nums",
            "{ $a } {$b} { $c }",
            &[("a", a), ("b", b), ("c", c)],
        );
        assert_eq!(text, "1234567 1.2345679 -0.5");
    }

    /// Table keys replace every non-alphanumeric run with one dash.
    #[test]
    fn table_keys_follow_the_scheme() {
        assert_eq!(
            table_key("ed-action", "view.show_navigation"),
            "ed-action-view-show-navigation"
        );
        assert_eq!(
            table_key("ed-pref-category", "Asset Browser"),
            "ed-pref-category-asset-browser"
        );
    }

    /// Source text with edge spaces or several lines survives the `.ftl` rendering.
    #[test]
    fn ftl_message_keeps_spaces_and_lines() {
        assert_eq!(ftl_message("ed-a-b", " x "), "ed-a-b = {\" \"}x{\" \"}");
        assert_eq!(ftl_message("ed-a-b", "one\ntwo"), "ed-a-b = one\n    two");
        assert_eq!(table_text("ed-test-unlisted", "  pad "), "  pad ");
        assert_eq!(escape_pattern("a {b} c"), "a {\"{\"}b{\"}\"} c");
        // A table entry with braces shows as written when no catalog has it.
        assert_eq!(table_text("ed-test-braces", "x {y}"), "x {y}");
    }

    /// Spec § 11: plural selects choose by each catalog's own CLDR categories (`fr` puts 0 in
    /// `one`; `pl` has `few` and `many`), and `NUMBER()` groups and separates digits the
    /// language's way, through `tr!`'s argument path and across a live switch.
    #[test]
    fn plural_and_number_follow_the_language() {
        const EN: &str = "ed-test-files = { $count ->\n    [one] { $count } file\n   *[other] { $count } files\n}\n\
                          ed-test-size = { NUMBER($size, maximumFractionDigits: 1) } KB\n";
        const FR: &str = "ed-test-files = { $count ->\n    [one] { $count } fichier\n   *[other] { $count } fichiers\n}\n\
                          ed-test-size = { NUMBER($size, maximumFractionDigits: 1) } Ko\n";
        const PL: &str = "ed-test-files = { $count ->\n    [one] { $count } plik\n    [few] { $count } pliki\n    \
                          [many] { $count } plik\u{f3}w\n   *[other] { $count } pliku\n}\n\
                          ed-test-size = { NUMBER($size, maximumFractionDigits: 1) } KB\n";
        let mut state = EditorL10n::new(&[(SOURCE_LOCALE, EN), ("fr", FR), ("pl", PL)]);
        let files = |state: &mut EditorL10n, n: u32| {
            let n: &dyn Display = &n;
            state.resolve("ed-test-files", "{ $count } files", &[("count", n)])
        };
        let size = |state: &mut EditorL10n| {
            let size: &dyn Display = &12345.54_f64;
            state.resolve("ed-test-size", "{ $size } KB", &[("size", size)])
        };
        // The digits with the grouping separator (a space of some width in fr and pl) removed.
        let digits = |text: &str| -> String { text.chars().filter(|c| !c.is_whitespace()).collect() };

        assert_eq!(files(&mut state, 0), "0 files");
        assert_eq!(files(&mut state, 1), "1 file");
        assert_eq!(size(&mut state), "12,345.5 KB");

        assert!(state.set_language("fr"));
        assert_eq!(files(&mut state, 0), "0 fichier");
        assert_eq!(files(&mut state, 1), "1 fichier");
        assert_eq!(files(&mut state, 2), "2 fichiers");
        let fr = size(&mut state);
        let fr_number = fr
            .strip_suffix(" Ko")
            .unwrap_or_else(|| panic!("fr size: {fr:?}"));
        assert_eq!(digits(fr_number), "12345,5", "fr size: {fr:?}");
        assert!(
            fr_number.chars().any(char::is_whitespace),
            "fr groups thousands: {fr:?}"
        );

        assert!(state.set_language("pl"));
        assert_eq!(files(&mut state, 1), "1 plik");
        assert_eq!(files(&mut state, 3), "3 pliki");
        assert_eq!(files(&mut state, 22), "22 pliki");
        assert_eq!(files(&mut state, 5), "5 plik\u{f3}w");
        assert_eq!(files(&mut state, 12), "12 plik\u{f3}w");
        let pl = size(&mut state);
        let pl_number = pl
            .strip_suffix(" KB")
            .unwrap_or_else(|| panic!("pl size: {pl:?}"));
        assert_eq!(digits(pl_number), "12345,5", "pl size: {pl:?}");

        assert!(state.set_language(SOURCE_LOCALE));
        assert_eq!(files(&mut state, 2), "2 files");
    }

    /// The sequence-timeline filter, the filtered track-list heading and the drop-bind undo label
    /// are in `l10n/de/editor.ftl` with the same `$` placeholders as English, each stamped with
    /// the FNV-1a hash of that English pattern.
    #[test]
    fn german_timeline_filter_messages_match_english_placeholders() {
        const KEYS: &[&str] = &[
            "ed-seq-timeline-filter-clear",
            "ed-seq-timeline-filter-keyed",
            "ed-seq-timeline-filter-keyed-help",
            "ed-seq-timeline-filter-kind-audio",
            "ed-seq-timeline-filter-kind-bool",
            "ed-seq-timeline-filter-kind-clip",
            "ed-seq-timeline-filter-kind-event",
            "ed-seq-timeline-filter-kind-fade",
            "ed-seq-timeline-filter-kind-float",
            "ed-seq-timeline-filter-kind-spatial-audio",
            "ed-seq-timeline-filter-kind-sub",
            "ed-seq-timeline-filter-kind-transform",
            "ed-seq-timeline-filter-kind-vec3",
            "ed-seq-timeline-filter-kind-video",
            "ed-seq-timeline-filter-kinds",
            "ed-seq-timeline-filter-options",
            "ed-seq-timeline-filter-options-active",
            "ed-seq-timeline-filter-search",
            "ed-seq-timeline-filter-search-help",
            "ed-seq-timeline-filter-selected",
            "ed-seq-timeline-filter-selected-help",
            "ed-seq-timeline-filter-shown",
            "ed-seq-tracks-tracks-filtered",
            "ed-seq-tracks-undo-bind-drop",
        ];
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let english_text = std::fs::read_to_string(root.join("l10n/en/editor.ftl")).expect("english catalog");
        let german_path = root.join("l10n/de/editor.ftl");
        let german_text = std::fs::read_to_string(&german_path).unwrap_or_default();
        assert!(
            !german_text.is_empty(),
            "missing {}: the shipped German catalog",
            german_path.display()
        );
        let report = super::runtime::missing_keys("de", &english_text, &german_text, &[]);
        let en = regia_ui::loc_po::ftl_blocks(&english_text);
        let de = regia_ui::loc_po::ftl_blocks(&german_text);
        for key in KEYS {
            assert!(
                !report.missing.iter().any(|k| k == key),
                "German catalog has no {key}"
            );
            assert!(
                !report.placeholder_mismatch.iter().any(|k| k == key),
                "{key} placeholders differ from English"
            );
            let english = en
                .iter()
                .find(|b| b.key == *key)
                .unwrap_or_else(|| panic!("english {key}"));
            let german = de
                .iter()
                .find(|b| b.key == *key)
                .unwrap_or_else(|| panic!("german {key}"));
            let hash = regia_ui::loc_po::source_hash(&english.pattern);
            assert_eq!(
                german.source_hash.as_deref(),
                Some(hash.as_str()),
                "{key} source hash"
            );
        }
    }
}
