// SPDX-License-Identifier: MIT-0
//! The DSP page (`docs/specs/130-audio-dsp-graph.md` § 12, M5): the lab plays a project's DSP
//! graph (`config/audio_graph.ron`, for example a wind LFO on the `Ambience` bus's low-pass
//! cutoff) on the project's bus tree (`config/audio.ron`).
//!
//! Two ways in:
//!
//! - [`DspPagePlugin`] adds the runtime's [`DspGraphPlugin`] for the project, loops a 440 Hz
//!   probe on `Ambience` and counts, in [`DspPage::bus_level_moves`], the frames on which a value
//!   the graph writes on that bus moved. `audio_lab --headless --project <dir>` runs it on fixed
//!   16 ms steps.
//! - [`render_dsp_page`] renders the same page on a fresh offline mixer in fixed steps of
//!   [`DSP_PAGE_STEP_FRAMES`] and hashes the mix. The step, the probe and the hash are the ones
//!   `editor.dsp_audition` uses, so the runtime take and the editor's audition of the same saved
//!   graph give the same hash.

use std::path::{Path, PathBuf};

use regia::prelude::*;
use regia_audio::dsp_graph::DSP_GRAPH_PATH;
use regia_audio::prelude::*;
use regia_audio::{BusLayout, DspGraphPlugin, DspLoad, DspState};

/// The bus the page's probe plays on and whose graph-written values the page counts.
pub const DSP_PAGE_BUS: &str = "Ambience";

/// The offline rate of [`render_dsp_page`], Hz (the audition's rate).
pub const DSP_PAGE_SAMPLE_RATE: u32 = 48_000;

/// Stereo frames per fixed step of [`render_dsp_page`] (the audition's step: 60 steps a second).
pub const DSP_PAGE_STEP_FRAMES: usize = 800;

/// The bus tree file under the project root.
pub const AUDIO_BUSES_PATH: &str = "config/audio.ron";

/// The probe's level, dBFS.
const PROBE_DBFS: f32 = -6.0;

/// The probe's pitch, Hz: a whole number of periods in its one-second loop.
const PROBE_HZ: u64 = 440;

/// FNV-1a 64 offset basis.
const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;

/// FNV-1a 64 prime.
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// Why the page could not run.
#[derive(Clone, Debug, PartialEq)]
pub enum DspPageError {
    /// `config/audio.ron` is unreadable or invalid (`dsp_page_layout`).
    Layout(String),
    /// The bus tree has no [`DSP_PAGE_BUS`] (`dsp_page_no_bus`).
    NoBus,
    /// `config/audio_graph.ron` is missing or did not load (`dsp_page_graph_off`).
    GraphOff(DspLoad),
    /// The offline mixer refused the probe or a block (`dsp_page_mixer`).
    Mixer(String),
    /// `frames` is zero (`dsp_page_bad_frames`).
    BadFrames,
}

impl DspPageError {
    /// The stable lowercase code.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Layout(_) => "dsp_page_layout",
            Self::NoBus => "dsp_page_no_bus",
            Self::GraphOff(_) => "dsp_page_graph_off",
            Self::Mixer(_) => "dsp_page_mixer",
            Self::BadFrames => "dsp_page_bad_frames",
        }
    }
}

impl std::fmt::Display for DspPageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Layout(message) => write!(f, "{}: {AUDIO_BUSES_PATH}: {message}", self.code()),
            Self::NoBus => write!(f, "{}: the bus tree has no `{DSP_PAGE_BUS}` bus", self.code()),
            Self::GraphOff(load) => write!(f, "{}: {DSP_GRAPH_PATH} did not load: {load:?}", self.code()),
            Self::Mixer(message) => write!(f, "{}: {message}", self.code()),
            Self::BadFrames => write!(f, "{}: frames must be at least 1", self.code()),
        }
    }
}

impl std::error::Error for DspPageError {}

/// The project's bus tree: `config/audio.ron` under `root`, or the default tree when the file is
/// not there.
///
/// # Errors
///
/// [`DspPageError::Layout`] when the file is there but unreadable or invalid.
pub fn project_bus_layout(root: &Path) -> Result<BusLayout, DspPageError> {
    match std::fs::read_to_string(root.join(AUDIO_BUSES_PATH)) {
        Ok(text) => BusLayout::parse(&text).map_err(DspPageError::Layout),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BusLayout::default_tree()),
        Err(e) => Err(DspPageError::Layout(e.to_string())),
    }
}

