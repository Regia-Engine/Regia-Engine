// SPDX-License-Identifier: MPL-2.0
//! Shore readings a host copies into the surf synthesizer.
//!
//! The fields match `regia_audio::surf::ShoreBreak`. This crate does not depend
//! on `regia_audio`. The host copies `breaker_foam`, `shore_foam`, `distance_m`
//! and `azimuth` across. A later swash step feeds bore events through that
//! synthesizer's own type, not through this struct.

use super::shore::{breaker_foam, shore_foam};

/// One shore reading: breaker foam, beach foam, distance and azimuth.
///
/// `breaker_foam` is `shore::breaker_foam(ratio)`. `shore_foam` is
/// `shore::shore_foam(distance, band)`. `distance_m` is that same distance, in
/// metres. `azimuth` is the world azimuth in radians the host already chose.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShoreFeed {
    /// Foam on the breaking face, 0..=1.
    pub breaker_foam: f32,
    /// Foam on the beach, 0..=1.
    pub shore_foam: f32,
    /// Distance from the listener to this water, in metres.
    pub distance_m: f32,
    /// World azimuth in radians.
    pub azimuth: f32,
}

/// Build a [`ShoreFeed`] from the shoal ratio and the shore band.
///
/// `ratio` is the largest shoaled-amplitude-over-cap of the waves (the same
/// number `breaker_foam` takes). `distance` and `band` are metres, the same
/// pair `shore_foam` takes. This function does not invent a swash term.
#[must_use]
pub fn shore_feed(ratio: f32, distance: f32, band: f32, azimuth: f32) -> ShoreFeed {
    ShoreFeed {
        breaker_foam: breaker_foam(ratio),
        shore_foam: shore_foam(distance, band),
        distance_m: distance,
        azimuth,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_broken_wave_is_full_foam_and_a_low_wave_is_none() {
        let broken = shore_feed(1.2, 2.0, 8.0, 0.4);
        assert_eq!(broken.breaker_foam, 1.0);
        assert!(broken.shore_foam > 0.0);
        assert_eq!(broken.distance_m, 2.0);
        assert_eq!(broken.azimuth, 0.4);
        let low = shore_feed(0.5, 2.0, 8.0, 0.0);
        assert_eq!(low.breaker_foam, 0.0);
    }
}
