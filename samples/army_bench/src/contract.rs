// SPDX-License-Identifier: MIT-0
//! The contract shape's measurement: two windows of per-tick times and census rows, the
//! admission rule, and the state hashes at the window ends.
//!
//! `docs/perf/army-bench.md` lists the contract's numbers next to the bench's.

use std::fmt::Write as _;

use serde_json::{Value, json};

use crate::measure::Stats;
use crate::sim::TickCensus;

/// Windows the measured ticks split into.
pub const WINDOWS: usize = 2;
/// Share of the craft count a window's peak and mean live craft must reach to be admitted.
pub const ADMISSION: f32 = 0.95;

/// Minimum, mean and maximum of a census column over a window.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Spread {
    /// Smallest tick value.
    pub min: f32,
    /// Mean over the window.
    pub mean: f32,
    /// Largest tick value.
    pub max: f32,
}

impl Spread {
    fn of(values: impl Iterator<Item = f32> + Clone) -> Self {
        let count = values.clone().count().max(1) as f32;
        Self {
            min: values.clone().fold(f32::INFINITY, f32::min).min(f32::MAX),
            mean: values.clone().sum::<f32>() / count,
            max: values.fold(0.0, f32::max),
        }
    }

    fn json(self) -> Value {
        let round = |v: f32| (f64::from(v) * 1000.0).round() / 1000.0;
        json!([round(self.min), round(self.mean), round(self.max)])
    }
}

/// One window's summary.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Window {
    /// Tick wall time in milliseconds.
    pub tick: Stats,
    /// Moving craft in the battle.
    pub live_craft: Spread,
    /// Shots in flight.
    pub in_flight: Spread,
    /// Shots fired per tick.
    pub fired: Spread,
    /// Impacts per tick.
    pub impacts: Spread,
    /// Spatial grid queries per tick.
    pub queries: Spread,
    /// Grid candidates per tick.
    pub candidates: Spread,
    /// Physics ray casts per tick.
    pub rays: Spread,
    /// Terrain probes per tick.
    pub terrain_probes: Spread,
    /// Script queries per tick.
    pub script_queries: Spread,
    /// Physics bodies at the end of the window.
    pub bodies: usize,
    /// Physics contact pairs per tick.
    pub contacts: Spread,
    /// The state hash at the window's last tick.
    pub hash: u64,
    /// The absolute tick the window ends on.
    pub end_tick: u64,
    /// Whether the window's peak and mean live craft reach [`ADMISSION`] of the craft count.
    pub admitted: bool,
}

/// One measured tick.
#[derive(Debug, Clone, Copy)]
struct Row {
    time_ms: f32,
    census: TickCensus,
    contacts: usize,
}

/// Collects the measured ticks of a contract run.
#[derive(Debug, Default)]
pub struct ContractRecorder {
    rows: Vec<Row>,
    ends: Vec<(u64, u64, usize)>,
}

impl ContractRecorder {
    /// Adds one measured tick.
    pub fn push(&mut self, time_ms: f32, census: TickCensus, contacts: usize) {
        self.rows.push(Row {
            time_ms,
            census,
            contacts,
        });
    }

    /// Notes the end of a window: absolute tick, state hash, physics bodies.
    pub fn end_window(&mut self, tick: u64, hash: u64, bodies: usize) {
        self.ends.push((tick, hash, bodies));
    }

    /// Ticks per window for `ticks` measured ticks.
    #[must_use]
    pub fn window_len(ticks: usize) -> usize {
        ticks.div_ceil(WINDOWS).max(1)
    }

