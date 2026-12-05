// SPDX-License-Identifier: MPL-2.0
//! The lobby widgets (ADR-10308) end to end through the UI plugin: the lobby room, the lobby chat
//! and the join status. Each test lays the widget out for real, reads what it draws, and drives it
//! with gamepad (and keyboard) events through the focus system, checking the requests its buttons
//! send. No GPU and no golden image.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Duration;

use regia_app::prelude::*;
use regia_platform::{ButtonState, GamepadButton, GamepadButtonChanged, KeyboardInput};
use regia_ui::BackgroundKind;
use regia_ui::focus::FocusState;
use regia_ui::game_widgets::*;
use regia_ui::prelude::*;

fn ui_app() -> App {
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, UiPlugin::code_only()));
    app.add_message::<regia_platform::WindowResized>()
        .add_message::<regia_platform::WindowScaleFactorChanged>()
        .add_message::<regia_platform::CursorMoved>()
        .add_message::<regia_platform::MouseButtonInput>()
        .add_message::<regia_platform::TouchInput>()
        .add_message::<regia_platform::MouseWheel>()
        .add_message::<regia_platform::KeyboardInput>()
        .add_message::<regia_platform::ImeEvent>();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(10)));
    app.init_resource::<Seen>().add_systems(Update, keep_requests);
    app.update();
    app
}

/// Every request the widgets sent. Messages live two frames, so a system keeps them for the test.
#[derive(Resource, Default)]
struct Seen {
    room: Vec<LobbyRoomRequest>,
    chat: Vec<LobbyChatRequest>,
    join: Vec<JoinStatusRequest>,
}

fn keep_requests(
    mut seen: ResMut<Seen>,
    mut room: MessageReader<LobbyRoomRequest>,
    mut chat: MessageReader<LobbyChatRequest>,
    mut join: MessageReader<JoinStatusRequest>,
) {
    seen.room.extend(room.read().copied());
    seen.chat.extend(chat.read().cloned());
    seen.join.extend(join.read().copied());
}

fn root(app: &mut App) -> Entity {
    app.world_mut()
        .spawn((
            UiRoot {
                scale_mode: ScaleMode::ConstantPixelSize,
                ..Default::default()
            },
            NodeStyle::new(Style {
                size: [Dimension::Percent(100.0), Dimension::Percent(100.0)],
                ..Default::default()
            }),
        ))
        .id()
}

fn sized(app: &mut App, w: f32, h: f32, bundle: impl Bundle) -> Entity {
    let parent = root(app);
    let node = app
        .world_mut()
        .spawn((
            UiNode,
            NodeStyle::new(Style {
                position: PositionType::Absolute,
                inset: Edges {
                    left: Dimension::Points(0.0),
                    top: Dimension::Points(0.0),
                    ..Edges::default()
                },
                size: [Dimension::Points(w), Dimension::Points(h)],
                ..Default::default()
            }),
            bundle,
        ))
        .id();
    app.world_mut().entity_mut(parent).add_child(node);
    node
}

fn frames(app: &mut App, n: usize) {
    for _ in 0..n {
        app.update();
    }
}

fn shown(app: &App, node: Entity) -> bool {
    let world = app.world();
    let mut at = Some(node);
    while let Some(e) = at {
        if world
            .get::<NodeStyle>(e)
            .is_some_and(|s| s.0.display == Display::None)
        {
            return false;
        }
        at = world.get::<ChildOf>(e).map(ChildOf::parent);
    }
    true
}

fn texts_under(app: &App, node: Entity, out: &mut Vec<String>) {
    let world = app.world();
    if world
        .get::<NodeStyle>(node)
        .is_some_and(|s| s.0.display == Display::None)
    {
        return;
    }
    if let Some(text) = world.get::<Text>(node) {
        let s: String = text
            .spans
            .iter()
            .filter_map(|span| match &span.content {
                regia_ui::text::TextContent::Lit(s) => Some(s.as_str()),
                _ => None,
            })
            .collect();
        if !s.is_empty() {
            out.push(s);
        }
    }
    if let Some(children) = world.get::<Children>(node) {
        for child in children.iter() {
            texts_under(app, child, out);
        }
    }
}

