// SPDX-License-Identifier: MPL-2.0
//! Oracle for compat set C4: a test-only copy of the partner game's per-system desync hash (the
//! system vector, its ring, the divergence join, the log lines, the canonical float bits and the
//! hashing serializer). `compat_contract::system_hash_ring` compares `regia_detsim::hash` with it
//! on seeded inputs.
//!
//! The logic is kept as the partner has it: same operation order, same integer types, same
//! constants. The text is not verbatim, and none of these edits touches a hashed bit:
//!
//! - the partner's thirteen system names are replaced by generic ones (`s00`..`s12`);
//! - the two environment-variable reads (sample period, armed log tick) became the
//!   [`should_sample`] / [`sample_every`] parameters and the [`Armed`] struct so a test can drive
//!   them;
//! - the per-system fold over the game state is replaced by [`fold_all`], which keeps the fold's
//!   seeds (system `i` starts from `Mix::new(i + 1)`) and finish and takes the per-system feed as
//!   a closure;
//! - items that read game state or serialize rows (the state fold, the injection hook, the row
//!   record, the serde derives) are left out, and the items the contract calls are `pub`;
//! - doc comments are dropped and long lines are rewrapped by rustfmt.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Serialize;

pub const SYSTEM_COUNT: usize = 13;

pub const SYSTEM_NAMES: [&str; SYSTEM_COUNT] = [
    "s00", "s01", "s02", "s03", "s04", "s05", "s06", "s07", "s08", "s09", "s10", "s11", "s12",
];

pub const RING_TICKS: usize = 240;

pub const MAX_TRACE_ROWS: usize = 96;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SystemHashes {
    pub words: [u64; SYSTEM_COUNT],
}

impl SystemHashes {
    pub fn index_of(name: &str) -> Option<usize> {
        SYSTEM_NAMES.iter().position(|n| *n == name)
    }

    pub fn get(self, name: &str) -> Option<u64> {
        Self::index_of(name).map(|i| self.words[i])
    }

    pub fn set(&mut self, name: &str, word: u64) {
        if let Some(i) = Self::index_of(name) {
            self.words[i] = word;
        }
    }

    pub fn first_diff(self, other: Self) -> Option<&'static str> {
        (0..SYSTEM_COUNT)
            .find(|i| self.words[*i] != other.words[*i])
            .map(|i| SYSTEM_NAMES[i])
    }

    pub fn fields(self) -> String {
        let mut out = String::new();
        for (name, word) in SYSTEM_NAMES.iter().zip(self.words) {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(&format!("{name} {word:016x}"));
        }
        out
    }
}

