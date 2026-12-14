// SPDX-License-Identifier: MPL-2.0
//! The localization text picker (ADR-13377, `book/agents/editor-localization.md`): with **Text picker** on (the
//! viewport pane's **UI preview** menu, or `editor.loc_text_pick`), the runtime UI text under the pointer in a
//! viewport pane, in edit or in play, shows its localization keys, source text and translation in a floating
//! panel, and **Show in Localization** selects the key's row in the Localization panel.
//!
//! A pick reads the runtime UI of the viewed world: the topmost laid-out node under the point (the interaction
//! system's hit rule, [`regia_ui::inspect::pick_stack`]) that carries [`Text`]. The source text is the key resolved
//! in the project's source locale and the translation the key resolved in the locale the world shows, both with the
//! node's own Fluent arguments. The picker state ([`TextPicker`]) lives in the edit world; the viewport writes its
//! hover picks into the viewed world's copy and [`sync_frame`] carries them back, so a pick made over the play world
//! reaches the floating panel and the agent. Nothing here is an edit: no undo step, no file, no level change.

use regia_ecs::prelude::*;
use regia_ui::localization::Localization;
use regia_ui::text::{Text, TextContent};
use serde_json::{Value, json};

use super::model::{Query, err};
use super::with_panel;
use crate::data_panels::PanelError;

/// Which world a pick read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PickWorld {
    /// The edit world.
    Edit,
    /// The play world of the running session.
    Play,
}

impl PickWorld {
    /// The protocol name (`edit`, `play`).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Edit => "edit",
            Self::Play => "play",
        }
    }

    /// Parses a protocol name.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "edit" => Some(Self::Edit),
            "play" => Some(Self::Play),
            _ => None,
        }
    }
}

/// One localized span of a picked text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PickedKey {
    /// The Fluent message key.
    pub key: String,
    /// The span's Fluent arguments.
    pub args: Vec<(String, String)>,
    /// The key resolved in the source locale (`None`: the source locale does not define it, or the world has no
    /// runtime `Localization`).
    pub source: Option<String>,
    /// The key resolved in the shown locale (`None`: that locale does not define it).
    pub translation: Option<String>,
}

/// The text under a point.
#[derive(Clone, Debug, PartialEq)]
pub struct TextPick {
    /// The world it was read from.
    pub world: PickWorld,
    /// The text node.
    pub entity: Entity,
    /// The node's name, when it has one.
    pub name: Option<String>,
    /// The point, in the world's UI window pixels.
    pub at: [f32; 2],
    /// The text as shown.
    pub text: String,
    /// The locale the world shows (`None`: no runtime `Localization`).
    pub locale: Option<String>,
    /// The project's source locale.
    pub source_locale: String,
    /// The localized spans in order; empty for a literal text.
    pub keys: Vec<PickedKey>,
}

impl TextPick {
    /// The protocol form.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "world": self.world.as_str(),
            "entity": self.entity.to_bits(),
            "name": self.name,
            "x": self.at[0],
            "y": self.at[1],
            "text": self.text,
            "localized": !self.keys.is_empty(),
            "locale": self.locale,
            "source_locale": self.source_locale,
            "keys": self.keys.iter().map(|k| json!({
                "key": k.key,
                "args": k.args.iter().map(|(n, v)| json!([n, v])).collect::<Vec<_>>(),
                "source": k.source,
                "translation": k.translation,
            })).collect::<Vec<_>>(),
        })
    }
}

/// The text picker's state (an edit-world resource; the viewed world holds a copy while a session runs).
#[derive(Resource, Default, Clone, Debug, PartialEq)]
pub struct TextPicker {
    /// Hovering a viewport pane picks text.
    pub enabled: bool,
    /// The last pick (kept when the pointer leaves the text, so the floating panel's buttons can be reached).
    pub hover: Option<TextPick>,
    /// A point to pick in the play world on the next [`sync_frame`] (the agent's play picks), and whether to jump to
    /// its key afterwards.
    pub request: Option<([f32; 2], bool)>,
    /// The last jump's status line (the key and locale it selected, or why it could not).
    pub status: Option<String>,
}

