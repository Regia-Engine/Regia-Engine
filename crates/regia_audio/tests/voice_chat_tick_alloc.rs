// SPDX-License-Identifier: MPL-2.0
//! Steady voice-chat playout of scripted speakers allocates nothing per voice frame.
//!
//! Jitter wants about 60 ms (three 20 ms frames) and speaker ranking runs every ten frames, so
//! one warmup tick is not steady state. Forty ticks size the pools; the next hundred are measured.
//! The session joins channel 1 first: packets on an unjoined channel never reach a speaker.
//! With the output tap on, played frames wait for the consumer's acknowledge (ADR-5589).

#![allow(unsafe_code)]

include!("support/alloc_count.rs");

use regia_audio::voice_chat::{
    EchoCanceller, EchoReference, Pcg32, ProcessingSettings, TestSource, VoiceChatSession, VoiceChatSettings,
    VoiceChatUserSettings, VoiceQuality,
};

fn session() -> VoiceChatSession {
    match VoiceChatSession::new(VoiceChatSettings::default(), VoiceChatUserSettings::default()) {
        Ok(session) => session,
        Err(error) => panic!("session: {error}"),
    }
}

#[test]
fn steady_voice_frames_allocate_nothing() {
    let mut session = session();
    session.set_output_tap(true);
    match session.set_channel(1, Some(true), Some(true), None) {
        Ok(_) => {}
        Err(error) => panic!("join: {error}"),
    }
    session.set_fake_speaker(1, Some(TestSource::sine(180.0, -18.0)));
    session.set_fake_speaker(2, Some(TestSource::sine(240.0, -18.0)));
    session.set_fake_speaker(3, Some(TestSource::sine(320.0, -18.0)));
    // The output keeps every played frame until its consumer acknowledges them (the
    // voice-chat output system does so once per game update), so each tick here is followed by
    // the consumer's acknowledge, as in the app.
    for _ in 0..40 {
        session.tick(false);
        session.acknowledge_output();
    }
    let before = allocations();
    for _ in 0..100 {
        session.tick(false);
        session.acknowledge_output();
    }
    let allocs = allocations() - before;
    assert_eq!(allocs, 0, "100 steady voice frames allocated {allocs} times");

    let mut placed = Vec::new();
    session.place_speakers(&mut placed);
    assert_eq!(placed.len(), 3, "the three scripted speakers");
    let before = allocations();
    for _ in 0..60 {
        session.place_speakers(&mut placed);
    }
    let allocs = allocations() - before;
    assert_eq!(allocs, 0, "60 placement walks allocated {allocs} times");
    assert_eq!(placed.len(), 3);
}

#[test]
fn silent_channel_placement_allocates_nothing() {
    let session = session();
    let mut placed = Vec::new();
    session.place_speakers(&mut placed);
    assert_eq!(
        placed,
        vec![1, 2, 3, 4],
        "the default channel ids, with no name clone"
    );
    let before = allocations();
    for _ in 0..60 {
        session.place_speakers(&mut placed);
    }
    let allocs = allocations() - before;
    assert_eq!(allocs, 0, "60 silent placement walks allocated {allocs} times");
    assert_eq!(placed, vec![1, 2, 3, 4]);
}

#[test]
fn aec_with_delay_estimation_and_residual_suppression_allocates_nothing() {
    let rate = 16_000u32;
    let frame = (rate / 50) as usize;
    let frames = 200usize;
    let delay_samples = (rate as usize * 220) / 1000;
    let mut rng = Pcg32::new(77);
    let far: Vec<f32> = (0..frame * frames)
        .map(|_| (rng.next_f32() * 2.0 - 1.0) * 0.2)
        .collect();
    let mut mic = vec![0.0f32; far.len()];
    for i in delay_samples..far.len() {
        mic[i] = far[i - delay_samples] * 0.5;
    }
    let mut aec = EchoCanceller::new(rate);
    let before = allocations();
    for (m, f) in mic.chunks_mut(frame).zip(far.chunks(frame)) {
        aec.process(m, f);
    }
    let allocs = allocations() - before;
    assert_eq!(
        allocs, 0,
        "200 frames of AEC with delay estimation and residual suppression allocated {allocs} times"
    );
    assert_eq!(aec.stats().blocks, (frames * 2) as u64);
}

