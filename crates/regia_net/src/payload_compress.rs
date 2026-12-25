// SPDX-License-Identifier: MPL-2.0
//! Opt-in compression of large server-authored game messages (ADR-16964).
//!
//! At high seat counts nearly all of a server's traffic is state deltas over a kilobyte on a
//! reliable stream. The entropy stage ([`crate::entropy`], ADR-3315) codes only replication state
//! frames, so those messages left uncompressed. This stage packs them with raw DEFLATE (RFC 1951)
//! before the link seals them.
//!
//! Three conditions must all hold before a message is compressed:
//!
//! 1. The server sets [`PayloadCompression::enabled`].
//! 2. The game marks the message with [`NetGame::compress_payload`](crate::NetGame::compress_payload).
//! 3. The client answered the server's offer. The offer is a byte behind the tick sync, which older
//!    clients do not read, so a client that cannot decode the frame is never sent one.
//!
//! **What must not be compressed.** The length of a compressed message depends on its content. When
//! a message holds a secret next to bytes an attacker chose, the length tells the attacker how well
//! the two match (the CRIME and BREACH attacks). So a game marks only messages the server authored
//! from its own simulation. It never marks chat, names, join data, tokens, or anything that copies
//! a client's bytes. Each message is compressed on its own, with no state kept from the one
//! before, so nothing in one message changes the length of another.
//!
//! The decoder is bounded: a frame names its decoded length, that length is checked against the
//! link's largest reliable message before anything is allocated, and the output never passes it.

use miniz_oxide::deflate::core::{
    CompressorOxide, TDEFLFlush, TDEFLStatus, compress, create_comp_flags_from_zip_params,
};
use serde::{Deserialize, Serialize};

/// Version of the compressed payload layout ([`COMPRESSED_PAYLOAD_LAYOUT`]), and the value of the
/// offer and accept bytes.
pub const COMPRESSED_PAYLOAD_VERSION: u8 = 1;

/// The compressed payload layout, line by line (`docs/formats/compressed-payload.md`, frozen format
/// `compressed-payload`). Never edit a line: add a version instead.
pub const COMPRESSED_PAYLOAD_LAYOUT: &[&str] = &[
    "frame=lane:u8(6)|raw_len:leb128(1..=5 bytes,<=max_reliable_message_bytes)|deflate:rfc1951",
    "raw=the game message without its lane byte",
    "offer=tick sync|timeline:u8(0 before the first skip)|version:u8(1)",
    "accept=lane:u8(7)|version:u8(1)",
];

/// The DEFLATE level: the fastest that matches strings. Level 6 gains under 2 % on packed deltas and
/// up to 10 % on plain records, for a longer search per message (ADR-16964).
const LEVEL: i32 = 1;

/// The longest length prefix: a 32-bit length in LEB128.
const MAX_PREFIX_BYTES: usize = 5;

/// Compression of large server-authored game messages (`ServerConfig::payload_compression`,
/// ADR-16964). Off by default: nothing is offered and the wire is unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PayloadCompression {
    /// Offer compression to every client, and compress the messages the game marks
    /// ([`NetGame::compress_payload`](crate::NetGame::compress_payload)) for those that accept.
    pub enabled: bool,
    /// The smallest encoded message worth compressing, bytes. A smaller one is sent as it is.
    pub min_bytes: usize,
}

impl Default for PayloadCompression {
    fn default() -> Self {
        Self {
            enabled: false,
            min_bytes: 512,
        }
    }
}

/// What the compression stage did with one client's messages, or with all of them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PayloadCompressionStats {
    /// Messages queued compressed.
    pub compressed: u64,
    /// Marked messages queued as they were, because compressing did not make them smaller.
    pub raw_fallback: u64,
    /// Bytes of those messages before the stage.
    pub bytes_in: u64,
    /// Bytes of those messages after it.
    pub bytes_out: u64,
}

impl PayloadCompressionStats {
    /// `bytes_in / bytes_out`: 2.0 means half the bytes. `None` before the first message.
    pub fn ratio(&self) -> Option<f64> {
        (self.bytes_out > 0).then(|| self.bytes_in as f64 / self.bytes_out as f64)
    }

    pub(crate) fn note(&mut self, raw: usize, sent: usize) {
        if sent < raw {
            self.compressed += 1;
        } else {
            self.raw_fallback += 1;
        }
        self.bytes_in += raw as u64;
        self.bytes_out += sent as u64;
    }
}

