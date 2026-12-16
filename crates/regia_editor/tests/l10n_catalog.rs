// SPDX-License-Identifier: MPL-2.0
//! The editor's English catalog (`docs/specs/126-editor-localization.md` § 6): generated from the
//! `tr!` and `ed_str!` call sites and the table keys, never hand-edited.
//!
//! `REGIA_L10N_UPDATE=1 cargo test -p regia_editor --test l10n_catalog` rewrites
//! `crates/regia_editor/l10n/en/editor.ftl`; the other tests fail when the file is stale.

mod l10n_scan;

use std::collections::BTreeMap;
use std::path::PathBuf;

use l10n_scan::{keyed_calls, module_of, module_prefix};
use regia_editor::l10n::{self, SHIPPED_CATALOGS, ftl_message, key_is_well_formed};
use regia_ui::loc_check::parse_locale;
use regia_ui::localization::Localization;

fn crate_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn catalog_path() -> PathBuf {
    crate_dir().join("l10n/en/editor.ftl")
}

/// One message to generate: its key, English text, the file of its first site and its notes.
struct Entry {
    key: String,
    en: String,
    file: String,
    notes: Vec<String>,
}

/// The table-derived entries (spec § 5.2): enumerated in Rust, not scanned from text.
fn table_entries() -> Vec<Entry> {
    let mut out = Vec::new();
    let mut push = |key: String, en: &str, file: &str| {
        out.push(Entry {
            key,
            en: l10n::escape_pattern(en),
            file: file.to_owned(),
            notes: Vec::new(),
        });
    };
    for action in regia_editor::agent_parity::ACTIONS {
        push(
            l10n::table_key("ed-action", action.id),
            action.label,
            "agent_parity.rs",
        );
    }
    for pref in regia_editor::editor_prefs::PREFS {
        let base = l10n::table_key("ed-pref", pref.key);
        push(format!("{base}-label"), pref.label, "editor_prefs.rs");
        push(format!("{base}-description"), pref.description, "editor_prefs.rs");
        push(
            l10n::table_key("ed-pref-category", pref.category),
            pref.category,
            "editor_prefs.rs",
        );
        // `window_session::choice_label` falls back to the choice id as its English text.
        if let regia_editor::editor_prefs::PrefKind::Choice(choices) = pref.kind {
            for choice in choices {
                push(
                    l10n::table_key("ed-pref-choice", choice),
                    choice,
                    "window_session.rs",
                );
            }
        }
    }
    // World Settings row labels (`world_settings::field_label_text`).
    for (id, label) in regia_editor::world_settings::FIELD_LABELS {
        push(
            l10n::table_key("ed-world-settings-field", id),
            label,
            "world_settings.rs",
        );
    }
    // Dock-tab titles (`Panel::display_title`): the built-in panels and the panel instances.
    for panel in regia_editor::editor_layout::BUILT_IN_PANELS {
        push(l10n::table_key("ed-panel", panel.id()), panel.title(), "shell.rs");
    }
    for kind in [
        regia_editor::shell::InstancedPanel::Outliner,
        regia_editor::shell::InstancedPanel::Content,
        regia_editor::shell::InstancedPanel::Inspector,
    ] {
        for n in 1..=regia_editor::shell::MAX_PANEL_INSTANCE {
            if let Some(panel) = kind.instance(n) {
                push(l10n::table_key("ed-panel", panel.id()), panel.title(), "shell.rs");
            }
        }
    }
    // The command palette: every entry's title and category.
    let mut seen: Vec<String> = Vec::new();
    for def in regia_editor::command_palette::entries() {
        push(
            regia_editor::command_palette::command_title_key(def.id),
            def.title,
            "command_palette.rs",
        );
        let category_key = l10n::table_key("ed-command-category", def.category);
        if !seen.contains(&category_key) {
            push(category_key.clone(), def.category, "command_palette.rs");
            seen.push(category_key);
        }
    }
    // The built-in workspaces: the switcher's label and tooltip.
    for workspace in regia_editor::workspaces::BUILT_IN_WORKSPACES {
        let base = l10n::table_key("ed-workspace", workspace.id);
        push(format!("{base}-title"), workspace.title, "workspaces.rs");
        push(
            format!("{base}-description"),
            workspace.description,
            "workspaces.rs",
        );
    }
    // View ▸ Color Vision (`ColorVisionChoice::label_text`).
    for choice in &regia_editor::chrome_color_vision::CHOICES {
        push(
            l10n::table_key("ed-color-vision", choice.label),
            choice.label,
            "chrome_color_vision.rs",
        );
    }
    // The menu bar's own titles (`menus::menu_title_text`).
    for title in regia_editor::menus::menu_title_keys() {
        push(l10n::table_key("ed-menu", title), title, "menus.rs");
    }
    // Two table entries that derive one key must carry one English text.
    let mut by_key: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    for entry in &out {
        if let Some(first) = by_key.insert(entry.key.clone(), entry.en.clone()) {
            assert_eq!(
                first, entry.en,
                "table key `{}` derives from two different texts",
                entry.key
            );
        }
    }
    out
}

