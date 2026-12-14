// SPDX-License-Identifier: MPL-2.0
//! Voice chat follow-up tests (`docs/specs/59-voice-chat.md` § 2.7, ADR-11571):
//! bulk echo-path delay estimation, mid-call delay jumps, residual echo suppression,
//! and the main-track final-mix bus-tree echo reference tap.

use regia_app::App;
use regia_audio::voice_chat::{
    EchoCanceller, EchoReference, FakeMicrophone, Pcg32, PcmCodec, ProcessingSettings, VoiceChatPlugin,
    VoiceChatResource, VoiceChatSession, VoiceChatSettings, VoiceChatTalk, VoiceChatUserSettings, VoiceCodec,
    VoicePacket, VoiceQuality,
};
use regia_audio::{Audio, AudioPlugin, AudioSettings, MixdownSettings, SoundClip};

fn energy(samples: &[f32]) -> f64 {
    samples.iter().map(|s| f64::from(*s) * f64::from(*s)).sum()
}

fn erle_db(echo: &[f32], residual: &[f32]) -> f64 {
    10.0 * (energy(echo) / energy(residual).max(1e-30)).log10()
}

fn speech_like(n: usize, rate: u32, seed: u64, level_db: f32) -> Vec<f32> {
    let mut rng = Pcg32::new(seed);
    let mut state = 0.0f32;
    let phase = seed as f64;
    let mut out: Vec<f32> = (0..n)
        .map(|i| {
            let w = rng.next_f32() * 2.0 - 1.0;
            state = 0.9 * state + 0.1 * w;
            let t = i as f64 / f64::from(rate);
            let env = (std::f64::consts::TAU * 3.0 * t + phase).sin().max(0.0).sqrt();
            state * env as f32
        })
        .collect();
    let rms = (energy(&out) / out.len().max(1) as f64).sqrt();
    if rms > 0.0 {
        let k = 10f64.powf(f64::from(level_db) / 20.0) / rms;
        for s in &mut out {
            *s = (f64::from(*s) * k) as f32;
        }
    }
    out
}

/// Room impulse response: `bulk_delay_ms` of pure propagation/buffer delay followed by a direct
/// path of 0.5 and a decaying tail of `tail_ms` length (T60 = 60 ms).
fn delayed_room_echo(far: &[f32], rate: u32, bulk_delay_ms: usize, tail_ms: usize, seed: u64) -> Vec<f32> {
    let delay = (rate as usize * bulk_delay_ms) / 1000;
    let tail_len = (rate as usize * tail_ms) / 1000;
    let mut rng = Pcg32::new(seed.wrapping_add(100));
    let mut h: Vec<f32> = (0..tail_len)
        .map(|i| {
            let t = i as f64 / f64::from(rate);
            let env = 10f64.powf(-3.0 * t / 0.060);
            ((f64::from(rng.next_f32()) * 2.0 - 1.0) * env * 0.45) as f32
        })
        .collect();
    if !h.is_empty() {
        h[0] = 0.5;
    }
    let mut out = vec![0.0f32; far.len()];
    // Short direct convolution on downsampled-friendly small tail at 16 kHz (or direct for small h).
    for (i, y) in out.iter_mut().enumerate().skip(delay) {
        let base = i - delay;
        let max_k = h.len().min(base + 1);
        let mut acc = 0.0f32;
        for (k, &hk) in h[..max_k].iter().enumerate() {
            acc += hk * far[base - k];
        }
        *y = acc;
    }
    out
}

fn run_aec(aec: &mut EchoCanceller, mic: &[f32], far: &[f32], rate: u32) -> Vec<f32> {
    let frame = (rate / 50) as usize;
    let mut out = mic.to_vec();
    for (m, f) in out.chunks_mut(frame).zip(far.chunks(frame)) {
        aec.process(m, f);
    }
    out
}

/// Spec 59 § 2.7: bulk delay estimation aligns the adaptive filter when acoustic + buffer delay
/// exceeds the 128 ms filter tail (220 ms here).
#[test]
fn aec_converges_with_bulk_delay_beyond_filter_tail() {
    let rate = 16_000u32;
    let n = rate as usize * 7;
    let far = speech_like(n, rate, 17, -18.0);
    let echo = delayed_room_echo(&far, rate, 220, 60, 17);
    let mut aec = EchoCanceller::new(rate);
    let out = run_aec(&mut aec, &echo, &far, rate);
    let from = 4 * rate as usize;
    let erle = erle_db(&echo[from..], &out[from..]);
    assert!(
        erle >= 20.0,
        "220 ms delayed echo should converge to >= 20 dB ERLE, got {erle:.1} dB ({:?})",
        aec.stats()
    );
}

