// SPDX-License-Identifier: MPL-2.0
//! Waveforms in the timeline's audio sections.
//!
//! A sound is decoded once, mixed down to mono, and reduced to minimum/maximum pairs per block
//! of [`BLOCK`] frames, with coarser levels that each merge two blocks of the level below (a
//! min/max pyramid). A column of the timeline covers some span of sound time; it reads the
//! level whose block is the largest not wider than that span, so a column costs a couple of
//! block reads at any zoom and the drawing scales with zoom without decoding again.
//!
//! The cache ([`WaveCache`]) is keyed by the section's sound name. A sound missing from it is
//! queued while drawing; after the rows are drawn the frame finds the oldest queued sound (an
//! asset handle or a file path) and a worker thread reads and reduces it, one sound at a time,
//! so the frame never decodes audio. A sound that cannot be found or decoded is remembered as
//! unavailable and draws nothing.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError, mpsc};

use regia_ecs::prelude::*;
use regia_framework::sequencer::{AudioSection, Channel, Track};

use super::TimeView;

/// Frames per block of the finest level.
pub const BLOCK: usize = 64;
/// The most sounds the cache keeps; past it the cache starts over.
pub const MAX_SOUNDS: usize = 64;

/// A sound's min/max pyramid.
#[derive(Clone, Debug, PartialEq)]
pub struct WavePeaks {
    /// Sample rate, Hz.
    pub sample_rate: u32,
    /// Frames of the mono mixdown.
    pub frames: usize,
    /// `levels[k][i]` is the minimum and maximum of frames `i * BLOCK << k` up to the next block.
    levels: Vec<Vec<(f32, f32)>>,
}

impl WavePeaks {
    /// The pyramid of a mono signal.
    #[must_use]
    pub fn from_mono(samples: &[f32], sample_rate: u32) -> Self {
        let base: Vec<(f32, f32)> = samples
            .chunks(BLOCK)
            .map(|block| {
                block.iter().fold((f32::MAX, f32::MIN), |(lo, hi), s| {
                    let s = if s.is_finite() { s.clamp(-1.0, 1.0) } else { 0.0 };
                    (lo.min(s), hi.max(s))
                })
            })
            .collect();
        let mut levels = vec![base];
        while let Some(last) = levels.last()
            && last.len() > 1
        {
            let next = last
                .chunks(2)
                .map(|pair| {
                    pair.iter()
                        .fold((f32::MAX, f32::MIN), |(lo, hi), (a, b)| (lo.min(*a), hi.max(*b)))
                })
                .collect();
            levels.push(next);
        }
        Self {
            sample_rate: sample_rate.max(1),
            frames: samples.len(),
            levels,
        }
    }

    /// The pyramid of interleaved samples with `channels` channels (mixed down to mono).
    #[must_use]
    pub fn from_interleaved(samples: &[f32], channels: usize, sample_rate: u32) -> Self {
        let channels = channels.max(1);
        let mono: Vec<f32> = samples
            .chunks_exact(channels)
            .map(|frame| frame.iter().sum::<f32>() / channels as f32)
            .collect();
        Self::from_mono(&mono, sample_rate)
    }

    /// Length, seconds.
    #[must_use]
    pub fn duration(&self) -> f64 {
        self.frames as f64 / f64::from(self.sample_rate)
    }

    /// The levels of the pyramid.
    #[must_use]
    pub fn level_count(&self) -> usize {
        self.levels.len()
    }

    /// The minimum and maximum of the sound between `from` and `to` seconds, `None` outside the
    /// sound. Reads the coarsest level whose block fits in the span.
    #[must_use]
    pub fn range(&self, from: f64, to: f64) -> Option<(f32, f32)> {
        let rate = f64::from(self.sample_rate);
        let (from, to) = (from.max(0.0) * rate, to.min(self.duration()) * rate);
        if self.frames == 0 || from.is_nan() || to.is_nan() || to <= from {
            return None;
        }
        let span = (to - from) / BLOCK as f64;
        let level = if span < 2.0 {
            0
        } else {
            (span.log2().floor() as usize).min(self.levels.len() - 1)
        };
        let blocks = &self.levels[level];
        let block = (BLOCK << level) as f64;
        let first = ((from / block).floor() as usize).min(blocks.len() - 1);
        let last = ((to / block).ceil() as usize).clamp(first + 1, blocks.len());
        Some(
            blocks[first..last]
                .iter()
                .fold((f32::MAX, f32::MIN), |(lo, hi), (a, b)| (lo.min(*a), hi.max(*b))),
        )
    }
}

