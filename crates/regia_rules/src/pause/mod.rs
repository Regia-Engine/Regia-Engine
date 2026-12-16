// SPDX-License-Identifier: MPL-2.0
//! The multiplayer pause policy and its deterministic ledger (spec 124, ADR-10154).
//!
//! A [`PausePolicy`] says who may pause a networked match, what a press without the right does,
//! what a pause costs (a per-seat budget of pauses and total paused time, whichever runs out
//! first), who may resume, and how the match resumes (a countdown after a player's resume, a longer
//! one after a timeout). Every duration is written in seconds and converted once, at match start,
//! to control ticks ([`PausePolicy::resolve`]): the ledger ([`PauseLedger`]) never reads a float,
//! so every peer of a lockstep match steps the same state from the same inputs.
//!
//! The ledger is one state machine for every session kind: keyed by seat (the [`u16`] of spec 123's
//! `MatchSeat`; rules games use `team << 8 | slot`), stepped on a control clock that keeps counting
//! while the world is frozen. It never reads a clock; [`PauseLedger::step`] takes one control tick's
//! control inputs (sorted by seat, kind and sequence, so the arrival order does not matter), charges
//! the budget, runs the timers, and ends countdowns. [`PauseLedger::digest`] hashes the whole state
//! the way `crate::proof` hashes a `MatchFlow`, so lockstep folds it into the desync vote.
//!
//! `MatchFlow` delegates to the ledger when a policy is set (spec 124 § 8.4); without one its own
//! pause code runs unchanged. The policy comes from code, the rule set (`.rules.ron` v2 `pause:`
//! patch), the project manifest (`Regia.toml` `[game.pause_policy]` with per-mode patches) or the
//! engine default, resolved by [`resolve_policy`].
//!
//! Refusal codes are the lowercase `pause_*` words of spec 124 § 14 ([`PauseRefusal::code`]); the
//! session-level codes (`pause_policy_locked`, `pause_policy_mismatch`, `pause_migrating`,
//! `pause_inject_disabled`) belong to the net work items, not the ledger.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use regia_detsim::golden::StateHasher;
use regia_detsim::tick::TICK_RATE_HZ;

/// Longest banner name on the pause screen, in characters (spec 124 § 6.3).
pub const MAX_BANNER_CHARS: usize = 24;

/// Most budget rows the ledger keeps (spec 124 § 6.3).
pub const MAX_BUDGET_ROWS: usize = 256;

/// Most parked identity rows the ledger keeps (a row per player who left).
pub const MAX_IDENTITY_ROWS: usize = 256;

/// Most open requests at once (spec 124 § 6.3).
pub const MAX_OPEN_REQUESTS: usize = 8;

/// Most recipients one request is routed to (spec 124 § 6.3).
pub const MAX_RECIPIENTS: usize = 16;

/// Longest role name, in bytes (spec 124 § 6.3).
pub const MAX_ROLE_BYTES: usize = 64;

/// Most roles one seat may hold (spec 124 § 6.3).
pub const MAX_ROLES_PER_SEAT: usize = 8;

/// Default pending pause events before the oldest is dropped (as `MatchFlow`'s event cap).
pub const DEFAULT_MAX_PENDING_EVENTS: u32 = 4096;

/// An opaque player identity: `regia_net` fills it with spec 123's identity hash; `regia_rules`
/// only ever compares and stores it (spec 124 § 5.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize)]
pub struct PauseIdentity(#[serde(with = "identity_bytes")] pub [u8; 32]);

/// Serde helper: a fixed 32-byte array as a byte string (RON and TOML both carry it).
mod identity_bytes {
    use serde::{Deserialize, Deserializer, Serializer};

    /// Serializes the 32 bytes as a byte string.
    pub fn serialize<S: Serializer>(value: &[u8; 32], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_bytes(value)
    }

    /// Reads at most 32 bytes; shorter input is zero-extended, longer is refused.
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<[u8; 32], D::Error> {
        let bytes = Vec::<u8>::deserialize(d)?;
        let mut out = [0u8; 32];
        if bytes.len() > out.len() {
            return Err(serde::de::Error::custom("a pause identity is at most 32 bytes"));
        }
        out[..bytes.len()].copy_from_slice(&bytes);
        Ok(out)
    }
}

/// Who may pause directly: any match is enough (spec 124 § 5.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PauseRight {
    /// The host's seat (a listen host's player, or the lockstep host's seat).
    Host,
    /// A seat the game's role table gives this role. Opaque to the engine; at most 64 bytes.
    Role(String),
    /// A seat in the admin set (dedicated-server operators; the game marks admins).
    Admin,
    /// Every seated human player.
    AnyPlayer,
}

/// What a press from a seat without the pause right does (spec 124 § 5.2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum WithoutRight {
    /// Refused with `pause_no_right`.
    Refuse,
    /// A request to the seats that hold the right (or, for a resume, may resume).
    Request(
        /// The routing.
        RequestRouting,
    ),
    /// Starts a vote, or votes yes on the open one.
    Vote(
        /// The vote rule.
        VoteRule,
    ),
}

/// Who receives a request and who its granted pause is charged to (spec 124 § 5.2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RequestRouting {
    /// The recipients: every connected seat holding the right, the host only, or the admins only.
    pub to: RequestTo,
    /// The request expires after this many seconds. Default 15.
    pub expires_after_s: f32,
    /// Who the granted pause is charged to.
    pub charge: ChargeTo,
}

impl Default for RequestRouting {
    fn default() -> Self {
        Self {
            to: RequestTo::Host,
            expires_after_s: 15.0,
            charge: ChargeTo::Approver,
        }
    }
}

/// Who receives a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RequestTo {
    /// Every connected seat that holds the pause (or resume) right.
    Holders,
    /// The host's seat only.
    Host,
    /// The admin seats only.
    Admins,
}

/// `Approver` (the default): the accepting player used their right. `Requester`: the asker's budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChargeTo {
    /// The accepting recipient's budget.
    Approver,
    /// The requester's budget.
    Requester,
}

/// A pause vote: when it passes and how long the window is (spec 124 § 5.2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VoteRule {
    /// `Majority` (the default), `All`, or `AtLeast(n)` of the connected human seats.
    pub needed: VoteNeeded,
    /// The vote closes after this many seconds. Default 20.
    pub window_s: f32,
}

impl Default for VoteRule {
    fn default() -> Self {
        Self {
            needed: VoteNeeded::Majority,
            window_s: 20.0,
        }
    }
}

/// When a vote passes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VoteNeeded {
    /// More yes than half of the connected human seats.
    Majority,
    /// Every connected human seat voted yes.
    All,
    /// At least `n` yes votes.
    AtLeast(
        /// The count that passes.
        u16,
    ),
}

/// The per-seat pause budget: either limit first (spec 124 § 5.3).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PauseBudget {
    /// Pauses a seat may start per match. `None`: no limit.
    pub max_pauses: Option<u16>,
    /// Seconds a seat may spend paused per match, summed over its pauses. `None`: no limit.
    pub max_total_s: Option<f32>,
    /// Seats that never spend budget. Default: none (the host is a player).
    pub exempt: Vec<PauseRight>,
    /// A different human taking a seat starts a fresh row; a returning player gets theirs back.
    /// Default true.
    pub fresh_for_new_occupant: bool,
}

impl Default for PauseBudget {
    fn default() -> Self {
        Self {
            max_pauses: None,
            max_total_s: None,
            exempt: Vec::new(),
            fresh_for_new_occupant: true,
        }
    }
}

/// Who may resume a pause, and when anyone may (spec 124 § 5).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ResumeRights {
    /// The pauser (for a granted request: the approver and the requester) may resume. Default true.
    pub pauser: bool,
    /// The host may resume any pause. Default true.
    pub host: bool,
    /// Admins may resume any pause. Default true.
    pub admins: bool,
    /// Any seat holding a pause right may resume. Default false.
    pub holders: bool,
    /// After this many seconds paused, anyone seated may resume. `None` (the default): never.
    pub anyone_after_s: Option<f32>,
    /// What a press from a seat that may not resume does. Default: a request to those who may.
    pub without_right: WithoutRight,
}

impl Default for ResumeRights {
    fn default() -> Self {
        Self {
            pauser: true,
            host: true,
            admins: true,
            holders: false,
            anyone_after_s: None,
            without_right: WithoutRight::Request(RequestRouting {
                to: RequestTo::Holders,
                ..RequestRouting::default()
            }),
        }
    }
}

/// The two countdowns (spec 124 § 5).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Countdowns {
    /// After a player's resume, in seconds. Default 3.0.
    pub resume_s: f32,
    /// After a budget, auto-resume or orphan timeout, in seconds. Default 10.0.
    pub timeout_s: f32,
    /// A seat with the right may pause again during a resume countdown (a new pause, charged).
    /// Default true. A timeout countdown can only be stopped by a seat other than the one that
    /// timed out.
    pub interruptible: bool,
}

impl Default for Countdowns {
    fn default() -> Self {
        Self {
            resume_s: 3.0,
            timeout_s: 10.0,
            interruptible: true,
        }
    }
}

/// What happens to a pause whose pauser leaves the match (spec 124 § 5, § 10.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OnPauserLeave {
    /// Keep the pause; the seats allowed to resume still may, and the orphan rule ends it when
    /// nobody is left. The default.
    Keep,
    /// Resume it with the resume countdown.
    Resume,
}

/// Rate limits and cooldowns (spec 124 § 13).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AbuseLimits {
    /// Control inputs per seat: a token bucket of this many per second. Default 4.
    /// Zero disables the bucket (a local session: nobody else to protect, so a solo player is
    /// never refused for rate).
    pub ctl_per_s: u8,
    /// The token bucket's burst. Default 8. Over it: dropped, counted (`pause_rate_limited`).
    pub ctl_burst: u8,
    /// Drops in 10 s that count as a flood breach (spec 120 § 11.2; the net layer acts on it).
    /// Default 64.
    pub breach_after: u16,
    /// The world runs at least this long after a resume before a seat may pause again, in seconds.
    /// Default 5.0. Host and admins included; a pause during a countdown is governed by
    /// `Countdowns::interruptible` instead.
    pub min_running_s: f32,
    /// After a declined or expired request, its requester waits this long, in seconds. Default 10.
    pub request_cooldown_s: f32,
    /// After a failed vote, a new vote waits this long, in seconds. Default 30.
    pub vote_cooldown_s: f32,
    /// Open requests at once. Default 8.
    pub max_open_requests: u8,
}

impl Default for AbuseLimits {
    fn default() -> Self {
        Self {
            ctl_per_s: 4,
            ctl_burst: 8,
            breach_after: 64,
            min_running_s: 5.0,
            request_cooldown_s: 10.0,
            vote_cooldown_s: 30.0,
            max_open_requests: 8,
        }
    }
}

/// What happens to game commands while paused (spec 124 § 12). Chat and other messages carry their
/// own delivery flag there; the ledger does not hold commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PausedCommands {
    /// Answer `paused` in the server feedback. The default.
    Refuse,
    /// Keep them, in arrival order per seat, and apply them on the first world tick after the pause.
    Queue,
}

/// Message and command handling while paused (spec 124 § 12).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WhilePaused {
    /// What happens to commands (RTS orders) while paused. Default `Refuse`.
    pub commands: PausedCommands,
}

impl Default for WhilePaused {
    fn default() -> Self {
        Self {
            commands: PausedCommands::Refuse,
        }
    }
}

/// How a loaded match starts (spec 124 § 11.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LoadedStart {
    /// A `Loaded` pause (uncharged) that the host (or an admin) resumes. The default for networked
    /// sessions.
    Paused,
    /// A `Loaded` pause with the resume countdown already running.
    Countdown,
    /// Running at once. The default for a local session.
    Running,
}

/// Who may pause, what it costs, and how the match resumes (spec 124 § 5). Fixed at match start;
/// every participant of a lockstep match runs the same one (its hash is in the start record).
///
/// Every duration is in seconds; [`PausePolicy::resolve`] converts them to control ticks once, with
/// `ceil`, so the ledger reads only integers. Every field defaults to the engine's networked-session
/// default ([`PausePolicy::network_default`]): host-only pausing, a request to the host, no budget,
/// resume by the pauser or the host, 3 s and 10 s countdowns, no auto-resume, a 60 s orphan rule.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PausePolicy {
    /// Pausing in this mode at all. `false`: every pause is refused with `pause_policy_off`.
    pub enabled: bool,
    /// Who pauses directly (any match is enough).
    pub rights: Vec<PauseRight>,
    /// What a press from a seat without the right does.
    pub without_right: WithoutRight,
    /// Per-seat budget; `None` fields do not limit.
    pub budget: PauseBudget,
    /// Who may resume, and when anyone may.
    pub resume: ResumeRights,
    /// Countdown lengths in seconds.
    pub countdown: Countdowns,
    /// End every pause after this many seconds with the timeout countdown. `None`: no timer.
    pub auto_resume_after_s: Option<f32>,
    /// A pause whose pauser and every seat allowed to resume it are gone ends after this many
    /// seconds (timeout countdown). Default 60.
    pub orphan_resume_after_s: f32,
    /// When the pauser leaves the match: keep the pause (the default) or resume it.
    pub on_pauser_leave: OnPauserLeave,
    /// Rate limits and cooldowns.
    pub abuse: AbuseLimits,
    /// What happens to game commands while paused.
    pub while_paused: WhilePaused,
    /// How a loaded match starts.
    pub on_load: LoadedStart,
}

