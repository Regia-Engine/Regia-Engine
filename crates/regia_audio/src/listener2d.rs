// SPDX-License-Identifier: MPL-2.0
//! The 2D listener mode (spec 86 § 15.4): with a `[game2d]` project the default listener sits at
//! the active 2D camera, panning comes from the horizontal offset over half the visible width,
//! and gain falls off with the XY distance to silence at the project's audio range. Depth (z) is
//! ignored.
//!
//! The mixer's spatializer is the 3D one ([`spatialize`](crate::spatialize)), so the mode works
//! by placing each emitter, for the mixer only, at a point whose direction and distance from a
//! fixed listener give the 2D answer:
//!
//! - the listener is at `(camera.x, camera.y, 0)`, right `+X`, forward `−Z`, at rest;
//! - an emitter with XY offset `(dx, dy)` from the camera has pan `p = clamp(dx / half_width,
//!   −1, 1)` and XY distance `d = √(dx² + dy²)`;
//! - it is placed at `listener + d′ · (p, 0, −√(1 − p²))`, where `d′ = d · max_distance /
//!   audio_range`, so [`direction_pan`](crate::direction_pan) returns `p` and the emitter's own
//!   rolloff curve, scaled from its `min..max_distance` span onto `0..audio_range`, gives the gain;
//! - from `audio_range` on it is placed past its `max_distance`, which the curve treats as
//!   silence.
//!
//! Cones and Doppler have no meaning on the screen plane: the placed emitters have no facing and
//! no velocity.

use regia_app::prelude::*;
use regia_core::math::{Quat, Vec3};

use crate::{AudioEmitter, EmitterFrame, ListenerFrame};

/// What the 2D listener mode needs from the project: half the visible width and the distance at
/// which a sound falls silent, both in world units.
#[derive(Debug, Clone, Copy, PartialEq, Reflect)]
pub struct Listener2dRange {
    /// Half the visible width of the active 2D camera, world units: an emitter this far to the
    /// right of the camera pans fully right.
    pub view_half_width: f32,
    /// XY distance from the camera at which a sound is silent, world units.
    pub audio_range: f32,
}

/// Turns the 2D listener mode on (`Some`) or off (`None`, the default). A 2D project's runtime
/// sets it from its `[game2d]` table each frame; while it is on, the listener that follows the
/// active camera (no [`AudioListener`](crate::AudioListener) entity in the world) uses the 2D
/// rules of this module. Explicit `AudioListener` entities keep the 3D rules.
#[derive(Resource, Debug, Clone, Copy, Default, PartialEq, Reflect)]
#[reflect(Resource, Default, Debug)]
pub struct AudioListener2d(pub Option<Listener2dRange>);

/// The listener frame of the 2D mode for a camera at `camera`: at the camera's XY on the z = 0
/// plane, right `+X`, forward `−Z`, up `+Y`, at rest, panned (no HRTF).
pub fn camera2d_listener(camera: Vec3) -> ListenerFrame {
    ListenerFrame::from_rotation(Vec3::new(camera.x, camera.y, 0.0), Quat::IDENTITY)
}

/// The mixer placement of an emitter at `position` heard by the 2D `listener` (see the module
/// docs): the returned frame's direction from the listener gives the 2D pan and its distance the
/// 2D gain under `emitter`'s rolloff curve. It has no facing and no velocity.
pub fn camera2d_emitter(
    listener: &ListenerFrame,
    position: Vec3,
    emitter: &AudioEmitter,
    range: Listener2dRange,
) -> EmitterFrame {
    let dx = position.x - listener.position.x;
    let dy = position.y - listener.position.y;
    let distance = (dx * dx + dy * dy).sqrt();
    let half = range.view_half_width.max(f32::MIN_POSITIVE);
    let pan = (dx / half).clamp(-1.0, 1.0);
    let pan = if pan.is_nan() { 0.0 } else { pan };
    let audio_range = range.audio_range.max(f32::MIN_POSITIVE);
    // An emitter with no cut-off (an infinite max distance) is mapped as if its curve ended at
    // the audio range, so the 2D range still bounds it.
    let max = if emitter.max_distance.is_finite() && emitter.max_distance > 0.0 {
        emitter.max_distance
    } else {
        audio_range
    };
    let placed = if distance >= audio_range {
        // Past the curve's end: `distance_gain` returns silence beyond `max_distance`.
        max * 2.0 + 1.0
    } else {
        distance / audio_range * max
    };
    let placed = if placed.is_finite() { placed } else { f32::INFINITY };
    let direction = Vec3::new(pan, 0.0, -(1.0 - pan * pan).max(0.0).sqrt());
    EmitterFrame {
        position: listener.position + direction * placed,
        velocity: Vec3::ZERO,
        forward: Vec3::ZERO,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spatialize;

    fn range() -> Listener2dRange {
        Listener2dRange {
            view_half_width: 160.0,
            audio_range: 160.0,
        }
    }

    #[test]
    fn camera2d_pan_follows_the_horizontal_offset() {
        let listener = camera2d_listener(Vec3::new(100.0, 50.0, 7.0));
        assert_eq!(listener.position, Vec3::new(100.0, 50.0, 0.0));
        let emitter = AudioEmitter::default();
        for (dx, want) in [
            (-80.0, -0.5),
            (80.0, 0.5),
            (0.0, 0.0),
            (400.0, 1.0),
            (-400.0, -1.0),
        ] {
            let frame = camera2d_emitter(&listener, Vec3::new(100.0 + dx, 50.0, -30.0), &emitter, range());
            let spatial = spatialize(&listener, &frame, &emitter);
            if dx.abs() < 160.0 {
                assert!((spatial.pan - want).abs() < 1e-4, "dx {dx}: pan {}", spatial.pan);
            } else {
                assert_eq!(spatial.gain, 0.0, "dx {dx} is past the audio range");
            }
        }
    }

    #[test]
    fn camera2d_gain_uses_the_curve_over_the_audio_range_and_ignores_z() {
        let listener = camera2d_listener(Vec3::ZERO);
        let emitter = AudioEmitter {
            rolloff: crate::RolloffCurve::Linear,
            min_distance: 0.0,
            max_distance: 50.0,
            ..AudioEmitter::default()
        };
        let gain = |p: Vec3| {
            spatialize(
                &listener,
                &camera2d_emitter(&listener, p, &emitter, range()),
                &emitter,
            )
            .gain
        };
        // Linear over 0..160: a quarter of the way is 0.75, half way 0.5.
        assert!((gain(Vec3::new(40.0, 0.0, 0.0)) - 0.75).abs() < 1e-4);
        assert!((gain(Vec3::new(0.0, -80.0, 0.0)) - 0.5).abs() < 1e-4);
        assert!(
            (gain(Vec3::new(0.0, -80.0, 500.0)) - 0.5).abs() < 1e-4,
            "z is ignored"
        );
        assert_eq!(gain(Vec3::new(160.0, 0.0, 0.0)), 0.0);
        assert_eq!(gain(Vec3::new(0.0, 1000.0, 0.0)), 0.0);
    }
}
