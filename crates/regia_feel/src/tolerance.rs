// SPDX-License-Identifier: MPL-2.0
//! The `.feeltol.ron` v1 tolerance spec (`docs/formats/feel-tolerance-v1.md`): how two recordings
//! are aligned, how far each channel may move per sample, and which feel metrics must hold.

use std::fmt;

use serde::de::{MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::error::FeelError;
use crate::recording::{MAX_CHANNELS, check_name};

/// The format name in the format registry (`cargo xtask check-formats`).
pub const FEEL_TOLERANCE_FORMAT: &str = "feel-tolerance";
/// The tolerance spec version this build reads and writes.
pub const FEEL_TOLERANCE_FORMAT_VERSION: u32 = 1;
/// Most metrics one spec may list.
pub const MAX_METRICS: usize = 1024;
/// Largest spec text, in bytes.
pub const MAX_TOLERANCE_BYTES: usize = 1 << 20;

/// Longest metric name, in bytes.
const MAX_METRIC_NAME_BYTES: usize = 128;

/// How the two recordings are put on one time axis before they are compared.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Alignment {
    /// The two time columns must be identical (same tick rate, same start, same length); anything
    /// else is a compare error. The strictest rule, for runs of the same fixed-step simulation.
    SameTicks,
    /// Both recordings are linearly interpolated onto the grid `start + k / hz` inside the overlap of
    /// their time ranges. For runs recorded at different rates or with jittered timestamps.
    Resample {
        /// Grid rate in samples per second; positive and finite.
        hz: f64,
    },
    /// The time columns must be identical; the after run may be shifted by a whole number of ticks
    /// (up to `max_lag_s`, rounded to ticks of the recordings' `tick_hz`). The lag that minimises the
    /// mean squared error of the first channel tolerance is used; ties go to the smallest |lag|, then
    /// to the negative lag. For runs whose input arrived a few ticks earlier or later.
    LagSearch {
        /// Largest shift tried, in seconds; finite and not negative.
        max_lag_s: f64,
    },
}

/// The per-sample tolerance of one channel.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelTolerance {
    /// Absolute allowance, in the channel's unit.
    pub abs: f64,
    /// Allowance relative to the before run's sample magnitude.
    pub rel: f64,
    /// When set, a channel whose root-mean-square error is at most this passes even if some sample
    /// exceeds `abs + rel * |before|`.
    #[serde(default)]
    pub rms: Option<f64>,
}

/// Channel tolerances by channel name, in the order the spec lists them. The order matters: the first
/// entry is the channel [`Alignment::LagSearch`] aligns on. A name may appear once.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ChannelTolerances(pub Vec<(String, ChannelTolerance)>);

impl ChannelTolerances {
    /// The tolerance of channel `name`.
    pub fn get(&self, name: &str) -> Option<&ChannelTolerance> {
        self.0.iter().find(|(n, _)| n == name).map(|(_, t)| t)
    }

    /// The entries in spec order.
    pub fn iter(&self) -> impl Iterator<Item = &(String, ChannelTolerance)> {
        self.0.iter()
    }

    /// The first entry's channel name.
    pub fn first_name(&self) -> Option<&str> {
        self.0.first().map(|(n, _)| n.as_str())
    }

    /// How many channels have a tolerance.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// True when no channel has a tolerance.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl Serialize for ChannelTolerances {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (name, tol) in &self.0 {
            map.serialize_entry(name, tol)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for ChannelTolerances {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct OrderedVisitor;
        impl<'de> Visitor<'de> for OrderedVisitor {
            type Value = ChannelTolerances;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a map of channel name to (abs, rel, rms)")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Self::Value, A::Error> {
                let mut entries: Vec<(String, ChannelTolerance)> = Vec::new();
                while let Some((name, tol)) = access.next_entry::<String, ChannelTolerance>()? {
                    if entries.iter().any(|(n, _)| *n == name) {
                        return Err(serde::de::Error::custom(format!(
                            "channel {name:?} appears twice"
                        )));
                    }
                    if entries.len() == MAX_CHANNELS {
                        return Err(serde::de::Error::custom(format!(
                            "more than {MAX_CHANNELS} channel tolerances"
                        )));
                    }
                    entries.push((name, tol));
                }
                Ok(ChannelTolerances(entries))
            }
        }
        deserializer.deserialize_map(OrderedVisitor)
    }
}