/// Reads the text at `at` (UI window pixels) in `world`: the topmost laid-out node there that carries [`Text`].
/// `None` when no text node is under the point.
#[must_use]
pub fn pick_text(world: &mut World, at: [f32; 2], source_locale: &str, which: PickWorld) -> Option<TextPick> {
    let _span = tracing::trace_span!(target: "regia_editor", "loc_text_pick").entered();
    let stack = regia_ui::inspect::pick_stack(world, at, false);
    let entity = stack.into_iter().find(|e| world.get::<Text>(*e).is_some())?;
    let text = world.get::<Text>(entity)?.clone();
    let name = world.get::<regia_ui::NodeName>(entity).map(|n| n.0.clone());
    let loc = world.get_resource::<Localization>();
    let keys = text
        .spans
        .iter()
        .filter_map(|span| match &span.content {
            TextContent::Loc { key, args } => Some(PickedKey {
                key: key.clone(),
                args: args.clone(),
                source: loc.and_then(|l| l.resolve_in(source_locale, key, args)),
                translation: loc.and_then(|l| l.resolve_in(l.locale(), key, args)),
            }),
            TextContent::Lit(_) => None,
        })
        .collect();
    let shown = match loc {
        Some(l) => regia_ui::text::plain_text(&text, l),
        None => text
            .spans
            .iter()
            .map(|s| match &s.content {
                TextContent::Lit(t) => t.clone(),
                TextContent::Loc { key, .. } => key.clone(),
            })
            .collect(),
    };
    Some(TextPick {
        world: which,
        entity,
        name,
        at,
        text: shown,
        locale: loc.map(|l| l.locale().to_owned()),
        source_locale: source_locale.to_owned(),
        keys,
    })
}

/// Maps a point in a viewport pane (points from the pane's top-left) to the viewed world's UI window pixels: the
/// pane shows the world's whole UI window, so the point scales by window size over pane size. A world that has not
/// reported a window size uses the pane's own pixels.
#[must_use]
pub fn pane_to_ui(
    local: [f32; 2],
    pane: [f32; 2],
    window: Option<[f32; 2]>,
    pixels_per_point: f32,
) -> [f32; 2] {
    match window.filter(|w| w[0] > 0.0 && w[1] > 0.0) {
        Some(w) => [
            local[0] * w[0] / pane[0].max(1.0),
            local[1] * w[1] / pane[1].max(1.0),
        ],
        None => [local[0] * pixels_per_point, local[1] * pixels_per_point],
    }
}

/// The viewport pane's hover hook: with the picker on, the text under the pointer becomes the pick of `world` (the
/// viewed world). The point outside any text keeps the last pick.
pub fn pane_hover(world: &mut World, response: &egui::Response, rect: egui::Rect, which: PickWorld) {
    if !world.get_resource::<TextPicker>().is_some_and(|p| p.enabled) {
        return;
    }
    let Some(pos) = response.hover_pos() else {
        return;
    };
    let window = world.get_resource::<regia_ui::UiScales>().map(|s| s.window_size);
    let at = pane_to_ui(
        [pos.x - rect.min.x, pos.y - rect.min.y],
        [rect.width(), rect.height()],
        window,
        response.ctx.pixels_per_point(),
    );
    let source = world
        .get_resource::<TextPicker>()
        .and_then(|p| p.hover.as_ref().map(|h| h.source_locale.clone()))
        .or_else(|| {
            world
                .get_resource::<Localization>()
                .map(|l| l.fallback().to_owned())
        })
        .unwrap_or_else(|| "en".to_owned());
    if let Some(pick) = pick_text(world, at, &source, which)
        && let Some(mut picker) = world.get_resource_mut::<TextPicker>()
        && picker.hover.as_ref() != Some(&pick)
    {
        picker.hover = Some(pick);
    }
}

/// What a jump did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JumpOutcome {
    /// The selected key.
    pub key: String,
    /// The selected cell's locale (the preview locale, else the source locale).
    pub locale: String,
    /// The page the row is on.
    pub page: usize,
}

