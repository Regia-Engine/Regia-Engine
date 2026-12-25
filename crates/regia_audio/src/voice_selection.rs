// SPDX-License-Identifier: MPL-2.0
//! Parallel voice selection and culling for many emitters heard by one listener
//! (ADR-16274).
//!
//! A frame presents a batch of ordered [`VoiceRequest`]s — vehicles, shots, one-shots and loops —
//! each asking for a voice near a single listener. The selector scores every request by priority
//! and audible level (the spatial gain folded into the level, so a nearer emitter scores higher),
//! then keeps the top `cap` audible voices, culling the rest. Selection is deterministic: requests
//! of equal priority and level keep their submission order, so the same batch always selects the
//! same voices whatever thread scored them.
//!
//! [`select_serial`] is the reference implementation: it scores requests on the calling thread.
//! [`select_parallel`] scores a batch of more than 5000 requests in chunks on the engine's
//! [`regia_core::tasks::ComputePool`], and scores a batch of 5000 requests or fewer on the calling
//! thread. Both paths then run the *same* stable selection, so they return bit-identical
//! [`VoiceSelection`] results (only the measured [`VoiceSelectionStats::selection_only_ns`] may
//! differ). A host that
//! already retains a [`crate::voices::SoundInstanceId`] per request keeps the handle of every
//! selected index and drops the rest.

use std::cmp::Ordering as CmpOrdering;

use regia_core::math::Vec3;
use regia_ecs::prelude::*;

use crate::spatial::{RolloffCurve, db_to_gain, distance_gain, gain_to_db};

/// What an emitter request is for. Drives ducking activity and stealing elsewhere; here it only
/// records the request's role so the caller can map a selection back to its source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VoiceRequestKind {
    /// A moving vehicle's engine/tyre/wind voice.
    Vehicle,
    /// A single shot (fire-and-forget).
    Shot,
    /// A fire-and-forget one-shot (an impact, a pickup, a UI blip).
    OneShot,
    /// A looping ambience or emitter voice.
    Loop,
}

/// One emitter's request for a voice this frame.
#[derive(Clone, Debug)]
pub struct VoiceRequest {
    /// What the request is for.
    pub kind: VoiceRequestKind,
    /// World-space position of the emitter.
    pub position: Vec3,
    /// Higher survives the voice cap better (announcer > music > sfx); see
    /// [`crate::voices::voice_priority`] for the presets.
    pub priority: f32,
    /// The voice's authored level, dB, before spatialisation (its `base_volume_db`).
    pub volume_db: f32,
    /// The rolloff that turns distance into a gain.
    pub curve: RolloffCurve,
    /// Full volume inside this distance, metres.
    pub min_distance: f32,
    /// Silence past this distance, metres.
    pub max_distance: f32,
}

/// How strongly a request keeps a voice: priority first, then the audible level, which only
/// orders requests of equal priority. Mirrors the `KeepScore` of the serial voice budget so a
/// parallel selection ranks identically.
#[derive(Clone, Copy, Debug)]
struct KeepScore {
    priority: f64,
    level: f64,
}

impl KeepScore {
    /// Total order: priority, then level. `total_cmp` ranks NaN as greater than every value,
    /// which is fine here because the score inputs are already sanitised in [`score_request`].
    fn total_cmp(&self, other: &Self) -> CmpOrdering {
        self.priority
            .total_cmp(&other.priority)
            .then_with(|| self.level.total_cmp(&other.level))
    }
}

/// One request scored for the selection pass, tagged with its submission index so the stable sort
/// can break ties in request order.
#[derive(Clone, Copy, Debug)]
struct Scored {
    score: KeepScore,
    /// Distance gain 0..1 (the spatial amplitude), kept for the audibility gate.
    gain: f32,
    /// Submission index into the batch.
    index: usize,
}

/// Counters for one selection pass, surfaced to tools through the agent protocol.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VoiceSelectionStats {
    /// Requests submitted this frame.
    pub candidates: usize,
    /// Requests that won a voice.
    pub active: usize,
    /// Requests that were culled (inaudible or displaced by a louder voice).
    pub culled: usize,
    /// Time spent scoring and selecting only (not submission), nanoseconds. Measured, so it is
    /// not part of the determinism contract.
    pub selection_only_ns: u64,
    /// Requests whose score was computed. Equal to [`Self::candidates`] for these selectors.
    pub scored: usize,
    /// Selected voices. Equal to [`Self::active`] for these selectors.
    pub playing: usize,
    /// Audible requests that lost the cap. Inaudible requests are culled, not stolen.
    pub stolen: usize,
}

