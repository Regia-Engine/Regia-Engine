// SPDX-License-Identifier: MPL-2.0
//! The network replay scrub bar (spec 103 § 15, `book/agents/net-replay.md`, ADR-11213): a runtime-UI seek bar for the
//! open [`NetReplayPlayer`] of [`crate::net_replay`].
//!
//! A strip along the bottom of the screen holds a play/pause button, a [`Slider`] spanning the recording's ticks with a
//! mark at every keyframe, a "Seek" button and a label with the time, the tick and the tick a seek would go to. Moving
//! the slider chooses a tick without moving the playback cursor; the choice lands when it is committed:
//!
//! - **Pointer:** releasing the slider (a click or the end of a drag).
//! - **Keyboard:** Tab moves the focus through the play button, the slider and the Seek button. On the focused slider
//!   the arrow keys move the choice one tick, Page Up and Page Down one second, Home and End to the first and the last
//!   tick, and Enter commits it. Enter on the Seek button commits too (a gamepad's A on it does the same), and Enter on
//!   the play button pauses or runs.
//!
//! A seek of a network replay can reset the world and feed a whole segment (spec 103 § 8), so the bar seeks once per
//! commit rather than on every slider step. While nothing is chosen the slider follows the playhead.
//!
//! [`NetReplayScrubPlugin`] adds [`NetReplayScrubBar`]; set [`NetReplayScrubBar::open`] (or call `net.replay_play`
//! with `scrub_bar: true`) to show it. The tick maths is [`crate::demo_scrub`]'s.

use regia_app::prelude::*;
use regia_ecs::ecs::message::MessageCursor;
use regia_platform::{ButtonState, KeyboardInput};
use regia_ui::a11y::Accessible;
use regia_ui::focus::{FocusState, Focusable};
use regia_ui::interaction::{UiEvent, UiEventKind, UiValue};
use regia_ui::node::{Background, BackgroundKind, Interactable, NodeStyle, UiNode, UiRoot};
use regia_ui::style::{Align, Dimension, Edges, FlexDirection, JustifyContent, PositionType, Style};
use regia_ui::text::{Text, TextSpan, WrapMode};
use regia_ui::widgets::{Button, Slider};
use regia_ui::{Classes, ScaleMode, Themed, UiColor};

use crate::demo_scrub::{SCRUB_BAR_HEIGHT, format_tick_time};
use crate::net_replay::{NetReplayPlayer, NetReplayState};

/// What a key on the focused slider does to the chosen tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrubKey {
    /// Back one second of ticks.
    PageBack,
    /// Forward one second of ticks.
    PageForward,
    /// To the first tick.
    First,
    /// To the last tick.
    Last,
    /// Seek to the chosen tick.
    Commit,
}

impl ScrubKey {
    /// The scrub key a logical key name stands for (`Enter`, `PageUp`, ...), if any. The arrow keys are not here: the
    /// UI's focus navigation turns them into slider steps.
    #[must_use]
    pub fn from_key(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "enter" | "return" | "numpadenter" => Some(Self::Commit),
            "pageup" => Some(Self::PageBack),
            "pagedown" => Some(Self::PageForward),
            "home" => Some(Self::First),
            "end" => Some(Self::Last),
            _ => None,
        }
    }
}

/// The tick a scrub key leaves the choice at, from `tick` in a recording of `first..=last` at `tick_hz` (`None` for
/// [`ScrubKey::Commit`], which does not move it).
#[must_use]
pub fn scrub_key_tick(key: ScrubKey, tick: u32, first: u32, last: u32, tick_hz: f64) -> Option<u32> {
    let second = if tick_hz.is_finite() && tick_hz >= 1.0 {
        tick_hz.round().min(f64::from(u32::MAX)) as u32
    } else {
        1
    };
    let to = match key {
        ScrubKey::PageBack => tick.saturating_sub(second),
        ScrubKey::PageForward => tick.saturating_add(second),
        ScrubKey::First => first,
        ScrubKey::Last => last,
        ScrubKey::Commit => return None,
    };
    Some(to.clamp(first, last.max(first)))
}

