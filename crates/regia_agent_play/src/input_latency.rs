// SPDX-License-Identifier: MPL-2.0
//! `play.input_latency` (ADR-10506, book/agents/input-latency.md).
//!
//! An agent-visible stamp of an injected input: the sample time on a caller-advanced clock, and
//! the present return of the earliest frame whose simulation read that sample. p50 and p99 are
//! nearest-rank percentiles of those latencies, in display intervals. The FIFO interval is an
//! argument of the function. The clock does not read wall time, and the function does not sleep.
//! A measurement on a device's own display is a later run.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use crate::protocol::{INVALID_PARAMS, NOT_FOUND, RpcError};

/// Most injected samples one call accepts. A larger array is `input_latency_too_many`.
const MAX_SAMPLES: usize = 4096;
/// Most presented frames one call accepts. A larger array is `input_latency_too_many`.
const MAX_FRAMES: usize = 4096;
/// Most sample ids in one frame's read list. A longer list is `input_latency_too_many`.
const MAX_READ: usize = 256;

/// One injected input sample, recorded by the caller.
#[doc(hidden)]
pub struct InjectedSample {
    /// Sample id. A frame's read list names this id when the simulation read the sample.
    #[doc(hidden)]
    pub id: u64,
    /// Caller-clock tick when the sample was taken.
    #[doc(hidden)]
    pub sample_at: u64,
}

/// One presented frame, recorded by the caller.
#[doc(hidden)]
pub struct PresentedFrame {
    /// Frame index the stamp reports when this frame consumed a sample.
    #[doc(hidden)]
    pub frame: u64,
    /// Sample ids the simulation read for this frame. A repeated id counts once.
    #[doc(hidden)]
    pub read: Vec<u64>,
    /// Caller-clock tick when present returned.
    #[doc(hidden)]
    pub present_return_at: u64,
}

/// A latency as caller-clock ticks and as a reduced fraction of the FIFO interval.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[doc(hidden)]
pub struct DisplayIntervals {
    /// Latency in caller-clock ticks (`present_return_at - sample_at`).
    #[doc(hidden)]
    pub ticks: u64,
    /// Numerator of `ticks / fifo_interval`, reduced by their greatest common divisor.
    #[doc(hidden)]
    pub num: u64,
    /// Denominator of that fraction. `1` when the latency is a whole number of intervals,
    /// including a latency of 0.
    #[doc(hidden)]
    pub den: u64,
}

/// The stamp of one sample: the earliest frame that read it, and the latency.
#[doc(hidden)]
pub struct SampleStamp {
    /// Sample id.
    #[doc(hidden)]
    pub id: u64,
    /// Caller-clock tick when the sample was taken.
    #[doc(hidden)]
    pub sample_at: u64,
    /// Frame index of the earliest frame that read the sample.
    #[doc(hidden)]
    pub frame: u64,
    /// Caller-clock tick when that frame's present returned.
    #[doc(hidden)]
    pub present_return_at: u64,
    /// Latency from the sample to that present return.
    #[doc(hidden)]
    pub intervals: DisplayIntervals,
}

/// p50 and p99 of a set of sample stamps, in display intervals.
#[doc(hidden)]
pub struct LatencyStamp {
    /// The FIFO interval the fractions use, in caller-clock ticks.
    #[doc(hidden)]
    pub fifo_interval: u64,
    /// One stamp per input sample, in the order the samples were given.
    #[doc(hidden)]
    pub samples: Vec<SampleStamp>,
    /// Nearest-rank 50th percentile of the latencies.
    #[doc(hidden)]
    pub p50: DisplayIntervals,
    /// Nearest-rank 99th percentile of the latencies.
    #[doc(hidden)]
    pub p99: DisplayIntervals,
}

/// Why a stamp could not be computed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[doc(hidden)]
pub enum LatencyError {
    /// `samples` is empty.
    Empty,
    /// `fifo_interval` is 0.
    Fifo,
    /// More than 4096 samples, 4096 frames, or 256 ids in one read list.
    TooMany,
    /// A sample id or a frame index is repeated.
    Duplicate,
    /// A frame lists a sample, and that frame's present returned before the sample.
    Clock,
    /// No frame read this sample at or after the sample time.
    Unread {
        /// The sample id no frame read.
        id: u64,
    },
}

