// SPDX-License-Identifier: MPL-2.0
//! Turns server session events into playtest events as they are queued, without taking them from
//! the game: [`SessionTap::see`] reads each event by reference and keeps only what a recorder
//! writes (peer ids and reason codes, never message bytes).

use std::collections::BTreeSet;

use super::format::EventKind;
use crate::session::DisconnectReason;
use crate::session::lifecycle::ServerSessionEvent;

/// Most events a tap holds between two reads; older ones are dropped and counted.
pub const MAX_TAPPED_EVENTS: usize = 1024;

/// Collects playtest events from a server session's event stream. See the module docs.
#[derive(Debug, Default)]
pub struct SessionTap {
    events: Vec<EventKind>,
    dropped_peers: BTreeSet<u32>,
    lost: u64,
}

/// Whether a reason means the server removed the peer on purpose.
fn is_kick(reason: &DisconnectReason) -> bool {
    matches!(
        reason,
        DisconnectReason::Kicked(_)
            | DisconnectReason::Banned(_)
            | DisconnectReason::InvalidMessage(_)
            | DisconnectReason::MalformedPacket
            | DisconnectReason::Flood
            | DisconnectReason::ReliableOverflow
    )
}

/// The reason as written: the stable code, then the detail text for the reasons an operator or a
/// rule writes (kick, ban, invalid message), cut to `MAX_NOTE_BYTES`.
pub fn reason_text(reason: &DisconnectReason) -> String {
    let detail = match reason {
        DisconnectReason::Kicked(t) | DisconnectReason::Banned(t) | DisconnectReason::InvalidMessage(t) => {
            t.as_str()
        }
        _ => "",
    };
    if detail.is_empty() {
        reason.code().to_owned()
    } else {
        super::clip_note(&format!("{}: {detail}", reason.code()))
    }
}

impl SessionTap {
    /// An empty tap.
    pub fn new() -> Self {
        Self::default()
    }

    fn push(&mut self, kind: EventKind) {
        if self.events.len() >= MAX_TAPPED_EVENTS {
            self.lost += 1;
            return;
        }
        self.events.push(kind);
    }

    /// Reads one event.
    ///
    /// A drop into the reconnect grace is a disconnect; the later leave of the same peer (grace
    /// over) is not counted again. A resume is a reconnect. A leave for a reason the server chose
    /// is a kick. Leaves of split-screen guests (local index above 0) are not peer events.
    pub fn see(&mut self, event: &ServerSessionEvent) {
        match event {
            ServerSessionEvent::PlayerJoined { peer, .. } => self.push(EventKind::Connect {
                peer: peer.0,
                addr_hash: 0,
            }),
            ServerSessionEvent::PlayerResumed { peer } => {
                self.dropped_peers.remove(&peer.0);
                self.push(EventKind::Reconnect { peer: peer.0 });
            }
            ServerSessionEvent::PlayerDropped { peer, reason } => {
                self.dropped_peers.insert(peer.0);
                self.push(EventKind::Disconnect {
                    peer: peer.0,
                    reason: reason_text(reason),
                });
            }
            ServerSessionEvent::PlayerLeft { player, reason } if player.local == 0 => {
                let peer = player.peer.0;
                let was_dropped = self.dropped_peers.remove(&peer);
                if is_kick(reason) {
                    self.push(EventKind::Kick {
                        peer,
                        reason: reason_text(reason),
                    });
                } else if !was_dropped {
                    self.push(EventKind::Disconnect {
                        peer,
                        reason: reason_text(reason),
                    });
                }
            }
            ServerSessionEvent::Refused { reason, .. } => self.push(EventKind::Refused {
                reason: reason.code().to_owned(),
            }),
            _ => {}
        }
    }

    /// Moves the collected events into `out`, oldest first.
    pub fn drain_into(&mut self, out: &mut Vec<EventKind>) {
        out.append(&mut self.events);
    }

    /// Events dropped because the tap was full.
    pub fn lost(&self) -> u64 {
        self.lost
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{NetPlayerId, PeerId};
    use crate::session::lifecycle::LinkId;

    fn left(peer: u32, local: u8, reason: DisconnectReason) -> ServerSessionEvent {
        ServerSessionEvent::PlayerLeft {
            player: NetPlayerId {
                peer: PeerId(peer),
                local,
            },
            reason,
        }
    }

    #[test]
    fn a_drop_counts_once_and_kicks_carry_their_text() {
        let mut tap = SessionTap::new();
        tap.see(&ServerSessionEvent::PlayerJoined {
            peer: PeerId(1),
            players: Vec::new(),
        });
        tap.see(&ServerSessionEvent::PlayerDropped {
            peer: PeerId(1),
            reason: DisconnectReason::Timeout,
        });
        tap.see(&left(1, 0, DisconnectReason::Timeout));
        tap.see(&left(2, 1, DisconnectReason::ClientQuit));
        tap.see(&left(2, 0, DisconnectReason::ClientQuit));
        tap.see(&left(3, 0, DisconnectReason::Kicked("afk".into())));
        tap.see(&ServerSessionEvent::Refused {
            link: LinkId(9),
            reason: DisconnectReason::ServerFull,
        });
        let mut out = Vec::new();
        tap.drain_into(&mut out);
        assert_eq!(
            out,
            vec![
                EventKind::Connect {
                    peer: 1,
                    addr_hash: 0
                },
                EventKind::Disconnect {
                    peer: 1,
                    reason: "timeout".into()
                },
                EventKind::Disconnect {
                    peer: 2,
                    reason: "client_quit".into()
                },
                EventKind::Kick {
                    peer: 3,
                    reason: "kicked: afk".into()
                },
                EventKind::Refused {
                    reason: "server_full".into()
                },
            ]
        );
    }

    #[test]
    fn a_full_tap_drops_and_counts() {
        let mut tap = SessionTap::new();
        for _ in 0..MAX_TAPPED_EVENTS + 5 {
            tap.see(&ServerSessionEvent::PlayerResumed { peer: PeerId(1) });
        }
        assert_eq!(tap.lost(), 5);
    }
}
