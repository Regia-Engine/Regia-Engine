// SPDX-License-Identifier: MPL-2.0
//! Lockstep start-from-save (spec 123 § 6 and § 8, ADR-10403).
//!
//! The start record rides an existing catch-up as opaque state bytes. The wire kinds and the
//! frame layout are unchanged. A late join that is not a start still carries raw world bytes.

use serde::{Deserialize, Serialize};

use super::SeatId;
use super::quorum::Voter;
use crate::match_save::{
    ChainLink, ContentCheck, MatchSaveError, MatchSaveHeader, MatchSaveWriter, SaveKind, SaveMeta,
    SeatPolicy, SeatRecord, StateCheck,
};

/// Where an AI seat's inputs are produced (spec 123 § 8). [`Self::HostInputs`] is the default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AiPlacement {
    /// The host runs the AI as an in-process seat and puts its input in the frames.
    #[default]
    HostInputs,
    /// The frame carries one seat-control command at an agreed tick. The game's simulation runs
    /// the AI.
    InSim,
}

/// One occupant restored when a lockstep match starts from a save.
///
/// `ai` is `None` for a human. Humans on the new host have new identities; the saved identity is
/// the one the save recorded, and the game decides who sits down.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartOccupant {
    /// Seat id.
    pub seat: u16,
    /// `None` is a human. `Some` is an AI seat kept on the host.
    pub ai: Option<AiPlacement>,
    /// Display name.
    pub name: String,
    /// 16-byte identity hash from the save.
    pub identity: [u8; 16],
    /// AI profile id, empty for a human.
    pub profile: String,
}

/// What the host needs to open a match on a lockstep save (spec 123 § 6.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartFromSave {
    /// Save id (the BLAKE3 of the file).
    pub save_id: [u8; 32],
    /// Stepped tick `T` the save was taken at.
    pub tick: u64,
    /// World bytes a catch-up would carry for tick `T`.
    pub world: Vec<u8>,
    /// `WorldHash` stored in the save. Seats vote this value.
    pub state_check: u64,
    /// Occupants already in the world at `T`. The first frame does not re-join them.
    pub occupants: Vec<StartOccupant>,
    /// Opaque role patch from the game. Applied by the game after the vote, so the
    /// voted hash is the world before the patch. Tests pass an empty patch.
    pub role_patch: Vec<u8>,
    /// Host clock, milliseconds, at which tick `T + 1` is due.
    pub now_ms: u64,
}

/// The start record a seat took out of a catch-up (spec 123 § 6.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartTaken {
    /// Saved tick `T`.
    pub tick: u64,
    /// Save id.
    pub save_id: [u8; 32],
    /// World bytes, without the start envelope.
    pub world: Vec<u8>,
    /// Opaque role patch. The game applies it after the hashes agree.
    pub role_patch: Vec<u8>,
    /// Occupants named in the envelope.
    pub occupants: Vec<StartOccupant>,
    /// Countdown length, ticks. This is the host's configured input delay, not the saved delay.
    pub delay: u16,
    /// Low 64 bits of the record tag. The seat sends it with its world-hash vote.
    pub record_tag: u64,
}

/// Pieces of a lockstep match save. The container version stays 1 (ADR-10372).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockstepSaveParts {
    /// Header. `kind`, `tick` and `state_check` are overwritten from the other fields.
    pub header: MatchSaveHeader,
    /// World bytes.
    pub world: Vec<u8>,
    /// World hash at `tick`.
    pub world_hash: u64,
    /// Saved tick.
    pub tick: u64,
    /// Input delay recorded in the header. The next session's countdown uses its own config.
    pub delay: u16,
    /// Seat table. May be empty.
    pub seats: Vec<SeatRecord>,
    /// Frames built past `tick`, stored and not replayed on load (spec 123 § 6.2 step 4).
    pub pending_frames: Vec<(u64, Vec<u8>)>,
    /// Whether a checkpoint corroborated `world_hash`. A save taken off a checkpoint is `false`.
    pub corroborated: bool,
}

