// SPDX-License-Identifier: MPL-2.0
//! The dispatcher's show-your-work hook (ADR-15799, ADR-16639; book `agents/presenter.md`).
//!
//! A desktop host mounts a presenter by inserting an [`AgentPresenter`] resource. While its
//! active flag is set, the dispatcher holds every call except `presenter.*` in arrival order and
//! asks the host, once per frame, whether the oldest held call may run
//! ([`PresenterHost::admit`]); the host answers [`Admission::Now`] after it has shown the call.
//! While the flag is clear (or no presenter is mounted) the dispatcher's only extra work is a few
//! resource lookups and atomic loads per inbox drain and one branch per call.
//!
//! The `presenter.*` methods are answered by `call`: parameter checks here, the effect in the
//! host. Without a mounted presenter they answer `presenter_not_mounted`.
//!
//! Every call may carry an optional `reason` string: why the agent makes it. The presenter
//! shows it; the dispatcher removes it from the params of methods that do not declare a
//! `reason` of their own, so handlers never see it.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use regia_app::prelude::*;
use serde_json::{Value, json};

pub use crate::method_limits::REASON_PARAM;
use crate::protocol::{self, RpcError};

/// Error code: no presenter is mounted (a headless runtime or an app without one).
pub const NOT_MOUNTED: &str = "presenter_not_mounted";
/// Error code: the presenter is off; `presenter.start` turns it on.
pub const OFF: &str = "presenter_off";
/// Error code: a speed factor outside 0.25..=1.
pub const BAD_SPEED: &str = "presenter_bad_speed";
/// Error code: a malformed `presenter.*` parameter.
pub const BAD_PARAMS: &str = "presenter_bad_params";

/// Error code: a recording is running or its file is still being written.
pub const RECORDING: &str = "presenter_recording";
/// Error code: `presenter.record_stop` with nothing recorded.
pub const NOT_RECORDING: &str = "presenter_not_recording";
/// Error code: the app was built without the video encoder.
pub const RECORD_UNAVAILABLE: &str = "presenter_record_unavailable";
/// Error code: the file to record to exists.
pub const RECORD_FILE_EXISTS: &str = "presenter_record_file_exists";
/// Error code: the recording ended without one usable picture.
pub const RECORD_NO_FRAMES: &str = "presenter_record_no_frames";
/// Error code: the file or the encoder failed (`data.reason`: the encoder's own code).
pub const RECORD_FAILED: &str = "presenter_record_failed";

/// Error code: `presenter.record_profile` names no profile there is.
pub const PROFILE_UNKNOWN: &str = "record_profile_unknown";
/// Error code: a drawn text had one of the `private` texts of `presenter.record_start`.
pub const RECORD_PRIVACY: &str = "record_privacy_violation";

/// The slowest speed factor (a quarter of real time).
pub const MIN_SPEED: f64 = 0.25;
/// The fastest speed factor (real time).
pub const MAX_SPEED: f64 = 1.0;
/// The smallest interface scale of `presenter.record_preset`, in pixels per point.
pub const MIN_RECORD_SCALE: f64 = 0.5;
/// The largest interface scale of `presenter.record_preset`, in pixels per point.
pub const MAX_RECORD_SCALE: f64 = 4.0;
/// The highest frame rate of `presenter.record_start`.
pub const MAX_RECORD_FPS: u64 = 60;
/// The frame rate of `presenter.record_start` when the call names none.
pub const DEFAULT_RECORD_FPS: u32 = 30;
/// `presenter.record_preset`'s name for the window's own size.
pub const WINDOW_PRESET: &str = "window";
/// The hint that lists the picture sizes.
pub const PRESET_NAMES: &str = "pass \"1080p\", \"1440p\", \"2160p\", \"vertical\", \"vertical_1440p\", \
                                \"vertical_2160p\" or \"window\"";
/// The shortest and longest idle time of `presenter.record_profile`, in seconds.
pub const IDLE_CURSOR_RANGE: std::ops::RangeInclusive<f64> = 0.5..=60.0;
/// The longest a recording profile may last without a call, in seconds.
pub const MAX_LEASE_S: u64 = 3600;
/// The longest hold one `presenter.record_hold` may ask for, in seconds.
pub const MAX_HOLD_S: f64 = 60.0;
/// The most `private` texts of `presenter.record_start`.
pub const MAX_PRIVATE: usize = 32;
/// The shortest `private` text, in characters: a shorter one stands in too many harmless words.
pub const MIN_PRIVATE_CHARS: usize = 3;
/// Where recordings go when `presenter.record_start` names no `path`.
const RECORD_FOLDER: &str = "recordings";
/// The most default file names tried.
const MAX_DEFAULT_NAMES: u32 = 9999;
/// The longest `presenter.caption` text, `why` or target id, in bytes.
pub const MAX_TEXT_BYTES: usize = 1024;

