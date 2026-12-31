// SPDX-License-Identifier: MPL-2.0
//! Player-felt netcode state and metrics (ADR-17195): non-silent prediction status, rules-hash
//! mismatch policy helpers, and play-feel telemetry snapshots shared by the ECS prediction path,
//! the ECS-free [`crate::predict_driver::PredictionDriver`], game HUDs, and the agent protocol
//! (`net.play_feel`, `net.stats`, `net.prediction`).

#[cfg(feature = "ecs")]
use regia_ecs::prelude::{Resource, bevy_ecs};
use serde::{Deserialize, Serialize};

/// Position error threshold (meters) above which an own-entity reconciliation error counts as a
/// noticeable snap in play-feel metrics (ADR-17195).
pub const PLAY_FEEL_SNAP_THRESHOLD_M: f32 = 0.25;

/// Operational state of client prediction on this process (ADR-17195).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PredictionRunState {
    /// No net input or predicted component is registered, or prediction resources are not installed.
    #[default]
    NotConfigured,
    /// Server or offline authority: local commands run authoritatively without client prediction.
    ServerAuthority,
    /// Client prediction is configured and waiting for the first authoritative server state.
    WaitingForServerState,
    /// First server state arrived; waiting for the transport's initial round-trip sample.
    WaitingForRtt,
    /// Client prediction is running normally.
    Active,
    /// Client prediction is running with local rules while local and host rules/data hashes differ;
    /// server reconciliation and visual smoothing correct any divergence.
    ActiveRulesMismatch,
    /// Client prediction is turned off (for example, `predict_on_rules_mismatch` is `false` on a
    /// rules/data mismatch, or the mismatch is marked structurally unsafe for prediction).
    Disabled,
}

impl PredictionRunState {
    /// Stable lowercase state code used in logs, HUDs, and agent replies.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotConfigured => "not_configured",
            Self::ServerAuthority => "server_authority",
            Self::WaitingForServerState => "waiting_for_server_state",
            Self::WaitingForRtt => "waiting_for_rtt",
            Self::Active => "active",
            Self::ActiveRulesMismatch => "active_rules_mismatch",
            Self::Disabled => "disabled",
        }
    }

    /// True when client prediction is actively predicting own entities.
    #[must_use]
    pub const fn is_active(self) -> bool {
        matches!(self, Self::Active | Self::ActiveRulesMismatch)
    }
}

/// Local and host gameplay rules/data hashes reported to client prediction (ADR-17195).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RulesHashState {
    /// Hash of this client's local gameplay rules or content data layers.
    pub local_hash: u64,
    /// Hash of the host's gameplay rules or content data layers.
    pub remote_hash: u64,
    /// Whether predicting with local rules is safe under this mismatch (same wire and simulation
    /// layout, differing only in gameplay tuning or data layers that server reconciliation corrects).
    pub safe_to_predict: bool,
}

impl RulesHashState {
    /// True when local and host hashes differ.
    #[must_use]
    pub const fn is_mismatch(self) -> bool {
        self.local_hash != self.remote_hash
    }

    /// Evaluates whether a mismatch disables prediction under `predict_on_rules_mismatch`.
    /// Returns `Some(reason)` when prediction must stay disabled, or `None` when prediction may run.
    #[must_use]
    pub const fn disable_reason(self, predict_on_rules_mismatch: bool) -> Option<&'static str> {
        if !self.is_mismatch() {
            return None;
        }
        if !self.safe_to_predict {
            Some("rules_hash_mismatch_unsafe")
        } else if !predict_on_rules_mismatch {
            Some("rules_hash_mismatch_disabled")
        } else {
            None
        }
    }
}

/// Formats a 64-bit hash as fixed-width lowercase hex (`0x0123456789abcdef`).
#[must_use]
pub fn format_hash_hex(hash: u64) -> String {
    format!("{hash:#018x}")
}

/// Client prediction operational state and reason for game HUDs and agent telemetry (ADR-17195).
///
/// Prediction never turns off silently: `state` and `reason` always explain whether prediction is
/// active, running under a rules mismatch, waiting to start, or disabled, along with both rules
/// hashes when reported.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ecs", derive(Resource))]
pub struct PredictionStatus {
    /// Current operational state of prediction.
    pub state: PredictionRunState,
    /// Stable lowercase reason code explaining `state`.
    pub reason: String,
    /// True when local and host rules/data hashes differ.
    pub rules_mismatch: bool,
    /// True when predicting with local rules is safe under the current rules state.
    pub rules_mismatch_safe: bool,
    /// Local rules/data hash when reported.
    pub local_rules_hash: Option<u64>,
    /// Host rules/data hash when reported.
    pub remote_rules_hash: Option<u64>,
    /// Effective `SessionSettings::predict_on_rules_mismatch` policy.
    pub predict_on_rules_mismatch: bool,
    /// Cumulative first-run predicted ticks executed in the current session.
    pub predicted_ticks_total: u64,
}

