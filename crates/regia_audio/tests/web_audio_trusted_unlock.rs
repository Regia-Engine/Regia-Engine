// SPDX-License-Identifier: MPL-2.0
//! `web_audio_trusted_unlock`, platform-neutral half (spec 141 § 6, plan W05, ADR-11330).
//!
//! The browser half (a real trusted key/pointer gesture resuming the actual WebAudio context, and
//! a synthetic DOM event failing to) needs a headed browser with trusted input on desktop
//! hosts. This half drives the real [`Audio`] mixer on
//! the offline backend through the same [`AudioUnlock`] state machine the browser glue uses, with
//! fixed drain steps (no clocks): one-shots queued while locked never burst on unlock, stale ones
//! are discarded and counted, and only a trusted activation unlocks.

use regia_app::App;
use regia_audio::{
    ActivationKind, ActivationRefusal, Audio, AudioPlugin, AudioSettings, AudioUnlock, OneShotHoldBounds,
    PlaybackParams, SoundAsset, SoundClip, UnlockAction, UnlockPhase,
};
use regia_platform::SurfacesHidden;

fn headless() -> Audio {
    Audio::new(&AudioSettings {
        headless: true,
        ..AudioSettings::default()
    })
}

fn blip() -> SoundAsset {
    let clip = SoundClip::new(vec![0.01; 480], 48_000).expect("a non-empty clip");
    SoundAsset::from_clip(&clip)
}

/// Mirrors what the browser glue does once per frame: the hold follows the state machine.
fn frame(audio: &mut Audio, unlock: &AudioUnlock) {
    audio.set_activation_locked(unlock.audio_locked());
    audio.drain();
}

#[test]
fn web_audio_trusted_unlock_holds_until_a_trusted_gesture_and_never_bursts() {
    let mut audio = headless();
    audio.set_one_shot_hold_bounds(OneShotHoldBounds {
        capacity: 16,
        max_age_frames: 4,
        max_release: 3,
    });
    let mut unlock = AudioUnlock::new();
    let asset = blip();

    // Ten locked frames, one one-shot each (an intro UI's clicks, say).
    for _ in 0..10 {
        audio
            .play_asset(&asset, PlaybackParams::on_bus("Sfx"))
            .expect("enqueue");
        frame(&mut audio, &unlock);
    }
    assert_eq!(audio.played_count(), 0, "nothing reaches a locked output");
    assert_eq!(audio.held_one_shots(), 10);

    // A synthetic (agent/script) click cannot unlock.
    assert_eq!(
        unlock.on_activation(ActivationKind::Synthetic),
        Err(ActivationRefusal::Synthetic)
    );
    frame(&mut audio, &unlock);
    assert_eq!(audio.played_count(), 0, "synthetic activation plays nothing");

    // A trusted gesture asks for a resume; until it settles the output stays locked.
    let Ok(UnlockAction::RequestResume { attempt }) = unlock.on_activation(ActivationKind::Trusted) else {
        panic!("a trusted gesture must request a resume");
    };
    frame(&mut audio, &unlock);
    assert_eq!(audio.played_count(), 0, "still resuming");

    // The resume settles running: the next drain starts only fresh, newest one-shots.
    assert_eq!(unlock.on_resume_settled(attempt, true), UnlockAction::None);
    audio
        .play_asset(&asset, PlaybackParams::on_bus("Sfx"))
        .expect("enqueue");
    frame(&mut audio, &unlock);
    // Drain frames 1..=10 held one each; frames 11, 12 were empty; release is at frame 13.
    // Max age 4 keeps frames 9 and 10 (13 - 9 = 4); both fit max_release 3. Plus the new play.
    assert_eq!(
        audio.played_count(),
        3,
        "two fresh held one-shots and this frame's play"
    );
    assert_eq!(audio.held_one_shots(), 0);
    assert_eq!(
        audio.discarded_held_one_shots(),
        8,
        "stale one-shots counted, not played"
    );

    let status = unlock.status(None, audio.held_one_shots(), audio.discarded_held_one_shots());
    assert!(!status.audio_locked);
    assert_eq!(status.phase, UnlockPhase::Running);
    assert_eq!(status.synthetic_refusals, 1);
}