/// Pair each sample with the earliest frame that read it, and summarize the latencies.
///
/// `fifo_interval` is the display interval in the same ticks as the recorded times. It is not a
/// delay. The rank of percentile `p` in `n` samples is `ceil(p / 100 * n)` (1-based), computed
/// as `(p * n).div_ceil(100)`.
#[doc(hidden)]
pub fn stamp(
    samples: &[InjectedSample],
    frames: &[PresentedFrame],
    fifo_interval: u64,
) -> Result<LatencyStamp, LatencyError> {
    if fifo_interval == 0 {
        return Err(LatencyError::Fifo);
    }
    if samples.is_empty() {
        return Err(LatencyError::Empty);
    }
    if samples.len() > MAX_SAMPLES
        || frames.len() > MAX_FRAMES
        || frames.iter().any(|frame| frame.read.len() > MAX_READ)
    {
        return Err(LatencyError::TooMany);
    }
    if duplicated(samples.iter().map(|sample| sample.id))
        || duplicated(frames.iter().map(|frame| frame.frame))
    {
        return Err(LatencyError::Duplicate);
    }

    let mut readers: BTreeMap<u64, Vec<usize>> = BTreeMap::new();
    for (index, frame) in frames.iter().enumerate() {
        let mut ids = frame.read.clone();
        ids.sort_unstable();
        ids.dedup();
        for id in ids {
            readers.entry(id).or_default().push(index);
        }
    }

    let mut stamped = Vec::with_capacity(samples.len());
    for sample in samples {
        let Some(hits) = readers.get(&sample.id) else {
            return Err(LatencyError::Unread { id: sample.id });
        };
        let mut best: Option<&PresentedFrame> = None;
        for index in hits {
            let Some(frame) = frames.get(*index) else {
                continue;
            };
            if frame.present_return_at < sample.sample_at {
                return Err(LatencyError::Clock);
            }
            let earlier = match best {
                None => true,
                Some(current) => {
                    (frame.present_return_at, frame.frame) < (current.present_return_at, current.frame)
                }
            };
            if earlier {
                best = Some(frame);
            }
        }
        let Some(frame) = best else {
            return Err(LatencyError::Unread { id: sample.id });
        };
        let Some(ticks) = frame.present_return_at.checked_sub(sample.sample_at) else {
            return Err(LatencyError::Clock);
        };
        stamped.push(SampleStamp {
            id: sample.id,
            sample_at: sample.sample_at,
            frame: frame.frame,
            present_return_at: frame.present_return_at,
            intervals: intervals(ticks, fifo_interval),
        });
    }

    let mut ticks: Vec<u64> = stamped.iter().map(|sample| sample.intervals.ticks).collect();
    ticks.sort_unstable();
    let p50 = intervals(percentile(&ticks, 50), fifo_interval);
    let p99 = intervals(percentile(&ticks, 99), fifo_interval);
    Ok(LatencyStamp {
        fifo_interval,
        samples: stamped,
        p50,
        p99,
    })
}

/// `play.input_latency`. Computes the stamp from the payload. The world is not read.
#[doc(hidden)]
pub fn input_latency(params: &Value) -> Result<Value, RpcError> {
    crate::params::check_known_and_types("play.input_latency", params, &[])?;
    let fifo_interval = match crate::params::opt_u64(params, "fifo_interval")? {
        Some(interval) => interval,
        None => {
            return Err(bad(
                "input_latency_params",
                "`fifo_interval` is required",
                "pass the display interval in the same ticks as sample_at and present_return_at",
            ));
        }
    };
    let Some(samples_in) = crate::params::opt_array(params, "samples")? else {
        return Err(bad(
            "input_latency_params",
            "`samples` is required",
            "pass an array of {id, sample_at} objects",
        ));
    };
    let Some(frames_in) = crate::params::opt_array(params, "frames")? else {
        return Err(bad(
            "input_latency_params",
            "`frames` is required",
            "pass an array of {frame, read, present_return_at} objects",
        ));
    };
    if samples_in.len() > MAX_SAMPLES || frames_in.len() > MAX_FRAMES {
        return Err(too_many());
    }
    let mut samples = Vec::with_capacity(samples_in.len());
    for (index, value) in samples_in.iter().enumerate() {
        samples.push(parse_sample(value, index)?);
    }
    let mut frames = Vec::with_capacity(frames_in.len());
    for (index, value) in frames_in.iter().enumerate() {
        frames.push(parse_frame(value, index)?);
    }
    match stamp(&samples, &frames, fifo_interval) {
        Ok(stamp) => Ok(stamp_json(&stamp)),
        Err(error) => Err(from_stamp(error)),
    }
}

