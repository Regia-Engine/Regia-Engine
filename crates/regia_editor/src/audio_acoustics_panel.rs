// SPDX-License-Identifier: MPL-2.0
//! The acoustics section of the audio mixer dock (`docs/specs/16-audio.md` § 3g, ADR-11235): the
//! tier, the per-feature switches and the per-frame budgets of the world's
//! `regia_audio::AudioAcoustics`, and a live readout (room estimate around player 0, occluded
//! emitters, queries spent). During play the section drives the play world's resource, otherwise the
//! edit world's. The agent surface is the same resource through `audio.acoustics_info` and
//! `audio.acoustics_set` (`book/agents/audio-acoustics.md`).
//!
//! Edits are queued by the UI and applied by [`pump`] (called from the mixer dock's pump), so a panel
//! drawn twice in one egui frame never applies an edit twice.

use regia_audio::acoustics::{AcousticsBudget, AcousticsFrameStats, AcousticsTier, AudioAcoustics};
use regia_ecs::prelude::*;

/// One change to the acoustics settings (every field optional).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AcousticsEdit {
    /// New tier (resets the budget to the tier's before the other fields apply).
    pub tier: Option<AcousticsTier>,
    /// Master switch.
    pub enabled: Option<bool>,
    /// Partial occlusion with diffraction.
    pub occlusion: Option<bool>,
    /// Geometry-derived room.
    pub room: Option<bool>,
    /// Line and area sources.
    pub extended: Option<bool>,
    /// Occlusion segment queries per frame.
    pub queries_per_frame: Option<usize>,
    /// Room probe rays per frame.
    pub room_rays_per_frame: Option<usize>,
}

/// Applies `edit` to `acoustics` (the same rules as `audio.acoustics_set`).
pub fn apply_edit(acoustics: &mut AudioAcoustics, edit: &AcousticsEdit) {
    if let Some(t) = edit.tier {
        acoustics.set_tier(t);
    }
    if let Some(v) = edit.enabled {
        acoustics.enabled = v;
    }
    if let Some(v) = edit.occlusion {
        acoustics.budget.occlusion_enabled = v;
    }
    if let Some(v) = edit.room {
        acoustics.budget.room_enabled = v;
    }
    if let Some(v) = edit.extended {
        acoustics.budget.extended_enabled = v;
    }
    if let Some(v) = edit.queries_per_frame {
        acoustics.budget.queries_per_frame = v.min(100_000);
    }
    if let Some(v) = edit.room_rays_per_frame {
        acoustics.budget.room.rays_per_frame = v.min(4096);
    }
}

/// What the section shows: a copy of the driven world's settings and last frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AcousticsReadout {
    /// The tier.
    pub tier: AcousticsTier,
    /// Master switch.
    pub enabled: bool,
    /// Whether a geometry is installed.
    pub geometry: bool,
    /// The budget in effect.
    pub budget: AcousticsBudget,
    /// Last frame's work.
    pub stats: AcousticsFrameStats,
    /// Room enclosure around player 0, 0..=1.
    pub enclosure: f32,
    /// Room mid-band RT60, seconds.
    pub rt60_s: f32,
}

impl AcousticsReadout {
    /// The readout of `acoustics`.
    pub fn of(acoustics: &AudioAcoustics) -> Self {
        let room = acoustics.room();
        Self {
            tier: acoustics.tier(),
            enabled: acoustics.enabled,
            geometry: acoustics.geometry().is_some(),
            budget: acoustics.budget,
            stats: acoustics.stats(),
            enclosure: room.enclosure,
            rt60_s: room.rt60_mid(),
        }
    }
}

/// The section's state in the edit world: queued edits and the last readout.
#[derive(Resource, Debug, Default)]
pub struct AcousticsPanelState {
    pending: Vec<AcousticsEdit>,
    readout: Option<AcousticsReadout>,
    /// The egui frame that last queued an edit: egui may run a panel twice per frame.
    last_edit_frame: Option<u64>,
}

impl AcousticsPanelState {
    /// Queues an edit for the next [`pump`].
    pub fn push(&mut self, edit: AcousticsEdit) {
        self.pending.push(edit);
    }

    /// The last readout (`None` when the driven world has no acoustics).
    pub fn readout(&self) -> Option<AcousticsReadout> {
        self.readout
    }
}

/// Applies the queued edits to the driven world (`play` during play, else `edit`) and reads it
/// back. Edits wait while the driven world has no `AudioAcoustics`.
pub fn pump(edit: &mut World, play: Option<&mut World>) {
    let Some(mut state) = edit.remove_resource::<AcousticsPanelState>() else {
        return;
    };
    let target = match play {
        Some(w) => w,
        None => &mut *edit,
    };
    match target.get_resource_mut::<AudioAcoustics>() {
        Some(mut acoustics) => {
            for e in state.pending.drain(..) {
                apply_edit(&mut acoustics, &e);
            }
            state.readout = Some(AcousticsReadout::of(&acoustics));
        }
        None => state.readout = None,
    }
    edit.insert_resource(state);
}

