// SPDX-License-Identifier: MPL-2.0
//! `regia test fleet --copies N` (spec 41 § 14.5, ADR-16414).
//!
//! One `Game` role, `count` copies, `REGIA_SESSION_RENDER=0`, each copy its own agent directory.
//! A client build that starts through `regia::run_with` (and the other public run entry points)
//! honors that value: no window, no surface, no GPU device. A `server`-feature build has no window
//! either way. Nothing new runs inside a copy. `--detect` calls `playtest.detect` and
//! `playtest.findings`. Ready is `agent.hello`, so a game without the functional-test runner can
//! still arm detectors. `--frames` above 0 opens that same link even when no detector kind is
//! set, so the step sample can be recorded. `--driver` is `REGIA_SESSION_DRIVER`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use regia_framework::play_detect::DetectKind;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::session::{
    self, Connector, Instance, Poll, Process, SpawnSpec, spawn_instance, wait_ready, ws_connector,
};

/// Largest `--copies` this command starts. A larger set stays a `.session.ron`.
pub const MAX_COPIES: u32 = 64;

/// `fleet-report.json` format version.
pub const FORMAT_VERSION: u32 = 1;

/// Linux `USER_HZ` for `/proc/<pid>/stat` tick fields. Not `sysconf`: the numeric argument differs by libc.
const USER_HZ: f64 = 100.0;

const KINDS: [&str; 4] = ["dead_control", "soft_lock", "script_error", "silent_audio"];

/// Why `regia test fleet` could not report a verdict.
#[derive(Debug, thiserror::Error)]
pub enum FleetError {
    /// Copies or a detector kind is not valid. Nothing was started.
    #[error("{0}")]
    Invalid(String),
    /// A process failed to start or never published an endpoint.
    #[error(transparent)]
    Session(#[from] session::SessionError),
    /// A report file could not be written.
    #[error("{0}")]
    Io(String),
}

/// What one fleet run starts.
#[derive(Clone, Debug)]
pub struct FleetRequest {
    /// Copies to start, `1..=`[`MAX_COPIES`].
    pub copies: u32,
    /// Game executable.
    pub exe: PathBuf,
    /// Arguments after the executable. Repeated `--arg`.
    pub args: Vec<String>,
    /// Absolute level path. Sets `REGIA_START_LEVEL` when present.
    pub level: Option<PathBuf>,
    /// Project directory. Sets `REGIA_PROJECT_DIR`.
    pub project: PathBuf,
    /// `REGIA_SESSION_DRIVER` when present.
    pub driver: Option<String>,
    /// Detector kinds for `playtest.detect`. Empty skips the agent connection.
    pub detect: Vec<String>,
    /// `REGIA_SESSION_LIMIT_FRAMES` when above 0, and the frame the watch waits for.
    pub frames: u64,
    /// Parent of `<session_name>/game-N/`.
    pub artifacts_dir: PathBuf,
    /// Artifact folder name (`fleet` on the command line).
    pub session_name: String,
    /// Ready, connect and watch attempts. Interval zero yields instead of sleeping.
    pub poll: Poll,
    /// Extra environment for every copy. The harness still sets `REGIA_AGENT_DIR`.
    pub env: Vec<(String, String)>,
}

/// `passed` or `failed` for one copy or the total.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FleetVerdict {
    /// Exit, logs and detectors gave no failure. A harness stop is not itself a failure.
    Passed,
    /// A nonzero exit the harness did not cause, a log or crash finding, or a detector call failed.
    Failed,
}

impl FleetVerdict {
    /// `passed` or `failed`, the word printed on the report line.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Failed => "failed",
        }
    }
}