fn duplicated(ids: impl Iterator<Item = u64>) -> bool {
    let mut ids: Vec<u64> = ids.collect();
    ids.sort_unstable();
    ids.windows(2).any(|pair| pair[0] == pair[1])
}

fn intervals(ticks: u64, fifo: u64) -> DisplayIntervals {
    let divisor = gcd(ticks, fifo);
    if divisor == 0 {
        return DisplayIntervals {
            ticks,
            num: 0,
            den: 1,
        };
    }
    DisplayIntervals {
        ticks,
        num: ticks / divisor,
        den: fifo / divisor,
    }
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let remainder = a % b;
        a = b;
        b = remainder;
    }
    a
}

/// 1-based nearest rank of percentile `p` (0..=100) over a non-empty ascending slice.
fn percentile(sorted: &[u64], p: u64) -> u64 {
    let Ok(n) = u64::try_from(sorted.len()) else {
        return 0;
    };
    if n == 0 {
        return 0;
    }
    let mut rank = p.saturating_mul(n).div_ceil(100);
    if rank < 1 {
        rank = 1;
    }
    if rank > n {
        rank = n;
    }
    let Some(index) = rank.checked_sub(1).and_then(|index| usize::try_from(index).ok()) else {
        return 0;
    };
    match sorted.get(index) {
        Some(ticks) => *ticks,
        None => 0,
    }
}

fn stamp_json(stamp: &LatencyStamp) -> Value {
    let samples: Vec<Value> = stamp
        .samples
        .iter()
        .map(|sample| {
            json!({
                "id": sample.id,
                "sample_at": sample.sample_at,
                "frame": sample.frame,
                "present_return_at": sample.present_return_at,
                "ticks": sample.intervals.ticks,
                "intervals_num": sample.intervals.num,
                "intervals_den": sample.intervals.den,
            })
        })
        .collect();
    json!({
        "fifo_interval": stamp.fifo_interval,
        "count": stamp.samples.len(),
        "percentile": "nearest_rank",
        "unit": "display_intervals",
        "samples": samples,
        "p50": fraction_json(stamp.p50),
        "p99": fraction_json(stamp.p99),
    })
}

fn fraction_json(intervals: DisplayIntervals) -> Value {
    json!({
        "ticks": intervals.ticks,
        "num": intervals.num,
        "den": intervals.den,
    })
}

fn parse_sample(value: &Value, index: usize) -> Result<InjectedSample, RpcError> {
    let Some(object) = value.as_object() else {
        return Err(bad(
            "input_latency_params",
            format!("samples[{index}] must be an object"),
            "each sample is {id, sample_at}",
        ));
    };
    if let Some(unknown) = unknown_key(object, &["id", "sample_at"]) {
        return Err(bad(
            "input_latency_params",
            format!("samples[{index}] has no field `{unknown}`"),
            "a sample has id and sample_at",
        ));
    }
    Ok(InjectedSample {
        id: require_u64(object, "id", &format!("samples[{index}]"))?,
        sample_at: require_u64(object, "sample_at", &format!("samples[{index}]"))?,
    })
}

fn parse_frame(value: &Value, index: usize) -> Result<PresentedFrame, RpcError> {
    let Some(object) = value.as_object() else {
        return Err(bad(
            "input_latency_params",
            format!("frames[{index}] must be an object"),
            "each frame is {frame, read, present_return_at}",
        ));
    };
    if let Some(unknown) = unknown_key(object, &["frame", "read", "present_return_at"]) {
        return Err(bad(
            "input_latency_params",
            format!("frames[{index}] has no field `{unknown}`"),
            "a frame has frame, read and present_return_at",
        ));
    }
    let frame = require_u64(object, "frame", &format!("frames[{index}]"))?;
    let present_return_at = require_u64(object, "present_return_at", &format!("frames[{index}]"))?;
    let read = match object.get("read") {
        None | Some(Value::Null) => {
            return Err(bad(
                "input_latency_params",
                format!("frames[{index}].read is required"),
                "pass the sample ids the simulation read, or an empty array",
            ));
        }
        Some(value) => read_ids(value, index)?,
    };
    Ok(PresentedFrame {
        frame,
        read,
        present_return_at,
    })
}

