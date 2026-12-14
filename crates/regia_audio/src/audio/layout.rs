// SPDX-License-Identifier: MPL-2.0
//! Replacing the bus layout of a live [`Audio`] and the parts of snapshots beyond bus volumes
//! (mutes, send levels, the authored blend time; `audio-buses` v1, ADR-8105 (g), ADR-8354).

use std::time::Duration;

use super::{Audio, BusBlend};
use crate::bus::BusLayout;
use crate::error::AudioError;

impl Audio {
    /// Replaces the bus layout (the editor mixer's chain, send and snapshot edits). The layout's
    /// snapshots replace those from the previous layout; a snapshot the current layout defines
    /// and `layout` does not is unregistered and leaves the snapshot stack (KI-AU-019).
    /// Snapshots registered by host code outside that layout are retained. When `layout` builds the same
    /// tracks as the current one ([`BusLayout::same_tracks`]: only bus levels, mutes, send levels
    /// or snapshots differ), the new send levels apply live with no rebuild. Otherwise the bus
    /// tracks are rebuilt (ADR-10275): plain voices (one-shots, announcer lines, persistent loops)
    /// play on from their position on the new tracks after a 30 ms fade-in, with their ids;
    /// spawned patches rebuild their layers at their parameter values; emitters restart on their
    /// next sync; media and voice-chat feeds re-attach on the next frame
    /// ([`Audio::bus_rebuild_count`]); every bus keeps its host volume, mute and snapshot blend,
    /// and a bus the new layout adds starts at its layout volume; the music track restarts from its
    /// start on a fresh clock. Still ended by a rebuild: a voice on a filtered cue's own low-pass
    /// track and a voice on a bus the new layout removes.
    ///
    /// # Errors
    ///
    /// [`AudioError::Invalid`] when `layout` fails [`BusLayout::validate`] or a render-out
    /// mixdown is running (its offline mixer holds the bus tree); the current layout stays.
    pub fn set_bus_layout(&mut self, mut layout: BusLayout) -> Result<(), AudioError> {
        let _span = tracing::debug_span!(target: "regia_audio", "set_bus_layout").entered();
        layout.validate().map_err(AudioError::Invalid)?;
        if self.mixdown.is_some() {
            return Err(AudioError::Invalid(
                "a render-out mixdown is running; change the bus layout after it ends".into(),
            ));
        }
        layout.version = crate::bus::AUDIO_BUSES_FORMAT_VERSION;
        let rebuild = !self.bus_layout.same_tracks(&layout);
        let old = std::mem::replace(&mut self.bus_layout, layout);
        if !self.suspended && rebuild {
            self.retire_voices_for_rebuild();
            let conv = self.convolution_context(self.output_sample_rate);
            match self.backend.build_buses(&self.bus_layout, &conv) {
                Ok(buses) => self.buses = buses,
                Err(error) => {
                    tracing::error!(target: "regia_audio", "bus rebuild failed: {error}");
                    // Keep the tracks that still exist; the old layout describes them and the
                    // old snapshot registry stays untouched.
                    self.bus_layout = old;
                    self.sync_bus_mix(&BusLayout::default());
                    // The kept voices play on where they were.
                    self.restart_persistent_voices();
                    return Err(error);
                }
            }
            self.bus_rebuild_count += 1;
        }
        // KI-AU-019 (ADR-11459): a snapshot the old layout defined and the new one deletes is
        // forgotten and leaves the stack, so it stops driving the new layout's buses. Snapshots
        // the host registered outside the layout stay (ADR-11865). A failed backend rebuild
        // returns above with the old snapshot registry untouched.
        let previous_snapshot = self.snapshots.active_snapshot().cloned();
        let snapshots = self
            .snapshots
            .with_layout_snapshots(&old.snapshots, &self.bus_layout.snapshots);
        let dropped_active = self.snapshots.active() != snapshots.active();
        let filters_changed = self.bus_layout.buses.iter().any(|bus| {
            self.snapshots.target_filter_cutoff(&bus.name) != snapshots.target_filter_cutoff(&bus.name)
        });
        self.snapshots = snapshots;
        let snapshot_changed = previous_snapshot.as_ref() != self.snapshots.active_snapshot();
        self.sync_bus_mix(&old);
        if snapshot_changed {
            self.retarget_blends(Duration::ZERO);
        }
        if self.suspended {
            // `resume_output` builds the new tree.
            return Ok(());
        }
        if rebuild {
            self.reapply_bus_state();
            self.reset_emitters_after_rebuild();
            // Voices on a bus the new layout removed have nowhere to play.
            let removed: Vec<crate::SoundInstanceId> = self
                .voices
                .entries
                .iter()
                .filter(|e| !self.buses.contains(&e.bus))
                .map(|e| e.id)
                .collect();
            for id in removed {
                self.stop_voice(id, Duration::ZERO);
            }
            self.restart_persistent_voices();
        } else {
            self.buses.set_layout_levels(&self.bus_layout);
        }
        if filters_changed || dropped_active || snapshot_changed {
            self.retarget_filters(Duration::ZERO);
        }
        self.retarget_sends(Duration::ZERO);
        Ok(())
    }

