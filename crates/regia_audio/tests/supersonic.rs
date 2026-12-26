// SPDX-License-Identifier: MPL-2.0
//! Acceptance tests for supersonic Doppler, retarded-time propagation, N-wave double sonic booms,
//! kilometer-scale ISO 9613-1 air absorption, and far silent flashes (`docs/specs/16-audio.md`
//! § 3h, ADR-15929).

use std::time::Duration;

use regia_app::{App, TimeUpdateStrategy};
use regia_audio::supersonic::{AtmosphereConditions, iso9613_attenuation_db_per_m, n_wave_pressure};
use regia_audio::{
    Audio, AudioEmitter, AudioListener, AudioMedium, AudioPlugin, AudioSettings, AudioSupersonic,
    EmitterFrame, ListenerFrame, MachConeState, SPEED_OF_SOUND, SonicBoomEvent, SoundAsset, SoundAssets,
    SoundClip, SupersonicUpdate, doppler_ratio_moving, spatialize,
};
use regia_core::math::Vec3;
use regia_ecs::prelude::*;
use regia_scene::Transform;
use regia_scene::floating_origin::Rebase;
use regia_scene::streaming::OriginShifted;

const RATE: u32 = 48_000;
const DT: f64 = 1.0 / 60.0;
const FRAMES_PER_TICK: usize = 800;

fn headless(medium: AudioMedium) -> Audio {
    let mut audio = Audio::new(&AudioSettings {
        headless: true,
        sample_rate: RATE,
        ..AudioSettings::default()
    });
    audio.set_medium(medium);
    audio.set_listener(ListenerFrame::looking_at(Vec3::ZERO, Vec3::Z));
    audio
}

fn sine_asset(hz: f32, seconds: f32, amp: f32) -> SoundAsset {
    let len = (seconds * RATE as f32).round() as usize;
    let samples: Vec<f32> = (0..len)
        .map(|i| {
            let t = i as f32 / RATE as f32;
            (std::f32::consts::TAU * hz * t).sin() * amp
        })
        .collect();
    SoundAsset::from_clip(&SoundClip::new(samples, RATE).expect("sine clip"))
}

fn mono_sum(stereo: &[f32]) -> Vec<f32> {
    let (pairs, _) = stereo.as_chunks::<2>();
    pairs.iter().map(|pair| 0.5 * (pair[0] + pair[1])).collect()
}

fn rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum: f64 = samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
    (sum / samples.len() as f64).sqrt() as f32
}

fn window(mono: &[f32], from_s: f64, to_s: f64) -> &[f32] {
    let a = ((from_s * f64::from(RATE)).round() as usize).min(mono.len());
    let b = ((to_s * f64::from(RATE)).round() as usize).min(mono.len());
    &mono[a..b]
}

fn goertzel(samples: &[f32], hz: f32) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let k = std::f32::consts::TAU * hz / RATE as f32;
    let coeff = 2.0 * k.cos();
    let (mut s1, mut s2) = (0.0f32, 0.0f32);
    for &x in samples {
        let s0 = x + coeff * s1 - s2;
        s2 = s1;
        s1 = s0;
    }
    (s1 * s1 + s2 * s2 - coeff * s1 * s2).max(0.0).sqrt() / samples.len() as f32
}