impl Default for PausePolicy {
    fn default() -> Self {
        Self::network_default()
    }
}

/// Seconds to control ticks, once, with `ceil`; not finite or negative reads as zero (spec 124 § 5).
#[must_use]
pub fn ceil_ticks(secs: f32, tick_hz: u32) -> u64 {
    if !secs.is_finite() || secs <= 0.0 {
        return 0;
    }
    let ticks = secs * (tick_hz as f32);
    if !ticks.is_finite() || ticks <= 0.0 {
        0
    } else {
        ticks.ceil() as u64
    }
}

impl PausePolicy {
    /// The engine default for a networked session (spec 124 § 5.5 item 4): the host only, a request
    /// to the host, no budget, resume by the pauser or the host, 3 s and 10 s countdowns, no
    /// auto-resume, a 60 s orphan rule.
    #[must_use]
    pub fn network_default() -> Self {
        Self {
            enabled: true,
            rights: vec![PauseRight::Host],
            without_right: WithoutRight::Request(RequestRouting {
                to: RequestTo::Host,
                expires_after_s: 15.0,
                charge: ChargeTo::Approver,
            }),
            budget: PauseBudget::default(),
            resume: ResumeRights::default(),
            countdown: Countdowns::default(),
            auto_resume_after_s: None,
            orphan_resume_after_s: 60.0,
            on_pauser_leave: OnPauserLeave::Keep,
            abuse: AbuseLimits::default(),
            while_paused: WhilePaused::default(),
            on_load: LoadedStart::Paused,
        }
    }

    /// The policy of a local (single-player) session (spec 124 § 5.4): only the resume countdown
    /// applies (0.0 s keeps v0.7's immediate resume). There is no budget, no right, no request
    /// routing and no rate limit (`ctl_per_s` is 0) to refuse or time anything out.
    #[must_use]
    pub fn local_default() -> Self {
        Self {
            enabled: true,
            rights: vec![PauseRight::AnyPlayer],
            without_right: WithoutRight::Refuse,
            budget: PauseBudget::default(),
            resume: ResumeRights {
                without_right: WithoutRight::Refuse,
                ..ResumeRights::default()
            },
            countdown: Countdowns {
                resume_s: 0.0,
                ..Countdowns::default()
            },
            auto_resume_after_s: None,
            orphan_resume_after_s: 60.0,
            on_pauser_leave: OnPauserLeave::Keep,
            abuse: AbuseLimits {
                // Budgets, rights and requests do not apply locally (spec 124 § 5.4). The rate
                // bucket does not either: a solo player is never refused for sending pause control.
                ctl_per_s: 0,
                min_running_s: 0.0,
                ..AbuseLimits::default()
            },
            while_paused: WhilePaused::default(),
            on_load: LoadedStart::Running,
        }
    }

    /// Convert every seconds field to control ticks at `tick_hz`, once, with `ceil` (spec 124 § 5).
    /// The ledger reads only the result, never a float.
    #[must_use]
    pub fn resolve(&self, tick_hz: u32) -> TickPolicy {
        let hz = tick_hz.max(1);
        let route = |w: &WithoutRight| match w {
            WithoutRight::Refuse => TickWithoutRight::Refuse,
            WithoutRight::Request(r) => TickWithoutRight::Request(TickRequestRouting {
                to: r.to,
                expires_after_ticks: ceil_ticks(r.expires_after_s, hz),
                charge: r.charge,
            }),
            WithoutRight::Vote(v) => TickWithoutRight::Vote(TickVoteRule {
                needed: v.needed,
                window_ticks: ceil_ticks(v.window_s, hz),
            }),
        };
        TickPolicy {
            tick_hz: hz,
            enabled: self.enabled,
            rights: self.rights.clone(),
            without_right: route(&self.without_right),
            budget: TickBudget {
                max_pauses: self.budget.max_pauses,
                max_total_ticks: self
                    .budget
                    .max_total_s
                    .map(|s| ceil_ticks(s, hz))
                    .filter(|t| *t > 0),
                exempt: self.budget.exempt.clone(),
                fresh_for_new_occupant: self.budget.fresh_for_new_occupant,
            },
            resume: TickResumeRights {
                pauser: self.resume.pauser,
                host: self.resume.host,
                admins: self.resume.admins,
                holders: self.resume.holders,
                anyone_after_ticks: self
                    .resume
                    .anyone_after_s
                    .map(|s| ceil_ticks(s, hz))
                    .filter(|t| *t > 0),
                without_right: route(&self.resume.without_right),
            },
            countdown: TickCountdowns {
                resume_ticks: ceil_ticks(self.countdown.resume_s, hz),
                timeout_ticks: ceil_ticks(self.countdown.timeout_s, hz),
                interruptible: self.countdown.interruptible,
            },
            auto_resume_after_ticks: self
                .auto_resume_after_s
                .map(|s| ceil_ticks(s, hz))
                .filter(|t| *t > 0),
            orphan_resume_after_ticks: ceil_ticks(self.orphan_resume_after_s, hz),
            on_pauser_leave: self.on_pauser_leave,
            abuse: TickAbuseLimits {
                ctl_per_s: self.abuse.ctl_per_s,
                ctl_burst: self.abuse.ctl_burst,
                breach_after: self.abuse.breach_after,
                min_running_ticks: ceil_ticks(self.abuse.min_running_s, hz),
                request_cooldown_ticks: ceil_ticks(self.abuse.request_cooldown_s, hz),
                vote_cooldown_ticks: ceil_ticks(self.abuse.vote_cooldown_s, hz),
                max_open_requests: if self.abuse.max_open_requests == 0 {
                    u8::MAX
                } else {
                    self.abuse.max_open_requests
                },
            },
            while_paused: self.while_paused,
            on_load: self.on_load,
        }
    }

    /// The 64-bit hash of this policy: FNV-1a 64 over the canonical bytes of the policy resolved
    /// at the default tick rate ([`regia_detsim::tick::TICK_RATE_HZ`], the lockstep default; a
    /// match at another rate resolves its own [`TickPolicy`] and compares tick rates at the
    /// handshake, spec 124 § 5.5). Peers with another hash are refused at start.
    #[must_use]
    pub fn hash(&self) -> u64 {
        match crate::canon::to_bytes(&self.resolve(TICK_RATE_HZ)) {
            Ok(bytes) => crate::canon::fnv1a64(&bytes),
            Err(_) => 0,
        }
    }
}

/// A request routing with its expiry in control ticks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TickRequestRouting {
    /// Who receives it.
    pub to: RequestTo,
    /// The request expires after this many control ticks.
    pub expires_after_ticks: u64,
    /// Who the granted pause is charged to.
    pub charge: ChargeTo,
}

/// A vote rule with its window in control ticks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TickVoteRule {
    /// When the vote passes.
    pub needed: VoteNeeded,
    /// The vote closes after this many control ticks.
    pub window_ticks: u64,
}

/// [`WithoutRight`] with every duration in control ticks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum TickWithoutRight {
    /// Refused with `pause_no_right`.
    Refuse,
    /// A request.
    Request(
        /// The routing.
        TickRequestRouting,
    ),
    /// A vote.
    Vote(
        /// The vote rule.
        TickVoteRule,
    ),
}

/// [`PauseBudget`] with the time limit in control ticks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TickBudget {
    /// Pauses a seat may start per match. `None`: no limit.
    pub max_pauses: Option<u16>,
    /// Control ticks a seat may spend paused per match. `None`: no limit.
    pub max_total_ticks: Option<u64>,
    /// Seats that never spend budget.
    pub exempt: Vec<PauseRight>,
    /// A different human taking a seat starts a fresh row.
    pub fresh_for_new_occupant: bool,
}

/// [`ResumeRights`] with every duration in control ticks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TickResumeRights {
    /// The pauser may resume.
    pub pauser: bool,
    /// The host may resume any pause.
    pub host: bool,
    /// Admins may resume any pause.
    pub admins: bool,
    /// Any seat holding a pause right may resume.
    pub holders: bool,
    /// After this many paused control ticks, anyone seated may resume. `None`: never.
    pub anyone_after_ticks: Option<u64>,
    /// What a press from a seat that may not resume does.
    pub without_right: TickWithoutRight,
}

/// [`Countdowns`] in control ticks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TickCountdowns {
    /// After a player's resume.
    pub resume_ticks: u64,
    /// After a budget, auto-resume or orphan timeout.
    pub timeout_ticks: u64,
    /// A seat with the right may pause again during a resume countdown.
    pub interruptible: bool,
}

/// [`AbuseLimits`] with every duration in control ticks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TickAbuseLimits {
    /// Control inputs per seat per second (the token bucket's rate).
    pub ctl_per_s: u8,
    /// The token bucket's burst.
    pub ctl_burst: u8,
    /// Drops in 10 s that count as a flood breach (the net layer acts on it).
    pub breach_after: u16,
    /// The world runs at least this long after a resume before a seat may pause again.
    pub min_running_ticks: u64,
    /// After a declined or expired request, its requester waits this long.
    pub request_cooldown_ticks: u64,
    /// After a failed vote, a new vote waits this long.
    pub vote_cooldown_ticks: u64,
    /// Open requests at once.
    pub max_open_requests: u8,
}

/// A [`PausePolicy`] with every duration converted to control ticks (spec 124 § 5): what the ledger
/// reads. Built once at match start by [`PausePolicy::resolve`]; two peers of a lockstep match hold
/// the same one. The default is the engine's networked default resolved at the default tick rate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TickPolicy {
    /// The tick rate the seconds were resolved at.
    pub tick_hz: u32,
    /// Pausing in this mode at all.
    pub enabled: bool,
    /// Who pauses directly.
    pub rights: Vec<PauseRight>,
    /// What a press from a seat without the right does.
    pub without_right: TickWithoutRight,
    /// Per-seat budget.
    pub budget: TickBudget,
    /// Who may resume, and when anyone may.
    pub resume: TickResumeRights,
    /// Countdown lengths in control ticks.
    pub countdown: TickCountdowns,
    /// End every pause after this many control ticks. `None`: no timer.
    pub auto_resume_after_ticks: Option<u64>,
    /// A pause whose pauser and every resumer are gone ends after this many control ticks.
    pub orphan_resume_after_ticks: u64,
    /// When the pauser leaves: keep the pause or resume it.
    pub on_pauser_leave: OnPauserLeave,
    /// Rate limits and cooldowns.
    pub abuse: TickAbuseLimits,
    /// What happens to game commands while paused.
    pub while_paused: WhilePaused,
    /// How a loaded match starts.
    pub on_load: LoadedStart,
}

impl Default for TickPolicy {
    fn default() -> Self {
        PausePolicy::network_default().resolve(TICK_RATE_HZ)
    }
}

/// The game's seat-to-role table (spec 124 § 5.1): authority-owned game data the ledger reads. Which
/// roles exist and who holds them is the game's; the engine only matches names.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PauseRoles {
    /// The role names each seat holds.
    pub roles: BTreeMap<u16, Vec<String>>,
    /// The admin seats.
    pub admins: BTreeSet<u16>,
    /// The host's seat, when the host is a player.
    pub host: Option<u16>,
}

impl PauseRoles {
    /// The table with every cap applied: role names at most [`MAX_ROLE_BYTES`] bytes, at most
    /// [`MAX_ROLES_PER_SEAT`] roles a seat (spec 124 § 6.3).
    #[must_use]
    pub fn capped(&self) -> Self {
        let mut roles = BTreeMap::new();
        for (seat, names) in &self.roles {
            let capped: Vec<String> = names
                .iter()
                .filter(|name| !name.is_empty())
                .map(|name| {
                    if name.len() <= MAX_ROLE_BYTES {
                        name.clone()
                    } else {
                        let mut cut = MAX_ROLE_BYTES;
                        while cut > 0 && !name.is_char_boundary(cut) {
                            cut -= 1;
                        }
                        name[..cut].to_owned()
                    }
                })
                .take(MAX_ROLES_PER_SEAT)
                .collect();
            if !capped.is_empty() {
                roles.insert(*seat, capped);
            }
        }
        Self {
            roles,
            admins: self.admins.iter().copied().collect(),
            host: self.host,
        }
    }
}

