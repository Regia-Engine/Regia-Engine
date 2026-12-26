// SPDX-License-Identifier: MPL-2.0
//! Multirotor audio acceptance tests (ADR-15930):
//! - Blade-pass fundamental frequency matches `(rpm / 60) * blades` in spectral analysis
//!   (and electric motor whine matches `(rpm / 60) * (pole_count / 2)`).
//! - Higher load raises both RMS level and spectral brightness (centroid).
//! - Four rotors at slightly different RPM produce genuine acoustic beating at `|f1 - f2|`.
//! - Fast RPM / load / boost / airspeed changes produce no zipper noise or clicks at control boundaries.
//! - Jet-boost and air-wake layers track boost and airspeed in both level and spectral band.
//! - Spatialization through existing `AudioEmitter` pipeline (distance, pan, Doppler, occlusion,
//!   HRTF track rebuild, budget, despawn).
//! - Per-voice CPU cost telemetry is recorded and finite.

use std::time::Duration;

use regia_app::{App, TimeUpdateStrategy};
use regia_audio::{
    Audio, AudioEmitter, AudioListener, AudioOcclusion, AudioPlugin, AudioSettings, BusLayout, EmitterFrame,
    EmitterUpdate, ListenerFrame, RotorAudio, RotorAudioBudget, RotorAudioConfig, RotorAudioInputs,
    RotorAudioModel, RotorAudioPlugin, RotorAudioRuntime, RotorSynthCore, RotorSynthShared, measure_loudness,
};
use regia_core::math::Vec3;
use regia_ecs::ecs::entity::EntityIndex;
use regia_ecs::prelude::Entity;
use regia_scene::{ScenePlugin, Transform};
use rustfft::{FftPlanner, num_complex::Complex};

const RATE: u32 = 48_000;
const DT: f32 = 1.0 / 60.0;
const TICK_FRAMES: usize = 800; // 48_000 / 60

fn entity(index: u32) -> Entity {
    Entity::from_index(EntityIndex::from_raw_u32(index).expect("valid entity index"))
}

fn headless_audio() -> Audio {
    let mut audio = Audio::new(&AudioSettings {
        headless: true,
        buses: BusLayout::default_tree(),
        ..AudioSettings::default()
    });
    audio.set_listener(ListenerFrame::looking_at(Vec3::ZERO, Vec3::NEG_Z));
    audio
}

fn mono_from_stereo(interleaved: &[f32]) -> Vec<f32> {
    interleaved
        .as_chunks::<2>()
        .0
        .iter()
        .map(|f| 0.5 * (f[0] + f[1]))
        .collect()
}

fn channel_rms(interleaved: &[f32]) -> (f32, f32) {
    let chunks = interleaved.as_chunks::<2>().0;
    let n = chunks.len().max(1) as f64;
    let l: f64 = chunks.iter().map(|f| f64::from(f[0]) * f64::from(f[0])).sum();
    let r: f64 = chunks.iter().map(|f| f64::from(f[1]) * f64::from(f[1])).sum();
    ((l / n).sqrt() as f32, (r / n).sqrt() as f32)
}

fn rms(samples: &[f32]) -> f32 {
    let sum: f64 = samples.iter().map(|&x| f64::from(x) * f64::from(x)).sum();
    (sum / samples.len().max(1) as f64).sqrt() as f32
}

/// Hann-windowed real-to-complex magnitude spectrum (`0..=n/2`), returning `(bin_hz, magnitudes)`.
fn magnitude_spectrum(samples: &[f32], sample_rate: u32) -> (f32, Vec<f32>) {
    let n = samples.len();
    assert!(n >= 64);
    let mut planner = FftPlanner::<f64>::new();
    let fft = planner.plan_fft_forward(n);
    let mut buf: Vec<Complex<f64>> = samples
        .iter()
        .enumerate()
        .map(|(i, &x)| {
            let w = 0.5 * (1.0 - (std::f64::consts::TAU * i as f64 / n as f64).cos());
            Complex::new(f64::from(x) * w, 0.0)
        })
        .collect();
    fft.process(&mut buf);
    let mags: Vec<f32> = buf[..=n / 2]
        .iter()
        .map(|c| (c.norm() / n as f64) as f32)
        .collect();
    (sample_rate as f32 / n as f32, mags)
}

