// SPDX-License-Identifier: MPL-2.0
//! The in-process player of a listen server (ADR-16182).
//!
//! A listen server's host plays in the same process as the server. The seat makes that player a
//! peer like any other: it is in [`Session::peers`](crate::session::Session::peers), takes a
//! player slot of `max_peers`, has a tick-driver input slot, and receives what
//! [`NetServer::send`] and [`NetServer::broadcast`] send, through an in-memory inbox instead of a
//! socket. A send to the seat is delivered at once and in send order, which meets the ordering
//! promise of every channel; it is checked against the same stream table and reliable size cap a
//! remote peer's connection applies, so a message the game could not send to a remote player is
//! refused for the local one too. The size limits are a sealed link's, the strictest a remote
//! peer has.

use std::collections::VecDeque;

use crate::connection::{Channel, Connection, ENGINE_STREAMS, MAX_STREAMS, SendError};
use crate::crypto::SEALED_RESERVED_HEADER_BYTES;
use crate::handshake::{CONNECTED_HEADER_BYTES, DisconnectReason, PeerRole};
use crate::payload::NetGame;
use crate::session::PeerId;
use crate::socket::DatagramSocket;
use crate::status::LocalSeatStatus;

use super::{NetServer, ServerEvent};

/// Messages the seat's inbox holds by default before a send to it is refused with
/// [`SendError::Backpressure`]: about a minute of one state message per tick at 60 Hz, and the
/// most a remote reliable stream queues many times over.
pub const LOCAL_SEAT_INBOX_MESSAGES: usize = 4096;

/// Why [`NetServer::enable_local_seat`] refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalSeatError {
    /// The server already has a local seat.
    AlreadyEnabled,
    /// The id is a live peer's, a dormant peer's, or neither [`PeerId::SERVER`] nor held with
    /// [`NetServer::keep_peer_id`].
    IdUnavailable,
    /// Every player slot of `max_peers` is taken.
    Full,
    /// The server is closed.
    Closed,
}

impl std::fmt::Display for LocalSeatError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::AlreadyEnabled => "the server already has a local seat",
            Self::IdUnavailable => "the id is in use or not held for the host",
            Self::Full => "no player slot is free",
            Self::Closed => "the server is closed",
        })
    }
}

impl std::error::Error for LocalSeatError {}

/// The seat's inbox and counters.
#[derive(Debug)]
pub(super) struct LocalSeat<M> {
    inbox: VecDeque<(Channel, M)>,
    capacity: usize,
    delivered: u64,
    refused: u64,
    inputs: u64,
    messages_in: u64,
}

impl<M> LocalSeat<M> {
    fn new(capacity: usize) -> Self {
        Self {
            inbox: VecDeque::new(),
            capacity: capacity.max(1),
            delivered: 0,
            refused: 0,
            inputs: 0,
            messages_in: 0,
        }
    }
}

impl<G: NetGame, S: DatagramSocket> NetServer<G, S> {
    /// Seats this process's own player (a listen server, ADR-16182) under `id`: [`PeerId::SERVER`],
    /// or an id held with [`Self::keep_peer_id`] (a promoted host keeps the id it had as a client).
    /// The seat is a player peer with no connection: it takes a slot of `max_peers` (one
    /// `max_peers` is the same match size on a listen server and a dedicated one), appears in
    /// [`Self::session`], gets an input slot in the tick driver, and [`Self::send`] and
    /// [`Self::broadcast`] deliver to it in process ([`Self::poll_local_message`]). A
    /// [`ServerEvent::PeerJoined`] with `join` reports it like a remote join. Returns the seat's id.
    pub fn enable_local_seat(
        &mut self,
        id: PeerId,
        name: impl Into<String>,
        join: G::JoinData,
    ) -> Result<PeerId, LocalSeatError> {
        if self.closed {
            return Err(LocalSeatError::Closed);
        }
        if self.local.is_some() || self.session.local_seat().is_some() {
            return Err(LocalSeatError::AlreadyEnabled);
        }
        let held = self.session.reserved().any(|h| h == id);
        if self.conns.contains_key(&id)
            || self.dormant.contains_key(&id)
            || self.session.peer(id).is_some()
            || (id != PeerId::SERVER && !held)
        {
            return Err(LocalSeatError::IdUnavailable);
        }
        let name = name.into();
        if !self.session.add_local_seat(id, name.clone(), self.now_ms) {
            return Err(LocalSeatError::Full);
        }
        self.driver.add_peer(id);
        self.local = Some(LocalSeat::new(self.local_inbox_capacity));
        if let Some(gate) = &self.presentation {
            gate.lock()
                .level
                .join(crate::NetPlayerId { peer: id, local: 0 }, true);
        }
        tracing::info!(target: "regia_net", peer = %id, "local seat enabled");
        self.events.push_back(ServerEvent::PeerJoined {
            peer: id,
            name,
            role: PeerRole::Player,
            join,
        });
        Ok(id)
    }

    /// Removes the local seat: its slot is free, its driver input slot and inbox are gone, and a
    /// [`ServerEvent::PeerLeft`] with [`DisconnectReason::Left`] reports it. False without a seat.
    pub fn disable_local_seat(&mut self) -> bool {
        let Some(id) = self.session.local_seat() else {
            return false;
        };
        self.session.remove_peer(id);
        self.driver.remove_peer(id);
        self.early_inputs.remove(&id);
        self.local = None;
        if let Some(gate) = &self.presentation {
            gate.lock().level.disconnect(id);
        }
        self.events.push_back(ServerEvent::PeerLeft {
            peer: id,
            reason: DisconnectReason::Left,
        });
        true
    }

