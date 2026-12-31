// SPDX-License-Identifier: MPL-2.0
//! Conversations over `regia_net` (feature `net`, ADR-3243, spec 56 § 14, guide
//! `book/agents/net-conversations.md`).
//!
//! The server runs the conversation: it steps the `.conv.ron` steps on its own clock (the session
//! tick), evaluates every condition and event, and decides when each line starts and which option a
//! choice takes. Clients only present: they receive the current line (conversation, line id,
//! speaker), the server tick it starts at and its planned length, and the offered options, and play
//! the voice and subtitles locally, in their own locale, at that tick. A client that joins, or comes
//! into the audience, mid-line gets the current line and starts it at the right offset. The only
//! thing a client sends is a pick ([`ConversationPick`]); the server checks it against the run's
//! [`ChoicePolicy`] and refuses the rest with a counted [`PickRefusal`].
//!
//! Who sees a run is its [`Audience`]: every peer, the peers within a radius (their relevance
//! viewpoints, or a position the game sets), a list of peers, or the peers the replication
//! relevance pipeline holds an anchor entity for. A listen server or an offline process presents
//! through the same client state ([`NetConversationClient`]) as a remote client.
//!
//! Opt-in: [`NetConversationPlugin`] registers two net messages, which changes the session's
//! protocol hash. Add it on every process of a session (after `NetPlugin` and `ConversationPlugin`),
//! in the same order relative to other net messages; a game that does not add it keeps its hash.
//!
//! Lines are timed on the server from its own localization (the source text for the estimate, its
//! clip table for voiced lines); a client shows each line for the server's planned length, so every
//! peer moves on together whatever its locale. A line starts [`NetConversationConfig::lead_ticks`]
//! after the server reaches it, so the message arrives before the start on a normal link.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use regia_app::FixedTime;
use regia_app::caption::{CaptionId, CaptionIds, CaptionSource, CaptionStart, CaptionStop, CaptionTime};
use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_ecs::ecs::message::Messages;
use regia_net::bits::{BitReader, BitWriter, DecodeError};
use regia_net::codec::{CodecContext, LayoutHasher, ReplicateCodec};
use regia_net::message::{
    Direction, NetMessage, NetMessages, NetSender, ToOwnerMessage, ToServerMessage, register_net_message,
};
use regia_net::model::{NetMode, PeerId};
use regia_net::plugin::NetSet;
use regia_net::relevance::NetInterest;
use regia_net::runtime::{NetEntities, NetNode};
use regia_net::settings::RateLimit;
use regia_ui::captions::CaptionClock;
use regia_ui::localization::Localization;
use serde::Serialize;

use super::asset::{ConversationAsset, Step};
use super::runner::{ConditionSource, ConversationRunner, FlagSet, RunnerEnv, SayRequest, VoiceStart};
use super::voice::{VoiceContext, plan_duration, resolve_voice};
use super::{
    ConversationError, ConversationLibrary, ConversationVoice, NullVoicePlayer, VoiceSeekResult, WorldEnv,
    with_localization, with_voice_player,
};

/// Options one choice may offer on the wire.
pub const MAX_CHOICE_OPTIONS: usize = 32;

/// Longest conversation id, line id or speaker id on the wire, in bytes.
pub const MAX_ID_BYTES: usize = 256;

/// Longest text key (prompt, option) on the wire, in bytes.
pub const MAX_KEY_BYTES: usize = 512;

/// Peers one [`Audience::Peers`] list may name.
pub const MAX_AUDIENCE_PEERS: usize = 1024;

/// Default [`NetConversationConfig::lead_ticks`]: 100 ms at 60 Hz.
pub const DEFAULT_LEAD_TICKS: u32 = 6;

/// Presented lines a [`NetConversationClient`] keeps for inspection.
pub const MAX_HISTORY: usize = 256;

/// The bit set in [`CaptionSource::Dialogue`]'s `run` for a caption of a net run, so it never
/// matches a local runner's run id.
pub const NET_RUN_CAPTION_BIT: u64 = 1 << 63;

/// The id of a net conversation run (server-assigned, the same on every peer).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub struct NetRunId(pub u32);

/// Who may pick an option of a run's choices.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ChoicePolicy {
    /// Only the initiating player. If the initiator leaves the audience, any participant picks.
    #[default]
    Initiator,
    /// Any participant; the first valid pick wins.
    FirstPick,
    /// Every participant votes; a strict majority of the participants, everyone having voted, or
    /// the timeout ends the vote.
    Vote,
}

impl ChoicePolicy {
    /// Lowercase name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Initiator => "initiator",
            Self::FirstPick => "first_pick",
            Self::Vote => "vote",
        }
    }

    fn to_wire(self) -> u64 {
        match self {
            Self::Initiator => 0,
            Self::FirstPick => 1,
            Self::Vote => 2,
        }
    }

    fn from_wire(v: u64) -> Result<Self, DecodeError> {
        match v {
            0 => Ok(Self::Initiator),
            1 => Ok(Self::FirstPick),
            2 => Ok(Self::Vote),
            _ => Err(DecodeError::Invalid("choice policy")),
        }
    }
}

/// How a tie (or a choice nobody picked) is broken.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TieRule {
    /// The lowest option index among the tied.
    #[default]
    LowestIndex,
    /// The initiator's vote, if it is among the tied; else the lowest index.
    Initiator,
    /// A seeded draw among the tied ([`ChoiceRules::seed`], the run and the choice): the same on
    /// every run with the same seed.
    Seeded,
}

impl TieRule {
    /// Lowercase name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LowestIndex => "lowest_index",
            Self::Initiator => "initiator",
            Self::Seeded => "seeded",
        }
    }

    fn to_wire(self) -> u64 {
        match self {
            Self::LowestIndex => 0,
            Self::Initiator => 1,
            Self::Seeded => 2,
        }
    }

    fn from_wire(v: u64) -> Result<Self, DecodeError> {
        match v {
            0 => Ok(Self::LowestIndex),
            1 => Ok(Self::Initiator),
            2 => Ok(Self::Seeded),
            _ => Err(DecodeError::Invalid("tie rule")),
        }
    }
}

/// The choice rules of one run, chosen when it starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ChoiceRules {
    /// Who picks.
    pub policy: ChoicePolicy,
    /// Ticks a choice waits from its start before the tie rule decides. `None`: no timeout, except
    /// that a vote always has one ([`DEFAULT_VOTE_TIMEOUT_TICKS`] when `None`).
    pub timeout_ticks: Option<u32>,
    /// The tie rule (also used at a timeout without a pick).
    pub tie: TieRule,
    /// The seed of [`TieRule::Seeded`].
    pub seed: u64,
    /// Offer options whose condition is false as disabled instead of hiding them (the single-player
    /// runner hides them).
    pub show_disabled: bool,
}

/// The timeout of a vote whose [`ChoiceRules::timeout_ticks`] is `None`: 10 s at 60 Hz.
pub const DEFAULT_VOTE_TIMEOUT_TICKS: u32 = 600;

impl Default for ChoiceRules {
    fn default() -> Self {
        Self {
            policy: ChoicePolicy::Initiator,
            timeout_ticks: None,
            tie: TieRule::LowestIndex,
            seed: 0,
            show_disabled: false,
        }
    }
}

impl ChoiceRules {
    /// Rules with this policy and the defaults otherwise.
    #[must_use]
    pub fn new(policy: ChoicePolicy) -> Self {
        Self {
            policy,
            ..Self::default()
        }
    }

    /// A vote with a timeout and a tie rule.
    #[must_use]
    pub fn vote(timeout_ticks: u32, tie: TieRule) -> Self {
        Self {
            policy: ChoicePolicy::Vote,
            timeout_ticks: Some(timeout_ticks),
            tie,
            ..Self::default()
        }
    }

    fn effective_timeout(&self) -> Option<u32> {
        match (self.policy, self.timeout_ticks) {
            (ChoicePolicy::Vote, None) => Some(DEFAULT_VOTE_TIMEOUT_TICKS),
            (_, t) => t,
        }
    }
}

/// Who sees a run (and so who may pick).
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum Audience {
    /// Every connected peer (and the host on a listen server or offline).
    All,
    /// The peers with a viewpoint within `radius` of `center`: a position set with
    /// [`NetConversations::set_peer_position`], else the viewpoints of the relevance pipeline
    /// (`NetInterest`). A member leaves at 1.1 × `radius`. The host of a listen server has no
    /// relevance viewpoint: it is in a radius audience only through a position set for
    /// `PeerId::SERVER`.
    Radius {
        /// The center.
        center: Vec3,
        /// The radius.
        radius: f32,
    },
    /// These peers (`PeerId::SERVER` is the host).
    Peers(Vec<PeerId>),
    /// The peers whose relevance holds `anchor` (a replicated entity, such as the NPC speaking).
    /// Without a `NetInterest` resource every peer holds it; the host always does.
    Relevant {
        /// The anchor entity.
        anchor: Entity,
    },
}

impl Audience {
    /// Lowercase name.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Radius { .. } => "radius",
            Self::Peers(_) => "peers",
            Self::Relevant { .. } => "relevant",
        }
    }
}

/// A request to run a conversation for the session ([`NetConversations::start`]).
#[derive(Debug, Clone, PartialEq)]
pub struct NetConversationStart {
    /// The conversation id.
    pub conversation: String,
    /// Start at this label.
    pub from: Option<String>,
    /// The initiating player's peer. `None`: the host when this process has local players.
    pub initiator: Option<PeerId>,
    /// The choice rules.
    pub rules: ChoiceRules,
    /// Who sees it.
    pub audience: Audience,
}

impl NetConversationStart {
    /// Every peer sees it, the initiator (the host) picks.
    pub fn new(conversation: impl Into<String>) -> Self {
        Self {
            conversation: conversation.into(),
            from: None,
            initiator: None,
            rules: ChoiceRules::default(),
            audience: Audience::All,
        }
    }
}

/// Why a server refused a pick. `code()` is the counter and agent name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum PickRefusal {
    /// No run with that id.
    UnknownRun,
    /// The run is not waiting for a choice.
    NoChoice,
    /// The pick names an older choice of the run.
    StaleChoice,
    /// The sender is not in the run's audience.
    NotParticipant,
    /// The policy does not let the sender pick (not the initiator).
    NotAllowed,
    /// The option index is not one of the offered options.
    OptionOutOfRange,
    /// The option is offered disabled.
    OptionDisabled,
    /// The choice has not started yet (its start tick, after the lead).
    TooEarly,
}

impl PickRefusal {
    /// Every refusal, in wire order.
    pub const ALL: [Self; 8] = [
        Self::UnknownRun,
        Self::NoChoice,
        Self::StaleChoice,
        Self::NotParticipant,
        Self::NotAllowed,
        Self::OptionOutOfRange,
        Self::OptionDisabled,
        Self::TooEarly,
    ];

    /// The lowercase code.
    #[must_use]
    pub fn code(self) -> &'static str {
        match self {
            Self::UnknownRun => "pick_unknown_run",
            Self::NoChoice => "pick_no_choice",
            Self::StaleChoice => "pick_stale_choice",
            Self::NotParticipant => "pick_not_participant",
            Self::NotAllowed => "pick_not_allowed",
            Self::OptionOutOfRange => "pick_option_out_of_range",
            Self::OptionDisabled => "pick_option_disabled",
            Self::TooEarly => "pick_too_early",
        }
    }

    fn to_wire(self) -> u64 {
        Self::ALL.iter().position(|r| *r == self).unwrap_or(0) as u64
    }

    fn from_wire(v: u64) -> Result<Self, DecodeError> {
        usize::try_from(v)
            .ok()
            .and_then(|i| Self::ALL.get(i).copied())
            .ok_or(DecodeError::Invalid("pick refusal"))
    }
}

/// How a choice was decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
#[non_exhaustive]
pub enum Resolution {
    /// A participant's pick (initiator or first pick).
    Picked {
        /// The peer that picked.
        by: PeerId,
    },
    /// An option has more than half of the participants' votes.
    Majority,
    /// Every participant voted; the most votes won.
    AllVoted,
    /// The timeout ended it.
    Timeout,
    /// No participant could pick (the audience is empty).
    NoChoosers,
}

impl Resolution {
    /// Lowercase name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Picked { .. } => "picked",
            Self::Majority => "majority",
            Self::AllVoted => "all_voted",
            Self::Timeout => "timeout",
            Self::NoChoosers => "no_choosers",
        }
    }
}

/// Why a run ended for a peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum EndReason {
    /// It reached `End` or ran out of steps.
    Finished,
    /// The server stopped it.
    Stopped,
    /// It failed (a missing label or line, the step budget).
    Error,
    /// The peer left its audience.
    LeftAudience,
}

