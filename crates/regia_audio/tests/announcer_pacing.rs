// SPDX-License-Identifier: MPL-2.0
//! Engine-time announcer pacing through pure decisions and the offline mixer.
use regia_audio::{AnnounceOutcome, AnnouncePriority, Announcer};
use std::time::Duration;
#[test]
fn cooldown_duplicate_and_gap_are_deterministic() {
    let mut a = Announcer::new();
    a.set_bank_priority("a", AnnouncePriority::Normal);
    a.set_bank_priority("b", AnnouncePriority::Low);
    a.set_line_cooldown("a", Duration::from_secs(5));
    a.set_minimum_gap(Duration::from_secs(1));
    a.note_started("a");
    assert_eq!(a.decide("a"), AnnounceOutcome::Rejected);
    a.note_queued("b");
    assert_eq!(a.decide("b"), AnnounceOutcome::Rejected);
    assert!(a.note_finished().is_none());
    a.advance(0.999);
    assert!(a.take_ready_queued().is_none());
    a.advance(0.001);
    assert_eq!(a.take_ready_queued().expect("gap elapsed").bank, "b");
    assert_eq!(a.decide("a"), AnnounceOutcome::Rejected);
    a.advance(4.0);
    assert_eq!(a.decide("a"), AnnounceOutcome::Started);
}
#[test]
fn invalid_steps_do_not_release_gap_or_cooldown() {
    let mut a = Announcer::new();
    a.set_bank_priority("a", AnnouncePriority::Normal);
    a.set_minimum_gap(Duration::from_secs(2));
    a.note_started("a");
    a.note_finished();
    for dt in [f64::NAN, f64::INFINITY, -1.0, 0.0] {
        a.advance(dt);
    }
    assert_eq!(a.decide("a"), AnnounceOutcome::Rejected);
    a.advance(2.0);
    assert_eq!(a.decide("a"), AnnounceOutcome::Started);
}

#[test]
fn audio_facade_enforces_cooldown_after_rendered_completion() {
    use regia_audio::{AnnouncerBank, Audio, AudioSettings, SoundAsset, SoundClip};
    let mut audio = Audio::new(&AudioSettings {
        headless: true,
        ..Default::default()
    });
    let clip = SoundClip::new(vec![0.2; 480], 48_000).expect("clip");
    let asset = SoundAsset::from_clip(&clip);
    audio.register_announcer_bank(
        "a",
        AnnouncerBank::new(vec![asset.clone()], AnnouncePriority::Normal),
    );
    audio.register_announcer_bank("b", AnnouncerBank::new(vec![asset], AnnouncePriority::Low));
    audio.set_announcer_minimum_gap(Duration::from_millis(100));
    audio.set_announcer_line_cooldown("a", Duration::from_secs(2));
    assert_eq!(audio.announce("a"), AnnounceOutcome::Started);
    assert_eq!(audio.announce("b"), AnnounceOutcome::Queued);
    let _ = audio.render_offline(960).expect("render");
    audio.tick(0.02);
    assert!(audio.announcer_line().is_none());
    assert_eq!(audio.announcer_queued(), Some("b"));
    assert_eq!(audio.announce("a"), AnnounceOutcome::Rejected);
    audio.tick(0.1);
    assert_eq!(audio.announcer_line(), Some(("b", 0)));
    let _ = audio.render_offline(960).expect("render");
    audio.tick(0.02);
    audio.tick(2.0);
    assert_eq!(audio.announce("a"), AnnounceOutcome::Started);
}