    /// Reports a presented frame for the in-process player. Call after activating the
    /// [presentation gate](Self::presentation_gate). A stale id or absent seat returns false.
    pub fn local_presentation_ready(&mut self, travel_id: u32) -> bool {
        let (Some(gate), Some(id)) = (&self.presentation, self.local_seat()) else {
            return false;
        };
        let mut gate = gate.lock();
        if travel_id != gate.level.travel_id {
            return false;
        }
        gate.level.report(id, travel_id, self.now_ms);
        true
    }

    /// The local seat's id ([`Self::enable_local_seat`]), if any.
    pub fn local_seat(&self) -> Option<PeerId> {
        self.session.local_seat()
    }

    /// Sets how many messages the local seat's inbox holds before sends to it are refused with
    /// [`SendError::Backpressure`] (at least 1; [`LOCAL_SEAT_INBOX_MESSAGES`] by default). Messages
    /// already waiting stay.
    pub fn set_local_inbox_capacity(&mut self, messages: usize) {
        self.local_inbox_capacity = messages.max(1);
        if let Some(seat) = self.local.as_mut() {
            seat.capacity = self.local_inbox_capacity;
        }
    }

    /// The next message the server sent the local seat, oldest first, with its channel.
    pub fn poll_local_message(&mut self) -> Option<(Channel, G::Message)> {
        self.local.as_mut()?.inbox.pop_front()
    }

    /// The local player's input for `tick`, into the tick driver like a remote player's. False
    /// without a seat or when the driver refuses it (the tick is past or beyond the buffer).
    pub fn push_local_input(&mut self, tick: u64, input: G::Input) -> bool {
        let Some(id) = self.session.local_seat() else {
            return false;
        };
        if !self.driver.push_input(id, tick, input) {
            return false;
        }
        if let Some(p) = self.session.peer_mut(id) {
            p.started = true;
            p.last_seen_ms = p.last_seen_ms.max(self.now_ms);
        }
        if let Some(seat) = self.local.as_mut() {
            seat.inputs += 1;
        }
        true
    }

    /// A game message from the local player to the server: it comes out of [`Self::poll_event`]
    /// as a [`ServerEvent::Message`] from the seat, as a remote player's would.
    pub fn push_local_message(&mut self, channel: Channel, message: G::Message) -> Result<(), SendError> {
        let Some(id) = self.session.local_seat() else {
            return Err(SendError::NotConnected);
        };
        self.check_local_channel(channel)?;
        if let Some(p) = self.session.peer_mut(id) {
            p.started = true;
            p.last_seen_ms = p.last_seen_ms.max(self.now_ms);
        }
        if let Some(seat) = self.local.as_mut() {
            seat.messages_in += 1;
        }
        self.events.push_back(ServerEvent::Message {
            peer: id,
            channel,
            message,
        });
        Ok(())
    }

    /// The local seat for `net.status`; `None` without one.
    pub fn local_seat_status(&self) -> Option<LocalSeatStatus> {
        let id = self.session.local_seat()?;
        let seat = self.local.as_ref()?;
        Some(LocalSeatStatus {
            peer: id.0,
            inbox: seat.inbox.len(),
            inbox_capacity: seat.capacity,
            delivered: seat.delivered,
            refused: seat.refused,
            inputs: seat.inputs,
            messages_in: seat.messages_in,
        })
    }

    /// The seat a send to `peer` reaches: the seat's own id, or [`PeerId::SERVER`] (the host's
    /// player) while a seat is enabled.
    pub(super) fn local_route(&self, peer: PeerId) -> Option<PeerId> {
        let seat = self.session.local_seat()?;
        (peer == seat || peer == PeerId::SERVER).then_some(seat)
    }

    /// Delivers `message` (encoded size `len`) to the local seat's inbox.
    pub(super) fn deliver_local(
        &mut self,
        channel: Channel,
        len: usize,
        message: G::Message,
    ) -> Result<(), SendError> {
        let checked = self.check_local_channel(channel).and_then(|()| {
            // The strictest remote peer's limits: a sealed link's header is the larger one.
            let header = SEALED_RESERVED_HEADER_BYTES.max(CONNECTED_HEADER_BYTES);
            let (unreliable, reliable) = Connection::base_send_limits(&self.config.link, header);
            let max = if channel.is_reliable() {
                reliable
            } else {
                unreliable
            };
            if len > max {
                return Err(SendError::TooLarge { len, max });
            }
            Ok(())
        });
        let Some(seat) = self.local.as_mut() else {
            return Err(SendError::NotConnected);
        };
        if let Err(error) = checked {
            seat.refused += 1;
            return Err(error);
        }
        if seat.inbox.len() >= seat.capacity {
            seat.refused += 1;
            return Err(SendError::Backpressure(seat.inbox.len()));
        }
        seat.inbox.push_back((channel, message));
        seat.delivered += 1;
        Ok(())
    }

    /// The stream check a remote connection makes: a stream past the engine streams and the
    /// configured game streams is unknown.
    fn check_local_channel(&self, channel: Channel) -> Result<(), SendError> {
        let Some(stream) = channel.stream() else {
            return Ok(());
        };
        let streams = ENGINE_STREAMS.len()
            + self
                .config
                .link
                .streams
                .len()
                .min(MAX_STREAMS - ENGINE_STREAMS.len());
        if stream.index() >= streams {
            return Err(SendError::UnknownStream(stream.0));
        }
        Ok(())
    }
}
