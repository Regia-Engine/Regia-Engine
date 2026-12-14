// SPDX-License-Identifier: MPL-2.0
//! The `--start-stop-cycles` phase of `android-lifecycle` (M18 50-cycle row, ADR-11363).
//!
//! One cycle is a start, a pause, a resume and a stop of the app's process:
//!
//! 1. **start**: no process of the app runs; `am start -W` launches it cold; the engine logs
//!    `regia lifecycle: Started`, `Resumed` and the first frame, and a new pid exists;
//! 2. **pause**: HOME (or screen off) logs `Suspended`, same pid;
//! 3. **resume**: `am start` (or screen on) logs `Resumed` and the first frame, same pid;
//! 4. **stop**: BACK finishes the activity and the engine ends its process (ADR-013), or
//!    `am force-stop` kills it; the step is done when the pid is gone.
//!
//! The phase counts cycles and crashes. A crash, a missing marker or a stuck process ends that
//! cycle only: the driver clears what is left of the app and the next cycle starts a fresh
//! process, so one bad cycle cannot hide the rest of the run. The verdict needs every requested
//! cycle complete and a crash count of zero.
//!
//! The loop ([`run_phase`]) talks to the phone only through [`CycleDevice`], so the counting and
//! the step rules are unit-tested on scripted logcat text; `android_lifecycle.rs` implements the
//! trait over adb.

use std::collections::HashSet;

use serde::Serialize;

use super::logic::{
    MARK_FIRST_FRAME, MARK_RESUMED, MARK_STARTED, MARK_SUSPENDED, MARK_WILL_TERMINATE, parse_log_line,
};

/// One step of a start/stop cycle, in cycle order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Step {
    /// Cold launch of a new process.
    Start,
    /// Send the app to the background.
    Pause,
    /// Bring it back.
    Resume,
    /// End the process.
    Stop,
}

impl Step {
    /// The four steps of one cycle, in order.
    pub const ALL: [Step; 4] = [Step::Start, Step::Pause, Step::Resume, Step::Stop];

    /// Lowercase name used in messages and the JSON report.
    pub fn name(self) -> &'static str {
        match self {
            Step::Start => "start",
            Step::Pause => "pause",
            Step::Resume => "resume",
            Step::Stop => "stop",
        }
    }
}

/// How the stop step ends the process.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum StopWith {
    /// `KEYCODE_BACK`: the activity finishes and the engine ends its own process (ADR-013), the
    /// way a player leaves the game.
    Back,
    /// `am force-stop`: the system kills the process (a swipe from recents on some launchers).
    ForceStop,
}

/// A crash signal line attributed to the app, together with the crashed app pid when known.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CrashLine {
    /// Raw logcat line.
    pub line: String,
    /// The app pid that crashed (from the line's writer pid or a tombstone's `pid: N` header),
    /// when known.
    pub pid: Option<u32>,
}

/// What one step saw: the lifecycle lines in logcat, the app's pid around the step, and any
/// crash signal attributed to the app.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StepWatch {
    /// The app's pid before the step's action (`None`: not running).
    pub pid_before: Option<u32>,
    /// The app's pid after the step settled or timed out.
    pub pid_after: Option<u32>,
    /// Pids already recorded on earlier cycles: crash lines attributed to one of these go to
    /// `late_crash_lines` rather than failing the current cycle (ADR-12156).
    pub prior_pids: HashSet<u32>,
    /// `regia lifecycle: Started` arrived.
    pub started: bool,
    /// The pid that logged `regia lifecycle: Started`, when the logcat format carried one.
    pub started_pid: Option<u32>,
    /// `regia lifecycle: Resumed` arrived.
    pub resumed: bool,
    /// The first frame after a resume arrived.
    pub first_frame: bool,
    /// `regia lifecycle: Suspended` arrived.
    pub suspended: bool,
    /// `regia lifecycle: WillTerminate` arrived (the engine exited its event loop).
    pub will_terminate: bool,
    /// The app's process is gone (the stop step polls for it).
    pub gone: bool,
    /// Crash signal lines attributed to the current cycle's app process.
    pub crash_lines: Vec<String>,
    /// The first crashed app pid seen on `crash_lines`, when known.
    pub crash_pid: Option<u32>,
    /// Crash signal lines attributed to an earlier cycle's pid (`prior_pids`) that arrived
    /// during this step (for example, a slow tombstone written while `am start -W` blocked).
    pub late_crash_lines: Vec<CrashLine>,
}

impl StepWatch {
    /// Records one logcat line; `app_crash` says whether the crash tracker attributed a crash
    /// signal in it to the app, and `crash_pid` is the crashed app pid when known.
    ///
    /// Crash lines whose `crash_pid` belongs to an earlier cycle (`prior_pids`) go to
    /// `late_crash_lines` instead of `crash_lines`, so a delayed tombstone from a previous cycle
    /// cannot abort or double-count the current cycle.
    pub fn feed(&mut self, line: &str, app_crash: bool, crash_pid: Option<u32>) {
        if app_crash {
            if let Some(pid) = crash_pid.filter(|p| self.prior_pids.contains(p)) {
                self.late_crash_lines.push(CrashLine {
                    line: line.to_owned(),
                    pid: Some(pid),
                });
            } else {
                self.crash_lines.push(line.to_owned());
                if self.crash_pid.is_none() {
                    self.crash_pid = crash_pid;
                }
            }
        }
        let line_pid = parse_log_line(line).pid;
        if line_pid.is_some_and(|p| self.prior_pids.contains(&p)) {
            return;
        }
        // `Started` and `WillTerminate` are not run markers of the home/resume phase
        // (`logic::marker`), so this phase reads all five lifecycle lines itself.
        if line.contains(MARK_STARTED) {
            self.started = true;
            if self.started_pid.is_none() {
                self.started_pid = line_pid;
            }
        }
        if line.contains(MARK_RESUMED) {
            self.resumed = true;
        }
        if line.contains(MARK_FIRST_FRAME) {
            self.first_frame = true;
        }
        if line.contains(MARK_SUSPENDED) {
            self.suspended = true;
        }
        if line.contains(MARK_WILL_TERMINATE) {
            self.will_terminate = true;
        }
    }

    /// Whether `step` has seen everything it waits for (or a crash, which ends the wait early).
    pub fn settled(&self, step: Step) -> bool {
        if !self.crash_lines.is_empty() {
            return true;
        }
        match step {
            Step::Start => self.started && self.resumed && self.first_frame,
            Step::Pause => self.suspended,
            Step::Resume => self.resumed && self.first_frame,
            Step::Stop => self.gone,
        }
    }
}

