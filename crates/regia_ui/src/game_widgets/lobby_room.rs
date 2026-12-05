// SPDX-License-Identifier: MPL-2.0
//! The lobby room (ADR-10308). A [`LobbyRoom`] node shows the lobby this machine is in: its players
//! with their teams and ready flags, the local player's ready and team buttons, and the host's
//! controls (start the match, open or close the lobby to joins, kick a player). Like the
//! [`super::LobbyList`] it is fed plain data and asks for things by message: its buttons send
//! [`LobbyRoomRequest`]s. `regia_framework::game_ui` connects it to `regia_net::Lobbies`; a game
//! with its own lobby service writes the fields and reads the requests itself (`manual`).
//!
//! Every button is focusable, so a gamepad or a keyboard reaches all of it: the local buttons sit
//! in one row under the players, each kick button at the end of its player's row. The ready button
//! takes the first focus.

use regia_app::prelude::*;
use regia_ecs::ecs::message::MessageCursor;

use super::{
    line, literal_line, put_state, set_if_changed, set_shown, spawn_button, spawn_child, take_state,
    theme_colors,
};
use crate::focus::DefaultFocus;
use crate::interaction::{UiEvent, UiEventKind};
use crate::node::{Background, BackgroundKind, Border, Disabled, NodeName, NodeStyle, PickThrough};
use crate::style::{Align, Dimension, Edges, FlexDirection, JustifyContent, Style};
use crate::theme::ThemeColors;

use super::lobby_list::{LobbyListStatus, MAX_LOBBY_ROWS};

/// One player in the room.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LobbyRoomMember {
    /// Member id.
    pub id: u64,
    /// Display name.
    pub name: String,
    /// The team the player picked, if any (an id of [`LobbyRoom::teams`]).
    pub team: Option<u32>,
    /// Has marked ready.
    pub ready: bool,
    /// Hosts the lobby.
    pub host: bool,
    /// This machine's player.
    pub local: bool,
}

/// A team players can pick.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LobbyRoomTeam {
    /// Team id, written into the member's data by the driver.
    pub id: u32,
    /// Display name (`"loc:<key>"` for a localization key).
    pub name: String,
}

/// The room's state, as the driver or the game writes it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LobbyRoomState {
    /// Lobby id.
    pub id: u64,
    /// Display name.
    pub name: String,
    /// Extra text (a map, a mode).
    pub detail: String,
    /// Member limit.
    pub max_players: u32,
    /// Players in join order.
    pub members: Vec<LobbyRoomMember>,
    /// This machine hosts the lobby.
    pub is_host: bool,
    /// The host may start: enough players, all ready.
    pub can_start: bool,
    /// Others may join.
    pub joinable: bool,
    /// The match has started.
    pub started: bool,
}

/// Words the room draws (`"loc:<key>"` for a localization key; [`LobbyRoomLabels::localized`] uses
/// the keys of [`super::LOBBY_WIDGETS_FTL`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LobbyRoomLabels {
    /// Shown while not in a lobby.
    pub not_in_lobby: String,
    /// Marks ready.
    pub ready: String,
    /// Takes the ready mark back.
    pub unready: String,
    /// Moves the local player to the next team.
    pub switch_team: String,
    /// Host: starts the match.
    pub start: String,
    /// Host: closes the lobby to joins.
    pub lock: String,
    /// Host: opens the lobby to joins.
    pub unlock: String,
    /// Leaves the lobby.
    pub leave: String,
    /// Host: removes a player.
    pub kick: String,
    /// Beside a player that is ready.
    pub member_ready: String,
    /// Beside a player that is not ready.
    pub member_not_ready: String,
    /// Beside the host.
    pub member_host: String,
    /// In the team column of a player with no team.
    pub no_team: String,
    /// Shown once the match has started.
    pub started: String,
    /// Shown to the host while the lobby is closed to joins.
    pub locked: String,
}

impl Default for LobbyRoomLabels {
    fn default() -> Self {
        Self {
            not_in_lobby: "Not in a lobby".to_owned(),
            ready: "Ready".to_owned(),
            unready: "Not ready".to_owned(),
            switch_team: "Switch team".to_owned(),
            start: "Start match".to_owned(),
            lock: "Close lobby".to_owned(),
            unlock: "Open lobby".to_owned(),
            leave: "Leave".to_owned(),
            kick: "Kick".to_owned(),
            member_ready: "ready".to_owned(),
            member_not_ready: "not ready".to_owned(),
            member_host: "host".to_owned(),
            no_team: "-".to_owned(),
            started: "Match starting".to_owned(),
            locked: "Closed to joins".to_owned(),
        }
    }
}

