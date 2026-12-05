// SPDX-License-Identifier: MPL-2.0
//! Join progress and the join failure screen (ADR-10308). A [`JoinStatus`] node shows where a join
//! is (finding the lobby, waiting for the host, connecting, the content handshake, loading, joining)
//! with a cancel button, and, when the join fails, why: the refusal's title, the line to show the
//! player, and for a content handshake refusal every item that differs (`pack:<name>`, `mod:<id>`)
//! with what differs about it. Retry and back buttons send [`JoinStatusRequest`]s.
//!
//! `regia_framework::game_ui` writes the stage from `regia_net::Lobbies` and the session client; a
//! game with its own join flow writes [`JoinStatus::stage`] and [`JoinStatus::failure`] itself
//! (`manual`). [`JoinFailure::from_refusal`] reads a session refusal's code and detail text.

use regia_app::prelude::*;
use regia_ecs::ecs::message::MessageCursor;

use super::{
    line, literal_line, put_state, set_if_changed, set_shown, spawn_button, spawn_child, take_state,
    theme_colors,
};
use crate::focus::DefaultFocus;
use crate::interaction::{UiEvent, UiEventKind};
use crate::node::{Background, BackgroundKind, Border, NodeName, NodeStyle, PickThrough};
use crate::style::{Align, Dimension, Edges, FlexDirection, JustifyContent, Style};
use crate::theme::ThemeColors;

/// `text` with word wrapping: titles and messages may be longer than the panel is wide.
fn wrapped(mut text: crate::text::Text) -> crate::text::Text {
    text.wrap = crate::text::WrapMode::Word;
    text
}

/// Most mismatch items the failure screen lists (a content refusal carries at most 32).
pub const MAX_MISMATCH_ITEMS: usize = 32;

/// Where a join is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum JoinStage {
    /// No join in progress: the widget draws nothing.
    #[default]
    Idle,
    /// Asking for the lobby list or matchmaking.
    Searching,
    /// Entering a lobby.
    JoiningLobby,
    /// In a lobby, waiting for the host to start.
    InLobby,
    /// The host started; the session address is on its way.
    Starting,
    /// The transport is connecting to the session.
    Connecting,
    /// The content and version handshake.
    Handshaking,
    /// Loading the session's level.
    Loading,
    /// Receiving the join snapshot.
    Joining,
    /// Playing: the widget draws nothing.
    InGame,
    /// The join failed: [`JoinStatus::failure`] says why.
    Failed,
}

impl JoinStage {
    /// Every stage, in order.
    pub const ALL: [Self; 11] = [
        Self::Idle,
        Self::Searching,
        Self::JoiningLobby,
        Self::InLobby,
        Self::Starting,
        Self::Connecting,
        Self::Handshaking,
        Self::Loading,
        Self::Joining,
        Self::InGame,
        Self::Failed,
    ];

    /// The stable name (`idle`, `searching`, `joining_lobby`, `in_lobby`, `starting`, `connecting`,
    /// `handshaking`, `loading`, `joining`, `in_game`, `failed`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Searching => "searching",
            Self::JoiningLobby => "joining_lobby",
            Self::InLobby => "in_lobby",
            Self::Starting => "starting",
            Self::Connecting => "connecting",
            Self::Handshaking => "handshaking",
            Self::Loading => "loading",
            Self::Joining => "joining",
            Self::InGame => "in_game",
            Self::Failed => "failed",
        }
    }

    /// The step of the join this stage is (1-based) out of [`JoinStage::STEPS`]; `None` for idle,
    /// in-game and failed.
    #[must_use]
    pub fn step(self) -> Option<usize> {
        Some(match self {
            Self::Searching | Self::JoiningLobby => 1,
            Self::InLobby | Self::Starting => 2,
            Self::Connecting => 3,
            Self::Handshaking => 4,
            Self::Loading => 5,
            Self::Joining => 6,
            Self::Idle | Self::InGame | Self::Failed => return None,
        })
    }

    /// How many steps a join has.
    pub const STEPS: usize = 6;

    /// Whether the widget shows its progress panel (a join underway).
    #[must_use]
    pub fn in_progress(self) -> bool {
        self.step().is_some()
    }
}

