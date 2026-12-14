// SPDX-License-Identifier: MPL-2.0
//! OS-input play backend with bounded log-driven feedback, independent of a player agent feature.
//! The portable controller is tested with a fake host; Linux uses an isolated headless sway.

use crate::key_track::{PreparedTrack, Step};
use anyhow::{Result, bail};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[cfg(target_os = "linux")]
#[path = "play_physical/platform/linux.rs"]
pub mod platform;

/// Transport to the focused player's operating-system input and observable log.
pub trait PhysicalHost {
    /// Press or release a named physical key, never type text.
    fn key(&mut self, key: &str, down: bool) -> Result<()>;
    /// Relative pointer motion in pixels.
    fn pointer(&mut self, dx: i32, dy: i32) -> Result<()>;
    /// Real vertical pointer axis motion in pixels (positive is down).
    fn scroll(&mut self, dy: i32) -> Result<()>;
    /// Emit one physical left, middle or right pointer-button click.
    fn click(&mut self, button: &str) -> Result<()>;
    /// Wait for the player to consume input. Test transports advance a fixed clock.
    fn wait(&mut self, millis: u64) -> Result<()>;
    /// Read the bounded player stdout/stderr capture.
    fn log(&mut self) -> Result<String>;
    /// Capture the isolated output; labels are numeric and never supplied as paths by a track.
    fn screenshot(&mut self, index: usize) -> Result<()>;
}

/// A player's optional log pose; yaw is radians, zero toward -Z, positive toward -X.
/// Emit a JSONL object `{"play_pose":{"x":0,"z":0,"yaw":0}}` for closed-loop walking.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlayPose {
    /// World X in meters.
    pub x: f64,
    /// World Z in meters.
    pub z: f64,
    /// Heading in radians.
    pub yaw: f64,
}

/// One closed-loop steering decision from a finite observed pose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Steering {
    /// Within target radius; release forward input.
    Arrived,
    /// Turn by relative horizontal pointer counts before advancing.
    Turn(i32),
    /// Advance for one controller pulse.
    Forward,
}

/// Compute a bounded steering action. Positive sensitivity means positive pointer X turns yaw up.
///
/// # Errors
/// Non-finite pose/goal, nonpositive tolerance, zero/non-finite sensitivity, or overflowed distance.
pub fn steer(pose: PlayPose, goal: [f64; 2], tolerance_m: f64, radians_per_pixel: f64) -> Result<Steering> {
    if ![
        pose.x,
        pose.z,
        pose.yaw,
        goal[0],
        goal[1],
        tolerance_m,
        radians_per_pixel,
    ]
    .iter()
    .all(|v| v.is_finite())
        || tolerance_m <= 0.
        || radians_per_pixel == 0.
    {
        bail!("physical_params: invalid steering parameters");
    }
    let (dx, dz) = (goal[0] - pose.x, goal[1] - pose.z);
    let distance = dx.hypot(dz);
    if !distance.is_finite() {
        bail!("physical_params: distance overflow");
    }
    if distance <= tolerance_m {
        return Ok(Steering::Arrived);
    }
    let error = ((-dx).atan2(-dz) - pose.yaw + std::f64::consts::PI).rem_euclid(std::f64::consts::TAU)
        - std::f64::consts::PI;
    if error.abs() <= 0.08 {
        return Ok(Steering::Forward);
    }
    let pixels = (error / radians_per_pixel).round().clamp(-200., 200.) as i32;
    Ok(Steering::Turn(if pixels == 0 {
        if error / radians_per_pixel > 0. { 1 } else { -1 }
    } else {
        pixels
    }))
}

/// Last complete valid pose and its line number. Partial last lines never drive feedback.
#[must_use]
pub fn latest_pose(log: &str) -> Option<(usize, PlayPose)> {
    log.split_inclusive('\n')
        .enumerate()
        .filter_map(|(i, line)| {
            if !line.ends_with('\n') {
                return None;
            }
            let value: serde_json::Value = serde_json::from_str(line).ok()?;
            let pose: PlayPose = serde_json::from_value(value.get("play_pose")?.clone()).ok()?;
            [pose.x, pose.z, pose.yaw]
                .iter()
                .all(|v| v.is_finite())
                .then_some((i, pose))
        })
        .last()
}

