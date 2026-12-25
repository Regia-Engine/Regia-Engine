// SPDX-License-Identifier: MPL-2.0
//! Audio budget controls through the agent dispatcher (ADR-11063).
use regia_agent::{LocalReply, call_local};
use regia_app::App;
use regia_audio::{Audio, AudioPlugin, AudioSettings, SoundAsset, SoundAssets, SoundClip};
use serde_json::{Value, json};

fn app() -> App {
    let mut app = App::new();
    app.insert_resource(AudioSettings {
        headless: true,
        voice_limit: Some(1),
        ..AudioSettings::default()
    });
    app.add_plugins(AudioPlugin);
    let asset = SoundAsset::from_clip(&SoundClip::new(vec![0.1; 48_000], 48_000).expect("PCM"));
    app.world_mut().resource_mut::<SoundAssets>().add("line", asset);
    app
}

fn call(app: &mut App, method: &str, params: Value) -> Value {
    match call_local(app.world_mut(), method, params, Some("audio-budget-test")) {
        LocalReply::Done(Ok(value)) => value,
        reply => panic!("{method}: {reply:?}"),
    }
}

#[test]
fn protected_speech_start_priority_cancel_and_admission_use_dispatch() {
    let mut app = app();
    let started = call(
        &mut app,
        "audio.voice_budget",
        json!({"start": "line", "protected": true, "priority": 3}),
    );
    let id = started["started"].as_u64().expect("id");
    assert_eq!(started["voices"][0]["protected"], true);
    assert_eq!(started["voices"][0]["real"], true);
    let refusal = call_local(
        app.world_mut(),
        "audio.voice_budget",
        json!({"start":"line", "protected":true}),
        None,
    );
    match refusal {
        LocalReply::Done(Err(error)) => {
            assert_eq!(error.data.expect("data")["code"], "audio_voice_start_failed")
        }
        other => panic!("expected refusal: {other:?}"),
    }
    let retuned = call(&mut app, "audio.voice_budget", json!({"voice":id, "priority":9}));
    assert_eq!(retuned["voices"][0]["priority"], 9.0);
    let stopped = call(&mut app, "audio.voice_budget", json!({"voice":id, "stop":true}));
    assert!(stopped["voices"].as_array().expect("array").is_empty());
    match call_local(
        app.world_mut(),
        "audio.voice_budget",
        json!({"voice":id, "priority":3}),
        None,
    ) {
        LocalReply::Done(Err(error)) => {
            assert_eq!(error.data.expect("data")["code"], "audio_voice_not_found")
        }
        reply => panic!("dead voice edit must fail: {reply:?}"),
    }
    call(
        &mut app,
        "audio.voice_budget",
        json!({"start":"line", "protected":true}),
    );
}

#[test]
fn zero_fade_bus_set_is_visible_before_any_frame() {
    let mut app = app();
    call(
        &mut app,
        "audio.set_bus",
        json!({"bus":"World", "volume_db":-12, "fade_ms":0}),
    );
    let mix = call(&mut app, "audio.mix", json!({}));
    let bus = mix["buses"]
        .as_array()
        .expect("buses")
        .iter()
        .find(|bus| bus["name"] == "World")
        .expect("World");
    assert_eq!(bus["current_db"], -12.0);
    assert_eq!(bus["applied_db"], -12.0);
    assert_eq!(
        app.world().resource::<Audio>().bus_volume("World").expect("bus"),
        -12.0
    );
}

#[test]
fn emitter_priority_is_reported_and_invalid_edits_leave_it_unchanged() {
    let mut app = app();
    let entity = app.world_mut().spawn_empty().id();
    let changed = call(
        &mut app,
        "audio.set_emitter",
        json!({"entity":entity.to_bits(), "priority":5}),
    );
    assert_eq!(changed["after"]["priority"], 5.0);
    let invalid = call_local(
        app.world_mut(),
        "audio.set_emitter",
        json!({"entity":entity.to_bits(), "priority":1_000_001, "volume_db":-12}),
        None,
    );
    assert!(matches!(invalid, LocalReply::Done(Err(_))));
    let list = call(&mut app, "audio.list_emitters", json!({}));
    assert_eq!(list["emitters"][0]["priority"], 5.0);
    assert_eq!(list["emitters"][0]["volume_db"], 0.0);
}

