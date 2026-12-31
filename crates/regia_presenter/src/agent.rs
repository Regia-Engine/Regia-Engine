// SPDX-License-Identifier: MPL-2.0
//! Plugs a [`Presenter`] into the agent dispatcher (`regia_agent::presenter`).
//!
//! [`agent_presenter`] makes the resource a host inserts into its agent world. The dispatcher
//! then holds every call except `presenter.*` while the presenter is on, and asks it once per
//! frame whether the oldest held call may run; the `presenter.*` methods reach
//! [`Presenter`]'s controls through the same adapter.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use regia_agent::presenter::{
    self as hook, AgentPresenter, PacedCall, PresenterCommand, PresenterHost, ProfileParams,
};
use regia_agent::protocol::{self, RpcError};
use serde_json::{Map, Value, json};

use crate::record::{RecordError, RecordPreset, RecordProfile, RecordRequest, RecordStatus, RecordView};
use crate::{Admission, Call, Corner, CornerPlace, Presenter, StageError};

/// How one call is shown.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Shown {
    /// The caption; `None` = the method name.
    pub what: Option<String>,
    /// The control ids that lead to the call's control, outermost opener first (see
    /// [`Call::route`]). Empty = a background step.
    pub route: Vec<String>,
    /// The key chord that does the same by hand.
    pub keys: Option<String>,
}

/// Maps a call (method, params) to its caption and UI route. Asked once per call, when the call's
/// step begins.
pub type RouteResolver = Arc<dyn Fn(&str, &Value) -> Shown + Send + Sync>;

/// The resolver used when a host gives none: a call's control is the one registered under the
/// method's own name (for example a toolbar button registered as `scene.save`).
pub fn method_name_route(method: &str, _params: &Value) -> Shown {
    Shown {
        what: None,
        route: vec![method.to_owned()],
        keys: None,
    }
}

/// The dispatcher resource for `presenter`. `resolver` maps calls to UI routes (default:
/// [`method_name_route`]).
pub fn agent_presenter(presenter: &Presenter, resolver: Option<RouteResolver>) -> AgentPresenter {
    let host = Host {
        presenter: presenter.clone(),
        resolver: resolver.unwrap_or_else(|| Arc::new(method_name_route)),
        last: Mutex::new(None),
    };
    AgentPresenter::new(presenter.active_flag(), Arc::new(host))
}

struct Host {
    presenter: Presenter,
    resolver: RouteResolver,
    /// The last call that was let through while the presenter was on.
    last: Mutex<Option<(String, Value)>>,
}

impl Host {
    /// Whether `call` asks again what the call before it asked: a poll. Shown each time, a wait for
    /// a level to load would fill the picture with one line, for a time that depends on the disk.
    fn is_poll(&self, call: &PacedCall<'_>) -> bool {
        let last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
        call.reads
            && last
                .as_ref()
                .is_some_and(|(method, params)| method == call.method && params == call.params)
    }
}

fn stage_error(error: StageError) -> RpcError {
    match error {
        StageError::Off => RpcError::new(
            protocol::UNSUPPORTED,
            hook::OFF,
            "the presenter is off",
            "call presenter.start first",
        ),
        StageError::BadSpeed => RpcError::new(
            protocol::INVALID_PARAMS,
            hook::BAD_SPEED,
            "the speed factor is outside 0.25..=1",
            "pass a speed factor from 0.25 (a quarter of real time) to 1 (real time)",
        ),
    }
}