/// The corner of the picture the corner region sits in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CornerPlace {
    /// Top left.
    TopLeft,
    /// Top right.
    TopRight,
    /// Bottom left.
    BottomLeft,
    /// Bottom right.
    BottomRight,
}

impl CornerPlace {
    /// Every place.
    pub const ALL: [Self; 4] = [Self::TopLeft, Self::TopRight, Self::BottomLeft, Self::BottomRight];

    /// The place's name in calls and answers.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::TopLeft => "top_left",
            Self::TopRight => "top_right",
            Self::BottomLeft => "bottom_left",
            Self::BottomRight => "bottom_right",
        }
    }
}

/// An empty 16:9 region the overlay keeps free in one corner of the picture, so that something can
/// be laid over it when the recording is edited. The engine draws nothing in it but a plain plate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Corner {
    /// Which corner.
    pub at: CornerPlace,
    /// The region's width in percent of the picture's, in [`Corner::PERCENT_RANGE`].
    pub percent: u8,
}

impl Corner {
    /// The width of a region that names none.
    pub const DEFAULT_PERCENT: u8 = 25;
    /// The widths a region can have.
    pub const PERCENT_RANGE: std::ops::RangeInclusive<u8> = 10..=40;
}

/// Whether a held call may run now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admission {
    /// Run it now.
    Now,
    /// Keep holding it; the dispatcher asks again next frame.
    Later,
}

/// One held call, as the dispatcher shows it to the host.
#[derive(Clone, Copy, Debug)]
pub struct PacedCall<'a> {
    /// Arrival order; a call keeps its number while it is held.
    pub seq: u64,
    /// The method name.
    pub method: &'a str,
    /// The call's params (including `reason`, when present).
    pub params: &'a Value,
    /// The call's `reason`, when it is a string.
    pub reason: Option<&'a str>,
    /// Whether the method's schema says it changes nothing, wherever the method comes from: the
    /// built-in table, the host's extension or a registered one.
    pub reads: bool,
}

/// A `presenter.*` call, checked.
#[derive(Clone, Debug, PartialEq)]
pub enum PresenterCommand {
    /// `presenter.start`: turn on, optionally at a speed factor.
    Start {
        /// The speed factor in `MIN_SPEED..=MAX_SPEED`.
        speed: Option<f32>,
    },
    /// `presenter.stop`: turn off; every held call is released in order.
    Stop,
    /// `presenter.pause`: pause (`true`) or resume (`false`).
    Pause {
        /// Pause or resume.
        paused: bool,
    },
    /// `presenter.step`: pause, then release exactly one call.
    Step,
    /// `presenter.set_speed`: change the speed factor.
    SetSpeed {
        /// The speed factor in `MIN_SPEED..=MAX_SPEED`.
        speed: f32,
    },
    /// `presenter.caption`: show the agent's own caption.
    Caption {
        /// What the agent is doing.
        text: String,
        /// Why.
        why: Option<String>,
        /// A control id to highlight.
        target: Option<String>,
        /// The corner region from now on: `Some(None)` hides it, `None` leaves it as it is.
        corner: Option<Option<Corner>>,
    },
    /// `presenter.record_preset`: the size to draw and record at.
    RecordPreset {
        /// The preset's name; `None` goes back to the window's own size.
        preset: Option<String>,
        /// Pixels per point, in `MIN_RECORD_SCALE..=MAX_RECORD_SCALE`.
        scale: f32,
    },
    /// `presenter.record_start`: record to a file.
    RecordStart {
        /// The file, inside the project.
        file: PathBuf,
        /// The file as the answers name it: project-relative.
        shown: String,
        /// The project folder.
        project: PathBuf,
        /// Frames per second, 1 to `MAX_RECORD_FPS`.
        fps: u32,
        /// Texts that must not be seen; never part of an answer.
        private: Vec<String>,
    },
    /// `presenter.record_profile`: how the app looks while a tutorial is recorded; `None` ends
    /// the profile in force.
    RecordProfile(Option<ProfileParams>),
    /// `presenter.record_hold`: keep recording without a call.
    RecordHold {
        /// Seconds more, 0 to `MAX_HOLD_S`.
        seconds: f64,
    },
    /// `presenter.record_stop`: end the recording, or ask how far its file is.
    RecordStop,
}

/// What `presenter.record_profile` asks for.
#[derive(Clone, Debug, PartialEq)]
pub struct ProfileParams {
    /// The profile's name.
    pub name: String,
    /// The picture size's name.
    pub preset: String,
    /// Show the keys of each call.
    pub key_display: bool,
    /// Show the caption card.
    pub captions: bool,
    /// Hide the pointer this long after it last moved, in `IDLE_CURSOR_RANGE`.
    pub idle_cursor_s: f32,
    /// End the profile after this long without a call, 1 to `MAX_LEASE_S`.
    pub lease_s: u64,
}