/// The probe: a one-second loop of a 440 Hz sine at −6 dBFS, the phase reduced to whole periods
/// before the sine so every sample is exact over the loop. Sample for sample the audition's
/// `sine_440` probe.
///
/// # Errors
///
/// [`DspPageError::Mixer`] if the clip is refused (not in practice: it is one second long at a
/// non-zero rate).
pub fn probe_sine_440() -> Result<SoundAsset, DspPageError> {
    let amplitude = 10f32.powf(PROBE_DBFS / 20.0);
    let rate = u64::from(DSP_PAGE_SAMPLE_RATE);
    let samples: Vec<f32> = (0..rate)
        .map(|i| {
            let phase = ((i * PROBE_HZ) % rate) as f64 / rate as f64;
            (phase * std::f64::consts::TAU).sin() as f32 * amplitude
        })
        .collect();
    SoundClip::new(samples, DSP_PAGE_SAMPLE_RATE)
        .map(|clip| SoundAsset::from_clip(&clip))
        .map_err(|e| DspPageError::Mixer(format!("the probe clip: {e}")))
}

/// The probe's playback: looped on [`DSP_PAGE_BUS`].
fn probe_params() -> PlaybackParams {
    PlaybackParams {
        bus: Some(DSP_PAGE_BUS.into()),
        loop_region: Some(LoopRegion {
            start_secs: 0.0,
            end_secs: None,
        }),
        ..PlaybackParams::default()
    }
}

/// The values the graph last wrote on [`DSP_PAGE_BUS`] (its `bus_volume` and
/// `bus_filter_cutoff` targets), in the runtime's target order.
#[must_use]
pub fn page_bus_values(state: &DspState) -> Vec<Option<f32>> {
    let volume = format!("bus_volume({DSP_PAGE_BUS})");
    let cutoff = format!("bus_filter_cutoff({DSP_PAGE_BUS})");
    state
        .targets
        .iter()
        .filter(|t| t.target == volume || t.target == cutoff)
        .map(|t| t.value)
        .collect()
}

/// Counts the steps on which [`page_bus_values`] moved.
#[derive(Clone, Debug, Default)]
struct LevelWatch {
    last: Option<Vec<Option<f32>>>,
    moves: u64,
}

impl LevelWatch {
    fn observe(&mut self, state: &DspState) {
        let now = page_bus_values(state);
        if now.iter().any(Option::is_some) && self.last.as_ref().is_some_and(|last| *last != now) {
            self.moves += 1;
        }
        self.last = Some(now);
    }
}

/// [`render_dsp_page`]'s result.
#[derive(Clone, Debug, PartialEq)]
pub struct DspPageTake {
    /// Stereo frames rendered.
    pub frames: usize,
    /// Fixed steps taken.
    pub steps: usize,
    /// FNV-1a 64 of the interleaved mix (`f32` bits, little endian): the audition's `hash`.
    pub hash: u64,
    /// Steps on which a value the graph writes on [`DSP_PAGE_BUS`] moved.
    pub bus_level_moves: u64,
    /// The runtime's state after the last step (its `graph_hash` is the saved file's).
    pub state: DspState,
}