/// Every entry: code keys, then table keys. A repeated key keeps its first site.
fn entries() -> Vec<Entry> {
    let mut out: Vec<Entry> = keyed_calls(&crate_dir().join("src"))
        .into_iter()
        .map(|call| Entry {
            key: call.key,
            en: call.en,
            file: call.file,
            notes: call.notes,
        })
        .collect();
    out.extend(table_entries());
    // The language's own name, for the picker and `editor.get_language` (spec 126 § 4.1; the
    // runtime's `Localization::self_name` reads this message).
    out.push(Entry {
        key: l10n::LOCALE_NAME_KEY.to_owned(),
        en: "English".to_owned(),
        file: "l10n.rs".to_owned(),
        notes: vec![
            "The language's own name, shown in the language picker. A translation writes its own name."
                .to_owned(),
        ],
    });
    out
}

/// The catalog text for `entries` (spec § 6.2).
fn render(entries: &[Entry]) -> String {
    let mut by_key: BTreeMap<&str, &Entry> = BTreeMap::new();
    for entry in entries {
        by_key.entry(entry.key.as_str()).or_insert(entry);
    }
    let mut out = String::from(
        "# Generated by `REGIA_L10N_UPDATE=1 cargo test -p regia_editor --test l10n_catalog`. Do not edit.\n\
         # Source: crates/regia_editor/src (docs/specs/126-editor-localization.md § 6).\n",
    );
    for (key, entry) in by_key {
        out.push('\n');
        out.push_str(&format!("# {}\n", entry.file));
        for note in &entry.notes {
            out.push_str(&format!("# {note}\n"));
        }
        out.push_str(&ftl_message(key, &entry.en));
        out.push('\n');
    }
    out
}

fn write_atomic(path: &std::path::Path, text: &str) {
    let tmp = path.with_extension("ftl.tmp");
    std::fs::write(&tmp, text).expect("write the catalog");
    std::fs::rename(&tmp, path).expect("replace the catalog");
}

/// The first line where `want` and `have` differ, for the failure message.
fn first_difference(want: &str, have: &str) -> String {
    for (n, (w, h)) in want.lines().zip(have.lines()).enumerate() {
        if w != h {
            return format!("line {}: generated `{w}`, file has `{h}`", n + 1);
        }
    }
    format!(
        "the files differ in length (generated {} lines, file has {})",
        want.lines().count(),
        have.lines().count()
    )
}

/// Every key the code uses has an English entry and the file has no unused entry: the generated
/// catalog equals the checked-in one byte for byte.
#[test]
fn english_catalog_is_complete() {
    let want = render(&entries());
    if std::env::var_os("REGIA_L10N_UPDATE").is_some() {
        write_atomic(&catalog_path(), &want);
        return;
    }
    let have = std::fs::read_to_string(catalog_path()).unwrap_or_default();
    assert!(
        want == have,
        "crates/regia_editor/l10n/en/editor.ftl is stale: {}\nrefresh it with `REGIA_L10N_UPDATE=1 cargo test -p regia_editor --test l10n_catalog`",
        first_difference(&want, &have)
    );
}

