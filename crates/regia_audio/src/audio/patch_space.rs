// SPDX-License-Identifier: MPL-2.0
//! Fixed-step controls and airborne or own-hull playback for an attached patch.

use kira::effect::panning_control::PanningControlHandle;
use regia_ecs::prelude::Entity;

use super::{Audio, AudioEmitter, AudioError, AudioPatch, Buses, PatchPlayer, patch_layers};
use crate::{AudioPropagation, EmitterFrame, PathFrame, patch::LayerOutputs};

/// The path applied on the mixer side of every layer.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize)]
pub struct PatchHearing {
    /// True for a direct path such as the listener's own hull.
    pub direct: bool,
    /// Linear path gain; zero when the medium carries no sound.
    pub gain: f32,
    /// Stereo pan in −1..1.
    pub pan: f32,
    /// Doppler multiplier applied to layer pitch.
    pub doppler: f32,
    /// Effective air and cabin-wall low-pass cutoff, Hz.
    pub cutoff_hz: f32,
}

impl PatchHearing {
    fn from_path(direct: bool, path: Option<PathFrame>) -> Self {
        Self {
            direct,
            gain: path.map_or(0.0, |p| p.gain),
            pan: path.map_or(0.0, |p| p.pan),
            doppler: path.map_or(1.0, |p| p.pitch_ratio),
            cutoff_hz: path.map_or(20_000.0, |p| p.effective_cutoff_hz()),
        }
    }

    pub(super) fn apply(self, out: &mut LayerOutputs) {
        out.pitch *= self.doppler;
        out.cutoff_hz = Some(out.cutoff_hz.unwrap_or(20_000.0).min(self.cutoff_hz.into()));
    }
}

pub(super) struct AttachedPatch {
    pub(super) entity: Entity,
    frame: EmitterFrame,
    emitter: AudioEmitter,
    path: AudioPropagation,
    pub(super) hearing: PatchHearing,
}

pub(super) struct SpatialLayer {
    pub(super) panner: PanningControlHandle,
    pub(super) gain: f32,
    pub(super) pan: f32,
}

impl AttachedPatch {
    fn solve(&self, audio: &Audio, bus: &str) -> PatchHearing {
        let propagation = audio.solve_propagation(&self.frame, &self.emitter, &self.path, bus);
        PatchHearing::from_path(propagation.bypass, propagation.airborne)
    }
}

impl Audio {
    /// Starts a fixed-step spatial patch attached to a body. The source radiates into the air,
    /// or directly into the listener's own hull. `emitter` supplies distance and Doppler settings.
    /// Layer gains, filters, loop sets and triggers remain under patch control.
    ///
    /// # Errors
    /// Returns a patch declaration, bus or mixer error if its layers cannot start.
    pub fn spawn_attached_patch(
        &mut self,
        patch: AudioPatch,
        entity: Entity,
        frame: EmitterFrame,
        emitter: AudioEmitter,
    ) -> Result<u64, AudioError> {
        let mut space = AttachedPatch {
            entity,
            frame,
            emitter,
            path: AudioPropagation {
                vehicle: Some(entity),
                ..Default::default()
            },
            hearing: PatchHearing::from_path(false, None),
        };
        space.hearing = space.solve(self, patch.def.bus.as_deref().unwrap_or("Sfx"));
        self.spawn_patch_inner(patch, Some(space))
    }

    /// Advances an attached patch once per committed simulation tick. Unknown control names
    /// are ignored so a patch can use a subset. Bound and derived parameters keep their source.
    /// Returns false if the attached patch no longer exists.
    pub fn step_attached_patch(
        &mut self,
        id: u64,
        frame: EmitterFrame,
        controls: &[(&str, f32)],
        dt: f64,
    ) -> bool {
        let Ok(index) = self.patches.binary_search_by_key(&id, |p| p.id) else {
            return false;
        };
        let dt = self.world_step(dt);
        let live = !self.mixer_down();
        let Some(space) = self.patches[index].space.as_mut() else {
            return false;
        };
        space.frame = frame;
        self.refresh_hearing_at(index);
        let player = &mut self.patches[index];
        if live && dt.is_finite() && dt > 0.0 {
            for &(key, value) in controls {
                if let Some(param) = player.params.get_mut(key)
                    && param.def.binding.is_none()
                    && param.def.derivative.is_none()
                {
                    param.set_target(value);
                }
            }
            advance(player, &mut self.buses, dt);
        }
        true
    }

    /// Last target written to a reflected parameter, for models which accept bound inputs.
    pub fn patch_bound_target(&self, id: u64, name: &str) -> Option<f32> {
        let index = self.patches.binary_search_by_key(&id, |p| p.id).ok()?;
        let p = self.patches[index].params.get(name)?;
        p.def.binding.as_ref().map(|_| p.target)
    }

    pub(crate) fn attached_binding_sources(&self) -> impl Iterator<Item = (Entity, u64)> + '_ {
        self.patches.iter().filter_map(|p| {
            let space = p.space.as_ref()?;
            p.patch
                .def
                .parameters
                .iter()
                .any(|p| p.binding.is_some())
                .then_some((space.entity, p.id))
        })
    }

    pub(super) fn refresh_patch_hearing(&mut self) {
        for index in 0..self.patches.len() {
            self.refresh_hearing_at(index);
        }
    }

    fn refresh_hearing_at(&mut self, index: usize) {
        let player = &self.patches[index];
        if let Some(space) = &player.space {
            let hearing = space.solve(self, &player.bus);
            if let Some(space) = &mut self.patches[index].space {
                space.hearing = hearing;
            }
        }
    }
}

pub(super) fn advance(player: &mut PatchPlayer, buses: &mut Buses, dt: f64) {
    crate::patch_rate::advance(&mut player.rates, &player.patch.def, &mut player.params, dt);
    player.clock_secs += dt;
    let mut ctx = patch_layers::ShotContext {
        buses,
        bus: &player.bus,
        sounds: &player.patch.key_sounds,
        clock: player.clock_secs,
    };
    for (def, layer) in player.patch.def.layers.iter().zip(&mut player.layers) {
        if layer.shot.is_some() {
            let mut out = crate::patch::layer_outputs(def, &player.params);
            if let Some(space) = &player.space {
                space.hearing.apply(&mut out);
            }
            patch_layers::tick_one_shot(&mut ctx, def, layer, &player.params, &out);
        }
    }
}
