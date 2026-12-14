// SPDX-License-Identifier: MPL-2.0
//! Conflict choices and announcer pacing through real protocol dispatch, wait_until and expect.

use regia_agent::{AgentPlugin, AgentSettings, LocalReply, call_local};
use regia_app::prelude::*;
use regia_audio::{AnnouncePriority, AnnouncerBank, Audio, AudioSettings, SoundAsset, SoundClip};
use regia_input::{ActionKind, Binding, InputConfig, InputPlugin, InputSource};
use serde_json::{Value, json};

fn call(app: &mut App, method: &str, params: Value) -> Value {
    match call_local(app.world_mut(), method, params, Some("input-audio-protocol-test")) {
        LocalReply::Done(Ok(result)) => result,
        reply => panic!("{method}: {reply:?}"),
    }
}

#[test]
fn protocol_waits_for_conflict_choice_and_observes_announcer_settings() {
    let root = regia_test_utils::unique_temp_dir("input-audio-protocol");
    std::fs::create_dir_all(&root).expect("temporary project");
    let mut app = App::new();
    app.insert_resource(AgentSettings {
        project_dir: Some(root.clone()),
    });
    app.add_plugins(InputPlugin::new(
        InputConfig::new()
            .action("Jump", ActionKind::Button)
            .action("Duck", ActionKind::Button)
            .binding(Binding::new("Jump", InputSource::key("Space")))
            .binding(Binding::new("Duck", InputSource::key("KeyC"))),
    ));
    app.add_plugins(AgentPlugin);
    app.world_mut().spawn(regia_platform::PrimaryWindow);
    let mut audio = Audio::new(&AudioSettings {
        headless: true,
        ..Default::default()
    });
    let clip = SoundClip::new(vec![0.2; 480], 48_000).expect("clip");
    audio.register_announcer_bank(
        "callout",
        AnnouncerBank::new(vec![SoundAsset::from_clip(&clip)], AnnouncePriority::Normal),
    );
    app.insert_resource(audio);
    app.update();
    call(
        &mut app,
        "input.rebind",
        json!({"context":"Gameplay","action":"Jump","slot":"keyboard_mouse","confirm_conflicts":true}),
    );
    let wait = call_local(
        app.world_mut(),
        "play.wait_until",
        json!({"condition":{"resource":"InputRebind","path":"planned.can_swap","op":"eq","value":true}}),
        Some("input-audio-protocol-test"),
    );
    let receiver = match wait {
        LocalReply::Pending(receiver) => receiver,
        reply => panic!("wait: {reply:?}"),
    };
    call(
        &mut app,
        "play.inject_input",
        json!({"events":[{"type":"key","key":"KeyC","state":"pressed"}]}),
    );
    app.update();
    assert_eq!(
        receiver
            .try_recv()
            .expect("answered in a fixed update")
            .result
            .expect("success")["satisfied"],
        true
    );
    let report = call(
        &mut app,
        "play.expect",
        json!({"assertions":[{"name":"staged","condition":{"resource":"InputRebind","path":"planned.action","value":"Jump"}}]}),
    );
    assert_eq!(report["pass"], true);
    let state = call(&mut app, "input.rebind", json!({"choice":"swap"}));
    assert!(state["planned"].is_null());
    assert_eq!(state["outcome"]["input"], "C");
    let announced = call(
        &mut app,
        "audio.announce",
        json!({"bank":"callout","cooldown_ms":2500,"minimum_gap_ms":200}),
    );
    assert_eq!(announced["outcome"], "started");
    let report = call(
        &mut app,
        "play.expect",
        json!({"assertions":[
            {"name":"gap setting","condition":{"resource":"Announcer","path":"minimum_gap_ms","value":200}},
            {"name":"playing","condition":{"resource":"Announcer","path":"playing_bank","value":"callout"}}
        ]}),
    );
    assert_eq!(report["pass"], true);
    drop(app);
    std::fs::remove_dir_all(root).expect("temporary project cleanup");
}