/// Normalize a track's key target to an XKB key name, refusing option/text injection.
///
/// # Errors
/// An empty target or one containing anything other than ASCII alphanumerics and underscore.
pub fn key_name(target: &str) -> Result<String> {
    let key = target.strip_prefix("key:").unwrap_or(target);
    let key = key.strip_prefix("Key").filter(|v| v.len() == 1).unwrap_or(key);
    if key.is_empty() || key.len() > 64 || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        bail!("physical_key: use a named key, not an action name or text");
    }
    Ok(if key.len() == 1 {
        key.to_ascii_lowercase()
    } else {
        key.to_string()
    })
}

/// Play a validated v1 track through an OS transport; pointer and wheel steps emit actual events.
/// Expects consume only fresh complete log lines, in order. All held keys are released on failure.
///
/// # Errors
/// Transport failure, an expect timeout, invalid key names, or a total duration over `max_millis`.
pub fn run_track(host: &mut impl PhysicalHost, track: &PreparedTrack, max_millis: u64) -> Result<usize> {
    let mut held = BTreeSet::new();
    let result = run_track_inner(host, track, max_millis, &mut held);
    let mut cleanup = Ok(());
    for key in held {
        if let Err(e) = host.key(&key, false) {
            cleanup = Err(e);
        }
    }
    result.and_then(|n| cleanup.map(|()| n))
}

fn wait(host: &mut impl PhysicalHost, millis: u64, clock: &mut u64, max: u64) -> Result<()> {
    *clock = clock
        .checked_add(millis)
        .filter(|v| *v <= max)
        .ok_or_else(|| anyhow::anyhow!("physical_budget: track duration exceeded"))?;
    host.wait(millis)
}

fn press(host: &mut impl PhysicalHost, held: &mut BTreeSet<String>, target: &str) -> Result<()> {
    let key = key_name(target)?;
    if !held.contains(&key) {
        host.key(&key, true)?;
        held.insert(key);
    }
    Ok(())
}
fn release(host: &mut impl PhysicalHost, held: &mut BTreeSet<String>, target: &str) -> Result<()> {
    let key = key_name(target)?;
    if held.contains(&key) {
        host.key(&key, false)?;
        held.remove(&key);
    }
    Ok(())
}

