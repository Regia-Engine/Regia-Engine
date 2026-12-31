// SPDX-License-Identifier: MPL-2.0
//! Playability on thin links (ADR-11022): what each client of a run felt,
//! read from the run's own virtual-time records (no wall clock), and the verdict of the thin-link
//! bars over them.
//!
//! A client is *playable* when, from [`THIN_SETTLE_MS`] after each connect:
//! * its snapshot age p95 (the soak's staleness samples, the one-way path included) is at most
//!   [`SNAPSHOT_AGE_P95_MS`];
//! * no second holds a snapshot older than [`STALL_MS`] beyond the downlink's one-way latency
//!   (a stall);
//! * its orders (the sample game's reliable commands: sent to the server's answer) come back
//!   within [`ORDER_ACK_P95_MS`] at p95, and none is lost;
//! * at least [`INPUT_ARRIVED_MIN`] of its input ticks reached the server in time;
//! * no whole second offered its link more than the link carries ([`OVERRUN_SECONDS_MAX`]).
//!
//! *Fair*: in a mixed run the good-link clients pass the same bars as they would alone, and a
//! thin client's numbers do not move theirs (the fairness rows compare against a run without
//! the thin client).

use serde::{Deserialize, Serialize};

use super::report;
use super::workload::{Histogram, RunRecord, TICK_HZ};

/// Samples before this long after each connect are the join (world blob, startup) and are not
/// judged, milliseconds: the soak's own `STALENESS_SETTLE_MS` and `RATE_SETTLE_MS` are 5 s.
pub const THIN_SETTLE_MS: u64 = 5_000;
/// The snapshot age a playable client sees at p95, milliseconds.
pub const SNAPSHOT_AGE_P95_MS: u64 = 250;
/// A second whose oldest snapshot is this much older than the downlink's one-way latency is a
/// stall, milliseconds.
pub const STALL_MS: u64 = 250;
/// A playable client's order round trip at p95, milliseconds (a strategy order: click to the
/// server's answer).
pub const ORDER_ACK_P95_MS: u64 = 1_000;
/// The share of a playable client's input ticks that reach the server in time.
pub const INPUT_ARRIVED_MIN: f64 = 0.95;
/// Whole seconds a client's links may offer more than they carry.
pub const OVERRUN_SECONDS_MAX: u64 = 1;

/// One client's numbers (ADR-11022).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ClientPlay {
    /// The client index.
    pub client: usize,
    /// Its sub-profile.
    pub profile: String,
    /// Settled snapshot age samples.
    pub samples: u64,
    /// Their p95, milliseconds.
    pub snapshot_age_p95_ms: u64,
    /// Seconds with a stall ([`STALL_MS`] beyond the one-way downlink latency).
    pub stall_seconds: u64,
    /// The longest snapshot age of the run beyond the downlink latency, milliseconds.
    pub worst_stall_ms: u64,
    /// Orders sent after the settle and answered.
    pub orders: u64,
    /// Orders sent after the settle (and over 5 s before the end) never answered.
    pub orders_lost: u64,
    /// The p95 of their round trips, milliseconds.
    pub order_ack_p95_ms: u64,
    /// Input ticks judged at the server, from [`THIN_SETTLE_MS`] after each connect.
    pub input_ticks: u64,
    /// Of those, the share that had the client's input.
    pub input_arrived: f64,
    /// Seconds a link of this client offered more than its rate (up and down together).
    pub overrun_seconds: u64,
    /// Of those, seconds of the uplink.
    pub up_overrun_seconds: u64,
    /// The worst judged second of either link as a share of its rate (1.0 = at the rate).
    pub worst_link_share: f64,
    /// The worst judged second of the downlink as a share of its rate.
    pub worst_down_share: f64,
    /// The worst judged second of the uplink as a share of its rate.
    pub worst_up_share: f64,
}

