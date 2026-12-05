// SPDX-License-Identifier: MPL-2.0
//! Lobby text chat (ADR-10308). A [`LobbyChat`] node shows the lobby's chat lines, a text field and
//! a send button. Sending (the button, or Enter in the field) writes a [`LobbyChatRequest`] and
//! clears the field; `regia_framework::game_ui` sends it over the lobby's chat channel
//! (`regia_net::Lobbies::send_chat`) and writes the lines it receives back into the widget.
//!
//! A game whose lobby service has no chat sets `enabled: false`: the widget shows
//! [`LobbyChatLabels::unavailable`] and sends nothing, and the game can still fill the lines (for
//! system messages) as the placeholder hook.

use regia_app::prelude::*;
use regia_ecs::ecs::message::MessageCursor;

use super::{
    line, put_state, set_if_changed, set_shown, spawn_button, spawn_child, take_state, theme_colors,
};
use crate::focus::Focusable;
use crate::interaction::{UiEvent, UiEventKind};
use crate::node::{Background, BackgroundKind, Border, Interactable, NodeName, NodeStyle, PickThrough};
use crate::scroll::{ScrollOffset, ScrollView};
use crate::style::{Align, Dimension, Edges, FlexDirection, Style};
use crate::text::{Text, TextSpan, WrapMode};
use crate::text_input::TextInput;
use crate::theme::ThemeColors;

/// Most chat lines a widget keeps by default.
pub const DEFAULT_CHAT_LINES: usize = 50;

/// Longest message the field accepts, in characters (the lobby platform's own limit is 4096 bytes).
pub const MAX_CHAT_CHARS: usize = 256;

/// One chat line.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LobbyChatLine {
    /// Who sent it (a player's name; empty for a system line).
    pub from: String,
    /// The text.
    pub text: String,
    /// Sent by this machine's player.
    pub local: bool,
    /// A system line (a player joined or left), drawn dimmed without a sender.
    pub system: bool,
}

/// Words the chat draws (`"loc:<key>"` for a localization key).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LobbyChatLabels {
    /// Placeholder of the empty field.
    pub placeholder: String,
    /// The send button.
    pub send: String,
    /// Shown instead of the field while chat is not available.
    pub unavailable: String,
}

impl Default for LobbyChatLabels {
    fn default() -> Self {
        Self {
            placeholder: "Say something".to_owned(),
            send: "Send".to_owned(),
            unavailable: "Chat is not available".to_owned(),
        }
    }
}

impl LobbyChatLabels {
    /// Every word as a key of [`super::LOBBY_WIDGETS_FTL`].
    #[must_use]
    pub fn localized() -> Self {
        Self {
            placeholder: "loc:lobby-chat-placeholder".to_owned(),
            send: "loc:lobby-chat-send".to_owned(),
            unavailable: "loc:lobby-chat-unavailable".to_owned(),
        }
    }
}

/// A lobby chat. Put it on a sized node, or spawn it with [`spawn_lobby_chat`].
#[derive(Component, Debug, Clone, PartialEq)]
pub struct LobbyChat {
    /// Lines, oldest first. The widget draws the last [`Self::max_lines`].
    pub lines: Vec<LobbyChatLine>,
    /// Whether a chat channel exists; `false` shows [`LobbyChatLabels::unavailable`].
    pub enabled: bool,
    /// Most lines drawn.
    pub max_lines: usize,
    /// The last send's error code, if any (`chat_invalid`, `not_in_lobby`, ...).
    pub error: Option<String>,
    /// The words it draws.
    pub labels: LobbyChatLabels,
    /// The game fills these fields and answers the requests itself, and the driver leaves this
    /// chat alone.
    pub manual: bool,
}

impl Default for LobbyChat {
    fn default() -> Self {
        Self {
            lines: Vec::new(),
            enabled: true,
            max_lines: DEFAULT_CHAT_LINES,
            error: None,
            labels: LobbyChatLabels::default(),
            manual: false,
        }
    }
}

/// Sent when the player sends a message: the field's text, trimmed, never empty.
#[derive(Message, Debug, Clone, PartialEq, Eq)]
pub struct LobbyChatRequest {
    /// The chat.
    pub chat: Entity,
    /// The text.
    pub text: String,
}

/// The send button of a chat.
#[derive(Component, Debug, Clone, Copy, PartialEq, Eq)]
pub struct LobbyChatSend {
    /// The chat.
    pub chat: Entity,
}

/// The text field of a chat.
#[derive(Component, Debug, Clone, Copy, PartialEq, Eq)]
pub struct LobbyChatField {
    /// The chat.
    pub chat: Entity,
}

#[derive(Resource, Default)]
pub(crate) struct LobbyChatEvents(MessageCursor<UiEvent>);