/// Renders the DSP page offline: a fresh headless mixer on the project's bus tree loads
/// `config/audio_graph.ron` through the runtime's file loader ([`Audio::dsp_reload`], as
/// [`DspGraphPlugin`] does), loops [`probe_sine_440`] on [`DSP_PAGE_BUS`] and renders `frames`
/// stereo frames in fixed steps of [`DSP_PAGE_STEP_FRAMES`]: each step ticks the mixer, steps
/// the graph and renders the block.
///
/// # Errors
///
/// [`DspPageError::BadFrames`] for zero frames; [`DspPageError::Layout`] or
/// [`DspPageError::NoBus`] for the bus tree; [`DspPageError::GraphOff`] when the graph file is
/// missing or did not load; [`DspPageError::Mixer`] when the probe or a block failed.
pub fn render_dsp_page(root: &Path, frames: usize) -> Result<DspPageTake, DspPageError> {
    let _span = tracing::info_span!(target: "audio_lab", "dsp_page.render", frames).entered();
    if frames == 0 {
        return Err(DspPageError::BadFrames);
    }
    let buses = project_bus_layout(root)?;
    if !buses.buses.iter().any(|b| b.name == DSP_PAGE_BUS) {
        return Err(DspPageError::NoBus);
    }
    let mut audio = Audio::new(&AudioSettings {
        headless: true,
        buses,
        sample_rate: DSP_PAGE_SAMPLE_RATE,
        ..AudioSettings::default()
    });
    audio.dsp_set_path(Some(root.join(DSP_GRAPH_PATH)));
    let load = audio.dsp_reload();
    if !matches!(load, DspLoad::Loaded { .. }) {
        return Err(DspPageError::GraphOff(load));
    }
    audio
        .start_asset(&probe_sine_440()?, probe_params())
        .map_err(|e| DspPageError::Mixer(format!("the probe did not start: {e}")))?;
    let mut hash = FNV_OFFSET;
    let mut watch = LevelWatch::default();
    let mut remaining = frames;
    let mut steps = 0;
    while remaining > 0 {
        let n = remaining.min(DSP_PAGE_STEP_FRAMES);
        let dt = n as f64 / f64::from(DSP_PAGE_SAMPLE_RATE);
        audio.tick(dt);
        audio.dsp_step(dt);
        let block = audio
            .render_offline(n)
            .map_err(|e| DspPageError::Mixer(format!("block {steps} did not render: {e}")))?;
        for sample in &block {
            for byte in sample.to_bits().to_le_bytes() {
                hash ^= u64::from(byte);
                hash = hash.wrapping_mul(FNV_PRIME);
            }
        }
        watch.observe(&audio.dsp_state());
        remaining -= n;
        steps += 1;
    }
    Ok(DspPageTake {
        frames,
        steps,
        hash,
        bus_level_moves: watch.moves,
        state: audio.dsp_state(),
    })
}

/// The live page's state.
#[derive(Resource, Clone, Debug, Default)]
pub struct DspPage {
    /// The project root the graph and the bus tree are read under.
    pub root: PathBuf,
    /// Whether the probe loop started.
    pub probe_started: bool,
    /// Frames counted since the graph loaded.
    pub steps: u64,
    /// Frames on which a value the graph writes on [`DSP_PAGE_BUS`] moved.
    pub bus_level_moves: u64,
    watch: LevelWatch,
}

/// The live DSP page: the runtime's [`DspGraphPlugin`] for `root`, the probe loop on
/// [`DSP_PAGE_BUS`] and the [`DspPage`] counter. Add it after [`crate::AudioLabPlugin`], with
/// [`AudioSettings::buses`] set to the project's tree ([`project_bus_layout`]) so the graph's
/// bus targets exist. When the app already has a [`DspGraphPlugin`] (`regia::DefaultPlugins`
/// adds one in a windowed run), the page points that plugin's source file at `root`.
#[derive(Clone, Debug)]
pub struct DspPagePlugin {
    /// The project root.
    pub root: PathBuf,
}

impl Plugin for DspPagePlugin {
    fn build(&self, app: &mut App) {
        // A second `DspGraphPlugin` is skipped (plugins are unique by name), so the source is set
        // as well: the installed plugin reads it on its first `DspSync`.
        app.add_plugins(DspGraphPlugin {
            root: Some(self.root.clone()),
        })
        .insert_resource(regia_audio::dsp::DspGraphSource {
            path: self.root.join(DSP_GRAPH_PATH),
            loaded: false,
        })
        .insert_resource(DspPage {
            root: self.root.clone(),
            ..DspPage::default()
        })
        .add_systems(Update, start_probe)
        .add_systems(
            PostUpdate,
            count_bus_level
                .in_set(PostUpdateSet::AudioSync)
                .after(regia_audio::dsp::dsp_sync),
        );
    }
}

/// Starts the probe loop once.
fn start_probe(mut page: ResMut<DspPage>, mut audio: ResMut<Audio>) {
    if page.probe_started {
        return;
    }
    page.probe_started = true;
    let started = probe_sine_440().and_then(|probe| {
        audio
            .start_asset(&probe, probe_params())
            .map_err(|e| DspPageError::Mixer(e.to_string()))
    });
    if let Err(error) = started {
        warn!(target: "audio_lab", "dsp page: the probe did not start: {error}");
    }
}

/// Counts the frames on which the graph's values on the page bus moved (after `DspSync`).
fn count_bus_level(mut page: ResMut<DspPage>, audio: Res<Audio>) {
    if !audio.dsp_loaded() {
        return;
    }
    let state = audio.dsp_state();
    let page = &mut *page;
    page.steps += 1;
    page.watch.observe(&state);
    page.bus_level_moves = page.watch.moves;
}