/// The presenter a desktop host mounts.
pub trait PresenterHost: Send + Sync + 'static {
    /// Whether the oldest held call may run now. Called at most once per frame per call, on the
    /// app thread; must not block.
    fn admit(&self, call: &PacedCall<'_>) -> Admission;
    /// Applies a checked `presenter.*` command and answers the presenter's state
    /// (`{ on, paused, speed }` plus command-specific keys).
    fn command(&self, command: PresenterCommand) -> Result<Value, RpcError>;
}

/// The mounted presenter: the host and the flag that turns pacing on. The host owns the flag
/// (its own controls can turn it off).
#[derive(Resource, Clone)]
pub struct AgentPresenter {
    active: Arc<AtomicBool>,
    host: Arc<dyn PresenterHost>,
}

impl AgentPresenter {
    /// Mounts `host`; calls are held while `active` is set.
    pub fn new(active: Arc<AtomicBool>, host: Arc<dyn PresenterHost>) -> Self {
        Self { active, host }
    }

    /// Whether calls are being held (one atomic load).
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    /// The host.
    pub fn host(&self) -> &dyn PresenterHost {
        self.host.as_ref()
    }
}

/// Whether `method` bypasses the held queue (the presenter's own controls).
pub(crate) fn is_presenter_method(method: &str) -> bool {
    method.starts_with("presenter.")
}

/// The call's `reason`, when it is a string.
pub fn reason_of(params: &Value) -> Option<&str> {
    params.get(REASON_PARAM).and_then(Value::as_str)
}

/// One held entry, kept in arrival order.
pub(crate) struct Held<T> {
    pub(crate) seq: u64,
    pub(crate) entry: T,
}

/// A call held for a trusted host's own listener (`dispatch::next_hosted_request`), apart from the
/// scoped listener's queue: the host dispatches it with its own guard.
pub(crate) struct HostedInbound(pub(crate) crate::scope::ScopedInbound);

/// The number of the next held call. One counter serves every queue: the presenter tells calls
/// apart by number, and two queues can hold calls at the same time.
static NEXT_SEQ: AtomicU64 = AtomicU64::new(0);

/// The calls held while the presenter is on, in arrival order. Present only once a call has
/// been held.
#[derive(Resource)]
pub(crate) struct HeldCalls<T: Send + Sync + 'static> {
    pub(crate) held: VecDeque<Held<T>>,
}

impl<T: Send + Sync + 'static> Default for HeldCalls<T> {
    fn default() -> Self {
        Self {
            held: VecDeque::new(),
        }
    }
}

impl<T: Send + Sync + 'static> HeldCalls<T> {
    /// Appends `entry`; answers its sequence number.
    pub(crate) fn push(&mut self, entry: T) -> u64 {
        let seq = NEXT_SEQ.fetch_add(1, Ordering::Relaxed);
        self.held.push_back(Held { seq, entry });
        seq
    }
}

/// The number of the oldest call held in any queue.
pub(crate) fn oldest_held(world: &World) -> Option<u64> {
    fn front<T: Send + Sync + 'static>(world: &World) -> Option<u64> {
        world
            .get_resource::<HeldCalls<T>>()?
            .held
            .front()
            .map(|held| held.seq)
    }
    [
        front::<crate::server::Inbound>(world),
        front::<crate::scope::ScopedInbound>(world),
        front::<HostedInbound>(world),
    ]
    .into_iter()
    .flatten()
    .min()
}

/// How many calls are held (the master, scoped and hosted queues), for the `presenter.*` answers.
pub(crate) fn held_count(world: &World) -> usize {
    world
        .get_resource::<HeldCalls<crate::server::Inbound>>()
        .map_or(0, |q| q.held.len())
        + world
            .get_resource::<HeldCalls<crate::scope::ScopedInbound>>()
            .map_or(0, |q| q.held.len())
        + world
            .get_resource::<HeldCalls<HostedInbound>>()
            .map_or(0, |q| q.held.len())
}

fn bad_params(message: impl Into<String>, hint: &str) -> RpcError {
    RpcError::new(protocol::INVALID_PARAMS, BAD_PARAMS, message, hint)
}