fn texts(app: &App, node: Entity) -> Vec<String> {
    let mut out = Vec::new();
    texts_under(app, node, &mut out);
    out
}

fn named(app: &mut App, name: &str) -> Entity {
    let world = app.world_mut();
    world
        .query::<(Entity, &regia_ui::NodeName)>()
        .iter(world)
        .find(|(_, n)| n.0 == name)
        .map(|(e, _)| e)
        .unwrap_or_else(|| panic!("no node {name}"))
}

fn rect(app: &App, node: Entity) -> [f32; 4] {
    app.world().get::<ComputedNode>(node).expect("laid out").rect
}

fn rect_of(app: &mut App, name: &str) -> [f32; 4] {
    let node = named(app, name);
    rect(app, node)
}

fn focused(app: &App) -> Option<Entity> {
    app.world().resource::<FocusState>().focused
}

/// One gamepad button press and release, a frame each, the way a pad delivers it.
fn pad(app: &mut App, button: GamepadButton) {
    for state in [ButtonState::Pressed, ButtonState::Released] {
        app.world_mut().write_message(GamepadButtonChanged {
            device: 1,
            button,
            state,
            value: if state == ButtonState::Pressed { 1.0 } else { 0.0 },
        });
        app.update();
    }
}

fn key(app: &mut App, name: &str) {
    for state in [ButtonState::Pressed, ButtonState::Released] {
        app.world_mut().write_message(KeyboardInput {
            window: Entity::PLACEHOLDER,
            physical_key: name.to_owned(),
            logical_key: name.to_owned(),
            state,
            repeat: false,
            timestamp: Default::default(),
        });
    }
    app.update();
}

fn type_text(app: &mut App, text: &str) {
    for c in text.chars() {
        let name = if c == ' ' {
            "Space".to_owned()
        } else {
            c.to_string()
        };
        for state in [ButtonState::Pressed, ButtonState::Released] {
            app.world_mut().write_message(KeyboardInput {
                window: Entity::PLACEHOLDER,
                physical_key: name.clone(),
                logical_key: name.clone(),
                state,
                repeat: false,
                timestamp: Default::default(),
            });
        }
    }
    app.update();
}

fn take_room(app: &mut App) -> Vec<LobbyRoomAction> {
    std::mem::take(&mut app.world_mut().resource_mut::<Seen>().room)
        .into_iter()
        .map(|r| r.action)
        .collect()
}

// ---- Lobby room ---------------------------------------------------------------------------------

fn teams() -> Vec<LobbyRoomTeam> {
    vec![
        LobbyRoomTeam {
            id: 1,
            name: "Blue".into(),
        },
        LobbyRoomTeam {
            id: 2,
            name: "Red".into(),
        },
    ]
}

fn room_state(is_host: bool) -> LobbyRoomState {
    LobbyRoomState {
        id: 7,
        name: "Friday".into(),
        detail: "arena".into(),
        max_players: 4,
        members: vec![
            LobbyRoomMember {
                id: 1,
                name: "Ann".into(),
                team: Some(1),
                ready: true,
                host: true,
                local: is_host,
            },
            LobbyRoomMember {
                id: 2,
                name: "Bo".into(),
                team: Some(2),
                ready: false,
                host: false,
                local: !is_host,
            },
            LobbyRoomMember {
                id: 3,
                name: String::new(),
                team: None,
                ready: false,
                host: false,
                local: false,
            },
        ],
        is_host,
        can_start: false,
        joinable: true,
        started: false,
    }
}

fn room(app: &mut App, is_host: bool) -> Entity {
    sized(
        app,
        640.0,
        360.0,
        LobbyRoom {
            room: Some(room_state(is_host)),
            teams: teams(),
            manual: true,
            ..LobbyRoom::default()
        },
    )
}