/// Why a pause control input was refused. The state is unchanged. The codes are the ledger's part of
/// spec 124 § 14's list; the session-level codes (`pause_policy_locked`, `pause_policy_mismatch`,
/// `pause_migrating`, `pause_inject_disabled`) live in the net layer.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PauseRefusal {
    /// `pause_no_right`: the seat holds no pause right and the policy refuses presses without one.
    #[error("that seat holds no pause right")]
    NoRight,
    /// `pause_budget_count`: the charged seat has started its `max_pauses` pauses.
    #[error("seat {seat} has used its pause count budget")]
    BudgetCount {
        /// The seat that would be charged.
        seat: u16,
    },
    /// `pause_budget_time`: the charged seat has spent its `max_total` paused ticks.
    #[error("seat {seat} has used its pause time budget")]
    BudgetTime {
        /// The seat that would be charged.
        seat: u16,
    },
    /// `pause_too_soon`: the world has not run `min_running_s` since the last resume.
    #[error("the match has not run long enough ({ticks_left} control ticks left)")]
    TooSoon {
        /// Control ticks before the seat may pause again.
        ticks_left: u64,
    },
    /// `pause_rate_limited`: the seat's control-input token bucket is empty.
    #[error("that seat sends pause control too quickly")]
    RateLimited,
    /// `pause_policy_off`: `enabled` is false; every pause is refused.
    #[error("pausing is off in this mode's pause policy")]
    PolicyOff,
    /// `pause_no_players`: no human seat is connected (a dedicated server never pauses empty).
    #[error("no player is connected to pause for")]
    NoPlayers,
    /// `pause_no_recipient`: nobody the request would go to is connected.
    #[error("no seat that could answer this request is connected")]
    NoRecipient,
    /// `pause_request_open`: the seat already has an open request.
    #[error("that seat already has an open request")]
    RequestOpen,
    /// `pause_request_cooldown`: the seat's last request was declined or expired.
    #[error("that seat may ask again on control tick {until_ctl}")]
    RequestCooldown {
        /// The first control tick the seat may ask again.
        until_ctl: u64,
    },
    /// `pause_requests_full`: the open-request cap is reached.
    #[error("the request table is full")]
    RequestsFull,
    /// `pause_request_unknown`: no such request (it ended, or never was).
    #[error("no such request")]
    RequestUnknown,
    /// `pause_not_recipient`: the seat is not one the request was routed to.
    #[error("that request was not sent to this seat")]
    NotRecipient,
    /// `pause_vote_none`: no vote is open (or the vote cooldown holds).
    #[error("no vote is open")]
    VoteNone,
    /// `pause_vote_cast`: the seat already voted on the open vote.
    #[error("that seat already voted")]
    VoteCast,
    /// `pause_resume_denied`: the seat may not resume this pause yet.
    #[error("that seat may not resume this pause ({ticks_left} control ticks left)")]
    ResumeDenied {
        /// Who paused (the banner name).
        by: String,
        /// Control ticks before anyone may resume, when the policy has an `anyone_after` rule.
        ticks_left: u64,
    },
    /// `pause_not_paused`: no pause to resume.
    #[error("the match is not paused")]
    NotPaused,
    /// `pause_already`: the match is already paused.
    #[error("the match is already paused")]
    AlreadyPaused,
    /// `pause_countdown_running`: a resume is already counting down.
    #[error("a resume countdown is already running")]
    CountdownRunning,
    /// `pause_countdown_locked`: the countdown is not interruptible, or the issuer is the charged
    /// seat of the pause a timeout countdown is ending.
    #[error("the resume countdown cannot be interrupted by this seat")]
    CountdownLocked,
}

impl PauseRefusal {
    /// The stable lowercase code of this refusal (agent protocol `data.reason`, spec 124 § 14).
    pub fn code(&self) -> &'static str {
        match self {
            Self::NoRight => "pause_no_right",
            Self::BudgetCount { .. } => "pause_budget_count",
            Self::BudgetTime { .. } => "pause_budget_time",
            Self::TooSoon { .. } => "pause_too_soon",
            Self::RateLimited => "pause_rate_limited",
            Self::PolicyOff => "pause_policy_off",
            Self::NoPlayers => "pause_no_players",
            Self::NoRecipient => "pause_no_recipient",
            Self::RequestOpen => "pause_request_open",
            Self::RequestCooldown { .. } => "pause_request_cooldown",
            Self::RequestsFull => "pause_requests_full",
            Self::RequestUnknown => "pause_request_unknown",
            Self::NotRecipient => "pause_not_recipient",
            Self::VoteNone => "pause_vote_none",
            Self::VoteCast => "pause_vote_cast",
            Self::ResumeDenied { .. } => "pause_resume_denied",
            Self::NotPaused => "pause_not_paused",
            Self::AlreadyPaused => "pause_already",
            Self::CountdownRunning => "pause_countdown_running",
            Self::CountdownLocked => "pause_countdown_locked",
        }
    }

    /// Every code [`PauseRefusal::code`] can return, in spec 124 § 14's order.
    pub const CODES: [&str; 20] = [
        "pause_no_right",
        "pause_budget_count",
        "pause_budget_time",
        "pause_too_soon",
        "pause_rate_limited",
        "pause_policy_off",
        "pause_no_players",
        "pause_no_recipient",
        "pause_request_open",
        "pause_request_cooldown",
        "pause_requests_full",
        "pause_request_unknown",
        "pause_not_recipient",
        "pause_vote_none",
        "pause_vote_cast",
        "pause_resume_denied",
        "pause_not_paused",
        "pause_already",
        "pause_countdown_running",
        "pause_countdown_locked",
    ];
}

/// One control input, as the authority stamps it (spec 124 § 6.2). The issuer is never a field of
/// the input: it comes from the connection (ADR-8332).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PauseCtl {
    /// Pause now (a seat with the right, the host, an admin).
    Pause {
        /// The banner name (display only; control characters dropped, cut to 24 chars).
        name: String,
    },
    /// Ask for a pause (a seat without the right, under `WithoutRight::Request`).
    Request,
    /// Answer a request (a recipient).
    Answer {
        /// The request's id.
        id: u32,
        /// Accept (pauses or resumes) or decline.
        accept: bool,
    },
    /// Vote on the open vote (a human seat).
    Vote {
        /// Yes or no.
        yes: bool,
    },
    /// Resume now (a seat allowed to).
    Resume,
    /// Take back the requester's own open request (no cooldown).
    CancelRequest {
        /// The request's id.
        id: u32,
    },
    /// Replace the role table (the authority only).
    SetRoles(
        /// The new table.
        PauseRoles,
    ),
    /// Replace the admin set (the authority only).
    SetAdmins(
        /// The admin seats.
        Vec<u16>,
    ),
    /// Load a saved pause state (the authority only, spec 124 § 11.3).
    Load(
        /// The saved ledger state.
        Box<PauseSave>,
    ),
}

impl PauseCtl {
    /// The kind's sort tag: one control tick's inputs apply in `(seat, kind, sequence)` order
    /// (spec 124 § 6).
    #[must_use]
    pub fn kind_tag(&self) -> u8 {
        match self {
            Self::Pause { .. } => 0,
            Self::Request => 1,
            Self::Answer { .. } => 2,
            Self::Vote { .. } => 3,
            Self::Resume => 4,
            Self::CancelRequest { .. } => 5,
            Self::SetRoles(_) => 6,
            Self::SetAdmins(_) => 7,
            Self::Load(_) => 8,
        }
    }
}

/// One control input with its issuer and sequence (spec 124 § 6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssuedCtl {
    /// The issuer's seat; `None` for the host console or the engine.
    pub seat: Option<u16>,
    /// The host issuer (a listen host has a seat and this flag).
    pub host: bool,
    /// The issuer's control-input sequence, for the per-tick sort.
    pub sequence: u64,
    /// The input.
    pub ctl: PauseCtl,
}

impl IssuedCtl {
    /// A host-issued input (no seat: the host console, or a dedicated server's operator command).
    #[must_use]
    pub fn host(sequence: u64, ctl: PauseCtl) -> Self {
        Self {
            seat: None,
            host: true,
            sequence,
            ctl,
        }
    }

    /// A seat-issued input.
    #[must_use]
    pub fn seat(seat: u16, sequence: u64, ctl: PauseCtl) -> Self {
        Self {
            seat: Some(seat),
            host: false,
            sequence,
            ctl,
        }
    }

    /// The sort key: `(seat, kind, sequence)`, the host (no seat) first.
    #[must_use]
    pub fn sort_key(&self) -> (Option<u16>, u8, u64) {
        (self.seat, self.ctl.kind_tag(), self.sequence)
    }
}

/// What kind of countdown is running (spec 124 § 6.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CountdownKind {
    /// A player resumed: `by` is the seat that resumed, if any.
    Resume {
        /// The seat that resumed (`None`: a rule, not a player).
        by: Option<u16>,
    },
    /// The charged seat's pause-time budget ran out.
    BudgetTimeout,
    /// The auto-resume timer ended the pause.
    AutoResume,
    /// Neither the pauser nor any allowed resumer is connected.
    Orphan,
}

/// What kind of pause this is (spec 124 § 6.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PauseKind {
    /// A seat with the right (or the host's seat) paused directly.
    Direct,
    /// A request was accepted: `requester` asked, `approver` accepted.
    Granted {
        /// The seat that asked.
        requester: u16,
        /// The seat that accepted.
        approver: u16,
    },
    /// A vote passed: `initiator` asked.
    Voted {
        /// The seat that started the vote.
        initiator: u16,
    },
    /// An operator (or the host console) without a seat paused; never charged.
    Admin,
    /// A loaded match starts paused (uncharged, spec 124 § 11.3).
    Loaded,
    /// The engine paused (reserved).
    Engine,
}

/// The pause that is holding the match (spec 124 § 6.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivePause {
    /// Monotonic per match.
    pub id: u32,
    /// What kind of pause this is.
    pub kind: PauseKind,
    /// The seat it is charged to and named after; `None` for operator, loaded and engine pauses.
    pub charged: Option<u16>,
    /// The banner name (display only, never grants anything; control characters dropped, 24 chars).
    pub by_name: String,
    /// The agreed tick: the last world tick stepped before the pause.
    pub at_world_tick: u64,
    /// The control tick the pause started on.
    pub since_ctl: u64,
    /// Control ticks this pause has been paused (countdown excluded).
    pub paused_ticks: u64,
}

/// The ledger's phase (spec 124 § 6.1). The world steps only in `Running`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PausePhase {
    /// The world runs. `since_ctl` counts for `min_running_s` (spec 124 § 13).
    Running {
        /// The control tick the world started running again.
        since_ctl: u64,
    },
    /// The world is frozen by `pause`.
    Paused {
        /// The pause.
        pause: ActivePause,
    },
    /// A resume was decided; the world is frozen until `ends_ctl`.
    Countdown {
        /// The pause that is ending.
        pause: ActivePause,
        /// What ended it.
        kind: CountdownKind,
        /// The control tick the world runs again.
        ends_ctl: u64,
    },
}

/// Pauses and paused ticks one seat has used (spec 124 § 5.3), kept in seat order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetRow {
    /// The seat.
    pub seat: u16,
    /// Pauses this seat has started.
    pub pauses: u16,
    /// Charged paused control ticks, summed over the seat's pauses.
    pub paused_ticks: u64,
    /// The seat's occupant, when the session tracks identities (`regia_net` fills it).
    pub occupant: Option<PauseIdentity>,
}

/// An open request (spec 124 § 5.2), in id order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PauseRequest {
    /// The request's id.
    pub id: u32,
    /// The seat that asked.
    pub from: u16,
    /// A resume request (routed to the seats that may resume this pause), not a pause request.
    pub resume: bool,
    /// The control tick it was made on.
    pub at_ctl: u64,
    /// The control tick it expires on.
    pub expires_ctl: u64,
    /// The recipients that have not declined yet, in seat order.
    pub recipients: Vec<u16>,
}

/// The open vote (spec 124 § 5.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PauseVote {
    /// The seat that started it (its granted pause is charged to it).
    pub initiator: u16,
    /// The control tick it opened on.
    pub at_ctl: u64,
    /// The control tick it closes on.
    pub closes_ctl: u64,
    /// The yes seats, in seat order.
    pub yes: Vec<u16>,
    /// The no seats, in seat order.
    pub no: Vec<u16>,
}

