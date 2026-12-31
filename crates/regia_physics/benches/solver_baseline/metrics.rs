// SPDX-License-Identifier: MPL-2.0
//! Measurement helpers of the physics v2 baseline bench (ADR-14148): step-time percentiles,
//! resting jitter, stack-collapse detection, swing-twist joint-limit error and host load.
//!
//! Shared by the bench runner (`benches/solver_baseline/main.rs`) and the scene test
//! (`tests/solver_bench_scenes.rs`), so the numbers the bench prints come from code the test
//! suite checks.
//!
//! Provenance: nearest-rank percentiles are textbook; the joint angle is the per-axis
//! half-angle measure of a relative rotation quaternion, the quantity rapier's angular limit rows
//! bound. The limit excess measures that angle from the middle of the range, wrapped onto the
//! circle, the way rapier 0.36's `recentered_angle` (`joint_constraint_helper.rs`, Apache-2.0)
//! decides which limit is active. The metric definitions are Regia Engine's.

use std::io::Read;
use std::time::{Duration, Instant};

use regia_core::math::{Mat3, Quat, Vec3};

#[path = "platform/mod.rs"]
mod platform;

/// Summary of a sample set: nearest-rank percentiles, mean and maximum.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Percentiles {
    /// Samples summarized.
    pub count: usize,
    /// Median (nearest rank).
    pub p50: f64,
    /// 99th percentile (nearest rank).
    pub p99: f64,
    /// Largest sample.
    pub max: f64,
    /// Arithmetic mean.
    pub mean: f64,
}

impl Percentiles {
    /// Summarizes `samples`; an empty set gives all zeros. Non-finite samples are skipped.
    pub fn from_samples(samples: &[f64]) -> Self {
        let mut sorted: Vec<f64> = samples.iter().copied().filter(|v| v.is_finite()).collect();
        if sorted.is_empty() {
            return Self::default();
        }
        sorted.sort_by(f64::total_cmp);
        let rank = |p: f64| {
            // Nearest rank: the smallest sample with at least p of the set at or below it.
            let n = sorted.len();
            let index = ((p * n as f64).ceil() as usize).clamp(1, n) - 1;
            sorted[index]
        };
        Self {
            count: sorted.len(),
            p50: rank(0.50),
            p99: rank(0.99),
            max: sorted[sorted.len() - 1],
            mean: sorted.iter().sum::<f64>() / sorted.len() as f64,
        }
    }

    /// The summary as one JSON object.
    pub fn to_json(self) -> String {
        format!(
            "{{\"count\": {}, \"p50\": {:.6}, \"p99\": {:.6}, \"max\": {:.6}, \"mean\": {:.6}}}",
            self.count, self.p50, self.p99, self.max, self.mean
        )
    }
}

/// Tracked positions that are not finite: bodies the solver blew up (NaN or infinite). Every
/// other count (fell through, off the plate, tunneled, jitter) compares coordinates, and a NaN
/// coordinate fails every comparison, so these bodies are counted here and nowhere else.
pub fn count_nonfinite(positions: &[Vec3]) -> usize {
    positions.iter().filter(|p| !p.is_finite()).count()
}

/// Largest distance each tracked body moved from where it was when the window opened.
///
/// A resting body that the solver keeps nudging shows up as a non-zero distance; a sleeping
/// body reads exactly zero. Bodies still sliding or tumbling also count, so a scene opens the
/// window only once it is expected to be at rest. A body whose position turns non-finite is
/// counted by [`JitterWindow::nonfinite`] and left out of the summary, rather than reading as
/// a body that did not move.
#[derive(Debug, Clone, Default)]
pub struct JitterWindow {
    start: Vec<Vec3>,
    worst: Vec<f32>,
    blew_up: Vec<bool>,
    steps: u64,
}

impl JitterWindow {
    /// Opens the window at these positions (one per tracked body).
    pub fn open(positions: &[Vec3]) -> Self {
        Self {
            start: positions.to_vec(),
            worst: vec![0.0; positions.len()],
            blew_up: positions.iter().map(|p| !p.is_finite()).collect(),
            steps: 0,
        }
    }

    /// Whether the window has been opened.
    pub fn is_open(&self) -> bool {
        !self.start.is_empty()
    }

    /// Steps recorded since the window opened.
    pub fn steps(&self) -> u64 {
        self.steps
    }