/// A server's compression stage in `net.status`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PayloadCompressionStatus {
    /// The smallest message the stage takes, bytes.
    pub min_bytes: usize,
    /// Connected clients that accepted the offer.
    pub peers: usize,
    /// Totals since the server started, over every client.
    pub stats: PayloadCompressionStats,
    /// [`PayloadCompressionStats::ratio`] of `stats`.
    pub ratio: Option<f64>,
}

/// Why a compressed payload did not decode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PayloadDecompressError {
    /// The length prefix is cut short, or longer than a 32-bit length.
    #[error("bad length prefix of a compressed payload")]
    BadLength,
    /// The declared length is over the caller's limit.
    #[error("compressed payload declares {len} bytes, limit {max}")]
    TooLong {
        /// Declared length.
        len: usize,
        /// The caller's limit.
        max: usize,
    },
    /// The stream is not DEFLATE, or does not decode to exactly the declared length.
    #[error("compressed payload does not decode to its declared length")]
    Corrupt,
}

/// The compressor, kept between messages: its tables are a few hundred kilobytes.
#[derive(Default)]
pub(crate) struct PayloadCompressor {
    state: Option<Box<CompressorOxide>>,
}

impl PayloadCompressor {
    /// `head`, then `raw`'s length and its compressed bytes; `None` when that is not smaller than
    /// one lane byte and `raw`.
    pub(crate) fn pack(&mut self, head: u8, raw: &[u8]) -> Option<Vec<u8>> {
        let _span = tracing::trace_span!("regia_net::payload_compress", bytes = raw.len()).entered();
        let raw_len = u32::try_from(raw.len()).ok()?;
        let state = self.state.get_or_insert_with(|| {
            // Negative window bits: a raw stream, without the zlib header and checksum. The link
            // authenticates the bytes.
            Box::new(CompressorOxide::new(create_comp_flags_from_zip_params(
                LEVEL, -15, 0,
            )))
        });
        state.reset();
        let mut out = Vec::with_capacity(raw.len());
        out.push(head);
        push_length(&mut out, raw_len);
        let start = out.len();
        // One byte less than the message as it is: a stream that does not fit is not worth sending.
        out.resize(raw.len(), 0);
        let (status, read, written) = compress(state, raw, out.get_mut(start..)?, TDEFLFlush::Finish);
        if status != TDEFLStatus::Done || read != raw.len() {
            return None;
        }
        out.truncate(start + written);
        Some(out)
    }
}

/// Compresses `raw` into a length prefix and a DEFLATE stream: the frame without its lane byte.
/// `None` when that is not smaller than `raw`.
pub fn compress_payload(raw: &[u8]) -> Option<Vec<u8>> {
    let mut frame = PayloadCompressor::default().pack(0, raw)?;
    frame.remove(0);
    Some(frame)
}

/// Decodes [`compress_payload`]'s bytes. A declared length over `max` is refused before anything is
/// allocated, and the output never passes the declared length.
pub fn decompress_payload(frame: &[u8], max: usize) -> Result<Vec<u8>, PayloadDecompressError> {
    let (len, stream) = split_length(frame).ok_or(PayloadDecompressError::BadLength)?;
    if len > max {
        return Err(PayloadDecompressError::TooLong { len, max });
    }
    let _span = tracing::trace_span!("regia_net::payload_decompress", bytes = len).entered();
    let raw = miniz_oxide::inflate::decompress_to_vec_with_limit(stream, len)
        .map_err(|_| PayloadDecompressError::Corrupt)?;
    if raw.len() != len {
        return Err(PayloadDecompressError::Corrupt);
    }
    Ok(raw)
}

fn push_length(out: &mut Vec<u8>, mut len: u32) {
    while len >= 0x80 {
        out.push((len as u8) | 0x80);
        len >>= 7;
    }
    out.push(len as u8);
}