impl LobbyRoomLabels {
    /// Every word as a key of [`super::LOBBY_WIDGETS_FTL`], so the game's locale decides the text.
    #[must_use]
    pub fn localized() -> Self {
        Self {
            not_in_lobby: "loc:lobby-room-not-in-lobby".to_owned(),
            ready: "loc:lobby-room-ready".to_owned(),
            unready: "loc:lobby-room-unready".to_owned(),
            switch_team: "loc:lobby-room-switch-team".to_owned(),
            start: "loc:lobby-room-start".to_owned(),
            lock: "loc:lobby-room-lock".to_owned(),
            unlock: "loc:lobby-room-unlock".to_owned(),
            leave: "loc:lobby-room-leave".to_owned(),
            kick: "loc:lobby-room-kick".to_owned(),
            member_ready: "loc:lobby-room-member-ready".to_owned(),
            member_not_ready: "loc:lobby-room-member-not-ready".to_owned(),
            member_host: "loc:lobby-room-member-host".to_owned(),
            no_team: "loc:lobby-room-no-team".to_owned(),
            started: "loc:lobby-room-started".to_owned(),
            locked: "loc:lobby-room-locked".to_owned(),
        }
    }
}

/// A lobby room. Put it on a sized node, or spawn it with [`spawn_lobby_room`].
#[derive(Component, Debug, Clone, PartialEq, Default)]
pub struct LobbyRoom {
    /// The lobby this machine is in; `None` shows [`LobbyRoomLabels::not_in_lobby`].
    pub room: Option<LobbyRoomState>,
    /// Teams players can pick; empty hides the team column and the switch button.
    pub teams: Vec<LobbyRoomTeam>,
    /// What to report (an error code of the last request, or busy).
    pub status: LobbyListStatus,
    /// The words it draws.
    pub labels: LobbyRoomLabels,
    /// The game fills these fields and answers the requests itself, and the driver
    /// (`regia_framework::game_ui`) leaves this room alone.
    pub manual: bool,
}

impl LobbyRoom {
    /// The team after the local player's (the first team when it has none); `None` without teams.
    #[must_use]
    pub fn next_team(&self) -> Option<u32> {
        let first = self.teams.first()?.id;
        let current = self
            .room
            .as_ref()
            .and_then(|r| r.members.iter().find(|m| m.local))
            .and_then(|m| m.team);
        let Some(current) = current else {
            return Some(first);
        };
        let at = self.teams.iter().position(|t| t.id == current);
        Some(match at {
            Some(i) => self.teams[(i + 1) % self.teams.len()].id,
            None => first,
        })
    }
}

/// What a lobby room asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LobbyRoomAction {
    /// Mark the local player (not) ready.
    SetReady(bool),
    /// Move the local player to this team.
    SetTeam(u32),
    /// Host: remove this member.
    Kick(u64),
    /// Host: open (`true`) or close the lobby to joins.
    SetJoinable(bool),
    /// Host: start the match.
    Start,
    /// Leave the lobby.
    Leave,
}

impl LobbyRoomAction {
    /// The action's name, as `ui.lobby_room` spells it.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::SetReady(true) => "ready",
            Self::SetReady(false) => "unready",
            Self::SetTeam(_) => "team",
            Self::Kick(_) => "kick",
            Self::SetJoinable(true) => "unlock",
            Self::SetJoinable(false) => "lock",
            Self::Start => "start",
            Self::Leave => "leave",
        }
    }
}

/// Sent by a room's buttons.
#[derive(Message, Debug, Clone, Copy, PartialEq, Eq)]
pub struct LobbyRoomRequest {
    /// The room.
    pub room: Entity,
    /// What it asks for.
    pub action: LobbyRoomAction,
}

/// A button of a room.
#[derive(Component, Debug, Clone, Copy, PartialEq, Eq)]
pub struct LobbyRoomButton {
    /// The room.
    pub room: Entity,
    /// What it asks for.
    pub action: LobbyRoomAction,
}

#[derive(Resource, Default)]
pub(crate) struct LobbyRoomEvents(MessageCursor<UiEvent>);

