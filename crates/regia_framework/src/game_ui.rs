// SPDX-License-Identifier: MPL-2.0
//! Connects the game widgets of `regia_ui` to the framework and the network (ADR-2958).
//!
//! `regia_ui` knows neither crate, so its widgets are fed plain data. [`GameUiBridgePlugin`] does the
//! feeding:
//!
//! - A [`Scoreboard`] with `from_rules` shows
//!   [`GameRules::scoreboard`](crate::rules::GameRules::scoreboard) of the current rules.
//! - With the `net` feature, a [`LobbyList`](regia_ui::game_widgets::LobbyList) that is not `manual`
//!   shows `regia_net::Lobbies` (the same state `lobby.*` drives) and its buttons act on it.
//!   `LobbyListBridge` holds the choices.
//! - With the `net` feature, a [`LobbyRoom`](regia_ui::game_widgets::LobbyRoom), a
//!   [`LobbyChat`](regia_ui::game_widgets::LobbyChat) and a
//!   [`JoinStatus`](regia_ui::game_widgets::JoinStatus) that are not `manual` show the lobby this
//!   machine is in, its chat, and where a join is (the session client's state, a content handshake
//!   refusal with its items), and their buttons act on `Lobbies` and the `NetSession` (ADR-10308).
//!   `LobbyRoomBridge` holds the choices.
//!
//! `regia::DefaultPlugins` installs the plugin with the `ui` feature; both halves idle until such a
//! widget exists.

use regia_app::prelude::*;
use regia_ui::game_widgets::{ScoreColumn, ScoreRow, ScoreTable, ScoreTeam, ScoreValue, Scoreboard};

use crate::rules::{GameRulesResource, RulesCtx, ScoreCell, ScoreSheet};

/// See the module documentation.
pub struct GameUiBridgePlugin;

impl Plugin for GameUiBridgePlugin {
    fn build(&self, app: &mut App) {
        app.add_systems(
            Update,
            scoreboards_from_rules.run_if(any_with_component::<Scoreboard>),
        );
        #[cfg(feature = "net")]
        lobby::install(app);
    }
}

/// The widget's table for a sheet.
#[must_use]
pub fn score_table(sheet: &ScoreSheet) -> ScoreTable {
    ScoreTable {
        columns: sheet
            .columns
            .iter()
            .map(|c| ScoreColumn {
                key: c.key.clone(),
                title: c.title.clone(),
                width: c.width,
            })
            .collect(),
        rows: sheet
            .rows
            .iter()
            .map(|r| ScoreRow {
                id: r.id,
                name: r.name.clone(),
                team: r.team,
                local: r.local,
                values: r
                    .values
                    .iter()
                    .map(|v| match v {
                        ScoreCell::Int(n) => ScoreValue::Int(*n),
                        ScoreCell::Text(t) => ScoreValue::Text(t.clone()),
                    })
                    .collect(),
            })
            .collect(),
        teams: sheet
            .teams
            .iter()
            .map(|t| ScoreTeam {
                id: t.id,
                name: t.name.clone(),
                color: t.color.map(regia_ui::UiColor),
            })
            .collect(),
    }
}

/// `Update`: asks the rules for the standings while a board that shows them is on screen. A sheet
/// with no columns keeps the columns the board was authored with.
fn scoreboards_from_rules(world: &mut World) {
    let boards: Vec<Entity> = world
        .query::<(
            Entity,
            &Scoreboard,
            Option<&regia_ui::game_widgets::ScoreboardState>,
        )>()
        .iter(world)
        .filter(|(_, b, state)| {
            b.from_rules && (b.visible || state.is_none_or(|s| s.shown) || !b.hold_action.is_empty())
        })
        .map(|(e, ..)| e)
        .collect();
    if boards.is_empty() {
        return;
    }
    let _span = tracing::trace_span!("ui_scoreboard_rules").entered();
    let Some(mut rules) = world.remove_resource::<GameRulesResource>() else {
        return;
    };
    let sheet = rules.rules.scoreboard(&mut RulesCtx::new(world));
    world.insert_resource(rules);
    let Some(sheet) = sheet else { return };
    let table = score_table(&sheet);
    for entity in boards {
        let Some(mut board) = world.get_mut::<Scoreboard>(entity) else {
            continue;
        };
        // Each board keeps its own columns when the sheet has none.
        let same = (table.rows == board.table.rows)
            && (table.teams == board.table.teams)
            && (table.columns.is_empty() || table.columns == board.table.columns);
        if same {
            continue;
        }
        let authored = std::mem::take(&mut board.table.columns);
        board.table = table.clone();
        if table.columns.is_empty() {
            board.table.columns = authored;
        }
    }
}

#[cfg(feature = "net")]
pub use lobby::{LobbyKickHook, LobbyListBridge, LobbyRoomBridge};

#[cfg(feature = "net")]
mod lobby {
    use std::collections::BTreeMap;

    use regia_app::prelude::*;
    use regia_ecs::ecs::message::MessageCursor;
    use regia_net::Lobbies;
    use regia_net::lobby::plugin::LobbyMessage;
    use regia_net::lobby::{
        LaunchError, LobbyError, LobbyEvent, LobbyId, LobbyInfo, LobbyQuery, LobbyServer, RequestId, keys,
    };
    use regia_net::lobby::{LeaveReason, LobbyMember, MatchState};
    use regia_net::session::NetSession;
    use regia_net::session::lifecycle::ClientSessionState;
    use regia_net::session::lifecycle::HostOptions;
    use regia_ui::game_widgets::{
        CurrentLobby, JoinFailure, JoinStage, JoinStatus, JoinStatusAction, JoinStatusRequest, LobbyChat,
        LobbyChatLine, LobbyChatRequest, LobbyList, LobbyListAction, LobbyListDriver, LobbyListRequest,
        LobbyListStatus, LobbyMemberRow, LobbyRoom, LobbyRoomAction, LobbyRoomMember, LobbyRoomRequest,
        LobbyRoomState, LobbyRoomTeam, LobbyRow,
    };

    /// [`LobbyListDriver::name`] of this driver.
    const DRIVER_NAME: &str = "regia_net";

    /// How [`super::GameUiBridgePlugin`] drives a lobby list.
    #[derive(Resource, Debug, Clone, PartialEq, Eq)]
    pub struct LobbyListBridge {
        /// Lobby data key shown as the lobby's name.
        pub name_key: String,
        /// Lobby data key shown beside the name.
        pub detail_key: String,
        /// Filters of the list requests (the engine adds its compatibility filters).
        pub query: LobbyQuery,
        /// Name written into a lobby the list creates (under [`Self::name_key`]); empty writes none.
        pub lobby_name: String,
        /// Refresh the list this often while not in a lobby, in frames; `0` only on request.
        pub refresh_every_frames: u32,
        /// Where "start match" sends the members. `None` hosts a listen session on the lobby
        /// transport (needs a `NetSession`), as `lobby.launch` does without `address`.
        pub server: Option<LobbyServer>,
    }

    impl Default for LobbyListBridge {
        fn default() -> Self {
            Self {
                name_key: "name".to_owned(),
                detail_key: "map".to_owned(),
                query: LobbyQuery::default(),
                lobby_name: String::new(),
                refresh_every_frames: 300,
                server: None,
            }
        }
    }

    /// What the driver remembers between frames.
    #[derive(Resource, Default)]
    struct DriverState {
        requests: MessageCursor<LobbyListRequest>,
        events: MessageCursor<LobbyMessage>,
        frames_since_refresh: u32,
        listed_once: bool,
        /// The request whose answer the status shows as busy; a periodic list is not one.
        waiting: Option<RequestId>,
        /// Why a player's request failed. Stays until their next request or a success.
        error: Option<String>,
        /// Why the last list failed. A later list that works clears it.
        list_error: Option<String>,
    }