impl EndReason {
    /// Lowercase name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Finished => "finished",
            Self::Stopped => "stopped",
            Self::Error => "error",
            Self::LeftAudience => "left_audience",
        }
    }

    fn to_wire(self) -> u64 {
        match self {
            Self::Finished => 0,
            Self::Stopped => 1,
            Self::Error => 2,
            Self::LeftAudience => 3,
        }
    }

    fn from_wire(v: u64) -> Result<Self, DecodeError> {
        match v {
            0 => Ok(Self::Finished),
            1 => Ok(Self::Stopped),
            2 => Ok(Self::Error),
            3 => Ok(Self::LeftAudience),
            _ => Err(DecodeError::Invalid("end reason")),
        }
    }
}

// ---- wire ---------------------------------------------------------------------------------------

/// A run begins for this peer (also the first message a late joiner gets).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireBegin {
    /// The run.
    pub run: u32,
    /// The conversation id.
    pub conversation: String,
    /// Who picks.
    pub policy: ChoicePolicy,
    /// The tie rule.
    pub tie: TieRule,
    /// The initiator, if any.
    pub initiator: Option<PeerId>,
}

/// A line starts at `start_tick`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireLine {
    /// The run.
    pub run: u32,
    /// The line's sequence number in the run (from 1).
    pub seq: u32,
    /// The line id in the run's conversation.
    pub line: String,
    /// The speaker id.
    pub speaker: String,
    /// The server tick the line starts at.
    pub start_tick: u64,
    /// The server's planned length, microseconds.
    pub planned_us: u64,
}

/// One offered option.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireOption {
    /// The option's text key (each peer resolves it in its locale).
    pub text: String,
    /// Whether it may be picked.
    pub enabled: bool,
}

/// A choice is offered (sent again to a peer whose right to pick changed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireChoice {
    /// The run.
    pub run: u32,
    /// The choice's sequence number in the run (from 1); a pick names it.
    pub choice: u32,
    /// The prompt's text key.
    pub prompt: Option<String>,
    /// The options; a pick names an index into this list.
    pub options: Vec<WireOption>,
    /// The server tick it is shown at.
    pub start_tick: u64,
    /// The server tick it times out at.
    pub deadline_tick: Option<u64>,
    /// Whether this peer may pick.
    pub can_choose: bool,
}

/// The votes so far.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireTally {
    /// The run.
    pub run: u32,
    /// The choice.
    pub choice: u32,
    /// Votes per option.
    pub votes: Vec<u32>,
    /// Participants that voted.
    pub voters: u32,
    /// Participants that may vote.
    pub eligible: u32,
}

/// A choice was decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireResolved {
    /// The run.
    pub run: u32,
    /// The choice.
    pub choice: u32,
    /// The option taken.
    pub option: u32,
    /// How.
    pub how: Resolution,
    /// The tie rule broke a tie.
    pub tie_broken: bool,
}

/// The server refused this peer's pick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireRefused {
    /// The run named by the pick.
    pub run: u32,
    /// The choice named by the pick.
    pub choice: u32,
    /// Why.
    pub reason: PickRefusal,
}

/// The run ended for this peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireEnd {
    /// The run.
    pub run: u32,
    /// Why.
    pub reason: EndReason,
}

/// Server to one peer, reliable and ordered: everything a peer needs to present a run, in one type
/// so the order between a line, a choice and its end holds.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum NetConversationMessage {
    /// A run begins for this peer.
    Begin(WireBegin),
    /// A line starts.
    Line(WireLine),
    /// A choice is offered.
    Choice(WireChoice),
    /// The votes so far.
    Tally(WireTally),
    /// A choice was decided.
    Resolved(WireResolved),
    /// This peer's pick was refused.
    Refused(WireRefused),
    /// The run ended for this peer.
    End(WireEnd),
}

impl NetConversationMessage {
    /// The run the message is about.
    #[must_use]
    pub fn run(&self) -> u32 {
        match self {
            Self::Begin(m) => m.run,
            Self::Line(m) => m.run,
            Self::Choice(m) => m.run,
            Self::Tally(m) => m.run,
            Self::Resolved(m) => m.run,
            Self::Refused(m) => m.run,
            Self::End(m) => m.run,
        }
    }
}

impl NetMessage for NetConversationMessage {
    const DIRECTION: Direction = Direction::ToOwner;

    fn message_id() -> &'static str {
        "regia_framework::conversation::NetConversationMessage"
    }
}
impl ToOwnerMessage for NetConversationMessage {}

/// Client to server: pick `option` of choice `choice` of run `run` (a vote under
/// [`ChoicePolicy::Vote`]; a later vote replaces an earlier one).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConversationPick {
    /// The run.
    pub run: u32,
    /// The choice's sequence number.
    pub choice: u32,
    /// The option index.
    pub option: u32,
}

impl NetMessage for ConversationPick {
    const DIRECTION: Direction = Direction::ToServer;
    const RATE_LIMIT: Option<RateLimit> = Some(RateLimit {
        count: 10,
        per_ticks: 60,
    });

    fn message_id() -> &'static str {
        "regia_framework::conversation::ConversationPick"
    }
}
impl ToServerMessage for ConversationPick {}

fn put_str(w: &mut BitWriter, s: &str, max: usize) {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    w.write_varint(end as u64);
    w.write_bytes(&s.as_bytes()[..end]);
}

fn get_str(r: &mut BitReader, max: usize) -> Result<String, DecodeError> {
    let n = r.read_len(max)?;
    let bytes = r.read_bytes(n)?;
    String::from_utf8(bytes).map_err(|_| DecodeError::Invalid("string is not UTF-8"))
}

fn get_u32(r: &mut BitReader, what: &'static str) -> Result<u32, DecodeError> {
    u32::try_from(r.read_varint()?).map_err(|_| DecodeError::Invalid(what))
}

fn put_peer(w: &mut BitWriter, peer: Option<PeerId>) {
    match peer {
        None => w.write_bool(false),
        Some(p) => {
            w.write_bool(true);
            w.write_varint(u64::from(p.0));
        }
    }
}

fn get_peer(r: &mut BitReader) -> Result<Option<PeerId>, DecodeError> {
    if !r.read_bool()? {
        return Ok(None);
    }
    Ok(Some(PeerId(get_u32(r, "peer id")?)))
}

fn put_resolution(w: &mut BitWriter, how: Resolution) {
    match how {
        Resolution::Picked { by } => {
            w.write_varint(0);
            w.write_varint(u64::from(by.0));
        }
        Resolution::Majority => w.write_varint(1),
        Resolution::AllVoted => w.write_varint(2),
        Resolution::Timeout => w.write_varint(3),
        Resolution::NoChoosers => w.write_varint(4),
    }
}

fn get_resolution(r: &mut BitReader) -> Result<Resolution, DecodeError> {
    Ok(match r.read_varint()? {
        0 => Resolution::Picked {
            by: PeerId(get_u32(r, "peer id")?),
        },
        1 => Resolution::Majority,
        2 => Resolution::AllVoted,
        3 => Resolution::Timeout,
        4 => Resolution::NoChoosers,
        _ => return Err(DecodeError::Invalid("resolution")),
    })
}

impl ReplicateCodec for NetConversationMessage {
    fn encode(&self, w: &mut BitWriter, _cx: &CodecContext) {
        match self {
            Self::Begin(m) => {
                w.write_varint(0);
                w.write_varint(u64::from(m.run));
                put_str(w, &m.conversation, MAX_ID_BYTES);
                w.write_varint(m.policy.to_wire());
                w.write_varint(m.tie.to_wire());
                put_peer(w, m.initiator);
            }
            Self::Line(m) => {
                w.write_varint(1);
                w.write_varint(u64::from(m.run));
                w.write_varint(u64::from(m.seq));
                put_str(w, &m.line, MAX_ID_BYTES);
                put_str(w, &m.speaker, MAX_ID_BYTES);
                w.write_varint(m.start_tick);
                w.write_varint(m.planned_us);
            }
            Self::Choice(m) => {
                w.write_varint(2);
                w.write_varint(u64::from(m.run));
                w.write_varint(u64::from(m.choice));
                match &m.prompt {
                    None => w.write_bool(false),
                    Some(p) => {
                        w.write_bool(true);
                        put_str(w, p, MAX_KEY_BYTES);
                    }
                }
                let n = m.options.len().min(MAX_CHOICE_OPTIONS);
                w.write_varint(n as u64);
                for o in &m.options[..n] {
                    put_str(w, &o.text, MAX_KEY_BYTES);
                    w.write_bool(o.enabled);
                }
                w.write_varint(m.start_tick);
                match m.deadline_tick {
                    None => w.write_bool(false),
                    Some(d) => {
                        w.write_bool(true);
                        w.write_varint(d);
                    }
                }
                w.write_bool(m.can_choose);
            }
            Self::Tally(m) => {
                w.write_varint(3);
                w.write_varint(u64::from(m.run));
                w.write_varint(u64::from(m.choice));
                let n = m.votes.len().min(MAX_CHOICE_OPTIONS);
                w.write_varint(n as u64);
                for v in &m.votes[..n] {
                    w.write_varint(u64::from(*v));
                }
                w.write_varint(u64::from(m.voters));
                w.write_varint(u64::from(m.eligible));
            }
            Self::Resolved(m) => {
                w.write_varint(4);
                w.write_varint(u64::from(m.run));
                w.write_varint(u64::from(m.choice));
                w.write_varint(u64::from(m.option));
                put_resolution(w, m.how);
                w.write_bool(m.tie_broken);
            }
            Self::Refused(m) => {
                w.write_varint(5);
                w.write_varint(u64::from(m.run));
                w.write_varint(u64::from(m.choice));
                w.write_varint(m.reason.to_wire());
            }
            Self::End(m) => {
                w.write_varint(6);
                w.write_varint(u64::from(m.run));
                w.write_varint(m.reason.to_wire());
            }
        }
    }

    fn decode(r: &mut BitReader, _cx: &CodecContext) -> Result<Self, DecodeError> {
        let tag = r.read_varint()?;
        let run = get_u32(r, "run")?;
        Ok(match tag {
            0 => Self::Begin(WireBegin {
                run,
                conversation: get_str(r, MAX_ID_BYTES)?,
                policy: ChoicePolicy::from_wire(r.read_varint()?)?,
                tie: TieRule::from_wire(r.read_varint()?)?,
                initiator: get_peer(r)?,
            }),
            1 => Self::Line(WireLine {
                run,
                seq: get_u32(r, "line seq")?,
                line: get_str(r, MAX_ID_BYTES)?,
                speaker: get_str(r, MAX_ID_BYTES)?,
                start_tick: r.read_varint()?,
                planned_us: r.read_varint()?,
            }),
            2 => {
                let choice = get_u32(r, "choice")?;
                let prompt = if r.read_bool()? {
                    Some(get_str(r, MAX_KEY_BYTES)?)
                } else {
                    None
                };
                let n = r.read_len(MAX_CHOICE_OPTIONS)?;
                let mut options = Vec::with_capacity(n);
                for _ in 0..n {
                    options.push(WireOption {
                        text: get_str(r, MAX_KEY_BYTES)?,
                        enabled: r.read_bool()?,
                    });
                }
                let start_tick = r.read_varint()?;
                let deadline_tick = if r.read_bool()? {
                    Some(r.read_varint()?)
                } else {
                    None
                };
                Self::Choice(WireChoice {
                    run,
                    choice,
                    prompt,
                    options,
                    start_tick,
                    deadline_tick,
                    can_choose: r.read_bool()?,
                })
            }
            3 => {
                let choice = get_u32(r, "choice")?;
                let n = r.read_len(MAX_CHOICE_OPTIONS)?;
                let mut votes = Vec::with_capacity(n);
                for _ in 0..n {
                    votes.push(get_u32(r, "votes")?);
                }
                Self::Tally(WireTally {
                    run,
                    choice,
                    votes,
                    voters: get_u32(r, "voters")?,
                    eligible: get_u32(r, "eligible")?,
                })
            }
            4 => Self::Resolved(WireResolved {
                run,
                choice: get_u32(r, "choice")?,
                option: get_u32(r, "option")?,
                how: get_resolution(r)?,
                tie_broken: r.read_bool()?,
            }),
            5 => Self::Refused(WireRefused {
                run,
                choice: get_u32(r, "choice")?,
                reason: PickRefusal::from_wire(r.read_varint()?)?,
            }),
            6 => Self::End(WireEnd {
                run,
                reason: EndReason::from_wire(r.read_varint()?)?,
            }),
            _ => return Err(DecodeError::Invalid("conversation message tag")),
        })
    }

    fn layout(h: &mut LayoutHasher) {
        h.write_str("regia_framework::conversation::NetConversationMessage/1");
    }
}

impl ReplicateCodec for ConversationPick {
    fn encode(&self, w: &mut BitWriter, _cx: &CodecContext) {
        w.write_varint(u64::from(self.run));
        w.write_varint(u64::from(self.choice));
        w.write_varint(u64::from(self.option));
    }