/// Spec 59 § 2.7: a mid-call jump in output/capture latency (40 ms -> 240 ms) is tracked by the
/// delay estimator and the adaptive filter reconverges.
#[test]
fn aec_realigns_after_mid_call_delay_jump() {
    let rate = 16_000u32;
    let n = rate as usize * 10;
    let split = 4 * rate as usize;
    let far = speech_like(n, rate, 23, -18.0);
    let echo_early = delayed_room_echo(&far, rate, 40, 50, 23);
    let echo_late = delayed_room_echo(&far, rate, 240, 50, 29);
    let mut echo = Vec::with_capacity(n);
    echo.extend_from_slice(&echo_early[..split]);
    echo.extend_from_slice(&echo_late[split..]);
    let mut aec = EchoCanceller::new(rate);
    let out = run_aec(&mut aec, &echo, &far, rate);
    let first_erle = erle_db(&echo[2 * rate as usize..split], &out[2 * rate as usize..split]);
    let second_erle = erle_db(&echo[7 * rate as usize..], &out[7 * rate as usize..]);
    assert!(
        first_erle >= 20.0,
        "initial 40 ms phase should converge: {first_erle:.1} dB"
    );
    assert!(
        second_erle >= 20.0,
        "post-jump 240 ms phase should reconverge to >= 20 dB ERLE, got {second_erle:.1} dB ({:?})",
        aec.stats()
    );
}

/// Spec 59 § 2.7: the residual echo suppressor attenuates nonlinear speaker distortion that a
/// linear adaptive filter cannot cancel on its own, without damaging near-end speech.
#[test]
fn aec_residual_suppressor_attenuates_nonlinear_echo() {
    let rate = 16_000u32;
    let n = rate as usize * 6;
    let far = speech_like(n, rate, 31, -14.0);
    let linear_echo = delayed_room_echo(&far, rate, 20, 60, 31);
    // Soft-clip speaker nonlinearity (cubic/tanh saturation leaves unmodelled odd harmonics).
    let echo: Vec<f32> = linear_echo.iter().map(|&x| (x * 2.5).tanh() * 0.4).collect();
    let mut aec = EchoCanceller::new(rate);
    let out = run_aec(&mut aec, &echo, &far, rate);
    let from = 3 * rate as usize;
    let erle = erle_db(&echo[from..], &out[from..]);
    assert!(
        erle >= 24.0,
        "nonlinear speaker echo should reach >= 24 dB ERLE with residual suppression, got {erle:.1} dB ({:?})",
        aec.stats()
    );
    assert!(
        aec.stats().residual_suppressed_blocks > 0,
        "residual suppressor should engage on nonlinear echo: {:?}",
        aec.stats()
    );
    assert_eq!(
        aec.stats().delay_changes,
        0,
        "short-room nonlinear fixture must not realign: {:?}",
        aec.stats()
    );
}

/// Spec 59 § 2.7: `AecStats` exposes `estimated_delay_ms`, `delay_changes`, and
/// `residual_suppressed_blocks`; `reset_stats` keeps the learned delay while zeroing counters.
#[test]
fn aec_stats_report_delay_and_preserve_it_across_reset() {
    let rate = 16_000u32;
    let n = rate as usize * 4;
    let far = speech_like(n, rate, 41, -18.0);
    let echo = delayed_room_echo(&far, rate, 220, 50, 41);
    let mut aec = EchoCanceller::new(rate);
    let _ = run_aec(&mut aec, &echo, &far, rate);
    let st = aec.stats();
    assert!(
        (160..=230).contains(&st.estimated_delay_ms),
        "expected ~200 ms bulk delay estimate, got {st:?}"
    );
    assert!(st.delay_changes >= 1, "expected at least one realignment: {st:?}");
    let saved_delay = st.estimated_delay_ms;
    aec.reset_stats();
    let after = aec.stats();
    assert_eq!(after.estimated_delay_ms, saved_delay);
    assert_eq!(after.delay_changes, 0);
    assert_eq!(after.residual_suppressed_blocks, 0);
}