    pub(super) fn install(app: &mut App) {
        app.init_resource::<DriverState>()
            .init_resource::<LobbyListBridge>()
            .init_resource::<RoomDriverState>()
            .init_resource::<LobbyRoomBridge>()
            .add_systems(
                Update,
                (
                    drive_lobby_lists.run_if(any_with_component::<LobbyList>),
                    drive_lobby_room_widgets.run_if(
                        any_with_component::<LobbyRoom>
                            .or_else(any_with_component::<LobbyChat>)
                            .or_else(any_with_component::<JoinStatus>),
                    ),
                )
                    .chain(),
            );
    }

    fn launch(world: &mut World) -> Result<(), String> {
        let server = world.resource::<LobbyListBridge>().server;
        if let Some(server) = server {
            return world
                .resource_mut::<Lobbies>()
                .launch(server)
                .map_err(|e| e.code().to_owned());
        }
        if !world.contains_resource::<NetSession>() {
            return Err("net_not_running".to_owned());
        }
        let result: Result<LobbyServer, LaunchError> =
            world.resource_scope(|world, mut lobbies: Mut<Lobbies>| {
                let opts = HostOptions {
                    max_players: lobbies.settings().max_members.max(1),
                    ..HostOptions::default()
                };
                let mut session = world.resource_mut::<NetSession>();
                lobbies.launch_hosting(&mut session, opts)
            });
        match result {
            Ok(_) => Ok(()),
            Err(LaunchError::Lobby(e)) => Err(e.code().to_owned()),
            Err(LaunchError::NoTransport) => Err("no_transport".to_owned()),
            Err(LaunchError::Session(_)) => Err("session_error".to_owned()),
        }
    }

    fn apply(world: &mut World, action: LobbyListAction, state: &mut DriverState) {
        let query = world.resource::<LobbyListBridge>().query.clone();
        let result: Result<Option<RequestId>, String> = match action {
            LobbyListAction::Refresh => {
                state.frames_since_refresh = 0;
                state.listed_once = true;
                world
                    .resource_mut::<Lobbies>()
                    .list(query)
                    .map(Some)
                    .map_err(|e: LobbyError| e.code().to_owned())
            }
            LobbyListAction::Create => {
                let bridge = world.resource::<LobbyListBridge>().clone();
                let mut lobbies = world.resource_mut::<Lobbies>();
                let mut spec = lobbies.default_spec();
                if !bridge.lobby_name.is_empty() {
                    let data: &mut BTreeMap<String, String> = &mut spec.data;
                    data.insert(bridge.name_key, bridge.lobby_name);
                }
                lobbies.create(spec).map(Some).map_err(|e| e.code().to_owned())
            }
            LobbyListAction::Join(id) => world
                .resource_mut::<Lobbies>()
                .join(LobbyId(id))
                .map(Some)
                .map_err(|e| e.code().to_owned()),
            LobbyListAction::Leave => {
                world.resource_mut::<Lobbies>().leave();
                // Back on the list: show what is out there now.
                state.listed_once = false;
                Ok(None)
            }
            LobbyListAction::SetReady(ready) => world
                .resource_mut::<Lobbies>()
                .set_ready(ready)
                .map(|()| None)
                .map_err(|e| e.code().to_owned()),
            LobbyListAction::Launch => launch(world).map(|()| None),
        };
        match result {
            Ok(wait) => {
                state.error = None;
                state.list_error = None;
                state.waiting = wait;
            }
            Err(code) => {
                state.error = Some(code);
                state.waiting = None;
            }
        }
    }

    /// A list nobody pressed a button for: it says nothing about any other request. Only the first
    /// one, with nothing yet to show, reads as "searching".
    fn refresh_quietly(world: &mut World, state: &mut DriverState, first: bool) {
        let query = world.resource::<LobbyListBridge>().query.clone();
        state.frames_since_refresh = 0;
        state.listed_once = true;
        match world.resource_mut::<Lobbies>().list(query) {
            Ok(request) => {
                if first {
                    state.waiting = Some(request);
                }
            }
            Err(e) => state.list_error = Some(e.code().to_owned()),
        }
    }

    fn row_of(info: &LobbyInfo, bridge: &LobbyListBridge) -> LobbyRow {
        LobbyRow {
            id: info.id.0,
            name: info.data.get(&bridge.name_key).cloned().unwrap_or_default(),
            detail: info.data.get(&bridge.detail_key).cloned().unwrap_or_default(),
            players: info.member_count,
            max_players: info.max_members,
            joinable: info.joinable && info.open_slots() > 0,
        }
    }

    fn current_of(lobbies: &Lobbies, info: &LobbyInfo, bridge: &LobbyListBridge) -> CurrentLobby {
        let local = lobbies.local_member();
        CurrentLobby {
            id: info.id.0,
            name: info.data.get(&bridge.name_key).cloned().unwrap_or_default(),
            max_players: info.max_members,
            members: info
                .members
                .iter()
                .map(|m| LobbyMemberRow {
                    id: m.id.0,
                    name: m.name.clone(),
                    ready: m.data.get(keys::READY).map(String::as_str) == Some("1"),
                    owner: m.id == info.owner,
                    local: Some(m.id) == local,
                })
                .collect(),
            is_owner: lobbies.is_owner(),
            can_launch: lobbies.ready_to_launch(),
            launched: info.server.is_some(),
        }
    }

    /// `Update`: acts on the lists' requests, follows the platform's answers, and writes the state
    /// into every list.
    fn drive_lobby_lists(world: &mut World) {
        if !world.contains_resource::<Lobbies>() {
            // A game's own driver stays; ours goes with the lobbies.
            if world
                .get_resource::<LobbyListDriver>()
                .is_some_and(|d| d.name == DRIVER_NAME)
            {
                world.remove_resource::<LobbyListDriver>();
            }
            return;
        }
        let _span = tracing::trace_span!("ui_lobby_list_driver").entered();
        if !world.contains_resource::<LobbyListDriver>() {
            world.insert_resource(LobbyListDriver {
                name: DRIVER_NAME.to_owned(),
            });
        }
        let mut state = world.remove_resource::<DriverState>().unwrap_or_default();
        let requests: Vec<LobbyListRequest> = world
            .get_resource::<Messages<LobbyListRequest>>()
            .map(|m| state.requests.read(m).copied().collect())
            .unwrap_or_default();
        for request in requests {
            // A manual list's game answers its own requests.
            if world.get::<LobbyList>(request.list).is_some_and(|l| !l.manual) {
                apply(world, request.action, &mut state);
            }
        }
        // Answers.
        let answers: Vec<LobbyEvent> = world
            .get_resource::<Messages<LobbyMessage>>()
            .map(|m| state.events.read(m).map(|e| e.0.clone()).collect())
            .unwrap_or_default();
        for event in &answers {
            match event {
                LobbyEvent::Created { request, result } | LobbyEvent::Entered { request, result } => {
                    if state.waiting == Some(*request) {
                        state.waiting = None;
                    }
                    state.error = result.as_ref().err().map(|e| e.code().to_owned());
                }
                LobbyEvent::List { request, result } => {
                    if state.waiting == Some(*request) {
                        state.waiting = None;
                    }
                    state.list_error = result.as_ref().err().map(|e| e.code().to_owned());
                }
                _ => {}
            }
        }
        // Keep the list fresh while the player looks at it.
        let in_lobby = world.resource::<Lobbies>().current().is_some();
        if !in_lobby {
            let every = world.resource::<LobbyListBridge>().refresh_every_frames;
            state.frames_since_refresh = state.frames_since_refresh.saturating_add(1);
            let first = !state.listed_once;
            // Not over a request in flight: a newer list may replace the one it waits for.
            if state.waiting.is_none() && (first || (every > 0 && state.frames_since_refresh >= every)) {
                refresh_quietly(world, &mut state, first);
            }
        }
        // Write the widgets.
        let bridge = world.resource::<LobbyListBridge>().clone();
        let (rows, current) = {
            let lobbies = world.resource::<Lobbies>();
            let rows: Vec<LobbyRow> = match lobbies.last_list() {
                Some(Ok(list)) => list.iter().map(|l| row_of(l, &bridge)).collect(),
                _ => Vec::new(),
            };
            let current = lobbies.snapshot().map(|s| current_of(lobbies, s, &bridge));
            (rows, current)
        };
        let status = match (state.error.as_ref().or(state.list_error.as_ref()), state.waiting) {
            (Some(code), _) => LobbyListStatus::Error(code.clone()),
            (None, Some(_)) => LobbyListStatus::Busy,
            (None, None) => LobbyListStatus::Idle,
        };
        let mut lists = world.query::<&mut LobbyList>();
        for mut list in lists.iter_mut(world) {
            if list.manual {
                continue;
            }
            if list.rows != rows {
                list.rows.clone_from(&rows);
            }
            if list.current != current {
                list.current.clone_from(&current);
            }
            if list.status != status {
                list.status = status.clone();
            }
        }
        world.insert_resource(state);
    }