    /// Records the positions after one more step (same order as [`JitterWindow::open`]).
    pub fn record(&mut self, positions: &[Vec3]) {
        self.steps += 1;
        for (((worst, blew_up), start), now) in self
            .worst
            .iter_mut()
            .zip(&mut self.blew_up)
            .zip(&self.start)
            .zip(positions)
        {
            let moved = start.distance(*now);
            if !moved.is_finite() {
                *blew_up = true;
            } else if moved > *worst {
                *worst = moved;
            }
        }
    }

    /// Bodies whose position was non-finite at the window's opening or at any recorded step.
    pub fn nonfinite(&self) -> usize {
        self.blew_up.iter().filter(|b| **b).count()
    }

    /// Per-body worst displacement in millimeters over the bodies that stayed finite,
    /// summarized. `None` while the window is not open: no jitter was measured, which must not
    /// read as zero jitter.
    pub fn summary_mm(&self) -> Option<Percentiles> {
        if !self.is_open() {
            return None;
        }
        let mm: Vec<f64> = self
            .worst
            .iter()
            .zip(&self.blew_up)
            .filter(|(_, blew_up)| !**blew_up)
            .map(|(m, _)| f64::from(*m) * 1000.0)
            .collect();
        Some(Percentiles::from_samples(&mm))
    }
}

/// First step on which any tracked body has moved more than `threshold` metres from its
/// starting position: the step a stack is counted as collapsed.
#[derive(Debug, Clone)]
pub struct CollapseWatch {
    start: Vec<Vec3>,
    threshold: f32,
    collapsed_at: Option<u64>,
}

impl CollapseWatch {
    /// Watches bodies starting at `positions`.
    pub fn new(positions: &[Vec3], threshold: f32) -> Self {
        Self {
            start: positions.to_vec(),
            threshold,
            collapsed_at: None,
        }
    }

    /// Checks the positions after step `step`; the first step past the threshold is kept.
    pub fn record(&mut self, step: u64, positions: &[Vec3]) {
        if self.collapsed_at.is_some() {
            return;
        }
        let moved = self.start.iter().zip(positions).any(|(start, now)| {
            // NaN (a body that blew up) counts as moved.
            let distance = start.distance(*now);
            distance.is_nan() || distance > self.threshold
        });
        if moved {
            self.collapsed_at = Some(step);
        }
    }

    /// The step the stack collapsed on, or `None` while it stands.
    pub fn collapsed_at(&self) -> Option<u64> {
        self.collapsed_at
    }
}

/// Angle ranges of a swing-twist joint, in radians, in the joint frame: twist about X (the
/// twist axis), bend about Y, side about Z.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SwingTwistLimits {
    /// Min/max twist about the twist axis.
    pub twist: (f32, f32),
    /// Min/max bend.
    pub bend: (f32, f32),
    /// Min/max side swing.
    pub side: (f32, f32),
}

/// The twist, bend and side angles (radians) of a joint-frame rotation `d`, measured per axis as
/// the angular limit rows of the rapier solver measure them: twice the `atan2` of the rotation's
/// component on that axis and its scalar part (with the scalar part made non-negative). For a
/// rotation about one axis this is the exact angle; for a combined rotation it is the quantity
/// the solver bounds, so a non-zero excess is a limit the solver failed to hold.
pub fn joint_axis_angles(d: Quat) -> (f32, f32, f32) {
    if !d.is_finite() {
        return (f32::NAN, f32::NAN, f32::NAN);
    }
    let d = if d.w < 0.0 { -d } else { d };
    (2.0 * d.x.atan2(d.w), 2.0 * d.y.atan2(d.w), 2.0 * d.z.atan2(d.w))
}

/// How far (radians) `angle` lies outside the range `(lo, hi)`, measured on the circle from the
/// middle of the range: `(angle - mid)` is wrapped into `(-π, π]` and compared with the half
/// range. An angle past the antipode of the range's middle is therefore measured to the nearer
/// end, so a joint turned 180° past one limit reads as close to the other limit, which is the
/// end rapier's angular limit row pushes it toward. A half range of π or more is unconstrained.
///
/// A non-finite angle or range reads NaN, never 0: `f32::max` keeps its other operand when one is
/// NaN, so a NaN offset would otherwise come out as 0, a joint exactly inside its limits.
pub fn range_excess(angle: f32, (lo, hi): (f32, f32)) -> f32 {
    use std::f32::consts::{PI, TAU};
    if !angle.is_finite() || !lo.is_finite() || !hi.is_finite() {
        return f32::NAN;
    }
    let half_range = 0.5 * (hi - lo);
    if half_range >= PI {
        return 0.0;
    }
    let mid = 0.5 * (lo + hi);
    // rem_euclid gives [0, 2π); shift to (-π, π].
    let mut offset = (angle - mid).rem_euclid(TAU);
    if offset > PI {
        offset -= TAU;
    }
    let beyond = offset.abs() - half_range;
    if !beyond.is_finite() {
        return f32::NAN;
    }
    beyond.max(0.0)
}

