// SPDX-License-Identifier: MPL-2.0
//! The lobby widgets (ADR-10308) through the agent protocol, headless on lavapipe: a lobby room, a
//! lobby chat and a join status showing a content handshake refusal are read back with
//! `ui.lobby_room`, `ui.lobby_chat` and `ui.lobby_join`, and captured with `seeing.screenshot`
//! (`target: "ui"`). No golden image: the capture must show each widget's panel where layout put it
//! (opaque pixels inside each node's rectangle, transparent black outside them), and the PNG is
//! written to `$LOBBY_WIDGETS_PNG` when set, for a person to look at.

use regia::prelude::*;
use regia_agent::LocalReply;
use regia_render::RenderPlugin;
use regia_ui::game_widgets::{
    JoinFailure, JoinStage, JoinStatus, LobbyChat, LobbyChatLine, LobbyRoom, LobbyRoomMember, LobbyRoomState,
    LobbyRoomTeam,
};
use serde_json::{Value, json};

const W: u32 = 960;
const H: u32 = 540;

fn call(app: &mut App, method: &str, params: Value) -> Value {
    match regia_agent::call_local(app.world_mut(), method, params, Some("test")) {
        LocalReply::Done(Ok(value)) => value,
        LocalReply::Done(Err(e)) => panic!("{method} failed: {e:?}"),
        LocalReply::Pending(rx) => {
            // A deferred answer comes on a later frame.
            for _ in 0..600 {
                app.update();
                if let Ok(response) = rx.try_recv() {
                    let value = serde_json::to_value(&response).expect("response json");
                    if let Some(result) = value.get("result") {
                        return result.clone();
                    }
                    panic!("{method} failed: {value}");
                }
            }
            panic!("{method} never answered");
        }
    }
}

fn panel(app: &mut App, root: Entity, rect: [f32; 4], bundle: impl Bundle) -> Entity {
    let node = app
        .world_mut()
        .spawn((
            UiNode,
            NodeStyle::new(Style {
                position: PositionType::Absolute,
                inset: Edges {
                    left: Dimension::Points(rect[0]),
                    top: Dimension::Points(rect[1]),
                    ..Edges::default()
                },
                size: [Dimension::Points(rect[2]), Dimension::Points(rect[3])],
                ..Default::default()
            }),
            bundle,
        ))
        .id();
    app.world_mut().entity_mut(root).add_child(node);
    node
}

fn decode(shot: &Value) -> Vec<u8> {
    let png = base64_decode(shot["png_base64"].as_str().expect("png_base64")).expect("base64");
    if let Some(path) = std::env::var_os("LOBBY_WIDGETS_PNG") {
        let _ = std::fs::write(path, &png);
    }
    let decoder = png::Decoder::new(std::io::Cursor::new(png));
    let mut reader = decoder.read_info().expect("png header");
    let mut buf = vec![0; reader.output_buffer_size().expect("size")];
    let info = reader.next_frame(&mut buf).expect("frame");
    buf.truncate(info.buffer_size());
    assert_eq!(buf.len(), (W * H * 4) as usize, "RGBA8 {W}x{H}");
    buf
}

/// Share of opaque pixels inside `rect` (`[x, y, w, h]`, inset by 4 px against edge blending).
fn opaque_share(img: &[u8], rect: [f32; 4]) -> f64 {
    let (x0, y0) = (rect[0] as u32 + 4, rect[1] as u32 + 4);
    let (x1, y1) = ((rect[0] + rect[2]) as u32 - 4, (rect[1] + rect[3]) as u32 - 4);
    let mut opaque = 0usize;
    let mut all = 0usize;
    for y in y0..y1.min(H) {
        for x in x0..x1.min(W) {
            all += 1;
            if img[((y * W + x) * 4 + 3) as usize] > 200 {
                opaque += 1;
            }
        }
    }
    opaque as f64 / all.max(1) as f64
}

/// Distinct colors inside `rect`: text and buttons on a panel make many, a flat fill one.
fn colors_in(img: &[u8], rect: [f32; 4]) -> usize {
    let mut seen = std::collections::BTreeSet::new();
    for y in rect[1] as u32..((rect[1] + rect[3]) as u32).min(H) {
        for x in rect[0] as u32..((rect[0] + rect[2]) as u32).min(W) {
            let i = ((y * W + x) * 4) as usize;
            seen.insert([img[i], img[i + 1], img[i + 2]]);
        }
    }
    seen.len()
}

