// SPDX-License-Identifier: MPL-2.0
//! Known issues KI-AU-019 .. KI-AU-022 (ADR-10275): what a live bus rebuild, an output
//! recovery and a frame of voice chat keep. Headless offline mixer, fixed frame steps,
//! deterministic samples; no wall clock.

use std::time::Duration;

use regia_app::{App, Update};
use regia_audio::voice_chat::*;
use regia_audio::{
    AUDIO_BUSES_FORMAT_VERSION, AnnounceOutcome, AnnouncePriority, AnnouncerBank, Audio, AudioError,
    AudioPlugin, AudioSettings, AudioSnapshot, BusDef, BusEffect, BusLayout, BusSend, LoopRegion, MusicAsset,
    MusicStem, PlaybackParams, REVERB_BUS, SendBusDef, SendTap, SoundAsset, SoundClip,
};
use regia_ecs::prelude::*;

const RATE: u32 = 48_000;
const FRAME: f64 = 1.0 / 60.0;

// ----- helpers ---------------------------------------------------------------------------------

fn bus(name: &str, parent: Option<&str>) -> BusDef {
    BusDef {
        name: name.into(),
        parent: parent.map(str::to_string),
        volume_db: 0.0,
        mute: false,
        effects: Vec::new(),
        sends: Vec::new(),
        bypass_medium: false,
    }
}

/// `Master → Fx` and `Master → Aux`, plus a `Reverb` send bus.
fn layout(fx_effects: Vec<BusEffect>, sends: Vec<BusSend>) -> BusLayout {
    let mut fx = bus("Fx", Some("Master"));
    fx.effects = fx_effects;
    fx.sends = sends;
    BusLayout {
        version: AUDIO_BUSES_FORMAT_VERSION,
        buses: vec![bus("Master", None), fx, bus("Aux", Some("Master"))],
        send_buses: vec![SendBusDef {
            name: REVERB_BUS.into(),
            effects: vec![BusEffect::Reverb {
                feedback: 0.5,
                damping: 0.3,
                stereo_width: 1.0,
                mix: 1.0,
            }],
        }],
        snapshots: Vec::new(),
    }
}

fn audio_with(layout: BusLayout) -> Audio {
    Audio::new(&AudioSettings {
        headless: true,
        buses: layout,
        ..AudioSettings::default()
    })
}

/// Half a second of `hz` (whole cycles at 48 kHz for the test frequencies).
fn tone(hz: f32, amp: f32) -> SoundAsset {
    let len = RATE as usize / 2;
    let samples: Vec<f32> = (0..len)
        .map(|i| ((i as f32 / RATE as f32) * hz * std::f32::consts::TAU).sin() * amp)
        .collect();
    SoundAsset::from_clip(&SoundClip::new(samples, RATE).expect("sine clip"))
}

fn looping_on(bus: &str) -> PlaybackParams {
    PlaybackParams {
        bus: Some(bus.into()),
        loop_region: Some(LoopRegion {
            start_secs: 0.0,
            end_secs: None,
        }),
        ..PlaybackParams::default()
    }
}

/// Goertzel magnitude at `hz` over the left channel of interleaved stereo.
fn tone_level(frames: &[f32], hz: f32) -> f32 {
    let left: Vec<f32> = frames.iter().step_by(2).copied().collect();
    let k = std::f32::consts::TAU * hz / RATE as f32;
    let coeff = 2.0 * k.cos();
    let (mut s1, mut s2) = (0.0f32, 0.0f32);
    for &x in &left {
        let s0 = x + coeff * s1 - s2;
        s2 = s1;
        s1 = s0;
    }
    (s1 * s1 + s2 * s2 - coeff * s1 * s2).max(0.0).sqrt() / left.len().max(1) as f32
}

/// `blocks` game ticks of 1/60 s, each followed by its block of the offline mixer.
fn run(audio: &mut Audio, blocks: usize) -> Vec<f32> {
    let mut out = Vec::new();
    for _ in 0..blocks {
        audio.tick(FRAME);
        out.extend_from_slice(
            &audio
                .render_offline((f64::from(RATE) * FRAME) as usize)
                .expect("offline"),
        );
    }
    out
}

fn low_pass() -> BusEffect {
    BusEffect::LowPass {
        cutoff_hz: 8_000.0,
        resonance: 0.0,
    }
}

// ----- KI-AU-019: a live bus rebuild keeps the voices that are playing --------------------------