#[test]
fn the_room_draws_players_teams_and_ready_flags_and_the_host_gets_its_controls() {
    let mut app = ui_app();
    let r = room(&mut app, true);
    frames(&mut app, 3);
    assert_eq!(
        texts(&app, r),
        [
            "Friday  3/4  arena",
            "Ann",
            "Blue",
            "host  ready",
            "Bo",
            "Red",
            "not ready",
            "Kick",
            "Player 3",
            "-",
            "not ready",
            "Kick",
            "Not ready",
            "Switch team",
            "Close lobby",
            "Start match",
            "Leave",
        ]
    );
    // The host cannot kick itself, and start waits for everyone to be ready.
    let own_kick = named(&mut app, "lobby_room.kick.0");
    assert!(!shown(&app, own_kick));
    let start = named(&mut app, "lobby_room.start");
    assert!(app.world().get::<Disabled>(start).is_some());
    // Layout: players above the button row, each kick at the end of its player's row.
    let member = rect_of(&mut app, "lobby_room.member.2");
    let buttons = rect_of(&mut app, "lobby_room.buttons");
    assert!(member[1] + member[3] <= buttons[1], "{member:?} {buttons:?}");
    let kick = rect_of(&mut app, "lobby_room.kick.1");
    let row = rect_of(&mut app, "lobby_room.member.1");
    assert!(kick[0] > row[0] + row[2] * 0.5, "{kick:?} {row:?}");
    // Everyone ready: start opens up.
    app.world_mut()
        .get_mut::<LobbyRoom>(r)
        .unwrap()
        .room
        .as_mut()
        .unwrap()
        .can_start = true;
    frames(&mut app, 2);
    assert!(app.world().get::<Disabled>(start).is_none());
}

#[test]
fn a_guest_sees_no_host_controls_and_no_kick_buttons() {
    let mut app = ui_app();
    let r = room(&mut app, false);
    frames(&mut app, 3);
    let drawn = texts(&app, r);
    assert!(
        !drawn
            .iter()
            .any(|t| t == "Kick" || t == "Start match" || t == "Close lobby"),
        "{drawn:?}"
    );
    assert!(
        drawn.iter().any(|t| t == "Ready"),
        "the guest is not ready yet: {drawn:?}"
    );
    // Out of the lobby: just the line that says so.
    app.world_mut().get_mut::<LobbyRoom>(r).unwrap().room = None;
    frames(&mut app, 2);
    assert_eq!(texts(&app, r), ["Not in a lobby"]);
}

#[test]
fn a_gamepad_reaches_every_room_button_and_south_sends_its_request() {
    let mut app = ui_app();
    room(&mut app, true);
    frames(&mut app, 3);
    let ready = named(&mut app, "lobby_room.ready");
    let team = named(&mut app, "lobby_room.team");
    let lock = named(&mut app, "lobby_room.lock");
    // The first press lands on the ready button.
    pad(&mut app, GamepadButton::DPadRight);
    assert_eq!(focused(&app), Some(ready));
    pad(&mut app, GamepadButton::South);
    frames(&mut app, 2);
    assert_eq!(
        take_room(&mut app),
        [LobbyRoomAction::SetReady(false)],
        "Ann is ready: South un-readies"
    );
    // Right walks the button row.
    pad(&mut app, GamepadButton::DPadRight);
    assert_eq!(focused(&app), Some(team));
    pad(&mut app, GamepadButton::South);
    frames(&mut app, 2);
    assert_eq!(take_room(&mut app), [LobbyRoomAction::SetTeam(2)], "Blue to Red");
    pad(&mut app, GamepadButton::DPadRight);
    assert_eq!(focused(&app), Some(lock));
    pad(&mut app, GamepadButton::South);
    frames(&mut app, 2);
    assert_eq!(take_room(&mut app), [LobbyRoomAction::SetJoinable(false)]);
    // Up from the buttons reaches the last player's kick button, then the one above it.
    pad(&mut app, GamepadButton::DPadUp);
    assert_eq!(focused(&app), Some(named(&mut app, "lobby_room.kick.2")));
    pad(&mut app, GamepadButton::DPadUp);
    assert_eq!(focused(&app), Some(named(&mut app, "lobby_room.kick.1")));
    pad(&mut app, GamepadButton::South);
    frames(&mut app, 2);
    assert_eq!(take_room(&mut app), [LobbyRoomAction::Kick(2)]);
    // The disabled start button takes no press.
    let start = named(&mut app, "lobby_room.start");
    app.world_mut().resource_mut::<FocusState>().focused = Some(start);
    pad(&mut app, GamepadButton::South);
    frames(&mut app, 2);
    assert!(take_room(&mut app).is_empty());
}