fn fnv1a_samples(samples: &[f32]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for s in samples {
        for b in s.to_bits().to_le_bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    h
}

/// Finds the two strongest separated positive boom peaks (seconds) inside `[start_s, end_s]`.
fn find_double_boom_peaks(mono: &[f32], start_s: f64, end_s: f64, min_sep_s: f64) -> (f64, f64) {
    let a = ((start_s * f64::from(RATE)).round() as usize).min(mono.len());
    let b = ((end_s * f64::from(RATE)).round() as usize).min(mono.len());
    let slice = &mono[a..b];
    let (idx1, _) = slice
        .iter()
        .enumerate()
        .max_by(|(_, x), (_, y)| x.total_cmp(y))
        .expect("first peak");
    let guard = (min_sep_s * 0.5 * f64::from(RATE)).round() as usize;
    let (idx2, _) = slice
        .iter()
        .enumerate()
        .filter(|(i, _)| i.abs_diff(idx1) >= guard)
        .max_by(|(_, x), (_, y)| x.total_cmp(y))
        .expect("second peak");
    let (first, second) = if idx1 < idx2 { (idx1, idx2) } else { (idx2, idx1) };
    (
        (a + first) as f64 / f64::from(RATE),
        (a + second) as f64 / f64::from(RATE),
    )
}

fn first_onset_secs(mono: &[f32], threshold: f32) -> Option<f64> {
    mono.iter()
        .position(|s| s.abs() > threshold)
        .map(|i| i as f64 / f64::from(RATE))
}

/// Acceptance 1: a 150 m/s source is unchanged from today's Doppler (subsonic regression stays).
#[test]
fn subsonic_150_mps_doppler_is_unchanged() {
    let c = SPEED_OF_SOUND;
    let expected_approach = c / (c - 150.0);
    let expected_recede = c / (c + 150.0);

    // Existing spatialize / doppler_ratio_moving are untouched.
    assert!((doppler_ratio_moving(150.0, 0.0, 1.0) - expected_approach).abs() < 1e-5);
    assert!((doppler_ratio_moving(-150.0, 0.0, 1.0) - expected_recede).abs() < 1e-5);

    let listener = ListenerFrame::looking_at(Vec3::ZERO, Vec3::NEG_Z);
    let emitter_cfg = AudioEmitter {
        min_distance: 10.0,
        max_distance: 5_000.0,
        doppler_factor: 1.0,
        ..AudioEmitter::default()
    };
    let approaching = spatialize(
        &listener,
        &EmitterFrame {
            position: Vec3::new(0.0, 0.0, -500.0),
            velocity: Vec3::new(0.0, 0.0, 150.0),
            forward: Vec3::Z,
        },
        &emitter_cfg,
    );
    assert!(
        (approaching.pitch_ratio - expected_approach).abs() < 1e-5,
        "spatialize 150 m/s approach: {} vs {expected_approach}",
        approaching.pitch_ratio
    );

    // Retarded-time propagation on a 150 m/s source also yields the exact same subsonic Doppler
    // ratio on radial approach and recession, stays Subsonic, never reverses time, and fires no boom.
    let mut audio = headless(AudioMedium::earth());
    let mut sounds = SoundAssets::default();
    sounds.add("jet", sine_asset(400.0, 1.0, 0.3));
    let entity = Entity::from_raw_u32(10).expect("entity");
    let mut emitter = AudioEmitter {
        sound_name: "jet".into(),
        min_distance: 50.0,
        max_distance: 10_000.0,
        doppler_factor: 1.0,
        ..AudioEmitter::default()
    };
    emitter.looping = true;
    let supersonic = AudioSupersonic {
        body_length_m: 20.0,
        ..AudioSupersonic::default()
    };

    // Start 450 m away along -X, moving toward origin at +150 m/s (passes origin at t = 3.0 s).
    let mut approach_ratio = None;
    let mut recede_ratio = None;
    for step in 0..360 {
        let t = step as f64 * DT;
        let x = -450.0 + 150.0 * t as f32;
        let update = SupersonicUpdate {
            entity,
            config: supersonic.clone(),
            emitter: Some(emitter.clone()),
            frame: EmitterFrame {
                position: Vec3::new(x, 0.0, 0.0),
                velocity: Vec3::new(150.0, 0.0, 0.0),
                forward: Vec3::X,
            },
        };
        audio.sync_supersonic(std::slice::from_ref(&update), DT as f32, Some(&sounds));
        let query = audio.supersonic_state(entity).expect("tracked supersonic state");
        assert_eq!(query.cone_state, MachConeState::Subsonic);
        assert!(
            query.arrivals.iter().all(|a| !a.time_reversed),
            "subsonic source must never time-reverse"
        );
        if t > 1.8 && t < 2.5 && approach_ratio.is_none() && !query.arrivals.is_empty() {
            approach_ratio = Some(query.arrivals[0].doppler_ratio);
        }
        if t > 3.5 && recede_ratio.is_none() && !query.arrivals.is_empty() {
            recede_ratio = Some(query.arrivals[0].doppler_ratio);
        }
        audio.tick(DT);
        let _ = audio.render_offline(FRAMES_PER_TICK).expect("offline");
    }

    assert!(
        audio.take_sonic_booms().is_empty(),
        "150 m/s source must never trigger a sonic boom"
    );
    let got_approach = approach_ratio.expect("heard on approach");
    let got_recede = recede_ratio.expect("heard on recession");
    assert!(
        (got_approach - expected_approach).abs() < 1e-3,
        "retarded 150 m/s approach {got_approach} vs {expected_approach}"
    );
    assert!(
        (got_recede - expected_recede).abs() < 1e-3,
        "retarded 150 m/s recede {got_recede} vs {expected_recede}"
    );
}

fn run_supersonic_pass(
    speed: f32,
    miss_m: f32,
    body_length_m: f32,
    with_engine_sound: bool,
) -> (Vec<f32>, Vec<SonicBoomEvent>, f64) {
    let mut audio = headless(AudioMedium::earth());
    let mut sounds = SoundAssets::default();
    sounds.add("roar", sine_asset(300.0, 1.0, 0.25));
    let entity = Entity::from_raw_u32(20).expect("entity");
    let x_start = -2_400.0_f32;
    let emitter = with_engine_sound.then(|| AudioEmitter {
        sound_name: "roar".into(),
        min_distance: 100.0,
        max_distance: 20_000.0,
        doppler_factor: 1.0,
        air_absorption: true,
        ..AudioEmitter::default()
    });
    let config = AudioSupersonic {
        body_length_m,
        boom_gain: 1.0,
        ..AudioSupersonic::default()
    };

    let c = f64::from(SPEED_OF_SOUND);
    let v = f64::from(speed);
    let h = f64::from(miss_m);
    let mach = v / c;
    let t_cpa = f64::from(-x_start) / v;
    let expected_boom_t = t_cpa + h * (mach * mach - 1.0).sqrt() / v;

    let mut out = Vec::new();
    let mut events = Vec::new();
    let total_steps = ((expected_boom_t + 1.5) / DT).ceil() as usize;
    let mut saw_ahead = false;
    let mut saw_inside = false;
    for step in 0..total_steps {
        let t = step as f64 * DT;
        let x = x_start + speed * t as f32;
        let update = SupersonicUpdate {
            entity,
            config: config.clone(),
            emitter: emitter.clone(),
            frame: EmitterFrame {
                position: Vec3::new(x, 0.0, miss_m),
                velocity: Vec3::new(speed, 0.0, 0.0),
                forward: Vec3::X,
            },
        };
        audio.sync_supersonic(std::slice::from_ref(&update), DT as f32, Some(&sounds));
        let state = audio.supersonic_state(entity).expect("state");
        if t < expected_boom_t - 0.1 {
            assert_eq!(
                state.cone_state,
                MachConeState::AheadOfCone,
                "must be ahead of cone at t={t:.3} (boom at {expected_boom_t:.3})"
            );
            assert!(
                state.arrivals.is_empty(),
                "must have zero retarded arrivals ahead of cone at t={t:.3}"
            );
            saw_ahead = true;
        }
        if t > expected_boom_t + 0.25 {
            assert_eq!(state.cone_state, MachConeState::InsideCone);
            saw_inside = true;
        }
        events.extend(audio.take_sonic_booms());
        audio.tick(DT);
        out.extend(audio.render_offline(FRAMES_PER_TICK).expect("offline"));
    }
    assert!(
        saw_ahead && saw_inside,
        "must transition from ahead to inside cone"
    );
    (out, events, expected_boom_t)
}

/// Acceptance 2 & 3: 600 m/s source passing 1 km away gives silence ahead of the Mach cone, then
/// a double boom at the exact arrival time (within 10 ms), with shock gap matching length/speed.
#[test]
fn supersonic_600_mps_pass_at_1km_gives_silence_then_double_boom_at_exact_arrival() {
    for &(speed, body_len) in &[(600.0_f32, 60.0_f32), (600.0, 18.0), (750.0, 30.0)] {
        let (stereo, events, expected_boom_t) = run_supersonic_pass(speed, 1_000.0, body_len, false);
        let mono = mono_sum(&stereo);
        let expected_gap = f64::from(body_len) / f64::from(speed);

        assert_eq!(
            events.len(),
            1,
            "one supersonic pass must fire exactly one double-boom event (got {})",
            events.len()
        );
        let ev = events[0];
        assert!(
            (ev.arrival_time_secs - expected_boom_t).abs() < 0.002,
            "event arrival {:.5} s vs analytic {:.5} s (speed={speed})",
            ev.arrival_time_secs,
            expected_boom_t
        );
        assert!(
            (f64::from(ev.shock_gap_secs) - expected_gap).abs() < 1e-4,
            "event shock gap {} vs {expected_gap}",
            ev.shock_gap_secs
        );

        // Complete silence ahead of the Mach cone (including past CPA!).
        let before = window(&mono, 0.0, expected_boom_t - 0.002);
        assert!(
            rms(before) < 1e-7,
            "must be completely silent ahead of Mach cone (rms={})",
            rms(before)
        );

        // Onset of the boom arrives within 10 ms of the exact theoretical arrival time.
        let onset = first_onset_secs(&mono, 1e-3).expect("boom onset in rendered PCM");
        assert!(
            (onset - expected_boom_t).abs() < 0.010,
            "PCM boom onset {onset:.4} s vs analytic {expected_boom_t:.4} s (error {:.2} ms)",
            (onset - expected_boom_t).abs() * 1000.0
        );

        // Classic double boom: two distinct peaks separated by body_length / speed.
        let (p1, p2) = find_double_boom_peaks(
            &mono,
            expected_boom_t - 0.01,
            expected_boom_t + expected_gap + 0.08,
            expected_gap,
        );
        assert!(
            (p1 - expected_boom_t).abs() < 0.010,
            "nose boom peak {p1:.4} s vs analytic {expected_boom_t:.4} s"
        );
        let measured_gap = p2 - p1;
        assert!(
            (measured_gap - expected_gap).abs() < 0.003,
            "double boom gap {measured_gap:.4} s vs length/speed {expected_gap:.4} s (len={body_len}, speed={speed})"
        );
    }
}

/// Acceptance 4: no clicks at the cone crossing (both boom-only and continuous emitter + boom).
#[test]
fn no_clicks_at_mach_cone_crossing() {
    for with_engine in [false, true] {
        let (stereo, events, expected_boom_t) = run_supersonic_pass(600.0, 1_000.0, 48.0, with_engine);
        assert_eq!(events.len(), 1);
        let mono = mono_sum(&stereo);
        // Inspect the entire cone-crossing region from 50 ms before arrival to 250 ms after.
        let cross = window(&mono, expected_boom_t - 0.05, expected_boom_t + 0.25);
        let max_step = cross
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0_f32, f32::max);
        let peak = cross.iter().map(|s| s.abs()).fold(0.0_f32, f32::max);
        assert!(peak > 0.05, "boom/signal must be clearly audible (peak={peak})");
        // Smooth rise time (>= 1.5 ms = 72 samples at 48 kHz) and ISO 9613-1 air absorption over
        // 1.2 km keep sample-to-sample steps far below a click step (a click would jump ~peak in 1
        // sample; smooth crossing stays < 0.08 * peak + 0.01).
        assert!(
            max_step < 0.08 * peak + 0.01,
            "click detected at cone crossing (with_engine={with_engine}): max_step={max_step:.5}, peak={peak:.5}"
        );
    }
}