/// Peak frequency (Hz, with parabolic bin interpolation) inside `[min_hz, max_hz]`.
fn peak_frequency_in_band(samples: &[f32], sample_rate: u32, min_hz: f32, max_hz: f32) -> (f32, f32) {
    let (bin_hz, mags) = magnitude_spectrum(samples, sample_rate);
    let lo = ((min_hz / bin_hz).floor() as usize).max(1);
    let hi = ((max_hz / bin_hz).ceil() as usize).min(mags.len().saturating_sub(2));
    let mut best_k = lo;
    let mut best_m = -1.0f32;
    for (k, &m) in mags.iter().enumerate().take(hi + 1).skip(lo) {
        if m > best_m {
            best_m = m;
            best_k = k;
        }
    }
    let y0 = mags[best_k.saturating_sub(1)];
    let y1 = mags[best_k];
    let y2 = mags[(best_k + 1).min(mags.len() - 1)];
    let denom = y0 - 2.0 * y1 + y2;
    let delta = if denom.abs() > 1e-12 {
        (0.5 * (y0 - y2) / denom).clamp(-0.5, 0.5)
    } else {
        0.0
    };
    ((best_k as f32 + delta) * bin_hz, best_m)
}

/// Spectral centroid (Hz) across `[min_hz, max_hz]`.
fn spectral_centroid(samples: &[f32], sample_rate: u32, min_hz: f32, max_hz: f32) -> f32 {
    let (bin_hz, mags) = magnitude_spectrum(samples, sample_rate);
    let lo = ((min_hz / bin_hz).ceil() as usize).max(1);
    let hi = ((max_hz / bin_hz).floor() as usize).min(mags.len().saturating_sub(1));
    let (mut weighted, mut total) = (0.0f64, 0.0f64);
    for (k, &m) in mags.iter().enumerate().take(hi + 1).skip(lo) {
        let m = f64::from(m);
        weighted += m * (k as f64 * f64::from(bin_hz));
        total += m;
    }
    if total <= 1e-12 {
        0.0
    } else {
        (weighted / total) as f32
    }
}

/// Goertzel tone amplitude at an exact frequency `hz`.
fn goertzel_amp(samples: &[f32], sample_rate: u32, hz: f32) -> f32 {
    let n = samples.len();
    let w = std::f64::consts::TAU * f64::from(hz) / f64::from(sample_rate);
    let coeff = 2.0 * w.cos();
    let (mut s1, mut s2) = (0.0f64, 0.0f64);
    for (i, &x) in samples.iter().enumerate() {
        let win = 0.5 * (1.0 - (std::f64::consts::TAU * i as f64 / n as f64).cos());
        let s0 = f64::from(x) * win + coeff * s1 - s2;
        s2 = s1;
        s1 = s0;
    }
    ((s1 * s1 + s2 * s2 - coeff * s1 * s2).max(0.0).sqrt() / n as f64) as f32
}