/// One drawn column of a section's waveform: its screen x and the sound's minimum and maximum
/// there, in `[-1, 1]`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Column {
    /// Left edge, screen points.
    pub x: f32,
    /// Minimum sample.
    pub min: f32,
    /// Maximum sample.
    pub max: f32,
}

/// The columns of `section`'s waveform between screen x `clip.0` and `clip.1`, one per
/// `step` points: sequence time maps to sound time through the section's offset and time
/// scale. Columns past the end of the sound are left out.
#[must_use]
pub fn section_columns(
    peaks: &WavePeaks,
    section: &AudioSection,
    view: &TimeView,
    left: f32,
    clip: (f32, f32),
    step: f32,
) -> Vec<Column> {
    let step = step.max(0.25);
    let x0 = view.x(left, section.start).max(clip.0).max(left);
    let x1 = view.x(left, section.end).min(clip.1);
    if x0.is_nan() || x1.is_nan() || x1 <= x0 {
        return Vec::new();
    }
    let scale = if section.time_scale.is_finite() && section.time_scale > 0.0 {
        f64::from(section.time_scale)
    } else {
        1.0
    };
    let sound_time = |x: f32| {
        let t = f64::from(view.time(left, x));
        f64::from(section.offset) + (t - f64::from(section.start)) * scale
    };
    let count = ((x1 - x0) / step).ceil() as usize;
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let x = x0 + i as f32 * step;
        let next = (x + step).min(x1);
        if let Some((min, max)) = peaks.range(sound_time(x), sound_time(next)) {
            out.push(Column { x, min, max });
        }
    }
    out
}

/// A decode running on a worker thread.
#[derive(Debug)]
struct Pending {
    sound: String,
    /// In a mutex only so the cache is `Sync` (a resource); the cache reads it through `&mut`.
    reply: Mutex<mpsc::Receiver<Option<WavePeaks>>>,
}

