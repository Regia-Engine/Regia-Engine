// SPDX-License-Identifier: MPL-2.0
//! The `.rgnt` playtest telemetry file: a fixed header and then length-prefixed records.
//!
//! Layout (all integers little-endian):
//!
//! | bytes | field |
//! |-------|-------|
//! | 4 | magic `RGNT` |
//! | 2 | format version ([`FORMAT_VERSION`]) |
//! | 2 | header body length `h` |
//! | `h` | [`FileHeader`] body, postcard |
//! | 4 + `n` | one record: `n` as u32, then a [`Record`], postcard; repeated to the end of the file |
//!
//! A reader stops at the first record whose length runs past the end of the file and reports it
//! as [`ReadOutcome::truncated`]: a process that died mid-write leaves every whole record before
//! it readable. The version is checked before anything else is decoded; a newer version is an
//! error, never a guess.

use serde::{Deserialize, Serialize};

/// The four magic bytes every `.rgnt` file starts with.
pub const MAGIC: [u8; 4] = *b"RGNT";
/// The current format version. Version 1 is the first.
pub const FORMAT_VERSION: u16 = 1;
/// The file extension, without the dot.
pub const EXTENSION: &str = "rgnt";
/// The largest record a reader accepts, bytes. A server row with a few hundred clients is a few
/// tens of kilobytes; anything larger is corruption.
pub const MAX_RECORD_BYTES: u32 = 4 * 1024 * 1024;
/// The largest header body a reader accepts, bytes.
pub const MAX_HEADER_BYTES: u16 = 4096;

/// Which process wrote a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Role {
    /// A game server (dedicated or listen).
    Server,
    /// A relay.
    Relay,
    /// A game client.
    Client,
}

impl Role {
    /// The lowercase name used in file names and reports.
    pub fn name(self) -> &'static str {
        match self {
            Self::Server => "server",
            Self::Relay => "relay",
            Self::Client => "client",
        }
    }

    /// Parses [`Role::name`].
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "server" => Some(Self::Server),
            "relay" => Some(Self::Relay),
            "client" => Some(Self::Client),
            _ => None,
        }
    }
}

/// What a file's header says about the run that wrote it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileHeader {
    /// Which process wrote the file.
    pub role: Role,
    /// Random id of the recording run; every file of one run shares it.
    pub run_id: u64,
    /// Position of this file in the run's ring, from 0.
    pub seq: u32,
    /// Wall-clock start of the run, milliseconds since the Unix epoch (`0` when unknown).
    pub start_unix_ms: u64,
    /// Free-form label the operator set (build, map, test name); may be empty.
    pub label: String,
}

/// One second of a game server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ServerSecond {
    /// Milliseconds since the run started, at the end of the second.
    pub t_ms: u64,
    /// Simulation ticks stepped in the second.
    pub ticks: u32,
    /// Median tick step time, milliseconds.
    pub tick_ms_p50: f32,
    /// 95th percentile tick step time, milliseconds.
    pub tick_ms_p95: f32,
    /// Longest tick step, milliseconds.
    pub tick_ms_max: f32,
    /// Ticks whose step took longer than the tick period.
    pub overruns: u32,
    /// One row per connected client.
    pub clients: Vec<ClientRow>,
}

/// One client as the server saw it in one second.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ClientRow {
    /// The session's peer id.
    pub peer: u32,
    /// Keyed hash of the client's address (see `playtest::AddrHasher`); `0` when unknown.
    pub addr_hash: u64,
    /// Smoothed round-trip time, milliseconds.
    pub rtt_ms: f32,
    /// 95th percentile round-trip sample over the quality window, milliseconds.
    pub rtt_p95_ms: f32,
    /// One-way interarrival jitter of what the client sends, milliseconds.
    pub jitter_ms: f32,
    /// Loss on what the server sent, from acknowledgments, `0..=1`.
    pub loss_out: f32,
    /// Loss on what the client sent, from packet numbers, `0..=1`.
    pub loss_in: f32,
    /// Bytes received from the client in the second.
    pub bytes_in: u32,
    /// Bytes sent to the client in the second.
    pub bytes_out: u32,
    /// Age of the newest world update the client has acknowledged, milliseconds (`u32::MAX`
    /// when the host does not report it).
    pub update_age_ms: u32,
    /// Queueing delay over the minimum RTT in the rate controller's latest round, milliseconds:
    /// how deep the send queue toward this client stands.
    pub queue_delay_ms: f32,
    /// Messages or bytes waiting in the client's send queue, as the host counts them (`0` when the
    /// host does not report it).
    pub send_queue: u32,
    /// Fraction of ticks this second whose input from the client arrived late, `0..=1`.
    pub inputs_late: f32,
}

