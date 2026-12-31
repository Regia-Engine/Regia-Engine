// SPDX-License-Identifier: MPL-2.0
//! Host-side per-seat health and graceful degradation for slow or thin clients (ADR-17190).
//!
//! A client whose render loop stalls or whose downlink is constrained stops acknowledging state
//! frames and stream data at the host's send cadence. Continuing to emit full-rate, full-detail
//! state against stale baselines grows delta sizes, burns host encode CPU, and lets ack lag
//! spiral toward 600 ms.
//!
//! [`SlowSeatState`] watches each seat's observable host-side signals without any wire-format
//! change:
//!
//! * state-channel acknowledgment lag above `ceil(rtt_ms / tick_ms) + base_send_every_ticks +
//!   margin` (so a healthy high-RTT client is never degraded for distance alone);
//! * transport acknowledgment interval ([`crate::LinkStats::ack_interval_ms`]);
//! * stream flow-control credit stalls ([`crate::LinkStats::credit_limited_ms`]);
//! * transport send allowance relative to the configured client rate.
//!
//! When sustained over [`SlowSeatPolicy::degrade_hold_ticks`], the seat steps into a higher
//! degradation tier (1..=3): intermediate state sends are coalesced into a wider per-seat send
//! interval (`send_interval_scale`), non-owned distance tiers stretch by that factor, and the
//! seat's detail / rate budget scales down (`detail_scale`, floored at
//! [`SlowSeatPolicy::min_rate_bytes`]). Owned entities keep full priority so the player's own
//! controls stay responsive, and other seats stay at full rate and detail.

use serde::{Deserialize, Serialize};

/// Per-seat client health and host-side degradation state (ADR-17190).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SeatHealth {
    /// Estimated client render frame rate in frames per second, when reported by the client.
    ///
    /// Always `None` under the current wire protocol (a client frame-rate field is proposed in
    /// ADR-17190 and gated on protocol approval).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_client_fps: Option<f32>,
    /// Smoothed interval between consecutive transport acknowledgments from this peer while
    /// ack-eliciting packets are in flight, milliseconds.
    pub ack_interval_ms: f64,
    /// Longest transport acknowledgment interval in the recent quality window, milliseconds.
    pub ack_interval_max_ms: u64,
    /// Cumulative time a reliable stream to this peer waited on peer `MAX_STREAM_DATA`
    /// flow-control credit, milliseconds.
    pub credit_limited_ms: u64,
    /// Current state-channel acknowledgment lag in server ticks (`server_tick - acked_tick`).
    pub state_ack_lag_ticks: u32,
    /// Peak state-channel acknowledgment lag observed for this seat, server ticks.
    pub max_state_ack_lag_ticks: u32,
    /// State sends skipped and merged into a wider per-seat coalescing window for this seat.
    pub coalesced_states: u64,
    /// Active host-side degradation tier for this seat: `0` = normal, `1` = mild,
    /// `2` = moderate, `3` = severe.
    pub degradation_tier: u8,
    /// Effective per-seat state send cadence multiplier (`1` = host send rate, `2`..=`4` = wider
    /// coalescing window).
    pub send_interval_scale: u32,
    /// Effective per-seat detail and rate-budget multiplier (`1.0` = full, `< 1.0` = reduced).
    pub detail_scale: f32,
}

impl Default for SeatHealth {
    fn default() -> Self {
        Self {
            estimated_client_fps: None,
            ack_interval_ms: 0.0,
            ack_interval_max_ms: 0,
            credit_limited_ms: 0,
            state_ack_lag_ticks: 0,
            max_state_ack_lag_ticks: 0,
            coalesced_states: 0,
            degradation_tier: 0,
            send_interval_scale: 1,
            detail_scale: 1.0,
        }
    }
}