/// A pause event, capped like `RulesEvent` (the oldest is dropped when the queue is full).
/// The net layer wraps these for game code; `MatchFlow` maps `Paused` and `Resumed` onto its own
/// events (spec 124 § 6.2, § 8.4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PauseEvent {
    /// The match paused.
    Paused {
        /// The pause's id.
        id: u32,
        /// The pause's kind.
        kind: PauseKind,
        /// The charged seat.
        charged: Option<u16>,
        /// The banner name.
        by_name: String,
        /// The agreed world tick.
        at_world_tick: u64,
    },
    /// A request opened.
    Requested {
        /// The request's id.
        id: u32,
        /// Who asked.
        from: u16,
        /// Who answers, in seat order.
        recipients: Vec<u16>,
        /// A resume request.
        resume: bool,
    },
    /// A recipient answered a request.
    RequestAnswered {
        /// The request's id.
        id: u32,
        /// Who answered.
        by: u16,
        /// Accept or decline.
        accept: bool,
    },
    /// Every recipient declined; the requester's cooldown started.
    RequestDeclined {
        /// The request's id.
        id: u32,
        /// Who asked.
        from: u16,
    },
    /// The request expired unanswered; the requester's cooldown started.
    RequestExpired {
        /// The request's id.
        id: u32,
        /// Who asked.
        from: u16,
    },
    /// A vote opened.
    VoteOpened {
        /// Who started it.
        initiator: u16,
    },
    /// A seat voted.
    VoteCast {
        /// Who voted.
        seat: u16,
        /// Yes or no.
        yes: bool,
    },
    /// The vote passed; the pause started.
    VotePassed {
        /// Who started it.
        initiator: u16,
    },
    /// The vote failed or can no longer pass; the vote cooldown started.
    VoteFailed {
        /// Who started it.
        initiator: u16,
    },
    /// A countdown started.
    CountdownStarted {
        /// What ended the pause.
        kind: CountdownKind,
        /// How long it runs.
        ticks: u64,
    },
    /// A new pause replaced a running countdown.
    CountdownInterrupted {
        /// The countdown that was replaced.
        kind: CountdownKind,
    },
    /// The charged seat's pause time ran out; the timeout countdown started.
    BudgetTimedOut {
        /// The seat that ran out.
        seat: u16,
        /// The ticks it has spent paused.
        paused_ticks: u64,
    },
    /// The auto-resume timer ended the pause.
    AutoResumed,
    /// Neither the pauser nor an allowed resumer is connected; the pause ended.
    OrphanResumed,
    /// The countdown ended; the world steps `next_world_tick` next.
    Resumed {
        /// The world tick the pause held.
        at_world_tick: u64,
        /// The first world tick stepped after it.
        next_world_tick: u64,
    },
    /// A control input was refused. Refused inputs change nothing.
    Refused {
        /// The issuer's seat (`None`: the host console).
        seat: Option<u16>,
        /// The refusal's code.
        code: &'static str,
    },
}

/// One token bucket: an issuer's control-input rate limit (spec 124 § 13), refilled by the step.
/// Host-visible state (the net layer reports the drop count against the flood threshold).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RateBucket {
    /// The seat (`None`: the host console).
    pub seat: Option<u16>,
    /// Tokens left, up to the burst.
    pub tokens: u32,
    /// Token fractions carried to the next tick.
    pub carry: u32,
    /// Inputs dropped for rate, since the match started.
    pub dropped: u64,
}

/// What one [`PauseLedger::step`] did (spec 124 § 6.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerStep {
    /// The control tick that ran.
    pub ctl_tick: u64,
    /// The world steps a tick on this control tick (the phase is `Running`).
    pub world_steps: bool,
    /// The world is frozen (a pause or a countdown holds it).
    pub frozen: bool,
    /// The countdown that is running, if any.
    pub countdown: Option<CountdownKind>,
}

/// The deterministic pause ledger (spec 124 § 6): one state machine for every session kind, keyed
/// by seat, stepped on the control clock. Never reads a clock; it is stepped.
///
/// Per control tick, [`PauseLedger::step`] applies the tick's inputs in `(seat, kind, sequence)`
/// order (so the arrival order does not matter), then charges the active pause (the tick a pause
/// starts on is charged), runs the budget time-out, the auto-resume timer and the orphan check,
/// expires requests and votes, and ends a countdown that reached its end. The caller syncs
/// [`PauseLedger::world_tick`] to its last stepped world tick before applying pause inputs; the
/// agreed tick a pause records is that value (spec 124 § 6.2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PauseLedger {
    /// The tick-resolved policy in force (fixed at match start).
    pub policy: TickPolicy,
    /// The phase.
    pub phase: PausePhase,
    /// The last control tick the ledger was stepped (or an input applied) on.
    pub ctl_tick: u64,
    /// The world tick the caller last stepped (the agreed tick of a pause; synced by the caller).
    pub world_tick: u64,
    /// The next pause id.
    pub next_pause_id: u32,
    /// The next request id.
    pub next_request_id: u32,
    /// Budget rows, in seat order (at most [`MAX_BUDGET_ROWS`]).
    pub rows: Vec<BudgetRow>,
    /// Rows parked under the identities of players who left (at most [`MAX_IDENTITY_ROWS`]).
    pub identities: Vec<(PauseIdentity, BudgetRow)>,
    /// Open requests, in id order (at most the policy's cap).
    pub requests: Vec<PauseRequest>,
    /// The open vote.
    pub vote: Option<PauseVote>,
    /// Per-seat request cooldowns (`seat`, first control tick it may ask again), in seat order.
    pub request_cooldowns: Vec<(u16, u64)>,
    /// The first control tick a new vote may open.
    pub vote_cooldown_until: Option<u64>,
    /// Token buckets, in seat order.
    pub rate: Vec<RateBucket>,
    /// The connected human seats (the authority maintains this; spec 124 § 5.2, § 10.2).
    pub connected: BTreeSet<u16>,
    /// The role table (authority-owned game data).
    pub roles: PauseRoles,
    /// The control tick the current pause's orphan condition started, if it holds.
    pub orphan_since: Option<u64>,
    /// Events since the last [`PauseLedger::drain_events`], oldest first.
    #[serde(skip)]
    pub events: Vec<PauseEvent>,
    /// Events dropped because the pending cap was full.
    pub events_dropped: u64,
    /// Pending events kept before the oldest is dropped; `0` is [`DEFAULT_MAX_PENDING_EVENTS`].
    pub max_pending_events: u32,
}

impl Default for PauseLedger {
    fn default() -> Self {
        Self::new(TickPolicy::default())
    }
}

fn event_cap(stored: u32) -> usize {
    if stored == 0 {
        DEFAULT_MAX_PENDING_EVENTS as usize
    } else {
        stored as usize
    }
}

impl PauseLedger {
    /// A running ledger under `policy`.
    #[must_use]
    pub fn new(policy: TickPolicy) -> Self {
        Self {
            policy,
            phase: PausePhase::Running { since_ctl: 0 },
            ctl_tick: 0,
            world_tick: 0,
            next_pause_id: 1,
            next_request_id: 1,
            rows: Vec::new(),
            identities: Vec::new(),
            requests: Vec::new(),
            vote: None,
            request_cooldowns: Vec::new(),
            vote_cooldown_until: None,
            rate: Vec::new(),
            connected: BTreeSet::new(),
            roles: PauseRoles::default(),
            orphan_since: None,
            events: Vec::new(),
            events_dropped: 0,
            max_pending_events: DEFAULT_MAX_PENDING_EVENTS,
        }
    }

    /// The events since the last drain, oldest first.
    pub fn drain_events(&mut self) -> Vec<PauseEvent> {
        std::mem::take(&mut self.events)
    }

    fn push_event(&mut self, event: PauseEvent) {
        let cap = event_cap(self.max_pending_events);
        if cap == 0 {
            self.events_dropped = self.events_dropped.saturating_add(1);
            return;
        }
        if self.events.len() >= cap {
            let extra = self.events.len() + 1 - cap;
            self.events.drain(..extra);
            self.events_dropped = self
                .events_dropped
                .saturating_add(u64::try_from(extra).unwrap_or(u64::MAX));
        }
        self.events.push(event);
    }

    /// True while the world is frozen (a pause or a countdown holds it).
    #[must_use]
    pub fn is_frozen(&self) -> bool {
        !matches!(self.phase, PausePhase::Running { .. })
    }

    /// The active pause, while paused or counting down.
    #[must_use]
    pub fn active_pause(&self) -> Option<&ActivePause> {
        match &self.phase {
            PausePhase::Running { .. } => None,
            PausePhase::Paused { pause } | PausePhase::Countdown { pause, .. } => Some(pause),
        }
    }

    /// The budget row of `seat`, if any.
    #[must_use]
    pub fn row(&self, seat: u16) -> Option<&BudgetRow> {
        self.rows.iter().find(|row| row.seat == seat)
    }

    /// Set the connected human seats (the authority maintains this between steps; in lockstep the
    /// host stamps it, spec 124 § 10.2). A pause by a seat that is not connected is refused.
    pub fn set_connected(&mut self, seats: impl IntoIterator<Item = u16>) {
        self.connected = seats.into_iter().collect();
    }

    /// Set a seat's occupant identity (spec 124 § 5.3): a different identity taking the seat starts
    /// a fresh row and parks the old one under the old identity when
    /// `fresh_for_new_occupant` is on; a returning identity gets its row back. `None` clears the
    /// occupant without touching the row.
    pub fn set_occupant(&mut self, seat: u16, identity: Option<PauseIdentity>) {
        let Some(identity) = identity else {
            if let Some(row) = self.row_mut(seat) {
                row.occupant = None;
            }
            return;
        };
        let current = self.row(seat).and_then(|row| row.occupant);
        if current == Some(identity) {
            return;
        }
        if !self.policy.budget.fresh_for_new_occupant {
            if let Some(row) = self.row_mut(seat) {
                row.occupant = Some(identity);
            }
            return;
        }
        let parked = self.identities.iter().position(|(id, _)| *id == identity);
        match parked {
            // A returning player's parked row comes back to the seat.
            Some(at) => {
                let (_, mut back) = self.identities.remove(at);
                back.seat = seat;
                back.occupant = Some(identity);
                self.set_row(back);
            }
            None => {
                // Park the old row under the old identity (or drop it when the occupant is
                // unknown), then start the newcomer fresh.
                if let Some(old) = self.row(seat).copied() {
                    self.park_identity_row(old);
                }
                self.set_row(BudgetRow {
                    seat,
                    pauses: 0,
                    paused_ticks: 0,
                    occupant: Some(identity),
                });
            }
        }
    }

    fn park_identity_row(&mut self, row: BudgetRow) {
        let Some(identity) = row.occupant else {
            self.rows.retain(|kept| kept.seat != row.seat);
            return;
        };
        match self.identities.iter().position(|(id, _)| *id == identity) {
            Some(at) => self.identities[at].1 = row,
            None if self.identities.len() < MAX_IDENTITY_ROWS => {
                self.identities.push((identity, row));
            }
            None => {
                self.identities.remove(0);
                self.identities.push((identity, row));
            }
        }
        self.rows.retain(|kept| kept.seat != row.seat);
    }

    fn row_mut(&mut self, seat: u16) -> Option<&mut BudgetRow> {
        self.rows.iter_mut().find(|row| row.seat == seat)
    }

    fn set_row(&mut self, row: BudgetRow) {
        match self.rows.binary_search_by_key(&row.seat, |kept| kept.seat) {
            Ok(at) => self.rows[at] = row,
            Err(at) if self.rows.len() < MAX_BUDGET_ROWS => self.rows.insert(at, row),
            Err(_) => {}
        }
    }

    /// True when `seat` holds a pause right (spec 124 § 5.1). AI seats and spectators never do: a
    /// seat not in `connected` holds nothing.
    #[must_use]
    pub fn holds_right(&self, seat: u16) -> bool {
        if !self.connected.contains(&seat) {
            return false;
        }
        self.policy.rights.iter().any(|right| match right {
            PauseRight::Host => self.roles.host == Some(seat),
            PauseRight::Role(name) => self
                .roles
                .roles
                .get(&seat)
                .is_some_and(|names| names.iter().any(|held| held == name)),
            PauseRight::Admin => self.roles.admins.contains(&seat),
            PauseRight::AnyPlayer => true,
        })
    }

    fn is_admin(&self, issuer: &IssuedCtl) -> bool {
        issuer.seat.is_some_and(|seat| self.roles.admins.contains(&seat))
    }

    /// The effective seat of a host issuer: the host's seat when the role table names a connected
    /// one (a listen host is a player; a dedicated server's pause is an uncharged operator pause).
    fn host_seat(&self) -> Option<u16> {
        self.roles.host.filter(|seat| self.connected.contains(seat))
    }

    /// The banner name: control characters dropped, cut to [`MAX_BANNER_CHARS`] chars, trimmed.
    fn banner(name: &str) -> String {
        let trimmed: String = name
            .chars()
            .filter(|c| !c.is_control())
            .take(MAX_BANNER_CHARS)
            .collect();
        trimmed.trim().to_owned()
    }