#[test]
fn blade_pass_frequency_matches_rpm_times_blades_and_motor_whine_matches_poles() {
    for &(rpm, blades, poles) in &[(6_000.0f32, 2u8, 14u8), (9_000.0, 3, 12), (7_200.0, 4, 16)] {
        let expected_bpf_hz = (rpm / 60.0) * f32::from(blades);
        let expected_elec_hz = (rpm / 60.0) * (f32::from(poles) * 0.5);

        let mut cfg = RotorAudioConfig::quadcopter();
        cfg.rotor_count = 1;
        cfg.blade.blades = blades;
        cfg.motor.pole_count = poles;
        let mut model = RotorAudioModel::new(cfg.clone()).expect("valid config");
        let inputs = RotorAudioInputs::uniform(1, rpm, 0.8, 0.0, 0.0);
        model.settle(&inputs);

        // Parameter readout must match exact physical equations.
        let p = model.params().rotors[0];
        assert!(
            (p.blade_pass_hz - expected_bpf_hz).abs() < 1e-3,
            "BPF param {} vs expected {expected_bpf_hz}",
            p.blade_pass_hz
        );
        assert!(
            (p.electrical_hz - expected_elec_hz).abs() < 1e-3,
            "electrical param {} vs expected {expected_elec_hz}",
            p.electrical_hz
        );

        // Render 1 second (48_000 samples => 1 Hz FFT resolution) and verify spectral peaks.
        let mut core = RotorSynthCore::new(&cfg, RATE);
        core.snap_to(model.params());
        let mut pcm = vec![0.0f32; RATE as usize];
        core.render_mono(model.params(), 1.0, &mut pcm);

        let (peak_bpf, peak_bpf_mag) =
            peak_frequency_in_band(&pcm, RATE, expected_bpf_hz * 0.7, expected_bpf_hz * 1.3);
        assert!(
            peak_bpf_mag > 1e-3,
            "BPF peak audible for ({rpm}, {blades}): mag={peak_bpf_mag}"
        );
        assert!(
            (peak_bpf - expected_bpf_hz).abs() < 1.0,
            "BPF spectral peak {peak_bpf} Hz != expected {expected_bpf_hz} Hz (rpm={rpm}, blades={blades})"
        );

        // Check electrical motor whine fundamental stands clearly above nearby off-tone floor.
        let elec_mag = goertzel_amp(&pcm, RATE, expected_elec_hz);
        let off_mag = goertzel_amp(&pcm, RATE, expected_elec_hz + 37.0);
        assert!(
            elec_mag > 1e-3 && elec_mag > off_mag * 5.0,
            "motor electrical whine at {expected_elec_hz} Hz (poles={poles}): tone={elec_mag}, floor={off_mag}"
        );
    }
}

#[test]
fn load_raises_level_and_brightness() {
    let cfg = RotorAudioConfig::quadcopter();
    let measure = |load: f32| {
        let mut model = RotorAudioModel::new(cfg.clone()).expect("valid config");
        let inputs = RotorAudioInputs::uniform(4, 6_000.0, load, 0.0, 0.0);
        model.settle(&inputs);
        let mut core = RotorSynthCore::new(&cfg, RATE);
        core.snap_to(model.params());
        let mut pcm = vec![0.0f32; RATE as usize];
        core.render_mono(model.params(), 1.0, &mut pcm);
        (
            rms(&pcm),
            spectral_centroid(&pcm, RATE, 50.0, 12_000.0),
            model.params().rotors[0].blade_amplitude,
            model.params().rotors[0].blade_brightness,
        )
    };

    let (rms_low, cent_low, amp_low, bright_low) = measure(0.05);
    let (rms_mid, cent_mid, amp_mid, bright_mid) = measure(0.50);
    let (rms_high, cent_high, amp_high, bright_high) = measure(1.00);

    assert!(
        amp_low < amp_mid && amp_mid < amp_high,
        "model blade amplitude rises with load: {amp_low} < {amp_mid} < {amp_high}"
    );
    assert!(
        bright_low < bright_mid && bright_mid < bright_high,
        "model brightness rises with load: {bright_low} < {bright_mid} < {bright_high}"
    );
    assert!(
        rms_low > 1e-4 && rms_low < rms_mid && rms_mid < rms_high,
        "rendered RMS level rises with load: {rms_low} < {rms_mid} < {rms_high}"
    );
    let db_gain = 20.0 * (rms_high / rms_low.max(1e-9)).log10();
    assert!(
        db_gain > 5.0,
        "full load should raise level clearly (> 5 dB), got +{db_gain:.2} dB"
    );
    assert!(
        cent_low < cent_mid && cent_mid < cent_high,
        "rendered spectral centroid rises with load: {cent_low:.1} < {cent_mid:.1} < {cent_high:.1} Hz"
    );
    assert!(
        cent_high > cent_low * 1.25,
        "full load should brighten spectrum by > 25%: low={cent_low:.1} Hz, high={cent_high:.1} Hz"
    );
}