/// What a metric measures on one channel of the aligned, windowed samples. Durations are measured
/// from the first evaluated sample; spans (`MeanOver`) are absolute recording times.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum MetricKind {
    /// The largest value.
    Peak,
    /// The smallest value.
    Min,
    /// The last value.
    Final,
    /// Seconds until the signal first reaches `threshold` (from below when `rising`, from above
    /// otherwise), linearly interpolated between samples. No value when it never does.
    TimeToThreshold {
        /// The level to reach, in the channel's unit.
        threshold: f64,
        /// True to cross upwards, false to cross downwards.
        rising: bool,
    },
    /// Seconds until the signal enters `target ± band` for the last time and stays there, linearly
    /// interpolated at the band edge. 0 when it never leaves the band; no value when it ends outside.
    SettleTime {
        /// Half-width of the band; positive.
        band: f64,
        /// Centre of the band.
        target: f64,
    },
    /// How far the signal passes `target`, as a fraction of the step from the first sample to
    /// `target` (0 when it never passes). No value when the first sample is already `target`.
    Overshoot {
        /// The level the step heads for.
        target: f64,
    },
    /// The trapezoid-rule integral over time.
    Integral,
    /// The time average of the linear interpolant over `[from_s, to_s]` (absolute recording times).
    /// The span must lie inside the evaluated samples.
    MeanOver {
        /// Span start, seconds.
        from_s: f64,
        /// Span end, seconds; after `from_s`.
        to_s: f64,
    },
}

impl MetricKind {
    /// The kind's name in reports: `peak`, `min`, `final`, `time_to_threshold`, `settle_time`,
    /// `overshoot`, `integral` or `mean_over`.
    pub fn as_str(&self) -> &'static str {
        match self {
            MetricKind::Peak => "peak",
            MetricKind::Min => "min",
            MetricKind::Final => "final",
            MetricKind::TimeToThreshold { .. } => "time_to_threshold",
            MetricKind::SettleTime { .. } => "settle_time",
            MetricKind::Overshoot { .. } => "overshoot",
            MetricKind::Integral => "integral",
            MetricKind::MeanOver { .. } => "mean_over",
        }
    }
}

/// One named metric: measured on the before and the after run, it passes when
/// `|after - before| <= abs + rel * |before|`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetricSpec {
    /// Unique in the spec; reports sort and name metrics by it.
    pub name: String,
    /// What is measured.
    pub kind: MetricKind,
    /// The channel it is measured on.
    pub channel: String,
    /// Absolute allowance, in the metric's unit.
    pub abs: f64,
    /// Allowance relative to the before run's value.
    pub rel: f64,
}

/// A parsed `.feeltol.ron`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeelTolerance {
    /// Always [`FEEL_TOLERANCE_FORMAT_VERSION`].
    pub format_version: u32,
    /// How the recordings are put on one time axis.
    pub alignment: Alignment,
    /// When set, only aligned samples with `from <= t <= to` (absolute recording time) are compared.
    #[serde(default)]
    pub window: Option<(f64, f64)>,
    /// Per-sample channel tolerances, in spec order.
    #[serde(default)]
    pub channels: ChannelTolerances,
    /// Feel metrics.
    #[serde(default)]
    pub metrics: Vec<MetricSpec>,
}

/// The lenient first read that finds the version before the strict parse.
#[derive(Deserialize)]
struct VersionPeek {
    format_version: u32,
}

impl FeelTolerance {
    /// A spec with `alignment` and nothing else.
    pub fn new(alignment: Alignment) -> Self {
        Self {
            format_version: FEEL_TOLERANCE_FORMAT_VERSION,
            alignment,
            window: None,
            channels: ChannelTolerances::default(),
            metrics: Vec::new(),
        }
    }

    /// Parses and validates a `.feeltol.ron` text. The version is read first, so a newer spec is
    /// refused by version rather than by an unknown field.
    ///
    /// # Errors
    ///
    /// [`FeelError::ToleranceVersion`] for another `format_version`, [`FeelError::Tolerance`] for a
    /// parse error, an unknown field, a duplicate name or a value out of range.
    pub fn from_ron_str(text: &str) -> Result<Self, FeelError> {
        if text.len() > MAX_TOLERANCE_BYTES {
            return Err(FeelError::Tolerance(format!(
                "text is {} bytes, at most {MAX_TOLERANCE_BYTES}",
                text.len()
            )));
        }
        if let Ok(peek) = ron::from_str::<VersionPeek>(text)
            && peek.format_version != FEEL_TOLERANCE_FORMAT_VERSION
        {
            return Err(FeelError::ToleranceVersion {
                found: peek.format_version,
            });
        }
        let doc: Self = ron::from_str(text).map_err(|e| FeelError::Tolerance(e.to_string()))?;
        doc.validate()?;
        Ok(doc)
    }

