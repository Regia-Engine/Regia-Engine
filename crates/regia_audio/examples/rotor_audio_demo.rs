// SPDX-License-Identifier: MPL-2.0
//! Headless multirotor audio sample and per-voice CPU benchmark (ADR-15930).
//!
//! Renders a multi-phase flight profile (hover, asymmetric beating climb, jet-boost launch,
//! high-speed 140 m/s chase, and deceleration recovery) through `AudioPlugin` + `RotorAudioPlugin`
//! on an `AudioEmitter`, prints the synthesized parameters and loudness, and reports measured
//! per-voice CPU cost for 4-, 6-, and 8-rotor configurations at 48 kHz.
//!
//! ```text
//! cargo run --release -p regia_audio --example rotor_audio_demo
//! ```

use std::time::Duration;

use regia_app::{App, TimeUpdateStrategy};
use regia_audio::{
    Audio, AudioListener, AudioPlugin, AudioSettings, BusLayout, DEFAULT_ROTOR_SAMPLE_RATE, RotorAudio,
    RotorAudioConfig, RotorAudioInputs, RotorAudioModel, RotorAudioPlugin, RotorAudioRuntime, RotorSynthCore,
    measure_loudness,
};
use regia_core::clock::Instant;
use regia_core::math::Vec3;
use regia_scene::{ScenePlugin, Transform};

const RATE: u32 = DEFAULT_ROTOR_SAMPLE_RATE;
const DT: f32 = 1.0 / 60.0;
const TICK_FRAMES: usize = (RATE / 60) as usize;

fn main() {
    run_flight_sample();
    println!();
    run_cpu_report();
}

fn run_flight_sample() {
    let mut app = App::new();
    app.insert_resource(AudioSettings {
        headless: true,
        buses: BusLayout::default_tree(),
        ..AudioSettings::default()
    });
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f32(DT)));
    app.add_plugins((ScenePlugin, AudioPlugin, RotorAudioPlugin));

    app.world_mut()
        .spawn((AudioListener::default(), Transform::IDENTITY));
    let drone = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(0.0, 2.0, -8.0)),
            RotorAudio::boosted_drone(),
            RotorAudioInputs::quad([5_400.0, 5_460.0, 5_370.0, 5_430.0], [0.4; 4], 0.0, 0.0),
        ))
        .id();

    let total_ticks = 240usize; // 4.0 seconds at 60 Hz
    let mut interleaved = Vec::with_capacity(total_ticks * TICK_FRAMES * 2);

    for tick in 0..total_ticks {
        let t = tick as f32 * DT;
        let (pos_z, inputs) = if t < 1.0 {
            // Phase 1: hover with slight per-rotor trim spread (natural beating).
            (
                -8.0,
                RotorAudioInputs::quad([5_400.0, 5_460.0, 5_370.0, 5_430.0], [0.45; 4], 0.0, 2.0),
            )
        } else if t < 2.0 {
            // Phase 2: high-load climb + jet-boost ignition.
            let u = t - 1.0;
            let rpm = 5_400.0 + 7_600.0 * u;
            (
                -8.0 - 25.0 * u * u,
                RotorAudioInputs::quad(
                    [rpm, rpm + 80.0, rpm - 50.0, rpm + 40.0],
                    [0.45 + 0.55 * u; 4],
                    u,
                    2.0 + 138.0 * u,
                ),
            )
        } else if t < 3.0 {
            // Phase 3: high-speed chase at 140 m/s under boost.
            let u = t - 2.0;
            (
                -33.0 + 15.0 * u,
                RotorAudioInputs::quad([12_500.0, 12_620.0, 12_440.0, 12_560.0], [0.95; 4], 0.85, 140.0),
            )
        } else {
            // Phase 4: deceleration and hover recovery.
            let u = t - 3.0;
            let rpm = 12_500.0 - 6_500.0 * u;
            (
                -18.0 + 10.0 * u,
                RotorAudioInputs::quad(
                    [rpm, rpm + 50.0, rpm - 40.0, rpm + 20.0],
                    [0.95 - 0.5 * u; 4],
                    (0.85 * (1.0 - u)).max(0.0),
                    140.0 * (1.0 - u),
                ),
            )
        };

        if let Some(mut tr) = app.world_mut().get_mut::<Transform>(drone) {
            tr.translation.z = pos_z;
        }
        if let Some(mut inp) = app.world_mut().get_mut::<RotorAudioInputs>(drone) {
            *inp = inputs;
        }
        app.update();
        let block = app
            .world_mut()
            .resource_mut::<Audio>()
            .render_offline(TICK_FRAMES)
            .expect("offline render");
        interleaved.extend_from_slice(&block);
    }

    let loudness = measure_loudness(&interleaved, 2, RATE).expect("measurable");
    let rt = app.world().resource::<RotorAudioRuntime>();
    let state = &rt.drones[&drone];
    let p = state.model.params();
    let cpu = state.cpu_stats();
    println!("=== Multirotor Flight Sample (4.0 s @ {RATE} Hz) ===");
    println!(
        "  loudness: integrated {:.1} LUFS, true peak {:.2} dBTP, digest {:016x}",
        loudness.integrated_lufs,
        loudness.true_peak_db,
        state.model.parameter_digest()
    );
    println!(
        "  end params: bpf[0]={:.1} Hz, elec[0]={:.1} Hz, beat={:.2}..{:.2} Hz, boost={:.2}, wake={:.1} m/s ({:.1} Hz)",
        p.rotors[0].blade_pass_hz,
        p.rotors[0].electrical_hz,
        p.beat_hz_min,
        p.beat_hz_max,
        p.jet_boost.boost,
        p.air_wake.airspeed_mps,
        p.air_wake.band_center_hz,
    );
    println!(
        "  live voice CPU: {:.1} us/16.67ms frame ({:.1} ns/sample, {:.2}% of 1 core, peak {:.1} us/frame)",
        cpu.avg_us_per_frame_16ms, cpu.avg_ns_per_sample, cpu.cpu_load_percent, cpu.peak_us_per_frame_16ms,
    );
}

