// SPDX-License-Identifier: MPL-2.0
//! Feel metrics of one sampled signal `(t, v)` (textbook step-response measures: rise time to a
//! threshold, settling time into a band, percent overshoot; plus extremes, final value, trapezoid
//! integral and a time average).
//!
//! Every function takes the time column and the value column of equal length, `t` strictly
//! increasing, and uses only `+ - * /` and comparisons so results are bit-identical on every target.
//! Durations are measured from `t[0]`.

use crate::align::lerp_at;
use crate::error::FeelError;
use crate::tolerance::MetricKind;

/// The largest value, or `None` for no samples.
pub fn peak(v: &[f64]) -> Option<f64> {
    v.iter().copied().reduce(f64::max)
}

/// The smallest value, or `None` for no samples.
pub fn min_value(v: &[f64]) -> Option<f64> {
    v.iter().copied().reduce(f64::min)
}

/// The last value, or `None` for no samples.
pub fn final_value(v: &[f64]) -> Option<f64> {
    v.last().copied()
}

/// Seconds from `t[0]` until `v` first reaches `threshold`: the first sample with
/// `v >= threshold` when `rising` (`v <= threshold` otherwise), with the crossing linearly
/// interpolated between it and the sample before. 0 when the first sample already has reached it;
/// `None` when no sample does.
pub fn time_to_threshold(t: &[f64], v: &[f64], threshold: f64, rising: bool) -> Option<f64> {
    let reached = |x: f64| if rising { x >= threshold } else { x <= threshold };
    let i = v.iter().position(|&x| reached(x))?;
    if i == 0 {
        return Some(0.0);
    }
    let frac = (threshold - v[i - 1]) / (v[i] - v[i - 1]);
    let crossing = t[i - 1] + frac * (t[i] - t[i - 1]);
    Some(crossing - t[0])
}

/// Seconds from `t[0]` until `v` enters `target ± band` for the last time: the band edge crossing
/// after the last out-of-band sample, linearly interpolated. 0 when no sample leaves the band; `None`
/// when the last sample is outside it (the signal has not settled) or there are no samples.
pub fn settle_time(t: &[f64], v: &[f64], band: f64, target: f64) -> Option<f64> {
    let inside = |x: f64| (x - target).abs() <= band;
    if !inside(*v.last()?) {
        return None;
    }
    let Some(j) = v.iter().rposition(|&x| !inside(x)) else {
        return Some(0.0);
    };
    let edge = if v[j] > target {
        target + band
    } else {
        target - band
    };
    let frac = (edge - v[j]) / (v[j + 1] - v[j]);
    let crossing = t[j] + frac * (t[j + 1] - t[j]);
    Some(crossing - t[0])
}

/// How far `v` passes `target`, as a fraction of the step `target - v[0]`: for a rising step
/// `max(0, peak - target) / step`, for a falling step `max(0, target - min) / -step`. `None` when the
/// step is 0 or there are no samples.
pub fn overshoot(v: &[f64], target: f64) -> Option<f64> {
    let step = target - v.first()?;
    if step > 0.0 {
        Some((peak(v)? - target).max(0.0) / step)
    } else if step < 0.0 {
        Some((target - min_value(v)?).max(0.0) / -step)
    } else {
        None
    }
}

/// The trapezoid-rule integral of `v` over `t`: 0 for one sample, `None` for none.
pub fn integral(t: &[f64], v: &[f64]) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    let mut sum = 0.0;
    for (tw, vw) in t.windows(2).zip(v.windows(2)) {
        sum += (vw[0] + vw[1]) * 0.5 * (tw[1] - tw[0]);
    }
    Some(sum)
}

/// The time average of the linear interpolant of `(t, v)` over `[from, to]`, which must lie inside
/// `[t[0], t[last]]` with `from < to`.
///
/// # Errors
///
/// [`FeelError::Compare`] when the span is empty or leaves the sampled range.
pub fn mean_over(t: &[f64], v: &[f64], from: f64, to: f64) -> Result<f64, FeelError> {
    let (Some(&first), Some(&last)) = (t.first(), t.last()) else {
        return Err(FeelError::Compare("mean_over has no samples".into()));
    };
    if !(from < to && from >= first && to <= last) {
        return Err(FeelError::Compare(format!(
            "mean_over span {from}..{to} is not inside the compared samples {first}..{last}"
        )));
    }
    let mut area = 0.0;
    for i in 0..t.len() - 1 {
        let a = t[i].max(from);
        let b = t[i + 1].min(to);
        if b > a {
            let va = lerp_at(t, v, i, a);
            let vb = lerp_at(t, v, i, b);
            area += (va + vb) * 0.5 * (b - a);
        }
    }
    Ok(area / (to - from))
}

