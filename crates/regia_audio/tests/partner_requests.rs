// SPDX-License-Identifier: MPL-2.0
//! Fixed-step offline mixer regressions.
use std::time::Duration;

use regia_audio::{
    Audio, AudioEmitter, AudioSettings, MusicAsset, MusicStem, PlaybackParams, SoundAsset, SoundClip,
};
use regia_core::math::Vec3;

fn audio(limit: usize) -> Audio {
    Audio::new(&AudioSettings {
        headless: true,
        voice_limit: Some(limit),
        ..AudioSettings::default()
    })
}

fn asset() -> SoundAsset {
    SoundAsset::from_clip(&SoundClip::new(vec![0.1; 48_000], 48_000).expect("valid PCM"))
}

fn render(audio: &mut Audio, frames: usize) -> Vec<f32> {
    audio.render_offline(frames).expect("offline")
}

#[test]
fn zero_fade_bus_levels_scale_every_sample_without_tick() {
    let mut reference = audio(32);
    reference
        .start_asset(&asset(), PlaybackParams::on_bus("World"))
        .expect("start");
    let full = render(&mut reference, 960);
    let mut scaled = audio(32);
    scaled
        .set_bus_volume("Master", -6.020_6, Duration::ZERO)
        .expect("master");
    scaled
        .set_bus_volume("World", -10.457_575, Duration::ZERO)
        .expect("world");
    scaled
        .start_asset(&asset(), PlaybackParams::on_bus("World"))
        .expect("start");
    let samples = render(&mut scaled, 960);
    for (i, (&actual, &expected)) in samples.iter().zip(&full).enumerate() {
        assert!(
            (actual - expected * 0.15).abs() < 1e-5,
            "sample {i}: {actual} vs {expected}"
        );
    }
}

#[test]
fn positional_onset_obeys_gain_for_large_and_small_callbacks() {
    let emitter = AudioEmitter {
        min_distance: 15.0,
        max_distance: 100.0,
        occlusion: false,
        ..AudioEmitter::default()
    };
    for step in [480, 12_000] {
        let mut near = audio(32);
        let mut far = audio(32);
        // Music bypasses medium delay/filters, isolating the source's distance attenuation.
        for (audio, distance) in [(&mut near, 15.0), (&mut far, 30.0)] {
            audio
                .start_asset_at(
                    &asset(),
                    PlaybackParams::on_bus("Music"),
                    Vec3::NEG_Z * distance,
                    &emitter,
                )
                .expect("start");
        }
        let a = render(&mut near, step);
        let b = render(&mut far, step);
        assert!(a.iter().any(|s| s.abs() > 0.01));
        for (i, (&full, &attenuated)) in a.iter().zip(&b).enumerate() {
            assert!(
                (attenuated - full * 0.5).abs() < 1e-5,
                "step {step}, sample {i}: {attenuated} vs {full}"
            );
        }
    }
}

fn music() -> MusicAsset {
    MusicAsset::from_stems(
        "mission",
        120.0,
        4,
        vec![MusicStem {
            name: "bed".into(),
            asset: asset(),
            base_db: 0.0,
            intensity: Vec::new(),
        }],
    )
}

#[test]
fn music_restarts_after_resume_on_a_fresh_clock() {
    let mut audio = audio(32);
    audio.play_music(&music(), Duration::ZERO).expect("music");
    render(&mut audio, 4800);
    audio.suspend_output();
    assert!(audio.resume_output());
    assert_eq!(audio.current_music(), Some("mission"));
    let samples = render(&mut audio, 4800);
    assert!(samples.iter().any(|s| s.abs() > 0.001));
    assert!(audio.music_state().clock_secs.is_some());
}

