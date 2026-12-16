// SPDX-License-Identifier: MPL-2.0
//! The hub's request policy (ADR-11065): an operator check that runs inside the core,
//! after the core's own checks and before any mutation or publication.
//!
//! [`HubServer::set_request_policy`](super::HubServer::set_request_policy) installs one
//! [`HubRequestPolicy`] (a closure works). The core calls it with a [`HubRequestContext`] (who
//! asks) and a [`HubRequestView`] (what they ask for, with the proposed merged data for writes),
//! and only applies the request when it returns `Ok`. A refused write leaves the room as it was:
//! nothing reaches a directory snapshot or delta, a room event, an invite or a reach plan, because
//! nothing changed. The refusal travels as the policy's own stable code (`protocol_mismatch`,
//! `listing_text_invalid`, ...): in the `Reply` of a `Create` or `Join`, or as `Refused` for the
//! other requests.
//!
//! The view never carries a private value: no invite token, no reach ticket, no join code, no
//! candidate address. The lobby's data is shown as stored, which includes `regia.server` once the
//! owner confirmed a session (the members already know it).
//!
//! A session's handle is checked at `Hello` ([`HubRequestView::Handle`]: allow or refuse) and each
//! chat line before it is kept or sent ([`HubRequestView::Chat`]: allow, refuse or rewrite through
//! [`HubRequestPolicy::check_chat`]).
//!
//! The policy must be pure and must not panic; it runs for every checked request after the
//! address and identity gate, so its cost is bounded by that gate.

use std::collections::BTreeMap;

use crate::crypto::PlayerKey;
use crate::lobby::{LobbyId, LobbyVisibility, MemberId};

/// A refusal from a [`HubRequestPolicy`]: one stable lowercase code.
///
/// A code is `1..=64` bytes of ASCII lowercase letters, digits and `_`, and does not start with
/// `hub_` (those are the hub's own codes). A code outside that shape is sent as
/// [`HubPolicyError::FALLBACK`] (`hub_policy_refused`), so a policy cannot put arbitrary text on the
/// wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HubPolicyError {
    code: &'static str,
}

impl HubPolicyError {
    /// The code sent for a policy refusal whose own code is not a valid code.
    pub const FALLBACK: &'static str = "hub_policy_refused";

    /// A refusal with `code`. An invalid code becomes [`HubPolicyError::FALLBACK`].
    #[must_use]
    pub fn new(code: &'static str) -> Self {
        let code = if is_policy_code(code) {
            code
        } else {
            Self::FALLBACK
        };
        Self { code }
    }

    /// The code the hub sends.
    #[must_use]
    pub fn code(&self) -> &'static str {
        self.code
    }
}

impl std::fmt::Display for HubPolicyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "refused by the hub's request policy: {}", self.code)
    }
}

impl std::error::Error for HubPolicyError {}

/// Whether `code` is a code a policy may send (see [`HubPolicyError`]).
#[must_use]
pub fn is_policy_code(code: &str) -> bool {
    !code.is_empty()
        && code.len() <= super::wire::MAX_CODE_BYTES
        && !code.starts_with("hub_")
        && code
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// Who sent a checked request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HubRequestContext<'a> {
    /// The session, or `None` for a session-free request ([`HubRequestView::List`] from
    /// `ListOnce`) and for a `Hello` ([`HubRequestView::Handle`]), which is checked before a
    /// session is assigned.
    pub member: Option<MemberId>,
    /// The session's handle (`None` without a session).
    pub handle: Option<&'a str>,
    /// The player key its transport proved (`None` for a keyless or session-free request).
    pub identity: Option<PlayerKey>,
    /// The hub's clock.
    pub now_ms: u64,
}

/// A lobby as it stands, as a policy sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HubRoomView<'a> {
    /// The lobby.
    pub lobby: LobbyId,
    /// Its owner.
    pub owner: MemberId,
    /// Its visibility.
    pub visibility: LobbyVisibility,
    /// Its member limit.
    pub max_members: u32,
    /// Its members now.
    pub member_count: u32,
    /// Whether it takes joins.
    pub joinable: bool,
    /// Its data as stored.
    pub data: &'a BTreeMap<String, String>,
}

