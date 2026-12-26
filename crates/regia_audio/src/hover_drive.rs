// SPDX-License-Identifier: MPL-2.0
//! Hover drive control signals. The patch supplies the audible layers and their curves.

use regia_ecs::prelude::*;
use serde::Serialize;

/// Committed presentation inputs for one hull.
#[derive(Clone, Copy, Debug, Default)]
pub struct HoverDriveInput {
    /// Available drive energy, normalized.
    pub energy: f32,
    /// Magnitude of the requested thrust, normalized.
    pub thrust: f32,
    /// Mechanical load, normalized.
    pub load: f32,
    /// Speed relative to the air in meters per second.
    pub airspeed: f32,
}

/// Current source controls, upstream of listener propagation.
#[derive(Component, Reflect, Clone, Copy, Debug, PartialEq, Serialize)]
#[reflect(Component, Default)]
pub struct HoverDrive {
    /// Available drive energy, normalized.
    pub energy: f32,
    /// Requested thrust, normalized.
    pub thrust: f32,
    /// Estimated mechanical load, normalized.
    pub load: f32,
    /// Speed relative to the air in meters per second.
    pub airspeed: f32,
    /// Smoothed drive speed, normalized.
    pub spool: f32,
    /// Source playback ratio.
    pub pitch: f32,
    /// Linear source level, normalized.
    pub loudness: f32,
    /// Spectral brightness control, normalized.
    pub brightness: f32,
}

impl Default for HoverDrive {
    fn default() -> Self {
        Self {
            energy: 0.0,
            thrust: 0.0,
            load: 0.0,
            airspeed: 0.0,
            spool: 0.0,
            pitch: 0.5,
            loudness: 0.0,
            brightness: 0.0,
        }
    }
}

impl HoverDrive {
    /// Advances the drive by one step in seconds. After one time constant the spool
    /// covers 1 − exp(−1) of the remaining speed change at constant demand.
    pub fn step(&mut self, input: HoverDriveInput, up_secs: f32, down_secs: f32, dt: f32) {
        if !dt.is_finite() || dt <= 0.0 {
            return;
        }
        let unit = |v: f32| if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 };
        self.energy = unit(input.energy);
        self.thrust = unit(input.thrust);
        self.load = unit(input.load);
        self.airspeed = if input.airspeed.is_finite() {
            input.airspeed.max(0.0)
        } else {
            0.0
        };
        let demand = self.energy * self.thrust;
        let tau = if demand > self.spool { up_secs } else { down_secs };
        self.spool += crate::vehicle_audio::one_pole_coefficient(tau, dt) * (demand - self.spool);
        self.pitch = 0.5 + 1.5 * self.spool;
        self.loudness = self.energy * (0.08 + 0.42 * self.thrust + 0.20 * self.load) + 0.30 * self.spool;
        let wind = self.airspeed / (self.airspeed + 40.0);
        self.brightness = 0.65 * self.spool + 0.20 * self.energy * self.load + 0.15 * wind;
    }
}
