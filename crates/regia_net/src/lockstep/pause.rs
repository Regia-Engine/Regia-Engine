// SPDX-License-Identifier: MPL-2.0
//! The lockstep multiplayer pause (spec 124 § 8, ADR-11575): the pause records that ride the wire 7
//! control section of a frame body and `KIND_PAUSE_CTL` stream payloads, and the per-peer driver
//! that runs the deterministic [`PauseLedger`] from the frames.
//!
//! Every peer holds the world, so every peer runs the ledger (the deterministic-lockstep model:
//! only commands cross the wire and every peer steps the same commands on the same tick). The host
//! stamps its pause decisions into the frame of the step they take effect on; every peer applies a
//! frame's records on that frame's step and then steps the ledger, so every peer pauses and
//! resumes on the same step.
//!
//! A pause record is a [`ControlRecord`] of kind [`CONTROL_KIND_PAUSE`] whose bytes start with a
//! sub-tag:
//!
//! | sub-tag | body |
//! |---|---|
//! | 1 control input | flags `u8` (bit 0 host, bit 1 has seat), seat `u16` LE when bit 1, varint sequence, ctl tag `u8`, ctl body |
//! | 2 refusal (host to seat, stream only) | varint sequence, `u8` index into [`PauseRefusal::CODES`] |
//! | 3 policy hash (seat to host, stream only) | `u64` LE |
//! | 4 restart (frame only, the first frame of a re-host) | `u8` has-host, host seat `u16` LE when set |
//!
//! Ctl bodies: `Pause` a varint length (at most 96) and UTF-8 name; `Request` and `Resume` empty;
//! `Answer` a varint id and a `u8` accept; `Vote` a `u8`; `CancelRequest` a varint id;
//! `SetAdmins` a varint count (at most 32) and a `u16` LE per seat. `SetRoles` and `Load` are not
//! frame inputs (they carry tables a frame record has no room for): a peer sets them with the
//! policy. Every decoder is capped and returns an error for anything else.

use std::cell::Cell;
use std::collections::VecDeque;

use regia_rules::pause::{
    ActivePause, CountdownKind, IssuedCtl, PauseCtl, PauseEvent, PauseLedger, PausePhase, PausePolicy,
    PauseRefusal, PauseRoles,
};
use serde::{Deserialize, Serialize};

use super::wire::{CONTROL_KIND_PAUSE, ControlRecord, MAX_CONTROL_RECORD_BYTES};
use super::{LockstepError, MembershipChange, MembershipKind};
use crate::desync::DesyncHash;

/// Sub-tag of a control input record.
pub(crate) const SUB_CTL: u8 = 1;
/// Sub-tag of a refusal record (host to seat).
pub(crate) const SUB_REFUSAL: u8 = 2;
/// Sub-tag of a policy hash record (seat to host).
pub(crate) const SUB_POLICY: u8 = 3;
/// Sub-tag of a restart record (the first frame a new host builds, spec 124 § 8.5).
pub(crate) const SUB_RESTART: u8 = 4;

/// Longest pause banner name a record carries, bytes.
pub(crate) const MAX_NAME_BYTES: usize = 96;
/// Most admin seats a `SetAdmins` record carries.
pub(crate) const MAX_ADMINS: usize = 32;
/// Control inputs the host queues per seat before it refuses more (`pause_rate_limited`).
pub(crate) const MAX_QUEUED_PER_SEAT: usize = 8;
/// Whether the ledger's token bucket charges `ctl` (spec 124 § 13): every frame input but the
/// host-only tables.
pub(crate) fn rate_charged(ctl: &PauseCtl) -> bool {
    !matches!(
        ctl,
        PauseCtl::SetRoles(_) | PauseCtl::SetAdmins(_) | PauseCtl::Load(_)
    )
}

/// Version byte of the ledger's engine section in a catch-up.
pub(crate) const SECTION_VERSION: u8 = 1;
/// Per-tick `(tick, world ran, digest)` rows a driver keeps for the votes and replays.
const RING: usize = 1024;

/// The key of the vote hash mix (spec 124 § 8.3): "pause_lg" in ASCII.
const MIX_KEY: u64 = 0x7061_7573_655f_6c67;