impl Default for PredictionStatus {
    fn default() -> Self {
        Self {
            state: PredictionRunState::NotConfigured,
            reason: "not_configured".to_owned(),
            rules_mismatch: false,
            rules_mismatch_safe: true,
            local_rules_hash: None,
            remote_rules_hash: None,
            predict_on_rules_mismatch: true,
            predicted_ticks_total: 0,
        }
    }
}

impl PredictionStatus {
    /// Builds a status value from raw prediction state fields.
    #[must_use]
    pub fn evaluate(
        configured: bool,
        is_server: bool,
        started: bool,
        has_server_state: bool,
        rules: Option<RulesHashState>,
        predict_on_rules_mismatch: bool,
        predicted_ticks_total: u64,
    ) -> Self {
        let rules_mismatch = rules.is_some_and(RulesHashState::is_mismatch);
        let rules_mismatch_safe = rules.is_none_or(|r| r.safe_to_predict);
        let local_rules_hash = rules.map(|r| r.local_hash);
        let remote_rules_hash = rules.map(|r| r.remote_hash);

        let (state, reason) = if is_server {
            (PredictionRunState::ServerAuthority, "server_authority")
        } else if !configured {
            (PredictionRunState::NotConfigured, "not_configured")
        } else if let Some(disabled_reason) = rules.and_then(|r| r.disable_reason(predict_on_rules_mismatch))
        {
            (PredictionRunState::Disabled, disabled_reason)
        } else if !started {
            if has_server_state {
                (PredictionRunState::WaitingForRtt, "awaiting_transport_rtt")
            } else {
                (PredictionRunState::WaitingForServerState, "awaiting_server_state")
            }
        } else if rules_mismatch {
            (
                PredictionRunState::ActiveRulesMismatch,
                "rules_hash_mismatch_predicting_local",
            )
        } else {
            (PredictionRunState::Active, "ok")
        };

        Self {
            state,
            reason: reason.to_owned(),
            rules_mismatch,
            rules_mismatch_safe,
            local_rules_hash,
            remote_rules_hash,
            predict_on_rules_mismatch,
            predicted_ticks_total,
        }
    }
}

/// Logs a rules/data hash mismatch once per `(local_hash, remote_hash, state)` transition.
/// Returns the updated log latch to store.
pub(crate) fn log_rules_mismatch_once(
    logged: Option<(u64, u64, PredictionRunState)>,
    status: &PredictionStatus,
) -> Option<(u64, u64, PredictionRunState)> {
    let (Some(local), Some(remote)) = (status.local_rules_hash, status.remote_rules_hash) else {
        return None;
    };
    if local == remote {
        return None;
    }
    let key = (local, remote, status.state);
    if logged == Some(key) {
        return logged;
    }
    let local_hex = format_hash_hex(local);
    let remote_hex = format_hash_hex(remote);
    match status.state {
        PredictionRunState::Disabled => {
            tracing::warn!(
                target: "net",
                local_rules_hash = %local_hex,
                remote_rules_hash = %remote_hex,
                reason = %status.reason,
                predict_on_rules_mismatch = status.predict_on_rules_mismatch,
                safe_to_predict = status.rules_mismatch_safe,
                "net.prediction_disabled"
            );
        }
        PredictionRunState::ActiveRulesMismatch
        | PredictionRunState::WaitingForServerState
        | PredictionRunState::WaitingForRtt => {
            tracing::warn!(
                target: "net",
                local_rules_hash = %local_hex,
                remote_rules_hash = %remote_hex,
                state = status.state.as_str(),
                reason = %status.reason,
                predict_on_rules_mismatch = status.predict_on_rules_mismatch,
                "net.prediction_rules_mismatch"
            );
        }
        _ => {}
    }
    Some(key)
}