/// `strong` noise suppression at every profile rate: the constructor prepares the network's
/// transforms, so no voice frame allocates, the first included.
#[cfg(feature = "voice-denoise-rnn")]
#[test]
fn strong_adds_no_allocation_per_frame() {
    use regia_audio::voice_chat::{NoiseSuppression, ProcessingChain};
    for rate in [16_000u32, 24_000, 48_000] {
        let frame = (rate / 50) as usize;
        let mut chain = ProcessingChain::new(
            ProcessingSettings {
                noise_suppression: NoiseSuppression::Strong,
                ..ProcessingSettings::default()
            },
            rate,
        );
        assert_eq!(chain.active_noise_suppression(), NoiseSuppression::Strong);
        let mut rng = Pcg32::new(5);
        let mut audio: Vec<f32> = (0..frame * 100)
            .map(|_| (rng.next_f32() * 2.0 - 1.0) * 0.1)
            .collect();
        let before = allocations();
        for f in audio.chunks_mut(frame) {
            chain.process(f);
        }
        let allocs = allocations() - before;
        assert_eq!(allocs, 0, "{rate} Hz: 100 frames allocated {allocs} times");
        assert_eq!(chain.stats().stages[2].frames, 100);
    }
}

#[test]
fn bus_tap_push_and_resample_allocates_nothing_in_steady_state() {
    let settings = VoiceChatSettings {
        deterministic: true,
        quality: VoiceQuality::Narrow,
        processing: ProcessingSettings {
            echo_cancel: true,
            ..ProcessingSettings::default()
        },
        ..VoiceChatSettings::default()
    };
    let mut session = match VoiceChatSession::new(settings, VoiceChatUserSettings::default()) {
        Ok(session) => session,
        Err(error) => panic!("session: {error}"),
    };
    session.set_echo_reference(EchoReference::BusTap);
    let batch_a = vec![0.25f32; 768];
    let batch_b = vec![-0.25f32; 832];
    // Warm up one batch so the staging ring is prepared.
    session.push_bus_tap_reference(&batch_a, 48_000, 1.333);
    let before = allocations();
    for i in 0u32..120 {
        let batch = if i.is_multiple_of(2) { &batch_a } else { &batch_b };
        session.push_bus_tap_reference(batch, 48_000, 1.333);
    }
    let allocs = allocations() - before;
    assert_eq!(
        allocs, 0,
        "120 steady bus-tap resampled drains allocated {allocs} times"
    );
}

/// KIF-0405: steady-state parked speaker energy sampling and periodic ranking allocate nothing.
#[test]
fn kib_media_voice_lifecycle_parked_energy_sampling_allocates_nothing() {
    let settings = VoiceChatSettings {
        deterministic: true,
        quality: VoiceQuality::Narrow,
        max_mixed_speakers: 2,
        ..VoiceChatSettings::default()
    };
    let mut session = match VoiceChatSession::new(settings, VoiceChatUserSettings::default()) {
        Ok(session) => session,
        Err(error) => panic!("session: {error}"),
    };
    session.set_output_tap(true);
    if let Err(error) = session.set_channel(1, Some(true), Some(true), None) {
        panic!("join: {error}");
    }
    session.set_fake_speaker(1, Some(TestSource::sine(220.0, -12.0)));
    session.set_fake_speaker(2, Some(TestSource::sine(330.0, -12.0)));
    // Parked speakers at lower/equal level whose packets are sampled on the bounded cadence.
    session.set_fake_speaker(3, Some(TestSource::sine(440.0, -24.0)));
    session.set_fake_speaker(4, Some(TestSource::sine(550.0, -18.0)));
    for _ in 0..40 {
        session.tick(false);
        session.acknowledge_output();
    }
    assert!(session.speaker(3).is_some_and(|s| s.is_parked()));
    assert!(session.speaker(4).is_some_and(|s| s.is_parked()));

    let before = allocations();
    for _ in 0..100 {
        session.tick(false);
        session.acknowledge_output();
    }
    let allocs = allocations() - before;
    assert_eq!(
        allocs, 0,
        "100 steady frames with parked energy sampling allocated {allocs} times"
    );
}