/// The bar's label: `time / total   tick t/last`, and `-> seek s` while a tick is chosen.
#[must_use]
pub fn net_scrub_label(state: &NetReplayState, chosen: Option<u32>) -> String {
    let hz = if state.tick_hz.is_finite() && state.tick_hz > 0.0 {
        state.tick_hz.round().min(f64::from(u32::MAX)) as u32
    } else {
        0
    };
    let rel = |t: u32| u64::from(t.saturating_sub(state.first_tick));
    let mut label = format!(
        "{} / {}   tick {}/{}",
        format_tick_time(rel(state.tick), hz),
        format_tick_time(rel(state.last_tick), hz),
        state.tick,
        state.last_tick
    );
    if let Some(chosen) = chosen {
        label.push_str(&format!("   -> seek {chosen}"));
    }
    label
}

/// The scrub bar's state. Set `open` to show or hide it; the entities are managed by the plugin.
#[derive(Resource, Debug, Default)]
pub struct NetReplayScrubBar {
    /// Whether the bar is shown.
    pub open: bool,
    nodes: Option<ScrubNodes>,
    cursor: MessageCursor<UiEvent>,
    keys: MessageCursor<KeyboardInput>,
    /// The tick the slider chose, not yet committed.
    chosen: Option<u32>,
    /// Seeks the bar asked the player for.
    seeks: u64,
    /// Keyframe ticks the marks were built for.
    marker_ticks: Vec<u32>,
    marker_range: (u32, u32),
}

impl NetReplayScrubBar {
    /// The bar's slider entity while it is shown.
    #[must_use]
    pub fn slider(&self) -> Option<Entity> {
        self.nodes.map(|nodes| nodes.slider)
    }

    /// The play/pause button entity while the bar is shown.
    #[must_use]
    pub fn play_button(&self) -> Option<Entity> {
        self.nodes.map(|nodes| nodes.play)
    }

    /// The Seek button entity while the bar is shown.
    #[must_use]
    pub fn seek_button(&self) -> Option<Entity> {
        self.nodes.map(|nodes| nodes.seek)
    }

    /// The label entity while the bar is shown.
    #[must_use]
    pub fn label(&self) -> Option<Entity> {
        self.nodes.map(|nodes| nodes.label)
    }

    /// The tick chosen on the slider and not yet committed.
    #[must_use]
    pub fn chosen_tick(&self) -> Option<u32> {
        self.chosen
    }

    /// Seeks the bar has asked the player for.
    #[must_use]
    pub fn seeks(&self) -> u64 {
        self.seeks
    }

    /// Keyframe marks currently drawn.
    #[must_use]
    pub fn marker_count(&self) -> usize {
        self.marker_ticks.len()
    }
}

#[derive(Debug, Clone, Copy)]
struct ScrubNodes {
    root: Entity,
    track: Entity,
    slider: Entity,
    play: Entity,
    play_text: Entity,
    seek: Entity,
    seek_text: Entity,
    label: Entity,
}

/// Marks a keyframe tick mark (rebuilt when the keyframe list changes).
#[derive(Component, Debug, Clone, Copy)]
struct NetScrubMarker;

/// Adds [`NetReplayScrubBar`] and its system (`Update`). Needs the runtime UI and
/// [`crate::net_replay::NetReplayPlugin`].
#[derive(Debug, Clone, Copy, Default)]
pub struct NetReplayScrubPlugin;

impl Plugin for NetReplayScrubPlugin {
    fn build(&self, app: &mut App) {
        // After the widgets: a slider's click and the value it jumps to arrive in the same frame.
        app.init_resource::<NetReplayScrubBar>()
            .add_systems(Update, drive_net_scrub_bar.after(regia_ui::widgets::ui_widgets));
    }
}

