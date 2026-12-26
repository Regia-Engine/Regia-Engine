// SPDX-License-Identifier: MPL-2.0
//! Session analysis hooks through the offline renderer: the voice list, the debug mute (which
//! must survive every per-frame volume write and restore the authored level), and the final-mix
//! analysis tap (independent of the voice-chat echo reference tap). Fixed steps, no wall clock.

use regia_audio::{Audio, AudioSettings, BusLayout, LoopRegion, PlaybackParams, SoundAsset, SoundClip};

const RATE: u32 = 48_000;
const DT: f64 = 1.0 / 60.0;
const TICK_FRAMES: usize = 800;

fn headless() -> Audio {
    Audio::new(&AudioSettings {
        headless: true,
        buses: BusLayout::default_tree(),
        ..AudioSettings::default()
    })
}

fn tone(hz: f32, amp: f32) -> SoundAsset {
    let len = RATE as usize / 2;
    let samples: Vec<f32> = (0..len)
        .map(|i| (i as f32 / RATE as f32 * hz * std::f32::consts::TAU).sin() * amp)
        .collect();
    SoundAsset::from_clip(&SoundClip::new(samples, RATE).expect("a sine is a valid clip"))
}

fn looping() -> PlaybackParams {
    PlaybackParams {
        bus: Some("Sfx".into()),
        loop_region: Some(LoopRegion {
            start_secs: 0.0,
            end_secs: None,
        }),
        ..PlaybackParams::default()
    }
}

fn run(audio: &mut Audio, ticks: usize) -> Vec<f32> {
    let mut out = Vec::new();
    for _ in 0..ticks {
        audio.tick(DT);
        out.extend_from_slice(&audio.render_offline(TICK_FRAMES).expect("offline backend"));
    }
    out
}

fn peak(frames: &[f32]) -> f32 {
    frames.iter().fold(0.0f32, |m, s| m.max(s.abs()))
}

#[test]
fn voice_list_reports_each_live_voice() {
    let mut audio = headless();
    let id = audio.start_asset(&tone(440.0, 0.5), looping()).expect("starts");
    run(&mut audio, 2);
    let list = audio.voice_list();
    assert_eq!(list.len(), 1);
    let v = &list[0];
    assert_eq!(v.id, id);
    assert_eq!(v.kind, "one_shot");
    assert_eq!(v.bus, "Sfx");
    assert!(v.real);
    assert!(!v.debug_muted);
    assert!(v.age_secs > 0.0);
}

#[test]
fn debug_mute_silences_a_voice_through_ticks_and_unmute_restores_it() {
    let mut audio = headless();
    let id = audio.start_asset(&tone(440.0, 0.5), looping()).expect("starts");
    let before = peak(&run(&mut audio, 6)[TICK_FRAMES * 2..]);
    assert!(before > 0.1, "the tone plays: {before}");

    assert!(audio.set_voice_debug_mute(id, true));
    assert!(audio.voice_debug_muted(id));
    // A per-frame volume write (as an emitter or mixer tool would make) does not lift the mute.
    audio.set_voice_volume_db(id, 0.0, 0.0);
    let muted = run(&mut audio, 6);
    let muted_tail = peak(&muted[3 * TICK_FRAMES * 2..]);
    assert!(muted_tail < 1e-3, "muted voice is silent: {muted_tail}");
    assert!(audio.voice_list()[0].debug_muted);

    assert!(audio.set_voice_debug_mute(id, false));
    let after = peak(&run(&mut audio, 6)[3 * TICK_FRAMES * 2..]);
    assert!(
        (after - before).abs() < 0.05,
        "unmute restores the level: {before} -> {after}"
    );

    // An unknown voice id reports false.
    assert!(!audio.set_voice_debug_mute(regia_audio::SoundInstanceId(u64::MAX), true));
}

#[test]
fn analysis_tap_records_the_final_mix_independently_of_the_echo_tap() {
    let mut audio = headless();
    assert!(!audio.analysis_tap_enabled());
    audio.start_asset(&tone(440.0, 0.5), looping()).expect("starts");
    let mut out = Vec::new();
    run(&mut audio, 1);
    assert!(audio.drain_analysis_tap(&mut out).is_none(), "off by default");

    audio.set_analysis_tap(true);
    run(&mut audio, 3);
    let batch = audio.drain_analysis_tap(&mut out).expect("samples while on");
    assert_eq!(batch.sample_rate, RATE);
    assert_eq!(out.len(), 3 * TICK_FRAMES);
    assert!(peak(&out) > 0.1, "the tone reaches the tap");
    // The echo reference tap stays off and holds nothing.
    let mut echo = Vec::new();
    assert!(!audio.echo_reference_tap_enabled());
    assert!(audio.drain_echo_reference(&mut echo).is_none());

    audio.set_analysis_tap(false);
    run(&mut audio, 1);
    out.clear();
    assert!(
        audio.drain_analysis_tap(&mut out).is_none(),
        "off stops recording"
    );
}

