// SPDX-License-Identifier: MPL-2.0
//! The multiplayer pause of a server-run world (spec 124 § 7, ADR-11572, building on ADR-10154).
//!
//! The sans-IO core (this module, no ECS):
//!
//! - [`PauseAuthority`]: the server's side. It owns the [`PauseLedger`], the control clock, the
//!   seat of every connection (the issuer of a control input is the connection's seat, never a
//!   field of the input, ADR-8332), the role table and the per-seat token buckets (inside the
//!   ledger). It turns the `Ctl` records it receives into ledger inputs, steps the ledger once per
//!   control tick, answers refusals to the issuer and sends the ledger's `State` to every client
//!   after every change.
//! - [`PauseMirror`]: a client's side. It keeps the newest `State` by its sequence, the policy and
//!   role summaries, the settle of the proxies (spec 124 § 7.4) and the countdown anchor: the
//!   local instant the server resumes, `r0 + C·dt − one_way` (spec 124 § 7.5).
//! - The record body codecs of the wire 7 pause frame (`crate::pause_wire`): [`PauseStateRecord`],
//!   [`PauseCtlRecord`], [`PauseRefusedRecord`], [`PausePolicyRecord`] and [`PauseRolesRecord`].
//!   Every decoder takes untrusted bytes: each count is checked against its cap before anything is
//!   allocated, and nothing panics (fuzz target `net.pause_frames`).
//!
//! The ECS half (feature `ecs`) is `NetPause`, the resource both ends keep, and the paused pump
//! (`net_pause_paused_pump`) that runs in place of the fixed step while the match is frozen.
//! Those two items exist only under the `ecs` feature, so they are named in plain code spans (a
//! cross-referenced link to them would not resolve in a `--no-default-features` rustdoc build).

use std::collections::BTreeMap;

/// The ledger, policy and control types the pause runs on (`regia_rules::pause`), re-exported so a
/// game reaches them through `regia_net` alone.
pub use regia_rules::pause as rules;

use regia_rules::pause::{
    ActivePause, BudgetRow, CountdownKind, IssuedCtl, MAX_BANNER_CHARS, MAX_BUDGET_ROWS, MAX_OPEN_REQUESTS,
    MAX_RECIPIENTS, MAX_ROLE_BYTES, MAX_ROLES_PER_SEAT, PauseCtl, PauseEvent, PauseKind, PauseLedger,
    PausePhase, PauseRefusal, PauseRequest, PauseRoles, PauseVote, PausedCommands, TickPolicy,
};

use crate::bits::{BitReader, BitWriter, DecodeError};
use crate::pause_wire::{PauseFrame, PauseRecord, PauseRecordKind};
use crate::session::PeerId;

/// How long a client waits for its proxies to reach the agreed tick before it holds the world's
/// pixels with the newest state it has, milliseconds (spec 124 § 7.4 `settle_limit_ms`).
pub const SETTLE_LIMIT_MS: u32 = 500;
/// Control steps the paused pump runs in one frame at most (spec 124 § 7.3).
pub const MAX_CONTROL_STEPS_PER_FRAME: u32 = 4;
/// The largest `Policy` mode name, bytes.
pub const MAX_MODE_BYTES: usize = 64;
/// The refusal codes of the net layer, beside [`PauseRefusal::CODES`] (spec 124 § 14).
pub const NET_REFUSAL_CODES: [&str; 5] = [
    "pause_policy_locked",
    "pause_policy_mismatch",
    "pause_migrating",
    "pause_inject_disabled",
    // A command sent while paused under `PausedCommands::Refuse` (spec 124 § 12).
    "paused",
];

/// `mode` cut to at most [`MAX_MODE_BYTES`] bytes on a character boundary: the name the authority
/// keeps, shows and sends are the same string (ADR-11890 item 6).
pub fn clip_mode(mode: &str) -> &str {
    if mode.len() <= MAX_MODE_BYTES {
        return mode;
    }
    let mut end = MAX_MODE_BYTES;
    while !mode.is_char_boundary(end) {
        end -= 1;
    }
    &mode[..end]
}

// ---- body codecs ---------------------------------------------------------------------------------

fn put_str(w: &mut BitWriter, s: &str) {
    w.write_varint(s.len() as u64);
    w.write_bytes(s.as_bytes());
}

fn get_str(r: &mut BitReader<'_>, max: usize) -> Result<String, DecodeError> {
    let len = r.read_len(max)?;
    if len.saturating_mul(8) > r.remaining_bits() {
        return Err(DecodeError::Invalid("string past the record"));
    }
    String::from_utf8(r.read_bytes(len)?).map_err(|_| DecodeError::Invalid("string not utf-8"))
}

fn get_u16(r: &mut BitReader<'_>) -> Result<u16, DecodeError> {
    u16::try_from(r.read_varint()?).map_err(|_| DecodeError::Invalid("seat"))
}

fn get_u32(r: &mut BitReader<'_>) -> Result<u32, DecodeError> {
    u32::try_from(r.read_varint()?).map_err(|_| DecodeError::Invalid("u32"))
}

fn put_opt_u16(w: &mut BitWriter, v: Option<u16>) {
    w.write_bool(v.is_some());
    if let Some(v) = v {
        w.write_varint(u64::from(v));
    }
}

fn get_opt_u16(r: &mut BitReader<'_>) -> Result<Option<u16>, DecodeError> {
    Ok(if r.read_bool()? { Some(get_u16(r)?) } else { None })
}

/// A count checked against its cap and against the bits left (every element takes at least one
/// bit), before any allocation.
fn get_count(r: &mut BitReader<'_>, max: usize) -> Result<usize, DecodeError> {
    let n = r.read_len(max)?;
    if n > r.remaining_bits() {
        return Err(DecodeError::Invalid("count past the record"));
    }
    Ok(n)
}

fn put_seats(w: &mut BitWriter, seats: &[u16]) {
    w.write_varint(seats.len() as u64);
    for s in seats {
        w.write_varint(u64::from(*s));
    }
}

fn get_seats(r: &mut BitReader<'_>, max: usize) -> Result<Vec<u16>, DecodeError> {
    let n = get_count(r, max)?;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        out.push(get_u16(r)?);
    }
    Ok(out)
}

fn finish_body(r: &BitReader<'_>) -> Result<(), DecodeError> {
    // A body is whole bytes; at most the padding of the last byte may follow.
    if r.remaining_bits() >= 8 {
        return Err(DecodeError::Invalid("trailing bytes after the pause record"));
    }
    Ok(())
}

fn put_pause(w: &mut BitWriter, p: &ActivePause) {
    w.write_varint(u64::from(p.id));
    match &p.kind {
        PauseKind::Direct => w.write_bits(0, 8),
        PauseKind::Granted { requester, approver } => {
            w.write_bits(1, 8);
            w.write_varint(u64::from(*requester));
            w.write_varint(u64::from(*approver));
        }
        PauseKind::Voted { initiator } => {
            w.write_bits(2, 8);
            w.write_varint(u64::from(*initiator));
        }
        PauseKind::Admin => w.write_bits(3, 8),
        PauseKind::Loaded => w.write_bits(4, 8),
        PauseKind::Engine => w.write_bits(5, 8),
    }
    put_opt_u16(w, p.charged);
    put_str(w, &p.by_name);
    w.write_varint(p.at_world_tick);
    w.write_varint(p.since_ctl);
    w.write_varint(p.paused_ticks);
}