/// Runtime state of a [`LobbyChat`], kept on its node.
#[derive(Component, Debug, Clone, Default, PartialEq, Eq)]
pub struct LobbyChatNodes {
    lines_body: Option<Entity>,
    lines: Vec<Entity>,
    error: Option<Entity>,
    entry: Option<Entity>,
    field: Option<Entity>,
    send: Option<(Entity, Entity)>,
    unavailable: Option<Entity>,
}

/// Spawns `chat` on a new node under `parent`.
pub fn spawn_lobby_chat(commands: &mut Commands, parent: Entity, chat: LobbyChat) -> Entity {
    let node = commands
        .spawn((
            crate::node::UiNode,
            NodeName("lobby_chat".to_owned()),
            NodeStyle::default(),
            chat,
        ))
        .id();
    commands.entity(parent).add_child(node);
    node
}

/// Takes the field's text for sending: trimmed, and the field cleared. `None` when there is
/// nothing to send.
fn take_field_text(world: &mut World, field: Entity) -> Option<String> {
    let mut input = world.get_mut::<TextInput>(field)?;
    let text = input.text.trim().to_owned();
    if text.is_empty() {
        return None;
    }
    input.set_text("");
    Some(text)
}

/// `Update`: the send button or Enter in the field sends the field's text.
pub(crate) fn lobby_chat_input(world: &mut World) {
    let mut cursor = world.remove_resource::<LobbyChatEvents>().unwrap_or_default();
    let events: Vec<UiEvent> = world
        .get_resource::<Messages<UiEvent>>()
        .map(|m| {
            cursor
                .0
                .read(m)
                .filter(|e| matches!(e.kind, UiEventKind::Click | UiEventKind::Submitted(_)))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    world.insert_resource(cursor);
    for event in events {
        let chat = match &event.kind {
            UiEventKind::Click => world.get::<LobbyChatSend>(event.target).map(|s| s.chat),
            UiEventKind::Submitted(_) => world.get::<LobbyChatField>(event.target).map(|f| f.chat),
            _ => None,
        };
        let Some(chat) = chat else { continue };
        if !world.get::<LobbyChat>(chat).is_some_and(|c| c.enabled)
            || crate::node::is_disabled(world, event.target)
        {
            continue;
        }
        let field = world.get::<LobbyChatNodes>(chat).and_then(|n| n.field);
        let Some(field) = field else { continue };
        if let Some(text) = take_field_text(world, field) {
            world.write_message(LobbyChatRequest { chat, text });
        }
    }
}

fn build(world: &mut World, entity: Entity, chat: &LobbyChat, colors: &ThemeColors) -> LobbyChatNodes {
    if world.get::<Background>(entity).is_none() {
        world.entity_mut(entity).insert((
            Background {
                kind: BackgroundKind::Color(colors.surface.with_alpha(0.92)),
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
        style.0.gap = [Dimension::Points(6.0), Dimension::Points(6.0)];
        style.0.padding = Edges::px(10.0);
    }
    let lines_body = spawn_child(
        world,
        entity,
        (
            NodeName("lobby_chat.lines".to_owned()),
            NodeStyle::new(Style {
                direction: FlexDirection::Column,
                gap: [Dimension::Points(2.0), Dimension::Points(2.0)],
                flex_grow: 1.0,
                ..Default::default()
            }),
            crate::node::ClipChildren,
            Interactable::default(),
            ScrollView::default(),
            ScrollOffset::default(),
        ),
    );
    let error = spawn_child(
        world,
        entity,
        (
            NodeName("lobby_chat.error".to_owned()),
            line("", 12.0, colors.danger, false),
            PickThrough,
        ),
    );
    let entry = spawn_child(
        world,
        entity,
        NodeStyle::new(Style {
            direction: FlexDirection::Row,
            align_items: Align::Center,
            gap: [Dimension::Points(6.0), Dimension::Points(6.0)],
            ..Default::default()
        }),
    );
    let input = TextInput {
        max_chars: MAX_CHAT_CHARS,
        placeholder: chat.labels.placeholder.clone(),
        ..Default::default()
    };
    let field = spawn_child(
        world,
        entry,
        (
            NodeName("lobby_chat.input".to_owned()),
            NodeStyle::new(Style {
                flex_grow: 1.0,
                size: [Dimension::Auto, Dimension::Points(32.0)],
                padding: Edges::px(6.0),
                ..Default::default()
            }),
            Interactable::default(),
            Focusable::default(),
            input,
            LobbyChatField { chat: entity },
            Background {
                kind: BackgroundKind::Color(colors.background.with_alpha(0.6)),
            },
            Border {
                color: colors.border,
                widths: [1.0; 4],
                radius: [4.0; 4],
            },
        ),
    );
    let send = spawn_button(
        world,
        entry,
        "lobby_chat.send".to_owned(),
        &chat.labels.send,
        colors,
        LobbyChatSend { chat: entity },
    );
    let unavailable = spawn_child(
        world,
        entity,
        (
            NodeName("lobby_chat.unavailable".to_owned()),
            line(&chat.labels.unavailable, 13.0, colors.text_dim, false),
            PickThrough,
        ),
    );
    LobbyChatNodes {
        lines_body: Some(lines_body),
        lines: Vec::new(),
        error: Some(error),
        entry: Some(entry),
        field: Some(field),
        send: Some(send),
        unavailable: Some(unavailable),
    }
}

/// The drawn text of one chat line: the sender in bold, then the text, both literal (a player
/// named like a localization key shows as that).
fn line_text(l: &LobbyChatLine, colors: &ThemeColors) -> Text {
    let style = |color, bold| super::text_style(13.0, color, bold);
    let spans = if l.system || l.from.is_empty() {
        vec![TextSpan::lit(&l.text).with_style(style(colors.text_dim, false))]
    } else {
        let tone = if l.local { colors.primary } else { colors.text };
        vec![
            TextSpan::lit(format!("{}: ", l.from)).with_style(style(tone, true)),
            TextSpan::lit(&l.text).with_style(style(colors.text, false)),
        ]
    };
    Text {
        spans,
        wrap: WrapMode::Word,
        ..Default::default()
    }
}

/// `PostUpdate`, before layout: redraws each chat from its fields.
pub(crate) fn lobby_chat_update(world: &mut World) {
    let chats: Vec<Entity> = world
        .query_filtered::<Entity, With<LobbyChat>>()
        .iter(world)
        .collect();
    if chats.is_empty() {
        return;
    }
    let _span = tracing::trace_span!("ui_lobby_chat").entered();
    let colors = theme_colors(world);
    for entity in chats {
        let Some(chat) = world.get::<LobbyChat>(entity).cloned() else {
            continue;
        };
        let mut nodes: LobbyChatNodes = take_state(world, entity);
        if nodes.lines_body.is_none() {
            nodes = build(world, entity, &chat, &colors);
        }
        refresh(world, &chat, &mut nodes, &colors);
        put_state(world, entity, nodes);
    }
}

fn refresh(world: &mut World, chat: &LobbyChat, nodes: &mut LobbyChatNodes, colors: &ThemeColors) {
    let skip = chat.lines.len().saturating_sub(chat.max_lines);
    let shown: Vec<&LobbyChatLine> = chat.lines.iter().skip(skip).collect();
    if let Some(body) = nodes.lines_body {
        while nodes.lines.len() < shown.len() {
            let i = nodes.lines.len();
            let node = spawn_child(
                world,
                body,
                (
                    NodeName(format!("lobby_chat.line.{i}")),
                    line("", 13.0, colors.text, false),
                    PickThrough,
                ),
            );
            nodes.lines.push(node);
        }
    }
    for (l, node) in shown.iter().zip(nodes.lines.iter()) {
        set_shown(world, *node, true);
        set_if_changed(world, *node, line_text(l, colors));
    }
    for extra in nodes.lines.iter().skip(shown.len()) {
        set_shown(world, *extra, false);
    }
    if let Some(error) = nodes.error {
        let code = chat.error.clone().unwrap_or_default();
        set_shown(world, error, !code.is_empty());
        set_if_changed(world, error, line(&code, 12.0, colors.danger, false));
    }
    if let Some(entry) = nodes.entry {
        set_shown(world, entry, chat.enabled);
    }
    if let Some(field) = nodes.field
        && let Some(mut input) = world.get_mut::<TextInput>(field)
        && input.placeholder != chat.labels.placeholder
    {
        input.placeholder.clone_from(&chat.labels.placeholder);
    }
    if let Some((_, text)) = nodes.send {
        set_if_changed(world, text, line(&chat.labels.send, 14.0, colors.text, false));
    }
    if let Some(node) = nodes.unavailable {
        set_shown(world, node, !chat.enabled);
        set_if_changed(
            world,
            node,
            line(&chat.labels.unavailable, 13.0, colors.text_dim, false),
        );
    }
}

/// Invented lines for the designer's preview, on chats with none.
pub(crate) fn fill_preview(world: &mut World) {
    let chats: Vec<Entity> = world
        .query_filtered::<Entity, With<LobbyChat>>()
        .iter(world)
        .collect();
    for entity in chats {
        if let Some(mut chat) = world.get_mut::<LobbyChat>(entity)
            && chat.lines.is_empty()
        {
            chat.manual = true;
            chat.lines = vec![
                LobbyChatLine {
                    text: "Player 2 joined".to_owned(),
                    system: true,
                    ..Default::default()
                },
                LobbyChatLine {
                    from: "Player 1".to_owned(),
                    text: "Ready when you are".to_owned(),
                    local: true,
                    system: false,
                },
                LobbyChatLine {
                    from: "Player 2".to_owned(),
                    text: "One minute".to_owned(),
                    local: false,
                    system: false,
                },
            ];
        }
    }
}