#[test]
fn the_team_button_cycles_and_hides_without_teams() {
    let mut app = ui_app();
    let r = room(&mut app, false);
    frames(&mut app, 3);
    // Bo is on Red, the last team: next is Blue.
    let w = app.world().get::<LobbyRoom>(r).unwrap();
    assert_eq!(w.next_team(), Some(1));
    let team = named(&mut app, "lobby_room.team");
    regia_ui::agent_bridge::call(
        app.world_mut(),
        "ui.click",
        &serde_json::json!({"name": "lobby_room.team"}),
    )
    .expect("click");
    frames(&mut app, 3);
    assert_eq!(take_room(&mut app), [LobbyRoomAction::SetTeam(1)]);
    app.world_mut().get_mut::<LobbyRoom>(r).unwrap().teams.clear();
    frames(&mut app, 2);
    assert!(!shown(&app, team));
    assert!(!texts(&app, r).iter().any(|t| t == "Blue" || t == "Red"));
}

#[test]
fn a_started_match_says_so_and_locks_the_ready_and_team_buttons() {
    let mut app = ui_app();
    let r = room(&mut app, true);
    frames(&mut app, 3);
    {
        let mut w = app.world_mut().get_mut::<LobbyRoom>(r).unwrap();
        let s = w.room.as_mut().unwrap();
        s.started = true;
        s.can_start = true;
    }
    frames(&mut app, 2);
    assert_eq!(texts(&app, r)[1], "Match starting");
    for name in ["lobby_room.ready", "lobby_room.team", "lobby_room.start"] {
        let b = named(&mut app, name);
        assert!(app.world().get::<Disabled>(b).is_some(), "{name}");
    }
    // An error code wins the status line.
    app.world_mut().get_mut::<LobbyRoom>(r).unwrap().status =
        LobbyListStatus::Error("kick_unsupported".into());
    frames(&mut app, 2);
    assert_eq!(texts(&app, r)[1], "kick_unsupported");
}

// ---- Lobby chat ---------------------------------------------------------------------------------

fn chat_lines() -> Vec<LobbyChatLine> {
    vec![
        LobbyChatLine {
            text: "Bo joined".into(),
            system: true,
            ..Default::default()
        },
        LobbyChatLine {
            from: "Ann".into(),
            text: "hi".into(),
            local: true,
            system: false,
        },
        LobbyChatLine {
            from: "loc:menu-start".into(),
            text: "loc:menu-start".into(),
            local: false,
            system: false,
        },
    ]
}

fn chat(app: &mut App) -> Entity {
    sized(
        app,
        400.0,
        300.0,
        LobbyChat {
            lines: chat_lines(),
            manual: true,
            ..LobbyChat::default()
        },
    )
}

#[test]
fn the_chat_draws_its_lines_literally_and_keeps_the_last_ones() {
    let mut app = ui_app();
    let c = chat(&mut app);
    frames(&mut app, 3);
    assert_eq!(
        texts(&app, c),
        [
            "Bo joined",
            "Ann: hi",
            "loc:menu-start: loc:menu-start",
            "Say something",
            "Send"
        ]
    );
    // The field sits under the lines, the send button beside it.
    let lines = rect_of(&mut app, "lobby_chat.lines");
    let input = rect_of(&mut app, "lobby_chat.input");
    let send = rect_of(&mut app, "lobby_chat.send");
    assert!(lines[1] + lines[3] <= input[1] + 0.5, "{lines:?} {input:?}");
    assert!(send[0] >= input[0] + input[2] - 0.5, "{send:?} {input:?}");
    {
        let mut w = app.world_mut().get_mut::<LobbyChat>(c).unwrap();
        w.max_lines = 2;
        w.lines.push(LobbyChatLine {
            from: "Bo".into(),
            text: "go".into(),
            ..Default::default()
        });
    }
    frames(&mut app, 2);
    assert_eq!(
        texts(&app, c),
        [
            "loc:menu-start: loc:menu-start",
            "Bo: go",
            "Say something",
            "Send"
        ]
    );
}

