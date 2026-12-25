// SPDX-License-Identifier: MPL-2.0
//! The output rate comes from the mixer the backend opened, not from `AudioSettings::sample_rate`
//! (which only sets the offline renderer's rate). A device stand-in opened at 44.1 kHz under
//! 48 kHz settings must leave the mixer, the stream watch and the convolution context at 44.1 kHz.

use super::Audio;
use crate::AudioSettings;
use crate::backend::TEST_DEVICE_RATE;

/// Opens a non-headless `Audio` whose "device" runs at `device_rate`.
fn open_on_device(device_rate: u32, settings_rate: u32) -> Audio {
    TEST_DEVICE_RATE.with(|rate| rate.set(Some(device_rate)));
    let audio = Audio::new(&AudioSettings {
        headless: false,
        sample_rate: settings_rate,
        ..AudioSettings::default()
    });
    TEST_DEVICE_RATE.with(|rate| rate.set(None));
    audio
}

#[test]
fn a_device_opened_at_44_1_khz_sets_the_output_rate_to_44_1_khz() {
    let audio = open_on_device(44_100, 48_000);
    assert_eq!(audio.output_sample_rate, 44_100);
    assert_eq!(audio.output_sample_rate(), 44_100);
}

#[test]
fn the_offline_renderer_runs_at_the_settings_rate() {
    let audio = Audio::new(&AudioSettings {
        headless: true,
        sample_rate: 32_000,
        ..AudioSettings::default()
    });
    assert_eq!(audio.output_sample_rate(), 32_000);
}

#[test]
fn a_device_rate_change_without_a_suspend_reaches_the_output_rate_on_the_next_tick() {
    let mut audio = open_on_device(44_100, 48_000);
    audio.backend.set_opened_rate_for_test(48_000);
    audio.tick(1.0 / 60.0);
    assert_eq!(audio.output_sample_rate(), 48_000);
}

fn open_requested(device_rate: u32, requested: Option<u32>) -> Audio {
    TEST_DEVICE_RATE.with(|rate| rate.set(Some(device_rate)));
    let audio = Audio::new(&AudioSettings {
        headless: false,
        sample_rate: 48_000,
        output_sample_rate: requested,
        ..AudioSettings::default()
    });
    TEST_DEVICE_RATE.with(|rate| rate.set(None));
    audio
}

#[test]
fn a_supported_request_replaces_the_stand_in_rate() {
    let audio = open_requested(48_000, Some(44_100));
    assert_eq!(audio.output_sample_rate(), 44_100);
}

#[test]
fn an_unsupported_request_keeps_the_stand_in_rate() {
    for request in [4_000u32, 0] {
        let audio = open_requested(48_000, Some(request));
        assert_eq!(audio.output_sample_rate(), 48_000, "{request}");
    }
}

#[test]
fn headless_ignores_a_requested_device_rate() {
    let audio = Audio::new(&AudioSettings {
        headless: true,
        sample_rate: 32_000,
        output_sample_rate: Some(44_100),
        ..AudioSettings::default()
    });
    assert_eq!(audio.output_sample_rate(), 32_000);
}