    fn decode(r: &mut BitReader, _cx: &CodecContext) -> Result<Self, DecodeError> {
        Ok(Self {
            run: get_u32(r, "run")?,
            choice: get_u32(r, "choice")?,
            option: get_u32(r, "option")?,
        })
    }

    fn layout(h: &mut LayoutHasher) {
        h.write_str("regia_framework::conversation::ConversationPick/1");
    }
}

// ---- ECS messages -------------------------------------------------------------------------------

/// Server: an `Event` step of a net run ran (events run on the server only).
#[derive(Message, Debug, Clone, PartialEq, Eq)]
pub struct NetConversationEvent {
    /// The run.
    pub run: NetRunId,
    /// The event name.
    pub name: String,
}

/// Server: a net run ended.
#[derive(Message, Debug, Clone, PartialEq, Eq)]
pub struct NetConversationFinished {
    /// The run.
    pub run: NetRunId,
    /// Why.
    pub reason: EndReason,
    /// The error text for `Error`.
    pub detail: Option<String>,
}

/// A presenting peer: a line started showing (`offset_us` > 0 for a late start).
#[derive(Message, Debug, Clone, PartialEq, Eq)]
pub struct NetConversationLineStarted {
    /// The run.
    pub run: NetRunId,
    /// `<conversation>#<line>`.
    pub line: String,
    /// The speaker id.
    pub speaker: String,
    /// The server tick it started at.
    pub start_tick: u64,
    /// How far into the line this peer started, microseconds.
    pub offset_us: u64,
}

/// One option as a presenting peer shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NetChoiceOption {
    /// The index a pick names.
    pub index: u32,
    /// The text key.
    pub key: String,
    /// The text in this peer's locale (the key without a localization).
    pub text: String,
    /// Whether it may be picked.
    pub enabled: bool,
}

/// A presenting peer: a choice is offered (again when this peer's right to pick changed).
#[derive(Message, Debug, Clone, PartialEq, Eq)]
pub struct NetConversationChoiceOffered {
    /// The run.
    pub run: NetRunId,
    /// The choice's sequence number.
    pub choice: u32,
    /// The prompt, resolved.
    pub prompt: Option<String>,
    /// The options.
    pub options: Vec<NetChoiceOption>,
    /// The server tick it times out at.
    pub deadline_tick: Option<u64>,
    /// Whether this peer may pick ([`NetConversationClient::pick`]).
    pub can_choose: bool,
}

/// A presenting peer: a choice was decided.
#[derive(Message, Debug, Clone, PartialEq, Eq)]
pub struct NetConversationChoiceResolved {
    /// The run.
    pub run: NetRunId,
    /// The choice.
    pub choice: u32,
    /// The option taken.
    pub option: u32,
    /// How.
    pub how: Resolution,
}

/// A presenting peer: a run ended for it.
#[derive(Message, Debug, Clone, PartialEq, Eq)]
pub struct NetConversationEnded {
    /// The run.
    pub run: NetRunId,
    /// Why.
    pub reason: EndReason,
}

// ---- server -------------------------------------------------------------------------------------

/// Server settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct NetConversationConfig {
    /// Ticks between the server reaching a line or a choice and its start, so the message arrives
    /// first. 0 starts it at once (a client then always joins a little late).
    pub lead_ticks: u32,
}

impl Default for NetConversationConfig {
    fn default() -> Self {
        Self {
            lead_ticks: DEFAULT_LEAD_TICKS,
        }
    }
}

/// Server counters (`net.conversation_state`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct NetConversationStats {
    /// Runs started.
    pub runs_started: u64,
    /// Runs ended (any reason).
    pub runs_ended: u64,
    /// Lines started.
    pub lines: u64,
    /// Choices offered.
    pub choices: u64,
    /// Choices decided.
    pub resolved: u64,
    /// Choices decided by a timeout.
    pub timeouts: u64,
    /// Ties the tie rule broke.
    pub ties_broken: u64,
    /// Picks and votes accepted.
    pub picks_accepted: u64,
    /// Votes that replaced the same peer's earlier vote.
    pub votes_changed: u64,
    /// Refused picks by [`PickRefusal::code`].
    pub refused: BTreeMap<String, u64>,
    /// Catch-ups sent to a peer that came into an audience mid-run.
    pub catch_ups: u64,
    /// Peers that left an audience while connected.
    pub left_audience: u64,
    /// Choices whose initiator left, so any participant picks.
    pub initiator_fallbacks: u64,
    /// Messages sent to peers.
    pub messages_sent: u64,
    /// Messages the transport refused.
    pub send_errors: u64,
}

#[derive(Debug, Clone)]
struct OptionState {
    text: String,
    goto: String,
    enabled: bool,
}

#[derive(Debug, Clone)]
struct ChoiceState {
    seq: u32,
    prompt: Option<String>,
    options: Vec<OptionState>,
    start_tick: u64,
    deadline: Option<u64>,
    votes: BTreeMap<PeerId, u32>,
    /// What each member was told about its right to pick.
    told: BTreeMap<PeerId, bool>,
    fallback_counted: bool,
}

#[derive(Debug, Clone)]
struct LineState {
    seq: u32,
    line: String,
    speaker: String,
    start_tick: u64,
    planned_us: u64,
    end_tick: u64,
}

#[derive(Debug, Clone)]
enum Phase {
    Running,
    Line(LineState),
    Choice(ChoiceState),
    Done(EndReason, Option<String>),
}

#[derive(Debug, Clone)]
struct ServerRun {
    id: u32,
    conversation: String,
    pc: usize,
    phase: Phase,
    rules: ChoiceRules,
    initiator: Option<PeerId>,
    audience: Audience,
    members: BTreeSet<PeerId>,
    line_seq: u32,
    choice_seq: u32,
    /// Not yet seen by a server tick (the default initiator is set then).
    fresh: bool,
}

/// One run as `net.conversation_state` shows it (server).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct NetRunInfo {
    /// The run.
    pub run: u32,
    /// The conversation.
    pub conversation: String,
    /// `running`, `line`, `choice` or `done`.
    pub state: &'static str,
    /// The policy.
    pub policy: ChoicePolicy,
    /// The tie rule.
    pub tie: TieRule,
    /// The initiator.
    pub initiator: Option<u32>,
    /// The audience kind.
    pub audience: &'static str,
    /// The peers in the audience (0 is the host).
    pub members: Vec<u32>,
    /// The showing line: `{ seq, line, speaker, start_tick, end_tick, planned_us }`.
    pub line: Option<serde_json::Value>,
    /// The open choice: `{ choice, options: [{ index, text, enabled, votes }], start_tick, deadline_tick, voters, eligible }`.
    pub choice: Option<serde_json::Value>,
}

/// The server side: starts and steps net runs. Present on every process the plugin is on; only a
/// server (`NetMode::is_server`) steps runs.
#[derive(Resource, Default)]
pub struct NetConversations {
    /// Settings.
    pub config: NetConversationConfig,
    /// Condition flags (server-side; a client's flags never change a branch).
    pub flags: FlagSet,
    runs: BTreeMap<u32, ServerRun>,
    next_run: u32,
    sources: Vec<Box<dyn ConditionSource>>,
    positions: BTreeMap<PeerId, Vec3>,
    stopped: Vec<u32>,
    warned: BTreeSet<String>,
    stats: NetConversationStats,
}

impl std::fmt::Debug for NetConversations {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NetConversations")
            .field("runs", &self.runs.len())
            .field("stats", &self.stats)
            .finish()
    }
}

impl NetConversations {
    /// Starts a run for the session; it steps on the next server tick (only a server steps runs).
    /// Errors: `NotFound`, `LabelNotFound`, `InvalidParams` (a conversation, line or speaker id
    /// longer than [`MAX_ID_BYTES`] or a choice key longer than [`MAX_KEY_BYTES`], a peer list
    /// longer than [`MAX_AUDIENCE_PEERS`], a radius that is not finite and positive).
    pub fn start(
        &mut self,
        library: &ConversationLibrary,
        start: NetConversationStart,
    ) -> Result<NetRunId, ConversationError> {
        if start.conversation.len() > MAX_ID_BYTES {
            return Err(ConversationError::InvalidParams(format!(
                "conversation id longer than {MAX_ID_BYTES} bytes"
            )));
        }
        let asset = library
            .conversations
            .get(&start.conversation)
            .ok_or_else(|| ConversationError::NotFound(start.conversation.clone()))?;
        // Ids and keys travel capped: refuse a conversation that would arrive cut.
        let too_long = asset
            .lines
            .iter()
            .any(|l| l.id.len() > MAX_ID_BYTES || l.speaker.len() > MAX_ID_BYTES)
            || asset.steps.iter().any(|step| match step {
                Step::Choice { prompt, options } => {
                    prompt.as_ref().is_some_and(|p| p.len() > MAX_KEY_BYTES)
                        || options.iter().any(|o| o.text.len() > MAX_KEY_BYTES)
                }
                _ => false,
            });
        if too_long {
            return Err(ConversationError::InvalidParams(format!(
                "a line or speaker id longer than {MAX_ID_BYTES} bytes, or a choice key longer than \
                 {MAX_KEY_BYTES} bytes, in `{}`",
                start.conversation
            )));
        }
        let pc = match &start.from {
            Some(label) => *asset
                .labels()
                .get(label)
                .ok_or_else(|| ConversationError::LabelNotFound(label.clone()))?,
            None => 0,
        };
        match &start.audience {
            Audience::Peers(list) if list.len() > MAX_AUDIENCE_PEERS => {
                return Err(ConversationError::InvalidParams(format!(
                    "more than {MAX_AUDIENCE_PEERS} audience peers"
                )));
            }
            Audience::Radius { radius, .. } if !(radius.is_finite() && *radius > 0.0) => {
                return Err(ConversationError::InvalidParams(
                    "the audience radius must be finite and positive".into(),
                ));
            }
            _ => {}
        }
        self.next_run = self.next_run.wrapping_add(1).max(1);
        let id = self.next_run;
        self.runs.insert(
            id,
            ServerRun {
                id,
                conversation: start.conversation,
                pc,
                phase: Phase::Running,
                rules: start.rules,
                initiator: start.initiator,
                audience: start.audience,
                members: BTreeSet::new(),
                line_seq: 0,
                choice_seq: 0,
                fresh: true,
            },
        );
        self.stats.runs_started += 1;
        Ok(NetRunId(id))
    }

    /// Stops a run: its peers get `End { Stopped }` on the next server tick.
    pub fn stop(&mut self, run: NetRunId) {
        if self.runs.contains_key(&run.0) {
            self.stopped.push(run.0);
        }
    }

    /// Adds a condition source, asked after [`Self::flags`] in the order added.
    pub fn add_source(&mut self, source: Box<dyn ConditionSource>) {
        self.sources.push(source);
    }

    /// Sets the position [`Audience::Radius`] uses for a peer (`PeerId::SERVER` is the host); it
    /// wins over the relevance viewpoints.
    pub fn set_peer_position(&mut self, peer: PeerId, position: Vec3) {
        self.positions.insert(peer, position);
    }

    /// Forgets a position set with [`Self::set_peer_position`].
    pub fn clear_peer_position(&mut self, peer: PeerId) {
        self.positions.remove(&peer);
    }

    /// The counters.
    #[must_use]
    pub fn stats(&self) -> &NetConversationStats {
        &self.stats
    }

    /// The live runs, in id order.
    #[must_use]
    pub fn runs(&self) -> Vec<NetRunInfo> {
        self.runs.values().map(run_info).collect()
    }

    /// The audience members of a run (`PeerId::SERVER` is the host).
    #[must_use]
    pub fn members(&self, run: NetRunId) -> Option<Vec<PeerId>> {
        self.runs.get(&run.0).map(|r| r.members.iter().copied().collect())
    }

    fn eval(&mut self, name: &str) -> bool {
        if let Some(v) = self.flags.eval(name) {
            return v;
        }
        for source in &self.sources {
            if let Some(v) = source.eval(name) {
                return v;
            }
        }
        if self.warned.insert(name.to_string()) {
            tracing::warn!(
                condition = name,
                "net conversation condition unknown to every source; treated as false"
            );
        }
        false
    }

    fn refuse(&mut self, reason: PickRefusal) {
        *self.stats.refused.entry(reason.code().to_string()).or_insert(0) += 1;
    }
}