/// Selects `key`'s row in the Localization panel (filters cleared, the row's page shown, the cell of the preview
/// locale selected) and brings the panel forward. View state only.
///
/// # Errors
///
/// `loc_panel_key_not_found` when no locale of the project defines `key`; the panel's read errors.
pub fn jump_to_key(world: &mut World, key: &str) -> Result<JumpOutcome, PanelError> {
    let preview = super::preview::current(world);
    let out = with_panel(world, |panel, _| {
        let Some(table) = panel.table.as_ref() else {
            return Err(err("no_project", "no project is open; open one first"));
        };
        let query = Query {
            long_ratio: panel.query.long_ratio,
            ..Query::default()
        };
        let index = table
            .select(&query)
            .iter()
            .position(|row| row.key == key)
            .ok_or_else(|| err("key_not_found", format!("no locale defines `{key}`")))?;
        let locale = preview
            .filter(|l| table.locales.contains(l))
            .unwrap_or_else(|| table.source.clone());
        let row = &table.rows[table.rows.iter().position(|r| r.key == key).unwrap_or(0)];
        let edit_text = row
            .cells
            .get(&locale)
            .and_then(|c| c.text.clone())
            .or_else(|| row.cells.get(&table.source).and_then(|c| c.text.clone()))
            .unwrap_or_default();
        let page = index / panel.page_size.max(1);
        panel.query = query;
        panel.page = page;
        panel.selected = Some((key.to_owned(), locale.clone()));
        panel.edit_text = edit_text;
        panel.warnings.clear();
        Ok(JumpOutcome {
            key: key.to_owned(),
            locale,
            page,
        })
    })?;
    crate::editor_layout::LayoutRequests::push(
        world,
        crate::editor_layout::LayoutRequest::Open(crate::shell::Panel::Localization),
    );
    Ok(out)
}

/// Jumps to the first key of the current pick and records the status line.
fn jump_to_pick(world: &mut World) -> Result<JumpOutcome, PanelError> {
    let key = world
        .get_resource::<TextPicker>()
        .and_then(|p| p.hover.as_ref())
        .and_then(|h| h.keys.first())
        .map(|k| k.key.clone())
        .ok_or_else(|| {
            err(
                "no_pick",
                "no localized text is picked; pick a text with a localization key first",
            )
        })?;
    let result = jump_to_key(world, &key);
    let status = match &result {
        Ok(j) => format!("{} · {}", j.key, j.locale),
        Err(e) => e.message.clone(),
    };
    world
        .get_resource_or_insert_with::<TextPicker>(Default::default)
        .status = Some(status);
    result
}

/// Keeps the picker in step between the worlds once per frame (from the editor shell): the play world gets the
/// on/off state, its hover pick comes back to the edit world, and an agent's play pick is read now.
pub fn sync_frame(world: &mut World, play: Option<&mut World>) {
    let Some(play) = play else {
        return;
    };
    let Some(mut picker) = world.get_resource::<TextPicker>().cloned() else {
        return;
    };
    let _span = tracing::trace_span!(target: "regia_editor", "loc_text_pick_sync").entered();
    let mut theirs = play.get_resource::<TextPicker>().cloned().unwrap_or_default();
    if let Some(hover) = theirs.hover.take() {
        picker.hover = Some(hover);
    }
    let mut jump = false;
    if let Some((at, then_jump)) = picker.request.take() {
        let source = super::preview::source_locale(world);
        if let Some(pick) = pick_text(play, at, &source, PickWorld::Play) {
            picker.hover = Some(pick);
            jump = then_jump;
        }
    }
    theirs.enabled = picker.enabled;
    if play.get_resource::<TextPicker>() != Some(&theirs) {
        play.insert_resource(theirs);
    }
    if world.get_resource::<TextPicker>() != Some(&picker) {
        world.insert_resource(picker);
    }
    if jump {
        let _ = jump_to_pick(world);
    }
}

