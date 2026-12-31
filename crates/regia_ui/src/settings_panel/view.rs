// SPDX-License-Identifier: MPL-2.0
//! Widget tree for the open settings panel.
//!
//! The tree is rebuilt when the tab, the registrations or the open flag change. A value edit
//! updates the readout text in place, so a slider drag does not reset the row.

use std::collections::BTreeSet;

use regia_app::prelude::*;
use regia_ecs::ecs::message::MessageCursor;
use regia_render::{RenderSettings, TimeOfDay};

use crate::color::UiColor;
use crate::focus::Focusable;
use crate::interaction::{TouchTarget, UiEvent, UiEventKind, UiValue};
use crate::layout::LayoutDirty;
use crate::node::{
    Background, BackgroundKind, Classes, Interactable, NodeName, NodeStyle, Selected, UiNode, UiRoot,
};
use crate::style::{Align, Dimension, Edges, FlexDirection, JustifyContent, Overflow, PositionType, Style};
use crate::text::{Text, TextContent, TextSpan, TextStyle, WrapMode};
use crate::theme::{ThemeColors, Themed, UiThemes};
use crate::widget_style::UiDensity;
use crate::widgets::{Button, Slider, Toggle};

use super::bind;
use super::model::{LABEL_FAMILY, NUMBER_FAMILY};
use super::nav::{self, InputDevice, SettingsNavEvent};
use super::panel::{
    SettingsHostBridge, SettingsPanel, SettingsPanelDir, SettingsPanelRequest, SettingsViewport,
};
use super::rows::{self, ControlRow, RowKind};

/// Marks a button, toggle or slider the panel owns.
#[derive(Component, Clone, Debug)]
pub(crate) struct SettingsControlId {
    /// Navigation target (`tab:quality`, `ctrl:light.hour`, `sandbox`).
    pub target: String,
    /// Document path the control writes. Empty for tabs, moods and the rebind row.
    pub path: String,
}

/// Built tree, so an idle frame does not spawn or rewrite nodes.
#[derive(Resource, Default)]
pub(crate) struct SettingsViewState {
    root: Option<Entity>,
    /// The [`SettingsViewport`] the tree was built for, as bits.
    viewport: [u32; 2],
    structure: u64,
    values: u64,
    focus: Option<String>,
    nodes: Vec<NodeBind>,
}

struct NodeBind {
    target: String,
    entity: Entity,
    readout: Option<Entity>,
}

/// Read cursor for [`UiEvent`] and [`SettingsNavEvent`], so each event is applied once.
#[derive(Resource, Default)]
struct SettingsEvents {
    ui: MessageCursor<UiEvent>,
    nav: MessageCursor<SettingsNavEvent>,
}

/// Adds the view resources and the `Last` system. The panel resources and messages are the plugin's.
pub(crate) fn install(app: &mut App) {
    app.init_resource::<SettingsViewState>()
        .init_resource::<SettingsEvents>()
        .add_systems(Last, tick);
}

/// Reads navigation and widget events, pushes a dirty document, then refreshes the tree.
pub(crate) fn tick(world: &mut World) {
    if world.get_resource::<SettingsPanel>().is_none() {
        return;
    }
    read_input(world);
    publish_settings(world);
    sync_view(world);
}