    /// The canonical text: every field written, fixed order, `\n` line endings.
    ///
    /// # Errors
    ///
    /// [`FeelError::Tolerance`] when the spec does not validate, serialization fails, or the text is
    /// longer than [`MAX_TOLERANCE_BYTES`] (RON writes every `f64` in full decimal, so a spec of valid
    /// but extreme values can outgrow the limit the reader enforces).
    pub fn to_ron_string(&self) -> Result<String, FeelError> {
        self.validate()?;
        let pretty: ron::ser::PrettyConfig = Default::default();
        let pretty = pretty.new_line("\n");
        let text =
            ron::ser::to_string_pretty(self, pretty).map_err(|e| FeelError::Tolerance(e.to_string()))?;
        if text.len() > MAX_TOLERANCE_BYTES {
            return Err(FeelError::Tolerance(format!(
                "canonical text is {} bytes, at most {MAX_TOLERANCE_BYTES}",
                text.len()
            )));
        }
        Ok(text)
    }

    /// Checks every value's range; the message names the field.
    ///
    /// # Errors
    ///
    /// [`FeelError::ToleranceVersion`] or [`FeelError::Tolerance`].
    pub fn validate(&self) -> Result<(), FeelError> {
        let bad = |reason: String| Err(FeelError::Tolerance(reason));
        if self.format_version != FEEL_TOLERANCE_FORMAT_VERSION {
            return Err(FeelError::ToleranceVersion {
                found: self.format_version,
            });
        }
        match self.alignment {
            Alignment::SameTicks => {}
            Alignment::Resample { hz } => {
                if !(hz.is_finite() && hz > 0.0) {
                    return bad(format!("alignment Resample hz {hz} must be positive and finite"));
                }
            }
            Alignment::LagSearch { max_lag_s } => {
                if !(max_lag_s.is_finite() && max_lag_s >= 0.0) {
                    return bad(format!(
                        "alignment LagSearch max_lag_s {max_lag_s} must be finite and >= 0"
                    ));
                }
                if self.channels.is_empty() {
                    return bad("alignment LagSearch aligns on the first channel tolerance; add one".into());
                }
            }
        }
        if let Some((from, to)) = self.window
            && !(from.is_finite() && to.is_finite() && from < to)
        {
            return bad(format!("window ({from}, {to}) must be finite with from < to"));
        }
        if self.channels.len() > MAX_CHANNELS {
            return bad(format!(
                "{} channel tolerances, at most {MAX_CHANNELS}",
                self.channels.len()
            ));
        }
        for (i, (name, tol)) in self.channels.iter().enumerate() {
            check_name("channel name", name).map_err(FeelError::Tolerance)?;
            if self.channels.0[..i].iter().any(|(n, _)| n == name) {
                return bad(format!("channel {name:?} appears twice"));
            }
            check_allowance(&format!("channels[{name:?}]"), tol.abs, tol.rel)?;
            if let Some(rms) = tol.rms
                && !(rms.is_finite() && rms >= 0.0)
            {
                return bad(format!("channels[{name:?}].rms {rms} must be finite and >= 0"));
            }
        }
        if self.metrics.len() > MAX_METRICS {
            return bad(format!("{} metrics, at most {MAX_METRICS}", self.metrics.len()));
        }
        for (i, metric) in self.metrics.iter().enumerate() {
            let name = &metric.name;
            if name.is_empty() || name.len() > MAX_METRIC_NAME_BYTES || name.chars().any(char::is_control) {
                return bad(format!(
                    "metric name {name:?} must be 1 to {MAX_METRIC_NAME_BYTES} bytes without control characters"
                ));
            }
            if self.metrics[..i].iter().any(|m| m.name == *name) {
                return bad(format!("metric {name:?} appears twice"));
            }
            check_name("channel name", &metric.channel)
                .map_err(|e| FeelError::Tolerance(format!("metric {name:?}: {e}")))?;
            check_allowance(&format!("metric {name:?}"), metric.abs, metric.rel)?;
            match metric.kind {
                MetricKind::Peak | MetricKind::Min | MetricKind::Final | MetricKind::Integral => {}
                MetricKind::TimeToThreshold { threshold, .. } => {
                    if !threshold.is_finite() {
                        return bad(format!("metric {name:?} threshold must be finite"));
                    }
                }
                MetricKind::SettleTime { band, target } => {
                    if !(band.is_finite() && band > 0.0 && target.is_finite()) {
                        return bad(format!("metric {name:?} band must be positive and target finite"));
                    }
                }
                MetricKind::Overshoot { target } => {
                    if !target.is_finite() {
                        return bad(format!("metric {name:?} target must be finite"));
                    }
                }
                MetricKind::MeanOver { from_s, to_s } => {
                    if !(from_s.is_finite() && to_s.is_finite() && from_s < to_s) {
                        return bad(format!("metric {name:?} span must be finite with from_s < to_s"));
                    }
                }
            }
        }
        Ok(())
    }
}