    /// Keeps one blend per bus of the current layout after a layout change: buses that stay keep
    /// their blend and host volume (a changed layout volume moves the host volume with it when
    /// the host never set one of its own), new buses start at their layout volume and mute,
    /// removed buses are forgotten.
    fn sync_bus_mix(&mut self, old: &BusLayout) {
        let names: Vec<String> = self.bus_layout.buses.iter().map(|b| b.name.clone()).collect();
        self.bus_mix.retain(|name, _| names.contains(name));
        self.user_base_db.retain(|name, _| names.contains(name));
        for def in &self.bus_layout.buses {
            let old_db = old.buses.iter().find(|b| b.name == def.name).map(|b| b.volume_db);
            match self.bus_mix.get_mut(&def.name) {
                Some(blend) => {
                    let base = self.user_base_db.entry(def.name.clone()).or_insert(def.volume_db);
                    if old_db.is_some_and(|db| db == *base) && *base != def.volume_db {
                        *base = def.volume_db;
                    }
                    let target = self.snapshots.target_volume_db(&def.name, *base);
                    if blend.target_db != target {
                        blend.target_db = target;
                        blend.rate_db_per_sec = f32::INFINITY;
                    }
                }
                None => {
                    self.user_base_db.insert(def.name.clone(), def.volume_db);
                    self.bus_mix.insert(
                        def.name.clone(),
                        BusBlend {
                            current_db: def.volume_db,
                            target_db: self.snapshots.target_volume_db(&def.name, def.volume_db),
                            rate_db_per_sec: f32::INFINITY,
                            last_applied_db: f32::NAN,
                            volume_revision: 0,
                            muted: def.mute,
                        },
                    );
                }
            }
        }
    }

    /// Pushes the registered snapshot `name` with its authored blend time
    /// ([`crate::AudioSnapshot::blend_secs`]): bus volumes blend over it, send levels and filter
    /// cutoffs tween over it, mutes apply at once.
    ///
    /// # Errors
    ///
    /// [`AudioError::UnknownSnapshot`] when no snapshot of that name is registered.
    pub fn apply_snapshot(&mut self, name: &str) -> Result<(), AudioError> {
        let secs = self
            .snapshots
            .get(name)
            .map(|s| s.blend_secs)
            .ok_or_else(|| AudioError::UnknownSnapshot(name.into()))?;
        self.push_snapshot(name, crate::bus::safe_duration(secs))
    }

    /// The registered snapshot `name`.
    pub fn snapshot(&self, name: &str) -> Option<&crate::AudioSnapshot> {
        self.snapshots.get(name)
    }

    /// Whether `bus` is silenced now: the active snapshot's mute override, else the host mute.
    pub(super) fn muted_now(&self, bus: &str) -> bool {
        self.snapshots
            .target_mute(bus)
            .unwrap_or_else(|| self.bus_mix.get(bus).is_some_and(|b| b.muted))
    }

    /// Points every send of the layout at the active snapshot's level, or at the layout's level
    /// when the snapshot does not set it, tweened over `fade`.
    pub(super) fn retarget_sends(&mut self, fade: Duration) {
        let routes: Vec<(String, String, f32)> = self
            .bus_layout
            .buses
            .iter()
            .flat_map(|b| {
                b.sends
                    .iter()
                    .map(|s| (b.name.clone(), s.bus.clone(), s.volume_db))
            })
            .collect();
        for (bus, send, layout_db) in routes {
            let db = self.snapshots.target_send(&bus, &send).unwrap_or(layout_db);
            self.buses.set_send_volume(&bus, &send, db, fade);
        }
    }
}
