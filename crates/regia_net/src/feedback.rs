// SPDX-License-Identifier: MPL-2.0
//! Input timing feedback (spec 120 § 6.4, § 9.1, § 9.2; ADR-8077).
//!
//! A client cannot tell from its own measurements that its inputs reach the server late: when only
//! the downstream path queues, every tick sync arrives late, the client's tick estimate lags, and
//! the round-trip time hides on which leg the delay sits. The server can tell, so it reports.
//!
//! * The server keeps one `InputArrivals` record per player and sends a [`LinkFeedback`] on the
//!   essential unreliable class with every tick sync and at once (at most once per tick) after a
//!   late or missing input: the newest contiguous input tick, the input arrival margin p50 and p5
//!   over the last [`FEEDBACK_WINDOW_MS`], late, missing and too-far-ahead counts, and the upstream
//!   loss its quality tracker measured (`crate::quality`, ADR-8182).
//! * The client keeps its estimate of the server tick with an NTP-style clock filter
//!   (`ClockFilter`, RFC 5905 § 10): of the last [`CLOCK_FILTER_SAMPLES`] tick syncs the one with
//!   the smallest delay sets the offset; it slews by up to [`CLOCK_SLEW`] and steps forward only
//!   over [`CLOCK_STEP_TICKS`] ticks (a counted resync). It steps backward only after the tick
//!   syncs fell silent (a server that stopped ticking and carried on from where it stopped): once
//!   the window holds only syncs from after the silence and the target is more than
//!   [`CLOCK_STEP_TICKS`] behind, the estimate steps back to it (a counted step back).
//! * The client steers its input lead from the reported margin (`LeadController`): the target is
//!   a p5 margin of at least [`TARGET_MARGIN_TICKS`]; a deficit raises the lead at once, a calm
//!   [`LEAD_CALM_MS`] lowers it by one, and the lead stays inside the server's input buffer.

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

use crate::wire::{WireError, WireReader, WireWriter};

/// The window the server's arrival margin percentiles cover, milliseconds.
pub const FEEDBACK_WINDOW_MS: u64 = 2_000;
/// The p5 input arrival margin the client's lead aims for, in ticks: one tick of spare time.
pub const TARGET_MARGIN_TICKS: i32 = 1;
/// How long the margin must stay at least one tick above the target before the lead drops by one
/// tick, milliseconds.
pub const LEAD_CALM_MS: u64 = 5_000;
/// Tick syncs the client's clock filter keeps; the one with the smallest delay sets the offset.
pub const CLOCK_FILTER_SAMPLES: usize = 8;
/// The fastest the client's tick estimate runs faster or slower than its own clock while it meets
/// a new offset: 5 %.
pub const CLOCK_SLEW: f64 = 0.05;
/// Observed server tick progression rate (relative to nominal `1.0`) below which the clock filter
/// treats the server as running slow and engages rate-tracking and hold (ADR-16869). Leaves room
/// above normal tick quantization and clock crystal drift while catching sustained host stalls
/// that outrun [`CLOCK_SLEW`].
pub const CLOCK_RATE_SLOW_THRESHOLD: f64 = 0.90;
/// Observed server tick progression rate at or above which a slowed clock filter returns to
/// nominal `1.0` tracking (hysteresis above [`CLOCK_RATE_SLOW_THRESHOLD`]).
const CLOCK_RATE_RECOVER_THRESHOLD: f64 = 1.0 - CLOCK_SLEW;
/// A tick estimate further behind its target than this many ticks steps forward at once (a
/// resync, counted) instead of slewing.
pub const CLOCK_STEP_TICKS: u64 = 8;

/// Rate-tracking state of the client's server-tick estimate (ADR-16869).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClockRateState {
    /// Server ticks at its nominal cadence (standard `1 +- CLOCK_SLEW` progression).
    #[default]
    Nominal,
    /// Server ticks below nominal; the estimate advances at the observed tick rate.
    Slowed,
    /// Server ticks below nominal and is behind the estimate; the estimate holds at `0x` without
    /// stepping backward until the server catches up.
    Holding,
}

impl ClockRateState {
    /// Lowercase snake_case code for logs and the agent protocol.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Nominal => "nominal",
            Self::Slowed => "slowed",
            Self::Holding => "holding",
        }
    }
}
/// How much slower than the local clock an estimate runs while it comes back from an anchor on a
/// queued round trip (ADR-11505): half speed, still never backward.
pub const CLOCK_FAST_SLEW: f64 = 0.5;
/// Steady syncs after a server silence that the client's clock filter waits for before it steps
/// back to the server (ADR-16146): enough that a burst of queued syncs draining faster than real
/// time shows its climb, few enough that the inputs stamped a silence ahead are back inside the
/// server's input buffer before it runs out (three syncs at the 250 ms spacing).
pub const CLOCK_BACK_CONFIRM_SYNCS: usize = 3;
/// Encoded size of a [`LinkFeedback`] after its lane byte, bytes.
pub const LINK_FEEDBACK_BYTES: usize = 8 + 8 + 2 + 2 + 8 + 2 + 4 + 4 + 4 + 2 + 2;

/// Arrival samples one peer's window holds at most (a hostile client cannot grow it).
const MAX_WINDOW_SAMPLES: usize = 512;
/// Input ticks behind the newest one whose arrival the server still tells apart.
const SEEN_TICKS: u64 = 64;
/// The longest run of missed ticks that still counts as late or lost inputs of a live stream
/// when a newer input closes it (ADR-10518): half the seen-tick span, about a second at 30 Hz.
const MAX_LIVE_MISS_RUN: u64 = SEEN_TICKS / 2;
/// Feedback intervals the upstream loss of [`LossMeter`] covers.
const LOSS_INTERVALS: usize = 8;
/// Stamped ticks the client remembers for the lead correction.
const MAX_STAMPS: usize = 512;

/// What the server tells a client about its inputs (spec 120 § 6.4). Sent on the essential
/// unreliable class with every tick sync and right after a late or missing input; counters are
/// totals since the peer joined, so a lost record loses nothing.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct LinkFeedback {
    /// The server's next tick to simulate when it wrote this record.
    pub server_tick: u64,
    /// Newest input tick up to which every input arrived or no longer matters (the tick was
    /// already simulated); `None` before the first input.
    pub newest_contiguous_tick: Option<u64>,
    /// Median arrival margin over the last [`FEEDBACK_WINDOW_MS`], ticks: the input's tick minus
    /// the server's next tick when its first copy arrived. Negative: it arrived after its tick.
    pub margin_p50: i32,
    /// 5th percentile arrival margin over the same window, ticks.
    pub margin_p5: i32,
    /// The input tick of the arrival that set `margin_p5`, so the client can tell how much further
    /// ahead it stamps now than it did for that input; `None` without samples.
    pub margin_p5_tick: Option<u64>,
    /// Arrivals the margins were computed from; `0` means the margins carry no information.
    pub margin_samples: u32,
    /// Inputs whose first copy arrived after their tick was simulated.
    pub inputs_late: u64,
    /// Ticks simulated without this peer's input.
    pub inputs_missing: u64,
    /// Inputs dropped for being at or past the server's input buffer (adversarial row 3).
    pub inputs_too_far_ahead: u64,
    /// Fraction of the client's packets the server never received, over the last 10 s (the
    /// server's `PeerQuality::loss_recv`, ADR-8182).
    pub upstream_loss: f32,
    /// The server's input buffer, ticks: an input at or past `server tick + this` is dropped.
    pub input_buffer_ticks: u32,
}

impl LinkFeedback {
    /// Writes the record (without its lane byte); counters saturate at `u32::MAX` and margins at
    /// the `i16` range on the wire.
    pub fn encode(&self, w: &mut WireWriter) {
        w.u64(self.server_tick);
        w.u64(self.newest_contiguous_tick.unwrap_or(u64::MAX));
        w.u16(clamp_i16(self.margin_p50) as u16);
        w.u16(clamp_i16(self.margin_p5) as u16);
        w.u64(self.margin_p5_tick.unwrap_or(u64::MAX));
        w.u16(u16::try_from(self.margin_samples).unwrap_or(u16::MAX));
        w.u32(u32::try_from(self.inputs_late).unwrap_or(u32::MAX));
        w.u32(u32::try_from(self.inputs_missing).unwrap_or(u32::MAX));
        w.u32(u32::try_from(self.inputs_too_far_ahead).unwrap_or(u32::MAX));
        w.u16((self.upstream_loss.clamp(0.0, 1.0) * 10_000.0).round() as u16);
        w.u16(u16::try_from(self.input_buffer_ticks).unwrap_or(u16::MAX));
    }

    /// Reads a record written by [`LinkFeedback::encode`]. A loss over 100 % or an empty input
    /// buffer is malformed.
    pub fn decode(r: &mut WireReader<'_>) -> Result<Self, WireError> {
        let server_tick = r.u64()?;
        let newest = r.u64()?;
        let margin_p50 = i32::from(r.u16()? as i16);
        let margin_p5 = i32::from(r.u16()? as i16);
        let p5_tick = r.u64()?;
        let margin_samples = u32::from(r.u16()?);
        let inputs_late = u64::from(r.u32()?);
        let inputs_missing = u64::from(r.u32()?);
        let inputs_too_far_ahead = u64::from(r.u32()?);
        let loss = r.u16()?;
        let input_buffer_ticks = u32::from(r.u16()?);
        if loss > 10_000 {
            return Err(WireError::Invalid("feedback loss over 100 %"));
        }
        if input_buffer_ticks == 0 {
            return Err(WireError::Invalid("feedback input buffer of zero ticks"));
        }
        Ok(Self {
            server_tick,
            newest_contiguous_tick: (newest != u64::MAX).then_some(newest),
            margin_p50,
            margin_p5,
            margin_p5_tick: (p5_tick != u64::MAX).then_some(p5_tick),
            margin_samples,
            inputs_late,
            inputs_missing,
            inputs_too_far_ahead,
            upstream_loss: f32::from(loss) / 10_000.0,
            input_buffer_ticks,
        })
    }
}

/// A client's input timing, as `net.status` reports it (ADR-8077).
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct InputTiming {
    /// Ticks ahead of the estimated server tick that inputs are stamped
    /// (`NetClient::input_lead_ticks`).
    pub lead_ticks: u32,
    /// Forward steps of the tick estimate over [`CLOCK_STEP_TICKS`] ticks.
    pub clock_resyncs: u64,
    /// Times the server reported the inputs late (`ClientEvent::InputsLate`).
    pub late_spells: u64,
    /// The server's last input feedback; `None` before the first.
    pub feedback: Option<LinkFeedback>,
    /// Inputs the client still repeats: sent and not yet acknowledged by the server's newest
    /// contiguous input tick (spec 120 § 6.1 unacked-only redundancy, ADR-8312).
    #[serde(default)]
    pub unacked_inputs: u32,
    /// Datagrams each input rides in at least, from the loss the client sees
    /// (`tick::loss_aware_copies`, spec 120 § 6.1 item 3); 0 before the first input.
    #[serde(default)]
    pub input_copies: u8,
    /// Ticks per input send (ADR-11160 (1)): 2 while the uplink's rate is too low for one
    /// datagram per tick (`tick::InputCadence`), else 1; 0 before the first input.
    #[serde(default)]
    pub input_send_interval: u32,
    /// Tick syncs that re-anchored the estimate because the server skipped ticks
    /// (`NetClient::clock_reanchors`, ADR-14597).
    #[serde(default)]
    pub clock_reanchors: u64,
    /// Input ticks handed to the game a second time after the clock stepped back
    /// (`NetClient::ticks_redelivered`, ADR-20133).
    #[serde(default)]
    pub ticks_redelivered: u64,
}

fn clamp_i16(v: i32) -> i16 {
    v.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16
}

/// The server's view of one player's input arrivals (spec 120 § 6.4).
#[derive(Debug, Default)]
pub(crate) struct InputArrivals {
    /// Newest input tick that arrived.
    newest: Option<u64>,
    /// Bit `i`: the input of tick `newest - i` arrived.
    seen: u64,
    contiguous: Option<u64>,
    /// `(arrival ms, margin, input tick)` of first copies, oldest first.
    window: VecDeque<(u64, i32, u64)>,
    scratch: Vec<(i32, u64)>,
    late: u64,
    missing: u64,
    /// Misses since the newest input tick arrived: not yet known to be inside a live stream.
    pending_missed: u64,
    /// Misses inside a live input stream (ADR-10518): a run of missed ticks that a newer input
    /// closed within [`MAX_LIVE_MISS_RUN`] ticks. A longer run is an idle player (or an outage
    /// the silence policy shows), not late or lost inputs.
    live_missing: u64,
    last_missed_total: u64,
    /// A late or missing input since the last record.
    urgent: bool,
    /// The tick the last record went out on.
    last_sent_tick: Option<u64>,
}