impl ClientPlay {
    /// The bars this client misses, by name (empty = playable).
    pub fn misses(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if self.samples == 0 {
            out.push("no_snapshot");
        }
        if self.snapshot_age_p95_ms > SNAPSHOT_AGE_P95_MS {
            out.push("snapshot_age_p95");
        }
        if self.stall_seconds > 0 {
            out.push("stall");
        }
        if self.orders == 0 || self.orders_lost > 0 || self.order_ack_p95_ms > ORDER_ACK_P95_MS {
            out.push("order_ack_p95");
        }
        if self.input_ticks == 0 || self.input_arrived < INPUT_ARRIVED_MIN {
            out.push("input_arrived");
        }
        if self.overrun_seconds > OVERRUN_SECONDS_MAX {
            out.push("budget_overrun");
        }
        out
    }

    /// True when the client passes every thin-link bar.
    pub fn playable(&self) -> bool {
        self.misses().is_empty()
    }

    /// One line for a test's output and a report's tables.
    pub fn line(&self) -> String {
        format!(
            "client {} ({}): age p95 {} ms, stalls {} s (worst {} ms), orders {} lost {} p95 {} ms, inputs {:.1} % of {}, over {} s ({} up; worst down {:.0} %, up {:.0} %){}",
            self.client,
            self.profile,
            self.snapshot_age_p95_ms,
            self.stall_seconds,
            self.worst_stall_ms,
            self.orders,
            self.orders_lost,
            self.order_ack_p95_ms,
            self.input_arrived * 100.0,
            self.input_ticks,
            self.overrun_seconds,
            self.up_overrun_seconds,
            self.worst_down_share * 100.0,
            self.worst_up_share * 100.0,
            if self.playable() {
                String::new()
            } else {
                format!(" MISSES {:?}", self.misses())
            }
        )
    }
}

fn ticks_to_ms(ticks: u64) -> u64 {
    ticks * 1_000 / TICK_HZ
}

fn p95(v: &mut [u64]) -> u64 {
    if v.is_empty() {
        return 0;
    }
    v.sort_unstable();
    let i = ((v.len() as f64 * 0.95).ceil() as usize).clamp(1, v.len()) - 1;
    v[i]
}