/// KIF-2058: source-side voice lifecycle event capture is off by default, captures short-lived
/// voices that finish between drains in exact causal order, and bounds overflow accurately.
#[test]
fn kib_media_voice_lifecycle_audio_source_event_log_order_and_overflow() {
    use regia_audio::{VoiceLifecycleEvent, VoiceLifecycleKind};

    let mut audio = headless();
    assert!(!audio.voice_event_log_enabled());
    let mut events: Vec<VoiceLifecycleEvent> = Vec::new();
    let pre = audio.start_asset(&tone(440.0, 0.5), looping()).expect("starts");
    audio.stop_voice(pre, std::time::Duration::ZERO);
    let batch = audio.drain_voice_events(&mut events);
    assert_eq!(batch.dropped_events, 0);
    assert!(events.is_empty(), "off by default records nothing");

    audio.set_voice_event_log(true);
    assert!(audio.voice_event_log_enabled());

    // Short-lived voice (240 samples = 5 ms) starts and completes inside one render block.
    let short_samples: Vec<f32> = (0..240)
        .map(|i| (i as f32 / RATE as f32 * 440.0 * std::f32::consts::TAU).sin() * 0.4)
        .collect();
    let short_asset = SoundAsset::from_clip(&SoundClip::new(short_samples, RATE).expect("short clip"));
    let short_id = audio
        .start_asset(
            &short_asset,
            PlaybackParams {
                bus: Some("Sfx".into()),
                ..PlaybackParams::default()
            },
        )
        .expect("starts");
    let long_id = audio.start_asset(&tone(660.0, 0.4), looping()).expect("long");
    audio.stop_voice(long_id, std::time::Duration::ZERO);
    run(&mut audio, 1);

    let batch = audio.drain_voice_events(&mut events);
    assert_eq!(batch.dropped_events, 0);
    let pairs: Vec<(VoiceLifecycleKind, u64)> = events.iter().map(|e| (e.kind, e.id.0)).collect();
    assert_eq!(
        pairs,
        vec![
            (VoiceLifecycleKind::Start, short_id.0),
            (VoiceLifecycleKind::Start, long_id.0),
            (VoiceLifecycleKind::Stop, long_id.0),
            (VoiceLifecycleKind::Stop, short_id.0),
        ],
        "exact causal order across explicit stop and natural completion"
    );
    assert!(events.windows(2).all(|w| w[1].seq == w[0].seq + 1));

    // Bounded overflow: cap at 4 events, push 3 start+stop pairs (6 events) -> 2 dropped.
    audio.set_voice_event_log_capacity(4);
    let mut ids = Vec::new();
    for _ in 0..3 {
        let id = audio.start_asset(&tone(440.0, 0.4), looping()).expect("starts");
        audio.stop_voice(id, std::time::Duration::ZERO);
        ids.push(id.0);
    }
    events.clear();
    let batch = audio.drain_voice_events(&mut events);
    assert_eq!(batch.dropped_events, 2);
    let pairs: Vec<(VoiceLifecycleKind, u64)> = events.iter().map(|e| (e.kind, e.id.0)).collect();
    assert_eq!(
        pairs,
        vec![
            (VoiceLifecycleKind::Start, ids[1]),
            (VoiceLifecycleKind::Stop, ids[1]),
            (VoiceLifecycleKind::Start, ids[2]),
            (VoiceLifecycleKind::Stop, ids[2]),
        ]
    );

    audio.set_voice_event_log(false);
    assert!(!audio.voice_event_log_enabled());
}

#[test]
fn kib_media_voice_lifecycle_finished_voice_precedes_later_explicit_stop() {
    use regia_audio::VoiceLifecycleKind;

    let mut audio = headless();
    audio.set_voice_event_log(true);
    let clip = SoundClip::new(vec![0.1; 240], RATE).expect("short clip");
    let short = audio
        .start_asset(&SoundAsset::from_clip(&clip), PlaybackParams::default())
        .expect("short voice");
    let long = audio.start_asset(&tone(440.0, 0.5), looping()).expect("loop");
    audio.render_offline(TICK_FRAMES).expect("offline backend");
    assert!(!audio.voice_playing(short));
    audio.stop_voice(long, std::time::Duration::ZERO);

    let mut events = Vec::new();
    audio.drain_voice_events(&mut events);
    let stops: Vec<_> = events
        .iter()
        .filter(|e| e.kind == VoiceLifecycleKind::Stop)
        .map(|e| e.id)
        .collect();
    assert_eq!(stops, [short, long]);
}