/// Retarded-time physics inside the Mach cone: the approaching segment is heard time-reversed!
#[test]
fn supersonic_approaching_segment_is_heard_time_reversed_inside_cone() {
    let mut audio = headless(AudioMedium::earth());
    // Construct a 5 s non-looping clip with two distinct bursts before the caustic emission time
    // tau_c (~2.17 s for x_start = -2000, v = 600, h = 1000):
    //   - Burst A (early):  tau in [0.40, 0.70] s, 300 Hz tone
    //   - Burst B (later):  tau in [1.30, 1.60] s, 600 Hz tone
    //   - Silence after tau = 1.80 s (so the forward branch tau_1 > 2.17 s is silent and we
    //     isolate the reversed approaching branch tau_2 < 2.17 s cleanly!)
    let total_samples = 5 * RATE as usize;
    let mut clip_samples = vec![0.0f32; total_samples];
    for (i, sample) in clip_samples.iter_mut().enumerate() {
        let t = i as f32 / RATE as f32;
        if (0.40..=0.70).contains(&t) {
            let env = ((t - 0.40) / 0.02).min((0.70 - t) / 0.02).min(1.0);
            *sample = (std::f32::consts::TAU * 300.0 * t).sin() * 0.6 * env;
        } else if (1.30..=1.60).contains(&t) {
            let env = ((t - 1.30) / 0.02).min((1.60 - t) / 0.02).min(1.0);
            *sample = (std::f32::consts::TAU * 600.0 * t).sin() * 0.6 * env;
        }
    }
    let mut sounds = SoundAssets::default();
    sounds.add(
        "bursts",
        SoundAsset::from_clip(&SoundClip::new(clip_samples, RATE).expect("clip")),
    );

    let entity = Entity::from_raw_u32(30).expect("entity");
    let emitter = AudioEmitter {
        sound_name: "bursts".into(),
        looping: false,
        min_distance: 200.0,
        max_distance: 25_000.0,
        doppler_factor: 1.0,
        air_absorption: false,
        ..AudioEmitter::default()
    };
    let config = AudioSupersonic {
        body_length_m: 20.0,
        // Mute the N-wave boom so we measure purely the retarded-time reversed continuous branches.
        boom_gain: 0.0,
        ..AudioSupersonic::default()
    };

    // Pass at 600 m/s, 1000 m miss, starting at x = -2000 m (tau_c = 2.1706 s, t_boom = 5.7223 s).
    // Burst B (tau = 1.45 s, x = -1130 m, R = 1508.9 m) arrives at t_B = 1.45 + 1508.9/343.3 = 5.845 s!
    // Burst A (tau = 0.55 s, x = -1670 m, R = 1946.5 m) arrives at t_A = 0.55 + 1946.5/343.3 = 6.220 s!
    // Notice t_B < t_A: LATER burst B arrives BEFORE EARLIER burst A (time reversed!!).
    let mut saw_reversed_branch = false;
    let mut saw_forward_branch = false;
    let mut out = Vec::new();
    for step in 0..450 {
        let t = step as f64 * DT;
        let x = -2_000.0 + 600.0 * t as f32;
        let update = SupersonicUpdate {
            entity,
            config: config.clone(),
            emitter: Some(emitter.clone()),
            frame: EmitterFrame {
                position: Vec3::new(x, 0.0, 1_000.0),
                velocity: Vec3::new(600.0, 0.0, 0.0),
                forward: Vec3::X,
            },
        };
        audio.sync_supersonic(std::slice::from_ref(&update), DT as f32, Some(&sounds));
        let state = audio.supersonic_state(entity).expect("state");
        if state
            .arrivals
            .iter()
            .any(|a| a.time_reversed && a.doppler_ratio < 0.0)
        {
            saw_reversed_branch = true;
        }
        if state
            .arrivals
            .iter()
            .any(|a| !a.time_reversed && a.doppler_ratio > 0.0)
        {
            saw_forward_branch = true;
        }
        audio.tick(DT);
        out.extend(audio.render_offline(FRAMES_PER_TICK).expect("offline"));
    }

    assert!(
        saw_forward_branch,
        "must have forward receding branch inside cone"
    );
    assert!(
        saw_reversed_branch,
        "must have time-reversed approaching branch inside cone"
    );

    let mono = mono_sum(&out);
    // Silence before cone crossing (~5.72 s).
    assert!(rms(window(&mono, 0.0, 5.65)) < 1e-6);
    // Burst B (emitted LATER at tau ~ 1.45 s) arrives FIRST around t ~ 5.80..6.00 s.
    let early_arrival_energy = rms(window(&mono, 5.75, 6.02));
    // Gap between bursts around t ~ 6.03..6.10 s is quieter.
    // Burst A (emitted EARLIER at tau ~ 0.55 s) arrives SECOND around t ~ 6.10..6.45 s.
    let late_arrival_energy = rms(window(&mono, 6.10, 6.45));
    assert!(
        early_arrival_energy > 1e-3,
        "later-emitted Burst B must arrive first on reversed branch (rms={early_arrival_energy})"
    );
    assert!(
        late_arrival_energy > 1e-3,
        "earlier-emitted Burst A must arrive second on reversed branch (rms={late_arrival_energy})"
    );
}