/// Whether `step` succeeded, from what it saw; the error is the reason shown in the report.
pub fn step_outcome(step: Step, watch: &StepWatch) -> Result<(), String> {
    let name = step.name();
    if let Some(line) = watch.crash_lines.first() {
        return Err(format!("{name}: crash signal from the app: {line}"));
    }
    let missing = |what: &str| Err(format!("{name}: timed out waiting for `{what}`"));
    match step {
        Step::Start => {
            if let Some(pid) = watch.pid_before {
                return Err(format!(
                    "{name}: a process of the app (pid {pid}) was already running"
                ));
            }
            if !watch.started {
                return missing(MARK_STARTED);
            }
            if !watch.resumed {
                return missing(MARK_RESUMED);
            }
            if !watch.first_frame {
                return missing(MARK_FIRST_FRAME);
            }
            if watch.pid_after.is_none() {
                return Err(format!("{name}: the app is not running after its first frame"));
            }
        }
        Step::Pause | Step::Resume => {
            if step == Step::Pause && !watch.suspended {
                return missing(MARK_SUSPENDED);
            }
            if step == Step::Resume && !watch.resumed {
                return missing(MARK_RESUMED);
            }
            if step == Step::Resume && !watch.first_frame {
                return missing(MARK_FIRST_FRAME);
            }
            if watch.pid_after != watch.pid_before || watch.pid_after.is_none() {
                return Err(format!(
                    "{name}: the app's pid changed ({:?} -> {:?})",
                    watch.pid_before, watch.pid_after
                ));
            }
        }
        Step::Stop => {
            if !watch.gone {
                return Err(format!(
                    "{name}: the app's process (pid {:?}) was still running at the deadline",
                    watch.pid_after.or(watch.pid_before)
                ));
            }
        }
    }
    Ok(())
}

/// One cycle's result, as written to the JSON report.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct CycleRecord {
    /// 1-based cycle number.
    pub cycle: u32,
    /// The steps that succeeded, in order.
    pub steps_done: Vec<Step>,
    /// The pid the cycle's start created.
    pub pid: Option<u32>,
    /// Milliseconds from the start step's action to the first frame (a cold start).
    pub start_ms: Option<u64>,
    /// Milliseconds from the resume step's action to the first frame.
    pub resume_ms: Option<u64>,
    /// Milliseconds from the stop step's action until the process was gone.
    pub stop_ms: Option<u64>,
    /// The stop logged `regia lifecycle: WillTerminate` (the engine left its event loop) before
    /// the process ended.
    pub graceful_stop: bool,
    /// Crash signal lines attributed to the app during the cycle or its clean-up.
    pub crash_lines: Vec<String>,
    /// Why the cycle did not complete.
    pub failure: Option<String>,
}

impl CycleRecord {
    /// All four steps succeeded and no crash signal was seen.
    pub fn complete(&self) -> bool {
        self.steps_done == Step::ALL && self.crash_lines.is_empty() && self.failure.is_none()
    }

    /// The cycle saw at least one crash signal from the app (counted once per cycle: the cycle
    /// ends at the first one).
    pub fn crashed(&self) -> bool {
        !self.crash_lines.is_empty()
    }
}

/// The phase's counters and per-cycle records, as written to the JSON report.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct CycleCounter {
    /// Cycles requested.
    pub requested: u32,
    /// How each stop step ended the process.
    pub stop_with: Option<StopWith>,
    /// Cycles with all four steps done and no crash.
    pub completed: u32,
    /// Cycles that saw a crash signal from the app.
    pub crashes: u32,
    /// Cycles whose stop logged `WillTerminate` before the process ended.
    pub graceful_stops: u32,
    /// Every cycle run, in order.
    pub cycles: Vec<CycleRecord>,
}

impl CycleCounter {
    /// An empty counter for `requested` cycles.
    pub fn new(requested: u32, stop_with: StopWith) -> Self {
        Self {
            requested,
            stop_with: Some(stop_with),
            ..Self::default()
        }
    }

    /// Adds one cycle and updates the counters.
    pub fn record(&mut self, cycle: CycleRecord) {
        self.cycles.push(cycle);
        self.recount();
    }

    /// Attributes crash lines that were read only after an earlier cycle ended (a tombstone is
    /// written after the process is gone, or arrives while the next cycle's `am start -W` blocks)
    /// to the earlier cycle that owned their pid — falling back to the last recorded cycle when
    /// no pid matches — and updates the counters. With no cycle recorded yet the lines are
    /// returned for the first cycle to take.
    pub fn add_late_crash_lines(&mut self, lines: Vec<CrashLine>) -> Vec<String> {
        if lines.is_empty() {
            return Vec::new();
        }
        if self.cycles.is_empty() {
            return lines.into_iter().map(|c| c.line).collect();
        }
        for hit in lines {
            let idx = hit
                .pid
                .and_then(|pid| self.cycles.iter().rposition(|c| c.pid == Some(pid)))
                .unwrap_or(self.cycles.len() - 1);
            let cycle = &mut self.cycles[idx];
            cycle.crash_lines.push(hit.line);
            cycle
                .failure
                .get_or_insert_with(|| "crash signal from the app after the cycle ended".to_owned());
        }
        self.recount();
        Vec::new()
    }

    fn recount(&mut self) {
        let count = |f: &dyn Fn(&CycleRecord) -> bool| self.cycles.iter().filter(|c| f(c)).count() as u32;
        self.completed = count(&CycleRecord::complete);
        self.crashes = count(&CycleRecord::crashed);
        self.graceful_stops = count(&|c| c.graceful_stop && c.steps_done.contains(&Step::Stop));
    }

    /// The verdict's reasons; empty when every requested cycle completed with zero crashes.
    pub fn failures(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.crashes > 0 {
            let which: Vec<String> = self
                .cycles
                .iter()
                .filter(|c| c.crashed())
                .map(|c| c.cycle.to_string())
                .collect();
            out.push(format!(
                "start/stop crash counter {} (cycles {})",
                self.crashes,
                which.join(", ")
            ));
        }
        if self.completed < self.requested {
            let first = self
                .cycles
                .iter()
                .find_map(|c| {
                    c.failure
                        .as_deref()
                        .map(|f| format!("; first failure: cycle {}: {f}", c.cycle))
                })
                .unwrap_or_default();
            out.push(format!(
                "{}/{} start/stop cycles completed{first}",
                self.completed, self.requested
            ));
        }
        out
    }