fn read_ids(value: &Value, index: usize) -> Result<Vec<u64>, RpcError> {
    let Some(list) = value.as_array() else {
        return Err(bad(
            "input_latency_params",
            format!("frames[{index}].read must be an array of sample ids"),
            "pass the sample ids the simulation read",
        ));
    };
    if list.len() > MAX_READ {
        return Err(too_many());
    }
    let mut ids = Vec::with_capacity(list.len());
    for (slot, item) in list.iter().enumerate() {
        match item.as_u64() {
            Some(id) => ids.push(id),
            None => {
                return Err(bad(
                    "input_latency_params",
                    format!("frames[{index}].read[{slot}] must be a non-negative integer"),
                    "each read entry is a sample id",
                ));
            }
        }
    }
    Ok(ids)
}

fn require_u64(object: &Map<String, Value>, key: &str, at: &str) -> Result<u64, RpcError> {
    match crate::params::opt_u64(object, key)? {
        Some(value) => Ok(value),
        None => Err(bad(
            "input_latency_params",
            format!("{at}.{key} is required"),
            "pass a non-negative integer",
        )),
    }
}

fn unknown_key<'a>(object: &'a Map<String, Value>, known: &[&str]) -> Option<&'a str> {
    object
        .keys()
        .find(|key| !known.contains(&key.as_str()))
        .map(String::as_str)
}

fn too_many() -> RpcError {
    bad(
        "input_latency_too_many",
        format!("at most {MAX_SAMPLES} samples, {MAX_FRAMES} frames, and {MAX_READ} ids in one read list"),
        "split the recording; an array over 65536 items is refused earlier as F0002",
    )
}

fn from_stamp(error: LatencyError) -> RpcError {
    match error {
        LatencyError::Empty => bad(
            "input_latency_empty",
            "`samples` is empty",
            "pass at least one injected sample",
        ),
        LatencyError::Fifo => bad(
            "input_latency_fifo",
            "`fifo_interval` must be at least 1",
            "pass the display interval in caller-clock ticks",
        ),
        LatencyError::TooMany => too_many(),
        LatencyError::Duplicate => bad(
            "input_latency_duplicate",
            "a sample id or a frame index is repeated",
            "each sample id and each frame index is given once",
        ),
        LatencyError::Clock => bad(
            "input_latency_clock",
            "a frame lists a sample whose present returned before that sample",
            "present_return_at is at or after sample_at for every frame that lists the id",
        ),
        LatencyError::Unread { id } => RpcError::new(
            NOT_FOUND,
            "input_latency_unread",
            format!("no frame read sample {id} at or after its sample time"),
            "include the sample id in the read list of a frame whose present returned at or after sample_at",
        ),
    }
}

fn bad(code: &str, message: impl Into<String>, hint: &str) -> RpcError {
    let class = if code == "input_latency_unread" {
        NOT_FOUND
    } else {
        INVALID_PARAMS
    };
    RpcError::new(class, code, message, hint)
}

#[cfg(test)]
mod tests {
    use regia_app::prelude::World;
    use serde_json::json;

    use super::*;

    /// A caller-advanced present clock. Ticks are the caller's unit.
    ///
    /// `now` starts at 0. `advance` adds ticks with saturation. The clock never reads wall time.
    struct PresentClock {
        now: u64,
    }

    impl PresentClock {
        /// A clock at tick 0.
        fn new() -> Self {
            Self { now: 0 }
        }

        /// The current tick.
        fn now(&self) -> u64 {
            self.now
        }

        /// Move the clock forward by `ticks`. The clock stops at `u64::MAX`.
        fn advance(&mut self, ticks: u64) {
            self.now = self.now.saturating_add(ticks);
        }
    }

    /// Records samples and presents against one present clock, then stamps them.
    ///
    /// The FIFO interval is stored and passed to `stamp`. Nothing here sleeps.
    struct LatencySession {
        clock: PresentClock,
        fifo_interval: u64,
        samples: Vec<InjectedSample>,
        frames: Vec<PresentedFrame>,
    }

    impl LatencySession {
        /// A session whose clock is at 0. `fifo_interval` is the display interval in clock ticks.
        fn new(fifo_interval: u64) -> Self {
            Self {
                clock: PresentClock::new(),
                fifo_interval,
                samples: Vec::new(),
                frames: Vec::new(),
            }
        }

        /// The clock the test advances between injections and presents.
        fn clock_mut(&mut self) -> &mut PresentClock {
            &mut self.clock
        }

        /// Record a sample taken at the clock's current tick.
        fn inject(&mut self, id: u64) {
            let sample_at = self.clock.now();
            self.samples.push(InjectedSample { id, sample_at });
        }