impl InputArrivals {
    /// Whether this peer has sent an input yet (spectators and players in a menu get no records).
    pub(crate) fn active(&self) -> bool {
        self.newest.is_some()
    }

    /// Inputs whose first copy arrived after their tick was simulated, so far.
    pub(crate) fn late_total(&self) -> u64 {
        self.late
    }

    fn is_seen(&self, tick: u64) -> bool {
        self.newest
            .is_some_and(|n| tick <= n && n - tick < SEEN_TICKS && (self.seen >> (n - tick)) & 1 == 1)
    }

    /// Records one input copy for `tick` arriving at `now_ms` while the server's next tick is
    /// `server_tick`. Only the first copy of a tick counts; returns whether this was it.
    pub(crate) fn record(&mut self, tick: u64, server_tick: u64, now_ms: u64) -> bool {
        match self.newest {
            None => {
                self.newest = Some(tick);
                self.seen = 1;
            }
            Some(n) if tick > n => {
                self.close_missed_run();
                let shift = tick - n;
                self.seen = if shift >= SEEN_TICKS {
                    0
                } else {
                    self.seen << shift
                } | 1;
                self.newest = Some(tick);
            }
            Some(n) => {
                let behind = n - tick;
                if behind >= SEEN_TICKS || (self.seen >> behind) & 1 == 1 {
                    return false;
                }
                self.seen |= 1 << behind;
            }
        }
        let margin = (i128::from(tick) - i128::from(server_tick))
            .clamp(i128::from(i32::MIN), i128::from(i32::MAX)) as i32;
        if margin < 0 {
            self.late += 1;
            self.urgent = true;
        }
        if self.window.len() >= MAX_WINDOW_SAMPLES {
            self.window.pop_front();
        }
        self.window.push_back((now_ms, margin, tick));
        true
    }

    /// The median arrival margin over the last [`FEEDBACK_WINDOW_MS`] before `now_ms`, ticks, and
    /// the arrivals it was taken from (`(0, 0)` without any). Builds no record and changes nothing.
    pub(crate) fn margin_p50_at(&self, now_ms: u64) -> (i32, usize) {
        let horizon = now_ms.saturating_sub(FEEDBACK_WINDOW_MS);
        let mut margins: Vec<i32> = self
            .window
            .iter()
            .filter(|(at, _, _)| *at >= horizon)
            .map(|(_, m, _)| *m)
            .collect();
        if margins.is_empty() {
            return (0, 0);
        }
        margins.sort_unstable();
        let n = margins.len();
        (margins[(n - 1) / 2], n)
    }

    /// Takes the driver's total of missed ticks for this peer after a server tick.
    pub(crate) fn note_missed(&mut self, missed_total: u64) {
        if missed_total > self.last_missed_total {
            if self.active() {
                self.missing += missed_total - self.last_missed_total;
                self.pending_missed += missed_total - self.last_missed_total;
                self.urgent = true;
            }
            self.last_missed_total = missed_total;
        }
    }

    /// Whether an immediate record is due at `server_tick` (a late or missing input, and none sent
    /// on this tick yet).
    pub(crate) fn urgent_due(&self, server_tick: u64) -> bool {
        self.urgent && self.active() && self.last_sent_tick != Some(server_tick)
    }

    /// Inputs late and ticks missed so far (the quality tracker's input totals, ADR-8182).
    pub(crate) fn totals(&self) -> (u64, u64) {
        (self.late, self.missing)
    }

    /// Ticks missed inside a live input stream so far, the figure the grade reads (ADR-10518).
    pub(crate) fn live_missing_total(&self) -> u64 {
        self.live_missing
    }

    /// A newer input arrived: the misses since the previous one were inside a live stream when
    /// the run is short, and an idle spell when it is not.
    fn close_missed_run(&mut self) {
        if self.pending_missed <= MAX_LIVE_MISS_RUN {
            self.live_missing += self.pending_missed;
        }
        self.pending_missed = 0;
    }

    /// Builds the record for now and marks it sent. `upstream_loss` is the loss the server's
    /// quality tracker measured on this peer's packets over the last 10 s (ADR-8182).
    pub(crate) fn feedback(
        &mut self,
        server_tick: u64,
        now_ms: u64,
        too_far_ahead: u64,
        input_buffer_ticks: usize,
        upstream_loss: f32,
    ) -> LinkFeedback {
        let horizon = now_ms.saturating_sub(FEEDBACK_WINDOW_MS);
        while self.window.front().is_some_and(|(at, _, _)| *at < horizon) {
            self.window.pop_front();
        }
        // Ticks before the server's next tick no longer matter; then every arrived tick extends.
        let mut c = self.contiguous.max(server_tick.checked_sub(1));
        let mut next = c.map_or(self.newest.map_or(0, |n| n.saturating_sub(SEEN_TICKS - 1)), |c| {
            c + 1
        });
        while self.is_seen(next) {
            c = Some(next);
            next += 1;
        }
        self.contiguous = c;
        self.scratch.clear();
        self.scratch.extend(self.window.iter().map(|(_, m, t)| (*m, *t)));
        self.scratch.sort_unstable();
        let n = self.scratch.len();
        let (p50, p5, p5_tick) = if n == 0 {
            (0, 0, None)
        } else {
            let (p5, tick) = self.scratch[(n - 1) * 5 / 100];
            (self.scratch[(n - 1) / 2].0, p5, Some(tick))
        };
        self.urgent = false;
        self.last_sent_tick = Some(server_tick);
        LinkFeedback {
            server_tick,
            newest_contiguous_tick: self.contiguous,
            margin_p50: p50,
            margin_p5: p5,
            margin_p5_tick: p5_tick,
            margin_samples: u32::try_from(n).unwrap_or(u32::MAX),
            inputs_late: self.late,
            inputs_missing: self.missing,
            inputs_too_far_ahead: too_far_ahead,
            upstream_loss,
            input_buffer_ticks: u32::try_from(input_buffer_ticks.max(1)).unwrap_or(u32::MAX),
        }
    }
}

/// Upstream loss from packet-number progress against packets received, per feedback interval:
/// the lockstep host's feedback (a `NetServer` peer's comes from its quality tracker, ADR-8889).
#[derive(Debug, Default)]
pub(crate) struct LossMeter {
    last: Option<(u16, u64)>,
    /// `(packet numbers spanned, packets received)` per interval, newest last.
    intervals: VecDeque<(u64, u64)>,
}

impl LossMeter {
    pub(crate) fn update(&mut self, remote_seq: Option<u16>, received: u64) -> f32 {
        let Some(seq) = remote_seq else {
            return 0.0;
        };
        if let Some((last_seq, last_received)) = self.last {
            let span = u64::from(seq.wrapping_sub(last_seq));
            // A wrap or reset larger than half the sequence space is not progress.
            if span < 1 << 15 {
                if self.intervals.len() >= LOSS_INTERVALS {
                    self.intervals.pop_front();
                }
                self.intervals
                    .push_back((span, received.saturating_sub(last_received)));
            }
        }
        self.last = Some((seq, received));
        let (span, got) = self
            .intervals
            .iter()
            .fold((0u64, 0u64), |(s, g), (a, b)| (s + a, g + b));
        if span == 0 {
            return 0.0;
        }
        (1.0 - (got.min(span) as f64 / span as f64)) as f32
    }
}

/// One tick sync stored in the clock filter's sliding window.
#[derive(Debug, Clone, Copy)]
struct SyncSample {
    /// Server tick time in milliseconds (`tick * tick_ms`).
    server_ms: f64,
    /// Local arrival time in milliseconds.
    arrival_ms: f64,
    /// Offset `server_ms - arrival_ms`, milliseconds.
    offset_ms: f64,
}

/// The client's server-clock estimate (spec 120 § 9.1).
///
/// Offsets are in milliseconds of server time minus local time. Each tick sync gives a sample
/// `tick * tick_ms - arrival`: queueing and jitter only ever make a sync arrive later, so the
/// largest sample of the window is the one with the smallest delay (the RFC 5905 § 10 clock filter
/// choice, for one-way samples). The target offset is that sample plus the one-way delay. The
/// presented estimate moves toward the target at `1 +- CLOCK_SLEW` times the local clock, so
/// between syncs it never runs backward; a target more than [`CLOCK_STEP_TICKS`] ahead steps
/// forward at once.
///
/// When consecutive tick syncs show the server itself is ticking slower than nominal (below
/// [`CLOCK_RATE_SLOW_THRESHOLD`], e.g. a CPU-starved listen host running 130-500 ms frames at
/// 15-20 Hz instead of 60 Hz; ADR-16869), the filter tracks the server's observed progression
/// rate (`observed_rate` in `[0.0, 1.0]`, measured from server tick progress over the sync's
/// server wall stamp when present or over jitter-filtered local arrival spans otherwise). While
/// slowed and ahead of the server's progress, the estimate holds at `0x` (monotonically
/// non-decreasing, never backward) until the server catches up, then tracks at `observed_rate`
/// without coasting more than [`CLOCK_STEP_TICKS`] past the newest confirmed sync. When
/// consecutive syncs return to nominal rate, stale stall-era samples leave the window and the
/// filter resumes `1.0x` tracking smoothly.
///
/// A target more than [`CLOCK_STEP_TICKS`] behind steps back at once only after a server silence:
/// a sync gap that persists while the client is polling (sync gap minus local poll gap) longer
/// than the gap before it plus [`CLOCK_STEP_TICKS`] ticks. A server that stops ticking sends no
/// syncs and carries on from the tick it stopped at, so its clock fell behind by at most the
/// silence; at 5 % the estimate took twenty times the silence to come back. The step is allowed
/// for the [`CLOCK_FILTER_SAMPLES`] syncs from the one that ended the silence, from the
/// [`CLOCK_BACK_CONFIRM_SYNCS`]th of them on, and is judged on the post-silence syncs alone (their
/// best sample plus the one-way delay); the syncs from before the silence leave the window with
/// the step, so the next sync does not step forward to them again (ADR-16146). Waiting for the
/// whole window to forget them took eight syncs, two seconds, while every input the client
/// stamped was a silence ahead and past the server's input buffer. The step is by at most the
/// silence plus the step, only while the one-way delay, and half the raw round trip (a queue both
/// ways), have grown by at most half a step since the sync before the silence, and only while the
/// post-silence syncs hold a steady offset (best minus first post-silence sample at most one
/// step) and the server is running at nominal rate rather than continuously starved. Syncs queued
/// during a client poll stall arrive in a burst at the same local instant and coalesce into one
/// sample (keeping the least delayed sync of that poll without evicting pre-stall samples or
/// clobbering the remembered sync spacing); queued bursts draining faster than real time across
/// polls fail the steady-offset check. Syncs that only arrive later (a queue on the way down)
/// still slew back: a queue that delays the syncs delays the client's acknowledgments with them,
/// so the round trip grows by the queue, while a server that stopped ticking leaves the round
/// trip as it was (ADR-14458, ADR-15913).
#[derive(Debug, Clone)]
pub(crate) struct ClockFilter {
    tick_ms: f64,
    samples: VecDeque<SyncSample>,
    /// Target server time at `base_at`, milliseconds (`None` before the first sample).
    target_at_base: Option<f64>,
    base_at: f64,
    base_value: f64,
    resyncs: u64,
    /// Backward steps after a silence of the syncs.
    steps_back: u64,
    /// Local arrival of the latest sync and the gap before it, milliseconds.
    last_sync_ms: Option<f64>,
    last_gap_ms: Option<f64>,
    /// After a silence: the syncs (counting down) that may still step back, and the silence,
    /// milliseconds.
    back_syncs: usize,
    silence_ms: f64,
    /// The one-way delay passed with the latest sync, and with the sync before the latest
    /// silence, milliseconds.
    last_one_way: f64,
    silence_one_way: f64,
    /// Half the raw smoothed round trip, before the client takes its own uplink queue off it
    /// (`None`: the one-way delay passed with each sync stands in), the latest one passed and the
    /// one at the sync before the latest silence, milliseconds (ADR-16146). A queue both ways
    /// shows in the uplink queue reading at once and in the smoothed round trip only later, so the
    /// corrected one-way delay can stay flat while the syncs arrive later.
    path_one_way: Option<f64>,
    last_path_one_way: f64,
    silence_path_one_way: f64,
    /// First sample (`tick * tick_ms - now`) received after the latest silence, milliseconds
    /// (ADR-15913). A draining burst of queued syncs advances server time faster than local time,
    /// raising `best` past this sample by more than a step.
    silence_first_sample: f64,
    /// Window slots (the newest ones) filled since the latest silence.
    post_silence: usize,
    /// The window has been full since the connect or the latest re-anchor: the warm-up anchoring
    /// is over.
    warm: bool,
    /// Bumped by each re-anchor and step back: the estimate moved backward or jumped, so the
    /// client's due input ticks restart from it (ADR-16146).
    epoch: u64,
    /// The one-way delay of the latest anchor or step, milliseconds (ADR-11505).
    anchor_one_way: f64,
    /// The estimate is more than a tick ahead because the one-way delay it was anchored with has
    /// fallen by over [`CLOCK_STEP_TICKS`]: it comes back at [`CLOCK_FAST_SLEW`].
    fast_back: bool,
    /// Observed server tick progression rate relative to nominal (`1.0` nominal, down to `0.0`
    /// stalled; ADR-16869).
    observed_rate: f64,
    /// Whether the filter is in rate-tracked slow mode.
    rate_slowed: bool,
    /// Bumped on every transition into or out of `rate_slowed`, so [`LeadController`] compares
    /// lead changes directly instead of wall-clock stamp offsets across a slow-rate spell.
    rate_epoch: u64,
    /// Consecutive slow sync intervals seen while nominal.
    slow_confirm: u8,
    /// Consecutive nominal sync intervals seen while `rate_slowed`.
    fast_confirm: u8,
    /// Transitional brake rate after a single slow server-stamped interval (`slow_confirm == 1`),
    /// preventing overshoot on back-to-back long frames while keeping due ticks flowing if the
    /// host resumes at 60 Hz on the next sync.
    pending_slow_rate: Option<f64>,
    /// Newest server tick received in this epoch.
    newest_sync_tick: Option<u64>,
    /// Monotonic `(server_ms, sent_ms)` history for server-clock rate estimation (immune to
    /// downstream network jitter and bufferbloat).
    server_clock_samples: VecDeque<(f64, u32)>,
}