/// The SplitMix64 finalizer (Steele, Lea and Flood 2014).
fn finalize(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// The vote hash of a world hash under a pause ledger digest: a keyed mix, so a peer whose ledger
/// diverged votes another hash than its peers even when its world agrees.
pub(crate) fn mix_vote_hash(world: u64, digest: u64) -> u64 {
    finalize(world ^ finalize(digest ^ MIX_KEY))
}

/// The subsystem row name of the pause ledger in the desync bundle (spec 124 § 8.3).
pub(crate) const SUBSYSTEM: &str = "pause_ledger";

/// A game's [`DesyncHash`] with the pause ledger folded in: the world hash is the keyed mix, the
/// subsystem rows lead with [`SUBSYSTEM`]. The game's own world hash is kept for the caller.
pub(crate) struct Mixed<'a, H: ?Sized> {
    pub(crate) inner: &'a H,
    pub(crate) digest: u64,
    pub(crate) plain: Cell<u64>,
}

impl<H: DesyncHash + ?Sized> DesyncHash for Mixed<'_, H> {
    fn world_hash(&self, tick: u64) -> u64 {
        let world = self.inner.world_hash(tick);
        self.plain.set(world);
        mix_vote_hash(world, self.digest)
    }

    fn subsystem_hashes(&self, tick: u64, out: &mut Vec<(&'static str, u64)>) {
        out.clear();
        out.push((SUBSYSTEM, self.digest));
        let mut inner = Vec::new();
        self.inner.subsystem_hashes(tick, &mut inner);
        out.extend(inner);
    }
}

/// One decoded pause record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PauseRecord {
    /// A control input with its issuer.
    Ctl(IssuedCtl),
    /// The host refused a seat's input before it reached a frame.
    Refusal {
        /// The input's sequence.
        sequence: u64,
        /// One of [`PauseRefusal::CODES`].
        code: &'static str,
    },
    /// The seat's policy hash.
    Policy(u64),
    /// A new host continues the match: an interrupted countdown restarts in full.
    Restart {
        /// The new host's seat.
        host: Option<u16>,
    },
}

fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let group = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(group);
            return;
        }
        out.push(group | 0x80);
    }
}

struct Cur<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Cur<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, at: 0 }
    }

    fn u8(&mut self) -> Result<u8, LockstepError> {
        let b = *self
            .bytes
            .get(self.at)
            .ok_or(LockstepError::Malformed("pause record cut short"))?;
        self.at += 1;
        Ok(b)
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], LockstepError> {
        let end = self
            .at
            .checked_add(n)
            .filter(|end| *end <= self.bytes.len())
            .ok_or(LockstepError::Malformed("pause record cut short"))?;
        let out = &self.bytes[self.at..end];
        self.at = end;
        Ok(out)
    }

    fn u16(&mut self) -> Result<u16, LockstepError> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn u64(&mut self) -> Result<u64, LockstepError> {
        let b = self.take(8)?;
        let mut a = [0u8; 8];
        a.copy_from_slice(b);
        Ok(u64::from_le_bytes(a))
    }

    fn varint(&mut self) -> Result<u64, LockstepError> {
        let mut v = 0u64;
        for shift in (0..64).step_by(7) {
            let b = self.u8()?;
            let group = u64::from(b & 0x7f);
            if shift == 63 && group > 1 {
                return Err(LockstepError::Malformed("pause record varint too long"));
            }
            v |= group << shift;
            if b & 0x80 == 0 {
                return Ok(v);
            }
        }
        Err(LockstepError::Malformed("pause record varint too long"))
    }

    fn bool(&mut self) -> Result<bool, LockstepError> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(LockstepError::Malformed("pause record flag not 0 or 1")),
        }
    }

    fn end(&self) -> Result<(), LockstepError> {
        if self.at == self.bytes.len() {
            Ok(())
        } else {
            Err(LockstepError::Malformed("pause record has trailing bytes"))
        }
    }
}

fn id_of(v: u64) -> Result<u32, LockstepError> {
    u32::try_from(v).map_err(|_| LockstepError::Malformed("pause record id past u32"))
}