#[test]
fn invalid_voice_budget_commands_preserve_existing_speech_and_report_stable_errors() {
    let mut app = app();
    let started = call(
        &mut app,
        "audio.voice_budget",
        json!({"start":"line", "protected":true, "priority":3}),
    );
    let id = started["started"].as_u64().expect("id");
    let before = call(&mut app, "audio.voice_budget", json!({}));
    let cases = [
        (json!({"start":"missing"}), "audio_sound_not_found"),
        (json!({"start":"line", "bus":"missing"}), "F0002"),
        (json!({"start":"line", "voice":id}), "F0002"),
        (json!({"voice":id, "priority":4, "stop":true}), "F0002"),
        (json!({"voice":id, "priority":1_000_001}), "F0002"),
        (json!({"voice":id, "priority":"high"}), "F0002"),
        (json!({"voice":-1, "stop":true}), "F0002"),
        (json!({"protected":true}), "F0002"),
        (json!({"priority":4}), "F0002"),
        (json!({"stop":true}), "F0002"),
        (json!({"start":"line", "protected":"yes"}), "F0002"),
    ];
    for (params, code) in cases {
        match call_local(app.world_mut(), "audio.voice_budget", params.clone(), None) {
            LocalReply::Done(Err(error)) => {
                assert_eq!(error.data.expect("error data")["code"], code, "{params}");
            }
            reply => panic!("invalid command {params} must fail: {reply:?}"),
        }
        assert_eq!(call(&mut app, "audio.voice_budget", json!({})), before);
        assert!(
            app.world()
                .resource::<Audio>()
                .voice_state(regia_audio::SoundInstanceId(id))
                .is_some()
        );
    }
}

/// `audio.voice_budget` `stats` counts the voices, the positional plays culled as inaudible and
/// the cue plays the per-tick start limit refused, and reports the default limit.
#[test]
fn voice_budget_stats_count_culled_and_rate_limited_plays() {
    use regia_audio::{AudioEmitter, CueEntry, SoundCue};
    use regia_core::math::Vec3;
    let mut app = app();
    let before = call(&mut app, "audio.voice_budget", json!({}));
    assert_eq!(
        before["stats"],
        json!({"real": 0, "virtual": 0, "culled_inaudible": 0, "rate_limited": 0,
               "budget_scans": 0, "cue_starts_per_tick": regia_audio::DEFAULT_CUE_STARTS_PER_TICK})
    );
    let emitter = AudioEmitter {
        max_distance: 20.0,
        looping: false,
        autoplay: false,
        ..AudioEmitter::default()
    };
    {
        let mut audio = app.world_mut().resource_mut::<Audio>();
        let clip = SoundClip::new(vec![0.1; 4_800], 48_000).expect("PCM");
        audio.register_cue(SoundCue::new(
            "shot",
            vec![CueEntry {
                asset: SoundAsset::from_clip(&clip),
                weight: 1.0,
            }],
        ));
        for seed in 0..3 {
            let played = audio
                .play_cue_seeded_at("shot", seed, Vec3::new(400.0, 0.0, 0.0), &emitter)
                .expect("registered");
            assert_eq!(played, None, "out of range");
        }
        audio.set_cue_starts_per_tick("shot", Some(1));
        let near = Vec3::new(2.0, 0.0, 0.0);
        assert!(
            audio
                .play_cue_seeded_at("shot", 7, near, &emitter)
                .expect("registered")
                .is_some()
        );
        assert_eq!(
            audio
                .play_cue_seeded_at("shot", 8, near, &emitter)
                .expect("registered"),
            None
        );
    }
    let after = call(&mut app, "audio.voice_budget", json!({}));
    let stats = &after["stats"];
    assert_eq!(stats["culled_inaudible"], 3, "{after}");
    assert_eq!(stats["rate_limited"], 1, "{after}");
    assert_eq!(
        stats["real"].as_u64().unwrap_or(0) + stats["virtual"].as_u64().unwrap_or(0),
        1,
        "{after}"
    );
    app.world_mut()
        .resource_mut::<Audio>()
        .set_default_cue_starts_per_tick(None);
    let unlimited = call(&mut app, "audio.voice_budget", json!({}));
    assert_eq!(unlimited["stats"]["cue_starts_per_tick"], Value::Null);
}