/// Spec 59 § 2.7: the audio main-track tap captures the final mixed game output (all buses, not
/// just voice) into a lock-free ring with recorded output latency, ignores mixdowns, and feeds
/// `VoiceChatSession` when `EchoReference::BusTap` is selected.
#[test]
fn bus_tap_captures_final_mix_with_latency_and_feeds_voice_chat_aec() {
    let settings = AudioSettings {
        headless: true,
        sample_rate: 48_000,
        ..AudioSettings::default()
    };
    let mut audio = Audio::new(&settings);
    assert!(!audio.echo_reference_tap_enabled(), "off by default");

    // A 440 Hz tone played on the default Sfx bus (not Voice).
    let clip_samples: Vec<f32> = (0..48_000)
        .map(|i| (std::f32::consts::TAU * 440.0 * i as f32 / 48_000.0).sin() * 0.4)
        .collect();
    let clip = SoundClip::new(clip_samples, 48_000).expect("valid clip");
    audio.play(&clip).expect("play on Sfx");
    audio.drain();

    // Disabled tap collects nothing.
    let _ = audio.render_offline(960).expect("offline render");
    let mut drained = Vec::new();
    assert!(audio.drain_echo_reference(&mut drained).is_none());
    assert!(drained.is_empty());

    // Enabled tap captures the post-bus-tree final mix and records the 20 ms block latency.
    audio.set_echo_reference_tap(true);
    let stereo = audio.render_offline(960).expect("offline render");
    let batch = audio
        .drain_echo_reference(&mut drained)
        .expect("tapped samples available");
    assert_eq!(batch.sample_rate, 48_000);
    // kira renders in internal blocks (64 frames at 48 kHz = 1.333 ms).
    assert!(
        batch.latency_ms > 0.0 && batch.latency_ms <= 20.0,
        "expected positive block latency <= 20 ms, got {batch:?}"
    );
    assert_eq!(batch.dropped_samples, 0);
    assert_eq!(drained.len(), 960);
    assert!(
        energy(&drained) > 1.0,
        "SFX bus tone must appear in final-mix tap"
    );
    // Verify the tap matches the mono downmix of the rendered stereo output.
    let max_diff = drained
        .iter()
        .zip(stereo.as_chunks::<2>().0)
        .map(|(&m, lr)| (m - (lr[0] + lr[1]) * 0.5).abs())
        .fold(0.0f32, f32::max);
    assert!(
        max_diff < 1e-4,
        "mono tap must match rendered stereo average, max_diff={max_diff}"
    );

    // Feed into a Narrow (16 kHz) VoiceChatSession to also exercise rate conversion.
    let vc_settings = VoiceChatSettings {
        quality: VoiceQuality::Narrow,
        processing: ProcessingSettings {
            echo_cancel: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut session = VoiceChatSession::new(vc_settings, VoiceChatUserSettings::default()).expect("session");
    session.set_echo_reference(EchoReference::BusTap);
    session.push_bus_tap_reference(&drained, batch.sample_rate, batch.latency_ms);
    let ps = session.processing_stats();
    assert_eq!(ps.reference_frames, 1);
    assert!(
        (ps.reference_latency_ms - batch.latency_ms).abs() < 0.001,
        "{ps:?} vs {batch:?}"
    );
    assert!(session.processing().echo_cancel_effective());

    // A render-out mixdown must never feed or drain into the live echo tap.
    audio
        .begin_mixdown(&MixdownSettings {
            sample_rate: 48_000,
            ..Default::default()
        })
        .expect("begin mixdown");
    let _ = audio.render_offline(960).expect("mixdown render");
    drained.clear();
    assert!(
        audio.drain_echo_reference(&mut drained).is_none(),
        "mixdowns must not feed the live echo tap"
    );
    assert!(audio.end_mixdown(), "end mixdown");
}

/// Spec 59 § 2.7: `voice_chat_output` automatically enables the `Audio` main-track tap while
/// `echo_cancel` is on with `EchoReference::BusTap`, drains it into the session, and turns it
/// back off when `echo_cancel` is disabled.
#[test]
fn voice_chat_output_wires_bus_tap_into_session() {
    let mut app = App::new();
    app.insert_resource(AudioSettings {
        headless: true,
        sample_rate: 48_000,
        ..AudioSettings::default()
    });
    app.insert_resource(VoiceChatSettings {
        deterministic: true,
        quality: VoiceQuality::Narrow,
        processing: ProcessingSettings {
            echo_cancel: true,
            ..Default::default()
        },
        ..Default::default()
    });
    app.add_plugins((AudioPlugin, VoiceChatPlugin::default()));
    {
        let res = app.world().resource::<VoiceChatResource>();
        let mut s = res.0.lock().expect("lock");
        s.set_echo_reference(EchoReference::BusTap);
    }
    app.update();
    assert!(
        app.world().resource::<Audio>().echo_reference_tap_enabled(),
        "voice_chat_output enables the bus tap when echo_cancel + BusTap are active"
    );
    {
        let mut audio = app.world_mut().resource_mut::<Audio>();
        let _ = audio.render_offline(960).expect("render 20 ms");
    }
    app.update();
    {
        let res = app.world().resource::<VoiceChatResource>();
        let mut s = res.0.lock().expect("lock");
        let ps = s.processing_stats();
        assert!(ps.reference_frames >= 1, "drained into session: {ps:?}");
        assert!(
            ps.reference_latency_ms > 0.0 && ps.reference_latency_ms <= 20.0,
            "{ps:?}"
        );
        s.set_processing(ProcessingSettings {
            echo_cancel: false,
            ..Default::default()
        });
    }
    app.update();
    assert!(
        !app.world().resource::<Audio>().echo_reference_tap_enabled(),
        "turning echo_cancel off disables the bus tap"
    );
}

fn speech_like_phased(n: usize, rate: u32, seed: u64, level_db: f32, phase: f64) -> Vec<f32> {
    let mut rng = Pcg32::new(seed);
    let mut state = 0.0f32;
    let mut out: Vec<f32> = (0..n)
        .map(|i| {
            let w = rng.next_f32() * 2.0 - 1.0;
            state = 0.9 * state + 0.1 * w;
            let t = i as f64 / f64::from(rate);
            let env = (std::f64::consts::TAU * 3.0 * t + phase).sin().max(0.0).sqrt();
            state * env as f32
        })
        .collect();
    let rms = (energy(&out) / out.len().max(1) as f64).sqrt();
    if rms > 0.0 {
        let k = 10f64.powf(f64::from(level_db) / 20.0) / rms;
        for s in &mut out {
            *s = (f64::from(*s) * k) as f32;
        }
    }
    out
}

/// ADR-11843: after convergence, equal-level double talk (near-end speech at
/// the same RMS level as the echo for 2 s) must release the residual suppressor and preserve
/// near-end speech with >= 15 dB SNR instead of clamping it to the -26 dB floor.
#[test]
fn aec_equal_level_double_talk_preserves_near_end_speech() {
    let rate = 16_000u32;
    let conv_len = 3 * rate as usize;
    let dt_len = 2 * rate as usize;
    let n = conv_len + dt_len;
    let far = speech_like(n, rate, 4, -20.0);
    let echo = delayed_room_echo(&far, rate, 8, 72, 4);
    let echo_db = (10.0 * (energy(&echo[conv_len..]) / dt_len as f64).log10()) as f32;

    // Overlapping syllable phase (same 3 Hz phase as far-end) exercises true simultaneous
    // equal-level double talk where sd ~ 2 * syf (below the 4x NLMS freeze threshold).
    let mut near_overlap = speech_like_phased(n, rate, 8, echo_db, 4.0);
    near_overlap[..conv_len].fill(0.0);
    let mic_overlap: Vec<f32> = echo.iter().zip(&near_overlap).map(|(e, v)| e + v).collect();
    let mut aec = EchoCanceller::new(rate);
    let out = run_aec(&mut aec, &mic_overlap, &far, rate);
    let residual: Vec<f32> = out[conv_len..]
        .iter()
        .zip(&near_overlap[conv_len..])
        .map(|(o, v)| o - v)
        .collect();
    let near_snr = erle_db(&near_overlap[conv_len..], &residual);
    let stats = aec.stats();
    assert!(
        near_snr >= 15.0,
        "equal-level overlapping double talk near-end SNR must be >= 15 dB, got {near_snr:.2} dB ({stats:?})"
    );
    assert_eq!(
        stats.delay_changes, 0,
        "short-room double talk must not realign: {stats:?}"
    );

    // Also verify continuous equal-level near-end speech (no pauses).
    let mut rng = Pcg32::new(99);
    let scale = 10f32.powf(echo_db / 20.0) * 3f32.sqrt();
    let mut near_cont: Vec<f32> = (0..n).map(|_| (rng.next_f32() * 2.0 - 1.0) * scale).collect();
    near_cont[..conv_len].fill(0.0);
    let mic_cont: Vec<f32> = echo.iter().zip(&near_cont).map(|(e, v)| e + v).collect();
    let mut aec_cont = EchoCanceller::new(rate);
    let out_cont = run_aec(&mut aec_cont, &mic_cont, &far, rate);
    let resid_cont: Vec<f32> = out_cont[conv_len..]
        .iter()
        .zip(&near_cont[conv_len..])
        .map(|(o, v)| o - v)
        .collect();
    let near_snr_cont = erle_db(&near_cont[conv_len..], &resid_cont);
    assert!(
        near_snr_cont >= 15.0,
        "continuous equal-level double talk near-end SNR must be >= 15 dB, got {near_snr_cont:.2} dB ({:?})",
        aec_cont.stats()
    );
}

/// ADR-11843: a 1-bin (10 ms) lag jitter around an already-locked bulk delay
/// (220 ms -> 230 ms -> 220 ms) is within the 128 ms adaptive filter tail and must not reset the
/// filter or thrash `delay_changes`.
#[test]
fn aec_one_bin_lag_jitter_does_not_reset_filter() {
    let rate = 16_000u32;
    let n = rate as usize * 8;
    let s1 = 2 * rate as usize;
    let s2 = 5 * rate as usize;
    let far = speech_like(n, rate, 55, -18.0);
    let e220 = delayed_room_echo(&far, rate, 220, 50, 55);
    let e230 = delayed_room_echo(&far, rate, 230, 50, 55);
    let mut echo = Vec::with_capacity(n);
    echo.extend_from_slice(&e220[..s1]);
    echo.extend_from_slice(&e230[s1..s2]);
    echo.extend_from_slice(&e220[s2..]);

    let mut aec = EchoCanceller::new(rate);
    let out = run_aec(&mut aec, &echo, &far, rate);
    let mid_from = (35 * rate as usize) / 10;
    let end_from = (65 * rate as usize) / 10;
    let erle_mid = erle_db(&echo[mid_from..s2], &out[mid_from..s2]);
    let erle_end = erle_db(&echo[end_from..], &out[end_from..]);
    let stats = aec.stats();
    assert_eq!(
        stats.delay_changes, 1,
        "1-bin lag jitter (220 -> 230 -> 220 ms) must not reset after initial lock: {stats:?}"
    );
    assert!(
        erle_mid >= 20.0,
        "230 ms phase should converge without reset to >= 20 dB ERLE, got {erle_mid:.1} dB ({stats:?})"
    );
    assert!(
        erle_end >= 20.0,
        "return 220 ms phase should converge without reset to >= 20 dB ERLE, got {erle_end:.1} dB ({stats:?})"
    );
}

fn run_bus_tap_schedule(ticks_per_second: u32, quality: VoiceQuality, block_pattern: &[usize]) {
    let mixer_rate = 48_000u32;
    let mut app = App::new();
    app.insert_resource(AudioSettings {
        headless: true,
        sample_rate: mixer_rate,
        ..AudioSettings::default()
    });
    app.insert_resource(VoiceChatSettings {
        deterministic: true,
        quality,
        processing: ProcessingSettings {
            echo_cancel: true,
            ..Default::default()
        },
        ..Default::default()
    });
    app.add_plugins((AudioPlugin, VoiceChatPlugin { ticks_per_second }));

    let mic = FakeMicrophone::new(mixer_rate, 1);
    {
        app.world_mut().resource_mut::<VoiceChatTalk>().0 = true;
        let res = app.world().resource::<VoiceChatResource>();
        let mut s = res.0.lock().expect("lock");
        s.set_echo_reference(EchoReference::BusTap);
        s.set_channel(1, Some(true), Some(true), None)
            .expect("join channel 1");
        s.user_mut().consent = true;
        s.set_microphone(Box::new(mic.clone()));
        s.enable_microphone().expect("open fake microphone");
    }

    // One initial update so `voice_chat_output` enables the main-track echo reference tap.
    app.update();
    assert!(
        app.world().resource::<Audio>().echo_reference_tap_enabled(),
        "bus tap must be enabled before streaming"
    );

    // Play 7 seconds of speech-like audio on the Sfx bus (post-bus-tree final mix).
    let clip_samples = speech_like(mixer_rate as usize * 7, mixer_rate, 71, -16.0);
    let clip = SoundClip::new(clip_samples, mixer_rate).expect("valid clip");
    {
        let mut audio = app.world_mut().resource_mut::<Audio>();
        audio.play(&clip).expect("play on Sfx");
        audio.drain();
    }

    // 4-tap sparse room echo at 40 ms bulk delay (40..63 ms acoustic + ~20-40 ms schedule offset,
    // staying inside the 128 ms adaptive filter tail so AEC converges cleanly).
    let taps: [(usize, f32); 4] = [
        ((mixer_rate as usize * 40) / 1000, 0.50),
        ((mixer_rate as usize * 44) / 1000, 0.25),
        ((mixer_rate as usize * 51) / 1000, 0.15),
        ((mixer_rate as usize * 63) / 1000, 0.08),
    ];
    let total_updates = ticks_per_second as usize * 6;
    let warmup_updates = (ticks_per_second as usize / 5).max(4);
    let eval_start = ticks_per_second as usize * 4;
    let mut mono_history: Vec<f32> = Vec::with_capacity(mixer_rate as usize * 7);
    let mut echo_chunk: Vec<f32> = Vec::with_capacity(2048);
    let mut decoder = PcmCodec::new(quality);
    let mut decoded = vec![0.0f32; quality.frame_samples()];

    let mut warmup_underruns = 0u64;
    let mut eval_echo_energy = 0.0f64;
    let mut eval_echo_samples = 0usize;
    let mut eval_out_energy = 0.0f64;
    let mut eval_out_samples = 0usize;

    for u in 0..total_updates {
        let n = block_pattern[u % block_pattern.len()];
        let stereo = {
            let mut audio = app.world_mut().resource_mut::<Audio>();
            audio.render_offline(n).expect("offline render")
        };
        echo_chunk.clear();
        for lr in stereo.as_chunks::<2>().0 {
            let m = (lr[0] + lr[1]) * 0.5;
            let idx = mono_history.len();
            mono_history.push(m);
            let mut y = 0.0f32;
            for &(d, g) in &taps {
                if idx >= d {
                    y += g * mono_history[idx - d];
                }
            }
            echo_chunk.push(y);
        }
        if u >= eval_start {
            eval_echo_energy += energy(&echo_chunk);
            eval_echo_samples += echo_chunk.len();
        }
        mic.push(&echo_chunk);

        app.update();

        let (ps, outgoing) = {
            let res = app.world().resource::<VoiceChatResource>();
            let mut s = res.0.lock().expect("lock");
            (s.processing_stats(), s.take_outgoing())
        };
        if u == warmup_updates {
            warmup_underruns = ps.reference_underruns;
        }
        if u >= eval_start {
            for wire in &outgoing {
                let pkt = VoicePacket::parse(wire).expect("valid outgoing voice packet");
                let count = decoder
                    .decode(Some(pkt.payload), false, &mut decoded)
                    .expect("decode PCM frame");
                eval_out_energy += energy(&decoded[..count]);
                eval_out_samples += count;
            }
        }
    }

    let ps = {
        let res = app.world().resource::<VoiceChatResource>();
        let s = res.0.lock().expect("lock");
        s.processing_stats()
    };
    let steady_underruns = ps.reference_underruns.saturating_sub(warmup_underruns);
    assert_eq!(
        ps.reference_dropped, 0,
        "{ticks_per_second} fps {quality:?}: bus tap must not drop reference samples ({ps:?})"
    );
    assert_eq!(
        steady_underruns, 0,
        "{ticks_per_second} fps {quality:?}: bus tap must have 0 steady-state underruns over >2 s ({ps:?}, warmup={warmup_underruns})"
    );
    assert!(
        eval_out_samples >= quality.sample_rate() as usize,
        "{ticks_per_second} fps {quality:?}: expected decoded output samples, got {eval_out_samples}"
    );
    let echo_power = eval_echo_energy / eval_echo_samples.max(1) as f64;
    let out_power = eval_out_energy / eval_out_samples.max(1) as f64;
    let measured_erle = 10.0 * (echo_power / out_power.max(1e-30)).log10();
    assert!(
        measured_erle >= 20.0,
        "{ticks_per_second} fps {quality:?}: AEC must converge on delayed copy of tapped mix (>= 20 dB ERLE), got {measured_erle:.1} dB ({ps:?})"
    );
}

/// ADR-11843: `EchoReference::BusTap` must stay sample-aligned across 30 fps
/// (48 kHz -> 48 kHz) and 60 fps (48 kHz -> 16 kHz with kira 64-frame drains) schedules with zero
/// dropped reference samples, zero steady-state underruns, and >= 20 dB ERLE on a delayed copy of
/// the tapped mix.
#[test]
fn bus_tap_stays_sample_aligned_at_30_and_60_fps_and_converges_aec() {
    run_bus_tap_schedule(30, VoiceQuality::High, &[1600]);
    run_bus_tap_schedule(60, VoiceQuality::Narrow, &[768, 832]);
}