/// Revote round that carries the start-record tag while the start gate is closed.
///
/// Round 1 is the self-check revote once a checkpoint exists. At saved tick `T`, before frame
/// `T + 1` is built, no checkpoint is open, so the host treats round 1 at that tick as the record
/// tag and does not hand it to the quorum. The decoder accepts only rounds 1 and 2; a new round
/// would be a wire change.
pub(crate) const START_RECORD_ROUND: u8 = 1;

const ENVELOPE_MAGIC: &[u8; 4] = b"RLSS";
const ENVELOPE_VERSION: u16 = 1;

#[derive(Debug, Serialize, Deserialize)]
struct OccWire {
    seat: u16,
    placement: u8,
    name: String,
    identity: [u8; 16],
    profile: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct LockstepNote {
    corroborated: bool,
}

/// Vote state for one start. Crate-private: the host stores it.
#[derive(Debug)]
pub(crate) struct StartGate {
    pub(crate) tick: u64,
    pub(crate) state_check: u64,
    pub(crate) record_tag: u64,
    pub(crate) save_id: [u8; 32],
    pub(crate) role_patch: Vec<u8>,
    pub(crate) envelope: Vec<u8>,
    pub(crate) countdown_through: u64,
    pub(crate) world_votes: std::collections::BTreeMap<Voter, u64>,
    pub(crate) record_votes: std::collections::BTreeMap<Voter, u64>,
    pub(crate) open: bool,
    pub(crate) failed: bool,
    pub(crate) reloaded: std::collections::BTreeSet<SeatId>,
    /// Host clock, milliseconds, past which a start still not agreed is refused (RF-025).
    pub(crate) deadline_ms: u64,
    /// The refusal was the deadline, not a lost vote.
    pub(crate) timed_out: bool,
}

/// A header for a lockstep save. `tick_hz` of 0 is stored as 60. Other header fields are empty
/// defaults the container accepts.
pub fn prepare_lockstep_header(tick: u64, tick_hz: u16, game_id: &str, label: &str) -> MatchSaveHeader {
    MatchSaveHeader {
        game_id: game_id.to_owned(),
        game_version: "0.8.0".to_owned(),
        sim_tag: *b"LOCKSTEP",
        sim_version: 1,
        content: ContentCheck {
            content_hash: [0; 32],
            level: String::new(),
            ruleset: String::new(),
            ruleset_hash: [0; 32],
        },
        engine_version: "0.8.0".to_owned(),
        kind: SaveKind::Lockstep { delay: 0 },
        chain: ChainLink {
            match_id: [0; 16],
            salt: [0; 32],
            session_index: 0,
            parent: None,
            log: None,
            migrated_from: None,
        },
        tick,
        tick_hz: if tick_hz == 0 { 60 } else { tick_hz },
        state_check: StateCheck::WorldHash(0),
        paused: None,
        seat_policy: SeatPolicy::default(),
        meta: SaveMeta {
            written_unix_s: 0,
            label: label.to_owned(),
            play_ticks: tick,
        },
    }
}

/// Encodes a lockstep save. Pending frames are written and are not a replay input.
pub fn write_lockstep_save(parts: &LockstepSaveParts) -> Result<Vec<u8>, MatchSaveError> {
    let mut header = parts.header.clone();
    header.kind = SaveKind::Lockstep { delay: parts.delay };
    header.tick = parts.tick;
    header.state_check = StateCheck::WorldHash(parts.world_hash);
    if header.tick_hz == 0 {
        header.tick_hz = 60;
    }
    let mut writer = MatchSaveWriter::new(header);
    writer.set_world(1, parts.world.clone())?;
    writer.set_seats(1, &parts.seats)?;
    writer.set_pending(1, encode_pending(&parts.pending_frames))?;
    let note = postcard::to_stdvec(&LockstepNote {
        corroborated: parts.corroborated,
    })
    .map_err(|err| MatchSaveError::Corrupt {
        what: err.to_string(),
        field: Some("game:lockstep".to_owned()),
    })?;
    writer.set_game("lockstep", 1, note)?;
    writer.to_bytes()
}

/// `corroborated` from a `game:lockstep` section body. A missing or damaged body is `false`.
pub fn read_lockstep_corroborated(body: &[u8]) -> bool {
    postcard::from_bytes::<LockstepNote>(body)
        .map(|note| note.corroborated)
        .unwrap_or(false)
}

pub(crate) fn encode_pending(frames: &[(u64, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    let count = u32::try_from(frames.len()).unwrap_or(u32::MAX);
    out.extend_from_slice(&count.to_le_bytes());
    for (tick, body) in frames.iter().take(count as usize) {
        out.extend_from_slice(&tick.to_le_bytes());
        let len = u32::try_from(body.len()).unwrap_or(u32::MAX);
        out.extend_from_slice(&len.to_le_bytes());
        let take = len as usize;
        out.extend_from_slice(&body[..take.min(body.len())]);
    }
    out
}

/// Frames in a lockstep save's pending section.
///
/// A start drops these frames (spec 123 § 6.2 step 4). A truncated body returns the frames
/// that were complete.
pub fn decode_pending(body: &[u8]) -> Vec<(u64, Vec<u8>)> {
    if body.len() < 4 {
        return Vec::new();
    }
    let count = u32::from_le_bytes([body[0], body[1], body[2], body[3]]);
    let mut out = Vec::new();
    let mut at = 4usize;
    let mut left = count;
    while left > 0 {
        left -= 1;
        if at + 12 > body.len() {
            break;
        }
        let mut tick_bytes = [0u8; 8];
        tick_bytes.copy_from_slice(&body[at..at + 8]);
        let tick = u64::from_le_bytes(tick_bytes);
        at += 8;
        let mut len_bytes = [0u8; 4];
        len_bytes.copy_from_slice(&body[at..at + 4]);
        let len = u32::from_le_bytes(len_bytes) as usize;
        at += 4;
        if at + len > body.len() {
            break;
        }
        out.push((tick, body[at..at + len].to_vec()));
        at += len;
    }
    out
}

fn placement_byte(ai: Option<AiPlacement>) -> u8 {
    match ai {
        None => 0,
        Some(AiPlacement::HostInputs) => 1,
        Some(AiPlacement::InSim) => 2,
    }
}

/// `Some(human or placement)` for a version-1 byte. Any other byte is a placement this build
/// does not know, and the record must not be read as `InSim` (ADR-10483).
fn placement_from_byte(byte: u8) -> Option<Option<AiPlacement>> {
    match byte {
        0 => Some(None),
        1 => Some(Some(AiPlacement::HostInputs)),
        2 => Some(Some(AiPlacement::InSim)),
        _ => None,
    }
}

fn occ_wires(occupants: &[StartOccupant]) -> Vec<OccWire> {
    occupants
        .iter()
        .map(|occ| OccWire {
            seat: occ.seat,
            placement: placement_byte(occ.ai),
            name: occ.name.clone(),
            identity: occ.identity,
            profile: occ.profile.clone(),
        })
        .collect()
}

fn occupants_from_wires(wires: Vec<OccWire>) -> Option<Vec<StartOccupant>> {
    let mut out = Vec::with_capacity(wires.len());
    for wire in wires {
        out.push(StartOccupant {
            seat: wire.seat,
            ai: placement_from_byte(wire.placement)?,
            name: wire.name,
            identity: wire.identity,
            profile: wire.profile,
        });
    }
    Some(out)
}

/// A start envelope whose version this build does not read.
///
/// A raw world (no `RLSS` magic) is `false`: that catch-up is still world bytes. Magic plus a
/// version other than 1 is a start record, and it must not be handed out as a world (ADR-10483).
pub(crate) fn unreadable_start_envelope(bytes: &[u8]) -> bool {
    if bytes.len() < 6 || &bytes[0..4] != ENVELOPE_MAGIC {
        return false;
    }
    let version = u16::from_le_bytes([bytes[4], bytes[5]]);
    version != ENVELOPE_VERSION
}

pub(crate) fn record_tag(save_id: &[u8; 32], tick: u64, occupants: &[u8], patch: &[u8]) -> u64 {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"regia.lockstep.start");
    hasher.update(save_id);
    hasher.update(&tick.to_le_bytes());
    hasher.update(occupants);
    hasher.update(patch);
    let hash = hasher.finalize();
    let bytes = hash.as_bytes();
    u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ])
}