    /// Lines for the run summary.
    pub fn summary(&self) -> Vec<String> {
        let stats = |values: Vec<u64>| -> String {
            let mut v = values;
            v.sort_unstable();
            match (v.first(), super::logic::median(&v), v.last()) {
                (Some(min), Some(med), Some(max)) => format!("min {min} ms, median {med} ms, max {max} ms"),
                _ => "n/a".to_owned(),
            }
        };
        let starts = stats(self.cycles.iter().filter_map(|c| c.start_ms).collect());
        let resumes = stats(self.cycles.iter().filter_map(|c| c.resume_ms).collect());
        let stops = stats(self.cycles.iter().filter_map(|c| c.stop_ms).collect());
        let stop_with = match self.stop_with {
            Some(StopWith::Back) => "back",
            Some(StopWith::ForceStop) => "force-stop",
            None => "n/a",
        };
        vec![
            format!(
                "  start/stop   {}/{} cycles complete, crash counter {}, stop with {stop_with} \
                 ({} graceful: WillTerminate logged)",
                self.completed, self.requested, self.crashes, self.graceful_stops
            ),
            format!("    cold start to first frame: {starts}"),
            format!("    resume to first frame:     {resumes}"),
            format!("    stop to process gone:      {stops}"),
        ]
    }
}

/// The phone side of the phase. `android_lifecycle.rs` implements it over adb and logcat; the
/// tests implement it with scripted logcat text.
pub trait CycleDevice {
    /// The app's pid, `None` when no process of it runs.
    fn pid(&mut self) -> Result<Option<u32>, String>;
    /// Tells the crash tracker that `pid` is the app (so its tombstone lines count).
    fn track_pid(&mut self, pid: u32);
    /// Reads the logcat lines that arrived before the step, returning those with a crash signal
    /// from the app paired with the crashed app pid when known.
    fn drain(&mut self) -> Result<Vec<CrashLine>, String>;
    /// Sends the step's action (`am start`, a key event, `am force-stop`).
    fn act(&mut self, step: Step) -> Result<(), String>;
    /// Feeds logcat lines into `watch` until [`StepWatch::settled`] or the step's deadline. The
    /// stop step also polls the pid and sets `watch.gone`.
    fn watch(&mut self, step: Step, watch: &mut StepWatch) -> Result<(), String>;
    /// Ends whatever is left of the app after a failed cycle (and before the first), returning
    /// crash signal lines from the app that arrived meanwhile paired with the crashed app pid
    /// when known.
    fn clear(&mut self) -> Result<Vec<CrashLine>, String>;
    /// A monotonic clock in milliseconds, for the per-step times in the report (measurements,
    /// never part of the verdict).
    fn now_ms(&mut self) -> u64;
}

/// Splits `crashes` into lines whose crashed app pid belongs to an earlier cycle (`prior_pids`)
/// and lines that belong to the current cycle, returning the first crashed pid of the current
/// cycle when known.
fn split_by_prior(
    crashes: Vec<CrashLine>,
    prior_pids: &HashSet<u32>,
    current: &mut Vec<String>,
    late: &mut Vec<CrashLine>,
) -> Option<u32> {
    let mut first_current_pid = None;
    for hit in crashes {
        if hit.pid.is_some_and(|p| prior_pids.contains(&p)) {
            late.push(hit);
        } else {
            if first_current_pid.is_none() {
                first_current_pid = hit.pid;
            }
            current.push(hit.line);
        }
    }
    first_current_pid
}

/// Runs one cycle. Never fails: a device error ends the cycle with that error as its failure.
///
/// Also returns the crash lines read just before the cycle's start and any crash lines attributed
/// to an earlier cycle's pid (`prior_pids`) that arrived during this cycle: they belong to their
/// earlier cycle ([`CycleCounter::add_late_crash_lines`]).
pub fn run_cycle(
    dev: &mut impl CycleDevice,
    cycle: u32,
    prior_pids: &HashSet<u32>,
) -> (CycleRecord, Vec<CrashLine>) {
    let mut rec = CycleRecord {
        cycle,
        ..CycleRecord::default()
    };
    let mut late = Vec::new();
    for step in Step::ALL {
        match run_step(dev, step, prior_pids, &mut rec, &mut late) {
            Ok(()) => rec.steps_done.push(step),
            Err(reason) => {
                rec.failure = Some(reason);
                break;
            }
        }
    }
    if let Some(failure) = rec.failure.take() {
        rec.failure = Some(match dev.clear() {
            Ok(lines) => {
                let crashed_pid = split_by_prior(lines, prior_pids, &mut rec.crash_lines, &mut late);
                if rec.pid.is_none() {
                    rec.pid = crashed_pid;
                }
                failure
            }
            Err(err) => format!("{failure}; clean-up failed: {err}"),
        });
    }
    (rec, late)
}

/// One step of `rec`'s cycle: act, watch, judge, and fill in the step's fields of `rec`. Crash
/// lines read before the start step, or attributed to a pid in `prior_pids`, go to `late`.
fn run_step(
    dev: &mut impl CycleDevice,
    step: Step,
    prior_pids: &HashSet<u32>,
    rec: &mut CycleRecord,
    late: &mut Vec<CrashLine>,
) -> Result<(), String> {
    let name = step.name();
    let drained = dev.drain()?;
    if step == Step::Start {
        late.extend(drained);
    } else {
        let _ = split_by_prior(drained, prior_pids, &mut rec.crash_lines, late);
    }
    if let Some(line) = rec.crash_lines.first() {
        return Err(format!("{name}: crash signal from the app: {line}"));
    }
    let mut watch = StepWatch {
        pid_before: dev.pid()?,
        prior_pids: prior_pids.clone(),
        ..StepWatch::default()
    };
    if step == Step::Start
        && let Some(p) = watch.pid_before
    {
        return Err(format!(
            "{name}: a process of the app (pid {p}) was already running"
        ));
    }
    let t0 = dev.now_ms();
    dev.act(step)?;
    // Track the newly launched pid as soon as `am start -W` returns, before `watch` reads
    // logcat, so cold-start `Fatal signal` / `FATAL EXCEPTION` lines without the full package
    // name are classified as `Crash::App` (ADR-12156).
    if step == Step::Start
        && let Some(p) = dev.pid()?
    {
        rec.pid = Some(p);
        dev.track_pid(p);
    }
    let watched = dev.watch(step, &mut watch);
    let ms = dev.now_ms().saturating_sub(t0);
    late.append(&mut watch.late_crash_lines);
    rec.crash_lines.extend(watch.crash_lines.iter().cloned());
    if step == Step::Start && rec.pid.is_none() {
        rec.pid = watch
            .started_pid
            .or(watch.crash_pid)
            .filter(|p| !prior_pids.contains(p));
    }
    watched?;
    if !(step == Step::Stop && watch.gone) {
        watch.pid_after = dev.pid()?;
    }
    if step == Step::Start
        && let Some(p) = watch.pid_after
    {
        rec.pid = Some(p);
        dev.track_pid(p);
    }
    step_outcome(step, &watch)?;
    match step {
        Step::Start => {
            rec.pid = watch.pid_after;
            rec.start_ms = Some(ms);
        }
        Step::Pause => {}
        Step::Resume => rec.resume_ms = Some(ms),
        Step::Stop => {
            rec.stop_ms = Some(ms);
            rec.graceful_stop = watch.will_terminate;
        }
    }
    Ok(())
}

