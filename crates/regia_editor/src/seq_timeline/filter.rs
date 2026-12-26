// SPDX-License-Identifier: MPL-2.0
//! The track list's filter: a search box over track and binding names, kind toggles, and
//! "selected" and "keyed" switches. It narrows the timeline's rows and the authoring track list
//! only: it is view state (never saved, no undo entry) and never changes the sequence.
//!
//! A track is *selected* when its binding resolves to an entity selected in the editor or when
//! one of its keys or section ends is selected on the timeline; it is *keyed* when it holds at
//! least one key or section. Each frame the filter costs one pass over the tracks plus, with
//! "selected" on, one pass over the player's bindings per selected entity.

use std::collections::BTreeSet;

use regia_ecs::prelude::*;
use regia_framework::sequencer::edit::timeline::MarkRef;
use regia_framework::sequencer::edit::tracks::TrackKind;
use regia_framework::sequencer::{Binding, Channel, Sequence, SequenceBindings, Track};
use regia_scene::prelude::EntityGuid;
use serde_json::{Value, json};

/// The kinds the filter toggles offer (every authorable kind but `fade`, which is not a track).
pub const FILTER_KINDS: [TrackKind; 11] = [
    TrackKind::Transform,
    TrackKind::Float,
    TrackKind::Vec3,
    TrackKind::Bool,
    TrackKind::Clip,
    TrackKind::Audio,
    TrackKind::SpatialAudio,
    TrackKind::Sub,
    TrackKind::Video,
    TrackKind::Event,
    TrackKind::Effect,
];

/// The track list's filter (panel state, never written to a file).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrackFilter {
    /// Case-insensitive text a track's name or binding must contain (empty: any).
    pub text: String,
    /// The kinds shown (empty: every kind).
    pub kinds: Vec<TrackKind>,
    /// Shows only the selected tracks.
    pub selected_only: bool,
    /// Shows only tracks with at least one key or section.
    pub keyed_only: bool,
}

impl TrackFilter {
    /// `true` when the filter hides anything at all.
    #[must_use]
    pub fn is_active(&self) -> bool {
        !self.text.trim().is_empty() || !self.kinds.is_empty() || self.selected_only || self.keyed_only
    }

    /// Turns `kind` on or off.
    pub fn toggle_kind(&mut self, kind: TrackKind) {
        if let Some(at) = self.kinds.iter().position(|k| *k == kind) {
            self.kinds.remove(at);
        } else {
            self.kinds.push(kind);
            self.kinds
                .sort_by_key(|k| FILTER_KINDS.iter().position(|f| f == k).unwrap_or(usize::MAX));
        }
    }

    /// The filter as agent JSON.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "text": self.text,
            "kinds": self.kinds.iter().map(|k| k.name()).collect::<Vec<_>>(),
            "selected_only": self.selected_only,
            "keyed_only": self.keyed_only,
        })
    }
}

/// The authoring kind of `track`: a vec3 track on a `transform.` property is a transform track,
/// an audio track with a spatial section a spatial audio track.
#[must_use]
pub fn track_kind(track: &Track) -> TrackKind {
    match &track.keys {
        Channel::Vec3(_) if track.property.starts_with("transform.") => TrackKind::Transform,
        Channel::Vec3(_) => TrackKind::Vec3,
        Channel::Float(_) => TrackKind::Float,
        Channel::Bool(_) => TrackKind::Bool,
        Channel::Clip(_) => TrackKind::Clip,
        Channel::Audio(sections) if sections.iter().any(|s| s.spatial.is_some()) => TrackKind::SpatialAudio,
        Channel::Audio(_) => TrackKind::Audio,
        Channel::Sub(_) => TrackKind::Sub,
        Channel::Video(_) => TrackKind::Video,
        Channel::Event(_) => TrackKind::Event,
        Channel::Effect(_) => TrackKind::Effect,
    }
}