    /// True when `seat`'s budget is exempt (it matches `budget.exempt`; the host seat only through
    /// an explicit entry, spec 124 § 5.3 and Q2).
    fn budget_exempt(&self, seat: u16) -> bool {
        self.policy.budget.exempt.iter().any(|right| match right {
            PauseRight::Host => self.roles.host == Some(seat),
            PauseRight::Role(name) => self
                .roles
                .roles
                .get(&seat)
                .is_some_and(|names| names.iter().any(|held| held == name)),
            PauseRight::Admin => self.roles.admins.contains(&seat),
            PauseRight::AnyPlayer => true,
        })
    }

    /// The refusal that would answer `issuer`'s resume of the current pause, or `None` if it may
    /// (spec 124 § 5). A query: nothing changes. Answers `None` while not paused.
    #[must_use]
    pub fn resume_denied(&self, issuer: &IssuedCtl) -> Option<PauseRefusal> {
        match &self.phase {
            PausePhase::Paused { .. } => self.may_resume_issuer(issuer),
            _ => None,
        }
    }

    /// The pauser left (spec 124 § 5, § 10.2): the seat comes off the connected set, and
    /// `on_pauser_leave` applies when its pause is still on.
    pub fn seat_left(&mut self, seat: u16) {
        self.connected.remove(&seat);
        self.rate.retain(|bucket| bucket.seat != Some(seat));
        let charged = match &self.phase {
            PausePhase::Paused { pause } => pause.charged,
            _ => None,
        };
        if charged == Some(seat) && self.policy.on_pauser_leave == OnPauserLeave::Resume {
            self.start_countdown(CountdownKind::Resume { by: None });
        }
    }

    /// Move budget rows with the players on a seat move (as `MatchFlow::carry_seat_state` does,
    /// spec 124 § 5.3): every move applies at once, a destination another row (not itself moving)
    /// held is dropped, and the active pause's charged seat follows its mover.
    pub fn move_rows(&mut self, moves: &[(u16, u16)]) {
        let moves: Vec<(u16, u16)> = moves.iter().copied().filter(|(from, to)| from != to).collect();
        if moves.is_empty() {
            return;
        }
        let dest_of = |seat: u16| moves.iter().find(|(from, _)| *from == seat).map(|(_, to)| *to);
        let mut carried: Vec<BudgetRow> = Vec::new();
        self.rows.retain(|row| {
            if let Some(to) = dest_of(row.seat) {
                carried.push(BudgetRow { seat: to, ..*row });
                return false;
            }
            !moves.iter().any(|(_, to)| *to == row.seat)
        });
        for row in carried {
            self.set_row(row);
        }
        for (identity, row) in &mut self.identities {
            if let Some(to) = dest_of(row.seat) {
                row.seat = to;
                let _ = identity;
            }
        }
        let charged = match &mut self.phase {
            PausePhase::Paused { pause } | PausePhase::Countdown { pause, .. } => &mut pause.charged,
            PausePhase::Running { .. } => return,
        };
        if let Some(seat) = *charged
            && let Some(to) = dest_of(seat)
        {
            *charged = Some(to);
        }
    }

    /// Start a pause (the phase and budget checks are the caller's; this charges and enters
    /// `Paused`). A full row table leaves the pause uncharged (the cap holds, spec 124 § 6.3).
    fn start_pause(&mut self, ctl_tick: u64, kind: PauseKind, charged: Option<u16>, name: &str) {
        let by_name = Self::banner(name);
        let by_name = if by_name.is_empty() {
            charged
                .map(|seat| format!("seat {seat}"))
                .unwrap_or_else(|| "host".to_owned())
        } else {
            by_name
        };
        if let PausePhase::Countdown { kind, .. } = &self.phase {
            let kind = *kind;
            self.push_event(PauseEvent::CountdownInterrupted { kind });
        }
        let id = self.next_pause_id;
        self.next_pause_id = self.next_pause_id.saturating_add(1);
        let pause = ActivePause {
            id,
            kind: kind.clone(),
            charged,
            by_name,
            at_world_tick: self.world_tick,
            since_ctl: ctl_tick,
            paused_ticks: 0,
        };
        self.push_event(PauseEvent::Paused {
            id,
            kind,
            charged,
            by_name: pause.by_name.clone(),
            at_world_tick: pause.at_world_tick,
        });
        self.phase = PausePhase::Paused { pause };
        self.orphan_since = None;
        if let Some(seat) = charged
            && !self.budget_exempt(seat)
        {
            if let Some(row) = self.row_mut(seat) {
                row.pauses = row.pauses.saturating_add(1);
            } else if self.rows.len() < MAX_BUDGET_ROWS {
                self.set_row(BudgetRow {
                    seat,
                    pauses: 1,
                    paused_ticks: 0,
                    occupant: None,
                });
            }
        }
    }

    /// Refuse a charged pause whose seat is out of budget (spec 124 § 5.3): either limit, whichever
    /// is reached first.
    fn budget_refusal(&self, charged: Option<u16>) -> Option<PauseRefusal> {
        let seat = charged?;
        if self.budget_exempt(seat) {
            return None;
        }
        let (pauses, ticks) = self
            .row(seat)
            .map(|row| (row.pauses, row.paused_ticks))
            .unwrap_or((0, 0));
        if self.policy.budget.max_pauses.is_some_and(|max| pauses >= max) {
            return Some(PauseRefusal::BudgetCount { seat });
        }
        if self.policy.budget.max_total_ticks.is_some_and(|max| ticks >= max) {
            return Some(PauseRefusal::BudgetTime { seat });
        }
        None
    }

    /// Enter the countdown that ends the current pause.
    fn start_countdown(&mut self, kind: CountdownKind) {
        let pause = match &self.phase {
            PausePhase::Paused { pause } => pause.clone(),
            PausePhase::Running { .. } | PausePhase::Countdown { .. } => return,
        };
        let ticks = match kind {
            CountdownKind::Resume { .. } => self.policy.countdown.resume_ticks,
            _ => self.policy.countdown.timeout_ticks,
        };
        let ends_ctl = self.ctl_tick.saturating_add(ticks);
        self.push_event(PauseEvent::CountdownStarted { kind, ticks });
        self.phase = PausePhase::Countdown {
            pause,
            kind,
            ends_ctl,
        };
        self.orphan_since = None;
    }

    /// Whether a pause may start from the current phase (spec 124 § 6.2). A resume countdown is
    /// interruptible per policy; a timeout countdown only by a seat other than the one that timed
    /// out (spec 124 § 19 Q6).
    fn pause_locked(&self, issuer: &IssuedCtl) -> Option<PauseRefusal> {
        let PausePhase::Countdown { pause, kind, .. } = &self.phase else {
            return None;
        };
        let locked = match kind {
            CountdownKind::Resume { .. } => !self.policy.countdown.interruptible,
            CountdownKind::BudgetTimeout | CountdownKind::AutoResume | CountdownKind::Orphan => {
                pause.charged.is_some_and(|seat| issuer.seat == Some(seat))
            }
        };
        locked.then_some(PauseRefusal::CountdownLocked)
    }

    /// Whether `issuer` may resume the current pause (spec 124 § 5); `None` it may.
    fn may_resume_issuer(&self, issuer: &IssuedCtl) -> Option<PauseRefusal> {
        let PausePhase::Paused { pause } = &self.phase else {
            return None;
        };
        let rights = &self.policy.resume;
        let pauser_seat = pause.charged;
        let allowed = (issuer.host && rights.host)
            || (self.is_admin(issuer) && rights.admins)
            || issuer.seat.is_some_and(|seat| {
                (Some(seat) == pauser_seat && rights.pauser)
                    || (self.roles.host == Some(seat) && rights.host)
                    || (rights.admins && self.roles.admins.contains(&seat))
                    || (rights.holders && self.holds_right(seat))
                    || rights
                        .anyone_after_ticks
                        .is_some_and(|after| pause.paused_ticks >= after)
            });
        if allowed {
            return None;
        }
        let ticks_left = rights
            .anyone_after_ticks
            .map(|after| after.saturating_sub(pause.paused_ticks))
            .unwrap_or(0);
        Some(PauseRefusal::ResumeDenied {
            by: pause.by_name.clone(),
            ticks_left,
        })
    }

    /// The seats a request goes to (spec 124 § 5.2), capped at [`MAX_RECIPIENTS`] in seat order.
    fn recipients(&self, to: RequestTo, resume: bool) -> Vec<u16> {
        let mut seats: Vec<u16> = self
            .connected
            .iter()
            .copied()
            .filter(|seat| match to {
                RequestTo::Holders => {
                    if resume {
                        self.may_resume_issuer(&IssuedCtl::seat(*seat, 0, PauseCtl::Resume))
                            .is_none()
                    } else {
                        self.holds_right(*seat)
                    }
                }
                RequestTo::Host => self.roles.host == Some(*seat),
                RequestTo::Admins => self.roles.admins.contains(seat),
            })
            .collect();
        seats.truncate(MAX_RECIPIENTS);
        seats
    }

    fn cooldown_until(&self, seat: u16) -> Option<u64> {
        self.request_cooldowns
            .iter()
            .find(|(s, _)| *s == seat)
            .map(|(_, until)| *until)
    }

    fn set_cooldown(&mut self, seat: u16, until_ctl: u64) {
        match self.request_cooldowns.binary_search_by_key(&seat, |(s, _)| *s) {
            Ok(at) => self.request_cooldowns[at].1 = until_ctl,
            Err(at) => self.request_cooldowns.insert(at, (seat, until_ctl)),
        }
    }

    /// Charge the rate-limit token bucket (spec 124 § 13); a drop is counted, never a state change.
    fn rate_charge(&mut self, issuer: &IssuedCtl) -> Option<PauseRefusal> {
        if self.policy.abuse.ctl_per_s == 0 {
            return None;
        }
        if matches!(
            issuer.ctl,
            PauseCtl::SetRoles(_) | PauseCtl::SetAdmins(_) | PauseCtl::Load(_)
        ) {
            return None;
        }
        let index = match self.rate.iter().position(|bucket| bucket.seat == issuer.seat) {
            Some(at) => at,
            None => {
                self.rate.push(RateBucket {
                    seat: issuer.seat,
                    tokens: u32::from(self.policy.abuse.ctl_burst),
                    carry: 0,
                    dropped: 0,
                });
                self.rate.len() - 1
            }
        };
        let bucket = &mut self.rate[index];
        if bucket.tokens == 0 {
            bucket.dropped = bucket.dropped.saturating_add(1);
            return Some(PauseRefusal::RateLimited);
        }
        bucket.tokens -= 1;
        None
    }

    /// Refill every bucket by one control tick's share of its rate: deterministic integer
    /// arithmetic (a token per `tick_hz / ctl_per_s` ticks, carried fractionally).
    fn rate_refill(&mut self) {
        let hz = self.policy.tick_hz.max(1);
        let per_s = u32::from(self.policy.abuse.ctl_per_s);
        let burst = u32::from(self.policy.abuse.ctl_burst);
        for bucket in &mut self.rate {
            if per_s == 0 || hz == 0 {
                bucket.tokens = burst;
                continue;
            }
            bucket.tokens = bucket.tokens.min(burst);
            bucket.carry = bucket.carry.saturating_add(per_s);
            let whole = bucket.carry / hz;
            bucket.carry -= whole * hz;
            bucket.tokens = bucket.tokens.saturating_add(whole).min(burst);
        }
    }

    /// Apply one control input at `ctl_tick` (spec 124 § 6.2). A refusal changes nothing and is
    /// returned; inside [`PauseLedger::step`] refusals become `PauseEvent::Refused` instead.
    ///
    /// The rate limit runs first; `SetRoles`, `SetAdmins` and `Load` are host-only.
    ///
    /// # Errors
    ///
    /// The refusal, with its code.
    pub fn apply(&mut self, ctl_tick: u64, issued: &IssuedCtl) -> Result<(), PauseRefusal> {
        if let Some(refusal) = self.rate_charge(issued) {
            return Err(refusal);
        }
        self.ctl_tick = ctl_tick;
        match issued.ctl.clone() {
            PauseCtl::Pause { name } => self.apply_pause(ctl_tick, issued, &name),
            PauseCtl::Request => {
                if !self.policy.enabled {
                    return Err(PauseRefusal::PolicyOff);
                }
                if self.is_frozen() {
                    return Err(PauseRefusal::AlreadyPaused);
                }
                let TickWithoutRight::Request(routing) = self.policy.without_right.clone() else {
                    return Err(PauseRefusal::NoRight);
                };
                self.open_request(ctl_tick, issued, routing, false).map(|_| ())
            }
            PauseCtl::Answer { id, accept } => self.answer_request(ctl_tick, issued, id, accept),
            PauseCtl::Vote { yes } => self.cast_vote(yes, issued),
            PauseCtl::Resume => self.apply_resume(ctl_tick, issued),
            PauseCtl::CancelRequest { id } => {
                let from = issued.seat.ok_or(PauseRefusal::RequestUnknown)?;
                let at = self
                    .requests
                    .iter()
                    .position(|request| request.id == id && request.from == from);
                match at {
                    Some(at) => {
                        self.requests.remove(at);
                        Ok(())
                    }
                    None => Err(PauseRefusal::RequestUnknown),
                }
            }
            PauseCtl::SetRoles(roles) => {
                if !issued.host {
                    return Err(PauseRefusal::NoRight);
                }
                self.roles = roles.capped();
                Ok(())
            }
            PauseCtl::SetAdmins(admins) => {
                if !issued.host {
                    return Err(PauseRefusal::NoRight);
                }
                self.roles.admins = admins.into_iter().collect();
                Ok(())
            }
            PauseCtl::Load(saved) => {
                if !issued.host {
                    return Err(PauseRefusal::NoRight);
                }
                self.load(ctl_tick, &saved);
                Ok(())
            }
        }
    }