fn run_track_inner(
    host: &mut impl PhysicalHost,
    track: &PreparedTrack,
    max: u64,
    held: &mut BTreeSet<String>,
) -> Result<usize> {
    let (mut clock, mut cursor, mut captures) = (0, 0, 0);
    for step in &track.track().steps {
        match step {
            Step::Section { .. } => {
                host.screenshot(captures)?;
                captures += 1;
            }
            Step::Note { .. } => {}
            Step::Wait { millis } => wait(host, *millis, &mut clock, max)?,
            Step::Press { target } => press(host, held, target)?,
            Step::Release { target } => release(host, held, target)?,
            Step::ReleaseAll => {
                for key in held.clone() {
                    release(host, held, &key)?;
                }
            }
            Step::Tap { target, millis } => {
                if let Some(button) = target.strip_prefix("mouse:") {
                    host.click(&mouse_button(button)?)?;
                    wait(host, *millis, &mut clock, max)?;
                } else {
                    if held.contains(&key_name(target)?) {
                        bail!("physical_key: cannot tap an already held key");
                    }
                    press(host, held, target)?;
                    wait(host, *millis, &mut clock, max)?;
                    release(host, held, target)?;
                }
            }
            Step::Hold { targets, millis } => {
                let before = held.clone();
                for target in targets {
                    press(host, held, target)?;
                }
                wait(host, *millis, &mut clock, max)?;
                for key in held.difference(&before).cloned().collect::<Vec<_>>() {
                    release(host, held, &key)?;
                }
            }
            Step::TapN {
                target,
                count,
                gap_millis,
            } => {
                let button = target.strip_prefix("mouse:").map(mouse_button).transpose()?;
                if button.is_none() && held.contains(&key_name(target)?) {
                    bail!("physical_key: cannot tap an already held key");
                }
                if *gap_millis < crate::key_track::DEFAULT_TAP_MILLIS && *count > 1 {
                    bail!("physical_params: tap intervals cannot overlap on the OS backend");
                }
                for i in 0..*count {
                    if let Some(button) = &button {
                        host.click(button)?;
                    } else {
                        press(host, held, target)?;
                    }
                    wait(host, crate::key_track::DEFAULT_TAP_MILLIS, &mut clock, max)?;
                    if button.is_none() {
                        release(host, held, target)?;
                    }
                    if i + 1 < *count {
                        wait(
                            host,
                            gap_millis.saturating_sub(crate::key_track::DEFAULT_TAP_MILLIS),
                            &mut clock,
                            max,
                        )?;
                    }
                }
            }
            Step::Mouse { dx, dy, millis } => {
                host.pointer(*dx, *dy)?;
                wait(host, *millis, &mut clock, max)?;
            }
            Step::Wheel { notches } => host.scroll(
                notches
                    .checked_mul(-15)
                    .ok_or_else(|| anyhow::anyhow!("physical_params: wheel overflow"))?,
            )?,
            Step::Expect {
                pattern,
                within_millis,
                optional,
            } => {
                let pattern = Regex::new(pattern)?;
                let deadline = clock
                    .checked_add(*within_millis)
                    .ok_or_else(|| anyhow::anyhow!("physical_budget: expect overflow"))?;
                loop {
                    let log = host.log()?;
                    if cursor > log.len() || !log.is_char_boundary(cursor) {
                        bail!("physical_log: player log was truncated");
                    }
                    let mut found = None;
                    let mut offset = cursor;
                    for line in log[cursor..].split_inclusive('\n') {
                        if !line.ends_with('\n') {
                            break;
                        }
                        offset += line.len();
                        if pattern.is_match(line) {
                            found = Some(offset);
                            break;
                        }
                    }
                    if let Some(next) = found {
                        cursor = next;
                        break;
                    }
                    if clock >= deadline {
                        if !optional {
                            bail!("physical_expect: required log pattern missed");
                        }
                        break;
                    }
                    wait(host, (deadline - clock).min(25), &mut clock, max)?;
                }
            }
        }
    }
    host.screenshot(captures)?;
    Ok(track.track().steps.len())
}

/// Hold a key until a complete log line matches, with a fixed pulse/count budget.
/// Releases the key after success and on every failure.
///
/// # Errors
/// Invalid key/pattern/budget, transport failure or no match before the step cap.
pub fn until(
    host: &mut impl PhysicalHost,
    pattern: &Regex,
    key: &str,
    pulse_millis: u64,
    max_steps: u32,
) -> Result<u32> {
    if pulse_millis == 0 || max_steps == 0 || max_steps > 10000 {
        bail!("physical_params: invalid until budget");
    }
    let key = key_name(key)?;
    let initial = host.log()?;
    let cursor = initial.rfind('\n').map_or(0, |i| i + 1);
    host.key(&key, true)?;
    let result = (|| {
        for step in 0..max_steps {
            let log = host.log()?;
            if cursor > log.len() || !log.is_char_boundary(cursor) {
                bail!("physical_log: player log was truncated");
            }
            if log[cursor..]
                .split_inclusive('\n')
                .any(|line| line.ends_with('\n') && pattern.is_match(line))
            {
                return Ok(step);
            }
            host.wait(pulse_millis)?;
        }
        bail!("physical_until: no matching log line within the step cap")
    })();
    let released = host.key(&key, false);
    result.and_then(|n| released.map(|()| n))
}

