// SPDX-License-Identifier: MIT-0
//! A windowed forced device-loss run (ADR-12327): with [`DeviceRecovery`] at one attempt, the probe
//! destroys the render device at a chosen frame and checks that the window comes back on a new
//! device.
//!
//! The verdict is one log line, `device_loss_probe: PASS ...` or `device_loss_probe: FAIL ...`,
//! written [`FRAMES_AFTER_RECOVERY`] frames after the recovery (or at the failure). After a PASS
//! the app exits with success; after a FAIL it exits with an error (the engine's own device-lost
//! exit when the recovery itself failed).
//!
//! Desktop: `hello_window --device-loss-probe N`. Android: the launch intent's string extra
//! [`ANDROID_EXTRA`] (`am start --es regia_device_loss_probe N ...`).

use regia::platform::PrimaryWindowPresented;
use regia::prelude::*;
use regia::render::{DeviceEvent, DeviceRecovery, DeviceRecoveryStatus, RenderDevice, WindowSurfaces};

/// Frames drawn on the new device before the verdict.
pub const FRAMES_AFTER_RECOVERY: u64 = 120;

/// Frames after the loss with no [`DeviceEvent::Recovered`] before the probe gives up.
pub const RECOVERY_TIMEOUT_FRAMES: u64 = 600;

/// The Android launch-intent string extra that turns the probe on (its value is the loss frame).
pub const ANDROID_EXTRA: &str = "regia_device_loss_probe";

/// Destroys the render device at this frame ([`Time::frame_count`]).
#[derive(Resource, Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceLossProbe {
    /// The frame whose update destroys the device.
    pub at_frame: u64,
}

/// What the probe saw so far.
#[derive(Resource, Debug, Default)]
struct ProbeState {
    destroyed_at: Option<u64>,
    recovered_at: Option<u64>,
    done: bool,
}

/// Turns the probe on: one recovery attempt, and the device destroyed at `at_frame` (at least 1,
/// so the window has presented on the first device before the loss).
pub fn enable(app: &mut App, at_frame: u64) {
    app.insert_resource(DeviceRecovery { max_attempts: 1 })
        .insert_resource(DeviceLossProbe {
            at_frame: at_frame.max(1),
        })
        .init_resource::<ProbeState>()
        .add_systems(Update, (destroy_device_at_frame, watch_recovery).chain());
}

/// The loss frame from the Android launch intent ([`ANDROID_EXTRA`]); `None` without the extra,
/// or with a value that is not a frame number (logged).
#[cfg(target_os = "android")]
pub fn android_launch_frame() -> Option<u64> {
    let value = regia::platform::launch_intent_string_extra(ANDROID_EXTRA)?;
    match value.trim().parse::<u64>() {
        Ok(frame) => Some(frame),
        Err(err) => {
            warn!("device_loss_probe: {ANDROID_EXTRA}={value:?} is not a frame number ({err})");
            None
        }
    }
}

fn destroy_device_at_frame(
    probe: Res<DeviceLossProbe>,
    mut state: ResMut<ProbeState>,
    time: Res<Time>,
    device: Option<Res<RenderDevice>>,
) {
    if state.destroyed_at.is_some() || time.frame_count() < probe.at_frame {
        return;
    }
    let Some(device) = device else {
        // Suspended (Android) or not created yet: try again next frame.
        return;
    };
    let frame = time.frame_count();
    info!(
        "device_loss_probe: destroying device {} at frame {frame}",
        device.device_id()
    );
    device.device.destroy();
    // The poll runs the device-lost callback, so the renderer sees the loss in this frame.
    if let Err(err) = device.wait_idle() {
        info!("device_loss_probe: wait after destroy: {err}");
    }
    state.destroyed_at = Some(frame);
}

fn watch_recovery(
    mut state: ResMut<ProbeState>,
    mut events: MessageReader<DeviceEvent>,
    time: Res<Time>,
    status: Option<Res<DeviceRecoveryStatus>>,
    surfaces: Option<Res<WindowSurfaces>>,
    mut presented: Option<ResMut<PrimaryWindowPresented>>,
    mut exit: MessageWriter<AppExit>,
) {
    let frame = time.frame_count();
    for event in events.read() {
        info!("device_loss_probe: event at frame {frame}: {event:?}");
        match event {
            DeviceEvent::Recovered { .. } => {
                state.recovered_at = Some(frame);
                // Only presents on the new device count from here.
                if let Some(presented) = presented.as_mut() {
                    **presented = PrimaryWindowPresented::default();
                }
            }
            DeviceEvent::Failed { reason } if !state.done => {
                state.done = true;
                error!("device_loss_probe: FAIL recovery failed: {reason}");
            }
            _ => {}
        }
    }
    if state.done {
        return;
    }
    let Some(destroyed_at) = state.destroyed_at else {
        return;
    };
    let verdict = match state.recovered_at {
        None if frame.saturating_sub(destroyed_at) >= RECOVERY_TIMEOUT_FRAMES => Some(false),
        Some(recovered_at) if frame.saturating_sub(recovered_at) >= FRAMES_AFTER_RECOVERY => Some(true),
        _ => None,
    };
    let Some(recovered) = verdict else {
        return;
    };
    state.done = true;
    let status = status.map(|s| s.clone()).unwrap_or_default();
    let presented_after = presented.as_ref().is_some_and(|p| p.is_presented());
    let (live, lost_streak, created, dropped) = surfaces.map_or((0, 0, 0, 0), |s| {
        (s.len(), s.lost_streak(), s.created_total(), s.dropped_total())
    });
    let pass = recovered
        && status.recovered == 1
        && !status.failed
        && presented_after
        && live >= 1
        && lost_streak == 0;
    let line = format!(
        "device_loss_probe: {} destroyed_at={destroyed_at} recovered_at={:?} frame={frame} \
         attempts={} recovered={} failed={} reason={:?} device_ids={:?} reset={:?} \
         needs_reload={:?} presented_after={presented_after} surfaces={live} \
         lost_streak={lost_streak} surfaces_created={created} surfaces_dropped={dropped}",
        if pass { "PASS" } else { "FAIL" },
        state.recovered_at,
        status.attempts,
        status.recovered,
        status.failed,
        status.last_reason,
        status.last_device_ids,
        status.last_reset,
        status.last_needs_reload,
    );
    if pass {
        info!("{line}");
        exit.write(AppExit::Success);
    } else {
        error!("{line}");
        exit.write(AppExit::Error(std::num::NonZeroU8::MIN));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enable_allows_one_recovery_and_never_destroys_before_the_first_frame() {
        let mut app = App::new();
        enable(&mut app, 0);
        assert_eq!(
            app.world().get_resource::<DeviceRecovery>(),
            Some(&DeviceRecovery { max_attempts: 1 })
        );
        assert_eq!(
            app.world().get_resource::<DeviceLossProbe>(),
            Some(&DeviceLossProbe { at_frame: 1 })
        );
        let mut later = App::new();
        enable(&mut later, 300);
        assert_eq!(
            later
                .world()
                .get_resource::<DeviceLossProbe>()
                .map(|p| p.at_frame),
            Some(300)
        );
    }
}