impl ClockFilter {
    pub(crate) fn new(tick_rate_hz: u32) -> Self {
        Self {
            tick_ms: 1000.0 / f64::from(tick_rate_hz.max(1)),
            samples: VecDeque::with_capacity(CLOCK_FILTER_SAMPLES),
            target_at_base: None,
            base_at: 0.0,
            base_value: 0.0,
            resyncs: 0,
            steps_back: 0,
            last_sync_ms: None,
            last_gap_ms: None,
            back_syncs: 0,
            silence_ms: 0.0,
            last_one_way: 0.0,
            silence_one_way: 0.0,
            path_one_way: None,
            last_path_one_way: 0.0,
            silence_path_one_way: 0.0,
            silence_first_sample: 0.0,
            post_silence: 0,
            warm: false,
            epoch: 0,
            anchor_one_way: 0.0,
            fast_back: false,
            observed_rate: 1.0,
            rate_slowed: false,
            rate_epoch: 0,
            slow_confirm: 0,
            fast_confirm: 0,
            pending_slow_rate: None,
            newest_sync_tick: None,
            server_clock_samples: VecDeque::with_capacity(CLOCK_FILTER_SAMPLES),
        }
    }

    /// Bumped by each re-anchor and step back of the estimate.
    pub(crate) fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Bumped on every transition into or out of rate-tracked slow mode.
    pub(crate) fn rate_epoch(&self) -> u64 {
        self.rate_epoch
    }

    /// Observed server tick rate relative to nominal (`1.0` nominal, `0.0` stalled).
    pub(crate) fn observed_rate(&self) -> f64 {
        self.observed_rate
    }

    /// Whether the filter is currently tracking a slowed server.
    pub(crate) fn rate_slowed(&self) -> bool {
        self.rate_slowed
    }

    /// Newest server tick seen in a tick sync on the current epoch.
    pub(crate) fn newest_sync_tick(&self) -> Option<u64> {
        self.newest_sync_tick
    }

    /// One-way delay passed with the latest tick sync, milliseconds.
    pub(crate) fn last_one_way_ms(&self) -> f64 {
        self.last_one_way
    }

    /// Current rate-tracking state at local `now_ms` (`Nominal`, `Slowed`, or `Holding`).
    pub(crate) fn rate_state(&self, now_ms: u64) -> ClockRateState {
        if !self.rate_slowed {
            return ClockRateState::Nominal;
        }
        let Some(target_at_base) = self.target_at_base else {
            return ClockRateState::Nominal;
        };
        let now = (now_ms as f64).max(self.base_at);
        let elapsed = now - self.base_at;
        let rate = self.observed_rate.clamp(0.0, 1.0);
        let mut goal = target_at_base + elapsed * rate;
        if let Some(newest_tick) = self.newest_sync_tick {
            let ceiling = newest_tick as f64 * self.tick_ms
                + rate * self.last_one_way
                + (2 * CLOCK_STEP_TICKS) as f64 * self.tick_ms;
            if goal >= ceiling {
                return ClockRateState::Holding;
            }
            goal = goal.min(ceiling);
        }
        if self.base_value > goal {
            ClockRateState::Holding
        } else {
            ClockRateState::Slowed
        }
    }

    /// Sets half the raw smoothed round trip, milliseconds, for the next syncs' step-back check.
    pub(crate) fn set_path_one_way(&mut self, ms: f64) {
        self.path_one_way = Some(ms.max(0.0));
    }

    /// Forward steps over [`CLOCK_STEP_TICKS`] after the warm-up.
    pub(crate) fn resyncs(&self) -> u64 {
        self.resyncs
    }

    /// Backward steps over [`CLOCK_STEP_TICKS`] after a silence of the syncs.
    pub(crate) fn steps_back(&self) -> u64 {
        self.steps_back
    }

    /// Presented server time, milliseconds, at local `now_ms`; `None` before the first sample.
    /// Non-decreasing in `now_ms`.
    pub(crate) fn server_ms(&self, now_ms: u64) -> Option<f64> {
        let target_at_base = self.target_at_base?;
        let now = (now_ms as f64).max(self.base_at);
        let elapsed = now - self.base_at;
        if self.rate_slowed {
            let rate = self.observed_rate.clamp(0.0, 1.0);
            let mut goal = target_at_base + elapsed * rate;
            if let Some(newest_tick) = self.newest_sync_tick {
                let ceiling = newest_tick as f64 * self.tick_ms
                    + rate * self.last_one_way
                    + (2 * CLOCK_STEP_TICKS) as f64 * self.tick_ms;
                goal = goal.min(ceiling);
            }
            return Some(if self.base_value <= target_at_base {
                // The server has already progressed past our estimate (e.g. a burst at the end of
                // a long host frame): catch up to the rate-tracked goal at nominal 1.0x without
                // exceeding real time or stepping forward.
                (self.base_value + elapsed).min(goal).max(self.base_value)
            } else {
                // Server is behind while running slow: hold at 0x (never backward) until the
                // server's rate-tracked target catches up to `base_value`.
                self.base_value.max(goal)
            });
        }
        if let Some(brake) = self.pending_slow_rate {
            if let Some(newest_tick) = self.newest_sync_tick {
                let pending_target = newest_tick as f64 * self.tick_ms + brake * self.last_one_way;
                let goal = pending_target + elapsed * brake;
                return Some(if self.base_value > pending_target {
                    self.base_value.max(goal)
                } else {
                    (self.base_value + elapsed).min(goal).max(self.base_value)
                });
            }
            return Some(self.base_value + elapsed * brake);
        }
        let goal = target_at_base + elapsed;
        let at_rate = self.base_value + elapsed;
        Some(if at_rate <= goal {
            (self.base_value + elapsed * (1.0 + CLOCK_SLEW)).min(goal)
        } else {
            let slew = if self.fast_back {
                CLOCK_FAST_SLEW
            } else {
                CLOCK_SLEW
            };
            (self.base_value + elapsed * (1.0 - slew)).max(goal)
        })
    }

    /// A new epoch after a multiplayer pause (spec 124 § 7.5 item 3, ADR-11890 item 9): the
    /// server steps `tick` at local `at_ms` (the resume instant), so the estimate restarts there.
    /// The tick samples go (they describe the server before it stood still; the next syncs
    /// re-anchor as after a connect); the round trip, kept by the connection, stays. Not a counted
    /// resync, and later times are non-decreasing again from the new epoch.
    pub(crate) fn reanchor(&mut self, tick: u64, at_ms: u64) {
        let at = at_ms as f64;
        let value = tick as f64 * self.tick_ms;
        self.samples.clear();
        self.server_clock_samples.clear();
        self.target_at_base = Some(value);
        self.base_at = at;
        self.base_value = value;
        self.last_sync_ms = None;
        self.last_gap_ms = None;
        self.back_syncs = 0;
        self.silence_first_sample = 0.0;
        self.post_silence = 0;
        self.warm = false;
        self.epoch += 1;
        self.fast_back = false;
        if self.rate_slowed {
            self.rate_epoch += 1;
        }
        self.observed_rate = 1.0;
        self.rate_slowed = false;
        self.slow_confirm = 0;
        self.fast_confirm = 0;
        self.pending_slow_rate = None;
        self.newest_sync_tick = Some(tick);
    }

    /// Estimated server tick at `now_ms` (the tick an input sent now arrives in).
    pub(crate) fn tick(&self, now_ms: u64) -> u64 {
        self.server_ms(now_ms)
            .map_or(0, |ms| (ms / self.tick_ms).max(0.0).floor() as u64)
    }

    /// Takes one tick sync: server tick `tick` arrived at local `now_ms`, with `one_way_ms` the
    /// current one-way delay estimate (assuming continuous polling).
    pub(crate) fn on_sync(&mut self, tick: u64, now_ms: u64, one_way_ms: f64) {
        self.on_sync_with_stamp(tick, now_ms, one_way_ms, 0, None);
    }

    /// Takes one tick sync after a local polling gap of `poll_gap_ms` milliseconds (ADR-15913).
    #[cfg(test)]
    pub(crate) fn on_sync_with_poll_gap(
        &mut self,
        tick: u64,
        now_ms: u64,
        one_way_ms: f64,
        poll_gap_ms: u64,
    ) {
        self.on_sync_with_stamp(tick, now_ms, one_way_ms, poll_gap_ms, None);
    }

