// SPDX-License-Identifier: MPL-2.0
//! The wire 7 reservations of the multiplayer pause (spec 124 § 17, ADR-10449).
//!
//! `regia_net` moves to wire 7 once in v0.8. This module holds the replication runtime's pause
//! frame: its tag ([`TAG_PAUSE`]), its record kinds ([`PauseRecordKind`]) and its envelope
//! ([`PauseFrame`]). The other reservations live with the codecs they extend: the lockstep frame
//! body's control section, the `KIND_PAUSE_CTL` stream payload and the catch-up's engine sections
//! (`crate::lockstep`, [`crate::lockstep::ControlRecord`]), the journal's control record
//! ([`crate::migration::encode_journal_control`]) and the spectator connection class in the
//! accept ([`crate::handshake::ConnectionClass`]).
//!
//! Only the envelopes are built here. A well-formed pause frame is read and counted, and nothing
//! acts on it yet: what each record means is the pause work items' (spec 124 § 7 and § 8), and they
//! fill these reservations inside wire 7, never a wire 8.
//!
//! **Pause frame** (both directions, the reliable-unordered class like `RUMSG`, so a stalled
//! replication stream never holds a pause back and the frame never touches `NetNode::tick`):
//!
//! ```text
//! u8      TAG_PAUSE (10)
//! varint  record count, 1 to MAX_PAUSE_RECORDS_PER_FRAME
//! per record:
//!   u8      kind: 0x01 State, 0x02 Ctl, 0x03 Refused, 0x04 Policy, 0x05 Roles, 0x06-0x0F reserved
//!   varint  length, at most the kind's cap (PauseRecordKind::max_bytes)
//!   bytes
//! ```
//!
//! The whole frame is at most [`MAX_PAUSE_FRAME_BYTES`]: one bridge part, because an unordered
//! stream does not keep a frame's parts in order (the rule `RUMSG` frames follow).

use crate::bits::{BitReader, BitWriter, DecodeError};

/// The replication runtime's pause frame tag (wire 7, spec 124 § 17). Tags 1-4, 7 and 9 are
/// `crate::runtime`'s, 5-6 `crate::predict`'s and 8 `crate::entropy::TAG_STATE_ENTROPY`.
pub const TAG_PAUSE: u8 = 10;
/// Records one pause frame carries at most.
pub const MAX_PAUSE_RECORDS_PER_FRAME: usize = 8;
/// The largest pause frame, bytes: one bridge part (`crate::bridge::FRAME_PART_BYTES`, 16 KiB;
/// a test pins the two equal).
pub const MAX_PAUSE_FRAME_BYTES: usize = 16 * 1024;
/// The largest `State` record body, bytes. Spec 124 § 17 caps a `State` at 16 KiB (256 budget
/// rows); the frame's tag, count, kind and length must fit beside it in one bridge part.
pub const MAX_PAUSE_STATE_BYTES: usize = MAX_PAUSE_FRAME_BYTES - 16;
/// The largest `Ctl` record body, bytes (spec 124 § 17).
pub const MAX_PAUSE_CTL_BYTES: usize = 128;
/// The largest `Refused` record body, bytes: a sequence and a lowercase code.
pub const MAX_PAUSE_REFUSED_BYTES: usize = 96;
/// The largest `Policy` record body, bytes: the resolved policy, its source, hash and mode.
pub const MAX_PAUSE_POLICY_BYTES: usize = 4 * 1024;
/// The largest `Roles` record body, bytes: the role table summary the Paused screen needs.
pub const MAX_PAUSE_ROLES_BYTES: usize = 4 * 1024;
/// The first and last reserved record kinds (later fills inside wire 7).
pub const PAUSE_RECORD_RESERVED: std::ops::RangeInclusive<u8> = 0x06..=0x0F;

/// The kind of one record of a pause frame (spec 124 § 17).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PauseRecordKind {
    /// Server to client: phase, pause, countdown, `at_world_tick`, `ctl_tick`, budget rows, open
    /// requests, vote and ledger digest. A receiver keeps the newest by its sequence.
    State,
    /// Client to server: one pause control with a client sequence.
    Ctl,
    /// Server to the issuer: the control's sequence and a refusal code.
    Refused,
    /// Server, at join and at match start: the resolved policy, its source, hash and mode.
    Policy,
    /// Server: the role table summary the Paused screen needs.
    Roles,
    /// A kind in [`PAUSE_RECORD_RESERVED`]: read, kept and not acted on.
    Reserved(u8),
}