        /// Record a present returning at the clock's current tick. `read` is the sample ids the
        /// simulation read for this frame.
        fn present(&mut self, frame: u64, read: &[u64]) {
            let present_return_at = self.clock.now();
            self.frames.push(PresentedFrame {
                frame,
                read: read.to_vec(),
                present_return_at,
            });
        }

        /// Stamp the recorded samples and frames. The FIFO interval is the one `new` took.
        fn stamp(&self) -> Result<LatencyStamp, LatencyError> {
            super::stamp(&self.samples, &self.frames, self.fifo_interval)
        }
    }

    fn must_stamp(samples: &[InjectedSample], frames: &[PresentedFrame], fifo: u64) -> LatencyStamp {
        match stamp(samples, frames, fifo) {
            Ok(stamp) => stamp,
            Err(error) => panic!("stamp failed: {error:?}"),
        }
    }

    fn must_err(samples: &[InjectedSample], frames: &[PresentedFrame], fifo: u64) -> LatencyError {
        match stamp(samples, frames, fifo) {
            Err(error) => error,
            Ok(_) => panic!("stamp succeeded"),
        }
    }

    fn code_of(error: &RpcError) -> &str {
        match error
            .data
            .as_ref()
            .and_then(|data| data.get("code"))
            .and_then(Value::as_str)
        {
            Some(code) => code,
            None => panic!("error has no data.code: {error:?}"),
        }
    }

    fn must_call_err(params: Value) -> RpcError {
        match input_latency(&params) {
            Err(error) => error,
            Ok(value) => panic!("call succeeded: {value}"),
        }
    }

    fn u64_at(value: &Value, key: &str) -> u64 {
        match value.get(key).and_then(Value::as_u64) {
            Some(number) => number,
            None => panic!("missing integer `{key}` in {value}"),
        }
    }

    fn known_params() -> Value {
        json!({
            "fifo_interval": 8,
            "samples": [
                {"id": 1, "sample_at": 0},
                {"id": 2, "sample_at": 16}
            ],
            "frames": [
                {"frame": 1, "read": [], "present_return_at": 8},
                {"frame": 2, "read": [1], "present_return_at": 16},
                {"frame": 3, "read": [2], "present_return_at": 40}
            ]
        })
    }

    /// Two samples on a clock the test advances. Sample 1 is taken at 0. A frame at 8 reads
    /// nothing. The frame at 16 reads sample 1 (16 ticks = 2/1). Sample 2 is taken at 16 and
    /// read by the frame at 40 (24 ticks = 3/1). fifo_interval 8 is an argument, not a wait.
    #[test]
    fn two_samples_name_the_frame_that_read_the_earlier_one_and_the_intervals_are_exact() {
        let mut session = LatencySession::new(8);
        assert_eq!(session.clock_mut().now(), 0);
        session.inject(1);
        session.clock_mut().advance(8);
        session.present(1, &[]);
        session.clock_mut().advance(8);
        session.present(2, &[1]);
        session.inject(2);
        session.clock_mut().advance(24);
        session.present(3, &[2]);
        assert_eq!(session.clock_mut().now(), 40);

        let stamp = match session.stamp() {
            Ok(stamp) => stamp,
            Err(error) => panic!("stamp failed: {error:?}"),
        };
        assert_eq!(stamp.samples.len(), 2);
        let earlier = &stamp.samples[0];
        assert_eq!(earlier.id, 1);
        assert_eq!(earlier.sample_at, 0);
        assert_eq!(earlier.frame, 2);
        assert_eq!(earlier.present_return_at, 16);
        assert_eq!(
            earlier.intervals,
            DisplayIntervals {
                ticks: 16,
                num: 2,
                den: 1
            }
        );
        let later = &stamp.samples[1];
        assert_eq!(later.id, 2);
        assert_eq!(later.frame, 3);
        assert_eq!(later.present_return_at, 40);
        assert_eq!(
            later.intervals,
            DisplayIntervals {
                ticks: 24,
                num: 3,
                den: 1
            }
        );
        assert_eq!(
            stamp.p50,
            DisplayIntervals {
                ticks: 16,
                num: 2,
                den: 1
            }
        );
        assert_eq!(
            stamp.p99,
            DisplayIntervals {
                ticks: 24,
                num: 3,
                den: 1
            }
        );
    }