/// One key never has two source texts.
#[test]
fn editor_key_has_one_source_text() {
    let mut seen: BTreeMap<String, (String, String)> = BTreeMap::new();
    let mut problems = Vec::new();
    for entry in entries() {
        match seen.get(&entry.key) {
            Some((en, file)) if *en != entry.en => problems.push(format!(
                "{}: `{}` in {} and `{}` in {}",
                entry.key, en, file, entry.en, entry.file
            )),
            Some(_) => {}
            None => {
                seen.insert(entry.key.clone(), (entry.en.clone(), entry.file.clone()));
            }
        }
    }
    assert!(
        problems.is_empty(),
        "keys with two source texts:\n{}",
        problems.join("\n")
    );
}

/// Keys follow the grammar and, in code, the module prefix (spec § 5.3).
#[test]
fn editor_keys_are_well_formed() {
    let mut problems = Vec::new();
    for call in keyed_calls(&crate_dir().join("src")) {
        if !key_is_well_formed(&call.key) {
            problems.push(format!(
                "{}:{}: `{}` is not a well-formed key",
                call.file, call.line, call.key
            ));
            continue;
        }
        let prefix = module_prefix(&module_of(&call.file));
        if !call.key.starts_with(&prefix) {
            problems.push(format!(
                "{}:{}: `{}` must start with `{prefix}` (the file's top-level module)",
                call.file, call.line, call.key
            ));
        }
    }
    for entry in table_entries() {
        if !key_is_well_formed(&entry.key) {
            problems.push(format!(
                "table key `{}` ({}) is not well-formed",
                entry.key, entry.file
            ));
        }
    }
    assert!(
        problems.is_empty(),
        "{} problem(s):\n{}",
        problems.len(),
        problems.join("\n")
    );
}

/// Each source text is a valid Fluent pattern, and the generated file loads in `Localization`.
#[test]
fn english_source_texts_parse() {
    let mut problems = Vec::new();
    for entry in entries() {
        let text = ftl_message(&entry.key, &entry.en);
        let parsed = parse_locale("en", &[("editor.ftl".to_owned(), text)]);
        if let Some(finding) = parsed.findings.first() {
            problems.push(format!("{} ({}): {}", entry.key, entry.file, finding.message));
        }
    }
    assert!(
        problems.is_empty(),
        "{} source text(s) do not parse:\n{}",
        problems.len(),
        problems.join("\n")
    );
    let loaded = Localization::new(vec![("en".to_owned(), render(&entries()))], Some("en".to_owned()));
    assert!(
        loaded.is_ok(),
        "the generated catalog does not load: {:?}",
        loaded.err()
    );
}

/// `SHIPPED_CATALOGS` lists exactly the directories under `l10n/`, each with its one `editor.ftl`.
#[test]
fn every_catalog_dir_is_shipped() {
    let root = crate_dir().join("l10n");
    let mut dirs: Vec<String> = std::fs::read_dir(&root)
        .expect("read l10n/")
        .filter_map(Result::ok)
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    dirs.sort();
    let mut shipped: Vec<String> = SHIPPED_CATALOGS
        .iter()
        .map(|(tag, _)| (*tag).to_owned())
        .collect();
    shipped.sort();
    assert_eq!(
        dirs, shipped,
        "SHIPPED_CATALOGS must list exactly the directories under l10n/"
    );
    for (tag, text) in SHIPPED_CATALOGS {
        let dir = root.join(tag);
        let files: Vec<String> = std::fs::read_dir(&dir)
            .expect("read a catalog dir")
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            files,
            ["editor.ftl"],
            "{tag}: a catalog is exactly one file (spec § 4.3)"
        );
        let on_disk = std::fs::read_to_string(dir.join("editor.ftl")).expect("read editor.ftl");
        assert!(
            on_disk == *text,
            "{tag}: the compiled-in catalog differs from the file (rebuild)"
        );
    }
}

/// No shipped catalog defines a key twice (spec § 4.3).
#[test]
fn editor_catalogs_have_no_duplicate_keys() {
    for (tag, text) in SHIPPED_CATALOGS {
        let parsed = parse_locale(tag, &[("editor.ftl".to_owned(), (*text).to_owned())]);
        let duplicates: Vec<String> = parsed
            .findings
            .iter()
            .filter(|f| f.code == "loc_duplicate_key" || f.code == "loc_parse_error")
            .map(|f| format!("{}: {}", f.key.clone().unwrap_or_default(), f.message))
            .collect();
        assert!(duplicates.is_empty(), "{tag}: {}", duplicates.join("; "));
    }
}