fn speed_param(params: &Value, required: bool) -> Result<Option<f32>, RpcError> {
    match params.get("speed") {
        None | Some(Value::Null) if !required => Ok(None),
        None | Some(Value::Null) => Err(bad_params(
            "`speed` is required",
            "pass a speed factor from 0.25 (a quarter of real time) to 1 (real time)",
        )),
        Some(value) => {
            let Some(speed) = value.as_f64() else {
                return Err(bad_params(
                    "`speed` must be a number",
                    "pass a number from 0.25 to 1",
                ));
            };
            if !(MIN_SPEED..=MAX_SPEED).contains(&speed) {
                return Err(RpcError::new(
                    protocol::INVALID_PARAMS,
                    BAD_SPEED,
                    format!("speed {speed} is outside 0.25..=1"),
                    "pass a speed factor from 0.25 (a quarter of real time) to 1 (real time)",
                ));
            }
            Ok(Some(speed as f32))
        }
    }
}

fn text_param(params: &Value, key: &str, required: bool) -> Result<Option<String>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) if !required => Ok(None),
        None | Some(Value::Null) => Err(bad_params(
            format!("`{key}` is required"),
            "presenter.caption needs `text`: what the agent is doing",
        )),
        Some(Value::String(text)) if text.len() > MAX_TEXT_BYTES => Err(bad_params(
            format!("`{key}` is longer than {MAX_TEXT_BYTES} bytes"),
            "keep captions to one short line",
        )),
        Some(Value::String(text)) if required && text.trim().is_empty() => Err(bad_params(
            format!("`{key}` is empty"),
            "presenter.caption needs `text`: what the agent is doing",
        )),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(bad_params(format!("`{key}` must be a string"), "pass a string")),
    }
}

/// `presenter.caption`'s `corner`: absent leaves the region as it is, null hides it and an object
/// shows or moves it.
fn corner_param(params: &Value) -> Result<Option<Option<Corner>>, RpcError> {
    const HINT: &str = "pass { \"at\": \"bottom_right\", \"percent\": 25 }, or null to hide it; `at` is \
                        top_left, top_right, bottom_left or bottom_right and `percent` 10 to 40";
    let object = match params.get("corner") {
        None => return Ok(None),
        Some(Value::Null) => return Ok(Some(None)),
        Some(Value::Object(object)) => object,
        Some(_) => return Err(bad_params("`corner` must be an object or null", HINT)),
    };
    if let Some(key) = object
        .keys()
        .find(|key| !matches!(key.as_str(), "at" | "percent"))
    {
        return Err(bad_params(format!("`corner` has no key `{key}`"), HINT));
    }
    let at = object
        .get("at")
        .and_then(Value::as_str)
        .and_then(|name| CornerPlace::ALL.into_iter().find(|at| at.name() == name))
        .ok_or_else(|| bad_params("`corner.at` must name a corner", HINT))?;
    let percent = match object.get("percent") {
        None => Corner::DEFAULT_PERCENT,
        Some(value) => value
            .as_u64()
            .and_then(|percent| u8::try_from(percent).ok())
            .filter(|percent| Corner::PERCENT_RANGE.contains(percent))
            .ok_or_else(|| bad_params("`corner.percent` must be a whole number from 10 to 40", HINT))?,
    };
    Ok(Some(Some(Corner { at, percent })))
}

/// Checks `presenter.record_preset`'s params.
fn record_preset(params: &Value) -> Result<PresenterCommand, RpcError> {
    let preset = match params.get("preset") {
        None | Some(Value::Null) => return Err(bad_params("`preset` is required", PRESET_NAMES)),
        Some(Value::String(name)) if name == WINDOW_PRESET => None,
        Some(Value::String(name)) => Some(name.clone()),
        Some(_) => return Err(bad_params("`preset` must be a string", PRESET_NAMES)),
    };
    let scale = match params.get("scale") {
        None | Some(Value::Null) => 1.0,
        Some(value) => value
            .as_f64()
            .filter(|scale| (MIN_RECORD_SCALE..=MAX_RECORD_SCALE).contains(scale))
            .ok_or_else(|| {
                bad_params(
                    "`scale` must be a number from 0.5 to 4",
                    "2 doubles the interface's size",
                )
            })?,
    };
    Ok(PresenterCommand::RecordPreset {
        preset,
        scale: scale as f32,
    })
}

fn flag(params: &Value, key: &str) -> Result<bool, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(true),
        Some(Value::Bool(on)) => Ok(*on),
        Some(_) => Err(bad_params(
            format!("`{key}` must be a boolean"),
            "leave it out for true",
        )),
    }
}

