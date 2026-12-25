// SPDX-License-Identifier: MPL-2.0
//! The client's side of a host migration in one place: routing what arrives, sending what the
//! hand-off and the reliable layer want sent, and carrying both across the switch to the new
//! host.
//!
//! [`ClientMigrationPump`] is sans-IO. Each frame the game hands it every payload that arrived
//! ([`ClientMigrationPump::route`]) and calls [`ClientMigrationPump::flush`] with the transport's
//! send. Payloads the transport refuses (backpressure) are kept in order and go out first next
//! time, so nothing waits for a timeout and nothing is reordered. When the client is connected to
//! its new host ([`ClientMigrationPump::resumed`], or [`ClientMigrationPump::promoted`] for the
//! successor's own player) the payloads queued for the old host are dropped, the reliable layer
//! sends its resume and every message the old host had not durably acknowledged, and the pump
//! catches up at [`PumpConfig::max_per_flush`] payloads per flush: within
//! `ceil((kept + 2) / max_per_flush)` flushes of an unblocked transport, `kept` being at most
//! [`super::reliable::ReliableConfig::max_unacked`].

use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::reliable::{ReliableClient, ReliableError, is_reliable_payload, warn_unsendable};
use super::{HandoffClient, HandoffError, is_handoff_payload};
use crate::connection::SendError;
use crate::migration::is_journal_payload;
use crate::session::PeerId;

/// Default [`PumpConfig::max_per_flush`].
pub const PUMP_MAX_PER_FLUSH: usize = 64;

/// Limits of a [`ClientMigrationPump`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PumpConfig {
    /// Payloads one [`ClientMigrationPump::flush`] hands the transport at most, so catching up
    /// after a migration spreads over frames instead of flooding the new host's connection.
    pub max_per_flush: usize,
}

impl Default for PumpConfig {
    fn default() -> Self {
        Self {
            max_per_flush: PUMP_MAX_PER_FLUSH,
        }
    }
}

/// What an arrived payload was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Routed<'a> {
    /// A journal payload: hand it to the game's `JournalSuccessor::on_payload`.
    Journal(&'a [u8]),
    /// A hand-off payload, taken by the [`HandoffClient`].
    Handoff,
    /// A reliable-layer payload, taken by the [`ReliableClient`]; its messages and events are
    /// polled from there.
    Reliable,
    /// Anything else: the game's own message.
    Game(&'a [u8]),
}

/// Why routing a payload failed.
#[derive(Debug, Error)]
pub enum PumpError {
    /// The hand-off refused the payload.
    #[error("hand-off payload: {0}")]
    Handoff(#[from] HandoffError),
    /// The reliable layer refused the payload.
    #[error("reliable payload: {0}")]
    Reliable(#[from] ReliableError),
}

impl PumpError {
    /// A stable lowercase code for the agent protocol and logs.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Handoff(e) => e.code(),
            Self::Reliable(e) => e.code(),
        }
    }
}

/// What a [`ClientMigrationPump`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PumpCounters {
    /// Payloads the transport took.
    pub sent: u64,
    /// Sends the transport refused and the pump kept for later.
    pub refused: u64,
    /// Payloads for the old host dropped at the switch to the new one.
    pub dropped_at_switch: u64,
    /// Switches to a new host.
    pub switches: u64,
    /// Flushes from the last switch until the pump had caught up (0 while catching up).
    pub last_catch_up_flushes: u64,
}

/// The client's migration pump: see the module documentation.
#[derive(Debug)]
pub struct ClientMigrationPump {
    config: PumpConfig,
    /// The payload the transport refused last, sent first next time. The layers are polled one
    /// payload at a time, so it is the only one the pump ever holds.
    pending: Option<Vec<u8>>,
    counters: PumpCounters,
    /// Flushes since the last switch while catching up.
    catching_up: Option<u64>,
    /// A payload the transport can never carry was logged.
    unsendable_told: bool,
}

impl ClientMigrationPump {
    /// A pump with `config` (`max_per_flush` at least 1).
    pub fn new(config: PumpConfig) -> Self {
        Self {
            config: PumpConfig {
                max_per_flush: config.max_per_flush.max(1),
            },
            pending: None,
            counters: PumpCounters::default(),
            catching_up: None,
            unsendable_told: false,
        }
    }

