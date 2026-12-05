// SPDX-License-Identifier: MPL-2.0
//! Workspace status localization, translation argument order, and stable agent replies.

use egui_dock::{DockState, NodeIndex};
use regia_agent::extension::AgentExtension;
use regia_ecs::prelude::*;
use regia_editor::editor_layout;
use regia_editor::l10n::{self, EditorL10n};
use regia_editor::shell::Panel;
use regia_editor::workspaces::{self, DockViews, ViewRequest};
use serde_json::json;

struct ResetL10n;

impl Drop for ResetL10n {
    fn drop(&mut self) {
        l10n::with(|state| *state = EditorL10n::default());
    }
}

fn statuses() -> Vec<String> {
    let mut world = World::new();
    let mut lines = Vec::new();
    for command in [workspaces::MAXIMIZE_COMMAND, workspaces::FULLSCREEN_COMMAND] {
        lines.push(workspaces::run_command(&mut world, command).expect("command"));
    }
    let mut views = DockViews::default();
    let mut dock = editor_layout::default_dock();
    for workspace in workspaces::BUILT_IN_WORKSPACES {
        lines.push(
            workspaces::run_command(&mut world, &format!("workspace.{}", workspace.id))
                .expect("workspace command"),
        );
        // Both a switch and reselecting the same workspace produce localized status.
        for _ in 0..2 {
            lines.push(
                views
                    .apply(
                        &mut dock,
                        &mut world,
                        ViewRequest::SetWorkspace(workspace.id.to_owned()),
                    )
                    .expect("workspace")
                    .expect("status"),
            );
        }
    }
    for request in [
        ViewRequest::SetWorkspace("level".to_owned()),
        ViewRequest::ToggleMaximize(Some(Panel::Viewport)),
        ViewRequest::ToggleMaximize(None),
        ViewRequest::ToggleFullscreen,
        ViewRequest::ToggleFullscreen,
        ViewRequest::ToggleFullscreen,
        ViewRequest::LeaveFullscreen,
        ViewRequest::AddTab {
            panel: Panel::Preferences,
            near: Some(Panel::Viewport),
        },
        ViewRequest::Replace {
            from: Panel::Preferences,
            to: Panel::Terrain,
        },
    ] {
        lines.push(
            views
                .apply(&mut dock, &mut world, request)
                .expect("view request")
                .expect("status"),
        );
    }
    let mut dock = DockState::new(vec![Panel::Viewport]);
    dock.main_surface_mut()
        .split_right(NodeIndex::root(), 0.5, vec![Panel::Inspector]);
    for request in [
        ViewRequest::Swap {
            from: Panel::Viewport,
            other: Panel::Inspector,
        },
        ViewRequest::Join {
            from: Panel::Viewport,
            into: Panel::Inspector,
        },
    ] {
        lines.push(
            views
                .apply(&mut dock, &mut world, request)
                .expect("area request")
                .expect("status"),
        );
    }
    lines
}

#[test]
fn every_workspace_success_status_is_keyed_and_pseudo_localized() {
    let _reset = ResetL10n;
    let english = statuses();
    assert_eq!(
        &english[..2],
        ["Maximize or restore the panel", "Full-screen viewport"]
    );
    assert!(english.iter().any(|line| line == "Level workspace"));
    assert!(
        english
            .iter()
            .any(|line| line == "Viewport maximized (Ctrl+Space restores)")
    );
    assert!(
        english
            .iter()
            .any(|line| line == "Preferences replaced by Terrain")
    );
    l10n::with(|state| {
        state.localization_mut().set_pseudo(true);
    });
    let pseudo = statuses();
    assert_eq!(pseudo.len(), english.len());
    for (source, localized) in english.iter().zip(&pseudo) {
        assert_ne!(source, localized, "unlocalized status: {source}");
        for word in source.split(|c: char| !c.is_ascii_alphabetic()) {
            if word.len() > 2 && !matches!(word, "Ctrl" | "Space" | "Escape") {
                assert!(!localized.contains(word), "{word:?} leaked in {localized:?}");
            }
        }
    }
    l10n::with(|state| {
        assert!(state.unresolved().is_empty(), "{:?}", state.unresolved());
    });
}

#[test]
fn translated_statuses_can_reorder_arguments_and_keep_user_names() {
    let _reset = ResetL10n;
    l10n::with(|state| {
        assert!(state.add_catalog(
            "fr",
            "ed-panel-viewport = Vue\n\
             ed-panel-preferences = Réglages\n\
             ed-panel-terrain = Sol\n\
             ed-workspace-level-title = Niveau\n\
             ed-workspaces-workspace-status = Espace : { $title }\n\
             ed-workspaces-panel-maximized = Agrandi : { $panel }\n\
             ed-workspaces-tab-added = Ajout : { $panel }\n\
             ed-workspaces-panel-replaced = { $to } remplace { $from }\n"
        ));
        state.set_language("fr");
    });
    let mut world = World::new();
    assert_eq!(
        workspaces::run_command(&mut world, "workspace.level").expect("command"),
        "Espace : Niveau"
    );
    let mut views = DockViews::default();
    let mut dock = editor_layout::default_dock();
    for (request, expected) in [
        (ViewRequest::SetWorkspace("level".to_owned()), "Espace : Niveau"),
        (
            ViewRequest::ToggleMaximize(Some(Panel::Viewport)),
            "Agrandi : Vue",
        ),
        (
            ViewRequest::AddTab {
                panel: Panel::Preferences,
                near: Some(Panel::Viewport),
            },
            "Ajout : Réglages",
        ),
        (
            ViewRequest::Replace {
                from: Panel::Preferences,
                to: Panel::Terrain,
            },
            "Sol remplace Réglages",
        ),
    ] {
        assert_eq!(
            views
                .apply(&mut dock, &mut world, request)
                .expect("request")
                .as_deref(),
            Some(expected)
        );
    }
    let dir = regia_test_utils::unique_temp_dir("workspace-status-l10n");
    let config = regia_editor::editor_prefs::EditorConfigPaths::at(&dir);
    let layouts = workspaces::named_layout_dir(&dir);
    workspaces::save_named_layout(
        &layouts,
        "My Layout",
        &editor_layout::LayoutDoc::from_dock(&dock),
        true,
    )
    .expect("save");
    world.insert_resource(config);
    for _ in 0..2 {
        assert_eq!(
            views
                .apply(
                    &mut dock,
                    &mut world,
                    ViewRequest::SetWorkspace("user:My Layout".to_owned())
                )
                .expect("user workspace")
                .as_deref(),
            Some("Espace : My Layout")
        );
    }
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn workspace_agent_commands_keep_source_messages_in_pseudo_mode() {
    let _reset = ResetL10n;
    l10n::with(|state| {
        state.localization_mut().set_pseudo(true);
    });
    let mut world = World::new();
    regia_editor::agent_ext::install(&mut world);
    let extension = world.resource::<AgentExtension>().clone();
    let (_, handler) = extension.method("editor.command").expect("command handler");
    for (id, expected) in [
        (workspaces::MAXIMIZE_COMMAND, "Maximize or restore the panel"),
        (workspaces::FULLSCREEN_COMMAND, "Full-screen viewport"),
        ("workspace.level", "Level workspace"),
    ] {
        let response = handler(&mut world, &json!({ "run": id })).expect("agent command");
        assert_eq!(response["ran"]["message"], expected);
    }
    assert!(l10n::with(|state| state.localization().pseudo()));
}