/// One second of a relay.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct RelaySecond {
    /// Milliseconds since the run started, at the end of the second.
    pub t_ms: u64,
    /// Sessions open at the end of the second.
    pub sessions: u32,
    /// Bytes forwarded in the second, all sessions.
    pub bytes_forwarded: u64,
    /// Datagrams forwarded in the second, all sessions.
    pub packets_forwarded: u64,
    /// Datagrams dropped in the second, all sessions (rate limit, unknown session, full queue).
    pub drops: u32,
    /// The busiest sessions in the second, at most `playtest::MAX_RELAY_SESSION_ROWS`.
    pub top_sessions: Vec<RelaySessionRow>,
}

/// One relay session in one second.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct RelaySessionRow {
    /// Keyed hash of the session's id or address pair; stable within a run.
    pub session_hash: u64,
    /// Bytes forwarded for the session in the second.
    pub bytes: u64,
    /// Datagrams forwarded for the session in the second.
    pub packets: u32,
    /// Datagrams of the session dropped in the second.
    pub drops: u32,
}

/// One second of a game client.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ClientSecond {
    /// Milliseconds since the run started, at the end of the second.
    pub t_ms: u64,
    /// Smoothed round-trip time to the server, milliseconds.
    pub rtt_ms: f32,
    /// One-way interarrival jitter of what the server sends, milliseconds.
    pub jitter_ms: f32,
    /// Loss on what the client sent, `0..=1`.
    pub loss_out: f32,
    /// Loss on what the server sent, `0..=1`.
    pub loss_in: f32,
    /// Prediction corrections (a server state that differed from the predicted one) in the second.
    pub corrections: u32,
    /// Corrections large enough to be applied as a snap in the second.
    pub snaps: u32,
    /// Corrections smoothed over several frames (visible rubber-banding) in the second.
    pub rubber_bands: u32,
    /// Frames rendered in the second.
    pub frames: u32,
    /// Median frame time, milliseconds.
    pub frame_ms_p50: f32,
    /// 95th percentile frame time, milliseconds.
    pub frame_ms_p95: f32,
    /// Longest frame, milliseconds.
    pub frame_ms_max: f32,
}

/// Something that happened at one moment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventRecord {
    /// Milliseconds since the run started.
    pub t_ms: u64,
    /// What happened.
    pub kind: EventKind,
}

/// The kinds of [`EventRecord`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum EventKind {
    /// A client connected.
    Connect {
        /// The session's peer id.
        peer: u32,
        /// Keyed address hash.
        addr_hash: u64,
    },
    /// A client left or was dropped; `reason` is the engine's reason code.
    Disconnect {
        /// The session's peer id.
        peer: u32,
        /// Reason code (lowercase, `_`).
        reason: String,
    },
    /// The server removed a client on purpose (admin kick, ban, cheat check, idle).
    Kick {
        /// The session's peer id.
        peer: u32,
        /// Reason code (lowercase, `_`).
        reason: String,
    },
    /// The host moved to another process or machine.
    Migration {
        /// Reason code or phase name.
        reason: String,
    },
    /// A client's state was re-sent in full.
    Resync {
        /// The session's peer id.
        peer: u32,
        /// Simulation tick of the resync.
        tick: u64,
    },
    /// A state checksum did not match.
    Desync {
        /// The session's peer id (`u32::MAX` when not tied to one peer).
        peer: u32,
        /// Simulation tick of the mismatch.
        tick: u64,
    },
    /// A relay session opened.
    RelayOpen {
        /// Keyed session hash.
        session_hash: u64,
    },
    /// A relay session closed.
    RelayClose {
        /// Keyed session hash.
        session_hash: u64,
        /// Reason code (lowercase, `_`).
        reason: String,
    },
    /// The client snapped its own state to the server's (a large correction).
    Snap {
        /// Size of the correction, world units.
        error: f32,
    },
    /// A free-form operator mark ("round 2 starts").
    Mark {
        /// The text, at most `playtest::MAX_NOTE_BYTES` bytes.
        text: String,
    },
    /// A dropped client came back into its held slot.
    Reconnect {
        /// The session's peer id.
        peer: u32,
    },
    /// A connection attempt was refused at a handshake check.
    Refused {
        /// Reason code (lowercase, `_`).
        reason: String,
    },
}

