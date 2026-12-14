// SPDX-License-Identifier: MPL-2.0
//! Spectator connections (spec 120 § 11.2, wire 7 N-27, ADR-11576).
//!
//! A spectator joins with [`crate::handshake::PeerRole::Spectator`]. The server gives it:
//!
//! - **no seat**: it is never in the tick driver, and its client sends no gameplay input
//!   ([`crate::client::NetClient::send_input`] withholds it and counts it in
//!   [`crate::client::NetClient::inputs_withheld`]); a modified client's input is still refused at
//!   the server (`spectator_input`);
//! - **its own cap**: [`crate::server::ServerConfig::max_spectators`] slots beside the players'
//!   [`crate::server::ServerConfig::max_peers`], so spectators never take a player's slot and
//!   players never take a spectator's. A join over it is refused `full` with the detail
//!   [`SPECTATOR_FULL_DETAIL`];
//! - **a delay**: every game message for it (sends, broadcasts, the ECS bridge's frames and the
//!   lockstep spectator feed) is held for [`crate::server::ServerConfig::spectator_delay_ticks`]
//!   server ticks before it reaches the transport, and its tick syncs and its accept carry the
//!   server tick minus the delay, so its clock runs on the delayed timeline. A spectator that
//!   relays what it sees to a player is that many ticks behind the match (anti-ghosting). The
//!   accept carries the terms in its wire 7 class (`ConnectionClass::Spectator { delay_ticks }`).
//!
//! `SpectatorDelay` is the per-connection hold, bounded at [`MAX_SPECTATOR_DELAY_BYTES`]. A send
//! the spectator's link could never take (over its size limits) is refused at the send
//! (`SendError::TooLarge`), as a player's is. Over the bound the oldest unreliable messages go
//! first, in constant time; a reliable message that still does not fit is refused like a full
//! send queue (`SendError::Backpressure`). When messages come due faster than the link's send
//! queues take them, the rest wait in the hold, in order, for the next flush: nothing the hold
//! admitted is dropped at release.

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

use crate::connection::{Channel, SendError};

/// Default [`crate::server::ServerConfig::max_spectators`].
pub const DEFAULT_MAX_SPECTATORS: usize = 8;
/// Bytes one spectator's delay queue holds at most: 8 MiB.
pub const MAX_SPECTATOR_DELAY_BYTES: usize = 8 * 1024 * 1024;
/// The `Deny` detail of a spectator join refused for its cap (the code is `full`).
pub const SPECTATOR_FULL_DETAIL: &str = "spectator slots are full";

/// How a held message goes to the transport when its tick comes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HeldClass {
    /// [`crate::connection::Connection::send`] on this channel.
    Channel(Channel),
    /// [`crate::connection::Connection::send_essential`].
    Essential,
}

