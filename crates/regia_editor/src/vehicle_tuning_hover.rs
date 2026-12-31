// SPDX-License-Identifier: MPL-2.0
//! Hover-hull tuning in the Vehicle Tuning panel (plan row mp-hover-tuning-panel, ADR-8685): the
//! forms, target bands, A/B probe runs and live Apply of a `.hoverhull.ron`
//! (`book/agents/vehicles.md`, "Hover hulls").
//!
//! - **Fields** are dotted paths of the hull: `params.<field>` (or the bare `<field>`, as before) for
//!   [`HoverParams`], `limits.<field>` for [`HoverLimits`] (`limits: null` leaves the limits to the
//!   host, `limits: {}` writes the default model limits), `flight` (`"air_time"`, `"clamped"` or
//!   `null` for the host's mode), `notes` (the free text) and `bands.<script>.<metric>`. Every number
//!   has a unit and the valid range of its validator table ([`hover_fields`]).
//! - **Bands** are the designer's target range per measured number, `[min, max]` with `null` for an
//!   open end. They are saved inside the file's `notes`, after the free text, as a block that starts
//!   with the line [`BANDS_HEADER`] and has one `<script>.<metric> = <min> .. <max>` line per band
//!   (an open end is left empty). The step never reads `notes`, so bands change no sim bits. A line
//!   of the block is a band only in that strict form (a measured key, plain finite numbers, one end
//!   at least, min ≤ max; the first line of a key counts). Every other line, and the free text, is
//!   kept byte for byte: a notes or band edit changes only the lines it owns (ADR-8722).
//! - **Runs** measure the edited hull (B) and the pinned hull (A) with the same fixed-step scripts:
//!   `accel`, `brake`, `turn`, `hop` and `crest` are the probe of
//!   `regia_framework::det_hover::probe` (`detsim.hover_probe`; the whole hull, limits and flight
//!   mode included), and `feel` is the feel-target rig of `regia_detsim::handling` on Earth (the
//!   sanitized `params`, the file's limits or [`HoverLimits::DEFAULT`], and the file's flight mode
//!   or air time). A is pinned when the
//!   file opens and again by `pin_a`; a run shows A and B side by side, each number against its band.
//!   The probe runs also keep a trace (speed, altitude over the floor, yaw rate, cushion pitch and
//!   roll) for the plots.
//! - **Apply** writes the edited hull's `params`, its `limits` and its flight mode (when the file
//!   names them; otherwise the hull keeps its own) into a running `DetHoverHull` of the play world at
//!   the editor's next pump. The hull's state is not touched: no respawn.

use std::collections::BTreeMap;

use regia::framework::det_hover::probe::{ProbeNumbers, ProbeScript, probe_traced};
use regia::framework::det_hover::{DetHoverHull, HoverHullAsset};
use regia_detsim::handling;
use regia_detsim::hover::host::HoverBody;
use regia_detsim::hover::{FlightMode, HoverLimits, HoverParams, WorldPhysics};
use regia_ecs::prelude::*;
use serde::Serialize;
use serde_json::{Value, json};

use crate::vehicle_tuning::TuningError;

/// The first line of the bands block inside a hull's `notes`.
pub const BANDS_HEADER: &str = "[tuning bands]";

/// The most hover runs kept (three runs of every script); the oldest goes first.
pub const MAX_HOVER_RUNS: usize = 18;

/// The most samples a run's trace keeps per hull (longer drives are thinned evenly).
pub const MAX_TRACE_SAMPLES: usize = 360;

fn refuse(code: &str, field: Option<&str>, message: impl Into<String>) -> TuningError {
    TuningError {
        code: code.to_string(),
        field: field.map(str::to_string),
        message: message.into(),
    }
}

