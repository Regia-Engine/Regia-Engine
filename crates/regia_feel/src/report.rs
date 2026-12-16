// SPDX-License-Identifier: MPL-2.0
//! The result of [`compare`](fn@crate::compare): per-channel errors, per-metric before/after values, the
//! alignment used and the verdict, as byte-stable JSON and as a text summary that leads with failures.

use std::io::Write;

use crate::align::AlignmentUsed;
use crate::error::FeelError;
use crate::json::{Obj, array, number, opt_number, string};

/// The report's name in its own JSON (`"format"`).
pub const FEEL_REPORT_FORMAT: &str = "feel-report";
/// The report JSON layout version (`"version"`).
pub const FEEL_REPORT_VERSION: u32 = 1;

/// Which run a recording came from, from its `meta` lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunSummary {
    /// `meta game`.
    pub game: String,
    /// `meta scenario`.
    pub scenario: String,
    /// `meta build`.
    pub build: String,
    /// Rows in the recording, before alignment.
    pub rows: usize,
}

/// One channel's per-sample comparison.
#[derive(Debug, Clone, PartialEq)]
pub struct ChannelReport {
    /// The channel.
    pub name: String,
    /// Its unit spelling.
    pub unit: &'static str,
    /// The spec's absolute allowance.
    pub abs: f64,
    /// The spec's relative allowance.
    pub rel: f64,
    /// The spec's RMS limit.
    pub rms_limit: Option<f64>,
    /// Largest `|after - before|` over the compared samples.
    pub max_abs_err: f64,
    /// Time of the first sample with that error.
    pub at_t: f64,
    /// Root-mean-square of `after - before`.
    pub rms: f64,
    /// Time of the first sample with `|after - before| > abs + rel * |before|`, if any.
    pub first_sample_failure_t: Option<f64>,
    /// Every sample within allowance, or the RMS within `rms_limit`.
    pub pass: bool,
}

/// One metric on both runs.
#[derive(Debug, Clone, PartialEq)]
pub struct MetricReport {
    /// The metric's name from the spec.
    pub name: String,
    /// Its kind's name ([`crate::MetricKind::as_str`]).
    pub kind: &'static str,
    /// The channel it was measured on.
    pub channel: String,
    /// The before run's value; `None` when the metric has no value (a threshold never reached).
    pub before: Option<f64>,
    /// The after run's value.
    pub after: Option<f64>,
    /// `after - before` when both have a value.
    pub delta: Option<f64>,
    /// `abs + rel * |before|` when the before run has a value.
    pub allowed: Option<f64>,
    /// `|delta| <= allowed`, or both runs without a value.
    pub pass: bool,
}

/// The outcome of comparing two runs.
#[derive(Debug, Clone, PartialEq)]
pub struct FeelReport {
    /// Every channel and every metric passed.
    pub pass: bool,
    /// The before run.
    pub before: RunSummary,
    /// The after run.
    pub after: RunSummary,
    /// How the runs were aligned.
    pub alignment: AlignmentUsed,
    /// Channels, sorted by name.
    pub channels: Vec<ChannelReport>,
    /// Metrics, sorted by name.
    pub metrics: Vec<MetricReport>,
    /// The earliest [`ChannelReport::first_sample_failure_t`] among failing channels.
    pub first_failure_t: Option<f64>,
}

impl FeelReport {
    /// Names of the failing metrics, sorted.
    pub fn failing_metrics(&self) -> Vec<&str> {
        self.metrics
            .iter()
            .filter(|m| !m.pass)
            .map(|m| m.name.as_str())
            .collect()
    }

    /// Names of the failing channels, sorted.
    pub fn failing_channels(&self) -> Vec<&str> {
        self.channels
            .iter()
            .filter(|c| !c.pass)
            .map(|c| c.name.as_str())
            .collect()
    }