/// One record in a file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Record {
    /// A server second.
    Server(ServerSecond),
    /// A relay second.
    Relay(RelaySecond),
    /// A client second.
    Client(ClientSecond),
    /// An event.
    Event(EventRecord),
}

/// Why a file could not be read.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum FormatError {
    /// The file does not start with [`MAGIC`].
    #[error("not a playtest telemetry file (bad magic)")]
    BadMagic,
    /// The file's version is newer than this build reads.
    #[error("playtest telemetry version {0} is newer than this build reads ({FORMAT_VERSION})")]
    UnsupportedVersion(u16),
    /// The file ends inside the header.
    #[error("playtest telemetry header is truncated")]
    TruncatedHeader,
    /// The header body does not decode.
    #[error("playtest telemetry header does not decode: {0}")]
    BadHeader(String),
    /// A record's length is over [`MAX_RECORD_BYTES`] or a record does not decode.
    #[error("playtest telemetry record {index} is corrupt: {detail}")]
    BadRecord {
        /// Index of the record in the file, from 0.
        index: usize,
        /// What was wrong.
        detail: String,
    },
}

/// Longest label, in bytes, a header keeps when the whole label would push the header body over
/// [`MAX_HEADER_BYTES`].
const LABEL_KEEP_BYTES: usize = 1024;

/// Encodes a file header (magic, version, body). A label that would push the body over
/// [`MAX_HEADER_BYTES`] is cut at a character boundary, so the header always decodes.
pub fn encode_header(header: &FileHeader) -> Vec<u8> {
    let mut body = postcard::to_allocvec(header).unwrap_or_default();
    if body.len() > usize::from(MAX_HEADER_BYTES) {
        let mut cut = LABEL_KEEP_BYTES.min(header.label.len());
        while !header.label.is_char_boundary(cut) {
            cut -= 1;
        }
        let short = FileHeader {
            label: header.label[..cut].to_string(),
            ..header.clone()
        };
        body = postcard::to_allocvec(&short).unwrap_or_default();
    }
    let len = u16::try_from(body.len()).unwrap_or(0);
    let mut out = Vec::with_capacity(8 + body.len());
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&body);
    out
}

/// Appends one length-prefixed record to `out`. A record that does not serialize, or whose body is
/// over [`MAX_RECORD_BYTES`], appends nothing, so the bytes already in `out` stay a readable file.
pub fn encode_record(record: &Record, out: &mut Vec<u8>) {
    let Ok(body) = postcard::to_allocvec(record) else {
        return;
    };
    let Ok(n) = u32::try_from(body.len()) else {
        return;
    };
    if n > MAX_RECORD_BYTES {
        return;
    }
    out.reserve(4 + body.len());
    out.extend_from_slice(&n.to_le_bytes());
    out.extend_from_slice(&body);
}

/// A decoded file.
#[derive(Debug, Clone, PartialEq)]
pub struct ReadOutcome {
    /// The header.
    pub header: FileHeader,
    /// Every whole record, in file order.
    pub records: Vec<Record>,
    /// Whether the file ended inside a record (the writer stopped mid-write).
    pub truncated: bool,
}