#[test]
fn four_rotors_at_slightly_different_rpm_produce_beating() {
    let cfg = RotorAudioConfig::quadcopter();
    let render_env = |rpms: [f32; 4]| {
        let mut model = RotorAudioModel::new(cfg.clone()).expect("valid config");
        let inputs = RotorAudioInputs::quad(rpms, [0.75; 4], 0.0, 0.0);
        model.settle(&inputs);
        let mut core = RotorSynthCore::new(&cfg, RATE);
        core.snap_to(model.params());
        // Render 2.0 seconds so a 2 Hz beat completes 4 full cycles.
        let mut pcm = vec![0.0f32; (RATE * 2) as usize];
        core.render_mono(model.params(), 1.0, &mut pcm);
        // Short-window RMS envelope at 50 Hz (20 ms windows, 100 windows over 2 s).
        let win = (RATE / 50) as usize;
        let env: Vec<f32> = pcm.chunks_exact(win).map(rms).collect();
        let mean = env.iter().copied().sum::<f32>() / env.len() as f32;
        let min = env.iter().copied().fold(f32::INFINITY, f32::min);
        let max = env.iter().copied().fold(0.0f32, f32::max);
        let depth = (max - min) / mean.max(1e-9);
        (env, depth, model.params().beat_hz_min, model.params().beat_hz_max)
    };

    // Unison: 4 identical rotors => steady envelope (no beating).
    let (_unison_env, unison_depth, unison_bmin, unison_bmax) =
        render_env([6_000.0, 6_000.0, 6_000.0, 6_000.0]);
    assert_eq!(unison_bmin, 0.0);
    assert_eq!(unison_bmax, 0.0);
    assert!(
        unison_depth < 0.08,
        "unison rotors should have flat envelope, got depth={unison_depth}"
    );

    // Pair-detuned 4 rotors: 6000 RPM (200 Hz BPF) vs 6060 RPM (202 Hz BPF) => 2 Hz beat!
    let (beat_env, beat_depth, bmin, bmax) = render_env([6_000.0, 6_060.0, 6_000.0, 6_060.0]);
    assert!((bmin - 2.0).abs() < 1e-3 && (bmax - 2.0).abs() < 1e-3);
    assert!(
        beat_depth > 0.45,
        "detuned rotors must beat strongly, got depth={beat_depth}"
    );
    // Remove DC from envelope and verify the beat frequency peaks at 2 Hz.
    let env_mean = beat_env.iter().copied().sum::<f32>() / beat_env.len() as f32;
    let env_ac: Vec<f32> = beat_env.iter().map(|&v| v - env_mean).collect();
    let beat_at_2hz = goertzel_amp(&env_ac, 50, 2.0);
    let beat_at_7hz = goertzel_amp(&env_ac, 50, 7.0);
    assert!(
        beat_at_2hz > beat_at_7hz * 3.0,
        "envelope spectrum must peak at 2 Hz beat: 2Hz={beat_at_2hz}, 7Hz={beat_at_7hz}"
    );

    // Four distinct hover RPMs (realistic flight controller trim): unmistakable beating too.
    let (_hover_env, hover_depth, hmin, hmax) = render_env([5_970.0, 6_000.0, 6_030.0, 6_090.0]);
    assert!(hmin > 0.5 && hmax > hmin, "multi-beat spread {hmin}..{hmax}");
    assert!(
        hover_depth > 0.35,
        "4 distinct hover RPMs must beat clearly, got depth={hover_depth}"
    );
}

