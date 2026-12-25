// SPDX-License-Identifier: MPL-2.0
//! The per-pass frame probe (spec 141 § 15): which foliage passes ran in the current frame and
//! what each produced, so a test or an agent can tell a pass that runs in the real frame from
//! one that only runs in a unit test or a bench.
//!
//! The frame's foliage passes run on the CPU inside the update systems: wind sampling, pusher
//! ranking, the modal step (T1 ticks and T0's closed form), bone palettes, contacts, the shadow
//! track's motion bounds and, in `regia_terrain`, the trample stamps. Each pass stamps its record
//! with the probe's frame number, which [`begin_foliage_probe_frame`] advances once per app
//! update before any of them runs.
//!
//! These passes have no GPU timestamps in the frame (the GPU hosts in [`super::gpu`] are driven
//! by the acceptance bench, not by the frame; ADR-14860), so the probe carries their CPU wall
//! time instead, and [`super::tiers::FoliageGpuMs`] stays unmeasured.

use regia_ecs::prelude::*;

/// One pass's record in the [`FoliagePassProbe`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Reflect)]
pub struct FoliagePassRecord {
    /// The probe frame the pass last ran in (0: never).
    pub frame: u64,
    /// How many frames the pass has run in.
    pub runs: u64,
    /// The units of work it did in its last frame (wind samples, pushers kept, modal steps,
    /// palettes posed, contact pairs, shadow tracks bounded, trample stamps).
    pub items: u32,
    /// How many of those changed what is drawn (palettes that differ from the drawn one, tracks
    /// with a non-zero motion bound, contacts that produced a record, stamps written).
    pub changed: u32,
}

impl FoliagePassRecord {
    /// Stamps a run in `frame` with its counts.
    pub fn record(&mut self, frame: u64, items: u32, changed: u32) {
        if self.frame != frame {
            self.runs += 1;
        }
        self.frame = frame;
        self.items = items;
        self.changed = changed;
    }

    /// Whether the pass ran in `frame`.
    pub fn ran_in(&self, frame: u64) -> bool {
        frame != 0 && self.frame == frame
    }
}

/// The foliage passes' frame probe: one [`FoliagePassRecord`] per pass.
#[derive(Resource, Clone, Copy, Debug, Default, PartialEq, Reflect)]
pub struct FoliagePassProbe {
    /// The current probe frame (advanced once per app update, before the passes).
    pub frame: u64,
    /// The last probe frame whose foliage update finished (0: none yet). A reader in the middle
    /// of a frame (an agent request served before `PostUpdate`) sees the previous frame here.
    pub completed: u64,
    /// Wind sampling: one item per plant input taken from the wind field and scene wind.
    pub wind: FoliagePassRecord,
    /// Pusher ranking: the pushers kept under the tier budget.
    pub pushers: FoliagePassRecord,
    /// The modal step: T1 ticks integrated plus T0 closed-form evaluations.
    pub modal: FoliagePassRecord,
    /// Bone palettes: palettes posed; changed counts those that differ from the drawn palette.
    pub bones: FoliagePassRecord,
    /// Contacts: plant-pusher pairs tested in reach; changed counts the contact records.
    pub contact: FoliagePassRecord,
    /// Trample: the stamps the grass trample field applied this frame.
    pub trample: FoliagePassRecord,
    /// Motion bounds: shadow tracks written; changed counts those with a non-zero pose bound.
    pub bounds: FoliagePassRecord,
    /// CPU wall time of the last `foliage_dynamics::update` run (wind through bounds), ms.
    pub update_cpu_ms: f32,
    /// CPU wall time of the last grass trample update, ms.
    pub trample_cpu_ms: f32,
}

impl FoliagePassProbe {
    /// Whether `pass` ran in the last frame whose foliage update finished.
    pub fn ran(&self, pass: &FoliagePassRecord) -> bool {
        pass.ran_in(self.completed)
    }

    /// The passes by name, in frame order.
    pub fn passes(&self) -> [(&'static str, FoliagePassRecord); 7] {
        [
            ("wind", self.wind),
            ("pushers", self.pushers),
            ("modal", self.modal),
            ("bones", self.bones),
            ("contact", self.contact),
            ("trample", self.trample),
            ("bounds", self.bounds),
        ]
    }
}

/// Advances the probe frame; runs in `First`, before every foliage pass of the update.
pub fn begin_foliage_probe_frame(mut probe: ResMut<FoliagePassProbe>) {
    probe.frame += 1;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_counts_frames_not_calls() {
        let mut r = FoliagePassRecord::default();
        assert!(!r.ran_in(0));
        r.record(3, 5, 2);
        r.record(3, 6, 1);
        assert_eq!((r.runs, r.items, r.changed), (1, 6, 1));
        assert!(r.ran_in(3));
        r.record(4, 0, 0);
        assert_eq!(r.runs, 2);
        assert!(!r.ran_in(3));
    }

    #[test]
    fn a_mid_frame_reader_sees_the_last_completed_frame() {
        let mut probe = FoliagePassProbe::default();
        assert!(!probe.ran(&probe.modal));
        probe.frame = 1;
        probe.modal.record(1, 4, 4);
        probe.completed = 1;
        assert!(probe.ran(&probe.modal));
        // The next frame began; its passes have not run yet.
        probe.frame = 2;
        assert!(probe.ran(&probe.modal));
        probe.completed = 2;
        assert!(
            !probe.ran(&probe.modal),
            "a pass that skipped the finished frame did not run"
        );
    }
}