/// One copy.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CopyReport {
    /// `game-N`.
    pub instance: String,
    /// Verdict from the exit code, logs and detector calls.
    pub verdict: FleetVerdict,
    /// Why `verdict` is failed. Empty when it passed.
    pub reasons: Vec<String>,
    /// Finding counts. The four detector kinds are always present.
    pub findings: BTreeMap<String, u64>,
    /// Peak resident set (`VmHWM` × 1024). Zero when [`Self::usage_sampled`] is false.
    pub peak_rss_bytes: u64,
    /// `utime` + `stime` divided by `USER_HZ` (100). Zero when usage was not sampled.
    pub cpu_seconds: f64,
    /// True when both `/proc/<pid>/status` and `/proc/<pid>/stat` were read before the copy stopped.
    pub usage_sampled: bool,
    /// Process exit code. [`None`] when the OS reported none.
    pub exit_code: Option<i32>,
    /// True when the harness killed the copy after the poll budget.
    pub stopped_by_harness: bool,
    /// Largest CPU seconds per frame advanced between `agent.hello` samples. Omitted when unknown.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_step_cpu_seconds: Option<f64>,
}

/// Sums across copies. Peak RSS is a sum, so overlapping copies are counted once each.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FleetTotals {
    /// Failed when any copy failed.
    pub verdict: FleetVerdict,
    /// Finding counts summed by kind.
    pub findings: BTreeMap<String, u64>,
    /// Sum of per-copy peak RSS.
    pub peak_rss_bytes: u64,
    /// Sum of per-copy CPU seconds.
    pub cpu_seconds: f64,
    /// True only when every copy was sampled.
    pub usage_sampled: bool,
}

/// The printed lines and the `--json` file.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FleetReport {
    /// [`FORMAT_VERSION`].
    pub format_version: u32,
    /// One row per copy, in start order.
    pub copies: Vec<CopyReport>,
    /// Sums.
    pub totals: FleetTotals,
}

/// Parses a comma-separated `--detect` list.
///
/// # Errors
///
/// [`FleetError::Invalid`] with `detect_unknown_kind` when a name is not one of the four detectors.
/// An empty string is an empty list (no connection).
pub fn parse_kinds(text: &str) -> Result<Vec<String>, FleetError> {
    let mut kinds = Vec::new();
    for part in text.split(',') {
        let name = part.trim();
        if name.is_empty() {
            continue;
        }
        if DetectKind::parse(name).is_none() {
            return Err(FleetError::Invalid(format!(
                "unknown detector kind `{name}` (detect_unknown_kind)"
            )));
        }
        kinds.push(name.to_owned());
    }
    Ok(kinds)
}

/// Starts the copies, prints nothing, and stops every process before returning.
///
/// A copy that never becomes ready stops the copies already started and returns
/// [`FleetError::Session`]. A detector connection that fails after ready is a failed copy, and
/// the other copies are still reported. `--frames` above 0 opens the `agent.hello` link even
/// when `--detect` is empty, and a hello that fails then fails that copy. The step sample then
/// covers that many frames of advancement from the first hello in the watch (every copy is
/// started before the watch, so the absolute frame may already be past F). `playtest.detect`
/// and `playtest.findings` run only when kinds were requested.
///
/// # Errors
///
/// Invalid copies or kinds ([`FleetError::Invalid`]), or a spawn or ready failure.
pub fn run(request: &FleetRequest) -> Result<FleetReport, FleetError> {
    if !(1..=MAX_COPIES).contains(&request.copies) {
        return Err(FleetError::Invalid(format!(
            "copies must be 1..={MAX_COPIES}, got {}",
            request.copies
        )));
    }
    for kind in &request.detect {
        if DetectKind::parse(kind).is_none() {
            return Err(FleetError::Invalid(format!(
                "unknown detector kind `{kind}` (detect_unknown_kind)"
            )));
        }
    }
    let root = request.artifacts_dir.join(&request.session_name);
    let mut started = Vec::with_capacity(request.copies as usize);
    for index in 0..request.copies {
        let instance = Instance {
            role: "game".into(),
            index,
        };
        let dir = root.join(instance.key());
        let env = spawn_env(request);
        let spec = SpawnSpec {
            exe: &request.exe,
            args: &request.args,
            env: &env,
            instance: &instance,
            dir: &dir,
            driver: request.driver.as_deref(),
            render: false,
        };
        let mut process = match spawn_instance(&spec) {
            Ok(process) => process,
            Err(err) => {
                stop_all(&mut started, request.poll);
                return Err(err.into());
            }
        };
        match wait_ready(&mut process, request.poll) {
            Ok((endpoint, token)) => started.push(Started {
                process,
                endpoint,
                token,
            }),
            Err(err) => {
                let _ = process.stop(request.poll);
                stop_all(&mut started, request.poll);
                return Err(err.into());
            }
        }
    }
    let connector = ws_connector();
    let mut copies = Vec::with_capacity(started.len());
    for item in started {
        copies.push(finish_copy(item, request, &connector));
    }
    Ok(FleetReport::from_copies(copies))
}