    /// Removes a member from the lobby for the host's kick button. The lobby platforms behind
    /// `Lobbies` have no kick call (spec 89 § 3), so a game that can kick (its own lobby service, a
    /// dedicated server's admin call) installs one; without it a kick reports `kick_unsupported`.
    pub type LobbyKickHook = fn(&mut World, u64) -> Result<(), String>;

    /// How [`super::GameUiBridgePlugin`] drives a lobby room, a lobby chat and a join status
    /// (ADR-10308). The room's name and detail come from [`LobbyListBridge::name_key`] and
    /// [`LobbyListBridge::detail_key`]; "start match" goes where [`LobbyListBridge::server`] says.
    #[derive(Resource, Debug, Clone)]
    pub struct LobbyRoomBridge {
        /// Member data key holding a player's team id (a game key, so the member writes it).
        pub team_key: String,
        /// Teams players can pick; empty leaves each room's own `teams`.
        pub teams: Vec<LobbyRoomTeam>,
        /// Answers the host's kick button; `None` reports `kick_unsupported`.
        pub kick: Option<LobbyKickHook>,
        /// Most chat lines kept per lobby.
        pub chat_lines: usize,
    }

    impl Default for LobbyRoomBridge {
        fn default() -> Self {
            Self {
                team_key: "team".to_owned(),
                teams: Vec::new(),
                kick: None,
                chat_lines: 100,
            }
        }
    }

    /// What the room, chat and join driver remembers between frames.
    #[derive(Resource, Default)]
    struct RoomDriverState {
        list_requests: MessageCursor<LobbyListRequest>,
        room_requests: MessageCursor<LobbyRoomRequest>,
        chat_requests: MessageCursor<LobbyChatRequest>,
        join_requests: MessageCursor<JoinStatusRequest>,
        events: MessageCursor<LobbyMessage>,
        /// Why the last room request failed.
        room_error: Option<String>,
        /// Why the last chat send failed.
        chat_error: Option<String>,
        /// The lobby the chat lines belong to.
        chat_lobby: Option<LobbyId>,
        chat: Vec<LobbyChatLine>,
        /// A lobby join a widget started and the platform has not answered yet.
        joining: Option<LobbyId>,
        /// The lobby the last join went to, for retry.
        last_lobby: Option<LobbyId>,
        /// Why the join failed; stays until back, retry or a new join.
        failure: Option<JoinFailure>,
        /// The session client got past `Disconnected` since the last failure, so a refusal now is
        /// this join's.
        session_seen: bool,
    }