/// The floating panel: the pick's keys, source texts and translations, with **Show in Localization** per key.
/// Drawn by the editor shell over the dock while the picker is on and something is picked.
pub fn floating_panel(ctx: &egui::Context, world: &mut World) {
    let Some(picker) = world.get_resource::<TextPicker>().cloned() else {
        return;
    };
    if !picker.enabled {
        return;
    }
    let mut open = true;
    let mut jump: Option<String> = None;
    egui::Window::new(tr!("ed-loc-panel-text-picker-title", "Text picker"))
        .id(egui::Id::new("regia_loc_text_picker"))
        .open(&mut open)
        .resizable(false)
        .collapsible(false)
        .show(ctx, |ui| {
            let Some(pick) = &picker.hover else {
                ui.weak(tr!(
                    "ed-loc-panel-text-picker-hover",
                    "Hover text in a viewport pane, in edit or in play, to see its localization key"
                ));
                return;
            };
            ui.horizontal(|ui| {
                ui.strong(pick.name.clone().unwrap_or_else(|| format!("{:?}", pick.entity)));
                ui.weak(match pick.world {
                    PickWorld::Edit => tr!("ed-loc-panel-text-picker-edit", "In edit"),
                    PickWorld::Play => tr!("ed-loc-panel-text-picker-play", "In play"),
                });
            });
            ui.label(&pick.text);
            if pick.keys.is_empty() {
                ui.weak(tr!(
                    "ed-loc-panel-text-picker-literal",
                    "Literal text: no localization key"
                ));
            }
            let shown = pick.locale.clone().unwrap_or_default();
            let none = tr!("ed-loc-panel-text-picker-none", "(not defined)");
            for (i, k) in pick.keys.iter().enumerate() {
                ui.separator();
                egui::Grid::new(("regia_loc_text_picker_key", i))
                    .num_columns(2)
                    .show(ui, |ui| {
                        ui.weak(tr!("ed-loc-panel-text-picker-key", "Key"));
                        ui.monospace(&k.key);
                        ui.end_row();
                        ui.weak(tr!(
                            "ed-loc-panel-text-picker-source",
                            "Source ({ $locale })",
                            locale = pick.source_locale.clone()
                        ));
                        ui.label(k.source.clone().unwrap_or_else(|| none.clone()));
                        ui.end_row();
                        ui.weak(tr!(
                            "ed-loc-panel-text-picker-translation",
                            "Shown ({ $locale })",
                            locale = shown.clone()
                        ));
                        ui.label(k.translation.clone().unwrap_or_else(|| none.clone()));
                        ui.end_row();
                    });
                let button = ui
                    .button(tr!("ed-loc-panel-text-picker-jump", "Show in Localization"))
                    .on_hover_text(tr!(
                        "ed-loc-panel-text-picker-jump-hint",
                        "Select this key's row in the Localization panel"
                    ));
                #[cfg(test)]
                ui.data_mut(|d| d.insert_temp(egui::Id::new(("text-pick-test-id", "jump", i)), button.id));
                if button.clicked() {
                    jump = Some(k.key.clone());
                }
            }
            if let Some(status) = &picker.status {
                ui.weak(status);
            }
        });
    if let Some(key) = jump {
        let status = match jump_to_key(world, &key) {
            Ok(j) => format!("{} · {}", j.key, j.locale),
            Err(e) => e.message,
        };
        world
            .get_resource_or_insert_with::<TextPicker>(Default::default)
            .status = Some(status);
    }
    if !open {
        world
            .get_resource_or_insert_with::<TextPicker>(Default::default)
            .enabled = false;
    }
}