#[test]
fn enter_in_the_field_or_the_send_button_sends_the_trimmed_text_and_clears_it() {
    let mut app = ui_app();
    let c = chat(&mut app);
    frames(&mut app, 3);
    let input = named(&mut app, "lobby_chat.input");
    app.world_mut().resource_mut::<FocusState>().focused = Some(input);
    frames(&mut app, 1);
    type_text(&mut app, " gg ");
    key(&mut app, "Enter");
    frames(&mut app, 2);
    let sent = std::mem::take(&mut app.world_mut().resource_mut::<Seen>().chat);
    assert_eq!(
        sent,
        [LobbyChatRequest {
            chat: c,
            text: "gg".into()
        }]
    );
    assert_eq!(app.world().get::<TextInput>(input).unwrap().text, "");
    // An empty field sends nothing; a gamepad reaches the send button from the field.
    key(&mut app, "Enter");
    frames(&mut app, 2);
    assert!(app.world().resource::<Seen>().chat.is_empty());
    app.world_mut()
        .get_mut::<TextInput>(input)
        .unwrap()
        .set_text("again");
    pad(&mut app, GamepadButton::DPadRight);
    assert_eq!(focused(&app), Some(named(&mut app, "lobby_chat.send")));
    pad(&mut app, GamepadButton::South);
    frames(&mut app, 2);
    let sent = std::mem::take(&mut app.world_mut().resource_mut::<Seen>().chat);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].text, "again");
}

#[test]
fn without_a_chat_channel_the_widget_says_so_and_sends_nothing() {
    let mut app = ui_app();
    let c = chat(&mut app);
    app.world_mut().get_mut::<LobbyChat>(c).unwrap().enabled = false;
    frames(&mut app, 3);
    let drawn = texts(&app, c);
    assert_eq!(drawn.last().map(String::as_str), Some("Chat is not available"));
    assert!(!drawn.iter().any(|t| t == "Send"));
    let input = named(&mut app, "lobby_chat.input");
    assert!(!shown(&app, input));
    app.world_mut()
        .get_mut::<TextInput>(input)
        .unwrap()
        .set_text("hello");
    let _ = regia_ui::agent_bridge::call(
        app.world_mut(),
        "ui.click",
        &serde_json::json!({"name": "lobby_chat.send"}),
    );
    frames(&mut app, 3);
    assert!(app.world().resource::<Seen>().chat.is_empty());
    // A send error shows its code.
    {
        let mut w = app.world_mut().get_mut::<LobbyChat>(c).unwrap();
        w.enabled = true;
        w.error = Some("chat_invalid".into());
    }
    frames(&mut app, 2);
    assert!(texts(&app, c).iter().any(|t| t == "chat_invalid"));
}

// ---- Join status --------------------------------------------------------------------------------

fn join(app: &mut App, stage: JoinStage) -> Entity {
    sized(
        app,
        480.0,
        360.0,
        JoinStatus {
            stage,
            target: "Friday".into(),
            manual: true,
            ..JoinStatus::default()
        },
    )
}

/// The content refusal a session server sends (`DisconnectReason::ContentMismatch`): one
/// `item: status` per line, here with the side line an older release gets (ADR-7985).
const CONTENT_DETAIL: &str = "pack:maps: different\nmod:boats: missing on client\nmod:hats: different (client 1.0, server 1.2)\nupdate the game (client_older)";

#[test]
fn every_stage_has_its_title_and_step_and_idle_or_in_game_draws_nothing() {
    let mut app = ui_app();
    let j = join(&mut app, JoinStage::Idle);
    frames(&mut app, 3);
    assert!(texts(&app, j).is_empty());
    let labels = JoinStatusLabels::default();
    for stage in JoinStage::ALL {
        app.world_mut().get_mut::<JoinStatus>(j).unwrap().stage = stage;
        frames(&mut app, 2);
        let drawn = texts(&app, j);
        match stage.step() {
            Some(step) => {
                assert_eq!(drawn, [labels.stage(stage), "Friday", "Cancel"], "{stage:?}");
                assert!(step <= JoinStage::STEPS);
            }
            None if stage == JoinStage::Failed => assert_eq!(drawn[0], "Could not join"),
            None => assert!(drawn.is_empty(), "{stage:?}: {drawn:?}"),
        }
    }
    // The step pips light up to the current step.
    app.world_mut().get_mut::<JoinStatus>(j).unwrap().stage = JoinStage::Handshaking;
    frames(&mut app, 2);
    let colors = app
        .world()
        .resource::<regia_ui::theme::UiThemes>()
        .current()
        .colors
        .clone();
    let pip = |app: &mut App, i: usize| {
        let n = named(app, &format!("join_status.step.{i}"));
        app.world().get::<Background>(n).unwrap().kind.clone()
    };
    assert_eq!(pip(&mut app, 0), BackgroundKind::Color(colors.primary));
    assert_eq!(pip(&mut app, 3), BackgroundKind::Color(colors.text));
    assert_eq!(pip(&mut app, 5), BackgroundKind::Color(colors.border));
}