/// One item a content handshake found different.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct JoinMismatchItem {
    /// `pack:<name>`, `mod:<id>` or `manifest_version`.
    pub item: String,
    /// `missing on client`, `missing on server`, `different`, ...
    pub status: String,
}

/// Why a join failed.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct JoinFailure {
    /// The stable code (`content_mismatch`, `version_mismatch`, `protocol_mismatch`, `server_full`,
    /// `lobby_full`, ...).
    pub code: String,
    /// The line to show the player (the refusal's detail, or its advice).
    pub message: String,
    /// Which side is older, when the refusal says (`client_older`, `server_older`,
    /// `content_differs`, `unordered`).
    pub side: Option<String>,
    /// The items that differ (content refusals).
    pub items: Vec<JoinMismatchItem>,
}

/// The side codes a refusal's detail ends with, in parentheses.
const SIDES: [&str; 4] = ["client_older", "server_older", "content_differs", "unordered"];

impl JoinFailure {
    /// A failure with just a code (a lobby error, a transport error).
    #[must_use]
    pub fn code(code: &str) -> Self {
        Self {
            code: code.to_owned(),
            ..Default::default()
        }
    }

    /// Reads a session refusal: its stable code and detail text. A `content_mismatch` detail is one
    /// `item: status` per line, maybe followed by an `advice (side)` line; every other detail is
    /// the message, with a trailing `(side)` read as the side.
    #[must_use]
    pub fn from_refusal(code: &str, detail: &str) -> Self {
        let mut failure = Self::code(code);
        let side_of = |text: &str| {
            SIDES
                .iter()
                .find(|s| text.trim_end().ends_with(&format!("({s})")))
                .map(|s| (*s).to_owned())
        };
        if code == "content_mismatch" {
            let mut advice = Vec::new();
            for l in detail.lines().map(str::trim).filter(|l| !l.is_empty()) {
                if let Some(side) = side_of(l) {
                    failure.side = Some(side);
                    advice.push(l.to_owned());
                    continue;
                }
                match l.split_once(": ") {
                    Some((item, status)) if failure.items.len() < MAX_MISMATCH_ITEMS => {
                        failure.items.push(JoinMismatchItem {
                            item: item.to_owned(),
                            status: status.to_owned(),
                        });
                    }
                    Some(_) => {}
                    None => advice.push(l.to_owned()),
                }
            }
            failure.message = advice.join("\n");
        } else {
            failure.side = side_of(detail);
            failure.message = detail.trim().to_owned();
        }
        failure
    }
}

/// Words the widget draws (`"loc:<key>"` for a localization key).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinStatusLabels {
    /// One title per stage, indexed like [`JoinStage::ALL`] (idle and in-game are never drawn).
    pub stages: [String; 11],
    /// Title of a content handshake refusal.
    pub content_mismatch: String,
    /// Title of a version or protocol refusal.
    pub version_mismatch: String,
    /// Title of any other failure (the code is shown under it).
    pub failed: String,
    /// Heading over the list of differing items.
    pub items_heading: String,
    /// Cancels a join underway.
    pub cancel: String,
    /// Tries the same join again.
    pub retry: String,
    /// Goes back from the failure screen.
    pub back: String,
}

impl Default for JoinStatusLabels {
    fn default() -> Self {
        Self {
            stages: [
                String::new(),
                "Searching for a game".to_owned(),
                "Joining the lobby".to_owned(),
                "Waiting for the host".to_owned(),
                "Starting the match".to_owned(),
                "Connecting".to_owned(),
                "Checking game content".to_owned(),
                "Loading".to_owned(),
                "Joining the match".to_owned(),
                String::new(),
                "Could not join".to_owned(),
            ],
            content_mismatch: "Your game content does not match the server's".to_owned(),
            version_mismatch: "Your game version does not match the server's".to_owned(),
            failed: "Could not join".to_owned(),
            items_heading: "What differs".to_owned(),
            cancel: "Cancel".to_owned(),
            retry: "Retry".to_owned(),
            back: "Back".to_owned(),
        }
    }
}