fn check_allowance(what: &str, abs: f64, rel: f64) -> Result<(), FeelError> {
    if !(abs.is_finite() && abs >= 0.0 && rel.is_finite() && rel >= 0.0) {
        return Err(FeelError::Tolerance(format!(
            "{what}: abs {abs} and rel {rel} must be finite and >= 0"
        )));
    }
    Ok(())
}

/// The format fingerprint for the format registry: the v1 document shape. A change to the shape
/// changes this text, and `cargo xtask check-formats` then asks for a version bump.
pub fn feel_tolerance_schema_fingerprint() -> String {
    format!(
        "{FEEL_TOLERANCE_FORMAT} v{FEEL_TOLERANCE_FORMAT_VERSION}: ron struct deny_unknown_fields {{ \
         format_version: u32, alignment: enum {{ SameTicks, Resample {{ hz: f64 }}, LagSearch {{ max_lag_s: f64 }} }}, \
         window: Option<(f64, f64)> default None, \
         channels: ordered map<string, {{ abs: f64, rel: f64, rms: Option<f64> default None }}> default empty, \
         metrics: list<{{ name: string, kind: enum {{ Peak, Min, Final, TimeToThreshold {{ threshold: f64, rising: bool }}, \
         SettleTime {{ band: f64, target: f64 }}, Overshoot {{ target: f64 }}, Integral, \
         MeanOver {{ from_s: f64, to_s: f64 }} }}, channel: string, abs: f64, rel: f64 }}> default empty }}; \
         at most {MAX_CHANNELS} channels, {MAX_METRICS} metrics, {MAX_TOLERANCE_BYTES} bytes"
    )
}