/// The unit of each hull and limits number, by field name (from the field docs of `HoverParams` and
/// `HoverLimits`). `1` is a plain number or share.
const UNITS: &[(&str, &str)] = &[
    ("ride_height", "m"),
    ("coast_drag", "m/s²"),
    ("thrust_drag", "m/s²"),
    ("height_spring", "1/s²"),
    ("height_damper", "1/s"),
    ("lean_pitch_per_throttle", "rad"),
    ("lean_pitch_per_speed", "rad"),
    ("lean_roll_per_strafe", "rad"),
    ("lean_roll_per_yaw_rate", "rad per rad/s"),
    ("max_forward_speed", "m/s"),
    ("max_reverse_speed", "m/s"),
    ("max_strafe_speed", "m/s"),
    ("thrust_accel", "m/s²"),
    ("brake_accel", "m/s²"),
    ("yaw_rate_at_rest", "rad/s"),
    ("yaw_rate_at_speed", "rad/s"),
    ("yaw_response", "1/s"),
    ("jump_speed", "m/s"),
    ("lateral_drag", "m/s²"),
    ("thrust_taper", "1"),
    ("yaw_release_response", "1/s"),
    ("yaw_response_at_speed", "1/s"),
    ("yaw_deadband", "rad/s"),
    ("roll_slip", "rad per m/s"),
    ("hover_lead", "s"),
    ("slope_pull", "1"),
    ("accel_drag_high", "m/s²"),
    ("drag_knee", "m/s"),
    ("turbo_scale", "1"),
    ("lat_grip", "1/s"),
    ("turn_bleed", "1/rad"),
    ("strafe_thrust_share", "1"),
    ("reverse_thrust_share", "1"),
    ("coast_drop", "m/s"),
    ("coast_drop_share", "1"),
    ("roll_bank", "rad per m/s²"),
    ("coast_drop_tau", "s"),
    ("roll_spring_omega", "rad/s"),
    ("roll_spring_zeta", "1"),
    ("cushion_compress_damp_share", "1"),
    ("cushion_terrain_share", "1"),
    ("cushion_pitch_omega", "rad/s"),
    ("cushion_pitch_zeta", "1"),
    ("cushion_reach_full_m", "m"),
    ("cushion_reach_band_m", "m"),
    ("hop_apex_m", "m"),
    ("hop_cooldown_s", "s"),
    ("hop_land_keep", "1"),
    ("jump_feel_gravity_min", "m/s²"),
    ("aim_modern_yaw_alpha", "1/s"),
    ("lat_straighten_grip", "1/s"),
    ("airborne_steer_authority", "1"),
    ("airborne_eps_m", "m"),
    ("drag_input_threshold", "1"),
    ("crest_fall_min_m_s2", "m/s²"),
    ("crest_soft_band_m", "m"),
    ("slope_sin_max", "1"),
    ("hover_lead_smooth_s", "s"),
    ("hover_cliff_slope", "1"),
    ("grade_smooth_s", "s"),
    ("grade_teleport_m", "m"),
    ("overspeed_bleed", "1/s"),
    ("air_attitude_m", "m"),
    ("air_lift_max_g", "g"),
    ("free_roll_rate_rad_s", "rad/s"),
    ("free_roll_track", "1/s"),
    ("roll_lean_max", "rad"),
    ("cushion_pitch_max", "rad"),
];

/// One number of the hull form: its dotted path, unit and valid range.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct HoverField {
    /// The dotted path `editor.vehicle_tuning_set` takes (`params.ride_height`, `limits.hop_apex_m`).
    pub path: String,
    /// `params` or `limits`.
    pub group: &'static str,
    /// The field's name.
    pub name: &'static str,
    /// Its unit (`1` for a plain number or share).
    pub unit: &'static str,
    /// Smallest valid value.
    pub min: f32,
    /// Largest valid value.
    pub max: f32,
    /// A rate or time constant that must be above 0 (`zero_rate` at 0).
    pub rate: bool,
}

/// The unit of a hull or limits field (`""` for a name the table does not know).
#[must_use]
pub fn unit_of(name: &str) -> &'static str {
    UNITS
        .iter()
        .find(|(field, _)| *field == name)
        .map_or("", |(_, unit)| *unit)
}

/// Every number of the hull form, in validator-table order: the `params` fields, then the `limits`.
#[must_use]
pub fn hover_fields() -> Vec<HoverField> {
    let params = HoverParams::FIELD_RANGES.iter().map(|f| HoverField {
        path: format!("params.{}", f.name),
        group: "params",
        name: f.name,
        unit: unit_of(f.name),
        min: f.min,
        max: f.max,
        rate: f.rate,
    });
    let limits = HoverLimits::FIELD_RANGES.iter().map(|f| HoverField {
        path: format!("limits.{}", f.name),
        group: "limits",
        name: f.name,
        unit: unit_of(f.name),
        min: f.min,
        max: f.max,
        rate: f.rate,
    });
    params.chain(limits).collect()
}

/// A target band: the numbers a designer wants a measured value inside (`None` is an open end).
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct Band {
    /// Lowest wanted value.
    pub min: Option<f32>,
    /// Highest wanted value.
    pub max: Option<f32>,
}

impl Band {
    /// Whether `value` is inside the band (`None` when there is no value to judge).
    #[must_use]
    pub fn holds(&self, value: Option<f32>) -> Option<bool> {
        let v = value?;
        Some(self.min.is_none_or(|m| v >= m) && self.max.is_none_or(|m| v <= m))
    }
}

/// `notes` cut at the bands header: the text before the header line, and the block from the header
/// line to the end (`None` when no line is the header). Both are byte slices of `notes`.
fn raw_split(notes: &str) -> (&str, Option<&str>) {
    let mut at = 0;
    for line in notes.split_inclusive('\n') {
        if line.trim() == BANDS_HEADER {
            return (&notes[..at], Some(&notes[at..]));
        }
        at += line.len();
    }
    (notes, None)
}