fn run_info(r: &ServerRun) -> NetRunInfo {
    let eligible = eligible_of(r);
    NetRunInfo {
        run: r.id,
        conversation: r.conversation.clone(),
        state: match r.phase {
            Phase::Running => "running",
            Phase::Line(_) => "line",
            Phase::Choice(_) => "choice",
            Phase::Done(..) => "done",
        },
        policy: r.rules.policy,
        tie: r.rules.tie,
        initiator: r.initiator.map(|p| p.0),
        audience: r.audience.as_str(),
        members: r.members.iter().map(|p| p.0).collect(),
        line: match &r.phase {
            Phase::Line(l) => Some(serde_json::json!({
                "seq": l.seq,
                "line": l.line,
                "speaker": l.speaker,
                "start_tick": l.start_tick,
                "end_tick": l.end_tick,
                "planned_us": l.planned_us,
            })),
            _ => None,
        },
        choice: match &r.phase {
            Phase::Choice(c) => {
                let counts = vote_counts(c, &eligible);
                let options: Vec<serde_json::Value> = c
                    .options
                    .iter()
                    .enumerate()
                    .map(|(i, o)| {
                        serde_json::json!({
                            "index": i,
                            "text": o.text,
                            "enabled": o.enabled,
                            "votes": counts.get(i).copied().unwrap_or(0),
                        })
                    })
                    .collect();
                Some(serde_json::json!({
                    "choice": c.seq,
                    "prompt": c.prompt,
                    "options": options,
                    "start_tick": c.start_tick,
                    "deadline_tick": c.deadline,
                    "voters": c.votes.keys().filter(|p| eligible.contains(p)).count(),
                    "eligible": eligible.len(),
                }))
            }
            _ => None,
        },
    }
}

/// The peers that may pick in a run's open choice.
fn eligible_of(run: &ServerRun) -> BTreeSet<PeerId> {
    match (run.rules.policy, run.initiator) {
        (ChoicePolicy::Initiator, Some(init)) if run.members.contains(&init) => BTreeSet::from([init]),
        _ => run.members.clone(),
    }
}

fn vote_counts(choice: &ChoiceState, eligible: &BTreeSet<PeerId>) -> Vec<u32> {
    let mut counts = vec![0u32; choice.options.len()];
    for (peer, option) in &choice.votes {
        if eligible.contains(peer)
            && let Some(c) = counts.get_mut(*option as usize)
        {
            *c += 1;
        }
    }
    counts
}

/// SplitMix64 (a public-domain mixer, `docs/provenance.md`): the seeded tie draw.
fn mix64(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// The decision among `tied` (non-empty, ascending) by the rule.
fn break_tie(
    rules: &ChoiceRules,
    run: u32,
    choice: &ChoiceState,
    initiator: Option<PeerId>,
    tied: &[u32],
) -> u32 {
    match rules.tie {
        TieRule::LowestIndex => tied[0],
        TieRule::Initiator => initiator
            .and_then(|p| choice.votes.get(&p))
            .filter(|v| tied.contains(v))
            .copied()
            .unwrap_or(tied[0]),
        TieRule::Seeded => {
            let draw = mix64(rules.seed ^ (u64::from(run) << 32) ^ u64::from(choice.seq));
            tied[(draw % tied.len() as u64) as usize]
        }
    }
}

/// Decides a vote or a timed-out choice by counts: the most votes, ties by the rule. `None` when no
/// option is enabled.
fn decide_by_counts(
    rules: &ChoiceRules,
    run: u32,
    choice: &ChoiceState,
    initiator: Option<PeerId>,
    counts: &[u32],
) -> Option<(u32, bool)> {
    let enabled: Vec<u32> = (0..choice.options.len() as u32)
        .filter(|&i| choice.options[i as usize].enabled)
        .collect();
    let best = enabled
        .iter()
        .map(|&i| counts.get(i as usize).copied().unwrap_or(0))
        .max()?;
    let tied: Vec<u32> = enabled
        .into_iter()
        .filter(|&i| counts.get(i as usize).copied().unwrap_or(0) == best)
        .collect();
    if tied.len() == 1 {
        return Some((tied[0], false));
    }
    // With no votes at all the rule picks a default; a tie is broken only between votes.
    Some((break_tie(rules, run, choice, initiator, &tied), best > 0))
}

/// What a server tick needs besides the runs.
struct ServerCx<'a> {
    now: u64,
    lead: u64,
    tick_us: u64,
    library: &'a ConversationLibrary,
    loc: Option<&'a Localization>,
}

/// One server tick over the runs: membership is already set; `picks` are this tick's picks.
fn server_step(
    conv: &mut NetConversations,
    cx: &ServerCx,
    picks: Vec<(PeerId, ConversationPick)>,
    out: &mut Vec<(PeerId, NetConversationMessage)>,
    events: &mut Vec<NetConversationEvent>,
    finished: &mut Vec<NetConversationFinished>,
) {
    for (from, pick) in picks {
        handle_pick(conv, cx, from, pick, out);
    }
    for id in std::mem::take(&mut conv.stopped) {
        if let Some(run) = conv.runs.get_mut(&id)
            && !matches!(run.phase, Phase::Done(..))
        {
            run.phase = Phase::Done(EndReason::Stopped, None);
        }
    }
    let ids: Vec<u32> = conv.runs.keys().copied().collect();
    for id in ids {
        resolve_choice(conv, cx, id, out);
        step_run(conv, cx, id, out, events);
        sync_choice_rights(conv, id, out);
    }
    let done: Vec<u32> = conv
        .runs
        .iter()
        .filter(|(_, r)| matches!(r.phase, Phase::Done(..)))
        .map(|(id, _)| *id)
        .collect();
    for id in done {
        let Some(run) = conv.runs.remove(&id) else {
            continue;
        };
        let Phase::Done(reason, detail) = run.phase else {
            continue;
        };
        for &peer in &run.members {
            out.push((peer, NetConversationMessage::End(WireEnd { run: id, reason })));
        }
        conv.stats.runs_ended += 1;
        finished.push(NetConversationFinished {
            run: NetRunId(id),
            reason,
            detail,
        });
    }
}

fn refuse_pick(
    conv: &mut NetConversations,
    from: PeerId,
    pick: &ConversationPick,
    reason: PickRefusal,
    out: &mut Vec<(PeerId, NetConversationMessage)>,
) {
    conv.refuse(reason);
    out.push((
        from,
        NetConversationMessage::Refused(WireRefused {
            run: pick.run,
            choice: pick.choice,
            reason,
        }),
    ));
}

fn handle_pick(
    conv: &mut NetConversations,
    cx: &ServerCx,
    from: PeerId,
    pick: ConversationPick,
    out: &mut Vec<(PeerId, NetConversationMessage)>,
) {
    if let Err(reason) = check_pick(conv, cx.now, from, &pick) {
        refuse_pick(conv, from, &pick, reason, out);
        return;
    }
    let Some(run) = conv.runs.get_mut(&pick.run) else {
        return;
    };
    let policy = run.rules.policy;
    let Phase::Choice(choice) = &mut run.phase else {
        return;
    };
    conv.stats.picks_accepted += 1;
    if policy == ChoicePolicy::Vote {
        if let Some(prev) = choice.votes.insert(from, pick.option)
            && prev != pick.option
        {
            conv.stats.votes_changed += 1;
        }
        let eligible = eligible_of(run);
        if let Phase::Choice(choice) = &run.phase {
            let counts = vote_counts(choice, &eligible);
            let voters = choice.votes.keys().filter(|p| eligible.contains(p)).count() as u32;
            for &peer in &run.members {
                out.push((
                    peer,
                    NetConversationMessage::Tally(WireTally {
                        run: run.id,
                        choice: choice.seq,
                        votes: counts.clone(),
                        voters,
                        eligible: eligible.len() as u32,
                    }),
                ));
            }
        }
        return;
    }
    let seq = choice.seq;
    let goto = choice.options[pick.option as usize].goto.clone();
    finish_choice(
        conv,
        cx,
        pick.run,
        seq,
        pick.option,
        goto,
        Resolution::Picked { by: from },
        false,
        out,
    );
}

fn check_pick(
    conv: &NetConversations,
    now: u64,
    from: PeerId,
    pick: &ConversationPick,
) -> Result<(), PickRefusal> {
    let run = conv.runs.get(&pick.run).ok_or(PickRefusal::UnknownRun)?;
    let Phase::Choice(choice) = &run.phase else {
        return Err(if pick.choice <= run.choice_seq {
            PickRefusal::StaleChoice
        } else {
            PickRefusal::NoChoice
        });
    };
    if pick.choice != choice.seq {
        return Err(if pick.choice < choice.seq {
            PickRefusal::StaleChoice
        } else {
            PickRefusal::NoChoice
        });
    }
    if !run.members.contains(&from) {
        return Err(PickRefusal::NotParticipant);
    }
    if !eligible_of(run).contains(&from) {
        return Err(PickRefusal::NotAllowed);
    }
    let option = choice
        .options
        .get(pick.option as usize)
        .ok_or(PickRefusal::OptionOutOfRange)?;
    if !option.enabled {
        return Err(PickRefusal::OptionDisabled);
    }
    if now < choice.start_tick {
        return Err(PickRefusal::TooEarly);
    }
    Ok(())
}

/// Closes the open choice of `run` with `option` and continues at its label.
#[allow(clippy::too_many_arguments)] // One call site per resolution path; a struct would only rename them.
fn finish_choice(
    conv: &mut NetConversations,
    cx: &ServerCx,
    run_id: u32,
    seq: u32,
    option: u32,
    goto: String,
    how: Resolution,
    tie_broken: bool,
    out: &mut Vec<(PeerId, NetConversationMessage)>,
) {
    let Some(run) = conv.runs.get_mut(&run_id) else {
        return;
    };
    // Only the members that were offered the choice hear how it ended.
    let told: BTreeSet<PeerId> = match &run.phase {
        Phase::Choice(c) => c.told.keys().copied().collect(),
        _ => BTreeSet::new(),
    };
    let target = cx
        .library
        .conversations
        .get(&run.conversation)
        .and_then(|a| a.labels().get(&goto).copied());
    for &peer in run.members.iter().filter(|p| told.contains(p)) {
        out.push((
            peer,
            NetConversationMessage::Resolved(WireResolved {
                run: run_id,
                choice: seq,
                option,
                how,
                tie_broken,
            }),
        ));
    }
    match target {
        Some(pc) => {
            run.pc = pc;
            run.phase = Phase::Running;
        }
        None => run.phase = Phase::Done(EndReason::Error, Some(format!("label `{goto}` not found"))),
    }
    conv.stats.resolved += 1;
    if matches!(how, Resolution::Timeout) {
        conv.stats.timeouts += 1;
    }
    if tie_broken {
        conv.stats.ties_broken += 1;
    }
}

/// Decides an open choice when its rules say it is decided this tick.
fn resolve_choice(
    conv: &mut NetConversations,
    cx: &ServerCx,
    id: u32,
    out: &mut Vec<(PeerId, NetConversationMessage)>,
) {
    let Some(run) = conv.runs.get(&id) else {
        return;
    };
    let Phase::Choice(choice) = &run.phase else {
        return;
    };
    let eligible = eligible_of(run);
    let counts = vote_counts(choice, &eligible);
    let timed_out = choice.deadline.is_some_and(|d| cx.now >= d);
    let decision = if eligible.is_empty() {
        decide_by_counts(&run.rules, id, choice, run.initiator, &counts)
            .map(|(o, t)| (o, t, Resolution::NoChoosers))
    } else if run.rules.policy == ChoicePolicy::Vote {
        let total = eligible.len() as u32;
        let voters = choice.votes.keys().filter(|p| eligible.contains(p)).count() as u32;
        if let Some(i) = counts.iter().position(|&c| c * 2 > total) {
            Some((i as u32, false, Resolution::Majority))
        } else if voters == total {
            decide_by_counts(&run.rules, id, choice, run.initiator, &counts)
                .map(|(o, t)| (o, t, Resolution::AllVoted))
        } else if timed_out {
            decide_by_counts(&run.rules, id, choice, run.initiator, &counts)
                .map(|(o, t)| (o, t, Resolution::Timeout))
        } else {
            None
        }
    } else if timed_out {
        let zero = vec![0; choice.options.len()];
        decide_by_counts(&run.rules, id, choice, run.initiator, &zero)
            .map(|(o, t)| (o, t, Resolution::Timeout))
    } else {
        None
    };
    let Some((option, tie, how)) = decision else {
        return;
    };
    let seq = choice.seq;
    let goto = choice.options[option as usize].goto.clone();
    finish_choice(conv, cx, id, seq, option, goto, how, tie, out);
}

/// Tells members whose right to pick changed (the initiator left, a participant joined).
fn sync_choice_rights(conv: &mut NetConversations, id: u32, out: &mut Vec<(PeerId, NetConversationMessage)>) {
    let Some(run) = conv.runs.get_mut(&id) else {
        return;
    };
    let eligible = eligible_of(run);
    let fallback = run.rules.policy == ChoicePolicy::Initiator
        && run.initiator.is_some_and(|i| !run.members.contains(&i));
    let members = run.members.clone();
    let run_id = run.id;
    let Phase::Choice(choice) = &mut run.phase else {
        return;
    };
    if fallback && !choice.fallback_counted {
        choice.fallback_counted = true;
        conv.stats.initiator_fallbacks += 1;
    }
    choice.told.retain(|p, _| members.contains(p));
    for &peer in &members {
        let can = eligible.contains(&peer);
        if choice.told.get(&peer) == Some(&can) {
            continue;
        }
        choice.told.insert(peer, can);
        out.push((
            peer,
            NetConversationMessage::Choice(wire_choice(run_id, choice, can)),
        ));
    }
}