#[test]
fn a_content_refusal_lists_every_item_that_differs() {
    let failure = JoinFailure::from_refusal("content_mismatch", CONTENT_DETAIL);
    assert_eq!(failure.side.as_deref(), Some("client_older"));
    assert_eq!(failure.message, "update the game (client_older)");
    assert_eq!(
        failure.items,
        [
            JoinMismatchItem {
                item: "pack:maps".into(),
                status: "different".into()
            },
            JoinMismatchItem {
                item: "mod:boats".into(),
                status: "missing on client".into()
            },
            JoinMismatchItem {
                item: "mod:hats".into(),
                status: "different (client 1.0, server 1.2)".into()
            },
        ]
    );
    // The same release: the item list alone.
    let same = JoinFailure::from_refusal("content_mismatch", "pack:maps: missing on server");
    assert_eq!(same.side, None);
    assert!(same.message.is_empty());
    assert_eq!(same.items.len(), 1);
    // Any other refusal keeps its detail as the message.
    let version = JoinFailure::from_refusal(
        "version_mismatch",
        "the server runs 1.2, you have 1.0: update the game (client_older)",
    );
    assert_eq!(version.side.as_deref(), Some("client_older"));
    assert!(version.items.is_empty());
    // At most 32 items, the refusal's own cap.
    let many: String = (0..40).map(|i| format!("pack:p{i}: different\n")).collect();
    assert_eq!(
        JoinFailure::from_refusal("content_mismatch", &many).items.len(),
        MAX_MISMATCH
    );
}

const MAX_MISMATCH: usize = regia_ui::game_widgets::join_status::MAX_MISMATCH_ITEMS;

#[test]
fn the_failure_screen_shows_the_mismatch_and_a_gamepad_picks_retry_or_back() {
    let mut app = ui_app();
    let j = join(&mut app, JoinStage::Connecting);
    frames(&mut app, 3);
    {
        let mut w = app.world_mut().get_mut::<JoinStatus>(j).unwrap();
        w.stage = JoinStage::Failed;
        w.failure = Some(JoinFailure::from_refusal("content_mismatch", CONTENT_DETAIL));
    }
    frames(&mut app, 2);
    assert_eq!(
        texts(&app, j),
        [
            "Your game content does not match the server's",
            "content_mismatch (client_older)",
            "update the game (client_older)",
            "What differs",
            "pack:maps",
            "different",
            "mod:boats",
            "missing on client",
            "mod:hats",
            "different (client 1.0, server 1.2)",
            "Retry",
            "Back",
        ]
    );
    let retry = named(&mut app, "join_status.retry");
    let back = named(&mut app, "join_status.back");
    // The items sit above the buttons.
    let items = rect_of(&mut app, "join_status.items");
    assert!(items[1] + items[3] <= rect(&app, retry)[1] + 0.5);
    pad(&mut app, GamepadButton::DPadDown);
    assert_eq!(focused(&app), Some(retry), "the first press lands on retry");
    pad(&mut app, GamepadButton::DPadRight);
    assert_eq!(focused(&app), Some(back));
    pad(&mut app, GamepadButton::South);
    pad(&mut app, GamepadButton::DPadLeft);
    pad(&mut app, GamepadButton::South);
    frames(&mut app, 2);
    let got: Vec<JoinStatusAction> = std::mem::take(&mut app.world_mut().resource_mut::<Seen>().join)
        .into_iter()
        .map(|r| r.action)
        .collect();
    assert_eq!(got, [JoinStatusAction::Back, JoinStatusAction::Retry]);
    // A version refusal gets its own title.
    app.world_mut().get_mut::<JoinStatus>(j).unwrap().failure = Some(JoinFailure::from_refusal(
        "protocol_mismatch",
        "protocol hash 1 vs 2",
    ));
    frames(&mut app, 2);
    assert_eq!(texts(&app, j)[0], "Your game version does not match the server's");
}

