// SPDX-License-Identifier: MPL-2.0
//! The audio mixer dock through the agent protocol (ADR-10275, `book/agents/audio-mixer.md`):
//! `editor.capture_panel { panel: "audio_mixer", strip }` draws the dock with one bus's effect
//! chain open, and a `set_param` edit of an effect (KI-AU-019) shows in the next capture. Not a
//! golden: the captures must decode to the asked size and differ where the dock's content
//! differs. With `REGIA_AUDIO_MIXER_SHOTS=<dir>` the PNGs are written there (atomically). Without a
//! Vulkan adapter (`F0011`) the test says so and stops.

use regia_agent::extension::AgentExtension;
use regia_app::prelude::*;
use regia_audio::{Audio, AudioSettings};
use regia_editor::command::UndoStack;
use serde_json::{Value, json};

fn app() -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.insert_resource(Audio::new(&AudioSettings {
        headless: true,
        ..AudioSettings::default()
    }));
    app.init_resource::<UndoStack>();
    regia_editor::agent_ext::install(app.world_mut());
    app.update();
    app
}

/// Calls an editor agent method by name; an error answers its `data.reason` (else `data.code`,
/// else the message).
fn call(world: &mut World, method: &str, params: Value) -> Result<Value, (String, Value)> {
    let extension = world.resource::<AgentExtension>().clone();
    let (_, handler) = extension
        .method(method)
        .unwrap_or_else(|| panic!("{method} is not registered"));
    handler(world, &params).map_err(|e| {
        let data = e.data.clone().unwrap_or(Value::Null);
        let code = data
            .get("reason")
            .or_else(|| data.get("code"))
            .and_then(Value::as_str)
            .map_or_else(|| e.message.clone(), str::to_owned);
        (code, data)
    })
}

fn ok(world: &mut World, method: &str, params: Value) -> Value {
    call(world, method, params.clone())
        .unwrap_or_else(|(code, data)| panic!("{method} {params}: {code} {data}"))
}

#[test]
fn audio_mixer_dock_screenshots_show_an_effect_parameter_edit() {
    let mut app = app();
    let world = app.world_mut();
    let added = ok(
        world,
        "editor.audio_mixer_chain",
        json!({ "bus": "Music", "op": "add", "kind": "low_pass" }),
    );
    assert_eq!(added["changed"], true);
    let capture = |world: &mut World, strip: Option<&str>| -> Option<Value> {
        let mut params = json!({ "panel": "audio_mixer", "width": 900, "height": 700 });
        if let Some(strip) = strip {
            params["strip"] = json!(strip);
        }
        match call(world, "editor.capture_panel", params) {
            Ok(shot) => Some(shot),
            Err((code, data)) if code == "F0011" || code == "editor_headless" => {
                eprintln!("no Vulkan adapter, screenshots not taken: {data}");
                None
            }
            Err((code, data)) => panic!("capture audio_mixer: {code} {data}"),
        }
    };
    // Refusals come before any drawing.
    let (code, data) = call(
        world,
        "editor.capture_panel",
        json!({ "panel": "audio_mixer", "strip": "Nope" }),
    )
    .expect_err("an unknown bus");
    assert_eq!(code, "F0002", "an invalid parameter: {data}");
    let (code, data) = call(
        world,
        "editor.capture_panel",
        json!({ "panel": "match_rules", "strip": "Music" }),
    )
    .expect_err("strip belongs to the audio mixer");
    assert_eq!(code, "F0002", "an invalid parameter: {data}");
    let Some(closed) = capture(world, None) else {
        return;
    };
    let before = capture(world, Some("Music")).expect("a second capture");
    let set = ok(
        world,
        "editor.audio_mixer_chain",
        json!({ "bus": "Music", "op": "set_param", "index": 0, "param": "cutoff_hz", "value": 1_000.0 }),
    );
    assert_eq!(set["changed"], true);
    let after = capture(world, Some("Music")).expect("a third capture");
    // Expect: the protocol reads the edited value back.
    let state = ok(world, "editor.audio_mixer_get", json!({}));
    let music = state["buses"]
        .as_array()
        .expect("buses")
        .iter()
        .find(|b| b["name"] == "Music")
        .expect("Music")
        .clone();
    assert_eq!(music["effects"][0]["kind"], "low_pass");
    assert_eq!(music["effects"][0]["params"]["cutoff_hz"], 1_000.0);
    for shot in [&closed, &before, &after] {
        assert_eq!(shot["mime"], "image/png");
        assert_eq!(shot["width"], 900);
        assert_eq!(shot["height"], 700);
    }
    assert_ne!(
        closed["png_base64"], before["png_base64"],
        "strip opens the Music chain in the capture"
    );
    assert_ne!(
        before["png_base64"], after["png_base64"],
        "the effect row shows the new cutoff"
    );
    if let Some(dir) = std::env::var_os("REGIA_AUDIO_MIXER_SHOTS") {
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).expect("shot dir");
        for (name, shot) in [
            ("audio-mixer-dock.png", &closed),
            ("audio-mixer-chain-before.png", &before),
            ("audio-mixer-chain-after-set-param.png", &after),
        ] {
            let bytes = regia_editor::reference::base64_decode(shot["png_base64"].as_str().expect("png"))
                .expect("base64");
            let pending = dir.join(format!("{name}.tmp"));
            std::fs::write(&pending, bytes).expect("write");
            std::fs::rename(&pending, dir.join(name)).expect("publish");
            eprintln!("AUDIO_MIXER_SHOT={}", dir.join(name).display());
        }
    }
}