impl PauseRecordKind {
    /// The kind byte.
    pub fn to_u8(self) -> u8 {
        match self {
            Self::State => 0x01,
            Self::Ctl => 0x02,
            Self::Refused => 0x03,
            Self::Policy => 0x04,
            Self::Roles => 0x05,
            Self::Reserved(k) => k,
        }
    }

    /// The kind of a kind byte; `None` outside 0x01 to 0x0F.
    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            0x01 => Self::State,
            0x02 => Self::Ctl,
            0x03 => Self::Refused,
            0x04 => Self::Policy,
            0x05 => Self::Roles,
            k if PAUSE_RECORD_RESERVED.contains(&k) => Self::Reserved(k),
            _ => return None,
        })
    }

    /// The largest body a record of this kind carries, bytes.
    pub fn max_bytes(self) -> usize {
        match self {
            Self::State | Self::Reserved(_) => MAX_PAUSE_STATE_BYTES,
            Self::Ctl => MAX_PAUSE_CTL_BYTES,
            Self::Refused => MAX_PAUSE_REFUSED_BYTES,
            Self::Policy => MAX_PAUSE_POLICY_BYTES,
            Self::Roles => MAX_PAUSE_ROLES_BYTES,
        }
    }

    /// Lowercase name for logs and the agent protocol.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::State => "state",
            Self::Ctl => "ctl",
            Self::Refused => "refused",
            Self::Policy => "policy",
            Self::Roles => "roles",
            Self::Reserved(_) => "reserved",
        }
    }
}

/// One record of a pause frame: its kind and its body (opaque here).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PauseRecord {
    /// What the body is.
    pub kind: PauseRecordKind,
    /// The body, at most [`PauseRecordKind::max_bytes`].
    pub body: Vec<u8>,
}

/// Why a pause frame cannot be written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PauseFrameError {
    /// No records, or more than [`MAX_PAUSE_RECORDS_PER_FRAME`].
    #[error("pause frame record count {0}")]
    RecordCount(usize),
    /// A reserved kind byte outside [`PAUSE_RECORD_RESERVED`].
    #[error("pause record kind {0:#04x}")]
    Kind(u8),
    /// A record body past its kind's cap.
    #[error("pause record of {len} bytes, cap {max}")]
    RecordTooLong {
        /// The body's length.
        len: usize,
        /// The kind's cap.
        max: usize,
    },
    /// The frame is longer than [`MAX_PAUSE_FRAME_BYTES`].
    #[error("pause frame of {0} bytes")]
    FrameTooLong(usize),
}

impl PauseFrameError {
    /// Stable lowercase code.
    pub fn code(self) -> &'static str {
        match self {
            Self::RecordCount(_) => "pause_frame_count",
            Self::Kind(_) => "pause_frame_kind",
            Self::RecordTooLong { .. } => "pause_frame_record_too_long",
            Self::FrameTooLong(_) => "pause_frame_too_long",
        }
    }
}

/// A pause frame: one to [`MAX_PAUSE_RECORDS_PER_FRAME`] records.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PauseFrame {
    /// The records, in order.
    pub records: Vec<PauseRecord>,
}

impl PauseFrame {
    /// The frame's bytes, starting with [`TAG_PAUSE`].
    pub fn encode(&self) -> Result<Vec<u8>, PauseFrameError> {
        let n = self.records.len();
        if n == 0 || n > MAX_PAUSE_RECORDS_PER_FRAME {
            return Err(PauseFrameError::RecordCount(n));
        }
        let mut w =
            BitWriter::with_capacity(8 + self.records.iter().map(|r| r.body.len() + 4).sum::<usize>());
        w.write_bits(u64::from(TAG_PAUSE), 8);
        w.write_varint(n as u64);
        for record in &self.records {
            let byte = record.kind.to_u8();
            if PauseRecordKind::from_u8(byte) != Some(record.kind) {
                return Err(PauseFrameError::Kind(byte));
            }
            let max = record.kind.max_bytes();
            if record.body.len() > max {
                return Err(PauseFrameError::RecordTooLong {
                    len: record.body.len(),
                    max,
                });
            }
            w.write_bits(u64::from(byte), 8);
            w.write_varint(record.body.len() as u64);
            w.write_bytes(&record.body);
        }
        let bytes = w.finish();
        if bytes.len() > MAX_PAUSE_FRAME_BYTES {
            return Err(PauseFrameError::FrameTooLong(bytes.len()));
        }
        Ok(bytes)
    }

