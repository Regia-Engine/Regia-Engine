// SPDX-License-Identifier: MPL-2.0
//! Regressions for the protected-speech and priority contracts.

use regia_audio::{Audio, AudioSettings, PlaybackParams, SoundAsset, SoundClip};
use std::time::Duration;

fn audio() -> Audio {
    Audio::new(&AudioSettings {
        headless: true,
        voice_limit: Some(1),
        ..AudioSettings::default()
    })
}

fn asset() -> SoundAsset {
    SoundAsset::from_clip(&SoundClip::new(vec![0.1; 96_000], 48_000).expect("valid PCM"))
}

fn peak(audio: &mut Audio) -> f32 {
    let samples = audio.render_offline(4_800).expect("offline mixer");
    assert!(
        samples.iter().all(|sample| sample.is_finite()),
        "finite mixer output"
    );
    samples.into_iter().map(f32::abs).fold(0.0, f32::max)
}

#[test]
fn muted_protected_speech_stays_muted_after_stall_recovery() {
    let mut audio = audio();
    let id = audio
        .start_asset_protected(&asset(), PlaybackParams::on_bus("Voice"))
        .expect("protected speech");
    assert!(peak(&mut audio) > 0.01, "speech was audible");
    audio.set_voice_volume_db(id, -100.0, 0.0);
    // Drain a complete fixed callback before observing the settled mute.
    peak(&mut audio);
    assert!(peak(&mut audio) < 1e-5, "the host muted the line");
    audio.suspend_output_keeping_voices();
    assert!(audio.resume_output());
    assert_eq!(audio.voice_budget(), vec![(id, 3.0, true, true)]);
    let recovered_peak = peak(&mut audio);
    assert!(
        recovered_peak < 1e-5,
        "stall recovery must retain a host mute; recovered peak was {recovered_peak}"
    );
}

#[test]
fn muted_protected_speech_stays_muted_after_live_bus_rebuild() {
    let mut audio = audio();
    let id = audio
        .start_asset_protected(&asset(), PlaybackParams::on_bus("Voice"))
        .expect("protected speech");
    assert!(peak(&mut audio) > 0.01, "speech was audible");
    audio.set_voice_volume_db(id, -100.0, 0.0);
    peak(&mut audio);
    assert!(peak(&mut audio) < 1e-5, "the host muted the line");
    let mut layout = audio.bus_layout().clone();
    layout
        .buses
        .iter_mut()
        .find(|bus| bus.name == "Voice")
        .expect("Voice bus")
        .effects
        .push(regia_audio::BusEffect::LowPass {
            cutoff_hz: 8_000.0,
            resonance: 0.7,
        });
    audio.set_bus_layout(layout).expect("live bus rebuild");
    assert_eq!(audio.bus_rebuild_count(), 1);
    assert_eq!(audio.voice_budget(), vec![(id, 3.0, true, true)]);
    let recovered_peak = peak(&mut audio);
    assert!(
        recovered_peak < 1e-5,
        "editing a bus effect must retain a host mute; recovered peak was {recovered_peak}"
    );
}

#[test]
fn failed_music_restart_during_crossfade_leaves_no_outgoing_track() {
    use regia_audio::{MusicAsset, MusicStem};

    let track = |name: &str| {
        MusicAsset::from_stems(
            name,
            120.0,
            4,
            vec![MusicStem {
                name: "bed".into(),
                asset: asset(),
                base_db: 0.0,
                intensity: Vec::new(),
            }],
        )
    };
    let mut audio = audio();
    audio
        .play_music(&track("outgoing"), Duration::ZERO)
        .expect("first track");
    assert!(peak(&mut audio) > 0.01);
    audio
        .play_music(&track("incoming"), Duration::from_secs(30))
        .expect("long crossfade");
    assert_eq!(audio.current_music(), Some("incoming"));
    assert!(peak(&mut audio) > 0.01, "the outgoing track is still audible");
    let mut layout = audio.bus_layout().clone();
    layout.buses.retain(|bus| bus.name != "Music");
    audio
        .set_bus_layout(layout)
        .expect("remove Music during crossfade");
    assert_eq!(audio.current_music(), None);
    peak(&mut audio);
    let remaining_peak = peak(&mut audio);
    assert!(
        remaining_peak < 1e-5,
        "a failed restart must also stop the outgoing music; remaining peak was {remaining_peak}"
    );
}