/// Host-side policy for detecting and gracefully degrading slow or thin seats (ADR-17190).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SlowSeatPolicy {
    /// Master switch. When `false`, every seat remains at tier 0 (`send_interval_scale = 1`,
    /// `detail_scale = 1.0`) while health metrics are still recorded.
    pub enabled: bool,
    /// Require at least one transport telemetry sample ([`SlowSeatState::update_transport`])
    /// before stepping above tier 0. Without link RTT, state-ack lag alone cannot distinguish a
    /// healthy high-RTT path from a stalling client. Defaults to `true`.
    pub require_transport_sample: bool,
    /// Slack above `ceil(rtt_ms / tick_ms) + base_send_every_ticks` before state ack lag counts
    /// as excess lag, in server ticks.
    pub base_lag_margin_ticks: u32,
    /// Excess state ack lag (ticks) that triggers tier 1.
    pub tier1_excess_lag_ticks: u32,
    /// Excess state ack lag (ticks) that triggers tier 2.
    pub tier2_excess_lag_ticks: u32,
    /// Excess state ack lag (ticks) that triggers tier 3.
    pub tier3_excess_lag_ticks: u32,
    /// Smoothed transport ACK interval (ms) that triggers tier 1.
    pub tier1_ack_interval_ms: f64,
    /// Smoothed transport ACK interval (ms) that triggers tier 2.
    pub tier2_ack_interval_ms: f64,
    /// Smoothed transport ACK interval (ms) that triggers tier 3.
    pub tier3_ack_interval_ms: f64,
    /// Recent credit-limited stall duration (ms) that triggers tier 1.
    pub tier1_credit_stall_ms: u64,
    /// Recent credit-limited stall duration (ms) that triggers tier 2.
    pub tier2_credit_stall_ms: u64,
    /// Consecutive server ticks a worse target tier must hold before stepping up.
    pub degrade_hold_ticks: u32,
    /// Consecutive server ticks below recovery thresholds before stepping down one tier.
    pub recover_hold_ticks: u32,
    /// Per-tier send interval multipliers (index 0..=3).
    pub interval_scales: [u32; 4],
    /// Per-tier detail / rate-budget multipliers (index 0..=3).
    pub detail_scales: [f32; 4],
    /// Minimum effective rate budget for a degraded seat, bytes per second.
    pub min_rate_bytes: u32,
}

impl Default for SlowSeatPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            require_transport_sample: true,
            base_lag_margin_ticks: 4,
            tier1_excess_lag_ticks: 6,
            tier2_excess_lag_ticks: 14,
            tier3_excess_lag_ticks: 24,
            tier1_ack_interval_ms: 85.0,
            tier2_ack_interval_ms: 140.0,
            tier3_ack_interval_ms: 220.0,
            tier1_credit_stall_ms: 50,
            tier2_credit_stall_ms: 150,
            degrade_hold_ticks: 15,
            recover_hold_ticks: 90,
            interval_scales: [1, 2, 3, 4],
            detail_scales: [1.0, 0.75, 0.50, 0.30],
            min_rate_bytes: 8 * 1024,
        }
    }
}

impl SlowSeatPolicy {
    /// Policy with degradation disabled (metrics are still tracked and reported).
    #[must_use]
    pub fn off() -> Self {
        Self {
            enabled: false,
            ..Self::default()
        }
    }

    /// Decision parameters for `tier` (`0..=3`).
    #[must_use]
    pub fn decision(&self, tier: u8) -> SlowSeatDecision {
        let idx = usize::from(tier.min(3));
        if !self.enabled || idx == 0 {
            return SlowSeatDecision::normal();
        }
        let scale = self.interval_scales[idx].max(1);
        let raw_detail = self.detail_scales[idx];
        let detail = if raw_detail.is_finite() {
            raw_detail.clamp(0.1, 1.0)
        } else {
            1.0
        };
        SlowSeatDecision {
            tier: idx as u8,
            send_interval_scale: scale,
            detail_scale: detail,
        }
    }
}

/// Active degradation settings applied to one seat on a send tick.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SlowSeatDecision {
    /// Active tier (`0..=3`).
    pub tier: u8,
    /// Send cadence multiplier (`1` = full host send rate).
    pub send_interval_scale: u32,
    /// Detail and byte-budget scale (`1.0` = full detail).
    pub detail_scale: f32,
}

impl SlowSeatDecision {
    /// Unthrottled tier-0 decision.
    #[must_use]
    pub const fn normal() -> Self {
        Self {
            tier: 0,
            send_interval_scale: 1,
            detail_scale: 1.0,
        }
    }

    /// Effective rate budget in bytes per second, respecting `min_rate_bytes`.
    #[must_use]
    pub fn effective_rate(&self, base_rate: u32, min_rate_bytes: u32) -> u32 {
        if self.tier == 0 {
            return base_rate;
        }
        let scaled = (f64::from(base_rate) * f64::from(self.detail_scale)).round() as u32;
        scaled.max(min_rate_bytes.min(base_rate))
    }
}