/// Pushes a dirty panel onto [`RenderSettings`] and [`TimeOfDay`], then the host bridge.
///
/// A reinforce-only pass writes the render resources again and does not call the host.
/// That second write lands after the settings plugin rebuilds a quality preset in `Update`.
///
/// Edits whose save failed stay in the document and are saved again by a later call.
pub fn publish_settings(world: &mut World) {
    if world.get_resource::<SettingsPanel>().is_none() {
        return;
    }
    pull_host_once(world);
    seed_once(world);
    let Some(panel) = world.get_resource::<SettingsPanel>() else {
        return;
    };
    if !panel.wants_apply() {
        if panel.save_pending() {
            save_unsaved(world, false);
        }
        return;
    }
    let dirty = panel.is_dirty();
    let doc = panel.document().clone();
    let mut settings = world
        .get_resource::<RenderSettings>()
        .cloned()
        .unwrap_or_default();
    let mut time = world.get_resource::<TimeOfDay>().copied().unwrap_or_default();
    bind::apply_document(&doc, &mut settings, &mut time);
    world.insert_resource(settings);
    world.insert_resource(time);
    if !dirty {
        if let Some(mut panel) = world.get_resource_mut::<SettingsPanel>() {
            panel.note_applied(false);
        }
        save_unsaved(world, false);
        return;
    }
    let settings = world.resource::<RenderSettings>().clone();
    let time = *world.resource::<TimeOfDay>();
    if let Some(mut panel) = world.get_resource_mut::<SettingsPanel>() {
        panel.reseed_graphics_from(&settings, &time);
    }
    let doc = world.resource::<SettingsPanel>().document().clone();
    let apply = world
        .get_resource::<SettingsHostBridge>()
        .map(|bridge| bridge.apply);
    if let Some(apply) = apply {
        apply(world, &doc);
    }
    save_unsaved(world, true);
    if let Some(mut panel) = world.get_resource_mut::<SettingsPanel>() {
        panel.note_applied(true);
    }
}

fn save_unsaved(world: &mut World, edited: bool) {
    let dir = world
        .get_resource::<SettingsPanelDir>()
        .and_then(|store| store.dir.clone());
    if let Some(mut panel) = world.get_resource_mut::<SettingsPanel>() {
        panel.save_tick(dir.as_deref(), edited);
    }
}

fn pull_host_once(world: &mut World) {
    let pulled = world
        .get_resource::<SettingsPanel>()
        .is_some_and(|panel| panel.host_pulled());
    if pulled {
        return;
    }
    let pull = world
        .get_resource::<SettingsHostBridge>()
        .map(|bridge| bridge.pull);
    if let Some(pull) = pull {
        pull(world);
    }
    if let Some(mut panel) = world.get_resource_mut::<SettingsPanel>() {
        panel.mark_host_pulled();
    }
}

fn seed_once(world: &mut World) {
    let blocked = world
        .get_resource::<SettingsPanel>()
        .is_some_and(|panel| panel.is_dirty() || panel.reseed_pending());
    if blocked {
        return;
    }
    let Some(settings) = world.get_resource::<RenderSettings>().cloned() else {
        return;
    };
    let time = world.get_resource::<TimeOfDay>().copied().unwrap_or_default();
    if let Some(mut panel) = world.get_resource_mut::<SettingsPanel>() {
        panel.seed_from(&settings, &time);
    }
}

fn read_input(world: &mut World) {
    let mut cursor = world.remove_resource::<SettingsEvents>().unwrap_or_default();
    let ui: Vec<UiEvent> = world
        .get_resource::<Messages<UiEvent>>()
        .map(|messages| cursor.ui.read(messages).cloned().collect())
        .unwrap_or_default();
    let nav: Vec<SettingsNavEvent> = world
        .get_resource::<Messages<SettingsNavEvent>>()
        .map(|messages| cursor.nav.read(messages).cloned().collect())
        .unwrap_or_default();
    world.insert_resource(cursor);
    for event in nav {
        apply_nav(world, event.device, event.input);
    }
    for event in ui {
        let Some(id) = world.get::<SettingsControlId>(event.target).cloned() else {
            continue;
        };
        match &event.kind {
            UiEventKind::ValueChanged(UiValue::Number(value)) => {
                if id.path.is_empty() {
                    continue;
                }
                if let Some(mut panel) = world.get_resource_mut::<SettingsPanel>()
                    && let Err(err) = panel.set_path(&id.path, &serde_json::json!(value))
                {
                    tracing::warn!(%err, path = %id.path, "settings slider rejected");
                }
            }
            UiEventKind::Click => apply_nav(world, InputDevice::Mouse, nav::point(id.target)),
            _ => {}
        }
    }
}