/// Every client's numbers for a run (ADR-11022).
pub fn playability(r: &RunRecord) -> Vec<ClientPlay> {
    let measures = report::measure(r);
    let end = r.scenario.duration_ms;
    r.clients
        .iter()
        .map(|c| {
            let link = r.links.get(c.client);
            let down_ms = link.map_or(0, |l| l.down.latency_ms);
            let settled: &Histogram = &c.staleness_ticks_settled;
            let mut play = ClientPlay {
                client: c.client,
                profile: c.profile.clone(),
                samples: settled.count(),
                snapshot_age_p95_ms: ticks_to_ms(settled.quantile(0.95)),
                ..ClientPlay::default()
            };
            // Seconds judged: from the settle after each connect to the end of that interval.
            let judged = |sec: u64| {
                c.connected.iter().any(|&(_, from, to)| {
                    sec * 1_000 >= from + THIN_SETTLE_MS && (sec + 1) * 1_000 <= to.min(end)
                })
            };
            for (sec, &stale) in c.staleness_max_per_s.iter().enumerate() {
                let sec = sec as u64;
                if !judged(sec) || link.is_some_and(|l| l.outage_overlaps(sec * 1_000, sec * 1_000 + 1_000)) {
                    continue;
                }
                let beyond = ticks_to_ms(u64::from(stale)).saturating_sub(down_ms);
                play.worst_stall_ms = play.worst_stall_ms.max(beyond);
                if beyond > STALL_MS {
                    play.stall_seconds += 1;
                }
            }
            let mut rtts = Vec::new();
            for &(sent, acked) in &c.command_log {
                let settled_send = c
                    .connected
                    .iter()
                    .any(|&(_, from, to)| sent >= from + THIN_SETTLE_MS && sent < to);
                if !settled_send {
                    continue;
                }
                match acked {
                    Some(at) => rtts.push(at.saturating_sub(sent)),
                    None if sent + 5_000 < end => play.orders_lost += 1,
                    None => {}
                }
            }
            play.orders = rtts.len() as u64;
            play.order_ack_p95_ms = p95(&mut rtts);
            // Input ticks over the same settled seconds as the stalls (ADR-15141): the join's
            // first seconds, before the input lead has a measured arrival margin, are not judged.
            // A record without the per-second counts is judged whole.
            let (input_ticks, arrived) = match (
                r.server.input_ticks_judged_per_s.get(&c.client),
                r.server.input_ticks_arrived_per_s.get(&c.client),
            ) {
                (Some(judged_per_s), arrived_per_s) => {
                    let mut sums = (0u64, 0u64);
                    for (sec, &n) in judged_per_s.iter().enumerate() {
                        if judged(sec as u64) {
                            sums.0 += u64::from(n);
                            sums.1 += u64::from(arrived_per_s.and_then(|a| a.get(sec)).copied().unwrap_or(0));
                        }
                    }
                    sums
                }
                (None, _) => (
                    r.server.input_ticks_judged.get(&c.client).copied().unwrap_or(0),
                    r.server.input_ticks_arrived.get(&c.client).copied().unwrap_or(0),
                ),
            };
            play.input_ticks = input_ticks;
            play.input_arrived = if play.input_ticks == 0 {
                0.0
            } else {
                arrived as f64 / play.input_ticks as f64
            };
            let (down, up) = (
                format!("client {} down", c.client),
                format!("client {} up", c.client),
            );
            for rate in &measures.rates {
                if rate.link == down || rate.link == up {
                    play.overrun_seconds += rate.seconds_over;
                    let share = if rate.cap_bps > 0 {
                        rate.worst_bps as f64 / rate.cap_bps as f64
                    } else {
                        0.0
                    };
                    play.worst_link_share = play.worst_link_share.max(share);
                    if rate.link == up {
                        play.up_overrun_seconds += rate.seconds_over;
                        play.worst_up_share = play.worst_up_share.max(share);
                    } else {
                        play.worst_down_share = play.worst_down_share.max(share);
                    }
                }
            }
            play
        })
        .collect()
}

/// A run's thin-link verdict: every client's numbers, and the clients that miss a bar.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ThinVerdict {
    /// Every client's numbers.
    pub clients: Vec<ClientPlay>,
    /// Clients that miss at least one bar.
    pub unplayable: Vec<usize>,
}

impl ThinVerdict {
    /// The verdict of a run.
    pub fn of(r: &RunRecord) -> Self {
        let clients = playability(r);
        let unplayable = clients
            .iter()
            .filter(|c| !c.playable())
            .map(|c| c.client)
            .collect();
        Self { clients, unplayable }
    }

    /// The clients of one sub-profile.
    pub fn of_profile<'a>(&'a self, profile: &'a str) -> impl Iterator<Item = &'a ClientPlay> + 'a {
        self.clients.iter().filter(move |c| c.profile == profile)
    }

    /// Every client's line.
    pub fn lines(&self) -> String {
        self.clients
            .iter()
            .map(ClientPlay::line)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_client_with_good_numbers_is_playable_and_each_bar_is_named() {
        let good = ClientPlay {
            samples: 100,
            snapshot_age_p95_ms: 100,
            orders: 10,
            order_ack_p95_ms: 300,
            input_ticks: 1_000,
            input_arrived: 0.99,
            ..ClientPlay::default()
        };
        assert!(good.playable(), "{:?}", good.misses());
        let bad = ClientPlay {
            snapshot_age_p95_ms: 400,
            stall_seconds: 2,
            orders_lost: 1,
            input_arrived: 0.5,
            overrun_seconds: 5,
            ..good.clone()
        };
        assert_eq!(
            bad.misses(),
            vec![
                "snapshot_age_p95",
                "stall",
                "order_ack_p95",
                "input_arrived",
                "budget_overrun"
            ]
        );
        assert_eq!(p95(&mut [5, 1, 3, 2, 4]), 5);
        assert_eq!(ticks_to_ms(3), 100);
    }
}