    /// Takes one tick sync after a local polling gap of `poll_gap_ms` milliseconds with the
    /// server's optional wall-clock stamp `sent_ms` (ADR-15913, ADR-16869).
    ///
    /// A gap spent without polling the socket (`poll_gap_ms`) belongs to the client, not a silent
    /// server, so it is subtracted from the sync gap before checking for a server silence and
    /// preserves the remembered sync spacing. Multiple syncs read at the same `now_ms` (a burst
    /// drained from an unread socket) coalesce into the latest window slot, keeping the least
    /// delayed sync of that poll without evicting pre-stall samples or advancing the silence
    /// countdown.
    pub(crate) fn on_sync_with_stamp(
        &mut self,
        tick: u64,
        now_ms: u64,
        one_way_ms: f64,
        poll_gap_ms: u64,
        sent_ms: Option<u32>,
    ) {
        // Evaluate the presented estimate before mutating filter parameters so continuity at
        // `now_ms` is preserved across rate-mode transitions.
        let current = self.server_ms(now_ms);
        let now = now_ms as f64;
        let step = CLOCK_STEP_TICKS as f64 * self.tick_ms;
        let one_way = one_way_ms.max(0.0);
        let path_one_way = self.path_one_way.unwrap_or(one_way);
        let server_ms = tick as f64 * self.tick_ms;
        let sample = server_ms - now;
        let entry = SyncSample {
            server_ms,
            arrival_ms: now,
            offset_ms: sample,
        };
        let warming_up = !self.warm;
        let same_poll = self.last_sync_ms.is_some_and(|last| now <= last) && !self.samples.is_empty();
        let mut armed = false;
        let mut client_stalled = false;
        if same_poll {
            if let Some(back) = self.samples.back_mut()
                && sample > back.offset_ms
            {
                *back = entry;
            }
        } else {
            if let Some(last) = self.last_sync_ms {
                let gap = (now - last).max(0.0);
                let poll_gap = poll_gap_ms as f64;
                let server_gap = (gap - poll_gap).max(0.0);
                client_stalled = self.last_gap_ms.is_some_and(|before| poll_gap > before + step);
                if let Some(before) = self.last_gap_ms
                    && server_gap > before + step
                {
                    self.back_syncs = CLOCK_FILTER_SAMPLES;
                    self.silence_ms = server_gap;
                    self.silence_one_way = self.last_one_way;
                    self.silence_path_one_way = self.last_path_one_way;
                    self.silence_first_sample = sample;
                    self.post_silence = 0;
                }
                if !client_stalled {
                    self.last_gap_ms = Some(gap);
                }
            }
            self.last_sync_ms = Some(now);
            armed = self.back_syncs > 0;
            self.back_syncs = self.back_syncs.saturating_sub(1);
            if self.samples.len() >= CLOCK_FILTER_SAMPLES {
                self.samples.pop_front();
            }
            self.samples.push_back(entry);
            self.warm |= self.samples.len() >= CLOCK_FILTER_SAMPLES;
            self.post_silence = (self.post_silence + 1).min(CLOCK_FILTER_SAMPLES);
        }
        self.last_one_way = one_way;
        self.last_path_one_way = path_one_way;
        self.newest_sync_tick = Some(self.newest_sync_tick.map_or(tick, |prev| prev.max(tick)));

        // Update the server tick-rate estimator (ADR-16869).
        let was_rate_slowed = self.rate_slowed;
        self.update_rate(server_ms, sent_ms, same_poll, client_stalled, armed);
        let exited_slow = was_rate_slowed && !self.rate_slowed;
        if exited_slow {
            // An early recovery sync can arrive sooner than the normal sync spacing; clear
            // `last_gap_ms` so the next regular sync re-learns the normal spacing instead of
            // looking like a server silence.
            self.last_gap_ms = None;
        }

        let best = self
            .samples
            .iter()
            .map(|s| s.offset_ms)
            .fold(f64::NEG_INFINITY, f64::max);
        let post = self.post_silence.min(self.samples.len());
        let best_post = self
            .samples
            .iter()
            .rev()
            .take(post)
            .map(|s| s.offset_ms)
            .fold(f64::NEG_INFINITY, f64::max);
        // A path that slowed (the round trip grew with the syncs' delay) is not a server that
        // fell behind; neither is a draining burst of queued syncs whose offset climbs faster
        // than real time across the post-silence syncs, nor a server continuously ticking slow.
        let may_step_back = armed
            && !self.rate_slowed
            && self.slow_confirm == 0
            && post >= CLOCK_BACK_CONFIRM_SYNCS
            && one_way - self.silence_one_way <= step / 2.0
            && path_one_way - self.silence_path_one_way <= step / 2.0
            && best_post - self.silence_first_sample <= step;
        let mut target_now = if self.rate_slowed {
            let newest_ms = self.newest_sync_tick.unwrap_or(tick) as f64 * self.tick_ms;
            newest_ms + self.observed_rate * one_way
        } else {
            now + best + one_way
        };
        let Some(current) = current else {
            self.target_at_base = Some(target_now);
            self.base_at = now;
            self.base_value = target_now;
            self.anchor_one_way = one_way;
            return;
        };
        self.base_at = now;
        self.base_value = current;
        let ahead = target_now - current;
        let newest_ahead = server_ms + one_way > current;
        let back_target_now = now + best_post + one_way;
        let behind = current - back_target_now;
        let mut stepped_back = false;
        if warming_up && !self.rate_slowed && ahead > 0.0 {
            // The first samples anchor the clock: the accept carries no delay estimate.
            self.base_value = target_now;
            self.anchor_one_way = one_way;
        } else if exited_slow && ahead > 0.0 && newest_ahead {
            // Exiting a slow spell behind the recovered server: catch up monotonically to the
            // server's live tick instead of trailing behind at +5 % for seconds.
            self.base_value = target_now;
            self.anchor_one_way = one_way;
        } else if ahead > step && newest_ahead {
            self.base_value = target_now;
            self.anchor_one_way = one_way;
            self.resyncs += 1;
        } else if !warming_up && may_step_back && behind > step && behind <= self.silence_ms + step {
            // The server's clock fell behind while its syncs were silent: meet it at once, on the
            // syncs since the silence, and forget the ones from before it.
            let stale = self.samples.len() - post;
            self.samples.drain(..stale);
            target_now = back_target_now;
            self.base_value = target_now;
            self.anchor_one_way = one_way;
            self.steps_back += 1;
            self.epoch += 1;
            self.back_syncs = 0;
            stepped_back = true;
        }
        // An anchor on a round trip that waited in a queue (a thin uplink's connect) put the
        // estimate ahead by that wait: once the delay has fallen, the estimate comes back at half
        // speed instead of 5 % (ADR-11505). Syncs that only arrive later slew as before.
        self.fast_back = !self.rate_slowed
            && !stepped_back
            && -ahead > self.tick_ms
            && self.anchor_one_way - one_way > step;
        self.target_at_base = Some(target_now);
    }

    /// Updates `observed_rate`, `rate_slowed` and `pending_slow_rate` from the newest tick sync
    /// (ADR-16869). Uses the server's own wall-clock stamp (`sent_ms`) when available so
    /// downstream network jitter, bufferbloat and client poll stalls cannot look like a slow
    /// server; falls back to minimum-delay local arrival spans when no stamp is carried.
    fn update_rate(
        &mut self,
        server_ms: f64,
        sent_ms: Option<u32>,
        same_poll: bool,
        client_stalled: bool,
        armed: bool,
    ) {
        if let Some(s_ms) = sent_ms {
            let push = match self.server_clock_samples.back_mut() {
                None => true,
                Some((prev_srv, prev_s_ms)) => {
                    let ds = s_ms.wrapping_sub(*prev_s_ms);
                    if ds == 0 {
                        *prev_srv = prev_srv.max(server_ms);
                        false
                    } else {
                        ds < (1u32 << 30) && server_ms >= *prev_srv
                    }
                }
            };
            if push {
                if self.server_clock_samples.len() >= CLOCK_FILTER_SAMPLES {
                    self.server_clock_samples.pop_front();
                }
                self.server_clock_samples.push_back((server_ms, s_ms));
                if !same_poll && self.server_clock_samples.len() >= 2 {
                    let m = self.server_clock_samples.len();
                    let (t_b, s_b) = self.server_clock_samples[m - 1];
                    let (t_a, s_a) = self.server_clock_samples[m - 2];
                    let dt_last = f64::from(s_b.wrapping_sub(s_a));
                    let d_server_last = (t_b - t_a).max(0.0);
                    let r_last = (d_server_last / dt_last).clamp(0.0, 1.0);
                    let r_last_upper = ((d_server_last + self.tick_ms) / dt_last).clamp(0.0, 1.0);
                    // On initial entry into slow mode, limit span lookback to the confirmed slow
                    // intervals so pre-stall 1.0x samples do not inflate the initial rate.
                    let max_back = if self.rate_slowed {
                        4usize
                    } else {
                        usize::from(self.slow_confirm.max(1)).min(4)
                    };
                    let mut idx = m - 2;
                    while idx > 0
                        && m - 1 - idx < max_back
                        && s_b.wrapping_sub(self.server_clock_samples[idx].1) < 450
                    {
                        idx -= 1;
                    }
                    let (t_s, s_s) = self.server_clock_samples[idx];
                    let dt_span = f64::from(s_b.wrapping_sub(s_s));
                    let d_server_span = (t_b - t_s).max(0.0);
                    let r_span = if dt_span > 0.0 {
                        (d_server_span / dt_span).clamp(0.0, 1.0)
                    } else {
                        r_last
                    };
                    let interval_slow =
                        r_last < CLOCK_RATE_SLOW_THRESHOLD && r_last_upper < CLOCK_RATE_RECOVER_THRESHOLD;
                    let interval_nominal = dt_last >= 2.0 * self.tick_ms
                        && (r_last >= CLOCK_RATE_RECOVER_THRESHOLD
                            || r_last_upper >= CLOCK_RATE_RECOVER_THRESHOLD);
                    // Skip the first-interval 0x hold after a multi-second server silence
                    // (`armed && dt_last > 1000 ms`), leaving the silence step-back path and its
                    // input continuity untouched.
                    let allow_first_brake = !armed || dt_last <= 1_000.0;
                    // The server's own wall-clock stamp is immune to downstream jitter, so one
                    // nominal interval confirms recovery to 1.0x; stamp-less links require two.
                    self.apply_rate_sample(
                        interval_slow,
                        interval_nominal,
                        r_last,
                        r_span,
                        allow_first_brake,
                        1,
                    );
                }
            }
            return;
        }

        // Fallback when no server clock stamp is available: require both the minimum-delay 2-vs-2
        // span and the newest interval to agree that the server is running slow so alternating
        // jitter spikes and one-time delay jumps (bufferbloat) never trigger rate slowdown.
        if same_poll || client_stalled || !self.server_clock_samples.is_empty() || self.samples.len() < 4 {
            return;
        }
        let k = self.samples.len();
        let best_in = |start: usize, end: usize| -> SyncSample {
            let mut best = self.samples[start];
            for i in (start + 1)..end {
                let s = self.samples[i];
                if s.offset_ms >= best.offset_ms {
                    best = s;
                }
            }
            best
        };
        let a = best_in(k - 4, k - 2);
        let b = best_in(k - 2, k);
        let dt_span = b.arrival_ms - a.arrival_ms;
        let d_server_span = (b.server_ms - a.server_ms).max(0.0);
        let (r_span, r_span_upper) = if dt_span > 0.0 {
            (
                (d_server_span / dt_span).clamp(0.0, 1.0),
                ((d_server_span + self.tick_ms) / dt_span).clamp(0.0, 1.0),
            )
        } else {
            (1.0, 1.0)
        };
        let prev = self.samples[k - 2];
        let curr = self.samples[k - 1];
        let dt_last = curr.arrival_ms - prev.arrival_ms;
        let d_server_last = (curr.server_ms - prev.server_ms).max(0.0);
        let (r_last, r_last_upper) = if dt_last > 0.0 {
            (
                (d_server_last / dt_last).clamp(0.0, 1.0),
                ((d_server_last + self.tick_ms) / dt_last).clamp(0.0, 1.0),
            )
        } else {
            (1.0, 1.0)
        };
        let interval_slow = r_span < CLOCK_RATE_SLOW_THRESHOLD
            && r_span_upper < CLOCK_RATE_RECOVER_THRESHOLD
            && r_last < CLOCK_RATE_SLOW_THRESHOLD
            && r_last_upper < CLOCK_RATE_RECOVER_THRESHOLD;
        let interval_nominal =
            r_last >= CLOCK_RATE_RECOVER_THRESHOLD || r_last_upper >= CLOCK_RATE_RECOVER_THRESHOLD;
        let allow_first_brake = !armed || dt_last <= 1_000.0;
        self.apply_rate_sample(
            interval_slow,
            interval_nominal,
            r_last,
            r_span,
            allow_first_brake,
            2,
        );
    }

    fn apply_rate_sample(
        &mut self,
        interval_slow: bool,
        interval_nominal: bool,
        r_last: f64,
        r_span: f64,
        allow_first_brake: bool,
        recover_confirms: u8,
    ) {
        if !self.rate_slowed {
            if interval_slow {
                self.slow_confirm = self.slow_confirm.saturating_add(1);
                if self.slow_confirm >= 2 {
                    self.rate_slowed = true;
                    self.rate_epoch += 1;
                    self.observed_rate = r_span.clamp(0.0, 1.0);
                    self.fast_confirm = 0;
                    self.pending_slow_rate = None;
                    self.back_syncs = 0;
                } else if allow_first_brake {
                    self.pending_slow_rate = Some(r_last.clamp(0.0, 1.0 - CLOCK_FAST_SLEW));
                }
            } else {
                self.slow_confirm = 0;
                self.pending_slow_rate = None;
            }
            return;
        }

        self.pending_slow_rate = None;
        self.back_syncs = 0;
        if interval_nominal {
            self.fast_confirm = self.fast_confirm.saturating_add(1);
            if self.fast_confirm >= recover_confirms {
                self.rate_slowed = false;
                self.rate_epoch += 1;
                self.observed_rate = 1.0;
                self.slow_confirm = 0;
                self.fast_confirm = 0;
                // Keep only the samples spanning the confirmed nominal recovery interval(s) so
                // older stall-era offsets cannot pull 1.0x extrapolation ahead.
                let keep = (usize::from(recover_confirms) + 1).min(self.samples.len());
                let stale = self.samples.len() - keep;
                self.samples.drain(..stale);
            } else {
                self.observed_rate = (0.5 * self.observed_rate + 0.5 * r_last).clamp(0.0, 1.0);
            }
        } else {
            self.fast_confirm = 0;
            self.observed_rate = if r_span == 0.0 {
                0.0
            } else {
                (0.35 * self.observed_rate + 0.65 * r_span).clamp(0.0, 1.0)
            };
        }
    }
}