/// The record's bytes; `None` for an input a frame record cannot carry (`SetRoles`, `Load`) or one
/// past [`MAX_CONTROL_RECORD_BYTES`].
pub(crate) fn encode_record(record: &PauseRecord) -> Option<ControlRecord> {
    let mut out = Vec::new();
    match record {
        PauseRecord::Ctl(issued) => {
            out.push(SUB_CTL);
            let flags = u8::from(issued.host) | (u8::from(issued.seat.is_some()) << 1);
            out.push(flags);
            if let Some(seat) = issued.seat {
                out.extend_from_slice(&seat.to_le_bytes());
            }
            put_varint(&mut out, issued.sequence);
            out.push(issued.ctl.kind_tag());
            match &issued.ctl {
                PauseCtl::Pause { name } => {
                    let mut cut = name.len().min(MAX_NAME_BYTES);
                    while !name.is_char_boundary(cut) {
                        cut -= 1;
                    }
                    put_varint(&mut out, cut as u64);
                    out.extend_from_slice(&name.as_bytes()[..cut]);
                }
                PauseCtl::Request | PauseCtl::Resume => {}
                PauseCtl::Answer { id, accept } => {
                    put_varint(&mut out, u64::from(*id));
                    out.push(u8::from(*accept));
                }
                PauseCtl::Vote { yes } => out.push(u8::from(*yes)),
                PauseCtl::CancelRequest { id } => put_varint(&mut out, u64::from(*id)),
                PauseCtl::SetAdmins(seats) => {
                    let n = seats.len().min(MAX_ADMINS);
                    put_varint(&mut out, n as u64);
                    for seat in &seats[..n] {
                        out.extend_from_slice(&seat.to_le_bytes());
                    }
                }
                PauseCtl::SetRoles(_) | PauseCtl::Load(_) => return None,
            }
        }
        PauseRecord::Refusal { sequence, code } => {
            out.push(SUB_REFUSAL);
            put_varint(&mut out, *sequence);
            let index = PauseRefusal::CODES.iter().position(|c| c == code)?;
            out.push(u8::try_from(index).ok()?);
        }
        PauseRecord::Policy(hash) => {
            out.push(SUB_POLICY);
            out.extend_from_slice(&hash.to_le_bytes());
        }
        PauseRecord::Restart { host } => {
            out.push(SUB_RESTART);
            out.push(u8::from(host.is_some()));
            if let Some(host) = host {
                out.extend_from_slice(&host.to_le_bytes());
            }
        }
    }
    (out.len() <= MAX_CONTROL_RECORD_BYTES).then_some(ControlRecord {
        kind: CONTROL_KIND_PAUSE,
        bytes: out,
    })
}

/// Reads one pause record (kind [`CONTROL_KIND_PAUSE`]); never panics.
pub(crate) fn decode_record(record: &ControlRecord) -> Result<PauseRecord, LockstepError> {
    if record.kind != CONTROL_KIND_PAUSE {
        return Err(LockstepError::Malformed("not a pause record"));
    }
    if record.bytes.len() > MAX_CONTROL_RECORD_BYTES {
        return Err(LockstepError::Malformed("pause record too long"));
    }
    let mut c = Cur::new(&record.bytes);
    let out = match c.u8()? {
        SUB_CTL => {
            let flags = c.u8()?;
            if flags & !0b11 != 0 {
                return Err(LockstepError::Malformed("pause record flags"));
            }
            let seat = if flags & 0b10 != 0 { Some(c.u16()?) } else { None };
            let sequence = c.varint()?;
            let ctl = match c.u8()? {
                0 => {
                    let len = c.varint()?;
                    if len > MAX_NAME_BYTES as u64 {
                        return Err(LockstepError::Malformed("pause name too long"));
                    }
                    let bytes = c.take(len as usize)?;
                    let name = std::str::from_utf8(bytes)
                        .map_err(|_| LockstepError::Malformed("pause name not UTF-8"))?;
                    PauseCtl::Pause {
                        name: name.to_owned(),
                    }
                }
                1 => PauseCtl::Request,
                2 => PauseCtl::Answer {
                    id: id_of(c.varint()?)?,
                    accept: c.bool()?,
                },
                3 => PauseCtl::Vote { yes: c.bool()? },
                4 => PauseCtl::Resume,
                5 => PauseCtl::CancelRequest {
                    id: id_of(c.varint()?)?,
                },
                7 => {
                    let n = c.varint()?;
                    if n > MAX_ADMINS as u64 {
                        return Err(LockstepError::Malformed("pause admins past the cap"));
                    }
                    let mut seats = Vec::with_capacity(n as usize);
                    for _ in 0..n {
                        seats.push(c.u16()?);
                    }
                    PauseCtl::SetAdmins(seats)
                }
                _ => return Err(LockstepError::Malformed("pause ctl tag")),
            };
            PauseRecord::Ctl(IssuedCtl {
                seat,
                host: flags & 1 != 0,
                sequence,
                ctl,
            })
        }
        SUB_REFUSAL => {
            let sequence = c.varint()?;
            let code = PauseRefusal::CODES
                .get(usize::from(c.u8()?))
                .copied()
                .ok_or(LockstepError::Malformed("pause refusal code"))?;
            PauseRecord::Refusal { sequence, code }
        }
        SUB_POLICY => PauseRecord::Policy(c.u64()?),
        SUB_RESTART => {
            let host = if c.bool()? { Some(c.u16()?) } else { None };
            PauseRecord::Restart { host }
        }
        _ => return Err(LockstepError::Malformed("pause record sub-tag")),
    };
    c.end()?;
    Ok(out)
}

