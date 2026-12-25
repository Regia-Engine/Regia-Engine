// SPDX-License-Identifier: MPL-2.0
//! The compact removal record (ADR-16163).
//!
//! A tick's removals for one connection travel as runs of consecutive net ids instead of one
//! record per id. Net ids are handed out in increasing order and never reused, so a burst of items
//! spawned together and removed together is one run, whatever its size:
//!
//! ```text
//! runs := count varint | run*
//! run  := gap varint | len_minus_one varint | scope u1
//! ```
//!
//! `gap` is the first id of the run minus the id after the previous run's last (0 before the first
//! run), so ids are written sorted and as differences. `scope` is the old per-id flag: 1 when the
//! copy only left this connection's relevance (a level entity kept on the client), 0 when it is gone.
//! Two neighboring ids with different flags start a new run with gap 0.
//!
//! A run costs at least 17 bits; a lone id a length varint more than the per-id record (an id
//! varint and a flag). The server writes the runs only when they take fewer bits than the per-id
//! list (`runs_bits`, `list_bits`), so a tick with one or a few scattered removals keeps the per-id
//! record and the `TICK` frame byte for byte.

use crate::bits::{BitReader, BitWriter, DecodeError, varint_bits};
use crate::model::NetId;

/// The fewest bits a run takes (two one-byte varints and the flag): bounds a hostile count.
pub(crate) const MIN_RUN_BITS: usize = 17;

/// Writes the runs for a list already sorted by id without repeats (`sort_ids`). Returns the
/// number of runs.
pub(crate) fn write_runs_sorted(w: &mut BitWriter, sorted: &[(NetId, bool)]) -> usize {
    let runs = count_runs(sorted);
    w.write_varint(runs as u64);
    let mut next = 0u32;
    let mut i = 0;
    while i < sorted.len() {
        let (start, scope) = sorted[i];
        let mut end = i + 1;
        while end < sorted.len()
            && sorted[end].1 == scope
            && u64::from(sorted[end].0.0) == u64::from(start.0) + (end - i) as u64
        {
            end += 1;
        }
        w.write_varint(u64::from(start.0 - next));
        w.write_varint((end - i - 1) as u64);
        w.write_bool(scope);
        next = sorted[end - 1].0.0.saturating_add(1);
        i = end;
    }
    runs
}

/// `(bits, runs)` of the compact run record for a strictly increasing list of server despawns
/// (all with `scope = false`).
pub(crate) fn runs_bits_despawns(sorted: &[(NetId, u32)]) -> (usize, usize) {
    debug_assert!(sorted.windows(2).all(|w| w[0].0 < w[1].0));
    let mut bits = 0usize;
    let mut runs = 0usize;
    let mut next = 0u32;
    let mut i = 0;
    while i < sorted.len() {
        let start = sorted[i].0;
        let mut end = i + 1;
        while end < sorted.len() && u64::from(sorted[end].0.0) == u64::from(start.0) + (end - i) as u64 {
            end += 1;
        }
        bits += varint_bits(u64::from(start.0 - next)) + varint_bits((end - i - 1) as u64) + 1;
        runs += 1;
        next = sorted[end - 1].0.0.saturating_add(1);
        i = end;
    }
    (bits + varint_bits(runs as u64), runs)
}

/// Bits of the per-id list record for a slice of server despawns (all with `scope = false`).
pub(crate) fn list_bits_despawns(sorted: &[(NetId, u32)]) -> usize {
    let ids: usize = sorted
        .iter()
        .map(|(id, _)| varint_bits(u64::from(id.0)) + 1)
        .sum();
    ids + varint_bits(sorted.len() as u64)
}

/// Writes the compact run record for a strictly increasing slice of server despawns (all with
/// `scope = false`) whose run count is already known from [`runs_bits_despawns`].
pub(crate) fn write_runs_despawns(w: &mut BitWriter, sorted: &[(NetId, u32)], runs: usize) {
    debug_assert!(sorted.windows(2).all(|w| w[0].0 < w[1].0));
    w.write_varint(runs as u64);
    let mut next = 0u32;
    let mut i = 0;
    while i < sorted.len() {
        let start = sorted[i].0;
        let mut end = i + 1;
        while end < sorted.len() && u64::from(sorted[end].0.0) == u64::from(start.0) + (end - i) as u64 {
            end += 1;
        }
        w.write_varint(u64::from(start.0 - next));
        w.write_varint((end - i - 1) as u64);
        w.write_bool(false);
        next = sorted[end - 1].0.0.saturating_add(1);
        i = end;
    }
}

/// Sorts `gone` by id, drops repeats of an id (the first flag after sorting wins), and writes the
/// runs. Returns the number of runs.
#[cfg(test)]
pub(crate) fn write_runs(w: &mut BitWriter, gone: &mut Vec<(NetId, bool)>) -> usize {
    sort_ids(gone);
    write_runs_sorted(w, gone)
}