/// The result of a selection pass.
#[derive(Clone, Debug)]
pub struct VoiceSelection {
    /// Submission indices of the selected voices, in request order.
    pub selected: Vec<usize>,
    /// Counters for the pass.
    pub stats: VoiceSelectionStats,
    /// Onset sample of each selected voice, parallel to [`Self::selected`]. Empty when the
    /// caller did not pass clocks ([`select_serial`], [`select_parallel`]).
    pub onsets: Vec<u64>,
}

/// The latest selection counters plus the pass configuration, held as a `Resource` so the agent
/// protocol can report them (`audio.voice_selection`, ADR-16274). A host records it after each
/// selection pass; the selection itself is pure and does not require the resource.
#[derive(Resource, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VoiceSelectionReport {
    /// The counters of the most recent pass.
    pub stats: VoiceSelectionStats,
    /// The voice cap the pass selected against.
    pub cap: usize,
    /// The worker count the parallel path used (0 for a serial pass).
    pub workers: usize,
}

/// Scores one request against `listener`: distance gain, audible level and clamped priority.
#[inline(always)]
fn score_request(listener: Vec3, request: &VoiceRequest, index: usize) -> Scored {
    let distance = (request.position - listener).length();
    let gain = distance_gain(
        &request.curve,
        request.min_distance,
        request.max_distance,
        distance,
    );
    let level_db = request.volume_db + gain_to_db(gain.clamp(0.0, 1.0));
    let priority = if request.priority.is_finite() {
        request.priority.clamp(-1_000_000.0, 1_000_000.0)
    } else {
        crate::voices::voice_priority::NORMAL
    };
    Scored {
        score: KeepScore {
            priority: f64::from(priority),
            level: f64::from(db_to_gain(level_db)),
        },
        gain,
        index,
    }
}

/// The stable top-K selection shared by the serial and parallel paths: sort by priority then
/// level descending, breaking ties by submission index ascending (equal-distance ties keep
/// request order), then keep the top `cap` voices that clear the audibility threshold.
fn stable_select(
    mut scored: Vec<Scored>,
    cap: usize,
    threshold_gain: f32,
) -> (Vec<usize>, VoiceSelectionStats) {
    let candidates = scored.len();
    scored.sort_unstable_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.index.cmp(&b.index)));
    let mut selected = Vec::with_capacity(cap.min(candidates));
    let mut audible_count = 0usize;
    for voice in scored {
        let audible = !voice.gain.is_nan() && voice.gain > threshold_gain;
        if audible {
            audible_count += 1;
            if selected.len() < cap {
                selected.push(voice.index);
            }
        }
    }
    selected.sort_unstable();
    let active = selected.len();
    let stats = VoiceSelectionStats {
        candidates,
        active,
        culled: candidates - active,
        selection_only_ns: 0,
        scored: candidates,
        playing: active,
        stolen: audible_count - active,
    };
    (selected, stats)
}

fn selection(selected: Vec<usize>, stats: VoiceSelectionStats) -> VoiceSelection {
    VoiceSelection {
        selected,
        stats,
        onsets: Vec::new(),
    }
}

/// The serial reference selection: scores every request on the calling thread, then runs the
/// stable selection (`stable_select`).
pub fn select_serial(
    listener: Vec3,
    requests: &[VoiceRequest],
    cap: usize,
    threshold_gain: f32,
) -> VoiceSelection {
    let _span = tracing::info_span!(
        "voice_selection",
        candidates = requests.len(),
        cap,
        workers = 0usize,
    )
    .entered();
    let start = std::time::Instant::now();
    let mut scored = Vec::with_capacity(requests.len());
    for (index, request) in requests.iter().enumerate() {
        scored.push(score_request(listener, request, index));
    }
    let (selected, mut stats) = stable_select(scored, cap, threshold_gain);
    stats.selection_only_ns = start.elapsed().as_nanos() as u64;
    selection(selected, stats)
}