    /// The configuration.
    pub fn config(&self) -> &PumpConfig {
        &self.config
    }

    /// Routes one arrived payload: hand-off and reliable-layer payloads are taken here, journal
    /// payloads and the game's own messages come back for the game.
    pub fn route<'a>(
        &mut self,
        bytes: &'a [u8],
        handoff: &mut HandoffClient,
        reliable: &mut ReliableClient,
    ) -> Result<Routed<'a>, PumpError> {
        if is_journal_payload(bytes) {
            Ok(Routed::Journal(bytes))
        } else if is_handoff_payload(bytes) {
            handoff.on_payload(bytes)?;
            Ok(Routed::Handoff)
        } else if is_reliable_payload(bytes) {
            reliable.on_payload(bytes)?;
            Ok(Routed::Reliable)
        } else {
            Ok(Routed::Game(bytes))
        }
    }

    /// Sends what waits with `send`, oldest first: payloads the transport refused before, then
    /// the hand-off's, then the reliable layer's, at most [`PumpConfig::max_per_flush`]. Stops at
    /// the first refusal and keeps that payload first. Returns the number sent. The channel must
    /// carry the largest reliable message and 9 bytes
    /// ([`super::reliable::ReliableHost::flush`]): a payload it can never carry stays first, with
    /// one warning in the log.
    pub fn flush(
        &mut self,
        handoff: &mut HandoffClient,
        reliable: &mut ReliableClient,
        mut send: impl FnMut(&[u8]) -> Result<(), SendError>,
    ) -> usize {
        let mut sent = 0;
        while sent < self.config.max_per_flush {
            let next = match self.pending.take() {
                Some(p) => Some(p),
                None => handoff.poll_out().or_else(|| reliable.poll_out()),
            };
            let Some(bytes) = next else {
                break;
            };
            match send(&bytes) {
                Ok(()) => {
                    sent += 1;
                    self.counters.sent += 1;
                }
                Err(e) => {
                    warn_unsendable(&mut self.unsendable_told, &e);
                    self.counters.refused += 1;
                    self.pending = Some(bytes);
                    break;
                }
            }
        }
        if let Some(n) = self.catching_up.as_mut() {
            *n += 1;
            if self.pending.is_none() && reliable.caught_up() && !reliable.awaiting_verdict() {
                self.counters.last_catch_up_flushes = *n;
                self.catching_up = None;
            }
        }
        sent
    }

    /// Whether a payload the transport refused waits to go first.
    pub fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// Whether the pump is still catching up after a switch to a new host.
    pub fn catching_up(&self) -> bool {
        self.catching_up.is_some()
    }

    /// Drops what was queued for the old host and points the reliable layer at the new one.
    fn switch(&mut self, reliable: &mut ReliableClient) {
        self.counters.dropped_at_switch += u64::from(self.pending.take().is_some());
        reliable.host_lost();
        reliable.resumed();
        self.counters.switches += 1;
        self.counters.last_catch_up_flushes = 0;
        self.catching_up = Some(0);
    }

    /// The resume to a successor connected as `peer` (`ClientEvent::Connected` on the new
    /// connection): tells the hand-off ([`HandoffClient::resumed`]) and switches the reliable
    /// layer to the new host. Send everything after this on the new connection.
    pub fn resumed(
        &mut self,
        now_ms: u64,
        peer: PeerId,
        handoff: &mut HandoffClient,
        reliable: &mut ReliableClient,
    ) {
        handoff.resumed(now_ms, peer);
        self.switch(reliable);
    }

    /// This client's own shadow was promoted ([`super::HandoffAction::Promote`] or
    /// [`super::HandoffAction::Commit`]): its player now talks to the server it runs, as a
    /// loopback peer of that server's `ReliableHost`.
    pub fn promoted(&mut self, reliable: &mut ReliableClient) {
        self.switch(reliable);
    }

    /// The counters.
    pub fn counters(&self) -> PumpCounters {
        self.counters
    }
}

impl Default for ClientMigrationPump {
    fn default() -> Self {
        Self::new(PumpConfig::default())
    }
}
