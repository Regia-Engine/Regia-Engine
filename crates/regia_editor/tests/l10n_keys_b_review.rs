// SPDX-License-Identifier: MPL-2.0
//! Editor localization keys on every drawn surface (ADR-10226, ADR-10686).
//!
//! `Panel::display_title`, `BuiltInWorkspace::title_text` and the keyed catalogs exist, and
//! spec 126 § 3.1 requires every string the editor draws (including the workspace switcher, open-tab
//! lists, status toasts and shell toasts) to go through a key. These tests fail while those surfaces
//! still draw the English table fields. Agent answers stay the English source (spec 126 § 3.2):
//! `editor.workspace_list` titles and `editor.command`'s `ran.message` for `view.maximize_panel`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};

use regia_app::prelude::*;
use regia_editor::editor_layout;
use regia_editor::shell::Panel;
use regia_editor::workspaces::{self, DockViews, ViewRequest};
use serde_json::{Value, json};

/// Turns key display on for this thread and turns it off on drop (the test harness reuses threads).
#[must_use]
struct KeyDisplay {
    _private: (),
}

impl KeyDisplay {
    fn on() -> Self {
        regia_editor::l10n::with(|state| {
            let _ = state.set_language(regia_editor::l10n::SOURCE_LOCALE);
            let _ = state.localization_mut().set_key_display(true);
        });
        Self { _private: () }
    }
}

impl Drop for KeyDisplay {
    fn drop(&mut self) {
        regia_editor::l10n::with(|state| {
            let _ = state.localization_mut().set_key_display(false);
            let _ = state.set_language(regia_editor::l10n::SOURCE_LOCALE);
        });
    }
}

fn repo_path(rel: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").join(rel)
}

fn read_repo(rel: &str) -> String {
    let path = repo_path(rel);
    std::fs::read_to_string(&path).unwrap_or_else(|err| panic!("read {}: {err}", path.display()))
}

fn agent_call(world: &mut World, method: &str, params: &Value) -> Value {
    let (_, handler) = workspaces::methods()
        .into_iter()
        .chain(regia_editor::command_palette::methods())
        .find(|(schema, _)| schema.name == method)
        .unwrap_or_else(|| panic!("{method} is not registered"));
    handler(world, params).unwrap_or_else(|err| {
        let message = err.message;
        panic!("{method} failed: {message}");
    })
}

fn drawn_texts(world: &mut World, mut draw: impl FnMut(&mut egui::Ui, &mut World)) -> Vec<String> {
    let ctx = egui::Context::default();
    let size = egui::vec2(480.0, 720.0);
    let mut texts = Vec::new();
    for frame in 0..3 {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
            time: Some(f64::from(frame) * 0.1),
            ..Default::default()
        };
        let mut output = ctx.run_ui(raw, |ui| {
            egui::CentralPanel::default().show(ui, |ui| draw(ui, world));
        });
        output.textures_delta.clear();
        texts.clear();
        collect_texts(&output.shapes, &mut texts);
    }
    texts
}

fn collect_texts(shapes: &[egui::epaint::ClippedShape], out: &mut Vec<String>) {
    for clipped in shapes {
        collect_shape(&clipped.shape, out);
    }
}

fn collect_shape(shape: &egui::Shape, out: &mut Vec<String>) {
    match shape {
        egui::Shape::Text(text) => out.push(text.galley.text().to_owned()),
        egui::Shape::Vec(shapes) => shapes.iter().for_each(|shape| collect_shape(shape, out)),
        _ => {}
    }
}