/// Kilometer-scale ISO 9613-1 air absorption attenuates high frequencies sharply over 1-5 km
/// while preserving low frequencies.
#[test]
fn air_absorption_over_kilometers_follows_iso9613() {
    let std_air = AtmosphereConditions::default(); // 20 C, 50% RH, 101.325 kPa
    let a125 = iso9613_attenuation_db_per_m(125.0, &std_air) * 1000.0;
    let a1k = iso9613_attenuation_db_per_m(1_000.0, &std_air) * 1000.0;
    let a4k = iso9613_attenuation_db_per_m(4_000.0, &std_air) * 1000.0;
    // Standard ISO 9613-1 values at 20 C, 50% RH: ~0.45, ~4.66, ~29.65 dB/km.
    assert!((0.35..0.55).contains(&a125), "125 Hz dB/km = {a125}");
    assert!((4.3..5.0).contains(&a1k), "1 kHz dB/km = {a1k}");
    assert!((28.0..32.0).contains(&a4k), "4 kHz dB/km = {a4k}");

    // Render a dual-tone (120 Hz + 3500 Hz) source at 500 m vs 3000 m and verify highs drop far
    // more than lows over kilometers.
    let measure_brightness = |dist_m: f32| -> f32 {
        let mut audio = headless(AudioMedium::earth());
        let len = (2.0 * RATE as f32) as usize;
        let samples: Vec<f32> = (0..len)
            .map(|i| {
                let t = i as f32 / RATE as f32;
                0.25 * (std::f32::consts::TAU * 120.0 * t).sin()
                    + 0.25 * (std::f32::consts::TAU * 3_500.0 * t).sin()
            })
            .collect();
        let mut sounds = SoundAssets::default();
        sounds.add(
            "dual",
            SoundAsset::from_clip(&SoundClip::new(samples, RATE).expect("clip")),
        );
        let entity = Entity::from_raw_u32(40).expect("entity");
        let emitter = AudioEmitter {
            sound_name: "dual".into(),
            min_distance: 500.0,
            max_distance: 20_000.0,
            air_absorption: true,
            ..AudioEmitter::default()
        };
        let config = AudioSupersonic {
            boom_gain: 0.0,
            ..AudioSupersonic::default()
        };
        let delay = f64::from(dist_m) / f64::from(SPEED_OF_SOUND);
        let steps = ((delay + 1.0) / DT).ceil() as usize;
        let mut out = Vec::new();
        for _ in 0..steps {
            let update = SupersonicUpdate {
                entity,
                config: config.clone(),
                emitter: Some(emitter.clone()),
                frame: EmitterFrame {
                    position: Vec3::new(0.0, 0.0, dist_m),
                    velocity: Vec3::ZERO,
                    forward: Vec3::NEG_Z,
                },
            };
            audio.sync_supersonic(std::slice::from_ref(&update), DT as f32, Some(&sounds));
            audio.tick(DT);
            out.extend(audio.render_offline(FRAMES_PER_TICK).expect("offline"));
        }
        let mono = mono_sum(&out);
        let seg = window(&mono, delay + 0.15, delay + 0.85);
        let low = goertzel(seg, 120.0);
        let high = goertzel(seg, 3_500.0);
        assert!(low > 1e-4, "120 Hz must survive {dist_m} m (got {low})");
        high / low.max(1e-12)
    };

    let b_500 = measure_brightness(500.0);
    let b_3000 = measure_brightness(3_000.0);
    assert!(
        b_3000 < b_500 * 0.15,
        "3 km must strongly absorb 3.5 kHz relative to 120 Hz: 3 km {b_3000:.4} vs 500 m {b_500:.4}"
    );
}