/// Whether `s` is a plain decimal number: `[+-]digits[.digits][(e|E)[+-]digits]`. A bare `.5`,
/// `1.`, `nan`, `inf` or a second dot is not.
fn is_plain_number(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = 0;
    let digits = |i: &mut usize| {
        let start = *i;
        while b.get(*i).is_some_and(u8::is_ascii_digit) {
            *i += 1;
        }
        *i > start
    };
    if matches!(b.first(), Some(b'+' | b'-')) {
        i += 1;
    }
    if !digits(&mut i) {
        return false;
    }
    if b.get(i) == Some(&b'.') {
        i += 1;
        if !digits(&mut i) {
            return false;
        }
    }
    if matches!(b.get(i), Some(b'e' | b'E')) {
        i += 1;
        if matches!(b.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        if !digits(&mut i) {
            return false;
        }
    }
    i == b.len()
}

/// One line of the bands block read as a band: `<script>.<metric> = <min> .. <max>`, the key one
/// [`is_band_key`] accepts, each end empty (open) or a plain finite number, at least one end set,
/// and min ≤ max. Any other line is not a band and is kept as written.
fn parse_band_line(line: &str) -> Option<(&str, Band)> {
    let (key, range) = line.split_once('=')?;
    let key = key.trim();
    if !is_band_key(key) {
        return None;
    }
    let (lo, hi) = range.split_once("..")?;
    let end = |s: &str| -> Option<Option<f32>> {
        let s = s.trim();
        if s.is_empty() {
            return Some(None);
        }
        if !is_plain_number(s) {
            return None;
        }
        s.parse::<f32>().ok().filter(|v| v.is_finite()).map(Some)
    };
    let (min, max) = (end(lo)?, end(hi)?);
    if min.is_none() && max.is_none() {
        return None;
    }
    if let (Some(lo), Some(hi)) = (min, max)
        && lo > hi
    {
        return None;
    }
    Some((key, Band { min, max }))
}

/// The lines of a bands block after its header, each with its own line ending.
fn block_lines(block: &str) -> impl Iterator<Item = &str> {
    block.split_inclusive('\n').skip(1)
}

/// The notes of a hull split into the free text (the lines before the bands header, trailing
/// blank space trimmed) and the bands. A line of the block is a band only in the strict form of
/// `parse_band_line`; when a key has two band lines the first one counts. Every other line of the
/// block is kept in the file as written ([`unread_band_lines`] lists them).
#[must_use]
pub fn split_notes(notes: Option<&str>) -> (String, BTreeMap<String, Band>) {
    let mut bands = BTreeMap::new();
    let Some(notes) = notes else {
        return (String::new(), bands);
    };
    let (prefix, block) = raw_split(notes);
    for line in block.into_iter().flat_map(block_lines) {
        if let Some((key, band)) = parse_band_line(line) {
            bands.entry(key.to_string()).or_insert(band);
        }
    }
    (shown_text(prefix), bands)
}

/// The free text as the panel and `state` show it: the lines joined with `\n`, trailing blank
/// space trimmed.
fn shown_text(prefix: &str) -> String {
    prefix
        .lines()
        .collect::<Vec<_>>()
        .join("\n")
        .trim_end()
        .to_string()
}

/// The lines of the bands block that are not bands (prose, a malformed or inverted range, an
/// unknown key, the second line of a key), trimmed, blank lines left out. The file keeps them as
/// written.
#[must_use]
pub fn unread_band_lines(notes: Option<&str>) -> Vec<String> {
    let Some(block) = notes.and_then(|n| raw_split(n).1) else {
        return Vec::new();
    };
    let mut seen: Vec<&str> = Vec::new();
    let mut out = Vec::new();
    for line in block_lines(block) {
        match parse_band_line(line) {
            Some((key, _)) if !seen.contains(&key) => seen.push(key),
            _ if line.trim().is_empty() => {}
            _ => out.push(line.trim().to_string()),
        }
    }
    out
}

/// The line ending `notes` uses (`\r\n` when its first line ending is one).
fn line_ending(notes: &str) -> &'static str {
    match notes.find('\n') {
        Some(at) if notes[..at].ends_with('\r') => "\r\n",
        _ => "\n",
    }
}

/// `notes` with its free text set to `text`. The bands block, every line of it, stays byte for
/// byte, and so does the blank space between the free text and the block. A `text` equal to the
/// free text `split_notes` shows leaves `notes` as it is.
fn notes_with_text(notes: Option<&str>, text: &str) -> Option<String> {
    let Some(notes) = notes else {
        let text = text.trim_end();
        return (!text.is_empty()).then(|| text.to_string());
    };
    let (prefix, block) = raw_split(notes);
    if text == shown_text(prefix) {
        return Some(notes.to_string());
    }
    let text = text.trim_end();
    let Some(block) = block else {
        return (!text.is_empty()).then(|| text.to_string());
    };
    if text.is_empty() {
        return Some(block.to_string());
    }
    let kept = prefix.trim_end();
    let gap = if kept.is_empty() {
        let eol = line_ending(notes);
        format!("{eol}{eol}")
    } else {
        prefix[kept.len()..].to_string()
    };
    Some(format!("{text}{gap}{block}"))
}

/// The canonical line of a band.
fn band_line(key: &str, band: Band) -> String {
    let end = |v: Option<f32>| v.map(|v| format!("{v:?}")).unwrap_or_default();
    format!("{key} = {} .. {}", end(band.min), end(band.max))
}

