// SPDX-License-Identifier: MPL-2.0
//! Inline notify-map rows, backed by the same atomic editor as the agent protocol.
use regia_ecs::prelude::*;
use regia_framework::notify_bindings::{NotifyAction, NotifyMaps, NotifyRow};
use serde_json::json;

#[derive(Resource)]
struct Panel {
    asset: String,
    error: Option<String>,
    /// A row edit the map refused, kept on screen until it is one the map takes (a name being
    /// retyped is empty for a moment).
    draft: Option<RowDraft>,
}
impl Default for Panel {
    fn default() -> Self {
        Self {
            asset: "anim/default.notifymap.ron".into(),
            error: None,
            draft: None,
        }
    }
}

/// The refused edit of one row.
struct RowDraft {
    asset: String,
    index: usize,
    /// The stored row the edit was made on: another one there ends the draft.
    stored: NotifyRow,
    row: NotifyRow,
}
#[tracing::instrument(skip_all, name = "editor_notify_bindings_panel")]
pub(super) fn show(ui: &mut egui::Ui, world: &mut World) {
    world.init_resource::<Panel>();
    world.resource_scope(|world, mut state: Mut<Panel>| {
        ui.collapsing(tr!("ed-anim-notify-bindings", "Notify bindings"), |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(tr!("ed-anim-notify-map", "Map"));
                ui.add(crate::controls::floor_singleline(ui, &mut state.asset).desired_width(240.0));
                if ui.button(tr!("ed-anim-notify-load", "Load")).clicked() {
                    apply(world, &mut state, json!({"op": "load"}));
                }
                if ui.button(tr!("ed-anim-notify-create", "Create")).clicked() {
                    apply(
                        world,
                        &mut state,
                        json!({"op": "set", "ron": "(format_version: 1, rows: [])"}),
                    );
                }
                if ui.button(tr!("ed-anim-notify-undo", "Undo")).clicked() {
                    apply(world, &mut state, json!({"op": "undo"}));
                }
                if ui
                    .button(tr!("ed-anim-notify-default", "Use as project default"))
                    .clicked()
                {
                    apply(world, &mut state, json!({"op": "set_default"}));
                }
            });
            let map = world
                .get_resource::<NotifyMaps>()
                .and_then(|m| m.get(&state.asset))
                .cloned();
            if let Some(map) = map {
                egui::ScrollArea::vertical()
                    .id_salt("notify-binding-rows")
                    .max_height(240.0)
                    .show(ui, |ui| {
                        for (index, stored) in map.rows.into_iter().enumerate() {
                            let mut row = match &state.draft {
                                Some(draft)
                                    if draft.index == index
                                        && draft.asset == state.asset
                                        && draft.stored == stored =>
                                {
                                    draft.row.clone()
                                }
                                _ => stored.clone(),
                            };
                            let before = row.clone();
                            let mut remove = false;
                            ui.push_id(index, |ui| {
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(tr!("ed-anim-notify-match", "Match"));
                                    ui.add(
                                        crate::controls::floor_singleline(ui, &mut row.r#match)
                                            .desired_width(100.0),
                                    );
                                    let mut kind = row.action.kind();
                                    let names = [
                                        tr!("ed-anim-notify-sound", "Sound"),
                                        tr!("ed-anim-notify-vfx", "VFX"),
                                        tr!("ed-anim-notify-decal", "Decal"),
                                        tr!("ed-anim-notify-shake", "Camera shake"),
                                        tr!("ed-anim-notify-event", "Gameplay event"),
                                    ];
                                    egui::ComboBox::from_id_salt("action")
                                        .selected_text(&names[kind])
                                        .show_ui(ui, |ui| {
                                            for (i, name) in names.iter().enumerate() {
                                                ui.selectable_value(&mut kind, i, name);
                                            }
                                        });
                                    if kind != row.action.kind() {
                                        row.action = match kind {
                                            0 => NotifyAction::Sound {
                                                event: "sound".into(),
                                                bus: None,
                                            },
                                            1 => NotifyAction::Vfx {
                                                system: "system".into(),
                                                attach: false,
                                            },
                                            2 => NotifyAction::Decal {
                                                decal: "decal".into(),
                                                project_down_m: 1.0,
                                            },
                                            3 => NotifyAction::CameraShake {
                                                preset: "impact".into(),
                                                radius: 10.0,
                                            },
                                            _ => {
                                                row.socket = None;
                                                row.offset = [0.0; 3];
                                                row.max_distance = None;
                                                row.lod_max = None;
                                                NotifyAction::Event { name: "event".into() }
                                            }
                                        };
                                    }
                                    match &mut row.action {
                                        NotifyAction::Sound { event, bus } => {
                                            ui.add(crate::controls::floor_text_line(ui, event));
                                            optional_text(ui, &tr!("ed-anim-notify-bus", "Bus"), bus);
                                        }
                                        NotifyAction::Vfx { system, attach } => {
                                            ui.add(crate::controls::floor_text_line(ui, system));
                                            ui.checkbox(attach, tr!("ed-anim-notify-attach", "Attach"));
                                        }
                                        NotifyAction::Decal {
                                            decal,
                                            project_down_m,
                                        } => {
                                            ui.add(crate::controls::floor_text_line(ui, decal));
                                            ui.label(tr!("ed-anim-notify-project", "Project down (m)"));
                                            ui.add(
                                                egui::DragValue::new(project_down_m).range(0.001..=10000.0),
                                            );
                                        }
                                        NotifyAction::CameraShake { preset, radius } => {
                                            ui.add(crate::controls::floor_text_line(ui, preset));
                                            ui.label(tr!("ed-anim-notify-radius", "Radius (m)"));
                                            ui.add(egui::DragValue::new(radius).range(0.001..=10000.0));
                                        }
                                        NotifyAction::Event { name } => {
                                            ui.add(crate::controls::floor_text_line(ui, name));
                                        }
                                    }
                                    ui.label(tr!("ed-anim-notify-cooldown", "Cooldown (s)"));
                                    ui.add(
                                        egui::DragValue::new(&mut row.cooldown)
                                            .speed(0.01)
                                            .range(0.0..=3600.0),
                                    );
                                    remove = ui.button(tr!("ed-anim-notify-remove", "Remove")).clicked();
                                });
                                if row.action.kind() != 4 {
                                    ui.horizontal_wrapped(|ui| {
                                        optional_text(
                                            ui,
                                            &tr!("ed-anim-notify-socket", "Socket"),
                                            &mut row.socket,
                                        );
                                        ui.label(tr!("ed-anim-notify-offset", "Offset (m)"));
                                        for v in &mut row.offset {
                                            ui.add(egui::DragValue::new(v).speed(0.01));
                                        }
                                        let mut distance_on = row.max_distance.is_some();
                                        if ui
                                            .checkbox(
                                                &mut distance_on,
                                                tr!("ed-anim-notify-distance", "Max distance (m)"),
                                            )
                                            .changed()
                                        {
                                            row.max_distance = distance_on.then_some(50.0);
                                        }
                                        if let Some(value) = &mut row.max_distance {
                                            ui.add(egui::DragValue::new(value).range(0.0..=100000.0));
                                        }
                                        let mut lod_on = row.lod_max.is_some();
                                        if ui
                                            .checkbox(&mut lod_on, tr!("ed-anim-notify-lod", "Max LOD tier"))
                                            .changed()
                                        {
                                            row.lod_max = lod_on.then_some(1);
                                        }
                                        if let Some(value) = &mut row.lod_max {
                                            ui.add(egui::DragValue::new(value));
                                        }
                                    });
                                }
                            });
                            if remove {
                                apply(world, &mut state, json!({"op": "remove_row", "index": index}));
                                break;
                            }
                            if row != before {
                                apply(
                                    world,
                                    &mut state,
                                    json!({"op": "set_row", "index": index, "row": &row}),
                                );
                                if state.error.is_some() {
                                    state.draft = Some(RowDraft {
                                        asset: state.asset.clone(),
                                        index,
                                        stored,
                                        row,
                                    });
                                }
                            }
                            ui.separator();
                        }
                    });
                if ui.button(tr!("ed-anim-notify-add", "Add binding")).clicked() {
                    let row = NotifyRow::new(
                        "Footstep*",
                        NotifyAction::Sound {
                            event: "footstep_bank".into(),
                            bus: None,
                        },
                    );
                    apply(world, &mut state, json!({"op": "add_row", "row": row}));
                }
            }
            if let Some(error) = &state.error {
                ui.colored_label(ui.visuals().error_fg_color, error);
            }
        });
    });
}
fn optional_text(ui: &mut egui::Ui, label: &str, value: &mut Option<String>) {
    let mut text = value.clone().unwrap_or_default();
    ui.label(label);
    if ui
        .add(crate::controls::floor_singleline(ui, &mut text).desired_width(90.0))
        .changed()
    {
        *value = (!text.is_empty()).then_some(text);
    }
}
fn apply(world: &mut World, state: &mut Panel, edit: serde_json::Value) {
    match regia_agent::anim_notify_bindings::edit(world, &json!({"asset": state.asset, "edit": edit})) {
        Ok(result) => {
            if let Some(asset) = result.get("asset").and_then(serde_json::Value::as_str) {
                state.asset = asset.into();
            }
            state.error = None;
            state.draft = None;
        }
        Err(error) => state.error = Some(error.message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_framework::notify_bindings::NotifyMap;
    #[test]
    fn inline_notify_controls_have_agent_parity_routes() {
        use crate::agent_parity::{SiteClass, allowlist, parity_report, scan_sites};
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let sites: Vec<_> = scan_sites(&src)
            .expect("editor UI sites")
            .into_iter()
            .filter(|site| site.file == "anim/notify_bindings_panel.rs")
            .collect();
        assert!(!sites.is_empty(), "the inline table has scanned controls");
        let entries: Vec<_> = allowlist()
            .expect("parity allowlist")
            .into_iter()
            .filter(|entry| entry.file == "anim/notify_bindings_panel.rs")
            .collect();
        let report = parity_report(&sites, &entries);
        assert!(report.is_clean(), "{report:?}");
        for entry in entries {
            assert!(matches!(entry.class, SiteClass::Method | SiteClass::ViewOnly));
            if entry.class == SiteClass::Method {
                assert_eq!(entry.via, "anim.notify_map_edit");
            }
        }
    }

    #[test]
    fn inline_rows_use_the_atomic_undoable_agent_editor() {
        let dir = regia_test_utils::unique_temp_dir("notify-panel");
        std::fs::create_dir_all(&dir).expect("project root");
        let mut world = World::new();
        world.insert_resource(regia_agent::AgentSettings {
            project_dir: Some(dir.clone()),
        });
        let mut panel = Panel {
            asset: "anim\\default.notifymap.ron".into(),
            ..Panel::default()
        };
        apply(
            &mut world,
            &mut panel,
            json!({"op":"set", "ron": NotifyMap::new(Vec::new()).to_ron().expect("ron")}),
        );
        assert!(panel.error.is_none());
        assert_eq!(panel.asset, "anim/default.notifymap.ron");
        let path = dir.join(&panel.asset);
        let before = std::fs::read(&path).expect("before");
        let row = NotifyRow::new("Swing*", NotifyAction::Event { name: "hit".into() });
        apply(&mut world, &mut panel, json!({"op":"add_row", "row":row}));
        assert_eq!(
            world
                .resource::<NotifyMaps>()
                .get(&panel.asset)
                .expect("map")
                .rows
                .len(),
            1
        );
        apply(&mut world, &mut panel, json!({"op":"undo"}));
        assert_eq!(std::fs::read(&path).expect("undo"), before);
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    const SIZE: [f32; 2] = [1400.0, 900.0];

    /// A project folder with a loaded map of `names`, one event row each.
    fn world_with(folder: &str, names: &[&str]) -> (World, std::path::PathBuf) {
        let dir = regia_test_utils::unique_temp_dir(folder);
        std::fs::create_dir_all(&dir).expect("project root");
        let mut world = World::new();
        world.insert_resource(regia_agent::AgentSettings {
            project_dir: Some(dir.clone()),
        });
        world.init_resource::<Panel>();
        let rows = names
            .iter()
            .map(|n| NotifyRow::new(*n, NotifyAction::Event { name: "hit".into() }))
            .collect();
        world.resource_scope(|world, mut panel: Mut<Panel>| {
            let ron = NotifyMap::new(rows).to_ron().expect("ron");
            apply(world, &mut panel, json!({"op": "set", "ron": ron}));
            assert!(panel.error.is_none(), "{:?}", panel.error);
        });
        (world, dir)
    }

    fn matches(world: &World) -> Vec<String> {
        let asset = &world.resource::<Panel>().asset;
        let map = world.resource::<NotifyMaps>().get(asset).expect("map");
        map.rows.iter().map(|r| r.r#match.clone()).collect()
    }

    /// Opens the section and lets its animation finish.
    fn open_section(ctx: &egui::Context, world: &mut World) {
        use crate::canvas_keys::test_input::{frame, key, tab_to};
        ctx.all_styles_mut(|s| s.animation_time = 0.0);
        tab_to(ctx, SIZE, "Notify bindings", false, 20, |ui| show(ui, world));
        let space = vec![key(egui::Key::Space, egui::Modifiers::NONE)];
        for events in [space, vec![], vec![]] {
            frame(ctx, SIZE, events, |ui| show(ui, world));
        }
    }

    #[test]
    fn a_name_can_be_cleared_and_typed_again() {
        use crate::canvas_keys::test_input::{bounds_of, frame, key};
        use egui::accesskit::Role;
        use egui::{Event, Modifiers, PointerButton};
        let (mut world, dir) = world_with("notify-panel-draft", &["F"]);
        let ctx = egui::Context::default();
        open_section(&ctx, &mut world);
        let update = frame(&ctx, SIZE, vec![], |ui| show(ui, &mut world));
        // The Match box follows its label, below the map row.
        let match_box = update
            .nodes
            .iter()
            .filter(|(_, n)| n.role() == Role::TextInput && n.value() == Some("F"))
            .find_map(|(_, n)| n.bounds())
            .expect("match box");
        let _ = bounds_of;
        #[expect(clippy::cast_possible_truncation, reason = "screen points")]
        let pos = egui::pos2(
            match_box.x1 as f32 - 3.0,
            (match_box.y0 + match_box.y1) as f32 * 0.5,
        );
        for pressed in [true, false] {
            let click = Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed,
                modifiers: Modifiers::NONE,
            };
            frame(&ctx, SIZE, vec![Event::PointerMoved(pos), click], |ui| {
                show(ui, &mut world);
            });
        }
        let backspace = vec![key(egui::Key::Backspace, Modifiers::NONE)];
        frame(&ctx, SIZE, backspace, |ui| show(ui, &mut world));
        assert_eq!(matches(&world), ["F"], "an empty name is not stored");
        frame(&ctx, SIZE, vec![], |ui| show(ui, &mut world));
        frame(&ctx, SIZE, vec![Event::Text("Jump*".into())], |ui| {
            show(ui, &mut world);
        });
        assert_eq!(matches(&world), ["Jump*"]);
        assert!(world.resource::<Panel>().error.is_none());
        std::fs::remove_dir_all(dir).expect("cleanup");
    }
}