impl Default for SlowSeatDecision {
    fn default() -> Self {
        Self::normal()
    }
}

/// Latest transport signals fed from [`crate::NetServer`] into a seat's [`SlowSeatState`].
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SeatTransportSample {
    /// Smoothed round-trip time, milliseconds.
    pub rtt_ms: f64,
    /// Smoothed transport ACK interval, milliseconds.
    pub ack_interval_ms: f64,
    /// Peak transport ACK interval in the recent quality window, milliseconds.
    pub ack_interval_max_ms: u64,
    /// Cumulative reliable stream credit-limited duration, milliseconds.
    pub credit_limited_ms: u64,
    /// Transport congestion-controller send allowance, bytes per second (`None` when unlimited).
    pub send_allowance_bps: Option<u32>,
    /// Configured base per-client rate, bytes per second (0 if unknown).
    pub base_rate_bytes: u32,
}

/// Per-seat slow-client tracker owned by the host replication layer.
#[derive(Debug, Clone, Default)]
pub struct SlowSeatState {
    tier: u8,
    degrade_ticks: u32,
    recover_ticks: u32,
    sends_seen: u64,
    coalesced_states: u64,
    last_lag_ticks: u32,
    max_lag_ticks: u32,
    last_observe_tick: Option<u32>,
    prev_credit_limited_ms: u64,
    recent_credit_stall_ms: u64,
    has_transport_sample: bool,
    transport: SeatTransportSample,
}

impl SlowSeatState {
    /// Updates the transport-layer signals for this seat.
    pub fn update_transport(&mut self, sample: SeatTransportSample) {
        self.has_transport_sample = true;
        let delta = sample
            .credit_limited_ms
            .saturating_sub(self.prev_credit_limited_ms);
        self.prev_credit_limited_ms = sample.credit_limited_ms;
        if delta > 0 {
            self.recent_credit_stall_ms = self.recent_credit_stall_ms.saturating_add(delta);
        } else {
            // Decay the recent stall window smoothly once credit flows again.
            self.recent_credit_stall_ms = self.recent_credit_stall_ms.saturating_mul(7) / 8;
        }
        self.transport = sample;
    }

    /// Updates degradation state on a host send tick and returns the active [`SlowSeatDecision`].
    pub fn observe_send_tick(
        &mut self,
        policy: &SlowSeatPolicy,
        server_tick: u32,
        acked_tick: Option<u32>,
        tick_hz: f64,
        base_send_every_ticks: u32,
    ) -> SlowSeatDecision {
        let elapsed_ticks = self
            .last_observe_tick
            .map_or(base_send_every_ticks.max(1), |prev| {
                server_tick.saturating_sub(prev).max(1)
            });
        self.last_observe_tick = Some(server_tick);

        let lag = acked_tick.map_or(0, |a| server_tick.saturating_sub(a));
        self.last_lag_ticks = lag;
        self.max_lag_ticks = self.max_lag_ticks.max(lag);

        if !policy.enabled || (policy.require_transport_sample && !self.has_transport_sample) {
            self.tier = 0;
            self.degrade_ticks = 0;
            self.recover_ticks = 0;
            return SlowSeatDecision::normal();
        }

        let hz = if tick_hz.is_finite() && tick_hz > 0.0 {
            tick_hz
        } else {
            60.0
        };
        let rtt_ticks = if self.transport.rtt_ms.is_finite() && self.transport.rtt_ms > 0.0 {
            (self.transport.rtt_ms * hz / 1000.0).ceil() as u32
        } else {
            0
        };
        let expected_lag = rtt_ticks
            .saturating_add(base_send_every_ticks.max(1))
            .saturating_add(policy.base_lag_margin_ticks);
        let excess_lag = lag.saturating_sub(expected_lag);

        let target = self.instant_tier(policy, excess_lag, 1.0);
        if target > self.tier {
            self.recover_ticks = 0;
            self.degrade_ticks = self.degrade_ticks.saturating_add(elapsed_ticks);
            if self.degrade_ticks >= policy.degrade_hold_ticks {
                // Step smoothly, or jump directly if lag is already critical.
                self.tier = if target == 3 && excess_lag >= policy.tier3_excess_lag_ticks {
                    3
                } else {
                    (self.tier + 1).min(target)
                };
                self.degrade_ticks = 0;
            }
        } else {
            self.degrade_ticks = 0;
            if self.tier > 0 {
                // Recovery requires staying under 75 % of the lower tier's limits (hysteresis).
                let recover_target = self.instant_tier(policy, excess_lag, 0.75);
                if recover_target < self.tier {
                    self.recover_ticks = self.recover_ticks.saturating_add(elapsed_ticks);
                    if self.recover_ticks >= policy.recover_hold_ticks {
                        self.tier = self.tier.saturating_sub(1);
                        self.recover_ticks = 0;
                    }
                } else {
                    self.recover_ticks = 0;
                }
            } else {
                self.recover_ticks = 0;
            }
        }

        policy.decision(self.tier)
    }