fn wire_choice(run: u32, choice: &ChoiceState, can_choose: bool) -> WireChoice {
    WireChoice {
        run,
        choice: choice.seq,
        prompt: choice.prompt.clone(),
        options: choice
            .options
            .iter()
            .map(|o| WireOption {
                text: o.text.clone(),
                enabled: o.enabled,
            })
            .collect(),
        start_tick: choice.start_tick,
        deadline_tick: choice.deadline,
        can_choose,
    }
}

/// The server's planned length of a line: its clip in the server's locale, else the authored or
/// estimated length of the server's text.
fn plan_line(cx: &ServerCx, asset: &ConversationAsset, line_id: &str) -> Option<(String, u64)> {
    let line = asset.line(line_id)?;
    let mut voice = NullVoicePlayer;
    let env = WorldEnv {
        library: cx.library,
        loc: cx.loc,
        voice: &mut voice,
    };
    let locale = env.active_locale();
    let settings = env.settings();
    let speaker = env
        .speakers()
        .speakers
        .get(&line.speaker)
        .cloned()
        .unwrap_or_default();
    let text = env.text(&locale, &line.text).unwrap_or_else(|| line.text.clone());
    let chain = env.chain(&locale);
    let exists = |path: &str| env.clip_exists(path);
    let ctx = VoiceContext {
        conversation: &asset.id,
        index: asset.line_index(line_id).unwrap_or(0),
        speaker_voiced: speaker.voiced,
        template: Some(settings.voice_path.as_str()),
        fallback_policy: settings.voice_fallback,
        chain: &chain,
        exists: &exists,
    };
    let clip_us = resolve_voice(line, &ctx, &locale)
        .clip
        .as_deref()
        .and_then(|c| env.clip_duration_us(c));
    let (planned, _) = plan_duration(line.duration, clip_us, &text, settings);
    Some((line.speaker.clone(), planned))
}

/// Steps a running run until it blocks on a line or a choice, ends, or spends its step budget.
fn step_run(
    conv: &mut NetConversations,
    cx: &ServerCx,
    id: u32,
    out: &mut Vec<(PeerId, NetConversationMessage)>,
    events: &mut Vec<NetConversationEvent>,
) {
    // A line ends when the presentation clock (now + lead) reaches its end.
    if let Some(run) = conv.runs.get_mut(&id)
        && let Phase::Line(line) = &run.phase
        && cx.now + cx.lead >= line.end_tick
    {
        run.phase = Phase::Running;
    }
    let budget = cx.library.settings.max_steps_per_frame;
    let mut taken = 0u32;
    loop {
        let Some(run) = conv.runs.get(&id) else {
            return;
        };
        if !matches!(run.phase, Phase::Running) {
            return;
        }
        let (conversation, pc, rules) = (run.conversation.clone(), run.pc, run.rules);
        let Some(asset) = cx.library.conversations.get(&conversation) else {
            let detail = format!("conversation `{conversation}` is gone");
            set_phase(conv, id, Phase::Done(EndReason::Error, Some(detail)));
            return;
        };
        let steps = asset.effective_steps();
        let labels = asset.labels();
        let Some(step) = steps.get(pc).cloned() else {
            set_phase(conv, id, Phase::Done(EndReason::Finished, None));
            return;
        };
        if taken >= budget {
            set_phase(
                conv,
                id,
                Phase::Done(EndReason::Error, Some(ConversationError::StepBudget.to_string())),
            );
            return;
        }
        taken += 1;
        let jump = |conv: &mut NetConversations, label: &str| match labels.get(label) {
            Some(&target) => set_pc(conv, id, target),
            None => set_phase(
                conv,
                id,
                Phase::Done(EndReason::Error, Some(format!("label `{label}` not found"))),
            ),
        };
        match step {
            Step::Label(_) => set_pc(conv, id, pc + 1),
            Step::Goto(label) => jump(conv, &label),
            Step::If { cond, then, else_ } => {
                let label = if conv.eval(&cond) { then } else { else_ };
                jump(conv, &label);
            }
            Step::Event(name) => {
                events.push(NetConversationEvent {
                    run: NetRunId(id),
                    name,
                });
                set_pc(conv, id, pc + 1);
            }
            Step::End => {
                set_phase(conv, id, Phase::Done(EndReason::Finished, None));
                return;
            }
            Step::Choice { prompt, options } => {
                let mut offered = Vec::new();
                for o in &options {
                    let enabled = o.cond.as_ref().is_none_or(|c| conv.eval(c));
                    if enabled || rules.show_disabled {
                        offered.push(OptionState {
                            text: o.text.clone(),
                            goto: o.goto.clone(),
                            enabled,
                        });
                    }
                }
                if offered.len() > MAX_CHOICE_OPTIONS {
                    tracing::warn!(
                        run = id,
                        offered = offered.len(),
                        "net conversation: a choice offers more than 32 options; the rest are dropped"
                    );
                    offered.truncate(MAX_CHOICE_OPTIONS);
                }
                if !offered.iter().any(|o| o.enabled) {
                    // As the single-player runner: nothing to pick ends the run.
                    set_phase(conv, id, Phase::Done(EndReason::Finished, None));
                    return;
                }
                let start_tick = cx.now + cx.lead;
                let Some(run) = conv.runs.get_mut(&id) else {
                    return;
                };
                run.choice_seq += 1;
                run.pc = pc + 1;
                let choice = ChoiceState {
                    seq: run.choice_seq,
                    prompt,
                    options: offered,
                    start_tick,
                    deadline: rules.effective_timeout().map(|t| start_tick + u64::from(t)),
                    votes: BTreeMap::new(),
                    told: BTreeMap::new(),
                    fallback_counted: false,
                };
                // `sync_choice_rights` sends it to each member with its right to pick; a choice with
                // nobody to pick is decided on the next tick (`resolve_choice`), so a loop through a
                // choice moves one choice per tick instead of spending the step budget.
                run.phase = Phase::Choice(choice);
                conv.stats.choices += 1;
                return;
            }
            Step::Line(line_id) => {
                let Some((speaker, planned_us)) = plan_line(cx, asset, &line_id) else {
                    let detail = format!("line `{conversation}#{line_id}` not found");
                    set_phase(conv, id, Phase::Done(EndReason::Error, Some(detail)));
                    return;
                };
                let start_tick = cx.now + cx.lead;
                let ticks = planned_us.div_ceil(cx.tick_us).max(1);
                let Some(run) = conv.runs.get_mut(&id) else {
                    return;
                };
                run.line_seq += 1;
                run.pc = pc + 1;
                let line = LineState {
                    seq: run.line_seq,
                    line: line_id,
                    speaker,
                    start_tick,
                    planned_us,
                    end_tick: start_tick + ticks,
                };
                for &peer in &run.members {
                    out.push((peer, NetConversationMessage::Line(wire_line(id, &line))));
                }
                run.phase = Phase::Line(line);
                conv.stats.lines += 1;
                return;
            }
        }
    }
}

fn wire_line(run: u32, line: &LineState) -> WireLine {
    WireLine {
        run,
        seq: line.seq,
        line: line.line.clone(),
        speaker: line.speaker.clone(),
        start_tick: line.start_tick,
        planned_us: line.planned_us,
    }
}

fn set_pc(conv: &mut NetConversations, id: u32, pc: usize) {
    if let Some(run) = conv.runs.get_mut(&id) {
        run.pc = pc;
    }
}

fn set_phase(conv: &mut NetConversations, id: u32, phase: Phase) {
    if let Some(run) = conv.runs.get_mut(&id) {
        run.phase = phase;
    }
}

/// What membership needs to know about the session.
struct AudienceCx<'a> {
    /// Connected client peers.
    peers: &'a [PeerId],
    /// The host presents too (listen server, offline).
    host: bool,
    interest: Option<&'a NetInterest>,
    entities: Option<&'a NetEntities>,
    positions: &'a BTreeMap<PeerId, Vec3>,
}

fn in_radius(cx: &AudienceCx, peer: PeerId, center: Vec3, radius: f32) -> bool {
    if let Some(p) = cx.positions.get(&peer) {
        return p.distance(center) <= radius;
    }
    cx.interest.and_then(|i| i.peers.get(&peer)).is_some_and(|p| {
        p.view
            .viewpoints
            .iter()
            .any(|(at, _)| at.distance(center) <= radius)
    })
}

/// The audience of a run now. Radius members leave at 1.1 × the radius.
fn audience_now(cx: &AudienceCx, audience: &Audience, current: &BTreeSet<PeerId>) -> BTreeSet<PeerId> {
    let mut all: Vec<PeerId> = cx.peers.to_vec();
    if cx.host {
        all.push(PeerId::SERVER);
    }
    all.into_iter()
        .filter(|&peer| match audience {
            Audience::All => true,
            Audience::Peers(list) => list.contains(&peer),
            Audience::Radius { center, radius } => {
                let r = if current.contains(&peer) {
                    radius * 1.1
                } else {
                    *radius
                };
                in_radius(cx, peer, *center, r)
            }
            Audience::Relevant { anchor } => {
                if peer == PeerId::SERVER {
                    return true;
                }
                let Some(interest) = cx.interest else {
                    return true;
                };
                cx.entities
                    .and_then(|e| e.net_id(*anchor))
                    .is_some_and(|id| interest.holds(peer, id))
            }
        })
        .collect()
}

/// Updates each run's audience: newcomers get the run so far, leavers get `End { LeftAudience }`.
fn update_members(
    conv: &mut NetConversations,
    cx: &AudienceCx,
    out: &mut Vec<(PeerId, NetConversationMessage)>,
) {
    let connected: BTreeSet<PeerId> = cx
        .peers
        .iter()
        .copied()
        .chain(cx.host.then_some(PeerId::SERVER))
        .collect();
    for run in conv.runs.values_mut() {
        let now = audience_now(cx, &run.audience, &run.members);
        for &peer in run.members.difference(&now) {
            if connected.contains(&peer) {
                conv.stats.left_audience += 1;
                out.push((
                    peer,
                    NetConversationMessage::End(WireEnd {
                        run: run.id,
                        reason: EndReason::LeftAudience,
                    }),
                ));
            }
        }
        let newcomers: Vec<PeerId> = now.difference(&run.members).copied().collect();
        run.members = now;
        if let Phase::Choice(choice) = &mut run.phase {
            choice.votes.retain(|p, _| run.members.contains(p));
        }
        let mid_run = run.line_seq + run.choice_seq > 0;
        for peer in newcomers {
            if mid_run {
                conv.stats.catch_ups += 1;
            }
            out.push((
                peer,
                NetConversationMessage::Begin(WireBegin {
                    run: run.id,
                    conversation: run.conversation.clone(),
                    policy: run.rules.policy,
                    tie: run.rules.tie,
                    initiator: run.initiator,
                }),
            ));
            // An open choice goes out with the peer's right to pick (`sync_choice_rights`), its
            // tally after it (`send_tallies_to_newcomers`).
            if let Phase::Line(line) = &run.phase {
                out.push((peer, NetConversationMessage::Line(wire_line(run.id, line))));
            }
        }
    }
}

/// Sends the current tally to members that just got the choice (after `sync_choice_rights`).
fn send_tallies_to_newcomers(
    conv: &NetConversations,
    newcomers: &BTreeMap<u32, Vec<PeerId>>,
    out: &mut Vec<(PeerId, NetConversationMessage)>,
) {
    for (id, peers) in newcomers {
        let Some(run) = conv.runs.get(id) else {
            continue;
        };
        if run.rules.policy != ChoicePolicy::Vote {
            continue;
        }
        let Phase::Choice(choice) = &run.phase else {
            continue;
        };
        let eligible = eligible_of(run);
        let counts = vote_counts(choice, &eligible);
        let voters = choice.votes.keys().filter(|p| eligible.contains(p)).count() as u32;
        for &peer in peers {
            out.push((
                peer,
                NetConversationMessage::Tally(WireTally {
                    run: *id,
                    choice: choice.seq,
                    votes: counts.clone(),
                    voters,
                    eligible: eligible.len() as u32,
                }),
            ));
        }
    }
}

fn tick_us(fixed: Option<&FixedTime>) -> u64 {
    let us = fixed.map_or(0, |f| f.step().as_nanos().saturating_add(500) / 1000);
    if us == 0 {
        (1_000_000.0 / regia_net::send::DEFAULT_TICK_HZ).round() as u64
    } else {
        u64::try_from(us).unwrap_or(u64::MAX)
    }
}