#[test]
fn web_audio_trusted_unlock_denial_then_retry_keeps_the_hold_bounded() {
    let mut audio = headless();
    audio.set_one_shot_hold_bounds(OneShotHoldBounds {
        capacity: 4,
        max_age_frames: 100,
        max_release: 2,
    });
    let mut unlock = AudioUnlock::new();
    let asset = blip();
    let Ok(UnlockAction::RequestResume { attempt }) = unlock.on_activation(ActivationKind::Trusted) else {
        panic!("first trusted gesture resumes");
    };
    assert_eq!(
        unlock.on_resume_settled(attempt, false),
        UnlockAction::NeedGesture
    );
    for _ in 0..6 {
        audio
            .play_asset(&asset, PlaybackParams::on_bus("Sfx"))
            .expect("enqueue");
        frame(&mut audio, &unlock);
    }
    assert_eq!(audio.held_one_shots(), 4, "capacity bound while denied");
    assert_eq!(audio.played_count(), 0);
    let Ok(UnlockAction::RequestResume { attempt }) = unlock.on_activation(ActivationKind::Trusted) else {
        panic!("the retry gesture resumes");
    };
    assert_eq!(unlock.on_resume_settled(attempt, true), UnlockAction::None);
    frame(&mut audio, &unlock);
    assert_eq!(
        audio.played_count(),
        2,
        "release bound: only the two newest start"
    );
    assert_eq!(audio.discarded_held_one_shots(), 4);
    assert_eq!(unlock.status(None, 0, 0).denials, 1);
}

#[test]
fn web_audio_interruption_holds_instead_of_bursting_on_resume() {
    let mut audio = headless();
    let mut unlock = AudioUnlock::new();
    let asset = blip();
    let Ok(UnlockAction::RequestResume { attempt }) = unlock.on_activation(ActivationKind::Trusted) else {
        panic!("resume");
    };
    unlock.on_resume_settled(attempt, true);
    audio
        .play_asset(&asset, PlaybackParams::on_bus("Sfx"))
        .expect("enqueue");
    frame(&mut audio, &unlock);
    assert_eq!(audio.played_count(), 1, "running output plays immediately");

    // The browser suspends the context (interruption) for 60 frames of gameplay sounds.
    assert_eq!(unlock.on_context_state(false), UnlockAction::NeedGesture);
    for _ in 0..60 {
        audio
            .play_asset(&asset, PlaybackParams::on_bus("Sfx"))
            .expect("enqueue");
        frame(&mut audio, &unlock);
    }
    let bounds = audio.one_shot_hold_bounds();
    assert_eq!(
        audio.held_one_shots(),
        bounds.capacity,
        "bounded during the interruption"
    );
    let Ok(UnlockAction::RequestResume { attempt }) = unlock.on_activation(ActivationKind::Trusted) else {
        panic!("re-enable after interruption");
    };
    unlock.on_resume_settled(attempt, true);
    frame(&mut audio, &unlock);
    let started = audio.played_count() - 1;
    assert!(
        started as usize <= bounds.max_release,
        "no burst after the interruption: {started} started, bound {}",
        bounds.max_release
    );
    assert_eq!(
        started, bounds.max_release as u64,
        "the newest fresh ones still play"
    );
}