/// The structural mixer edits the dock makes (each rebuilds the bus tracks): from `before` to
/// `after`.
fn structural_edits() -> Vec<(&'static str, BusLayout, BusLayout)> {
    let send = || BusSend::new(REVERB_BUS, -6.0);
    vec![
        (
            "chain add",
            layout(Vec::new(), Vec::new()),
            layout(vec![low_pass()], Vec::new()),
        ),
        (
            "bypass toggle",
            layout(vec![low_pass()], Vec::new()),
            layout(vec![low_pass().with_bypass(true)], Vec::new()),
        ),
        (
            "send add",
            layout(Vec::new(), Vec::new()),
            layout(Vec::new(), vec![send()]),
        ),
        (
            "send remove",
            layout(Vec::new(), vec![send()]),
            layout(Vec::new(), Vec::new()),
        ),
        (
            "pre toggle",
            layout(Vec::new(), vec![send()]),
            layout(Vec::new(), vec![send().with_tap(SendTap::PreFader)]),
        ),
    ]
}

#[test]
fn ki_au_019_a_structural_mixer_edit_keeps_playing_voices() {
    for (edit, before, after) in structural_edits() {
        assert!(
            !before.same_tracks(&after),
            "{edit}: the edit rebuilds the tracks"
        );
        let mut audio = audio_with(before);
        let plain = audio
            .start_asset(&tone(660.0, 0.3), looping_on("Fx"))
            .expect("a plain loop");
        let persistent = audio
            .start_persistent_loop(&tone(440.0, 0.3), looping_on("Aux"))
            .expect("a persistent loop");
        let _ = run(&mut audio, 12);
        let heard = run(&mut audio, 12);
        let (plain_before, persistent_before) = (tone_level(&heard, 660.0), tone_level(&heard, 440.0));
        assert!(
            plain_before > 0.02 && persistent_before > 0.02,
            "{edit}: both heard first"
        );
        let rebuilds = audio.bus_rebuild_count();
        audio.set_bus_layout(after).expect("the edit applies");
        assert_eq!(audio.bus_rebuild_count(), rebuilds + 1, "{edit}: one rebuild");
        assert!(audio.voice_alive(plain), "{edit}: the plain voice keeps its id");
        assert!(
            audio.voice_alive(persistent),
            "{edit}: the persistent loop keeps its id"
        );
        assert_eq!(audio.persistent_loop_count(), 1, "{edit}");
        let _ = run(&mut audio, 6);
        let heard = run(&mut audio, 12);
        let (plain_after, persistent_after) = (tone_level(&heard, 660.0), tone_level(&heard, 440.0));
        assert!(
            plain_after > plain_before * 0.5,
            "{edit}: the plain loop plays on: {plain_after} vs {plain_before}"
        );
        assert!(
            persistent_after > persistent_before * 0.5,
            "{edit}: the persistent loop plays on: {persistent_after} vs {persistent_before}"
        );
    }
}

#[test]
fn ki_au_019_a_level_only_edit_is_not_a_rebuild_and_a_removed_bus_ends_its_voice() {
    let mut audio = audio_with(layout(Vec::new(), vec![BusSend::new(REVERB_BUS, -6.0)]));
    let voice = audio
        .start_asset(&tone(660.0, 0.3), looping_on("Aux"))
        .expect("a loop on Aux");
    audio
        .set_bus_layout(layout(Vec::new(), vec![BusSend::new(REVERB_BUS, -12.0)]))
        .expect("a send level");
    assert_eq!(audio.bus_rebuild_count(), 0, "a level is not a rebuild");
    let mut without_aux = layout(Vec::new(), Vec::new());
    without_aux.buses.retain(|b| b.name != "Aux");
    audio.set_bus_layout(without_aux).expect("Aux removed");
    assert_eq!(audio.bus_rebuild_count(), 1);
    let _ = run(&mut audio, 6);
    assert!(
        !audio.voice_alive(voice),
        "a voice on a removed bus has nowhere to play"
    );
    assert!(tone_level(&run(&mut audio, 12), 660.0) < 1e-4);
}

