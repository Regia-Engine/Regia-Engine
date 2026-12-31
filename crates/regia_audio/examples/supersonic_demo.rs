// SPDX-License-Identifier: MPL-2.0
//! Headless, deterministic demo for supersonic Doppler, retarded-time propagation, N-wave double
//! sonic booms, and kilometer-scale ISO 9613-1 air absorption (`docs/specs/16-audio.md` § 3h,
//! ADR-15929).
//!
//! ```text
//! cargo run --release -p regia_audio --example supersonic_demo -- [out-dir]
//! ```
//!
//! Renders three scenarios offline at 48 kHz and 60 Hz simulation steps:
//! 1. `mach1_75_flyby_1km`: a 600 m/s (Mach 1.75), 60 m long source passing 1 km away — silent
//!    ahead of the Mach cone, then a double sonic boom at the analytic arrival time separated by
//!    `length / speed = 100 ms`, followed by dual forward + time-reversed retarded arrivals.
//! 2. `subsonic_150mps_control`: a 150 m/s (Mach 0.44) source passing on the standard subsonic
//!    path with zero sonic booms.
//! 3. `far_flash_decel_boom`: a source appearing 3.5 km away moving at 650 m/s, decelerating to
//!    140 m/s while a camera listener accelerates toward it — silent flash followed seconds later
//!    by a double sonic boom filtered through kilometer-scale ISO 9613-1 air absorption.
//!
//! Prints acoustic metrics and average per-frame CPU cost (`sync_supersonic` + offline audio
//! render). When `[out-dir]` is supplied, writes stereo 16-bit WAVs and `metrics.txt`.

use std::path::PathBuf;
use std::time::Instant;

use regia_audio::acoustics::write_wav_stereo;
use regia_audio::supersonic::{analytic_mach_cone, iso9613_attenuation_db_per_m};
use regia_audio::{
    AtmosphereConditions, Audio, AudioEmitter, AudioMedium, AudioSettings, AudioSupersonic, EmitterFrame,
    EmitterUpdate, ListenerFrame, SoundAsset, SoundAssets, SoundClip, SupersonicUpdate,
};
use regia_core::math::Vec3;
use regia_ecs::prelude::Entity;

const RATE: u32 = 48_000;
const STEP_HZ: u32 = 60;
const BLOCK_FRAMES: usize = (RATE / STEP_HZ) as usize;
const DT: f32 = 1.0 / STEP_HZ as f32;

struct DemoRender {
    name: &'static str,
    left: Vec<f32>,
    right: Vec<f32>,
    booms: usize,
    first_boom_arrival_s: Option<f64>,
    expected_boom_s: Option<f64>,
    measured_gap_ms: Option<f64>,
    expected_gap_ms: Option<f64>,
    pre_cone_peak: f32,
    boom_peak: f32,
    sync_us_per_frame: f64,
    dsp_us_per_frame: f64,
}

fn engine_asset(freq_hz: f32, duration_secs: f32) -> SoundAsset {
    let n = (duration_secs * RATE as f32) as usize;
    let samples: Vec<f32> = (0..n)
        .map(|i| {
            let t = i as f32 / RATE as f32;
            let f1 = (std::f32::consts::TAU * freq_hz * t).sin();
            let f2 = 0.4 * (std::f32::consts::TAU * freq_hz * 2.0 * t).sin();
            let f3 = 0.15 * (std::f32::consts::TAU * freq_hz * 3.0 * t).sin();
            0.22 * (f1 + f2 + f3)
        })
        .collect();
    SoundAsset::from_clip(&SoundClip::new(samples, RATE).expect("valid synthetic PCM"))
}

fn new_audio() -> Audio {
    let mut audio = Audio::new(&AudioSettings {
        headless: true,
        sample_rate: RATE,
        ..AudioSettings::default()
    });
    audio.set_medium(AudioMedium::earth());
    audio
}

fn split_stereo(interleaved: &[f32]) -> (Vec<f32>, Vec<f32>) {
    let (pairs, _) = interleaved.as_chunks::<2>();
    let mut left = Vec::with_capacity(pairs.len());
    let mut right = Vec::with_capacity(pairs.len());
    for &[l, r] in pairs {
        left.push(l);
        right.push(r);
    }
    (left, right)
}