/// `notes` with the band of `key` set (`Some`) or cleared (`None`). Only band lines of `key` change:
/// the first is rewritten in place (later band lines of the same key go, so the key reads as set),
/// or a new line goes after the block's last band line. The free text, the header line, every line
/// that is not a band and the line endings stay byte for byte. A block left with no line but blank
/// ones goes, with the blank space before it.
fn notes_with_band(notes: Option<&str>, key: &str, band: Option<Band>) -> Option<String> {
    if split_notes(notes).1.get(key) == band.as_ref() {
        return notes.map(str::to_string);
    }
    let base = notes.unwrap_or("");
    let eol = line_ending(base);
    let (prefix, block) = raw_split(base);
    let Some(block) = block else {
        let Some(band) = band else {
            return notes.map(str::to_string);
        };
        let kept = base.trim_end();
        let gap = if kept.is_empty() {
            String::new()
        } else {
            format!("{eol}{eol}")
        };
        return Some(format!("{kept}{gap}{BANDS_HEADER}{eol}{}", band_line(key, band)));
    };
    let lines: Vec<&str> = block.split_inclusive('\n').collect();
    let is_key = |line: &str| parse_band_line(line).is_some_and(|(k, _)| k == key);
    let first = lines.iter().skip(1).position(|l| is_key(l)).map(|i| i + 1);
    let mut kept: Vec<String> = Vec::with_capacity(lines.len() + 1);
    for (i, line) in lines.into_iter().enumerate() {
        if i > 0 && is_key(line) {
            if Some(i) == first
                && let Some(band) = band
            {
                let ending = &line[line.trim_end_matches(['\r', '\n']).len()..];
                kept.push(format!("{}{ending}", band_line(key, band)));
            }
            continue;
        }
        kept.push(line.to_string());
    }
    if first.is_none()
        && let Some(band) = band
    {
        let at = kept
            .iter()
            .rposition(|l| parse_band_line(l).is_some())
            .unwrap_or(0)
            + 1;
        let mut line = band_line(key, band);
        if at < kept.len() {
            line.push_str(eol);
        } else if let Some(last) = kept.last_mut()
            && !last.ends_with('\n')
        {
            last.push_str(eol);
        }
        kept.insert(at, line);
    }
    if kept.iter().skip(1).all(|l| l.trim().is_empty()) {
        let text = prefix.trim_end();
        return (!text.is_empty()).then(|| text.to_string());
    }
    Some(format!("{prefix}{}", kept.concat()))
}

/// Fresh notes for `text` and `bands` (`None` when both are empty): the free text, a blank line,
/// the header and one canonical line per band. Edits of an open hull do not rebuild its notes
/// with this; they change only the lines they own and keep every other byte.
#[must_use]
pub fn join_notes(text: &str, bands: &BTreeMap<String, Band>) -> Option<String> {
    let text = text.trim_end();
    if bands.is_empty() {
        return (!text.is_empty()).then(|| text.to_string());
    }
    let mut out = String::new();
    if !text.is_empty() {
        out.push_str(text);
        out.push_str("\n\n");
    }
    out.push_str(BANDS_HEADER);
    for (key, band) in bands {
        let end = |v: Option<f32>| v.map(|v| format!("{v:?}")).unwrap_or_default();
        out.push('\n');
        out.push_str(&format!("{key} = {} .. {}", end(band.min), end(band.max)));
    }
    Some(out)
}

/// A run script of the hover section: one probe drive, or the feel-target rig.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HoverScript {
    /// A `detsim.hover_probe` drive of the whole hull.
    Probe(ProbeScript),
    /// The feel-target rig (`regia_detsim::handling::measure_hull` on Earth: params, limits and flight).
    Feel,
}

impl HoverScript {
    /// Every script, in the panel's order.
    pub const ALL: [HoverScript; 6] = [
        HoverScript::Probe(ProbeScript::Accel),
        HoverScript::Probe(ProbeScript::Brake),
        HoverScript::Probe(ProbeScript::Turn),
        HoverScript::Probe(ProbeScript::Hop),
        HoverScript::Probe(ProbeScript::Crest),
        HoverScript::Feel,
    ];

    /// The script's name (`accel`, `brake`, `turn`, `hop`, `crest`, `feel`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            HoverScript::Probe(script) => script.name(),
            HoverScript::Feel => "feel",
        }
    }

    /// The scripts `name` stands for: one script, or every script for `all`.
    ///
    /// # Errors
    /// `vehicle_tuning_bad_script` for another name.
    pub fn parse(name: &str) -> Result<Vec<HoverScript>, TuningError> {
        if name == "all" {
            return Ok(Self::ALL.to_vec());
        }
        Self::ALL
            .into_iter()
            .find(|s| s.name() == name)
            .map(|s| vec![s])
            .ok_or_else(|| {
                refuse(
                    "vehicle_tuning_bad_script",
                    None,
                    format!("unknown hover script `{name}`: accel, brake, turn, hop, crest, feel or all"),
                )
            })
    }

    /// The names of the numbers this script measures (the band keys are `<script>.<name>`).
    #[must_use]
    pub fn metrics(self) -> &'static [&'static str] {
        match self {
            HoverScript::Probe(ProbeScript::Accel) => &["top_speed_m_s", "time_to_90_s"],
            HoverScript::Probe(ProbeScript::Brake) => &["top_speed_m_s", "stop_distance_m", "stop_time_s"],
            HoverScript::Probe(ProbeScript::Turn) => &["top_speed_m_s", "turn_radius_m", "turn_speed_m_s"],
            HoverScript::Probe(ProbeScript::Hop) => &["hop_apex_m", "hop_air_s"],
            HoverScript::Probe(ProbeScript::Crest) => &["crest_air_s", "crest_peak_m"],
            HoverScript::Feel => &FEEL_METRICS,
        }
    }
}