/// Sorts by id and drops repeats of an id (the first flag after sorting wins): the order the runs
/// are written in.
pub(crate) fn sort_ids(gone: &mut Vec<(NetId, bool)>) {
    gone.sort_unstable_by_key(|(id, scope)| (id.0, *scope));
    gone.dedup_by_key(|(id, _)| id.0);
}

/// Bits of the runs record for a list sorted by id without repeats (`sort_ids`).
pub(crate) fn runs_bits(sorted: &[(NetId, bool)]) -> usize {
    let mut bits = 0usize;
    let mut runs = 0u64;
    let mut next = 0u32;
    let mut i = 0;
    while i < sorted.len() {
        let (start, scope) = sorted[i];
        let mut end = i + 1;
        while end < sorted.len()
            && sorted[end].1 == scope
            && u64::from(sorted[end].0.0) == u64::from(start.0) + (end - i) as u64
        {
            end += 1;
        }
        bits += varint_bits(u64::from(start.0 - next)) + varint_bits((end - i - 1) as u64) + 1;
        runs += 1;
        next = sorted[end - 1].0.0.saturating_add(1);
        i = end;
    }
    bits + varint_bits(runs)
}

/// Bits of the per-id removal record: a count varint, then an id varint and a flag per entry.
pub(crate) fn list_bits(gone: &[(NetId, bool)]) -> usize {
    let ids: usize = gone.iter().map(|(id, _)| varint_bits(u64::from(id.0)) + 1).sum();
    ids + varint_bits(gone.len() as u64)
}

/// Runs in a list sorted by id without repeats.
fn count_runs(gone: &[(NetId, bool)]) -> usize {
    let mut runs = 0;
    for (i, (id, scope)) in gone.iter().enumerate() {
        let joins = i > 0 && {
            let (prev, prev_scope) = gone[i - 1];
            prev_scope == *scope && u64::from(prev.0) + 1 == u64::from(id.0)
        };
        if !joins {
            runs += 1;
        }
    }
    runs
}