/// Sends what the server queued; the host's own messages go straight to its presenting side.
fn deliver(
    conv: &mut NetConversations,
    client: &mut NetConversationClient,
    sender: &mut NetSender,
    out: Vec<(PeerId, NetConversationMessage)>,
) {
    let now = u64::from(sender.tick().0);
    for (peer, msg) in out {
        if peer == PeerId::SERVER {
            client.apply(msg, now);
            continue;
        }
        conv.stats.messages_sent += 1;
        if sender.send_session_to_peer(peer, msg).is_err() {
            conv.stats.send_errors += 1;
        }
    }
}

/// The server system (`FixedUpdate`, after `NetSet::Apply`): reads picks, updates audiences, steps
/// runs and sends what changed. Does nothing on a client.
#[allow(clippy::too_many_arguments)] // A system's parameters.
pub fn net_conversation_server(
    mut conv: ResMut<NetConversations>,
    mut client: ResMut<NetConversationClient>,
    picks: Option<Res<NetMessages<ConversationPick>>>,
    library: Option<Res<ConversationLibrary>>,
    loc: Option<Res<Localization>>,
    interest: Option<Res<NetInterest>>,
    entities: Option<Res<NetEntities>>,
    mode: Option<Res<NetMode>>,
    fixed: Option<Res<FixedTime>>,
    mut sender: NetSender,
    mut events: MessageWriter<NetConversationEvent>,
    mut finished: MessageWriter<NetConversationFinished>,
) {
    let mode = mode.as_deref().copied().unwrap_or_default();
    if !mode.is_server() {
        return;
    }
    // The host's own picks are local picks.
    let mut all_picks: Vec<(PeerId, ConversationPick)> =
        client.outbox.drain(..).map(|p| (PeerId::SERVER, p)).collect();
    if let Some(picks) = picks.as_deref() {
        all_picks.extend(picks.iter().map(|p| (p.from, p.msg)));
    }
    if conv.runs.is_empty() {
        // Nothing to step, and every pick names a run that is gone: refuse each and tell its sender.
        let mut out = Vec::new();
        for (from, pick) in all_picks {
            refuse_pick(&mut conv, from, &pick, PickRefusal::UnknownRun, &mut out);
        }
        deliver(&mut conv, &mut client, &mut sender, out);
        return;
    }
    let _span = tracing::trace_span!("net_conversation_server").entered();
    let Some(library) = library else {
        return;
    };
    let now = u64::from(sender.tick().0);
    let peers = sender.peers();
    let mut out = Vec::new();
    // A run without an initiator is the host's when this process has local players.
    for run in conv.runs.values_mut().filter(|r| r.fresh) {
        run.fresh = false;
        if run.initiator.is_none() && mode.has_local_players() {
            run.initiator = Some(PeerId::SERVER);
        }
    }
    let mut positions = std::mem::take(&mut conv.positions);
    positions.retain(|p, _| *p == PeerId::SERVER || peers.contains(p));
    let before: BTreeMap<u32, BTreeSet<PeerId>> =
        conv.runs.iter().map(|(id, r)| (*id, r.members.clone())).collect();
    {
        let acx = AudienceCx {
            peers: &peers,
            host: mode.has_local_players(),
            interest: interest.as_deref(),
            entities: entities.as_deref(),
            positions: &positions,
        };
        update_members(&mut conv, &acx, &mut out);
    }
    conv.positions = positions;
    let newcomers: BTreeMap<u32, Vec<PeerId>> = conv
        .runs
        .iter()
        .map(|(id, r)| {
            let old = before.get(id).cloned().unwrap_or_default();
            (*id, r.members.difference(&old).copied().collect())
        })
        .collect();
    let cx = ServerCx {
        now,
        lead: u64::from(conv.config.lead_ticks),
        tick_us: tick_us(fixed.as_deref()),
        library: &library,
        loc: loc.as_deref(),
    };
    let mut ev = Vec::new();
    let mut fin = Vec::new();
    server_step(&mut conv, &cx, all_picks, &mut out, &mut ev, &mut fin);
    send_tallies_to_newcomers(&conv, &newcomers, &mut out);
    deliver(&mut conv, &mut client, &mut sender, out);
    events.write_batch(ev);
    finished.write_batch(fin);
}

// ---- client -------------------------------------------------------------------------------------

/// Client counters.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct NetConversationClientStats {
    /// Runs begun on this peer.
    pub runs: u64,
    /// Lines shown.
    pub lines_presented: u64,
    /// Lines shown late (a late join, a slow link), with an offset.
    pub lines_late: u64,
    /// Lines that had ended before this peer could show them.
    pub lines_missed: u64,
    /// Lines this peer could not build (the conversation or line is not in its library).
    pub lines_unknown: u64,
    /// Choices offered.
    pub choices: u64,
    /// Picks sent.
    pub picks_sent: u64,
    /// Refusals the server sent back.
    pub refusals: u64,
    /// Messages for runs this peer does not know (ignored).
    pub stray_messages: u64,
}

/// A line as a presenting peer holds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ClientLine {
    /// Its sequence number.
    pub seq: u32,
    /// The line id.
    pub line: String,
    /// The speaker id.
    pub speaker: String,
    /// The server tick it starts at.
    pub start_tick: u64,
    /// The server's planned length, microseconds.
    pub planned_us: u64,
    /// Shown yet.
    pub presented: bool,
    /// How far into the line it was shown, microseconds.
    pub offset_us: u64,
}

/// A choice as a presenting peer holds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ClientChoice {
    /// Its sequence number.
    pub choice: u32,
    /// The prompt key.
    pub prompt: Option<String>,
    /// Option keys and whether each may be picked.
    pub options: Vec<(String, bool)>,
    /// The server tick it is shown at.
    pub start_tick: u64,
    /// The server tick it times out at.
    pub deadline_tick: Option<u64>,
    /// Whether this peer may pick.
    pub can_choose: bool,
    /// Votes per option (votes only).
    pub votes: Vec<u32>,
    /// Participants that voted.
    pub voters: u32,
    /// Participants that may vote.
    pub eligible: u32,
    /// This peer's last pick.
    pub my_pick: Option<u32>,
    /// Offered to the UI yet.
    pub offered: bool,
}

/// A run as a presenting peer holds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ClientRun {
    /// The run.
    pub run: u32,
    /// The conversation.
    pub conversation: String,
    /// The policy.
    pub policy: ChoicePolicy,
    /// The tie rule.
    pub tie: TieRule,
    /// The initiator.
    pub initiator: Option<u32>,
    /// The line shown last (or none yet).
    pub line: Option<ClientLine>,
    /// Lines received whose start tick has not come, in order.
    pub pending: Vec<ClientLine>,
    /// The run finished on the server; it ends here once its pending lines are shown.
    pub ending: bool,
    /// The open choice.
    pub choice: Option<ClientChoice>,
    /// The last decision: `(choice, option, how)`.
    pub last_resolved: Option<(u32, u32, &'static str)>,
}

/// One shown line (`NetConversationClient::history`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PresentedLine {
    /// The run.
    pub run: u32,
    /// Its sequence number.
    pub seq: u32,
    /// `<conversation>#<line>`.
    pub line: String,
    /// The speaker id.
    pub speaker: String,
    /// The server tick it starts at.
    pub start_tick: u64,
    /// The (estimated) server tick this peer showed it at.
    pub presented_tick: u64,
    /// How far into the line it was shown, microseconds.
    pub offset_us: u64,
}

/// Why a local pick was not sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum LocalPickError {
    /// No such run on this peer.
    #[error("no net conversation run {0}")]
    UnknownRun(u32),
    /// The run has no open choice.
    #[error("the run is not waiting for a choice")]
    NoChoice,
    /// The server said this peer may not pick.
    #[error("this peer may not pick this choice")]
    NotAllowed,
    /// The index is not an offered option.
    #[error("the option index is out of range")]
    OutOfRange,
    /// The option is disabled.
    #[error("the option is disabled")]
    Disabled,
    /// The choice is not shown yet (its start tick has not come).
    #[error("the choice has not started yet")]
    TooEarly,
}

impl LocalPickError {
    /// The lowercase agent code.
    #[must_use]
    pub fn code(self) -> &'static str {
        match self {
            Self::UnknownRun(_) => "net_conversation_unknown_run",
            Self::NoChoice => "pick_no_choice",
            Self::NotAllowed => "pick_not_allowed",
            Self::OutOfRange => "pick_option_out_of_range",
            Self::Disabled => "pick_option_disabled",
            Self::TooEarly => "pick_too_early",
        }
    }
}

enum Present {
    Line {
        run: u32,
        conversation: String,
        line: String,
        planned_us: u64,
        offset_us: u64,
    },
    /// End the run's caption and voice now (an abrupt end).
    Stop { run: u32 },
    /// Let the run's caption and voice run out (a finished run).
    Forget { run: u32 },
}

enum UiEvent {
    Line(NetConversationLineStarted),
    Choice(u32),
    Resolved(NetConversationChoiceResolved),
    Ended(NetConversationEnded),
}

/// Outcome of starting a networked conversation line's voice clip (including late-join seeks).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum NetVoiceSeekOutcome {
    /// Started at the requested offset (including offset 0).
    Started,
    /// Offset was at or past the clip's end; nothing was started.
    PastEnd,
    /// The active [`ConversationVoice`] override does not support seeking (`offset_us > 0`);
    /// nothing was started (the clip was not restarted from 0).
    Unsupported,
    /// The voice player could not load or start the clip.
    Failed,
}

impl NetVoiceSeekOutcome {
    /// Lowercase name (`started`, `past_end`, `unsupported`, `failed`).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Started => "started",
            Self::PastEnd => "past_end",
            Self::Unsupported => "unsupported",
            Self::Failed => "failed",
        }
    }
}

/// Record of a networked conversation voice start/seek attempt on [`NetConversationClient`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NetVoiceSeekRecord {
    /// The run id.
    pub run: u32,
    /// The clip path.
    pub clip: String,
    /// Requested offset in microseconds.
    pub offset_us: u64,
    /// Precise outcome of the attempt.
    pub outcome: NetVoiceSeekOutcome,
}

/// The presenting side, on every process the plugin is on: a client, or the host of a listen server
/// or an offline game. Picks go through [`Self::pick`].
#[derive(Resource, Default)]
pub struct NetConversationClient {
    runs: BTreeMap<u32, ClientRun>,
    outbox: Vec<ConversationPick>,
    present: Vec<Present>,
    ui: Vec<UiEvent>,
    history: VecDeque<PresentedLine>,
    est_tick: u64,
    /// The newest `sent_tick` received and the fixed ticks since it arrived.
    anchor: Option<(u64, u64)>,
    tick_us: u64,
    showing: BTreeMap<u32, (CaptionId, Option<u64>)>,
    last_refusal: Option<WireRefused>,
    last_voice_seek: Option<NetVoiceSeekRecord>,
    voice_seek_unsupported: u64,
    voice_seek_past_end: u64,
    voice_seek_failed: u64,
    stats: NetConversationClientStats,
}

impl std::fmt::Debug for NetConversationClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NetConversationClient")
            .field("runs", &self.runs.len())
            .field("est_tick", &self.est_tick)
            .finish()
    }
}

impl NetConversationClient {
    /// Picks (or votes for) `option` of the run's open choice. Checked here against what the server
    /// said; the server checks it again.
    pub fn pick(&mut self, run: NetRunId, option: u32) -> Result<(), LocalPickError> {
        let r = self
            .runs
            .get_mut(&run.0)
            .ok_or(LocalPickError::UnknownRun(run.0))?;
        let choice = r.choice.as_mut().ok_or(LocalPickError::NoChoice)?;
        if !choice.offered {
            return Err(LocalPickError::TooEarly);
        }
        if !choice.can_choose {
            return Err(LocalPickError::NotAllowed);
        }
        let (_, enabled) = choice
            .options
            .get(option as usize)
            .ok_or(LocalPickError::OutOfRange)?;
        if !enabled {
            return Err(LocalPickError::Disabled);
        }
        choice.my_pick = Some(option);
        self.outbox.push(ConversationPick {
            run: run.0,
            choice: choice.choice,
            option,
        });
        Ok(())
    }

    /// Sends a pick message exactly as given, unchecked (tools and tests of the server's checks).
    pub fn send_raw_pick(&mut self, pick: ConversationPick) {
        self.outbox.push(pick);
    }

    /// The runs this peer presents, in id order.
    #[must_use]
    pub fn runs(&self) -> Vec<ClientRun> {
        self.runs.values().cloned().collect()
    }

    /// One run.
    #[must_use]
    pub fn run(&self, run: NetRunId) -> Option<&ClientRun> {
        self.runs.get(&run.0)
    }