/// The feel-target rig's numbers, in its report order (`regia_detsim::handling::format_report`).
const FEEL_METRICS: [&str; 25] = [
    "cruise_m_s",
    "boost_m_s",
    "t_to_cruise_s",
    "t_to_boost_s",
    "coast_dist_m",
    "coast_time_s",
    "coast_half_speed_s",
    "brake_dist_m",
    "brake_time_s",
    "spin_rate_rad_s",
    "turn_rate_cruise_rad_s",
    "turn_start_s",
    "turn_stop_s",
    "strafe_speed_m_s",
    "strafe_t90_s",
    "lean_pitch_deg",
    "lean_roll_turn_deg",
    "lean_roll_strafe_deg",
    "slide_keep",
    "crest_air_s",
    "crest_peak_m",
    "crest_settle_s",
    "slope_speed_keep",
    "uphill_coast_ratio",
    "hop_apex_m",
];

/// Whether `key` (`<script>.<metric>`) names a number some script measures.
#[must_use]
pub fn is_band_key(key: &str) -> bool {
    key.split_once('.').is_some_and(|(script, metric)| {
        HoverScript::ALL
            .into_iter()
            .any(|s| s.name() == script && s.metrics().contains(&metric))
    })
}

/// One sample of a run's trace.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct HoverSample {
    /// Time since the drive started, seconds.
    pub t: f32,
    /// Speed along the hull's facing, m/s.
    pub speed: f32,
    /// Height over the floor, meters.
    pub altitude: f32,
    /// Yaw rate, rad/s.
    pub yaw_rate: f32,
    /// Cushion pitch, radians (nose up positive).
    pub cushion_pitch: f32,
    /// Hull roll, radians (right side down positive).
    pub roll: f32,
}

/// What one hull measured on one script.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct HoverMeasure {
    /// The digest of the hull it measured (FNV-1a of its lockstep handshake bytes).
    pub digest: String,
    /// The numbers, by metric name (`None` for a number the drive never reached).
    pub numbers: BTreeMap<String, Option<f32>>,
    /// Fixed ticks the drive stepped (0 for `feel`).
    pub ticks: u32,
    /// The drive over time (empty for `feel`).
    pub trace: Vec<HoverSample>,
}

/// One recorded run: A and B on the same script.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct HoverRun {
    /// The run's name in the table (`run N` unless given).
    pub label: String,
    /// The script's name.
    pub script: &'static str,
    /// The pinned hull.
    pub a: HoverMeasure,
    /// The edited hull.
    pub b: HoverMeasure,
}

impl HoverRun {
    /// The run for the agent: its numbers row by row against `bands`, without the traces (`traces`
    /// adds them).
    #[must_use]
    pub fn json(&self, bands: &BTreeMap<String, Band>, traces: bool) -> Value {
        let rows: Vec<Value> = self
            .a
            .numbers
            .keys()
            .map(|metric| {
                let key = format!("{}.{metric}", self.script);
                let a = self.a.numbers.get(metric).copied().flatten();
                let b = self.b.numbers.get(metric).copied().flatten();
                let band = bands.get(&key);
                json!({
                    "metric": key,
                    "a": a,
                    "b": b,
                    "delta": a.zip(b).map(|(a, b)| b - a),
                    "band": band,
                    "a_in_band": band.and_then(|band| band.holds(a)),
                    "b_in_band": band.and_then(|band| band.holds(b)),
                })
            })
            .collect();
        let mut v = json!({
            "label": self.label,
            "script": self.script,
            "a_digest": self.a.digest,
            "b_digest": self.b.digest,
            "a_ticks": self.a.ticks,
            "b_ticks": self.b.ticks,
            "rows": rows,
        });
        if traces {
            v["trace_a"] = json!(self.a.trace);
            v["trace_b"] = json!(self.b.trace);
        }
        v
    }
}

/// The hull a file describes, as a play world or the probe steps it: the file's limits and flight
/// mode, or the default ones when it leaves them out, on the default footprint.
#[must_use]
pub fn det_hull(asset: &HoverHullAsset) -> DetHoverHull {
    DetHoverHull::new(
        asset.params,
        asset.limits.unwrap_or(HoverLimits::DEFAULT),
        asset
            .flight
            .as_deref()
            .and_then(FlightMode::from_name)
            .unwrap_or_default(),
    )
}

/// FNV-1a of the hull's lockstep handshake bytes (the default limits and flight mode fill what the
/// file leaves out): equal digests step the same bits.
#[must_use]
pub fn hull_digest(asset: &HoverHullAsset) -> String {
    let hull = det_hull(asset);
    let bytes = regia_detsim::hover::hull_handshake_bytes(&hull.params, &hull.limits, hull.flight);
    let hash = bytes.iter().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
    });
    format!("{hash:016x}")
}

