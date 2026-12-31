// SPDX-License-Identifier: MPL-2.0
//! Session analysis: the event diff, the filter, the spectrum, and the pump against a headless
//! `Audio` driven by the offline renderer (fixed steps and a fixed session clock, no wall clock).

use regia_audio::{
    Audio, AudioSettings, BusLayout, LoopRegion, PlaybackParams, SoundAsset, SoundClip, SoundInstanceId,
};
use serde_json::json;

use super::analysis::{self, EventKind, SpectrumScratch};
use super::*;

const RATE: u32 = 48_000;
const DT: f64 = 1.0 / 60.0;
const TICK_FRAMES: usize = 800;

fn voice(id: u64, label: &str, bus: &str, cue: Option<&str>) -> VoiceInfo {
    VoiceInfo {
        id: SoundInstanceId(id),
        kind: "one_shot",
        bus: bus.into(),
        cue: cue.map(Into::into),
        label: label.into(),
        volume_db: 0.0,
        real: true,
        age_secs: 0.0,
        debug_muted: false,
    }
}

fn tone(hz: f32) -> SoundAsset {
    let len = RATE as usize / 2;
    let samples: Vec<f32> = (0..len)
        .map(|i| (i as f32 / RATE as f32 * hz * std::f32::consts::TAU).sin() * 0.5)
        .collect();
    SoundAsset::from_clip(&SoundClip::new(samples, RATE).expect("a sine is a valid clip"))
}

fn looping(bus: &str) -> PlaybackParams {
    PlaybackParams {
        bus: Some(bus.into()),
        loop_region: Some(LoopRegion {
            start_secs: 0.0,
            end_secs: None,
        }),
        ..PlaybackParams::default()
    }
}

fn world_with_audio() -> World {
    let mut world = World::new();
    world.insert_resource(Audio::new(&AudioSettings {
        headless: true,
        buses: BusLayout::default_tree(),
        ..AudioSettings::default()
    }));
    world
}

/// One editor frame: the game ticks, the mixer renders a frame's worth, the section pumps.
fn frame(world: &mut World, n: u32) {
    {
        let mut audio = world.resource_mut::<Audio>();
        audio.tick(DT);
        audio.render_offline(TICK_FRAMES).expect("offline backend");
    }
    pump_at(world, None, f64::from(n) * DT);
}

#[test]
fn event_diff_logs_starts_and_stops_in_id_order() {
    let before = [voice(1, "a", "Sfx", None), voice(3, "c", "Sfx", None)];
    let after = [
        voice(2, "b", "Music", None),
        voice(3, "c", "Sfx", None),
        voice(4, "d", "Sfx", None),
    ];
    let mut out = Vec::new();
    analysis::diff_voices(1.5, &before, &after, &mut out);
    let got: Vec<(EventKind, u64)> = out.iter().map(|e| (e.kind, e.voice)).collect();
    assert_eq!(
        got,
        [(EventKind::Stop, 1), (EventKind::Start, 2), (EventKind::Start, 4)]
    );
    assert!(out.iter().all(|e| e.t == 1.5));
    assert_eq!(out[1].bus, "Music");
}

#[test]
fn filter_matches_any_term_in_label_bus_cue_or_kind() {
    let v = voice(1, "sfx/Footstep_Grass.wav", "Sfx", Some("player_steps"));
    assert!(analysis::matches("", &v), "an empty filter selects everything");
    assert!(analysis::matches("footstep", &v));
    assert!(
        analysis::matches("gun STEPS", &v),
        "any term, ASCII case-insensitive"
    );
    assert!(analysis::matches("one_shot", &v));
    assert!(!analysis::matches("music gun", &v));
    assert!(FilterMode::Mute.silences("foot", &v));
    assert!(!FilterMode::Solo.silences("foot", &v));
    assert!(FilterMode::Solo.silences("music", &v));
    assert!(!FilterMode::Off.silences("foot", &v));
}

#[test]
fn spectrum_puts_a_sine_in_its_band_at_its_level() {
    let n = SCOPE_LEN;
    // 1.5 kHz at amplitude 0.5 (-6 dBFS); a whole number of cycles avoids leakage between bins.
    let hz = RATE as f32 * 32.0 / n as f32;
    let block: Vec<f32> = (0..n)
        .map(|i| (i as f32 / RATE as f32 * hz * std::f32::consts::TAU).sin() * 0.5)
        .collect();
    let mut scratch = SpectrumScratch::default();
    let mut bands = Vec::new();
    analysis::band_spectrum(&block, RATE, BANDS, &mut scratch, &mut bands);
    assert_eq!(bands.len(), BANDS);
    let loudest = bands.iter().max_by(|a, b| a.db.total_cmp(&b.db)).expect("bands");
    let ratio = loudest.hz / hz;
    assert!(
        (0.8..1.25).contains(&ratio),
        "peak band {} Hz for a {hz} Hz sine",
        loudest.hz
    );
    assert!((loudest.db - -6.02).abs() < 0.5, "sine level {} dB", loudest.db);
    let low = bands.first().expect("bands");
    assert!(low.db < -60.0, "20 Hz band stays quiet: {} dB", low.db);
    // Not a power of two: nothing.
    analysis::band_spectrum(&block[..1000], RATE, BANDS, &mut scratch, &mut bands);
    assert!(bands.is_empty());
}