fn split_length(frame: &[u8]) -> Option<(usize, &[u8])> {
    let mut len = 0u64;
    for (i, &byte) in frame.iter().take(MAX_PREFIX_BYTES).enumerate() {
        len |= u64::from(byte & 0x7f) << (7 * i);
        if byte & 0x80 == 0 {
            let len = usize::try_from(u32::try_from(len).ok()?).ok()?;
            return Some((len, frame.get(i + 1..)?));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// xorshift64*: the same bytes on every run and machine.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }

        /// A value around zero, small ones more often than large ones.
        fn small(&mut self, spread: i64) -> i64 {
            (0..3)
                .map(|_| self.below(2 * spread as u64 + 1) as i64 - spread)
                .sum::<i64>()
                / 3
        }
    }

    /// Tightly packed deltas of `entities` moving units: a varint id gap, a field mask, quantized
    /// position deltas, and rarer fields behind their mask bits.
    fn packed_delta(rng: &mut Rng, entities: usize) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&1_000u32.to_le_bytes());
        for _ in 0..entities {
            let mask: u8 = match rng.below(10) {
                0..=5 => 0x07,
                6..=8 => 0x1f,
                _ => 0x3f,
            };
            out.push(1 + rng.below(4) as u8);
            out.push(mask);
            for _ in 0..3 {
                out.extend_from_slice(&(rng.small(150) as i16).to_le_bytes());
            }
            if mask & 0x18 != 0 {
                out.extend_from_slice(&(rng.small(1_500) as i16).to_le_bytes());
                out.extend_from_slice(&(rng.small(1_500) as i16).to_le_bytes());
                out.extend_from_slice(&(rng.below(1_000) as u16).to_le_bytes());
            }
            if mask & 0x20 != 0 {
                out.extend_from_slice(&(rng.below(100_000) as f32 / 1_000.0).to_le_bytes());
                out.extend_from_slice(&(rng.below(50) as u32).to_le_bytes());
            }
        }
        out
    }

    /// The same units as fixed-width records with 32-bit fields, as a serializer writes them.
    fn record_delta(rng: &mut Rng, entities: usize) -> Vec<u8> {
        let mut out = Vec::new();
        let mut id = 0u32;
        for _ in 0..entities {
            id += 1 + rng.below(4) as u32;
            out.extend_from_slice(&id.to_le_bytes());
            out.extend_from_slice(&(rng.below(6) as u32).to_le_bytes());
            for _ in 0..3 {
                out.extend_from_slice(&(rng.small(150) as i32).to_le_bytes());
            }
            out.extend_from_slice(&(rng.below(1_000) as u32).to_le_bytes());
            out.extend_from_slice(&[0; 4]);
        }
        out
    }

    #[test]
    fn a_message_decodes_to_the_same_bytes_and_a_reused_compressor_changes_nothing() {
        let mut rng = Rng(7);
        let mut kept = PayloadCompressor::default();
        for entities in [60, 200, 2_000, 9_000] {
            for raw in [packed_delta(&mut rng, entities), record_delta(&mut rng, entities)] {
                let frame = compress_payload(&raw).expect("delta bytes shrink");
                assert!(frame.len() < raw.len());
                assert_eq!(decompress_payload(&frame, raw.len()), Ok(raw.clone()));
                let again = kept.pack(6, &raw).expect("shrinks");
                assert_eq!(again[0], 6);
                assert_eq!(again[1..], frame, "no state is left from the message before");
            }
        }
    }

    #[test]
    fn bytes_that_do_not_shrink_are_left_alone() {
        let mut rng = Rng(3);
        let noise: Vec<u8> = (0..4_096).map(|_| rng.next() as u8).collect();
        assert_eq!(compress_payload(&noise), None);
        for len in 0..8 {
            assert_eq!(compress_payload(&noise[..len]), None);
        }
    }

    #[test]
    fn hostile_frames_are_refused_within_the_limit() {
        let raw = vec![0u8; 100_000];
        let frame = compress_payload(&raw).expect("zeros shrink");
        assert_eq!(
            decompress_payload(&frame, raw.len() - 1),
            Err(PayloadDecompressError::TooLong {
                len: raw.len(),
                max: raw.len() - 1
            })
        );
        // A stream longer than its declared length stops there: a decompression bomb gains nothing.
        let (_, stream) = split_length(&frame).expect("prefix");
        for declared in [0u32, 1, 99_999, 100_001, u32::MAX] {
            let mut lie = Vec::new();
            push_length(&mut lie, declared);
            lie.extend_from_slice(stream);
            assert!(decompress_payload(&lie, 200_000).is_err(), "declared {declared}");
        }
        for bad in [
            &[][..],
            &[0x80],
            &[0xff; 5],
            &[0xff; 9],
            &[0xff, 0xff, 0xff, 0xff, 0x7f],
        ] {
            assert_eq!(
                decompress_payload(bad, usize::MAX),
                Err(PayloadDecompressError::BadLength)
            );
        }
        for cut in 0..frame.len() {
            assert!(decompress_payload(&frame[..cut], raw.len()).is_err());
        }
    }

    #[test]
    fn mutated_frames_never_panic_or_pass_the_limit() {
        let mut rng = Rng(11);
        let raw = packed_delta(&mut rng, 150);
        let frame = compress_payload(&raw).expect("shrinks");
        const MAX: usize = 4_096;
        for _ in 0..20_000 {
            let mut bad = frame.clone();
            for _ in 0..=rng.below(4) {
                let at = rng.below(bad.len() as u64) as usize;
                bad[at] = rng.next() as u8;
            }
            bad.truncate(rng.below(bad.len() as u64 + 1) as usize);
            if let Ok(out) = decompress_payload(&bad, MAX) {
                assert!(out.len() <= MAX);
            }
        }
    }

    #[test]
    fn the_config_is_off_by_default_and_round_trips() {
        let config: PayloadCompression = ron::from_str("()").expect("every field has a default");
        assert_eq!(config, PayloadCompression::default());
        assert!(!config.enabled);
        let set = PayloadCompression {
            enabled: true,
            min_bytes: 1_024,
        };
        let text = ron::to_string(&set).expect("serializes");
        assert_eq!(ron::from_str::<PayloadCompression>(&text).expect("parses"), set);
    }

    #[test]
    fn the_ratio_is_bytes_in_over_bytes_out() {
        let mut stats = PayloadCompressionStats::default();
        assert_eq!(stats.ratio(), None);
        stats.note(1_000, 400);
        stats.note(1_000, 1_000);
        assert_eq!((stats.compressed, stats.raw_fallback), (1, 1));
        assert_eq!(stats.ratio(), Some(2_000.0 / 1_400.0));
    }

    /// Prints ratio and speed of the candidate codecs on both kinds of delta bytes. Run it in a
    /// release build with `--ignored --nocapture`; ADR-16964 quotes its table.
    #[test]
    #[ignore = "a measurement, not a check"]
    fn measure_codecs() {
        type Codec = (&'static str, fn(&[u8]) -> Vec<u8>, fn(&[u8], usize));
        let codecs: [Codec; 4] = [
            (
                "deflate 1 (kept state)",
                |raw| {
                    thread_local!(static KEPT: std::cell::RefCell<PayloadCompressor> = std::cell::RefCell::default());
                    KEPT.with_borrow_mut(|c| c.pack(0, raw))
                        .unwrap_or_else(|| raw.to_vec())
                },
                |coded, len| assert_eq!(decompress_payload(&coded[1..], len).map(|v| v.len()), Ok(len)),
            ),
            (
                "deflate 6",
                |raw| miniz_oxide::deflate::compress_to_vec(raw, 6),
                |coded, len| {
                    let out = miniz_oxide::inflate::decompress_to_vec_with_limit(coded, len);
                    assert_eq!(out.map(|v| v.len()).ok(), Some(len));
                },
            ),
            ("lz4", lz4_flex::block::compress, |coded, len| {
                assert_eq!(
                    lz4_flex::block::decompress(coded, len).map(|v| v.len()).ok(),
                    Some(len)
                );
            }),
            ("range coder", crate::entropy::encode_body, |coded, len| {
                assert_eq!(crate::entropy::decode_body(coded, len).map(|v| v.len()), Ok(len));
            }),
        ];
        type Workload = (&'static str, fn(&mut Rng, usize) -> Vec<u8>);
        let workloads: [Workload; 2] = [("packed", packed_delta), ("records", record_delta)];
        println!("| bytes | mean size | codec | ratio | encode MB/s | decode MB/s |");
        for (kind, make) in workloads {
            for entities in [120, 400, 3_000] {
                let mut rng = Rng(42);
                let messages: Vec<Vec<u8>> = (0..64).map(|_| make(&mut rng, entities)).collect();
                let total: usize = messages.iter().map(Vec::len).sum();
                let rounds = (8_000_000 / total).max(1);
                for (name, encode, decode) in &codecs {
                    let coded: Vec<Vec<u8>> = messages.iter().map(|m| encode(m)).collect();
                    let size: usize = coded.iter().map(Vec::len).sum();
                    let start = std::time::Instant::now();
                    for _ in 0..rounds {
                        for m in &messages {
                            std::hint::black_box(encode(m));
                        }
                    }
                    let encode_s = start.elapsed().as_secs_f64();
                    let start = std::time::Instant::now();
                    for _ in 0..rounds {
                        for (c, m) in coded.iter().zip(&messages) {
                            decode(c, m.len());
                        }
                    }
                    let decode_s = start.elapsed().as_secs_f64();
                    let mb = (total * rounds) as f64 / 1e6;
                    println!(
                        "| {kind} | {} | {name} | {:.2} | {:.0} | {:.0} |",
                        total / messages.len(),
                        total as f64 / size as f64,
                        mb / encode_s,
                        mb / decode_s
                    );
                }
            }
        }
    }
}