#[test]
fn fast_rpm_and_layer_changes_have_no_zipper_noise() {
    let cfg = RotorAudioConfig::boosted_drone();
    let mut model = RotorAudioModel::new(cfg.clone()).expect("valid config");
    let mut core = RotorSynthCore::new(&cfg, RATE);

    // Start settled at low hover, then slam RPM from 3,000 -> 15,000 and ramp rapidly across 60 Hz ticks.
    let initial = RotorAudioInputs::quad([3_000.0, 3_030.0, 2_980.0, 3_010.0], [0.2; 4], 0.0, 0.0);
    model.settle(&initial);
    core.snap_to(model.params());

    let ticks = 60usize; // 1.0 s at 60 Hz control updates (every 800 samples)
    let mut pcm = Vec::with_capacity(ticks * TICK_FRAMES);
    let mut block = vec![0.0f32; TICK_FRAMES];

    for tick in 0..ticks {
        let inputs = if tick < 10 {
            initial
        } else if tick < 25 {
            // Sudden huge step to 15,000 RPM + full load + boost + high airspeed!
            RotorAudioInputs::quad([15_000.0, 15_120.0, 14_940.0, 15_060.0], [1.0; 4], 1.0, 140.0)
        } else if tick < 45 {
            // Fast stepped sweep downward every tick
            let t = (tick - 25) as f32 / 20.0;
            let rpm = 15_000.0 - 12_000.0 * t;
            RotorAudioInputs::quad(
                [rpm, rpm + 40.0, rpm - 30.0, rpm + 20.0],
                [1.0 - 0.8 * t; 4],
                (1.0 - t).max(0.0),
                140.0 * (1.0 - t),
            )
        } else {
            // Sudden jump back up
            RotorAudioInputs::quad([12_000.0, 12_060.0, 11_940.0, 12_030.0], [0.9; 4], 0.6, 80.0)
        };
        model.step(&inputs, DT);
        core.render_mono(model.params(), 1.0, &mut block);
        pcm.extend_from_slice(&block);
    }

    assert!(pcm.iter().all(|s| s.is_finite()), "all samples must be finite");
    let peak = pcm.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
    assert!(peak > 0.05 && peak < 1.0, "audible and unclipped: peak={peak}");

    // Zipper-noise / discontinuity check:
    // Compare second-difference curvature `|x[n] - 2*x[n-1] + x[n-2]|` right at the 800-sample
    // control-update boundaries (`tick * 800 .. tick * 800 + 2`) against interior samples.
    // A stepped/zippering synthesizer exhibits sharp impulse spikes right at control boundaries;
    // per-sample smoothing keeps boundary curvature indistinguishable from interior curvature.
    let mut max_boundary_d2 = 0.0f32;
    let mut max_interior_d2 = 0.0f32;
    for n in 2..pcm.len() {
        let d2 = (pcm[n] - 2.0 * pcm[n - 1] + pcm[n - 2]).abs();
        let pos = n % TICK_FRAMES;
        if pos <= 2 || pos >= TICK_FRAMES - 1 {
            max_boundary_d2 = max_boundary_d2.max(d2);
        } else {
            max_interior_d2 = max_interior_d2.max(d2);
        }
    }
    assert!(
        max_interior_d2 > 1e-4,
        "signal has nontrivial audio content: interior_d2={max_interior_d2}"
    );
    assert!(
        max_boundary_d2 <= max_interior_d2 * 1.5,
        "zipper noise detected at control boundaries: boundary_d2={max_boundary_d2}, interior_d2={max_interior_d2}"
    );
}