fn probe_numbers(script: ProbeScript, n: &ProbeNumbers) -> BTreeMap<String, Option<f32>> {
    let all = [
        ("top_speed_m_s", n.top_speed_m_s),
        ("time_to_90_s", n.time_to_90_s),
        ("stop_distance_m", n.stop_distance_m),
        ("stop_time_s", n.stop_time_s),
        ("turn_radius_m", n.turn_radius_m),
        ("turn_speed_m_s", n.turn_speed_m_s),
        ("hop_apex_m", n.hop_apex_m),
        ("hop_air_s", n.hop_air_s),
        ("crest_air_s", n.crest_air_s),
        ("crest_peak_m", n.crest_peak_m),
    ];
    let wanted = HoverScript::Probe(script).metrics();
    all.into_iter()
        .filter(|(name, _)| wanted.contains(name))
        .map(|(name, v)| (name.to_string(), v.filter(|v| v.is_finite())))
        .collect()
}

/// Thins `trace` evenly to at most [`MAX_TRACE_SAMPLES`], keeping the last sample.
fn thin(trace: Vec<HoverSample>) -> Vec<HoverSample> {
    let n = trace.len();
    if n <= MAX_TRACE_SAMPLES {
        return trace;
    }
    let every = n.div_ceil(MAX_TRACE_SAMPLES);
    let last = trace.last().copied();
    let mut out: Vec<HoverSample> = trace.into_iter().step_by(every).collect();
    if let Some(last) = last
        && out.last() != Some(&last)
    {
        out.push(last);
    }
    out
}

/// Measures `asset` on `script`: a probe drive at the lockstep tick on Earth, or the feel rig.
#[must_use]
pub fn measure(asset: &HoverHullAsset, script: HoverScript) -> HoverMeasure {
    let _span = tracing::info_span!("editor.vehicle_tuning_hover_measure", script = script.name()).entered();
    let digest = hull_digest(asset);
    match script {
        HoverScript::Probe(probe) => {
            let hull = det_hull(asset);
            let dt = regia_detsim::tick::tick_dt();
            let mut trace = Vec::new();
            let numbers = probe_traced(
                &hull,
                &WorldPhysics::EARTH,
                dt,
                probe,
                &mut |tick, body: &HoverBody| {
                    let s = &body.state;
                    trace.push(HoverSample {
                        t: tick as f32 * dt,
                        speed: regia::framework::det_hover::probe::forward_speed(s),
                        altitude: s.altitude,
                        yaw_rate: s.yaw_rate,
                        cushion_pitch: s.cushion_pitch,
                        roll: s.roll,
                    });
                },
            );
            HoverMeasure {
                digest,
                numbers: probe_numbers(probe, &numbers),
                ticks: numbers.ticks,
                trace: thin(trace),
            }
        }
        HoverScript::Feel => {
            let params = asset.params.sanitized();
            let limits = asset.limits.unwrap_or(HoverLimits::DEFAULT).sanitized();
            let climb = asset
                .flight
                .as_deref()
                .and_then(FlightMode::from_name)
                .unwrap_or_default()
                .climb()
                .sanitized();
            let report = handling::measure_hull(&params, &limits, &climb, WorldPhysics::EARTH.gravity_m_s2);
            let text = handling::format_report(&report);
            let numbers = text
                .split_whitespace()
                .filter_map(|pair| pair.split_once('='))
                .map(|(name, v)| (name.to_string(), v.parse::<f32>().ok().filter(|v| v.is_finite())))
                .collect();
            HoverMeasure {
                digest,
                numbers,
                ticks: 0,
                trace: Vec::new(),
            }
        }
    }
}

/// The hover section's state beside its document: the pinned A, the recorded A/B runs, and the
/// queued live Apply.
#[derive(Debug, Default)]
pub struct HoverTuning {
    /// The pinned hull (A): the hull as opened, until `pin_a` pins the edited one.
    pub pinned: Option<HoverHullAsset>,
    /// Recorded runs, oldest first (at most [`MAX_HOVER_RUNS`]).
    pub runs: Vec<HoverRun>,
    /// Runs started so far (names `run N`).
    pub run_count: u32,
    /// The play hull Apply targets (entity bits); `None` picks the hull running this file.
    pub target: Option<u64>,
    /// An Apply waiting for the next pump, with the hull it names.
    pub pending_apply: Option<Option<u64>>,
    /// The last Apply's answer or failure.
    pub last_apply: Option<Result<Value, TuningError>>,
    /// The editor frame of the panel's last button action (a frame drawn twice acts once).
    last_frame: Option<u64>,
}

impl HoverTuning {
    /// Drops the state bound to the previous file and pins `asset` as A.
    pub fn reset(&mut self, asset: Option<&HoverHullAsset>) {
        *self = Self {
            pinned: asset.cloned(),
            ..Self::default()
        };
    }

    /// Whether a panel action of editor frame `frame` may run: `false` for a second action in the
    /// same frame (egui may draw a frame's UI more than once).
    pub fn once(&mut self, frame: u64) -> bool {
        if self.last_frame == Some(frame) {
            return false;
        }
        self.last_frame = Some(frame);
        true
    }