/// Draws the section (a collapsing header in the mixer dock).
pub fn acoustics_section(ui: &mut egui::Ui, world: &mut World) {
    if world.get_resource::<AcousticsPanelState>().is_none() {
        world.insert_resource(AcousticsPanelState::default());
    }
    let readout = world.resource::<AcousticsPanelState>().readout();
    let mut edit = AcousticsEdit::default();
    egui::CollapsingHeader::new(tr!("ed-audio-acoustics-panel-title", "Acoustics"))
        .id_salt("audio-acoustics-section")
        .show(ui, |ui| {
            let Some(r) = readout else {
                ui.weak(tr!(
                    "ed-audio-acoustics-panel-not-installed",
                    "No acoustics in this world (add regia_audio::AcousticsPlugin)."
                ));
                return;
            };
            ui.horizontal(|ui| {
                ui.label(tr!("ed-audio-acoustics-panel-tier", "Tier"));
                for t in AcousticsTier::ALL {
                    if ui.selectable_label(r.tier == t, t.name()).clicked() && r.tier != t {
                        edit.tier = Some(t);
                    }
                }
            });
            ui.horizontal(|ui| {
                let mut on = r.enabled;
                if ui
                    .checkbox(&mut on, tr!("ed-audio-acoustics-panel-enabled", "On"))
                    .changed()
                {
                    edit.enabled = Some(on);
                }
                let mut occ = r.budget.occlusion_enabled;
                if ui
                    .checkbox(&mut occ, tr!("ed-audio-acoustics-panel-occlusion", "Occlusion"))
                    .changed()
                {
                    edit.occlusion = Some(occ);
                }
                let mut room = r.budget.room_enabled;
                if ui
                    .checkbox(&mut room, tr!("ed-audio-acoustics-panel-room", "Room"))
                    .changed()
                {
                    edit.room = Some(room);
                }
                let mut ext = r.budget.extended_enabled;
                if ui
                    .checkbox(&mut ext, tr!("ed-audio-acoustics-panel-extended", "Line/area sources"))
                    .changed()
                {
                    edit.extended = Some(ext);
                }
            });
            let mut queries = r.budget.queries_per_frame as f32;
            let q = ui.add(
                egui::Slider::new(&mut queries, 0.0..=2048.0)
                    .text(tr!("ed-audio-acoustics-panel-queries", "Occlusion queries / frame")),
            );
            if q.changed() {
                edit.queries_per_frame = Some(queries.round() as usize);
            }
            let mut rays = r.budget.room.rays_per_frame as f32;
            let rr = ui.add(
                egui::Slider::new(&mut rays, 0.0..=256.0)
                    .text(tr!("ed-audio-acoustics-panel-room-rays", "Room rays / frame")),
            );
            if rr.changed() {
                edit.room_rays_per_frame = Some(rays.round() as usize);
            }
            ui.label(tr!(
                "ed-audio-acoustics-panel-readout",
                "Room: enclosure { $enclosure }, RT60 { $rt60 } s · occluded { $occluded } ({ $blocked } blocked) · queries { $queries } · geometry { $geometry }",
                enclosure = format!("{:.2}", r.enclosure),
                rt60 = format!("{:.2}", r.rt60_s),
                occluded = r.stats.occluded_emitters,
                blocked = r.stats.blocked_emitters,
                queries = r.stats.occlusion_queries,
                geometry = r.geometry
            ));
        });
    let frame = ui.ctx().cumulative_frame_nr();
    let mut state = world.resource_mut::<AcousticsPanelState>();
    if edit != AcousticsEdit::default() && state.last_edit_frame != Some(frame) {
        state.last_edit_frame = Some(frame);
        state.push(edit);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_apply_to_the_driven_world_through_the_pump() {
        let mut edit_world = World::new();
        let mut play_world = World::new();
        play_world.insert_resource(AudioAcoustics::new(AcousticsTier::Desktop));
        edit_world.insert_resource(AcousticsPanelState::default());
        edit_world
            .resource_mut::<AcousticsPanelState>()
            .push(AcousticsEdit {
                tier: Some(AcousticsTier::Phone),
                room: Some(false),
                queries_per_frame: Some(40),
                ..AcousticsEdit::default()
            });
        pump(&mut edit_world, Some(&mut play_world));
        let a = play_world.resource::<AudioAcoustics>();
        assert_eq!(a.tier(), AcousticsTier::Phone);
        assert!(!a.budget.room_enabled);
        assert_eq!(a.budget.queries_per_frame, 40);
        let r = edit_world
            .resource::<AcousticsPanelState>()
            .readout()
            .expect("readout");
        assert_eq!(r.tier, AcousticsTier::Phone);
        // Without acoustics in the driven world the readout clears and edits wait.
        edit_world
            .resource_mut::<AcousticsPanelState>()
            .push(AcousticsEdit {
                enabled: Some(false),
                ..AcousticsEdit::default()
            });
        pump(&mut edit_world, None);
        assert!(edit_world.resource::<AcousticsPanelState>().readout().is_none());
        pump(&mut edit_world, Some(&mut play_world));
        assert!(!play_world.resource::<AudioAcoustics>().enabled);
    }

    #[test]
    fn budgets_are_clamped() {
        let mut a = AudioAcoustics::new(AcousticsTier::Desktop);
        apply_edit(
            &mut a,
            &AcousticsEdit {
                queries_per_frame: Some(usize::MAX),
                room_rays_per_frame: Some(usize::MAX),
                ..AcousticsEdit::default()
            },
        );
        assert_eq!(a.budget.queries_per_frame, 100_000);
        assert_eq!(a.budget.room.rays_per_frame, 4096);
    }
}