#[test]
fn capture_logs_voices_solos_the_filter_and_feeds_scope_spectrum_and_loudness() {
    let mut world = world_with_audio();
    let (music, sfx) = {
        let mut audio = world.resource_mut::<Audio>();
        (
            audio.start_asset(&tone(440.0), looping("Music")).expect("starts"),
            audio.start_asset(&tone(880.0), looping("Sfx")).expect("starts"),
        )
    };
    // No panel resource: the pump does nothing.
    frame(&mut world, 1);
    assert!(!world.resource::<Audio>().analysis_tap_enabled());

    world.insert_resource(AudioDebugPanel::default());
    frame(&mut world, 2);
    assert!(
        !world.resource::<Audio>().analysis_tap_enabled(),
        "capture off costs nothing"
    );
    assert!(world.resource::<AudioDebugPanel>().events().is_empty());

    {
        let mut panel = world.resource_mut::<AudioDebugPanel>();
        panel.capture = true;
        panel.filter = "music".into();
        panel.mode = FilterMode::Solo;
    }
    for n in 3..40 {
        frame(&mut world, n);
    }
    {
        let audio = world.resource::<Audio>();
        assert!(
            audio.voice_debug_muted(sfx),
            "solo silences the voice the filter misses"
        );
        assert!(!audio.voice_debug_muted(music));
        assert!(audio.analysis_tap_enabled());
    }
    let panel = world.resource::<AudioDebugPanel>();
    assert_eq!(panel.source(), Source::Edit);
    let starts: Vec<u64> = panel
        .events()
        .iter()
        .filter(|e| e.kind == EventKind::Start)
        .map(|e| e.voice)
        .collect();
    assert_eq!(starts, [music.0, sfx.0], "both live voices start the session");
    assert_eq!(panel.scope().len(), SCOPE_LEN);
    assert_eq!(panel.spectrum().len(), BANDS);
    let loudest = panel
        .spectrum()
        .iter()
        .max_by(|a, b| a.db.total_cmp(&b.db))
        .expect("bands");
    assert!(
        (350.0..560.0).contains(&loudest.hz),
        "only the soloed 440 Hz voice reaches the mix: peak band {} Hz",
        loudest.hz
    );
    assert!(panel.loudness_history().len() >= 5);
    assert_eq!(panel.alive_at(panel.now_secs()).len(), 2);

    // A voice that ends is logged as a stop and drops out of the cursor's alive list.
    world
        .resource_mut::<Audio>()
        .stop_voice(sfx, std::time::Duration::ZERO);
    for n in 40..44 {
        frame(&mut world, n);
    }
    let panel = world.resource::<AudioDebugPanel>();
    let stop = panel
        .events()
        .iter()
        .find(|e| e.kind == EventKind::Stop)
        .expect("a stop event");
    assert_eq!(stop.voice, sfx.0);
    assert_eq!(panel.alive_at(stop.t).len(), 1);
    assert_eq!(
        panel.alive_at(stop.t - 1e-6).len(),
        2,
        "scrubbing before the stop"
    );

    // Capture off lifts every mute and the tap.
    world.resource_mut::<AudioDebugPanel>().capture = false;
    frame(&mut world, 44);
    let audio = world.resource::<Audio>();
    assert!(!audio.analysis_tap_enabled());
    assert!(!audio.voice_debug_muted(music));
}

