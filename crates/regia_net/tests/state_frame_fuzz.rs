// SPDX-License-Identifier: MPL-2.0
//! ADR-8761: the client's state-frame apply path (`client_apply_state_frame` and the record
//! decoders under it) under seeded mutations of recorded frames. Fixed seeds, fixed iteration
//! counts, no wall clock: a failure names the seed, the iteration and the input.

use regia_net::bits::{BitReader, BitWriter};
use regia_net::testing::state_frame_fuzz::{
    Report, apply, apply_after, apply_after_counted, recorded, recorded_templates, run, run_templates,
    scratch_world, with_extra_record,
};

fn run_or_report(seed: u64, iterations: usize) -> Report {
    match run(seed, iterations) {
        Ok(report) => report,
        Err(f) => panic!(
            "seed {seed:#x} iteration {} (recorded frame {}): {}\ninput: {:02x?}",
            f.iteration, f.frame, f.message, f.input
        ),
    }
}

/// The recording covers the paths the fuzz is for: several frames, spawns and deltas.
#[test]
fn the_recording_is_deterministic_and_applies_cleanly() {
    let frames = recorded();
    assert!(frames.len() >= 20, "{} frames", frames.len());
    assert_eq!(
        regia_net::testing::state_frame_fuzz::record(),
        frames,
        "the same session records the same bytes"
    );
    let (last, prefix) = frames.split_last().expect("frames");
    assert_eq!(apply_after(prefix, last, &[]), Ok(true));
    // Applied in order, the recording spawns and updates copies with no error.
    let (applied, c) =
        regia_net::testing::state_frame_fuzz::apply_after_counted(&frames[..1], &frames[1], &frames[2..])
            .expect("bounds");
    assert!(applied);
    assert!(c.applied >= 20, "{c:?}");
    assert_eq!((c.record_errors, c.baseline_missing), (0, 0), "{c:?}");
}

/// A bounded run: 1500 mutations under one fixed seed, no panic and no broken bound.
#[test]
fn mutated_state_frames_never_panic_the_client() {
    let report = run_or_report(0x57a7_e0f2, 1500);
    assert_eq!(report.applied + report.refused, 1500);
    assert!(report.applied > 0 && report.refused > 0, "{report:?}");
    // The mutations reach the record decoders: records still apply, and damaged ones are caught
    // one by one rather than by the frame's framing.
    assert!(
        report.records_applied > 0 && report.record_errors > 0,
        "{report:?}"
    );
    eprintln!("state frame fuzz: {report:?}");
}

/// A second seed, so a fix for one input is not tuned to one stream.
#[test]
fn mutated_state_frames_never_panic_the_client_second_seed() {
    run_or_report(0x0dd_ba11, 1500);
}

/// ADR-8761, found by `regia_agent`'s registry (`net.state_frame_apply: hostile leading word was
/// accepted`): a frame whose tag is not `STATE` (7) or `STATE_ENTROPY` (8) was applied as a state
/// frame. The runtime routes only those tags to the apply path, which now checks it too.
#[test]
fn a_frame_of_another_tag_is_not_a_state_frame() {
    let frames = recorded();
    let fixture = frames.iter().max_by_key(|f| f.len()).expect("frames");
    for tag in [0u8, 1, 4, 6, 9, 0xff] {
        let mut other = fixture.clone();
        other[0] = tag;
        let mut world = scratch_world();
        assert!(
            apply(&mut world, &other).is_err(),
            "tag {tag} applied as a state frame"
        );
    }
    let mut hostile = fixture.clone();
    hostile[..4].fill(0xff);
    assert!(apply(&mut scratch_world(), &hostile).is_err());
    assert!(
        apply(&mut scratch_world(), fixture).is_ok(),
        "the fixture itself applies"
    );
}

/// ADR-8850: the scratch world carries the smallest cap the recording fits (four ids get spawn
/// records: three live ones plus the copy whose despawn notice travels on the reliable tick
/// frame, never in a `STATE` frame, so its ring stays), so the cap refusal path of ADR-8760 and
/// the "maps <= cap" bound of `apply_after_counted` are reachable (at the default 65536 the
/// bound is vacuous). A further fresh id in a spawn record appended to a
/// recorded frame refuses that frame whole instead of growing the maps.
#[test]
fn a_fourth_fresh_id_past_the_scratch_cap_is_refused() {
    let frames = recorded();
    let cap = scratch_world()
        .resource::<regia_net::replication::ClientReplication>()
        .state
        .cap();
    assert_eq!(cap, 4, "the scratch cap is what the recording holds");
    let (last, prefix) = frames.split_last().expect("frames");
    let mutated = with_extra_record(last, frames.first().expect("frames"), 4095).expect("re-encoded frame");
    let (applied, c) = apply_after_counted(prefix, &mutated, &[]).expect("no bound was broken on the way");
    assert!(!applied, "the frame with a further fresh id is refused");
    assert!(c.over_cap >= 1, "the refusal is counted: {c:?}");
}

/// ADR-16196: the template recording's burst frame carries spawn records that refer to the
/// frame's template, and applied in order it spawns every copy with no error.
#[test]
fn the_template_recording_carries_references_and_applies_cleanly() {
    let frames = recorded_templates();
    assert!(frames.len() >= 8, "{} frames", frames.len());
    assert_eq!(
        regia_net::testing::state_frame_fuzz::record_templates(),
        frames,
        "the same session records the same bytes"
    );
    let (applied, c) = apply_after_counted(&frames[..1], &frames[1], &frames[2..]).expect("bounds");
    assert!(applied);
    assert_eq!(
        c.template_spawns, 2,
        "two of the burst's three spawns are references: {c:?}"
    );
    assert_eq!((c.record_errors, c.baseline_missing), (0, 0), "{c:?}");
}