impl Pending {
    fn reply(&mut self) -> &mut mpsc::Receiver<Option<WavePeaks>> {
        self.reply.get_mut().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The decoded waveforms, by sound name (panel state, never saved).
#[derive(Debug, Default)]
pub struct WaveCache {
    sounds: BTreeMap<String, Option<Arc<WavePeaks>>>,
    queued: Vec<String>,
    pending: Option<Pending>,
    /// Sounds decoded so far (tests read it to check a sound decodes once).
    pub decodes: u64,
}

impl WaveCache {
    /// The waveform of `sound` when it is decoded; queues it for decoding when it is not
    /// known yet. `None` also for a sound that could not be decoded.
    pub fn get_or_queue(&mut self, sound: &str) -> Option<Arc<WavePeaks>> {
        match self.sounds.get(sound) {
            Some(peaks) => peaks.clone(),
            None => {
                let running = self.pending.as_ref().is_some_and(|p| p.sound == sound);
                if !running && !self.queued.iter().any(|q| q == sound) {
                    self.queued.push(sound.to_string());
                }
                None
            }
        }
    }

    /// `true` when `sound` was looked up (decoded or found unavailable).
    #[must_use]
    pub fn contains(&self, sound: &str) -> bool {
        self.sounds.contains_key(sound)
    }

    /// Sounds waiting to be decoded, the one on the worker included.
    #[must_use]
    pub fn queued(&self) -> usize {
        self.queued.len() + usize::from(self.pending.is_some())
    }

    /// Advances the decoding by one step without blocking: takes the worker's result when it is
    /// ready, else starts the oldest queued sound on a worker thread (the frame only finds the
    /// sound; reading and reducing it happen off the frame). `true` while a sound is still
    /// queued or decoding, and also for the call that stores a result. The rows of that frame
    /// already drew while the sound was pending, so the caller asks for one more frame to paint
    /// the peaks. The call after that, with an empty queue, returns `false`.
    pub fn decode_next(&mut self, world: &World) -> bool {
        if let Some(pending) = &mut self.pending {
            // Storing ends this sound. The rows already skipped it, so one more frame draws it
            // even when nothing else is queued.
            let received = pending.reply().try_recv();
            return match received {
                Ok(peaks) => {
                    self.finish(peaks);
                    true
                }
                Err(mpsc::TryRecvError::Empty) => true,
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.finish(None);
                    true
                }
            };
        }
        if self.queued.is_empty() {
            return false;
        }
        let sound = self.queued.remove(0);
        let Some(source) = find(world, &sound) else {
            self.store(&sound, None);
            return !self.queued.is_empty();
        };
        let (send, reply) = mpsc::channel();
        let name = sound.clone();
        let spawned = std::thread::Builder::new()
            .name("seq-waveform".into())
            .spawn(move || {
                // The receiver may be gone when the cache was dropped: nothing to deliver to.
                let _ = send.send(source.peaks(&name));
            });
        match spawned {
            Ok(_) => {
                self.pending = Some(Pending {
                    sound,
                    reply: Mutex::new(reply),
                });
            }
            Err(error) => {
                tracing::debug!(target: "regia_editor", "sequence waveform: no worker thread: {error}");
                self.store(&sound, None);
            }
        }
        true
    }

    /// Blocks until the decode on the worker (if any) is done and stores its result; `true`
    /// when one finished. Hosts and tests use it where the frame loop does not run.
    pub fn wait_pending(&mut self) -> bool {
        let Some(pending) = &mut self.pending else {
            return false;
        };
        let peaks = pending.reply().recv().ok().flatten();
        self.finish(peaks);
        true
    }

    /// Stores the worker's result for the pending sound.
    fn finish(&mut self, peaks: Option<WavePeaks>) {
        if let Some(pending) = self.pending.take() {
            self.store(&pending.sound, peaks);
        }
    }

    /// Records the result of one lookup of `sound`.
    fn store(&mut self, sound: &str, peaks: Option<WavePeaks>) {
        if self.sounds.len() >= MAX_SOUNDS {
            self.sounds.clear();
        }
        self.decodes += 1;
        self.queued.retain(|q| q != sound);
        self.sounds.insert(sound.to_string(), peaks.map(Arc::new));
    }

    /// Decodes `sound` now, on the calling thread, unless it is cached; its waveform, `None`
    /// when it cannot be found or decoded. For callers outside the frame loop (the agent
    /// method); the timeline itself decodes on a worker through [`WaveCache::decode_next`].
    pub fn load(&mut self, world: &World, sound: &str) -> Option<Arc<WavePeaks>> {
        if let Some(peaks) = self.sounds.get(sound) {
            return peaks.clone();
        }
        let _span = tracing::info_span!(target: "regia_editor", "seq_waveform_decode").entered();
        let peaks = find(world, sound).and_then(|source| source.peaks(sound));
        self.store(sound, peaks);
        self.sounds.get(sound).cloned().flatten()
    }

    /// Puts decoded peaks in the cache under `sound` (hosts that decode elsewhere, and tests).
    pub fn insert(&mut self, sound: &str, peaks: WavePeaks) {
        if self.sounds.len() >= MAX_SOUNDS {
            self.sounds.clear();
        }
        self.queued.retain(|q| q != sound);
        self.sounds.insert(sound.to_string(), Some(Arc::new(peaks)));
    }

    /// Installs a worker reply that is already waiting, so a test can run the frame that stores
    /// it without starting a thread. The next [`WaveCache::decode_next`] takes this reply.
    #[cfg(test)]
    pub fn plant_ready_reply(&mut self, sound: &str, peaks: Option<WavePeaks>) {
        let (send, reply) = mpsc::channel();
        let _ = send.send(peaks);
        self.pending = Some(Pending {
            sound: sound.to_string(),
            reply: Mutex::new(reply),
        });
    }
}

/// Where a sound's samples come from: a loaded asset (static PCM is shared, not copied) or a
/// project file still to be read.
enum SoundSource {
    Asset(regia_audio::SoundAsset),
    File(std::path::PathBuf),
}

/// The sound `name`: the edit world's `SoundAssets`, else the project file of that name (as the
/// sequence preview finds it). Cheap: no file is read.
fn find(world: &World, name: &str) -> Option<SoundSource> {
    if let Some(asset) = world
        .get_resource::<regia_audio::SoundAssets>()
        .and_then(|s| s.by_name(name))
    {
        return Some(SoundSource::Asset(asset.clone()));
    }
    let file = crate::seq_curve_panel::project_root(world)?.join(name);
    file.is_file().then_some(SoundSource::File(file))
}

impl SoundSource {
    /// Reads, mixes to mono and reduces the sound; `None` when it does not decode.
    fn peaks(self, name: &str) -> Option<WavePeaks> {
        let asset = match self {
            SoundSource::Asset(asset) => asset,
            SoundSource::File(file) => match regia_audio::SoundAsset::from_file_static(&file) {
                Ok(asset) => asset,
                Err(error) => {
                    tracing::debug!(target: "regia_editor", "sequence waveform: sound {name}: {error}");
                    return None;
                }
            },
        };
        let rate = asset.sample_rate();
        match regia_audio::ImpulseResponse::from_sound(&asset) {
            Ok(ir) => {
                let channels = ir.channel_count().max(1);
                let mut mono = vec![0.0f32; ir.frames()];
                for channel in 0..channels {
                    if let Some(samples) = ir.channel(channel) {
                        for (out, s) in mono.iter_mut().zip(samples) {
                            *out += *s / channels as f32;
                        }
                    }
                }
                Some(WavePeaks::from_mono(&mono, rate))
            }
            // A silent sound draws a flat line of its length.
            Err(e) if matches!(e.code(), "ir_silent" | "ir_empty") => {
                let frames = (asset.duration_secs() * f64::from(rate)).round() as usize;
                Some(WavePeaks::from_mono(&vec![0.0; frames], rate))
            }
            Err(e) => {
                tracing::debug!(target: "regia_editor", "sequence waveform: sound {name}: {e}");
                None
            }
        }
    }
}

/// The audio sections of `track` (none for other kinds).
#[must_use]
pub fn audio_sections(track: &Track) -> &[AudioSection] {
    match &track.keys {
        Channel::Audio(sections) => sections,
        _ => &[],
    }
}

/// Draws the waveforms of `track`'s audio sections in `rect` (one dope-sheet row): one mesh
/// per section, a column per point. Sounds not decoded yet are queued in `cache`.
pub fn draw_track(
    painter: &egui::Painter,
    rect: egui::Rect,
    left: f32,
    view: &TimeView,
    track: &Track,
    cache: &mut WaveCache,
    color: egui::Color32,
) {
    let sections = audio_sections(track);
    if sections.is_empty() {
        return;
    }
    let _span = tracing::info_span!(target: "regia_editor", "seq_waveform_draw").entered();
    let half = rect.height() * 0.42;
    let mid = rect.center().y;
    for section in sections {
        let Some(peaks) = cache.get_or_queue(&section.sound) else {
            continue;
        };
        let columns = section_columns(&peaks, section, view, left, (rect.left(), rect.right()), 1.0);
        if columns.is_empty() {
            continue;
        }
        let mut mesh = egui::Mesh::default();
        for c in &columns {
            let top = mid - c.max * half;
            let bottom = (mid - c.min * half).max(top + 0.5);
            mesh.add_colored_rect(
                egui::Rect::from_min_max(egui::pos2(c.x, top), egui::pos2(c.x + 1.0, bottom)),
                color,
            );
        }
        painter.add(egui::Shape::mesh(mesh));
    }
}

/// Columns `editor.seq_waveform` returns at most when `max_columns` is not given.
pub const DEFAULT_AGENT_COLUMNS: usize = 256;
/// The largest `max_columns` accepted.
pub const MAX_AGENT_COLUMNS: usize = 4096;

fn wave_error(code: &'static str, message: impl Into<String>) -> regia_agent::protocol::RpcError {
    super::rpc(regia_framework::sequencer::edit::EditError {
        code,
        message: message.into(),
    })
}

/// `editor.seq_waveform`: the waveform an audio section draws at the timeline's zoom. Decodes
/// the sound into the timeline's cache when it is not there yet (`cached` says whether it was).
pub(super) fn seq_waveform(
    world: &mut World,
    params: &serde_json::Value,
) -> Result<serde_json::Value, regia_agent::protocol::RpcError> {
    use regia_agent::protocol::RpcError;
    use serde_json::{Value, json};
    let max_columns = match params.get("max_columns") {
        None | Some(Value::Null) => DEFAULT_AGENT_COLUMNS,
        Some(v) => v
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| (1..=MAX_AGENT_COLUMNS).contains(n))
            .ok_or_else(|| {
                RpcError::invalid_params(format!("`max_columns` must be 1 to {MAX_AGENT_COLUMNS}"))
            })?,
    };
    let section_index = match params.get("section") {
        None | Some(Value::Null) => 0,
        Some(v) => v
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| RpcError::invalid_params("`section` must be a nonnegative integer"))?,
    };
    super::with_timeline(world, params, |world, panel, timeline| {
        let Some(player) = crate::seq_curve_panel::player_of(world, panel) else {
            return Err(wave_error("seq_curve_no_player", "no sequence player exists"));
        };
        let Some(sequence) = world
            .get::<regia_framework::sequencer::SequencePlayer>(player)
            .map(|p| p.sequence())
        else {
            return Err(wave_error("seq_curve_no_player", "no sequence player exists"));
        };
        let index = match params.get("track") {
            Some(Value::String(name)) => sequence.tracks.iter().position(|t| &t.name == name),
            Some(v) if !v.is_null() => v.as_u64().and_then(|n| usize::try_from(n).ok()),
            _ => Some(panel.track),
        };
        let Some(track) = index.and_then(|i| sequence.tracks.get(i)) else {
            return Err(wave_error(
                "seq_waveform_bad_track",
                "no track with that name or index",
            ));
        };
        let sections = audio_sections(track);
        if sections.is_empty() {
            return Err(wave_error(
                "seq_waveform_not_audio",
                format!("track `{}` is not an audio track", track.name),
            ));
        }
        let Some(section) = sections.get(section_index).cloned() else {
            return Err(wave_error(
                "seq_waveform_bad_section",
                format!("track `{}` has {} sections", track.name, sections.len()),
            ));
        };
        let cached = timeline.waveforms.contains(&section.sound);
        let Some(peaks) = timeline.waveforms.load(world, &section.sound) else {
            return Err(wave_error(
                "seq_waveform_no_sound",
                format!("sound `{}` could not be found or decoded", section.sound),
            ));
        };
        let pixels_per_second = timeline.view.pixels_per_second;
        let view = TimeView {
            start: section.start,
            pixels_per_second,
        };
        let columns = ((section.end - section.start).max(0.0) * pixels_per_second).ceil() as usize;
        let drawn = section_columns(&peaks, &section, &view, 0.0, (0.0, max_columns as f32), 1.0);
        Ok(json!({
            "sound": section.sound,
            "cached": cached,
            "duration": peaks.duration(),
            "sample_rate": peaks.sample_rate,
            "levels": peaks.level_count(),
            "pixels_per_second": pixels_per_second,
            "columns": columns,
            "truncated": columns > max_columns,
            "peaks": drawn.iter().map(|c| [c.min, c.max]).collect::<Vec<_>>(),
        }))
    })
}