#[test]
fn ki_au_019_replacing_the_layout_drops_deleted_snapshots() {
    let mut before = layout(Vec::new(), Vec::new());
    before.snapshots = vec![AudioSnapshot::new("MutedFx").with_bus_volume("Fx", -24.0)];
    let mut audio = audio_with(before);
    audio.apply_snapshot("MutedFx").expect("snapshot applies");
    assert_eq!(audio.active_snapshot(), Some("MutedFx"));
    let fx_before = audio
        .bus_status()
        .into_iter()
        .find(|bus| bus.name == "Fx")
        .expect("Fx");
    assert_eq!(fx_before.target_db, -24.0, "the snapshot is active first");

    audio
        .set_bus_layout(layout(Vec::new(), Vec::new()))
        .expect("a layout without snapshots");

    assert_eq!(
        audio.snapshot("MutedFx"),
        None,
        "a snapshot removed from the saved layout must not stay registered"
    );
    assert_eq!(
        audio.active_snapshot(),
        None,
        "a removed snapshot must not stay applied to the new layout"
    );
    let fx_after = audio
        .bus_status()
        .into_iter()
        .find(|bus| bus.name == "Fx")
        .expect("Fx");
    assert_eq!(
        fx_after.target_db, 0.0,
        "the deleted snapshot must stop driving the new layout"
    );
    assert!(
        matches!(audio.apply_snapshot("MutedFx"), Err(AudioError::UnknownSnapshot(name)) if name == "MutedFx"),
        "a deleted snapshot must be gone"
    );
}

// ----- KI-AU-020: the vendored kira patch, and a stall recovery that keeps voices ---------------

/// FNV-1a 64 of the patched `stream_manager.rs` (`vendor/kira/REGIA-PATCHES.md`). A kira upgrade
/// that drops the patch changes these bytes: re-apply the patch, then update this value. The value
/// covers patches 1-4 (patch 4: ADR-8784; ADR-11459), patch 6 (the stream-thread hook,
/// ADR-12393) and patch 8 (the stream thread ends before `stop` returns, ADR-16176).
const PATCHED_STREAM_MANAGER_FNV1A: u64 = 0x6e33_88e8_59b0_7a1c;

fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

fn repo_file(path: &str) -> String {
    let full = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(path);
    std::fs::read_to_string(&full).unwrap_or_else(|e| panic!("read {}: {e}", full.display()))
}

#[test]
fn ki_au_020_the_vendored_kira_restart_patch_is_applied() {
    let source = repo_file("vendor/kira/src/backend/cpal/desktop/stream_manager.rs");
    // The three patch points of REGIA-PATCHES.md.
    assert!(
        source.contains("fn restart_on_default_device("),
        "patch 3 (retry the default device while idle) is missing: re-apply vendor/kira/REGIA-PATCHES.md"
    );
    assert!(
        source.matches("Regia patch").count() >= 6,
        "the `Regia patch` markers are gone: re-apply vendor/kira/REGIA-PATCHES.md"
    );
    let check = source
        .split("fn check_stream(")
        .nth(1)
        .and_then(|rest| rest.split("fn restart_on_default_device(").next())
        .expect("check_stream");
    let unwrapped = check.contains(".unwrap()")
        && check
            .split(".unwrap()")
            .any(|before| before.trim_end().ends_with(')') && before.contains("start_stream("));
    assert!(
        !unwrapped,
        "check_stream unwraps a stream restart again (an abort under panic = \"abort\", ADR-8830)"
    );
    assert_eq!(
        // Line ends normalized: a Windows checkout with `core.autocrlf` has CRLF.
        fnv1a(source.replace("\r\n", "\n").as_bytes()),
        PATCHED_STREAM_MANAGER_FNV1A,
        "vendor/kira stream_manager.rs changed: check the Regia patch is still applied, then update the pin"
    );
    // The workspace builds that copy, not the registry crate.
    let manifest = repo_file("Cargo.toml");
    assert!(
        manifest.contains("kira = { path = \"vendor/kira\""),
        "the workspace depends on the vendored kira by path"
    );
    let lock = repo_file("Cargo.lock");
    let entry = lock
        .split("[[package]]")
        .find(|p| p.contains("\nname = \"kira\"\n"))
        .expect("kira in Cargo.lock");
    assert!(
        !entry.contains("source ="),
        "Cargo.lock resolves kira from a registry, not vendor/kira: {entry}"
    );
    let patches = repo_file("vendor/kira/REGIA-PATCHES.md");
    let version = repo_file("vendor/kira/Cargo.toml")
        .lines()
        .find_map(|l| {
            l.strip_prefix("version = \"")
                .and_then(|v| v.strip_suffix('"'))
                .map(str::to_string)
        })
        .expect("vendored kira version");
    assert!(
        patches.contains(&format!("kira {version}")),
        "vendor/kira is {version} but REGIA-PATCHES.md records another version"
    );
}

