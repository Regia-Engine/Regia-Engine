// SPDX-License-Identifier: MPL-2.0
//! `web_audio_cook_uses_existing_formats` (spec 141 § 5, plan W04, ADR-11329): long web audio
//! uses the existing deterministic Ogg Vorbis cook and quality settings, bounded short WAV stays
//! PCM when listed, loop/seek-relevant length and rate survive, decoded-ahead buffers are bounded,
//! and nothing in the sound's settings or cooked record changes.

use regia_asset_pipeline::audio_cook::{AudioImporterSettings, SoundDeliveryClass};
use regia_asset_pipeline::audio_transcode::{
    AudioCookMode, AudioCookPolicy, AudioShipPlan, DEFAULT_QUALITY, resolve_plan,
};
use regia_asset_pipeline::web_cook::{
    WEB_DECODE_AHEAD_MAX_BYTES, WEB_PLATFORM, WebAudioConfig, WebAudioPlan, WebAudioSource,
    resolve_web_audio_plan, web_audio_bytes,
};

const RATE: u32 = 44_100;

fn signal(seconds: f64) -> Vec<f32> {
    let len = (seconds * f64::from(RATE)) as usize;
    (0..len)
        .map(|i| {
            let t = i as f32 / RATE as f32;
            0.3 * (t * 440.0 * std::f32::consts::TAU).sin()
                + 0.1 * (t * 1_320.0 * std::f32::consts::TAU).sin()
        })
        .collect()
}

/// PCM16 mono WAV.
fn wav(samples: &[f32]) -> Vec<u8> {
    let data: Vec<u8> = samples
        .iter()
        .flat_map(|s| ((s * 32_767.0) as i16).to_le_bytes())
        .collect();
    let mut out = Vec::new();
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&RATE.to_le_bytes());
    out.extend_from_slice(&(RATE * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&data);
    out
}

fn decode(bytes: &[u8]) -> (usize, u32) {
    let data = kira::sound::static_sound::StaticSoundData::from_cursor(std::io::Cursor::new(bytes.to_vec()))
        .expect("decodes through the runtime decoder");
    (data.frames.len(), data.sample_rate)
}

fn src(secs: f64, channels: u32) -> WebAudioSource {
    WebAudioSource {
        duration_secs: secs,
        sample_rate: RATE,
        channels,
    }
}

fn class(c: SoundDeliveryClass) -> AudioImporterSettings {
    AudioImporterSettings {
        class: Some(c),
        ..Default::default()
    }
}

#[test]
fn web_audio_cook_uses_existing_formats_long_sounds_are_vorbis_at_the_existing_quality() {
    // The native default ships the source (mode keep); the web build still ships Vorbis at 0.4.
    let policy = AudioCookPolicy::default();
    assert_eq!(policy.mode, AudioCookMode::Keep);
    let cfg = WebAudioConfig::default();
    let music = class(SoundDeliveryClass::Music);
    let d = resolve_web_audio_plan(&policy, &music, "assets/music/a.wav", "wav", src(180.0, 2), &cfg)
        .expect("the test step succeeds");
    assert_eq!(
        d.plan,
        WebAudioPlan::Vorbis {
            quality: DEFAULT_QUALITY
        }
    );
    assert!(d.streamed);
    // Per-sound quality overrides, exactly as native; Android's quality is not used.
    let tuned = AudioImporterSettings {
        quality: Some(0.6),
        android_quality: Some(0.1),
        ..music
    };
    let d = resolve_web_audio_plan(&policy, &tuned, "assets/music/a.wav", "wav", src(180.0, 2), &cfg)
        .expect("the test step succeeds");
    assert_eq!(d.plan, WebAudioPlan::Vorbis { quality: 0.6 });
    // Same ship plan, so the same deterministic cook-cache key as a native Vorbis cook.
    let native = resolve_plan(
        &AudioCookPolicy {
            mode: AudioCookMode::Vorbis,
            ..policy
        },
        &tuned,
        "wav",
        "linux",
    );
    assert_eq!(d.plan.ship_plan(), native);
    assert_eq!(d.plan.ship_plan().key_text(), native.key_text());
    // FLAC music is never shipped raw; MP3 is transcoded; Ogg ships as it is.
    for (ext, reason) in [("flac", "flac_not_shipped"), ("mp3", "mp3_needs_decoder_proof")] {
        let d = resolve_web_audio_plan(&policy, &music, "assets/music/a", ext, src(180.0, 2), &cfg)
            .expect("the test step succeeds");
        assert!(matches!(d.plan, WebAudioPlan::Vorbis { .. }), "{ext}");
        assert_eq!(d.reason, reason);
    }
    let d = resolve_web_audio_plan(&policy, &music, "assets/music/a.ogg", "ogg", src(180.0, 2), &cfg)
        .expect("the test step succeeds");
    assert_eq!(
        (d.plan, d.plan.ship_plan()),
        (WebAudioPlan::Ogg, AudioShipPlan::Keep)
    );
    assert_eq!(WEB_PLATFORM, "web");
}