#[test]
fn the_lobby_widgets_read_back_and_show_in_a_ui_capture() {
    let project = regia_test_utils::unique_temp_dir("agent-lobby-widgets");
    std::fs::create_dir_all(&project).expect("project dir");
    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins,
        RenderPlugin { headless: true },
        UiPlugin::code_only(),
        regia_agent::AgentPlugin,
    ))
    .insert_resource(regia_agent::AgentSettings {
        project_dir: Some(project.clone()),
    });
    app.add_message::<regia_platform::WindowResized>()
        .add_message::<regia_platform::WindowScaleFactorChanged>()
        .add_message::<regia_platform::CursorMoved>()
        .add_message::<regia_platform::MouseButtonInput>()
        .add_message::<regia_platform::TouchInput>()
        .add_message::<regia_platform::MouseWheel>()
        .add_message::<regia_platform::KeyboardInput>()
        .add_message::<regia_platform::ImeEvent>();
    let root = app
        .world_mut()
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
        .id();
    let room_rect = [10.0, 10.0, 560.0, 300.0];
    let chat_rect = [10.0, 320.0, 560.0, 210.0];
    let join_rect = [580.0, 10.0, 370.0, 420.0];
    let member = |id: u64, name: &str, team: u32, ready: bool| LobbyRoomMember {
        id,
        name: name.into(),
        team: Some(team),
        ready,
        host: id == 1,
        local: id == 1,
    };
    panel(
        &mut app,
        root,
        room_rect,
        LobbyRoom {
            room: Some(LobbyRoomState {
                id: 7,
                name: "Friday night".into(),
                detail: "arena".into(),
                max_players: 8,
                members: vec![
                    member(1, "Ann", 1, true),
                    member(2, "Bo", 2, false),
                    member(3, "Cy", 1, true),
                ],
                is_host: true,
                can_start: false,
                joinable: true,
                started: false,
            }),
            teams: vec![
                LobbyRoomTeam {
                    id: 1,
                    name: "Blue".into(),
                },
                LobbyRoomTeam {
                    id: 2,
                    name: "Red".into(),
                },
            ],
            manual: true,
            ..Default::default()
        },
    );
    panel(
        &mut app,
        root,
        chat_rect,
        LobbyChat {
            lines: vec![
                LobbyChatLine {
                    text: "Bo joined".into(),
                    system: true,
                    ..Default::default()
                },
                LobbyChatLine {
                    from: "Ann".into(),
                    text: "ready when you are".into(),
                    local: true,
                    system: false,
                },
            ],
            manual: true,
            ..Default::default()
        },
    );
    panel(
        &mut app,
        root,
        join_rect,
        JoinStatus {
            stage: JoinStage::Failed,
            failure: Some(JoinFailure::from_refusal(
                "content_mismatch",
                "pack:maps: different\nmod:boats: missing on client\nupdate the game (client_older)",
            )),
            manual: true,
            ..Default::default()
        },
    );
    for _ in 0..4 {
        app.update();
    }

    // The reads see what the widgets draw.
    let room = call(&mut app, "ui.lobby_room", json!({}));
    assert_eq!(room["room"]["members"].as_array().map(Vec::len), Some(3));
    assert_eq!(room["next_team"], 2);
    let chat = call(&mut app, "ui.lobby_chat", json!({}));
    assert_eq!(chat["lines"][1]["text"], "ready when you are");
    let join = call(&mut app, "ui.lobby_join", json!({}));
    assert_eq!(join["stage"], "failed");
    assert_eq!(join["failure"]["items"].as_array().map(Vec::len), Some(2));

    // The capture shows each panel where layout put it, and nothing between them.
    let shot = call(
        &mut app,
        "seeing.screenshot",
        json!({ "target": "ui", "width": W, "height": H }),
    );
    let img = decode(&shot);
    for (name, rect) in [("room", room_rect), ("chat", chat_rect), ("join", join_rect)] {
        let share = opaque_share(&img, rect);
        assert!(
            share > 0.95,
            "the {name} panel is drawn: {share:.3} of its pixels opaque"
        );
        let colors = colors_in(&img, rect);
        assert!(
            colors > 8,
            "the {name} panel has text and buttons on it: {colors} colors"
        );
    }
    // Rows 312..318 (the share insets 4 px), between the room's bottom (310) and the chat's top (320).
    let gap = opaque_share(&img, [10.0, 308.0, 560.0, 14.0]);
    assert!(gap < 0.05, "nothing between the panels: {gap:.3}");
    let _ = std::fs::remove_dir_all(&project);
}

fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let mut acc = 0u32;
    let mut bits = 0;
    for c in text.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            b'\n' | b'\r' => continue,
            _ => return None,
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}