/// The events that move a game following `old`'s phase to `new`'s, for a ledger a repair
/// replaced (spec 124 § 8.3): the frames the replaced ledger was rolled through were handed out
/// already, so their events are not raised again; the game is told the phase it now holds
/// instead. A pause it did not hold is a `Paused`; a countdown is a `CountdownStarted` for the
/// ticks left (after the `Paused` when that pause is new to it); a run where it was frozen is a
/// `Resumed` at the ledger's world tick. The same phase raises nothing.
pub(crate) fn restate_phase(old: &PauseLedger, new: &PauseLedger) -> Vec<PauseEvent> {
    fn paused(pause: &ActivePause) -> PauseEvent {
        PauseEvent::Paused {
            id: pause.id,
            kind: pause.kind.clone(),
            charged: pause.charged,
            by_name: pause.by_name.clone(),
            at_world_tick: pause.at_world_tick,
        }
    }
    let held = |id: u32| match &old.phase {
        PausePhase::Paused { pause } | PausePhase::Countdown { pause, .. } => pause.id == id,
        PausePhase::Running { .. } => false,
    };
    if old.phase == new.phase {
        return Vec::new();
    }
    match &new.phase {
        PausePhase::Paused { pause } => vec![paused(pause)],
        PausePhase::Countdown {
            pause,
            kind,
            ends_ctl,
        } => {
            let mut out = Vec::new();
            if !held(pause.id) {
                out.push(paused(pause));
            }
            out.push(PauseEvent::CountdownStarted {
                kind: *kind,
                ticks: ends_ctl.saturating_sub(new.ctl_tick),
            });
            out
        }
        PausePhase::Running { .. } => match &old.phase {
            PausePhase::Running { .. } => Vec::new(),
            PausePhase::Paused { .. } | PausePhase::Countdown { .. } => vec![PauseEvent::Resumed {
                at_world_tick: new.world_tick,
                next_world_tick: new.world_tick.saturating_add(1),
            }],
        },
    }
}

/// What a peer shows of its pause driver ([`super::LockstepStatus::pause`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockstepPauseStatus {
    /// `running`, `paused` or `countdown`.
    pub phase: String,
    /// The last frame tick (control step) the ledger stepped on.
    pub step: u64,
    /// The ledger's digest (spec 124 § 6.3), folded into the vote hash.
    pub ledger_digest: u64,
}

/// The ledger and what the frames told it, as a catch-up's engine section carries it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Saved {
    ledger: PauseLedger,
    policy_hash: u64,
    world_steps: u64,
    last_tick: Option<u64>,
    last_world_tick: Option<u64>,
}

/// One peer's pause ledger, stepped from the frames (spec 124 § 8.1).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct LockstepPause {
    saved: Saved,
    /// Whether the world stepped on the last frame.
    last_ran: bool,
    /// `(tick, world ran, digest after the tick)`, oldest first.
    ring: VecDeque<(u64, bool, u64)>,
}

impl LockstepPause {
    /// A running ledger under `policy` resolved at `tick_hz`, with the role table.
    pub(crate) fn new(policy: &PausePolicy, tick_hz: u32, roles: PauseRoles) -> Self {
        let mut ledger = PauseLedger::new(policy.resolve(tick_hz));
        ledger.roles = roles.capped();
        Self {
            saved: Saved {
                ledger,
                policy_hash: policy.hash(),
                world_steps: 0,
                last_tick: None,
                last_world_tick: None,
            },
            last_ran: true,
            ring: VecDeque::new(),
        }
    }

