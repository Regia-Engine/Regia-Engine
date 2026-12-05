// SPDX-License-Identifier: MPL-2.0
//! The DSP graph runtime's view of the mixer (`crate::dsp`, spec 130 § 6, ADR-10768): the public
//! `Audio::dsp_*` methods and the narrow reads and tween writes the modulation evaluator makes.
//! Every write goes through a handle the mixer already has (bus volume, bus filter cutoffs, send
//! level, patch parameter target); nothing here changes how the mixer composes its own levels.

use std::path::PathBuf;

use super::Audio;
use crate::bus::BusEffect;
use crate::dsp::{DSP_WRITE_FADE, DspLoad, DspRuntime, DspSetError, DspState};
use crate::dsp_graph::{AudioGraphDef, DspGraphTargets, MeterFigure};

/// A bus level as the mixer last applied it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct DspBusLevel {
    /// The fader/snapshot level after the blend and ducking, dB.
    pub(crate) db: f32,
    /// The bus is muted (host or snapshot mute).
    pub(crate) muted: bool,
    /// Mixer write revision, independent of whether the numerical base changed.
    pub(crate) revision: u64,
}

impl Audio {
    /// Sets the value of the `game_param` modulator `name` (spec 130 § 2.3): a modulator of that
    /// name whose kind is `game_param`, or the game parameter a `game_param` modulator reads.
    /// A modulator name takes precedence over a parameter-name alias; it selects only that
    /// modulator's parameter. The value is used from the next evaluation tick.
    ///
    /// # Errors
    ///
    /// [`DspSetError::UnknownModulator`] when no loaded document has such a modulator;
    /// [`DspSetError::BadValue`] when `value` is not finite.
    pub fn dsp_set(&mut self, name: &str, value: f32) -> Result<(), DspSetError> {
        self.dsp.set_game_param(name, value)
    }

    /// The DSP graph runtime's state: every modulator's value, every target's base, sum and
    /// written value, the counters and the load outcome (`audio.dsp_state`).
    #[must_use]
    pub fn dsp_state(&self) -> DspState {
        self.dsp.state(self.bus_rebuild_count)
    }

    /// Sets the file [`Audio::dsp_reload`] reads (`config/audio_graph.ron` under the project root;
    /// [`crate::dsp::DspGraphPlugin`] sets it). `None` turns file loading off.
    pub fn dsp_set_path(&mut self, path: Option<PathBuf>) {
        self.dsp.set_path(path);
    }

    /// Reads the DSP graph file again (hot reload): a missing file turns the graph off silently;
    /// an unreadable or invalid one turns it off with one warning naming the reason (ADR-5699
    /// pattern). Targets the new document no longer modulates go back to their base; targets it
    /// still modulates take its values on the next `DspSync`, with no gap. Modulator time is game
    /// time and carries over, so reloading an unchanged file is seamless.
    pub fn dsp_reload(&mut self) -> DspLoad {
        let mut dsp = std::mem::take(&mut self.dsp);
        let targets = DspGraphTargets::from_bus_layout(&self.bus_layout);
        let read = match dsp.path() {
            None => Ok(None),
            Some(path) => crate::dsp::read_document(path, &targets),
        };
        let load = match read {
            Ok(Some(def)) => {
                dsp.install(self, &def);
                load_of(&dsp)
            }
            Ok(None) => {
                dsp.uninstall(self);
                DspLoad::NoFile
            }
            Err(off) => {
                dsp.uninstall(self);
                off
            }
        };
        dsp.note_load(load.clone());
        self.dsp = dsp;
        load
    }

    /// Installs `def` as the running DSP graph without a file (tools, tests, the editor's play
    /// world). The document is validated first, and its bus and send targets must exist in the
    /// live bus tree.
    ///
    /// # Errors
    ///
    /// The graph-off outcome ([`DspLoad::Off`]) with the first issue's code; the current graph
    /// keeps running.
    pub fn dsp_install(&mut self, def: &AudioGraphDef) -> Result<DspLoad, DspLoad> {
        let issues = def.validate();
        if let Some(first) = issues.first() {
            return Err(DspLoad::Off {
                code: first.code.to_string(),
                message: issues
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("; "),
            });
        }
        let targets = DspGraphTargets::from_bus_layout(&self.bus_layout);
        let def = crate::dsp::check_targets(def, &targets)?;
        let mut dsp = std::mem::take(&mut self.dsp);
        dsp.install(self, &def);
        let load = load_of(&dsp);
        dsp.note_load(load.clone());
        self.dsp = dsp;
        Ok(load)
    }

    /// Turns the DSP graph off: every target it wrote goes back to its base.
    pub fn dsp_clear(&mut self) {
        let mut dsp = std::mem::take(&mut self.dsp);
        dsp.uninstall(self);
        dsp.note_load(DspLoad::NoFile);
        self.dsp = dsp;
    }

    /// Whether a DSP graph is loaded and runs.
    #[must_use]
    pub fn dsp_loaded(&self) -> bool {
        self.dsp.is_loaded()
    }

    /// The `DspSync` step ([`crate::dsp::dsp_sync`] calls it after the `AudioSync` tick): advances
    /// the modulators by `dt` seconds of game time, evaluates at most `tick_hz` times per second
    /// and writes the tweens. Returns at once without a loaded document. Tests call it with a
    /// fixed step after [`Audio::tick`].
    pub fn dsp_step(&mut self, dt: f64) {
        if !self.dsp.is_loaded() {
            return;
        }
        let mut dsp = std::mem::take(&mut self.dsp);
        dsp.step(self, dt);
        self.dsp = dsp;
    }

