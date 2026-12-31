// SPDX-License-Identifier: MPL-2.0
//! The offline fallback (no output device) is mixed by the engine each tick, so a running app
//! without sound hardware retires finished voices instead of filling the mixer and refusing every
//! later one-shot. A headless output stays caller-driven.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use regia_app::{App, ScheduleExecutor, TimeUpdateStrategy};

use super::Audio;
use crate::backend::TEST_NO_DEVICE;
use crate::clip::SoundClip;
use crate::{AudioPlugin, AudioSettings};

/// The WARN and ERROR events one [`WarnLog`] saw, each as its target and fields.
#[derive(Clone, Default)]
struct Warns(Arc<Mutex<Vec<String>>>);

impl Warns {
    fn list(&self) -> Vec<String> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }
}

/// Records WARN and ERROR events on the thread it is the default subscriber of.
struct WarnLog(Warns);

/// Appends every field of an event to its text.
struct FieldText(String);

impl tracing::field::Visit for FieldText {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        use std::fmt::Write as _;
        let _ = write!(self.0, " {field}={value:?}");
    }
}

impl tracing::Subscriber for WarnLog {
    fn register_callsite(&self, _: &'static tracing::Metadata<'static>) -> tracing::subscriber::Interest {
        // Other test threads run without this subscriber: never cache a callsite verdict.
        tracing::subscriber::Interest::sometimes()
    }

    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        metadata.is_event() && *metadata.level() <= tracing::Level::WARN
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        let mut text = FieldText(event.metadata().target().to_owned());
        event.record(&mut text);
        let mut warns = self.0.0.lock().unwrap_or_else(PoisonError::into_inner);
        warns.push(text.0);
    }

    fn enter(&self, _: &tracing::span::Id) {}

    fn exit(&self, _: &tracing::span::Id) {}
}

/// A 0.1 s clip at 48 kHz.
fn short_clip() -> SoundClip {
    SoundClip::new(vec![0.1; 4_800], 48_000).expect("4800 samples at 48 kHz are a valid clip")
}

#[test]
fn a_running_app_without_a_device_keeps_voices_bounded_over_ten_thousand_one_shots() {
    const PER_FRAME: usize = 4;
    const FRAMES: usize = 2_500;
    let warns = Warns::default();
    let subscriber = WarnLog(warns.clone());
    let (most_voices, played, rejected) = tracing::subscriber::with_default(subscriber, || {
        TEST_NO_DEVICE.with(|flag| flag.set(true));
        let mut app = App::new();
        // The deterministic parallel executor reports each system pair it cannot order at ERROR
        // when it refuses a schedule, and this test counts every event at WARN and above.
        app.set_schedule_executor(ScheduleExecutor::SingleThreaded);
        app.insert_resource(AudioSettings {
            headless: false,
            ..AudioSettings::default()
        });
        app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
            1.0 / 60.0,
        )));
        app.add_plugins(AudioPlugin);
        TEST_NO_DEVICE.with(|flag| flag.set(false));
        let clip = short_clip();
        let mut most_voices = 0;
        for _ in 0..FRAMES {
            {
                let mut audio = app.world_mut().resource_mut::<Audio>();
                for _ in 0..PER_FRAME {
                    audio.play(&clip).expect("a non-empty clip queues");
                }
            }
            app.update();
            let audio = app.world().resource::<Audio>();
            most_voices = most_voices.max(audio.real_voice_count() + audio.virtual_voice_count());
        }
        let audio = app.world().resource::<Audio>();
        (most_voices, audio.played_count(), audio.rejected_count())
    });
    // 4 plays a frame of a 6-frame sound: about 24 live, plus a frame or two of command latency.
    assert!(most_voices <= 40, "voices grew to {most_voices}");
    assert_eq!(played, (PER_FRAME * FRAMES) as u64, "every one-shot starts");
    assert_eq!(rejected, 0, "no one-shot is refused");
    // The one WARN allowed is the fallback notice itself.
    let warns = warns.list();
    assert!(warns.len() <= 1, "{} WARNs: {warns:#?}", warns.len());
}