/// What "selected" means this frame: the binding names that resolve to a selected entity and
/// the tracks holding a selected mark.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SelectedTracks {
    /// Binding names bound to a selected entity.
    pub bindings: BTreeSet<String>,
    /// Track indices with a selected key or section end.
    pub tracks: BTreeSet<usize>,
}

/// The selected tracks of `player` from the editor selection and the timeline's `marks`.
#[must_use]
pub fn selected_tracks(world: &World, player: Entity, marks: &[MarkRef]) -> SelectedTracks {
    let mut out = SelectedTracks {
        bindings: BTreeSet::new(),
        tracks: marks
            .iter()
            .map(|m| match m {
                MarkRef::Key(k) => k.track,
                MarkRef::SectionEnd { track, .. } => *track,
            })
            .collect(),
    };
    let Some(selection) = world.get_resource::<crate::selection::Selection>() else {
        return out;
    };
    if selection.entities().is_empty() {
        return out;
    }
    let guids: Vec<_> = selection
        .entities()
        .iter()
        .filter_map(|e| world.get::<EntityGuid>(*e).map(|g| g.0))
        .collect();
    if let Some(table) = world.get::<SequenceBindings>(player) {
        for (name, binding) in table.iter() {
            let hit = match binding {
                Binding::Entity(entity) => selection.contains(entity),
                Binding::Guid(guid) => guids.contains(&guid),
            };
            if hit {
                out.bindings.insert(name.to_string());
            }
        }
    }
    out
}

/// `true` when track `index` of `sequence` passes `filter`.
#[must_use]
pub fn track_passes(
    sequence: &Sequence,
    index: usize,
    filter: &TrackFilter,
    selected: &SelectedTracks,
) -> bool {
    let Some(track) = sequence.tracks.get(index) else {
        return false;
    };
    if filter.keyed_only && track.keys.is_empty() {
        return false;
    }
    if !filter.kinds.is_empty() && !filter.kinds.contains(&track_kind(track)) {
        return false;
    }
    if filter.selected_only && !selected.tracks.contains(&index) && !selected.bindings.contains(&track.target)
    {
        return false;
    }
    let needle = filter.text.trim().to_lowercase();
    needle.is_empty()
        || track.name.to_lowercase().contains(&needle)
        || track.target.to_lowercase().contains(&needle)
}

/// One flag per track of `sequence`: `true` when the filter shows it.
#[must_use]
pub fn visible_tracks(sequence: &Sequence, filter: &TrackFilter, selected: &SelectedTracks) -> Vec<bool> {
    if !filter.is_active() {
        return vec![true; sequence.tracks.len()];
    }
    (0..sequence.tracks.len())
        .map(|i| track_passes(sequence, i, filter, selected))
        .collect()
}

/// The flags of [`visible_tracks`] for the timeline's filter in `world` (every track when the
/// timeline has no filter): the authoring track list reads them.
#[must_use]
pub fn visible_tracks_in(world: &World, player: Entity, sequence: &Sequence) -> Vec<bool> {
    let Some(timeline) = world.get_resource::<super::SeqTimeline>() else {
        return vec![true; sequence.tracks.len()];
    };
    let selected = if timeline.filter.selected_only {
        selected_tracks(world, player, &timeline.selection)
    } else {
        SelectedTracks::default()
    };
    visible_tracks(sequence, &timeline.filter, &selected)
}