#[test]
fn equal_priority_budget_uses_the_live_source_volume() {
    let mut audio = audio();
    let first = audio
        .start_asset(
            &asset(),
            PlaybackParams {
                volume_db: 6.0,
                ..PlaybackParams::default()
            },
        )
        .expect("first voice");
    peak(&mut audio);
    audio.set_voice_volume_db(first, -40.0, 0.0);
    peak(&mut audio);
    let louder = audio
        .start_asset(&asset(), PlaybackParams::default())
        .expect("equally important, louder voice");
    audio.tick(1.0 / 60.0);
    assert!(
        audio.voice_state(louder).is_some(),
        "equal-priority ranking must use the host's current source level"
    );
    assert!(audio.voice_state(first).is_none());
    assert_eq!(audio.real_voice_count(), 1);
    audio.stop_voice(first, Duration::ZERO);
    audio.stop_voice(louder, Duration::ZERO);
}

#[test]
fn protected_speech_retains_live_pitch_and_pan_after_stall_and_bus_rebuild() {
    let mut audio = audio();
    // 4 s constant 0.1 PCM with authored volume and pitch offsets so revival also proves
    // the absolute host setters clear asset offsets instead of re-applying them.
    let clip = SoundClip::new(vec![0.1; 192_000], 48_000).expect("valid PCM");
    let source = SoundAsset::from_clip(&clip)
        .with_default_volume_db(-6.0)
        .with_default_pitch(0.5);
    let id = audio
        .start_asset_protected(&source, PlaybackParams::on_bus("Voice"))
        .expect("protected speech");
    audio.set_voice_volume_db(id, -12.0, 0.0);
    audio.set_voice_pitch(id, 2.0, 0.0);
    audio.set_voice_pan(id, 1.0, 0.0);
    peak(&mut audio);

    // Hard right equal-power pan has sqrt(2) gain in the right channel at absolute -12 dB.
    let expected_right = 0.1 * std::f32::consts::SQRT_2 * 10.0_f32.powf(-12.0 / 20.0);
    let assert_retained = |audio: &mut Audio, stage: &str| {
        // Settle the 30 ms revive fade-in (and any bus filter transient) before measuring.
        peak(audio);
        audio.render_offline(0).expect("publish cursor");
        let pos_before = audio.voice_position(id).expect("position before measure");
        let samples = audio.render_offline(4_800).expect("offline mixer");
        assert!(
            samples.iter().all(|sample| sample.is_finite()),
            "{stage}: finite mixer output"
        );
        let left_peak = samples.iter().step_by(2).map(|s| s.abs()).fold(0.0_f32, f32::max);
        let right_peak = samples
            .iter()
            .skip(1)
            .step_by(2)
            .map(|s| s.abs())
            .fold(0.0_f32, f32::max);
        assert!(
            left_peak < 1e-4,
            "{stage}: hard-right pan must silence left channel; got {left_peak}"
        );
        assert!(
            (right_peak - expected_right).abs() < 0.001,
            "{stage}: absolute -12 dB must survive without re-applying asset offset; got {right_peak}, expected {expected_right}"
        );
        audio.render_offline(0).expect("publish cursor");
        let pos_after = audio.voice_position(id).expect("position after measure");
        let delta = pos_after - pos_before;
        assert!(
            (delta - 0.2).abs() < 0.01,
            "{stage}: 2x pitch must advance 0.2 s over 0.1 s wall time; got {delta}"
        );
    };

    audio.suspend_output_keeping_voices();
    assert!(audio.resume_output());
    assert_eq!(audio.voice_budget(), vec![(id, 3.0, true, true)]);
    assert_retained(&mut audio, "stall recovery");

    let mut layout = audio.bus_layout().clone();
    layout
        .buses
        .iter_mut()
        .find(|bus| bus.name == "Voice")
        .expect("Voice bus")
        .effects
        .push(regia_audio::BusEffect::LowPass {
            cutoff_hz: 8_000.0,
            resonance: 0.7,
        });
    audio.set_bus_layout(layout).expect("live bus rebuild");
    assert_eq!(audio.bus_rebuild_count(), 1);
    assert_eq!(audio.voice_budget(), vec![(id, 3.0, true, true)]);
    assert_retained(&mut audio, "live bus rebuild");
}