#[test]
fn standalone_audio_retires_the_last_voice_without_schedule_fallback() {
    let mut app = App::new();
    app.set_schedule_executor(regia_app::ScheduleExecutor::DeterministicParallel);
    app.insert_resource(AudioSettings {
        headless: false,
        ..AudioSettings::default()
    });
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(20)));
    TEST_NO_DEVICE.with(|flag| flag.set(true));
    app.add_plugins(AudioPlugin);
    TEST_NO_DEVICE.with(|flag| flag.set(false));
    app.world_mut()
        .resource_mut::<Audio>()
        .play(&short_clip())
        .expect("valid clip");
    app.update();
    let audio = app.world().resource::<Audio>();
    assert_eq!(audio.played_count(), 1);
    assert_eq!(audio.real_voice_count() + audio.virtual_voice_count(), 1);
    for _ in 0..12 {
        app.update();
    }
    let audio = app.world().resource::<Audio>();
    assert_eq!(audio.real_voice_count() + audio.virtual_voice_count(), 0);

    let settings = app.world().resource::<regia_app::ScheduleExecutorSetting>();
    let refused = settings.deterministic_rejections();
    assert!(refused.is_empty(), "{refused:?}");
    let plans = settings.deterministic_schedules();
    for name in ["Update", "PostUpdate"] {
        assert!(plans.iter().any(|plan| plan.schedule == name), "{plans:?}");
    }
}

#[test]
fn a_refusal_streak_logs_one_warn() {
    let warns = Warns::default();
    let subscriber = WarnLog(warns.clone());
    let rejected = tracing::subscriber::with_default(subscriber, || {
        let mut audio = Audio::new(&AudioSettings {
            headless: true,
            ..AudioSettings::default()
        });
        let asset = crate::test_support::asset();
        let params = crate::sound::PlaybackParams {
            bus: Some("NoSuchBus".into()),
            ..crate::sound::PlaybackParams::default()
        };
        for _ in 0..50 {
            for _ in 0..3 {
                audio.play_asset(&asset, params.clone()).expect("queues");
            }
            audio.drain();
        }
        audio.rejected_count()
    });
    assert_eq!(rejected, 150);
    let warns = warns.list();
    assert_eq!(warns.len(), 1, "{warns:#?}");
}

#[test]
fn a_headless_output_is_not_mixed_by_the_tick() {
    let mut audio = Audio::new(&AudioSettings {
        headless: true,
        ..AudioSettings::default()
    });
    assert!(!audio.backend.self_mixed());
    audio.play(&short_clip()).expect("queues");
    audio.drain();
    for _ in 0..60 {
        audio.tick(1.0 / 60.0);
    }
    // Nothing rendered: the caller owns the headless clock, so the 0.1 s sound is still live.
    assert_eq!(audio.real_voice_count() + audio.virtual_voice_count(), 1);
}

#[test]
fn the_fallback_mixes_the_tick_step_and_carries_fractions() {
    TEST_NO_DEVICE.with(|flag| flag.set(true));
    let mut audio = Audio::new(&AudioSettings {
        headless: false,
        sample_rate: 48_000,
        ..AudioSettings::default()
    });
    TEST_NO_DEVICE.with(|flag| flag.set(false));
    assert!(audio.backend.self_mixed());
    // 1/7 s at 48 kHz is 6857.14 frames: seven steps add up to exactly one second.
    let frames: usize = (0..7).map(|_| audio.backend.mix_unattended(1.0 / 7.0)).sum();
    assert!((47_999..=48_000).contains(&frames), "{frames} frames");
    // A long stall renders at most a quarter second.
    assert_eq!(audio.backend.mix_unattended(10.0), 12_000);
}

#[test]
fn frames_rendered_by_hand_count_against_the_tick_mix() {
    TEST_NO_DEVICE.with(|flag| flag.set(true));
    let mut audio = Audio::new(&AudioSettings {
        headless: false,
        sample_rate: 48_000,
        ..AudioSettings::default()
    });
    TEST_NO_DEVICE.with(|flag| flag.set(false));
    // A host that drains 800 frames by hand, then ticks 1/60 s (also 800 frames): the tick
    // mixes nothing more, so the voices advance by one step and not by two.
    for _ in 0..10 {
        assert!(audio.render_offline(800).is_ok());
        assert_eq!(audio.backend.mix_unattended(1.0 / 60.0), 0);
    }
    // A step longer than the hand-rendered frames mixes only the difference.
    assert!(audio.render_offline(800).is_ok());
    let frames = audio.backend.mix_unattended(0.05);
    assert!((1599..=1601).contains(&frames), "{frames} frames");
    // The credit stops at one step: ten seconds rendered by hand hold back at most 0.25 s.
    assert!(audio.render_offline(480_000).is_ok());
    assert_eq!(audio.backend.mix_unattended(0.25), 0);
    let frames = audio.backend.mix_unattended(0.1);
    assert!((4_799..=4_800).contains(&frames), "{frames} frames");
}