fn record_error(error: RecordError) -> RpcError {
    let (kind, code, message, hint) = match error {
        RecordError::Off => return stage_error(StageError::Off),
        RecordError::Unavailable => (
            protocol::UNSUPPORTED,
            hook::RECORD_UNAVAILABLE,
            "this app was built without the video encoder".to_owned(),
            "build it with regia_presenter's `record` feature",
        ),
        RecordError::Busy => (
            protocol::UNSUPPORTED,
            hook::RECORDING,
            "a recording is running or still being written".to_owned(),
            "call presenter.record_stop until record.state is \"saved\"",
        ),
        RecordError::NotRecording => (
            protocol::UNSUPPORTED,
            hook::NOT_RECORDING,
            "nothing was recorded".to_owned(),
            "call presenter.record_start first",
        ),
        RecordError::BadScale => (
            protocol::INVALID_PARAMS,
            hook::BAD_PARAMS,
            "`scale` is outside 0.5..=4".to_owned(),
            "2 doubles the interface's size",
        ),
        RecordError::BadFps => (
            protocol::INVALID_PARAMS,
            hook::BAD_PARAMS,
            "`fps` is outside 1..=60".to_owned(),
            "leave it out for 30",
        ),
        RecordError::FileExists => (
            protocol::INVALID_PARAMS,
            hook::RECORD_FILE_EXISTS,
            "the file exists".to_owned(),
            "pass another `path`, or leave it out for the next free name",
        ),
        RecordError::Private => (
            protocol::UNSUPPORTED,
            hook::RECORD_PRIVACY,
            "a drawn text had one of the `private` texts of presenter.record_start; the file was removed"
                .to_owned(),
            "find where the app or the script shows it, change that, and record again",
        ),
        RecordError::NoFrames { wrong_size } => {
            let mut error = RpcError::new(
                protocol::UNSUPPORTED,
                hook::RECORD_NO_FRAMES,
                format!("no picture was recorded; {wrong_size} had another size than the preset"),
                "record for longer, and use a preset that fits the display or \"window\"",
            );
            add_data(&mut error, "wrong_size", json!(wrong_size));
            return error;
        }
        RecordError::Failed { code, message } => {
            let mut error = RpcError::new(
                protocol::INTERNAL_ERROR,
                hook::RECORD_FAILED,
                message,
                "check the free disk space and that the project folder can be written",
            );
            add_data(&mut error, "reason", json!(code));
            return error;
        }
    };
    RpcError::new(kind, code, message, hint)
}

fn add_data(error: &mut RpcError, key: &str, value: Value) {
    if let Some(Value::Object(data)) = &mut error.data {
        data.insert(key.into(), value);
    }
}

fn record_json(status: &RecordStatus) -> Value {
    json!({
        "state": status.state.name(),
        "path": status.path,
        "fps": status.fps,
        "width": status.size.0,
        "height": status.size.1,
        "frames": status.frames,
        "captured": status.captured,
        "dropped": status.dropped,
        "wrong_size": status.wrong_size,
        "repeated": status.repeated,
        "bytes": status.bytes,
    })
}

fn view_json(view: RecordView) -> Value {
    let (width, height) = view.pixels();
    json!({ "preset": view.preset.name(), "width": width, "height": height, "scale": view.scale })
}

/// The view a `presenter.record_preset` call names.
fn record_view(preset: Option<&str>, scale: f32) -> Result<Option<RecordView>, RpcError> {
    let Some(name) = preset else {
        return Ok(None);
    };
    let Some(preset) = RecordPreset::from_name(name) else {
        return Err(RpcError::new(
            protocol::INVALID_PARAMS,
            hook::BAD_PARAMS,
            "`preset` is not a known size",
            hook::PRESET_NAMES,
        ));
    };
    Ok(Some(RecordView { preset, scale }))
}

/// The profile a `presenter.record_profile` call asks for.
fn record_profile(asked: &ProfileParams) -> Result<RecordProfile, RpcError> {
    let preset = match record_view(Some(&asked.preset), 1.0)? {
        Some(view) => view.preset,
        None => RecordPreset::P1080,
    };
    let Some(mut profile) = RecordProfile::named(&asked.name, preset) else {
        return Err(RpcError::new(
            protocol::INVALID_PARAMS,
            hook::PROFILE_UNKNOWN,
            "`profile` is not a recording profile",
            "pass \"tutorial\", or null to end the one in force",
        ));
    };
    profile.overlay.keys = asked.key_display;
    profile.overlay.captions = asked.captions;
    profile.overlay.idle_pointer_s = Some(asked.idle_cursor_s);
    profile.lease = Duration::from_secs(asked.lease_s);
    Ok(profile)
}

fn profile_json(profile: &RecordProfile) -> Value {
    json!({
        "name": profile.name,
        "view": view_json(profile.view()),
        "key_display": profile.overlay.keys,
        "captions": profile.overlay.captions,
        "idle_cursor_s": profile.overlay.idle_pointer_s,
        "lease_s": profile.lease.as_secs(),
    })
}

impl Host {
    fn state(&self) -> Value {
        let (paused, speed) = self.presenter.status();
        json!({ "on": self.presenter.is_active(), "paused": paused, "speed": speed })
    }
}