/// Earlier tolerance versions this build migrates: none, v1 is the first.
pub fn feel_tolerance_migration_sources() -> Vec<u32> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    const SPEC: &str = r#"(
        format_version: 1,
        alignment: LagSearch(max_lag_s: 0.1),
        window: Some((0.5, 9.5)),
        channels: {
            "yaw_rate": (abs: 0.01, rel: 0.0),
            "speed": (abs: 0.05, rel: 0.01, rms: Some(0.02)),
        },
        metrics: [
            (name: "top_speed", kind: Peak, channel: "speed", abs: 0.0, rel: 0.02),
            (name: "zero_to_ten", kind: TimeToThreshold(threshold: 10.0, rising: true), channel: "speed", abs: 0.05, rel: 0.0),
            (name: "settle", kind: SettleTime(band: 0.2, target: 20.0), channel: "speed", abs: 0.1, rel: 0.0),
            (name: "cruise", kind: MeanOver(from_s: 5.0, to_s: 9.0), channel: "speed", abs: 0.0, rel: 0.01),
        ],
    )"#;

    #[test]
    fn spec_parses_in_authored_order_and_round_trips() {
        let tol = FeelTolerance::from_ron_str(SPEC).unwrap();
        assert_eq!(tol.channels.first_name(), Some("yaw_rate"));
        assert_eq!(tol.channels.get("speed").and_then(|t| t.rms), Some(0.02));
        assert_eq!(tol.metrics.len(), 4);
        assert_eq!(tol.window, Some((0.5, 9.5)));
        let text = tol.to_ron_string().unwrap();
        let back = FeelTolerance::from_ron_str(&text).unwrap();
        assert_eq!(back, tol);
        assert_eq!(back.to_ron_string().unwrap(), text);
    }

    #[test]
    fn minimal_spec_defaults_the_rest() {
        let tol = FeelTolerance::from_ron_str("(format_version: 1, alignment: SameTicks)").unwrap();
        assert_eq!(tol, FeelTolerance::new(Alignment::SameTicks));
    }

    #[test]
    fn other_versions_are_refused_by_version() {
        let text = SPEC.replace("format_version: 1", "format_version: 2");
        assert_eq!(
            FeelTolerance::from_ron_str(&text),
            Err(FeelError::ToleranceVersion { found: 2 })
        );
        // A newer spec with a field this build does not know is still refused by version.
        let text = "(format_version: 2, alignment: SameTicks, wobble: 3)";
        assert_eq!(
            FeelTolerance::from_ron_str(text),
            Err(FeelError::ToleranceVersion { found: 2 })
        );
    }

    fn refused(text: &str) -> String {
        match FeelTolerance::from_ron_str(text) {
            Err(FeelError::Tolerance(reason)) => reason,
            other => panic!("expected a tolerance error, got {other:?}"),
        }
    }

    #[test]
    fn unknown_fields_are_refused() {
        refused("(format_version: 1, alignment: SameTicks, wobble: 3)");
        refused(&SPEC.replace("rms: Some(0.02)", "rms: Some(0.02), slack: 1.0"));
        refused(&SPEC.replace("max_lag_s: 0.1", "max_lag_s: 0.1, step: 1"));
        refused(&SPEC.replace("rising: true", "rising: true, hysteresis: 0.1"));
        refused(&SPEC.replace("rel: 0.02)", "rel: 0.02, weight: 1)"));
        refused(&SPEC.replace("kind: Peak", "kind: Wobble"));
        refused("(alignment: SameTicks)");
    }

    #[test]
    fn duplicates_and_ranges_are_refused() {
        let reason = refused(&SPEC.replace("\"speed\": (abs: 0.05", "\"yaw_rate\": (abs: 0.05"));
        assert!(reason.contains("twice"), "{reason}");
        let reason = refused(&SPEC.replace("name: \"cruise\"", "name: \"settle\""));
        assert!(reason.contains("twice"), "{reason}");
        refused(&SPEC.replace("abs: 0.01, rel: 0.0)", "abs: -0.01, rel: 0.0)"));
        refused(&SPEC.replace("max_lag_s: 0.1", "max_lag_s: -1.0"));
        refused(&SPEC.replace("Some((0.5, 9.5))", "Some((9.5, 0.5))"));
        refused(&SPEC.replace("band: 0.2", "band: 0.0"));
        refused(&SPEC.replace("from_s: 5.0, to_s: 9.0", "from_s: 9.0, to_s: 9.0"));
        refused(&SPEC.replace("rms: Some(0.02)", "rms: Some(-1.0)"));
        refused(&SPEC.replace("\"yaw_rate\"", "\"yaw rate\""));
        refused(&SPEC.replace("rel: 0.02)", "rel: inf)"));
        refused("(format_version: 1, alignment: Resample(hz: 0.0))");
        let reason = refused("(format_version: 1, alignment: LagSearch(max_lag_s: 0.1))");
        assert!(reason.contains("first channel"), "{reason}");
    }

    #[test]
    fn oversized_text_is_refused() {
        let text = format!("{SPEC}{}", " ".repeat(MAX_TOLERANCE_BYTES));
        refused(&text);
    }

    #[test]
    fn writer_refuses_text_the_reader_would_refuse() {
        // RON writes each f64 in full decimal: 1e308 is 309 digits and `.0`. A spec of MAX_METRICS
        // `MeanOver` metrics with such values validates, yet its canonical text is about 1.4 MiB, past
        // the reader's limit.
        let mut tol = FeelTolerance::new(Alignment::SameTicks);
        for i in 0..MAX_METRICS {
            tol.metrics.push(MetricSpec {
                name: format!("m{i}"),
                kind: MetricKind::MeanOver {
                    from_s: -1e308,
                    to_s: 1e308,
                },
                channel: "speed".into(),
                abs: 1e308,
                rel: 1e308,
            });
        }
        assert!(tol.validate().is_ok());
        match tol.to_ron_string() {
            Ok(text) => panic!(
                "the writer produced {} bytes; the reader refuses more than {MAX_TOLERANCE_BYTES}",
                text.len()
            ),
            Err(e) => assert_eq!(e.code(), "feel_tolerance_invalid", "{e}"),
        }
        // A spec of ordinary size still writes and reads back.
        tol.metrics.truncate(4);
        let text = tol.to_ron_string().expect("a small spec writes");
        assert_eq!(FeelTolerance::from_ron_str(&text).expect("and reads back"), tol);
    }

    #[test]
    fn kind_names_are_stable() {
        assert_eq!(
            MetricKind::SettleTime {
                band: 1.0,
                target: 0.0
            }
            .as_str(),
            "settle_time"
        );
        assert_eq!(MetricKind::Integral.as_str(), "integral");
    }
}