    #[test]
    fn a_non_dividing_latency_reduces_exactly() {
        let stamp = must_stamp(
            &[InjectedSample { id: 7, sample_at: 0 }],
            &[PresentedFrame {
                frame: 1,
                read: vec![7],
                present_return_at: 25,
            }],
            10,
        );
        assert_eq!(
            stamp.samples[0].intervals,
            DisplayIntervals {
                ticks: 25,
                num: 5,
                den: 2
            }
        );
        assert_eq!(
            stamp.p50,
            DisplayIntervals {
                ticks: 25,
                num: 5,
                den: 2
            }
        );
        assert_eq!(stamp.p99, stamp.p50);
    }

    #[test]
    fn two_latencies_take_p50_from_the_lower_and_p99_from_the_higher() {
        let stamp = must_stamp(
            &[
                InjectedSample { id: 1, sample_at: 0 },
                InjectedSample { id: 2, sample_at: 0 },
            ],
            &[
                PresentedFrame {
                    frame: 1,
                    read: vec![1],
                    present_return_at: 10,
                },
                PresentedFrame {
                    frame: 2,
                    read: vec![2],
                    present_return_at: 25,
                },
            ],
            10,
        );
        assert_eq!(
            stamp.p50,
            DisplayIntervals {
                ticks: 10,
                num: 1,
                den: 1
            }
        );
        assert_eq!(
            stamp.p99,
            DisplayIntervals {
                ticks: 25,
                num: 5,
                den: 2
            }
        );
    }

    #[test]
    fn one_sample_uses_that_latency_for_both_percentiles() {
        let stamp = must_stamp(
            &[InjectedSample { id: 4, sample_at: 3 }],
            &[PresentedFrame {
                frame: 9,
                read: vec![4],
                present_return_at: 11,
            }],
            4,
        );
        assert_eq!(
            stamp.p50,
            DisplayIntervals {
                ticks: 8,
                num: 2,
                den: 1
            }
        );
        assert_eq!(stamp.p99, stamp.p50);
    }

    #[test]
    fn a_present_on_the_sample_tick_is_zero_intervals() {
        let stamp = must_stamp(
            &[InjectedSample { id: 1, sample_at: 4 }],
            &[PresentedFrame {
                frame: 1,
                read: vec![1],
                present_return_at: 4,
            }],
            8,
        );
        assert_eq!(
            stamp.p50,
            DisplayIntervals {
                ticks: 0,
                num: 0,
                den: 1
            }
        );
        assert_eq!(stamp.p99, stamp.p50);
    }

    /// 100 latencies of 1..=100. Rank ceil(0.50 * 100) is 50 and rank ceil(0.99 * 100) is 99.
    #[test]
    fn nearest_rank_p99_is_the_99th_value() {
        let samples: Vec<InjectedSample> = (1..=100).map(|id| InjectedSample { id, sample_at: 0 }).collect();
        let frames: Vec<PresentedFrame> = (1..=100)
            .map(|id| PresentedFrame {
                frame: id,
                read: vec![id],
                present_return_at: id,
            })
            .collect();
        let stamp = must_stamp(&samples, &frames, 1);
        assert_eq!(stamp.p50.ticks, 50);
        assert_eq!(stamp.p99.ticks, 99);
        assert_eq!(
            stamp.p50,
            DisplayIntervals {
                ticks: 50,
                num: 50,
                den: 1
            }
        );
        assert_eq!(
            stamp.p99,
            DisplayIntervals {
                ticks: 99,
                num: 99,
                den: 1
            }
        );
    }