/// The checked call's corner region as the overlay's.
fn stage_corner(corner: hook::Corner) -> Corner {
    Corner {
        at: match corner.at {
            hook::CornerPlace::TopLeft => CornerPlace::TopLeft,
            hook::CornerPlace::TopRight => CornerPlace::TopRight,
            hook::CornerPlace::BottomLeft => CornerPlace::BottomLeft,
            hook::CornerPlace::BottomRight => CornerPlace::BottomRight,
        },
        percent: corner.percent,
    }
}

/// The overlay's corner as calls and answers name it.
fn corner_name(at: CornerPlace) -> &'static str {
    match at {
        CornerPlace::TopLeft => hook::CornerPlace::TopLeft,
        CornerPlace::TopRight => hook::CornerPlace::TopRight,
        CornerPlace::BottomLeft => hook::CornerPlace::BottomLeft,
        CornerPlace::BottomRight => hook::CornerPlace::BottomRight,
    }
    .name()
}

/// `rect` in whole frame pixels, as the keys `x`, `y`, `width` and `height`.
fn pixel_rect(rect: egui::Rect, pixels_per_point: f32) -> Map<String, Value> {
    let rect = rect * pixels_per_point;
    let (min, max) = (rect.min.round(), rect.max.round());
    [
        ("x", min.x),
        ("y", min.y),
        ("width", max.x - min.x),
        ("height", max.y - min.y),
    ]
    .into_iter()
    .map(|(key, pixels)| (key.to_owned(), json!(pixels as i64)))
    .collect()
}

impl Host {
    /// The corner region in frame pixels, or null while it is hidden.
    fn corner_json(&self) -> Value {
        self.presenter.corner().map_or(Value::Null, |(corner, rect)| {
            let mut out = pixel_rect(rect, self.presenter.pixels_per_point());
            out.insert("at".into(), json!(corner_name(corner.at)));
            out.insert("percent".into(), json!(corner.percent));
            Value::Object(out)
        })
    }

    /// The control highlighted last in frame pixels, or null before the first. `serial` counts the
    /// highlights, so a caller can tell a new one from the one before.
    fn highlight_json(&self) -> Value {
        self.presenter
            .last_highlight()
            .map_or(Value::Null, |(serial, rect)| {
                let mut out = pixel_rect(rect, self.presenter.pixels_per_point());
                out.insert("serial".into(), json!(serial));
                Value::Object(out)
            })
    }
}

impl PresenterHost for Host {
    fn admit(&self, call: &PacedCall<'_>) -> hook::Admission {
        if !self.presenter.is_active() {
            *self.last.lock().unwrap_or_else(PoisonError::into_inner) = None;
        } else if !self.presenter.status().0 && !self.presenter.is_showing(call.seq) && self.is_poll(call) {
            return hook::Admission::Now;
        }
        // The route is resolved once: a call in progress keeps the one it started with.
        let shown = if self.presenter.is_active() && !self.presenter.is_showing(call.seq) {
            (self.resolver)(call.method, call.params)
        } else {
            Shown::default()
        };
        let asked = (call.method, call.params);
        let call = Call {
            seq: call.seq,
            what: shown.what.unwrap_or_else(|| call.method.to_owned()),
            why: call.reason.map(str::to_owned),
            route: shown.route,
            keys: shown.keys,
        };
        match self.presenter.admit(&call) {
            Admission::Now => {
                if self.presenter.is_active() {
                    *self.last.lock().unwrap_or_else(PoisonError::into_inner) =
                        Some((asked.0.to_owned(), asked.1.clone()));
                }
                hook::Admission::Now
            }
            Admission::Later => hook::Admission::Later,
        }
    }