#[test]
fn live_volume_edit_clears_asset_offset_for_budget_and_rebuild() {
    let mut audio = audio();
    let boosted = asset().with_default_volume_db(24.0);
    let first = audio
        .start_asset(&boosted, PlaybackParams::default())
        .expect("first voice");
    peak(&mut audio);
    audio.set_voice_volume_db(first, -20.0, 0.0);
    peak(&mut audio);
    let louder = audio
        .start_asset(
            &asset(),
            PlaybackParams {
                volume_db: -10.0,
                ..PlaybackParams::default()
            },
        )
        .expect("second louder voice");
    audio.tick(1.0 / 60.0);
    assert!(
        audio.voice_state(louder).is_some(),
        "absolute live volume must clear asset default offset during budget ranking"
    );
    assert!(audio.voice_state(first).is_none());
    audio.stop_voice(first, Duration::ZERO);
    audio.stop_voice(louder, Duration::ZERO);
}

#[test]
fn equal_priority_emitter_and_announcer_use_live_volume_in_budget_and_rebuild() {
    use regia_audio::{AnnounceOutcome, AnnouncePriority, AnnouncerBank, AudioEmitter};
    use regia_ecs::prelude::World;

    // Attached emitter voice: live volume edit updates budget ranking before the next sync.
    let mut audio = audio();
    let mut world = World::new();
    let entity = world.spawn_empty().id();
    let emitter = AudioEmitter {
        autoplay: false,
        spatial_blend: 0.0,
        occlusion: false,
        bus: Some("World".into()),
        ..AudioEmitter::default()
    };
    let emitted = audio
        .start_emitter(entity, asset(), &emitter, 6.0)
        .expect("emitter voice");
    peak(&mut audio);
    audio.set_voice_volume_db(emitted, -40.0, 0.0);
    peak(&mut audio);
    let louder = audio
        .start_asset(&asset(), PlaybackParams::default())
        .expect("equal-priority louder voice");
    audio.tick(1.0 / 60.0);
    assert!(
        audio.voice_state(louder).is_some(),
        "emitter live volume edit must update equal-priority budget ranking"
    );
    assert!(audio.voice_state(emitted).is_none());
    audio.stop_voice(emitted, Duration::ZERO);
    audio.stop_voice(louder, Duration::ZERO);
    peak(&mut audio);

    // Announcer line: host mute survives stall recovery and live Voice bus rebuild.
    let mut announcer_audio = Audio::new(&AudioSettings {
        headless: true,
        voice_limit: Some(2),
        ..AudioSettings::default()
    });
    announcer_audio.register_announcer_bank(
        "briefing",
        AnnouncerBank::new(vec![asset()], AnnouncePriority::High),
    );
    assert_eq!(announcer_audio.announce("briefing"), AnnounceOutcome::Started);
    let announcer_id = announcer_audio.voice_budget()[0].0;
    assert!(peak(&mut announcer_audio) > 0.01, "announcer was audible");
    announcer_audio.set_voice_volume_db(announcer_id, -100.0, 0.0);
    peak(&mut announcer_audio);
    assert!(peak(&mut announcer_audio) < 1e-5, "host muted announcer");

    announcer_audio.suspend_output_keeping_voices();
    assert!(announcer_audio.resume_output());
    let stall_peak = peak(&mut announcer_audio);
    assert!(
        stall_peak < 1e-5,
        "stall recovery must keep muted announcer silent; got {stall_peak}"
    );

    let mut layout = announcer_audio.bus_layout().clone();
    layout
        .buses
        .iter_mut()
        .find(|bus| bus.name == "Voice")
        .expect("Voice bus")
        .effects
        .push(regia_audio::BusEffect::LowPass {
            cutoff_hz: 8_000.0,
            resonance: 0.7,
        });
    announcer_audio.set_bus_layout(layout).expect("live bus rebuild");
    let rebuild_peak = peak(&mut announcer_audio);
    assert!(
        rebuild_peak < 1e-5,
        "live bus rebuild must keep muted announcer silent; got {rebuild_peak}"
    );
}

