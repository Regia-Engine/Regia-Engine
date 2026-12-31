// SPDX-License-Identifier: MPL-2.0
//! The editor's UI surface as the checked-in snapshot `docs/api-snapshots/editor-actions.txt`
//! records it: the action registry (what `editor.actions` lists), the menu tree (what
//! `editor.menu_list` lists), the palette commands with their default shortcuts, the fixed editor
//! keys and the built-in panels.
//!
//! `cargo xtask seat-parity` reads that snapshot (it cannot link the editor) to learn which agent
//! methods a UI control names and to check that every `panel`, `menu` and `shortcut` row of
//! `crates/regia_editor/agent-ui-paths.ron` names a panel, menu path or shortcut the editor has.
//! This test keeps the snapshot equal to what the editor really draws.
//!
//! Refresh: `REGIA_UPDATE_EDITOR_ACTIONS=1 cargo test -p regia_editor --test editor_actions_snapshot`

use std::fmt::Write as _;
use std::path::PathBuf;

const SNAPSHOT: &str = "docs/api-snapshots/editor-actions.txt";

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("workspace root")
}

/// Tabs and newlines would break the line format; labels never carry them, but a stray one must
/// not shift a column.
fn field(text: &str) -> String {
    text.replace(['\t', '\n'], " ")
}

/// The snapshot text.
fn render() -> String {
    let mut out = String::from(
        "# format: 1\n\
         # Editor UI surface (spec 143 § 5.5), read by `cargo xtask seat-parity`. Tab-separated:\n\
         #   action: <id> <panel> <class> <method or command id> <label>   (agent_parity::ACTIONS)\n\
         #   menu: <Menu ▸ Label> <method>                                   (menus::menu_tree)\n\
         #   command: <id> <default shortcut> <title>                        (command_palette::COMMANDS)\n\
         #   key: <chord> <what>                                             (editor_keymap::FIXED_EDITOR_KEYS)\n\
         #   panel: <id> <title>                                             (editor_layout::BUILT_IN_PANELS)\n\
         # Refresh: REGIA_UPDATE_EDITOR_ACTIONS=1 cargo test -p regia_editor --test editor_actions_snapshot\n",
    );
    for action in regia_editor::agent_parity::ACTIONS {
        let _ = writeln!(
            out,
            "action: {}\t{}\t{}\t{}\t{}",
            action.id,
            action.panel,
            action.path.class(),
            action.path.via().unwrap_or(""),
            field(action.label),
        );
    }
    for item in regia_editor::menus::menu_tree() {
        let _ = writeln!(
            out,
            "menu: {} ▸ {}\t{}",
            item.menu,
            field(&item.label),
            item.method
        );
    }
    for command in regia_editor::command_palette::COMMANDS.iter() {
        let _ = writeln!(
            out,
            "command: {}\t{}\t{}",
            command.id,
            command.shortcut,
            field(command.title),
        );
    }
    for (chord, what) in regia_editor::editor_keymap::FIXED_EDITOR_KEYS {
        let _ = writeln!(out, "key: {chord}\t{}", field(what));
    }
    for panel in regia_editor::editor_layout::BUILT_IN_PANELS {
        let _ = writeln!(out, "panel: {}\t{}", panel.id(), field(panel.title()));
    }
    out
}

#[test]
fn the_editor_actions_snapshot_is_current() {
    let path = workspace_root().join(SNAPSHOT);
    let want = render();
    if std::env::var_os("REGIA_UPDATE_EDITOR_ACTIONS").is_some() {
        let tmp = path.with_extension("txt.tmp");
        std::fs::write(&tmp, &want).expect("write the snapshot");
        std::fs::rename(&tmp, &path).expect("replace the snapshot");
        return;
    }
    let have = std::fs::read_to_string(&path).unwrap_or_default();
    if have != want {
        let have_lines: std::collections::BTreeSet<&str> = have.lines().collect();
        let want_lines: std::collections::BTreeSet<&str> = want.lines().collect();
        let added: Vec<&&str> = want_lines.difference(&have_lines).collect();
        let removed: Vec<&&str> = have_lines.difference(&want_lines).collect();
        panic!(
            "{SNAPSHOT} is out of date (added {added:?}, removed {removed:?}); refresh with \
             REGIA_UPDATE_EDITOR_ACTIONS=1 cargo test -p regia_editor --test editor_actions_snapshot"
        );
    }
}