/// Far silent flash followed much later by the boom (no special cases):
/// 1) Stationary 3 km flash is silent for ~8.74 s then arrives at exact retarded time.
/// 2) High-altitude supersonic entry that decelerates to subsonic 140 m/s still delivers its
///    late double sonic boom seconds later from the earlier supersonic segment!
#[test]
fn far_silent_flash_followed_much_later_by_boom_without_special_cases() {
    // Part A: Stationary far flash 3 km away (even with a listener moving toward it at 100 m/s!).
    {
        let mut audio = headless(AudioMedium::earth());
        let mut sounds = SoundAssets::default();
        sounds.add("flash", sine_asset(180.0, 0.5, 0.6));
        let entity = Entity::from_raw_u32(50).expect("entity");
        let emitter = AudioEmitter {
            sound_name: "flash".into(),
            looping: false,
            min_distance: 200.0,
            max_distance: 20_000.0,
            air_absorption: true,
            ..AudioEmitter::default()
        };
        let config = AudioSupersonic {
            boom_gain: 0.0,
            ..AudioSupersonic::default()
        };
        // Source at (0, 0, 3000), listener starts at origin moving along +Z at 100 m/s.
        // Wavefront from tau=0 reaches listener when 3000 - 100*t = 343.3*t => t = 3000/443.3 = 6.7674 s.
        let expected_t = 3_000.0 / (f64::from(SPEED_OF_SOUND) + 100.0);
        let mut out = Vec::new();
        let steps = ((expected_t + 0.6) / DT).ceil() as usize;
        for step in 0..steps {
            let t = step as f64 * DT;
            let mut listener = ListenerFrame::looking_at(Vec3::new(0.0, 0.0, 100.0 * t as f32), Vec3::Z);
            listener.velocity = Vec3::new(0.0, 0.0, 100.0);
            audio.set_listener(listener);
            let update = SupersonicUpdate {
                entity,
                config: config.clone(),
                emitter: Some(emitter.clone()),
                frame: EmitterFrame {
                    position: Vec3::new(0.0, 0.0, 3_000.0),
                    velocity: Vec3::ZERO,
                    forward: Vec3::NEG_Z,
                },
            };
            audio.sync_supersonic(std::slice::from_ref(&update), DT as f32, Some(&sounds));
            audio.tick(DT);
            out.extend(audio.render_offline(FRAMES_PER_TICK).expect("offline"));
        }
        let mono = mono_sum(&out);
        assert!(
            rms(window(&mono, 0.0, expected_t - 0.02)) < 1e-7,
            "far flash must be completely silent before wavefront arrives"
        );
        let onset = first_onset_secs(&mono, 1e-4).expect("late flash sound arrives");
        assert!(
            (onset - expected_t).abs() < 0.010,
            "moving-listener flash arrival {onset:.4} s vs exact {expected_t:.4} s"
        );
    }

    // Part B: Supersonic pod appears high up (silent flash at t=0), flies supersonically at
    // 650 m/s for 2.5 s while 2.2 km away, then decelerates to subsonic 140 m/s. The double sonic
    // boom from its earlier supersonic leg arrives AFTER it is already subsonic!
    {
        let mut audio = headless(AudioMedium::earth());
        let entity = Entity::from_raw_u32(51).expect("entity");
        let config = AudioSupersonic {
            body_length_m: 32.5, // 32.5 / 650 = 50 ms shock gap
            boom_gain: 1.0,
            ..AudioSupersonic::default()
        };
        let mut events = Vec::new();
        let mut pos = Vec3::new(-1_800.0, 1_500.0, 1_200.0);
        let mut subsonic_since = None;
        let mut out = Vec::new();
        for step in 0..720 {
            let t = step as f64 * DT;
            let speed = if t < 2.5 {
                650.0_f32
            } else if t < 3.5 {
                let u = ((t - 2.5) / 1.0) as f32;
                650.0 + (140.0 - 650.0) * u
            } else {
                if subsonic_since.is_none() {
                    subsonic_since = Some(t);
                }
                140.0
            };
            let vel = Vec3::new(speed, -60.0, 0.0);
            let update = SupersonicUpdate {
                entity,
                config: config.clone(),
                emitter: None,
                frame: EmitterFrame {
                    position: pos,
                    velocity: vel,
                    forward: vel.normalize_or_zero(),
                },
            };
            audio.sync_supersonic(std::slice::from_ref(&update), DT as f32, None);
            events.extend(audio.take_sonic_booms());
            audio.tick(DT);
            out.extend(audio.render_offline(FRAMES_PER_TICK).expect("offline"));
            pos += vel * DT as f32;
        }
        let sub_t = subsonic_since.expect("pod became subsonic");
        assert_eq!(events.len(), 1, "late double boom from supersonic entry");
        let ev = events[0];
        assert!(
            ev.arrival_time_secs > sub_t + 1.0,
            "boom arrived at {:.2} s, well after pod slowed to subsonic at {:.2} s",
            ev.arrival_time_secs,
            sub_t
        );
        let mono = mono_sum(&out);
        assert!(
            rms(window(&mono, 0.0, ev.arrival_time_secs - 0.01)) < 1e-7,
            "silent before late boom arrives"
        );
        let onset = first_onset_secs(&mono, 1e-3).expect("late boom in PCM");
        assert!((onset - ev.arrival_time_secs).abs() < 0.010);
    }
}