fn get_pause(r: &mut BitReader<'_>) -> Result<ActivePause, DecodeError> {
    let id = get_u32(r)?;
    let kind = match r.read_bits(8)? {
        0 => PauseKind::Direct,
        1 => PauseKind::Granted {
            requester: get_u16(r)?,
            approver: get_u16(r)?,
        },
        2 => PauseKind::Voted {
            initiator: get_u16(r)?,
        },
        3 => PauseKind::Admin,
        4 => PauseKind::Loaded,
        5 => PauseKind::Engine,
        _ => return Err(DecodeError::Invalid("pause kind")),
    };
    let charged = get_opt_u16(r)?;
    // 24 characters of at most 4 bytes each.
    let by_name = get_str(r, MAX_BANNER_CHARS * 4)?;
    if by_name.chars().count() > MAX_BANNER_CHARS {
        return Err(DecodeError::Invalid("banner name"));
    }
    Ok(ActivePause {
        id,
        kind,
        charged,
        by_name,
        at_world_tick: r.read_varint()?,
        since_ctl: r.read_varint()?,
        paused_ticks: r.read_varint()?,
    })
}

fn put_countdown_kind(w: &mut BitWriter, k: CountdownKind) {
    match k {
        CountdownKind::Resume { by } => {
            w.write_bits(0, 8);
            put_opt_u16(w, by);
        }
        CountdownKind::BudgetTimeout => w.write_bits(1, 8),
        CountdownKind::AutoResume => w.write_bits(2, 8),
        CountdownKind::Orphan => w.write_bits(3, 8),
    }
}

fn get_countdown_kind(r: &mut BitReader<'_>) -> Result<CountdownKind, DecodeError> {
    Ok(match r.read_bits(8)? {
        0 => CountdownKind::Resume { by: get_opt_u16(r)? },
        1 => CountdownKind::BudgetTimeout,
        2 => CountdownKind::AutoResume,
        3 => CountdownKind::Orphan,
        _ => return Err(DecodeError::Invalid("countdown kind")),
    })
}

/// The `State` record (`0x01`, server to client, spec 124 § 17): the replicated view of the
/// ledger. A receiver keeps the newest by [`PauseStateRecord::seq`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PauseStateRecord {
    /// The authority's state sequence (one per change).
    pub seq: u64,
    /// The control tick the state is of.
    pub ctl_tick: u64,
    /// The last world tick the server stepped.
    pub world_tick: u64,
    /// The ledger's phase (the pause, the countdown and its end).
    pub phase: PausePhase,
    /// Budget rows, in seat order (at most 256; occupants are not sent).
    pub rows: Vec<BudgetRow>,
    /// Open requests, in id order (at most 8).
    pub requests: Vec<PauseRequest>,
    /// The open vote.
    pub vote: Option<PauseVote>,
    /// [`PauseLedger::digest`] of the state.
    pub digest: u64,
}

impl PauseStateRecord {
    /// The record of `ledger`'s state, numbered `seq`.
    pub fn of_ledger(ledger: &PauseLedger, seq: u64) -> Self {
        Self {
            seq,
            ctl_tick: ledger.ctl_tick,
            world_tick: ledger.world_tick,
            phase: ledger.phase.clone(),
            rows: ledger
                .rows
                .iter()
                .take(MAX_BUDGET_ROWS)
                .map(|r| BudgetRow { occupant: None, ..*r })
                .collect(),
            requests: ledger.requests.iter().take(MAX_OPEN_REQUESTS).cloned().collect(),
            vote: ledger.vote.clone(),
            digest: ledger.digest(),
        }
    }

    /// The agreed tick, while paused or counting down.
    pub fn at_world_tick(&self) -> Option<u64> {
        match &self.phase {
            PausePhase::Running { .. } => None,
            PausePhase::Paused { pause } | PausePhase::Countdown { pause, .. } => Some(pause.at_world_tick),
        }
    }

    /// The countdown's kind and the control ticks left, when one runs.
    pub fn countdown(&self) -> Option<(CountdownKind, u64)> {
        match &self.phase {
            PausePhase::Countdown { kind, ends_ctl, .. } => {
                Some((*kind, ends_ctl.saturating_sub(self.ctl_tick)))
            }
            _ => None,
        }
    }

    /// Whether the world is frozen in this state.
    pub fn frozen(&self) -> bool {
        !matches!(self.phase, PausePhase::Running { .. })
    }

    /// The body's bytes. Rows past 256, requests past 8, recipients past 16 and vote seats past 256
    /// are cut (the ledger never holds more).
    pub fn encode(&self) -> Vec<u8> {
        let mut w = BitWriter::new();
        w.write_varint(self.seq);
        w.write_varint(self.ctl_tick);
        w.write_varint(self.world_tick);
        w.write_bits(self.digest, 64);
        match &self.phase {
            PausePhase::Running { since_ctl } => {
                w.write_bits(0, 8);
                w.write_varint(*since_ctl);
            }
            PausePhase::Paused { pause } => {
                w.write_bits(1, 8);
                put_pause(&mut w, pause);
            }
            PausePhase::Countdown {
                pause,
                kind,
                ends_ctl,
            } => {
                w.write_bits(2, 8);
                put_pause(&mut w, pause);
                put_countdown_kind(&mut w, *kind);
                w.write_varint(*ends_ctl);
            }
        }
        let rows = &self.rows[..self.rows.len().min(MAX_BUDGET_ROWS)];
        w.write_varint(rows.len() as u64);
        for row in rows {
            w.write_varint(u64::from(row.seat));
            w.write_varint(u64::from(row.pauses));
            w.write_varint(row.paused_ticks);
        }
        let requests = &self.requests[..self.requests.len().min(MAX_OPEN_REQUESTS)];
        w.write_varint(requests.len() as u64);
        for q in requests {
            w.write_varint(u64::from(q.id));
            w.write_varint(u64::from(q.from));
            w.write_bool(q.resume);
            w.write_varint(q.at_ctl);
            w.write_varint(q.expires_ctl);
            put_seats(&mut w, &q.recipients[..q.recipients.len().min(MAX_RECIPIENTS)]);
        }
        w.write_bool(self.vote.is_some());
        if let Some(v) = &self.vote {
            w.write_varint(u64::from(v.initiator));
            w.write_varint(v.at_ctl);
            w.write_varint(v.closes_ctl);
            put_seats(&mut w, &v.yes[..v.yes.len().min(MAX_BUDGET_ROWS)]);
            put_seats(&mut w, &v.no[..v.no.len().min(MAX_BUDGET_ROWS)]);
        }
        w.finish()
    }