fn apply_nav(world: &mut World, device: InputDevice, input: super::nav::SettingsNavInput) {
    let effect = {
        let Some(mut panel) = world.get_resource_mut::<SettingsPanel>() else {
            return;
        };
        match panel.navigate(device, input) {
            Ok(effect) => effect,
            Err(err) => {
                tracing::warn!(%err, "settings navigation rejected");
                return;
            }
        }
    };
    if effect == super::nav::NavEffect::Rebind {
        world.write_message(SettingsPanelRequest::OpenRebind);
    }
}

fn viewport_bits(world: &World) -> [u32; 2] {
    let viewport = world
        .get_resource::<SettingsViewport>()
        .copied()
        .unwrap_or_default();
    [viewport.width.to_bits(), viewport.height.to_bits()]
}

fn sync_view(world: &mut World) {
    let Some(panel) = world.get_resource::<SettingsPanel>() else {
        return;
    };
    let open = panel.is_open();
    let structure = panel.structure_gen();
    let values = panel.value_gen();
    let focus = panel.focus_id();
    let viewport = viewport_bits(world);
    let state = world.get_resource::<SettingsViewState>();
    let same = state.is_some_and(|state| {
        state.structure == structure
            && state.viewport == viewport
            && state.values == values
            && state.focus == focus
            && state.root.is_some()
    });
    if !open {
        despawn_root(world);
        return;
    }
    if same {
        return;
    }
    let rebuild = world.get_resource::<SettingsViewState>().is_none_or(|state| {
        state.root.is_none() || state.structure != structure || state.viewport != viewport
    });
    if rebuild {
        let _span = tracing::info_span!("settings_panel.rebuild").entered();
        rebuild_tree(world);
    } else {
        refresh_values(world);
    }
    if let Some(mut dirty) = world.get_resource_mut::<LayoutDirty>() {
        dirty.mark();
    }
}

fn despawn_root(world: &mut World) {
    let root = world
        .get_resource::<SettingsViewState>()
        .and_then(|state| state.root);
    if let Some(root) = root {
        if world.get_entity(root).is_ok() {
            world.entity_mut(root).despawn();
        }
        if let Some(mut state) = world.get_resource_mut::<SettingsViewState>() {
            state.root = None;
            state.nodes.clear();
            state.structure = 0;
        }
    }
}