    /// The lines shown, oldest first (at most [`MAX_HISTORY`]).
    pub fn history(&self) -> impl Iterator<Item = &PresentedLine> {
        self.history.iter()
    }

    /// The server tick this peer estimates now.
    #[must_use]
    pub fn est_tick(&self) -> u64 {
        self.est_tick
    }

    /// The last refusal the server sent this peer.
    #[must_use]
    pub fn last_refusal(&self) -> Option<&WireRefused> {
        self.last_refusal.as_ref()
    }

    /// The counters.
    #[must_use]
    pub fn stats(&self) -> &NetConversationClientStats {
        &self.stats
    }

    /// Outcome of the most recent voice start/seek attempt on this peer.
    #[must_use]
    pub fn last_voice_seek(&self) -> Option<&NetVoiceSeekRecord> {
        self.last_voice_seek.as_ref()
    }

    /// Late-join voice starts that returned [`NetVoiceSeekOutcome::Unsupported`] (override player
    /// does not support seeking; clip was not restarted from 0).
    #[must_use]
    pub fn voice_seek_unsupported(&self) -> u64 {
        self.voice_seek_unsupported
    }

    /// Late-join voice starts skipped because the offset was at or past the clip's end.
    #[must_use]
    pub fn voice_seek_past_end(&self) -> u64 {
        self.voice_seek_past_end
    }

    /// Voice starts where the active player reported failure to load or start the clip.
    #[must_use]
    pub fn voice_seek_failed(&self) -> u64 {
        self.voice_seek_failed
    }

    /// Applies one server message (the host applies its own directly).
    fn apply(&mut self, msg: NetConversationMessage, sent_tick: u64) {
        if self.anchor.is_none_or(|(newest, _)| sent_tick >= newest) {
            self.anchor = Some((sent_tick, 0));
        }
        let id = msg.run();
        if let NetConversationMessage::Begin(b) = &msg {
            if self.runs.contains_key(&id) {
                self.present.push(Present::Stop { run: id });
            }
            self.stats.runs += 1;
            self.runs.insert(
                id,
                ClientRun {
                    run: id,
                    conversation: b.conversation.clone(),
                    policy: b.policy,
                    tie: b.tie,
                    initiator: b.initiator.map(|p| p.0),
                    line: None,
                    pending: Vec::new(),
                    ending: false,
                    choice: None,
                    last_resolved: None,
                },
            );
            return;
        }
        if let NetConversationMessage::Refused(r) = msg {
            // Also for a run this peer does not hold (a forged or late pick).
            self.stats.refusals += 1;
            self.last_refusal = Some(r);
            return;
        }
        let Some(run) = self.runs.get_mut(&id) else {
            self.stats.stray_messages += 1;
            return;
        };
        match msg {
            NetConversationMessage::Begin(_) => {}
            NetConversationMessage::Line(l) => {
                // Shown at its start tick; the line before keeps showing until then.
                run.choice = None;
                run.pending.push(ClientLine {
                    seq: l.seq,
                    line: l.line,
                    speaker: l.speaker,
                    start_tick: l.start_tick,
                    planned_us: l.planned_us,
                    presented: false,
                    offset_us: 0,
                });
            }
            NetConversationMessage::Choice(c) => {
                let same = run.choice.as_ref().filter(|old| old.choice == c.choice);
                let (votes, voters, eligible, my_pick, offered) =
                    same.map_or((Vec::new(), 0, 0, None, false), |old| {
                        (
                            old.votes.clone(),
                            old.voters,
                            old.eligible,
                            old.my_pick,
                            old.offered,
                        )
                    });
                if same.is_none() {
                    self.stats.choices += 1;
                }
                run.choice = Some(ClientChoice {
                    choice: c.choice,
                    prompt: c.prompt,
                    options: c.options.into_iter().map(|o| (o.text, o.enabled)).collect(),
                    start_tick: c.start_tick,
                    deadline_tick: c.deadline_tick,
                    can_choose: c.can_choose,
                    votes,
                    voters,
                    eligible,
                    my_pick,
                    // Offered again when this peer's right to pick changed.
                    offered: offered && same.is_some_and(|old| old.can_choose == c.can_choose),
                });
            }
            NetConversationMessage::Tally(t) => {
                if let Some(choice) = run.choice.as_mut().filter(|c| c.choice == t.choice) {
                    choice.votes = t.votes;
                    choice.voters = t.voters;
                    choice.eligible = t.eligible;
                }
            }
            NetConversationMessage::Resolved(r) => {
                if run.choice.as_ref().is_some_and(|c| c.choice == r.choice) {
                    run.choice = None;
                }
                run.last_resolved = Some((r.choice, r.option, r.how.as_str()));
                self.ui.push(UiEvent::Resolved(NetConversationChoiceResolved {
                    run: NetRunId(id),
                    choice: r.choice,
                    option: r.option,
                    how: r.how,
                }));
            }
            NetConversationMessage::Refused(_) => {}
            NetConversationMessage::End(e) => {
                if e.reason == EndReason::Finished {
                    // The server ends a run `lead_ticks` before its last line does here: let it run out.
                    run.ending = true;
                    run.choice = None;
                } else {
                    self.runs.remove(&id);
                    self.present.push(Present::Stop { run: id });
                    self.ui.push(UiEvent::Ended(NetConversationEnded {
                        run: NetRunId(id),
                        reason: e.reason,
                    }));
                }
            }
        }
    }

    /// Counts one fixed step since the newest server tick heard.
    fn count_step(&mut self) {
        if let Some((_, since)) = self.anchor.as_mut() {
            *since += 1;
        }
    }

    /// The estimate is the newest server tick heard of plus the steps since, so it follows the
    /// server down after a server hitch as well as up. Read it after this step's messages are
    /// applied: a line must not be presented on a clock that a message in hand corrects.
    fn estimate(&mut self, node_tick: u64) {
        let heard = self.anchor.map_or(0, |(newest, since)| newest + since);
        self.est_tick = heard.max(node_tick);
    }

    /// Shows the lines and choices whose start tick has come; ends finished runs whose lines are
    /// all shown.
    fn advance(&mut self) {
        let now = self.est_tick;
        let tick_us = self.tick_us.max(1);
        let mut finished = Vec::new();
        for run in self.runs.values_mut() {
            let due = run.pending.iter().take_while(|l| now >= l.start_tick).count();
            if due > 0 {
                let mut shown: Vec<ClientLine> = run.pending.drain(..due).collect();
                // Only the newest due line can still be running; the ones before it were missed.
                let Some(mut line) = shown.pop() else {
                    continue;
                };
                self.stats.lines_missed += shown.len() as u64;
                line.presented = true;
                let offset_us = (now - line.start_tick).saturating_mul(tick_us);
                if line.planned_us > 0 && offset_us >= line.planned_us {
                    self.stats.lines_missed += 1;
                    run.line = Some(line);
                } else {
                    line.offset_us = offset_us;
                    self.stats.lines_presented += 1;
                    if offset_us > 0 {
                        self.stats.lines_late += 1;
                    }
                    let full = format!("{}#{}", run.conversation, line.line);
                    self.present.push(Present::Line {
                        run: run.run,
                        conversation: run.conversation.clone(),
                        line: line.line.clone(),
                        planned_us: line.planned_us,
                        offset_us,
                    });
                    if self.history.len() >= MAX_HISTORY {
                        self.history.pop_front();
                    }
                    self.history.push_back(PresentedLine {
                        run: run.run,
                        seq: line.seq,
                        line: full.clone(),
                        speaker: line.speaker.clone(),
                        start_tick: line.start_tick,
                        presented_tick: now,
                        offset_us,
                    });
                    self.ui.push(UiEvent::Line(NetConversationLineStarted {
                        run: NetRunId(run.run),
                        line: full,
                        speaker: line.speaker.clone(),
                        start_tick: line.start_tick,
                        offset_us,
                    }));
                    run.line = Some(line);
                }
            }
            if let Some(choice) = run.choice.as_mut()
                && !choice.offered
                && now >= choice.start_tick
            {
                choice.offered = true;
                self.ui.push(UiEvent::Choice(run.run));
            }
            if run.ending && run.pending.is_empty() {
                finished.push(run.run);
            }
        }
        for id in finished {
            self.runs.remove(&id);
            self.present.push(Present::Forget { run: id });
            self.ui.push(UiEvent::Ended(NetConversationEnded {
                run: NetRunId(id),
                reason: EndReason::Finished,
            }));
        }
    }
}

fn resolve_key(loc: Option<&Localization>, key: &str) -> String {
    loc.and_then(|l| {
        l.chain(l.locale())
            .iter()
            .find_map(|locale| l.resolve_in(locale, key, &[]))
    })
    .unwrap_or_else(|| key.to_string())
}

/// The client system (`FixedUpdate`, after the server system): applies the server's messages,
/// moves the tick estimate, queues the lines due for the presenter, writes the UI messages and sends
/// picks. On the host it only advances what the server system delivered.
#[allow(clippy::too_many_arguments)] // A system's parameters.
pub fn net_conversation_client(
    mut client: ResMut<NetConversationClient>,
    messages: Option<Res<NetMessages<NetConversationMessage>>>,
    mode: Option<Res<NetMode>>,
    fixed: Option<Res<FixedTime>>,
    loc: Option<Res<Localization>>,
    mut sender: NetSender,
    mut lines: MessageWriter<NetConversationLineStarted>,
    mut offered: MessageWriter<NetConversationChoiceOffered>,
    mut resolved: MessageWriter<NetConversationChoiceResolved>,
    mut ended: MessageWriter<NetConversationEnded>,
) {
    let mode = mode.as_deref().copied().unwrap_or_default();
    let has_messages = messages.as_deref().is_some_and(|m| !m.is_empty());
    let node_tick = u64::from(sender.tick().0);
    client.tick_us = tick_us(fixed.as_deref());
    if !mode.is_server() {
        client.count_step();
        if let Some(messages) = messages.as_deref() {
            for m in messages.iter() {
                client.apply(m.msg.clone(), u64::from(m.sent_tick.0));
            }
        }
        client.estimate(node_tick);
    }
    if client.runs.is_empty() && !has_messages && client.outbox.is_empty() && client.ui.is_empty() {
        return;
    }
    let _span = tracing::trace_span!("net_conversation_client").entered();
    if mode.is_server() {
        client.est_tick = node_tick;
    } else {
        let picks = std::mem::take(&mut client.outbox);
        for pick in picks {
            if sender.send_session_to_server(pick).is_ok() {
                client.stats.picks_sent += 1;
            }
        }
    }
    client.advance();
    for event in std::mem::take(&mut client.ui) {
        match event {
            UiEvent::Line(m) => {
                lines.write(m);
            }
            UiEvent::Resolved(m) => {
                resolved.write(m);
            }
            UiEvent::Ended(m) => {
                ended.write(m);
            }
            UiEvent::Choice(run) => {
                let Some(choice) = client.runs.get(&run).and_then(|r| r.choice.as_ref()) else {
                    continue;
                };
                offered.write(NetConversationChoiceOffered {
                    run: NetRunId(run),
                    choice: choice.choice,
                    prompt: choice.prompt.as_deref().map(|k| resolve_key(loc.as_deref(), k)),
                    options: choice
                        .options
                        .iter()
                        .enumerate()
                        .map(|(i, (key, enabled))| NetChoiceOption {
                            index: i as u32,
                            key: key.clone(),
                            text: resolve_key(loc.as_deref(), key),
                            enabled: *enabled,
                        })
                        .collect(),
                    deadline_tick: choice.deadline_tick,
                    can_choose: choice.can_choose,
                });
            }
        }
    }
}

// ---- presenter ----------------------------------------------------------------------------------

/// A [`RunnerEnv`] over the world that starts no voice: it notes the clip so the presenter can play
/// it from an offset.
struct NoteVoiceEnv<'a> {
    inner: WorldEnv<'a>,
    clip: Option<String>,
}

impl RunnerEnv for NoteVoiceEnv<'_> {
    fn conversation(&self, id: &str) -> Option<&ConversationAsset> {
        self.inner.conversation(id)
    }
    fn settings(&self) -> &super::ConversationSettings {
        self.inner.settings()
    }
    fn speakers(&self) -> &super::SpeakerSet {
        self.inner.speakers()
    }
    fn locale_loaded(&self, locale: &str) -> bool {
        self.inner.locale_loaded(locale)
    }
    fn active_locale(&self) -> String {
        self.inner.active_locale()
    }
    fn chain(&self, locale: &str) -> Vec<String> {
        self.inner.chain(locale)
    }
    fn text(&self, locale: &str, key: &str) -> Option<String> {
        self.inner.text(locale, key)
    }
    fn clip_exists(&self, path: &str) -> bool {
        self.inner.clip_exists(path)
    }
    fn clip_duration_us(&self, path: &str) -> Option<u64> {
        self.inner.clip_duration_us(path)
    }
    fn play_voice(&mut self, clip: &str) -> Option<VoiceStart> {
        self.clip = Some(clip.to_string());
        None
    }
    fn voice_playing(&self, _handle: u64) -> bool {
        false
    }
}