#[test]
fn ki_au_020_a_stall_recovery_keeps_plain_voices_and_a_suspend_still_ends_them() {
    let mut audio = audio_with(layout(Vec::new(), Vec::new()));
    let voice = audio
        .start_asset(&tone(660.0, 0.3), looping_on("Fx"))
        .expect("a loop");
    let _ = run(&mut audio, 12);
    let before = tone_level(&run(&mut audio, 12), 660.0);
    assert!(before > 0.02);
    // The watchdog's half of the cycle (StallTarget::suspend_output_for_recovery on Audio).
    regia_audio::StallTarget::suspend_output_for_recovery(&mut audio);
    assert!(audio.output_suspended());
    assert!(audio.voice_alive(voice), "kept through the recovery's suspend");
    assert!(audio.resume_output());
    let _ = run(&mut audio, 6);
    let after = tone_level(&run(&mut audio, 12), 660.0);
    assert!(audio.voice_alive(voice));
    assert!(
        after > before * 0.5,
        "plays on after the reopen: {after} vs {before}"
    );
    // A platform suspend (Android `Suspended`) keeps its documented lifetime: the voice ends.
    audio.suspend_output();
    assert!(audio.resume_output());
    let _ = run(&mut audio, 6);
    assert!(
        !audio.voice_alive(voice),
        "an ordinary suspend still ends a plain voice"
    );
}

// ----- KI-AU-021: music comes back after an output suspension or a rebuild ---------------------

fn music_settings() -> AudioSettings {
    let mut buses = BusLayout::default_tree();
    for bus in &mut buses.buses {
        if bus.name == "Music" {
            bus.volume_db = 0.0;
        }
    }
    AudioSettings {
        headless: true,
        buses,
        ..AudioSettings::default()
    }
}

fn music_track() -> MusicAsset {
    MusicAsset::from_stems(
        "theme",
        120.0,
        4,
        vec![MusicStem {
            name: "pad".into(),
            asset: tone(220.0, 0.3),
            base_db: 0.0,
            intensity: Vec::new(),
        }],
    )
}

#[test]
fn ki_au_021_music_restarts_on_a_new_clock_after_a_suspend_and_after_a_rebuild() {
    let mut audio = Audio::new(&music_settings());
    audio
        .play_music(&music_track(), Duration::ZERO)
        .expect("music plays");
    let _ = run(&mut audio, 12);
    let before = tone_level(&run(&mut audio, 12), 220.0);
    assert!(before > 0.02, "the track is heard: {before}");
    assert!(audio.music_state().clock_secs.is_some());

    audio.suspend_output();
    assert!(audio.resume_output());
    let _ = run(&mut audio, 6);
    let after = tone_level(&run(&mut audio, 12), 220.0);
    assert!(
        after > before * 0.5,
        "the track plays again after the resume: {after} vs {before}"
    );
    assert!(
        audio.music_state().clock_secs.is_some(),
        "a clock runs again, so beat-synced transitions schedule"
    );
    assert_eq!(audio.current_music(), Some("theme"));

    let mut edited = audio.bus_layout().clone();
    let music = edited
        .buses
        .iter_mut()
        .find(|b| b.name == "Music")
        .expect("a Music bus");
    music.effects.push(low_pass());
    audio.set_bus_layout(edited).expect("a chain edit on Music");
    assert_eq!(audio.bus_rebuild_count(), 1);
    let _ = run(&mut audio, 6);
    let rebuilt = tone_level(&run(&mut audio, 12), 220.0);
    assert!(
        rebuilt > before * 0.5,
        "the track plays on after the rebuild: {rebuilt} vs {before}"
    );
    assert!(audio.music_state().clock_secs.is_some());
}

// ----- KI-AU-021 / KI-AU-019: live voice-chat streams reopen on the new mixer -------------------

#[derive(Resource, Default)]
struct Seen(Vec<VoiceChatEvent>);

fn voice_app() -> App {
    let mut app = App::new();
    app.insert_resource(AudioSettings {
        headless: true,
        ..AudioSettings::default()
    });
    app.insert_resource(VoiceChatSettings {
        quality: VoiceQuality::Narrow,
        deterministic: true,
        ..VoiceChatSettings::default()
    });
    app.add_plugins((AudioPlugin, VoiceChatPlugin { ticks_per_second: 50 }));
    with_session(&app, |s| {
        s.set_channel(2, Some(true), Some(true), None).expect("join");
    });
    app
}

fn with_session<R>(app: &App, f: impl FnOnce(&mut VoiceChatSession) -> R) -> R {
    let session = app.world().resource::<VoiceChatResource>();
    let mut guard = session.0.lock().expect("lock");
    f(&mut guard)
}

fn speak(app: &App, sender: u16, on: bool) {
    with_session(app, |s| {
        s.set_fake_speaker(sender, on.then(|| TestSource::sine(440.0, -12.0)));
    });
}

fn streams_opened(app: &App) -> u64 {
    app.world().resource::<VoiceChatOutput>().stats().streams_opened
}