#[test]
fn priorities_displace_real_voices_and_protected_speech_survives_bursts() {
    let mut audio = audio(2);
    let speech = audio
        .start_asset_protected(&asset(), PlaybackParams::on_bus("Voice"))
        .expect("speech");
    let low = audio
        .start_asset(&asset(), PlaybackParams::default())
        .expect("low");
    let high = audio
        .start_asset(
            &asset(),
            PlaybackParams {
                priority: Some(2.0),
                ..PlaybackParams::default()
            },
        )
        .expect("high");
    assert!(audio.voice_state(speech).is_some());
    assert!(audio.voice_state(low).is_none());
    assert!(audio.voice_state(high).is_some());
    audio.set_voice_priority(low, 4.0).expect("priority");
    audio.tick(1.0 / 60.0);
    assert!(audio.voice_state(low).is_some());
    assert!(audio.voice_state(high).is_none());
    for _ in 0..12 {
        audio
            .start_asset(
                &asset(),
                PlaybackParams {
                    priority: Some(1_000_000.0),
                    ..PlaybackParams::default()
                },
            )
            .expect("burst");
        assert!(audio.voice_state(speech).is_some());
        assert_eq!(audio.real_voice_count(), 2);
    }
    audio.pause_voice(speech, Duration::ZERO);
    render(&mut audio, 128);
    assert!(audio.voice_state(speech).is_some());
    audio.stop_voice(speech, Duration::ZERO);
    let replacement = audio
        .start_asset_protected(&asset(), PlaybackParams::on_bus("Voice"))
        .expect("replacement");
    assert_ne!(speech, replacement);
}

#[test]
fn protected_admission_preserves_hard_cap_and_releases_finished_reservations() {
    let mut audio = audio(1);
    let first = audio
        .start_asset_protected(&asset(), PlaybackParams::on_bus("Voice"))
        .expect("first");
    assert!(
        audio
            .start_asset_protected(&asset(), PlaybackParams::default())
            .is_err()
    );
    assert_eq!(audio.real_voice_count(), 1);
    assert!(audio.voice_state(first).is_some());
    render(&mut audio, 48_256);
    // Completion frees the hard-cap slot even before the next engine frame.
    audio
        .start_asset_protected(&asset(), PlaybackParams::on_bus("Voice"))
        .expect("completed reservation released");
    assert_eq!(audio.real_voice_count(), 1);
    audio.suspend_output();
    assert!(
        audio
            .start_asset_protected(&asset(), PlaybackParams::default())
            .is_err()
    );
}

#[test]
fn a_failed_music_restart_reports_none_instead_of_a_dead_track() {
    let mut audio = audio(32);
    audio.play_music(&music(), Duration::ZERO).expect("music");
    audio.suspend_output();
    let mut layout = audio.bus_layout().clone();
    layout.buses.retain(|bus| bus.name != "Music");
    audio.set_bus_layout(layout).expect("layout without music");
    assert!(audio.resume_output());
    assert_eq!(audio.current_music(), None);
    assert_eq!(audio.music_state().track, None);
    assert!(audio.music_state().pending.is_none());
    assert!(audio.music_state().clock_secs.is_none());
}

#[test]
fn positional_cue_keeps_authored_level_far_cutoff_and_flat_reuse() {
    use regia_audio::{CueEntry, SoundCue};
    let mut cue = SoundCue::new(
        "impact",
        vec![CueEntry {
            asset: asset().with_default_volume_db(-3.0),
            weight: 1.0,
        }],
    );
    cue.bus = Some("Music".into());
    cue.volume_db = -6.0;
    let emitter = AudioEmitter {
        min_distance: 15.0,
        max_distance: 100.0,
        volume_db: -3.0,
        occlusion: false,
        ..AudioEmitter::default()
    };
    let mut flat = audio(32);
    let mut distant = audio(32);
    flat.register_cue(cue.clone());
    distant.register_cue(cue.clone());
    flat.play_cue("impact").expect("flat");
    let id = distant
        .play_cue_at("impact", Vec3::NEG_Z * 30.0, &emitter)
        .expect("positional")
        .expect("audible");
    let full = render(&mut flat, 12_000);
    let attenuated = render(&mut distant, 12_000);
    let ratio = 0.5 * regia_audio::db_to_gain(-3.0);
    for (&a, &b) in full.iter().zip(&attenuated) {
        assert!((b - a * ratio).abs() < 1e-5);
    }
    assert!(
        distant
            .play_cue_at("impact", Vec3::NEG_Z * 101.0, &emitter)
            .expect("cutoff")
            .is_none()
    );
    distant.stop_voice(id, Duration::ZERO);
    // Process the existing 10 ms declick tail before measuring the next independent play.
    render(&mut distant, 960);
    // Starting flat after a positional play uses the unchanged shared cue/asset levels.
    distant.play_cue("impact").expect("flat reuse");
    let reused = render(&mut distant, 12_000);
    assert!(full.iter().zip(&reused).all(|(a, b)| (a - b).abs() < 1e-5));
}