    fn apply_pause(&mut self, ctl_tick: u64, issued: &IssuedCtl, name: &str) -> Result<(), PauseRefusal> {
        if !self.policy.enabled {
            return Err(PauseRefusal::PolicyOff);
        }
        if self.connected.is_empty() {
            return Err(PauseRefusal::NoPlayers);
        }
        if let Some(refusal) = self.pause_locked(issued) {
            return Err(refusal);
        }
        if let PausePhase::Paused { .. } = &self.phase {
            return Err(PauseRefusal::AlreadyPaused);
        }
        if let PausePhase::Running { since_ctl } = &self.phase {
            let ran = ctl_tick.saturating_sub(*since_ctl);
            let min = self.policy.abuse.min_running_ticks;
            if ran < min {
                return Err(PauseRefusal::TooSoon {
                    ticks_left: min - ran,
                });
            }
        }
        // The host always holds the right (the authority can pause); a seat only through the
        // policy's rights (spec 124 § 5.1).
        let holds = issued.host || issued.seat.is_some_and(|seat| self.holds_right(seat));
        if !holds {
            return match self.policy.without_right.clone() {
                TickWithoutRight::Refuse => Err(PauseRefusal::NoRight),
                TickWithoutRight::Request(routing) => {
                    self.open_request(ctl_tick, issued, routing, false).map(|_| ())
                }
                TickWithoutRight::Vote(rule) => self.open_vote(ctl_tick, issued, &rule).map(|_| ()),
            };
        }
        let charged = issued.seat.or_else(|| self.host_seat());
        if let Some(refusal) = self.budget_refusal(charged) {
            return Err(refusal);
        }
        let kind = if charged.is_some() {
            PauseKind::Direct
        } else {
            PauseKind::Admin
        };
        self.start_pause(ctl_tick, kind, charged, name);
        Ok(())
    }

    /// Open a request (pause or resume; spec 124 § 5.2).
    fn open_request(
        &mut self,
        ctl_tick: u64,
        issued: &IssuedCtl,
        routing: TickRequestRouting,
        resume: bool,
    ) -> Result<u32, PauseRefusal> {
        let from = issued.seat.ok_or(PauseRefusal::NoRight)?;
        if self.requests.iter().any(|request| request.from == from) {
            return Err(PauseRefusal::RequestOpen);
        }
        if let Some(until) = self.cooldown_until(from)
            && ctl_tick < until
        {
            return Err(PauseRefusal::RequestCooldown { until_ctl: until });
        }
        if self.requests.len() >= usize::from(self.policy.abuse.max_open_requests)
            || self.requests.len() >= MAX_OPEN_REQUESTS
        {
            return Err(PauseRefusal::RequestsFull);
        }
        let mut recipients = self.recipients(routing.to, resume);
        if resume {
            // A resume request goes to the seats that may resume this pause; the requester is not
            // one of them (it just asked).
            recipients.retain(|seat| *seat != from);
        }
        if recipients.is_empty() {
            return Err(PauseRefusal::NoRecipient);
        }
        let id = self.next_request_id;
        self.next_request_id = self.next_request_id.saturating_add(1);
        let expires_ctl = ctl_tick.saturating_add(routing.expires_after_ticks);
        self.push_event(PauseEvent::Requested {
            id,
            from,
            recipients: recipients.clone(),
            resume,
        });
        self.requests.push(PauseRequest {
            id,
            from,
            resume,
            at_ctl: ctl_tick,
            expires_ctl,
            recipients,
        });
        Ok(id)
    }

    /// Answer a request (spec 124 § 5.2): the first accept pauses (or resumes); a decline removes
    /// the decliner, and the last decline ends the request with a cooldown.
    fn answer_request(
        &mut self,
        ctl_tick: u64,
        issued: &IssuedCtl,
        id: u32,
        accept: bool,
    ) -> Result<(), PauseRefusal> {
        let seat = issued.seat.ok_or(PauseRefusal::NotRecipient)?;
        let at = self
            .requests
            .iter()
            .position(|request| request.id == id)
            .ok_or(PauseRefusal::RequestUnknown)?;
        if !self.requests[at].recipients.contains(&seat) {
            return Err(PauseRefusal::NotRecipient);
        }
        let request = self.requests[at].clone();
        self.push_event(PauseEvent::RequestAnswered { id, by: seat, accept });
        if !accept {
            self.requests[at].recipients.retain(|kept| *kept != seat);
            if self.requests[at].recipients.is_empty() {
                self.requests.remove(at);
                self.push_event(PauseEvent::RequestDeclined {
                    id,
                    from: request.from,
                });
                let until = ctl_tick.saturating_add(self.policy.abuse.request_cooldown_ticks);
                self.set_cooldown(request.from, until);
            }
            return Ok(());
        }
        if request.resume {
            // An accepted resume request starts the resume countdown (spec 124 § 5.2).
            self.requests.remove(at);
            self.start_countdown(CountdownKind::Resume { by: Some(seat) });
            return Ok(());
        }
        let charge = match &self.policy.without_right {
            TickWithoutRight::Request(routing) => routing.charge,
            _ => ChargeTo::Approver,
        };
        let charged = match charge {
            ChargeTo::Approver => Some(seat),
            ChargeTo::Requester => Some(request.from),
        };
        if let Some(refusal) = self.budget_refusal(charged) {
            // The charged seat is out of budget; the request stays open for another recipient.
            return Err(refusal);
        }
        self.requests.remove(at);
        let named = charged.unwrap_or(request.from);
        let name = format!("seat {named}");
        self.start_pause(
            ctl_tick,
            PauseKind::Granted {
                requester: request.from,
                approver: seat,
            },
            charged,
            &name,
        );
        Ok(())
    }

    /// Open a vote (spec 124 § 5.2): the initiator's press is the first yes.
    fn open_vote(
        &mut self,
        ctl_tick: u64,
        issued: &IssuedCtl,
        rule: &TickVoteRule,
    ) -> Result<(), PauseRefusal> {
        let initiator = issued.seat.ok_or(PauseRefusal::NoRight)?;
        if self.vote.is_some() {
            return Err(PauseRefusal::VoteCast);
        }
        if self.vote_cooldown_until.is_some_and(|until| ctl_tick < until) {
            return Err(PauseRefusal::VoteNone);
        }
        self.vote = Some(PauseVote {
            initiator,
            at_ctl: ctl_tick,
            closes_ctl: ctl_tick.saturating_add(rule.window_ticks),
            yes: vec![initiator],
            no: Vec::new(),
        });
        self.push_event(PauseEvent::VoteOpened { initiator });
        Ok(())
    }

    /// Cast a ballot (spec 124 § 5.2).
    fn cast_vote(&mut self, yes: bool, issued: &IssuedCtl) -> Result<(), PauseRefusal> {
        let seat = issued.seat.ok_or(PauseRefusal::VoteNone)?;
        let Some(vote) = &mut self.vote else {
            return Err(PauseRefusal::VoteNone);
        };
        if vote.yes.contains(&seat) || vote.no.contains(&seat) {
            return Err(PauseRefusal::VoteCast);
        }
        if yes {
            vote.yes.push(seat);
            vote.yes.sort_unstable();
        } else {
            vote.no.push(seat);
            vote.no.sort_unstable();
        }
        self.push_event(PauseEvent::VoteCast { seat, yes });
        Ok(())
    }

    /// Check the open vote against its rule (spec 124 § 5.2): `Some(true)` it passed, `Some(false)`
    /// it can no longer pass, `None` it is still open.
    fn vote_state(&self) -> Option<bool> {
        let vote = self.vote.as_ref()?;
        let connected = self.connected.len() as u64;
        let yes = vote.yes.len() as u64;
        let cast = yes + vote.no.len() as u64;
        let abstain = connected.saturating_sub(cast);
        let needed = match &self.policy.without_right {
            TickWithoutRight::Vote(rule) => rule.needed,
            _ => return None,
        };
        match needed {
            VoteNeeded::Majority => {
                if yes * 2 > connected {
                    Some(true)
                } else if (yes + abstain) * 2 <= connected {
                    Some(false)
                } else {
                    None
                }
            }
            VoteNeeded::All => {
                if connected > 0 && yes == connected {
                    Some(true)
                } else if !vote.no.is_empty() {
                    Some(false)
                } else {
                    None
                }
            }
            VoteNeeded::AtLeast(n) => {
                let n = u64::from(n);
                if yes >= n {
                    Some(true)
                } else if yes + abstain < n {
                    Some(false)
                } else {
                    None
                }
            }
        }
    }

    /// Resume now (spec 124 § 6.2), or open a resume request / vote when the policy routes presses
    /// without the right that way.
    fn apply_resume(&mut self, ctl_tick: u64, issued: &IssuedCtl) -> Result<(), PauseRefusal> {
        match &self.phase {
            PausePhase::Running { .. } => return Err(PauseRefusal::NotPaused),
            PausePhase::Countdown { .. } => return Err(PauseRefusal::CountdownRunning),
            PausePhase::Paused { .. } => {}
        }
        match self.may_resume_issuer(issued) {
            None => {
                self.start_countdown(CountdownKind::Resume { by: issued.seat });
                Ok(())
            }
            Some(refusal) => match self.policy.resume.without_right.clone() {
                TickWithoutRight::Refuse => Err(refusal),
                TickWithoutRight::Request(routing) => {
                    self.open_request(ctl_tick, issued, routing, true).map(|_| ())
                }
                TickWithoutRight::Vote(rule) => self.open_vote(ctl_tick, issued, &rule).map(|_| ()),
            },
        }
    }

    /// End any pause or countdown at once (a launch clears the ready gate's pause, spec 124 § 8.4).
    /// Returns whether the ledger was frozen.
    pub fn force_running(&mut self) -> bool {
        let was_frozen = self.is_frozen();
        if was_frozen {
            let pause = self.active_pause().cloned();
            self.phase = PausePhase::Running {
                since_ctl: self.ctl_tick,
            };
            self.orphan_since = None;
            if let Some(pause) = pause {
                self.push_event(PauseEvent::Resumed {
                    at_world_tick: pause.at_world_tick,
                    next_world_tick: pause.at_world_tick.saturating_add(1),
                });
            }
        }
        was_frozen
    }

    /// Load a saved pause state (spec 124 § 11.3): the budget rows and identities come back, the
    /// control clock continues from the save, and the phase follows `on_load`.
    fn load(&mut self, ctl_tick: u64, saved: &PauseSave) {
        let mut rows = saved.rows.clone();
        rows.truncate(MAX_BUDGET_ROWS);
        rows.sort_by_key(|row| row.seat);
        rows.dedup_by_key(|row| row.seat);
        self.rows = rows;
        let mut identities = saved.identities.clone();
        identities.truncate(MAX_IDENTITY_ROWS);
        self.identities = identities;
        self.ctl_tick = saved.ctl_tick.max(ctl_tick);
        self.requests.clear();
        self.vote = None;
        self.request_cooldowns.clear();
        self.vote_cooldown_until = None;
        let id = self.next_pause_id;
        self.next_pause_id = self.next_pause_id.saturating_add(1);
        match self.policy.on_load {
            LoadedStart::Running => {
                self.phase = PausePhase::Running {
                    since_ctl: self.ctl_tick,
                };
            }
            LoadedStart::Paused => {
                self.push_event(PauseEvent::Paused {
                    id,
                    kind: PauseKind::Loaded,
                    charged: None,
                    by_name: String::new(),
                    at_world_tick: self.world_tick,
                });
                self.phase = PausePhase::Paused {
                    pause: ActivePause {
                        id,
                        kind: PauseKind::Loaded,
                        charged: None,
                        by_name: String::new(),
                        at_world_tick: self.world_tick,
                        since_ctl: self.ctl_tick,
                        paused_ticks: 0,
                    },
                };
            }
            LoadedStart::Countdown => {
                self.phase = PausePhase::Countdown {
                    pause: ActivePause {
                        id,
                        kind: PauseKind::Loaded,
                        charged: None,
                        by_name: String::new(),
                        at_world_tick: self.world_tick,
                        since_ctl: self.ctl_tick,
                        paused_ticks: 0,
                    },
                    kind: CountdownKind::Resume { by: None },
                    ends_ctl: self.ctl_tick.saturating_add(self.policy.countdown.resume_ticks),
                };
            }
        }
        self.orphan_since = None;
    }