    /// The ledger.
    pub(crate) fn ledger(&self) -> &PauseLedger {
        &self.saved.ledger
    }

    /// The ledger, for a test hook that corrupts it.
    #[cfg(test)]
    pub(crate) fn ledger_mut(&mut self) -> &mut PauseLedger {
        &mut self.saved.ledger
    }

    /// The policy hash the peer was set up with.
    pub(crate) fn policy_hash(&self) -> u64 {
        self.saved.policy_hash
    }

    /// Whether the world stepped on the last frame (`true` before the first).
    pub(crate) fn last_ran(&self) -> bool {
        self.last_ran
    }

    /// Whether the world stepped on `tick`, while the driver still holds it.
    pub(crate) fn ran_on(&self, tick: u64) -> Option<bool> {
        self.ring.iter().rev().find(|row| row.0 == tick).map(|row| row.1)
    }

    /// The ledger's digest after `tick`: the ring's row, else the current digest (a tick past the
    /// ring's front, or one the driver did not step: the state a catch-up loaded).
    pub(crate) fn digest_at(&self, tick: u64) -> u64 {
        self.ring
            .iter()
            .rev()
            .find(|row| row.0 == tick)
            .map_or_else(|| self.saved.ledger.digest(), |row| row.2)
    }

    /// The vote hash of `world` at `tick`.
    pub(crate) fn mix(&self, tick: u64, world: u64) -> u64 {
        mix_vote_hash(world, self.digest_at(tick))
    }

    /// The last frame stepped (`None` before the first).
    pub(crate) fn last_tick(&self) -> Option<u64> {
        self.saved.last_tick
    }

    /// The ledger's events since the last drain.
    pub(crate) fn drain_events(&mut self) -> Vec<PauseEvent> {
        self.saved.ledger.drain_events()
    }

    /// The status row.
    pub(crate) fn status(&self) -> LockstepPauseStatus {
        let ledger = &self.saved.ledger;
        LockstepPauseStatus {
            phase: match ledger.phase {
                PausePhase::Running { .. } => "running",
                PausePhase::Paused { .. } => "paused",
                PausePhase::Countdown { .. } => "countdown",
            }
            .to_owned(),
            step: self.saved.last_tick.unwrap_or(0),
            ledger_digest: ledger.digest(),
        }
    }

    /// Steps one frame: its membership, then its pause records in the frame's order, then the
    /// ledger. Returns whether the world steps this frame (spec 124 § 8.1: only in `Running`).
    /// A frame the driver already stepped is not stepped again.
    pub(crate) fn on_frame(
        &mut self,
        tick: u64,
        membership: &[MembershipChange],
        control: &[ControlRecord],
    ) -> bool {
        if self.saved.last_tick.is_some_and(|last| tick <= last) {
            return self.ran_on(tick).unwrap_or(self.last_ran);
        }
        let ledger = &mut self.saved.ledger;
        for change in membership {
            match change.kind {
                MembershipKind::Join => {
                    ledger.connected.insert(change.seat.0);
                }
                MembershipKind::Leave => ledger.seat_left(change.seat.0),
            }
        }
        let mut inputs = Vec::new();
        for record in control.iter().filter(|r| r.kind == CONTROL_KIND_PAUSE) {
            match decode_record(record) {
                Ok(PauseRecord::Ctl(issued)) => inputs.push(issued),
                Ok(PauseRecord::Restart { host }) => {
                    if host.is_some() {
                        ledger.roles.host = host;
                    }
                    // A countdown the host loss interrupted restarts in full (spec 124 § 8.5).
                    let resume_ticks = ledger.policy.countdown.resume_ticks;
                    let timeout_ticks = ledger.policy.countdown.timeout_ticks;
                    if let PausePhase::Countdown { kind, ends_ctl, .. } = &mut ledger.phase {
                        let full = match kind {
                            CountdownKind::Resume { .. } => resume_ticks,
                            _ => timeout_ticks,
                        };
                        *ends_ctl = tick.saturating_add(full);
                    }
                }
                // The host stamps only these two; anything else in a frame is skipped the same
                // way on every peer.
                Ok(_) | Err(_) => {}
            }
        }
        // The agreed tick a pause records: the last world tick stepped (spec 124 § 6.2).
        ledger.world_tick = self.saved.last_world_tick.unwrap_or(0);
        let step = ledger.step(tick, &mut inputs, true);
        let digest = ledger.digest();
        if step.world_steps {
            self.saved.world_steps += 1;
            self.saved.last_world_tick = Some(tick);
        }
        self.saved.last_tick = Some(tick);
        self.last_ran = step.world_steps;
        if self.ring.len() >= RING {
            self.ring.pop_front();
        }
        self.ring.push_back((tick, step.world_steps, digest));
        step.world_steps
    }