fn text_node(world: &mut World, content: &str) -> Entity {
    world
        .spawn((
            UiNode,
            Text {
                spans: vec![TextSpan::lit(content.to_string())],
                wrap: WrapMode::None,
                ..Default::default()
            },
        ))
        .id()
}

fn set_text(world: &mut World, entity: Entity, content: &str) {
    if let Some(mut text) = world.get_mut::<Text>(entity) {
        let unchanged =
            matches!(text.spans.as_slice(), [span] if span == &TextSpan::lit(content.to_string()));
        if !unchanged {
            text.spans = vec![TextSpan::lit(content.to_string())];
        }
    }
}

fn button(world: &mut World, text: Entity, label: &str) -> Entity {
    let button = world
        .spawn((
            UiNode,
            NodeStyle::new(Style {
                padding: Edges::px(6.0),
                justify_content: JustifyContent::Center,
                align_items: Align::Center,
                size: [Dimension::Points(72.0), Dimension::Auto],
                ..Default::default()
            }),
            Interactable::default(),
            Focusable::default(),
            Button,
            Accessible {
                label: Some(label.to_string()),
                ..Default::default()
            },
            Classes(vec!["button".to_string()]),
            Themed::default(),
        ))
        .id();
    world.entity_mut(button).add_child(text);
    button
}

fn spawn_bar(world: &mut World) -> ScrubNodes {
    let root = world
        .spawn((
            UiRoot {
                scale_mode: ScaleMode::ConstantPixelSize,
                sort_order: 900,
                ..Default::default()
            },
            UiNode,
            NodeStyle::new(Style {
                direction: FlexDirection::Column,
                justify_content: JustifyContent::End,
                size: [Dimension::Percent(100.0), Dimension::Percent(100.0)],
                ..Default::default()
            }),
        ))
        .id();
    let strip = world
        .spawn((
            UiNode,
            NodeStyle::new(Style {
                direction: FlexDirection::Row,
                align_items: Align::Center,
                gap: [Dimension::Points(12.0), Dimension::Points(12.0)],
                padding: Edges::px(8.0),
                size: [Dimension::Percent(100.0), Dimension::Points(SCRUB_BAR_HEIGHT)],
                ..Default::default()
            }),
            Background {
                kind: BackgroundKind::Color(UiColor::linear(0.0, 0.0, 0.0, 0.6)),
            },
        ))
        .id();
    let play_text = text_node(world, "Pause");
    let play = button(world, play_text, "Play or pause the replay");
    // The track holds the slider and, positioned over it, one mark per keyframe.
    let track = world
        .spawn((
            UiNode,
            NodeStyle::new(Style {
                flex_grow: 1.0,
                size: [Dimension::Auto, Dimension::Points(28.0)],
                ..Default::default()
            }),
        ))
        .id();
    let slider = world
        .spawn((
            UiNode,
            NodeStyle::new(Style {
                size: [Dimension::Percent(100.0), Dimension::Percent(100.0)],
                ..Default::default()
            }),
            Interactable::default(),
            Focusable::default(),
            Slider {
                value: 0.0,
                min: 0.0,
                max: 1.0,
                step: 1.0,
            },
            Accessible {
                label: Some("Replay position".to_string()),
                ..Default::default()
            },
            Classes(vec!["slider-track".to_string()]),
            Themed::default(),
        ))
        .id();
    world.entity_mut(track).add_child(slider);
    let seek_text = text_node(world, "Seek");
    let seek = button(world, seek_text, "Seek to the chosen tick");
    let label = text_node(world, "");
    world.entity_mut(label).insert(NodeStyle::new(Style {
        size: [Dimension::Points(320.0), Dimension::Auto],
        ..Default::default()
    }));
    world.entity_mut(strip).add_children(&[play, track, seek, label]);
    world.entity_mut(root).add_child(strip);
    ScrubNodes {
        root,
        track,
        slider,
        play,
        play_text,
        seek,
        seek_text,
        label,
    }
}