#[test]
fn emitter_priority_changes_without_restarting_its_voice() {
    use regia_audio::{EmitterFrame, EmitterUpdate, SoundAssets};
    use regia_ecs::prelude::World;
    let mut world = World::new();
    let entity = world.spawn_empty().id();
    let mut sounds = SoundAssets::default();
    let sound = sounds.add("loop", asset());
    let mut audio = audio(1);
    let mut update = EmitterUpdate {
        entity,
        emitter: AudioEmitter {
            sound: Some(sound),
            priority: 0.0,
            spatial_blend: 0.0,
            occlusion: false,
            bus: Some("Music".into()),
            ..AudioEmitter::default()
        },
        frame: EmitterFrame::default(),
    };
    audio.sync_emitter_frames(&[update.clone()], 0.0, Some(&sounds), None, None);
    let id = audio.voice_budget()[0].0;
    let other = audio
        .start_asset(&asset(), PlaybackParams::default())
        .expect("other");
    assert!(audio.voice_state(id).is_none());
    update.emitter.priority = 5.0;
    audio.sync_emitter_frames(&[update], 0.0, Some(&sounds), None, None);
    audio.tick(1.0 / 60.0);
    assert!(audio.voice_state(id).is_some());
    assert!(audio.voice_state(other).is_none());
    assert!(audio.voice_budget().iter().any(|v| v.0 == id && v.1 == 5.0));
}

#[test]
fn protected_speech_survives_stall_recovery_with_its_id_and_priority() {
    let mut audio = audio(1);
    let id = audio
        .start_asset_protected(
            &asset(),
            PlaybackParams {
                priority: Some(8.0),
                ..PlaybackParams::on_bus("Voice")
            },
        )
        .expect("speech");
    render(&mut audio, 480);
    audio.suspend_output_keeping_voices();
    assert!(audio.resume_output());
    assert_eq!(audio.voice_budget(), vec![(id, 8.0, true, true)]);
    assert!(render(&mut audio, 4800).iter().any(|s| s.abs() > 0.001));
    assert_eq!(audio.real_voice_count(), 1);
    audio.suspend_output();
    assert!(audio.resume_output());
    assert!(!audio.voice_alive(id), "platform suspend ends transient speech");
}

#[test]
fn positional_revival_keeps_source_and_distance_gain_exactly_once() {
    let source = asset().with_default_volume_db(-3.0);
    let emitter = AudioEmitter {
        min_distance: 15.0,
        max_distance: 100.0,
        occlusion: false,
        ..AudioEmitter::default()
    };
    let params = PlaybackParams {
        volume_db: -6.0,
        ..PlaybackParams::on_bus("Music")
    };
    let mut displaced = audio(1);
    let id = displaced
        .start_asset_at(&source, params.clone(), Vec3::NEG_Z * 30.0, &emitter)
        .expect("positional")
        .expect("audible");
    let other = displaced
        .start_asset(
            &asset(),
            PlaybackParams {
                priority: Some(4.0),
                ..PlaybackParams::default()
            },
        )
        .expect("other");
    assert!(displaced.voice_state(id).is_none());
    displaced.tick(0.1);
    displaced.stop_voice(other, Duration::ZERO);
    displaced.tick(1.0 / 60.0);
    assert!(displaced.voice_state(id).is_some());
    let revived = render(&mut displaced, 12_000);
    let mut reference = audio(1);
    reference
        .start_asset(
            &source,
            PlaybackParams {
                volume_db: params.volume_db + regia_audio::gain_to_db(0.5),
                fade_in: Some(Duration::from_millis(30)),
                ..params
            },
        )
        .expect("reference");
    let expected = render(&mut reference, 12_000);
    for (i, (&a, &b)) in revived.iter().zip(&expected).enumerate() {
        assert!((a - b).abs() < 1e-5, "revived sample {i}: {a} vs {b}");
    }
}