    /// The engine section a catch-up carries (kind [`CONTROL_KIND_PAUSE`]): a version byte and the
    /// driver's state. `None` if it does not encode.
    pub(crate) fn to_section(&self) -> Option<ControlRecord> {
        let mut bytes = vec![SECTION_VERSION];
        bytes.extend(postcard::to_allocvec(&self.saved).ok()?);
        Some(ControlRecord {
            kind: CONTROL_KIND_PAUSE,
            bytes,
        })
    }

    /// Loads the driver a catch-up carried; the policy hash must be the peer's own.
    pub(crate) fn from_section(bytes: &[u8], policy_hash: u64) -> Result<Self, LockstepError> {
        let (version, rest) = bytes
            .split_first()
            .ok_or(LockstepError::Malformed("pause section empty"))?;
        if *version != SECTION_VERSION {
            return Err(LockstepError::Malformed("pause section version"));
        }
        let saved: Saved = postcard::from_bytes(rest)
            .map_err(|_| LockstepError::Malformed("pause section does not decode"))?;
        if saved.policy_hash != policy_hash {
            return Err(LockstepError::Malformed("pause_policy_mismatch"));
        }
        let last_ran = matches!(saved.ledger.phase, PausePhase::Running { .. });
        let mut out = Self {
            saved,
            last_ran,
            ring: VecDeque::new(),
        };
        out.saved.ledger.roles = out.saved.ledger.roles.capped();
        if let Some(tick) = out.saved.last_tick {
            out.ring.push_back((tick, last_ran, out.saved.ledger.digest()));
        }
        Ok(out)
    }
}

/// One item of the `net.pause_frames` selector 6 chunk: decodes `bytes` as a pause record, else as
/// a ledger section (under the network default policy), and encodes what decoded again. A decoded
/// record must decode back to itself. Untrusted bytes: an error, never a panic.
pub(crate) fn fuzz_records(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let record = ControlRecord {
        kind: CONTROL_KIND_PAUSE,
        bytes: bytes.to_vec(),
    };
    if let Ok(decoded) = decode_record(&record) {
        let again = encode_record(&decoded).ok_or("a decoded pause record does not encode")?;
        let back = decode_record(&again).map_err(|e| format!("re-encoded pause record: {e}"))?;
        if back != decoded {
            return Err("pause record round trip".into());
        }
        return Ok(again.bytes);
    }
    let policy = PausePolicy::network_default();
    let driver = LockstepPause::from_section(bytes, policy.hash()).map_err(|e| e.to_string())?;
    let again = driver
        .to_section()
        .ok_or("a loaded ledger section does not encode")?;
    let back = LockstepPause::from_section(&again.bytes, policy.hash()).map_err(|e| e.to_string())?;
    if back.ledger().digest() != driver.ledger().digest() {
        return Err("ledger section round trip".into());
    }
    Ok(again.bytes)
}

/// Items one selector 6 chunk carries at most.
const FUZZ_MAX_ITEMS: usize = 32;

/// The `net.pause_frames` selector 6 chunk (spec 124 § 17): `count u8 (1..=32)` and that many
/// items, `length u16 (little-endian) | bytes`, each a pause record or a ledger section
/// ([`fuzz_records`]). Re-encoded into the same framing.
pub(crate) fn fuzz_records_chunk(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let (&count, mut rest) = bytes.split_first().ok_or("item count cut")?;
    if count == 0 || usize::from(count) > FUZZ_MAX_ITEMS {
        return Err(format!("item count {count}"));
    }
    let mut out = vec![count];
    for _ in 0..count {
        let (len, tail) = rest.split_first_chunk::<2>().ok_or("item length cut")?;
        let len = usize::from(u16::from_le_bytes(*len));
        let item = tail.get(..len).ok_or("item past the chunk")?;
        let again = fuzz_records(item)?;
        let again_len = u16::try_from(again.len()).map_err(|_| "item too long")?;
        out.extend_from_slice(&again_len.to_le_bytes());
        out.extend_from_slice(&again);
        rest = &tail[len..];
    }
    if !rest.is_empty() {
        return Err("bytes after the last item".into());
    }
    Ok(out)
}

