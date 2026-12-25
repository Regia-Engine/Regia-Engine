// SPDX-License-Identifier: MPL-2.0
//! A dropped device output releases its OS stream and mixer before the drop returns
//! (ADR-16176). The lifecycle `Suspended` drops the `AudioManager` and `Resumed` opens a new
//! one; an output that lingered after its drop kept one OS stream and one renderer alive per
//! cycle, so fast suspend/resume cycles (the iOS `lifecycle.drill` row, IOS-12) grew the
//! footprint by about 5 MiB per cycle until the stragglers ended.
//!
//! Linux opens the ALSA `null` PCM, which every alsa-lib configuration defines and which needs
//! no sound card, so the check runs on headless CI. Other hosts use their default output and
//! skip when they have none.

use kira::backend::cpal::{CpalBackend, CpalBackendSettings};
use kira::{AudioManager, AudioManagerSettings};

/// Suspend/resume cycles to run.
const CYCLES: usize = 24;

#[cfg(target_os = "linux")]
fn output_device() -> Option<cpal::Device> {
    use cpal::traits::HostTrait;
    let host = cpal::host_from_id(cpal::HostId::Alsa).expect("the ALSA host is available on Linux");
    let device = host.device_by_id(&cpal::DeviceId::new(cpal::HostId::Alsa, "null"));
    assert!(
        device.is_some(),
        "ALSA has no `null` PCM: alsa-lib's configuration is missing"
    );
    device
}

#[cfg(not(target_os = "linux"))]
fn output_device() -> Option<cpal::Device> {
    use cpal::traits::HostTrait;
    cpal::default_host().default_output_device()
}

fn open(device: &cpal::Device) -> AudioManager<CpalBackend> {
    AudioManager::<CpalBackend>::new(AudioManagerSettings {
        backend_settings: CpalBackendSettings {
            device: Some(device.clone()),
            ..CpalBackendSettings::default()
        },
        ..AudioManagerSettings::default()
    })
    .expect("the output device opens")
}

#[test]
fn suspend_resume_cycles_return_live_output_streams_to_baseline() {
    let Some(device) = output_device() else {
        eprintln!("skipped: this host has no default audio output");
        return;
    };
    let baseline = regia_audio::live_output_streams();
    for cycle in 0..CYCLES {
        // `Resumed`: a new output stream and renderer.
        let manager = open(&device);
        assert_eq!(
            regia_audio::live_output_streams(),
            baseline + 1,
            "cycle {cycle}: one output stream while resumed"
        );
        // `Suspended`: the drop ends the stream thread, with its stream and renderer.
        drop(manager);
        assert_eq!(
            regia_audio::live_output_streams(),
            baseline,
            "cycle {cycle}: the dropped output still holds its stream and renderer"
        );
    }
}