/// Acceptance 5: deterministic rendering (identical PCM hashes and identical events across runs).
#[test]
fn supersonic_rendering_is_deterministic() {
    let (pcm_a, events_a, _) = run_supersonic_pass(600.0, 1_000.0, 48.0, true);
    let (pcm_b, events_b, _) = run_supersonic_pass(600.0, 1_000.0, 48.0, true);
    assert_eq!(events_a, events_b);
    assert_eq!(pcm_a.len(), pcm_b.len());
    assert_eq!(fnv1a_samples(&pcm_a), fnv1a_samples(&pcm_b));
}

/// N-wave pressure waveform sanity: causal silence before t=0, zero DC integral, symmetric nose
/// and tail shocks separated by `gap_secs`.
#[test]
fn n_wave_pressure_is_causal_dc_balanced_and_has_two_shocks() {
    let gap = 0.08_f64;
    let rise = 0.002_f64;
    assert_eq!(n_wave_pressure(-0.01, gap, rise), 0.0);
    assert_eq!(n_wave_pressure(0.0, gap, rise), 0.0);

    let dt = 1.0 / f64::from(RATE);
    let n = (0.20 * f64::from(RATE)) as usize;
    let samples: Vec<f64> = (0..n)
        .map(|i| n_wave_pressure(i as f64 * dt, gap, rise))
        .collect();
    let mean = samples.iter().sum::<f64>() / n as f64;
    assert!(mean.abs() < 5e-3, "N-wave must be near-zero DC (mean={mean})");

    // Derivative peaks at nose shock and tail shock separated by `gap`.
    let deriv: Vec<f64> = samples.windows(2).map(|w| (w[1] - w[0]) / dt).collect();
    let (i1, _) = deriv
        .iter()
        .enumerate()
        .max_by(|(_, a), (_, b)| a.total_cmp(b))
        .expect("shock 1");
    let guard = (gap * 0.5 * f64::from(RATE)) as usize;
    let (i2, _) = deriv
        .iter()
        .enumerate()
        .filter(|(i, _)| i.abs_diff(i1) >= guard)
        .max_by(|(_, a), (_, b)| a.total_cmp(b))
        .expect("shock 2");
    let measured_gap = (i2 as f64 - i1 as f64).abs() * dt;
    assert!(
        (measured_gap - gap).abs() < 0.001,
        "N-wave shock derivative gap {measured_gap:.5} vs {gap:.5}"
    );
}