/// Runtime state of a [`LobbyRoom`], kept on its node.
#[derive(Component, Debug, Clone, Default, PartialEq, Eq)]
pub struct LobbyRoomNodes {
    title: Option<Entity>,
    status: Option<Entity>,
    members_body: Option<Entity>,
    members: Vec<RoomMemberNodes>,
    buttons: Option<Entity>,
    ready: Option<(Entity, Entity)>,
    team: Option<(Entity, Entity)>,
    lock: Option<(Entity, Entity)>,
    start: Option<(Entity, Entity)>,
    leave: Option<(Entity, Entity)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RoomMemberNodes {
    node: Entity,
    name: Entity,
    team: Entity,
    state: Entity,
    kick: (Entity, Entity),
}

/// Spawns `room` on a new node under `parent`.
pub fn spawn_lobby_room(commands: &mut Commands, parent: Entity, room: LobbyRoom) -> Entity {
    let node = commands
        .spawn((
            crate::node::UiNode,
            NodeName("lobby_room".to_owned()),
            NodeStyle::default(),
            room,
        ))
        .id();
    commands.entity(parent).add_child(node);
    node
}

/// `Update`: a click on a room's button sends its request.
pub(crate) fn lobby_room_clicks(world: &mut World) {
    let mut cursor = world.remove_resource::<LobbyRoomEvents>().unwrap_or_default();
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
        let Some(button) = world.get::<LobbyRoomButton>(target).copied() else {
            continue;
        };
        if crate::node::is_disabled(world, target) {
            continue;
        }
        world.write_message(LobbyRoomRequest {
            room: button.room,
            action: button.action,
        });
    }
}

fn row_style() -> Style {
    Style {
        direction: FlexDirection::Row,
        align_items: Align::Center,
        justify_content: JustifyContent::SpaceBetween,
        gap: [Dimension::Points(12.0), Dimension::Points(12.0)],
        padding: Edges::px(6.0),
        size: [Dimension::Percent(100.0), Dimension::Auto],
        ..Default::default()
    }
}

fn grow() -> NodeStyle {
    NodeStyle::new(Style {
        flex_grow: 1.0,
        ..Default::default()
    })
}

fn build(
    world: &mut World,
    entity: Entity,
    labels: &LobbyRoomLabels,
    colors: &ThemeColors,
) -> LobbyRoomNodes {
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
        style.0.gap = [Dimension::Points(8.0), Dimension::Points(8.0)];
        style.0.padding = Edges::px(12.0);
    }
    let title = spawn_child(
        world,
        entity,
        (
            NodeName("lobby_room.title".to_owned()),
            line(&labels.not_in_lobby, 18.0, colors.text, true),
            PickThrough,
        ),
    );
    let status = spawn_child(
        world,
        entity,
        (
            NodeName("lobby_room.status".to_owned()),
            line("", 13.0, colors.text_dim, false),
            PickThrough,
        ),
    );
    let members_body = spawn_child(
        world,
        entity,
        (
            NodeName("lobby_room.members".to_owned()),
            NodeStyle::new(Style {
                direction: FlexDirection::Column,
                gap: [Dimension::Points(4.0), Dimension::Points(4.0)],
                flex_grow: 1.0,
                ..Default::default()
            }),
        ),
    );
    // The local buttons stay at the bottom, so they keep their place as players come and go.
    let buttons = spawn_child(
        world,
        entity,
        (
            NodeName("lobby_room.buttons".to_owned()),
            NodeStyle::new(Style {
                direction: FlexDirection::Row,
                gap: [Dimension::Points(8.0), Dimension::Points(8.0)],
                ..Default::default()
            }),
        ),
    );
    let button = |world: &mut World, name: &str, label: &str, action: LobbyRoomAction| {
        spawn_button(
            world,
            buttons,
            format!("lobby_room.{name}"),
            label,
            colors,
            LobbyRoomButton { room: entity, action },
        )
    };
    let ready = button(world, "ready", &labels.ready, LobbyRoomAction::SetReady(true));
    world.entity_mut(ready.0).insert(DefaultFocus);
    let team = button(world, "team", &labels.switch_team, LobbyRoomAction::SetTeam(0));
    let lock = button(world, "lock", &labels.lock, LobbyRoomAction::SetJoinable(false));
    let start = button(world, "start", &labels.start, LobbyRoomAction::Start);
    let leave = button(world, "leave", &labels.leave, LobbyRoomAction::Leave);
    LobbyRoomNodes {
        title: Some(title),
        status: Some(status),
        members_body: Some(members_body),
        members: Vec::new(),
        buttons: Some(buttons),
        ready: Some(ready),
        team: Some(team),
        lock: Some(lock),
        start: Some(start),
        leave: Some(leave),
    }
}