fn updates(app: &mut App, n: usize) {
    for _ in 0..n {
        app.update();
    }
}

#[test]
fn ki_au_021_a_voice_chat_stream_opens_on_the_resumed_mixer_not_the_suspended_one() {
    let mut app = voice_app();
    speak(&app, 7, true);
    updates(&mut app, 12);
    assert_eq!(streams_opened(&app), 1);
    app.world_mut().resource_mut::<Audio>().suspend_output();
    updates(&mut app, 10);
    assert_eq!(
        streams_opened(&app),
        1,
        "no stream opens on a suspended device mixer (it would be dead after the resume)"
    );
    assert!(app.world_mut().resource_mut::<Audio>().resume_output());
    updates(&mut app, 10);
    assert_eq!(
        streams_opened(&app),
        2,
        "the speaker's stream reopens on the resumed mixer"
    );
    assert!(app.world().resource::<VoiceChatOutput>().senders().contains(&7));
}

#[test]
fn ki_au_019_a_voice_chat_stream_reopens_after_a_live_bus_rebuild() {
    let mut app = voice_app();
    speak(&app, 7, true);
    updates(&mut app, 12);
    assert_eq!(streams_opened(&app), 1);
    {
        let mut audio = app.world_mut().resource_mut::<Audio>();
        let mut edited = audio.bus_layout().clone();
        edited
            .buses
            .iter_mut()
            .find(|b| b.name == "Voice")
            .expect("a Voice bus")
            .effects
            .push(low_pass());
        audio.set_bus_layout(edited).expect("a chain edit on Voice");
    }
    updates(&mut app, 4);
    assert_eq!(
        streams_opened(&app),
        2,
        "the stream on the replaced Voice track is played again on the new one"
    );
}

// ----- KI-AU-022: the engine drains VoiceChatSession::take_events ------------------------------

/// Talk spurts from a fake speaker: on for `on` updates, off for `off`, `cycles` times.
fn spurts(app: &mut App, cycles: usize, on: usize, off: usize) {
    for _ in 0..cycles {
        speak(app, 7, true);
        updates(app, on);
        speak(app, 7, false);
        updates(app, off);
    }
}

#[test]
fn ki_au_022_an_undrained_event_queue_stays_bounded() {
    let mut app = voice_app();
    spurts(&mut app, 12, 30, 60);
    let left = with_session(&app, VoiceChatSession::take_events);
    assert!(
        left.len() <= 2,
        "the engine drains the queue every frame; {} events piled up for a game that never took them",
        left.len()
    );
}

fn collect_voice_events(mut reader: MessageReader<VoiceChatEvent>, mut seen: ResMut<Seen>) {
    seen.0.extend(reader.read().cloned());
}

#[test]
fn ki_au_022_events_reach_a_game_as_messages_and_take_events_still_works_before_last() {
    let mut app = voice_app();
    app.init_resource::<Seen>();
    app.add_systems(Update, collect_voice_events);
    spurts(&mut app, 3, 30, 60);
    let seen = &app.world().resource::<Seen>().0;
    let starts = seen
        .iter()
        .filter(|e| {
            matches!(
                e,
                VoiceChatEvent::SpeakerActivity {
                    sender: 7,
                    active: true,
                    ..
                }
            )
        })
        .count();
    let stops = seen
        .iter()
        .filter(|e| {
            matches!(
                e,
                VoiceChatEvent::SpeakerActivity {
                    sender: 7,
                    active: false,
                    ..
                }
            )
        })
        .count();
    assert_eq!(
        (starts, stops),
        (3, 3),
        "every talk spurt start and end: {seen:?}"
    );
    // A game that takes the events itself (before `Last`) still gets them, and they are not
    // written twice.
    let mut app = voice_app();
    app.init_resource::<Seen>();
    app.add_systems(
        Update,
        |session: Res<VoiceChatResource>, mut seen: ResMut<Seen>| {
            seen.0.extend(session.0.lock().expect("lock").take_events());
        },
    );
    spurts(&mut app, 2, 30, 60);
    let taken = app.world().resource::<Seen>().0.len();
    assert!(taken >= 4, "take_events in Update sees the spurts: {taken}");
}