#[test]
fn jet_boost_and_air_wake_follow_boost_and_airspeed() {
    let cfg = RotorAudioConfig::boosted_drone();

    // 1. Jet-boost layer alone (rotors at 0 RPM, airspeed 0).
    let render_boost = |boost: f32| {
        let mut model = RotorAudioModel::new(cfg.clone()).expect("valid");
        let inputs = RotorAudioInputs::uniform(4, 0.0, 0.0, boost, 0.0);
        model.settle(&inputs);
        let mut core = RotorSynthCore::new(&cfg, RATE);
        core.snap_to(model.params());
        let mut pcm = vec![0.0f32; RATE as usize];
        core.render_mono(model.params(), 1.0, &mut pcm);
        (
            rms(&pcm),
            spectral_centroid(&pcm, RATE, 50.0, 12_000.0),
            model.params().jet_boost,
        )
    };

    let (j0_rms, _, j0_p) = render_boost(0.0);
    let (j5_rms, j5_cent, j5_p) = render_boost(0.4);
    let (j1_rms, j1_cent, j1_p) = render_boost(1.0);
    assert!(
        j0_rms < 1e-6 && j0_p.amplitude == 0.0,
        "jet off is silent: {j0_rms}"
    );
    assert!(
        j5_rms > 1e-3 && j1_rms > j5_rms * 1.5,
        "jet boost raises level: 0.4={j5_rms}, 1.0={j1_rms}"
    );
    assert!(
        j1_cent > j5_cent && j1_p.hiss_hz > j5_p.hiss_hz && j1_p.rumble_hz > j5_p.rumble_hz,
        "jet boost raises spectral band: cent {j5_cent:.1} -> {j1_cent:.1} Hz"
    );

    // 2. Air-wake layer alone (rotors at 0 RPM, boost 0).
    let render_wake = |airspeed: f32| {
        let mut model = RotorAudioModel::new(cfg.clone()).expect("valid");
        let inputs = RotorAudioInputs::uniform(4, 0.0, 0.0, 0.0, airspeed);
        model.settle(&inputs);
        let mut core = RotorSynthCore::new(&cfg, RATE);
        core.snap_to(model.params());
        let mut pcm = vec![0.0f32; RATE as usize];
        core.render_mono(model.params(), 1.0, &mut pcm);
        (
            rms(&pcm),
            spectral_centroid(&pcm, RATE, 50.0, 12_000.0),
            model.params().air_wake,
        )
    };

    let (w0_rms, _, w0_p) = render_wake(0.0);
    let (w20_rms, w20_cent, w20_p) = render_wake(25.0);
    let (w80_rms, w80_cent, w80_p) = render_wake(80.0);
    let (w140_rms, w140_cent, w140_p) = render_wake(140.0);
    assert!(
        w0_rms < 1e-6 && w0_p.amplitude == 0.0,
        "still air is silent: {w0_rms}"
    );
    assert!(
        w20_rms > 1e-4 && w20_rms < w80_rms && w80_rms < w140_rms,
        "air-wake level rises with airspeed: {w20_rms} < {w80_rms} < {w140_rms}"
    );
    assert!(
        w20_p.band_center_hz < w80_p.band_center_hz && w80_p.band_center_hz < w140_p.band_center_hz,
        "air-wake filter band rises with airspeed: {} < {} < {}",
        w20_p.band_center_hz,
        w80_p.band_center_hz,
        w140_p.band_center_hz
    );
    assert!(
        w20_cent < w80_cent && w80_cent < w140_cent,
        "air-wake spectral centroid rises with airspeed: {w20_cent:.1} < {w80_cent:.1} < {w140_cent:.1} Hz"
    );
}