/// Every shipped catalog defines `locale-name` (the language's own name) and the runtime reads it
/// as the language's self name: the picker and `editor.get_language` need it (spec 126 § 4.1).
#[test]
fn every_catalog_defines_its_own_name() {
    for (tag, text) in l10n::SHIPPED_CATALOGS {
        let loc = regia_ui::localization::Localization::new(
            vec![((*tag).to_owned(), (*text).to_owned())],
            Some(l10n::SOURCE_LOCALE.to_owned()),
        )
        .unwrap_or_else(|e| panic!("catalog `{tag}` does not load: {e:?}"));
        let name = loc.self_name(tag);
        assert!(
            name.as_deref().is_some_and(|n| !n.trim().is_empty()),
            "catalog `{tag}` has no `{}` message (its own name)",
            l10n::LOCALE_NAME_KEY
        );
    }
}

/// `target` with a `# regia-source:` line (spec 126 § 6.3) directly above each message, holding the
/// hash of the English pattern it was translated from; earlier hash lines are replaced.
fn stamp_sources(english: &str, target: &str) -> String {
    use regia_ui::loc_po::{SOURCE_HASH_PREFIX, ftl_blocks, source_hash};
    let en: BTreeMap<String, String> = ftl_blocks(english)
        .into_iter()
        .map(|b| (b.key, source_hash(&b.pattern)))
        .collect();
    let key_lines: BTreeMap<usize, String> = ftl_blocks(target)
        .into_iter()
        .map(|b| (b.line as usize - 1, b.key))
        .collect();
    let mut out = String::with_capacity(target.len() + key_lines.len() * 36);
    for (n, line) in target.lines().enumerate() {
        if line.starts_with(SOURCE_HASH_PREFIX) {
            continue;
        }
        if let Some(hash) = key_lines.get(&n).and_then(|key| en.get(key)) {
            out.push_str(&format!("{SOURCE_HASH_PREFIX} {hash}\n"));
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Every shipped translation covers the English catalog: no missing, unknown, stale, duplicated
/// or placeholder-changed message, and each message records the English it was translated from.
/// `REGIA_L10N_RESTAMP=1` refreshes the recorded hashes (after the translations were reviewed).
#[test]
fn shipped_translations_track_english() {
    let english = std::fs::read_to_string(catalog_path()).expect("read the English catalog");
    let translations: Vec<&str> = SHIPPED_CATALOGS
        .iter()
        .map(|(tag, _)| *tag)
        .filter(|tag| *tag != l10n::SOURCE_LOCALE)
        .collect();
    assert!(
        !translations.is_empty(),
        "at least one translation ships with the editor"
    );
    for tag in translations {
        let path = crate_dir().join("l10n").join(tag).join("editor.ftl");
        let have = std::fs::read_to_string(&path).expect("read a translation");
        let want = stamp_sources(&english, &have);
        if std::env::var_os("REGIA_L10N_RESTAMP").is_some() {
            write_atomic(&path, &want);
            continue;
        }
        let report = regia_editor::l10n::runtime::missing_keys(tag, &english, &have, &[]);
        for (what, keys) in [
            ("missing", &report.missing),
            ("unknown", &report.unknown),
            ("stale", &report.stale),
            ("duplicated", &report.duplicates),
            ("placeholder-changed", &report.placeholder_mismatch),
        ] {
            assert!(
                keys.is_empty(),
                "{tag}: {} {what} message(s), first: {:?}",
                keys.len(),
                keys.iter().take(8).collect::<Vec<_>>()
            );
        }
        assert!(
            want == have,
            "l10n/{tag}/editor.ftl lacks source hashes: {}\nrefresh them with `REGIA_L10N_RESTAMP=1 cargo test -p regia_editor --test l10n_catalog`",
            first_difference(&want, &have)
        );
    }
}