fn flat(source: &str) -> String {
    source.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The source of the item whose first line starts with `signature`, up to the next item at the
/// same indent.
fn item_body(source: &str, signature: &str) -> String {
    let indent = signature.chars().take_while(|c| *c == ' ').count();
    let mut body = Vec::new();
    let mut started = false;
    for line in source.lines() {
        if !started {
            if line.starts_with(signature) {
                started = true;
                body.push(line);
            }
            continue;
        }
        if line.len() >= indent
            && line.as_bytes()[..indent].iter().all(|byte| *byte == b' ')
            && line[indent..].chars().next().is_some_and(|c| c != ' ')
            && is_item_start(&line[indent..])
        {
            break;
        }
        body.push(line);
    }
    assert!(started, "missing `{signature}`");
    body.join("\n")
}

fn is_item_start(stripped: &str) -> bool {
    const STARTS: &[&str] = &[
        "fn ",
        "pub fn ",
        "pub(crate) fn ",
        "pub struct ",
        "pub enum ",
        "struct ",
        "enum ",
        "impl ",
        "mod ",
        "pub mod ",
        "const ",
        "pub const ",
        "type ",
        "pub type ",
        "static ",
        "pub static ",
    ];
    STARTS.iter().any(|start| stripped.starts_with(start))
}

/// Replaces `tr!`, `ed_str!` and `table_text` calls with a space so a keyed English source no
/// longer counts as an unkeyed literal.
fn mask_keyed_calls(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    let mut rest = source;
    while !rest.is_empty() {
        if let Some(after) = strip_keyed_call(rest) {
            out.push(' ');
            rest = after;
            continue;
        }
        let ch = rest.chars().next().expect("non-empty");
        out.push(ch);
        rest = &rest[ch.len_utf8()..];
    }
    out
}

fn strip_keyed_call(source: &str) -> Option<&str> {
    const HEADS: &[&str] = &["tr!", "ed_str!", "table_text"];
    let head = HEADS.iter().find(|head| source.starts_with(**head))?;
    let after_head = &source[head.len()..];
    let ws = after_head.len() - after_head.trim_start().len();
    if !after_head[ws..].starts_with('(') {
        return None;
    }
    let end = call_end(source, head.len() + ws)?;
    Some(&source[end..])
}

fn call_end(source: &str, open: usize) -> Option<usize> {
    let mut depth = 0;
    let mut in_string = false;
    let mut escape = false;
    for (offset, ch) in source[open..].char_indices() {
        if in_string {
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(open + offset + ch.len_utf8());
                }
            }
            _ => {}
        }
    }
    None
}

fn require_absent(source: &str, needles: &[&str], label: &str, problems: &mut Vec<String>) {
    let masked = mask_keyed_calls(source);
    for needle in needles {
        if masked.contains(needle) {
            problems.push(format!("{label} still has unkeyed `{needle}`"));
        }
    }
}

fn finish(problems: &[String]) {
    let report = problems.join("\n");
    assert!(problems.is_empty(), "{report}");
}

/// The toolbar switcher draws `title_text()` (`ed-workspace-<id>-title`). `editor.workspace_list`
/// keeps the English title, and a user workspace name stays the name.
#[test]
fn the_workspace_switcher_uses_title_text_and_the_agent_list_stays_english() {
    let _keys = KeyDisplay::on();
    let level = workspaces::built_in_workspace("level").expect("level workspace");
    let keyed = level.title_text();
    assert!(
        keyed.contains("ed-workspace-level-title"),
        "key display resolves the workspace table: {keyed}"
    );
    assert_eq!(
        workspaces::workspace_label("user:Mine"),
        "Mine",
        "a user workspace name is data and stays as written"
    );

    let mut world = World::new();
    let listed = agent_call(&mut world, "editor.workspace_list", &json!({}));
    let agent_title = listed["workspaces"]
        .as_array()
        .expect("workspaces")
        .iter()
        .find(|entry| entry["id"] == "level")
        .expect("level row")["title"]
        .as_str()
        .expect("title");
    assert_eq!(agent_title, "Level", "editor.workspace_list stays English");

    let mut problems = Vec::new();
    let label = workspaces::workspace_label("level");
    if label != keyed {
        problems.push(format!(
            "workspace_label(\"level\") is {label:?}; the closed switcher uses title_text() {keyed:?}"
        ));
    }
    let texts = drawn_texts(&mut world, workspaces::workspace_switcher);
    assert!(
        !texts.is_empty(),
        "workspace_switcher drew no text: the harness captured nothing"
    );
    if !texts.iter().any(|text| text.contains("ed-workspace-level-title")) {
        problems.push(format!(
            "the closed workspace switcher does not draw ed-workspace-level-title: {texts:?}"
        ));
    }
    let source = read_repo("crates/regia_editor/src/workspaces.rs");
    let body = flat(&item_body(&source, "pub fn workspace_switcher("));
    if !body.contains(".title_text()") && !body.contains("::title_text") {
        problems.push(
            "workspace_switcher does not call title_text(); open rows draw the English entry title"
                .to_owned(),
        );
    }
    if body.contains("selectable_label(entry.id == current, entry.title.as_str())") {
        problems.push(
            "open workspace rows pass entry.title for every row, so a built-in row stays English".to_owned(),
        );
    }
    finish(&problems);
}