    /// Step one control tick (spec 124 § 6.2): the tick's inputs in `(seat, kind, sequence)` order
    /// (refusals become `PauseEvent::Refused`), then charge the active pause, the budget time-out,
    /// the auto-resume timer, the orphan check, request and vote expiry, and the countdown's end.
    /// `world_running` is false on control ticks the world would not step anyway (between matches,
    /// a migration gap): those ticks charge nothing and run no pause timer (spec 124 § 5.3, § 8.5).
    pub fn step(&mut self, ctl_tick: u64, inputs: &mut [IssuedCtl], world_running: bool) -> LedgerStep {
        inputs.sort_by_key(IssuedCtl::sort_key);
        for issued in inputs.iter() {
            if let Err(refusal) = self.apply(ctl_tick, issued) {
                self.push_event(PauseEvent::Refused {
                    seat: issued.seat,
                    code: refusal.code(),
                });
            }
        }
        self.ctl_tick = ctl_tick;
        self.rate_refill();

        // Charge and the pause timers, only on a live match tick (spec 124 § 6.2). The tick a
        // pause starts on is charged; the countdown is not.
        if world_running {
            let charged = {
                // The pause's age, and the seat its ticks are charged to.
                let mut aged = None;
                if let PausePhase::Paused { pause } = &mut self.phase {
                    pause.paused_ticks = pause.paused_ticks.saturating_add(1);
                    aged = Some((pause.charged, pause.paused_ticks));
                }
                aged
            };
            let mut timeout = None;
            if let Some((Some(seat), _)) = charged
                && let Some(max) = self.policy.budget.max_total_ticks
                && !self.budget_exempt(seat)
            {
                let used = self
                    .row(seat)
                    .map_or(1, |row| row.paused_ticks.saturating_add(1))
                    .min(max);
                if let Some(row) = self.row_mut(seat) {
                    row.paused_ticks = used;
                } else if self.rows.len() < MAX_BUDGET_ROWS {
                    self.set_row(BudgetRow {
                        seat,
                        pauses: 0,
                        paused_ticks: used,
                        occupant: None,
                    });
                }
                if used >= max {
                    timeout = Some(seat);
                }
            }
            if let Some(seat) = timeout {
                self.push_event(PauseEvent::BudgetTimedOut {
                    seat,
                    paused_ticks: self.row(seat).map_or(0, |row| row.paused_ticks),
                });
                self.start_countdown(CountdownKind::BudgetTimeout);
            } else if let Some((_, age)) = charged
                && self
                    .policy
                    .auto_resume_after_ticks
                    .is_some_and(|after| age >= after)
            {
                self.push_event(PauseEvent::AutoResumed);
                self.start_countdown(CountdownKind::AutoResume);
            }

            // The orphan rule (spec 124 § 10.2): neither the pauser nor any seat allowed to resume
            // is connected.
            if matches!(self.phase, PausePhase::Paused { .. }) {
                if self.orphan_holds() {
                    if self.orphan_since.is_none() {
                        self.orphan_since = Some(ctl_tick);
                    }
                    if let Some(since) = self.orphan_since
                        && ctl_tick.saturating_sub(since) >= self.policy.orphan_resume_after_ticks
                    {
                        self.push_event(PauseEvent::OrphanResumed);
                        self.start_countdown(CountdownKind::Orphan);
                    }
                } else {
                    self.orphan_since = None;
                }
            }
        }

        // Request expiry (spec 124 § 5.2), then the vote window and outcome.
        let cooldown = self.policy.abuse.request_cooldown_ticks;
        let mut expired = Vec::new();
        for request in &self.requests {
            if ctl_tick >= request.expires_ctl {
                expired.push((request.id, request.from));
            }
        }
        self.requests.retain(|request| ctl_tick < request.expires_ctl);
        for (id, from) in expired {
            self.push_event(PauseEvent::RequestExpired { id, from });
            self.set_cooldown(from, ctl_tick.saturating_add(cooldown));
        }
        // The vote: passed, failed (it can no longer pass, or its window closed), or still open.
        let mut vote_passed = None;
        let mut vote_failed = None;
        if let Some(vote) = &self.vote {
            if ctl_tick >= vote.closes_ctl {
                vote_failed = Some(vote.initiator);
            } else {
                match self.vote_state() {
                    Some(true) => vote_passed = Some(vote.initiator),
                    Some(false) => vote_failed = Some(vote.initiator),
                    None => {}
                }
            }
        }
        if let Some(initiator) = vote_passed {
            self.pass_vote(initiator);
        } else if let Some(initiator) = vote_failed {
            self.fail_vote(ctl_tick, initiator);
        }

        // The countdown's end (spec 124 § 6.2): the world steps `at_world_tick + 1` next.
        if let PausePhase::Countdown { pause, ends_ctl, .. } = &self.phase
            && ctl_tick >= *ends_ctl
        {
            let at_world_tick = pause.at_world_tick;
            self.phase = PausePhase::Running { since_ctl: ctl_tick };
            self.push_event(PauseEvent::Resumed {
                at_world_tick,
                next_world_tick: at_world_tick.saturating_add(1),
            });
        }

        let running = matches!(self.phase, PausePhase::Running { .. });
        let countdown = match &self.phase {
            PausePhase::Countdown { kind, .. } => Some(*kind),
            _ => None,
        };
        LedgerStep {
            ctl_tick,
            world_steps: running,
            frozen: !running,
            countdown,
        }
    }

    /// True when neither the pauser nor any seat allowed to resume is connected (spec 124 § 10.2).
    fn orphan_holds(&self) -> bool {
        let PausePhase::Paused { pause } = &self.phase else {
            return false;
        };
        if let Some(seat) = pause.charged
            && self.connected.contains(&seat)
        {
            return false;
        }
        let rights = &self.policy.resume;
        !self.connected.iter().any(|seat| {
            (self.roles.host == Some(*seat) && rights.host)
                || (rights.admins && self.roles.admins.contains(seat))
                || (rights.holders && self.holds_right(*seat))
        })
    }

    fn pass_vote(&mut self, initiator: u16) {
        self.vote = None;
        self.push_event(PauseEvent::VotePassed { initiator });
        let charged = Some(initiator);
        if let Some(refusal) = self.budget_refusal(charged) {
            // The initiator has no budget left: the vote passed for nothing.
            self.push_event(PauseEvent::Refused {
                seat: Some(initiator),
                code: refusal.code(),
            });
            return;
        }
        let name = format!("seat {initiator}");
        self.start_pause(self.ctl_tick, PauseKind::Voted { initiator }, charged, &name);
    }

    fn fail_vote(&mut self, ctl_tick: u64, initiator: u16) {
        self.vote = None;
        self.vote_cooldown_until = Some(ctl_tick.saturating_add(self.policy.abuse.vote_cooldown_ticks));
        self.push_event(PauseEvent::VoteFailed { initiator });
    }

    /// A 64-bit hash of the whole ledger state (spec 124 § 6.3), written the way `crate::proof`
    /// hashes a `MatchFlow`: fold it into the lockstep desync vote (spec 124 § 8.3).
    #[must_use]
    pub fn digest(&self) -> u64 {
        let mut h = StateHasher::new();
        h.u64("ctl_tick", self.ctl_tick);
        h.u64("world_tick", self.world_tick);
        match &self.phase {
            PausePhase::Running { since_ctl } => {
                h.u32("phase", 0);
                h.u64("since_ctl", *since_ctl);
            }
            PausePhase::Paused { pause } => {
                h.u32("phase", 1);
                hash_pause(&mut h, pause);
            }
            PausePhase::Countdown {
                pause,
                kind,
                ends_ctl,
            } => {
                h.u32("phase", 2);
                hash_pause(&mut h, pause);
                match kind {
                    CountdownKind::Resume { by } => {
                        h.u32("countdown_kind", 0);
                        match by {
                            Some(seat) => {
                                h.bool("by", true);
                                h.u32("by", u32::from(*seat));
                            }
                            None => h.bool("by", false),
                        }
                    }
                    CountdownKind::BudgetTimeout => h.u32("countdown_kind", 1),
                    CountdownKind::AutoResume => h.u32("countdown_kind", 2),
                    CountdownKind::Orphan => h.u32("countdown_kind", 3),
                }
                h.u64("ends_ctl", *ends_ctl);
            }
        }
        h.u32("next_pause_id", self.next_pause_id);
        h.u32("next_request_id", self.next_request_id);
        h.u32("rows", len32(self.rows.len()));
        for (index, row) in self.rows.iter().enumerate() {
            h.item("row", index32(index));
            h.u32("seat", u32::from(row.seat));
            h.u32("pauses", u32::from(row.pauses));
            h.u64("paused_ticks", row.paused_ticks);
            match row.occupant {
                Some(identity) => {
                    h.bool("occupant", true);
                    hash_identity(&mut h, &identity);
                }
                None => h.bool("occupant", false),
            }
        }
        h.u32("identities", len32(self.identities.len()));
        for (index, (identity, row)) in self.identities.iter().enumerate() {
            h.item("identity", index32(index));
            hash_identity(&mut h, identity);
            h.u32("seat", u32::from(row.seat));
            h.u32("pauses", u32::from(row.pauses));
            h.u64("paused_ticks", row.paused_ticks);
        }
        h.u32("requests", len32(self.requests.len()));
        for (index, request) in self.requests.iter().enumerate() {
            h.item("request", index32(index));
            h.u32("id", request.id);
            h.u32("from", u32::from(request.from));
            h.bool("resume", request.resume);
            h.u64("at_ctl", request.at_ctl);
            h.u64("expires_ctl", request.expires_ctl);
            h.u32("recipients", len32(request.recipients.len()));
            for (seat_index, seat) in request.recipients.iter().enumerate() {
                h.item("recipient", index32(seat_index));
                h.u32("seat", u32::from(*seat));
            }
        }
        match &self.vote {
            Some(vote) => {
                h.bool("vote", true);
                h.u32("initiator", u32::from(vote.initiator));
                h.u64("at_ctl", vote.at_ctl);
                h.u64("closes_ctl", vote.closes_ctl);
                h.u32("yes", len32(vote.yes.len()));
                for (index, seat) in vote.yes.iter().enumerate() {
                    h.item("yes", index32(index));
                    h.u32("seat", u32::from(*seat));
                }
                h.u32("no", len32(vote.no.len()));
                for (index, seat) in vote.no.iter().enumerate() {
                    h.item("no", index32(index));
                    h.u32("seat", u32::from(*seat));
                }
            }
            None => h.bool("vote", false),
        }
        h.u32("cooldowns", len32(self.request_cooldowns.len()));
        for (index, (seat, until)) in self.request_cooldowns.iter().enumerate() {
            h.item("cooldown", index32(index));
            h.u32("seat", u32::from(*seat));
            h.u64("until", *until);
        }
        match self.vote_cooldown_until {
            Some(until) => {
                h.bool("vote_cooldown", true);
                h.u64("vote_cooldown", until);
            }
            None => h.bool("vote_cooldown", false),
        }
        h.u32("rate", len32(self.rate.len()));
        for (index, bucket) in self.rate.iter().enumerate() {
            h.item("bucket", index32(index));
            match bucket.seat {
                Some(seat) => {
                    h.bool("seat", true);
                    h.u32("seat", u32::from(seat));
                }
                None => h.bool("seat", false),
            }
            h.u32("tokens", bucket.tokens);
            h.u32("carry", bucket.carry);
            h.u64("dropped", bucket.dropped);
        }
        h.u32("connected", len32(self.connected.len()));
        for (index, seat) in self.connected.iter().enumerate() {
            h.item("connected", index32(index));
            h.u32("seat", u32::from(*seat));
        }
        match self.roles.host {
            Some(seat) => {
                h.bool("roles_host", true);
                h.u32("roles_host", u32::from(seat));
            }
            None => h.bool("roles_host", false),
        }
        h.u32("roles_admins", len32(self.roles.admins.len()));
        for (index, seat) in self.roles.admins.iter().enumerate() {
            h.item("roles_admin", index32(index));
            h.u32("seat", u32::from(*seat));
        }
        h.u32("roles", len32(self.roles.roles.len()));
        for (index, (seat, names)) in self.roles.roles.iter().enumerate() {
            h.item("role_seat", index32(index));
            h.u32("seat", u32::from(*seat));
            h.u32("names", len32(names.len()));
            for (name_index, name) in names.iter().enumerate() {
                h.item("role_name", index32(name_index));
                hash_text(&mut h, name.as_bytes());
            }
        }
        match self.orphan_since {
            Some(since) => {
                h.bool("orphan_since", true);
                h.u64("orphan_since", since);
            }
            None => h.bool("orphan_since", false),
        }
        h.u64("events_dropped", self.events_dropped);
        h.finish()
    }
}