#[test]
fn ki_au_019_snapshot_edits_retarget_and_restore_live_filter_cutoffs() {
    for remove in [false, true] {
        let mut initial = layout(vec![low_pass()], Vec::new());
        initial.snapshots = vec![AudioSnapshot::new("Muffled").with_filter_cutoff("Fx", 200.0)];
        let mut audio = audio_with(initial.clone());
        audio
            .start_asset(&tone(4400.0, 0.3), looping_on("Fx"))
            .expect("loop");
        run(&mut audio, 12);
        let open = tone_level(&run(&mut audio, 12), 4400.0);
        assert!(open > 0.02);
        audio.apply_snapshot("Muffled").expect("snapshot");
        run(&mut audio, 12);
        let muffled = tone_level(&run(&mut audio, 12), 4400.0);
        assert!(muffled < open * 0.05);
        if remove {
            initial.snapshots.clear();
        } else {
            initial.snapshots[0] = AudioSnapshot::new("Muffled").with_filter_cutoff("Fx", 8000.0);
        }
        audio.set_bus_layout(initial).expect("snapshot edit");
        assert_eq!(audio.bus_rebuild_count(), 0, "same filter tracks");
        run(&mut audio, 12);
        let restored = tone_level(&run(&mut audio, 12), 4400.0);
        assert!(
            restored > open * 0.9,
            "remove={remove}: {restored} vs open {open}, muffled {muffled}"
        );
    }
}

/// ADR-10275: a stall recovery keeps an announcer line virtual until the reopen. A game tick while
/// the output is still down must not treat that virtual line as finished (the announcer's "done"
/// check is "no live handle", which is also the kept-virtual state). The queued line stays queued.
#[test]
fn ki_au_020_a_tick_while_recovery_waits_does_not_finish_the_announcer() {
    let mut audio = Audio::new(&AudioSettings {
        headless: true,
        ..AudioSettings::default()
    });
    audio.register_announcer_bank(
        "call",
        AnnouncerBank::new(vec![tone(660.0, 0.4)], AnnouncePriority::Low),
    );
    audio.register_announcer_bank(
        "flavor",
        AnnouncerBank::new(vec![tone(440.0, 0.4)], AnnouncePriority::Low),
    );
    assert_eq!(audio.announce("call"), AnnounceOutcome::Started);
    assert_eq!(audio.announce("flavor"), AnnounceOutcome::Queued);
    assert_eq!(audio.announcer_queued(), Some("flavor"));
    let _ = run(&mut audio, 4);
    regia_audio::StallTarget::suspend_output_for_recovery(&mut audio);
    assert!(audio.output_suspended());
    assert_eq!(audio.announcer_queued(), Some("flavor"));
    // The device has not reopened. One frame of the game still runs.
    audio.tick(FRAME);
    assert_eq!(
        audio.announcer_queued(),
        Some("flavor"),
        "the kept announcer line was finished while it was only virtual, and the queued line started"
    );
    assert!(audio.resume_output());
    let _ = run(&mut audio, 8);
    let heard = run(&mut audio, 12);
    assert!(
        tone_level(&heard, 660.0) > 0.02,
        "the call line plays on after the reopen, not the line that was only queued"
    );
    assert!(
        tone_level(&heard, 440.0) < 0.01,
        "the queued line must not have started during the wait"
    );
}

/// ADR-10275: a voice whose bus the new layout removed ends. The live path does. An edit that
/// arrives while a recovery suspend is still down is applied on the reopen, and that reopen must
/// end the voice too (it has nowhere to play).
#[test]
fn ki_au_019_a_bus_removed_during_recovery_suspend_ends_its_voice() {
    let mut audio = audio_with(layout(Vec::new(), Vec::new()));
    let voice = audio
        .start_asset(&tone(660.0, 0.3), looping_on("Aux"))
        .expect("a loop on Aux");
    let _ = run(&mut audio, 6);
    regia_audio::StallTarget::suspend_output_for_recovery(&mut audio);
    assert!(audio.voice_alive(voice), "kept through the recovery suspend");
    let mut without_aux = layout(Vec::new(), Vec::new());
    without_aux.buses.retain(|b| b.name != "Aux");
    audio
        .set_bus_layout(without_aux)
        .expect("the layout can change while the output is down");
    assert!(audio.resume_output(), "the output reopens");
    let _ = run(&mut audio, 6);
    assert!(
        !audio.voice_alive(voice),
        "a voice on a bus the new layout removed is still tracked after the reopen"
    );
    assert!(
        tone_level(&run(&mut audio, 12), 660.0) < 1e-4,
        "the removed bus's tone is still audible"
    );
}