/// How far (radians) a joint-frame rotation `d` lies outside `limits`: the largest
/// [`range_excess`] over the three ranges, 0 inside them, NaN when one of the three readings is
/// NaN (a non-finite axis angle or range).
pub fn limit_excess(d: Quat, limits: &SwingTwistLimits) -> f32 {
    let (twist, bend, side) = joint_axis_angles(d);
    let [twist, bend, side] = [
        range_excess(twist, limits.twist),
        range_excess(bend, limits.bend),
        range_excess(side, limits.side),
    ];
    // `f32::max` would drop the NaN reading and return the largest finite one.
    if [twist, bend, side].iter().any(|excess| excess.is_nan()) {
        f32::NAN
    } else {
        twist.max(bend).max(side)
    }
}

/// The joint frame (X twist, Y bend made perpendicular, Z = X × Y) of a swing-twist joint,
/// the same construction `regia_physics` uses for `JointKind::SwingTwist`.
pub fn swing_twist_basis(twist_axis: Vec3, bend_axis: Vec3) -> Quat {
    let x = twist_axis.try_normalize().unwrap_or(Vec3::X);
    let y = (bend_axis - x * bend_axis.dot(x))
        .try_normalize()
        .unwrap_or_else(|| x.any_orthonormal_vector());
    let z = x.cross(y);
    Quat::from_mat3(&Mat3::from_cols(x, y, z)).normalize()
}

/// The joint-frame rotation of a swing-twist joint between `this` (the body carrying the joint)
/// and `connected`, both world rotations, for a joint built with `rest` and `basis`:
/// `basis⁻¹ · rest⁻¹ · connected⁻¹ · this · basis`. Identity at rest.
pub fn joint_frame_rotation(this: Quat, connected: Quat, rest: Quat, basis: Quat) -> Quat {
    (basis.inverse() * rest.inverse() * connected.inverse() * this * basis).normalize()
}

/// Host facts written beside every run: CPU model, logical CPUs and how busy the host was.
///
/// Linux and Android read `/proc`. FreeBSD and macOS run `sysctl` (`hw.model` or
/// `machdep.cpu.brand_string`, and `vm.loadavg`). Windows has no load average: it runs
/// PowerShell for the processor name and `Win32_Processor.LoadPercentage`, the share of time
/// the CPUs were busy, and falls back to the `PROCESSOR_IDENTIFIER` variable for the name.
/// Each command gets [`HOST_PROBE_TIMEOUT`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HostLoad {
    /// CPU model name, or `unknown` where no source answered.
    pub cpu: String,
    /// Logical CPUs the process may use.
    pub logical_cpus: usize,
    /// 1-minute load average (Linux, Android, FreeBSD, macOS), `None` where the host has none.
    pub load1: Option<f64>,
    /// Percent of CPU time busy (Windows), `None` elsewhere.
    pub busy_pct: Option<f64>,
}

/// The `model name` of the first CPU in `/proc/cpuinfo` text.
pub fn parse_cpuinfo_model(text: &str) -> Option<String> {
    text.lines()
        .find(|line| line.starts_with("model name"))
        .and_then(|line| line.split(':').nth(1))
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
}

/// The 1-minute load from `/proc/loadavg` text (`0.52 0.58 0.59 1/389 12345`) or from FreeBSD
/// and macOS `sysctl -n vm.loadavg` output (`{ 1.23 1.10 1.00 }`).
pub fn parse_load1(text: &str) -> Option<f64> {
    text.split_whitespace()
        .find(|word| *word != "{")
        .and_then(|word| word.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v >= 0.0)
}

/// The processor name and busy percent from the PowerShell probe's `name|percent` line.
pub fn parse_windows_probe(text: &str) -> (Option<String>, Option<f64>) {
    let mut parts = text.trim().splitn(2, '|');
    let name = parts
        .next()
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty());
    let busy = parts
        .next()
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v >= 0.0);
    (name, busy)
}