#[test]
fn agent_set_and_get_drive_the_session() {
    let mut world = world_with_audio();
    crate::agent_ext::install(&mut world);
    let extension = world.resource::<regia_agent::extension::AgentExtension>();
    let (_, debug_get) = extension
        .method("editor.audio_debug_get")
        .expect("registered get");
    let (_, debug_set) = extension
        .method("editor.audio_debug_set")
        .expect("registered set");
    world
        .resource_mut::<Audio>()
        .start_asset(&tone(440.0), looping("Sfx"))
        .expect("starts");
    let err = debug_set(&mut world, &json!({ "mode": "loud" })).expect_err("bad mode");
    assert_eq!(
        err.data.as_ref().and_then(|d| d["reason"].as_str()),
        Some("audio_debug_bad_mode")
    );
    let err = debug_set(&mut world, &json!({ "cursor_secs": -1.0 })).expect_err("bad cursor");
    assert_eq!(
        err.data.as_ref().and_then(|d| d["reason"].as_str()),
        Some("audio_debug_bad_value")
    );
    let state = debug_set(
        &mut world,
        &json!({ "capture": true, "filter": "sfx", "mode": "mute" }),
    )
    .expect("set");
    assert_eq!(state["capture"], true);
    assert_eq!(state["mode"], "mute");
    let got = debug_get(&mut world, &json!({ "events": 10 })).expect("get");
    assert_eq!(got["source"], "edit");
    assert_eq!(got["voices"][0]["matches"], true);
    assert_eq!(got["voices"][0]["debug_muted"], true);
    assert_eq!(got["events"][0]["kind"], "start");
    assert_eq!(got["alive_at"], Value::Null, "live: no cursor");
    let got = debug_set(&mut world, &json!({ "cursor_secs": 0.0 })).expect("scrub");
    assert_eq!(got["cursor_secs"], 0.0);
    let got = debug_set(&mut world, &json!({ "cursor_secs": null, "capture": false })).expect("off");
    assert_eq!(got["cursor_secs"], Value::Null);
    assert!(
        world
            .resource::<Audio>()
            .voice_list()
            .iter()
            .all(|v| !v.debug_muted)
    );
}

#[test]
fn section_draws_with_and_without_a_session() {
    let mut world = world_with_audio();
    crate::data_panels::test_ui::draw_frames(&mut world, 2, debug_section);
    world.resource_mut::<AudioDebugPanel>().capture = true;
    for n in 1..30 {
        frame(&mut world, n);
    }
    world.resource_mut::<AudioDebugPanel>().cursor = Some(0.1);
    let shapes = crate::data_panels::test_ui::draw_frames(&mut world, 2, debug_section);
    assert!(!shapes.is_empty());
}

#[test]
fn clear_while_capture_is_off_discards_history_and_restarts_once() {
    let mut world = world_with_audio();
    world
        .resource_mut::<Audio>()
        .start_asset(&tone(440.0), looping("Sfx"))
        .expect("starts");
    world.insert_resource(AudioDebugPanel {
        capture: true,
        ..AudioDebugPanel::default()
    });
    for n in 1..9 {
        frame(&mut world, n);
    }
    assert!(!world.resource::<AudioDebugPanel>().events().is_empty());
    assert!(!world.resource::<AudioDebugPanel>().scope().is_empty());
    {
        let mut panel = world.resource_mut::<AudioDebugPanel>();
        panel.capture = false;
        panel.cursor = Some(0.05);
    }
    frame(&mut world, 9);

    let cleared = debug_set(&mut world, &json!({ "clear": true })).expect("clear while off");
    assert_eq!(cleared["events_total"], 0);
    assert_eq!(cleared["cursor_secs"], Value::Null);
    assert_eq!(cleared["scope"]["samples"], 0);
    assert!(world.resource::<AudioDebugPanel>().events().is_empty());
    assert!(world.resource::<AudioDebugPanel>().voices().is_empty());
    assert!(world.resource::<AudioDebugPanel>().spectrum().is_empty());
    assert!(world.resource::<AudioDebugPanel>().loudness_history().is_empty());

    world.resource_mut::<AudioDebugPanel>().capture = true;
    frame(&mut world, 10);
    frame(&mut world, 11);
    let panel = world.resource::<AudioDebugPanel>();
    assert!(
        (panel.now_secs() - DT).abs() < 1e-9,
        "the second capture frame advances instead of restarting: {}",
        panel.now_secs()
    );
    assert_eq!(panel.events().len(), 1);
    assert_eq!(panel.events()[0].kind, EventKind::Start);
    assert_eq!(panel.events()[0].t, 0.0);
}

fn short_clip(samples_len: usize) -> SoundAsset {
    let samples: Vec<f32> = (0..samples_len)
        .map(|i| (i as f32 / RATE as f32 * 440.0 * std::f32::consts::TAU).sin() * 0.4)
        .collect();
    SoundAsset::from_clip(&SoundClip::new(samples, RATE).expect("short clip"))
}