/// Runs `count` cycles after clearing the app, counting completed cycles and crashes.
///
/// `progress` is called after every cycle (the CLI prints a line). An error from the first
/// clean-up is returned as is: without it, no cycle can start cold.
pub fn run_phase(
    dev: &mut impl CycleDevice,
    count: u32,
    stop_with: StopWith,
    mut progress: impl FnMut(&CycleRecord),
) -> Result<CycleCounter, String> {
    let mut counter = CycleCounter::new(count, stop_with);
    let mut prior_pids = HashSet::new();
    // A crash while the earlier phases' process is cleared belongs to the run too: the first
    // cycle takes it.
    let mut early: Vec<String> = dev.clear()?.into_iter().map(|c| c.line).collect();
    for n in 1..=count {
        let (mut rec, late) = run_cycle(dev, n, &prior_pids);
        early.extend(counter.add_late_crash_lines(late));
        if !early.is_empty() {
            rec.crash_lines.splice(0..0, early.drain(..));
            rec.failure
                .get_or_insert_with(|| "crash signal before the first cycle".to_owned());
        }
        if let Some(pid) = rec.pid {
            prior_pids.insert(pid);
        }
        progress(&rec);
        counter.record(rec);
    }
    // Stragglers of the last cycle (a tombstone written after its 1 s grace).
    let tail = dev.drain()?;
    counter.add_late_crash_lines(tail);
    Ok(counter)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;
    use crate::android_lifecycle::logic::{Crash, CrashTracker, Report};

    const PACKAGE: &str = "com.regiaengine.samples.arena";

    /// What the scripted phone does in one cycle.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Script {
        /// Every step logs its lines and the stop ends the process.
        Clean,
        /// The process dies with a native crash (tombstone) during the resume.
        CrashOnResume,
        /// A Rust panic kills the process as it starts, before its pid was read.
        CrashOnStart,
        /// BACK is ignored: the process keeps running.
        StuckOnStop,
        /// The stop ends the process without `WillTerminate` (a force-stop).
        SilentStop,
        /// A native crash on resume whose tombstone lands only after the clean-up (the next cycle
        /// reads it).
        CrashOnResumeLateTombstone,
        /// A native crash on resume whose tombstone arrives while the next cycle's `am start -W`
        /// is blocked inside `act(Step::Start)`.
        CrashOnResumeTombstoneDuringNextStart,
        /// A native crash on resume whose `crash_dump64` (`F DEBUG`, separate writer pid)
        /// tombstone arrives while the next cycle's `am start -W` is blocked.
        CrashOnResumeDebuggerdTombstoneDuringNextStart,
        /// A cold start that emits a `Fatal signal` line with a truncated process name (no package
        /// name, no `RustPanic` tag) while the process is still alive when `am start -W` returns.
        CrashOnStartFatalSignal,
        /// A cold start that logs `Started`, emits the same `Fatal signal` line with no package
        /// name, and exits before `am start -W` returns.
        CrashOnStartFatalSignalExited,
    }

    /// A phone that answers each step with threadtime logcat lines from `scripts`, one per cycle.
    struct FakePhone {
        scripts: VecDeque<Script>,
        script: Script,
        tracker: CrashTracker,
        running: Option<u32>,
        next_pid: u32,
        pending: VecDeque<String>,
        /// Lines released only after the next clean-up (a slow tombstone).
        delayed: Vec<String>,
        /// Lines released during the next cycle's `act(Step::Start)` (while `am start -W` blocks).
        delayed_during_start_act: Vec<String>,
        clock: u64,
        actions: Vec<(Step, Option<u32>)>,
        clears: u32,
    }

    impl FakePhone {
        fn new(scripts: impl IntoIterator<Item = Script>) -> Self {
            Self {
                scripts: scripts.into_iter().collect(),
                script: Script::Clean,
                tracker: CrashTracker::new(PACKAGE),
                // The earlier phases leave the app running.
                running: Some(4000),
                next_pid: 5000,
                pending: VecDeque::new(),
                delayed: Vec::new(),
                delayed_during_start_act: Vec::new(),
                clock: 0,
                actions: Vec::new(),
                clears: 0,
            }
        }

        fn log(&mut self, pid: u32, priority: char, tag: &str, message: &str) {
            self.pending.push_back(format!(
                "11-27 20:00:00.000  {pid:>5}  {pid:>5} {priority} {tag:<8}: {message}"
            ));
        }

        fn crash_native(&mut self, pid: u32) {
            self.log(
                pid,
                'F',
                "libc",
                &format!("Fatal signal 11 (SIGSEGV), code 1, in tid {pid} (main)"),
            );
            self.log(
                pid,
                'F',
                "DEBUG",
                &format!("pid: {pid}, tid: {pid}, name: main  >>> {PACKAGE} <<<"),
            );
            self.log(pid, 'F', "DEBUG", "backtrace:");
            self.running = None;
        }
    }

    impl CycleDevice for FakePhone {
        fn pid(&mut self) -> Result<Option<u32>, String> {
            Ok(self.running)
        }

        fn track_pid(&mut self, pid: u32) {
            self.tracker.add_app_pid(pid);
        }

        fn drain(&mut self) -> Result<Vec<CrashLine>, String> {
            let mut crashes = Vec::new();
            while let Some(line) = self.pending.pop_front() {
                if let Some((Crash::App, pid)) = self.tracker.check_with_pid(&line) {
                    crashes.push(CrashLine { line, pid });
                }
            }
            Ok(crashes)
        }

        fn act(&mut self, step: Step) -> Result<(), String> {
            self.clock += 100;
            self.actions.push((step, self.running));
            if step == Step::Start {
                self.script = self.scripts.pop_front().unwrap_or(Script::Clean);
                self.pending.extend(self.delayed_during_start_act.drain(..));
            }
            match (step, self.script) {
                (Step::Start, Script::CrashOnStart) => {
                    let pid = self.next_pid;
                    self.next_pid += 1;
                    self.log(pid, 'I', "regia", "regia lifecycle: Started");
                    self.log(pid, 'E', "RustPanic", "panicked at src/lib.rs:12:5: boot failed");
                }
                (Step::Start, Script::CrashOnStartFatalSignal) => {
                    let pid = self.next_pid;
                    self.next_pid += 1;
                    let tid = pid + 28;
                    self.running = Some(pid);
                    self.pending.push_back(format!(
                        "10-04 12:00:00.000  {pid:>5}  {tid:>5} F libc    : Fatal signal 11 (SIGSEGV), code 1, fault addr 0x0 in tid {tid} (GameThread), pid {pid} (o.hello_window)"
                    ));
                    self.log(pid, 'I', "regia", "regia lifecycle: Started");
                    self.log(pid, 'I', "regia", "regia lifecycle: Resumed");
                    self.log(pid, 'I', "regia", MARK_FIRST_FRAME);
                }
                (Step::Start, Script::CrashOnStartFatalSignalExited) => {
                    let pid = self.next_pid;
                    self.next_pid += 1;
                    let tid = pid + 28;
                    self.log(pid, 'I', "regia", "regia lifecycle: Started");
                    self.pending.push_back(format!(
                        "10-04 12:00:00.000  {pid:>5}  {tid:>5} F libc    : Fatal signal 11 (SIGSEGV), code 1, fault addr 0x0 in tid {tid} (GameThread), pid {pid} (o.hello_window)"
                    ));
                }
                (Step::Start, _) => {
                    let pid = self.next_pid;
                    self.next_pid += 1;
                    self.running = Some(pid);
                    self.log(pid, 'I', "regia", "regia lifecycle: Started");
                    self.log(pid, 'I', "regia", "regia lifecycle: Resumed");
                    self.log(pid, 'I', "regia", MARK_FIRST_FRAME);
                }
                (Step::Pause, _) => {
                    let pid = self.running.unwrap_or_default();
                    self.log(pid, 'I', "regia", "regia lifecycle: Suspended");
                }
                (Step::Resume, Script::CrashOnResume) => {
                    let pid = self.running.unwrap_or_default();
                    self.crash_native(pid);
                }
                (Step::Resume, Script::CrashOnResumeLateTombstone) => {
                    let pid = self.running.unwrap_or_default();
                    self.crash_native(pid);
                    // Only the `Fatal signal` line is there in time; the tombstone comes later.
                    self.delayed.extend(self.pending.drain(1..));
                }
                (Step::Resume, Script::CrashOnResumeTombstoneDuringNextStart) => {
                    let pid = self.running.unwrap_or_default();
                    self.crash_native(pid);
                    // The tombstone arrives only while the next cycle's `am start -W` blocks.
                    self.delayed_during_start_act.extend(self.pending.drain(1..));
                }
                (Step::Resume, Script::CrashOnResumeDebuggerdTombstoneDuringNextStart) => {
                    let pid = self.running.unwrap_or_default();
                    self.log(
                        pid,
                        'F',
                        "libc",
                        &format!("Fatal signal 11 (SIGSEGV), code 1, in tid {pid} (main)"),
                    );
                    self.running = None;
                    let dump_pid = 8100_u32;
                    for message in [
                        "*** *** *** *** *** *** *** *** *** *** *** *** *** *** *** ***".to_owned(),
                        format!("Cmdline: {PACKAGE}"),
                        format!("pid: {pid}, tid: {pid}, name: GameThread  >>> {PACKAGE} <<<"),
                        format!(
                            "      #00 pc 0000000000012345  /data/app/~~x/{PACKAGE}-y/lib/arm64/libmain.so"
                        ),
                        "      #01 pc 0000000000012399".to_owned(),
                    ] {
                        self.delayed_during_start_act.push(format!(
                            "11-27 20:00:01.000  {dump_pid:>5}  {dump_pid:>5} F DEBUG   : {message}"
                        ));
                    }
                }
                (Step::Resume, _) => {
                    let pid = self.running.unwrap_or_default();
                    self.log(pid, 'I', "regia", "regia lifecycle: Resumed");
                    self.log(pid, 'I', "regia", MARK_FIRST_FRAME);
                }
                (Step::Stop, Script::StuckOnStop) => {}
                (Step::Stop, Script::SilentStop) => self.running = None,
                (Step::Stop, _) => {
                    let pid = self.running.unwrap_or_default();
                    self.log(pid, 'I', "regia", "regia lifecycle: Suspended");
                    self.log(pid, 'I', "regia", "regia lifecycle: WillTerminate");
                    self.log(pid, 'I', "regia", "game exited (Success); ending the process");
                    self.running = None;
                }
            }
            Ok(())
        }

        fn watch(&mut self, step: Step, watch: &mut StepWatch) -> Result<(), String> {
            while let Some(line) = self.pending.pop_front() {
                let (crash, pid) = match self.tracker.check_with_pid(&line) {
                    Some((Crash::App, pid)) => (true, pid),
                    _ => (false, None),
                };
                watch.feed(&line, crash, pid);
                if watch.settled(step) && step != Step::Stop {
                    break;
                }
            }
            if step == Step::Stop {
                watch.gone = self.running.is_none();
            }
            self.clock += 900;
            Ok(())
        }

        fn clear(&mut self) -> Result<Vec<CrashLine>, String> {
            self.clears += 1;
            self.running = None;
            let crashes = self.drain();
            self.pending.extend(self.delayed.drain(..));
            crashes
        }

        fn now_ms(&mut self) -> u64 {
            self.clock
        }
    }

    /// Runs the phase on `phone` the way `android-lifecycle --start-stop-cycles` does and folds the
    /// counter into a report verdict (the PSS pair is filled in: this test is about the counter).
    fn verdict(phone: &mut FakePhone, cycles: u32) -> (CycleCounter, Report) {
        let mut printed = 0;
        let counter = run_phase(phone, cycles, StopWith::Back, |_| printed += 1).expect("first clear");
        assert_eq!(printed, cycles, "progress runs once per cycle");
        let mut report = Report {
            baseline_pss_kb: Some(100),
            final_pss_kb: Some(100),
            leak_tolerance: 0.05,
            start_stop: Some(counter.clone()),
            ..Report::default()
        };
        report.evaluate();
        (counter, report)
    }

    /// The M18 acceptance row: 50 start/pause/resume/stop cycles, each on a fresh process, with a
    /// crash counter of zero, pass the run.
    #[test]
    fn lifecycle_50_cycles_crash_counter_zero() {
        let mut phone = FakePhone::new([Script::Clean; 50]);
        let (counter, report) = verdict(&mut phone, 50);
        assert_eq!(counter.requested, 50);
        assert_eq!(
            counter.completed,
            50,
            "{:#?}",
            counter.cycles.iter().find(|c| !c.complete())
        );
        assert_eq!(counter.crashes, 0);
        assert_eq!(counter.graceful_stops, 50);
        assert_eq!(counter.cycles.len(), 50);
        assert!(counter.cycles.iter().all(|c| c.steps_done == Step::ALL));
        // Each cycle started its own process: 50 distinct pids, none of them the earlier phases'.
        let pids: std::collections::BTreeSet<u32> = counter.cycles.iter().filter_map(|c| c.pid).collect();
        assert_eq!(pids.len(), 50);
        assert!(!pids.contains(&4000));
        // Every start acted on a stopped app; pause, resume and stop on that cycle's process.
        assert_eq!(phone.actions.len(), 200);
        for (i, chunk) in phone.actions.chunks(4).enumerate() {
            let pid = counter.cycles[i].pid;
            assert_eq!(chunk[0], (Step::Start, None), "cycle {}", i + 1);
            assert_eq!(chunk[1], (Step::Pause, pid));
            assert_eq!(chunk[2], (Step::Resume, pid));
            assert_eq!(chunk[3], (Step::Stop, pid));
        }
        // Only the phase's opening clean-up: no cycle needed recovery.
        assert_eq!(phone.clears, 1);
        assert_eq!(report.verdict, "pass", "{:?}", report.failures);
        assert!(report.failures.is_empty());
        let summary = counter.summary().join("\n");
        assert!(
            summary.contains("50/50 cycles complete, crash counter 0"),
            "{summary}"
        );
    }

    /// The host report keeps the disabled phase null and uses the documented step names and
    /// counters when enabled, so an automation client can check the same contract as the CLI.
    #[test]
    fn report_json_exposes_the_cycle_contract() {
        let disabled = serde_json::to_value(Report::default()).expect("disabled report JSON");
        assert!(
            disabled
                .as_object()
                .expect("report object")
                .contains_key("start_stop")
        );
        assert!(disabled["start_stop"].is_null());

        let mut phone = FakePhone::new([Script::Clean]);
        let (_, report) = verdict(&mut phone, 1);
        let enabled = serde_json::to_value(report).expect("enabled report JSON");
        assert_eq!(enabled["verdict"], "pass");
        let phase = &enabled["start_stop"];
        assert_eq!(phase["requested"], 1);
        assert_eq!(phase["completed"], 1);
        assert_eq!(phase["crashes"], 0);
        assert_eq!(phase["graceful_stops"], 1);
        assert_eq!(phase["stop_with"], "back");
        let cycle = &phase["cycles"][0];
        assert_eq!(cycle["cycle"], 1);
        assert!(cycle["pid"].is_u64());
        assert_eq!(
            cycle["steps_done"],
            serde_json::json!(["start", "pause", "resume", "stop"])
        );
        assert!(cycle["failure"].is_null());
        assert_eq!(cycle["crash_lines"], serde_json::json!([]));
    }

    /// The counter does not stop at a crash: a native crash on resume (cycle 17) and a Rust panic
    /// on start (cycle 33) count 2, the other 48 cycles still run and complete, and the run fails.
    #[test]
    fn crashes_are_counted_and_the_remaining_cycles_still_run() {
        let mut scripts = vec![Script::Clean; 50];
        scripts[16] = Script::CrashOnResume;
        scripts[32] = Script::CrashOnStart;
        let mut phone = FakePhone::new(scripts);
        let (counter, report) = verdict(&mut phone, 50);
        assert_eq!(counter.crashes, 2);
        assert_eq!(counter.completed, 48);
        assert_eq!(counter.cycles.len(), 50);
        let c17 = &counter.cycles[16];
        assert_eq!(c17.steps_done, [Step::Start, Step::Pause]);
        assert!(
            c17.failure
                .as_deref()
                .is_some_and(|f| f.starts_with("resume: crash signal")),
            "{c17:?}"
        );
        assert!(c17.crash_lines.iter().any(|l| l.contains("Fatal signal 11")));
        let c33 = &counter.cycles[32];
        assert!(c33.steps_done.is_empty());
        assert!(c33.crash_lines.iter().any(|l| l.contains("RustPanic")), "{c33:?}");
        assert!(
            counter.cycles[33].complete(),
            "the cycle after a crash starts a fresh process"
        );
        assert_eq!(report.verdict, "fail");
        assert!(
            report
                .failures
                .iter()
                .any(|f| f == "start/stop crash counter 2 (cycles 17, 33)"),
            "{:?}",
            report.failures
        );
        assert!(
            report
                .failures
                .iter()
                .any(|f| f.starts_with("48/50 start/stop cycles completed"))
        );
    }

    /// A tombstone that arrives after the crashed cycle's clean-up is counted for the crashed cycle,
    /// not as a second crash of the next one.
    #[test]
    fn a_late_tombstone_belongs_to_the_cycle_that_crashed() {
        let mut phone = FakePhone::new([Script::Clean, Script::CrashOnResumeLateTombstone, Script::Clean]);
        let (counter, report) = verdict(&mut phone, 3);
        assert_eq!(
            (counter.completed, counter.crashes),
            (2, 1),
            "{:#?}",
            counter.cycles
        );
        let crashed = &counter.cycles[1];
        assert_eq!(
            crashed.crash_lines.len(),
            3,
            "the signal line and both tombstone lines"
        );
        assert!(counter.cycles[2].complete());
        assert!(counter.cycles[2].crash_lines.is_empty());
        assert!(
            report
                .failures
                .iter()
                .any(|f| f == "start/stop crash counter 1 (cycles 2)")
        );
    }

    /// A tombstone that lands after the last cycle (read by the final drain) still counts.
    #[test]
    fn a_tombstone_after_the_last_cycle_still_counts() {
        let mut phone = FakePhone::new([Script::Clean, Script::CrashOnResumeLateTombstone]);
        let (counter, _) = verdict(&mut phone, 2);
        assert_eq!((counter.completed, counter.crashes), (1, 1));
        assert_eq!(counter.cycles[1].crash_lines.len(), 3);
    }

    /// A stop that leaves the process running is no stop: the cycle fails without a crash, the
    /// driver clears the app, and the next cycle starts cold again.
    #[test]
    fn a_process_that_survives_the_stop_fails_its_cycle_but_counts_no_crash() {
        let mut phone = FakePhone::new([Script::Clean, Script::StuckOnStop, Script::Clean]);
        let (counter, report) = verdict(&mut phone, 3);
        assert_eq!((counter.completed, counter.crashes), (2, 0));
        let stuck = &counter.cycles[1];
        assert_eq!(stuck.steps_done, [Step::Start, Step::Pause, Step::Resume]);
        assert!(
            stuck
                .failure
                .as_deref()
                .is_some_and(|f| f.contains("still running at the deadline")),
            "{stuck:?}"
        );
        assert_eq!(phone.clears, 2, "opening clean-up + the stuck cycle's");
        assert!(counter.cycles[2].complete());
        assert_eq!(report.verdict, "fail");
    }

    /// A stop without `WillTerminate` still completes the cycle (the process is gone), but it is
    /// not counted as graceful.
    #[test]
    fn a_silent_stop_completes_but_is_not_graceful() {
        let mut phone = FakePhone::new([Script::SilentStop, Script::Clean]);
        let (counter, report) = verdict(&mut phone, 2);
        assert_eq!(
            (counter.completed, counter.crashes, counter.graceful_stops),
            (2, 0, 1)
        );
        assert!(!counter.cycles[0].graceful_stop);
        assert_eq!(report.verdict, "pass");
    }

    /// Fewer cycles than requested (the phase was cut short) fail the run even with no crash.
    #[test]
    fn missing_cycles_fail_the_verdict() {
        let mut counter = CycleCounter::new(50, StopWith::Back);
        let mut phone = FakePhone::new([Script::Clean; 3]);
        phone.clear().expect("clear");
        for n in 1..=3 {
            counter.record(run_cycle(&mut phone, n, &HashSet::new()).0);
        }
        assert_eq!(
            counter.failures(),
            vec!["3/50 start/stop cycles completed".to_owned()]
        );
    }

    #[test]
    fn step_rules() {
        let ready = StepWatch {
            started: true,
            resumed: true,
            first_frame: true,
            pid_after: Some(7),
            ..StepWatch::default()
        };
        assert_eq!(step_outcome(Step::Start, &ready), Ok(()));
        // A warm start (no `Started`) is not a cold start.
        let warm = StepWatch {
            started: false,
            ..ready.clone()
        };
        assert_eq!(
            step_outcome(Step::Start, &warm),
            Err("start: timed out waiting for `regia lifecycle: Started`".to_owned())
        );
        let already = StepWatch {
            pid_before: Some(3),
            ..ready.clone()
        };
        assert!(step_outcome(Step::Start, &already).is_err());
        let paused = StepWatch {
            suspended: true,
            pid_before: Some(7),
            pid_after: Some(7),
            ..StepWatch::default()
        };
        assert_eq!(step_outcome(Step::Pause, &paused), Ok(()));
        let restarted = StepWatch {
            pid_after: Some(8),
            ..paused.clone()
        };
        assert_eq!(
            step_outcome(Step::Pause, &restarted),
            Err("pause: the app's pid changed (Some(7) -> Some(8))".to_owned())
        );
        let resumed = StepWatch {
            resumed: true,
            first_frame: true,
            ..paused.clone()
        };
        assert_eq!(step_outcome(Step::Resume, &resumed), Ok(()));
        assert!(step_outcome(Step::Resume, &paused).is_err());
        let gone = StepWatch {
            gone: true,
            ..StepWatch::default()
        };
        assert_eq!(step_outcome(Step::Stop, &gone), Ok(()));
        assert!(step_outcome(Step::Stop, &StepWatch::default()).is_err());
        let mut crashed = resumed.clone();
        crashed.feed("F DEBUG : backtrace", true, None);
        assert!(crashed.settled(Step::Resume));
        assert!(step_outcome(Step::Resume, &crashed).is_err_and(|e| e.contains("crash signal")));
    }

    #[test]
    fn the_watch_reads_the_five_lifecycle_lines() {
        let mut w = StepWatch::default();
        for line in [
            "11-27 20:00:00.000  5000  5000 I regia   : regia lifecycle: Started",
            "11-27 20:00:00.000  5000  5000 I regia   : regia lifecycle: Resumed",
            "11-27 20:00:00.000  5000  5001 I render  : regia render: first frame presented after resume",
        ] {
            assert!(!w.settled(Step::Start));
            w.feed(line, false, None);
        }
        assert!(w.settled(Step::Start));
        assert!(!w.settled(Step::Pause));
        w.feed("I/regia( 5000): regia lifecycle: Suspended", false, None);
        assert!(w.settled(Step::Pause));
        w.feed("I/regia( 5000): regia lifecycle: WillTerminate", false, None);
        assert!(w.will_terminate);
        assert!(!w.settled(Step::Stop), "stop waits for the pid, not a line");
        assert!(w.crash_lines.is_empty());
    }

    /// Late crash lines go to the cycle that owned their crashed pid even when later cycles have
    /// been recorded since (ADR-12156); a line with no pid, or a pid no cycle owns, falls back to
    /// the last recorded cycle as before.
    #[test]
    fn late_crash_lines_follow_their_pid_to_an_earlier_cycle() {
        let cycle = |n: u32, pid: u32| CycleRecord {
            cycle: n,
            steps_done: Step::ALL.to_vec(),
            pid: Some(pid),
            graceful_stop: true,
            ..CycleRecord::default()
        };
        let mut counter = CycleCounter::new(3, StopWith::Back);
        for (n, pid) in [(1, 5000), (2, 5001), (3, 5002)] {
            counter.record(cycle(n, pid));
        }
        assert_eq!((counter.completed, counter.crashes), (3, 0));
        let leftover = counter.add_late_crash_lines(vec![
            CrashLine {
                line: "tombstone of 5000".to_owned(),
                pid: Some(5000),
            },
            CrashLine {
                line: "backtrace of 5000".to_owned(),
                pid: Some(5000),
            },
        ]);
        assert!(leftover.is_empty());
        assert_eq!(
            (counter.completed, counter.crashes),
            (2, 1),
            "{:#?}",
            counter.cycles
        );
        assert_eq!(counter.cycles[0].crash_lines.len(), 2);
        assert!(counter.cycles[0].failure.is_some());
        assert!(counter.cycles[1].complete() && counter.cycles[2].complete());

        let leftover = counter.add_late_crash_lines(vec![
            CrashLine {
                line: "unknown pid".to_owned(),
                pid: Some(4242),
            },
            CrashLine {
                line: "no pid".to_owned(),
                pid: None,
            },
        ]);
        assert!(leftover.is_empty());
        assert_eq!(counter.cycles[2].crash_lines, ["unknown pid", "no pid"]);
        assert!(counter.cycles[1].complete());
        assert_eq!((counter.completed, counter.crashes), (1, 2));
    }

    /// With no cycle recorded yet, late lines are handed back for the first cycle to take.
    #[test]
    fn late_crash_lines_before_any_cycle_are_returned() {
        let mut counter = CycleCounter::new(1, StopWith::Back);
        let leftover = counter.add_late_crash_lines(vec![CrashLine {
            line: "early".to_owned(),
            pid: Some(4000),
        }]);
        assert_eq!(leftover, ["early"]);
        assert!(counter.cycles.is_empty());
    }

    /// A tombstone from a crashed cycle that arrives while the next cycle's
    /// `am start -W` blocks inside `act(Step::Start)` belongs to the crashed cycle and must not
    /// fail or double-count the healthy next cycle.
    #[test]
    fn a_tombstone_arriving_during_the_next_cycles_start_belongs_to_the_crashed_cycle() {
        let mut phone = FakePhone::new([
            Script::Clean,
            Script::CrashOnResumeTombstoneDuringNextStart,
            Script::Clean,
        ]);
        let (counter, report) = verdict(&mut phone, 3);
        assert_eq!(
            (counter.completed, counter.crashes),
            (2, 1),
            "{:#?}",
            counter.cycles
        );
        let crashed = &counter.cycles[1];
        assert_eq!(
            crashed.crash_lines.len(),
            3,
            "the signal line and both late tombstone lines: {:?}",
            crashed.crash_lines
        );
        assert!(
            counter.cycles[2].complete(),
            "next cycle must stay complete: {:?}",
            counter.cycles[2]
        );
        assert!(counter.cycles[2].crash_lines.is_empty());
        assert!(
            report
                .failures
                .iter()
                .any(|f| f == "start/stop crash counter 1 (cycles 2)"),
            "{:?}",
            report.failures
        );
    }

    /// With the real Android `crash_dump64` layout, a late tombstone written by a
    /// separate debuggerd pid (`8100`) with `Cmdline:` and `pid: <app_pid> >>> <package> <<<`
    /// arriving during the next cycle's `act(Step::Start)` still routes to the crashed cycle.
    #[test]
    fn a_debuggerd_tombstone_arriving_during_the_next_cycles_start_belongs_to_the_crashed_cycle() {
        let mut phone = FakePhone::new([
            Script::Clean,
            Script::CrashOnResumeDebuggerdTombstoneDuringNextStart,
            Script::Clean,
        ]);
        let (counter, report) = verdict(&mut phone, 3);
        assert_eq!(
            (counter.completed, counter.crashes),
            (2, 1),
            "{:#?}",
            counter.cycles
        );
        let crashed = &counter.cycles[1];
        assert!(
            crashed.crash_lines.iter().any(|l| l.contains("Fatal signal 11")),
            "{:?}",
            crashed.crash_lines
        );
        assert!(
            crashed
                .crash_lines
                .iter()
                .any(|l| l.contains(&format!(">>> {PACKAGE} <<<"))),
            "{:?}",
            crashed.crash_lines
        );
        assert!(
            crashed
                .crash_lines
                .iter()
                .any(|l| l.contains("#01 pc 0000000000012399")),
            "{:?}",
            crashed.crash_lines
        );
        assert!(
            counter.cycles[2].complete(),
            "next cycle must stay complete: {:?}",
            counter.cycles[2]
        );
        assert!(counter.cycles[2].crash_lines.is_empty());
        assert!(
            report
                .failures
                .iter()
                .any(|f| f == "start/stop crash counter 1 (cycles 2)"),
            "{:?}",
            report.failures
        );
    }

    /// A cold-start `Fatal signal` line with a truncated process name (no
    /// package name and no `RustPanic` tag) must be classified as an app crash because the new pid
    /// is tracked as soon as `am start -W` returns, before `watch`.
    #[test]
    fn cold_start_fatal_signal_without_package_is_counted_as_a_crash() {
        let mut phone = FakePhone::new([Script::Clean, Script::CrashOnStartFatalSignal, Script::Clean]);
        let (counter, report) = verdict(&mut phone, 3);
        assert_eq!(
            (counter.completed, counter.crashes),
            (2, 1),
            "{:#?}",
            counter.cycles
        );
        let crashed = &counter.cycles[1];
        assert!(crashed.steps_done.is_empty(), "{crashed:?}");
        assert!(
            crashed.crash_lines.iter().any(|l| l.contains("Fatal signal 11")),
            "{crashed:?}"
        );
        assert!(counter.cycles[2].complete(), "{:?}", counter.cycles[2]);
        assert_eq!(report.verdict, "fail");
        assert!(
            report
                .failures
                .iter()
                .any(|f| f == "start/stop crash counter 1 (cycles 2)"),
            "{:?}",
            report.failures
        );
    }

    /// Exited before return: if a cold-started process logs `Started`,
    /// hits a `Fatal signal` with a truncated process name, and exits before `am start -W` returns,
    /// the crash still counts because the `Started` line identifies the app's pid.
    #[test]
    fn cold_start_fatal_signal_after_started_when_process_already_exited_still_counts() {
        let mut phone = FakePhone::new([
            Script::Clean,
            Script::CrashOnStartFatalSignalExited,
            Script::Clean,
        ]);
        let (counter, report) = verdict(&mut phone, 3);
        assert_eq!(
            (counter.completed, counter.crashes),
            (2, 1),
            "{:#?}",
            counter.cycles
        );
        let crashed = &counter.cycles[1];
        assert!(crashed.steps_done.is_empty(), "{crashed:?}");
        assert!(
            crashed.crash_lines.iter().any(|l| l.contains("Fatal signal 11")),
            "{crashed:?}"
        );
        assert!(counter.cycles[2].complete(), "{:?}", counter.cycles[2]);
        assert_eq!(report.verdict, "fail");
        assert!(
            report
                .failures
                .iter()
                .any(|f| f == "start/stop crash counter 1 (cycles 2)"),
            "{:?}",
            report.failures
        );
    }
}