/// Rate-tracking context passed from `ClockFilter` to [`LeadController`] (ADR-16869).
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct RateRegime {
    pub(crate) slowed: bool,
    pub(crate) epoch: u64,
}

/// Per-call parameters for [`LeadController::on_feedback_with_rate`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct LeadFeedbackArgs {
    pub(crate) now_ms: u64,
    pub(crate) fallback: u32,
    pub(crate) window_ticks: u64,
    pub(crate) max_lead: u32,
    pub(crate) regime: RateRegime,
}

/// One stamped-tick record kept for [`LeadController`]'s feedback correction.
#[derive(Debug, Clone, Copy)]
struct StampRecord {
    tick: u64,
    /// `tick - local_ticks` when stamped.
    offset: f64,
    /// Input lead active when stamped (used across rate-slowed spells where wall time diverges
    /// from the server's slowed tick progression; ADR-16869).
    lead: f64,
    /// `ClockFilter::rate_epoch` when stamped.
    rate_epoch: u64,
}

/// The client's input lead (spec 120 § 9.2), steered from the server's [`LinkFeedback`].
///
/// The reported p5 margin covers inputs stamped over the last two seconds, some of them with an
/// older, smaller lead. So the controller corrects it by how much further ahead the client stamps
/// now than it did for the input that set the p5 (`stamp offset`: the stamped tick minus the local
/// clock in ticks; the record names that input's tick). Without the correction one late spell
/// would raise the lead once per record until the window turned over.
#[derive(Debug, Clone, Default)]
pub(crate) struct LeadController {
    lead: Option<u32>,
    calm_since: Option<u64>,
    /// First send of each stamped tick, oldest first.
    stamps: VecDeque<StampRecord>,
    last_late: u64,
    late_reported: bool,
    /// The server's too-far-ahead count in the latest record (ADR-11177).
    last_too_far: u64,
}

impl LeadController {
    /// The steered lead; `None` before the first feedback with margin samples.
    pub(crate) fn lead(&self) -> Option<u32> {
        self.lead
    }

    /// Forgets everything (a new connection).
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    /// Remembers the stamp offset of the first send of `tick`.
    #[cfg(test)]
    pub(crate) fn note_stamp(&mut self, tick: u64, offset: f64) {
        self.note_stamp_with_lead(tick, offset, offset, 0);
    }

    /// Remembers the stamp offset, active lead and clock rate epoch of the first send of `tick`.
    pub(crate) fn note_stamp_with_lead(&mut self, tick: u64, offset: f64, lead: f64, rate_epoch: u64) {
        if self.stamps.back().is_some_and(|s| s.tick >= tick) {
            return;
        }
        if self.stamps.len() >= MAX_STAMPS {
            self.stamps.pop_front();
        }
        self.stamps.push_back(StampRecord {
            tick,
            offset,
            lead,
            rate_epoch,
        });
    }

    /// Takes one record at nominal clock rate (test helper).
    #[cfg(test)]
    pub(crate) fn on_feedback(
        &mut self,
        fb: &LinkFeedback,
        now_ms: u64,
        fallback: u32,
        offset_now: impl Fn(u32) -> f64,
        window_ticks: u64,
        max_lead: u32,
    ) -> Option<i32> {
        self.on_feedback_with_rate(
            fb,
            offset_now,
            LeadFeedbackArgs {
                now_ms,
                fallback,
                window_ticks,
                max_lead,
                regime: RateRegime::default(),
            },
        )
    }