    /// Measures A and the edited hull `b` on each of `scripts` and records one run per script.
    /// Without a pinned A, `b` is pinned first.
    pub fn run(&mut self, b: &HoverHullAsset, scripts: &[HoverScript], label: Option<&str>) -> &[HoverRun] {
        let _span = tracing::info_span!("editor.vehicle_tuning_hover_run", scripts = scripts.len()).entered();
        let a = self.pinned.get_or_insert_with(|| b.clone()).clone();
        let first = self.runs.len();
        for script in scripts {
            self.run_count += 1;
            let label = match (label, scripts.len()) {
                (Some(l), 1) => l.to_string(),
                (Some(l), _) => format!("{l} {}", script.name()),
                (None, _) => format!("run {}", self.run_count),
            };
            self.runs.push(HoverRun {
                label,
                script: script.name(),
                a: measure(&a, *script),
                b: measure(b, *script),
            });
        }
        let added = self.runs.len() - first;
        if self.runs.len() > MAX_HOVER_RUNS {
            let extra = self.runs.len() - MAX_HOVER_RUNS;
            self.runs.drain(..extra);
        }
        let keep = added.min(self.runs.len());
        &self.runs[self.runs.len() - keep..]
    }

    /// The play hull Apply reaches in `world`: `wanted` (entity bits) when given, else the panel's
    /// target, else the hull stepping A's or the edited hull's numbers, else the only hull.
    ///
    /// # Errors
    /// `vehicle_tuning_no_target` when none of those finds one hull.
    pub fn pick_target(
        &self,
        world: &mut World,
        edited: &HoverHullAsset,
        wanted: Option<u64>,
    ) -> Result<Entity, TuningError> {
        let mut query = world.query::<(Entity, &DetHoverHull)>();
        let mut rows: Vec<(Entity, DetHoverHull)> = query.iter(world).map(|(e, h)| (e, *h)).collect();
        rows.sort_by_key(|(entity, _)| (entity.index().index(), entity.to_bits()));
        if let Some(bits) = wanted.or(self.target) {
            return rows
                .iter()
                .find(|(entity, _)| entity.to_bits() == bits)
                .map(|(entity, _)| *entity)
                .ok_or_else(|| {
                    refuse(
                        "vehicle_tuning_no_target",
                        None,
                        format!("entity {bits} is not a DetHoverHull in the play world"),
                    )
                });
        }
        let known: Vec<HoverParams> = [self.pinned.as_ref(), Some(edited)]
            .into_iter()
            .flatten()
            .map(|a| a.params)
            .collect();
        if let Some((entity, _)) = rows.iter().find(|(_, hull)| known.contains(&hull.params)) {
            return Ok(*entity);
        }
        match rows.as_slice() {
            [(only, _)] => Ok(*only),
            _ => Err(refuse(
                "vehicle_tuning_no_target",
                None,
                format!(
                    "{} hover hulls in the play world and none steps this file: name one with `entity`",
                    rows.len()
                ),
            )),
        }
    }

    /// Writes `edited` into a play hull of `world` now: its `params`, and its `limits` and flight mode
    /// when the file names them. The hull's state and footprint stay as they are.
    ///
    /// # Errors
    /// `vehicle_tuning_no_target`, or the hull's field code when the edited hull does not validate.
    pub fn apply_now(
        &mut self,
        world: &mut World,
        edited: &HoverHullAsset,
        wanted: Option<u64>,
    ) -> Result<Value, TuningError> {
        edited.validate().map_err(|e| TuningError {
            code: e.code().to_string(),
            field: e.field_name().map(str::to_string),
            message: e.to_string(),
        })?;
        let entity = self.pick_target(world, edited, wanted)?;
        let flight = edited.flight.as_deref().and_then(FlightMode::from_name);
        let mut hull = world
            .get_mut::<DetHoverHull>(entity)
            .ok_or_else(|| refuse("vehicle_tuning_no_target", None, "the hover hull went away"))?;
        hull.params = edited.params;
        if let Some(limits) = edited.limits {
            hull.limits = limits;
        }
        if let Some(flight) = flight {
            hull.flight = flight;
        }
        let now = *hull;
        let bytes = regia_detsim::hover::hull_handshake_bytes(&now.params, &now.limits, now.flight);
        let hash = bytes.iter().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
        });
        Ok(json!({
            "asset": "hoverhull",
            "entity": entity.to_bits(),
            "hull_digest": format!("{hash:016x}"),
            "limits": if edited.limits.is_some() { "file" } else { "kept" },
            "flight": now.flight.name(),
            "respawned": false,
        }))
    }

    /// The section's state for `editor.vehicle_tuning_state` (`traces` adds the run traces).
    #[must_use]
    pub fn json(&self, notes: Option<&str>, traces: bool) -> Value {
        let (_, bands) = split_notes(notes);
        json!({
            "pinned": self.pinned.as_ref().map(|a| json!({
                "name": a.name,
                "digest": hull_digest(a),
                "params": serde_json::to_value(a.params).ok(),
            })),
            "runs": self.runs.iter().map(|r| r.json(&bands, traces)).collect::<Vec<_>>(),
            "target": self.target,
            "apply_pending": self.pending_apply.is_some(),
            "last_apply": self.last_apply.as_ref().map(|r| match r {
                Ok(v) => json!({ "ok": true, "answer": v }),
                Err(e) => json!({ "ok": false, "error": e }),
            }),
        })
    }
}

