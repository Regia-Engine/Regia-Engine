// SPDX-License-Identifier: MPL-2.0
//! A priority regression that compiles against the pre-R73 facade as well as the fix.
use super::*;

#[test]
fn higher_priority_virtual_voice_displaces_a_lower_priority_real_voice() {
    let mut audio = Audio::new(&AudioSettings {
        headless: true,
        voice_limit: Some(1),
        ..AudioSettings::default()
    });
    let clip = SoundClip::new(vec![0.1; 48_000], 48_000).expect("PCM");
    let asset = SoundAsset::from_clip(&clip);
    let first = audio
        .start_asset(
            &asset,
            PlaybackParams {
                loop_region: Some(LoopRegion {
                    start_secs: 0.0,
                    end_secs: None,
                }),
                ..PlaybackParams::default()
            },
        )
        .expect("first");
    audio.render_offline(4800).expect("offline");
    audio.render_offline(4800).expect("offline");
    let previous_cursor = audio.voice_position(first).expect("loop cursor");
    assert!(previous_cursor >= 0.09);
    audio.voices.get_mut(first).expect("first voice").priority = 0.0;
    let second = audio
        .start_asset(&asset, PlaybackParams::default())
        .expect("second");
    let (virtual_id, real_id) = if audio.voice_state(first).is_none() {
        (first, second)
    } else {
        (second, first)
    };
    assert_eq!(virtual_id, first, "the lower-priority loop was displaced");
    assert!(audio.voice_state(real_id).is_some());
    audio.tick(0.1);
    audio.voices.get_mut(virtual_id).expect("virtual voice").priority = 5.0;
    audio.voices.get_mut(real_id).expect("real voice").priority = 1.0;
    audio.tick(1.0 / 60.0);
    assert!(
        audio.voice_state(virtual_id).is_some(),
        "higher-priority virtual voice must revive"
    );
    assert!(
        audio.voice_state(real_id).is_none(),
        "lower-priority real voice must yield its slot"
    );
    assert_eq!(audio.real_voice_count(), 1);
    assert!(
        audio.voice_position(first).expect("revived loop cursor") >= previous_cursor + 0.1 - 1e-6,
        "priority revival keeps the advanced cursor instead of restarting the loop"
    );
}

/// Two looping voices of equal priority at a full budget whose levels cross every frame (a
/// listener or an emitter moving between them): the old reconcile never let a virtual voice
/// displace a real one, the joint ranking swaps them on every crossing, and each swap stops the
/// real voice with no fade (`VoiceEntry::virtualise`). Level breaks ties between voices that are
/// both waiting; it does not cut a playing voice of the same priority.
#[test]
fn review_b_equal_priority_voices_at_the_budget_edge_do_not_swap_every_frame() {
    let mut audio = Audio::new(&AudioSettings {
        headless: true,
        voice_limit: Some(1),
        ..AudioSettings::default()
    });
    let clip = SoundClip::new(vec![0.1; 48_000], 48_000).expect("PCM");
    let asset = SoundAsset::from_clip(&clip);
    let looped = PlaybackParams {
        loop_region: Some(LoopRegion {
            start_secs: 0.0,
            end_secs: None,
        }),
        ..PlaybackParams::default()
    };
    let a = audio.start_asset(&asset, looped.clone()).expect("a");
    let b = audio.start_asset(&asset, looped).expect("b");
    audio.tick(1.0 / 60.0);
    let real_of = |audio: &Audio| if audio.voice_state(a).is_some() { a } else { b };
    let mut real = real_of(&audio);
    let mut swaps = 0;
    for frame in 0..20 {
        let (up, down) = if frame % 2 == 0 { (a, b) } else { (b, a) };
        audio.voices.get_mut(up).expect("voice").base_volume_db = 0.05;
        audio.voices.get_mut(down).expect("voice").base_volume_db = -0.05;
        audio.tick(1.0 / 60.0);
        assert_eq!(audio.real_voice_count(), 1);
        let now = real_of(&audio);
        swaps += usize::from(now != real);
        real = now;
    }
    assert!(swaps <= 1, "{swaps} hard-cut swaps in 20 frames");
}

/// The tick takes an announcer voice without a live handle as finished (`announcer_done`): it
/// clears `announcer_voice`, releases the duck and starts the queued line. A line the budget
/// virtualised (protected speech, a higher-priority voice, the joint ranking) is still registered
/// with its cursor, so `reconcile` revives it once a slot frees: an untracked line that the next
/// `announce` neither pre-empts nor stops, with no duck.
#[test]
fn review_b_a_budget_virtualised_announcer_line_never_returns_untracked() {
    let mut audio = Audio::new(&AudioSettings {
        headless: true,
        voice_limit: Some(1),
        ..AudioSettings::default()
    });
    let line_asset = SoundAsset::from_clip(&SoundClip::new(vec![0.1; 48_000], 48_000).expect("PCM"));
    let speech_asset = SoundAsset::from_clip(&SoundClip::new(vec![0.1; 48_000], 48_000).expect("PCM"));
    audio.register_announcer_bank(
        "kill",
        AnnouncerBank::new(vec![line_asset], crate::AnnouncePriority::Normal),
    );
    assert_eq!(audio.announce("kill"), AnnounceOutcome::Started);
    let line = audio.announcer_voice.expect("line voice");
    let speech = audio
        .start_asset_protected(&speech_asset, PlaybackParams::default())
        .expect("speech");
    audio.tick(1.0 / 60.0);
    assert!(audio.voice_state(line).is_none(), "speech took the only slot");
    audio.stop_voice(speech, std::time::Duration::ZERO);
    audio.tick(1.0 / 60.0);
    audio.tick(1.0 / 60.0);
    assert!(
        audio.voice_state(line).is_none() || audio.announcer_voice == Some(line),
        "the announcer released line {line:?} but the budget revived it untracked"
    );
}