/// ADR-10275: media feeds re-attach when the tracks they play on are replaced. A feed that
/// registers while the output is suspended must play on the mixer the resume builds, not on the
/// tracks that resume drops (and not be discarded because the attach ran during the suspend).
#[test]
fn ki_au_019_a_media_feed_registered_while_suspended_plays_after_resume() {
    use regia_audio::media_feed::{MediaAudioRegistry, MediaFeedEntry, PcmFeed, attach_media_feeds};
    use regia_ecs::ecs::system::RunSystemOnce;

    let mut world = World::new();
    world.insert_resource(audio_with(layout(Vec::new(), Vec::new())));
    world.insert_resource(MediaAudioRegistry::default());
    {
        let mut audio = world.resource_mut::<Audio>();
        audio.suspend_output();
        assert!(audio.output_suspended());
    }
    let (mut producer, consumer) = PcmFeed::channel(1, RATE as usize).expect("a feed");
    world
        .resource_mut::<MediaAudioRegistry>()
        .register(MediaFeedEntry {
            owner: 4,
            bus: "Fx".into(),
            consumer,
            volume: 1.0,
            sample_rate: RATE,
        });
    world
        .run_system_once(attach_media_feeds)
        .expect("attach while suspended");
    assert!(
        world.resource_mut::<Audio>().resume_output(),
        "the output reopens"
    );
    let tone: Vec<f32> = (0..RATE / 10)
        .map(|i| (std::f32::consts::TAU * 1_000.0 * i as f32 / RATE as f32).sin() * 0.5)
        .collect();
    assert_eq!(producer.push(&tone), tone.len());
    let frames_before = world
        .resource::<MediaAudioRegistry>()
        .stream(4)
        .map(|h| h.frames())
        .unwrap_or(0);
    let mut out = Vec::new();
    for _ in 0..8 {
        world
            .run_system_once(attach_media_feeds)
            .expect("attach after resume");
        let mut audio = world.resource_mut::<Audio>();
        audio.tick(FRAME);
        out.extend(
            audio
                .render_offline((f64::from(RATE) * FRAME) as usize)
                .expect("offline"),
        );
    }
    let frames_after = world
        .resource::<MediaAudioRegistry>()
        .stream(4)
        .map(|h| h.frames())
        .unwrap_or(0);
    let tail = &out[out.len() / 2..];
    let sum: f32 = tail.iter().map(|s| s * s).sum();
    let rms = (sum / tail.len().max(1) as f32).sqrt();
    assert!(
        frames_after > frames_before && rms > 0.05,
        "a feed registered while suspended is silent after resume: frames {frames_before} -> {frames_after}, rms {rms}"
    );
}

#[test]
fn replacing_layout_preserves_independently_registered_snapshots_below_deleted_ones() {
    let mut before = layout(Vec::new(), Vec::new());
    before.snapshots = vec![AudioSnapshot::new("Saved").with_bus_volume("Fx", -24.0)];
    let mut audio = audio_with(before);
    audio.register_snapshot(AudioSnapshot::new("Manual").with_bus_volume("Fx", -6.0));
    audio.apply_snapshot("Manual").expect("manual applies");
    audio.apply_snapshot("Saved").expect("saved masks manual");
    audio
        .set_bus_layout(layout(Vec::new(), Vec::new()))
        .expect("replace layout");
    assert!(audio.snapshot("Saved").is_none());
    assert!(audio.snapshot("Manual").is_some());
    assert_eq!(audio.active_snapshot(), Some("Manual"));
    assert_eq!(
        audio
            .bus_status()
            .into_iter()
            .find(|bus| bus.name == "Fx")
            .expect("Fx")
            .target_db,
        -6.0
    );
}

// ----- a layout replace while output is suspended ------------------------------------------------

/// `Fx` at −100 dB with a pre-fader 0 dB send into the reverb: the reverb return is the only
/// path the `Fx` tone reaches the output on, so its level follows the live send level.
/// `Saved` (a layout snapshot) holds the send at 0 dB; `Manual` (registered by the host) drops
/// it to −6 dB.
fn send_only_layout(with_saved: bool) -> BusLayout {
    let mut l = layout(
        Vec::new(),
        vec![BusSend::new(REVERB_BUS, 0.0).with_tap(SendTap::PreFader)],
    );
    l.buses[1].volume_db = -100.0;
    if with_saved {
        l.snapshots = vec![AudioSnapshot::new("Saved").with_send_volume("Fx", REVERB_BUS, 0.0)];
    }
    l
}

fn manual_send_snapshot() -> AudioSnapshot {
    AudioSnapshot::new("Manual").with_send_volume("Fx", REVERB_BUS, -6.0)
}

/// Starts a 660 Hz loop on `Fx`, lets the reverb settle, and returns the tone's output level.
fn settled_fx_level(audio: &mut Audio) -> f32 {
    audio
        .start_asset(&tone(660.0, 0.3), looping_on("Fx"))
        .expect("a loop");
    let _ = run(audio, 30);
    tone_level(&run(audio, 12), 660.0)
}