    /// Reads a body. Untrusted bytes: caps before allocation, never panics.
    pub fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
        if bytes.len() > PauseRecordKind::State.max_bytes() {
            return Err(DecodeError::TooLong {
                len: bytes.len(),
                max: PauseRecordKind::State.max_bytes(),
            });
        }
        let mut r = BitReader::new(bytes);
        let seq = r.read_varint()?;
        let ctl_tick = r.read_varint()?;
        let world_tick = r.read_varint()?;
        let digest = r.read_bits(64)?;
        let phase = match r.read_bits(8)? {
            0 => PausePhase::Running {
                since_ctl: r.read_varint()?,
            },
            1 => PausePhase::Paused {
                pause: get_pause(&mut r)?,
            },
            2 => PausePhase::Countdown {
                pause: get_pause(&mut r)?,
                kind: get_countdown_kind(&mut r)?,
                ends_ctl: r.read_varint()?,
            },
            _ => return Err(DecodeError::Invalid("pause phase")),
        };
        let n = get_count(&mut r, MAX_BUDGET_ROWS)?;
        let mut rows = Vec::with_capacity(n);
        for _ in 0..n {
            rows.push(BudgetRow {
                seat: get_u16(&mut r)?,
                pauses: get_u16(&mut r)?,
                paused_ticks: r.read_varint()?,
                occupant: None,
            });
        }
        let n = get_count(&mut r, MAX_OPEN_REQUESTS)?;
        let mut requests = Vec::with_capacity(n);
        for _ in 0..n {
            requests.push(PauseRequest {
                id: get_u32(&mut r)?,
                from: get_u16(&mut r)?,
                resume: r.read_bool()?,
                at_ctl: r.read_varint()?,
                expires_ctl: r.read_varint()?,
                recipients: get_seats(&mut r, MAX_RECIPIENTS)?,
            });
        }
        let vote = if r.read_bool()? {
            Some(PauseVote {
                initiator: get_u16(&mut r)?,
                at_ctl: r.read_varint()?,
                closes_ctl: r.read_varint()?,
                yes: get_seats(&mut r, MAX_BUDGET_ROWS)?,
                no: get_seats(&mut r, MAX_BUDGET_ROWS)?,
            })
        } else {
            None
        };
        finish_body(&r)?;
        Ok(Self {
            seq,
            ctl_tick,
            world_tick,
            phase,
            rows,
            requests,
            vote,
            digest,
        })
    }
}

/// The `Ctl` record (`0x02`, client to server): one control input and the client's sequence.
/// Only the inputs a client may send travel (`Pause`, `Request`, `Answer`, `Vote`, `Resume`,
/// `CancelRequest`); the authority-only ones (`SetRoles`, `SetAdmins`, `Load`) never do. There is
/// no issuer field: the issuer is the connection's seat (ADR-8332).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PauseCtlRecord {
    /// The client's control sequence (echoed in a refusal).
    pub seq: u64,
    /// The input.
    pub ctl: PauseCtl,
}

impl PauseCtlRecord {
    /// The body's bytes; `None` for an authority-only input.
    pub fn encode(&self) -> Option<Vec<u8>> {
        let mut w = BitWriter::new();
        w.write_varint(self.seq);
        w.write_bits(u64::from(self.ctl.kind_tag()), 8);
        match &self.ctl {
            PauseCtl::Pause { name } => {
                let name: String = name
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(MAX_BANNER_CHARS)
                    .collect();
                put_str(&mut w, &name);
            }
            PauseCtl::Request | PauseCtl::Resume => {}
            PauseCtl::Answer { id, accept } => {
                w.write_varint(u64::from(*id));
                w.write_bool(*accept);
            }
            PauseCtl::Vote { yes } => w.write_bool(*yes),
            PauseCtl::CancelRequest { id } => w.write_varint(u64::from(*id)),
            PauseCtl::SetRoles(_) | PauseCtl::SetAdmins(_) | PauseCtl::Load(_) => return None,
        }
        let bytes = w.finish();
        (bytes.len() <= PauseRecordKind::Ctl.max_bytes()).then_some(bytes)
    }

    /// Reads a body. An authority-only kind is invalid.
    pub fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
        if bytes.len() > PauseRecordKind::Ctl.max_bytes() {
            return Err(DecodeError::TooLong {
                len: bytes.len(),
                max: PauseRecordKind::Ctl.max_bytes(),
            });
        }
        let mut r = BitReader::new(bytes);
        let seq = r.read_varint()?;
        let ctl = match r.read_bits(8)? {
            0 => {
                let name = get_str(&mut r, MAX_BANNER_CHARS * 4)?;
                if name.chars().count() > MAX_BANNER_CHARS {
                    return Err(DecodeError::Invalid("banner name"));
                }
                PauseCtl::Pause { name }
            }
            1 => PauseCtl::Request,
            2 => PauseCtl::Answer {
                id: get_u32(&mut r)?,
                accept: r.read_bool()?,
            },
            3 => PauseCtl::Vote { yes: r.read_bool()? },
            4 => PauseCtl::Resume,
            5 => PauseCtl::CancelRequest { id: get_u32(&mut r)? },
            _ => return Err(DecodeError::Invalid("pause control kind")),
        };
        finish_body(&r)?;
        Ok(Self { seq, ctl })
    }
}

/// The `Refused` record (`0x03`, server to the issuer): the refused input's sequence and code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PauseRefusedRecord {
    /// The issuer's control sequence.
    pub seq: u64,
    /// A code of [`PauseRefusal::CODES`] or [`NET_REFUSAL_CODES`].
    pub code: &'static str,
}

impl PauseRefusedRecord {
    /// The body's bytes.
    pub fn encode(&self) -> Vec<u8> {
        let mut w = BitWriter::new();
        w.write_varint(self.seq);
        put_str(&mut w, self.code);
        w.finish()
    }

    /// Reads a body; an unknown code is invalid.
    pub fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
        if bytes.len() > PauseRecordKind::Refused.max_bytes() {
            return Err(DecodeError::TooLong {
                len: bytes.len(),
                max: PauseRecordKind::Refused.max_bytes(),
            });
        }
        let mut r = BitReader::new(bytes);
        let seq = r.read_varint()?;
        let code = get_str(&mut r, 64)?;
        let code = PauseRefusal::CODES
            .iter()
            .chain(NET_REFUSAL_CODES.iter())
            .find(|c| **c == code)
            .copied()
            .ok_or(DecodeError::Invalid("refusal code"))?;
        finish_body(&r)?;
        Ok(Self { seq, code })
    }
}

/// The `Policy` record (`0x04`, server, at join and match start): what a client needs of the
/// resolved policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PausePolicyRecord {
    /// `PausePolicy::hash` of the policy in force.
    pub hash: u64,
    /// The mode's name (at most 64 bytes).
    pub mode: String,
    /// The control clock's rate.
    pub tick_hz: u32,
    /// Pausing is on.
    pub enabled: bool,
    /// The resume countdown, control ticks.
    pub resume_ticks: u64,
    /// The budget time-out countdown, control ticks.
    pub timeout_ticks: u64,
    /// The proxies' settle limit, milliseconds.
    pub settle_limit_ms: u32,
    /// Commands sent while paused are queued (`true`) or refused.
    pub queue_commands: bool,
}