/// Catch-up state bytes for a start. Existing late-join catch-ups stay raw world bytes.
pub(crate) fn encode_start_envelope(
    save_id: &[u8; 32],
    tick: u64,
    delay: u16,
    occupants: &[StartOccupant],
    patch: &[u8],
    world: &[u8],
) -> Result<(Vec<u8>, u64, Vec<u8>), super::LockstepError> {
    let wires = occ_wires(occupants);
    let occ_bytes = postcard::to_stdvec(&wires)
        .map_err(|_| super::LockstepError::Malformed("start occupants did not encode"))?;
    let tag = record_tag(save_id, tick, &occ_bytes, patch);
    let occ_len = u32::try_from(occ_bytes.len())
        .map_err(|_| super::LockstepError::Malformed("start occupants past the catch-up limit"))?;
    let patch_len = u32::try_from(patch.len())
        .map_err(|_| super::LockstepError::Malformed("role patch past the catch-up limit"))?;
    let mut out =
        Vec::with_capacity(4 + 2 + 32 + 8 + 2 + 4 + occ_bytes.len() + 4 + patch.len() + world.len());
    out.extend_from_slice(ENVELOPE_MAGIC);
    out.extend_from_slice(&ENVELOPE_VERSION.to_le_bytes());
    out.extend_from_slice(save_id);
    out.extend_from_slice(&tick.to_le_bytes());
    out.extend_from_slice(&delay.to_le_bytes());
    out.extend_from_slice(&occ_len.to_le_bytes());
    out.extend_from_slice(&occ_bytes);
    out.extend_from_slice(&patch_len.to_le_bytes());
    out.extend_from_slice(patch);
    out.extend_from_slice(world);
    Ok((out, tag, occ_bytes))
}