    /// Takes one record. `args.fallback` is the lead in use before any feedback, `offset_now` the
    /// stamp offset the current lead gives, `args.window_ticks` [`FEEDBACK_WINDOW_MS`] in ticks,
    /// `args.max_lead` the clamp, and `args.regime` describes the clock filter's rate regime
    /// (ADR-16869). Returns the margin to report when the inputs just went late (p5 below zero).
    pub(crate) fn on_feedback_with_rate(
        &mut self,
        fb: &LinkFeedback,
        offset_now: impl Fn(u32) -> f64,
        args: LeadFeedbackArgs,
    ) -> Option<i32> {
        let LeadFeedbackArgs {
            now_ms,
            fallback,
            window_ticks,
            max_lead,
            regime,
        } = args;
        let rate_slowed = regime.slowed;
        let rate_epoch = regime.epoch;
        let late_event = if fb.margin_samples > 0 && fb.margin_p5 < 0 {
            (!std::mem::replace(&mut self.late_reported, true)).then_some(fb.margin_p5)
        } else {
            if fb.margin_samples > 0 {
                self.late_reported = false;
            }
            None
        };
        // Inputs the server refused for arriving beyond its input buffer (ADR-11177): the lead
        // is too high for certain, whatever the window's margins say.
        let new_too_far = fb.inputs_too_far_ahead > self.last_too_far;
        self.last_too_far = fb.inputs_too_far_ahead;
        let lead = self.lead.unwrap_or(fallback).clamp(1, max_lead.max(1));
        if fb.margin_samples == 0 {
            // Every input of the window was refused as too far ahead (none set a margin): half
            // the lead; a late input raises it again by its deficit.
            if new_too_far && fb.inputs_late <= self.last_late {
                self.calm_since = Some(now_ms);
                self.lead = Some((lead / 2).clamp(1, max_lead.max(1)));
            }
            return late_event;
        }
        // The stamp of the input that set the p5; without it (a stamp this client no longer
        // remembers), the lowest stamp offset of the window's ticks. Across a slow-rate spell,
        // local wall time diverges from the server's slowed tick progression, so compare lead
        // deltas directly instead of wall-clock offsets.
        let exact = fb.margin_p5_tick.and_then(|tick| {
            self.stamps
                .binary_search_by_key(&tick, |s| s.tick)
                .ok()
                .map(|i| self.stamps[i])
        });
        let gain = if let Some(witness) = exact {
            if !rate_slowed && witness.rate_epoch == rate_epoch {
                offset_now(lead) - witness.offset
            } else {
                f64::from(lead) - witness.lead
            }
        } else {
            let end = fb.newest_contiguous_tick.unwrap_or(fb.server_tick);
            let start = end.saturating_sub(window_ticks);
            let mut worst_offset = f64::INFINITY;
            let mut worst_lead = f64::INFINITY;
            let mut same_epoch = !rate_slowed;
            for s in self.stamps.iter().filter(|s| s.tick > start && s.tick <= end) {
                worst_offset = worst_offset.min(s.offset);
                worst_lead = worst_lead.min(s.lead);
                if s.rate_epoch != rate_epoch {
                    same_epoch = false;
                }
            }
            if same_epoch && worst_offset.is_finite() {
                offset_now(lead) - worst_offset
            } else if worst_lead.is_finite() {
                f64::from(lead) - worst_lead
            } else {
                0.0
            }
        };
        let measured = f64::from(fb.margin_p5);
        let corrected = measured + gain;
        let deficit = f64::from(TARGET_MARGIN_TICKS) - corrected;
        let new_late = fb.inputs_late > self.last_late;
        self.last_late = fb.inputs_late;
        // A lowering rests on a margin the server measured, not on a predicted one (ADR-10231):
        // a positive correction says the client stamps further ahead now than it did for the
        // p5 input (a raised lead, or a tick estimate that moved forward), so the spare tick is
        // only expected. The stamp offset follows the estimate, which wanders with a queue on
        // the way down; five seconds of expected spare time lowered the lead on
        // asym-bufferbloat and the next measured margin raised it again. A negative correction
        // (the lead came down since) still counts: the window's older inputs had more room.
        let spare = corrected.min(measured);
        let next = if deficit > 0.0 {
            self.calm_since = Some(now_ms);
            lead.saturating_add(deficit.ceil() as u32)
        } else if spare < f64::from(TARGET_MARGIN_TICKS + 1) || new_late {
            self.calm_since = Some(now_ms);
            lead
        } else if new_too_far {
            // Inputs arrived beyond the server's input buffer (ADR-11177) while the measured
            // margins have room: half the measured spare over the target goes at once, not one
            // tick per calm window. A thin uplink's connect queue (2 s on thin-bloat) raised the
            // lead to the buffer's edge; once the queue drained, every input arrived too far
            // ahead and was dropped for the ~5 minutes the calm windows would take.
            self.calm_since = Some(now_ms);
            let excess = spare - f64::from(TARGET_MARGIN_TICKS + 1);
            lead.saturating_sub(((excess / 2.0).ceil() as u32).max(1))
        } else {
            let since = *self.calm_since.get_or_insert(now_ms);
            if now_ms.saturating_sub(since) >= LEAD_CALM_MS && lead > 1 {
                self.calm_since = Some(now_ms);
                lead - 1
            } else {
                lead
            }
        };
        self.lead = Some(next.clamp(1, max_lead.max(1)));
        late_event
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feedback_round_trips_and_saturates() {
        let fb = LinkFeedback {
            server_tick: 9_000,
            newest_contiguous_tick: Some(9_003),
            margin_p50: 3,
            margin_p5: -70_000,
            margin_p5_tick: Some(9_001),
            margin_samples: 70_000,
            inputs_late: 5,
            inputs_missing: u64::MAX,
            inputs_too_far_ahead: 2,
            upstream_loss: 0.0125,
            input_buffer_ticks: 64,
        };
        let mut w = WireWriter::new();
        fb.encode(&mut w);
        let bytes = w.finish();
        assert_eq!(bytes.len(), LINK_FEEDBACK_BYTES);
        let mut r = WireReader::new(&bytes);
        let back = LinkFeedback::decode(&mut r).expect("decodes");
        r.finish().expect("nothing after the record");
        assert_eq!(back.margin_p5, i32::from(i16::MIN));
        assert_eq!(back.margin_samples, u32::from(u16::MAX));
        assert_eq!(back.inputs_missing, u64::from(u32::MAX));
        assert_eq!(back.newest_contiguous_tick, Some(9_003));
        assert_eq!(back.margin_p5_tick, Some(9_001));
        assert!((back.upstream_loss - 0.0125).abs() < 1e-4);
        let none = LinkFeedback {
            newest_contiguous_tick: None,
            input_buffer_ticks: 1,
            ..LinkFeedback::default()
        };
        let mut w = WireWriter::new();
        none.encode(&mut w);
        let bytes = w.finish();
        assert_eq!(
            LinkFeedback::decode(&mut WireReader::new(&bytes)).expect("decodes"),
            none
        );
    }

    #[test]
    fn feedback_refuses_impossible_values() {
        let mut w = WireWriter::new();
        LinkFeedback {
            input_buffer_ticks: 64,
            ..LinkFeedback::default()
        }
        .encode(&mut w);
        let mut bytes = w.finish();
        let loss_at = LINK_FEEDBACK_BYTES - 4;
        bytes[loss_at..loss_at + 2].copy_from_slice(&10_001u16.to_le_bytes());
        assert!(LinkFeedback::decode(&mut WireReader::new(&bytes)).is_err());
        bytes[loss_at..loss_at + 2].copy_from_slice(&0u16.to_le_bytes());
        bytes[LINK_FEEDBACK_BYTES - 2..].copy_from_slice(&0u16.to_le_bytes());
        assert!(LinkFeedback::decode(&mut WireReader::new(&bytes)).is_err());
        assert!(LinkFeedback::decode(&mut WireReader::new(&bytes[..10])).is_err());
    }

    #[test]
    fn arrivals_count_first_copies_and_signed_margins() {
        let mut a = InputArrivals::default();
        assert!(!a.active());
        // Ticks 10..=12 arrive while the server is at 9 (margins 1, 2, 3), then a redundant copy.
        for t in 10..=12 {
            assert!(a.record(t, 9, 100));
        }
        assert!(!a.record(11, 9, 110), "a redundant copy is not a new arrival");
        // Tick 8 arrives after the server simulated it: late.
        assert!(a.record(8, 13, 120));
        let fb = a.feedback(13, 130, 4, 64, 0.0);
        assert_eq!(fb.margin_samples, 4);
        assert_eq!(fb.margin_p5, -5);
        assert_eq!(fb.margin_p5_tick, Some(8), "the late input set the p5");
        assert_eq!(fb.margin_p50, 1);
        assert_eq!(fb.inputs_late, 1);
        assert_eq!(fb.inputs_too_far_ahead, 4);
        assert_eq!(fb.newest_contiguous_tick, Some(12));
        // The window forgets arrivals older than two seconds.
        let fb = a.feedback(13, 130 + FEEDBACK_WINDOW_MS + 100, 4, 64, 0.0);
        assert_eq!(fb.margin_samples, 0);
    }

    #[test]
    fn contiguous_tick_waits_for_a_gap_until_the_server_passes_it() {
        let mut a = InputArrivals::default();
        for t in [3, 4, 5, 7] {
            a.record(t, 3, 0);
        }
        assert_eq!(a.feedback(3, 0, 0, 64, 0.0).newest_contiguous_tick, Some(5));
        a.record(6, 3, 0);
        assert_eq!(a.feedback(3, 0, 0, 64, 0.0).newest_contiguous_tick, Some(7));
        a.record(9, 3, 0);
        // Tick 8 never came; once the server simulated it, it no longer holds the run back.
        assert_eq!(a.feedback(9, 0, 0, 64, 0.0).newest_contiguous_tick, Some(9));
    }

    #[test]
    fn missing_ticks_make_a_record_due_once_per_tick() {
        let mut a = InputArrivals::default();
        a.note_missed(3);
        assert!(!a.urgent_due(1), "no record before the first input");
        a.record(4, 4, 0);
        assert!(!a.urgent_due(4));
        a.note_missed(4);
        assert!(a.urgent_due(5));
        let fb = a.feedback(5, 0, 0, 64, 0.0);
        assert_eq!(
            fb.inputs_missing, 1,
            "misses before the first input are not counted"
        );
        assert!(!a.urgent_due(5));
        a.note_missed(5);
        assert!(!a.urgent_due(5), "at most one immediate record per tick");
        assert!(a.urgent_due(6));
    }

    /// ADR-10518: a short run of missed ticks that a newer input closes is the link's; a long
    /// one (an idle player) is not, and an open run counts nothing yet.
    #[test]
    fn only_misses_inside_a_live_stream_grade() {
        let mut a = InputArrivals::default();
        a.record(10, 10, 0);
        a.note_missed(3);
        assert_eq!(a.live_missing_total(), 0, "the run is still open");
        a.record(14, 13, 0);
        assert_eq!(a.live_missing_total(), 3);
        assert_eq!(a.totals().1, 3);
        // Idle: the player sends nothing for 240 ticks, then comes back.
        a.note_missed(3 + 240);
        assert_eq!(a.live_missing_total(), 3);
        a.record(300, 300, 0);
        assert_eq!(a.live_missing_total(), 3, "an idle spell is not missing inputs");
        assert_eq!(a.totals().1, 243, "the reported count is unchanged");
        // A run of exactly the limit still counts.
        a.note_missed(243 + MAX_LIVE_MISS_RUN);
        a.record(301, 301, 0);
        assert_eq!(a.live_missing_total(), 3 + MAX_LIVE_MISS_RUN);
    }

    #[test]
    fn upstream_loss_comes_from_packet_number_progress() {
        let mut m = LossMeter::default();
        assert_eq!(m.update(Some(65_400), 50), 0.0);
        // 100 packet numbers, 90 received.
        let loss = m.update(Some(65_500), 140);
        assert!((loss - 0.1).abs() < 1e-6, "{loss}");
        // Across the u16 wrap: 100 more, all received.
        let loss = m.update(Some(64), 140 + 100);
        assert!((loss - 0.05).abs() < 1e-6, "{loss}");
        // A jump over half the sequence space is a reset, not progress.
        let loss = m.update(Some(40_000), 240);
        assert!((loss - 0.05).abs() < 1e-6, "{loss}");
    }

    #[test]
    fn the_clock_filter_takes_the_least_delayed_sync_and_never_runs_backward() {
        let mut c = ClockFilter::new(30);
        let tick_ms = 1000.0 / 30.0;
        // Server time = local time + 1000 ms; syncs every 250 ms with 20 ms base delay and a
        // queueing delay that alternates between 0 and 200 ms.
        let mut syncs = std::collections::BTreeMap::new();
        for i in 0..80u64 {
            let sent = 1_000 + i * 250;
            let delay = 20 + if i % 2 == 0 { 0 } else { 200 };
            syncs.insert(sent - 1000 + delay, (sent as f64 / tick_ms).floor() as u64);
        }
        let mut last = f64::NEG_INFINITY;
        for now in 0..20_250u64 {
            if let Some(tick) = syncs.get(&now) {
                c.on_sync(*tick, now, 20.0);
            }
            if let Some(ms) = c.server_ms(now) {
                assert!(ms >= last, "backward at {now}: {ms} < {last}");
                last = ms;
            }
        }
        // The estimate sits on the true server time (the least delayed syncs left on a tick edge).
        let err = c.server_ms(20_000).expect("anchored") - 21_000.0;
        assert!((-tick_ms..=1.0).contains(&err), "{err}");
        assert_eq!(c.resyncs(), 0);
    }

    /// Spec 124 § 7.5 item 3: after a pause the estimate restarts on the resume tick at the resume
    /// instant (a new epoch, not a counted resync) and follows the syncs after it with no resync.
    #[test]
    fn the_clock_filter_reanchors_after_a_pause() {
        let n = CLOCK_FILTER_SAMPLES as u64;
        let mut c = ClockFilter::new(60);
        let tick_ms = 1000.0 / 60.0;
        let mut now = 0u64;
        for i in 0..(n * 4) {
            now = 250 * i;
            c.on_sync((now as f64 / tick_ms) as u64, now, 0.0);
        }
        let paused_at = (now as f64 / tick_ms) as u64;
        // Ten seconds paused: the server stood still at `paused_at`; the estimate ran on.
        let resume_ms = now + 10_000;
        assert!(
            c.tick(resume_ms) > paused_at + 500,
            "the estimate ran on through the pause"
        );
        let resyncs = c.resyncs();
        c.reanchor(paused_at + 1, resume_ms);
        assert_eq!(
            c.tick(resume_ms),
            paused_at + 1,
            "the resume tick at the resume instant"
        );
        let mut last = c.server_ms(resume_ms).expect("anchored");
        for i in 1..=(n * 4) {
            let at = resume_ms + 250 * i;
            let tick = paused_at + 1 + (250.0 * i as f64 / tick_ms) as u64;
            c.on_sync(tick, at, 0.0);
            let ms = c.server_ms(at).expect("anchored");
            assert!(ms >= last, "never backward after the epoch: {ms} < {last}");
            last = ms;
            assert!(
                c.tick(at).abs_diff(tick) <= 1,
                "on the server's tick: {} vs {tick}",
                c.tick(at)
            );
        }
        assert_eq!(c.resyncs(), resyncs, "a pause is never a counted resync");
    }

    /// ADR-11505 (thin-bloat): the clock anchored while the connect's flight stood in a 2 s
    /// uplink queue, on a one-way delay of half that round trip, and ran 22 ticks ahead; at 5 % it
    /// took 15 s to come back and every snapshot looked that much older. Once the delay falls,
    /// the estimate comes back at half speed, never backward.
    #[test]
    fn an_anchor_on_a_queued_round_trip_comes_back_at_half_speed() {
        let tick_ms = 1000.0 / 30.0;
        // Server time = local time + 1000 ms; syncs every 250 ms, 20 ms on the way down.
        let run = |fast_after: u64| {
            let mut c = ClockFilter::new(30);
            let mut last = f64::NEG_INFINITY;
            let mut settled_at = None;
            for i in 0..120u64 {
                let sent = 1_000 + i * 250;
                let tick = (sent as f64 / tick_ms).floor() as u64;
                let now = sent - 1000 + 20;
                // The first 8 syncs: the round trip says 900 ms one way; then the queue drained.
                let one_way = if i < fast_after { 900.0 } else { 20.0 };
                c.on_sync(tick, now, one_way);
                for t in now..now + 250 {
                    let v = c.server_ms(t).expect("anchored");
                    assert!(v >= last, "backward at {t}");
                    last = v;
                    if settled_at.is_none() && v - (t as f64 + 1000.0) <= tick_ms {
                        settled_at = Some(t);
                    }
                }
            }
            settled_at
        };
        // About 880 ms ahead at 2 s; back within a tick by 4.5 s (half speed: 1.76 s; at 5 %
        // it took 17 s).
        let at = run(8).expect("comes back");
        assert!((2_000..4_500).contains(&at), "{at}");
        // A constant one-way delay never anchored ahead: within a tick from the start.
        assert!(run(0).is_some_and(|t| t < 100));
    }

    #[test]
    fn the_clock_slews_by_at_most_five_percent_and_steps_only_far_forward() {
        let n = CLOCK_FILTER_SAMPLES as u64;
        let mut c = ClockFilter::new(60);
        for i in 0..n {
            c.on_sync(60 * i, 1000 * i, 0.0);
        }
        let at = 1000 * n;
        let before = c.server_ms(at).expect("anchored");
        // A target 5 ticks ahead slews: after 100 ms the estimate gained at most 105 ms.
        c.on_sync(60 * n + 5, at, 0.0);
        let after = c.server_ms(at + 100).expect("anchored");
        assert!(after - before <= 105.0 + 1e-9 && after - before > 100.0);
        assert_eq!(c.resyncs(), 0);
        // A target 20 ticks ahead steps at once and is counted.
        c.on_sync(60 * n + 40, at + 200, 0.0);
        assert!(c.server_ms(at + 200).expect("anchored") >= before + 200.0 + 20.0 * 1000.0 / 60.0);
        assert_eq!(c.resyncs(), 1);
        // A whole window of syncs one second behind never moves the estimate backward: it runs
        // at 95 % until it meets the target.
        let mut c2 = ClockFilter::new(60);
        for i in 0..n {
            c2.on_sync(60 * i, 1000 * i, 0.0);
        }
        let mut last = c2.server_ms(at).expect("anchored");
        for j in 0..n {
            let now = at + 250 * j;
            c2.on_sync(((now - 1000) as f64 * 0.06).floor() as u64, now, 0.0);
            for t in now..now + 250 {
                let v = c2.server_ms(t).expect("anchored");
                assert!(v >= last);
                last = v;
            }
        }
        let v0 = c2.server_ms(at + 2_000).expect("anchored");
        let v1 = c2.server_ms(at + 2_100).expect("anchored");
        assert!((95.0 - 1e-9..=100.0).contains(&(v1 - v0)), "{}", v1 - v0);
        assert_eq!(c2.resyncs(), 0);
        assert_eq!(c2.steps_back(), 0);
    }

    /// A filter fed 60 Hz syncs every 250 ms for four seconds, then a silence of `silence_ms`
    /// after which the server runs `behind_ms` short of where it would have been, with a whole
    /// filter window of its syncs (the step back may come on any of them from the
    /// [`CLOCK_BACK_CONFIRM_SYNCS`]th on), passed
    /// with a one-way delay of `one_way_ms`. Returns the filter, the local time of the last sync
    /// and the server time it reported.
    fn after_silence(silence_ms: u64, behind_ms: u64, one_way_ms: f64) -> (ClockFilter, u64, f64) {
        let mut c = ClockFilter::new(60);
        let mut now = 0;
        for _ in 0..16 {
            c.on_sync(now * 60 / 1000, now, 0.0);
            now += 250;
        }
        now += silence_ms - 250;
        let mut server = 0.0;
        for j in 0..CLOCK_FILTER_SAMPLES as u64 {
            let t = now + 250 * j;
            let tick = (t - behind_ms) * 60 / 1000;
            c.on_sync(tick, t, one_way_ms);
            server = tick as f64 * 1000.0 / 60.0;
        }
        (c, now + 250 * (CLOCK_FILTER_SAMPLES as u64 - 1), server)
    }

    #[test]
    fn the_clock_steps_back_once_after_a_silence_and_at_most_by_it() {
        // The server stalled one second and skipped the ticks: one step back, onto its tick.
        let (mut c, now, server) = after_silence(1_250, 1_000, 0.0);
        assert_eq!(c.steps_back(), 1);
        let off = c.server_ms(now).expect("anchored") - server;
        assert!(off.abs() <= 1000.0 / 60.0, "{off} ms off");
        // Later syncs from the running server keep it there and step no more.
        let mut last = c.server_ms(now).expect("anchored");
        for j in 1..=16 {
            let t = now + 250 * j;
            c.on_sync((t - 1_000) * 60 / 1000, t, 0.0);
            let v = c.server_ms(t).expect("anchored");
            assert!(v >= last, "{v} after {last}");
            last = v;
        }
        assert_eq!((c.steps_back(), c.resyncs()), (1, 0));
        // A server further behind than its silence explains is slewed toward, never stepped to.
        let (c, _, _) = after_silence(1_250, 3_000, 0.0);
        assert_eq!(c.steps_back(), 0);
        // Behind by less than the step threshold: the slew handles it.
        let (c, _, _) = after_silence(1_250, 100, 0.0);
        assert_eq!(c.steps_back(), 0);
        // A one-second queue on the way down delays every sync from its onset and the client's
        // acknowledgments with them: the round trip grows by the queue, so it is no silence of a
        // server that fell behind, and the estimate slews.
        let (c, _, _) = after_silence(1_250, 1_000, 500.0);
        assert_eq!(c.steps_back(), 0);
        // The same shortfall with no silence (regular syncs) is slewed too.
        let mut c = ClockFilter::new(60);
        for i in 0..16u64 {
            c.on_sync(i * 15, i * 250, 0.0);
        }
        for i in 16..40u64 {
            let t = i * 250;
            c.on_sync((t - 1_000) * 60 / 1000, t, 0.0);
        }
        assert_eq!(c.steps_back(), 0);
    }

    #[test]
    fn the_clock_steps_back_on_the_confirming_sync_after_a_silence_and_stays() {
        // A server that stalled 2 s and ran 8 catch-up ticks comes back 1.75 s short.
        let mut c = ClockFilter::new(60);
        let mut now = 0;
        for _ in 0..16 {
            c.on_sync(now * 60 / 1000, now, 0.0);
            now += 250;
        }
        let epoch = c.epoch();
        let resume = now + 1_750;
        let short = 1_750;
        let confirm = CLOCK_BACK_CONFIRM_SYNCS as u64;
        for j in 0..confirm {
            assert_eq!(
                c.steps_back(),
                0,
                "no step before the confirming sync ({j} synced)"
            );
            let t = resume + 250 * j;
            c.on_sync((t - short) * 60 / 1000, t, 0.0);
        }
        assert_eq!(c.steps_back(), 1, "steps back on the confirming sync");
        assert_eq!(c.epoch(), epoch + 1, "a step back starts a new epoch");
        let t = resume + 250 * (confirm - 1);
        assert!(
            c.tick(t).abs_diff((t - short) * 60 / 1000) <= 1,
            "on the server's tick"
        );
        // The syncs from before the silence left with the step: no forward resync to them, no
        // second step, and the estimate stays on the server's tick.
        for j in confirm..24 {
            let t = resume + 250 * j;
            c.on_sync((t - short) * 60 / 1000, t, 0.0);
            assert!(c.tick(t).abs_diff((t - short) * 60 / 1000) <= 1, "on tick at {t}");
        }
        assert_eq!((c.steps_back(), c.resyncs(), c.epoch()), (1, 0, epoch + 1));
    }

    #[test]
    fn a_client_stall_burst_coalesces_without_stepping_back_or_resyncing() {
        for poll_gap_ms in [0u64, 5_000] {
            let mut c = ClockFilter::new(60);
            for i in 0..16u64 {
                c.on_sync_with_poll_gap(i * 15, i * 250, 0.0, 5);
            }
            // Client stops polling for 5 s; 20 queued syncs (ticks for 4000..=8750 ms) drain in
            // one poll at now = 8750 ms.
            let resume_ms = 3_750 + 5_000;
            for j in 1..=20u64 {
                let sent_ms = 3_750 + j * 250;
                c.on_sync_with_poll_gap(sent_ms * 60 / 1000, resume_ms, 0.0, poll_gap_ms);
            }
            assert_eq!(c.steps_back(), 0, "poll_gap={poll_gap_ms}");
            assert_eq!(c.resyncs(), 0, "poll_gap={poll_gap_ms}");
            let expected = resume_ms * 60 / 1000;
            assert!(
                c.tick(resume_ms).abs_diff(expected) <= 1,
                "poll_gap={poll_gap_ms}: est={} expected={expected}",
                c.tick(resume_ms)
            );
            // Normal syncs resume; the remembered cadence was not overwritten with 0 or 5000 ms,
            // so a real server silence afterward still steps back once.
            for j in 1..=8u64 {
                let t = resume_ms + j * 250;
                c.on_sync_with_poll_gap(t * 60 / 1000, t, 0.0, 16);
            }
            assert_eq!((c.steps_back(), c.resyncs()), (0, 0));
            let silent_end = resume_ms + 8 * 250 + 1_250;
            for j in 0..CLOCK_FILTER_SAMPLES as u64 {
                let t = silent_end + j * 250;
                c.on_sync_with_poll_gap((t - 1_000) * 60 / 1000, t, 0.0, 16);
            }
            assert_eq!(
                (c.steps_back(), c.resyncs()),
                (1, 0),
                "poll_gap={poll_gap_ms}: real server silence after a client stall still steps back once"
            );
        }
    }

    #[test]
    fn a_draining_sync_burst_across_polls_does_not_step_back() {
        let mut c = ClockFilter::new(60);
        for i in 0..16u64 {
            c.on_sync_with_poll_gap(i * 15, i * 250, 0.0, 5);
        }
        // A network queue holds 12 syncs for 3 s while the client keeps polling every 5 ms, then
        // releases them 5 ms apart (server ticks advance 250 ms per packet while local time
        // advances 5 ms).
        let burst_start = 3_750 + 3_000;
        for j in 1..=12u64 {
            let sent_ms = 3_750 + j * 250;
            let now = burst_start + (j - 1) * 5;
            c.on_sync_with_poll_gap(sent_ms * 60 / 1000, now, 0.0, 5);
        }
        assert_eq!(c.steps_back(), 0);
        assert_eq!(c.resyncs(), 0);
        let end_now = burst_start + 11 * 5;
        let expected = end_now * 60 / 1000;
        assert!(
            c.tick(end_now).abs_diff(expected) <= 4,
            "est={} expected={expected}",
            c.tick(end_now)
        );
    }

    #[test]
    fn a_client_poll_gap_does_not_arm_a_server_silence_step_back() {
        let run = |poll_gap_ms: u64| {
            let mut c = ClockFilter::new(60);
            for i in 0..16u64 {
                c.on_sync_with_poll_gap(i * 15, i * 250, 0.0, 16);
            }
            let resume = 3_750 + 1_250;
            for j in 0..CLOCK_FILTER_SAMPLES as u64 {
                let t = resume + j * 250;
                let gap = if j == 0 { poll_gap_ms } else { 16 };
                c.on_sync_with_poll_gap((t - 1_000) * 60 / 1000, t, 0.0, gap);
            }
            c.steps_back()
        };
        // Normal 16 ms polling during a 1250 ms server silence steps back once.
        assert_eq!(run(16), 1);
        // The same gap spent without polling the client socket does not arm a step-back.
        assert_eq!(run(1_250), 0);
    }

    fn fb(p5: i32, newest: u64, late: u64) -> LinkFeedback {
        LinkFeedback {
            server_tick: newest,
            newest_contiguous_tick: Some(newest),
            margin_p50: p5 + 2,
            margin_p5: p5,
            margin_samples: 60,
            inputs_late: late,
            input_buffer_ticks: 64,
            ..LinkFeedback::default()
        }
    }

    #[test]
    fn the_lead_rises_once_by_the_deficit_and_falls_after_a_calm_window() {
        let mut l = LeadController::default();
        // Stamps 100..160 with offset 2 (lead 2, the clock exact).
        for t in 100..160 {
            l.note_stamp(t, 2.0);
        }
        let offset = |lead: u32| f64::from(lead);
        let ev = l.on_feedback(&fb(-4, 159, 10), 0, 2, offset, 60, 62);
        assert_eq!(ev, Some(-4), "inputs just went late");
        assert_eq!(l.lead(), Some(7), "raised at once by the deficit 1 - (-4)");
        // The next record still holds the old samples: the correction keeps the lead.
        let ev = l.on_feedback(&fb(-4, 159, 12), 250, 2, offset, 60, 62);
        assert_eq!(ev, None, "reported once per late spell");
        assert_eq!(l.lead(), Some(7));
        // Fresh stamps at lead 7 arrive with margin 3: calm for five seconds lowers by one.
        for t in 160..400 {
            l.note_stamp(t, 7.0);
        }
        l.on_feedback(&fb(3, 399, 12), 1_000, 2, offset, 60, 62);
        assert_eq!(l.lead(), Some(7));
        // The calm window counts from the last record that was not calm (250 ms).
        l.on_feedback(&fb(3, 399, 12), 250 + LEAD_CALM_MS - 1, 2, offset, 60, 62);
        assert_eq!(l.lead(), Some(7));
        l.on_feedback(&fb(3, 399, 12), 250 + LEAD_CALM_MS, 2, offset, 60, 62);
        assert_eq!(l.lead(), Some(6));
        // A margin at the target holds the lead.
        l.on_feedback(&fb(1, 399, 12), 20_000, 2, |lead| f64::from(lead) + 1.0, 60, 62);
        assert_eq!(l.lead(), Some(6));
    }

    /// ADR-11177: inputs the server refused as too far ahead lower the lead at once by half the
    /// measured spare over the target (the thin-bloat connect left it at the buffer's edge, 62
    /// ticks, and the calm windows took a tick per five seconds while every input was dropped);
    /// the stamp correction carries the lowering into the next record, so it converges instead
    /// of running away. A window too wide for the buffer (its p5 at the target) holds, and a
    /// window of refused inputs only (no margin samples) halves the lead.
    #[test]
    fn inputs_too_far_ahead_lower_the_lead_by_half_the_measured_spare() {
        let mut l = LeadController::default();
        for t in 100..400 {
            l.note_stamp(t, 62.0);
        }
        let offset = |lead: u32| f64::from(lead);
        let far = |p5: i32, too_far: u64| LinkFeedback {
            inputs_too_far_ahead: too_far,
            ..fb(p5, 399, 0)
        };
        // Lead 62, the inputs arrive 60 ticks early and five were refused.
        l.on_feedback(&far(60, 5), 0, 62, offset, 60, 62);
        assert_eq!(l.lead(), Some(33), "62 - ceil((60 - 2) / 2)");
        // The window still measures the old stamps (60); corrected by the lowering it is 31.
        l.on_feedback(&far(60, 9), 250, 62, offset, 60, 62);
        assert_eq!(l.lead(), Some(18), "33 - ceil((31 - 2) / 2)");
        // No new refusal: the calm window path (one tick per five seconds) again.
        l.on_feedback(&far(60, 9), 500, 62, offset, 60, 62);
        assert_eq!(l.lead(), Some(18));
        // A refusal while the p5 sits at the target (a spread wider than the buffer) holds.
        let mut wide = LeadController::default();
        for t in 100..400 {
            wide.note_stamp(t, 20.0);
        }
        wide.on_feedback(&far(1, 3), 0, 20, offset, 60, 62);
        assert_eq!(wide.lead(), Some(20));
        // Every input of the window refused (no margin samples): half the lead.
        let mut none = LeadController::default();
        let refused = LinkFeedback {
            margin_samples: 0,
            ..far(0, 40)
        };
        none.on_feedback(&refused, 0, 62, offset, 60, 62);
        assert_eq!(none.lead(), Some(31));
        // The same count again changes nothing.
        none.on_feedback(&refused, 250, 62, offset, 60, 62);
        assert_eq!(none.lead(), Some(31));
    }

    /// ADR-10231: a lowering rests on a margin the server measured. The client stamps a tick
    /// further ahead now than it did for the p5 input (its tick estimate moved forward), so a
    /// measured margin of 1 reads as a corrected 2: a spare tick that is only expected. Five
    /// seconds of that lowered the lead before (asym-bufferbloat: 18, 17 and back to 18 on the
    /// next measured margin); now the calm window waits for records that measure the spare tick.
    /// A negative correction still counts: after a lowering the window's older inputs had more
    /// room, and the lead keeps coming down one tick per calm window.
    #[test]
    fn an_expected_spare_tick_does_not_lower_the_lead_and_a_measured_one_does() {
        let mut l = LeadController::default();
        for t in 100..160 {
            l.note_stamp(t, 4.0);
        }
        // The estimate moved a tick forward since: lead 4 now stamps at offset 5.
        let ahead = |lead: u32| f64::from(lead) + 1.0;
        for now in (0..=2 * LEAD_CALM_MS).step_by(250) {
            l.on_feedback(&fb(1, 159, 0), now, 4, ahead, 60, 62);
            assert_eq!(
                l.lead(),
                Some(4),
                "at {now} ms: a measured margin of 1 at the target holds the lead"
            );
        }
        // Stamps at the new offset arrive with a measured margin of 2. The calm window counts
        // from the last record that was not calm.
        for t in 160..400 {
            l.note_stamp(t, 5.0);
        }
        let held = 2 * LEAD_CALM_MS;
        l.on_feedback(&fb(2, 399, 0), held + 250, 4, ahead, 60, 62);
        l.on_feedback(&fb(2, 399, 0), held + LEAD_CALM_MS - 1, 4, ahead, 60, 62);
        assert_eq!(l.lead(), Some(4));
        l.on_feedback(&fb(2, 399, 0), held + LEAD_CALM_MS, 4, ahead, 60, 62);
        assert_eq!(l.lead(), Some(3), "five measured calm seconds lower it by one");
        // The window still holds inputs stamped at lead 4 (offset 5; lead 3 stamps at 4): the
        // correction is -1, and a measured 3 is a corrected 2, calm again.
        let lowered = held + LEAD_CALM_MS;
        l.on_feedback(&fb(3, 399, 0), lowered + 250, 4, ahead, 60, 62);
        l.on_feedback(&fb(3, 399, 0), lowered + LEAD_CALM_MS - 1, 4, ahead, 60, 62);
        assert_eq!(l.lead(), Some(3));
        l.on_feedback(&fb(3, 399, 0), lowered + LEAD_CALM_MS, 4, ahead, 60, 62);
        assert_eq!(l.lead(), Some(2), "and by one more a calm window later");
    }

    /// The asym-bufferbloat start: a burst of ticks stamped late (offset 2) is still in the
    /// server's two-second window and sets the p5, while the stamps since are 33 ahead and the
    /// newest contiguous tick is past the burst by more than a window of ticks. The record names
    /// the p5 input's tick, so the lead holds instead of rising again.
    #[test]
    fn the_p5_input_tick_corrects_the_lead_exactly() {
        let mut l = LeadController::default();
        for t in 63..95 {
            l.note_stamp(t, 2.0);
        }
        for t in 95..170 {
            l.note_stamp(t, 33.0);
        }
        let offset = |lead: u32| f64::from(lead);
        let record = LinkFeedback {
            margin_p5_tick: Some(70),
            ..fb(-29, 169, 60)
        };
        l.on_feedback(&record, 0, 33, offset, 60, 62);
        assert_eq!(l.lead(), Some(33), "corrected p5 = -29 + (33 - 2) = 2: no raise");
        // The same record without the tick falls back to the window's ticks (110..=169), finds
        // only offset-33 stamps and raises by 30: the overshoot the tick removes.
        let mut l = LeadController::default();
        for t in 63..95 {
            l.note_stamp(t, 2.0);
        }
        for t in 95..170 {
            l.note_stamp(t, 33.0);
        }
        l.on_feedback(&fb(-29, 169, 60), 0, 33, offset, 60, 62);
        assert_eq!(l.lead(), Some(62));
    }

    #[test]
    fn the_lead_stays_inside_the_server_input_buffer() {
        let mut l = LeadController::default();
        l.on_feedback(&fb(-500, 10, 1), 0, 2, f64::from, 60, 30);
        assert_eq!(l.lead(), Some(30));
        let mut l = LeadController::default();
        l.on_feedback(&fb(50, 10, 0), 0, 0, f64::from, 60, 30);
        assert_eq!(l.lead(), Some(1), "never below one tick");
    }

    /// ADR-16869: when a starved server ticks at ~18 Hz instead of 60 Hz, the clock filter tracks
    /// the observed rate, holds monotonically at 0x while the server is behind, and recovers to
    /// 1.0x when the server resumes 60 Hz — both with server clock stamps and on the stamp-less
    /// fallback path.
    #[test]
    fn clock_filter_tracks_slow_server_rate_holds_monotonically_and_recovers() {
        for with_stamp in [true, false] {
            let mut c = ClockFilter::new(60);
            let mut now = 0u64;
            let mut srv_tick = 0u64;
            // Warm up 4 s at 60 Hz (syncs every 250 ms = 15 ticks).
            for _ in 0..16 {
                let stamp = with_stamp.then_some(now as u32);
                c.on_sync_with_stamp(srv_tick, now, 20.0, 16, stamp);
                now += 250;
                srv_tick += 15;
            }
            assert_eq!(c.rate_state(now), ClockRateState::Nominal);
            assert!((c.observed_rate() - 1.0).abs() < 1e-6);

            // 15 s of a starved host ticking at 16 Hz (~4 ticks per 250 ms sync = 0.267x).
            let mut last = c.server_ms(now).expect("anchored");
            let mut max_lead_ticks = 0u64;
            let mut saw_holding = false;
            let mut saw_slowed = false;
            for _ in 0..60 {
                let stamp = with_stamp.then_some(now as u32);
                c.on_sync_with_stamp(srv_tick, now, 20.0, 16, stamp);
                for dt in 0..250u64 {
                    let t = now + dt;
                    let ms = c.server_ms(t).expect("anchored");
                    assert!(
                        ms >= last,
                        "with_stamp={with_stamp}: moved backward at {t}: {ms} < {last}"
                    );
                    last = ms;
                    match c.rate_state(t) {
                        ClockRateState::Holding => saw_holding = true,
                        ClockRateState::Slowed => saw_slowed = true,
                        ClockRateState::Nominal => {}
                    }
                    let est_tick = c.tick(t);
                    max_lead_ticks = max_lead_ticks.max(est_tick.saturating_sub(srv_tick));
                }
                now += 250;
                srv_tick += 4;
            }
            assert!(
                saw_holding,
                "with_stamp={with_stamp}: must hold at 0x while ahead of slow server"
            );
            assert!(
                saw_slowed,
                "with_stamp={with_stamp}: must advance at slowed rate once server catches up"
            );
            assert!(
                c.observed_rate() < 0.45,
                "with_stamp={with_stamp}: tracked slowed rate, got {}",
                c.observed_rate()
            );
            assert!(
                max_lead_ticks <= 28,
                "with_stamp={with_stamp}: lead stayed bounded, got {max_lead_ticks}"
            );
            assert_eq!(c.steps_back(), 0, "with_stamp={with_stamp}: never stepped back");

            // Recover to 60 Hz for 4 s (15 ticks per 250 ms).
            for _ in 0..16 {
                let stamp = with_stamp.then_some(now as u32);
                c.on_sync_with_stamp(srv_tick, now, 20.0, 16, stamp);
                for dt in 0..250u64 {
                    let t = now + dt;
                    let ms = c.server_ms(t).expect("anchored");
                    assert!(
                        ms >= last,
                        "with_stamp={with_stamp}: backward on recovery at {t}: {ms} < {last}"
                    );
                    last = ms;
                }
                now += 250;
                srv_tick += 15;
            }
            assert_eq!(
                c.rate_state(now),
                ClockRateState::Nominal,
                "with_stamp={with_stamp}: recovered to nominal"
            );
            assert!(
                (c.observed_rate() - 1.0).abs() < 1e-6,
                "with_stamp={with_stamp}: rate back to 1.0, got {}",
                c.observed_rate()
            );
            assert!(
                c.tick(now).abs_diff(srv_tick) <= 2,
                "with_stamp={with_stamp}: back on server tick: {} vs {srv_tick}",
                c.tick(now)
            );
        }
    }

    /// ADR-16869: a server that stops advancing ticks completely (0 Hz) while still sending syncs
    /// holds monotonically at 0x with observed rate 0.0, then recovers smoothly when ticks resume.
    #[test]
    fn clock_filter_holds_at_zero_hz_without_stepping_back() {
        let mut c = ClockFilter::new(60);
        let mut now = 0u64;
        for i in 0..12u64 {
            now = i * 250;
            c.on_sync_with_stamp(i * 15, now, 10.0, 16, Some(now as u32));
        }
        let frozen_tick = 11 * 15;
        let mut last = c.server_ms(now).expect("anchored");
        for _ in 0..20 {
            now += 250;
            c.on_sync_with_stamp(frozen_tick, now, 10.0, 16, Some(now as u32));
            let ms = c.server_ms(now).expect("anchored");
            assert!(ms >= last, "never backward: {ms} < {last}");
            last = ms;
        }
        assert_eq!(c.rate_state(now), ClockRateState::Holding);
        assert_eq!(c.observed_rate(), 0.0);
        assert_eq!(c.steps_back(), 0);
        let held_lead = c.tick(now).saturating_sub(frozen_tick);
        assert!(
            held_lead <= 20,
            "0 Hz hold capped lead instead of running 300 ticks ahead: {held_lead}"
        );
        // Reanchor resets cleanly to nominal.
        c.reanchor(frozen_tick + 1, now + 10);
        assert_eq!(c.rate_state(now + 10), ClockRateState::Nominal);
        assert_eq!(c.observed_rate(), 1.0);
    }

    /// ADR-16869: alternating jitter and a sudden downstream bufferbloat jump on a healthy 60 Hz
    /// server must not engage rate slowdown.
    #[test]
    fn clock_filter_ignores_jitter_and_bufferbloat_for_rate_tracking() {
        let mut c = ClockFilter::new(60);
        for i in 0..24u64 {
            let sent = i * 250;
            let delay = if i.is_multiple_of(2) { 20 } else { 220 };
            let arrival = sent + delay;
            c.on_sync_with_stamp(i * 15, arrival, 20.0, 16, Some(sent as u32));
            assert_eq!(c.rate_state(arrival), ClockRateState::Nominal);
            assert_eq!(c.observed_rate(), 1.0);
        }
        // Sudden +1000 ms downstream queue onset while server keeps ticking at 60 Hz.
        for i in 24..40u64 {
            let sent = i * 250;
            let arrival = sent + 1_020;
            c.on_sync_with_stamp(i * 15, arrival, 520.0, 16, Some(sent as u32));
            assert_eq!(c.rate_state(arrival), ClockRateState::Nominal);
            assert_eq!(c.observed_rate(), 1.0);
        }
    }

    /// ADR-16869: during a slow-rate spell where `estimate - local` drops far behind wall time,
    /// `LeadController` compares lead changes rather than wall-clock offsets so `lead` stays
    /// stable instead of spiking to the server input buffer cap.
    #[test]
    fn lead_controller_does_not_spike_when_server_rate_slows() {
        let mut l = LeadController::default();
        // Pre-stall stamps at lead 4, offset +4.0 in rate_epoch 0.
        for t in 300..310 {
            l.note_stamp_with_lead(t, 4.0, 4.0, 0);
        }
        // 2 s into a slow host stall (rate_epoch 1, slowed = true): local clock ran 90 ticks
        // ahead of `estimate`, so `estimate + lead - local = -86`, while the server actually
        // received tick 305 with a healthy margin of +4.
        let record = LinkFeedback {
            margin_p5_tick: Some(305),
            ..fb(4, 309, 0)
        };
        l.on_feedback_with_rate(
            &record,
            |lead| f64::from(lead) - 90.0,
            LeadFeedbackArgs {
                now_ms: 2_000,
                fallback: 4,
                window_ticks: 120,
                max_lead: 62,
                regime: RateRegime {
                    slowed: true,
                    epoch: 1,
                },
            },
        );
        assert_eq!(l.lead(), Some(4), "lead must not spike when wall time diverges");
    }
}