fn rebuild_markers(world: &mut World, track: Entity, keyframes: &[u32], first: u32, last: u32) {
    let old: Vec<Entity> = world
        .query_filtered::<Entity, With<NetScrubMarker>>()
        .iter(world)
        .collect();
    for marker in old {
        world.despawn(marker);
    }
    let span = u64::from(last.saturating_sub(first));
    let markers: Vec<Entity> = keyframes
        .iter()
        .map(|&tick| {
            let fraction = crate::demo_scrub::fraction_of_tick(u64::from(tick.saturating_sub(first)), span);
            world
                .spawn((
                    UiNode,
                    NetScrubMarker,
                    NodeStyle::new(Style {
                        position: PositionType::Absolute,
                        inset: Edges {
                            left: Dimension::Percent(fraction * 100.0),
                            top: Dimension::Points(0.0),
                            right: Dimension::Auto,
                            bottom: Dimension::Auto,
                        },
                        size: [Dimension::Points(2.0), Dimension::Points(6.0)],
                        ..Default::default()
                    }),
                    Background {
                        kind: BackgroundKind::Color(UiColor::linear(1.0, 0.8, 0.2, 0.9)),
                    },
                ))
                .id()
        })
        .collect();
    world.entity_mut(track).add_children(&markers);
}

/// `Update`: opens/closes the bar, turns slider, button and key events into player calls, and syncs the slider, marks
/// and label with the player.
#[tracing::instrument(skip_all, target = "regia_framework", name = "net_replay_scrub_bar")]
fn drive_net_scrub_bar(world: &mut World) {
    let Some(mut bar) = world.remove_resource::<NetReplayScrubBar>() else {
        return;
    };
    let events: Vec<UiEvent> = world
        .get_resource::<Messages<UiEvent>>()
        .map(|messages| bar.cursor.read(messages).cloned().collect())
        .unwrap_or_default();
    let keys: Vec<ScrubKey> = world
        .get_resource::<Messages<KeyboardInput>>()
        .map(|messages| {
            bar.keys
                .read(messages)
                .filter(|k| k.state == ButtonState::Pressed)
                .filter_map(|k| ScrubKey::from_key(&k.logical_key))
                .collect()
        })
        .unwrap_or_default();
    match (bar.open, bar.nodes) {
        (true, None) => bar.nodes = Some(spawn_bar(world)),
        (false, Some(nodes)) => {
            world.despawn(nodes.root);
            bar.nodes = None;
            bar.marker_ticks.clear();
            bar.chosen = None;
        }
        _ => {}
    }
    if let Some(nodes) = bar.nodes {
        sync_bar(world, &mut bar, nodes, &events, &keys);
    }
    world.insert_resource(bar);
}