/// A record of a state frame: its id, where its body starts (bits into the frame) and its length.
struct RecordAt {
    id: u64,
    at: usize,
    len: usize,
}

/// The records of a plain (`TAG_STATE`) frame.
fn records(frame: &[u8]) -> Vec<RecordAt> {
    let mut r = BitReader::new(frame);
    assert_eq!(r.read_bits(8).expect("tag"), 7, "a plain state frame");
    let _tick = r.read_varint().expect("tick");
    let _seq = r.read_varint().expect("seq");
    let n = r.read_varint().expect("count");
    (0..n)
        .map(|_| {
            let id = r.read_varint().expect("id");
            let len = r.read_varint().expect("len") as usize;
            let at = r.bit_pos();
            for _ in 0..len {
                r.read_bool().expect("body");
            }
            RecordAt { id, at, len }
        })
        .collect()
}

/// The spawn-kind code of a spawn record of the frame's tick (`None` for any other record).
fn spawn_code(frame: &[u8], rec: &RecordAt) -> Option<u64> {
    let mut r = BitReader::new(frame);
    for _ in 0..rec.at {
        r.read_bool().ok()?;
    }
    // Kind 0 (spawn), version ago 0 (one clear bit), then the spawn-kind code.
    (r.read_bits(2).ok()? == 0 && !r.read_bool().ok()?).then(|| r.read_bits(2).ok())?
}

/// Copies bits `from..to` of `src` into `w`.
fn copy_bits(src: &[u8], from: usize, to: usize, w: &mut BitWriter) {
    let mut r = BitReader::new(src);
    for _ in 0..from {
        r.read_bool().expect("skip");
    }
    for _ in from..to {
        w.write_bool(r.read_bool().expect("bit"));
    }
}

/// Re-frames `frame` with the records `keep` lets through, after `edit` had each one's body.
fn reframe(frame: &[u8], keep: impl Fn(usize) -> bool, edit: impl Fn(usize, &mut BitWriter)) -> Vec<u8> {
    let recs = records(frame);
    let mut r = BitReader::new(frame);
    let _ = r.read_bits(8);
    let tick = r.read_varint().expect("tick");
    let seq = r.read_varint().expect("seq");
    let mut w = BitWriter::new();
    w.write_bits(7, 8);
    w.write_varint(tick);
    w.write_varint(seq);
    let kept: Vec<usize> = (0..recs.len()).filter(|i| keep(*i)).collect();
    w.write_varint(kept.len() as u64);
    for i in kept {
        let rec = &recs[i];
        let mut body = BitWriter::new();
        copy_bits(frame, rec.at, rec.at + rec.len, &mut body);
        edit(i, &mut body);
        w.write_varint(rec.id);
        w.write_varint(body.bit_len() as u64);
        copy_bits(body.as_bytes(), 0, body.bit_len(), &mut w);
    }
    w.finish()
}

/// ADR-16196: a reference reads only a template the frame wrote before it. With the burst's full
/// record gone, or turned into a reference itself (a record that fails before it is a
/// template), every reference after it is refused and its copy resyncs; the frame still applies
/// and nothing reads another record's state.
#[test]
fn a_reference_without_a_template_before_it_is_refused() {
    let frames = recorded_templates();
    let (b, frame) = frames
        .iter()
        .enumerate()
        .find(|(_, f)| records(f).iter().any(|r| spawn_code(f, r) == Some(3)))
        .expect("the burst frame");
    let recs = records(frame);
    let codes: Vec<Option<u64>> = recs.iter().map(|r| spawn_code(frame, r)).collect();
    let full = codes
        .iter()
        .position(|c| *c == Some(0))
        .expect("the full spawn record");
    assert_eq!(
        codes.iter().filter(|c| **c == Some(3)).count(),
        2,
        "two references: {codes:?}"
    );
    assert!(
        codes[..full].iter().all(|c| *c != Some(3)),
        "the references follow the template: {codes:?}"
    );
    // The re-framing itself is faithful.
    assert_eq!(reframe(frame, |_| true, |_, _| {}), *frame);
    let prefix = &frames[..b];
    let check = |mutated: &[u8], errors: u64| {
        let (applied, c) = apply_after_counted(prefix, mutated, &[]).expect("bounds");
        assert!(applied, "the frame applies; its bad records resync");
        assert_eq!(c.template_spawns, 0, "no reference read a template: {c:?}");
        assert_eq!(c.record_errors, errors, "{c:?}");
    };
    // No full record: both references refer to nothing.
    check(&reframe(frame, |i| i != full, |_, _| {}), 2);
    // The full record's code turned into 3: it fails before it is a template, and so do the
    // references after it.
    let as_ref = reframe(
        frame,
        |_| true,
        |i, body| {
            if i == full {
                let mut out = BitWriter::new();
                copy_bits(body.as_bytes(), 0, 3, &mut out);
                out.write_bits(3, 2);
                copy_bits(body.as_bytes(), 5, body.bit_len(), &mut out);
                *body = out;
            }
        },
    );
    check(&as_ref, 3);
}

/// Mutations of the template recording: the reference decoder never panics and keeps the bounds.
#[test]
fn mutated_template_frames_never_panic_the_client() {
    for seed in [0x7e3b_0001u64, 0x7e3b_0002] {
        let report = match run_templates(seed, 1500) {
            Ok(report) => report,
            Err(f) => panic!(
                "seed {seed:#x} iteration {} (recorded frame {}): {}\ninput: {:02x?}",
                f.iteration, f.frame, f.message, f.input
            ),
        };
        assert_eq!(report.applied + report.refused, 1500);
        assert!(
            report.records_applied > 0 && report.record_errors > 0,
            "{report:?}"
        );
    }
}