    fn command(&self, command: PresenterCommand) -> Result<Value, RpcError> {
        // What the command adds to the state every answer has.
        let mut extra = Vec::new();
        self.presenter.renew_profile();
        match command {
            PresenterCommand::Start { speed } => self.presenter.start(speed).map_err(stage_error)?,
            PresenterCommand::Stop => self.presenter.stop(),
            PresenterCommand::Pause { paused } => self.presenter.set_paused(paused).map_err(stage_error)?,
            PresenterCommand::Step => self.presenter.step().map_err(stage_error)?,
            PresenterCommand::SetSpeed { speed } => self.presenter.set_speed(speed).map_err(stage_error)?,
            PresenterCommand::Caption {
                text,
                why,
                target,
                corner,
            } => {
                extra = self
                    .presenter
                    .caption(&text, why.as_deref(), target.as_deref())
                    .map_err(stage_error)?
                    .map(|found| ("target_found", json!(found)))
                    .into_iter()
                    .collect();
                if let Some(corner) = corner {
                    self.presenter
                        .set_corner(corner.map(stage_corner))
                        .map_err(stage_error)?;
                    extra.push(("corner", self.corner_json()));
                }
            }
            PresenterCommand::RecordPreset { preset, scale } => {
                let view = record_view(preset.as_deref(), scale)?;
                self.presenter.record_preset(view).map_err(record_error)?;
                extra.push(("view", view.map_or(Value::Null, view_json)));
            }
            PresenterCommand::RecordStart {
                file,
                shown,
                project,
                fps,
                private,
            } => {
                self.presenter
                    .record_start(RecordRequest {
                        file,
                        shown,
                        project,
                        fps,
                        private,
                    })
                    .map_err(record_error)?;
                extra.push(("record", record_json(&self.presenter.record_status())));
            }
            PresenterCommand::RecordProfile(asked) => {
                let profile = asked.as_ref().map(record_profile).transpose()?;
                self.presenter.set_record_profile(profile).map_err(record_error)?;
                extra.push(("profile", profile.as_ref().map_or(Value::Null, profile_json)));
            }
            PresenterCommand::RecordHold { seconds } => {
                let hold = self.presenter.record_hold(seconds).map_err(record_error)?;
                extra.push((
                    "hold",
                    json!({
                        "frame": hold.frames,
                        "holding_s": hold.holding_s,
                        "highlight": self.highlight_json(),
                    }),
                ));
            }
            PresenterCommand::RecordStop => {
                let status = self.presenter.record_stop().map_err(record_error)?;
                extra.push(("record", record_json(&status)));
            }
        }
        let mut answer = self.state();
        if let Value::Object(map) = &mut answer {
            map.extend(extra.into_iter().map(|(key, value)| (key.to_owned(), value)));
        }
        Ok(answer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(error: &RpcError) -> Option<&str> {
        error.data.as_ref()?.get("code")?.as_str()
    }

    #[test]
    fn commands_drive_the_presenter_and_answer_its_state() {
        let presenter = Presenter::new();
        let mounted = agent_presenter(&presenter, None);
        assert!(!mounted.is_active());
        let host = mounted.host();

        let error = host.command(PresenterCommand::Step).expect_err("off");
        assert_eq!(code(&error), Some(hook::OFF));

        let state = host
            .command(PresenterCommand::Start { speed: Some(0.5) })
            .expect("start");
        assert_eq!(state, json!({ "on": true, "paused": false, "speed": 0.5 }));
        assert!(mounted.is_active(), "the dispatcher sees the presenter's flag");

        let state = host
            .command(PresenterCommand::Pause { paused: true })
            .expect("pause");
        assert_eq!(state["paused"], json!(true));

        let error = host
            .command(PresenterCommand::SetSpeed { speed: 4.0 })
            .expect_err("bad speed");
        assert_eq!(code(&error), Some(hook::BAD_SPEED));

        let state = host
            .command(PresenterCommand::Caption {
                text: "Tidy the outliner".into(),
                why: None,
                target: Some("outliner".into()),
                corner: None,
            })
            .expect("caption");
        assert_eq!(state["target_found"], json!(false));

        let state = host.command(PresenterCommand::Stop).expect("stop");
        assert_eq!(state["on"], json!(false));
        assert!(!mounted.is_active());
    }

    #[test]
    fn a_repeated_read_is_not_shown_again() {
        let (presenter, clock) = Presenter::filmed();
        let mounted = agent_presenter(&presenter, None);
        let host = mounted.host();
        presenter.start(None).expect("start");
        let mut seq = 0;
        // Whether a call was shown before it ran.
        let mut shown = |method: &str, reads: bool, params: Value| {
            seq += 1;
            let call = PacedCall {
                seq,
                method,
                params: &params,
                reason: None,
                reads,
            };
            let first = host.admit(&call);
            for _ in 0..1_000 {
                if matches!(host.admit(&call), hook::Admission::Now) {
                    return matches!(first, hook::Admission::Later);
                }
                clock.advance(Duration::from_millis(50), false);
            }
            panic!("{method} is let through");
        };
        assert!(shown("editor.play_state", true, json!({})));
        assert!(!shown("editor.play_state", true, json!({})), "a poll");
        assert!(shown("errors.explain", true, json!({ "code": "F0012" })));
        assert!(
            shown("errors.explain", true, json!({ "code": "F0002" })),
            "other parameters"
        );
        assert!(shown("editor.undo", false, json!({})));
        assert!(shown("editor.undo", false, json!({})), "a change is always shown");
        assert!(
            shown("editor.play_state", true, json!({})),
            "another call came between"
        );
        presenter.set_paused(true).expect("pause");
        let params = json!({});
        let poll = PacedCall {
            seq: 100,
            method: "editor.play_state",
            params: &params,
            reason: None,
            reads: true,
        };
        assert!(
            matches!(host.admit(&poll), hook::Admission::Later),
            "a pause holds polls too"
        );
    }

    #[test]
    fn record_commands_answer_the_view_and_their_errors() {
        let presenter = Presenter::new();
        let mounted = agent_presenter(&presenter, None);
        let host = mounted.host();
        let preset = |name: Option<&str>| PresenterCommand::RecordPreset {
            preset: name.map(str::to_owned),
            scale: 2.0,
        };
        let answer = host.command(preset(Some("vertical"))).expect("preset");
        assert_eq!(
            answer["view"],
            json!({ "preset": "vertical", "width": 1080, "height": 1920, "scale": 2.0 })
        );
        let error = host.command(preset(Some("8k"))).expect_err("unknown size");
        assert_eq!(code(&error), Some(hook::BAD_PARAMS));
        assert_eq!(host.command(preset(None)).expect("window")["view"], Value::Null);
        assert_eq!(presenter.record_view(), None);

        let error = host
            .command(PresenterCommand::RecordStop)
            .expect_err("nothing recorded");
        let expected = if cfg!(feature = "record") {
            hook::NOT_RECORDING
        } else {
            hook::RECORD_UNAVAILABLE
        };
        assert_eq!(code(&error), Some(expected));
        let error = record_error(RecordError::NoFrames { wrong_size: 4 });
        assert_eq!(
            error.data.as_ref().map(|data| &data["wrong_size"]),
            Some(&json!(4))
        );
        let error = record_error(RecordError::Failed {
            code: "encode_io",
            message: "disk full".into(),
        });
        assert_eq!(code(&error), Some(hook::RECORD_FAILED));
        assert_eq!(
            error.data.as_ref().map(|data| &data["reason"]),
            Some(&json!("encode_io"))
        );
    }

    #[test]
    fn held_calls_wait_for_the_presenter_and_carry_their_reason() {
        let presenter = Presenter::new();
        let mounted = agent_presenter(&presenter, None);
        let params = json!({ "reason": "keep the edit" });
        let call = PacedCall {
            seq: 3,
            method: "scene.save",
            params: &params,
            reason: Some("keep the edit"),
            reads: false,
        };
        assert_eq!(mounted.host().admit(&call), hook::Admission::Now, "off: no wait");
        presenter.start(Some(1.0)).expect("start");
        assert_eq!(mounted.host().admit(&call), hook::Admission::Later);
        let caption = presenter.view().caption.expect("caption shown");
        assert_eq!(caption.what, "scene.save");
        assert_eq!(caption.why.as_deref(), Some("keep the edit"));
        assert!(caption.background, "no control registered as scene.save");
    }

    #[test]
    fn resolver_names_the_target() {
        let presenter = Presenter::new();
        let resolver: RouteResolver = Arc::new(|method, params| Shown {
            what: Some(format!("Select ({method})")),
            route: params
                .get("entity")
                .and_then(Value::as_str)
                .map(|entity| format!("outliner.{entity}"))
                .into_iter()
                .collect(),
            keys: None,
        });
        let mounted = agent_presenter(&presenter, Some(resolver));
        presenter.start(None).expect("start");
        let params = json!({ "entity": "Lamp" });
        let call = PacedCall {
            seq: 0,
            method: "scene.select",
            params: &params,
            reason: None,
            reads: false,
        };
        assert_eq!(mounted.host().admit(&call), hook::Admission::Later);
        let caption = presenter.view().caption.expect("caption shown");
        assert!(caption.background, "no outliner row is drawn");
        assert_eq!(caption.what, "Select (scene.select)");
    }
}