#[test]
fn spatialized_through_existing_emitters_distance_pan_doppler_occlusion_and_cpu_stats() {
    let emitter_cfg = AudioEmitter {
        autoplay: false,
        looping: true,
        min_distance: 3.0,
        max_distance: 400.0,
        doppler_factor: 1.0,
        occlusion: true,
        ..AudioEmitter::default()
    };

    let run_scene = |pos: Vec3, vel: Vec3, occlusion_amt: f32| {
        let mut audio = headless_audio();
        let drone = entity(100);
        let cfg = RotorAudioConfig::quadcopter();
        let mut model = RotorAudioModel::new(cfg.clone()).expect("valid");
        let inputs = RotorAudioInputs::quad([6_000.0; 4], [0.8; 4], 0.0, 0.0);
        model.settle(&inputs);
        let shared = RotorSynthShared::new(&cfg, model.params(), RATE);
        let mut occ = AudioOcclusion::default();
        if occlusion_amt > 0.0 {
            occ.report(drone, occlusion_amt);
        }
        let updates = vec![EmitterUpdate {
            entity: drone,
            emitter: emitter_cfg.clone(),
            frame: EmitterFrame {
                position: pos,
                velocity: vel,
                forward: Vec3::NEG_Z,
            },
        }];
        audio.sync_emitter_frames(&updates, DT, None, None, Some(&mut occ));
        let _id = audio
            .start_rotor_emitter(drone, &emitter_cfg, shared.clone(), 0.0)
            .expect("start rotor emitter");
        let mut out = Vec::new();
        for _ in 0..45 {
            if occlusion_amt > 0.0 {
                occ.report(drone, occlusion_amt);
            }
            audio.sync_emitter_frames(&updates, DT, None, None, Some(&mut occ));
            audio.tick(f64::from(DT));
            out.extend_from_slice(&audio.render_offline(TICK_FRAMES).expect("offline render"));
        }
        (out, shared.cpu_stats())
    };

    // 1. Distance attenuation + CPU telemetry check.
    let (near, near_cpu) = run_scene(Vec3::new(0.0, 0.0, -5.0), Vec3::ZERO, 0.0);
    let (far, _) = run_scene(Vec3::new(0.0, 0.0, -60.0), Vec3::ZERO, 0.0);
    let near_tail = &near[near.len() - 2 * 16_000..];
    let far_tail = &far[far.len() - 2 * 16_000..];
    let near_rms = rms(&mono_from_stereo(near_tail));
    let far_rms = rms(&mono_from_stereo(far_tail));
    assert!(near.iter().all(|s| s.is_finite()), "finite mixer output");
    let loudness = measure_loudness(&near, 2, RATE).expect("measurable");
    assert!(
        loudness.true_peak_db < 0.0,
        "true peak {} dBTP",
        loudness.true_peak_db
    );
    assert!(
        near_rms > far_rms * 3.0,
        "distance attenuation: near={near_rms}, far={far_rms}"
    );
    assert!(near_cpu.blocks_rendered > 0, "CPU stats recorded blocks");
    assert!(
        near_cpu.frames_rendered >= 45 * TICK_FRAMES as u64,
        "CPU stats recorded frames"
    );
    assert!(
        near_cpu.avg_ns_per_sample.is_finite()
            && near_cpu.avg_ns_per_sample >= 0.0
            && near_cpu.avg_us_per_frame_16ms.is_finite()
            && near_cpu.peak_us_per_frame_16ms >= 0.0
            && near_cpu.cpu_load_percent.is_finite(),
        "CPU telemetry must be finite and non-negative: {near_cpu:?}"
    );

    // 2. Stereo panning: right (+X) louder on right channel; left (-X) louder on left channel.
    let (right_pcm, _) = run_scene(Vec3::new(8.0, 0.0, -2.0), Vec3::ZERO, 0.0);
    let (left_pcm, _) = run_scene(Vec3::new(-8.0, 0.0, -2.0), Vec3::ZERO, 0.0);
    let (rl, rr) = channel_rms(&right_pcm[right_pcm.len() - 2 * 16_000..]);
    let (ll, lr) = channel_rms(&left_pcm[left_pcm.len() - 2 * 16_000..]);
    assert!(rr > rl * 1.5, "right emitter pans right: L={rl}, R={rr}");
    assert!(ll > lr * 1.5, "left emitter pans left: L={ll}, R={lr}");

    // 3. Doppler shift through emitter pipeline: drone approaching at 60 m/s raises BPF peak!
    let (approaching, _) = run_scene(Vec3::new(0.0, 0.0, -10.0), Vec3::new(0.0, 0.0, 60.0), 0.0);
    let (receding, _) = run_scene(Vec3::new(0.0, 0.0, -10.0), Vec3::new(0.0, 0.0, -60.0), 0.0);
    let (app_peak, _) = peak_frequency_in_band(
        &mono_from_stereo(&approaching[approaching.len() - 2 * 24_000..]),
        RATE,
        150.0,
        300.0,
    );
    let (rec_peak, _) = peak_frequency_in_band(
        &mono_from_stereo(&receding[receding.len() - 2 * 24_000..]),
        RATE,
        150.0,
        300.0,
    );
    // 6000 RPM * 2 blades = 200 Hz rest; c = 343 m/s -> approaching ~ 242 Hz, receding ~ 170 Hz.
    assert!(
        app_peak > 225.0 && rec_peak < 185.0 && app_peak > rec_peak + 45.0,
        "Doppler shifts BPF peak: approaching={app_peak:.1} Hz, receding={rec_peak:.1} Hz"
    );

    // 4. Occlusion muffles level and lowers centroid through EmitterTrack filter.
    let (occluded, _) = run_scene(Vec3::new(0.0, 0.0, -5.0), Vec3::ZERO, 1.0);
    let occ_mono = mono_from_stereo(&occluded[occluded.len() - 2 * 16_000..]);
    let clear_mono = mono_from_stereo(near_tail);
    assert!(
        rms(&occ_mono) < rms(&clear_mono) * 0.7,
        "occlusion lowers level: clear={}, occluded={}",
        rms(&clear_mono),
        rms(&occ_mono)
    );
    assert!(
        spectral_centroid(&occ_mono, RATE, 50.0, 12_000.0)
            < spectral_centroid(&clear_mono, RATE, 50.0, 12_000.0),
        "occlusion lowers brightness through emitter track low-pass"
    );
}