/// Checks `presenter.record_profile`'s params.
fn record_profile(params: &Value) -> Result<PresenterCommand, RpcError> {
    let name = match params.get("profile") {
        Some(Value::Null) => return Ok(PresenterCommand::RecordProfile(None)),
        Some(Value::String(name)) => name.clone(),
        _ => {
            return Err(bad_params(
                "`profile` must be a string or null",
                "pass \"tutorial\", or null to end the profile in force",
            ));
        }
    };
    let preset = match params.get("preset") {
        None | Some(Value::Null) => "1080p".to_owned(),
        Some(Value::String(preset)) if preset != WINDOW_PRESET => preset.clone(),
        Some(_) => return Err(bad_params("`preset` must be a picture size", PRESET_NAMES)),
    };
    let idle_cursor_s = match params.get("idle_cursor_s") {
        None | Some(Value::Null) => 2.0,
        Some(value) => value
            .as_f64()
            .filter(|seconds| IDLE_CURSOR_RANGE.contains(seconds))
            .ok_or_else(|| {
                bad_params(
                    "`idle_cursor_s` must be a number from 0.5 to 60",
                    "leave it out for 2",
                )
            })?,
    };
    let lease_s = match params.get("lease_s") {
        None | Some(Value::Null) => 120,
        Some(value) => value
            .as_u64()
            .filter(|seconds| (1..=MAX_LEASE_S).contains(seconds))
            .ok_or_else(|| {
                bad_params(
                    "`lease_s` must be a whole number from 1 to 3600",
                    "leave it out for 120",
                )
            })?,
    };
    Ok(PresenterCommand::RecordProfile(Some(ProfileParams {
        name,
        preset,
        key_display: flag(params, "key_display")?,
        captions: flag(params, "captions")?,
        idle_cursor_s: idle_cursor_s as f32,
        lease_s,
    })))
}

/// Checks `presenter.record_hold`'s params.
fn record_hold(params: &Value) -> Result<PresenterCommand, RpcError> {
    let seconds = match params.get("seconds") {
        None | Some(Value::Null) => 0.0,
        Some(value) => value
            .as_f64()
            .filter(|seconds| (0.0..=MAX_HOLD_S).contains(seconds))
            .ok_or_else(|| {
                bad_params(
                    "`seconds` must be a number from 0 to 60",
                    "leave it out to ask how long the hold still is",
                )
            })?,
    };
    Ok(PresenterCommand::RecordHold { seconds })
}

/// The `private` texts of `presenter.record_start`. An error names the rule, never the text.
fn private_texts(params: &Value) -> Result<Vec<String>, RpcError> {
    let wrong = || {
        bad_params(
            "`private` must be a list of at most 32 strings of 3 to 1024 bytes",
            "pass the names and paths that must not be seen in the video",
        )
    };
    match params.get("private") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(texts)) if texts.len() <= MAX_PRIVATE => texts
            .iter()
            .map(|text| {
                text.as_str()
                    .filter(|text| {
                        text.trim().chars().count() >= MIN_PRIVATE_CHARS && text.len() <= MAX_TEXT_BYTES
                    })
                    .map(str::to_owned)
                    .ok_or_else(wrong)
            })
            .collect(),
        Some(_) => Err(wrong()),
    }
}

/// Checks `presenter.record_start`'s params and resolves its file under the project.
fn record_start(world: &World, params: &Value) -> Result<PresenterCommand, RpcError> {
    let fps = match params.get("fps") {
        None | Some(Value::Null) => DEFAULT_RECORD_FPS,
        Some(value) => value
            .as_u64()
            .filter(|fps| (1..=MAX_RECORD_FPS).contains(fps))
            .and_then(|fps| u32::try_from(fps).ok())
            .ok_or_else(|| bad_params("`fps` must be a whole number from 1 to 60", "leave it out for 30"))?,
    };
    let private = private_texts(params)?;
    let project = crate::req_path::project_root(world);
    let (shown, file) = match params.get("path") {
        None | Some(Value::Null) => default_record_file(&project)?,
        Some(Value::String(path)) => {
            let shown = path.replace('\\', "/");
            if !shown.to_ascii_lowercase().ends_with(".webm") {
                return Err(bad_params(
                    "`path` must end in .webm",
                    "for example recordings/tour.webm",
                ));
            }
            let file = crate::req_path::project_path_in(&project, "path", path)?;
            (shown, file)
        }
        Some(_) => {
            return Err(bad_params(
                "`path` must be a string",
                "pass a project-relative path",
            ));
        }
    };
    Ok(PresenterCommand::RecordStart {
        file,
        shown,
        project,
        fps,
        private,
    })
}

/// The first `recordings/recording-<n>.webm` that does not exist.
fn default_record_file(project: &std::path::Path) -> Result<(String, PathBuf), RpcError> {
    for n in 1..=MAX_DEFAULT_NAMES {
        let shown = format!("{RECORD_FOLDER}/recording-{n}.webm");
        let file = crate::req_path::project_path_in(project, "path", &shown)?;
        if !file.exists() {
            return Ok((shown, file));
        }
    }
    Err(RpcError::new(
        protocol::INVALID_PARAMS,
        RECORD_FILE_EXISTS,
        format!("{RECORD_FOLDER} has no free default name left"),
        "pass `path`, or move old recordings away",
    ))
}