impl PausePolicyRecord {
    /// The record of `policy` under `hash` and `mode`.
    pub fn of_policy(policy: &TickPolicy, hash: u64, mode: &str) -> Self {
        Self {
            hash,
            mode: clip_mode(mode).to_owned(),
            tick_hz: policy.tick_hz,
            enabled: policy.enabled,
            resume_ticks: policy.countdown.resume_ticks,
            timeout_ticks: policy.countdown.timeout_ticks,
            settle_limit_ms: SETTLE_LIMIT_MS,
            queue_commands: policy.while_paused.commands == PausedCommands::Queue,
        }
    }

    /// The body's bytes.
    pub fn encode(&self) -> Vec<u8> {
        let mut w = BitWriter::new();
        w.write_bits(self.hash, 64);
        put_str(&mut w, &self.mode);
        w.write_varint(u64::from(self.tick_hz));
        w.write_bool(self.enabled);
        w.write_varint(self.resume_ticks);
        w.write_varint(self.timeout_ticks);
        w.write_varint(u64::from(self.settle_limit_ms));
        w.write_bool(self.queue_commands);
        w.finish()
    }

    /// Reads a body.
    pub fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
        if bytes.len() > PauseRecordKind::Policy.max_bytes() {
            return Err(DecodeError::TooLong {
                len: bytes.len(),
                max: PauseRecordKind::Policy.max_bytes(),
            });
        }
        let mut r = BitReader::new(bytes);
        let out = Self {
            hash: r.read_bits(64)?,
            mode: get_str(&mut r, MAX_MODE_BYTES)?,
            tick_hz: get_u32(&mut r)?,
            enabled: r.read_bool()?,
            resume_ticks: r.read_varint()?,
            timeout_ticks: r.read_varint()?,
            settle_limit_ms: get_u32(&mut r)?,
            queue_commands: r.read_bool()?,
        };
        finish_body(&r)?;
        Ok(out)
    }
}

/// The `Roles` record (`0x05`, server, per client): the receiver's own seat and the role table
/// summary the Paused screen needs. Role names that do not fit the 4 KiB record are left out.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PauseRolesRecord {
    /// The receiver's seat (the server binds it to the connection).
    pub you: Option<u16>,
    /// The host's seat.
    pub host: Option<u16>,
    /// The admin seats, in seat order.
    pub admins: Vec<u16>,
    /// Role names per seat, in seat order (at most 8 a seat, 64 bytes each).
    pub roles: Vec<(u16, Vec<String>)>,
}

impl PauseRolesRecord {
    /// The summary of `roles` for the receiver in `you`.
    pub fn of_roles(roles: &PauseRoles, you: Option<u16>) -> Self {
        let roles = roles.capped();
        Self {
            you,
            host: roles.host,
            admins: roles.admins.iter().copied().take(MAX_BUDGET_ROWS).collect(),
            roles: roles.roles.into_iter().take(MAX_BUDGET_ROWS).collect(),
        }
    }

    /// The body's bytes: the role names are dropped, last seat first, until the body fits.
    pub fn encode(&self) -> Vec<u8> {
        let mut roles = self.roles.len();
        loop {
            let bytes = self.encode_with(roles);
            if bytes.len() <= PauseRecordKind::Roles.max_bytes() || roles == 0 {
                return bytes;
            }
            roles -= 1;
        }
    }

    fn encode_with(&self, roles: usize) -> Vec<u8> {
        let mut w = BitWriter::new();
        put_opt_u16(&mut w, self.you);
        put_opt_u16(&mut w, self.host);
        put_seats(&mut w, &self.admins[..self.admins.len().min(MAX_BUDGET_ROWS)]);
        w.write_varint(roles as u64);
        for (seat, names) in self.roles.iter().take(roles) {
            w.write_varint(u64::from(*seat));
            let names = &names[..names.len().min(MAX_ROLES_PER_SEAT)];
            w.write_varint(names.len() as u64);
            for n in names {
                let mut cut = n.len().min(MAX_ROLE_BYTES);
                while !n.is_char_boundary(cut) {
                    cut -= 1;
                }
                put_str(&mut w, &n[..cut]);
            }
        }
        w.finish()
    }

    /// Reads a body.
    pub fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
        if bytes.len() > PauseRecordKind::Roles.max_bytes() {
            return Err(DecodeError::TooLong {
                len: bytes.len(),
                max: PauseRecordKind::Roles.max_bytes(),
            });
        }
        let mut r = BitReader::new(bytes);
        let you = get_opt_u16(&mut r)?;
        let host = get_opt_u16(&mut r)?;
        let admins = get_seats(&mut r, MAX_BUDGET_ROWS)?;
        let n = get_count(&mut r, MAX_BUDGET_ROWS)?;
        let mut roles = Vec::with_capacity(n);
        for _ in 0..n {
            let seat = get_u16(&mut r)?;
            let k = get_count(&mut r, MAX_ROLES_PER_SEAT)?;
            let mut names = Vec::with_capacity(k);
            for _ in 0..k {
                names.push(get_str(&mut r, MAX_ROLE_BYTES)?);
            }
            roles.push((seat, names));
        }
        finish_body(&r)?;
        Ok(Self {
            you,
            host,
            admins,
            roles,
        })
    }
}

/// Every record decoder of this module on one body: `kind` is the record kind byte; what decodes
/// is encoded again.
fn fuzz_record(kind: u8, bytes: &[u8]) -> Result<Vec<u8>, String> {
    match kind {
        0x01 => PauseStateRecord::decode(bytes).map(|s| s.encode()),
        0x02 => PauseCtlRecord::decode(bytes).map(|c| c.encode().unwrap_or_default()),
        0x03 => PauseRefusedRecord::decode(bytes).map(|c| c.encode()),
        0x04 => PausePolicyRecord::decode(bytes).map(|c| c.encode()),
        0x05 => PauseRolesRecord::decode(bytes).map(|c| c.encode()),
        _ => return Err(format!("record kind {kind}")),
    }
    .map_err(|e| e.to_string())
}

/// Record bodies a [`fuzz_records`] run carries at most.
const FUZZ_MAX_RECORDS: usize = 32;

/// The record decoders' fuzz entry (selector 7 of `net.pause_frames`,
/// `crate::pause_wire::fuzz_reserved`): a run of `kind u8 | length u16 (little-endian) | body`;
/// each body goes to its kind's decoder and what decodes is encoded again into the same framing.
/// Untrusted bytes: an error, never a panic.
pub fn fuzz_records(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut rest = bytes;
    let mut n = 0usize;
    while let Some((&kind, tail)) = rest.split_first() {
        n += 1;
        if n > FUZZ_MAX_RECORDS {
            return Err("too many records".into());
        }
        let (len, tail) = tail.split_first_chunk::<2>().ok_or("record length cut")?;
        let len = usize::from(u16::from_le_bytes(*len));
        let body = tail.get(..len).ok_or("record past the input")?;
        let encoded = fuzz_record(kind, body)?;
        let elen = u16::try_from(encoded.len()).map_err(|_| "record too long".to_string())?;
        out.push(kind);
        out.extend_from_slice(&elen.to_le_bytes());
        out.extend_from_slice(&encoded);
        rest = &tail[len..];
    }
    Ok(out)
}

