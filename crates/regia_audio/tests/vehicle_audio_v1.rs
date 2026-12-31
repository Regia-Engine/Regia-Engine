// SPDX-License-Identifier: MPL-2.0
//! A `.vehicleaudio.ron` v1 file sounds the same under the v2 model: the per-step parameter digests
//! of a scripted drive equal the ones a v1 build gives for the same file.

use regia_audio::{ONE_SHOT_CAPACITY, VehicleAudioDef, VehicleAudioInputs, VehicleAudioModel};

const V1: &str = include_str!("../../regia_agent/tests/fixtures/format-corpus/vehicle-audio/v1.ron");

/// The drive's digest under the v1 model (the build before the v2 fields). Bit-exact, so it holds
/// for one math library; [`V1_SAMPLES`] covers the other targets.
const V1_DRIVE_DIGEST: u64 = 0x53CC_95F6_78FF_9A1A;

/// Every 400th step of the same v1 drive: `[rpm, load, sum of amplitudes, sum of pitches]`.
const V1_SAMPLES: [[f32; 4]; 12] = [
    [6046.3994, 0.005106063, 3.0282912, 17.8488],
    [4846.3994, 0.005106063, 3.537312, 17.59021],
    [3646.3997, 0.005106063, 4.6318336, 17.374022],
    [2446.3997, 0.005106063, 4.429721, 14.838547],
    [1247.9377, 0.005106063, 2.3818307, 13.204511],
    [6446.3994, 0.005106063, 3.4513545, 18.654598],
    [5246.3994, 0.005106063, 4.0007935, 18.519266],
    [4046.3997, 0.005106063, 3.5101025, 16.22021],
    [2846.3997, 0.005106063, 3.7480195, 15.92722],
    [1646.3997, 0.005106063, 4.8495135, 14.8999405],
    [6846.3994, 0.005106063, 3.1235604, 19.349962],
    [5646.3994, 0.005106063, 3.2470117, 17.4334],
];

/// Forty seconds at 120 Hz: launches, gear changes, lifts at high rpm, limiter, bumps and slides.
/// Returns the digest over all steps, the samples and the number of one-shots.
fn drive(def: VehicleAudioDef) -> (u64, Vec<[f32; 4]>, usize) {
    let mut model = VehicleAudioModel::new(def, 4).expect("valid");
    let mut inputs = VehicleAudioInputs {
        wheel_count: 4,
        ..VehicleAudioInputs::default()
    };
    let mut shots = Vec::with_capacity(ONE_SHOT_CAPACITY);
    let (mut samples, mut fired) = (Vec::new(), 0);
    let mut digest = 0xCBF2_9CE4_8422_2325_u64;
    for step in 0..4800_u32 {
        inputs.rpm = 900.0 + ((step * 13) % 6400) as f32;
        inputs.throttle = if step % 200 < 150 { 1.0 } else { 0.0 };
        inputs.engine_torque = inputs.throttle * 280.0 - 30.0;
        inputs.upshifts = step / 97;
        inputs.downshifts = step / 301;
        inputs.shifting = step % 97 < 20;
        inputs.speed = (step % 1500) as f32 * 0.03;
        for (i, wheel) in inputs.wheels[..4].iter_mut().enumerate() {
            let i = i as u32;
            wheel.grounded = step % 50 != 0;
            wheel.slip_angle = ((step + 40 * i) % 240) as f32 / 480.0 - 0.25;
            wheel.slip_ratio = ((step + 25 * i) % 160) as f32 / 400.0 - 0.2;
            wheel.contact_speed = inputs.speed;
            wheel.compression = if step % 37 == 0 { 0.06 } else { 0.02 };
        }
        model.step(&inputs, 1.0 / 120.0);
        digest = (digest ^ model.parameter_digest()).wrapping_mul(0x0100_0000_01B3);
        model.drain_one_shots(&mut shots);
        fired += shots.len();
        if step % 400 == 399 {
            let p = model.params();
            let sum = |f: fn(&regia_audio::VehicleVoiceOut) -> f32| model.voices().iter().map(f).sum::<f32>();
            samples.push([p.rpm, p.load, sum(|v| v.amplitude), sum(|v| v.pitch)]);
        }
    }
    (digest, samples, fired)
}

/// One-shots of the v1 drive.
const V1_ONE_SHOTS: usize = 572;

#[test]
fn a_v1_file_sounds_as_it_did() {
    let def = VehicleAudioDef::from_ron(V1).expect("the v1 corpus file loads");
    let (digest, samples, fired) = drive(def);
    let got = format!("0x{digest:016X} {samples:?} {fired}");
    assert_eq!(fired, V1_ONE_SHOTS, "{got}");
    assert_eq!(samples.len(), V1_SAMPLES.len());
    for (now, then) in samples.iter().flatten().zip(V1_SAMPLES.iter().flatten()) {
        assert!(
            (now - then).abs() <= 1.0e-4 * then.abs().max(1.0),
            "{now} vs {then}: {got}"
        );
    }
    if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        assert_eq!(digest, V1_DRIVE_DIGEST, "{got}");
    }
}