impl FleetReport {
    /// Totals from per-copy rows.
    #[must_use]
    pub fn from_copies(copies: Vec<CopyReport>) -> Self {
        let mut findings = empty_findings();
        let mut peak_rss_bytes = 0_u64;
        let mut cpu_seconds = 0.0_f64;
        let mut failed = false;
        for copy in &copies {
            failed |= copy.verdict == FleetVerdict::Failed;
            peak_rss_bytes = peak_rss_bytes.saturating_add(copy.peak_rss_bytes);
            cpu_seconds += copy.cpu_seconds;
            for (kind, count) in &copy.findings {
                *findings.entry(kind.clone()).or_insert(0) += *count;
            }
        }
        let usage_sampled = !copies.is_empty() && copies.iter().all(|copy| copy.usage_sampled);
        Self {
            format_version: FORMAT_VERSION,
            copies,
            totals: FleetTotals {
                verdict: if failed {
                    FleetVerdict::Failed
                } else {
                    FleetVerdict::Passed
                },
                findings,
                peak_rss_bytes,
                cpu_seconds,
                usage_sampled,
            },
        }
    }

    /// One line per copy, then a `total` line. Unsampled peak RSS is `n/a` (the JSON keeps 0).
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        let mut lines: Vec<String> = self.copies.iter().map(format_copy).collect();
        lines.push(format_total(&self.totals));
        lines
    }

    /// 0 when every copy passed, 1 otherwise.
    #[must_use]
    pub fn exit_code(&self) -> u8 {
        match self.totals.verdict {
            FleetVerdict::Passed => 0,
            FleetVerdict::Failed => 1,
        }
    }

    /// Pretty JSON, written to a temp file in the same directory and renamed into place.
    ///
    /// # Errors
    ///
    /// [`FleetError::Io`] when the directory, the temp file or the rename fails.
    pub fn write_json(&self, path: &Path) -> Result<(), FleetError> {
        let text = serde_json::to_string_pretty(self)
            .map_err(|err| FleetError::Io(format!("encoding the fleet report: {err}")))?;
        let mut bytes = text.into_bytes();
        bytes.push(b'\n');
        atomic_write(path, &bytes)
    }
}

struct Started {
    process: Process,
    endpoint: regia_agent::protocol::Endpoint,
    token: String,
}

fn stop_all(started: &mut [Started], poll: Poll) {
    for item in started.iter_mut().rev() {
        let _ = item.process.stop(poll);
    }
}

fn spawn_env(request: &FleetRequest) -> Vec<(String, String)> {
    let mut env = request.env.clone();
    env.push((
        "REGIA_PROJECT_DIR".to_owned(),
        request.project.display().to_string(),
    ));
    if let Some(level) = &request.level {
        env.push(("REGIA_START_LEVEL".to_owned(), level.display().to_string()));
    }
    if request.frames > 0 {
        env.push((session::LIMIT_FRAMES_ENV.to_owned(), request.frames.to_string()));
    }
    env
}