/// The label of a filter kind toggle.
#[must_use]
pub fn kind_label(kind: TrackKind) -> String {
    match kind {
        TrackKind::Transform => tr!("ed-seq-timeline-filter-kind-transform", "Transform"),
        TrackKind::Float => tr!("ed-seq-timeline-filter-kind-float", "Float"),
        TrackKind::Vec3 => tr!("ed-seq-timeline-filter-kind-vec3", "Vec3"),
        TrackKind::Bool => tr!("ed-seq-timeline-filter-kind-bool", "Bool"),
        TrackKind::Clip => tr!("ed-seq-timeline-filter-kind-clip", "Clip"),
        TrackKind::Audio => tr!("ed-seq-timeline-filter-kind-audio", "Audio"),
        TrackKind::SpatialAudio => tr!("ed-seq-timeline-filter-kind-spatial-audio", "Spatial audio"),
        TrackKind::Sub => tr!("ed-seq-timeline-filter-kind-sub", "Sub-sequence"),
        TrackKind::Video => tr!("ed-seq-timeline-filter-kind-video", "Video"),
        TrackKind::Fade => tr!("ed-seq-timeline-filter-kind-fade", "Fade"),
        TrackKind::Event => tr!("ed-seq-timeline-filter-kind-event", "Event"),
        TrackKind::Effect => tr!("ed-seq-timeline-filter-kind-effect", "Effect"),
    }
}

/// Draws the filter in `corner`, the ruler's corner above the track names, so it takes no
/// height of its own and the rows below stay where they are: the search box, then a menu with
/// the kind toggles, the Selected and Keyed switches, the count of tracks shown and Clear.
/// Returns `true` when the filter changed.
pub fn filter_bar(
    ui: &mut egui::Ui,
    corner: egui::Rect,
    filter: &mut TrackFilter,
    shown: usize,
    total: usize,
) -> bool {
    let before = filter.clone();
    // A child that does not take space in the parent: the corner is inside the header already
    // allocated.
    let mut ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(corner)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    let spacing = ui.spacing_mut();
    spacing.item_spacing.x = 2.0;
    spacing.interact_size.y = spacing.interact_size.y.min(corner.height());
    let name = tr!("ed-seq-timeline-filter-search", "Filter tracks");
    // The menu button is a glyph; the text field takes the rest (less its frame margins).
    let menu_width = ui.spacing().interact_size.y + 6.0;
    // `ui` here is the child by value, so the floor is read from a borrow before `add`.
    let field = crate::controls::floor_singleline(&ui, &mut filter.text)
        .hint_text(name.as_str())
        .margin(egui::Margin::symmetric(3, 1))
        .desired_width((corner.width() - menu_width - 10.0).max(24.0));
    let edit = ui.add(field);
    crate::a11y_audit::name(edit, egui::WidgetType::TextEdit, &name).on_hover_text(tr!(
        "ed-seq-timeline-filter-search-help",
        "Shows the tracks whose name or binding contains this text"
    ));
    let options = tr!("ed-seq-timeline-filter-options", "Filter options");
    let mut glyph = egui::RichText::new("▾");
    if !filter.kinds.is_empty() || filter.selected_only || filter.keyed_only {
        glyph = glyph.color(ui.visuals().selection.stroke.color);
    }
    let menu = ui.menu_button(glyph, |ui| {
        ui.label(tr!("ed-seq-timeline-filter-kinds", "Kinds (none on: every kind)"));
        for kind in FILTER_KINDS {
            let mut on = filter.kinds.contains(&kind);
            if ui.checkbox(&mut on, kind_label(kind)).changed() {
                filter.toggle_kind(kind);
            }
        }
        ui.separator();
        ui.checkbox(
            &mut filter.selected_only,
            tr!("ed-seq-timeline-filter-selected", "Selected"),
        )
        .on_hover_text(tr!(
            "ed-seq-timeline-filter-selected-help",
            "Shows only tracks bound to the selected entities or holding selected keys"
        ));
        ui.checkbox(
            &mut filter.keyed_only,
            tr!("ed-seq-timeline-filter-keyed", "Keyed"),
        )
        .on_hover_text(tr!(
            "ed-seq-timeline-filter-keyed-help",
            "Shows only tracks with at least one key or section"
        ));
        ui.separator();
        ui.weak(tr!(
            "ed-seq-timeline-filter-shown",
            "{ $shown } of { $total } tracks",
            shown = shown,
            total = total
        ));
        if ui
            .add_enabled(
                filter.is_active(),
                egui::Button::new(tr!("ed-seq-timeline-filter-clear", "Clear")),
            )
            .clicked()
        {
            *filter = TrackFilter::default();
        }
    });
    let summary = if filter.is_active() {
        tr!(
            "ed-seq-timeline-filter-options-active",
            "Filter options ({ $shown } of { $total } tracks shown)",
            shown = shown,
            total = total
        )
    } else {
        options
    };
    crate::a11y_audit::name(menu.response, egui::WidgetType::Button, &summary);
    *filter != before
}