// ----------------------------------------------------------- emitter host controls (rv2)
//
// Stall recovery and live bus rebuilds restart emitter voices from their component on the next
// sync, with new ids (ADR-10275), so a host control cannot outlive them there. The paths that
// keep the same voice are the AudioSync frames and a voice-budget virtualise/revive round trip
// (`revive_voice`): those are what these tests drive.

/// A 4 s 440 Hz sine at amplitude 0.2: frequency and level are both measurable.
fn sine_asset() -> SoundAsset {
    let samples = (0..192_000)
        .map(|i| (i as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.2)
        .collect::<Vec<_>>();
    SoundAsset::from_clip(&SoundClip::new(samples, 48_000).expect("valid PCM"))
}

/// Left RMS, right RMS and the left channel's frequency (positive zero crossings) over the
/// last 200 ms of 300 ms rendered: the first 100 ms settles ramps and revive fades.
fn measure(audio: &mut Audio) -> (f32, f32, f32) {
    let samples = audio.render_offline(14_400).expect("offline mixer");
    assert!(samples.iter().all(|s| s.is_finite()), "finite mixer output");
    let tail = &samples[samples.len() - 2 * 9_600..];
    let left: Vec<f32> = tail.iter().step_by(2).copied().collect();
    let right: Vec<f32> = tail.iter().skip(1).step_by(2).copied().collect();
    let rms = |c: &[f32]| (c.iter().map(|s| s * s).sum::<f32>() / c.len() as f32).sqrt();
    let crossings = left
        .windows(2)
        .filter(|pair| pair[0] <= 0.0 && pair[1] > 0.0)
        .count();
    (rms(&left), rms(&right), crossings as f32 * 5.0)
}

/// An autoplaying low-priority emitter of the sine on a one-voice budget, started by its first
/// sync; returns its voice.
fn emitter_voice(
    emitter: regia_audio::AudioEmitter,
    position: regia_core::math::Vec3,
) -> (
    Audio,
    regia_audio::SoundAssets,
    regia_audio::EmitterUpdate,
    regia_audio::SoundInstanceId,
) {
    use regia_audio::{EmitterFrame, EmitterUpdate, SoundAssets};
    let mut world = regia_ecs::prelude::World::new();
    let entity = world.spawn_empty().id();
    let mut sounds = SoundAssets::default();
    let sound = sounds.add("tone", sine_asset());
    let mut audio = audio();
    let update = EmitterUpdate {
        entity,
        emitter: regia_audio::AudioEmitter {
            sound: Some(sound),
            occlusion: false,
            priority: regia_audio::voice_priority::LOW,
            ..emitter
        },
        frame: EmitterFrame {
            position,
            ..EmitterFrame::default()
        },
    };
    audio.sync_emitter_frames(
        std::slice::from_ref(&update),
        1.0 / 60.0,
        Some(&sounds),
        None,
        None,
    );
    let budget = audio.voice_budget();
    assert_eq!(budget.len(), 1, "the emitter started one voice");
    (audio, sounds, update, budget[0].0)
}

fn sync(audio: &mut Audio, sounds: &regia_audio::SoundAssets, update: &regia_audio::EmitterUpdate) {
    audio.sync_emitter_frames(std::slice::from_ref(update), 1.0 / 60.0, Some(sounds), None, None);
}

/// Virtualises the emitter voice behind a more important one-shot on the one-voice budget,
/// then ends that one-shot so the budget revives the same emitter voice (`revive_voice`),
/// with no emitter sync in between.
fn virtualise_and_revive(audio: &mut Audio, id: regia_audio::SoundInstanceId) {
    let other = audio
        .start_asset(&asset(), PlaybackParams::default())
        .expect("a NORMAL-priority one-shot");
    audio.tick(1.0 / 60.0);
    assert!(
        audio.voice_state(id).is_none(),
        "the LOW emitter voice went virtual"
    );
    assert!(audio.voice_alive(id), "and is still tracked");
    audio.stop_voice(other, Duration::ZERO);
    for _ in 0..4 {
        audio.render_offline(480).expect("offline mixer");
        audio.tick(1.0 / 60.0);
    }
    assert!(audio.voice_state(id).is_some(), "the same emitter voice revived");
}

#[test]
fn emitter_host_pan_survives_the_next_sync_and_a_budget_revive() {
    let (mut audio, sounds, update, id) = emitter_voice(
        regia_audio::AudioEmitter {
            spatial_blend: 0.0,
            ..regia_audio::AudioEmitter::default()
        },
        regia_core::math::Vec3::ZERO,
    );
    let (left, right, _) = measure(&mut audio);
    assert!(
        left > 0.05 && right > 0.05,
        "a 2D emitter starts centred: {left} {right}"
    );
    audio.set_voice_pan(id, 1.0, 0.0);
    let assert_hard_right = |audio: &mut Audio, stage: &str| {
        let (left, right, _) = measure(audio);
        assert!(
            left < 1e-3 && right > 0.05,
            "{stage}: the host's hard-right pan must hold; left {left}, right {right}"
        );
    };
    assert_hard_right(&mut audio, "after the setter");
    for _ in 0..3 {
        sync(&mut audio, &sounds, &update);
    }
    assert_hard_right(&mut audio, "after the next AudioSync");
    virtualise_and_revive(&mut audio, id);
    sync(&mut audio, &sounds, &update);
    assert_hard_right(&mut audio, "after a budget revive and a sync");
}

#[test]
fn emitter_host_pitch_is_absolute_across_sync_and_a_budget_revive() {
    let (mut audio, sounds, update, id) = emitter_voice(
        regia_audio::AudioEmitter {
            spatial_blend: 0.0,
            pitch: 2.0,
            ..regia_audio::AudioEmitter::default()
        },
        regia_core::math::Vec3::ZERO,
    );
    sync(&mut audio, &sounds, &update);
    let (_, _, hz) = measure(&mut audio);
    assert!(
        (hz - 880.0).abs() <= 10.0,
        "AudioEmitter::pitch 2 plays 880 Hz; got {hz}"
    );
    audio.set_voice_pitch(id, 0.5, 0.0);
    let assert_rate = |audio: &mut Audio, stage: &str| {
        let (_, _, hz) = measure(audio);
        assert!(
            (hz - 220.0).abs() <= 10.0,
            "{stage}: the host's absolute 0.5 rate must play 220 Hz; got {hz}"
        );
    };
    assert_rate(&mut audio, "after the setter");
    for _ in 0..3 {
        sync(&mut audio, &sounds, &update);
    }
    assert_rate(&mut audio, "after the next AudioSync");
    // The revive alone (no sync) must play the host rate, not host x AudioEmitter::pitch.
    virtualise_and_revive(&mut audio, id);
    assert_rate(&mut audio, "after a budget revive");
    sync(&mut audio, &sounds, &update);
    assert_rate(&mut audio, "after a budget revive and a sync");
}

#[test]
fn emitter_host_volume_survives_sync_and_keeps_distance_attenuation() {
    // A distant default (fully spatial) emitter authored at -12 dB. The host's 0 dB is the
    // source level before attenuation, as for positional one-shots: +12 dB on the rendered
    // level, applied by the setter and kept by every later sync and by a budget revive.
    let (mut audio, sounds, update, id) = emitter_voice(
        regia_audio::AudioEmitter {
            volume_db: -12.0,
            ..regia_audio::AudioEmitter::default()
        },
        regia_core::math::Vec3::new(0.0, 0.0, -20.0),
    );
    sync(&mut audio, &sounds, &update);
    let (l0, r0, _) = measure(&mut audio);
    let before = l0.max(r0);
    assert!(
        before > 1e-4 && before < 0.2 * 0.25,
        "a distant -12 dB emitter is attenuated; got {before}"
    );
    audio.set_voice_volume_db(id, 0.0, 0.0);
    let want = 10.0_f32.powf(12.0 / 20.0);
    let assert_level = |audio: &mut Audio, stage: &str| {
        let (l, r, _) = measure(audio);
        let ratio = l.max(r) / before;
        assert!(
            (ratio - want).abs() < 0.05 * want,
            "{stage}: host 0 dB must be +12 dB over the -12 dB start at the same distance; ratio {ratio}, want {want}"
        );
    };
    assert_level(&mut audio, "after the setter");
    for _ in 0..3 {
        sync(&mut audio, &sounds, &update);
    }
    assert_level(&mut audio, "after the next AudioSync");
    virtualise_and_revive(&mut audio, id);
    sync(&mut audio, &sounds, &update);
    assert_level(&mut audio, "after a budget revive and a sync");
}