/// Largest batch [`select_parallel`] scores on the calling thread.
///
/// Chunked scoring was slower than the serial loop at 500, 2000 and 5000 requests (ADR-16274).
const SERIAL_MAX_REQUESTS: usize = 5000;

/// The parallel selection. Batches of 5000 requests or fewer are scored on the calling thread
/// ([`select_serial`]); longer batches are scored in chunks on the engine compute pool. Both
/// paths then run the same stable selection (`stable_select`), so the selected set matches
/// [`select_serial`] exactly.
///
/// `workers` is the number of chunks to split a long batch into (each chunk is scored on one
/// pool task); it is clamped to `1..=requests.len()` and is unused when the batch is short
/// enough to stay on the caller. A single listener makes every score independent, so the
/// fan-out needs no shared state.
pub fn select_parallel(
    listener: Vec3,
    requests: &[VoiceRequest],
    cap: usize,
    threshold_gain: f32,
    workers: usize,
) -> VoiceSelection {
    if requests.is_empty() {
        let (selected, stats) = stable_select(Vec::new(), cap, threshold_gain);
        return selection(selected, stats);
    }
    if requests.len() <= SERIAL_MAX_REQUESTS {
        return select_serial(listener, requests, cap, threshold_gain);
    }
    select_parallel_chunks(listener, requests, cap, threshold_gain, workers)
}

/// Chunked scoring on the compute pool, with no length cutover. The bench times this against
/// [`select_serial`]; [`select_parallel`] calls it only for batches of more than 5000 requests.
fn select_parallel_chunks(
    listener: Vec3,
    requests: &[VoiceRequest],
    cap: usize,
    threshold_gain: f32,
    workers: usize,
) -> VoiceSelection {
    if requests.is_empty() {
        let (selected, stats) = stable_select(Vec::new(), cap, threshold_gain);
        return selection(selected, stats);
    }
    let workers = workers.clamp(1, requests.len());
    let _span = tracing::info_span!("voice_selection", candidates = requests.len(), cap, workers,).entered();
    let start = std::time::Instant::now();
    let chunk_size = requests.len().div_ceil(workers);
    let chunked = regia_core::tasks::par_chunks(requests, chunk_size, |chunk_index, chunk| {
        let base = chunk_index * chunk_size;
        chunk
            .iter()
            .enumerate()
            .map(|(offset, request)| score_request(listener, request, base + offset))
            .collect::<Vec<Scored>>()
    });
    let scored = chunked.into_iter().flatten().collect::<Vec<Scored>>();
    let (selected, mut stats) = stable_select(scored, cap, threshold_gain);
    stats.selection_only_ns = start.elapsed().as_nanos() as u64;
    selection(selected, stats)
}

/// Where a candidate sits in its asset when the frame starts.
///
/// `playing` is for the caller that steps the clocks: a selected voice and a virtual voice can
/// advance by different amounts. It does not change [`onset_sample`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VoiceClock {
    /// Asset cursor, seconds. A negative or non-finite cursor yields onset 0.
    pub cursor_secs: f64,
    /// Output sample rate, Hz. Zero yields onset 0.
    pub sample_rate: u32,
    /// True when the caller is treating this candidate as a playing voice.
    pub playing: bool,
}

/// The output sample where this voice's cursor sits.
///
/// `round(max(cursor_secs, 0) * sample_rate)`, half away from zero. A non-finite cursor, a
/// non-finite product, or a zero rate is sample 0.
#[must_use]
pub fn onset_sample(clock: &VoiceClock) -> u64 {
    if clock.sample_rate == 0 || !clock.cursor_secs.is_finite() {
        return 0;
    }
    let product = clock.cursor_secs.max(0.0) * f64::from(clock.sample_rate);
    if !product.is_finite() {
        return 0;
    }
    let rounded = product.round();
    if rounded >= u64::MAX as f64 {
        u64::MAX
    } else {
        rounded as u64
    }
}

fn onsets_of(selected: &[usize], clocks: &[VoiceClock]) -> Vec<u64> {
    selected
        .iter()
        .map(|&index| clocks.get(index).map(onset_sample).unwrap_or(0))
        .collect()
}