/// Splits a catch-up payload. `None` when it is not a start envelope (a raw world, or a damaged
/// record), when the version is not 1, or when an occupant placement byte is not 0, 1 or 2.
/// `head_tick` is the catch-up head's state tick.
pub(crate) fn decode_start_taken(head_tick: u64, bytes: &[u8]) -> Option<StartTaken> {
    if bytes.len() < 4 + 2 + 32 + 8 + 2 + 4 + 4 || &bytes[0..4] != ENVELOPE_MAGIC {
        return None;
    }
    let version = u16::from_le_bytes([bytes[4], bytes[5]]);
    if version != ENVELOPE_VERSION {
        return None;
    }
    let mut save_id = [0u8; 32];
    save_id.copy_from_slice(&bytes[6..38]);
    let mut tick_bytes = [0u8; 8];
    tick_bytes.copy_from_slice(&bytes[38..46]);
    let tick = u64::from_le_bytes(tick_bytes);
    if tick != head_tick {
        return None;
    }
    let delay = u16::from_le_bytes([bytes[46], bytes[47]]);
    let occ_len = u32::from_le_bytes([bytes[48], bytes[49], bytes[50], bytes[51]]) as usize;
    let occ_at: usize = 52;
    let occ_end = occ_at.checked_add(occ_len)?;
    if occ_end + 4 > bytes.len() {
        return None;
    }
    let occ_bytes = &bytes[occ_at..occ_end];
    let patch_len = u32::from_le_bytes([
        bytes[occ_end],
        bytes[occ_end + 1],
        bytes[occ_end + 2],
        bytes[occ_end + 3],
    ]) as usize;
    let patch_at = occ_end + 4;
    let patch_end = patch_at.checked_add(patch_len)?;
    if patch_end > bytes.len() {
        return None;
    }
    let wires: Vec<OccWire> = postcard::from_bytes(occ_bytes).ok()?;
    let occupants = occupants_from_wires(wires)?;
    let tag = record_tag(&save_id, tick, occ_bytes, &bytes[patch_at..patch_end]);
    Some(StartTaken {
        tick,
        save_id,
        world: bytes[patch_end..].to_vec(),
        role_patch: bytes[patch_at..patch_end].to_vec(),
        occupants,
        delay,
        record_tag: tag,
    })
}