/// Reads one removal record, calling `each` once per id in increasing order.
///
/// Refuses a count the rest of the frame cannot hold, an id past `u32::MAX`, and more than
/// `max_ids` ids in all (a run's length is not bounded by its own bits).
pub(crate) fn read_runs(
    r: &mut BitReader,
    max_ids: usize,
    mut each: impl FnMut(NetId, bool),
) -> Result<(), DecodeError> {
    let count = r.read_len(max_ids.min(r.remaining_bits() / MIN_RUN_BITS))?;
    let mut next = 0u64;
    let mut total = 0usize;
    for _ in 0..count {
        let start = next
            .checked_add(r.read_varint()?)
            .ok_or(DecodeError::Invalid("removal run"))?;
        let len = r
            .read_varint()?
            .checked_add(1)
            .ok_or(DecodeError::Invalid("removal run"))?;
        let scope = r.read_bool()?;
        let end = start
            .checked_add(len)
            .filter(|end| *end <= u64::from(u32::MAX) + 1)
            .ok_or(DecodeError::Invalid("removal run"))?;
        let len = usize::try_from(len).unwrap_or(usize::MAX);
        total = total.saturating_add(len);
        if total > max_ids {
            return Err(DecodeError::TooLong {
                len: total,
                max: max_ids,
            });
        }
        for id in start..end {
            // `end <= u32::MAX + 1`, so every id fits.
            each(NetId(id as u32), scope);
        }
        next = end;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(mut gone: Vec<(NetId, bool)>) -> (Vec<u8>, usize, Vec<(NetId, bool)>) {
        let mut w = BitWriter::new();
        let runs = write_runs(&mut w, &mut gone);
        let bytes = w.finish();
        let mut r = BitReader::new(&bytes);
        let mut out = Vec::new();
        read_runs(&mut r, 1 << 20, |id, scope| out.push((id, scope))).expect("the runs decode");
        assert_eq!(out, gone, "the reader returns the sorted, de-duplicated list");
        (bytes, runs, out)
    }

    #[test]
    fn a_burst_of_consecutive_ids_is_one_run_of_a_few_bytes() {
        let gone: Vec<_> = (60_000..61_000).rev().map(|i| (NetId(i), false)).collect();
        let (bytes, runs, out) = round_trip(gone);
        assert_eq!(runs, 1);
        assert_eq!(out.len(), 1000);
        assert!(bytes.len() <= 8, "{} bytes", bytes.len());
    }

    #[test]
    fn gaps_flags_and_repeats_split_runs_and_survive_the_trip() {
        let gone = vec![
            (NetId(7), false),
            (NetId(3), false),
            (NetId(4), false),
            (NetId(5), true),
            (NetId(4), false),
            (NetId(u32::MAX), false),
            (NetId(0), true),
        ];
        let (_, runs, out) = round_trip(gone);
        assert_eq!(
            out,
            vec![
                (NetId(0), true),
                (NetId(3), false),
                (NetId(4), false),
                (NetId(5), true),
                (NetId(7), false),
                (NetId(u32::MAX), false),
            ]
        );
        assert_eq!(runs, 5);
    }

    #[test]
    fn the_bit_counts_match_what_each_record_writes() {
        let cases: Vec<Vec<(NetId, bool)>> = vec![
            vec![(NetId(9), false)],
            vec![(NetId(70_000), true), (NetId(3), false)],
            (60_000..61_000).map(|i| (NetId(i), false)).collect(),
            (0..300u32).map(|i| (NetId(1000 + 3 * i), i % 5 == 0)).collect(),
        ];
        for gone in cases {
            let mut w = BitWriter::new();
            w.write_varint(gone.len() as u64);
            for (id, scope) in &gone {
                w.write_varint(u64::from(id.0));
                w.write_bool(*scope);
            }
            assert_eq!(list_bits(&gone), w.bit_len());
            let mut sorted = gone.clone();
            sort_ids(&mut sorted);
            let mut w = BitWriter::new();
            write_runs(&mut w, &mut sorted);
            assert_eq!(runs_bits(&sorted), w.bit_len());
        }
        // A lone id is shorter as the per-id record; a burst is shorter as runs.
        let lone = [(NetId(9), false)];
        assert!(list_bits(&lone) < runs_bits(&lone));
        let burst: Vec<_> = (60_000..61_000).map(|i| (NetId(i), false)).collect();
        assert!(runs_bits(&burst) < list_bits(&burst));
    }

    #[test]
    fn an_empty_list_is_one_byte() {
        let (bytes, runs, out) = round_trip(Vec::new());
        assert_eq!((bytes.len(), runs, out.len()), (1, 0, 0));
    }

    #[test]
    fn scattered_ids_cost_no_more_than_the_per_id_record() {
        // Every other id: no run joins, each costs a gap, a length and a flag.
        let gone: Vec<_> = (0..1000u32).map(|i| (NetId(50_000 + 2 * i), false)).collect();
        let per_id_bits: usize = gone
            .iter()
            .map(|(id, _)| crate::bits::varint_bits(u64::from(id.0)) + 1)
            .sum();
        let (bytes, runs, _) = round_trip(gone);
        assert_eq!(runs, 1000);
        assert!(
            bytes.len() * 8 <= per_id_bits + 32,
            "{} bytes vs {per_id_bits} bits",
            bytes.len()
        );
    }

    #[test]
    fn hostile_records_are_refused_without_a_panic() {
        // A run past u32::MAX.
        let mut w = BitWriter::new();
        w.write_varint(1);
        w.write_varint(u64::from(u32::MAX));
        w.write_varint(1);
        w.write_bool(false);
        let bytes = w.finish();
        assert!(read_runs(&mut BitReader::new(&bytes), 1 << 20, |_, _| {}).is_err());
        // A run longer than the id cap.
        let mut w = BitWriter::new();
        w.write_varint(1);
        w.write_varint(0);
        w.write_varint(1 << 30);
        w.write_bool(false);
        let bytes = w.finish();
        let mut n = 0usize;
        assert!(read_runs(&mut BitReader::new(&bytes), 1 << 20, |_, _| n += 1).is_err());
        assert_eq!(n, 0, "nothing is handed out before the cap check");
        // A count the frame cannot hold.
        let mut w = BitWriter::new();
        w.write_varint(1000);
        let bytes = w.finish();
        assert!(read_runs(&mut BitReader::new(&bytes), 1 << 20, |_, _| {}).is_err());
        // Truncated inputs at every length.
        let mut w = BitWriter::new();
        let mut gone: Vec<_> = (0..40u32).map(|i| (NetId(i * 3), i % 2 == 0)).collect();
        write_runs(&mut w, &mut gone);
        let bytes = w.finish();
        for cut in 0..bytes.len() {
            let _ = read_runs(&mut BitReader::new(&bytes[..cut]), 1 << 20, |_, _| {});
        }
    }

    #[test]
    fn despawn_run_helpers_match_generic_runs_encoding() {
        let despawns: Vec<(NetId, u32)> = (100..150)
            .chain(200..205)
            .chain(std::iter::once(999))
            .enumerate()
            .map(|(slot, id)| (NetId(id), slot as u32))
            .collect();
        let mut generic: Vec<(NetId, bool)> = despawns.iter().map(|&(id, _)| (id, false)).collect();
        let (bits, runs) = runs_bits_despawns(&despawns);
        assert_eq!(bits, runs_bits(&generic));
        assert_eq!(list_bits_despawns(&despawns), list_bits(&generic));
        let mut w_fast = BitWriter::new();
        write_runs_despawns(&mut w_fast, &despawns, runs);
        let mut w_generic = BitWriter::new();
        let generic_runs = write_runs(&mut w_generic, &mut generic);
        assert_eq!(runs, generic_runs);
        assert_eq!(w_fast.bit_len(), w_generic.bit_len());
        assert_eq!(w_fast.finish(), w_generic.finish());
    }
}