pub fn desync_report(
    tick: u64,
    left_label: &str,
    left: &SystemHashes,
    right_label: &str,
    right: &SystemHashes,
) -> String {
    let first = left.first_diff(*right).unwrap_or("none");
    let mut out = format!("desync tick {tick} first {first}\n");
    for (i, name) in SYSTEM_NAMES.iter().enumerate() {
        out.push_str(&format!(
            "  {name} {left_label}={:016x} {right_label}={:016x}\n",
            left.words[i], right.words[i]
        ));
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TraceRow {
    pub tick: u64,
    pub hashes: SystemHashes,
}

#[derive(Clone, Debug, Default)]
pub struct SystemRing {
    rows: VecDeque<TraceRow>,
}

impl SystemRing {
    pub fn new() -> Self {
        Self {
            rows: VecDeque::with_capacity(RING_TICKS),
        }
    }

    pub fn push(&mut self, tick: u64, hashes: SystemHashes) {
        while self.rows.back().is_some_and(|row| row.tick >= tick) {
            self.rows.pop_back();
        }
        if self.rows.len() == RING_TICKS {
            self.rows.pop_front();
        }
        self.rows.push_back(TraceRow { tick, hashes });
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub fn window(&self, to: u64, count: usize) -> Vec<TraceRow> {
        let count = count.min(MAX_TRACE_ROWS);
        let from = to.saturating_add(1).saturating_sub(count as u64);
        self.rows
            .iter()
            .filter(|row| row.tick >= from && row.tick <= to)
            .copied()
            .collect()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Divergence {
    pub system: &'static str,
    pub first_tick: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DivergenceReport {
    pub compared: usize,
    pub last_agreed: Option<u64>,
    pub systems: Vec<Divergence>,
}

impl DivergenceReport {
    pub fn root(&self) -> Option<Divergence> {
        self.systems.first().copied()
    }

    pub fn list(&self) -> String {
        let parts: Vec<String> = self
            .systems
            .iter()
            .map(|d| format!("{}@{}", d.system, d.first_tick))
            .collect();
        parts.join(",")
    }
}

pub fn diverged_systems(left: &[TraceRow], right: &[TraceRow]) -> DivergenceReport {
    let mut first: [Option<u64>; SYSTEM_COUNT] = [None; SYSTEM_COUNT];
    let mut compared = 0usize;
    let mut agreed_through: Option<u64> = None;
    let mut earliest_split: Option<u64> = None;
    let mut ticks: Vec<(u64, &SystemHashes, &SystemHashes)> = Vec::new();
    for a in left {
        if let Some(b) = right.iter().find(|row| row.tick == a.tick) {
            ticks.push((a.tick, &a.hashes, &b.hashes));
        }
    }
    ticks.sort_unstable_by_key(|row| row.0);
    for (tick, a, b) in ticks {
        compared += 1;
        let mut split = false;
        for i in 0..SYSTEM_COUNT {
            if a.words[i] != b.words[i] {
                split = true;
                if first[i].is_none() {
                    first[i] = Some(tick);
                }
            }
        }
        if split {
            earliest_split.get_or_insert(tick);
        } else if earliest_split.is_none() {
            agreed_through = Some(tick);
        }
    }
    let mut systems: Vec<Divergence> = (0..SYSTEM_COUNT)
        .filter_map(|i| {
            first[i].map(|first_tick| Divergence {
                system: SYSTEM_NAMES[i],
                first_tick,
            })
        })
        .collect();
    systems.sort_by_key(|d| d.first_tick);
    DivergenceReport {
        compared,
        last_agreed: agreed_through,
        systems,
    }
}

pub fn divergence_lines(
    split_tick: u64,
    left_label: &str,
    right_label: &str,
    report: &DivergenceReport,
) -> Vec<String> {
    let Some(root) = report.root() else {
        return vec![format!(
            "lockstep desync systems tick {split_tick} {left_label} vs {right_label}: no system differs in the {} shared ticks",
            report.compared
        )];
    };
    vec![
        format!(
            "lockstep desync systems tick {split_tick} {left_label} vs {right_label}: first {} at tick {} ({})",
            root.system,
            root.first_tick,
            report.list().replace(',', " ")
        ),
        format!(
            "lockstep desync verdict split {split_tick} left {left_label} right {right_label} root {} first {} compared {} last_agreed {} systems {}",
            root.system,
            root.first_tick,
            report.compared,
            report.last_agreed.map_or("none".to_string(), |t| t.to_string()),
            report.list()
        ),
    ]
}

pub fn row_line(peer: &str, row: &TraceRow) -> String {
    let words: Vec<String> = row.hashes.words.iter().map(|w| format!("{w:016x}")).collect();
    format!("lockstep systems row {peer} {} {}", row.tick, words.join(":"))
}

pub fn parse_row_line(line: &str) -> Option<(String, TraceRow)> {
    let rest = line.split("lockstep systems row ").nth(1)?;
    let mut parts = rest.split_whitespace();
    let peer = parts.next()?.to_string();
    let tick = parts.next()?.parse::<u64>().ok()?;
    let words = parts.next()?;
    let mut hashes = SystemHashes::default();
    let mut n = 0usize;
    for (i, word) in words.split(':').enumerate() {
        if i >= SYSTEM_COUNT {
            return None;
        }
        hashes.words[i] = u64::from_str_radix(word, 16).ok()?;
        n += 1;
    }
    (n == SYSTEM_COUNT).then_some((peer, TraceRow { tick, hashes }))
}

/// The partner's sample predicate with its environment read replaced by `every` (the parsed value:
/// `None` when unset, unparsable or zero).
pub fn should_sample(tick: u64, every: Option<u64>) -> bool {
    every.is_some_and(|n| tick % n == 0)
}

/// The partner's sample-period parse (`trim`, `u64`, zero means off), applied to `text`.
pub fn sample_every(text: Option<&str>) -> Option<u64> {
    let n = text?.trim().parse::<u64>().ok()?;
    (n > 0).then_some(n)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InjectPlan {
    pub system: &'static str,
    pub step: u64,
    pub seat: Option<u32>,
}

pub fn parse_inject(text: &str) -> Option<InjectPlan> {
    let (name, rest) = text.trim().split_once('@')?;
    let (step, seat) = match rest.split_once('#') {
        Some((step, seat)) => (step, Some(seat.trim().parse::<u32>().ok()?)),
        None => (rest, None),
    };
    let i = SystemHashes::index_of(name.trim())?;
    Some(InjectPlan {
        system: SYSTEM_NAMES[i],
        step: step.trim().parse::<u64>().ok()?,
        seat,
    })
}

/// The partner's armed-log slot, held in a struct instead of a process-wide static.
pub struct Armed(AtomicU64);

impl Armed {
    pub fn new() -> Self {
        Self(AtomicU64::new(u64::MAX))
    }

    pub fn arm_system_log(&self, tick: u64) {
        let mut cur = self.0.load(Ordering::Relaxed);
        while cur == u64::MAX || tick < cur {
            match self
                .0
                .compare_exchange(cur, tick, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => break,
                Err(seen) => cur = seen,
            }
        }
    }

    pub fn take_system_log(&self) -> Option<u64> {
        let tick = self.0.swap(u64::MAX, Ordering::Relaxed);
        (tick != u64::MAX).then_some(tick)
    }
}

pub fn canonical_f32_bits(value: f32) -> u32 {
    let bits = value.to_bits();
    match bits & 0x7fff_ffff {
        0 => 0,
        magnitude if magnitude > 0x7f80_0000 => 0x7fc0_0000,
        _ => bits,
    }
}

pub fn canonical_f64_bits(value: f64) -> u64 {
    let bits = value.to_bits();
    match bits & 0x7fff_ffff_ffff_ffff {
        0 => 0,
        magnitude if magnitude > 0x7ff0_0000_0000_0000 => 0x7ff8_0000_0000_0000,
        _ => bits,
    }
}

pub struct Mix(u64);

impl Mix {
    pub fn new(tag: u64) -> Self {
        Self(0x9e37_79b9_7f4a_7c15 ^ tag.wrapping_mul(0xff51_afd7_ed55_8ccd))
    }

    #[inline]
    pub fn u64(&mut self, value: u64) {
        self.0 = (self.0 ^ value).wrapping_mul(0xff51_afd7_ed55_8ccd);
        self.0 ^= self.0 >> 29;
    }

    pub fn f32(&mut self, value: f32) {
        self.u64(u64::from(canonical_f32_bits(value)));
    }

    pub fn bytes(&mut self, bytes: &[u8]) {
        self.u64(bytes.len() as u64);
        for chunk in bytes.chunks(8) {
            let mut word = [0u8; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            self.u64(u64::from_le_bytes(word));
        }
    }

    pub fn fold<T: Serialize + ?Sized>(&mut self, value: &T) {
        let _ = value.serialize(&mut *self);
    }

    pub fn finish(self) -> u64 {
        let mut z = self.0;
        z ^= z >> 32;
        z = z.wrapping_mul(0xd6e8_feb8_6659_fd93);
        z ^ (z >> 32)
    }
}

/// The partner's per-system vector: thirteen mixers tagged `index + 1`, each finished in order.
pub fn fold_all(fold: impl Fn(&mut [Mix; SYSTEM_COUNT])) -> [u64; SYSTEM_COUNT] {
    let mut m: [Mix; SYSTEM_COUNT] = std::array::from_fn(|i| Mix::new(i as u64 + 1));
    fold(&mut m);
    m.map(Mix::finish)
}

#[derive(Debug)]
pub struct NeverFails;

impl std::fmt::Display for NeverFails {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("hash fold failed")
    }
}

impl std::error::Error for NeverFails {}

impl serde::ser::Error for NeverFails {
    fn custom<T: std::fmt::Display>(_: T) -> Self {
        NeverFails
    }
}

impl<'a> serde::Serializer for &'a mut Mix {
    type Ok = ();
    type Error = NeverFails;
    type SerializeSeq = &'a mut Mix;
    type SerializeTuple = &'a mut Mix;
    type SerializeTupleStruct = &'a mut Mix;
    type SerializeTupleVariant = &'a mut Mix;
    type SerializeMap = &'a mut Mix;
    type SerializeStruct = &'a mut Mix;
    type SerializeStructVariant = &'a mut Mix;

    fn serialize_bool(self, v: bool) -> Result<(), NeverFails> {
        self.u64(u64::from(v));
        Ok(())
    }
    fn serialize_i8(self, v: i8) -> Result<(), NeverFails> {
        self.u64(v as u64);
        Ok(())
    }
    fn serialize_i16(self, v: i16) -> Result<(), NeverFails> {
        self.u64(v as u64);
        Ok(())
    }
    fn serialize_i32(self, v: i32) -> Result<(), NeverFails> {
        self.u64(v as u64);
        Ok(())
    }
    fn serialize_i64(self, v: i64) -> Result<(), NeverFails> {
        self.u64(v as u64);
        Ok(())
    }
    fn serialize_i128(self, v: i128) -> Result<(), NeverFails> {
        self.u64(v as u64);
        self.u64((v >> 64) as u64);
        Ok(())
    }
    fn serialize_u8(self, v: u8) -> Result<(), NeverFails> {
        self.u64(u64::from(v));
        Ok(())
    }
    fn serialize_u16(self, v: u16) -> Result<(), NeverFails> {
        self.u64(u64::from(v));
        Ok(())
    }
    fn serialize_u32(self, v: u32) -> Result<(), NeverFails> {
        self.u64(u64::from(v));
        Ok(())
    }
    fn serialize_u64(self, v: u64) -> Result<(), NeverFails> {
        self.u64(v);
        Ok(())
    }
    fn serialize_u128(self, v: u128) -> Result<(), NeverFails> {
        self.u64(v as u64);
        self.u64((v >> 64) as u64);
        Ok(())
    }
    fn serialize_f32(self, v: f32) -> Result<(), NeverFails> {
        self.f32(v);
        Ok(())
    }
    fn serialize_f64(self, v: f64) -> Result<(), NeverFails> {
        self.u64(canonical_f64_bits(v));
        Ok(())
    }
    fn serialize_char(self, v: char) -> Result<(), NeverFails> {
        self.u64(u64::from(v as u32));
        Ok(())
    }
    fn serialize_str(self, v: &str) -> Result<(), NeverFails> {
        self.bytes(v.as_bytes());
        Ok(())
    }
    fn serialize_bytes(self, v: &[u8]) -> Result<(), NeverFails> {
        self.bytes(v);
        Ok(())
    }
    fn serialize_none(self) -> Result<(), NeverFails> {
        self.u64(0);
        Ok(())
    }
    fn serialize_some<T: Serialize + ?Sized>(self, value: &T) -> Result<(), NeverFails> {
        self.u64(1);
        value.serialize(self)
    }
    fn serialize_unit(self) -> Result<(), NeverFails> {
        Ok(())
    }
    fn serialize_unit_struct(self, _: &'static str) -> Result<(), NeverFails> {
        Ok(())
    }
    fn serialize_unit_variant(self, _: &'static str, index: u32, _: &'static str) -> Result<(), NeverFails> {
        self.u64(u64::from(index));
        Ok(())
    }
    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        _: &'static str,
        value: &T,
    ) -> Result<(), NeverFails> {
        value.serialize(self)
    }
    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        _: &'static str,
        index: u32,
        _: &'static str,
        value: &T,
    ) -> Result<(), NeverFails> {
        self.u64(u64::from(index));
        value.serialize(self)
    }
    fn serialize_seq(self, len: Option<usize>) -> Result<&'a mut Mix, NeverFails> {
        self.u64(len.map_or(u64::MAX, |n| n as u64));
        Ok(self)
    }
    fn serialize_tuple(self, _: usize) -> Result<&'a mut Mix, NeverFails> {
        Ok(self)
    }
    fn serialize_tuple_struct(self, _: &'static str, _: usize) -> Result<&'a mut Mix, NeverFails> {
        Ok(self)
    }
    fn serialize_tuple_variant(
        self,
        _: &'static str,
        index: u32,
        _: &'static str,
        _: usize,
    ) -> Result<&'a mut Mix, NeverFails> {
        self.u64(u64::from(index));
        Ok(self)
    }
    fn serialize_map(self, len: Option<usize>) -> Result<&'a mut Mix, NeverFails> {
        self.u64(len.map_or(u64::MAX, |n| n as u64));
        Ok(self)
    }
    fn serialize_struct(self, _: &'static str, _: usize) -> Result<&'a mut Mix, NeverFails> {
        Ok(self)
    }
    fn serialize_struct_variant(
        self,
        _: &'static str,
        index: u32,
        _: &'static str,
        _: usize,
    ) -> Result<&'a mut Mix, NeverFails> {
        self.u64(u64::from(index));
        Ok(self)
    }
    fn is_human_readable(&self) -> bool {
        false
    }
}

impl serde::ser::SerializeSeq for &mut Mix {
    type Ok = ();
    type Error = NeverFails;
    fn serialize_element<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), NeverFails> {
        value.serialize(&mut **self)
    }
    fn end(self) -> Result<(), NeverFails> {
        Ok(())
    }
}

impl serde::ser::SerializeTuple for &mut Mix {
    type Ok = ();
    type Error = NeverFails;
    fn serialize_element<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), NeverFails> {
        value.serialize(&mut **self)
    }
    fn end(self) -> Result<(), NeverFails> {
        Ok(())
    }
}