fn measure_double_shock_gap_ms(mono: &[f32], center_sample: usize, expected_gap_s: f64) -> Option<f64> {
    if mono.len() < 4 {
        return None;
    }
    let win = (0.04 * RATE as f32) as usize;
    let first_start = center_sample.saturating_sub(win);
    let first_end = (center_sample + win).min(mono.len() - 1);
    let (first_idx, first_slope) = (first_start..first_end).fold((0usize, 0.0f32), |(bi, bv), i| {
        let s = mono[i + 1] - mono[i];
        if s > bv { (i, s) } else { (bi, bv) }
    });
    if first_slope < 1e-5 {
        return None;
    }
    let nose = first_idx;
    let expected_tail = nose + (expected_gap_s * RATE as f64).round() as usize;
    let tail_start = expected_tail.saturating_sub(win).min(mono.len() - 1);
    let tail_end = (expected_tail + win).min(mono.len() - 1);
    let (second_idx, second_slope) = (tail_start..tail_end).fold((0usize, 0.0f32), |(bi, bv), i| {
        let s = mono[i + 1] - mono[i];
        if s > bv { (i, s) } else { (bi, bv) }
    });
    if second_slope < 1e-5 {
        return None;
    }
    Some((second_idx.saturating_sub(nose)) as f64 / RATE as f64 * 1000.0)
}

fn run_mach1_75_flyby() -> DemoRender {
    let mut audio = new_audio();
    let mut sounds = SoundAssets::default();
    sounds.add("engine", engine_asset(260.0, 2.0));
    let entity = Entity::from_raw_u32(101).expect("entity");
    let start_pos = Vec3::new(-2_400.0, 0.0, 1_000.0);
    let velocity = Vec3::new(600.0, 0.0, 0.0);
    let body_length_m = 60.0;
    let listener = ListenerFrame::looking_at(Vec3::ZERO, Vec3::Z);
    let (_, cone_caustic) = analytic_mach_cone(
        0.0,
        start_pos,
        velocity,
        Vec3::ZERO,
        Vec3::ZERO,
        audio.medium().speed_of_sound,
    );
    let expected_boom_s = cone_caustic.map(|c| c.arrival_time_secs);

    let emitter = AudioEmitter {
        sound_name: "engine".into(),
        looping: true,
        volume_db: -3.0,
        min_distance: 100.0,
        max_distance: 20_000.0,
        ..AudioEmitter::default()
    };
    let supersonic = AudioSupersonic {
        body_length_m,
        boom_gain: 1.0,
        velocity_override: Some(velocity),
        ..AudioSupersonic::default()
    };

    let total_steps = 540usize; // 9 seconds
    let mut interleaved = Vec::with_capacity(total_steps * BLOCK_FRAMES * 2);
    let mut sync_ns = 0u128;
    let mut dsp_ns = 0u128;
    let mut booms = Vec::new();
    let mut pre_cone_peak = 0.0f32;

    for step in 0..total_steps {
        let t = step as f64 * f64::from(DT);
        let pos = start_pos + velocity * (t as f32);
        let t0 = Instant::now();
        audio.set_listener(listener);
        audio.sync_supersonic(
            &[SupersonicUpdate {
                entity,
                config: supersonic.clone(),
                emitter: Some(emitter.clone()),
                frame: EmitterFrame {
                    position: pos,
                    velocity,
                    forward: Vec3::X,
                },
            }],
            DT,
            Some(&sounds),
        );
        sync_ns += t0.elapsed().as_nanos();

        let t1 = Instant::now();
        audio.tick(f64::from(DT));
        let block = audio
            .render_offline(BLOCK_FRAMES)
            .expect("headless offline render");
        dsp_ns += t1.elapsed().as_nanos();

        if let Some(tb) = expected_boom_s
            && t + f64::from(DT) < tb - 0.03
        {
            for &s in &block {
                pre_cone_peak = pre_cone_peak.max(s.abs());
            }
        }
        interleaved.extend_from_slice(&block);
        booms.extend(audio.take_sonic_booms());
    }

    let (left, right) = split_stereo(&interleaved);
    let mono: Vec<f32> = left.iter().zip(&right).map(|(&l, &r)| 0.5 * (l + r)).collect();
    let boom_peak = mono.iter().fold(0.0f32, |m, &s| m.max(s.abs()));
    let first_boom_arrival_s = booms.first().map(|b| b.arrival_time_secs);
    let expected_gap_s = f64::from(body_length_m) / 600.0;
    let measured_gap_ms = first_boom_arrival_s
        .and_then(|tb| measure_double_shock_gap_ms(&mono, (tb * RATE as f64) as usize, expected_gap_s));

    DemoRender {
        name: "mach1_75_flyby_1km",
        left,
        right,
        booms: booms.len(),
        first_boom_arrival_s,
        expected_boom_s,
        measured_gap_ms,
        expected_gap_ms: Some(expected_gap_s * 1000.0),
        pre_cone_peak,
        boom_peak,
        sync_us_per_frame: sync_ns as f64 / total_steps as f64 / 1000.0,
        dsp_us_per_frame: dsp_ns as f64 / total_steps as f64 / 1000.0,
    }
}