    /// Reads a whole pause frame, tag included. Untrusted bytes: every length is checked against
    /// its cap and the buffer before anything is allocated, and nothing panics.
    pub fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
        if bytes.len() > MAX_PAUSE_FRAME_BYTES {
            return Err(DecodeError::TooLong {
                len: bytes.len(),
                max: MAX_PAUSE_FRAME_BYTES,
            });
        }
        let mut r = BitReader::new(bytes);
        if r.read_bits(8)? != u64::from(TAG_PAUSE) {
            return Err(DecodeError::Invalid("not a pause frame"));
        }
        Self::decode_after_tag(&mut r)
    }

    /// Reads the records after the tag; `r` must end with the frame.
    pub(crate) fn decode_after_tag(r: &mut BitReader<'_>) -> Result<Self, DecodeError> {
        let n = r.read_len(MAX_PAUSE_RECORDS_PER_FRAME)?;
        if n == 0 {
            return Err(DecodeError::Invalid("pause frame without records"));
        }
        let mut records = Vec::with_capacity(n);
        for _ in 0..n {
            let byte = r.read_bits(8)? as u8;
            let kind = PauseRecordKind::from_u8(byte).ok_or(DecodeError::Invalid("pause record kind"))?;
            let len = r.read_len(kind.max_bytes())?;
            if len.saturating_mul(8) > r.remaining_bits() {
                return Err(DecodeError::Invalid("pause record past the frame"));
            }
            records.push(PauseRecord {
                kind,
                body: r.read_bytes(len)?,
            });
        }
        // The frame is byte-aligned: nothing may follow the last record.
        if r.remaining_bits() != 0 {
            return Err(DecodeError::Invalid("trailing bytes after the pause frame"));
        }
        Ok(Self { records })
    }
}

/// Selectors of [`fuzz_reserved`]'s chunks, one per wire 7 reservation.
const FUZZ_SELECTORS: u8 = 8;
/// The first bytes of a [`fuzz_reserved`] input.
const FUZZ_MAGIC: [u8; 4] = *b"RGW7";
/// Chunks one [`fuzz_reserved`] input carries at most.
const FUZZ_MAX_CHUNKS: usize = 64;

/// One chunk of a [`fuzz_reserved`] input: the selector's decoder, then its encoder.
fn fuzz_one(selector: u8, bytes: &[u8]) -> Result<Vec<u8>, String> {
    match selector {
        0 => {
            let frame = PauseFrame::decode(bytes).map_err(|e| e.to_string())?;
            frame.encode().map_err(|e| e.to_string())
        }
        1 => crate::lockstep::fuzz_frame_body(bytes),
        2 => crate::lockstep::fuzz_pause_ctl(bytes),
        3 => crate::lockstep::fuzz_engine_sections(bytes),
        4 => crate::migration::fuzz_journal_control(bytes),
        5 => crate::handshake::Accept::decode(bytes)
            .map(|accept| accept.to_body())
            .map_err(|e| e.to_string()),
        6 => crate::lockstep::fuzz_pause_records(bytes),
        7 => crate::pause::fuzz_records(bytes),
        _ => Err(format!("selector {selector}")),
    }
}

/// Appends one chunk: `selector u8 | length u16 (little-endian) | bytes`.
fn put_chunk(out: &mut Vec<u8>, selector: u8, bytes: &[u8]) {
    let len = u16::try_from(bytes.len()).unwrap_or(u16::MAX);
    out.push(selector);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&bytes[..usize::from(len)]);
}