#[test]
fn failed_music_restart_after_live_bus_removal_leaves_no_untracked_loop() {
    let mut audio = audio(32);
    audio.play_music(&music(), Duration::ZERO).expect("music");
    assert!(render(&mut audio, 4800).iter().any(|s| s.abs() > 0.001));
    let mut layout = audio.bus_layout().clone();
    layout.buses.retain(|bus| bus.name != "Music");
    audio.set_bus_layout(layout).expect("live layout without Music");
    assert_eq!(audio.current_music(), None);
    // Drain the normal declick tail, then check a full callback of silence.
    render(&mut audio, 960);
    let samples = render(&mut audio, 4800);
    assert!(
        samples.iter().all(|s| s.abs() < 1e-5),
        "no old looping stem remains after failed recovery"
    );
}

#[test]
fn completed_speech_does_not_virtualize_the_next_ordinary_voice_before_tick() {
    let mut audio = audio(1);
    let speech = audio
        .start_asset_protected(&asset(), PlaybackParams::on_bus("Voice"))
        .expect("speech");
    render(&mut audio, 48_256);
    let effect = audio
        .start_asset(&asset(), PlaybackParams::default())
        .expect("effect");
    assert!(
        audio.voice_state(effect).is_some(),
        "completed protection cannot consume the next play's slot"
    );
    assert_eq!(audio.real_voice_count(), 1);
    assert!(!audio.voice_alive(speech));
}

#[test]
fn layout_snapshot_edits_retarget_levels_and_preserve_host_registered_snapshots() {
    use regia_audio::AudioSnapshot;
    let mut audio = audio(32);
    audio.register_snapshot(AudioSnapshot::new("host").with_bus_volume("World", -9.0));
    audio.apply_snapshot("host").expect("host snapshot");
    let mut layout = audio.bus_layout().clone();
    layout.snapshots = vec![AudioSnapshot::new("saved").with_bus_volume("World", -24.0)];
    audio.set_bus_layout(layout.clone()).expect("saved snapshot");
    audio.apply_snapshot("saved").expect("saved active");
    layout.snapshots[0] = AudioSnapshot::new("saved").with_bus_volume("World", -12.0);
    audio.set_bus_layout(layout.clone()).expect("edit saved snapshot");
    assert_eq!(audio.active_snapshot(), Some("saved"));
    let target = |audio: &Audio| {
        audio
            .bus_status()
            .into_iter()
            .find(|bus| bus.name == "World")
            .expect("World")
            .target_db
    };
    assert_eq!(target(&audio), -12.0, "an edited active snapshot retargets");
    layout.snapshots.clear();
    audio.set_bus_layout(layout).expect("remove saved snapshot");
    assert!(audio.snapshot("saved").is_none());
    assert!(audio.snapshot("host").is_some());
    assert_eq!(audio.active_snapshot(), Some("host"));
    assert_eq!(target(&audio), -9.0, "the surviving host snapshot takes over");
}

#[test]
fn zero_fade_bus_changes_scale_every_sample_during_active_playback_without_tick() {
    let mut reference = audio(32);
    let mut scaled = audio(32);
    for audio in [&mut reference, &mut scaled] {
        audio
            .start_asset(&asset(), PlaybackParams::on_bus("World"))
            .expect("start");
        render(audio, 960);
    }
    scaled
        .set_bus_volume("World", -6.020_6, Duration::ZERO)
        .expect("instant live change");
    let full = render(&mut reference, 960);
    let changed = render(&mut scaled, 960);
    for (i, (&actual, &expected)) in changed.iter().zip(&full).enumerate() {
        assert!(
            (actual - expected * 0.5).abs() < 1e-5,
            "active sample {i}: {actual} vs {expected}"
        );
    }
}

#[test]
fn cancelling_audible_speech_frees_its_slot_before_replacement_without_tick() {
    let mut audio = audio(1);
    let first = audio
        .start_asset_protected(&asset(), PlaybackParams::on_bus("Voice"))
        .expect("first line");
    assert!(render(&mut audio, 960).iter().any(|sample| sample.abs() > 0.001));
    audio.stop_voice(first, Duration::ZERO);
    let next = audio
        .start_asset_protected(&asset(), PlaybackParams::on_bus("Voice"))
        .expect("replacement before tick");
    assert_ne!(first, next);
    assert_eq!(audio.real_voice_count(), 1);
    assert!(!audio.voice_alive(first));
    assert_eq!(audio.voice_budget(), vec![(next, 3.0, true, true)]);
    assert!(render(&mut audio, 960).iter().any(|sample| sample.abs() > 0.001));
}