fn sync_bar(
    world: &mut World,
    bar: &mut NetReplayScrubBar,
    nodes: ScrubNodes,
    events: &[UiEvent],
    keys: &[ScrubKey],
) {
    let Some((state, keyframes)) = world
        .get_resource::<NetReplayPlayer>()
        .map(|p| (p.state(world), p.keyframe_ticks()))
    else {
        bar.chosen = None;
        set_text(world, nodes.label, "no replay open");
        return;
    };
    let (first, last) = (state.first_tick, state.last_tick.max(state.first_tick));
    let clamp = |v: f32| -> u32 {
        if v.is_finite() {
            (v.round().max(0.0).min(u32::MAX as f32) as u32).clamp(first, last)
        } else {
            first
        }
    };
    let mut commit = false;
    let mut toggle = false;
    for event in events {
        match &event.kind {
            UiEventKind::ValueChanged(UiValue::Number(value)) if event.target == nodes.slider => {
                bar.chosen = Some(clamp(*value));
            }
            // A pointer releasing the slider commits what it chose.
            UiEventKind::Click | UiEventKind::DragEnd if event.target == nodes.slider => commit = true,
            UiEventKind::Click if event.target == nodes.seek || event.target == nodes.seek_text => {
                commit = true
            }
            UiEventKind::Click if event.target == nodes.play || event.target == nodes.play_text => {
                toggle = true
            }
            _ => {}
        }
    }
    // Keys act on the focused slider only: the UI's focus navigation already turns Enter on a button into a click.
    let slider_focused = world
        .get_resource::<FocusState>()
        .is_some_and(|f| f.focused == Some(nodes.slider));
    if slider_focused {
        for key in keys {
            let from = bar.chosen.unwrap_or(state.tick);
            match scrub_key_tick(*key, from, first, last, state.tick_hz) {
                Some(to) => bar.chosen = Some(to),
                None => commit = true,
            }
        }
    }
    let mut seeked = None;
    if let Some(mut player) = world.get_resource_mut::<NetReplayPlayer>() {
        if commit {
            let to = bar.chosen.take().unwrap_or(state.tick);
            if player.seek(to.clamp(first, last)).is_ok() {
                bar.seeks += 1;
                seeked = Some(to);
            }
        }
        if toggle {
            if state.playing {
                player.pause();
            } else {
                player.play();
            }
        }
    }
    if let Some(mut slider) = world.get_mut::<Slider>(nodes.slider) {
        let (min, max) = (first as f32, (last as f32).max(first as f32 + 1.0));
        if slider.min != min {
            slider.min = min;
        }
        if slider.max != max {
            slider.max = max;
        }
        // A choice, or a seek asked for this frame, owns the slider until the player lands it.
        let value = bar.chosen.or(seeked).unwrap_or(state.tick) as f32;
        if slider.value != value {
            slider.value = value;
        }
    }
    if bar.marker_ticks != keyframes || bar.marker_range != (first, last) {
        rebuild_markers(world, nodes.track, &keyframes, first, last);
        bar.marker_ticks = keyframes;
        bar.marker_range = (first, last);
    }
    let playing = if toggle { !state.playing } else { state.playing };
    set_text(world, nodes.play_text, if playing { "Pause" } else { "Play" });
    set_text(world, nodes.seek_text, "Seek");
    set_text(world, nodes.label, &net_scrub_label(&state, bar.chosen));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_move_the_choice_within_the_recording() {
        let (first, last) = (100, 700);
        assert_eq!(ScrubKey::from_key("Enter"), Some(ScrubKey::Commit));
        assert_eq!(ScrubKey::from_key("NumpadEnter"), Some(ScrubKey::Commit));
        assert_eq!(ScrubKey::from_key("PageDown"), Some(ScrubKey::PageForward));
        assert_eq!(
            ScrubKey::from_key("ArrowLeft"),
            None,
            "focus navigation owns the arrows"
        );
        assert_eq!(
            scrub_key_tick(ScrubKey::PageForward, 120, first, last, 60.0),
            Some(180)
        );
        assert_eq!(
            scrub_key_tick(ScrubKey::PageBack, 120, first, last, 60.0),
            Some(100),
            "clamped"
        );
        assert_eq!(
            scrub_key_tick(ScrubKey::PageForward, 690, first, last, 60.0),
            Some(700),
            "clamped"
        );
        assert_eq!(scrub_key_tick(ScrubKey::First, 400, first, last, 60.0), Some(100));
        assert_eq!(scrub_key_tick(ScrubKey::Last, 400, first, last, 60.0), Some(700));
        assert_eq!(scrub_key_tick(ScrubKey::Commit, 400, first, last, 60.0), None);
        assert_eq!(
            scrub_key_tick(ScrubKey::PageForward, 400, first, last, f64::NAN),
            Some(401),
            "a bad rate steps one tick"
        );
    }
}