fn spawn_member(
    world: &mut World,
    entity: Entity,
    body: Entity,
    labels: &LobbyRoomLabels,
    colors: &ThemeColors,
    i: usize,
) -> RoomMemberNodes {
    let node = spawn_child(
        world,
        body,
        (
            NodeName(format!("lobby_room.member.{i}")),
            NodeStyle::new(row_style()),
        ),
    );
    let name = spawn_child(
        world,
        node,
        (grow(), line("", 14.0, colors.text, false), PickThrough),
    );
    let team = spawn_child(world, node, (line("", 13.0, colors.text, false), PickThrough));
    let state = spawn_child(world, node, (line("", 13.0, colors.text_dim, false), PickThrough));
    let kick = spawn_button(
        world,
        node,
        format!("lobby_room.kick.{i}"),
        &labels.kick,
        colors,
        LobbyRoomButton {
            room: entity,
            action: LobbyRoomAction::Kick(0),
        },
    );
    RoomMemberNodes {
        node,
        name,
        team,
        state,
        kick,
    }
}

fn set_label(
    world: &mut World,
    text: Entity,
    label: &str,
    px: f32,
    color: crate::color::UiColor,
    bold: bool,
) {
    set_if_changed(world, text, line(label, px, color, bold));
}

fn set_data(world: &mut World, text: Entity, data: &str, px: f32, color: crate::color::UiColor, bold: bool) {
    set_if_changed(world, text, literal_line(data, px, color, bold));
}

fn set_disabled(world: &mut World, entity: Entity, disabled: bool) {
    let is = world.get::<Disabled>(entity).is_some();
    if is != disabled {
        if disabled {
            world.entity_mut(entity).insert(Disabled);
        } else {
            world.entity_mut(entity).remove::<Disabled>();
        }
    }
}

/// `PostUpdate`, before layout: redraws each room from its fields.
pub(crate) fn lobby_room_update(world: &mut World) {
    let rooms: Vec<Entity> = world
        .query_filtered::<Entity, With<LobbyRoom>>()
        .iter(world)
        .collect();
    if rooms.is_empty() {
        return;
    }
    let _span = tracing::trace_span!("ui_lobby_room").entered();
    let colors = theme_colors(world);
    for entity in rooms {
        let Some(room) = world.get::<LobbyRoom>(entity).cloned() else {
            continue;
        };
        let mut nodes: LobbyRoomNodes = take_state(world, entity);
        if nodes.title.is_none() {
            nodes = build(world, entity, &room.labels, &colors);
        }
        refresh(world, entity, &room, &mut nodes, &colors);
        put_state(world, entity, nodes);
    }
}

/// The name shown for a team id.
fn team_name(room: &LobbyRoom, team: Option<u32>) -> &str {
    team.and_then(|t| room.teams.iter().find(|x| x.id == t))
        .map_or(room.labels.no_team.as_str(), |t| t.name.as_str())
}