/// What a checked request asks for. New kinds may be added, so a policy matches with a `_` arm;
/// a `_` arm that refuses also refuses every kind added later (`Handle` and `Chat` included).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum HubRequestView<'a> {
    /// A new lobby: everything it would be created with.
    Create {
        /// Visibility.
        visibility: LobbyVisibility,
        /// Member limit.
        max_members: u32,
        /// Whether others may join.
        joinable: bool,
        /// Its whole initial data.
        data: &'a BTreeMap<String, String>,
    },
    /// One lobby-data write (`None` deletes the key).
    SetData {
        /// The lobby before the write.
        room: HubRoomView<'a>,
        /// The key written.
        key: &'a str,
        /// The value written.
        value: Option<&'a str>,
        /// The lobby's whole data as it would be after the write.
        proposed: &'a BTreeMap<String, String>,
    },
    /// The owner confirms (or withdraws, `None`) the lobby's game session: the address the
    /// members get.
    SetServer {
        /// The lobby before the change.
        room: HubRoomView<'a>,
        /// Whether an address is set (`false` withdraws it). The address itself is not shown.
        set: bool,
        /// The lobby's whole data as it would be after the change.
        proposed: &'a BTreeMap<String, String>,
    },
    /// One member-data write in the sender's own entry.
    SetMemberData {
        /// The lobby.
        room: HubRoomView<'a>,
        /// The key written.
        key: &'a str,
        /// The value written.
        value: Option<&'a str>,
        /// The member's whole data as it would be after the write.
        proposed: &'a BTreeMap<String, String>,
    },
    /// A join (the invite token is not shown).
    Join {
        /// The lobby joined.
        room: HubRoomView<'a>,
    },
    /// A directory list (`List`, or the session-free `ListOnce`).
    List,
    /// The owner's reach offer (its candidates, relay, join code and ticket are not shown).
    Offer {
        /// The lobby.
        room: HubRoomView<'a>,
    },
    /// A member's ask for a path to the owner's game (its candidates are not shown).
    AskReach {
        /// The lobby.
        room: HubRoomView<'a>,
    },
    /// A `Hello`: the handle a new or reconnecting session asks for, after the hub's own handle
    /// checks (trimmed, within the byte limit, no control characters; an address-shaped handle is
    /// already replaced). A refusal fails the `Hello` with the policy's code. A handle is allowed
    /// or refused, never rewritten: invites name a session by its handle, and a reconnect must
    /// present the same handle.
    Handle {
        /// The handle as the session would hold it.
        handle: &'a str,
    },
    /// A chat line, after the hub's own checks (trimmed, not empty, within the length limits, the
    /// sender in the lobby and not muted, within the rate limits) and before it is kept in the
    /// history or sent. [`HubRequestPolicy::check_chat`] may rewrite it.
    Chat {
        /// The lobby for lobby chat, `None` for global chat.
        room: Option<HubRoomView<'a>>,
        /// The line as sent.
        text: &'a str,
    },
}

impl HubRequestView<'_> {
    /// The stable kind name (`create`, `set_data`, `set_server`, `set_member_data`, `join`,
    /// `list`, `offer`, `ask_reach`, `handle`, `chat`).
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Create { .. } => "create",
            Self::SetData { .. } => "set_data",
            Self::SetServer { .. } => "set_server",
            Self::SetMemberData { .. } => "set_member_data",
            Self::Join { .. } => "join",
            Self::List => "list",
            Self::Offer { .. } => "offer",
            Self::AskReach { .. } => "ask_reach",
            Self::Handle { .. } => "handle",
            Self::Chat { .. } => "chat",
        }
    }

    /// The lobby data the request would leave: the proposed data of a `Create`, `SetData` or
    /// `SetServer`, the room's data for the others that name a room, `None` for `List`,
    /// `SetMemberData`, `Handle` and `Chat`.
    #[must_use]
    pub fn lobby_data(&self) -> Option<&BTreeMap<String, String>> {
        match self {
            Self::Create { data, .. } => Some(data),
            Self::SetData { proposed, .. } | Self::SetServer { proposed, .. } => Some(proposed),
            Self::Join { room } | Self::Offer { room } | Self::AskReach { room } => Some(room.data),
            Self::SetMemberData { .. } | Self::List | Self::Handle { .. } | Self::Chat { .. } => None,
        }
    }
}