fn finish_copy(mut started: Started, request: &FleetRequest, connector: &Connector) -> CopyReport {
    let instance = started.process.instance.clone();
    let mut reasons = Vec::new();
    let mut findings = empty_findings();
    let mut link = None;
    // Frames need `agent.hello`'s `frame` field. An empty detector list used to skip the link,
    // so `--frames` without `--detect` left `max_step_cpu_seconds` unset.
    if !request.detect.is_empty() || request.frames > 0 {
        match connect_hello(
            connector,
            &instance,
            &started.endpoint,
            &started.token,
            request.poll,
        ) {
            Ok(mut connected) => {
                if !request.detect.is_empty()
                    && let Err(err) = connected.call("playtest.detect", json!({ "enable": request.detect }))
                {
                    reasons.push(format!("playtest.detect: {err}"));
                }
                link = Some(connected);
            }
            Err(err) => reasons.push(format!("agent.hello: {err}")),
        }
    }
    let max_step_cpu_seconds = if request.frames > 0 {
        if let Some(link) = link.as_mut() {
            watch_frames(&mut started.process, link.as_mut(), request)
        } else {
            watch_exit(&mut started.process, request.poll);
            None
        }
    } else {
        None
    };
    let (peak_rss_bytes, cpu_seconds, usage_sampled) = sample_usage(started.process.child.id());
    if !request.detect.is_empty()
        && let Some(link) = link.as_mut()
    {
        match link.call("playtest.findings", json!({})) {
            Ok(value) => add_findings(&mut findings, &value),
            Err(err) => reasons.push(format!("playtest.findings: {err}")),
        }
    }
    drop(link);
    let exit_code = started.process.stop(request.poll);
    let stopped_by_harness = started.process.stopped_by_harness;
    let logs = session::scan_logs(&started.process.dir, &[]);
    for line in logs.errors {
        reasons.push(format!("log: {line}"));
    }
    for line in logs.markers {
        reasons.push(format!("marker: {line}"));
    }
    for bundle in session::crash_bundles(&started.process.dir) {
        reasons.push(format!("crash bundle: {bundle}"));
    }
    // A signal leaves no code: a copy that was killed did not exit cleanly.
    if !stopped_by_harness && exit_code != Some(0) {
        reasons.push(format!("exited with {exit_code:?}"));
    }
    let verdict = if reasons.is_empty() {
        FleetVerdict::Passed
    } else {
        FleetVerdict::Failed
    };
    CopyReport {
        instance: instance.key(),
        verdict,
        reasons,
        findings,
        peak_rss_bytes,
        cpu_seconds,
        usage_sampled,
        exit_code,
        stopped_by_harness,
        max_step_cpu_seconds,
    }
}

fn connect_hello(
    connector: &Connector,
    instance: &Instance,
    endpoint: &regia_agent::protocol::Endpoint,
    token: &str,
    poll: Poll,
) -> Result<Box<dyn session::AgentLink>, String> {
    let mut last = String::from("agent.hello was not answered");
    for _ in 0..poll.max_attempts {
        match connector(instance, endpoint, token) {
            Ok(mut link) => match link.call("agent.hello", json!({})) {
                Ok(_) => return Ok(link),
                Err(err) => last = err,
            },
            Err(err) => last = err,
        }
        poll.pause_public();
    }
    Err(last)
}

/// Samples `agent.hello` `frame` against stat ticks for `frames` frames of advancement from the
/// first hello, or until exit or the poll budget.
///
/// The absolute counter is not the stop. Every copy is spawned before this watch, and a headless
/// run has no frame cap, so the process can already be past `frames` when the first hello arrives.
/// Measuring advancement from that hello still sees the copies that are running together.
fn watch_frames(
    process: &mut Process,
    link: &mut dyn session::AgentLink,
    request: &FleetRequest,
) -> Option<f64> {
    let pid = process.child.id();
    let mut origin: Option<u64> = None;
    let mut prev_frame = None;
    let mut prev_ticks = None;
    // The closure below reads this value, so the type cannot be inferred from the assignment.
    let mut max_step: Option<f64> = None;
    for _ in 0..request.poll.max_attempts {
        if process.exited().is_some() {
            break;
        }
        if let Ok(hello) = link.call("agent.hello", json!({})) {
            let frame = hello.get("frame").and_then(Value::as_u64);
            let ticks = cpu_ticks_of(pid);
            if let (Some(from_frame), Some(to_frame), Some(from_ticks), Some(to_ticks)) =
                (prev_frame, frame, prev_ticks, ticks)
                && to_frame > from_frame
            {
                let advanced = to_frame - from_frame;
                let seconds = to_ticks.saturating_sub(from_ticks) as f64 / USER_HZ;
                let step = seconds / advanced as f64;
                max_step = Some(max_step.map_or(step, |seen| seen.max(step)));
            }
            if origin.is_none() {
                origin = frame;
            }
            if frame.is_some() {
                prev_frame = frame;
            }
            if ticks.is_some() {
                prev_ticks = ticks;
            }
            if let (Some(start), Some(now)) = (origin, frame)
                && now.saturating_sub(start) >= request.frames
            {
                break;
            }
        }
        request.poll.pause_public();
    }
    max_step
}