/// Scores every request on the caller, one at a time. The reference for [`select_batched`].
fn score_linear(listener: Vec3, requests: &[VoiceRequest]) -> Vec<Scored> {
    let mut scored = Vec::with_capacity(requests.len());
    for (index, request) in requests.iter().enumerate() {
        scored.push(score_request(listener, request, index));
    }
    scored
}

/// Scores four independent requests before the next four, so the log and exp in
/// [`score_request`] can overlap. The score of each request is the same value as
/// [`score_linear`].
fn score_wide(listener: Vec3, requests: &[VoiceRequest]) -> Vec<Scored> {
    let mut scored = Vec::with_capacity(requests.len());
    let mut index = 0;
    let len = requests.len();
    while index + 4 <= len {
        let a = score_request(listener, &requests[index], index);
        let b = score_request(listener, &requests[index + 1], index + 1);
        let c = score_request(listener, &requests[index + 2], index + 2);
        let d = score_request(listener, &requests[index + 3], index + 3);
        scored.push(a);
        scored.push(b);
        scored.push(c);
        scored.push(d);
        index += 4;
    }
    while index < len {
        scored.push(score_request(listener, &requests[index], index));
        index += 1;
    }
    scored
}

fn audible(voice: &Scored, threshold_gain: f32) -> bool {
    !voice.gain.is_nan() && voice.gain > threshold_gain
}

/// Better voices sort first: higher priority, then higher level, then lower submission index.
fn better_first(a: &Scored, b: &Scored) -> CmpOrdering {
    b.score.total_cmp(&a.score).then_with(|| a.index.cmp(&b.index))
}

/// Top-`cap` audible voices without sorting the whole batch.
///
/// The comparator is a total order (the submission index breaks ties), so the set of the best
/// `keep` voices is the same set [`stable_select`] keeps. Inaudible voices do not take slots.
fn select_top(mut scored: Vec<Scored>, cap: usize, threshold_gain: f32) -> (Vec<usize>, VoiceSelectionStats) {
    let candidates = scored.len();
    let mut write = 0;
    let mut read = 0;
    while read < scored.len() {
        if audible(&scored[read], threshold_gain) {
            scored.swap(write, read);
            write += 1;
        }
        read += 1;
    }
    let audible_count = write;
    let keep = cap.min(audible_count);
    if keep > 0 && audible_count > keep {
        scored[..audible_count].select_nth_unstable_by(keep, better_first);
    }
    let mut selected: Vec<usize> = scored[..keep].iter().map(|voice| voice.index).collect();
    selected.sort_unstable();
    let active = selected.len();
    let stats = VoiceSelectionStats {
        candidates,
        active,
        culled: candidates - active,
        selection_only_ns: 0,
        scored: candidates,
        playing: active,
        stolen: audible_count - active,
    };
    (selected, stats)
}

/// The unbatched reference: one-at-a-time scoring and the full stable sort, then each selected
/// voice's onset.
///
/// `clocks` lines up with `requests`. A missing clock is onset 0. [`VoiceClock::playing`] is
/// not read.
pub fn select_unbatched(
    listener: Vec3,
    requests: &[VoiceRequest],
    clocks: &[VoiceClock],
    cap: usize,
    threshold_gain: f32,
) -> VoiceSelection {
    let _span = tracing::info_span!(
        "voice_selection",
        candidates = requests.len(),
        cap,
        workers = 0usize,
    )
    .entered();
    let start = std::time::Instant::now();
    let (selected, mut stats) = stable_select(score_linear(listener, requests), cap, threshold_gain);
    stats.selection_only_ns = start.elapsed().as_nanos() as u64;
    let onsets = onsets_of(&selected, clocks);
    VoiceSelection {
        selected,
        stats,
        onsets,
    }
}