#[test]
fn a_layout_replace_while_suspended_applies_the_revealed_snapshots_send_on_resume() {
    // No snapshot: the send plays at its layout level.
    let mut plain = audio_with(send_only_layout(false));
    let layout_level = settled_fx_level(&mut plain);
    assert!(
        layout_level > 1e-4,
        "the reverb return carries the tone: {layout_level}"
    );

    // The same replace with output live (this path retargets sends itself).
    let mut live = audio_with(send_only_layout(true));
    live.register_snapshot(manual_send_snapshot());
    live.apply_snapshot("Manual").expect("manual applies");
    live.apply_snapshot("Saved").expect("saved masks manual");
    live.set_bus_layout(send_only_layout(false))
        .expect("replace layout");
    assert_eq!(live.active_snapshot(), Some("Manual"));
    let live_level = settled_fx_level(&mut live);
    assert!(
        live_level < layout_level * 0.7,
        "the revealed −6 dB send is quieter than the layout's 0 dB: {live_level} vs {layout_level}"
    );

    // The replace while suspended: the new tree is built at resume.
    let mut suspended = audio_with(send_only_layout(true));
    suspended.register_snapshot(manual_send_snapshot());
    suspended.apply_snapshot("Manual").expect("manual applies");
    suspended.apply_snapshot("Saved").expect("saved masks manual");
    suspended.suspend_output();
    suspended
        .set_bus_layout(send_only_layout(false))
        .expect("replace layout while suspended");
    assert_eq!(suspended.active_snapshot(), Some("Manual"));
    assert!(suspended.resume_output());
    let resumed_level = settled_fx_level(&mut suspended);
    assert!(
        (resumed_level - live_level).abs() <= live_level * 0.1,
        "after resume the send follows the revealed snapshot as the live replace does: \
         {resumed_level} vs live {live_level} (layout level {layout_level})"
    );
}

#[test]
fn a_suspend_and_resume_keeps_the_active_snapshots_send_level() {
    let mut live = audio_with(send_only_layout(false));
    live.register_snapshot(manual_send_snapshot());
    live.apply_snapshot("Manual").expect("manual applies");
    let live_level = settled_fx_level(&mut live);

    let mut resumed = audio_with(send_only_layout(false));
    resumed.register_snapshot(manual_send_snapshot());
    resumed.apply_snapshot("Manual").expect("manual applies");
    resumed.suspend_output();
    assert!(resumed.resume_output());
    let resumed_level = settled_fx_level(&mut resumed);
    assert!(
        (resumed_level - live_level).abs() <= live_level * 0.1,
        "the rebuilt tree keeps the snapshot's −6 dB send: {resumed_level} vs {live_level}"
    );
}

/// `Fx` low-passed at 8 kHz in the layout; `Saved` closes it to 400 Hz, `Manual` names no
/// cutoff. Revealing `Manual` while suspended must leave the authored cutoff on the rebuilt
/// tree, not the deleted snapshot's.
#[test]
fn a_layout_replace_while_suspended_restores_the_authored_cutoff_the_revealed_snapshot_leaves() {
    let filtered = |with_saved: bool| {
        let mut l = layout(vec![low_pass()], Vec::new());
        if with_saved {
            l.snapshots = vec![AudioSnapshot::new("Saved").with_filter_cutoff("Fx", 400.0)];
        }
        l
    };
    let level = |audio: &mut Audio| {
        audio
            .start_asset(&tone(2_000.0, 0.3), looping_on("Fx"))
            .expect("a loop");
        let _ = run(audio, 12);
        tone_level(&run(audio, 12), 2_000.0)
    };
    let mut open = audio_with(filtered(false));
    let open_level = level(&mut open);
    let mut closed = audio_with(filtered(true));
    closed.apply_snapshot("Saved").expect("saved applies");
    let closed_level = level(&mut closed);
    assert!(
        closed_level < open_level * 0.5,
        "the 400 Hz snapshot cutoff is audible: {closed_level} vs {open_level}"
    );

    let mut audio = audio_with(filtered(true));
    audio.register_snapshot(AudioSnapshot::new("Manual").with_bus_volume("Fx", 0.0));
    audio.apply_snapshot("Manual").expect("manual applies");
    audio.apply_snapshot("Saved").expect("saved masks manual");
    audio.suspend_output();
    audio
        .set_bus_layout(filtered(false))
        .expect("replace layout while suspended");
    assert!(audio.resume_output());
    let resumed_level = level(&mut audio);
    assert!(
        (resumed_level - open_level).abs() <= open_level * 0.1,
        "the authored 8 kHz cutoff is back: {resumed_level} vs open {open_level}"
    );
}