/// Player-felt netcode metrics snapshot (ADR-17195), returned by `net.play_feel` and updated
/// by the runtime and play-feel harnesses.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ecs", derive(Resource))]
pub struct PlayFeelMetrics {
    /// Current client prediction state, reason, and rules-hash status.
    pub prediction: PredictionStatus,
    /// Estimated input-to-own-motion latency in ticks (`None` when prediction is not active and no
    /// direct measurement was recorded).
    pub input_to_own_motion_latency_ticks: Option<f32>,
    /// Own-entity reconciliation position errors exceeding [`PLAY_FEEL_SNAP_THRESHOLD_M`] (0.25 m),
    /// excluding teleports and initial spawn placements.
    pub own_correction_snaps_over_25cm: u64,
    /// Largest own-entity reconciliation position error (meters), excluding teleports and spawns.
    pub own_correction_max_m: f32,
    /// Total own-entity corrections counted.
    pub own_corrections: u64,
    /// Initial spawn placements handled cleanly without counting as reconciliation corrections.
    pub spawn_placements: u64,
    /// Maximum rendered remote-entity second-difference jitter observed (meters).
    pub remote_jitter_max_m: f32,
    /// 95th-percentile rendered remote-entity second-difference jitter observed (meters).
    pub remote_jitter_p95_m: f32,
    /// Frames where an interpolated proxy ran past its newest buffered state (extrapolated or
    /// starved).
    pub interp_underruns: u64,
    /// Cumulative time proxies spent extrapolating or starved (milliseconds).
    pub interp_extrapolation_ms: f64,
    /// Interpolation buffer target delay (milliseconds), when interpolation is installed.
    pub interp_delay_ms: Option<f64>,
    /// Frames where elastic playback-rate dilation slowed proxy playback to bridge a delivery gap
    /// without underrunning (ADR-17300).
    #[serde(default)]
    pub interp_dilated_frames: u64,
    /// Host catch-up bursts detected from host tick spacing versus receive spacing (ADR-17300).
    #[serde(default)]
    pub interp_hitches_detected: u64,
    /// Server-observed seat tick lag (0 on clients without a local listen seat).
    pub host_seat_lag_ticks: u32,
    /// Server-counted missing/dropped client input ticks.
    pub dropped_inputs: u64,
    /// Server-counted late/flood/duplicated input events.
    pub duplicated_inputs: u64,
    /// Measured recovery time after the most recent stall (milliseconds), when recorded.
    pub stall_recovery_ms: Option<f64>,
}

impl Default for PlayFeelMetrics {
    fn default() -> Self {
        Self {
            prediction: PredictionStatus::default(),
            input_to_own_motion_latency_ticks: None,
            own_correction_snaps_over_25cm: 0,
            own_correction_max_m: 0.0,
            own_corrections: 0,
            spawn_placements: 0,
            remote_jitter_max_m: 0.0,
            remote_jitter_p95_m: 0.0,
            interp_underruns: 0,
            interp_extrapolation_ms: 0.0,
            interp_delay_ms: None,
            interp_dilated_frames: 0,
            interp_hitches_detected: 0,
            host_seat_lag_ticks: 0,
            dropped_inputs: 0,
            duplicated_inputs: 0,
            stall_recovery_ms: None,
        }
    }
}

/// A completed motion soak window, published on the host for `net.play_feel` (ADR-17233).
/// Counts cover all clients after warmup. Rates use client-seconds. Times are
/// virtual except the two replay timings and the rollback timing.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ecs", derive(Resource))]
pub struct SoakReport {
    /// Link profile name.
    pub profile: String,
    /// Measured virtual seconds per client.
    pub seconds: u32,
    /// Rendered car displacements over 0.25 m in one 60 Hz frame, including proxies.
    pub visible_snaps: u64,
    /// Subset of visible snaps on locally controlled cars.
    pub own_snaps: u64,
    /// Visible snaps per client-second across all cars.
    pub snaps_per_s: f64,
    /// Largest displayed step across all cars, in meters.
    pub max_step_m: f32,
    /// Reconciliation corrections per client-second.
    pub corrections_per_s: f64,
    /// Nearest-rank 95th percentile of present-pose corrections before smoothing, in meters.
    pub correction_p95_m: f64,
    /// Largest present-pose correction before smoothing, in meters.
    pub correction_max_m: f64,
    /// Total number of prediction ticks re-run.
    pub resim_ticks: u64,
    /// Most ticks re-run in one correction.
    pub resim_depth_max: u32,
    /// 99th percentile execution time of a single re-run tick, in milliseconds.
    pub resim_tick_p99_ms: f64,
    /// Longest single re-run tick, in milliseconds.
    pub resim_tick_max_ms: f64,
    /// Longest complete rollback including all re-run ticks, in milliseconds.
    pub rollback_max_ms: f64,
    /// Prediction resets.
    pub resets: u64,
    /// Steering edges with a measured visible response.
    pub latency_samples: u64,
    /// 95th percentile input-to-displayed-motion latency, in milliseconds.
    pub latency_p95_ms: f64,
    /// Longest input-to-displayed-motion latency, in milliseconds.
    pub latency_max_ms: f64,
    /// Client render frames with at least one extrapolating or starved proxy.
    pub underruns: u64,
    /// Mean time with at least one such proxy, in milliseconds per client.
    pub extrapolation_ms_per_client: f64,
    /// Mean actual interpolation delay over all client frames, in milliseconds.
    pub delay_ms: f64,
    /// Total client render frames slowed by elastic playback-rate dilation across all clients
    /// (ADR-17300).
    #[serde(default)]
    pub dilated_frames: u64,
    /// Total host catch-up bursts detected across all clients from host tick spacing versus
    /// receive spacing (ADR-17300).
    #[serde(default)]
    pub hitches_detected: u64,
    /// Outgoing packet body kilobits per second in client creation order.
    pub up_kbps: Vec<f64>,
    /// Incoming packet body kilobits per second in client creation order.
    pub down_kbps: Vec<f64>,
}
