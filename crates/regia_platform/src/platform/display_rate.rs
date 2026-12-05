// SPDX-License-Identifier: MPL-2.0
//! The panel rate an iOS window asks for (ADR-10913): the `CAFrameRateRange` the display link in
//! `ios.rs` sets. Pure, so its tests run on every host.

/// `CAFrameRateRange` (QuartzCore): three `float`s, passed in registers on arm64.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct FrameRateRange {
    /// Lowest acceptable rate, Hz.
    pub(crate) minimum: f32,
    /// Highest rate, Hz.
    pub(crate) maximum: f32,
    /// The rate asked for, Hz.
    pub(crate) preferred: f32,
}

/// The range to ask for on a panel whose top rate is `panel_max` Hz: the whole panel for `fps`
/// `0` (no hint: as fast as the frame loop goes), else `fps` preferred with room up to the panel
/// (the frame pacer's hint, `set_frame_rate_hint`).
pub(crate) fn frame_rate_range(fps: f32, panel_max: f32) -> FrameRateRange {
    let top = if panel_max.is_finite() && panel_max >= 1.0 {
        panel_max
    } else {
        60.0
    };
    if fps.is_finite() && fps >= 1.0 && fps < top {
        FrameRateRange {
            minimum: fps,
            maximum: top,
            preferred: fps,
        }
    } else {
        FrameRateRange {
            minimum: top.min(80.0),
            maximum: top,
            preferred: top,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{FrameRateRange, frame_rate_range};

    #[test]
    fn the_range_asks_for_the_whole_panel_or_the_hint() {
        // No hint on a 120 Hz ProMotion panel: as fast as it goes, never below 80.
        assert_eq!(
            frame_rate_range(0.0, 120.0),
            FrameRateRange {
                minimum: 80.0,
                maximum: 120.0,
                preferred: 120.0
            }
        );
        // A 60 Hz panel: 60 everywhere.
        assert_eq!(
            frame_rate_range(0.0, 60.0),
            FrameRateRange {
                minimum: 60.0,
                maximum: 60.0,
                preferred: 60.0
            }
        );
        // The pacer's 40 Hz hint is preferred, with room up to the panel.
        assert_eq!(
            frame_rate_range(40.0, 120.0),
            FrameRateRange {
                minimum: 40.0,
                maximum: 120.0,
                preferred: 40.0
            }
        );
        // A hint at or above the panel, or a broken one, is the whole panel.
        assert_eq!(frame_rate_range(120.0, 120.0).preferred, 120.0);
        assert_eq!(frame_rate_range(f32::NAN, 120.0).preferred, 120.0);
        // An unknown panel rate counts as 60.
        assert_eq!(frame_rate_range(0.0, 0.0).maximum, 60.0);
    }
}