/// The fixture of [`fuzz_records`]: one body of every record kind, from this module's encoders,
/// with a pause in its countdown, an open request and an open vote.
pub fn fuzz_records_fixture() -> Vec<u8> {
    let pause = ActivePause {
        id: 3,
        kind: PauseKind::Granted {
            requester: 2,
            approver: 0,
        },
        charged: Some(0),
        by_name: "Commander".into(),
        at_world_tick: 1_200,
        since_ctl: 1_190,
        paused_ticks: 600,
    };
    let state = PauseStateRecord {
        seq: 9,
        ctl_tick: 1_800,
        world_tick: 1_200,
        phase: PausePhase::Countdown {
            pause,
            kind: CountdownKind::Resume { by: Some(0) },
            ends_ctl: 1_980,
        },
        rows: vec![BudgetRow {
            seat: 0,
            pauses: 1,
            paused_ticks: 600,
            occupant: None,
        }],
        requests: vec![PauseRequest {
            id: 4,
            from: 3,
            resume: true,
            at_ctl: 1_700,
            expires_ctl: 2_300,
            recipients: vec![0, 1],
        }],
        vote: Some(PauseVote {
            initiator: 1,
            at_ctl: 1_750,
            closes_ctl: 2_350,
            yes: vec![1],
            no: vec![2],
        }),
        digest: 0x0123_4567_89ab_cdef,
    };
    let mut roles = PauseRoles::default();
    roles.roles.insert(0, vec!["commander".into()]);
    roles.admins.insert(0);
    roles.host = Some(0);
    let bodies: [(u8, Vec<u8>); 5] = [
        (0x01, state.encode()),
        (
            0x02,
            PauseCtlRecord {
                seq: 5,
                ctl: PauseCtl::Answer { id: 4, accept: true },
            }
            .encode()
            .unwrap_or_default(),
        ),
        (
            0x03,
            PauseRefusedRecord {
                seq: 6,
                code: "pause_too_soon",
            }
            .encode(),
        ),
        (
            0x04,
            PausePolicyRecord::of_policy(&TickPolicy::default(), 0x55, "network_default").encode(),
        ),
        (0x05, PauseRolesRecord::of_roles(&roles, Some(2)).encode()),
    ];
    let mut out = Vec::new();
    for (kind, body) in bodies {
        out.push(kind);
        out.extend_from_slice(&u16::try_from(body.len()).unwrap_or(0).to_le_bytes());
        out.extend_from_slice(&body);
    }
    out
}

// ---- the authority ---------------------------------------------------------------------------------

/// A pause event for game code (spec 124 § 6.2), on either end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetPauseEvent {
    /// A ledger event (on the server, from the ledger; on a client, the transitions it saw in the
    /// replicated state: `Paused`, `CountdownStarted` and `Resumed`).
    Ledger(PauseEvent),
    /// A control input this end sent (or the host pressed) was refused.
    Refused {
        /// The input's sequence.
        seq: u64,
        /// The refusal's code.
        code: &'static str,
    },
    /// Client: the proxies reached the agreed tick, or the settle limit passed (spec 124 § 7.4).
    Settled {
        /// The agreed tick.
        at_world_tick: u64,
        /// Milliseconds the settle took.
        waited_ms: u64,
    },
    /// Client: the local fixed loop runs again (the server's resume instant in local time).
    LocalResume {
        /// The first world tick the server steps.
        next_world_tick: u64,
    },
}

/// What one [`PauseAuthority::step`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuthorityStep {
    /// The control tick that ran.
    pub ctl_tick: u64,
    /// The world steps a tick on this control tick.
    pub world_steps: bool,
    /// The world is frozen.
    pub frozen: bool,
}

/// What the authority rejected, by cause (spec 124 § 13: hostile input changes nothing).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AuthorityRejects {
    /// Records a client may not send (`State`, `Refused`, `Policy`, `Roles`, reserved kinds).
    pub wrong_kind: u64,
    /// `Ctl` bodies that did not decode.
    pub malformed: u64,
    /// Records from a connection with no seat.
    pub no_seat: u64,
    /// Refused control inputs (every ledger refusal).
    pub refused: u64,
}

/// The server's pause authority (spec 124 § 7.2): the ledger, the control clock, the seat of each
/// connection and the frames to send. Sans-IO: the caller feeds it the pause frames it received,
/// steps it once per control tick and sends what [`PauseAuthority::take_outgoing`] returns on the
/// reliable-unordered class.
#[derive(Debug, Clone)]
pub struct PauseAuthority {
    /// The ledger (fixed policy, seat-keyed).
    pub ledger: PauseLedger,
    hash: u64,
    mode: String,
    seats: BTreeMap<PeerId, u16>,
    /// Inputs waiting for the next control tick, with the issuer's connection (`None`: the host).
    queued: Vec<(Option<PeerId>, IssuedCtl)>,
    /// How many of `queued` each connection issued.
    queued_by: BTreeMap<PeerId, usize>,
    host_seq: u64,
    state_seq: u64,
    sent_key: Option<Vec<u8>>,
    sent_at_ctl: u64,
    outgoing: Vec<(PeerId, PauseRecord)>,
    events: Vec<NetPauseEvent>,
    rejects: AuthorityRejects,
}

/// Control inputs one connection may have waiting for a control tick, and pause frames it may have
/// waiting for the server's tick.
pub(crate) const MAX_QUEUED_PER_PEER: usize = 32;

impl PauseAuthority {
    /// An authority under `policy` (resolved at the session's tick rate), its hash and mode name.
    pub fn new(policy: TickPolicy, hash: u64, mode: &str) -> Self {
        Self {
            ledger: PauseLedger::new(policy),
            hash,
            mode: clip_mode(mode).to_owned(),
            seats: BTreeMap::new(),
            queued: Vec::new(),
            queued_by: BTreeMap::new(),
            host_seq: 0,
            state_seq: 0,
            sent_key: None,
            sent_at_ctl: 0,
            outgoing: Vec::new(),
            events: Vec::new(),
            rejects: AuthorityRejects::default(),
        }
    }

    /// The control tick the ledger last ran.
    pub fn ctl_tick(&self) -> u64 {
        self.ledger.ctl_tick
    }

    /// The seat bound to `peer`.
    pub fn seat_of(&self, peer: PeerId) -> Option<u16> {
        self.seats.get(&peer).copied()
    }