    fn instant_tier(&self, policy: &SlowSeatPolicy, excess_lag: u32, margin: f64) -> u8 {
        let scale_u32 = |v: u32| -> u32 { (f64::from(v) * margin).floor().max(1.0) as u32 };
        let scale_u64 = |v: u64| -> u64 { ((v as f64) * margin).floor().max(1.0) as u64 };
        let ack_ms = self.transport.ack_interval_ms;
        let stall = self.recent_credit_stall_ms;
        // Only treat transport send allowance as a thin-seat signal when the path is genuinely
        // squeezed near `min_rate_bytes` (e.g. <= 16 KiB/s), not when an app-limited rate
        // controller sits below a high project ceiling on a healthy link.
        let squeezed_t1 = self.transport.send_allowance_bps.is_some_and(|allow| {
            let limit = policy.min_rate_bytes.saturating_mul(2);
            allow < u32::MAX && f64::from(allow) <= f64::from(limit) * margin
        });
        let squeezed_t2 = self.transport.send_allowance_bps.is_some_and(|allow| {
            allow < u32::MAX && f64::from(allow) <= f64::from(policy.min_rate_bytes) * margin
        });

        if excess_lag >= scale_u32(policy.tier3_excess_lag_ticks)
            || ack_ms >= policy.tier3_ack_interval_ms * margin
        {
            3
        } else if excess_lag >= scale_u32(policy.tier2_excess_lag_ticks)
            || ack_ms >= policy.tier2_ack_interval_ms * margin
            || stall >= scale_u64(policy.tier2_credit_stall_ms)
            || squeezed_t2
        {
            2
        } else if excess_lag >= scale_u32(policy.tier1_excess_lag_ticks)
            || ack_ms >= policy.tier1_ack_interval_ms * margin
            || stall >= scale_u64(policy.tier1_credit_stall_ms)
            || squeezed_t1
        {
            1
        } else {
            0
        }
    }

    /// Returns `true` if this host send tick should be coalesced (skipped) for this seat.
    ///
    /// Every call advances the seat's send counter; skipped ticks increment `coalesced_states`.
    pub fn should_coalesce_this_send(&mut self, policy: &SlowSeatPolicy) -> bool {
        let decision = policy.decision(self.tier);
        let idx = self.sends_seen;
        self.sends_seen = self.sends_seen.saturating_add(1);
        if decision.send_interval_scale <= 1 {
            return false;
        }
        let skip = !idx.is_multiple_of(u64::from(decision.send_interval_scale));
        if skip {
            self.coalesced_states = self.coalesced_states.saturating_add(1);
        }
        skip
    }

    /// Records one externally coalesced state send (for example when a rate budget skips a send).
    pub fn note_coalesced(&mut self) {
        self.coalesced_states = self.coalesced_states.saturating_add(1);
    }

    /// The current degradation decision.
    #[must_use]
    pub fn decision(&self, policy: &SlowSeatPolicy) -> SlowSeatDecision {
        policy.decision(self.tier)
    }