fn watch_exit(process: &mut Process, poll: Poll) {
    for _ in 0..poll.max_attempts {
        if process.exited().is_some() {
            return;
        }
        poll.pause_public();
    }
}

fn empty_findings() -> BTreeMap<String, u64> {
    KINDS.into_iter().map(|kind| (kind.to_owned(), 0)).collect()
}

fn add_findings(findings: &mut BTreeMap<String, u64>, value: &Value) {
    let Some(rows) = value.get("findings").and_then(Value::as_array) else {
        return;
    };
    for row in rows {
        let Some(kind) = row.get("kind").and_then(Value::as_str) else {
            continue;
        };
        *findings.entry(kind.to_owned()).or_insert(0) += 1;
    }
}

fn format_copy(copy: &CopyReport) -> String {
    let mut line = format!(
        "{} {} {} peak_rss_bytes={} cpu_seconds={:.3}",
        copy.instance,
        copy.verdict.as_str(),
        format_findings(&copy.findings),
        rss_text(copy.peak_rss_bytes, copy.usage_sampled),
        copy.cpu_seconds,
    );
    if copy.verdict == FleetVerdict::Failed && !copy.reasons.is_empty() {
        line.push(' ');
        line.push_str(&copy.reasons.join("; "));
    }
    line
}

fn format_total(totals: &FleetTotals) -> String {
    format!(
        "total {} {} peak_rss_bytes={} cpu_seconds={:.3}",
        totals.verdict.as_str(),
        format_findings(&totals.findings),
        rss_text(totals.peak_rss_bytes, totals.usage_sampled),
        totals.cpu_seconds,
    )
}

fn format_findings(findings: &BTreeMap<String, u64>) -> String {
    KINDS
        .into_iter()
        .map(|kind| format!("{kind}={}", findings.get(kind).copied().unwrap_or(0)))
        .collect::<Vec<_>>()
        .join(" ")
}

fn rss_text(bytes: u64, sampled: bool) -> String {
    if sampled {
        bytes.to_string()
    } else {
        "n/a".to_owned()
    }
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), FleetError> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .map_err(|err| FleetError::Io(format!("creating {}: {err}", parent.display())))?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("fleet.json");
    let tmp = parent.join(format!(".{name}.{}.tmp", std::process::id()));
    fs::write(&tmp, bytes).map_err(|err| FleetError::Io(format!("writing {}: {err}", tmp.display())))?;
    fs::rename(&tmp, path).map_err(|err| {
        let _ = fs::remove_file(&tmp);
        FleetError::Io(format!("replacing {}: {err}", path.display()))
    })
}

/// `VmHWM` kilobytes from `/proc/<pid>/status` text.
#[cfg(any(test, target_os = "linux", target_os = "android"))]
fn status_kb(text: &str) -> Option<u64> {
    for line in text.lines() {
        let Some(rest) = line.strip_prefix("VmHWM:") else {
            continue;
        };
        let number = rest.split_whitespace().next()?;
        return number.parse().ok();
    }
    None
}