#[test]
fn ecs_plugin_drives_voices_respects_budget_and_cleans_up_on_despawn() {
    let mut app = App::new();
    app.insert_resource(AudioSettings {
        headless: true,
        buses: BusLayout::default_tree(),
        ..AudioSettings::default()
    });
    app.insert_resource(RotorAudioBudget {
        max_voices: 2,
        max_distance: 200.0,
    });
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f32(DT)));
    app.add_plugins((ScenePlugin, AudioPlugin, RotorAudioPlugin));

    app.world_mut()
        .spawn((AudioListener::default(), Transform::IDENTITY));

    let near = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(0.0, 0.0, -5.0)),
            RotorAudio::quadcopter(),
            RotorAudioInputs::quad([6_000.0, 6_060.0, 5_970.0, 6_030.0], [0.7; 4], 0.0, 10.0),
        ))
        .id();
    let mid = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(0.0, 0.0, -25.0)),
            RotorAudio::quadcopter(),
            RotorAudioInputs::quad([5_500.0; 4], [0.5; 4], 0.0, 5.0),
        ))
        .id();
    let far = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(0.0, 0.0, -80.0)),
            RotorAudio::quadcopter(),
            RotorAudioInputs::quad([5_000.0; 4], [0.5; 4], 0.0, 5.0),
        ))
        .id();

    let step_app = |app: &mut App| {
        app.update();
        let mut audio = app.world_mut().resource_mut::<Audio>();
        audio.render_offline(TICK_FRAMES).expect("offline render")
    };

    let mut rendered = Vec::new();
    for _ in 0..10 {
        rendered = step_app(&mut app);
    }
    assert!(rms(&mono_from_stereo(&rendered)) > 1e-3, "ECS drones are audible");

    let rt = app.world().resource::<RotorAudioRuntime>();
    assert_eq!(rt.counts(), (2, 1), "budget allows 2 active, 1 silent");
    assert!(rt.drones[&near].active && rt.drones[&near].voice.is_some());
    assert!(rt.drones[&mid].active && rt.drones[&mid].voice.is_some());
    assert!(!rt.drones[&far].active && rt.drones[&far].voice.is_none());
    assert!(rt.drones[&near].cpu_stats().blocks_rendered > 0);

    // Despawn near drone => voice stops and far drone is promoted into the budget!
    app.world_mut().despawn(near);
    for _ in 0..4 {
        let _ = step_app(&mut app);
    }
    let rt = app.world().resource::<RotorAudioRuntime>();
    assert!(!rt.drones.contains_key(&near), "despawned drone removed");
    assert_eq!(rt.counts(), (2, 0), "far drone promoted to active");
    assert!(rt.drones[&far].active && rt.drones[&far].voice.is_some());
}