/// Evaluates `kind` on `(t, v)`. `Ok(None)` is a metric with no value (a threshold never reached, a
/// signal that never settles, no step to overshoot).
///
/// # Errors
///
/// [`FeelError::Compare`] when a `MeanOver` span leaves the samples.
pub fn evaluate_metric(kind: &MetricKind, t: &[f64], v: &[f64]) -> Result<Option<f64>, FeelError> {
    Ok(match *kind {
        MetricKind::Peak => peak(v),
        MetricKind::Min => min_value(v),
        MetricKind::Final => final_value(v),
        MetricKind::TimeToThreshold { threshold, rising } => time_to_threshold(t, v, threshold, rising),
        MetricKind::SettleTime { band, target } => settle_time(t, v, band, target),
        MetricKind::Overshoot { target } => overshoot(v, target),
        MetricKind::Integral => integral(t, v),
        MetricKind::MeanOver { from_s, to_s } => Some(mean_over(t, v, from_s, to_s)?),
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    /// `n` samples at `hz` from 0.
    fn grid(n: usize, hz: f64) -> Vec<f64> {
        (0..n).map(|i| i as f64 / hz).collect()
    }

    #[test]
    fn unit_step() {
        // 0 before t = 1, 1 from t = 1 on, at 100 Hz over 3 s.
        let hz = 100.0;
        let t = grid(301, hz);
        let v: Vec<f64> = t.iter().map(|&t| if t < 1.0 { 0.0 } else { 1.0 }).collect();
        assert_eq!(peak(&v), Some(1.0));
        assert_eq!(min_value(&v), Some(0.0));
        assert_eq!(final_value(&v), Some(1.0));
        assert_eq!(overshoot(&v, 1.0), Some(0.0));
        // The step lands between the samples at 0.99 and 1.0; the crossing is within one tick of 1.
        let rise = time_to_threshold(&t, &v, 0.5, true).unwrap();
        assert!((rise - 1.0).abs() <= 1.0 / hz, "{rise}");
        let settle = settle_time(&t, &v, 0.02, 1.0).unwrap();
        assert!((settle - 1.0).abs() <= 1.0 / hz, "{settle}");
        // The integral of the step over [0, 3] is 2; the trapezoid over the jump adds half a tick.
        let area = integral(&t, &v).unwrap();
        assert!((area - 2.0).abs() <= 1.0 / hz, "{area}");
        assert_eq!(time_to_threshold(&t, &v, 1.5, true), None);
        assert_eq!(time_to_threshold(&t, &v, 0.5, false), Some(0.0));
    }

    #[test]
    fn first_order_lag() {
        // v = 1 - e^(-t/tau): reaches 1 - 1/e at t = tau and the 2 % band at tau * ln 50.
        let tau = 0.25;
        let hz = 240.0;
        let t = grid(1201, hz);
        let v: Vec<f64> = t.iter().map(|&t| 1.0 - (-t / tau).exp()).collect();
        let t63 = time_to_threshold(&t, &v, 1.0 - (-1.0_f64).exp(), true).unwrap();
        assert!((t63 - tau).abs() <= 1.0 / hz, "time to 63 % {t63}, tau {tau}");
        let settle = settle_time(&t, &v, 0.02, 1.0).unwrap();
        let expected = tau * 50.0_f64.ln();
        assert!(
            (settle - expected).abs() <= 1.0 / hz,
            "settle {settle}, expected {expected}"
        );
        // A first-order lag never overshoots.
        assert_eq!(overshoot(&v, 1.0), Some(0.0));
        // The falling mirror: 1 - v reaches 1/e at tau.
        let w: Vec<f64> = v.iter().map(|x| 1.0 - x).collect();
        let fall = time_to_threshold(&t, &w, (-1.0_f64).exp(), false).unwrap();
        assert!((fall - tau).abs() <= 1.0 / hz, "{fall}");
    }

    /// The underdamped second-order step response
    /// `1 - e^(-zeta w t) (cos(wd t) + zeta / sqrt(1 - zeta^2) sin(wd t))`, `wd = w sqrt(1 - zeta^2)`.
    fn damped(t: f64, zeta: f64, w: f64) -> f64 {
        let root = (1.0 - zeta * zeta).sqrt();
        let wd = w * root;
        1.0 - (-zeta * w * t).exp() * ((wd * t).cos() + zeta / root * (wd * t).sin())
    }

    #[test]
    fn damped_sine_overshoot_and_settle() {
        let zeta = 0.3;
        let w = 2.0 * std::f64::consts::PI;
        let hz = 1000.0;
        let t = grid(5001, hz);
        let v: Vec<f64> = t.iter().map(|&t| damped(t, zeta, w)).collect();
        let root = (1.0 - zeta * zeta).sqrt();
        // Percent overshoot of a second-order system: e^(-pi zeta / sqrt(1 - zeta^2)).
        let expected = (-std::f64::consts::PI * zeta / root).exp();
        let measured = overshoot(&v, 1.0).unwrap();
        assert!(
            (measured - expected).abs() < 1e-4,
            "overshoot {measured}, expected {expected}"
        );
        // The first peak is at pi / wd.
        let peak_t = t[v
            .iter()
            .enumerate()
            .fold(0, |b, (i, x)| if *x > v[b] { i } else { b })];
        assert!((peak_t - std::f64::consts::PI / (w * root)).abs() <= 1.0 / hz);
        // Settling: the envelope e^(-zeta w t) / sqrt(1 - zeta^2) bounds the error, so the response is
        // inside a 2 % band by the time the envelope is; the reported time is the interpolated edge
        // after the last sample outside the band.
        let band = 0.02;
        let settle = settle_time(&t, &v, band, 1.0).unwrap();
        let envelope = -(band * root).ln() / (zeta * w);
        assert!(
            settle <= envelope + 1.0 / hz,
            "settle {settle}, envelope bound {envelope}"
        );
        let last_out = v.iter().rposition(|x| (x - 1.0).abs() > band).unwrap();
        assert!(t[last_out] <= settle && settle <= t[last_out + 1], "{settle}");
        // The error's local maxima are the response peaks at k pi / wd, of size
        // e^(-k pi zeta / sqrt(1 - zeta^2)): 0.052 at k = 3 (outside the band), 0.019 at k = 4 (inside),
        // so the last entry into the band lies between those two peaks.
        let half_period = std::f64::consts::PI / (w * root);
        assert!(
            settle > 3.0 * half_period && settle < 4.0 * half_period,
            "settle {settle}"
        );
        // Cut before the signal settles: no value.
        assert_eq!(settle_time(&t[..200], &v[..200], band, 1.0), None);
    }

    #[test]
    fn ramp_integral_and_mean() {
        // v = 2t over [0, 3]: the trapezoid rule is exact for a line.
        let t = grid(31, 10.0);
        let v: Vec<f64> = t.iter().map(|t| 2.0 * t).collect();
        let area = integral(&t, &v).unwrap();
        assert!((area - 9.0).abs() < 1e-12, "{area}");
        let mean = mean_over(&t, &v, 1.0, 2.0).unwrap();
        assert!((mean - 3.0).abs() < 1e-12, "{mean}");
        // A span between samples uses the interpolant.
        let mean = mean_over(&t, &v, 0.05, 0.15).unwrap();
        assert!((mean - 0.2).abs() < 1e-12, "{mean}");
        assert!(mean_over(&t, &v, 2.0, 3.5).is_err());
        assert!(mean_over(&t, &v, -0.1, 1.0).is_err());
        assert_eq!(overshoot(&v, 0.0), None);
    }

    #[test]
    fn empty_and_single_samples() {
        assert_eq!(peak(&[]), None);
        assert_eq!(final_value(&[]), None);
        assert_eq!(integral(&[], &[]), None);
        assert_eq!(integral(&[1.0], &[5.0]), Some(0.0));
        assert_eq!(settle_time(&[], &[], 1.0, 0.0), None);
        assert_eq!(settle_time(&[0.0], &[0.5], 1.0, 0.0), Some(0.0));
        assert!(mean_over(&[], &[], 0.0, 1.0).is_err());
    }

    #[test]
    fn falling_overshoot() {
        // From 1 down to a target of 0, dipping to -0.25: a quarter of the step.
        let v = [1.0, 0.5, -0.25, 0.1, 0.0];
        assert_eq!(overshoot(&v, 0.0), Some(0.25));
    }

    #[test]
    fn evaluate_dispatches_every_kind() {
        let t = [0.0, 1.0, 2.0];
        let v = [0.0, 2.0, 1.0];
        let cases = [
            (MetricKind::Peak, Some(2.0)),
            (MetricKind::Min, Some(0.0)),
            (MetricKind::Final, Some(1.0)),
            (
                MetricKind::TimeToThreshold {
                    threshold: 1.0,
                    rising: true,
                },
                Some(0.5),
            ),
            (
                MetricKind::SettleTime {
                    band: 0.5,
                    target: 1.0,
                },
                Some(1.5),
            ),
            (MetricKind::Overshoot { target: 1.0 }, Some(1.0)),
            (MetricKind::Integral, Some(2.5)),
            (
                MetricKind::MeanOver {
                    from_s: 0.0,
                    to_s: 2.0,
                },
                Some(1.25),
            ),
        ];
        for (kind, expected) in cases {
            assert_eq!(evaluate_metric(&kind, &t, &v).unwrap(), expected, "{kind:?}");
        }
    }
}