fn run_subsonic_control() -> DemoRender {
    let mut audio = new_audio();
    let mut sounds = SoundAssets::default();
    sounds.add("engine", engine_asset(260.0, 2.0));
    let entity = Entity::from_raw_u32(102).expect("entity");
    let start_pos = Vec3::new(-450.0, 0.0, 200.0);
    let velocity = Vec3::new(150.0, 0.0, 0.0);
    let listener = ListenerFrame::looking_at(Vec3::ZERO, Vec3::Z);
    let emitter = AudioEmitter {
        sound_name: "engine".into(),
        looping: true,
        volume_db: -3.0,
        min_distance: 50.0,
        max_distance: 4_000.0,
        ..AudioEmitter::default()
    };

    let total_steps = 360usize; // 6 seconds
    let mut interleaved = Vec::with_capacity(total_steps * BLOCK_FRAMES * 2);
    let mut sync_ns = 0u128;
    let mut dsp_ns = 0u128;

    for step in 0..total_steps {
        let t = step as f32 * DT;
        let pos = start_pos + velocity * t;
        let t0 = Instant::now();
        audio.set_listener(listener);
        audio.sync_emitter_frames(
            &[EmitterUpdate {
                entity,
                emitter: emitter.clone(),
                frame: EmitterFrame {
                    position: pos,
                    velocity,
                    forward: Vec3::X,
                },
            }],
            DT,
            Some(&sounds),
            None,
            None,
        );
        sync_ns += t0.elapsed().as_nanos();

        let t1 = Instant::now();
        audio.tick(f64::from(DT));
        let block = audio
            .render_offline(BLOCK_FRAMES)
            .expect("headless offline render");
        dsp_ns += t1.elapsed().as_nanos();
        interleaved.extend_from_slice(&block);
    }

    let (left, right) = split_stereo(&interleaved);
    let peak = left.iter().chain(&right).fold(0.0f32, |m, &s| m.max(s.abs()));

    DemoRender {
        name: "subsonic_150mps_control",
        left,
        right,
        booms: 0,
        first_boom_arrival_s: None,
        expected_boom_s: None,
        measured_gap_ms: None,
        expected_gap_ms: None,
        pre_cone_peak: 0.0,
        boom_peak: peak,
        sync_us_per_frame: sync_ns as f64 / total_steps as f64 / 1000.0,
        dsp_us_per_frame: dsp_ns as f64 / total_steps as f64 / 1000.0,
    }
}