/// Builds a line's caption in this peer's locale (through the runner's `say`, so it matches a
/// single-player line) and notes its clip.
fn build_caption(
    world: &mut World,
    conversation: &str,
    line: &str,
    start_us: u64,
) -> Result<(CaptionStart, Option<String>), ConversationError> {
    if !world.contains_resource::<ConversationLibrary>() {
        return Err(ConversationError::NotFound(conversation.to_string()));
    }
    world.init_resource::<CaptionIds>();
    world.resource_scope(|world, library: Mut<ConversationLibrary>| {
        world.resource_scope(|world, mut ids: Mut<CaptionIds>| {
            with_localization(world, |_world, loc| {
                let mut voice = NullVoicePlayer;
                let mut env = NoteVoiceEnv {
                    inner: WorldEnv {
                        library: &library,
                        loc,
                        voice: &mut voice,
                    },
                    clip: None,
                };
                let mut scratch = ConversationRunner::default();
                let caption = scratch.say(
                    SayRequest {
                        line: Some(format!("{conversation}#{line}")),
                        ..SayRequest::default()
                    },
                    start_us,
                    &mut env,
                    &mut ids,
                )?;
                Ok((caption, env.clip))
            })
        })
    })
}

/// Plays a clip from `offset_us` through the active voice player's seek capability contract
/// (`VoicePlayer::supports_seek` and `VoicePlayer::play_from`), whether it is a
/// [`ConversationVoice`] override or the engine audio (`AudioVoicePlayer`).
///
/// Returns `None` when neither an override player nor `regia_audio::Audio` is installed.
/// When `offset_us > 0` and the active player does not support seeking, returns
/// `NetVoiceSeekOutcome::Unsupported` without calling `play()` (never restarting from 0).
fn play_voice_from(
    world: &mut World,
    clock_us: u64,
    clip: &str,
    offset_us: u64,
) -> Option<(Option<u64>, NetVoiceSeekOutcome)> {
    if !world.contains_resource::<ConversationVoice>() {
        return None;
    }
    let has_override = world.resource::<ConversationVoice>().0.is_some();
    let has_audio = world.contains_resource::<regia_audio::Audio>();
    if !has_override && !has_audio {
        return None;
    }
    let duration = world
        .get_resource::<ConversationLibrary>()
        .and_then(|l| l.clips.get(clip).copied().flatten());
    let result = with_voice_player(world, clock_us, |voice| {
        if offset_us > 0 && !voice.supports_seek() {
            return VoiceSeekResult::Unsupported;
        }
        voice.play_from(clip, duration, offset_us)
    });
    Some(match result {
        VoiceSeekResult::Started(start) => (Some(start.handle), NetVoiceSeekOutcome::Started),
        VoiceSeekResult::PastEnd => (None, NetVoiceSeekOutcome::PastEnd),
        VoiceSeekResult::Unsupported => (None, NetVoiceSeekOutcome::Unsupported),
        VoiceSeekResult::Failed => (None, NetVoiceSeekOutcome::Failed),
    })
}

fn stop_showing(world: &mut World, run: u32, clock_us: u64) {
    let Some(showing) = world
        .get_resource_mut::<NetConversationClient>()
        .and_then(|mut c| c.showing.remove(&run))
    else {
        return;
    };
    let (caption, voice) = showing;
    if world.contains_resource::<Messages<CaptionStop>>() {
        world.write_message(CaptionStop { id: caption });
    }
    if let Some(handle) = voice
        && world.contains_resource::<ConversationVoice>()
    {
        with_voice_player(world, clock_us, |v| v.stop(handle, 0));
    }
}

/// The presenter (`PostUpdate`, before the caption board): turns the due lines into `CaptionStart`
/// messages in this peer's locale, started `offset_us` in the past, and plays their voice from that
/// offset; ends the previous line of the run.
pub fn net_conversation_present(world: &mut World) {
    let Some(mut client) = world.get_resource_mut::<NetConversationClient>() else {
        return;
    };
    if client.present.is_empty() {
        return;
    }
    let items = std::mem::take(&mut client.present);
    let _span = tracing::trace_span!("net_conversation_present").entered();
    let clock = world.get_resource::<CaptionClock>().map_or(0, |c| c.0);
    for item in items {
        match item {
            Present::Stop { run } => stop_showing(world, run, clock),
            Present::Forget { run } => {
                if let Some(mut c) = world.get_resource_mut::<NetConversationClient>() {
                    c.showing.remove(&run);
                }
            }
            Present::Line {
                run,
                conversation,
                line,
                planned_us,
                offset_us,
            } => {
                stop_showing(world, run, clock);
                let built = build_caption(world, &conversation, &line, clock.saturating_sub(offset_us));
                let (mut caption, clip) = match built {
                    Ok(built) => built,
                    Err(error) => {
                        tracing::warn!(%error, run, line, "net conversation: cannot show the line");
                        if let Some(mut c) = world.get_resource_mut::<NetConversationClient>() {
                            c.stats.lines_unknown += 1;
                        }
                        continue;
                    }
                };
                caption.start = CaptionTime::AtMicros(clock.saturating_sub(offset_us));
                if planned_us > 0 {
                    caption.planned_us = planned_us;
                }
                caption.source = CaptionSource::Dialogue {
                    run: NET_RUN_CAPTION_BIT | u64::from(run),
                    line: format!("{conversation}#{line}"),
                };
                let id = caption.id;
                if world.contains_resource::<Messages<CaptionStart>>() {
                    world.write_message(caption);
                }
                let voice_result = clip
                    .as_deref()
                    .and_then(|clip| play_voice_from(world, clock, clip, offset_us));
                let voice = voice_result.and_then(|(handle, _)| handle);
                if let Some(mut c) = world.get_resource_mut::<NetConversationClient>() {
                    if let (Some(clip), Some((_, outcome))) = (clip, voice_result) {
                        match outcome {
                            NetVoiceSeekOutcome::Started => {}
                            NetVoiceSeekOutcome::PastEnd => c.voice_seek_past_end += 1,
                            NetVoiceSeekOutcome::Unsupported => c.voice_seek_unsupported += 1,
                            NetVoiceSeekOutcome::Failed => c.voice_seek_failed += 1,
                        }
                        c.last_voice_seek = Some(NetVoiceSeekRecord {
                            run,
                            clip,
                            offset_us,
                            outcome,
                        });
                    }
                    c.showing.insert(run, (id, voice));
                }
            }
        }
    }
}

// ---- plugin -------------------------------------------------------------------------------------

/// Registers the two net messages, the resources and the ECS messages on a world, in the same order
/// on every process (what [`NetConversationPlugin`] does).
pub fn install_net_conversations(world: &mut World) {
    register_net_message::<NetConversationMessage>(world);
    register_net_message::<ConversationPick>(world);
    world.init_resource::<NetConversations>();
    world.init_resource::<NetConversationClient>();
    world.init_resource::<ConversationLibrary>();
    world.init_resource::<ConversationVoice>();
    world.init_resource::<CaptionIds>();
    world.init_resource::<Messages<CaptionStart>>();
    world.init_resource::<Messages<CaptionStop>>();
    world.init_resource::<Messages<NetConversationEvent>>();
    world.init_resource::<Messages<NetConversationFinished>>();
    world.init_resource::<Messages<NetConversationLineStarted>>();
    world.init_resource::<Messages<NetConversationChoiceOffered>>();
    world.init_resource::<Messages<NetConversationChoiceResolved>>();
    world.init_resource::<Messages<NetConversationEnded>>();
}

/// Conversations every player of a session sees (ADR-3243). Opt-in: it registers
/// [`NetConversationMessage`] and [`ConversationPick`], which are part of the session's protocol, so
/// add it on every process of a session, after `NetPlugin` and `ConversationPlugin`.
#[derive(Debug, Default, Clone, Copy)]
pub struct NetConversationPlugin;

impl Plugin for NetConversationPlugin {
    fn build(&self, app: &mut App) {
        install_net_conversations(app.world_mut());
        app.add_message::<NetConversationEvent>()
            .add_message::<NetConversationFinished>()
            .add_message::<NetConversationLineStarted>()
            .add_message::<NetConversationChoiceOffered>()
            .add_message::<NetConversationChoiceResolved>()
            .add_message::<NetConversationEnded>()
            .add_systems(
                FixedUpdate,
                (net_conversation_server, net_conversation_client)
                    .chain()
                    .after(NetSet::Apply)
                    .before(NetSet::Assign)
                    .run_if(resource_exists::<NetNode>),
            )
            .add_systems(
                PostUpdate,
                net_conversation_present.before(regia_ui::captions::caption_system),
            );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(msg: &NetConversationMessage) -> NetConversationMessage {
        let entities = NetEntities::default();
        let cx = CodecContext::new(&entities);
        let mut w = BitWriter::new();
        msg.encode(&mut w, &cx);
        let bytes = w.finish();
        let mut r = BitReader::new(&bytes);
        NetConversationMessage::decode(&mut r, &cx).expect("decodes")
    }

    #[test]
    fn every_message_round_trips() {
        let msgs = [
            NetConversationMessage::Begin(WireBegin {
                run: 3,
                conversation: "gate".into(),
                policy: ChoicePolicy::Vote,
                tie: TieRule::Seeded,
                initiator: Some(PeerId(2)),
            }),
            NetConversationMessage::Line(WireLine {
                run: 3,
                seq: 1,
                line: "l1".into(),
                speaker: "guard".into(),
                start_tick: 1234,
                planned_us: 2_000_000,
            }),
            NetConversationMessage::Choice(WireChoice {
                run: 3,
                choice: 2,
                prompt: Some("k-prompt".into()),
                options: vec![
                    WireOption {
                        text: "a".into(),
                        enabled: true,
                    },
                    WireOption {
                        text: "b".into(),
                        enabled: false,
                    },
                ],
                start_tick: 10,
                deadline_tick: Some(70),
                can_choose: true,
            }),
            NetConversationMessage::Tally(WireTally {
                run: 3,
                choice: 2,
                votes: vec![1, 0],
                voters: 1,
                eligible: 3,
            }),
            NetConversationMessage::Resolved(WireResolved {
                run: 3,
                choice: 2,
                option: 0,
                how: Resolution::Picked { by: PeerId(4) },
                tie_broken: false,
            }),
            NetConversationMessage::Refused(WireRefused {
                run: 3,
                choice: 2,
                reason: PickRefusal::OptionDisabled,
            }),
            NetConversationMessage::End(WireEnd {
                run: 3,
                reason: EndReason::LeftAudience,
            }),
        ];
        for m in &msgs {
            assert_eq!(&round_trip(m), m);
        }
    }

    #[test]
    fn refusal_codes_are_protocol_codes() {
        for r in PickRefusal::ALL {
            let code = r.code();
            assert!(
                code.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
            );
            assert_eq!(PickRefusal::from_wire(r.to_wire()).ok(), Some(r));
        }
    }

    fn choice(n: usize) -> ChoiceState {
        ChoiceState {
            seq: 1,
            prompt: None,
            options: (0..n)
                .map(|i| OptionState {
                    text: format!("o{i}"),
                    goto: format!("g{i}"),
                    enabled: true,
                })
                .collect(),
            start_tick: 0,
            deadline: None,
            votes: BTreeMap::new(),
            told: BTreeMap::new(),
            fallback_counted: false,
        }
    }

    #[test]
    fn tie_rules_decide_deterministically() {
        let mut c = choice(3);
        let rules = ChoiceRules::vote(60, TieRule::LowestIndex);
        assert_eq!(decide_by_counts(&rules, 1, &c, None, &[1, 1, 0]), Some((0, true)));
        assert_eq!(
            decide_by_counts(&rules, 1, &c, None, &[0, 2, 1]),
            Some((1, false))
        );
        c.votes.insert(PeerId(5), 1);
        let rules = ChoiceRules::vote(60, TieRule::Initiator);
        assert_eq!(
            decide_by_counts(&rules, 1, &c, Some(PeerId(5)), &[1, 1, 0]),
            Some((1, true))
        );
        let mut seeded = ChoiceRules::vote(60, TieRule::Seeded);
        seeded.seed = 42;
        let a = decide_by_counts(&seeded, 7, &c, None, &[2, 2, 2]);
        let b = decide_by_counts(&seeded, 7, &c, None, &[2, 2, 2]);
        assert_eq!(a, b);
        // A disabled option never wins, even with the most votes.
        c.options[0].enabled = false;
        let rules = ChoiceRules::vote(60, TieRule::LowestIndex);
        assert_eq!(decide_by_counts(&rules, 1, &c, None, &[5, 1, 1]), Some((1, true)));
    }
}