    /// The connections with a seat, in peer order.
    pub fn seated_peers(&self) -> impl Iterator<Item = (PeerId, u16)> + '_ {
        self.seats.iter().map(|(p, s)| (*p, *s))
    }

    /// What was rejected so far.
    pub fn rejects(&self) -> AuthorityRejects {
        self.rejects
    }

    /// Binds `peer` to `seat` (or the lowest free seat) and sends it the policy, its roles and the
    /// state. A seated human counts as connected for the ledger (spec 124 § 5.2).
    pub fn connect(&mut self, peer: PeerId, seat: Option<u16>) -> u16 {
        if let Some(s) = self.seats.get(&peer) {
            return *s;
        }
        let seat = seat.unwrap_or_else(|| {
            let taken: std::collections::BTreeSet<u16> = self.seats.values().copied().collect();
            (0..=u16::MAX).find(|s| !taken.contains(s)).unwrap_or(u16::MAX)
        });
        self.seats.insert(peer, seat);
        self.sync_connected();
        let policy = PausePolicyRecord::of_policy(&self.ledger.policy, self.hash, &self.mode);
        self.outgoing.push((
            peer,
            PauseRecord {
                kind: PauseRecordKind::Policy,
                body: policy.encode(),
            },
        ));
        let roles = PauseRolesRecord::of_roles(&self.ledger.roles, Some(seat));
        self.outgoing.push((
            peer,
            PauseRecord {
                kind: PauseRecordKind::Roles,
                body: roles.encode(),
            },
        ));
        let state = PauseStateRecord::of_ledger(&self.ledger, self.state_seq);
        self.outgoing.push((
            peer,
            PauseRecord {
                kind: PauseRecordKind::State,
                body: state.encode(),
            },
        ));
        seat
    }

    /// Binds `peer` to the match seat `seat` (spec 124 § 2: `team << 8 | slot` in rules games),
    /// or moves it there when it already has a seat: its budget row and the active pause's charge
    /// follow it ([`PauseLedger::move_rows`]), its queued inputs take the new seat and it is sent
    /// its role summary again (ADR-11890 item 4). Refused with `pause_seat_taken` when another
    /// connection holds `seat`.
    pub fn bind(&mut self, peer: PeerId, seat: u16) -> Result<(), &'static str> {
        if self.seats.iter().any(|(p, s)| *s == seat && *p != peer) {
            return Err("pause_seat_taken");
        }
        let Some(old) = self.seats.get(&peer).copied() else {
            self.connect(peer, Some(seat));
            return Ok(());
        };
        if old == seat {
            return Ok(());
        }
        self.seats.insert(peer, seat);
        // Only a row that exists moves: `move_rows` drops the destination's row, which may be a
        // returning player's.
        if self.ledger.row(old).is_some() {
            self.ledger.move_rows(&[(old, seat)]);
        }
        for (p, issued) in &mut self.queued {
            if *p == Some(peer) {
                issued.seat = Some(seat);
            }
        }
        self.sync_connected();
        let roles = PauseRolesRecord::of_roles(&self.ledger.roles, Some(seat));
        self.outgoing.push((
            peer,
            PauseRecord {
                kind: PauseRecordKind::Roles,
                body: roles.encode(),
            },
        ));
        Ok(())
    }

    /// `peer` left: its seat is free and no longer counts as connected (the orphan rule).
    pub fn disconnect(&mut self, peer: PeerId) {
        if let Some(seat) = self.seats.remove(&peer) {
            self.ledger.seat_left(seat);
            self.sync_connected();
        }
        self.queued.retain(|(p, _)| *p != Some(peer));
        self.queued_by.remove(&peer);
    }

    fn sync_connected(&mut self) {
        let seats: Vec<u16> = self.seats.values().copied().collect();
        self.ledger.set_connected(seats);
    }

    /// The host console's (or a dedicated server operator's) input, applied on the next control
    /// tick; its refusal comes back as a [`NetPauseEvent::Refused`]. Returns its sequence.
    pub fn press_host(&mut self, ctl: PauseCtl) -> u64 {
        self.host_seq += 1;
        self.queued.push((None, IssuedCtl::host(self.host_seq, ctl)));
        self.host_seq
    }

    /// A listen host's own seat pressed (applied in-process, issuer `seat` with the host flag).
    pub fn press_local_seat(&mut self, seat: u16, ctl: PauseCtl) -> u64 {
        self.host_seq += 1;
        let mut issued = IssuedCtl::seat(seat, self.host_seq, ctl);
        issued.host = true;
        self.queued.push((None, issued));
        self.host_seq
    }

    /// One pause frame from `peer`. Only `Ctl` records act; everything else a client may not send
    /// is counted and dropped, and changes nothing. The issuer is `peer`'s seat. At most 32 inputs
    /// of one peer wait for a control tick (the rate limit takes 8 in a burst); one past them is
    /// counted as refused and dropped with no answer.
    pub fn receive(&mut self, peer: PeerId, frame: &PauseFrame) {
        for record in &frame.records {
            if record.kind != PauseRecordKind::Ctl {
                self.rejects.wrong_kind += 1;
                continue;
            }
            let Ok(ctl) = PauseCtlRecord::decode(&record.body) else {
                self.rejects.malformed += 1;
                continue;
            };
            let Some(seat) = self.seats.get(&peer).copied() else {
                self.rejects.no_seat += 1;
                continue;
            };
            let waiting = self.queued_by.entry(peer).or_default();
            if *waiting >= MAX_QUEUED_PER_PEER {
                self.rejects.refused += 1;
                continue;
            }
            *waiting += 1;
            self.queued
                .push((Some(peer), IssuedCtl::seat(seat, ctl.seq, ctl.ctl)));
        }
    }

    /// Steps one control tick (spec 124 § 7.2). `last_world_tick` is the last world tick the server
    /// stepped (the agreed tick of a pause taken now). While the world runs and `aligned` is false
    /// (the last tick was not a send tick, so its state never left), the queued inputs wait one
    /// more world tick: the agreed tick is always a tick whose state was sent.
    pub fn step(&mut self, last_world_tick: u64, aligned: bool) -> AuthorityStep {
        let ctl_tick = self.ledger.ctl_tick.saturating_add(1);
        if !self.ledger.is_frozen() {
            self.ledger.world_tick = last_world_tick;
        }
        let ready = aligned || self.ledger.is_frozen();
        let mut inputs = if ready {
            self.queued_by.clear();
            std::mem::take(&mut self.queued)
        } else {
            Vec::new()
        };
        inputs.sort_by_key(|(_, i)| i.sort_key());
        let mut roles_changed = false;
        for (peer, issued) in &inputs {
            let applied = self.ledger.apply(ctl_tick, issued);
            if applied.is_ok() && matches!(issued.ctl, PauseCtl::SetRoles(_) | PauseCtl::SetAdmins(_)) {
                roles_changed = true;
            }
            if let Err(refusal) = applied {
                self.rejects.refused += 1;
                let record = PauseRefusedRecord {
                    seq: issued.sequence,
                    code: refusal.code(),
                };
                match peer {
                    Some(p) => self.outgoing.push((
                        *p,
                        PauseRecord {
                            kind: PauseRecordKind::Refused,
                            body: record.encode(),
                        },
                    )),
                    None => self.events.push(NetPauseEvent::Refused {
                        seq: record.seq,
                        code: record.code,
                    }),
                }
            }
        }
        if roles_changed {
            self.send_roles();
        }
        let step = self.ledger.step(ctl_tick, &mut [], true);
        let drained = self.ledger.drain_events();
        let events = !drained.is_empty();
        self.events.extend(drained.into_iter().map(NetPauseEvent::Ledger));
        self.broadcast_if_changed(events);
        AuthorityStep {
            ctl_tick,
            world_steps: step.world_steps,
            frozen: step.frozen,
        }
    }

    /// Sends the state when anything a client shows changed (the phase, the pause, the requests,
    /// the vote, a row's pause count), and once a second while frozen (the timers' ticks), so a
    /// client that joined or lost a record converges (spec 124 § 7.2).
    fn broadcast_if_changed(&mut self, events: bool) {
        let mut probe = PauseStateRecord::of_ledger(&self.ledger, 0);
        probe.ctl_tick = 0;
        probe.world_tick = 0;
        probe.digest = 0;
        match &mut probe.phase {
            PausePhase::Running { .. } => {}
            PausePhase::Paused { pause } | PausePhase::Countdown { pause, .. } => pause.paused_ticks = 0,
        }
        for row in &mut probe.rows {
            row.paused_ticks = 0;
        }
        let key = probe.encode();
        let heartbeat = u64::from(self.ledger.policy.tick_hz.max(1));
        let due =
            self.ledger.is_frozen() && self.ledger.ctl_tick.saturating_sub(self.sent_at_ctl) >= heartbeat;
        if !events && !due && self.sent_key.as_ref() == Some(&key) {
            return;
        }
        self.sent_key = Some(key);
        self.sent_at_ctl = self.ledger.ctl_tick;
        self.state_seq += 1;
        let body = PauseStateRecord::of_ledger(&self.ledger, self.state_seq).encode();
        for peer in self.seats.keys() {
            self.outgoing.push((
                *peer,
                PauseRecord {
                    kind: PauseRecordKind::State,
                    body: body.clone(),
                },
            ));
        }
    }

    /// The policy's mode name.
    pub fn mode(&self) -> &str {
        &self.mode
    }

    /// Renames the mode (cut to [`MAX_MODE_BYTES`] bytes, [`clip_mode`]) and sends every seated
    /// connection the policy summary again.
    pub fn set_mode(&mut self, mode: &str) {
        clip_mode(mode).clone_into(&mut self.mode);
        self.send_policy();
    }

    /// Replaces the policy between pauses (the ledger's rows, seats and roles stay) and sends the
    /// summary again. The caller refuses a change while frozen.
    pub fn set_policy(&mut self, policy: TickPolicy, hash: u64) {
        self.ledger.policy = policy;
        self.hash = hash;
        self.send_policy();
    }

    fn send_policy(&mut self) {
        let body = PausePolicyRecord::of_policy(&self.ledger.policy, self.hash, &self.mode).encode();
        let records: Vec<(PeerId, PauseRecord)> = self
            .seats
            .keys()
            .map(|p| {
                (
                    *p,
                    PauseRecord {
                        kind: PauseRecordKind::Policy,
                        body: body.clone(),
                    },
                )
            })
            .collect();
        self.outgoing.extend(records);
    }

    /// The newest state record's sequence.
    pub fn state_seq(&self) -> u64 {
        self.state_seq
    }

    /// Replaces the role table (authority-only; takes effect on the next control tick).
    pub fn set_roles(&mut self, roles: PauseRoles) {
        self.press_host(PauseCtl::SetRoles(roles));
    }

    /// Replaces the admin seats (authority-only; takes effect on the next control tick).
    pub fn set_admins(&mut self, admins: Vec<u16>) {
        self.press_host(PauseCtl::SetAdmins(admins));
    }

    /// Sends every seated connection its role summary again (after [`Self::set_roles`] applied).
    pub fn send_roles(&mut self) {
        let records: Vec<(PeerId, PauseRecord)> = self
            .seats
            .iter()
            .map(|(p, s)| {
                (
                    *p,
                    PauseRecord {
                        kind: PauseRecordKind::Roles,
                        body: PauseRolesRecord::of_roles(&self.ledger.roles, Some(*s)).encode(),
                    },
                )
            })
            .collect();
        self.outgoing.extend(records);
    }

    /// The frames to send, per connection (at most [`crate::pause_wire::MAX_PAUSE_RECORDS_PER_FRAME`]
    /// records each, one bridge part).
    pub fn take_outgoing(&mut self) -> Vec<(PeerId, PauseFrame)> {
        frames_of(std::mem::take(&mut self.outgoing))
    }

    /// The events since the last call, oldest first.
    pub fn drain_events(&mut self) -> Vec<NetPauseEvent> {
        std::mem::take(&mut self.events)
    }
}