/// The selector 6 fixture: every record of [`fuzz_records_fixture`] in [`fuzz_records_chunk`]'s
/// framing.
pub(crate) fn fuzz_records_chunk_fixture() -> Vec<u8> {
    let items = fuzz_records_fixture();
    let mut out = vec![u8::try_from(items.len()).unwrap_or(0)];
    for item in items {
        let len = u16::try_from(item.len()).unwrap_or(0);
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&item[..usize::from(len)]);
    }
    out
}

/// A fixed input for the selector: one record of every sub-tag, joined.
pub(crate) fn fuzz_records_fixture() -> Vec<Vec<u8>> {
    let records = [
        PauseRecord::Ctl(IssuedCtl::seat(
            3,
            7,
            PauseCtl::Pause {
                name: "ada".to_owned(),
            },
        )),
        PauseRecord::Ctl(IssuedCtl::host(1, PauseCtl::Resume)),
        PauseRecord::Ctl(IssuedCtl::seat(2, 9, PauseCtl::Answer { id: 4, accept: true })),
        PauseRecord::Ctl(IssuedCtl::seat(2, 10, PauseCtl::SetAdmins(vec![1, 2]))),
        PauseRecord::Refusal {
            sequence: 5,
            code: "pause_rate_limited",
        },
        PauseRecord::Policy(0x1234_5678),
        PauseRecord::Restart { host: Some(1) },
    ];
    let mut out: Vec<Vec<u8>> = records
        .iter()
        .filter_map(encode_record)
        .map(|r| r.bytes)
        .collect();
    let driver = LockstepPause::new(&PausePolicy::network_default(), 60, PauseRoles::default());
    if let Some(section) = driver.to_section() {
        out.push(section.bytes);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_record_round_trips_and_cut_records_never_panic() {
        let mut fixture = fuzz_records_fixture();
        let section = fixture.pop().expect("the section is last");
        assert!(LockstepPause::from_section(&section, PausePolicy::network_default().hash()).is_ok());
        for cut in 0..section.len() {
            let _ = fuzz_records(&section[..cut]);
        }
        for bytes in fixture {
            let record = ControlRecord {
                kind: CONTROL_KIND_PAUSE,
                bytes: bytes.clone(),
            };
            let decoded = decode_record(&record).expect("decodes");
            assert_eq!(encode_record(&decoded).expect("encodes").bytes, bytes);
            for cut in 0..bytes.len() {
                let _ = decode_record(&ControlRecord {
                    kind: CONTROL_KIND_PAUSE,
                    bytes: bytes[..cut].to_vec(),
                });
                let _ = fuzz_records(&bytes[..cut]);
            }
        }
    }

    #[test]
    fn tables_are_not_frame_records_and_long_names_are_cut() {
        let roles = PauseCtl::SetRoles(PauseRoles::default());
        assert!(encode_record(&PauseRecord::Ctl(IssuedCtl::host(1, roles))).is_none());
        let long = "é".repeat(80);
        let rec = encode_record(&PauseRecord::Ctl(IssuedCtl::seat(
            1,
            1,
            PauseCtl::Pause { name: long },
        )))
        .expect("encodes");
        assert!(rec.bytes.len() <= MAX_CONTROL_RECORD_BYTES);
        let PauseRecord::Ctl(back) = decode_record(&rec).expect("decodes") else {
            panic!("a ctl record");
        };
        let PauseCtl::Pause { name } = back.ctl else {
            panic!("a pause");
        };
        assert_eq!(name.len(), MAX_NAME_BYTES);
    }

    #[test]
    fn the_section_round_trips_and_refuses_another_policy() {
        let policy = PausePolicy::network_default();
        let mut driver = LockstepPause::new(&policy, 60, PauseRoles::default());
        driver.on_frame(0, &[], &[]);
        let section = driver.to_section().expect("encodes");
        let back = LockstepPause::from_section(&section.bytes, policy.hash()).expect("loads");
        assert_eq!(back.ledger().digest(), driver.ledger().digest());
        assert!(LockstepPause::from_section(&section.bytes, policy.hash() ^ 1).is_err());
    }
}