    #[test]
    fn pairing_edges_name_their_errors_and_the_earliest_frame() {
        let sample = InjectedSample { id: 1, sample_at: 10 };
        assert_eq!(must_err(&[sample], &[], 8), LatencyError::Unread { id: 1 });
        assert_eq!(
            must_err(&[InjectedSample { id: 1, sample_at: 0 }], &[], 0),
            LatencyError::Fifo
        );
        assert_eq!(must_err(&[], &[], 8), LatencyError::Empty);
        assert_eq!(
            must_err(
                &[
                    InjectedSample { id: 1, sample_at: 0 },
                    InjectedSample { id: 1, sample_at: 1 },
                ],
                &[],
                8,
            ),
            LatencyError::Duplicate
        );
        assert_eq!(
            must_err(
                &[InjectedSample { id: 1, sample_at: 0 }],
                &[
                    PresentedFrame {
                        frame: 3,
                        read: vec![1],
                        present_return_at: 8,
                    },
                    PresentedFrame {
                        frame: 3,
                        read: vec![],
                        present_return_at: 16,
                    },
                ],
                8,
            ),
            LatencyError::Duplicate
        );
        assert_eq!(
            must_err(
                &[InjectedSample { id: 1, sample_at: 10 }],
                &[
                    PresentedFrame {
                        frame: 1,
                        read: vec![1],
                        present_return_at: 4,
                    },
                    PresentedFrame {
                        frame: 2,
                        read: vec![1],
                        present_return_at: 20,
                    },
                ],
                8,
            ),
            LatencyError::Clock
        );

        let later_ignored = must_stamp(
            &[InjectedSample { id: 1, sample_at: 0 }],
            &[
                PresentedFrame {
                    frame: 5,
                    read: vec![1],
                    present_return_at: 30,
                },
                PresentedFrame {
                    frame: 2,
                    read: vec![1],
                    present_return_at: 10,
                },
            ],
            10,
        );
        assert_eq!(later_ignored.samples[0].frame, 2);
        assert_eq!(later_ignored.samples[0].intervals.ticks, 10);

        let tie = must_stamp(
            &[InjectedSample { id: 1, sample_at: 0 }],
            &[
                PresentedFrame {
                    frame: 5,
                    read: vec![1],
                    present_return_at: 10,
                },
                PresentedFrame {
                    frame: 3,
                    read: vec![1, 1],
                    present_return_at: 10,
                },
            ],
            10,
        );
        assert_eq!(tie.samples[0].frame, 3);

        let zero_index = must_stamp(
            &[InjectedSample { id: 0, sample_at: 0 }],
            &[PresentedFrame {
                frame: 0,
                read: vec![0],
                present_return_at: 8,
            }],
            8,
        );
        assert_eq!(zero_index.samples[0].frame, 0);
        assert_eq!(zero_index.samples[0].id, 0);
    }

    #[test]
    fn the_clock_starts_at_zero_and_saturates() {
        let mut clock = PresentClock::new();
        assert_eq!(clock.now(), 0);
        clock.advance(5);
        assert_eq!(clock.now(), 5);
        clock.advance(u64::MAX);
        assert_eq!(clock.now(), u64::MAX);
    }

    #[test]
    fn the_caps_accept_the_limit_and_refuse_one_past_it() {
        let mut samples = Vec::with_capacity(MAX_SAMPLES);
        let mut frames = Vec::with_capacity(MAX_SAMPLES / MAX_READ);
        let mut id = 0u64;
        let mut frame_index = 0u64;
        while samples.len() < MAX_SAMPLES {
            let mut read = Vec::with_capacity(MAX_READ);
            for _ in 0..MAX_READ {
                samples.push(InjectedSample { id, sample_at: 0 });
                read.push(id);
                id += 1;
            }
            frames.push(PresentedFrame {
                frame: frame_index,
                read,
                present_return_at: 8,
            });
            frame_index += 1;
        }
        let stamp = must_stamp(&samples, &frames, 8);
        assert_eq!(stamp.samples.len(), MAX_SAMPLES);
        assert_eq!(
            stamp.p50,
            DisplayIntervals {
                ticks: 8,
                num: 1,
                den: 1
            }
        );
        assert_eq!(stamp.p99, stamp.p50);

        samples.push(InjectedSample { id, sample_at: 0 });
        assert_eq!(must_err(&samples, &frames, 8), LatencyError::TooMany);

        let mut wide = vec![0u64; MAX_READ];
        wide[0] = 1;
        let ok = must_stamp(
            &[InjectedSample { id: 1, sample_at: 0 }],
            &[PresentedFrame {
                frame: 1,
                read: wide.clone(),
                present_return_at: 8,
            }],
            8,
        );
        assert_eq!(ok.samples[0].frame, 1);
        wide.push(2);
        assert_eq!(
            must_err(
                &[InjectedSample { id: 1, sample_at: 0 }],
                &[PresentedFrame {
                    frame: 1,
                    read: wide,
                    present_return_at: 8,
                }],
                8,
            ),
            LatencyError::TooMany
        );
    }