impl JoinStatusLabels {
    /// Every word as a key of [`super::LOBBY_WIDGETS_FTL`] (`join-stage-<name>` per stage).
    #[must_use]
    pub fn localized() -> Self {
        Self {
            stages: JoinStage::ALL.map(|s| format!("loc:join-stage-{}", s.name().replace('_', "-"))),
            content_mismatch: "loc:join-content-mismatch".to_owned(),
            version_mismatch: "loc:join-version-mismatch".to_owned(),
            failed: "loc:join-failed".to_owned(),
            items_heading: "loc:join-items-heading".to_owned(),
            cancel: "loc:join-cancel".to_owned(),
            retry: "loc:join-retry".to_owned(),
            back: "loc:join-back".to_owned(),
        }
    }

    /// The title of `stage`.
    #[must_use]
    pub fn stage(&self, stage: JoinStage) -> &str {
        let i = JoinStage::ALL.iter().position(|s| *s == stage).unwrap_or(0);
        &self.stages[i]
    }

    /// The title of a failure with `code`.
    #[must_use]
    pub fn failure_title(&self, code: &str) -> &str {
        match code {
            "content_mismatch" => &self.content_mismatch,
            "version_mismatch" | "protocol_mismatch" | "build_mismatch" | "crypto_version_mismatch" => {
                &self.version_mismatch
            }
            _ => &self.failed,
        }
    }
}

/// Join progress and failure. Put it on a sized node, or spawn it with [`spawn_join_status`].
#[derive(Component, Debug, Clone, PartialEq, Default)]
pub struct JoinStatus {
    /// Where the join is.
    pub stage: JoinStage,
    /// Why it failed, while [`Self::stage`] is [`JoinStage::Failed`].
    pub failure: Option<JoinFailure>,
    /// What is being joined (a lobby or server name), shown under the title.
    pub target: String,
    /// The words it draws.
    pub labels: JoinStatusLabels,
    /// The game fills these fields and answers the requests itself, and the driver leaves this
    /// widget alone.
    pub manual: bool,
}

/// What a join status widget asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinStatusAction {
    /// Stop the join underway.
    Cancel,
    /// Try the failed join again.
    Retry,
    /// Leave the failure screen.
    Back,
}

impl JoinStatusAction {
    /// The action's name (`cancel`, `retry`, `back`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Cancel => "cancel",
            Self::Retry => "retry",
            Self::Back => "back",
        }
    }
}

/// Sent by the widget's buttons.
#[derive(Message, Debug, Clone, Copy, PartialEq, Eq)]
pub struct JoinStatusRequest {
    /// The widget.
    pub widget: Entity,
    /// What it asks for.
    pub action: JoinStatusAction,
}

/// A button of the widget.
#[derive(Component, Debug, Clone, Copy, PartialEq, Eq)]
pub struct JoinStatusButton {
    /// The widget.
    pub widget: Entity,
    /// What it asks for.
    pub action: JoinStatusAction,
}

#[derive(Resource, Default)]
pub(crate) struct JoinStatusEvents(MessageCursor<UiEvent>);

/// Runtime state of a [`JoinStatus`], kept on its node.
#[derive(Component, Debug, Clone, Default, PartialEq, Eq)]
pub struct JoinStatusNodes {
    progress: Option<Entity>,
    title: Option<Entity>,
    target: Option<Entity>,
    steps: Vec<Entity>,
    cancel: Option<(Entity, Entity)>,
    failure: Option<Entity>,
    failure_title: Option<Entity>,
    failure_code: Option<Entity>,
    failure_message: Option<Entity>,
    items_heading: Option<Entity>,
    items: Vec<(Entity, Entity, Entity)>,
    items_body: Option<Entity>,
    retry: Option<(Entity, Entity)>,
    back: Option<(Entity, Entity)>,
}

