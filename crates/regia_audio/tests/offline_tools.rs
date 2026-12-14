// SPDX-License-Identifier: MPL-2.0
//! Deterministic acceptance checks for offline tools (ADR-12145).
use regia_audio::offline_tools::{OneShot, pcm_levels};

#[test]
fn levels_count_frames_across_channels_and_preserve_overs() {
    let pcm = [0.0, 0.0, 0.5, -1.25, 0.0, 0.0, 0.0, 0.0];
    let l = pcm_levels(&pcm, 2, 48_000, 0.001).expect("valid PCM");
    assert_eq!(l.frames, 4);
    assert_eq!(l.peak, 1.25);
    assert_eq!(l.clipped_samples, 1);
    assert_eq!(l.silent_frames, 3);
    assert_eq!(
        (
            l.leading_silent_frames,
            l.trailing_silent_frames,
            l.longest_silent_frames
        ),
        (1, 2, 2)
    );
    assert_eq!(l.channel_peaks, [0.5, 1.25]);
}

#[test]
fn levels_reject_invalid_pcm_and_count_full_scale_as_clipped() {
    for (samples, channels, rate, threshold) in [
        (vec![], 1, 48_000, 0.0),
        (vec![0.0], 0, 48_000, 0.0),
        (vec![0.0], 1, 0, 0.0),
        (vec![0.0], 2, 48_000, 0.0),
        (vec![f32::NAN], 1, 48_000, 0.0),
        (vec![0.0], 1, 48_000, f32::NAN),
    ] {
        assert!(pcm_levels(&samples, channels, rate, threshold).is_err());
    }
    let l = pcm_levels(&[1.0, -1.0], 1, 48_000, 0.0).expect("full scale");
    assert_eq!(l.clipped_samples, 2);
    assert_eq!(l.silent_frames, 0);
}

#[test]
fn one_shot_is_seeded_bounded_and_has_no_loop_crossfade() {
    let p = OneShot {
        frames: 480,
        attack_frames: 24,
        release_frames: 48,
        ..OneShot::default()
    };
    let a = p.render().expect("render");
    assert_eq!(a.samples(), p.render().expect("repeat").samples());
    assert_ne!(
        a.samples(),
        OneShot {
            seed: p.seed + 1,
            ..p
        }
        .render()
        .expect("seed")
        .samples()
    );
    assert_eq!(a.len(), 480);
    assert_eq!(a.samples()[0], 0.0);
    assert_eq!(a.samples()[479], 0.0);
    assert!(a.samples().iter().all(|s| s.is_finite() && s.abs() <= 1.0));
}

#[test]
fn one_shot_rejects_aliasing_invalid_envelopes_and_large_requests() {
    for p in [
        OneShot {
            end_hz: 24_000.0,
            ..OneShot::default()
        },
        OneShot {
            frames: u32::MAX,
            ..OneShot::default()
        },
        OneShot {
            attack_frames: 0,
            ..OneShot::default()
        },
        OneShot {
            noise_mix: f32::NAN,
            ..OneShot::default()
        },
        OneShot {
            gain: 1.1,
            ..OneShot::default()
        },
    ] {
        assert!(p.render().is_err());
    }
}

#[test]
fn generated_wav_decodes_and_preserves_measurements() {
    use regia_audio::offline_tools::one_shot_wav;
    use regia_audio::{SoundAsset, SoundDecodeLimits};
    let clip = OneShot::default().render().expect("render");
    let wav = one_shot_wav(&clip).expect("WAV");
    let decoded = SoundAsset::from_bytes_static_with_limits(wav, "sfx.wav", &SoundDecodeLimits::default())
        .expect("decode");
    let levels = decoded.offline_levels(0.001).expect("levels");
    assert_eq!(levels.frames, clip.len());
    assert_eq!(levels.clipped_samples, 0);
    assert!(levels.peak > 0.1);
    assert!(levels.leading_silent_frames > 0);
    assert!(levels.trailing_silent_frames > 0);
}