/// Walk toward a world point using fresh JSONL pose observations, bounded pulses and real pointer
/// turns. Never advances on a stale pose; no pose or goal match within the cap is failure.
///
/// # Errors
/// Invalid steering parameters, transport failure, or the goal is not reached within `max_steps`.
pub fn walk_to(
    host: &mut impl PhysicalHost,
    goal: [f64; 2],
    tolerance: f64,
    sensitivity: f64,
    pulse: u64,
    max_steps: u32,
) -> Result<u32> {
    steer(
        PlayPose {
            x: 0.,
            z: 0.,
            yaw: 0.,
        },
        goal,
        tolerance,
        sensitivity,
    )?;
    if pulse == 0 || max_steps == 0 || max_steps > 10000 {
        bail!("physical_params: invalid walk budget");
    }
    let mut previous = latest_pose(&host.log()?).map(|(line, _)| line);
    for step in 0..max_steps {
        if let Some((line, pose)) = latest_pose(&host.log()?)
            && previous.is_none_or(|p| line > p)
        {
            previous = Some(line);
            match steer(pose, goal, tolerance, sensitivity)? {
                Steering::Arrived => return Ok(step),
                Steering::Turn(dx) => host.pointer(dx, 0)?,
                Steering::Forward => {
                    host.key("w", true)?;
                    let result = host.wait(pulse);
                    let release = host.key("w", false);
                    result.and(release)?;
                    continue;
                }
            }
        }
        host.wait(pulse)?;
    }
    bail!("physical_walkto: no fresh arrival pose within the step cap")
}

/// Normalize an explicitly named pointer button for physical click steps.
///
/// # Errors
/// `physical_key` for anything other than left, middle or right (case-insensitive).
pub fn mouse_button(name: &str) -> Result<String> {
    let name = name.to_ascii_lowercase();
    if !["left", "middle", "right"].contains(&name.as_str()) {
        bail!("physical_key: mouse button must be left, middle or right");
    }
    Ok(name)
}

/// Fixed Linux evdev code for a physical key name, independent of temporary keymap allocation.
/// ASCII letters/digits, common navigation/modifier keys and F1..F12 are named; `evdev_N`
/// explicitly selects any other key code in 1..=255.
///
/// # Errors
/// `physical_key` for unknown names or codes outside the admitted range.
pub fn evdev_code(name: &str) -> Result<u32> {
    let name = key_name(name)?.to_ascii_lowercase();
    if let Some(n) = name
        .strip_prefix("evdev_")
        .and_then(|s| s.parse::<u32>().ok())
        .filter(|n| (1..=255).contains(n))
    {
        return Ok(n);
    }
    if name.len() == 1 {
        for (row, first) in [
            ("1234567890", 2),
            ("qwertyuiop", 16),
            ("asdfghjkl", 30),
            ("zxcvbnm", 44),
        ] {
            if let Some(i) = row.find(&name) {
                return Ok(first + i as u32);
            }
        }
    }
    if let Some(n) = name.strip_prefix('f').and_then(|s| s.parse::<u32>().ok()) {
        if (1..=10).contains(&n) {
            return Ok(58 + n);
        }
        if (11..=12).contains(&n) {
            return Ok(76 + n);
        }
    }
    let code = match name.as_str() {
        "escape" | "esc" => 1,
        "minus" => 12,
        "equal" => 13,
        "backspace" => 14,
        "tab" => 15,
        "bracketleft" => 26,
        "bracketright" => 27,
        "return" | "enter" => 28,
        "control_l" | "ctrl" | "controlleft" => 29,
        "shift_l" | "shift" | "shiftleft" => 42,
        "shift_r" | "shiftright" => 54,
        "alt_l" | "alt" | "altleft" => 56,
        "space" | "spacebar" => 57,
        "caps_lock" | "capslock" => 58,
        "num_lock" | "numlock" => 69,
        "control_r" | "controlright" => 97,
        "alt_r" | "altright" => 100,
        "home" => 102,
        "up" | "arrowup" => 103,
        "prior" | "pageup" => 104,
        "left" | "arrowleft" => 105,
        "right" | "arrowright" => 106,
        "end" => 107,
        "down" | "arrowdown" => 108,
        "next" | "pagedown" => 109,
        "insert" => 110,
        "delete" => 111,
        "super_l" | "metaleft" => 125,
        "super_r" | "metaright" => 126,
        _ => bail!("physical_key: unknown physical key {name}; use a named key or evdev_N"),
    };
    Ok(code)
}