/// `editor.loc_text_pick`.
pub(crate) fn loc_text_pick(
    world: &mut World,
    params: &Value,
) -> Result<Value, regia_agent::protocol::RpcError> {
    let rpc = |e: &PanelError| e.rpc("see book/agents/editor-localization.md");
    let enabled = crate::data_panels::opt_bool(params, "enabled")?;
    let jump = crate::data_panels::opt_bool(params, "jump")?.unwrap_or(false);
    let x = crate::data_panels::opt_f32(params, "x")?;
    let y = crate::data_panels::opt_f32(params, "y")?;
    let playing = world
        .get_resource::<crate::pie::PieStatus>()
        .is_some_and(|s| s.mode.is_some());
    let which = match params.get("world") {
        None | Some(Value::Null) => {
            if playing {
                PickWorld::Play
            } else {
                PickWorld::Edit
            }
        }
        Some(Value::String(s)) => PickWorld::parse(s).ok_or_else(|| {
            rpc(&err(
                "bad_world",
                format!("`world` is `edit` or `play`, not `{s}`"),
            ))
        })?,
        Some(_) => {
            return Err(regia_agent::protocol::RpcError::invalid_params(
                "`world` must be a string",
            ));
        }
    };
    let mut picker = world.get_resource::<TextPicker>().cloned().unwrap_or_default();
    if let Some(on) = enabled {
        picker.enabled = on;
    }
    let mut pending = false;
    let mut jumped = None;
    match (x, y) {
        (None, None) => {}
        (Some(x), Some(y)) if x.is_finite() && y.is_finite() => match which {
            PickWorld::Edit => {
                let source = super::preview::source_locale(world);
                picker.hover = pick_text(world, [x, y], &source, PickWorld::Edit);
            }
            PickWorld::Play => {
                if !playing {
                    return Err(rpc(&err(
                        "not_playing",
                        "no play session runs; start play or pick in `edit`",
                    )));
                }
                picker.request = Some(([x, y], jump));
                pending = true;
            }
        },
        _ => {
            return Err(rpc(&err(
                "bad_point",
                "`x` and `y` come together, as finite UI window pixels",
            )));
        }
    }
    world.insert_resource(picker);
    if jump && !pending {
        let out = jump_to_pick(world).map_err(|e| rpc(&e))?;
        jumped = Some(json!({ "key": out.key, "locale": out.locale, "page": out.page }));
    }
    let picker = world.get_resource::<TextPicker>().cloned().unwrap_or_default();
    Ok(json!({
        "enabled": picker.enabled,
        "pending": pending,
        "pick": picker.hover.as_ref().map(TextPick::to_json),
        "jumped": jumped,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_ui::text::TextSpan;

    /// A laid-out runtime UI: one localized label and one literal label, with a `Localization` in `fr`.
    fn ui_world(locale: &str) -> (World, Entity, Entity) {
        let mut world = World::new();
        let mut loc = Localization::new(
            vec![
                ("en".to_owned(), "menu-start = Start { $n }\n".to_owned()),
                ("fr".to_owned(), "menu-start = Commencer { $n }\n".to_owned()),
            ],
            Some("en".to_owned()),
        )
        .expect("ftl");
        loc.set_locale(locale);
        world.insert_resource(loc);
        let node = |rect: [f32; 4], order: u32| regia_ui::ComputedNode {
            rect,
            clip_rect: rect,
            paint_order: order,
            scale: 1.0,
            ..Default::default()
        };
        let mut span = TextSpan::loc("menu-start");
        span.content = TextContent::Loc {
            key: "menu-start".to_owned(),
            args: vec![("n".to_owned(), "2".to_owned())],
        };
        let localized = world
            .spawn((
                regia_ui::UiNode,
                node([10.0, 10.0, 100.0, 30.0], 1),
                Text {
                    spans: vec![span],
                    ..Default::default()
                },
                regia_ui::NodeName("start_label".to_owned()),
            ))
            .id();
        let literal = world
            .spawn((
                regia_ui::UiNode,
                node([10.0, 60.0, 100.0, 30.0], 2),
                Text {
                    spans: vec![TextSpan::lit("v1.0")],
                    ..Default::default()
                },
            ))
            .id();
        (world, localized, literal)
    }

    /// LOC-03: a pick reports the key, its arguments, the source text and the shown translation; a literal text has
    /// no key; empty space picks nothing.
    #[test]
    fn loc03_pick_reports_key_source_and_translation() {
        let (mut world, localized, literal) = ui_world("fr");
        let pick = pick_text(&mut world, [20.0, 20.0], "en", PickWorld::Play).expect("text under the point");
        assert_eq!(pick.entity, localized);
        assert_eq!(pick.name.as_deref(), Some("start_label"));
        assert_eq!(pick.locale.as_deref(), Some("fr"));
        assert_eq!(pick.keys.len(), 1);
        let key = &pick.keys[0];
        assert_eq!(key.key, "menu-start");
        assert!(
            key.source.as_deref().is_some_and(|s| s.contains("Start")),
            "{key:?}"
        );
        assert!(
            key.translation
                .as_deref()
                .is_some_and(|s| s.contains("Commencer")),
            "{key:?}"
        );
        assert!(
            pick.text.contains("Commencer"),
            "the text as shown: {}",
            pick.text
        );
        let lit = pick_text(&mut world, [20.0, 70.0], "en", PickWorld::Play).expect("literal");
        assert_eq!(lit.entity, literal);
        assert!(lit.keys.is_empty());
        assert_eq!(lit.to_json()["localized"], false);
        assert!(pick_text(&mut world, [500.0, 500.0], "en", PickWorld::Play).is_none());
    }

    /// LOC-03: pane points map onto the world's UI window, and without a reported window onto the pane's pixels.
    #[test]
    fn loc03_pane_points_map_to_ui_window_pixels() {
        assert_eq!(
            pane_to_ui([50.0, 25.0], [100.0, 50.0], Some([1920.0, 1080.0]), 1.0),
            [960.0, 540.0]
        );
        assert_eq!(pane_to_ui([50.0, 25.0], [100.0, 50.0], None, 2.0), [100.0, 50.0]);
        assert_eq!(
            pane_to_ui([50.0, 25.0], [100.0, 50.0], Some([0.0, 0.0]), 1.5),
            [75.0, 37.5]
        );
    }

    /// LOC-03: in play, the viewport's hover pick (made in the play world's copy) and an agent's play request reach
    /// the edit world's picker; the play world gets the on/off state.
    #[test]
    fn loc03_play_picks_reach_the_edit_world() {
        let mut edit = World::new();
        edit.insert_resource(TextPicker {
            enabled: true,
            ..Default::default()
        });
        let (mut play, localized, _) = ui_world("fr");
        sync_frame(&mut edit, Some(&mut play));
        assert!(play.resource::<TextPicker>().enabled, "the play copy is on");
        // The viewport's hover hook writes into the viewed (play) world's copy.
        let pick = pick_text(&mut play, [20.0, 20.0], "en", PickWorld::Play);
        play.resource_mut::<TextPicker>().hover = pick;
        sync_frame(&mut edit, Some(&mut play));
        let got = edit.resource::<TextPicker>().hover.clone().expect("carried back");
        assert_eq!(got.entity, localized);
        assert_eq!(got.world, PickWorld::Play);
        assert!(play.resource::<TextPicker>().hover.is_none(), "taken, not copied");
        // An agent's request is read in the play world on the next frame.
        edit.resource_mut::<TextPicker>().hover = None;
        edit.resource_mut::<TextPicker>().request = Some(([20.0, 70.0], false));
        sync_frame(&mut edit, Some(&mut play));
        let got = edit.resource::<TextPicker>().hover.clone().expect("request read");
        assert!(got.keys.is_empty(), "the literal label");
        assert!(edit.resource::<TextPicker>().request.is_none());
    }

    fn call(
        world: &mut World,
        method: &str,
        params: Value,
    ) -> Result<Value, regia_agent::protocol::RpcError> {
        match regia_agent::call_local(world, method, params, None) {
            regia_agent::LocalReply::Done(result) => result,
            regia_agent::LocalReply::Pending(_) => panic!("text picking answers synchronously"),
        }
    }

    /// LOC-03: `editor.loc_text_pick` picks in the edit world now, queues a play pick while playing, refuses a play
    /// pick with no session and a half point.
    #[test]
    fn loc03_agent_method_picks_in_edit_and_queues_play() {
        let (mut world, localized, _) = ui_world("en");
        world.init_resource::<regia_app::prelude::Time>();
        world.init_resource::<crate::command::UndoStack>();
        crate::agent_ext::install(&mut world);
        let out = call(
            &mut world,
            "editor.loc_text_pick",
            json!({ "x": 20.0, "y": 20.0, "world": "edit", "enabled": true }),
        )
        .expect("edit pick");
        assert_eq!(out["enabled"], true);
        assert_eq!(out["pending"], false);
        assert_eq!(out["pick"]["entity"], localized.to_bits());
        assert_eq!(out["pick"]["keys"][0]["key"], "menu-start");
        assert_eq!(out["pick"]["localized"], true);
        let e = call(
            &mut world,
            "editor.loc_text_pick",
            json!({ "x": 1.0, "y": 1.0, "world": "play" }),
        )
        .expect_err("no play");
        assert!(format!("{e:?}").contains("loc_panel_not_playing"), "{e:?}");
        let e = call(&mut world, "editor.loc_text_pick", json!({ "x": 1.0 })).expect_err("half point");
        assert!(format!("{e:?}").contains("loc_panel_bad_point"), "{e:?}");
        let e = call(&mut world, "editor.loc_text_pick", json!({ "world": "moon" })).expect_err("bad world");
        assert!(format!("{e:?}").contains("loc_panel_bad_world"), "{e:?}");
        world.insert_resource(crate::pie::PieStatus {
            mode: Some(crate::pie::PlayMode::Playing),
            ..Default::default()
        });
        let out = call(
            &mut world,
            "editor.loc_text_pick",
            json!({ "x": 20.0, "y": 70.0 }),
        )
        .expect("play pick");
        assert_eq!(out["pending"], true, "play is the default world while playing");
        assert!(world.resource::<TextPicker>().request.is_some());
        let (mut play, _, literal) = ui_world("fr");
        sync_frame(&mut world, Some(&mut play));
        let out = call(&mut world, "editor.loc_text_pick", json!({})).expect("resolved play pick");
        assert_eq!(out["pending"], false);
        assert_eq!(out["pick"]["world"], "play");
        assert_eq!(out["pick"]["entity"], literal.to_bits());
        assert_eq!(out["pick"]["text"], "v1.0");
        assert_eq!(out["pick"]["localized"], false);
        assert_eq!(world.resource::<crate::command::UndoStack>().undo_depth(), 0);
        let out = call(&mut world, "editor.loc_text_pick", json!({ "enabled": false })).expect("report");
        assert_eq!(out["enabled"], false);
    }

    /// A project with the source locale `en`, the target `fr` and enough keys for three pages of ten.
    fn project_world() -> World {
        let dir = regia_test_utils::unique_temp_dir("loc03-text-pick");
        let write = |rel: &str, text: &str| {
            let path = dir.join(rel);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
            std::fs::write(path, text).expect("write");
        };
        write(
            "assets/localization/localization.ron",
            "(format_version: 1, source: \"en\", locales: [\"en\", \"fr\"])\n",
        );
        let mut en = String::new();
        for i in 0..24 {
            en.push_str(&format!("aa-filler-{i:02} = Filler {i}\n"));
        }
        en.push_str("menu-start = Start { $n }\n");
        write("assets/localization/en/main.ftl", &en);
        write(
            "assets/localization/fr/main.ftl",
            "menu-start = Commencer { $n }\n",
        );
        let mut world = World::new();
        world.insert_resource(crate::agent_ext::EditorProject { root: Some(dir) });
        world
    }

    /// LOC-03: a jump clears the panel's filters, shows the key's page, selects its cell in the preview locale and
    /// brings the panel forward; an unknown key is `loc_panel_key_not_found`.
    #[test]
    fn loc03_jump_selects_the_key_row_in_the_localization_panel() {
        let mut world = project_world();
        with_panel(&mut world, |panel, _| {
            panel.page_size = 10;
            panel.query.search = "filler".to_owned();
            Ok(())
        })
        .expect("panel");
        world.insert_resource(super::super::preview::PreviewLocale {
            locale: Some("fr".to_owned()),
        });
        let out = jump_to_key(&mut world, "menu-start").expect("jump");
        assert_eq!(out.locale, "fr");
        assert_eq!(out.page, 2, "row 25 of 25 at ten a page");
        let panel = world.resource::<super::super::LocPanel>();
        assert_eq!(panel.selected, Some(("menu-start".to_owned(), "fr".to_owned())));
        assert_eq!(panel.page, 2);
        assert!(
            panel.query.search.is_empty(),
            "the search is cleared so the row shows"
        );
        assert!(panel.edit_text.contains("Commencer"), "{}", panel.edit_text);
        assert!(
            world
                .resource::<crate::editor_layout::LayoutRequests>()
                .pending
                .contains(&crate::editor_layout::LayoutRequest::Open(
                    crate::shell::Panel::Localization
                )),
            "the Localization panel is brought forward"
        );
        let e = jump_to_key(&mut world, "no-such-key").expect_err("unknown");
        assert_eq!(e.code, "loc_panel_key_not_found");
    }

    /// LOC-03: the floating panel shows the pick; its widgets are named and **Show in Localization** is reached by
    /// Tab and pressed with Enter.
    #[test]
    fn loc03_floating_panel_is_keyboard_reachable_and_jumps() {
        use crate::canvas_keys::test_input::{frame, key, tab_to};
        let mut world = project_world();
        let (mut ui, _, _) = ui_world("fr");
        let pick = pick_text(&mut ui, [20.0, 20.0], "en", PickWorld::Play);
        world.insert_resource(TextPicker {
            enabled: true,
            hover: pick,
            ..Default::default()
        });
        let ctx = egui::Context::default();
        let size = [1000.0, 800.0];
        let update = frame(&ctx, size, vec![], |ui| floating_panel(ui.ctx(), &mut world));
        assert!(crate::a11y_audit::unnamed_widgets(&update).is_empty());
        let labels = crate::a11y_audit::label_names(&update);
        assert!(labels.iter().any(|l| l == "menu-start"), "{labels:?}");
        assert!(labels.iter().any(|l| l.contains("Commencer")), "{labels:?}");
        tab_to(&ctx, size, "Show in Localization", false, 12, |ui| {
            floating_panel(ui.ctx(), &mut world)
        });
        frame(
            &ctx,
            size,
            vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
            |ui| floating_panel(ui.ctx(), &mut world),
        );
        let panel = world.resource::<super::super::LocPanel>();
        assert_eq!(panel.selected.as_ref().map(|s| s.0.as_str()), Some("menu-start"));
        assert!(world.resource::<TextPicker>().status.is_some());
    }
}
