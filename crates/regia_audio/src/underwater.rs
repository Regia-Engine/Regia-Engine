// SPDX-License-Identifier: MPL-2.0
//! The underwater audio snapshot (ADR-14838): what the mix does while the listening camera is
//! under water.
//!
//! [`UnderwaterAudio`] describes it: a low-pass on the `World` bus (sound through water loses
//! its highs) and raised sends from `World` and `Ambience` into the reverb bus. The `regia`
//! crate's bridge registers [`UnderwaterAudio::snapshot`] and pushes it on the tick the camera
//! goes under, then takes it off on the tick it comes up ([`apply_underwater`]). The game plays
//! its own underwater ambience; the engine only shapes the mix.

use std::time::Duration;

use regia_ecs::prelude::*;
use serde::{Deserialize, Serialize};

use crate::Audio;
use crate::bus::REVERB_BUS;
use crate::snapshot::AudioSnapshot;

/// Name of the underwater snapshot.
pub const UNDERWATER_SNAPSHOT: &str = "Underwater";

/// The underwater mix (insert or edit the resource).
#[derive(Resource, Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UnderwaterAudio {
    /// Switch the snapshot on the under-water flag. Off: the bridge never touches the mix.
    pub enabled: bool,
    /// Snapshot name pushed under water.
    pub snapshot: String,
    /// Bus low-passed under water.
    pub low_pass_bus: String,
    /// Cutoff of that low-pass, Hz.
    pub low_pass_hz: f64,
    /// Buses whose reverb send rises under water.
    pub reverb_buses: Vec<String>,
    /// The raised reverb send level, dB.
    pub reverb_send_db: f32,
    /// Blend time into and out of the snapshot, seconds.
    pub fade_secs: f32,
}

impl Default for UnderwaterAudio {
    fn default() -> Self {
        Self {
            enabled: true,
            snapshot: UNDERWATER_SNAPSHOT.into(),
            low_pass_bus: "World".into(),
            low_pass_hz: 700.0,
            reverb_buses: vec!["World".into(), "Ambience".into()],
            reverb_send_db: -9.0,
            fade_secs: 0.25,
        }
    }
}

impl UnderwaterAudio {
    /// The snapshot this mix registers.
    #[must_use]
    pub fn snapshot(&self) -> AudioSnapshot {
        let mut snapshot = AudioSnapshot::new(self.snapshot.clone())
            .with_filter_cutoff(self.low_pass_bus.clone(), self.low_pass_hz.max(1.0))
            .with_blend_secs(self.fade_secs.max(0.0));
        for bus in &self.reverb_buses {
            snapshot = snapshot.with_send_volume(bus.clone(), REVERB_BUS, self.reverb_send_db);
        }
        snapshot
    }

    /// The blend time.
    #[must_use]
    pub fn fade(&self) -> Duration {
        Duration::try_from_secs_f32(self.fade_secs).unwrap_or(Duration::ZERO)
    }
}

/// Puts `audio` in or out of the underwater mix: registers the snapshot when it is missing,
/// pushes it when `underwater` and it is not on the stack, takes it off (wherever it sits)
/// when not. A disabled mix counts as not under water, so turning it off mid-dive releases the
/// snapshot. Returns whether the stack changed.
pub fn apply_underwater(audio: &mut Audio, mix: &UnderwaterAudio, underwater: bool) -> bool {
    let underwater = underwater && mix.enabled;
    let name = mix.snapshot.as_str();
    let pushed = audio.snapshot_pushed(name);
    if underwater && !pushed {
        if !audio.has_snapshot(name) {
            audio.register_snapshot(mix.snapshot());
        }
        if let Err(error) = audio.push_snapshot(name, mix.fade()) {
            tracing::warn!(target: "regia_audio", %error, "underwater snapshot not pushed");
            return false;
        }
        true
    } else if !underwater && pushed {
        audio.remove_snapshot(name, mix.fade())
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AudioSettings;

    fn audio() -> Audio {
        Audio::new(&AudioSettings {
            headless: true,
            ..Default::default()
        })
    }

    #[test]
    fn under_water_pushes_a_low_pass_and_raised_reverb() {
        let mut audio = audio();
        let mix = UnderwaterAudio::default();
        assert!(apply_underwater(&mut audio, &mix, true));
        assert_eq!(audio.active_snapshot(), Some(UNDERWATER_SNAPSHOT));
        assert_eq!(audio.snapshot_filter_cutoff("World"), Some(mix.low_pass_hz));
        assert_eq!(
            audio.snapshot_send_db("Ambience", REVERB_BUS),
            Some(mix.reverb_send_db)
        );
        // Staying under does not push again.
        assert!(!apply_underwater(&mut audio, &mix, true));
        assert!(apply_underwater(&mut audio, &mix, false));
        assert_eq!(audio.active_snapshot(), None);
        assert_eq!(audio.snapshot_filter_cutoff("World"), None);
    }

    #[test]
    fn surfacing_removes_the_snapshot_under_another() {
        let mut audio = audio();
        let mix = UnderwaterAudio::default();
        audio.register_snapshot(AudioSnapshot::new("Menu").with_bus_volume("World", -12.0));
        assert!(apply_underwater(&mut audio, &mix, true));
        assert!(audio.push_snapshot("Menu", Duration::ZERO).is_ok());
        assert!(apply_underwater(&mut audio, &mix, false));
        assert_eq!(audio.active_snapshot(), Some("Menu"));
        assert!(!audio.snapshot_pushed(UNDERWATER_SNAPSHOT));
    }

    #[test]
    fn a_disabled_mix_never_pushes_and_releases_a_pushed_snapshot() {
        let mut audio = audio();
        let mut mix = UnderwaterAudio {
            enabled: false,
            ..UnderwaterAudio::default()
        };
        assert!(!apply_underwater(&mut audio, &mix, true));
        assert_eq!(audio.active_snapshot(), None);
        // Turned on mid-dive, then off again while still under water.
        mix.enabled = true;
        assert!(apply_underwater(&mut audio, &mix, true));
        mix.enabled = false;
        assert!(apply_underwater(&mut audio, &mix, true));
        assert!(!audio.snapshot_pushed(UNDERWATER_SNAPSHOT));
    }
}