/// An operator check on hub requests (ADR-11065). Implemented for every
/// `Fn(&HubRequestContext, &HubRequestView) -> Result<(), HubPolicyError> + Send + Sync`.
pub trait HubRequestPolicy: Send + Sync {
    /// `Ok` lets the request through; `Err` refuses it with the error's code, before anything
    /// changed.
    ///
    /// # Errors
    ///
    /// The refusal the hub sends.
    fn check(
        &self,
        context: &HubRequestContext<'_>,
        request: &HubRequestView<'_>,
    ) -> Result<(), HubPolicyError>;

    /// The verdict on a chat line ([`HubRequestView::Chat`]): `Ok(None)` sends it as written,
    /// `Ok(Some(text))` sends `text` in its place (kept in the history and delivered to every
    /// recipient, the sender included), `Err` refuses it. A rewrite is trimmed and must pass the
    /// hub's own chat checks again, or the line is refused `hub_chat_invalid`.
    ///
    /// The default calls [`HubRequestPolicy::check`] and never rewrites, so a closure policy
    /// allows or refuses chat; implement this method to rewrite.
    ///
    /// # Errors
    ///
    /// The refusal the hub sends.
    fn check_chat(
        &self,
        context: &HubRequestContext<'_>,
        request: &HubRequestView<'_>,
    ) -> Result<Option<String>, HubPolicyError> {
        self.check(context, request).map(|()| None)
    }

    /// A short name for the report (`lobby.hub_load`); defaults to `custom`.
    fn name(&self) -> &str {
        "custom"
    }
}

impl<F> HubRequestPolicy for F
where
    F: Fn(&HubRequestContext<'_>, &HubRequestView<'_>) -> Result<(), HubPolicyError> + Send + Sync,
{
    fn check(
        &self,
        context: &HubRequestContext<'_>,
        request: &HubRequestView<'_>,
    ) -> Result<(), HubPolicyError> {
        self(context, request)
    }
}

/// A ready policy for a release hub: lobbies that name a game must carry an allowed protocol.
///
/// A lobby whose data has `game_key` = `game` must hold `protocol_key` with one of `allowed`
/// (missing, malformed and later deleted or downgraded values are refused `protocol_mismatch`), and
/// every value of such a lobby must pass `text` when one is set (`listing_text_invalid`). Lobbies of
/// other games (another value, or no `game_key`) pass only when `other_games` is set: an operator
/// chooses explicitly rather than banning them by accident. Joins, offers and asks to a lobby that
/// does not pass (one created before the policy was installed) are refused the same way.
#[derive(Clone)]
pub struct GameProtocolPolicy {
    /// The lobby-data key naming the game (for example `regia.game`).
    pub game_key: String,
    /// The game this policy guards.
    pub game: String,
    /// The lobby-data key holding the game's protocol (for example `regia.protocol`).
    pub protocol_key: String,
    /// The protocol values allowed.
    pub allowed: Vec<String>,
    /// Whether lobbies of other games are allowed.
    pub other_games: bool,
    /// An optional display-text check on every value of the guarded game's lobbies.
    pub text: Option<fn(&str) -> bool>,
}

impl std::fmt::Debug for GameProtocolPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GameProtocolPolicy")
            .field("game_key", &self.game_key)
            .field("game", &self.game)
            .field("protocol_key", &self.protocol_key)
            .field("allowed", &self.allowed)
            .field("other_games", &self.other_games)
            .field("text", &self.text.is_some())
            .finish()
    }
}

impl GameProtocolPolicy {
    /// The code for a missing, malformed or disallowed protocol.
    pub const PROTOCOL_MISMATCH: &'static str = "protocol_mismatch";
    /// The code for a value the text check refused.
    pub const TEXT_INVALID: &'static str = "listing_text_invalid";
    /// The code for a lobby of another game while `other_games` is off.
    pub const OTHER_GAME: &'static str = "game_not_allowed";