    #[test]
    fn play_input_latency_answers_the_known_injection() {
        let answer = match input_latency(&known_params()) {
            Ok(answer) => answer,
            Err(error) => panic!("play.input_latency failed: {error:?}"),
        };
        let samples = match answer.get("samples").and_then(Value::as_array) {
            Some(samples) => samples,
            None => panic!("no samples in {answer}"),
        };
        let earlier = match samples.first() {
            Some(sample) => sample,
            None => panic!("empty samples"),
        };
        assert_eq!(u64_at(earlier, "id"), 1);
        assert_eq!(u64_at(earlier, "frame"), 2);
        assert_eq!(u64_at(earlier, "ticks"), 16);
        assert_eq!(u64_at(earlier, "intervals_num"), 2);
        assert_eq!(u64_at(earlier, "intervals_den"), 1);
        let p50 = &answer["p50"];
        let p99 = &answer["p99"];
        assert_eq!(u64_at(p50, "ticks"), 16);
        assert_eq!(u64_at(p50, "num"), 2);
        assert_eq!(u64_at(p50, "den"), 1);
        assert_eq!(u64_at(p99, "ticks"), 24);
        assert_eq!(u64_at(p99, "num"), 3);
        assert_eq!(u64_at(p99, "den"), 1);
        assert_eq!(answer["percentile"], json!("nearest_rank"));
        assert_eq!(answer["unit"], json!("display_intervals"));
        assert_eq!(answer["count"], json!(2));
        crate::contract::assert_result_named("play.input_latency", &answer);
    }

    #[test]
    fn play_input_latency_round_trips_through_the_dispatcher() {
        let mut world = World::new();
        let answer = match crate::dispatch::call_in_process(&mut world, "play.input_latency", known_params())
        {
            Some(Ok(answer)) => answer,
            Some(Err(error)) => panic!("play.input_latency failed: {error:?}"),
            None => panic!("play.input_latency deferred"),
        };
        assert_eq!(u64_at(&answer["samples"][0], "frame"), 2);
        assert_eq!(u64_at(&answer["p50"], "num"), 2);
        assert_eq!(u64_at(&answer["p50"], "den"), 1);
        assert_eq!(u64_at(&answer["p99"], "num"), 3);
        assert_eq!(u64_at(&answer["p99"], "den"), 1);
        crate::contract::assert_result_named("play.input_latency", &answer);
    }

    #[test]
    fn agent_errors_use_the_listed_codes() {
        let cases = [
            (json!({}), "input_latency_params"),
            (json!({"fifo_interval": 8, "frames": []}), "input_latency_params"),
            (
                json!({"fifo_interval": 8, "samples": [], "frames": []}),
                "input_latency_empty",
            ),
            (
                json!({"fifo_interval": 0, "samples": [{"id": 1, "sample_at": 0}], "frames": []}),
                "input_latency_fifo",
            ),
            (
                json!({
                    "fifo_interval": 8,
                    "samples": [{"id": 1, "sample_at": 0}, {"id": 1, "sample_at": 1}],
                    "frames": []
                }),
                "input_latency_duplicate",
            ),
            (
                json!({
                    "fifo_interval": 8,
                    "samples": [{"id": 1, "sample_at": 10}],
                    "frames": [{"frame": 1, "read": [1], "present_return_at": 4}]
                }),
                "input_latency_clock",
            ),
            (
                json!({
                    "fifo_interval": 8,
                    "samples": [{"id": 1, "sample_at": 0}],
                    "frames": [{"frame": 1, "read": [], "present_return_at": 8}]
                }),
                "input_latency_unread",
            ),
            (
                json!({
                    "fifo_interval": 8,
                    "samples": [null],
                    "frames": []
                }),
                "input_latency_params",
            ),
        ];
        for (params, want) in cases {
            let error = must_call_err(params);
            assert_eq!(code_of(&error), want, "{error:?}");
            crate::contract::assert_listed("play.input_latency", want);
        }

        let mut read = Vec::new();
        for id in 0..257 {
            read.push(json!(id));
        }
        let error = must_call_err(json!({
            "fifo_interval": 8,
            "samples": [{"id": 0, "sample_at": 0}],
            "frames": [{"frame": 1, "read": read, "present_return_at": 8}]
        }));
        assert_eq!(code_of(&error), "input_latency_too_many");
        crate::contract::assert_listed("play.input_latency", "input_latency_too_many");

        let samples = vec![json!({}); 4097];
        let error = must_call_err(json!({
            "fifo_interval": 8,
            "samples": samples,
            "frames": []
        }));
        assert_eq!(code_of(&error), "input_latency_too_many");

        let wrong = must_call_err(json!({
            "fifo_interval": "8",
            "samples": [],
            "frames": []
        }));
        assert_eq!(code_of(&wrong), "F0002");
        crate::contract::assert_listed("play.input_latency", "F0002");

        let unknown = must_call_err(json!({
            "fifo_interval": 8,
            "samples": [],
            "frames": [],
            "extra": 1
        }));
        assert_eq!(code_of(&unknown), "F0002");
    }
}
