// SPDX-License-Identifier: MPL-2.0
//! Summary statistics: nearest-rank percentiles, the resident set size, and the text table.

use serde::{Deserialize, Serialize};

/// The `p`-th percentile (0 to 100) of `sorted` (ascending) by the nearest-rank method: the value
/// at rank `ceil(p / 100 * n)` (1-based, at least 1). It is always one of the samples, so two runs'
/// numbers compare exactly. `None` when there are no samples.
pub fn nearest_rank(sorted: &[f64], p: f64) -> Option<f64> {
    let n = sorted.len();
    if n == 0 {
        return None;
    }
    let rank = ((p.clamp(0.0, 100.0) / 100.0) * n as f64).ceil() as usize;
    Some(sorted[rank.clamp(1, n) - 1])
}

/// p50, p95, p99, max and mean of a set of samples.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Quantiles {
    /// Samples.
    pub count: u64,
    /// Median (nearest rank).
    pub p50: f64,
    /// 95th percentile (nearest rank).
    pub p95: f64,
    /// 99th percentile (nearest rank).
    pub p99: f64,
    /// Largest sample.
    pub max: f64,
    /// Arithmetic mean.
    pub mean: f64,
}

impl Quantiles {
    /// The quantiles of `samples` (any order; non-finite samples are skipped). All zero when empty.
    pub fn of(samples: &[f64]) -> Self {
        let mut sorted: Vec<f64> = samples.iter().copied().filter(|v| v.is_finite()).collect();
        sorted.sort_by(f64::total_cmp);
        let Some(&max) = sorted.last() else {
            return Self::default();
        };
        let at = |p| nearest_rank(&sorted, p).unwrap_or(0.0);
        Self {
            count: sorted.len() as u64,
            p50: at(50.0),
            p95: at(95.0),
            p99: at(99.0),
            max,
            mean: sorted.iter().sum::<f64>() / sorted.len() as f64,
        }
    }

    /// `p50 / p95 / p99 / max` with `digits` decimals.
    pub fn row(&self, digits: usize) -> String {
        format!(
            "{:.d$} / {:.d$} / {:.d$} / {:.d$}",
            self.p50,
            self.p95,
            self.p99,
            self.max,
            d = digits
        )
    }
}

/// The process's memory, in KiB.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rss {
    /// Resident set size now (`VmRSS`).
    pub rss_kib: u64,
    /// Peak resident set size (`VmHWM`).
    pub peak_kib: u64,
}

/// Reads [`Rss`] from `/proc/self/status`; `None` where that file does not exist (not Linux or
/// Android) or does not parse.
pub fn read_rss() -> Option<Rss> {
    let text = std::fs::read_to_string("/proc/self/status").ok()?;
    parse_rss(&text)
}

/// Reads `VmRSS` and `VmHWM` out of `/proc/<pid>/status` text.
pub fn parse_rss(text: &str) -> Option<Rss> {
    let field = |name: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(name))
            .and_then(|rest| rest.trim().trim_end_matches("kB").trim().parse::<u64>().ok())
    };
    Some(Rss {
        rss_kib: field("VmRSS:")?,
        peak_kib: field("VmHWM:").unwrap_or(0),
    })
}

/// A two-column text table: a header line, a rule, then one `name  value` line per row.
pub fn render_table(title: &str, rows: &[(String, String)]) -> String {
    let width = rows.iter().map(|(k, _)| k.len()).max().unwrap_or(0).max(6);
    let mut out = format!("{title}\n{}\n", "-".repeat(title.len().max(width + 24)));
    for (k, v) in rows {
        out.push_str(&format!("{k:<width$}  {v}\n"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nearest_rank_picks_a_sample() {
        let sorted: Vec<f64> = (1..=100).map(f64::from).collect();
        assert_eq!(nearest_rank(&sorted, 50.0), Some(50.0));
        assert_eq!(nearest_rank(&sorted, 95.0), Some(95.0));
        assert_eq!(nearest_rank(&sorted, 99.0), Some(99.0));
        assert_eq!(nearest_rank(&sorted, 100.0), Some(100.0));
        assert_eq!(nearest_rank(&sorted, 0.0), Some(1.0));
        assert_eq!(nearest_rank(&[3.0, 5.0, 7.0, 9.0], 50.0), Some(5.0));
        assert_eq!(nearest_rank(&[4.0], 99.0), Some(4.0));
        assert_eq!(nearest_rank(&[], 50.0), None);
    }

    #[test]
    fn quantiles_sort_and_skip_non_finite() {
        let q = Quantiles::of(&[5.0, 1.0, f64::NAN, 3.0, 2.0, 4.0]);
        assert_eq!(q.count, 5);
        assert_eq!((q.p50, q.p95, q.p99, q.max), (3.0, 5.0, 5.0, 5.0));
        assert!((q.mean - 3.0).abs() < 1e-12);
        assert_eq!(Quantiles::of(&[]), Quantiles::default());
        assert_eq!(q.row(1), "3.0 / 5.0 / 5.0 / 5.0");
    }

    #[test]
    fn rss_parses_proc_status() {
        let text = "Name:\tbot\nVmHWM:\t  20480 kB\nVmRSS:\t  10240 kB\n";
        assert_eq!(
            parse_rss(text),
            Some(Rss {
                rss_kib: 10_240,
                peak_kib: 20_480
            })
        );
        assert_eq!(parse_rss("Name: x\n"), None);
    }

    #[test]
    fn table_aligns_values() {
        let t = render_table("t", &[("a".into(), "1".into()), ("longer".into(), "2".into())]);
        assert!(t.contains("a       1\n"), "{t}");
        assert!(t.contains("longer  2\n"), "{t}");
    }
}