/// The batched path: four-wide scoring and a top-cap partition, then the same onset helper as
/// [`select_unbatched`].
///
/// The selected indices and onsets match [`select_unbatched`]. [`VoiceSelectionStats::selection_only_ns`]
/// is the only field that may differ.
pub fn select_batched(
    listener: Vec3,
    requests: &[VoiceRequest],
    clocks: &[VoiceClock],
    cap: usize,
    threshold_gain: f32,
) -> VoiceSelection {
    let _span = tracing::info_span!(
        "voice_selection",
        candidates = requests.len(),
        cap,
        workers = 1usize,
    )
    .entered();
    let start = std::time::Instant::now();
    let (selected, mut stats) = select_top(score_wide(listener, requests), cap, threshold_gain);
    stats.selection_only_ns = start.elapsed().as_nanos() as u64;
    let onsets = onsets_of(&selected, clocks);
    VoiceSelection {
        selected,
        stats,
        onsets,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(kind: VoiceRequestKind, x: f32, priority: f32, volume_db: f32) -> VoiceRequest {
        VoiceRequest {
            kind,
            position: Vec3::new(x, 0.0, 0.0),
            priority,
            volume_db,
            curve: RolloffCurve::Inverse,
            min_distance: 2.0,
            max_distance: 30.0,
        }
    }

    const LISTENER: Vec3 = Vec3::new(0.0, 0.0, 0.0);

    #[test]
    fn nearer_request_of_equal_priority_wins_the_cap() {
        let requests = vec![
            request(VoiceRequestKind::OneShot, 20.0, 1.0, 0.0),
            request(VoiceRequestKind::OneShot, 2.0, 1.0, 0.0),
        ];
        let sel = select_serial(LISTENER, &requests, 1, 1e-5);
        assert_eq!(sel.selected, vec![1], "the nearer request wins");
        assert_eq!(sel.stats.candidates, 2);
        assert_eq!(sel.stats.active, 1);
        assert_eq!(sel.stats.culled, 1);
    }

    #[test]
    fn parallel_matches_serial_for_every_cap_and_batch_size() {
        for len in [1usize, 5, 500, 2000, 5000] {
            let mut requests = Vec::with_capacity(len);
            for i in 0..len {
                // Deterministic spread: distance, priority and level all vary.
                let x = ((i * 7919) % 1000) as f32 / 10.0;
                let priority = (i % 4) as f32;
                let volume_db = ((i * 31) % 20) as f32 - 10.0;
                requests.push(request(
                    match i % 4 {
                        0 => VoiceRequestKind::Vehicle,
                        1 => VoiceRequestKind::Shot,
                        2 => VoiceRequestKind::OneShot,
                        _ => VoiceRequestKind::Loop,
                    },
                    x,
                    priority,
                    volume_db,
                ));
            }
            for cap in [32usize, 64, 128] {
                let serial = select_serial(LISTENER, &requests, cap, 1e-5);
                for workers in [2usize, 4, 8] {
                    let parallel = select_parallel(LISTENER, &requests, cap, 1e-5, workers);
                    let chunks = select_parallel_chunks(LISTENER, &requests, cap, 1e-5, workers);
                    assert_eq!(
                        parallel.selected, serial.selected,
                        "len {len} cap {cap} workers {workers}"
                    );
                    assert_eq!(
                        chunks.selected, serial.selected,
                        "chunks len {len} cap {cap} workers {workers}"
                    );
                    assert_eq!(parallel.stats.candidates, serial.stats.candidates);
                    assert_eq!(parallel.stats.active, serial.stats.active);
                    assert_eq!(parallel.stats.culled, serial.stats.culled);
                    assert_eq!(chunks.stats.candidates, serial.stats.candidates);
                    assert_eq!(chunks.stats.active, serial.stats.active);
                    assert_eq!(chunks.stats.culled, serial.stats.culled);
                }
            }
        }
    }

    #[test]
    fn equal_distance_ties_break_in_request_order() {
        // All at the same distance and priority: only the cap fits, so the first requests win.
        let requests = (0..4)
            .map(|_| request(VoiceRequestKind::Shot, 5.0, 1.0, 0.0))
            .collect::<Vec<_>>();
        let sel = select_serial(LISTENER, &requests, 2, 1e-5);
        assert_eq!(sel.selected, vec![0, 1], "ties keep submission order");
    }

    #[test]
    fn inaudible_requests_are_culled_even_inside_the_cap() {
        // One near, one far past max_distance (silence).
        let requests = vec![
            request(VoiceRequestKind::Loop, 2.0, 1.0, 0.0),
            request(VoiceRequestKind::Loop, 100.0, 3.0, 0.0),
        ];
        let sel = select_serial(LISTENER, &requests, 8, 1e-5);
        assert_eq!(sel.selected, vec![0], "the silent request is culled");
        assert_eq!(sel.stats.culled, 1);
    }

    #[test]
    fn priority_outranks_distance() {
        let requests = vec![
            request(VoiceRequestKind::Shot, 2.0, 1.0, 0.0),
            request(VoiceRequestKind::Shot, 20.0, 3.0, 0.0),
        ];
        let sel = select_serial(LISTENER, &requests, 1, 1e-5);
        assert_eq!(sel.selected, vec![1], "critical priority beats a nearer sfx");
    }

    #[test]
    fn empty_batch_selects_nothing() {
        let sel = select_serial(LISTENER, &[], 8, 1e-5);
        assert!(sel.selected.is_empty());
        assert_eq!(sel.stats.candidates, 0);
        let par = select_parallel(LISTENER, &[], 8, 1e-5, 4);
        assert!(par.selected.is_empty());
    }

    #[test]
    fn workers_are_clamped_to_the_batch_size() {
        let requests = vec![request(VoiceRequestKind::OneShot, 3.0, 1.0, 0.0); 3];
        for workers in [0usize, 1, 2, 4, 8, 1000] {
            let serial = select_serial(LISTENER, &requests, 8, 1e-5);
            let parallel = select_parallel(LISTENER, &requests, 8, 1e-5, workers);
            assert_eq!(parallel.selected, serial.selected, "workers {workers}");
        }
    }

    /// Observational timing sweep: serial vs 2/4/8 workers across the contract's batch sizes and
    /// caps. Five repetitions, median printed; no wall-clock assertion (the host is shared). Times
    /// the chunked scorer (`select_parallel_chunks`), not the production cutover, and checks both
    /// that scorer and `select_parallel` return the same voices as `select_serial` on every cell.
    /// The compute pool is sized to `REGIA_VOICE_BENCH_THREADS` (default 4, the timing-core pin)
    /// before any chunk runs. Run with `--ignored --nocapture voice_selection_bench`.
    #[test]
    #[ignore = "observational bench; no wall-clock assertion"]
    fn voice_selection_bench() {
        use std::time::Instant;

        let threads = std::env::var("REGIA_VOICE_BENCH_THREADS")
            .ok()
            .and_then(|text| text.parse::<usize>().ok())
            .filter(|count| *count >= 1)
            .unwrap_or(4);
        let sizes = regia_core::tasks::init(regia_core::tasks::TaskPoolOptions {
            compute_threads: Some(threads),
            ..regia_core::tasks::TaskPoolOptions::default()
        });
        let load = std::fs::read_to_string("/proc/loadavg").unwrap_or_default();
        println!(
            "voice_selection pool_requested={threads} compute={} async={} io={} loadavg={}",
            sizes.compute,
            sizes.async_compute,
            sizes.io,
            load.trim()
        );

        const REPS: usize = 5;
        const FRAMES: u32 = 200;
        for len in [500usize, 2000, 5000] {
            let mut requests = Vec::with_capacity(len);
            for i in 0..len {
                let x = ((i * 7919) % 1000) as f32 / 10.0;
                let priority = (i % 4) as f32;
                let volume_db = ((i * 31) % 20) as f32 - 10.0;
                requests.push(request(
                    match i % 4 {
                        0 => VoiceRequestKind::Vehicle,
                        1 => VoiceRequestKind::Shot,
                        2 => VoiceRequestKind::OneShot,
                        _ => VoiceRequestKind::Loop,
                    },
                    x,
                    priority,
                    volume_db,
                ));
            }
            for cap in [32usize, 64, 128] {
                let serial_once = select_serial(LISTENER, &requests, cap, 1e-5);
                for workers in [2usize, 4, 8] {
                    let parallel = select_parallel(LISTENER, &requests, cap, 1e-5, workers);
                    let chunks = select_parallel_chunks(LISTENER, &requests, cap, 1e-5, workers);
                    assert_eq!(
                        parallel.selected, serial_once.selected,
                        "len {len} cap {cap} workers {workers}"
                    );
                    assert_eq!(
                        chunks.selected, serial_once.selected,
                        "chunks len {len} cap {cap} workers {workers}"
                    );
                    assert_eq!(parallel.stats.candidates, serial_once.stats.candidates);
                    assert_eq!(parallel.stats.active, serial_once.stats.active);
                    assert_eq!(parallel.stats.culled, serial_once.stats.culled);
                    assert_eq!(chunks.stats.candidates, serial_once.stats.candidates);
                    assert_eq!(chunks.stats.active, serial_once.stats.active);
                    assert_eq!(chunks.stats.culled, serial_once.stats.culled);
                }

                let mut serial_reps = Vec::with_capacity(REPS);
                for _ in 0..REPS {
                    let start = Instant::now();
                    for _ in 0..FRAMES {
                        std::hint::black_box(select_serial(LISTENER, &requests, cap, 1e-5));
                    }
                    serial_reps.push(start.elapsed().as_nanos() / u128::from(FRAMES));
                }
                let serial_ns = median_ns(&serial_reps);
                println!(
                    "voice_selection len={len} cap={cap} path=serial reps_ns={serial_reps:?} median_ns={serial_ns}"
                );
                for workers in [2usize, 4, 8] {
                    let mut par_reps = Vec::with_capacity(REPS);
                    for _ in 0..REPS {
                        let start = Instant::now();
                        for _ in 0..FRAMES {
                            std::hint::black_box(select_parallel_chunks(
                                LISTENER, &requests, cap, 1e-5, workers,
                            ));
                        }
                        par_reps.push(start.elapsed().as_nanos() / u128::from(FRAMES));
                    }
                    let par_ns = median_ns(&par_reps);
                    println!(
                        "voice_selection len={len} cap={cap} path=parallel workers={workers} reps_ns={par_reps:?} median_ns={par_ns}"
                    );
                }
            }
        }
    }

    /// Middle sample of an odd-length list. Does not reorder `samples`.
    fn median_ns(samples: &[u128]) -> u128 {
        let mut sorted = samples.to_vec();
        sorted.sort_unstable();
        sorted[sorted.len() / 2]
    }

    #[test]
    fn onset_sample_rounds_half_away_from_zero_and_rejects_bad_clocks() {
        let clock = |cursor_secs, sample_rate| VoiceClock {
            cursor_secs,
            sample_rate,
            playing: false,
        };
        assert_eq!(onset_sample(&clock(1.0, 48_000)), 48_000);
        assert_eq!(onset_sample(&clock(0.5, 1)), 1, "0.5 rounds away from zero");
        assert_eq!(onset_sample(&clock(-2.0, 48_000)), 0);
        assert_eq!(onset_sample(&clock(f64::NAN, 48_000)), 0);
        assert_eq!(onset_sample(&clock(f64::INFINITY, 48_000)), 0);
        assert_eq!(onset_sample(&clock(1.0, 0)), 0);
        assert_eq!(
            onset_sample(&VoiceClock {
                cursor_secs: 1.0,
                sample_rate: 48_000,
                playing: true,
            }),
            48_000,
            "playing does not change the onset"
        );
    }

    /// A recorded emitter table (a seeded generator, not an asset). Several frames step a
    /// selected voice and a virtual voice by different amounts, so a wrong set changes the next
    /// onset.
    fn recorded_scene(n: usize, seed: u64) -> (Vec<VoiceRequest>, Vec<VoiceClock>) {
        let mut state = seed | 1;
        let mut next = || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            state
        };
        let mut requests = Vec::with_capacity(n);
        let mut clocks = Vec::with_capacity(n);
        for _ in 0..n {
            let raw = next();
            let x = (raw % 10_000) as f32 / 100.0;
            let priority = (raw % 5) as f32;
            let volume_db = ((raw >> 8) % 24) as f32 - 12.0;
            let kind = match raw % 4 {
                0 => VoiceRequestKind::Vehicle,
                1 => VoiceRequestKind::Shot,
                2 => VoiceRequestKind::OneShot,
                _ => VoiceRequestKind::Loop,
            };
            requests.push(request(kind, x, priority, volume_db));
            clocks.push(VoiceClock {
                cursor_secs: ((raw >> 16) % 48_000) as f64 / 48_000.0,
                sample_rate: if raw % 2 == 0 { 48_000 } else { 44_100 },
                playing: false,
            });
        }
        (requests, clocks)
    }

    fn step_clocks(clocks: &mut [VoiceClock], selected: &[usize]) {
        let dt = 1.0 / 60.0;
        for (index, clock) in clocks.iter_mut().enumerate() {
            let playing = selected.binary_search(&index).is_ok();
            clock.playing = playing;
            clock.cursor_secs += if playing { dt } else { dt * 0.25 };
        }
    }

    #[test]
    fn batched_matches_unbatched_voices_and_onsets() {
        for (len, seed) in [(64usize, 1u64), (256, 2), (1024, 3)] {
            let (mut requests, mut clocks) = recorded_scene(len, seed);
            for cap in [8usize, 32] {
                for frame in 0..6 {
                    let unbatched = select_unbatched(LISTENER, &requests, &clocks, cap, 1e-5);
                    let batched = select_batched(LISTENER, &requests, &clocks, cap, 1e-5);
                    assert_eq!(
                        batched.selected, unbatched.selected,
                        "len {len} cap {cap} frame {frame} voices"
                    );
                    assert_eq!(
                        batched.onsets, unbatched.onsets,
                        "len {len} cap {cap} frame {frame} onsets"
                    );
                    assert_eq!(batched.onsets.len(), batched.selected.len());
                    assert_eq!(batched.stats.candidates, unbatched.stats.candidates);
                    assert_eq!(batched.stats.scored, unbatched.stats.scored);
                    assert_eq!(batched.stats.scored, len);
                    assert_eq!(batched.stats.playing, unbatched.stats.playing);
                    assert_eq!(batched.stats.playing, unbatched.stats.active);
                    assert_eq!(batched.stats.stolen, unbatched.stats.stolen);
                    assert_eq!(batched.stats.active, unbatched.stats.active);
                    assert_eq!(batched.stats.culled, unbatched.stats.culled);
                    assert_eq!(batched.stats.culled, len - batched.stats.active);
                    step_clocks(&mut clocks, &unbatched.selected);
                    if frame == 2 {
                        requests.swap(0, len - 1);
                    }
                }
            }
        }
    }

    /// Observational timing of [`select_batched`] against [`select_unbatched`] at 64, 256 and
    /// 1024 candidates. Five repetitions, median printed; no wall-clock assertion. Run with
    /// `--ignored --nocapture voice_selection_batched_bench`.
    #[test]
    #[ignore = "observational bench; no wall-clock assertion"]
    fn voice_selection_batched_bench() {
        use std::time::Instant;

        let load = std::fs::read_to_string("/proc/loadavg").unwrap_or_default();
        println!("voice_selection_batched loadavg={}", load.trim());
        const REPS: usize = 5;
        const FRAMES: u32 = 200;
        for len in [64usize, 256, 1024] {
            let (requests, clocks) = recorded_scene(len, 0xA11D_5EED);
            for cap in [8usize, 32] {
                let once_u = select_unbatched(LISTENER, &requests, &clocks, cap, 1e-5);
                let once_b = select_batched(LISTENER, &requests, &clocks, cap, 1e-5);
                assert_eq!(once_b.selected, once_u.selected);
                assert_eq!(once_b.onsets, once_u.onsets);
                let mut unbatched_reps = Vec::with_capacity(REPS);
                let mut batched_reps = Vec::with_capacity(REPS);
                for _ in 0..REPS {
                    let start = Instant::now();
                    for _ in 0..FRAMES {
                        std::hint::black_box(select_unbatched(LISTENER, &requests, &clocks, cap, 1e-5));
                    }
                    unbatched_reps.push(start.elapsed().as_nanos() / u128::from(FRAMES));
                    let start = Instant::now();
                    for _ in 0..FRAMES {
                        std::hint::black_box(select_batched(LISTENER, &requests, &clocks, cap, 1e-5));
                    }
                    batched_reps.push(start.elapsed().as_nanos() / u128::from(FRAMES));
                }
                println!(
                    "voice_selection_batched len={len} cap={cap} unbatched_ns={unbatched_reps:?} median_ns={} batched_ns={batched_reps:?} median_ns={}",
                    median_ns(&unbatched_reps),
                    median_ns(&batched_reps)
                );
            }
        }
    }
}