/// Native integration regression (ADR-11678): drives the real `AudioPlugin` +
/// `audio_output_gate` (`SurfacesHidden`) alongside [`AudioUnlock`]. Hiding the page suspends the
/// output stream (closing the browser context); showing the page before the gate rebuilds the
/// stream must defer the permitted auto-resume instead of calling `resume()` on a dead context,
/// then resume without an extra gesture once `audio_output_gate` rebuilds the stream, and still
/// relock on a following interruption.
#[test]
fn web_audio_hide_output_gate_rebuild_resumes_without_gesture_and_relocks() {
    let mut app = App::new();
    app.insert_resource(AudioSettings {
        headless: true,
        ..AudioSettings::default()
    });
    app.insert_resource(SurfacesHidden(false));
    app.add_plugins(AudioPlugin);
    app.update();

    let asset = blip();
    let mut unlock = AudioUnlock::new();
    let mut seen_generation = app.world().resource::<Audio>().output_generation();

    // 1. Initial trusted unlock.
    let Ok(UnlockAction::RequestResume { attempt }) = unlock.on_activation(ActivationKind::Trusted) else {
        panic!("initial trusted gesture must resume");
    };
    assert_eq!(unlock.on_resume_settled(attempt, true), UnlockAction::None);
    app.world_mut()
        .resource_mut::<Audio>()
        .set_activation_locked(unlock.audio_locked());
    app.world_mut()
        .resource_mut::<Audio>()
        .play_asset(&asset, PlaybackParams::on_bus("Sfx"))
        .expect("enqueue");
    app.update();
    assert_eq!(app.world().resource::<Audio>().played_count(), 1);

    // 2. Page hides: visibility handler fires first, then `SurfacesHidden(true)` triggers
    //    `audio_output_gate` -> `suspend_output()` (output_generation advances).
    assert_eq!(unlock.on_visibility(true), UnlockAction::RequestSuspend);
    app.world_mut().resource_mut::<SurfacesHidden>().0 = true;
    app.update();
    {
        let audio = app.world().resource::<Audio>();
        assert!(audio.output_suspended(), "output gate suspended the stream");
        let generation = audio.output_generation();
        assert_ne!(generation, seen_generation);
        seen_generation = generation;
    }
    assert_eq!(unlock.on_output_lost(), UnlockAction::None);
    assert_eq!(unlock.phase(), UnlockPhase::Hidden);

    // 3. Page shows BEFORE the show frame runs `audio_output_gate`: auto-resume is deferred
    //    instead of hitting the closed context and recording a false denial.
    assert_eq!(unlock.on_visibility(false), UnlockAction::None);
    assert_eq!(unlock.phase(), UnlockPhase::Locked);
    assert_eq!(unlock.status(None, 0, 0).denials, 0);

    // One-shots queued while waiting for the rebuild are held, not played.
    {
        let mut audio = app.world_mut().resource_mut::<Audio>();
        audio.set_activation_locked(unlock.audio_locked());
        audio
            .play_asset(&asset, PlaybackParams::on_bus("Sfx"))
            .expect("enqueue");
    }

    // 4. Show frame: `SurfacesHidden(false)` lets `audio_output_gate` call `resume_output()`.
    app.world_mut().resource_mut::<SurfacesHidden>().0 = false;
    app.update();
    {
        let audio = app.world().resource::<Audio>();
        assert!(!audio.output_suspended(), "output gate rebuilt the stream");
        let generation = audio.output_generation();
        assert_ne!(generation, seen_generation);
        seen_generation = generation;
        assert_eq!(audio.played_count(), 1, "still held until resumed");
        assert_eq!(audio.held_one_shots(), 1);
    }

    // Replacement context arrives suspended -> deferred permitted auto-resume fires with NO
    // extra user gesture.
    let UnlockAction::RequestResume { attempt } = unlock.on_output_replaced(false) else {
        panic!("expected deferred permitted auto-resume on replacement context");
    };
    assert_eq!(unlock.on_resume_settled(attempt, true), UnlockAction::None);
    assert_eq!(unlock.phase(), UnlockPhase::Running);
    assert_eq!(unlock.status(None, 0, 0).denials, 0);

    app.world_mut()
        .resource_mut::<Audio>()
        .set_activation_locked(unlock.audio_locked());
    app.update();
    assert_eq!(
        app.world().resource::<Audio>().played_count(),
        2,
        "held one-shot plays once rebuilt context resumes"
    );

    // 5. Following interruption on the rebuilt context relocks cleanly.
    assert_eq!(unlock.on_context_state(false), UnlockAction::NeedGesture);
    assert_eq!(unlock.phase(), UnlockPhase::Locked);
    assert_eq!(unlock.status(None, 0, 0).interruptions, 1);
    assert_eq!(
        seen_generation,
        app.world().resource::<Audio>().output_generation()
    );
}