/// KIF-2058: a short-lived voice that starts and completes within a single editor frame must still
/// appear in the event log with both Start and Stop in order.
#[test]
fn kib_media_voice_lifecycle_short_lived_voice_between_frames_is_logged() {
    let mut world = world_with_audio();
    world.insert_resource(AudioDebugPanel {
        capture: true,
        ..AudioDebugPanel::default()
    });
    frame(&mut world, 1);
    assert!(world.resource::<AudioDebugPanel>().events().is_empty());

    // Start a 5 ms one-shot (240 samples) and render one 16.7 ms frame (800 samples) + tick so it
    // both starts and finishes before the next editor pump.
    let short_id = {
        let mut audio = world.resource_mut::<Audio>();
        let id = audio
            .start_asset(
                &short_clip(240),
                PlaybackParams {
                    bus: Some("Sfx".into()),
                    ..PlaybackParams::default()
                },
            )
            .expect("short one-shot starts");
        audio.render_offline(TICK_FRAMES).expect("offline render");
        audio.tick(DT);
        assert!(
            audio.voice_list().is_empty(),
            "short voice finished before the next editor frame"
        );
        id
    };
    pump_at(&mut world, None, 2.0 * DT);

    let panel = world.resource::<AudioDebugPanel>();
    let got: Vec<(EventKind, u64)> = panel.events().iter().map(|e| (e.kind, e.voice)).collect();
    assert_eq!(
        got,
        vec![(EventKind::Start, short_id.0), (EventKind::Stop, short_id.0)],
        "short-lived voice between frames must be captured at source"
    );
}

/// KIF-2058: multiple voice starts and stops within one editor frame preserve exact causal order.
#[test]
fn kib_media_voice_lifecycle_intra_frame_causal_order_is_preserved() {
    let mut world = world_with_audio();
    world.insert_resource(AudioDebugPanel {
        capture: true,
        ..AudioDebugPanel::default()
    });
    frame(&mut world, 1);

    let (a, b, c) = {
        let mut audio = world.resource_mut::<Audio>();
        let a = audio.start_asset(&tone(440.0), looping("Sfx")).expect("a");
        let b = audio.start_asset(&tone(550.0), looping("Sfx")).expect("b");
        audio.stop_voice(b, std::time::Duration::ZERO);
        let c = audio.start_asset(&tone(660.0), looping("Music")).expect("c");
        audio.stop_voice(c, std::time::Duration::ZERO);
        audio.tick(DT);
        (a, b, c)
    };
    pump_at(&mut world, None, 2.0 * DT);

    let panel = world.resource::<AudioDebugPanel>();
    let got: Vec<(EventKind, u64)> = panel.events().iter().map(|e| (e.kind, e.voice)).collect();
    assert_eq!(
        got,
        vec![
            (EventKind::Start, a.0),
            (EventKind::Start, b.0),
            (EventKind::Stop, b.0),
            (EventKind::Start, c.0),
            (EventKind::Stop, c.0),
        ],
        "intra-frame starts and stops must preserve exact causal order"
    );
}

/// KIF-2058: when more voice events happen between editor frames than the bounded source ring
/// holds, the newest events are kept in exact order and `dropped_events` + `events_total` report
/// the overflow accurately (including through `editor.audio_debug_get`).
#[test]
fn kib_media_voice_lifecycle_bounded_source_overflow_is_reported_exactly() {
    let mut world = world_with_audio();
    world.insert_resource(AudioDebugPanel {
        capture: true,
        ..AudioDebugPanel::default()
    });
    frame(&mut world, 1);

    let mut ids = Vec::new();
    {
        let mut audio = world.resource_mut::<Audio>();
        assert!(audio.voice_event_log_enabled());
        audio.set_voice_event_log_capacity(6);
        // 5 voices start and stop = 10 events into a 6-event bounded ring => 4 dropped, newest 6 kept.
        for _ in 0..5 {
            let id = audio.start_asset(&tone(440.0), looping("Sfx")).expect("starts");
            audio.stop_voice(id, std::time::Duration::ZERO);
            ids.push(id.0);
        }
        audio.tick(DT);
    }
    pump_at(&mut world, None, 2.0 * DT);

    let panel = world.resource::<AudioDebugPanel>();
    assert_eq!(panel.dropped_events(), 4, "exactly 4 oldest events dropped");
    assert_eq!(panel.events().len(), 6, "bounded ring kept newest 6 events");
    let got: Vec<(EventKind, u64)> = panel.events().iter().map(|e| (e.kind, e.voice)).collect();
    assert_eq!(
        got,
        vec![
            (EventKind::Start, ids[2]),
            (EventKind::Stop, ids[2]),
            (EventKind::Start, ids[3]),
            (EventKind::Stop, ids[3]),
            (EventKind::Start, ids[4]),
            (EventKind::Stop, ids[4]),
        ],
        "newest events stay in exact causal order after bounded overflow"
    );
    let state = state_json(panel, 20, None);
    assert_eq!(state["dropped_events"], 4);
    assert_eq!(state["events_total"], 10);

    // Turning capture off disables source-side recording cleanly.
    world.resource_mut::<AudioDebugPanel>().capture = false;
    frame(&mut world, 3);
    assert!(!world.resource::<Audio>().voice_event_log_enabled());
}