    /// Current [`SeatHealth`] snapshot for logs and the agent protocol.
    #[must_use]
    pub fn health(&self, policy: &SlowSeatPolicy) -> SeatHealth {
        let decision = policy.decision(self.tier);
        SeatHealth {
            estimated_client_fps: None,
            ack_interval_ms: self.transport.ack_interval_ms,
            ack_interval_max_ms: self.transport.ack_interval_max_ms,
            credit_limited_ms: self.transport.credit_limited_ms,
            state_ack_lag_ticks: self.last_lag_ticks,
            max_state_ack_lag_ticks: self.max_lag_ticks,
            coalesced_states: self.coalesced_states,
            degradation_tier: decision.tier,
            send_interval_scale: decision.send_interval_scale,
            detail_scale: decision.detail_scale,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn healthy_high_rtt_seat_is_never_degraded() {
        let policy = SlowSeatPolicy::default();
        let mut st = SlowSeatState::default();
        st.update_transport(SeatTransportSample {
            rtt_ms: 200.0,
            ack_interval_ms: 33.0,
            ack_interval_max_ms: 50,
            credit_limited_ms: 0,
            // App-limited rate controller below a high project ceiling must not falsely degrade.
            send_allowance_bps: Some(64 * 1024),
            base_rate_bytes: 160 * 1024,
        });
        // 200 ms RTT at 60 Hz is 12 ticks + 3 tick send interval = 15 ticks lag (healthy!).
        for step in 1..=60u32 {
            let tick = step * 3;
            let d = st.observe_send_tick(&policy, tick, Some(tick.saturating_sub(15)), 60.0, 3);
            assert_eq!(d.tier, 0, "step {step}");
            assert!(!st.should_coalesce_this_send(&policy));
        }
        let h = st.health(&policy);
        assert_eq!(h.degradation_tier, 0);
        assert_eq!(h.coalesced_states, 0);
        assert_eq!(h.send_interval_scale, 1);
        assert!((h.detail_scale - 1.0).abs() < 1e-6);
    }

    #[test]
    fn lagging_seat_degrades_coalesces_and_recovers_with_hysteresis() {
        let policy = SlowSeatPolicy::default();
        let mut st = SlowSeatState::default();
        st.update_transport(SeatTransportSample {
            rtt_ms: 110.0,
            ack_interval_ms: 150.0,
            ack_interval_max_ms: 200,
            credit_limited_ms: 0,
            send_allowance_bps: Some(80 * 1024),
            base_rate_bytes: 160 * 1024,
        });
        // Lag of 30 ticks at 110 ms RTT (expected ~14 -> excess 16 >= tier 2).
        let mut coalesced = 0u32;
        for step in 1..=30u32 {
            let tick = step * 3;
            let _ = st.observe_send_tick(&policy, tick, Some(tick.saturating_sub(30)), 60.0, 3);
            if st.should_coalesce_this_send(&policy) {
                coalesced += 1;
            }
        }
        let degraded = st.health(&policy);
        assert!(degraded.degradation_tier >= 2, "degraded={degraded:?}");
        assert!(degraded.send_interval_scale >= 3);
        assert!(degraded.detail_scale <= 0.50);
        assert!(coalesced > 0 && degraded.coalesced_states == u64::from(coalesced));

        // Now the client recovers: normal ack interval and normal lag (~10 ticks).
        st.update_transport(SeatTransportSample {
            rtt_ms: 110.0,
            ack_interval_ms: 25.0,
            ack_interval_max_ms: 40,
            credit_limited_ms: 0,
            send_allowance_bps: Some(160 * 1024),
            base_rate_bytes: 160 * 1024,
        });
        for step in 31..=140u32 {
            let tick = step * 3;
            let _ = st.observe_send_tick(&policy, tick, Some(tick.saturating_sub(10)), 60.0, 3);
        }
        let recovered = st.health(&policy);
        assert_eq!(recovered.degradation_tier, 0, "recovered={recovered:?}");
        assert_eq!(recovered.send_interval_scale, 1);
    }

    #[test]
    fn policy_off_records_health_without_degrading() {
        let policy = SlowSeatPolicy::off();
        let mut st = SlowSeatState::default();
        st.update_transport(SeatTransportSample {
            rtt_ms: 110.0,
            ack_interval_ms: 250.0,
            ack_interval_max_ms: 300,
            credit_limited_ms: 400,
            send_allowance_bps: Some(20 * 1024),
            base_rate_bytes: 160 * 1024,
        });
        for step in 1..=20u32 {
            let tick = step * 3;
            let d = st.observe_send_tick(&policy, tick, Some(tick.saturating_sub(40)), 60.0, 3);
            assert_eq!(d.tier, 0);
            assert!(!st.should_coalesce_this_send(&policy));
        }
        let h = st.health(&policy);
        assert_eq!(h.degradation_tier, 0);
        assert_eq!(h.state_ack_lag_ticks, 40);
        assert_eq!(h.credit_limited_ms, 400);
    }
}