/// The fuzz entry for every wire 7 reservation (fuzz target `net.pause_frames`, spec 124 § 17).
/// The input is `RGW7 | chunk count u8 (1..=64)` and that many chunks, `selector u8 | length u16
/// (little-endian) | bytes`; each chunk's bytes go to the decoder its selector names, and what
/// decodes is encoded again into the same framing (a decoded value must round-trip). Selectors: 0 a pause frame, 1 a lockstep frame
/// body (at tick 10 against a two-seat chain), 2 a `KIND_PAUSE_CTL` payload, 3 a catch-up head
/// (varint-length-prefixed) and its engine sections, 4 a journal control record, 5 an accept
/// body, 6 lockstep pause records and ledger sections (`count u8` and that many `length u16 |
/// bytes` items), 7 a run of server-run pause record bodies, `kind u8 | length u16 (little-endian)
/// | body` each, through `crate::pause`'s record decoders (ADR-11572). Untrusted bytes: an error,
/// never a panic.
pub fn fuzz_reserved(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let (magic, rest) = bytes
        .split_first_chunk::<4>()
        .ok_or("input shorter than its magic")?;
    if *magic != FUZZ_MAGIC {
        return Err("not a wire 7 reservation run (magic)".into());
    }
    let (&count, mut rest) = rest.split_first().ok_or("chunk count cut")?;
    if count == 0 || usize::from(count) > FUZZ_MAX_CHUNKS {
        return Err(format!("chunk count {count}"));
    }
    let mut out = Vec::with_capacity(bytes.len());
    out.extend_from_slice(&FUZZ_MAGIC);
    out.push(count);
    for _ in 0..count {
        let (&selector, tail) = rest.split_first().ok_or("chunk cut")?;
        if selector >= FUZZ_SELECTORS {
            return Err(format!("selector {selector}"));
        }
        let (len, tail) = tail.split_first_chunk::<2>().ok_or("chunk length cut")?;
        let len = usize::from(u16::from_le_bytes(*len));
        let body = tail.get(..len).ok_or("chunk past the input")?;
        put_chunk(&mut out, selector, &fuzz_one(selector, body)?);
        rest = &tail[len..];
    }
    if !rest.is_empty() {
        return Err("bytes after the last chunk".into());
    }
    Ok(out)
}