/// How long a host-fact probe (a `sysctl` or PowerShell call) may take before it reads as
/// unknown. A cold PowerShell start plus a CIM query takes seconds on a small machine; a
/// backlogged WMI repository holds the query without end, and the probe must not hold the bench
/// or the test suite with it.
pub const HOST_PROBE_TIMEOUT: Duration = Duration::from_secs(15);
/// How long [`command_output`] waits between two checks that the program has exited.
const EXIT_POLL_INTERVAL: Duration = Duration::from_millis(5);
/// Standard output of `program args` once it has exited on its own within `timeout`: `None`
/// when it cannot run, exits with a failure, or has not closed its output and exited before
/// the deadline. The text comes from [`decode_output`].
///
/// The reader drains a full pipe while the child runs. On timeout the command's process
/// group (Unix) or job (Windows) is stopped before the reader is joined, so descendants that
/// inherit stdout cannot leave a blocked reader behind. The child remains unreaped until
/// stdout closes, keeping its Unix process group id reserved during cleanup.
pub fn command_output(program: &str, args: &[&str], timeout: Duration) -> Option<String> {
    let deadline = Instant::now().checked_add(timeout)?;
    let group = platform::ProbeGroup::new()?;
    let mut command = std::process::Command::new(program);
    command
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    let child = group.spawn(&mut command).ok()?;
    let mut probe = Probe {
        child,
        group: Some(group),
        reader: None,
        reaped: false,
    };
    let mut stdout = probe.child.stdout.take()?;
    probe.reader = Some(
        std::thread::Builder::new()
            .name("host-probe-output".to_owned())
            .spawn(move || {
                let mut bytes = Vec::new();
                stdout.read_to_end(&mut bytes)?;
                Ok(bytes)
            })
            .ok()?,
    );
    loop {
        if Instant::now() >= deadline {
            return None;
        }
        if probe.reader.as_ref()?.is_finished() {
            match probe.child.try_wait() {
                Ok(Some(status)) => {
                    probe.reaped = true;
                    if !status.success() {
                        return None;
                    }
                    let bytes = probe.reader.take()?.join().ok()?.ok()?;
                    return Some(decode_output(&bytes));
                }
                Ok(None) => {}
                Err(_) => return None,
            }
        }
        std::thread::sleep(EXIT_POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now())));
    }
}

/// Owns the child and reader together so all early returns perform the same cleanup.
struct Probe {
    child: std::process::Child,
    group: Option<platform::ProbeGroup>,
    reader: Option<std::thread::JoinHandle<std::io::Result<Vec<u8>>>>,
    reaped: bool,
}

impl Drop for Probe {
    fn drop(&mut self) {
        if !self.reaped
            && let Some(group) = &self.group
        {
            group.stop(&mut self.child);
        }
        // Closing the Windows job kills descendants before joining the pipe reader.
        self.group = None;
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

/// Probe output as text: UTF-8 with invalid sequences replaced by U+FFFD, so malformed text in
/// a processor name does not discard the name.
pub fn decode_output(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

impl HostLoad {
    /// Reads the host facts now. A source that is missing, fails or has not answered within
    /// [`HOST_PROBE_TIMEOUT`] reads as unknown; nothing here fails.
    pub fn sample() -> Self {
        platform::host_load()
    }

    /// How busy the host was, for the bench's text output: `load1=…`, `busy=…%` or `load1=n/a`.
    pub fn load_text(&self) -> String {
        match (self.load1, self.busy_pct) {
            (Some(load), _) => format!("load1={load:.2}"),
            (None, Some(busy)) => format!("busy={busy:.0}%"),
            (None, None) => "load1=n/a".to_owned(),
        }
    }

    /// The facts as one JSON object (`load1` and `busy_pct` are `null` where unknown).
    pub fn to_json(&self) -> String {
        let cpu: String = self
            .cpu
            .chars()
            .filter(|c| *c != '"' && *c != '\\' && !c.is_control())
            .collect();
        let number = |v: Option<f64>| v.map_or_else(|| "null".to_owned(), |v| format!("{v}"));
        format!(
            "{{\"cpu\": \"{cpu}\", \"logical_cpus\": {}, \"load1\": {}, \"busy_pct\": {}}}",
            self.logical_cpus,
            number(self.load1),
            number(self.busy_pct)
        )
    }
}