/// Decodes a whole file.
///
/// # Errors
/// [`FormatError`] when the magic, version or header is wrong or a whole record does not decode.
/// A record cut off by the end of the file is not an error: see [`ReadOutcome::truncated`].
pub fn decode(bytes: &[u8]) -> Result<ReadOutcome, FormatError> {
    if bytes.len() < 4 || bytes[..4] != MAGIC {
        return Err(FormatError::BadMagic);
    }
    if bytes.len() < 8 {
        return Err(FormatError::TruncatedHeader);
    }
    let version = u16::from_le_bytes([bytes[4], bytes[5]]);
    if version == 0 || version > FORMAT_VERSION {
        return Err(FormatError::UnsupportedVersion(version));
    }
    let hlen = u16::from_le_bytes([bytes[6], bytes[7]]);
    if hlen > MAX_HEADER_BYTES {
        return Err(FormatError::BadHeader(format!("header length {hlen}")));
    }
    let hend = 8 + usize::from(hlen);
    let Some(hbody) = bytes.get(8..hend) else {
        return Err(FormatError::TruncatedHeader);
    };
    let header: FileHeader =
        postcard::from_bytes(hbody).map_err(|e| FormatError::BadHeader(e.to_string()))?;
    let mut records = Vec::new();
    let mut at = hend;
    let mut truncated = false;
    while at < bytes.len() {
        let Some(len) = bytes.get(at..at + 4) else {
            truncated = true;
            break;
        };
        let n = u32::from_le_bytes([len[0], len[1], len[2], len[3]]);
        if n > MAX_RECORD_BYTES {
            return Err(FormatError::BadRecord {
                index: records.len(),
                detail: format!("length {n} over {MAX_RECORD_BYTES}"),
            });
        }
        let end = at + 4 + n as usize;
        let Some(body) = bytes.get(at + 4..end) else {
            truncated = true;
            break;
        };
        let record: Record = postcard::from_bytes(body).map_err(|e| FormatError::BadRecord {
            index: records.len(),
            detail: e.to_string(),
        })?;
        records.push(record);
        at = end;
    }
    Ok(ReadOutcome {
        header,
        records,
        truncated,
    })
}

/// The frozen-format registry name of `.rgnt` (`docs/formats/format-hashes.ron`).
pub const FORMAT_NAME: &str = "playtest-telemetry";

/// The schema fingerprint `xtask check-formats` hashes: every field of the header and of every
/// record, in encoding order. A change here without a version bump fails the format check.
#[must_use]
pub fn rgnt_schema_fingerprint() -> String {
    concat!(
        "preamble:magic=RGNT,format_version:u16,header_len:u16;",
        "header:role[server,relay,client],run_id,seq,start_unix_ms,label;",
        "record:len:u32,postcard;",
        "server:t_ms,ticks,tick_ms_p50,tick_ms_p95,tick_ms_max,overruns,clients;",
        "client_row:peer,addr_hash,rtt_ms,rtt_p95_ms,jitter_ms,loss_out,loss_in,bytes_in,bytes_out,",
        "update_age_ms,queue_delay_ms,send_queue,inputs_late;",
        "relay:t_ms,sessions,bytes_forwarded,packets_forwarded,drops,top_sessions;",
        "relay_session:session_hash,bytes,packets,drops;",
        "client:t_ms,rtt_ms,jitter_ms,loss_out,loss_in,corrections,snaps,rubber_bands,frames,",
        "frame_ms_p50,frame_ms_p95,frame_ms_max;",
        "event:t_ms,kind;kinds:connect[peer,addr_hash],disconnect[peer,reason],kick[peer,reason],",
        "migration[reason],resync[peer,tick],desync[peer,tick],relay_open[session_hash],",
        "relay_close[session_hash,reason],snap[error],mark[text],reconnect[peer],refused[reason]",
    )
    .to_string()
}