fn refresh(
    world: &mut World,
    entity: Entity,
    room: &LobbyRoom,
    nodes: &mut LobbyRoomNodes,
    colors: &ThemeColors,
) {
    let labels = &room.labels;
    let state = room.room.as_ref();
    if let Some(title) = nodes.title {
        match state {
            Some(s) => {
                let name = if s.name.is_empty() {
                    format!("Lobby {}", s.id)
                } else {
                    s.name.clone()
                };
                let mut text = format!("{name}  {}/{}", s.members.len(), s.max_players);
                if !s.detail.is_empty() {
                    text.push_str("  ");
                    text.push_str(&s.detail);
                }
                set_data(world, title, &text, 18.0, colors.text, true);
            }
            None => set_label(world, title, &labels.not_in_lobby, 18.0, colors.text, true),
        }
    }
    // The status line: an error first, then busy, then what the room is doing.
    let (status, tone) = match (&room.status, state) {
        (LobbyListStatus::Error(code), _) => (code.clone(), colors.danger),
        (LobbyListStatus::Busy, _) => ("...".to_owned(), colors.text_dim),
        (LobbyListStatus::Idle, Some(s)) if s.started => (labels.started.clone(), colors.primary),
        (LobbyListStatus::Idle, Some(s)) if s.is_host && !s.joinable => {
            (labels.locked.clone(), colors.text_dim)
        }
        _ => (String::new(), colors.text_dim),
    };
    if let Some(node) = nodes.status {
        set_shown(world, node, !status.is_empty());
        set_label(world, node, &status, 13.0, tone, false);
    }
    if let Some(buttons) = nodes.buttons {
        set_shown(world, buttons, state.is_some());
    }
    let Some(s) = state else {
        for m in &nodes.members {
            set_shown(world, m.node, false);
        }
        return;
    };
    let local_ready = s.members.iter().any(|m| m.local && m.ready);
    if let Some((b, text)) = nodes.ready {
        set_if_changed(
            world,
            b,
            LobbyRoomButton {
                room: entity,
                action: LobbyRoomAction::SetReady(!local_ready),
            },
        );
        let label = if local_ready {
            &labels.unready
        } else {
            &labels.ready
        };
        set_label(world, text, label, 14.0, colors.text, false);
        set_disabled(world, b, s.started);
    }
    if let Some((b, text)) = nodes.team {
        let next = room.next_team();
        set_shown(world, b, next.is_some());
        if let Some(next) = next {
            set_if_changed(
                world,
                b,
                LobbyRoomButton {
                    room: entity,
                    action: LobbyRoomAction::SetTeam(next),
                },
            );
        }
        set_label(world, text, &labels.switch_team, 14.0, colors.text, false);
        set_disabled(world, b, s.started);
    }
    if let Some((b, text)) = nodes.lock {
        set_shown(world, b, s.is_host);
        set_if_changed(
            world,
            b,
            LobbyRoomButton {
                room: entity,
                action: LobbyRoomAction::SetJoinable(!s.joinable),
            },
        );
        let label = if s.joinable { &labels.lock } else { &labels.unlock };
        set_label(world, text, label, 14.0, colors.text, false);
    }
    if let Some((b, text)) = nodes.start {
        set_shown(world, b, s.is_host);
        set_label(world, text, &labels.start, 14.0, colors.text, false);
        set_disabled(world, b, !s.can_start || s.started);
    }
    if let Some((_, text)) = nodes.leave {
        set_label(world, text, &labels.leave, 14.0, colors.text, false);
    }
    let shown = s.members.len().min(MAX_LOBBY_ROWS);
    if let Some(body) = nodes.members_body {
        while nodes.members.len() < shown {
            let i = nodes.members.len();
            let row = spawn_member(world, entity, body, labels, colors, i);
            nodes.members.push(row);
        }
    }
    let with_teams = !room.teams.is_empty();
    for (member, slot) in s.members.iter().take(shown).zip(nodes.members.iter()) {
        set_shown(world, slot.node, true);
        let tone = if member.local { colors.primary } else { colors.text };
        let name = if member.name.is_empty() {
            format!("Player {}", member.id)
        } else {
            member.name.clone()
        };
        set_data(world, slot.name, &name, 14.0, tone, member.local);
        set_shown(world, slot.team, with_teams);
        set_label(
            world,
            slot.team,
            team_name(room, member.team),
            13.0,
            colors.text,
            false,
        );
        let mut words: Vec<&str> = Vec::new();
        if member.host {
            words.push(&labels.member_host);
        }
        words.push(if member.ready {
            &labels.member_ready
        } else {
            &labels.member_not_ready
        });
        set_label(world, slot.state, &words.join("  "), 13.0, colors.text_dim, false);
        let (kick, kick_text) = slot.kick;
        // Only the host kicks, and never itself.
        set_shown(world, kick, s.is_host && !member.local);
        set_if_changed(
            world,
            kick,
            LobbyRoomButton {
                room: entity,
                action: LobbyRoomAction::Kick(member.id),
            },
        );
        set_label(world, kick_text, &labels.kick, 14.0, colors.text, false);
    }
    for extra in nodes.members.iter().skip(shown) {
        set_shown(world, extra.node, false);
    }
}

/// Invented players for the designer's preview, on rooms with none.
pub(crate) fn fill_preview(world: &mut World) {
    let rooms: Vec<Entity> = world
        .query_filtered::<Entity, With<LobbyRoom>>()
        .iter(world)
        .collect();
    for entity in rooms {
        if let Some(mut room) = world.get_mut::<LobbyRoom>(entity)
            && room.room.is_none()
        {
            room.manual = true;
            if room.teams.is_empty() {
                room.teams = vec![
                    LobbyRoomTeam {
                        id: 1,
                        name: "Blue".to_owned(),
                    },
                    LobbyRoomTeam {
                        id: 2,
                        name: "Red".to_owned(),
                    },
                ];
            }
            room.room = Some(LobbyRoomState {
                id: 1,
                name: "Sample lobby".to_owned(),
                detail: "Sample map".to_owned(),
                max_players: 8,
                members: (1..=4)
                    .map(|i| LobbyRoomMember {
                        id: i,
                        name: format!("Player {i}"),
                        team: Some(if i % 2 == 0 { 2 } else { 1 }),
                        ready: i != 4,
                        host: i == 1,
                        local: i == 1,
                    })
                    .collect(),
                is_host: true,
                can_start: false,
                joinable: true,
                started: false,
            });
        }
    }
}