/// The fuzz fixture of `net.pause_frames`: one chunk per selector of [`fuzz_reserved`], each
/// encoded by this crate's own encoders. Every pause record kind and every reserved field
/// appears.
pub fn fuzz_fixture() -> Vec<u8> {
    let mut out = FUZZ_MAGIC.to_vec();
    out.push(FUZZ_SELECTORS);
    let frame = PauseFrame {
        records: [
            PauseRecordKind::State,
            PauseRecordKind::Ctl,
            PauseRecordKind::Refused,
            PauseRecordKind::Policy,
            PauseRecordKind::Roles,
            PauseRecordKind::Reserved(0x06),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, kind)| PauseRecord {
            kind,
            body: vec![i as u8; 3 + i],
        })
        .collect(),
    };
    put_chunk(&mut out, 0, &frame.encode().unwrap_or_default());
    put_chunk(&mut out, 1, &crate::lockstep::fuzz_frame_body_fixture());
    put_chunk(&mut out, 2, &crate::lockstep::fuzz_pause_ctl_fixture());
    put_chunk(&mut out, 3, &crate::lockstep::fuzz_engine_sections_fixture());
    put_chunk(
        &mut out,
        4,
        &crate::migration::encode_journal_control(7, 1_234, &[1, 2, 3, 4]).unwrap_or_default(),
    );
    let accept = crate::handshake::Accept {
        client_nonce: 7,
        session_token: 9,
        peer_id: 2,
        tick_rate_hz: 60,
        server_tick: 100,
        resume_ticket: [3; crate::handshake::RESUME_TICKET_BYTES],
        resumption: None,
        class: crate::handshake::ConnectionClass::Spectator { delay_ticks: 180 },
    };
    put_chunk(&mut out, 5, &accept.to_body());
    put_chunk(&mut out, 6, &crate::lockstep::fuzz_pause_records_fixture());
    put_chunk(&mut out, 7, &crate::pause::fuzz_records_fixture());
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handshake::{Accept, ConnectionClass, PeerRole, RESUME_TICKET_BYTES};
    use crate::lockstep::{CONTROL_KIND_PAUSE, ControlRecord, MAX_CONTROL_KIND};

    fn record(kind: PauseRecordKind, len: usize) -> PauseRecord {
        PauseRecord {
            kind,
            body: (0..len).map(|i| i as u8).collect(),
        }
    }

    /// Splits a `fuzz_reserved` input into its chunks.
    fn chunks(bytes: &[u8]) -> Vec<(u8, Vec<u8>)> {
        assert_eq!(bytes[..4], FUZZ_MAGIC);
        assert_eq!(usize::from(bytes[4]), usize::from(FUZZ_SELECTORS));
        let mut bytes = &bytes[5..];
        let mut out = Vec::new();
        while let [selector, lo, hi, rest @ ..] = bytes {
            let len = usize::from(u16::from_le_bytes([*lo, *hi]));
            out.push((*selector, rest[..len].to_vec()));
            bytes = &rest[len..];
        }
        out
    }

    /// Every id wire 7 reserves (spec 124 § 17) encodes and decodes to itself, sits where the
    /// spec puts it, and is refused past its cap.
    #[test]
    fn wire7_reserved_ids_roundtrip() {
        assert_eq!(crate::REGIA_NET_WIRE_VERSION, 7);

        // The runtime's pause frame: tag 10, kinds 0x01-0x05 named, 0x06-0x0F reserved.
        assert_eq!(TAG_PAUSE, 10);
        let named = [
            (0x01, PauseRecordKind::State, "state"),
            (0x02, PauseRecordKind::Ctl, "ctl"),
            (0x03, PauseRecordKind::Refused, "refused"),
            (0x04, PauseRecordKind::Policy, "policy"),
            (0x05, PauseRecordKind::Roles, "roles"),
        ];
        for (byte, kind, name) in named {
            assert_eq!(kind.to_u8(), byte);
            assert_eq!(PauseRecordKind::from_u8(byte), Some(kind));
            assert_eq!(kind.as_str(), name);
        }
        for byte in 0x06..=0x0F {
            assert_eq!(
                PauseRecordKind::from_u8(byte),
                Some(PauseRecordKind::Reserved(byte))
            );
        }
        for byte in [0x00, 0x10, 0x7F, 0xFF] {
            assert_eq!(PauseRecordKind::from_u8(byte), None);
        }
        assert_eq!(PauseRecordKind::Ctl.max_bytes(), 128);
        assert!(PauseRecordKind::State.max_bytes() <= 16 * 1024);
        // Each kind alone, at its cap, round-trips.
        for kind in named
            .iter()
            .map(|(_, k, _)| *k)
            .chain([PauseRecordKind::Reserved(0x06), PauseRecordKind::Reserved(0x0F)])
        {
            let frame = PauseFrame {
                records: vec![record(kind, kind.max_bytes())],
            };
            let bytes = frame.encode().expect("at the cap");
            assert_eq!(bytes[0], TAG_PAUSE);
            assert!(bytes.len() <= MAX_PAUSE_FRAME_BYTES);
            assert_eq!(PauseFrame::decode(&bytes), Ok(frame.clone()), "{kind:?}");
            // One byte past the cap is refused both ways.
            let over = PauseFrame {
                records: vec![record(kind, kind.max_bytes() + 1)],
            };
            assert!(matches!(
                over.encode(),
                Err(PauseFrameError::RecordTooLong { .. })
            ));
        }
        // A frame with every kind; the count caps; nothing trails.
        let all = PauseFrame {
            records: named
                .iter()
                .map(|(_, k, _)| record(*k, 9))
                .chain([record(PauseRecordKind::Reserved(0x09), 2)])
                .collect(),
        };
        let bytes = all.encode().expect("six records");
        assert_eq!(PauseFrame::decode(&bytes), Ok(all.clone()));
        assert!(PauseFrame::decode(&[bytes.clone(), vec![0]].concat()).is_err());
        assert!(PauseFrame::decode(&bytes[..bytes.len() - 1]).is_err());
        assert_eq!(
            PauseFrame::default().encode(),
            Err(PauseFrameError::RecordCount(0))
        );
        let nine = PauseFrame {
            records: vec![record(PauseRecordKind::Ctl, 1); MAX_PAUSE_RECORDS_PER_FRAME + 1],
        };
        assert_eq!(nine.encode(), Err(PauseFrameError::RecordCount(9)));
        assert_eq!(
            PauseFrame {
                records: vec![record(PauseRecordKind::Reserved(0x10), 1)]
            }
            .encode(),
            Err(PauseFrameError::Kind(0x10))
        );
        // A frame of other tag is not a pause frame; a tag-only frame has no records.
        assert!(PauseFrame::decode(&[9, 1, 2, 0]).is_err());
        assert!(PauseFrame::decode(&[TAG_PAUSE, 0]).is_err());

        // The lockstep reservations: kind 1 is the pause, 2-15 reserved, 0 and 16 refused.
        assert_eq!(CONTROL_KIND_PAUSE, 1);
        assert_eq!(MAX_CONTROL_KIND, 15);
        let fixture = fuzz_fixture();
        let parts = chunks(&fixture);
        assert_eq!(
            parts.iter().map(|(s, _)| *s).collect::<Vec<_>>(),
            (0..FUZZ_SELECTORS).collect::<Vec<_>>(),
            "one chunk per reservation"
        );
        // Every reservation decodes and encodes to the same bytes.
        assert_eq!(fuzz_reserved(&fixture), Ok(fixture.clone()));
        for (selector, bytes) in &parts {
            assert_eq!(
                fuzz_one(*selector, bytes).as_ref(),
                Ok(bytes),
                "selector {selector}"
            );
        }
        // The frame body's control section: a presence bit after the membership section.
        let body = &parts[1].1;
        let no_control = crate::lockstep::fuzz_frame_body(&{
            // The same frame with the control bit cleared and its records gone does not decode
            // as the same frame: the section is really there.
            let mut b = body.clone();
            b[0] &= !0b100;
            b
        });
        assert_ne!(no_control.as_ref(), Ok(body));
        // `KIND_PAUSE_CTL` is 0x16, a record of kind 1 to 15 and at most 128 bytes.
        let ctl = &parts[2].1;
        assert_eq!(ctl[0], 0x16);
        for kind in [0u8, 16] {
            let mut bad = ctl.clone();
            bad[1] = kind;
            assert!(fuzz_one(2, &bad).is_err(), "control kind {kind}");
        }
        // The journal control record is kind 0x46 on the bulk stream, routed as a journal payload.
        let journal = &parts[4].1;
        assert_eq!(journal[0], 0x46);
        assert!(crate::migration::is_journal_payload(journal));
        assert!(!crate::handoff::is_handoff_payload(journal));
        let ledger_cap = crate::migration::MAX_JOURNAL_CONTROL_BYTES;
        assert!(crate::migration::encode_journal_control(1, 2, &vec![0; ledger_cap]).is_ok());
        assert!(crate::migration::encode_journal_control(1, 2, &vec![0; ledger_cap + 1]).is_err());

        // The spectator connection class in the accept.
        for role in [PeerRole::Player, PeerRole::Spectator] {
            assert_eq!(ConnectionClass::for_role(role).role(), role);
        }
        for class in [
            ConnectionClass::Player,
            ConnectionClass::Spectator { delay_ticks: 0 },
            ConnectionClass::Spectator {
                delay_ticks: u16::MAX,
            },
        ] {
            let accept = Accept {
                client_nonce: 1,
                session_token: 2,
                peer_id: 3,
                tick_rate_hz: 60,
                server_tick: 4,
                resume_ticket: [5; RESUME_TICKET_BYTES],
                resumption: None,
                class,
            };
            assert_eq!(Accept::decode(&accept.to_body()), Ok(accept));
        }
        let _ = ControlRecord {
            kind: CONTROL_KIND_PAUSE,
            bytes: Vec::new(),
        };
    }

    /// The pause frame stays one bridge part, the rule `RUMSG` frames follow.
    #[cfg(feature = "ecs")]
    #[test]
    fn a_pause_frame_is_one_bridge_part() {
        assert_eq!(MAX_PAUSE_FRAME_BYTES, crate::bridge::FRAME_PART_BYTES);
    }

    /// Hostile input to the fuzz entry is an error, never a panic.
    #[test]
    fn the_fuzz_entry_refuses_cut_and_flipped_input() {
        let fixture = fuzz_fixture();
        let mut seed = 0x5eed_u64;
        for _ in 0..4_000 {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let mut b = fixture.clone();
            let i = (seed >> 33) as usize % b.len();
            b[i] ^= (seed >> 17) as u8 | 1;
            b.truncate(b.len() - (seed >> 50) as usize % 4);
            if let Ok(out) = fuzz_reserved(&b) {
                // What decodes is stable: a second pass changes nothing.
                assert_eq!(fuzz_reserved(&out), Ok(out.clone()));
            }
        }
        assert!(fuzz_reserved(&[]).is_err());
        assert!(fuzz_reserved(&fixture[..fixture.len() / 2]).is_err(), "a cut run");
        assert!(
            fuzz_reserved(&[&fixture[..], &[0]].concat()).is_err(),
            "a trailing byte"
        );
        assert!(fuzz_reserved(b"RGW7\x00").is_err(), "no chunk");
        // Selector 7 is the server-run pause records (ADR-11572); the first unassigned selector is
        // refused.
        assert!(
            fuzz_reserved(b"RGW7\x01\x08\x00\x00").is_err(),
            "an unknown selector (8)"
        );
        let records = crate::pause::fuzz_records_fixture();
        let mut one = b"RGW7\x01".to_vec();
        put_chunk(&mut one, 7, &records);
        assert_eq!(fuzz_reserved(&one), Ok(one.clone()), "selector 7 round-trips");
        assert!(
            fuzz_reserved(b"RGW7\x01\x00\x09\x00\x01").is_err(),
            "a chunk past the input"
        );
        assert!(fuzz_reserved(b"XGW7\x01\x00\x00\x00").is_err(), "magic");
    }
}