fn rebuild_tree(world: &mut World) {
    despawn_root(world);
    let colors = theme_colors(world);
    let touch = touch_min(world);
    let frame = {
        let viewport = world
            .get_resource::<SettingsViewport>()
            .copied()
            .unwrap_or_default();
        nav::frame_for(viewport.width, viewport.height)
    };
    let root = world
        .spawn((
            UiNode,
            UiRoot {
                target: crate::node::UiTarget::Window(None),
                sort_order: 8_000,
                ..Default::default()
            },
            NodeName("settings.root".into()),
            NodeStyle::new(Style {
                size: [Dimension::Percent(100.0), Dimension::Percent(100.0)],
                ..Default::default()
            }),
        ))
        .id();
    let card = spawn_child(
        world,
        root,
        (
            NodeName("settings.panel".into()),
            NodeStyle::new(Style {
                position: PositionType::Absolute,
                inset: Edges {
                    left: Dimension::Points(frame.card_x),
                    top: Dimension::Points(frame.card_y),
                    ..Default::default()
                },
                size: [Dimension::Points(frame.card_w), Dimension::Points(frame.card_h)],
                direction: FlexDirection::Column,
                overflow: [Overflow::Clip, Overflow::Clip],
                ..Default::default()
            }),
            Background {
                kind: BackgroundKind::Color(colors.surface),
            },
        ),
    );
    let panel = world.resource::<SettingsPanel>().clone();
    let tab_pairs = panel.tab_pairs();
    let mood_list = panel.moods().to_vec();
    let extra = panel.active_extra_controls();
    let sandbox = panel.sandbox_offered();
    let sandbox_on = panel.document().sandbox;
    let tabs = spawn_child(
        world,
        card,
        NodeStyle::new(Style {
            direction: FlexDirection::Row,
            size: [Dimension::Percent(100.0), Dimension::Points(frame.tab_h)],
            align_items: Align::Center,
            ..Default::default()
        }),
    );
    let body = spawn_child(
        world,
        card,
        NodeStyle::new(Style {
            direction: FlexDirection::Row,
            size: [Dimension::Percent(100.0), Dimension::Points(frame.body_h)],
            overflow: [Overflow::Clip, Overflow::Clip],
            ..Default::default()
        }),
    );
    let controls = spawn_child(
        world,
        body,
        NodeStyle::new(Style {
            direction: FlexDirection::Column,
            size: [Dimension::Points(frame.body_w), Dimension::Percent(100.0)],
            overflow: [Overflow::Clip, Overflow::Clip],
            ..Default::default()
        }),
    );
    let moods = spawn_child(
        world,
        body,
        NodeStyle::new(Style {
            direction: FlexDirection::Column,
            size: [Dimension::Points(frame.mood_w), Dimension::Percent(100.0)],
            ..Default::default()
        }),
    );
    let mut nodes = Vec::new();
    for (id, title) in tab_pairs {
        let target = format!("tab:{id}");
        spawn_button(world, tabs, &target, &title, "", &colors, touch, &mut nodes);
    }
    for mood in mood_list {
        let target = format!("mood:{}", mood.id);
        spawn_button(world, moods, &target, &mood.name, "", &colors, touch, &mut nodes);
    }
    for row in rows::rows_for(panel.document(), extra.as_deref()) {
        spawn_row(world, controls, &row, &colors, touch, frame.row_h, &mut nodes);
    }
    if sandbox {
        let on = sandbox_on;
        let row = ControlRow {
            target: "sandbox".into(),
            path: "sandbox".into(),
            label: "Sandbox".into(),
            value_label: if on { "on".into() } else { "off".into() },
            kind: RowKind::Toggle(on),
        };
        spawn_row(world, controls, &row, &colors, touch, frame.row_h, &mut nodes);
    }
    let focus = panel.focus_id();
    let structure = panel.structure_gen();
    let values = panel.value_gen();
    let viewport = viewport_bits(world);
    world.insert_resource(SettingsViewState {
        root: Some(root),
        viewport,
        structure,
        values,
        focus,
        nodes,
    });
    apply_selected(world);
}

fn refresh_values(world: &mut World) {
    let panel = world.resource::<SettingsPanel>().clone();
    let extra = panel.active_extra_controls();
    let rows = rows::rows_for(panel.document(), extra.as_deref());
    let binds: Vec<(String, Option<Entity>)> = world
        .resource::<SettingsViewState>()
        .nodes
        .iter()
        .map(|node| (node.target.clone(), node.readout))
        .collect();
    for (target, readout) in binds {
        let Some(row) = rows.iter().find(|row| row.target == target).cloned() else {
            continue;
        };
        if let Some(readout) = readout {
            set_lit(world, readout, &row.value_label);
        }
        let Some(entity) = control_entity(world, &target) else {
            continue;
        };
        match row.kind {
            RowKind::Toggle(on) => {
                if let Some(mut toggle) = world.get_mut::<Toggle>(entity) {
                    toggle.checked = on;
                }
            }
            RowKind::Slider {
                value,
                min,
                max,
                step,
            } => {
                if let Some(mut slider) = world.get_mut::<Slider>(entity) {
                    slider.value = value;
                    slider.min = min;
                    slider.max = max;
                    slider.step = step;
                }
            }
            _ => {}
        }
    }
    if panel.sandbox_offered()
        && let Some(readout) = world
            .resource::<SettingsViewState>()
            .nodes
            .iter()
            .find(|node| node.target == "sandbox")
            .and_then(|node| node.readout)
    {
        let label = if panel.document().sandbox { "on" } else { "off" };
        set_lit(world, readout, label);
        if let Some(entity) = control_entity(world, "sandbox")
            && let Some(mut toggle) = world.get_mut::<Toggle>(entity)
        {
            toggle.checked = panel.document().sandbox;
        }
    }
    let focus = world.resource::<SettingsPanel>().focus_id();
    let values = world.resource::<SettingsPanel>().value_gen();
    if let Some(mut state) = world.get_resource_mut::<SettingsViewState>() {
        state.values = values;
        state.focus = focus;
    }
    apply_selected(world);
}