/// Open-tab buttons, the overflow list, and Join / Swap name the tab with `display_title()`.
#[test]
fn open_tab_lists_draw_display_title() {
    let _keys = KeyDisplay::on();
    let keyed = Panel::Outliner.display_title();
    assert!(
        keyed.contains("ed-panel-outliner"),
        "key display resolves the panel table: {keyed}"
    );
    let mut world = World::new();
    let texts = drawn_texts(&mut world, |ui, world| {
        workspaces::add_popup(ui, world, &[Panel::Outliner]);
    });
    assert!(
        !texts.is_empty(),
        "add_popup drew no text: the harness captured nothing"
    );
    let mut problems = Vec::new();
    if !texts.iter().any(|text| text.contains("ed-panel-outliner")) {
        problems.push(format!(
            "the open-tab button draws Panel::title, so Outliner is not ed-panel-outliner: {texts:?}"
        ));
    }
    let source = flat(&read_repo("crates/regia_editor/src/workspaces.rs"));
    for needle in ["ui.button(tab.title())", "into.title()", "other.title()"] {
        if source.contains(needle) {
            problems.push(format!(
                "workspaces GUI still draws `{needle}` (add popup, overflow, Join or Swap)"
            ));
        }
    }
    finish(&problems);
}

/// `DockViews::apply` toasts name the panel or workspace through the catalog. The same class covers
/// tab added, replaced, joined, swapped, restored and the full-screen sentences.
#[test]
fn workspace_toasts_name_panels_in_the_editor_language() {
    let _keys = KeyDisplay::on();
    let mut views = DockViews::default();
    let mut dock = editor_layout::default_dock();
    let mut world = World::new();
    let maximized = views
        .apply(
            &mut dock,
            &mut world,
            ViewRequest::ToggleMaximize(Some(Panel::Viewport)),
        )
        .unwrap_or_else(|err| {
            let message = err.message;
            panic!("maximize: {message}");
        })
        .expect("maximize returns a toast");
    let switched = views
        .apply(
            &mut dock,
            &mut world,
            ViewRequest::SetWorkspace("animation".to_owned()),
        )
        .unwrap_or_else(|err| {
            let message = err.message;
            panic!("set workspace: {message}");
        })
        .expect("set workspace returns a toast");

    let mut problems = Vec::new();
    if !maximized.contains("ed-panel-viewport") {
        problems.push(format!(
            "the maximize toast names the tab in English: {maximized}"
        ));
    }
    if !switched.contains("ed-workspace-animation-title") {
        problems.push(format!(
            "the workspace toast names the workspace in English: {switched}"
        ));
    }
    let source = read_repo("crates/regia_editor/src/workspaces.rs");
    let bodies = format!(
        "{}\n{}",
        item_body(&source, "    pub fn apply("),
        item_body(&source, "    fn set_workspace(")
    );
    require_absent(
        &bodies,
        &[
            "Areas joined",
            "Areas swapped",
            "Panel restored",
            "maximized (Ctrl+Space restores)",
            "Left the full-screen viewport",
            "Full-screen viewport (F11 or Escape leaves)",
            "tab added",
            "replaced by",
            "{title} workspace",
        ],
        "DockViews::apply / set_workspace",
        &mut problems,
    );
    finish(&problems);
}