fn filter_error(code: &'static str, message: impl Into<String>) -> regia_agent::protocol::RpcError {
    super::rpc(regia_framework::sequencer::edit::EditError {
        code,
        message: message.into(),
    })
}

fn flag(params: &Value, field: &str) -> Result<Option<bool>, regia_agent::protocol::RpcError> {
    match params.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v.as_bool().map(Some).ok_or_else(|| {
            regia_agent::protocol::RpcError::invalid_params(format!("`{field}` must be true or false"))
        }),
    }
}

/// The kinds named in `value` (an array of kind names), in toggle order.
fn parse_kinds(value: &Value) -> Result<Vec<TrackKind>, regia_agent::protocol::RpcError> {
    let names = value.as_array().ok_or_else(|| {
        regia_agent::protocol::RpcError::invalid_params("`kinds` must be an array of kind names")
    })?;
    let mut out = TrackFilter::default();
    for name in names {
        let kind = name
            .as_str()
            .and_then(TrackKind::parse)
            .filter(|k| FILTER_KINDS.contains(k))
            .ok_or_else(|| {
                filter_error(
                    "seq_filter_bad_kind",
                    format!("`{name}` is not a track kind the filter offers"),
                )
            })?;
        if !out.kinds.contains(&kind) {
            out.toggle_kind(kind);
        }
    }
    Ok(out.kinds)
}

/// `editor.seq_track_filter`: sets the fields given (`clear` first resets the filter) and lists
/// the tracks the filter shows. View state: the sequence and the undo stack do not change.
pub(super) fn seq_track_filter(
    world: &mut World,
    params: &Value,
) -> Result<Value, regia_agent::protocol::RpcError> {
    super::with_timeline(world, params, |world, panel, timeline| {
        let mut next = if flag(params, "clear")?.unwrap_or(false) {
            TrackFilter::default()
        } else {
            timeline.filter.clone()
        };
        if let Some(text) = params.get("text").filter(|v| !v.is_null()) {
            next.text = text
                .as_str()
                .ok_or_else(|| regia_agent::protocol::RpcError::invalid_params("`text` must be a string"))?
                .to_string();
        }
        if let Some(kinds) = params.get("kinds").filter(|v| !v.is_null()) {
            next.kinds = parse_kinds(kinds)?;
        }
        if let Some(on) = flag(params, "selected_only")? {
            next.selected_only = on;
        }
        if let Some(on) = flag(params, "keyed_only")? {
            next.keyed_only = on;
        }
        let Some(player) = crate::seq_curve_panel::player_of(world, panel) else {
            return Err(filter_error("seq_curve_no_player", "no sequence player exists"));
        };
        timeline.filter = next;
        let selected = if timeline.filter.selected_only {
            selected_tracks(world, player, &timeline.selection)
        } else {
            SelectedTracks::default()
        };
        let Some(sequence) = world
            .get::<regia_framework::sequencer::SequencePlayer>(player)
            .map(|p| p.sequence())
        else {
            return Err(filter_error("seq_curve_no_player", "no sequence player exists"));
        };
        let visible = visible_tracks(sequence, &timeline.filter, &selected);
        let tracks: Vec<Value> = sequence
            .tracks
            .iter()
            .enumerate()
            .filter(|(i, _)| visible[*i])
            .map(|(i, t)| json!({ "track": i, "name": t.name, "kind": track_kind(t).name() }))
            .collect();
        Ok(json!({
            "filter": timeline.filter.to_json(),
            "shown": tracks.len(),
            "total": sequence.tracks.len(),
            "tracks": tracks,
        }))
    })
}