fn apply_selected(world: &mut World) {
    let wanted = selected_targets(world.resource::<SettingsPanel>());
    let entities: Vec<(String, Entity)> = world
        .resource::<SettingsViewState>()
        .nodes
        .iter()
        .map(|node| (node.target.clone(), node.entity))
        .collect();
    for (target, entity) in entities {
        let has = world.get::<Selected>(entity).is_some();
        let want = wanted.contains(&target);
        if want && !has {
            world.entity_mut(entity).insert(Selected);
        } else if !want && has {
            world.entity_mut(entity).remove::<Selected>();
        }
    }
}

fn selected_targets(panel: &SettingsPanel) -> BTreeSet<String> {
    let mut set = BTreeSet::new();
    if let Some(id) = panel.focus_id() {
        set.insert(id);
    }
    set.insert(format!("tab:{}", panel.document().active_tab));
    if let Some(mood) = &panel.document().active_mood {
        set.insert(format!("mood:{mood}"));
    }
    if panel.sandbox_offered() && panel.document().sandbox {
        set.insert("sandbox".into());
    }
    let extra = panel.active_extra_controls();
    for row in rows::rows_for(panel.document(), extra.as_deref()) {
        if let RowKind::Pick { selected: true, .. } = row.kind {
            set.insert(row.target);
        }
    }
    set
}

fn spawn_row(
    world: &mut World,
    parent: Entity,
    row: &ControlRow,
    colors: &ThemeColors,
    touch: f32,
    row_h: f32,
    nodes: &mut Vec<NodeBind>,
) {
    let line = spawn_child(
        world,
        parent,
        NodeStyle::new(Style {
            direction: FlexDirection::Row,
            align_items: Align::Center,
            min_size: [Dimension::Auto, Dimension::Points(row_h)],
            size: [Dimension::Percent(100.0), Dimension::Points(row_h)],
            padding: Edges::px(4.0),
            ..Default::default()
        }),
    );
    spawn_child(world, line, label_text(&row.label, 14.0, colors.text));
    let readout = if row.value_label.is_empty() && !matches!(row.kind, RowKind::Slider { .. }) {
        None
    } else {
        Some(spawn_child(
            world,
            line,
            number_text(&row.value_label, 14.0, colors.text),
        ))
    };
    let control = match &row.kind {
        RowKind::Slider {
            value,
            min,
            max,
            step,
        } => Some(spawn_child(
            world,
            line,
            (
                SettingsControlId {
                    target: row.target.clone(),
                    path: row.path.clone(),
                },
                NodeName(row.target.clone()),
                Interactable::default(),
                Focusable::default(),
                TouchTarget { min_px: touch },
                Slider {
                    value: *value,
                    min: *min,
                    max: *max,
                    step: *step,
                },
                NodeStyle::new(Style {
                    size: [Dimension::Points(160.0), Dimension::Points(touch)],
                    ..Default::default()
                }),
                Themed::default(),
            ),
        )),
        RowKind::Toggle(on) => Some(spawn_child(
            world,
            line,
            (
                SettingsControlId {
                    target: row.target.clone(),
                    path: row.path.clone(),
                },
                NodeName(row.target.clone()),
                Interactable::default(),
                Focusable::default(),
                TouchTarget { min_px: touch },
                Toggle { checked: *on },
                Button,
                Classes(vec!["button".into()]),
                Themed::default(),
            ),
        )),
        RowKind::Pick { .. } | RowKind::Choice { .. } | RowKind::Rebind => {
            let title = if matches!(row.kind, RowKind::Rebind) {
                "Rebind"
            } else {
                row.label.as_str()
            };
            Some(spawn_child(
                world,
                line,
                (
                    SettingsControlId {
                        target: row.target.clone(),
                        path: row.path.clone(),
                    },
                    NodeName(row.target.clone()),
                    NodeStyle::new(Style {
                        padding: Edges::px(8.0),
                        min_size: [Dimension::Auto, Dimension::Points(touch)],
                        justify_content: JustifyContent::Center,
                        align_items: Align::Center,
                        ..Default::default()
                    }),
                    Interactable::default(),
                    Focusable::default(),
                    TouchTarget { min_px: touch },
                    Button,
                    Classes(vec!["button".into()]),
                    Themed::default(),
                    label_text(title, 14.0, colors.text),
                ),
            ))
        }
    };
    if let Some(entity) = control {
        nodes.push(NodeBind {
            target: row.target.clone(),
            entity,
            readout,
        });
    }
}