/// Full ECS App + AudioPlugin integration, including OriginShifted rebase mid-flight.
#[test]
fn ecs_app_fires_sonic_boom_message_and_survives_origin_rebase() {
    #[derive(Resource, Default)]
    struct Caught(Vec<SonicBoomEvent>);

    fn catch(mut reader: MessageReader<SonicBoomEvent>, mut caught: ResMut<Caught>) {
        caught.0.extend(reader.read().copied());
    }

    let mut app = App::new();
    app.insert_resource(AudioSettings {
        headless: true,
        sample_rate: RATE,
        ..Default::default()
    });
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(DT)));
    app.add_plugins(AudioPlugin);
    app.init_resource::<Caught>();
    app.add_systems(regia_app::Update, catch);

    let listener = app
        .world_mut()
        .spawn((AudioListener::default(), Transform::IDENTITY))
        .id();
    let source = app
        .world_mut()
        .spawn((
            AudioSupersonic {
                body_length_m: 36.0, // 36 / 600 = 60 ms
                ..AudioSupersonic::default()
            },
            Transform::from_translation(Vec3::new(-2_000.0, 0.0, 1_000.0)),
        ))
        .id();

    let mut shift_accum = Vec3::ZERO;
    for step in 0..420 {
        let t = step as f64 * DT;
        // Trigger a 4 km world origin rebase at t = 2.5 s!
        if step == 150 {
            let delta = Vec3::new(4_096.0, 0.0, 0.0);
            shift_accum += delta;
            if let Some(mut lt) = app.world_mut().get_mut::<Transform>(listener) {
                lt.translation -= delta;
            }
            app.world_mut().write_message(OriginShifted {
                rebase: Rebase {
                    cell_delta: [1, 0, 0],
                    shift: delta.to_array(),
                },
                origin_cell: [1, 0, 0],
            });
        }
        if let Some(mut st) = app.world_mut().get_mut::<Transform>(source) {
            st.translation = Vec3::new(-2_000.0 + 600.0 * t as f32, 0.0, 1_000.0) - shift_accum;
        }
        app.update();
        let _ = app
            .world_mut()
            .resource_mut::<Audio>()
            .render_offline(FRAMES_PER_TICK)
            .expect("offline");
    }

    let caught = &app.world().resource::<Caught>().0;
    assert_eq!(
        caught.len(),
        1,
        "origin rebase must not cause phantom or missed booms (got {})",
        caught.len()
    );
    let c = f64::from(SPEED_OF_SOUND);
    let m = 600.0 / c;
    let expected = 2_000.0 / 600.0 + 1_000.0 * (m * m - 1.0).sqrt() / 600.0;
    assert!(
        (caught[0].arrival_time_secs - expected).abs() < 0.010,
        "ECS arrival {:.4} s vs analytic {:.4} s",
        caught[0].arrival_time_secs,
        expected
    );
    assert!((caught[0].shock_gap_secs - 0.060).abs() < 1e-3);
}