    fn member_name(info: Option<&LobbyInfo>, id: regia_net::lobby::MemberId) -> String {
        info.and_then(|i| i.members.iter().find(|m| m.id == id))
            .map(|m: &LobbyMember| m.name.clone())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| format!("Player {}", id.0))
    }

    fn room_of(
        lobbies: &Lobbies,
        info: &LobbyInfo,
        list: &LobbyListBridge,
        room: &LobbyRoomBridge,
    ) -> LobbyRoomState {
        let local = lobbies.local_member();
        LobbyRoomState {
            id: info.id.0,
            name: info.data.get(&list.name_key).cloned().unwrap_or_default(),
            detail: info.data.get(&list.detail_key).cloned().unwrap_or_default(),
            max_players: info.max_members,
            members: info
                .members
                .iter()
                .map(|m| LobbyRoomMember {
                    id: m.id.0,
                    name: m.name.clone(),
                    team: m.data.get(&room.team_key).and_then(|t| t.parse().ok()),
                    ready: m.data.get(keys::READY).map(String::as_str) == Some("1"),
                    host: m.id == info.owner,
                    local: Some(m.id) == local,
                })
                .collect(),
            is_host: lobbies.is_owner(),
            can_start: lobbies.ready_to_launch(),
            joinable: info.joinable,
            started: info.server.is_some(),
        }
    }

    fn apply_room(world: &mut World, action: LobbyRoomAction) -> Result<(), String> {
        let code = |e: LobbyError| e.code().to_owned();
        match action {
            LobbyRoomAction::SetReady(ready) => {
                world.resource_mut::<Lobbies>().set_ready(ready).map_err(code)
            }
            LobbyRoomAction::SetTeam(team) => {
                let key = world.resource::<LobbyRoomBridge>().team_key.clone();
                world
                    .resource_mut::<Lobbies>()
                    .set_member_data(&key, Some(&team.to_string()))
                    .map_err(code)
            }
            LobbyRoomAction::Kick(member) => {
                if !world.resource::<Lobbies>().is_owner() {
                    return Err(LobbyError::NotOwner.code().to_owned());
                }
                match world.resource::<LobbyRoomBridge>().kick {
                    Some(kick) => kick(world, member),
                    None => Err("kick_unsupported".to_owned()),
                }
            }
            LobbyRoomAction::SetJoinable(joinable) => {
                let lobbies = world.resource::<Lobbies>();
                let lobby = lobbies
                    .current()
                    .ok_or_else(|| LobbyError::NotInLobby.code().to_owned())?;
                lobbies.backend().set_joinable(lobby, joinable).map_err(code)
            }
            LobbyRoomAction::Start => launch(world),
            LobbyRoomAction::Leave => {
                world.resource_mut::<Lobbies>().leave();
                Ok(())
            }
        }
    }

    fn apply_join(world: &mut World, action: JoinStatusAction, state: &mut RoomDriverState) {
        match action {
            JoinStatusAction::Cancel => {
                if let Some(mut session) = world.get_resource_mut::<NetSession>()
                    && session
                        .client()
                        .is_some_and(|c| !matches!(c.state(), ClientSessionState::Disconnected(_)))
                {
                    session.disconnect();
                }
                if let Some(mut lobbies) = world.get_resource_mut::<Lobbies>() {
                    lobbies.leave();
                }
                state.joining = None;
                state.session_seen = false;
            }
            JoinStatusAction::Back => {
                state.failure = None;
                state.session_seen = false;
            }
            JoinStatusAction::Retry => {
                state.failure = None;
                state.session_seen = false;
                let Some(lobby) = state.last_lobby else { return };
                let Some(mut lobbies) = world.get_resource_mut::<Lobbies>() else {
                    return;
                };
                if lobbies.current() == Some(lobby) {
                    return;
                }
                lobbies.leave();
                match lobbies.join(lobby) {
                    Ok(_) => state.joining = Some(lobby),
                    Err(e) => state.failure = Some(JoinFailure::code(e.code())),
                }
            }
        }
    }

    /// The join stage from the session client, the lobbies and the driver's own tracking.
    fn join_stage(world: &World, state: &RoomDriverState) -> JoinStage {
        if state.failure.is_some() {
            return JoinStage::Failed;
        }
        let client = world
            .get_resource::<NetSession>()
            .and_then(|s| s.client().map(|c| c.state().clone()));
        match client {
            Some(ClientSessionState::Connecting) => return JoinStage::Connecting,
            Some(ClientSessionState::Handshaking) => return JoinStage::Handshaking,
            Some(ClientSessionState::Loading) => return JoinStage::Loading,
            Some(ClientSessionState::Joining) => return JoinStage::Joining,
            Some(ClientSessionState::InGame) => return JoinStage::InGame,
            _ => {}
        }
        // A direct connect (no lobbies) has only the session's stages.
        let Some(lobbies) = world.get_resource::<Lobbies>() else {
            return JoinStage::Idle;
        };
        if let Some(info) = lobbies.snapshot() {
            return if info.server.is_some() {
                JoinStage::Starting
            } else {
                JoinStage::InLobby
            };
        }
        if state.joining.is_some() {
            return JoinStage::JoiningLobby;
        }
        match lobbies.matchmaker().state() {
            MatchState::Listing { .. } | MatchState::Creating { .. } => JoinStage::Searching,
            MatchState::Joining { .. } => JoinStage::JoiningLobby,
            _ => JoinStage::Idle,
        }
    }

    /// Follows the session client: a refusal after it got past `Disconnected` is the join's failure.
    fn follow_session(world: &World, state: &mut RoomDriverState) {
        let Some(client) = world.get_resource::<NetSession>().and_then(|s| s.client()) else {
            return;
        };
        match client.state() {
            ClientSessionState::Disconnected(reason) => {
                if state.session_seen
                    && let Some(reason) = reason
                    && reason.code() != "client_quit"
                {
                    state.failure = Some(JoinFailure::from_refusal(
                        reason.code(),
                        reason.detail().unwrap_or(""),
                    ));
                    state.session_seen = false;
                }
            }
            ClientSessionState::Disconnecting => {}
            _ => state.session_seen = true,
        }
    }

    /// `Update`: acts on the room, chat and join widgets' requests, follows the platform and the
    /// session, and writes the state into every widget that is not `manual`. Without `Lobbies` (a
    /// direct connect) the join status still follows the session client; the room and chat are
    /// empty and their requests report `lobby_unavailable`.
    fn drive_lobby_room_widgets(world: &mut World) {
        let has_lobbies = world.contains_resource::<Lobbies>();
        let unavailable = || LobbyError::Unavailable.code().to_owned();
        let _span = tracing::trace_span!("ui_lobby_room_driver").entered();
        let mut state = world.remove_resource::<RoomDriverState>().unwrap_or_default();
        // Joins the lobby list starts: the join status follows them.
        let joins: Vec<u64> = world
            .get_resource::<Messages<LobbyListRequest>>()
            .map(|m| {
                state
                    .list_requests
                    .read(m)
                    .filter_map(|r| match r.action {
                        LobbyListAction::Join(id) => Some(id),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();
        for id in joins {
            state.joining = Some(LobbyId(id));
            state.last_lobby = Some(LobbyId(id));
            state.failure = None;
        }
        let rooms: Vec<LobbyRoomRequest> = world
            .get_resource::<Messages<LobbyRoomRequest>>()
            .map(|m| state.room_requests.read(m).copied().collect())
            .unwrap_or_default();
        for request in rooms {
            if world.get::<LobbyRoom>(request.room).is_some_and(|r| !r.manual) {
                state.room_error = if has_lobbies {
                    apply_room(world, request.action).err()
                } else {
                    Some(unavailable())
                };
            }
        }
        let chats: Vec<LobbyChatRequest> = world
            .get_resource::<Messages<LobbyChatRequest>>()
            .map(|m| state.chat_requests.read(m).cloned().collect())
            .unwrap_or_default();
        for request in chats {
            if world.get::<LobbyChat>(request.chat).is_some_and(|c| !c.manual) {
                state.chat_error = match world.get_resource_mut::<Lobbies>() {
                    Some(mut lobbies) => lobbies
                        .send_chat(&request.text)
                        .err()
                        .map(|e| e.code().to_owned()),
                    None => Some(unavailable()),
                };
            }
        }
        let join_requests: Vec<JoinStatusRequest> = world
            .get_resource::<Messages<JoinStatusRequest>>()
            .map(|m| state.join_requests.read(m).copied().collect())
            .unwrap_or_default();
        for request in join_requests {
            if world.get::<JoinStatus>(request.widget).is_some_and(|j| !j.manual) {
                apply_join(world, request.action, &mut state);
            }
        }
        // The platform's answers.
        let events: Vec<LobbyEvent> = world
            .get_resource::<Messages<LobbyMessage>>()
            .map(|m| state.events.read(m).map(|e| e.0.clone()).collect())
            .unwrap_or_default();
        let local = world.get_resource::<Lobbies>().and_then(Lobbies::local_member);
        let current = world.get_resource::<Lobbies>().and_then(Lobbies::current);
        if state.chat_lobby != current {
            state.chat_lobby = current;
            state.chat.clear();
            state.chat_error = None;
        }
        for event in events {
            match event {
                LobbyEvent::Entered { result, .. } => {
                    state.joining = None;
                    if let Err(e) = result {
                        state.failure = Some(JoinFailure::code(e.code()));
                    }
                }
                LobbyEvent::Chat { lobby, from, text } if Some(lobby) == current => {
                    let name = member_name(world.get_resource::<Lobbies>().and_then(Lobbies::snapshot), from);
                    state.chat.push(LobbyChatLine {
                        from: name,
                        text,
                        local: Some(from) == local,
                        system: false,
                    });
                }
                LobbyEvent::Left {
                    reason: reason @ (LeaveReason::Kicked | LeaveReason::Lost),
                    ..
                } => {
                    state.failure = Some(JoinFailure::code(reason.code()));
                }
                _ => {}
            }
        }
        let keep = world.resource::<LobbyRoomBridge>().chat_lines.max(1);
        if state.chat.len() > keep {
            let extra = state.chat.len() - keep;
            state.chat.drain(..extra);
        }
        follow_session(world, &mut state);
        // Write the widgets.
        let list_bridge = world.resource::<LobbyListBridge>().clone();
        let room_bridge = world.resource::<LobbyRoomBridge>().clone();
        let room = world.get_resource::<Lobbies>().and_then(|lobbies| {
            lobbies
                .snapshot()
                .map(|s| room_of(lobbies, s, &list_bridge, &room_bridge))
        });
        let status = match &state.room_error {
            Some(code) => LobbyListStatus::Error(code.clone()),
            None => LobbyListStatus::Idle,
        };
        let stage = join_stage(world, &state);
        let target = room.as_ref().map(|r| r.name.clone()).unwrap_or_default();
        let mut rooms = world.query::<&mut LobbyRoom>();
        for mut widget in rooms.iter_mut(world) {
            if widget.manual {
                continue;
            }
            if widget.room != room {
                widget.room.clone_from(&room);
            }
            if !room_bridge.teams.is_empty() && widget.teams != room_bridge.teams {
                widget.teams.clone_from(&room_bridge.teams);
            }
            if widget.status != status {
                widget.status = status.clone();
            }
        }
        let in_lobby = current.is_some();
        let mut chats = world.query::<&mut LobbyChat>();
        for mut widget in chats.iter_mut(world) {
            if widget.manual {
                continue;
            }
            if widget.lines != state.chat {
                widget.lines.clone_from(&state.chat);
            }
            if widget.error != state.chat_error {
                widget.error.clone_from(&state.chat_error);
            }
            if widget.enabled != in_lobby {
                widget.enabled = in_lobby;
            }
        }
        let mut joins = world.query::<&mut JoinStatus>();
        for mut widget in joins.iter_mut(world) {
            if widget.manual {
                continue;
            }
            if widget.stage != stage {
                widget.stage = stage;
            }
            if widget.failure != state.failure {
                widget.failure.clone_from(&state.failure);
            }
            if widget.target != target {
                widget.target.clone_from(&target);
            }
        }
        world.insert_resource(state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::{GameRules, ScoreSheetColumn, ScoreSheetRow, ScoreSheetTeam, SpawnRequest};

    #[test]
    fn a_sheet_becomes_the_widgets_table_cell_for_cell() {
        let sheet = ScoreSheet {
            columns: vec![ScoreSheetColumn::new("tags", "Tags")],
            rows: vec![ScoreSheetRow {
                id: 3,
                name: "Ann".into(),
                team: Some(1),
                local: true,
                values: vec![ScoreCell::Int(5), ScoreCell::Text("x".into())],
            }],
            teams: vec![ScoreSheetTeam {
                id: 1,
                name: "Blue".into(),
                color: Some([0.0, 0.0, 1.0, 1.0]),
            }],
        };
        let table = score_table(&sheet);
        assert_eq!(table.columns[0].key, "tags");
        assert_eq!(table.columns[0].title, "Tags");
        assert_eq!(table.rows[0].values[0], ScoreValue::Int(5));
        assert_eq!(table.rows[0].values[1], ScoreValue::Text("x".into()));
        assert!(table.rows[0].local);
        assert_eq!(
            table.teams[0].color,
            Some(regia_ui::UiColor([0.0, 0.0, 1.0, 1.0]))
        );
    }

    #[derive(Default)]
    struct TwoPlayers;

    impl GameRules for TwoPlayers {
        fn on_player_joined(&mut self, _: &mut RulesCtx, _: Entity) -> Option<SpawnRequest> {
            None
        }
        fn scoreboard(&mut self, _: &mut RulesCtx) -> Option<ScoreSheet> {
            Some(ScoreSheet {
                columns: vec![ScoreSheetColumn::new("tags", "Tags")],
                rows: vec![
                    ScoreSheetRow {
                        id: 1,
                        name: "One".into(),
                        values: vec![ScoreCell::Int(1)],
                        ..Default::default()
                    },
                    ScoreSheetRow {
                        id: 2,
                        name: "Two".into(),
                        values: vec![ScoreCell::Int(2)],
                        ..Default::default()
                    },
                ],
                teams: Vec::new(),
            })
        }
    }

    /// `lobbies` opted in to an empty identity: these apps have no `NetSession` to take one
    /// from (ADR-7881).
    #[cfg(feature = "net")]
    fn unidentified(mut lobbies: regia_net::Lobbies) -> regia_net::Lobbies {
        lobbies.allow_unidentified(true);
        lobbies
    }

    fn app() -> App {
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, regia_ui::UiPlugin::code_only()));
        app.add_message::<regia_platform::WindowResized>()
            .add_message::<regia_platform::WindowScaleFactorChanged>()
            .add_message::<regia_platform::CursorMoved>()
            .add_message::<regia_platform::MouseButtonInput>()
            .add_message::<regia_platform::TouchInput>()
            .add_message::<regia_platform::MouseWheel>()
            .add_message::<regia_platform::KeyboardInput>()
            .add_message::<regia_platform::ImeEvent>();
        app.add_plugins(GameUiBridgePlugin);
        app
    }

    #[derive(Default)]
    struct NoColumns;

    impl GameRules for NoColumns {
        fn on_player_joined(&mut self, _: &mut RulesCtx, _: Entity) -> Option<SpawnRequest> {
            None
        }
        fn scoreboard(&mut self, _: &mut RulesCtx) -> Option<ScoreSheet> {
            Some(ScoreSheet {
                columns: Vec::new(),
                rows: vec![ScoreSheetRow {
                    id: 1,
                    name: "One".into(),
                    values: vec![ScoreCell::Int(1)],
                    ..Default::default()
                }],
                teams: Vec::new(),
            })
        }
    }

    /// A sheet with no columns leaves each board its own, not the first board's.
    #[test]
    fn a_sheet_without_columns_keeps_each_boards_own() {
        let mut app = app();
        app.insert_resource(GameRulesResource {
            rules: Box::new(NoColumns),
        });
        let with_column = |key: &str| Scoreboard {
            table: ScoreTable {
                columns: vec![ScoreColumn {
                    key: key.into(),
                    title: key.into(),
                    width: 0.0,
                }],
                ..ScoreTable::default()
            },
            ..Scoreboard::default()
        };
        let a = app.world_mut().spawn(with_column("a")).id();
        let b = app.world_mut().spawn(with_column("b")).id();
        for _ in 0..2 {
            app.update();
        }
        for (entity, key) in [(a, "a"), (b, "b")] {
            let board = app.world().get::<Scoreboard>(entity).expect("board");
            assert_eq!(board.table.rows.len(), 1);
            assert_eq!(board.table.columns[0].key, key);
        }
    }

    #[test]
    fn a_board_shows_the_rules_and_a_game_filled_board_is_left_alone() {
        let mut app = app();
        app.insert_resource(GameRulesResource {
            rules: Box::new(TwoPlayers),
        });
        let from_rules = app.world_mut().spawn(Scoreboard::default()).id();
        let manual = app
            .world_mut()
            .spawn(Scoreboard {
                from_rules: false,
                ..Scoreboard::default()
            })
            .id();
        app.update();
        let board = app.world().get::<Scoreboard>(from_rules).expect("board");
        assert_eq!(board.table.rows.len(), 2);
        assert_eq!(board.table.columns[0].title, "Tags");
        let other = app.world().get::<Scoreboard>(manual).expect("board");
        assert!(other.table.rows.is_empty());
        assert!(app.world().contains_resource::<GameRulesResource>());
    }

    #[test]
    fn rules_without_a_scoreboard_keep_the_authored_columns() {
        let mut app = app();
        app.insert_resource(GameRulesResource::default());
        let board = app
            .world_mut()
            .spawn(Scoreboard {
                table: ScoreTable {
                    columns: vec![ScoreColumn::new("Score")],
                    ..Default::default()
                },
                ..Scoreboard::default()
            })
            .id();
        app.update();
        let b = app.world().get::<Scoreboard>(board).expect("board");
        assert_eq!(b.table.columns.len(), 1);
        assert!(b.table.rows.is_empty());
    }

    #[cfg(feature = "net")]
    #[test]
    fn a_list_follows_the_lobbies_and_its_requests_reach_them() {
        use std::sync::Arc;

        use regia_net::lobby::LocalLobbyHub;
        use regia_ui::game_widgets::{LobbyList, LobbyListAction, LobbyListDriver, LobbyListRequest};

        let hub = LocalLobbyHub::default();
        let mut owner = app();
        let mut guest = app();
        owner.insert_resource(unidentified(regia_net::Lobbies::new(Arc::new(
            hub.member(1, "owner"),
        ))));
        guest.insert_resource(unidentified(regia_net::Lobbies::new(Arc::new(
            hub.member(2, "guest"),
        ))));
        owner.add_plugins(regia_net::LobbyPlugin);
        guest.add_plugins(regia_net::LobbyPlugin);
        let owner_list = owner.world_mut().spawn(LobbyList::default()).id();
        let guest_list = guest.world_mut().spawn(LobbyList::default()).id();
        let step = |a: &mut App, b: &mut App| {
            for _ in 0..4 {
                a.update();
                b.update();
            }
        };
        step(&mut owner, &mut guest);
        assert!(owner.world().contains_resource::<LobbyListDriver>());
        owner.world_mut().write_message(LobbyListRequest {
            list: owner_list,
            action: LobbyListAction::Create,
        });
        step(&mut owner, &mut guest);
        let created = owner.world().get::<LobbyList>(owner_list).expect("list");
        let current = created.current.as_ref().expect("the owner is in its lobby");
        assert!(current.is_owner);
        assert_eq!(current.members.len(), 1);
        // The guest refreshes and sees it, then joins through the same request a row sends.
        guest.world_mut().write_message(LobbyListRequest {
            list: guest_list,
            action: LobbyListAction::Refresh,
        });
        step(&mut owner, &mut guest);
        let seen = guest.world().get::<LobbyList>(guest_list).expect("list").clone();
        assert_eq!(seen.rows.len(), 1, "{:?}", seen.status);
        assert_eq!(seen.rows[0].players, 1);
        assert!(seen.rows[0].joinable);
        guest.world_mut().write_message(LobbyListRequest {
            list: guest_list,
            action: LobbyListAction::Join(seen.rows[0].id),
        });
        step(&mut owner, &mut guest);
        let joined = guest.world().get::<LobbyList>(guest_list).expect("list").clone();
        let lobby = joined.current.expect("the guest is in");
        assert_eq!(lobby.members.len(), 2);
        assert!(!lobby.is_owner);
        assert!(lobby.members.iter().any(|m| m.local && m.name == "guest"));
        // Ready flags travel; the owner may launch once all are ready.
        for (app, list) in [(&mut owner, owner_list), (&mut guest, guest_list)] {
            app.world_mut().write_message(LobbyListRequest {
                list,
                action: LobbyListAction::SetReady(true),
            });
        }
        step(&mut owner, &mut guest);
        let ready = owner.world().get::<LobbyList>(owner_list).expect("list").clone();
        assert!(ready.current.expect("in").members.iter().all(|m| m.ready));
        // A launch with nowhere to go reports a stable code, and leaves the state alone.
        owner.world_mut().write_message(LobbyListRequest {
            list: owner_list,
            action: LobbyListAction::Launch,
        });
        step(&mut owner, &mut guest);
        let refused = owner.world().get::<LobbyList>(owner_list).expect("list").clone();
        assert_eq!(
            refused.status,
            regia_ui::game_widgets::LobbyListStatus::Error("net_not_running".into())
        );
        // A failure is visible and leaving goes back to the list.
        guest.world_mut().write_message(LobbyListRequest {
            list: guest_list,
            action: LobbyListAction::Leave,
        });
        step(&mut owner, &mut guest);
        let left = guest.world().get::<LobbyList>(guest_list).expect("list");
        assert!(left.current.is_none());
    }

    #[cfg(feature = "net")]
    #[test]
    fn a_games_own_driver_and_requests_stay_with_the_game() {
        use std::sync::Arc;

        use regia_net::lobby::LocalLobbyHub;
        use regia_ui::game_widgets::{LobbyList, LobbyListAction, LobbyListDriver, LobbyListRequest};

        // Without lobbies, a game's own driver survives.
        let mut own = app();
        own.world_mut().spawn(LobbyList {
            manual: true,
            ..Default::default()
        });
        own.insert_resource(LobbyListDriver {
            name: "my browser".into(),
        });
        own.update();
        assert_eq!(own.world().resource::<LobbyListDriver>().name, "my browser");

        // With lobbies, a manual list's request is not ours to act on.
        let hub = LocalLobbyHub::default();
        let mut app = app();
        app.insert_resource(unidentified(regia_net::Lobbies::new(Arc::new(
            hub.member(1, "one"),
        ))));
        app.add_plugins(regia_net::LobbyPlugin);
        let manual = app
            .world_mut()
            .spawn(LobbyList {
                manual: true,
                ..Default::default()
            })
            .id();
        for _ in 0..2 {
            app.update();
        }
        app.world_mut().write_message(LobbyListRequest {
            list: manual,
            action: LobbyListAction::Create,
        });
        for _ in 0..4 {
            app.update();
        }
        assert!(app.world().resource::<regia_net::Lobbies>().current().is_none());
    }

    #[cfg(feature = "net")]
    #[test]
    fn a_failed_request_shows_its_code_and_a_periodic_refresh_says_nothing() {
        use std::sync::Arc;

        use regia_net::lobby::LocalLobbyHub;
        use regia_ui::game_widgets::{LobbyList, LobbyListAction, LobbyListRequest, LobbyListStatus};

        let hub = LocalLobbyHub::default();
        let mut app = app();
        app.insert_resource(unidentified(regia_net::Lobbies::new(Arc::new(
            hub.member(1, "one"),
        ))));
        app.add_plugins(regia_net::LobbyPlugin);
        app.world_mut()
            .resource_mut::<LobbyListBridge>()
            .refresh_every_frames = 2;
        let list = app.world_mut().spawn(LobbyList::default()).id();
        // No such lobby.
        for _ in 0..3 {
            app.update();
        }
        app.world_mut().write_message(LobbyListRequest {
            list,
            action: LobbyListAction::Join(999),
        });
        for _ in 0..3 {
            app.update();
        }
        // It stays through the periodic lists, every 2 frames here, until the player does something.
        for _ in 0..12 {
            let status = app.world().get::<LobbyList>(list).expect("list").status.clone();
            assert!(
                matches!(&status, LobbyListStatus::Error(code) if code == "lobby_not_found"),
                "{status:?}"
            );
            app.update();
        }
        // A later refresh that works clears it, and busy never shows for a periodic one.
        app.world_mut().write_message(LobbyListRequest {
            list,
            action: LobbyListAction::Refresh,
        });
        for _ in 0..3 {
            app.update();
        }
        for _ in 0..10 {
            app.update();
            let status = &app.world().get::<LobbyList>(list).expect("list").status;
            assert_eq!(*status, LobbyListStatus::Idle);
        }
    }

    #[cfg(feature = "net")]
    #[test]
    fn a_manual_list_is_left_alone_and_without_lobbies_there_is_no_driver() {
        use regia_ui::game_widgets::{LobbyList, LobbyListDriver, LobbyRow};
        let mut app = app();
        let rows = vec![LobbyRow {
            id: 9,
            name: "mine".into(),
            ..Default::default()
        }];
        let list = app
            .world_mut()
            .spawn(LobbyList {
                rows: rows.clone(),
                manual: true,
                ..Default::default()
            })
            .id();
        app.update();
        assert!(!app.world().contains_resource::<LobbyListDriver>());
        assert_eq!(app.world().get::<LobbyList>(list).expect("list").rows, rows);
    }

    /// The hub the owner's kick hook removes members through (a game's own lobby service).
    #[cfg(feature = "net")]
    #[derive(Resource)]
    struct TestHub(regia_net::lobby::LocalLobbyHub);

    #[cfg(feature = "net")]
    fn kick_through_hub(world: &mut World, member: u64) -> Result<(), String> {
        let lobby = world
            .resource::<regia_net::Lobbies>()
            .current()
            .ok_or_else(|| "not_in_lobby".to_owned())?;
        world
            .resource::<TestHub>()
            .0
            .kick(lobby, regia_net::lobby::MemberId(member));
        Ok(())
    }

    /// The lobby widgets of one client, spawned on a sized root.
    #[cfg(feature = "net")]
    struct Widgets {
        room: Entity,
        chat: Entity,
        join: Entity,
    }

    #[cfg(feature = "net")]
    fn lobby_client(hub: &regia_net::lobby::LocalLobbyHub, id: u64, name: &str) -> (App, Widgets) {
        use std::sync::Arc;

        use regia_ui::game_widgets::{JoinStatus, LobbyChat, LobbyList, LobbyRoom, LobbyRoomTeam};
        use regia_ui::prelude::*;

        let mut app = app();
        app.insert_resource(TimeUpdateStrategy::ManualDuration(
            std::time::Duration::from_millis(10),
        ));
        app.insert_resource(unidentified(regia_net::Lobbies::new(Arc::new(
            hub.member(id, name),
        ))));
        app.add_plugins(regia_net::LobbyPlugin);
        app.insert_resource(TestHub(hub.clone()));
        {
            let mut bridge = app.world_mut().resource_mut::<LobbyRoomBridge>();
            bridge.teams = vec![
                LobbyRoomTeam {
                    id: 1,
                    name: "Blue".into(),
                },
                LobbyRoomTeam {
                    id: 2,
                    name: "Red".into(),
                },
            ];
            bridge.kick = Some(kick_through_hub);
        }
        app.world_mut().resource_mut::<LobbyListBridge>().server = Some(
            regia_net::lobby::LobbyServer::Address("127.0.0.1:47000".parse().expect("addr")),
        );
        let world = app.world_mut();
        let root = world
            .spawn((
                UiRoot {
                    scale_mode: ScaleMode::ConstantPixelSize,
                    ..Default::default()
                },
                NodeStyle::new(Style {
                    size: [Dimension::Percent(100.0), Dimension::Percent(100.0)],
                    direction: regia_ui::style::FlexDirection::Column,
                    ..Default::default()
                }),
            ))
            .id();
        let size = |h: f32| {
            NodeStyle::new(Style {
                size: [Dimension::Points(640.0), Dimension::Points(h)],
                ..Default::default()
            })
        };
        let room = world.spawn((UiNode, size(220.0), LobbyRoom::default())).id();
        let chat = world.spawn((UiNode, size(160.0), LobbyChat::default())).id();
        let join = world.spawn((UiNode, size(200.0), JoinStatus::default())).id();
        let list = world.spawn((UiNode, size(160.0), LobbyList::default())).id();
        for e in [list, room, chat, join] {
            world.entity_mut(root).add_child(e);
        }
        app.update();
        (app, Widgets { room, chat, join })
    }

    #[cfg(feature = "net")]
    fn click(app: &mut App, name: &str) {
        regia_ui::agent_bridge::call(app.world_mut(), "ui.click", &serde_json::json!({ "name": name }))
            .unwrap_or_else(|e| panic!("click {name}: {e:?}"));
    }

    /// Runs every client a few frames in turn, so the shared hub's messages reach all of them.
    #[cfg(feature = "net")]
    fn step(apps: &mut [&mut App]) {
        for _ in 0..4 {
            for app in apps.iter_mut() {
                app.update();
            }
        }
    }

    /// Two clients (and a third that gets kicked) drive the lobby widgets through the in-memory
    /// hub: create, find and join, pick a team, chat, kick, ready up, start the match. Every step
    /// goes through a widget's button (`ui.click`, the way a player or an agent presses it), and
    /// every check reads a widget.
    #[cfg(feature = "net")]
    #[test]
    fn two_clients_drive_the_lobby_widgets_through_ready_up_to_match_start() {
        use regia_ui::game_widgets::{JoinStage, JoinStatus, LobbyChat, LobbyRoom};

        let hub = regia_net::lobby::LocalLobbyHub::default();
        let (mut owner, ow) = lobby_client(&hub, 1, "owner");
        let (mut guest, gw) = lobby_client(&hub, 2, "guest");
        let (mut third, tw) = lobby_client(&hub, 3, "third");
        let room = |app: &App, w: &Widgets| app.world().get::<LobbyRoom>(w.room).expect("room").clone();
        let stage = |app: &App, w: &Widgets| app.world().get::<JoinStatus>(w.join).expect("join").stage;
        step(&mut [&mut owner, &mut guest, &mut third]);
        assert_eq!(stage(&owner, &ow), JoinStage::Idle);
        assert!(room(&owner, &ow).room.is_none());

        click(&mut owner, "lobby_list.create");
        step(&mut [&mut owner, &mut guest, &mut third]);
        let r = room(&owner, &ow).room.expect("the owner is in its lobby");
        assert!(r.is_host && r.joinable && !r.can_start);
        assert_eq!(stage(&owner, &ow), JoinStage::InLobby);

        // The guest and the third find it and join through the list's row.
        for app in [&mut guest, &mut third] {
            click(app, "lobby_list.refresh");
        }
        step(&mut [&mut owner, &mut guest, &mut third]);
        for app in [&mut guest, &mut third] {
            click(app, "lobby_list.row.0");
        }
        // Every stage the guest's join status shows, frame by frame, while the join lands.
        let mut seen = vec![stage(&guest, &gw)];
        for _ in 0..8 {
            for app in [&mut owner, &mut guest, &mut third] {
                app.update();
            }
            let now = stage(&guest, &gw);
            if seen.last() != Some(&now) {
                seen.push(now);
            }
        }
        assert_eq!(
            seen,
            [JoinStage::Idle, JoinStage::JoiningLobby, JoinStage::InLobby],
            "the join status follows the row's join"
        );
        step(&mut [&mut owner, &mut guest, &mut third]);
        let r = room(&guest, &gw).room.expect("the guest is in");
        assert_eq!(r.members.len(), 3);
        assert!(!r.is_host);
        assert!(r.members.iter().any(|m| m.local && m.name == "guest"));
        assert_eq!(stage(&guest, &gw), JoinStage::InLobby);

        // A team pick travels as member data and every room shows it.
        click(&mut guest, "lobby_room.team");
        step(&mut [&mut owner, &mut guest, &mut third]);
        let seen = room(&owner, &ow).room.expect("in");
        let g = seen.members.iter().find(|m| m.name == "guest").expect("guest");
        assert_eq!(g.team, Some(1), "no team yet: the first one");

        // Chat goes over the lobby's channel to everyone, sender included.
        owner
            .world_mut()
            .query::<&mut regia_ui::TextInput>()
            .iter_mut(owner.world_mut())
            .for_each(|mut t| t.set_text("gl hf"));
        click(&mut owner, "lobby_chat.send");
        step(&mut [&mut owner, &mut guest, &mut third]);
        for (app, w, local) in [(&guest, &gw, false), (&owner, &ow, true)] {
            let chat = app.world().get::<LobbyChat>(w.chat).expect("chat");
            assert_eq!(chat.lines.len(), 1, "{:?}", chat.lines);
            assert_eq!(chat.lines[0].from, "owner");
            assert_eq!(chat.lines[0].text, "gl hf");
            assert_eq!(chat.lines[0].local, local);
        }

        // The host kicks the third player: the third is out and its join status says why.
        let third_index = room(&owner, &ow)
            .room
            .expect("in")
            .members
            .iter()
            .position(|m| m.name == "third")
            .expect("third");
        click(&mut owner, &format!("lobby_room.kick.{third_index}"));
        step(&mut [&mut owner, &mut guest, &mut third]);
        assert_eq!(room(&owner, &ow).room.expect("in").members.len(), 2);
        assert!(room(&third, &tw).room.is_none());
        assert_eq!(stage(&third, &tw), JoinStage::Failed);
        let failure = third
            .world()
            .get::<JoinStatus>(tw.join)
            .expect("join")
            .failure
            .clone();
        assert_eq!(failure.expect("why").code, "kicked");
        // Back clears the failure screen.
        click(&mut third, "join_status.back");
        step(&mut [&mut third]);
        assert_eq!(stage(&third, &tw), JoinStage::Idle);

        // A guest cannot kick: the button is not there, and the request is refused.
        assert!(!room(&guest, &gw).room.expect("in").is_host);

        // Ready up: start opens only once everyone is ready.
        click(&mut owner, "lobby_room.ready");
        step(&mut [&mut owner, &mut guest]);
        assert!(!room(&owner, &ow).room.expect("in").can_start);
        click(&mut guest, "lobby_room.ready");
        step(&mut [&mut owner, &mut guest]);
        let r = room(&owner, &ow).room.expect("in");
        assert!(r.members.iter().all(|m| m.ready), "{:?}", r.members);
        assert!(r.can_start);

        // Start: both rooms see the match start; the guest's join status moves on.
        click(&mut owner, "lobby_room.start");
        step(&mut [&mut owner, &mut guest]);
        for (app, w) in [(&owner, &ow), (&guest, &gw)] {
            let r = room(app, w);
            assert!(r.room.as_ref().expect("in").started, "{:?}", r.status);
            assert_eq!(stage(app, w), JoinStage::Starting);
        }
        assert_eq!(
            guest
                .world()
                .resource::<regia_net::Lobbies>()
                .snapshot()
                .and_then(|s| s.server),
            Some(regia_net::lobby::LobbyServer::Address(
                "127.0.0.1:47000".parse().expect("addr")
            ))
        );
    }

    /// Without a kick hook the host's kick reports a stable code, and a manual room's request is
    /// the game's.
    #[cfg(feature = "net")]
    #[test]
    fn a_kick_without_a_hook_says_kick_unsupported() {
        use regia_ui::game_widgets::{LobbyListStatus, LobbyRoom, LobbyRoomAction, LobbyRoomRequest};

        let hub = regia_net::lobby::LocalLobbyHub::default();
        let (mut owner, ow) = lobby_client(&hub, 1, "owner");
        let (mut guest, _gw) = lobby_client(&hub, 2, "guest");
        owner.world_mut().resource_mut::<LobbyRoomBridge>().kick = None;
        click(&mut owner, "lobby_list.create");
        step(&mut [&mut owner, &mut guest]);
        click(&mut guest, "lobby_list.refresh");
        step(&mut [&mut owner, &mut guest]);
        click(&mut guest, "lobby_list.row.0");
        step(&mut [&mut owner, &mut guest]);
        owner.world_mut().write_message(LobbyRoomRequest {
            room: ow.room,
            action: LobbyRoomAction::Kick(2),
        });
        step(&mut [&mut owner, &mut guest]);
        let r = owner.world().get::<LobbyRoom>(ow.room).expect("room");
        assert_eq!(r.status, LobbyListStatus::Error("kick_unsupported".into()));
        assert_eq!(r.room.as_ref().expect("in").members.len(), 2);
    }

    /// A content handshake refusal reaches the join status with every item that differs.
    #[cfg(feature = "net")]
    #[test]
    fn a_session_content_refusal_shows_on_the_join_status() {
        use regia_net::session::lifecycle::ClientSessionState;
        use regia_ui::game_widgets::{JoinStage, JoinStatus};

        let hub = regia_net::lobby::LocalLobbyHub::default();
        let (mut app, w) = lobby_client(&hub, 1, "solo");
        let (seen, end) = refusal_through_session(&mut app, w.join);
        assert!(
            seen.contains(&JoinStage::Connecting) || seen.contains(&JoinStage::Handshaking),
            "{seen:?}"
        );
        assert!(matches!(end, ClientSessionState::Disconnected(Some(_))));
        let join = app.world().get::<JoinStatus>(w.join).expect("join");
        assert_eq!(join.stage, JoinStage::Failed);
        let failure = join.failure.as_ref().expect("why");
        assert_eq!(failure.code, "content_mismatch");
        assert!(!failure.items.is_empty(), "{failure:?}");
    }

    /// Connects a client whose `maps` pack differs from the server's over a loopback socket, both
    /// on manual clocks, and runs the app until the join status shows the refusal. Returns every
    /// stage the widget showed and the client's last state.
    #[cfg(feature = "net")]
    fn refusal_through_session(
        app: &mut App,
        join: Entity,
    ) -> (
        Vec<regia_ui::game_widgets::JoinStage>,
        regia_net::session::ClientSessionState,
    ) {
        use regia_net::session::{
            ConnectOptions, ContentManifest, HostOptions, ManifestAsset, NetSession, SessionSettings,
        };
        use regia_ui::game_widgets::{JoinStage, JoinStatus};

        let manifest = |hash: u64| {
            let assets = [ManifestAsset {
                id: "levels/arena.level.ron".into(),
                kind: "level".into(),
                content_hash: hash,
            }];
            ContentManifest::build("0.5.0", "1.0.0", 1, 0xabc, &[("maps", &assets)])
        };
        let net = regia_net::LoopbackNet::new();
        let saddr: std::net::SocketAddr = "127.0.0.1:7791".parse().expect("addr");
        let mut server = NetSession::new(SessionSettings::default(), manifest(1));
        server.set_manual_clock(0);
        server
            .host_on(
                net.bind(saddr).expect("bind"),
                HostOptions {
                    level: "levels/arena.level.ron".into(),
                    ..HostOptions::default()
                },
                true,
            )
            .expect("host");
        let mut client = NetSession::new(SessionSettings::default(), manifest(2));
        client.set_manual_clock(0);
        client
            .connect_on(
                net.bind("127.0.0.1:0".parse().expect("addr")).expect("bind"),
                saddr,
                ConnectOptions::default(),
            )
            .expect("connect");
        app.insert_resource(client);
        let mut seen = Vec::new();
        for _ in 0..300 {
            server.advance_manual_clock(16);
            server.update();
            {
                let mut c = app.world_mut().resource_mut::<NetSession>();
                c.advance_manual_clock(16);
                c.update();
            }
            app.update();
            let stage = app.world().get::<JoinStatus>(join).expect("join").stage;
            if seen.last() != Some(&stage) {
                seen.push(stage);
            }
            if stage == JoinStage::Failed {
                break;
            }
        }
        let end = app.world().resource::<NetSession>().state();
        (seen, end)
    }

    /// A direct connect (no `Lobbies`): the join status follows the session client alone.
    #[cfg(feature = "net")]
    #[test]
    fn without_lobbies_the_join_status_follows_a_direct_connect() {
        use regia_ui::game_widgets::{JoinStage, JoinStatus};
        use regia_ui::prelude::*;

        let mut app = app();
        app.insert_resource(TimeUpdateStrategy::ManualDuration(
            std::time::Duration::from_millis(10),
        ));
        let root = app.world_mut().spawn(UiRoot::default()).id();
        let join = app.world_mut().spawn((UiNode, JoinStatus::default())).id();
        app.world_mut().entity_mut(root).add_child(join);
        app.update();
        assert!(!app.world().contains_resource::<regia_net::Lobbies>());
        assert_eq!(
            app.world().get::<JoinStatus>(join).expect("join").stage,
            JoinStage::Idle
        );
        let (seen, _) = refusal_through_session(&mut app, join);
        assert!(
            seen.contains(&JoinStage::Connecting) || seen.contains(&JoinStage::Handshaking),
            "{seen:?}"
        );
        assert_eq!(seen.last(), Some(&JoinStage::Failed));
        let failure = app
            .world()
            .get::<JoinStatus>(join)
            .expect("join")
            .failure
            .clone()
            .expect("why");
        assert_eq!(failure.code, "content_mismatch");
        assert_eq!(failure.items[0].item, "pack:maps");
    }
}