/// The shell toasts `command_palette::run`. That string carries a catalog key. `editor.command`'s
/// `ran.message` for the same id stays the English sentence `Maximize or restore the panel`.
#[test]
fn palette_status_is_keyed_while_editor_command_stays_english() {
    let _keys = KeyDisplay::on();
    let mut world = World::new();
    let ran = agent_call(
        &mut world,
        "editor.command",
        &json!({"run": "view.maximize_panel", "limit": 1}),
    );
    let message = ran["ran"]["message"].as_str().expect("ran.message");
    assert_eq!(
        message, "Maximize or restore the panel",
        "editor.command ran.message stays this English sentence"
    );

    let mut toast_world = World::new();
    let toast = regia_editor::command_palette::run(&mut toast_world, "view.maximize_panel")
        .expect("view.maximize_panel runs");
    assert!(
        toast.contains("ed-"),
        "the palette status, which the shell assigns to the toast, is still the agent sentence: {toast}"
    );
}

/// Shell success toasts ADR-10226 (6) names are still raw English, including the material panel
/// lines the editor draws and the OS-window lines that interpolate `panel.title()`.
#[test]
fn shell_toast_literals_go_through_the_catalog() {
    let source = read_repo("crates/regia_editor/src/shell.rs");
    let mut problems = Vec::new();
    require_absent(
        &source,
        &[
            "\"Undone\"",
            "\"Nothing to undo\"",
            "\"Redone\"",
            "\"Nothing to redo\"",
            "\"No material is open\"",
            "\"back to the level\"",
            "\"prefab edits discarded\"",
            "floats in its own window\", panel.title()",
            "already floats\", panel.title()",
            "docked back\", panel.title()",
            "is docked\", panel.title()",
            "panel(s) docked back into the main window",
        ],
        "shell.rs",
        &mut problems,
    );
    finish(&problems);
}

/// Spec 126 § 5.2, ADR-10226 and the keys-b fragment name the `ed-workspace` table. The ADR and
/// the fragment still describe that table as unkeyed English.
#[test]
fn spec_and_adr_name_the_workspace_table() {
    let spec = read_repo("docs/specs/126-editor-localization.md");
    let spec_table = between(&spec, "### 5.2 Table-derived keys", "\n### 5.3");
    let adr = flat(&adr_section(&read_repo("docs/decisions.md"), "10226"));
    // The release fragment is an internal record the public export leaves out (ADR-11157).
    let fragment =
        regia_test_utils::internal_files::internal_text("docs/releases/v0.1.28-v08-editor-l10n-keys-b.md")
            .map(|text| flat(&text));
    let mut problems = Vec::new();
    if !spec_table.contains("ed-workspace") {
        problems.push("spec 126 § 5.2 has no ed-workspace row".to_owned());
    }
    if !adr.contains("ed-workspace") {
        problems.push("ADR-10226 does not name the ed-workspace table".to_owned());
    }
    const STALE: &str = "the workspace and utility-panel tables";
    if adr.contains(STALE) {
        problems.push(format!("ADR-10226 still says `{STALE}` are unkeyed"));
    }
    if fragment.as_deref().is_some_and(|f| f.contains(STALE)) {
        problems.push(format!(
            "docs/releases/v0.1.28-v08-editor-l10n-keys-b.md still says `{STALE}` are unkeyed"
        ));
    }
    finish(&problems);
}

fn between(text: &str, start: &str, end: &str) -> String {
    let at = text.find(start).unwrap_or_else(|| panic!("missing {start}"));
    let rest = &text[at..];
    let stop = rest
        .find(end)
        .unwrap_or_else(|| panic!("missing {end} after {start}"));
    rest[..stop].to_owned()
}

fn adr_section(text: &str, number: &str) -> String {
    let header = format!("## ADR-{number}:");
    let start = text.find(&header).unwrap_or_else(|| panic!("missing {header}"));
    let after = start + header.len();
    let end = text[after..]
        .find("\n## ADR-")
        .map(|offset| after + offset)
        .unwrap_or(text.len());
    text[start..end].to_owned()
}