fn hash_pause(h: &mut StateHasher, pause: &ActivePause) {
    h.u32("id", pause.id);
    match &pause.kind {
        PauseKind::Direct => h.u32("kind", 0),
        PauseKind::Granted { requester, approver } => {
            h.u32("kind", 1);
            h.u32("requester", u32::from(*requester));
            h.u32("approver", u32::from(*approver));
        }
        PauseKind::Voted { initiator } => {
            h.u32("kind", 2);
            h.u32("initiator", u32::from(*initiator));
        }
        PauseKind::Admin => h.u32("kind", 3),
        PauseKind::Loaded => h.u32("kind", 4),
        PauseKind::Engine => h.u32("kind", 5),
    }
    match pause.charged {
        Some(seat) => {
            h.bool("charged", true);
            h.u32("charged", u32::from(seat));
        }
        None => h.bool("charged", false),
    }
    hash_text(h, pause.by_name.as_bytes());
    h.u64("at_world_tick", pause.at_world_tick);
    h.u64("since_ctl", pause.since_ctl);
    h.u64("paused_ticks", pause.paused_ticks);
}

fn hash_identity(h: &mut StateHasher, identity: &PauseIdentity) {
    for chunk in identity.0.chunks(8) {
        let mut block = [0u8; 8];
        block[..chunk.len()].copy_from_slice(chunk);
        h.u64("identity", u64::from_le_bytes(block));
    }
}

fn hash_text(h: &mut StateHasher, bytes: &[u8]) {
    h.u32("len", len32(bytes.len()));
    for chunk in bytes.chunks(8) {
        let mut block = [0u8; 8];
        block[..chunk.len()].copy_from_slice(chunk);
        h.u64("text", u64::from_le_bytes(block));
    }
}

fn len32(len: usize) -> u32 {
    u32::try_from(len).unwrap_or(u32::MAX)
}

fn index32(index: usize) -> u32 {
    u32::try_from(index).unwrap_or(u32::MAX)
}

/// The saved pause state of a match (spec 124 § 11.2): the budget rows by seat, the rows parked
/// under identities, the control tick, and the policy the save was taken under. Open requests and
/// votes are not saved. Section kind 7 of match-save v1; the body is owned by this module.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PauseSave {
    /// The hash of the policy the save was taken under.
    pub policy_hash: u64,
    /// The policy's source (`PausePolicySource` as its number).
    pub policy_source: u8,
    /// The control tick the save was taken on.
    pub ctl_tick: u64,
    /// Every seat's budget row, in seat order.
    pub rows: Vec<BudgetRow>,
    /// Rows parked under the identities of players who left.
    pub identities: Vec<(PauseIdentity, BudgetRow)>,
}

impl PauseSave {
    /// The section's body version.
    pub const SECTION_VERSION: u8 = 1;

    /// The bytes of this save: a fixed little-endian encoding (caps checked before allocation by
    /// [`PauseSave::from_section_bytes`]). Never panics.
    #[must_use]
    pub fn to_section_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(22 + self.rows.len() * 13 + self.identities.len() * 45);
        out.push(Self::SECTION_VERSION);
        out.extend_from_slice(&self.policy_hash.to_le_bytes());
        out.push(self.policy_source);
        out.extend_from_slice(&self.ctl_tick.to_le_bytes());
        out.extend_from_slice(&(self.rows.len() as u32).to_le_bytes());
        for row in &self.rows {
            push_row(&mut out, row);
        }
        out.extend_from_slice(&(self.identities.len() as u32).to_le_bytes());
        for (identity, row) in &self.identities {
            out.extend_from_slice(&identity.0);
            push_row(&mut out, row);
        }
        out
    }

    /// Read a save [`PauseSave::to_section_bytes`] wrote. Caps are checked before anything is
    /// allocated; truncated or over-long input is an error, never a panic.
    ///
    /// # Errors
    ///
    /// A message naming what is wrong.
    pub fn from_section_bytes(bytes: &[u8]) -> Result<Self, String> {
        let mut at = 0;
        if bytes.first() != Some(&Self::SECTION_VERSION) {
            return Err(format!(
                "pause section version {:?} (this build reads {})",
                bytes.first(),
                Self::SECTION_VERSION
            ));
        }
        at += 1;
        let policy_hash = read_u64(bytes, &mut at)?;
        let policy_source = *bytes
            .get(at)
            .ok_or_else(|| "pause section truncated at policy source".to_owned())?;
        at += 1;
        let ctl_tick = read_u64(bytes, &mut at)?;
        let rows_len = read_u32(bytes, &mut at)? as usize;
        if rows_len > MAX_BUDGET_ROWS {
            return Err(format!(
                "pause section holds {rows_len} rows (at most {MAX_BUDGET_ROWS})"
            ));
        }
        let mut rows = Vec::with_capacity(rows_len);
        for _ in 0..rows_len {
            rows.push(read_row(bytes, &mut at)?);
        }
        let ids_len = read_u32(bytes, &mut at)? as usize;
        if ids_len > MAX_IDENTITY_ROWS {
            return Err(format!(
                "pause section holds {ids_len} identity rows (at most {MAX_IDENTITY_ROWS})"
            ));
        }
        let mut identities = Vec::with_capacity(ids_len);
        for _ in 0..ids_len {
            let identity = read_identity(bytes, &mut at)?;
            identities.push((identity, read_row(bytes, &mut at)?));
        }
        if at != bytes.len() {
            return Err(format!("pause section holds {} trailing bytes", bytes.len() - at));
        }
        Ok(Self {
            policy_hash,
            policy_source,
            ctl_tick,
            rows,
            identities,
        })
    }

    /// The save of a ledger's budget state (spec 124 § 11.1: every save records every seat's
    /// budget). `policy_hash` is the hash of the policy in force.
    #[must_use]
    pub fn from_ledger(ledger: &PauseLedger, policy_hash: u64, policy_source: PausePolicySource) -> Self {
        Self {
            policy_hash,
            policy_source: policy_source as u8,
            ctl_tick: ledger.ctl_tick,
            rows: ledger.rows.clone(),
            identities: ledger.identities.clone(),
        }
    }
}

fn push_row(out: &mut Vec<u8>, row: &BudgetRow) {
    out.extend_from_slice(&row.seat.to_le_bytes());
    out.extend_from_slice(&row.pauses.to_le_bytes());
    out.extend_from_slice(&row.paused_ticks.to_le_bytes());
    out.push(u8::from(row.occupant.is_some()));
    if let Some(identity) = row.occupant {
        out.extend_from_slice(&identity.0);
    }
}

fn read_u64(bytes: &[u8], at: &mut usize) -> Result<u64, String> {
    let end = *at + 8;
    if end > bytes.len() {
        return Err(format!("pause section truncated at {}", *at));
    }
    let value = u64::from_le_bytes(
        bytes[*at..end]
            .try_into()
            .map_err(|_| "pause section".to_owned())?,
    );
    *at = end;
    Ok(value)
}

fn read_u32(bytes: &[u8], at: &mut usize) -> Result<u32, String> {
    let end = *at + 4;
    if end > bytes.len() {
        return Err(format!("pause section truncated at {}", *at));
    }
    let value = u32::from_le_bytes(
        bytes[*at..end]
            .try_into()
            .map_err(|_| "pause section".to_owned())?,
    );
    *at = end;
    Ok(value)
}

fn read_row(bytes: &[u8], at: &mut usize) -> Result<BudgetRow, String> {
    let seat = u16::from_le_bytes(
        read_fixed(bytes, at, 2)?
            .try_into()
            .map_err(|_| "seat".to_owned())?,
    );
    let pauses = u16::from_le_bytes(
        read_fixed(bytes, at, 2)?
            .try_into()
            .map_err(|_| "pauses".to_owned())?,
    );
    let paused_ticks = u64::from_le_bytes(
        read_fixed(bytes, at, 8)?
            .try_into()
            .map_err(|_| "ticks".to_owned())?,
    );
    let occupant = match read_fixed(bytes, at, 1)?.first() {
        Some(1) => Some(read_identity(bytes, at)?),
        _ => None,
    };
    Ok(BudgetRow {
        seat,
        pauses,
        paused_ticks,
        occupant,
    })
}

fn read_identity(bytes: &[u8], at: &mut usize) -> Result<PauseIdentity, String> {
    let slice = read_fixed(bytes, at, 32)?;
    let mut identity = [0u8; 32];
    identity.copy_from_slice(slice);
    Ok(PauseIdentity(identity))
}

fn read_fixed<'a>(bytes: &'a [u8], at: &mut usize, len: usize) -> Result<&'a [u8], String> {
    let end = *at + len;
    if end > bytes.len() {
        return Err(format!("pause section truncated at {}", *at));
    }
    let slice = &bytes[*at..end];
    *at = end;
    Ok(slice)
}

/// Where the policy in force came from (spec 124 § 5.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PausePolicySource {
    /// `NetPause::set_policy` (or a lockstep start record) before the match started.
    Code,
    /// The rule set's `.rules.ron` v2 `pause:` patch.
    Rules,
    /// The project manifest's `[game.pause_policy]` (with its mode patch).
    Manifest,
    /// The engine default for a networked session.
    Default,
}

impl PausePolicySource {
    /// The lowercase word the agent reports (`code`, `rules`, `manifest`, `default`).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Code => "code",
            Self::Rules => "rules",
            Self::Manifest => "manifest",
            Self::Default => "default",
        }
    }
}

/// The manifest's `[game.pause_policy]` (spec 124 § 5.5): a base patch over the engine default and
/// per-mode patches over the base. `<mode>` is the string the game passes to the session.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ManifestPausePolicy {
    /// The base patch.
    pub base: crate::ruleset::PausePatch,
    /// The per-mode patches.
    pub modes: BTreeMap<String, crate::ruleset::PausePatch>,
}

/// Resolve the policy in force for a session (spec 124 § 5.5), from the first source that has one:
/// code, the rule set's patch (applied over the manifest or the default), the manifest (its mode
/// patch over its base), the engine default. Pure: no IO, no clock.
#[must_use]
pub fn resolve_policy(
    code: Option<&PausePolicy>,
    rules: Option<&crate::ruleset::PausePatch>,
    manifest: Option<&ManifestPausePolicy>,
    mode: Option<&str>,
) -> (PausePolicy, PausePolicySource) {
    let manifest_policy = manifest.map(|table| {
        let mut policy = PausePolicy::network_default();
        table.base.apply_to(&mut policy);
        if let Some(mode_patch) = mode.and_then(|name| table.modes.get(name)) {
            mode_patch.apply_to(&mut policy);
        }
        policy
    });
    if let Some(policy) = code {
        return (policy.clone(), PausePolicySource::Code);
    }
    if let Some(patch) = rules {
        let mut policy = manifest_policy
            .clone()
            .unwrap_or_else(PausePolicy::network_default);
        patch.apply_to(&mut policy);
        return (policy, PausePolicySource::Rules);
    }
    if let Some(policy) = manifest_policy {
        return (policy, PausePolicySource::Manifest);
    }
    (PausePolicy::network_default(), PausePolicySource::Default)
}

/// A partner game's rules as a policy (spec 124 § 5.4): a test helper only, never an engine preset
/// named after a game. The engine ships no game-named presets; a game writes its own policy in
/// `Regia.toml` `[game.pause_policy]`, a `.rules.ron` v2 `pause:` patch, or code.
#[cfg(test)]
pub(crate) fn partner_example() -> PausePolicy {
    PausePolicy {
        budget: PauseBudget {
            max_pauses: Some(3),
            max_total_s: Some(600.0),
            exempt: Vec::new(),
            fresh_for_new_occupant: true,
        },
        rights: vec![PauseRight::Host, PauseRight::Role("commander".to_owned())],
        without_right: WithoutRight::Request(RequestRouting {
            to: RequestTo::Holders,
            expires_after_s: 15.0,
            charge: ChargeTo::Approver,
        }),
        resume: ResumeRights {
            without_right: WithoutRight::Request(RequestRouting {
                to: RequestTo::Holders,
                expires_after_s: 15.0,
                charge: ChargeTo::Approver,
            }),
            ..ResumeRights::default()
        },
        countdown: Countdowns::default(),
        ..PausePolicy::network_default()
    }
}

#[cfg(test)]
mod tests;