/// Packs records into frames per peer, in order, splitting on the record count and the frame size.
fn frames_of(records: Vec<(PeerId, PauseRecord)>) -> Vec<(PeerId, PauseFrame)> {
    let mut out: Vec<(PeerId, PauseFrame, usize)> = Vec::new();
    for (peer, record) in records {
        let len = record.body.len() + 4;
        let fits = out.iter().rposition(|(p, _, _)| *p == peer).filter(|&i| {
            let (_, f, bytes) = &out[i];
            f.records.len() < crate::pause_wire::MAX_PAUSE_RECORDS_PER_FRAME
                && bytes + len <= crate::pause_wire::MAX_PAUSE_FRAME_BYTES - 8
        });
        match fits {
            Some(i) => {
                out[i].2 += len;
                out[i].1.records.push(record);
            }
            None => out.push((
                peer,
                PauseFrame {
                    records: vec![record],
                },
                len,
            )),
        }
    }
    out.into_iter().map(|(p, f, _)| (p, f)).collect()
}

// ---- the mirror ------------------------------------------------------------------------------------

/// A client's view of the pause (spec 124 § 7.4, § 7.5). Sans-IO: the caller feeds it the frames
/// from the server with the local time, polls it each frame, and sends what
/// [`PauseMirror::take_outgoing`] returns.
#[derive(Debug, Clone, Default)]
pub struct PauseMirror {
    state: Option<PauseStateRecord>,
    policy: Option<PausePolicyRecord>,
    roles: Option<PauseRolesRecord>,
    next_seq: u64,
    outgoing: Vec<PauseCtlRecord>,
    events: Vec<NetPauseEvent>,
    /// The local freeze: set on the first frozen state, cleared at the resume instant.
    frozen: bool,
    /// The local instant the server resumes, microseconds (spec 124 § 7.5).
    resume_at_us: Option<u64>,
    /// The pause id the countdown anchor belongs to.
    anchored: Option<u32>,
    /// When the freeze began, for the settle limit.
    frozen_since_us: Option<u64>,
    settled: bool,
    /// Records the server may not send that arrived, and bodies that did not decode.
    rejected: u64,
    /// The newest state arrived after the resume, so the proxy clock restarts (spec 124 § 7.5 item 2).
    restart_interp: bool,
    after_resume: Option<u64>,
}

impl PauseMirror {
    /// The newest replicated state.
    pub fn state(&self) -> Option<&PauseStateRecord> {
        self.state.as_ref()
    }

    /// The policy summary, once the server sent it.
    pub fn policy(&self) -> Option<&PausePolicyRecord> {
        self.policy.as_ref()
    }

    /// The role summary (with this client's seat), once the server sent it.
    pub fn roles(&self) -> Option<&PauseRolesRecord> {
        self.roles.as_ref()
    }

    /// The local fixed loop is stopped.
    pub fn is_frozen(&self) -> bool {
        self.frozen
    }

    /// The proxies settled (or the settle limit passed) during this freeze.
    pub fn is_settled(&self) -> bool {
        self.settled
    }

    /// The local instant the server resumes, microseconds, while a countdown runs.
    pub fn resume_at_us(&self) -> Option<u64> {
        self.resume_at_us
    }

    /// Records rejected so far (kinds a server may not send, bodies that did not decode).
    pub fn rejected(&self) -> u64 {
        self.rejected
    }