    /// Checks one lobby's data.
    ///
    /// # Errors
    ///
    /// [`Self::PROTOCOL_MISMATCH`], [`Self::TEXT_INVALID`] or [`Self::OTHER_GAME`].
    pub fn check_data(&self, data: &BTreeMap<String, String>) -> Result<(), HubPolicyError> {
        if data.get(&self.game_key) != Some(&self.game) {
            return if self.other_games {
                Ok(())
            } else {
                Err(HubPolicyError::new(Self::OTHER_GAME))
            };
        }
        let protocol_ok = data
            .get(&self.protocol_key)
            .is_some_and(|p| self.allowed.iter().any(|a| a == p));
        if !protocol_ok {
            return Err(HubPolicyError::new(Self::PROTOCOL_MISMATCH));
        }
        if let Some(text) = self.text
            && data.values().any(|v| !text(v))
        {
            return Err(HubPolicyError::new(Self::TEXT_INVALID));
        }
        Ok(())
    }
}

impl HubRequestPolicy for GameProtocolPolicy {
    fn check(&self, _: &HubRequestContext<'_>, request: &HubRequestView<'_>) -> Result<(), HubPolicyError> {
        match request.lobby_data() {
            Some(data) => self.check_data(data),
            None => {
                if let HubRequestView::SetMemberData {
                    value: Some(v), room, ..
                } = request
                    && room.data.get(&self.game_key) == Some(&self.game)
                    && let Some(text) = self.text
                    && !text(v)
                {
                    return Err(HubPolicyError::new(Self::TEXT_INVALID));
                }
                Ok(())
            }
        }
    }

    fn name(&self) -> &str {
        "game_protocol"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_codes_fall_back() {
        assert_eq!(
            HubPolicyError::new("protocol_mismatch").code(),
            "protocol_mismatch"
        );
        for bad in [
            "",
            "Protocol",
            "hub_handle_taken",
            "a b",
            "x\u{202e}",
            "a".repeat(65).as_str(),
        ] {
            // Leaked strings make the 'static bound hold for the test's dynamic inputs.
            let leaked: &'static str = Box::leak(bad.to_owned().into_boxed_str());
            assert_eq!(
                HubPolicyError::new(leaked).code(),
                HubPolicyError::FALLBACK,
                "{bad:?}"
            );
        }
    }

    fn policy() -> GameProtocolPolicy {
        GameProtocolPolicy {
            game_key: "regia.game".into(),
            game: "partner-game".into(),
            protocol_key: "regia.protocol".into(),
            allowed: vec!["17".into()],
            other_games: false,
            text: Some(|v| {
                !v.chars()
                    .any(|c| c.is_control() || ('\u{202a}'..='\u{202e}').contains(&c))
            }),
        }
    }

    #[test]
    fn the_game_policy_refuses_old_missing_other_and_bad_text() {
        let p = policy();
        let data = |pairs: &[(&str, &str)]| {
            pairs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect::<BTreeMap<_, _>>()
        };
        assert_eq!(
            p.check_data(&data(&[("regia.game", "partner-game"), ("regia.protocol", "17")])),
            Ok(())
        );
        let code = |d| p.check_data(&d).map_err(|e| e.code());
        assert_eq!(
            code(data(&[("regia.game", "partner-game"), ("regia.protocol", "16")])),
            Err("protocol_mismatch")
        );
        assert_eq!(
            code(data(&[("regia.game", "partner-game")])),
            Err("protocol_mismatch")
        );
        assert_eq!(code(data(&[("regia.game", "other")])), Err("game_not_allowed"));
        assert_eq!(code(data(&[])), Err("game_not_allowed"));
        assert_eq!(
            code(data(&[
                ("regia.game", "partner-game"),
                ("regia.protocol", "17"),
                ("name", "a\u{202e}b")
            ])),
            Err("listing_text_invalid")
        );
        let open = GameProtocolPolicy {
            other_games: true,
            ..policy()
        };
        assert_eq!(open.check_data(&data(&[("regia.game", "other")])), Ok(()));
    }
}