/// Checks the params of `presenter.<name>` and builds the command. `presenter.record_start` also
/// needs the world's project folder, so [`call`] builds that one.
pub(crate) fn parse(method: &str, params: &Value) -> Result<PresenterCommand, RpcError> {
    Ok(match method {
        "presenter.start" => PresenterCommand::Start {
            speed: speed_param(params, false)?,
        },
        "presenter.stop" => PresenterCommand::Stop,
        "presenter.pause" => {
            let paused = match params.get("paused") {
                None | Some(Value::Null) => true,
                Some(Value::Bool(paused)) => *paused,
                Some(_) => {
                    return Err(bad_params(
                        "`paused` must be a boolean",
                        "pass true to pause or false to resume",
                    ));
                }
            };
            PresenterCommand::Pause { paused }
        }
        "presenter.step" => PresenterCommand::Step,
        "presenter.set_speed" => PresenterCommand::SetSpeed {
            speed: speed_param(params, true)?.unwrap_or(1.0),
        },
        "presenter.caption" => PresenterCommand::Caption {
            text: text_param(params, "text", true)?.unwrap_or_default(),
            why: text_param(params, "why", false)?,
            target: text_param(params, "target", false)?,
            corner: corner_param(params)?,
        },
        "presenter.record_preset" => record_preset(params)?,
        "presenter.record_profile" => record_profile(params)?,
        "presenter.record_hold" => record_hold(params)?,
        "presenter.record_stop" => PresenterCommand::RecordStop,
        other => {
            return Err(RpcError::not_found(
                format!("no presenter method {other}"),
                "agent.find_tool lists every method",
            ));
        }
    })
}

/// Whether a call is held for the presenter, in any queue: a host that draws frames only when
/// there is something to show asks this.
pub fn is_holding(world: &World) -> bool {
    held_count(world) > 0
}