fn run_far_flash_decel_boom() -> DemoRender {
    let mut audio = new_audio();
    let mut sounds = SoundAssets::default();
    sounds.add("pod", engine_asset(180.0, 2.0));
    let entity = Entity::from_raw_u32(103).expect("entity");
    let body_length_m = 45.0;
    let emitter = AudioEmitter {
        sound_name: "pod".into(),
        looping: true,
        volume_db: -2.0,
        min_distance: 150.0,
        max_distance: 25_000.0,
        ..AudioEmitter::default()
    };
    let supersonic = AudioSupersonic {
        body_length_m,
        boom_gain: 1.0,
        max_history_secs: 30.0,
        ..AudioSupersonic::default()
    };

    let total_steps = 720usize; // 12 seconds
    let mut interleaved = Vec::with_capacity(total_steps * BLOCK_FRAMES * 2);
    let mut sync_ns = 0u128;
    let mut dsp_ns = 0u128;
    let mut booms = Vec::new();
    let mut pre_boom_peak = 0.0f32;
    let mut pos = Vec3::new(-1_200.0, 2_400.0, -2_000.0);
    let mut listener_pos = Vec3::ZERO;

    for step in 0..total_steps {
        let t = step as f32 * DT;
        // Supersonic entry at 650 m/s for 2 s, then decelerates smoothly to 140 m/s.
        let speed = if t < 2.0 {
            650.0
        } else {
            (650.0 - 170.0 * (t - 2.0)).max(140.0)
        };
        let dir = Vec3::new(0.45, -0.75, 0.48).normalize();
        let vel = dir * speed;
        if step > 0 {
            pos += vel * DT;
        }
        // Camera accelerates along +Y / -Z toward the trajectory to match speed.
        let cam_speed = (120.0 * (t / 3.0).min(1.0)).min(140.0);
        let cam_vel = Vec3::new(0.0, 0.5, -0.866) * cam_speed;
        if step > 0 {
            listener_pos += cam_vel * DT;
        }
        let mut listener = ListenerFrame::looking_at(listener_pos, Vec3::NEG_Z);
        listener.velocity = cam_vel;

        let t0 = Instant::now();
        audio.set_listener(listener);
        audio.sync_supersonic(
            &[SupersonicUpdate {
                entity,
                config: supersonic.clone(),
                emitter: Some(emitter.clone()),
                frame: EmitterFrame {
                    position: pos,
                    velocity: vel,
                    forward: dir,
                },
            }],
            DT,
            Some(&sounds),
        );
        sync_ns += t0.elapsed().as_nanos();

        let t1 = Instant::now();
        audio.tick(f64::from(DT));
        let block = audio
            .render_offline(BLOCK_FRAMES)
            .expect("headless offline render");
        dsp_ns += t1.elapsed().as_nanos();

        if booms.is_empty() && t < 4.0 {
            for &s in &block {
                pre_boom_peak = pre_boom_peak.max(s.abs());
            }
        }
        interleaved.extend_from_slice(&block);
        booms.extend(audio.take_sonic_booms());
    }

    let (left, right) = split_stereo(&interleaved);
    let mono: Vec<f32> = left.iter().zip(&right).map(|(&l, &r)| 0.5 * (l + r)).collect();
    let boom_peak = mono.iter().fold(0.0f32, |m, &s| m.max(s.abs()));
    let first_boom = booms.first();
    let first_boom_arrival_s = first_boom.map(|b| b.arrival_time_secs);
    let expected_gap_s = first_boom.map(|b| f64::from(b.shock_gap_secs));
    let measured_gap_ms = first_boom_arrival_s
        .zip(expected_gap_s)
        .and_then(|(tb, gap)| measure_double_shock_gap_ms(&mono, (tb * RATE as f64) as usize, gap));

    DemoRender {
        name: "far_flash_decel_boom",
        left,
        right,
        booms: booms.len(),
        first_boom_arrival_s,
        expected_boom_s: first_boom_arrival_s,
        measured_gap_ms,
        expected_gap_ms: expected_gap_s.map(|g| g * 1000.0),
        pre_cone_peak: pre_boom_peak,
        boom_peak,
        sync_us_per_frame: sync_ns as f64 / total_steps as f64 / 1000.0,
        dsp_us_per_frame: dsp_ns as f64 / total_steps as f64 / 1000.0,
    }
}

fn main() -> std::io::Result<()> {
    let out_dir = std::env::args().nth(1).map(PathBuf::from);
    if let Some(dir) = &out_dir {
        std::fs::create_dir_all(dir)?;
    }

    let std_air = AtmosphereConditions::default();
    let mut report = format!(
        "ISO 9613-1 (20 C, 50% RH, 101.325 kPa): 125 Hz = {:.2} dB/km, 1 kHz = {:.2} dB/km, 4 kHz = {:.2} dB/km\n",
        iso9613_attenuation_db_per_m(125.0, &std_air) * 1000.0,
        iso9613_attenuation_db_per_m(1_000.0, &std_air) * 1000.0,
        iso9613_attenuation_db_per_m(4_000.0, &std_air) * 1000.0,
    );
    print!("{report}");

    let renders = [
        run_mach1_75_flyby(),
        run_subsonic_control(),
        run_far_flash_decel_boom(),
    ];

    for render in &renders {
        let arrival_str = match (render.first_boom_arrival_s, render.expected_boom_s) {
            (Some(got), Some(exp)) => format!("{got:.4}s (err {:+.2} ms)", (got - exp) * 1000.0),
            (Some(got), None) => format!("{got:.4}s"),
            _ => String::from("none"),
        };
        let gap_str = match (render.measured_gap_ms, render.expected_gap_ms) {
            (Some(got), Some(exp)) => format!("{got:.2} ms (expected {exp:.2} ms)"),
            (None, Some(exp)) => format!("n/a (expected {exp:.2} ms)"),
            _ => String::from("none"),
        };
        let line = format!(
            "{:<24} booms={} arrival={:<26} gap={:<30} pre_cone_peak={:.6} peak={:.4} sync={:.2} us/frame dsp={:.2} us/frame\n",
            render.name,
            render.booms,
            arrival_str,
            gap_str,
            render.pre_cone_peak,
            render.boom_peak,
            render.sync_us_per_frame,
            render.dsp_us_per_frame,
        );
        print!("{line}");
        report.push_str(&line);

        if let Some(dir) = &out_dir {
            let wav = dir.join(format!("{}.wav", render.name));
            write_wav_stereo(&wav, &render.left, &render.right, RATE, 1.0)?;
        }
    }

    if let Some(dir) = &out_dir {
        std::fs::write(dir.join("metrics.txt"), report)?;
    }
    Ok(())
}