/// Spawns `status` on a new node under `parent`.
pub fn spawn_join_status(commands: &mut Commands, parent: Entity, status: JoinStatus) -> Entity {
    let node = commands
        .spawn((
            crate::node::UiNode,
            NodeName("join_status".to_owned()),
            NodeStyle::default(),
            status,
        ))
        .id();
    commands.entity(parent).add_child(node);
    node
}

/// `Update`: a click on a button sends its request.
pub(crate) fn join_status_clicks(world: &mut World) {
    let mut cursor = world.remove_resource::<JoinStatusEvents>().unwrap_or_default();
    let clicked: Vec<Entity> = world
        .get_resource::<Messages<UiEvent>>()
        .map(|m| {
            cursor
                .0
                .read(m)
                .filter(|e| matches!(e.kind, UiEventKind::Click))
                .map(|e| e.target)
                .collect()
        })
        .unwrap_or_default();
    world.insert_resource(cursor);
    for target in clicked {
        let Some(button) = world.get::<JoinStatusButton>(target).copied() else {
            continue;
        };
        if crate::node::is_disabled(world, target) {
            continue;
        }
        world.write_message(JoinStatusRequest {
            widget: button.widget,
            action: button.action,
        });
    }
}

fn column(gap: f32) -> NodeStyle {
    NodeStyle::new(Style {
        direction: FlexDirection::Column,
        gap: [Dimension::Points(gap), Dimension::Points(gap)],
        ..Default::default()
    })
}

fn row() -> NodeStyle {
    NodeStyle::new(Style {
        direction: FlexDirection::Row,
        align_items: Align::Center,
        gap: [Dimension::Points(8.0), Dimension::Points(8.0)],
        ..Default::default()
    })
}

fn build(
    world: &mut World,
    entity: Entity,
    labels: &JoinStatusLabels,
    colors: &ThemeColors,
) -> JoinStatusNodes {
    if world.get::<Background>(entity).is_none() {
        world.entity_mut(entity).insert((
            Background {
                kind: BackgroundKind::Color(colors.surface.with_alpha(0.94)),
            },
            Border {
                color: colors.border,
                widths: [1.0; 4],
                radius: [6.0; 4],
            },
        ));
    }
    if let Some(mut style) = world.get_mut::<NodeStyle>(entity) {
        style.0.direction = FlexDirection::Column;
        style.0.padding = Edges::px(14.0);
    }
    let button = |world: &mut World, parent: Entity, name: &str, label: &str, action| {
        spawn_button(
            world,
            parent,
            format!("join_status.{name}"),
            label,
            colors,
            JoinStatusButton {
                widget: entity,
                action,
            },
        )
    };
    // Progress.
    let progress = spawn_child(
        world,
        entity,
        (NodeName("join_status.progress".to_owned()), column(8.0)),
    );
    let title = spawn_child(
        world,
        progress,
        (
            NodeName("join_status.title".to_owned()),
            line("", 18.0, colors.text, true),
            PickThrough,
        ),
    );
    let target = spawn_child(
        world,
        progress,
        (
            NodeName("join_status.target".to_owned()),
            literal_line("", 13.0, colors.text_dim, false),
            PickThrough,
        ),
    );
    let steps_row = spawn_child(world, progress, row());
    let steps = (0..JoinStage::STEPS)
        .map(|i| {
            spawn_child(
                world,
                steps_row,
                (
                    NodeName(format!("join_status.step.{i}")),
                    NodeStyle::new(Style {
                        size: [Dimension::Points(28.0), Dimension::Points(6.0)],
                        ..Default::default()
                    }),
                    Background {
                        kind: BackgroundKind::Color(colors.border),
                    },
                    PickThrough,
                ),
            )
        })
        .collect();
    let progress_buttons = spawn_child(world, progress, row());
    let cancel = button(
        world,
        progress_buttons,
        "cancel",
        &labels.cancel,
        JoinStatusAction::Cancel,
    );
    world.entity_mut(cancel.0).insert(DefaultFocus);
    // Failure.
    let failure = spawn_child(
        world,
        entity,
        (NodeName("join_status.failure".to_owned()), column(8.0)),
    );
    let failure_title = spawn_child(
        world,
        failure,
        (
            NodeName("join_status.failure_title".to_owned()),
            line("", 18.0, colors.danger, true),
            PickThrough,
        ),
    );
    let failure_code = spawn_child(
        world,
        failure,
        (
            NodeName("join_status.code".to_owned()),
            line("", 12.0, colors.text_dim, false),
            PickThrough,
        ),
    );
    let failure_message = spawn_child(
        world,
        failure,
        (
            NodeName("join_status.message".to_owned()),
            literal_line("", 14.0, colors.text, false),
            PickThrough,
        ),
    );
    let items_heading = spawn_child(
        world,
        failure,
        (
            NodeName("join_status.items_heading".to_owned()),
            line(&labels.items_heading, 14.0, colors.text, true),
            PickThrough,
        ),
    );
    let items_body = spawn_child(
        world,
        failure,
        (NodeName("join_status.items".to_owned()), column(2.0)),
    );
    let failure_buttons = spawn_child(world, failure, row());
    let retry = button(
        world,
        failure_buttons,
        "retry",
        &labels.retry,
        JoinStatusAction::Retry,
    );
    world.entity_mut(retry.0).insert(DefaultFocus);
    let back = button(
        world,
        failure_buttons,
        "back",
        &labels.back,
        JoinStatusAction::Back,
    );
    JoinStatusNodes {
        progress: Some(progress),
        title: Some(title),
        target: Some(target),
        steps,
        cancel: Some(cancel),
        failure: Some(failure),
        failure_title: Some(failure_title),
        failure_code: Some(failure_code),
        failure_message: Some(failure_message),
        items_heading: Some(items_heading),
        items: Vec::new(),
        items_body: Some(items_body),
        retry: Some(retry),
        back: Some(back),
    }
}