fn run_cpu_report() {
    println!("=== Per-Voice CPU Cost Report (10.0 s synthesized @ {RATE} Hz, 800-frame blocks) ===");
    let configs = [
        (
            "quadcopter (4 rotors, no boost)",
            RotorAudioConfig::quadcopter(),
            4,
            0.0,
            20.0,
        ),
        (
            "boosted_drone (4 rotors + jet + wake)",
            RotorAudioConfig::boosted_drone(),
            4,
            0.9,
            140.0,
        ),
        (
            "hexacopter (6 rotors + wake)",
            RotorAudioConfig::hexacopter(),
            6,
            0.0,
            35.0,
        ),
        (
            "octocopter (8 rotors + jet + wake)",
            {
                let mut c = RotorAudioConfig::boosted_drone();
                c.name = "octocopter".to_string();
                c.rotor_count = 8;
                c
            },
            8,
            0.9,
            140.0,
        ),
    ];

    let blocks = 600usize; // 10 seconds of audio at 60 Hz blocks
    let total_samples = blocks * TICK_FRAMES;
    let mut buf = vec![0.0f32; TICK_FRAMES];

    for (label, cfg, count, boost, airspeed) in configs {
        let mut model = RotorAudioModel::new(cfg.clone()).expect("valid");
        let mut inputs = RotorAudioInputs::uniform(count, 8_000.0, 0.85, boost, airspeed);
        for i in 0..count {
            inputs.rotors[i].rpm += (i as f32) * 35.0;
        }
        model.settle(&inputs);
        let mut core = RotorSynthCore::new(&cfg, RATE);
        core.snap_to(model.params());

        // Warm-up.
        for _ in 0..10 {
            core.render_mono(model.params(), 1.0, &mut buf);
        }

        let start = Instant::now();
        let mut checksum = 0.0f32;
        for _ in 0..blocks {
            core.render_mono(model.params(), 1.0, &mut buf);
            checksum += buf[0];
        }
        let elapsed_ns = start.elapsed().as_nanos() as f64;
        let ns_per_sample = elapsed_ns / total_samples as f64;
        let us_per_16ms = ns_per_sample * TICK_FRAMES as f64 / 1_000.0;
        let cpu_pct = ns_per_sample * f64::from(RATE) / 1_000_000_000.0 * 100.0;
        println!(
            "  {label:<40} {:6.1} us/16.67ms frame | {:6.1} ns/sample | {:5.2}% core (chk {:.3})",
            us_per_16ms, ns_per_sample, cpu_pct, checksum
        );
    }
}