    /// Queues a control input for the authority; returns its sequence.
    pub fn press(&mut self, ctl: PauseCtl) -> Option<u64> {
        if matches!(
            ctl,
            PauseCtl::SetRoles(_) | PauseCtl::SetAdmins(_) | PauseCtl::Load(_)
        ) {
            return None;
        }
        self.next_seq += 1;
        self.outgoing.push(PauseCtlRecord {
            seq: self.next_seq,
            ctl,
        });
        Some(self.next_seq)
    }

    /// One pause frame from the server, at local time `now_us`, with the smoothed round trip
    /// `rtt_us` and the tick length `tick_us` (for the countdown anchor).
    pub fn receive(&mut self, frame: &PauseFrame, now_us: u64, rtt_us: u64, tick_us: u64) {
        for record in &frame.records {
            match record.kind {
                PauseRecordKind::State => match PauseStateRecord::decode(&record.body) {
                    Ok(s) => self.take_state(s, now_us, rtt_us, tick_us),
                    Err(_) => self.rejected += 1,
                },
                PauseRecordKind::Refused => match PauseRefusedRecord::decode(&record.body) {
                    Ok(r) => self.events.push(NetPauseEvent::Refused {
                        seq: r.seq,
                        code: r.code,
                    }),
                    Err(_) => self.rejected += 1,
                },
                PauseRecordKind::Policy => match PausePolicyRecord::decode(&record.body) {
                    Ok(p) => self.policy = Some(p),
                    Err(_) => self.rejected += 1,
                },
                PauseRecordKind::Roles => match PauseRolesRecord::decode(&record.body) {
                    Ok(r) => self.roles = Some(r),
                    Err(_) => self.rejected += 1,
                },
                PauseRecordKind::Ctl | PauseRecordKind::Reserved(_) => self.rejected += 1,
            }
        }
    }

    fn take_state(&mut self, s: PauseStateRecord, now_us: u64, rtt_us: u64, tick_us: u64) {
        if self.state.as_ref().is_some_and(|old| old.seq >= s.seq) {
            return;
        }
        let was = self.state.as_ref().map(|o| o.phase.clone());
        match &s.phase {
            PausePhase::Paused { pause } => {
                if !matches!(was, Some(PausePhase::Paused { .. })) {
                    self.events.push(NetPauseEvent::Ledger(PauseEvent::Paused {
                        id: pause.id,
                        kind: pause.kind.clone(),
                        charged: pause.charged,
                        by_name: pause.by_name.clone(),
                        at_world_tick: pause.at_world_tick,
                    }));
                }
                if !self.frozen {
                    self.freeze(now_us);
                }
                self.resume_at_us = None;
                self.anchored = None;
            }
            PausePhase::Countdown {
                pause,
                kind,
                ends_ctl,
                ..
            } => {
                if !self.frozen && self.anchored != Some(pause.id) {
                    self.freeze(now_us);
                }
                if self.anchored != Some(pause.id) {
                    let ticks = ends_ctl.saturating_sub(s.ctl_tick);
                    self.events
                        .push(NetPauseEvent::Ledger(PauseEvent::CountdownStarted {
                            kind: *kind,
                            ticks,
                        }));
                    // r0 + C·dt − one_way (spec 124 § 7.5 item 1).
                    let at = now_us
                        .saturating_add(ticks.saturating_mul(tick_us))
                        .saturating_sub(rtt_us / 2);
                    self.resume_at_us = Some(at.max(now_us));
                    self.anchored = Some(pause.id);
                }
            }
            PausePhase::Running { .. } => {
                if self.frozen {
                    // No countdown seen (a 0 s countdown): the server already runs.
                    self.unfreeze(s.world_tick.saturating_add(1));
                }
                self.resume_at_us = None;
                self.anchored = None;
            }
        }
        self.state = Some(s);
    }

    fn freeze(&mut self, now_us: u64) {
        self.frozen = true;
        self.frozen_since_us = Some(now_us);
        self.settled = false;
        self.after_resume = None;
    }

    fn unfreeze(&mut self, next_world_tick: u64) {
        self.frozen = false;
        self.frozen_since_us = None;
        self.resume_at_us = None;
        self.after_resume = Some(next_world_tick.saturating_sub(1));
        self.events.push(NetPauseEvent::LocalResume { next_world_tick });
    }

    /// Polls at local time `now_us`, with the newest world tick this client applied: ends the
    /// freeze at the resume instant, settles the proxies (spec 124 § 7.4) and reports the restart
    /// of the proxy clock on the first state after the agreed tick (spec 124 § 7.5 item 2).
    pub fn poll(&mut self, now_us: u64, newest_applied_tick: Option<u64>) {
        let at = self.state.as_ref().and_then(PauseStateRecord::at_world_tick);
        if self.frozen && !self.settled {
            let reached = at.is_some_and(|t| newest_applied_tick.is_some_and(|n| n >= t));
            let since = self.frozen_since_us.unwrap_or(now_us);
            let waited_ms = now_us.saturating_sub(since) / 1000;
            let limit = u64::from(
                self.policy
                    .as_ref()
                    .map_or(SETTLE_LIMIT_MS, |p| p.settle_limit_ms),
            );
            if reached || waited_ms >= limit {
                self.settled = true;
                self.events.push(NetPauseEvent::Settled {
                    at_world_tick: at.unwrap_or(0),
                    waited_ms,
                });
            }
        }
        if self.frozen
            && let Some(resume) = self.resume_at_us
            && now_us >= resume
        {
            self.unfreeze(at.map_or(0, |t| t.saturating_add(1)));
        }
        if let (Some(t), Some(n)) = (self.after_resume, newest_applied_tick)
            && n > t
        {
            self.after_resume = None;
            self.restart_interp = true;
        }
    }

    /// True once after the first state past the agreed tick arrived following a resume: the
    /// caller restarts its proxy clock (`InterpClock::restart`).
    pub fn take_interp_restart(&mut self) -> bool {
        std::mem::take(&mut self.restart_interp)
    }

    /// The `Ctl` frames to send (at most [`crate::pause_wire::MAX_PAUSE_RECORDS_PER_FRAME`] records
    /// each).
    pub fn take_outgoing(&mut self) -> Vec<PauseFrame> {
        let records: Vec<(PeerId, PauseRecord)> = std::mem::take(&mut self.outgoing)
            .into_iter()
            .filter_map(|c| {
                c.encode().map(|body| {
                    (
                        PeerId::SERVER,
                        PauseRecord {
                            kind: PauseRecordKind::Ctl,
                            body,
                        },
                    )
                })
            })
            .collect();
        frames_of(records).into_iter().map(|(_, f)| f).collect()
    }

    /// The events since the last call, oldest first.
    pub fn drain_events(&mut self) -> Vec<NetPauseEvent> {
        std::mem::take(&mut self.events)
    }
}

#[cfg(feature = "ecs")]
mod ecs;
#[cfg(feature = "ecs")]
pub use ecs::*;
#[cfg(feature = "ecs")]
mod plugin;
#[cfg(feature = "ecs")]
pub use plugin::{NetPauseClock, NetPausePlugin, NetPauseSet, net_pause_running};

#[cfg(test)]
mod tests;