#[test]
fn web_audio_cook_uses_existing_formats_short_pcm_is_explicit_and_bounded() {
    let policy = AudioCookPolicy::default();
    let sfx = class(SoundDeliveryClass::Sfx);
    let cfg = WebAudioConfig {
        keep_pcm: vec![
            "assets/sfx/click.wav".to_owned(),
            "assets/sfx/long.wav".to_owned(),
        ],
        ..Default::default()
    };
    let d = resolve_web_audio_plan(&policy, &sfx, "assets/sfx/click.wav", "wav", src(0.4, 1), &cfg)
        .expect("the test step succeeds");
    assert_eq!(
        (d.plan, d.streamed, d.decode_ahead_bytes),
        (WebAudioPlan::Pcm, false, 0)
    );
    // Not listed: Vorbis, even when short.
    let d = resolve_web_audio_plan(&policy, &sfx, "assets/sfx/other.wav", "wav", src(0.4, 1), &cfg)
        .expect("the test step succeeds");
    assert_eq!(d.reason, "not_listed_for_pcm");
    // Listed but long: refused, not silently shipped as a big WAV.
    let err = resolve_web_audio_plan(&policy, &sfx, "assets/sfx/long.wav", "wav", src(30.0, 2), &cfg)
        .expect_err("the case is refused");
    assert!(err.starts_with("web_audio_pcm_too_long:"), "{err}");
    let music = class(SoundDeliveryClass::Music);
    let err = resolve_web_audio_plan(&policy, &music, "assets/sfx/click.wav", "wav", src(0.4, 1), &cfg)
        .expect_err("the case is refused");
    assert!(err.starts_with("web_audio_pcm_too_long:"), "{err}");
    let err = resolve_web_audio_plan(&policy, &sfx, "assets/a.aiff", "aiff", src(1.0, 1), &cfg)
        .expect_err("the case is refused");
    assert!(err.starts_with("web_audio_unsupported:"), "{err}");
    let bad = AudioImporterSettings {
        quality: Some(7.0),
        ..sfx
    };
    let err = resolve_web_audio_plan(&policy, &bad, "assets/sfx/x.wav", "wav", src(1.0, 1), &cfg)
        .expect_err("the case is refused");
    assert!(err.starts_with("web_audio_quality:"), "{err}");
}

#[test]
fn web_audio_cook_uses_existing_formats_decoded_ahead_buffers_are_bounded() {
    let policy = AudioCookPolicy::default();
    let cfg = WebAudioConfig::default();
    for (c, secs, ch) in [
        (SoundDeliveryClass::Music, 900.0, 2),
        (SoundDeliveryClass::Ambience, 600.0, 2),
        (SoundDeliveryClass::Dialogue, 20.0, 1),
        (SoundDeliveryClass::Sfx, 25.0, 2),
    ] {
        let mut s = src(secs, ch);
        s.sample_rate = 96_000;
        let d = resolve_web_audio_plan(&policy, &class(c), "assets/a.wav", "wav", s, &cfg)
            .expect("the test step succeeds");
        assert!(d.streamed, "{c:?}");
        assert!(
            d.decode_ahead_bytes > 0 && d.decode_ahead_bytes <= WEB_DECODE_AHEAD_MAX_BYTES,
            "{c:?}"
        );
    }
    let d = resolve_web_audio_plan(
        &policy,
        &class(SoundDeliveryClass::Ui),
        "assets/a.wav",
        "wav",
        src(0.2, 1),
        &cfg,
    )
    .expect("the test step succeeds");
    assert_eq!((d.streamed, d.decode_ahead_bytes), (false, 0));
}

#[test]
fn web_audio_cook_uses_existing_formats_transcode_keeps_length_rate_loop_points_and_is_deterministic() {
    let source = wav(&signal(3.0));
    let settings = AudioImporterSettings {
        class: Some(SoundDeliveryClass::Music),
        loop_start_secs: Some(0.5),
        loop_end_secs: Some(2.5),
        ..Default::default()
    };
    let before = settings;
    let d = resolve_web_audio_plan(
        &AudioCookPolicy::default(),
        &settings,
        "assets/music/loop.wav",
        "wav",
        src(3.0, 1),
        &WebAudioConfig::default(),
    )
    .expect("the test step succeeds");
    let ogg = web_audio_bytes(&source, "loop.wav", &d)
        .expect("the test step succeeds")
        .expect("transcoded");
    assert_eq!(&ogg[..4], b"OggS");
    let again = web_audio_bytes(&source, "loop.wav", &d)
        .expect("the test step succeeds")
        .expect("transcoded");
    assert_eq!(ogg, again, "the web cook is the existing deterministic transcode");
    let (src_frames, src_rate) = decode(&source);
    let (out_frames, out_rate) = decode(&ogg);
    assert_eq!(src_rate, out_rate);
    assert!(
        src_frames.abs_diff(out_frames) <= 2_048,
        "{src_frames} vs {out_frames}"
    );
    // Loop points are seconds against the same rate and (within a block) the same length, so the
    // loop and every seek target stay inside the decoded sound.
    let loop_end_frame = (2.5 * f64::from(out_rate)) as usize;
    assert!(loop_end_frame < out_frames);
    // The decision changed nothing in the sound's own settings (its `.meta` and cooked record).
    assert_eq!(settings, before);
    // A listed short PCM effect ships its bytes unchanged.
    let pcm = resolve_web_audio_plan(
        &AudioCookPolicy::default(),
        &AudioImporterSettings::default(),
        "assets/sfx/click.wav",
        "wav",
        src(0.1, 1),
        &WebAudioConfig {
            keep_pcm: vec!["assets/sfx/click.wav".to_owned()],
            ..Default::default()
        },
    )
    .expect("the test step succeeds");
    assert_eq!(
        web_audio_bytes(&wav(&signal(0.1)), "click.wav", &pcm).expect("the test step succeeds"),
        None
    );
}