#[test]
fn a_join_underway_is_cancelled_from_the_gamepad() {
    let mut app = ui_app();
    let j = join(&mut app, JoinStage::Loading);
    frames(&mut app, 3);
    pad(&mut app, GamepadButton::DPadDown);
    assert_eq!(focused(&app), Some(named(&mut app, "join_status.cancel")));
    pad(&mut app, GamepadButton::South);
    frames(&mut app, 2);
    let got = std::mem::take(&mut app.world_mut().resource_mut::<Seen>().join);
    assert_eq!(
        got,
        [JoinStatusRequest {
            widget: j,
            action: JoinStatusAction::Cancel
        }]
    );
}

// ---- Localization -------------------------------------------------------------------------------

fn ftl_keys() -> Vec<String> {
    LOBBY_WIDGETS_FTL
        .lines()
        .filter(|l| !l.starts_with('#') && l.contains(" = "))
        .filter_map(|l| l.split_once(" = ").map(|(k, _)| k.trim().to_owned()))
        .collect()
}

fn loc_keys(words: &[&String]) -> Vec<String> {
    words
        .iter()
        .map(|w| {
            w.strip_prefix("loc:")
                .unwrap_or_else(|| panic!("{w} is not a localization key"))
                .to_owned()
        })
        .collect()
}

#[test]
fn every_localized_label_has_a_default_string() {
    let room = LobbyRoomLabels::localized();
    let chat = LobbyChatLabels::localized();
    let join = JoinStatusLabels::localized();
    let mut words = vec![
        &room.not_in_lobby,
        &room.ready,
        &room.unready,
        &room.switch_team,
        &room.start,
        &room.lock,
        &room.unlock,
        &room.leave,
        &room.kick,
        &room.member_ready,
        &room.member_not_ready,
        &room.member_host,
        &room.no_team,
        &room.started,
        &room.locked,
        &chat.placeholder,
        &chat.send,
        &chat.unavailable,
        &join.content_mismatch,
        &join.version_mismatch,
        &join.failed,
        &join.items_heading,
        &join.cancel,
        &join.retry,
        &join.back,
    ];
    words.extend(join.stages.iter());
    let have = ftl_keys();
    for key in loc_keys(&words) {
        assert!(have.contains(&key), "{key} missing from LOBBY_WIDGETS_FTL");
    }
    // The file parses as Fluent with no junk, and no key is listed twice.
    let resource = fluent_syntax::parser::parse(LOBBY_WIDGETS_FTL).expect("valid Fluent");
    let messages = resource
        .body
        .iter()
        .filter(|e| matches!(e, fluent_syntax::ast::Entry::Message(_)))
        .count();
    assert_eq!(messages, have.len());
    assert!(
        !resource
            .body
            .iter()
            .any(|e| matches!(e, fluent_syntax::ast::Entry::Junk { .. })),
        "junk in LOBBY_WIDGETS_FTL"
    );
    let mut sorted = have.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted.len(), have.len());
}

#[test]
fn a_localized_room_draws_its_words_by_key() {
    let mut app = ui_app();
    let r = sized(
        &mut app,
        640.0,
        360.0,
        LobbyRoom {
            room: Some(room_state(true)),
            labels: LobbyRoomLabels::localized(),
            manual: true,
            ..LobbyRoom::default()
        },
    );
    frames(&mut app, 3);
    let leave = named(&mut app, "lobby_room.leave");
    let world = app.world();
    let label = world.get::<Children>(leave).unwrap().iter().next().unwrap();
    let text = world.get::<Text>(label).unwrap();
    assert!(matches!(
        &text.spans[0].content,
        regia_ui::text::TextContent::Loc { key, .. } if key == "lobby-room-leave"
    ));
    // Player names are never read as keys.
    assert!(texts(&app, r).iter().any(|t| t == "Ann"));
}