/// `asset` with the hover-specific `field` set (`params.*`, `limits`, `limits.*`, `flight`, `notes`,
/// `bands.*`); `None` for a field the generic path handles (`name`, a bare `params` field).
pub(crate) fn set_hover_field(
    asset: &HoverHullAsset,
    field: &str,
    value: &Value,
) -> Option<Result<HoverHullAsset, TuningError>> {
    let mut next = asset.clone();
    let bad_value = |message: String| refuse("vehicle_tuning_bad_value", Some(field), message);
    let result = if let Some(rest) = field.strip_prefix("params.") {
        crate::vehicle_tuning::assets::set_path(&asset.params, rest, value.clone(), "hoverhull params")
            .map(|params| {
                next.params = params;
                next
            })
            .map_err(|mut e| {
                e.field = Some(field.to_string());
                e
            })
    } else if field == "limits" {
        match value {
            Value::Null => {
                next.limits = None;
                Ok(next)
            }
            Value::Object(_) => {
                let base = asset.limits.unwrap_or(HoverLimits::DEFAULT);
                let mut root = serde_json::to_value(base).unwrap_or(Value::Null);
                if let (Value::Object(map), Value::Object(patch)) = (&mut root, value) {
                    for (k, v) in patch {
                        map.insert(k.clone(), v.clone());
                    }
                }
                serde_json::from_value::<HoverLimits>(root)
                    .map(|limits| {
                        next.limits = Some(limits);
                        next
                    })
                    .map_err(|e| bad_value(format!("`limits`: {e}")))
            }
            _ => Err(bad_value(
                "`limits` is null (the host's limits) or an object of limits fields".to_string(),
            )),
        }
    } else if let Some(rest) = field.strip_prefix("limits.") {
        let base = asset.limits.unwrap_or(HoverLimits::DEFAULT);
        crate::vehicle_tuning::assets::set_path(&base, rest, value.clone(), "hoverhull limits")
            .map(|limits| {
                next.limits = Some(limits);
                next
            })
            .map_err(|mut e| {
                e.field = Some(field.to_string());
                e
            })
    } else if field == "flight" {
        match value {
            Value::Null => {
                next.flight = None;
                Ok(next)
            }
            Value::String(name) => {
                next.flight = Some(name.clone());
                Ok(next)
            }
            _ => Err(bad_value(
                "`flight` is \"air_time\", \"clamped\" or null (the host's mode)".to_string(),
            )),
        }
    } else if field == "notes" {
        match value {
            Value::Null => {
                next.notes = notes_with_text(asset.notes.as_deref(), "");
                Ok(next)
            }
            Value::String(text) if text.lines().any(|l| l.trim() == BANDS_HEADER) => Err(bad_value(format!(
                "the note's free text may not hold the line {BANDS_HEADER} (set bands with bands.<script>.<metric>)"
            ))),
            Value::String(text) => {
                next.notes = notes_with_text(asset.notes.as_deref(), text);
                Ok(next)
            }
            _ => Err(bad_value("`notes` is a string or null".to_string())),
        }
    } else {
        // Any other field (`name`, a bare `params` field) is the generic path's.
        let key = field.strip_prefix("bands.")?;
        set_band(asset, key, value).map_err(|mut e| {
            e.field = Some(field.to_string());
            e
        })
    };
    Some(result)
}

/// `asset` with the band of `key` set to `value` (`[min, max]`, an end `null` for open; `null`
/// clears the band).
fn set_band(asset: &HoverHullAsset, key: &str, value: &Value) -> Result<HoverHullAsset, TuningError> {
    let bad = |message: String| refuse("vehicle_tuning_bad_band", Some(key), message);
    if !is_band_key(key) {
        return Err(bad(format!(
            "`{key}` is not a measured number: <script>.<metric>, such as accel.top_speed_m_s"
        )));
    }
    let band = match value {
        Value::Null => None,
        Value::Array(ends) if ends.len() == 2 => {
            let end = |v: &Value| -> Result<Option<f32>, TuningError> {
                match v {
                    Value::Null => Ok(None),
                    Value::Number(n) => n
                        .as_f64()
                        .map(|f| f as f32)
                        .filter(|f| f.is_finite())
                        .map(Some)
                        .ok_or_else(|| bad("a band end is a finite number or null".to_string())),
                    _ => Err(bad("a band end is a finite number or null".to_string())),
                }
            };
            let (min, max) = (end(&ends[0])?, end(&ends[1])?);
            if let (Some(lo), Some(hi)) = (min, max)
                && lo > hi
            {
                return Err(bad(format!("the band's min {lo} is above its max {hi}")));
            }
            (min.is_some() || max.is_some()).then_some(Band { min, max })
        }
        _ => {
            return Err(bad(
                "a band is [min, max] (an end null for open) or null to clear it".to_string(),
            ));
        }
    };
    let mut next = asset.clone();
    next.notes = notes_with_band(asset.notes.as_deref(), key, band);
    Ok(next)
}

/// The hover document's extra state: limits, flight mode, the notes' free text and the bands
/// (`fields` adds the form rows).
#[must_use]
pub fn doc_json(asset: &HoverHullAsset, fields: bool) -> Value {
    let (text, bands) = split_notes(asset.notes.as_deref());
    let mut v = json!({
        "limits": asset.limits.and_then(|l| serde_json::to_value(l).ok()),
        "flight": asset.flight,
        "notes": text,
        "bands": bands,
        "bands_unread": unread_band_lines(asset.notes.as_deref()),
        "digest": hull_digest(asset),
    });
    if fields {
        v["fields"] = json!(hover_fields());
    }
    v
}