/// `utime + stime` from `/proc/<pid>/stat` text. Fields 11 and 12 after the last `)`.
#[cfg(any(test, target_os = "linux", target_os = "android"))]
fn cpu_ticks(text: &str) -> Option<u64> {
    let rest = text.rsplit_once(')')?.1;
    let mut fields = rest.split_whitespace();
    let utime: u64 = fields.nth(11)?.parse().ok()?;
    let stime: u64 = fields.next()?.parse().ok()?;
    Some(utime.saturating_add(stime))
}

fn cpu_ticks_of(pid: u32) -> Option<u64> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let text = regia::platform::procfs::process_stat(pid).ok()?;
        cpu_ticks(&text)
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        let _ = pid;
        None
    }
}

/// Peak RSS bytes, CPU seconds, and whether both files were read.
fn sample_usage(pid: u32) -> (u64, f64, bool) {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let status = regia::platform::procfs::process_status(pid).ok();
        let stat = regia::platform::procfs::process_stat(pid).ok();
        match (
            status.as_deref().and_then(status_kb),
            stat.as_deref().and_then(cpu_ticks),
        ) {
            (Some(kb), Some(ticks)) => (kb.saturating_mul(1024), ticks as f64 / USER_HZ, true),
            _ => (0, 0.0, false),
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        let _ = pid;
        (0, 0.0, false)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::{cpu_ticks, empty_findings, status_kb, *};
    use crate::session::Poll;

    fn zeros() -> BTreeMap<String, u64> {
        empty_findings()
    }

    fn copy(instance: &str, sampled: bool, peak: u64, cpu: f64, verdict: FleetVerdict) -> CopyReport {
        CopyReport {
            instance: instance.to_owned(),
            verdict,
            reasons: Vec::new(),
            findings: zeros(),
            peak_rss_bytes: peak,
            cpu_seconds: cpu,
            usage_sampled: sampled,
            exit_code: Some(0),
            stopped_by_harness: false,
            max_step_cpu_seconds: None,
        }
    }

    #[test]
    fn stat_ticks_skip_a_comm_that_contains_a_paren() {
        let text = "9 (a) b) S 1 1 1 0 0 0 1 2 3 4 15 25";
        assert_eq!(cpu_ticks(text), Some(40));
        assert_eq!(cpu_ticks("no paren"), None);
    }

    #[test]
    fn status_kb_reads_vmhwm() {
        let text = "Name:\tfake\nVmHWM:\t20 kB\nVmRSS:\t10 kB\n";
        assert_eq!(status_kb(text), Some(20));
        assert_eq!(status_kb("VmRSS:\t10 kB\n"), None);
    }

    #[test]
    fn an_unsampled_line_prints_na_and_the_json_keeps_zero() {
        let report = FleetReport::from_copies(vec![copy("game-0", false, 0, 0.0, FleetVerdict::Passed)]);
        assert_eq!(
            report.lines(),
            vec![
                "game-0 passed dead_control=0 soft_lock=0 script_error=0 silent_audio=0 peak_rss_bytes=n/a cpu_seconds=0.000".to_owned(),
                "total passed dead_control=0 soft_lock=0 script_error=0 silent_audio=0 peak_rss_bytes=n/a cpu_seconds=0.000".to_owned(),
            ]
        );
        let value = serde_json::to_value(&report).expect("json");
        assert_eq!(value["copies"][0]["peak_rss_bytes"], 0);
        assert_eq!(value["copies"][0]["usage_sampled"], false);
        assert!(value["copies"][0].get("max_step_cpu_seconds").is_none());
        assert_eq!(report.exit_code(), 0);
    }

    #[test]
    fn a_sampled_failure_appends_the_reason_and_sums_the_total() {
        let mut failed = copy("game-0", true, 2048, 1.5, FleetVerdict::Failed);
        failed.reasons.push("exited with Some(5)".to_owned());
        failed.exit_code = Some(5);
        let mut passed = copy("game-1", true, 1024, 0.25, FleetVerdict::Passed);
        passed.max_step_cpu_seconds = Some(0.0166);
        let report = FleetReport::from_copies(vec![failed, passed]);
        assert_eq!(
            report.lines()[0],
            "game-0 failed dead_control=0 soft_lock=0 script_error=0 silent_audio=0 peak_rss_bytes=2048 cpu_seconds=1.500 exited with Some(5)"
        );
        assert!(report.lines()[2].starts_with("total failed "));
        assert!(report.lines()[2].contains("peak_rss_bytes=3072"));
        assert!(report.lines()[2].contains("cpu_seconds=1.750"));
        assert_eq!(report.exit_code(), 1);
        let value = serde_json::to_value(&report).expect("json");
        assert_eq!(
            value["copies"][1]["max_step_cpu_seconds"],
            serde_json::json!(0.0166)
        );
    }

    /// A copy a signal ended has no exit code: that is a crash, not a pass.
    #[cfg(unix)]
    #[test]
    fn a_copy_killed_by_a_signal_fails() {
        let dir = regia_test_utils::unique_temp_dir("fleet-signal");
        let poll = Poll {
            interval: std::time::Duration::from_millis(20),
            max_attempts: 250,
        };
        for (script, passes) in [("kill -9 $$", false), ("exit 3", false), ("exit 0", true)] {
            let instance = session::Instance {
                role: "game".into(),
                index: 0,
            };
            let args = ["-c".to_owned(), script.to_owned()];
            let process = session::spawn_instance(&session::SpawnSpec {
                exe: Path::new("/bin/sh"),
                args: &args,
                env: &[],
                instance: &instance,
                dir: &dir,
                driver: None,
                render: false,
            })
            .expect("spawn");
            let request = FleetRequest {
                copies: 1,
                exe: PathBuf::from("/bin/sh"),
                args: Vec::new(),
                level: None,
                project: dir.clone(),
                driver: None,
                detect: Vec::new(),
                frames: 0,
                artifacts_dir: dir.clone(),
                session_name: "fleet".into(),
                poll,
                env: Vec::new(),
            };
            let started = Started {
                process,
                endpoint: regia_agent::protocol::Endpoint {
                    url: "ws://127.0.0.1:1".into(),
                    pid: 1,
                    protocol: "0.2".into(),
                    token_file: String::new(),
                    app: "test".into(),
                },
                token: String::new(),
            };
            let connector: Connector = Box::new(|_, _, _| Err("no agent".to_owned()));
            let report = finish_copy(started, &request, &connector);
            assert!(!report.stopped_by_harness, "{script}: it ended by itself");
            assert_eq!(
                report.verdict == FleetVerdict::Passed,
                passes,
                "{script}: {:?}",
                report.reasons
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unknown_kinds_and_copies_outside_the_cap_fail_before_spawn() {
        let err = parse_kinds("dead_control,nope").expect_err("kind");
        assert!(err.to_string().contains("detect_unknown_kind"), "{err}");
        assert!(parse_kinds("").expect("empty").is_empty());
        assert_eq!(
            parse_kinds(" soft_lock , silent_audio ").expect("kinds"),
            vec!["soft_lock".to_owned(), "silent_audio".to_owned()]
        );
        let request = FleetRequest {
            copies: 0,
            exe: PathBuf::from("/no/such/fleet-exe"),
            args: Vec::new(),
            level: None,
            project: PathBuf::from("."),
            driver: None,
            detect: vec!["nope".into()],
            frames: 0,
            artifacts_dir: PathBuf::from("/no/such/fleet-artifacts"),
            session_name: "fleet".into(),
            poll: Poll {
                interval: std::time::Duration::ZERO,
                max_attempts: 1,
            },
            env: Vec::new(),
        };
        let err = run(&request).expect_err("copies");
        assert!(err.to_string().contains("1..=64"), "{err}");
        let mut request = request;
        request.copies = 1;
        let err = run(&request).expect_err("kind");
        assert!(err.to_string().contains("detect_unknown_kind"), "{err}");
        request.copies = 65;
        request.detect.clear();
        let err = run(&request).expect_err("cap");
        assert!(err.to_string().contains("1..=64"), "{err}");
    }
}