impl HeldClass {
    fn is_reliable(self) -> bool {
        matches!(self, Self::Channel(c) if c.is_reliable())
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Held {
    pub(crate) release_tick: u64,
    pub(crate) class: HeldClass,
    pub(crate) bytes: Vec<u8>,
    /// Hold order across both queues.
    seq: u64,
}

/// One spectator connection's hold (see the module docs). Reliable and unreliable messages wait
/// in queues of their own, so shedding the oldest unreliable one is a `pop_front`; release takes
/// the older front of the two, so messages leave in the order they were held.
#[derive(Debug, Clone, Default)]
pub(crate) struct SpectatorDelay {
    reliable: VecDeque<Held>,
    unreliable: VecDeque<Held>,
    bytes: usize,
    next_seq: u64,
    /// Messages held since the connection began.
    pub(crate) held: u64,
    /// Messages handed to the transport at their tick.
    pub(crate) released: u64,
    /// Unreliable messages dropped to make room.
    pub(crate) shed: u64,
    /// Reliable messages refused for room.
    pub(crate) refused: u64,
}

impl SpectatorDelay {
    /// Holds `bytes` until server tick `release_tick`.
    pub(crate) fn hold(
        &mut self,
        release_tick: u64,
        class: HeldClass,
        bytes: Vec<u8>,
    ) -> Result<(), SendError> {
        while self.bytes + bytes.len() > MAX_SPECTATOR_DELAY_BYTES {
            let Some(old) = self.unreliable.pop_front() else {
                break;
            };
            self.bytes -= old.bytes.len();
            self.shed += 1;
        }
        if self.bytes + bytes.len() > MAX_SPECTATOR_DELAY_BYTES {
            if class.is_reliable() {
                self.refused += 1;
                return Err(SendError::Backpressure(self.len()));
            }
            self.shed += 1;
            return Ok(());
        }
        self.bytes += bytes.len();
        self.held += 1;
        let held = Held {
            release_tick,
            class,
            bytes,
            seq: self.next_seq,
        };
        self.next_seq += 1;
        if class.is_reliable() {
            self.reliable.push_back(held);
        } else {
            self.unreliable.push_back(held);
        }
        Ok(())
    }

    /// The queue whose front is the oldest held message.
    fn oldest(&mut self) -> Option<&mut VecDeque<Held>> {
        let unreliable_first = match (self.reliable.front(), self.unreliable.front()) {
            (Some(r), Some(u)) => u.seq < r.seq,
            (None, Some(_)) => true,
            (_, None) => false,
        };
        let queue = if unreliable_first {
            &mut self.unreliable
        } else {
            &mut self.reliable
        };
        (!queue.is_empty()).then_some(queue)
    }

    /// The next held message due at `tick`, oldest first, without taking it.
    pub(crate) fn peek_due(&self, tick: u64) -> Option<&Held> {
        let front = match (self.reliable.front(), self.unreliable.front()) {
            (Some(r), Some(u)) => Some(if u.seq < r.seq { u } else { r }),
            (r, u) => r.or(u),
        }?;
        (front.release_tick <= tick).then_some(front)
    }

    /// The next held message due at `tick`, oldest first.
    pub(crate) fn pop_due(&mut self, tick: u64) -> Option<Held> {
        self.peek_due(tick)?;
        let held = self.oldest()?.pop_front()?;
        self.bytes -= held.bytes.len();
        self.released += 1;
        Some(held)
    }

    /// Drops the next held message: its link refused it for good (it no longer fits a size limit
    /// that shrank, or the link is going). Counted as shed.
    pub(crate) fn shed_front(&mut self) {
        if let Some(held) = self.oldest().and_then(VecDeque::pop_front) {
            self.bytes -= held.bytes.len();
            self.shed += 1;
        }
    }

    /// Messages held now.
    pub(crate) fn len(&self) -> usize {
        self.reliable.len() + self.unreliable.len()
    }

    /// Bytes held now.
    pub(crate) fn bytes(&self) -> usize {
        self.bytes
    }
}

/// The spectator side of a server, as `net.status` reports it (`spectators`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpectatorStatus {
    /// Spectators connected now.
    pub connected: usize,
    /// The spectator cap ([`crate::server::ServerConfig::max_spectators`]).
    pub max_spectators: usize,
    /// The delay every spectator gets, server ticks.
    pub delay_ticks: u16,
    /// Spectator joins refused for the cap since the server started.
    pub refused_full: u64,
    /// Messages held in the delay queues now, all spectators.
    pub held_messages: usize,
    /// Bytes held in the delay queues now, all spectators.
    pub held_bytes: usize,
    /// Messages released at their tick since the server started.
    pub released: u64,
    /// Unreliable messages dropped for a full delay queue since the server started.
    pub shed: u64,
    /// Reliable messages refused for a full delay queue since the server started.
    pub refused: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hold_releases_in_order_at_the_tick() {
        let mut d = SpectatorDelay::default();
        d.hold(5, HeldClass::Essential, vec![1]).expect("room");
        d.hold(6, HeldClass::Channel(Channel::Unreliable), vec![2])
            .expect("room");
        assert!(d.pop_due(4).is_none());
        assert_eq!(d.pop_due(5).map(|h| h.bytes), Some(vec![1]));
        assert!(d.pop_due(5).is_none());
        assert_eq!(d.pop_due(9).map(|h| h.bytes), Some(vec![2]));
        assert_eq!((d.len(), d.bytes(), d.held, d.released), (0, 0, 2, 2));
    }

    #[test]
    fn a_full_hold_sheds_unreliable_first_and_refuses_reliable() {
        let mut d = SpectatorDelay::default();
        let half = MAX_SPECTATOR_DELAY_BYTES / 2;
        d.hold(1, HeldClass::Channel(Channel::GAME_RPC), vec![0; half])
            .expect("room");
        d.hold(1, HeldClass::Channel(Channel::Unreliable), vec![0; half])
            .expect("room");
        // The unreliable one makes room for the next.
        d.hold(2, HeldClass::Channel(Channel::Unreliable), vec![0; half])
            .expect("room");
        assert_eq!(d.shed, 1);
        // A small unreliable one sheds the older half; a reliable half then sheds it in turn.
        d.hold(2, HeldClass::Channel(Channel::Unreliable), vec![0; 16])
            .expect("room");
        assert_eq!(d.shed, 2);
        assert!(matches!(
            d.hold(3, HeldClass::Channel(Channel::GAME_RPC), vec![0; half]),
            Ok(())
        ));
        assert!(matches!(
            d.hold(3, HeldClass::Channel(Channel::GAME_RPC), vec![0; half]),
            Err(SendError::Backpressure(_))
        ));
        assert_eq!(d.refused, 1);
        assert!(d.bytes() <= MAX_SPECTATOR_DELAY_BYTES);
    }

    #[test]
    fn release_keeps_hold_order_across_reliable_and_unreliable() {
        let mut d = SpectatorDelay::default();
        d.hold(1, HeldClass::Channel(Channel::Unreliable), vec![1])
            .expect("room");
        d.hold(1, HeldClass::Channel(Channel::GAME_RPC), vec![2])
            .expect("room");
        d.hold(1, HeldClass::Essential, vec![3]).expect("room");
        d.hold(2, HeldClass::Channel(Channel::GAME_RPC), vec![4])
            .expect("room");
        assert_eq!(d.peek_due(1).map(|h| h.bytes.clone()), Some(vec![1]));
        let order: Vec<u8> = std::iter::from_fn(|| d.pop_due(1)).map(|h| h.bytes[0]).collect();
        assert_eq!(order, vec![1, 2, 3], "tick 1 in hold order; 4 is not due");
        assert!(d.peek_due(1).is_none());
        d.shed_front();
        assert_eq!((d.len(), d.bytes(), d.shed), (0, 0, 1));
    }
}