impl serde::ser::SerializeTupleStruct for &mut Mix {
    type Ok = ();
    type Error = NeverFails;
    fn serialize_field<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), NeverFails> {
        value.serialize(&mut **self)
    }
    fn end(self) -> Result<(), NeverFails> {
        Ok(())
    }
}

impl serde::ser::SerializeTupleVariant for &mut Mix {
    type Ok = ();
    type Error = NeverFails;
    fn serialize_field<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), NeverFails> {
        value.serialize(&mut **self)
    }
    fn end(self) -> Result<(), NeverFails> {
        Ok(())
    }
}

impl serde::ser::SerializeMap for &mut Mix {
    type Ok = ();
    type Error = NeverFails;
    fn serialize_key<T: Serialize + ?Sized>(&mut self, key: &T) -> Result<(), NeverFails> {
        key.serialize(&mut **self)
    }
    fn serialize_value<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), NeverFails> {
        value.serialize(&mut **self)
    }
    fn end(self) -> Result<(), NeverFails> {
        Ok(())
    }
}

impl serde::ser::SerializeStruct for &mut Mix {
    type Ok = ();
    type Error = NeverFails;
    fn serialize_field<T: Serialize + ?Sized>(
        &mut self,
        _: &'static str,
        value: &T,
    ) -> Result<(), NeverFails> {
        value.serialize(&mut **self)
    }
    fn end(self) -> Result<(), NeverFails> {
        Ok(())
    }
}

impl serde::ser::SerializeStructVariant for &mut Mix {
    type Ok = ();
    type Error = NeverFails;
    fn serialize_field<T: Serialize + ?Sized>(
        &mut self,
        _: &'static str,
        value: &T,
    ) -> Result<(), NeverFails> {
        value.serialize(&mut **self)
    }
    fn end(self) -> Result<(), NeverFails> {
        Ok(())
    }
}