/// `PostUpdate`, before layout: redraws each widget from its fields.
pub(crate) fn join_status_update(world: &mut World) {
    let widgets: Vec<Entity> = world
        .query_filtered::<Entity, With<JoinStatus>>()
        .iter(world)
        .collect();
    if widgets.is_empty() {
        return;
    }
    let _span = tracing::trace_span!("ui_join_status").entered();
    let colors = theme_colors(world);
    for entity in widgets {
        let Some(status) = world.get::<JoinStatus>(entity).cloned() else {
            continue;
        };
        let mut nodes: JoinStatusNodes = take_state(world, entity);
        if nodes.progress.is_none() {
            nodes = build(world, entity, &status.labels, &colors);
        }
        refresh(world, entity, &status, &mut nodes, &colors);
        put_state(world, entity, nodes);
    }
}

fn refresh(
    world: &mut World,
    entity: Entity,
    status: &JoinStatus,
    nodes: &mut JoinStatusNodes,
    colors: &ThemeColors,
) {
    let labels = &status.labels;
    let failed = status.stage == JoinStage::Failed;
    let progress = status.stage.in_progress();
    // The widget's own panel shows only while it has something to say.
    if let Some(mut bg) = world.get_mut::<Background>(entity) {
        let want = if progress || failed {
            colors.surface.with_alpha(0.94)
        } else {
            colors.surface.with_alpha(0.0)
        };
        let next = BackgroundKind::Color(want);
        if bg.kind != next {
            bg.kind = next;
        }
    }
    if let Some(node) = nodes.progress {
        set_shown(world, node, progress);
    }
    if let Some(node) = nodes.failure {
        set_shown(world, node, failed);
    }
    if progress {
        if let Some(title) = nodes.title {
            set_if_changed(
                world,
                title,
                wrapped(line(labels.stage(status.stage), 18.0, colors.text, true)),
            );
        }
        if let Some(target) = nodes.target {
            set_shown(world, target, !status.target.is_empty());
            set_if_changed(
                world,
                target,
                literal_line(&status.target, 13.0, colors.text_dim, false),
            );
        }
        let step = status.stage.step().unwrap_or(0);
        for (i, node) in nodes.steps.iter().enumerate() {
            let tone = match (i + 1).cmp(&step) {
                std::cmp::Ordering::Less => colors.primary,
                std::cmp::Ordering::Equal => colors.text,
                std::cmp::Ordering::Greater => colors.border,
            };
            set_if_changed(
                world,
                *node,
                Background {
                    kind: BackgroundKind::Color(tone),
                },
            );
        }
        if let Some((_, text)) = nodes.cancel {
            set_if_changed(world, text, line(&labels.cancel, 14.0, colors.text, false));
        }
    }
    if failed {
        let failure = status.failure.clone().unwrap_or_default();
        if let Some(node) = nodes.failure_title {
            set_if_changed(
                world,
                node,
                wrapped(line(
                    labels.failure_title(&failure.code),
                    18.0,
                    colors.danger,
                    true,
                )),
            );
        }
        if let Some(node) = nodes.failure_code {
            let code = match &failure.side {
                Some(side) => format!("{} ({side})", failure.code),
                None => failure.code.clone(),
            };
            set_shown(world, node, !code.is_empty());
            set_if_changed(world, node, line(&code, 12.0, colors.text_dim, false));
        }
        if let Some(node) = nodes.failure_message {
            set_shown(world, node, !failure.message.is_empty());
            set_if_changed(
                world,
                node,
                wrapped(literal_line(&failure.message, 14.0, colors.text, false)),
            );
        }
        if let Some(node) = nodes.items_heading {
            set_shown(world, node, !failure.items.is_empty());
            set_if_changed(world, node, line(&labels.items_heading, 14.0, colors.text, true));
        }
        let shown = failure.items.len().min(MAX_MISMATCH_ITEMS);
        if let Some(body) = nodes.items_body {
            set_shown(world, body, shown > 0);
            while nodes.items.len() < shown {
                let i = nodes.items.len();
                let item_row = spawn_child(
                    world,
                    body,
                    (
                        NodeName(format!("join_status.item.{i}")),
                        NodeStyle::new(Style {
                            direction: FlexDirection::Row,
                            justify_content: JustifyContent::SpaceBetween,
                            gap: [Dimension::Points(12.0), Dimension::Points(12.0)],
                            ..Default::default()
                        }),
                    ),
                );
                let item = spawn_child(
                    world,
                    item_row,
                    (literal_line("", 13.0, colors.text, true), PickThrough),
                );
                let what = spawn_child(
                    world,
                    item_row,
                    (literal_line("", 13.0, colors.text_dim, false), PickThrough),
                );
                nodes.items.push((item_row, item, what));
            }
        }
        for (it, (node, item, what)) in failure.items.iter().take(shown).zip(nodes.items.iter()) {
            set_shown(world, *node, true);
            set_if_changed(world, *item, literal_line(&it.item, 13.0, colors.text, true));
            set_if_changed(
                world,
                *what,
                literal_line(&it.status, 13.0, colors.text_dim, false),
            );
        }
        for (node, ..) in nodes.items.iter().skip(shown) {
            set_shown(world, *node, false);
        }
        if let Some((_, text)) = nodes.retry {
            set_if_changed(world, text, line(&labels.retry, 14.0, colors.text, false));
        }
        if let Some((_, text)) = nodes.back {
            set_if_changed(world, text, line(&labels.back, 14.0, colors.text, false));
        }
    }
}

/// A sample content refusal for the designer's preview, on widgets that are idle.
pub(crate) fn fill_preview(world: &mut World) {
    let widgets: Vec<Entity> = world
        .query_filtered::<Entity, With<JoinStatus>>()
        .iter(world)
        .collect();
    for entity in widgets {
        if let Some(mut status) = world.get_mut::<JoinStatus>(entity)
            && status.stage == JoinStage::Idle
        {
            status.manual = true;
            status.stage = JoinStage::Failed;
            status.failure = Some(JoinFailure::from_refusal(
                "content_mismatch",
                "pack:maps: different\nmod:sample_mod: missing on client",
            ));
        }
    }
}