    /// Sets the running DSP graph runtime aside and leaves a fresh one in its place: no document,
    /// game time 0, no game parameters, zero counters, no file path. Nothing is written to the
    /// mixer. The offline audition (`editor.dsp_audition`, spec 130 § 7) installs its graph on
    /// the fresh runtime, so the same request renders the same samples whatever the host ran
    /// before, and hands the old runtime back with [`Audio::dsp_restore`].
    pub fn dsp_set_aside(&mut self) -> DspRuntime {
        std::mem::take(&mut self.dsp)
    }

    /// Puts back a runtime [`Audio::dsp_set_aside`] returned, dropping the one running now
    /// without restoring its targets (the caller rebuilt the bus tracks since: a mixdown ended).
    /// The restored document evaluates and writes every target at the next
    /// [`Audio::dsp_step`], whatever its tick cap, so the rebuilt tracks carry its values again.
    pub fn dsp_restore(&mut self, mut runtime: DspRuntime) {
        runtime.force_next_eval();
        self.dsp = runtime;
    }

    // ---------------------------------------------------------- the evaluator's mixer view

    pub(crate) fn dsp_bus_exists(&self, bus: &str) -> bool {
        self.buses.contains(bus)
    }

    /// The level the mixer last applied to `bus` (its blend plus ducking), and its mute.
    pub(crate) fn dsp_bus_level(&self, bus: &str) -> Option<DspBusLevel> {
        if !self.buses.contains(bus) {
            return None;
        }
        let blend = self.bus_mix.get(bus)?;
        let muted = self.muted_now(bus);
        let db = if blend.last_applied_db.is_nan() {
            blend.current_db
        } else {
            blend.last_applied_db
        };
        Some(DspBusLevel {
            db,
            muted,
            revision: blend.volume_revision,
        })
    }

    pub(crate) fn dsp_write_bus_volume(&mut self, bus: &str, db: f32) -> bool {
        self.buses.set_volume(bus, db, DSP_WRITE_FADE).is_some()
    }

    /// The cutoff a `bus_filter_cutoff` target starts from: the active snapshot's cutoff for the
    /// bus, else the first low- or high-pass the layout authored on it. `None` when the bus has
    /// no such filter.
    pub(crate) fn dsp_filter_base(&self, bus: &str) -> Option<f32> {
        let def = self.bus_layout.buses.iter().find(|b| b.name == bus)?;
        let authored = def.effects.iter().find_map(|effect| match effect {
            BusEffect::LowPass { cutoff_hz, .. } | BusEffect::HighPass { cutoff_hz, .. } => Some(*cutoff_hz),
            _ => None,
        })?;
        Some(
            self.snapshots
                .target_filter_cutoff(bus)
                .map_or(authored, |hz| hz as f32),
        )
    }

    pub(crate) fn dsp_write_filter(&mut self, bus: &str, hz: f32) -> bool {
        self.buses.set_filter_cutoffs(bus, f64::from(hz), DSP_WRITE_FADE) > 0
    }

    /// The level of `bus`'s send into `send`: the active snapshot's, else the layout's. `None`
    /// when the layout has no such route.
    pub(crate) fn dsp_send_base(&self, bus: &str, send: &str) -> Option<f32> {
        let layout_db = self
            .bus_layout
            .buses
            .iter()
            .find(|b| b.name == bus)?
            .sends
            .iter()
            .find(|s| s.bus == send)?
            .volume_db;
        Some(self.snapshots.target_send(bus, send).unwrap_or(layout_db))
    }

    pub(crate) fn dsp_write_send(&mut self, bus: &str, send: &str, db: f32) -> bool {
        self.buses
            .set_send_volume(bus, send, db, DSP_WRITE_FADE)
            .is_some()
    }

    /// The figure of `bus`'s meter, floored (silence reads as the meter floor).
    pub(crate) fn dsp_meter(&self, bus: &str, figure: MeterFigure) -> Option<f32> {
        let reading = self.buses.meter(bus)?.read().floored();
        Some(match figure {
            MeterFigure::PeakDb => reading.peak_db,
            MeterFigure::RmsDb => reading.rms_db,
        })
    }

    /// The smoothed value of `parameter` on the first spawned patch named `patch`.
    pub(crate) fn dsp_patch_value(&self, patch: &str, parameter: &str) -> Option<f32> {
        self.patches
            .iter()
            .filter(|p| patch_matches(&p.patch.def.name, patch))
            .find_map(|p| p.params.get(parameter).map(|v| v.value))
    }

    /// Calls `f(id, current target, min, max)` for `parameter` of every spawned patch named
    /// `patch`; a returned value becomes that parameter's target (clamped and slewed by the
    /// patch's own smoothing).
    pub(crate) fn dsp_patch_targets(
        &mut self,
        patch: &str,
        parameter: &str,
        mut f: impl FnMut(u64, f32, f32, f32) -> Option<f32>,
    ) {
        for player in self
            .patches
            .iter_mut()
            .filter(|p| patch_matches(&p.patch.def.name, patch))
        {
            if let Some(param) = player.params.get_mut(parameter)
                && let Some(value) = f(player.id, param.target, param.def.min, param.def.max)
            {
                param.set_target(value);
            }
        }
    }
}

/// A patch target names the patch by its asset name (`audio/rover`) or its declared name
/// (`rover`); a spawned patch knows its declared name.
fn patch_matches(declared: &str, wanted: &str) -> bool {
    declared == wanted || wanted.rsplit('/').next().is_some_and(|tail| tail == declared)
}

fn load_of(dsp: &crate::dsp::DspRuntime) -> DspLoad {
    match dsp.sizes() {
        Some((modulators, modulations)) => DspLoad::Loaded {
            modulators,
            modulations,
        },
        None => DspLoad::NoFile,
    }
}
