// SPDX-License-Identifier: MPL-2.0
//! The browser connection watchdog: WebTransport first, WSS once, a fresh session every attempt.

use serde::{Deserialize, Serialize};

use super::{WebNetError, WebTransportKind};

/// Whether a game accepts the reliable-only fallback.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum FallbackPolicy {
    /// Fall back to WSS (reliable, ordered, head-of-line delay) when WebTransport is absent or
    /// blocked.
    #[default]
    AllowWebSocket,
    /// The game needs unreliable datagrams: refuse instead of falling back.
    RequireDatagrams,
}

/// Configuration of a [`TransportSelector`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectorConfig {
    /// Steps an attempt may take to open before it is abandoned. A blocked UDP/HTTP3 path never
    /// errors on its own, so this watchdog is what moves a client to WSS.
    pub open_timeout_steps: u32,
    /// The fallback policy.
    pub policy: FallbackPolicy,
}

impl Default for SelectorConfig {
    /// 60 steps (3 s at the 20 Hz connect cadence), fallback allowed.
    fn default() -> Self {
        Self {
            open_timeout_steps: 60,
            policy: FallbackPolicy::AllowWebSocket,
        }
    }
}

/// Where a [`TransportSelector`] is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectorState {
    /// Not started.
    Idle,
    /// An attempt is opening.
    Opening {
        /// Transport of the attempt.
        kind: WebTransportKind,
        /// Attempt generation.
        generation: u64,
        /// Steps left before the watchdog abandons it.
        steps_left: u32,
    },
    /// An attempt opened; its session runs.
    Open {
        /// Transport of the session.
        kind: WebTransportKind,
        /// Attempt generation.
        generation: u64,
    },
    /// No transport is left to try.
    Failed(WebNetError),
}

/// What the caller must do next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectorAction {
    /// Open a new connection of `kind`, and start a **fresh** handshake on it: new keys, new
    /// counters, then a snapshot resync. Nothing of an earlier generation is reused.
    Open {
        /// Transport to open.
        kind: WebTransportKind,
        /// Generation the new session belongs to.
        generation: u64,
    },
    /// Close the connection of `generation` and drop its session.
    Abandon {
        /// Generation to drop.
        generation: u64,
    },
    /// Give up with this error.
    Fail(WebNetError),
}

/// The connection watchdog of spec 141 § 7, driven by fixed steps (no clock). WebTransport is
/// tried when the browser exposes it; an attempt that errors or does not open within
/// [`SelectorConfig::open_timeout_steps`] moves to WSS **once**. Once WSS was chosen because
/// WebTransport failed, reconnects stay on WSS. Every attempt and every reconnect has a new
/// generation, so a session is never carried onto another connection.
#[derive(Debug)]
pub struct TransportSelector {
    config: SelectorConfig,
    webtransport_available: bool,
    generation: u64,
    fell_back: bool,
    state: SelectorState,
    fallbacks: u32,
    last_error: Option<WebNetError>,
}

impl TransportSelector {
    /// A selector; `webtransport_available` is whether the page has a `WebTransport` constructor
    /// (API presence alone; the watchdog still has to see it open).
    pub fn new(config: SelectorConfig, webtransport_available: bool) -> Self {
        Self {
            config,
            webtransport_available,
            generation: 0,
            fell_back: false,
            state: SelectorState::Idle,
            fallbacks: 0,
            last_error: None,
        }
    }

    /// The state.
    pub fn state(&self) -> &SelectorState {
        &self.state
    }

    /// Times the selector moved from WebTransport to WSS (at most one per selector).
    pub fn fallbacks(&self) -> u32 {
        self.fallbacks
    }

    /// Why the last attempt or session ended (`web_open_timeout`, `web_transport_failed`,
    /// `web_connection_lost`, or the final `web_fallback_refused` / `web_no_transport`); `None`
    /// until one ended. A later successful open keeps it, so a status shows why a client is on WSS.
    pub fn last_error(&self) -> Option<&WebNetError> {
        self.last_error.as_ref()
    }

    /// The generation of the current attempt or session (0 before the first).
    pub fn generation(&self) -> u64 {
        self.generation
    }