    /// The report as JSON: keys in alphabetical order, two-space indentation, numbers in shortest
    /// round-trip form, a trailing newline. The same report gives the same bytes on every target.
    pub fn to_json(&self) -> String {
        let mut out = String::new();
        let mut root = Obj::open(&mut out, 0);
        let depth = root.depth();
        run_json(root.key("after"), depth, &self.after);
        {
            let a = &self.alignment;
            let mut obj = Obj::open(root.key("alignment"), depth);
            number(obj.key("from_t"), a.from_t);
            opt_number(obj.key("hz"), a.hz);
            string(obj.key("kind"), a.kind.as_str());
            number(obj.key("lag_s"), a.lag_s);
            obj.key("lag_ticks").push_str(&a.lag_ticks.to_string());
            obj.key("samples").push_str(&a.samples.to_string());
            number(obj.key("to_t"), a.to_t);
            obj.close();
        }
        run_json(root.key("before"), depth, &self.before);
        array(root.key("channels"), depth, &self.channels, |out, d, c| {
            let mut obj = Obj::open(out, d);
            number(obj.key("abs"), c.abs);
            number(obj.key("at_t"), c.at_t);
            opt_number(obj.key("first_sample_failure_t"), c.first_sample_failure_t);
            number(obj.key("max_abs_err"), c.max_abs_err);
            string(obj.key("name"), &c.name);
            obj.key("pass").push_str(bool_str(c.pass));
            number(obj.key("rel"), c.rel);
            number(obj.key("rms"), c.rms);
            opt_number(obj.key("rms_limit"), c.rms_limit);
            string(obj.key("unit"), c.unit);
            obj.close();
        });
        opt_number(root.key("first_failure_t"), self.first_failure_t);
        string(root.key("format"), FEEL_REPORT_FORMAT);
        array(root.key("metrics"), depth, &self.metrics, |out, d, m| {
            let mut obj = Obj::open(out, d);
            opt_number(obj.key("after"), m.after);
            opt_number(obj.key("allowed"), m.allowed);
            opt_number(obj.key("before"), m.before);
            string(obj.key("channel"), &m.channel);
            opt_number(obj.key("delta"), m.delta);
            string(obj.key("kind"), m.kind);
            string(obj.key("name"), &m.name);
            obj.key("pass").push_str(bool_str(m.pass));
            obj.close();
        });
        root.key("pass").push_str(bool_str(self.pass));
        root.key("version").push_str(&FEEL_REPORT_VERSION.to_string());
        root.close();
        out.push('\n');
        out
    }

    /// Writes [`FeelReport::to_json`] to `out`.
    ///
    /// # Errors
    ///
    /// [`FeelError::Io`] when `out` fails.
    pub fn write_json(&self, out: &mut impl Write) -> Result<(), FeelError> {
        out.write_all(self.to_json().as_bytes())
            .map_err(|e| FeelError::Io(e.to_string()))
    }

    /// A text summary: the verdict, the runs, the alignment, then failing metrics, failing channels,
    /// passing metrics and passing channels, each group sorted by name.
    pub fn to_text(&self) -> String {
        let mut out = String::new();
        let failed_metrics = self.metrics.iter().filter(|m| !m.pass).count();
        let failed_channels = self.channels.iter().filter(|c| !c.pass).count();
        out.push_str(&format!(
            "feel compare: {} ({failed_metrics} of {} metrics and {failed_channels} of {} channels failed)\n",
            if self.pass { "PASS" } else { "FAIL" },
            self.metrics.len(),
            self.channels.len(),
        ));
        out.push_str(&format!("before: {}\n", run_text(&self.before)));
        out.push_str(&format!("after: {}\n", run_text(&self.after)));
        let a = &self.alignment;
        out.push_str(&format!("alignment: {}", a.kind.as_str()));
        if let Some(hz) = a.hz {
            out.push_str(&format!(" at {} Hz", num(hz)));
        }
        if a.kind == crate::align::AlignKind::LagSearch {
            out.push_str(&format!(" lag {} ticks ({} s)", a.lag_ticks, num(a.lag_s)));
        }
        out.push_str(&format!(
            ", {} samples, t {}..{}\n",
            a.samples,
            num(a.from_t),
            num(a.to_t)
        ));
        if let Some(t) = self.first_failure_t {
            out.push_str(&format!("first failure: t {}\n", num(t)));
        }
        for pass in [false, true] {
            for m in self.metrics.iter().filter(|m| m.pass == pass) {
                out.push_str(&format!(
                    "{} metric {} ({} of {}): before {} after {} delta {} allowed {}\n",
                    verdict(m.pass),
                    m.name,
                    m.kind,
                    m.channel,
                    opt_num(m.before),
                    opt_num(m.after),
                    opt_num(m.delta),
                    opt_num(m.allowed),
                ));
            }
            for c in self.channels.iter().filter(|c| c.pass == pass) {
                out.push_str(&format!(
                    "{} channel {} ({}): max |err| {} at t {}, rms {}",
                    verdict(c.pass),
                    c.name,
                    c.unit,
                    num(c.max_abs_err),
                    num(c.at_t),
                    num(c.rms),
                ));
                if let Some(t) = c.first_sample_failure_t {
                    out.push_str(&format!(", first sample over allowance at t {}", num(t)));
                }
                out.push('\n');
            }
        }
        out
    }
}

fn run_json(out: &mut String, depth: usize, run: &RunSummary) {
    let mut obj = Obj::open(out, depth);
    string(obj.key("build"), &run.build);
    string(obj.key("game"), &run.game);
    obj.key("rows").push_str(&run.rows.to_string());
    string(obj.key("scenario"), &run.scenario);
    obj.close();
}

fn run_text(run: &RunSummary) -> String {
    format!(
        "{} / {} build {} ({} rows)",
        run.game, run.scenario, run.build, run.rows
    )
}

fn bool_str(b: bool) -> &'static str {
    if b { "true" } else { "false" }
}

fn verdict(pass: bool) -> &'static str {
    if pass { "PASS" } else { "FAIL" }
}

fn num(v: f64) -> String {
    let mut out = String::new();
    number(&mut out, v);
    out
}

fn opt_num(v: Option<f64>) -> String {
    v.map_or_else(|| "none".to_string(), num)
}