    /// The windows' summaries for `units` craft.
    #[must_use]
    pub fn windows(&self, units: usize) -> Vec<Window> {
        let len = Self::window_len(self.rows.len());
        self.rows
            .chunks(len)
            .enumerate()
            .map(|(k, rows)| {
                let column = |f: fn(&Row) -> f32| Spread::of(rows.iter().map(f));
                let times: Vec<f32> = rows.iter().map(|r| r.time_ms).collect();
                let live_craft = column(|r| r.census.live_craft as f32);
                let need = ADMISSION * units as f32;
                let (end_tick, hash, bodies) = self.ends.get(k).copied().unwrap_or_default();
                Window {
                    tick: Stats::of(&times),
                    live_craft,
                    in_flight: column(|r| r.census.in_flight as f32),
                    fired: column(|r| r.census.fired as f32),
                    impacts: column(|r| r.census.impacts as f32),
                    queries: column(|r| r.census.queries as f32),
                    candidates: column(|r| r.census.candidates as f32),
                    rays: column(|r| r.census.rays as f32),
                    terrain_probes: column(|r| r.census.terrain_probes as f32),
                    script_queries: column(|r| r.census.script_queries as f32),
                    bodies,
                    contacts: column(|r| r.contacts as f32),
                    hash,
                    end_tick,
                    admitted: live_craft.max >= need && live_craft.mean >= need,
                }
            })
            .collect()
    }

    /// The windows as JSON.
    #[must_use]
    pub fn json(&self, units: usize) -> Value {
        let windows: Vec<Value> = self
            .windows(units)
            .iter()
            .map(|w| {
                json!({
                    "end_tick": w.end_tick,
                    "tick_ms": {"p50": w.tick.p50, "p95": w.tick.p95, "max": w.tick.max, "mean": w.tick.mean},
                    "live_craft": w.live_craft.json(),
                    "shots_in_flight": w.in_flight.json(),
                    "fired": w.fired.json(),
                    "impacts": w.impacts.json(),
                    "spatial_queries": w.queries.json(),
                    "spatial_candidates": w.candidates.json(),
                    "rays": w.rays.json(),
                    "terrain_probes": w.terrain_probes.json(),
                    "script_queries": w.script_queries.json(),
                    "bodies": w.bodies,
                    "contact_pairs": w.contacts.json(),
                    "state_hash": format!("{:016x}", w.hash),
                    "admitted": w.admitted,
                })
            })
            .collect();
        json!({ "windows": windows, "admission": ADMISSION })
    }

    /// One line per window, after the budget line.
    #[must_use]
    pub fn text(&self, units: usize) -> String {
        let mut out = String::new();
        for (k, w) in self.windows(units).iter().enumerate() {
            let _ = writeln!(
                out,
                "army-bench contract units={units} window={} ticks..{}: tick mean {:.3} ms p50 {:.3} ms p95 {:.3} ms; \
                 live {:.0}/{:.1}/{:.0} shots {:.0}/{:.1}/{:.0} candidates {:.1} contacts {:.1} bodies {} \
                 script {:.1} terrain {:.1}; hash {:016x}; admitted {}",
                k + 1,
                w.end_tick,
                w.tick.mean,
                w.tick.p50,
                w.tick.p95,
                w.live_craft.min,
                w.live_craft.mean,
                w.live_craft.max,
                w.in_flight.min,
                w.in_flight.mean,
                w.in_flight.max,
                w.candidates.mean,
                w.contacts.mean,
                w.bodies,
                w.script_queries.mean,
                w.terrain_probes.mean,
                w.hash,
                if w.admitted { "yes" } else { "no" },
            );
        }
        out.trim_end().to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_split_the_ticks_and_apply_the_admission_rule() {
        let mut recorder = ContractRecorder::default();
        for k in 0..10u32 {
            let census = TickCensus {
                live_craft: if k < 5 { 20 } else { 18 },
                in_flight: k,
                ..TickCensus::default()
            };
            recorder.push(k as f32, census, 0);
        }
        recorder.end_window(5, 1, 30);
        recorder.end_window(10, 2, 30);
        let windows = recorder.windows(20);
        assert_eq!(windows.len(), 2);
        assert!(windows[0].admitted);
        assert!(!windows[1].admitted, "18 of 20 is below 95 %");
        assert_eq!(
            windows[0].in_flight,
            Spread {
                min: 0.0,
                mean: 2.0,
                max: 4.0
            }
        );
        assert_eq!(windows[1].hash, 2);
        assert!(recorder.text(20).contains("admitted no"));
    }
}