fn spawn_button(
    world: &mut World,
    parent: Entity,
    target: &str,
    title: &str,
    path: &str,
    colors: &ThemeColors,
    touch: f32,
    nodes: &mut Vec<NodeBind>,
) -> Entity {
    let entity = spawn_child(
        world,
        parent,
        (
            SettingsControlId {
                target: target.to_owned(),
                path: path.to_owned(),
            },
            NodeName(target.to_owned()),
            NodeStyle::new(Style {
                padding: Edges::px(8.0),
                min_size: [Dimension::Auto, Dimension::Points(touch)],
                justify_content: JustifyContent::Center,
                align_items: Align::Center,
                ..Default::default()
            }),
            Interactable::default(),
            Focusable::default(),
            TouchTarget { min_px: touch },
            Button,
            Classes(vec!["button".into()]),
            Themed::default(),
        ),
    );
    spawn_child(world, entity, label_text(title, 14.0, colors.text));
    nodes.push(NodeBind {
        target: target.to_owned(),
        entity,
        readout: None,
    });
    entity
}

fn spawn_child(world: &mut World, parent: Entity, bundle: impl Bundle) -> Entity {
    let child = world.spawn((UiNode, bundle)).id();
    world.entity_mut(parent).add_child(child);
    child
}

fn label_text(text: &str, px: f32, color: UiColor) -> Text {
    styled(text, px, color, LABEL_FAMILY)
}

fn number_text(text: &str, px: f32, color: UiColor) -> Text {
    styled(text, px, color, NUMBER_FAMILY)
}

fn styled(text: &str, px: f32, color: UiColor, family: &str) -> Text {
    Text {
        spans: vec![TextSpan::lit(text).with_style(TextStyle {
            font_px: px,
            color,
            family: Some(family.to_owned()),
            ..Default::default()
        })],
        wrap: WrapMode::None,
        ..Default::default()
    }
}

fn set_lit(world: &mut World, entity: Entity, text: &str) {
    let Some(mut node) = world.get_mut::<Text>(entity) else {
        return;
    };
    let Some(span) = node.spans.first_mut() else {
        return;
    };
    if matches!(&span.content, TextContent::Lit(current) if current == text) {
        return;
    }
    span.content = TextContent::Lit(text.to_owned());
}

fn control_entity(world: &World, target: &str) -> Option<Entity> {
    world
        .resource::<SettingsViewState>()
        .nodes
        .iter()
        .find(|node| node.target == target)
        .map(|node| node.entity)
}

fn theme_colors(world: &World) -> ThemeColors {
    world
        .get_resource::<UiThemes>()
        .map(|themes| themes.current().colors.clone())
        .unwrap_or_default()
}

fn touch_min(world: &World) -> f32 {
    world
        .get_resource::<UiDensity>()
        .copied()
        .unwrap_or_default()
        .touch_min()
}