    fn open(&mut self, kind: WebTransportKind) -> SelectorAction {
        self.generation += 1;
        self.state = SelectorState::Opening {
            kind,
            generation: self.generation,
            steps_left: self.config.open_timeout_steps,
        };
        SelectorAction::Open {
            kind,
            generation: self.generation,
        }
    }

    fn first_kind(&self) -> Option<WebTransportKind> {
        if self.webtransport_available && !self.fell_back {
            Some(WebTransportKind::WebTransport)
        } else if self.config.policy == FallbackPolicy::AllowWebSocket {
            Some(WebTransportKind::WebSocket)
        } else {
            None
        }
    }

    /// Starts the first attempt.
    pub fn start(&mut self) -> SelectorAction {
        match self.first_kind() {
            Some(kind) => self.open(kind),
            None => self.fail(WebNetError::FallbackRefused),
        }
    }

    fn fail(&mut self, error: WebNetError) -> SelectorAction {
        self.last_error = Some(error.clone());
        self.state = SelectorState::Failed(error.clone());
        SelectorAction::Fail(error)
    }

    /// The attempt of `generation` failed (error event, closed before open, or timed out).
    fn attempt_failed(&mut self, kind: WebTransportKind) -> SelectorAction {
        match kind {
            WebTransportKind::WebTransport if !self.fell_back => {
                if self.config.policy == FallbackPolicy::RequireDatagrams {
                    return self.fail(WebNetError::FallbackRefused);
                }
                self.fell_back = true;
                self.fallbacks += 1;
                self.open(WebTransportKind::WebSocket)
            }
            _ => self.fail(WebNetError::NoTransport),
        }
    }

    /// One fixed step. Returns the actions for a timed-out attempt: abandon it, then the next one.
    pub fn step(&mut self) -> Vec<SelectorAction> {
        let SelectorState::Opening {
            kind,
            generation,
            steps_left,
        } = &mut self.state
        else {
            return Vec::new();
        };
        if *steps_left > 0 {
            *steps_left -= 1;
            return Vec::new();
        }
        let (kind, generation) = (*kind, *generation);
        self.last_error = Some(WebNetError::OpenTimeout);
        vec![SelectorAction::Abandon { generation }, self.attempt_failed(kind)]
    }

    /// The connection of `generation` opened. A stale generation (an abandoned attempt that
    /// opened late) is answered with [`SelectorAction::Abandon`] and changes nothing.
    pub fn opened(&mut self, generation: u64) -> Option<SelectorAction> {
        match self.state {
            SelectorState::Opening {
                kind, generation: g, ..
            } if g == generation => {
                self.state = SelectorState::Open { kind, generation };
                None
            }
            _ => Some(SelectorAction::Abandon { generation }),
        }
    }

    /// The connection of `generation` errored before it opened. Stale generations are ignored.
    pub fn errored(&mut self, generation: u64) -> Option<SelectorAction> {
        match self.state {
            SelectorState::Opening {
                kind, generation: g, ..
            } if g == generation => {
                self.last_error = Some(WebNetError::TransportFailed);
                Some(self.attempt_failed(kind))
            }
            _ => None,
        }
    }

    /// The open session of `generation` was lost: reconnect with a fresh session on the
    /// transport that worked. Stale generations are ignored.
    pub fn lost(&mut self, generation: u64) -> Option<SelectorAction> {
        match self.state {
            SelectorState::Open { kind, generation: g } if g == generation => {
                self.last_error = Some(WebNetError::ConnectionLost);
                Some(self.open(kind))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absent_webtransport_opens_wss_directly_and_require_datagrams_refuses() {
        let mut s = TransportSelector::new(SelectorConfig::default(), false);
        assert_eq!(
            s.start(),
            SelectorAction::Open {
                kind: WebTransportKind::WebSocket,
                generation: 1
            }
        );
        let mut strict = TransportSelector::new(
            SelectorConfig {
                policy: FallbackPolicy::RequireDatagrams,
                ..SelectorConfig::default()
            },
            false,
        );
        assert_eq!(strict.start(), SelectorAction::Fail(WebNetError::FallbackRefused));
    }
}