/// Answers a `presenter.*` call: checks its params, hands the command to the mounted host and
/// adds the number of held calls (`held`) to the answer.
pub(crate) fn call(world: &mut World, method: &str, params: &Value) -> Result<Value, RpcError> {
    let command = if method == "presenter.record_start" {
        record_start(world, params)?
    } else {
        parse(method, params)?
    };
    let Some(presenter) = world.get_resource::<AgentPresenter>().cloned() else {
        return Err(RpcError::new(
            protocol::UNSUPPORTED,
            NOT_MOUNTED,
            "no presenter is mounted in this app",
            "presenter.* needs a desktop app that mounts the presenter (book: agents/presenter.md, Mounting)",
        ));
    };
    let mut answer = presenter.host().command(command)?;
    if let Value::Object(map) = &mut answer {
        map.insert("held".into(), json!(held_count(world)));
    }
    Ok(answer)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data_code(error: &RpcError) -> Option<String> {
        error
            .data
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    }

    #[test]
    fn parses_every_presenter_method() {
        assert_eq!(
            parse("presenter.start", &json!({})).ok(),
            Some(PresenterCommand::Start { speed: None })
        );
        assert_eq!(
            parse("presenter.start", &json!({ "speed": 0.5 })).ok(),
            Some(PresenterCommand::Start { speed: Some(0.5) })
        );
        assert_eq!(
            parse("presenter.stop", &json!({})).ok(),
            Some(PresenterCommand::Stop)
        );
        assert_eq!(
            parse("presenter.pause", &json!({})).ok(),
            Some(PresenterCommand::Pause { paused: true })
        );
        assert_eq!(
            parse("presenter.pause", &json!({ "paused": false })).ok(),
            Some(PresenterCommand::Pause { paused: false })
        );
        assert_eq!(
            parse("presenter.step", &json!({})).ok(),
            Some(PresenterCommand::Step)
        );
        assert_eq!(
            parse("presenter.set_speed", &json!({ "speed": 0.25 })).ok(),
            Some(PresenterCommand::SetSpeed { speed: 0.25 })
        );
        assert_eq!(
            parse(
                "presenter.caption",
                &json!({ "text": "Open the level", "why": "to place the lights", "target": "file.open" })
            )
            .ok(),
            Some(PresenterCommand::Caption {
                text: "Open the level".into(),
                why: Some("to place the lights".into()),
                target: Some("file.open".into()),
                corner: None,
            })
        );
    }

    #[test]
    fn a_caption_shows_moves_and_hides_the_corner_region() {
        let corner = |params: Value| match parse("presenter.caption", &params) {
            Ok(PresenterCommand::Caption { corner, .. }) => corner,
            other => panic!("not a caption: {other:?}"),
        };
        assert_eq!(corner(json!({ "text": "a" })), None);
        assert_eq!(corner(json!({ "text": "a", "corner": null })), Some(None));
        assert_eq!(
            corner(json!({ "text": "a", "corner": { "at": "top_left" } })),
            Some(Some(Corner {
                at: CornerPlace::TopLeft,
                percent: Corner::DEFAULT_PERCENT
            }))
        );
        assert_eq!(
            corner(json!({ "text": "a", "corner": { "at": "bottom_right", "percent": 30 } })),
            Some(Some(Corner {
                at: CornerPlace::BottomRight,
                percent: 30
            }))
        );
    }

    #[test]
    fn refuses_bad_params_with_their_codes() {
        for speed in [json!(0.1), json!(1.5), json!(-1)] {
            let error = parse("presenter.set_speed", &json!({ "speed": speed })).expect_err("out of range");
            assert_eq!(data_code(&error).as_deref(), Some(BAD_SPEED));
        }
        let cases = [
            ("presenter.set_speed", json!({})),
            ("presenter.set_speed", json!({ "speed": "fast" })),
            ("presenter.pause", json!({ "paused": "yes" })),
            ("presenter.caption", json!({})),
            ("presenter.caption", json!({ "text": "  " })),
            ("presenter.caption", json!({ "text": 3 })),
            ("presenter.caption", json!({ "text": "a", "corner": "top_left" })),
            ("presenter.caption", json!({ "text": "a", "corner": {} })),
            (
                "presenter.caption",
                json!({ "text": "a", "corner": { "at": "middle" } }),
            ),
            (
                "presenter.caption",
                json!({ "text": "a", "corner": { "at": "top_left", "percent": 41 } }),
            ),
            (
                "presenter.caption",
                json!({ "text": "a", "corner": { "at": "top_left", "size": 20 } }),
            ),
            (
                "presenter.caption",
                json!({ "text": "x".repeat(MAX_TEXT_BYTES + 1) }),
            ),
        ];
        for (method, params) in cases {
            let error = parse(method, &params).expect_err("bad params");
            assert_eq!(
                data_code(&error).as_deref(),
                Some(BAD_PARAMS),
                "{method} {params}"
            );
        }
    }

    #[test]
    fn record_preset_is_checked() {
        assert_eq!(
            parse(
                "presenter.record_preset",
                &json!({ "preset": "vertical", "scale": 2 })
            )
            .ok(),
            Some(PresenterCommand::RecordPreset {
                preset: Some("vertical".into()),
                scale: 2.0
            })
        );
        assert_eq!(
            parse("presenter.record_preset", &json!({ "preset": "window" })).ok(),
            Some(PresenterCommand::RecordPreset {
                preset: None,
                scale: 1.0
            })
        );
        for params in [
            json!({}),
            json!({ "preset": 1080 }),
            json!({ "preset": "1080p", "scale": 0.4 }),
            json!({ "preset": "1080p", "scale": 5 }),
            json!({ "preset": "1080p", "scale": "big" }),
        ] {
            let error = parse("presenter.record_preset", &params).expect_err("bad params");
            assert_eq!(data_code(&error).as_deref(), Some(BAD_PARAMS), "{params}");
        }
    }

    #[test]
    fn a_recording_profile_has_defaults_and_limits() {
        let parse = |params: Value| parse("presenter.record_profile", &params);
        assert_eq!(
            parse(json!({ "profile": null })),
            Ok(PresenterCommand::RecordProfile(None))
        );
        let defaults = ProfileParams {
            name: "tutorial".into(),
            preset: "1080p".into(),
            key_display: true,
            captions: true,
            idle_cursor_s: 2.0,
            lease_s: 120,
        };
        assert_eq!(
            parse(json!({ "profile": "tutorial" })),
            Ok(PresenterCommand::RecordProfile(Some(defaults)))
        );
        let all = json!({
            "profile": "tutorial", "preset": "vertical", "key_display": false, "captions": false,
            "idle_cursor_s": 0.5, "lease_s": 3600
        });
        assert_eq!(
            parse(all),
            Ok(PresenterCommand::RecordProfile(Some(ProfileParams {
                name: "tutorial".into(),
                preset: "vertical".into(),
                key_display: false,
                captions: false,
                idle_cursor_s: 0.5,
                lease_s: 3600,
            })))
        );
        for params in [
            json!({}),
            json!({ "profile": 1 }),
            json!({ "profile": "tutorial", "preset": "window" }),
            json!({ "profile": "tutorial", "preset": 1080 }),
            json!({ "profile": "tutorial", "key_display": "yes" }),
            json!({ "profile": "tutorial", "captions": 0 }),
            json!({ "profile": "tutorial", "idle_cursor_s": 0.4 }),
            json!({ "profile": "tutorial", "idle_cursor_s": 61 }),
            json!({ "profile": "tutorial", "lease_s": 0 }),
            json!({ "profile": "tutorial", "lease_s": 1.5 }),
            json!({ "profile": "tutorial", "lease_s": 3601 }),
        ] {
            let error = parse(params.clone()).expect_err("bad params");
            assert_eq!(data_code(&error).as_deref(), Some(BAD_PARAMS), "{params}");
        }
    }

    #[test]
    fn a_hold_is_up_to_a_minute() {
        let hold = |params: Value| parse("presenter.record_hold", &params);
        assert_eq!(hold(json!({})), Ok(PresenterCommand::RecordHold { seconds: 0.0 }));
        assert_eq!(
            hold(json!({ "seconds": 2.5 })),
            Ok(PresenterCommand::RecordHold { seconds: 2.5 })
        );
        for seconds in [json!(-1), json!(60.5), json!("2")] {
            let error = hold(json!({ "seconds": seconds })).expect_err("bad params");
            assert_eq!(data_code(&error).as_deref(), Some(BAD_PARAMS), "{seconds}");
        }
    }

    #[test]
    fn private_texts_are_checked_and_never_named_in_the_error() {
        assert_eq!(private_texts(&json!({})), Ok(Vec::new()));
        assert_eq!(
            private_texts(&json!({ "private": ["/home/ada", "ada-desk"] })),
            Ok(vec!["/home/ada".to_owned(), "ada-desk".to_owned()])
        );
        for private in [
            json!("ada-desk"),
            json!(["ada-desk", 3]),
            json!(["ada-desk", "  a "]),
            json!(["ada-desk", "x".repeat(MAX_TEXT_BYTES + 1)]),
            json!(vec!["ada-desk"; MAX_PRIVATE + 1]),
        ] {
            let error = private_texts(&json!({ "private": private })).expect_err("bad params");
            assert_eq!(data_code(&error).as_deref(), Some(BAD_PARAMS));
            assert!(!format!("{error:?}").contains("ada-desk"), "{error:?}");
        }
    }

    /// A host that only answers what it was asked.
    struct Echo;

    impl PresenterHost for Echo {
        fn admit(&self, _call: &PacedCall<'_>) -> Admission {
            Admission::Now
        }

        fn command(&self, command: PresenterCommand) -> Result<Value, RpcError> {
            Ok(match command {
                PresenterCommand::RecordStart {
                    file,
                    shown,
                    project,
                    fps,
                    private,
                } => json!({
                    "inside": file.starts_with(&project), "shown": shown, "fps": fps,
                    "private": private.len()
                }),
                other => json!({ "command": format!("{other:?}") }),
            })
        }
    }

    #[test]
    fn record_start_stays_inside_the_project() {
        let project = regia_test_utils::TempDir::new("presenter-record");
        let mut world = World::new();
        world.insert_resource(crate::AgentSettings {
            project_dir: Some(project.path().to_path_buf()),
        });
        world.insert_resource(AgentPresenter::new(Arc::default(), Arc::new(Echo)));
        let mut start = |params: Value| call(&mut world, "presenter.record_start", &params);

        let answer = start(json!({ "path": "clips/tour.webm", "fps": 24 })).expect("inside");
        assert_eq!(
            answer,
            json!({ "inside": true, "shown": "clips/tour.webm", "fps": 24, "private": 0, "held": 0 })
        );

        let answer = start(json!({})).expect("default name");
        assert_eq!(answer["shown"], json!("recordings/recording-1.webm"));
        assert_eq!(answer["fps"], json!(30));
        std::fs::create_dir(project.path().join("recordings")).expect("folder");
        std::fs::write(project.path().join("recordings/recording-1.webm"), b"old").expect("old file");
        let answer = start(json!({})).expect("next default name");
        assert_eq!(answer["shown"], json!("recordings/recording-2.webm"));

        for path in ["../out.webm", "/out.webm", "a/../../out.webm"] {
            let error = start(json!({ "path": path })).expect_err("outside");
            let reason = error.data.as_ref().and_then(|data| data["reason"].as_str());
            assert_eq!(reason, Some("path_outside_project"), "{path}");
        }
        for params in [
            json!({ "path": "clips/tour.mp4" }),
            json!({ "path": 3 }),
            json!({ "fps": 0 }),
            json!({ "fps": 61 }),
            json!({ "fps": 29.97 }),
        ] {
            let error = start(params.clone()).expect_err("bad params");
            assert_eq!(data_code(&error).as_deref(), Some(BAD_PARAMS), "{params}");
        }
    }

    #[test]
    fn reason_is_read_only_when_a_string() {
        assert_eq!(reason_of(&json!({ "reason": "why" })), Some("why"));
        assert_eq!(reason_of(&json!({ "reason": 3 })), None);
        assert_eq!(reason_of(&json!({})), None);
    }
}
