// SPDX-License-Identifier: MPL-2.0
//! The comparison: align, check every channel sample and every metric, build the report.

use crate::align::align;
use crate::error::FeelError;
use crate::metrics::evaluate_metric;
use crate::recording::Recording;
use crate::report::{ChannelReport, FeelReport, MetricReport, RunSummary};
use crate::tolerance::FeelTolerance;

/// Compares the `after` run against the `before` run under `tol`.
///
/// Channel samples pass when `|after - before| <= abs + rel * |before|`; a channel passes when every
/// sample does, or when its root-mean-square error is within the spec's `rms`. A metric passes when
/// `|after - before| <= abs + rel * |before|`, or when neither run gives it a value. Channels and
/// metrics are reported sorted by name; the result depends only on the inputs.
///
/// # Errors
///
/// [`FeelError::Recording`] or [`FeelError::Tolerance`] when an input does not validate, and
/// [`FeelError::Compare`] when the runs cannot be aligned (see [`align`](fn@crate::align)) or a `MeanOver` span
/// leaves the compared samples.
pub fn compare(before: &Recording, after: &Recording, tol: &FeelTolerance) -> Result<FeelReport, FeelError> {
    before.validate()?;
    after.validate()?;
    tol.validate()?;
    let aligned = align(before, after, tol)?;
    let t = &aligned.t;

    let mut channels = Vec::with_capacity(tol.channels.len());
    for (name, spec) in tol.channels.iter() {
        let i = aligned
            .names
            .iter()
            .position(|n| n == name)
            .ok_or_else(|| FeelError::Compare(format!("channel {name:?} was not aligned")))?;
        let (b, a, unit) = (&aligned.before[i], &aligned.after[i], aligned.units[i]);
        let mut max_abs_err = 0.0;
        let mut at_t = t[0];
        let mut sum_sq = 0.0;
        let mut first_sample_failure_t = None;
        for ((&ti, &x), &y) in t.iter().zip(b).zip(a) {
            let err = (y - x).abs();
            if err > max_abs_err {
                max_abs_err = err;
                at_t = ti;
            }
            sum_sq += err * err;
            if first_sample_failure_t.is_none() && err > spec.abs + spec.rel * x.abs() {
                first_sample_failure_t = Some(ti);
            }
        }
        let rms = (sum_sq / t.len() as f64).sqrt();
        let pass = first_sample_failure_t.is_none() || spec.rms.is_some_and(|limit| rms <= limit);
        channels.push(ChannelReport {
            name: name.clone(),
            unit: unit.as_str(),
            abs: spec.abs,
            rel: spec.rel,
            rms_limit: spec.rms,
            max_abs_err,
            at_t,
            rms,
            first_sample_failure_t,
            pass,
        });
    }
    channels.sort_by(|x, y| x.name.cmp(&y.name));

    let mut metrics = Vec::with_capacity(tol.metrics.len());
    for spec in &tol.metrics {
        let (b, a) = aligned
            .columns(&spec.channel)
            .ok_or_else(|| FeelError::Compare(format!("channel {:?} was not aligned", spec.channel)))?;
        let in_metric = |e: FeelError| match e {
            FeelError::Compare(reason) => FeelError::Compare(format!("metric {:?}: {reason}", spec.name)),
            other => other,
        };
        let before_value = evaluate_metric(&spec.kind, t, b).map_err(in_metric)?;
        let after_value = evaluate_metric(&spec.kind, t, a).map_err(in_metric)?;
        let allowed = before_value.map(|x| spec.abs + spec.rel * x.abs());
        let delta = match (before_value, after_value) {
            (Some(x), Some(y)) => Some(y - x),
            _ => None,
        };
        let pass = match (before_value, after_value, delta, allowed) {
            (None, None, _, _) => true,
            (Some(_), Some(_), Some(d), Some(limit)) => d.abs() <= limit,
            _ => false,
        };
        metrics.push(MetricReport {
            name: spec.name.clone(),
            kind: spec.kind.as_str(),
            channel: spec.channel.clone(),
            before: before_value,
            after: after_value,
            delta,
            allowed,
            pass,
        });
    }
    metrics.sort_by(|x, y| x.name.cmp(&y.name));

    let first_failure_t = channels
        .iter()
        .filter(|c| !c.pass)
        .filter_map(|c| c.first_sample_failure_t)
        .reduce(f64::min);
    let pass = channels.iter().all(|c| c.pass) && metrics.iter().all(|m| m.pass);
    Ok(FeelReport {
        pass,
        before: summary(before),
        after: summary(after),
        alignment: aligned.used,
        channels,
        metrics,
        first_failure_t,
    })
}

fn summary(rec: &Recording) -> RunSummary {
    let meta = |key: &str| rec.meta_value(key).unwrap_or_default().to_string();
    RunSummary {
        game: meta("game"),
        scenario: meta("scenario"),
        build: meta("build"),
        rows: rec.rows.len(),
    }
}