/// The `from` versions of the `.rgnt` migrations: none, the format has one version.
#[must_use]
pub fn rgnt_migration_sources() -> Vec<u32> {
    (1..u32::from(FORMAT_VERSION)).collect()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    fn header() -> FileHeader {
        FileHeader {
            role: Role::Server,
            run_id: 0x0123_4567_89ab_cdef,
            seq: 3,
            start_unix_ms: 1_700_000_000_000,
            label: "soak".into(),
        }
    }

    #[test]
    fn round_trips_every_record_kind() {
        let records = vec![
            Record::Server(ServerSecond {
                t_ms: 1000,
                ticks: 60,
                tick_ms_p50: 1.5,
                tick_ms_p95: 2.5,
                tick_ms_max: 9.0,
                overruns: 1,
                clients: vec![ClientRow {
                    peer: 7,
                    addr_hash: 42,
                    rtt_ms: 33.0,
                    bytes_in: 1200,
                    bytes_out: 9000,
                    update_age_ms: 50,
                    send_queue: 3,
                    ..ClientRow::default()
                }],
            }),
            Record::Relay(RelaySecond {
                t_ms: 1000,
                sessions: 2,
                bytes_forwarded: 5000,
                packets_forwarded: 40,
                drops: 1,
                top_sessions: vec![RelaySessionRow {
                    session_hash: 9,
                    bytes: 4000,
                    packets: 30,
                    drops: 1,
                }],
            }),
            Record::Client(ClientSecond {
                t_ms: 1000,
                corrections: 4,
                snaps: 1,
                frames: 60,
                ..ClientSecond::default()
            }),
            Record::Event(EventRecord {
                t_ms: 1500,
                kind: EventKind::Kick {
                    peer: 7,
                    reason: "idle".into(),
                },
            }),
        ];
        let mut bytes = encode_header(&header());
        for r in &records {
            encode_record(r, &mut bytes);
        }
        let out = decode(&bytes).unwrap();
        assert_eq!(out.header, header());
        assert_eq!(out.records, records);
        assert!(!out.truncated);
    }

    #[test]
    fn a_cut_record_reads_as_truncated_not_an_error() {
        let mut bytes = encode_header(&header());
        let r = Record::Event(EventRecord {
            t_ms: 1,
            kind: EventKind::Mark { text: "x".into() },
        });
        encode_record(&r, &mut bytes);
        let whole = bytes.len();
        encode_record(&r, &mut bytes);
        for cut in whole + 1..bytes.len() {
            let out = decode(&bytes[..cut]).unwrap();
            assert_eq!(out.records.len(), 1, "cut at {cut}");
            assert!(out.truncated);
        }
    }

    #[test]
    fn rejects_bad_magic_newer_version_and_oversized_records() {
        assert_eq!(decode(b"NOPE\x01\x00\x00\x00"), Err(FormatError::BadMagic));
        let mut newer = encode_header(&header());
        newer[4..6].copy_from_slice(&(FORMAT_VERSION + 1).to_le_bytes());
        assert_eq!(
            decode(&newer),
            Err(FormatError::UnsupportedVersion(FORMAT_VERSION + 1))
        );
        let mut big = encode_header(&header());
        big.extend_from_slice(&(MAX_RECORD_BYTES + 1).to_le_bytes());
        assert!(matches!(
            decode(&big),
            Err(FormatError::BadRecord { index: 0, .. })
        ));
        assert_eq!(
            decode(&encode_header(&header())[..6]),
            Err(FormatError::TruncatedHeader)
        );
    }

    #[test]
    fn a_label_too_long_for_the_header_is_cut_and_the_file_still_reads() {
        let long = FileHeader {
            label: "é".repeat(3000),
            ..header()
        };
        let bytes = encode_header(&long);
        let out = decode(&bytes).unwrap();
        assert!(out.header.label.len() <= LABEL_KEEP_BYTES);
        assert!(long.label.starts_with(&out.header.label));
        assert_eq!(out.header.run_id, long.run_id);
    }

    /// Every prefix of a file and every single-bit flip either decodes or is a typed error: the
    /// reader never panics and never allocates from a lying length.
    #[test]
    fn every_truncation_and_bit_flip_is_a_typed_error_or_a_clean_read() {
        let mut bytes = encode_header(&header());
        for (t, peer) in [(1_000, 1), (2_000, 2)] {
            encode_record(
                &Record::Server(ServerSecond {
                    t_ms: t,
                    ticks: 60,
                    clients: vec![ClientRow {
                        peer,
                        ..ClientRow::default()
                    }],
                    ..ServerSecond::default()
                }),
                &mut bytes,
            );
            encode_record(
                &Record::Event(EventRecord {
                    t_ms: t,
                    kind: EventKind::Disconnect {
                        peer,
                        reason: "timeout".into(),
                    },
                }),
                &mut bytes,
            );
        }
        let whole = decode(&bytes).unwrap();
        assert_eq!(whole.records.len(), 4);
        for n in 0..bytes.len() {
            if let Ok(out) = decode(&bytes[..n]) {
                assert!(out.records.len() < 4, "cut at {n}");
            }
        }
        for i in 0..bytes.len() {
            for bit in 0..8 {
                let mut b = bytes.clone();
                b[i] ^= 1 << bit;
                let _ = decode(&b);
            }
        }
        let hend = 8 + usize::from(u16::from_le_bytes([bytes[6], bytes[7]]));
        let mut lying = bytes.clone();
        lying[hend..hend + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(matches!(
            decode(&lying),
            Err(FormatError::BadRecord { index: 0, .. })
        ));
        assert!(rgnt_migration_sources().is_empty());
    }
}
