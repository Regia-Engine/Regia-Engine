// SPDX-License-Identifier: MPL-2.0
//! Playing and testing (specs/23 § 3.5): pause/step/resume, time scale, raw input and action
//! injection, `wait_until` predicates, `expect` assertions and diagnostics.

use std::time::{Duration, Instant};

use crossbeam_channel::Sender;
use regia_app::prelude::*;
use regia_platform::{
    BackPressed, ButtonState, CursorMoved, GamepadAxis, GamepadAxisChanged, GamepadButton,
    GamepadButtonChanged, GamepadConnected, GamepadDisconnected, GamepadMotion, KeySynthetic, KeyboardInput,
    MouseButton, MouseButtonInput, MouseWheel, PrimaryWindow, TextTyped, TouchInput, TouchPhase, WheelUnit,
};
use serde_json::{Value, json};

use crate::protocol::Response;
use crate::protocol::RpcError;

/// Pause/step state driven by `play.pause`, `play.resume`, `play.step`.
#[derive(Resource, Default)]
pub struct AgentTimeControl {
    /// Whether the game was paused by an agent before stepping.
    #[doc(hidden)]
    pub paused: bool,
    /// A running step: frames left, the request id, the reply channel.
    #[doc(hidden)]
    pub stepping: Option<(u64, Value, Sender<Response>)>,
    /// The frame a running step was dispatched on: the server dispatches in `PreUpdate`, after
    /// `First` took that frame's delta (zero on a paused frame, ADR-1411; the wall-clock delta on
    /// a running one, ADR-11538), so that frame is not one of the stepped frames.
    pub(crate) step_dispatch_frame: Option<u64>,
    /// Frames that ran game time (a nonzero delta): `play.get_diagnostics`' `game_frames`, so a
    /// caller in another process sees a step advance exactly one (ADR-7831).
    pub(crate) game_frames: u64,
    /// The clock strategy a running `play.step` replaced with a fixed per-frame duration: the
    /// strategy to put back when the step ends (`Some(None)` restores "no strategy resource").
    /// `None` when the step left the strategy alone (a manual duration is already fixed,
    /// ADR-10141).
    pub(crate) step_strategy: Option<Option<TimeUpdateStrategy>>,
    /// The [`FixedTime::max_substeps`] a step that set the per-frame duration replaced with 1, so a
    /// stepped frame runs at most one `FixedUpdate` at any `time_scale` (as `enable_fixed_step`
    /// does): the value to put back when the step ends (ADR-11538).
    pub(crate) step_substeps: Option<u32>,
    /// A step dispatched inside a running frame pins the cap in that frame's `Last`, so the
    /// frame's own fixed loop still runs the steps its wall-clock delta pays for (ADR-11538).
    pub(crate) pin_substeps_at_frame_end: bool,
    /// Raw events `play.inject_input` wrote: `play.get_diagnostics`' `injected_events`.
    pub(crate) injected_events: u64,
    /// Of those, key events: `play.get_diagnostics`' `injected_keys`.
    pub(crate) injected_keys: u64,
    /// The frame whose `Last` ran most recently ([`advance_step`]): a call that sees this frame
    /// number was made between frames; any other, inside a running frame. `None` before the
    /// first `Last` (or in an app without [`advance_step`]).
    pub(crate) ended_frame: Option<u64>,
    /// A `play.step` dispatched inside a paused frame leaves [`Time::paused`] set for the rest of
    /// that frame and lifts it in that frame's `Last`, before the next `First` takes the stepped
    /// frame's delta (ADR-11492).
    pub(crate) resume_at_frame_end: bool,
}

/// One pending `play.wait_until` call.
struct Waiter {
    /// The condition to poll.
    condition: Value,
    /// When to give up.
    deadline: Instant,
    /// When the wait started.
    started: Instant,
    /// The last evaluation error (reported on timeout).
    last_error: Option<String>,
    /// JSON-RPC id.
    id: Value,
    /// Reply channel.
    reply: Sender<Response>,
}

/// Pending `play.wait_until` calls, polled by [`advance_waiters`].
#[derive(Resource, Default)]
pub struct WaitQueue {
    waiters: Vec<Waiter>,
}

/// Whether a `play.wait_until` or a `play.step` is still running in `world`: a call whose answer
/// needs the game to go on. A host that stops time between calls lets it run for these.
#[must_use]
pub fn is_waiting(world: &World) -> bool {
    world
        .get_resource::<WaitQueue>()
        .is_some_and(|queue| !queue.waiters.is_empty())
        || world
            .get_resource::<AgentTimeControl>()
            .is_some_and(|control| control.stepping.is_some())
}

/// A render-out owns the clock until it ends: its frames, manifest and audio are all stated in the
/// request's time, so a pause or a scale here would make them disagree.
fn refuse_during_render_out(world: &World) -> Result<(), RpcError> {
    if crate::render_out::job_running(world) {
        return Err(RpcError::new(
            crate::protocol::INVALID_REQUEST,
            "F0018",
            "a render-out is running",
            "render.out_progress shows it; render.out_cancel stops it",
        ));
    }
    Ok(())
}

/// `play.pause` / `play.resume`.
///
/// A `play.pause` while a `play.step` runs ends the step at once: the step answers with
/// `paused: true` and the frame the game reached, and puts back the clock strategy and substep
/// cap it replaced. A paused frame runs no game time, so counting the frames after the pause as
/// stepped frames would answer a step that ran none (a pause in the same frame as a step's
/// deferred resume, ADR-11492) or fewer than asked (ADR-11726).
#[doc(hidden)]
pub fn set_paused(world: &mut World, paused: bool) -> Result<Value, RpcError> {
    refuse_during_render_out(world)?;
    let mut control = world.resource_mut::<AgentTimeControl>();
    control.paused = paused;
    // The latest call decides: a pause after a step's deferred resume keeps the game paused.
    control.resume_at_frame_end = false;
    let cut_short = if paused { control.stepping.take() } else { None };
    world.resource_mut::<Time>().paused = paused;
    let frame = world.resource::<Time>().frame_count();
    if let Some((_, id, reply)) = cut_short {
        restore_step_clock(world);
        let _ = reply.send(Response::ok(id, json!({ "frame": frame, "paused": true })));
    }
    Ok(json!({ "paused": paused, "frame": frame }))
}

/// Puts back what a `play.step` replaced (the clock strategy, the substep cap) and clears its
/// frame bookkeeping, for a step that ends before its countdown does.
fn restore_step_clock(world: &mut World) {
    let (strategy, substeps) = {
        let mut control = world.resource_mut::<AgentTimeControl>();
        control.step_dispatch_frame = None;
        control.pin_substeps_at_frame_end = false;
        (control.step_strategy.take(), control.step_substeps.take())
    };
    match strategy {
        Some(Some(prior)) => world.insert_resource(prior),
        Some(None) => {
            world.remove_resource::<TimeUpdateStrategy>();
        }
        None => {}
    }
    if let (Some(substeps), Some(mut fixed_time)) = (substeps, world.get_resource_mut::<FixedTime>()) {
        restore_substeps(&mut fixed_time, substeps);
    }
}

/// Puts back the substep cap a `play.step` pinned to 1, unless it changed during the step
/// (`loop.set { max_substeps }`): the caller's later value wins over the saved one.
pub(crate) fn restore_substeps(fixed_time: &mut FixedTime, saved: u32) {
    if fixed_time.max_substeps == 1 {
        fixed_time.max_substeps = saved;
    }
}

/// Most `play.wait_until` calls pending at once; each is re-evaluated every frame (ADR-1034).
const MAX_WAITERS: usize = 64;

/// Largest `frames` one `play.step` accepts.
const MAX_STEP_FRAMES: u64 = 10_000;

/// Parses `play.step`'s `frames` (default 1, `1..=MAX_STEP_FRAMES`).
fn step_frames(params: &Value) -> Result<u64, RpcError> {
    match params.get("frames") {
        None | Some(Value::Null) => Ok(1),
        Some(v) => v
            .as_u64()
            .filter(|n| (1..=MAX_STEP_FRAMES).contains(n))
            .ok_or_else(|| {
                RpcError::invalid_params(format!("`frames` must be an integer in 1..={MAX_STEP_FRAMES}"))
            }),
    }
}

/// Upper bound for a scheduled action's `at_frame` and `duration_frames`: their sum is compared
/// against the frame counter every frame and must not overflow.
const MAX_SCHEDULE_FRAME: u64 = u64::MAX / 4;

/// Highest `play.set_time_scale`: `Time::advance` scales the frame's `Duration` by it, which
/// panics once the product leaves `Duration`'s range (an infinite or astronomically large scale).
const MAX_TIME_SCALE: f64 = 1000.0;

/// `play.step`: run `frames` frames of game time, then answer.
///
/// Each stepped frame advances game time by one fixed step (`1 / FixedTime::hz`, 60 Hz without a
/// `FixedTime`), not by the wall-clock time the frame took, so what a step does does not depend
/// on how loaded the host is (KI-GP-040, ADR-10141). It also runs at most one `FixedUpdate`
/// ([`FixedTime::max_substeps`] is 1 for the step, so a `time_scale` above 1 does not add steps).
/// An app that already pins its frame delta (`TimeUpdateStrategy::ManualDuration`,
/// `enable_fixed_step`) keeps it and its substep cap. The previous strategy and cap are restored
/// when the step ends. The stepped frames are the `frames` frames after the call: the frame the
/// call is dispatched in is not one of them, paused or running (its delta was taken before the
/// call, from the wall clock when running; ADR-1411, ADR-11538).
#[doc(hidden)]
pub fn step(world: &mut World, params: &Value, id: Value, reply: Sender<Response>) -> Result<(), RpcError> {
    refuse_during_render_out(world)?;
    let frames = step_frames(params)?;
    let (frame, idle) = {
        let time = world.resource::<Time>();
        (time.frame_count(), time.delta().is_zero())
    };
    let mut control = world.resource_mut::<AgentTimeControl>();
    if control.stepping.is_some() {
        return Err(RpcError::new(
            crate::protocol::INVALID_REQUEST,
            "F0009",
            "a step is already running",
            "wait for it to finish",
        ));
    }
    control.paused = true;
    control.stepping = Some((frames, id, reply));
    // Inside a running frame: `First` took a delta and the fixed loop has not run yet. (Between
    // frames that frame's `Last` already ran; a paused frame took no delta.)
    let running_frame = !idle && control.ended_frame != Some(frame);
    let prior = world.get_resource::<TimeUpdateStrategy>().copied();
    let fixed = matches!(prior, Some(TimeUpdateStrategy::ManualDuration(_)));
    let mut substeps = None;
    if !fixed {
        let mut fixed_time = world.get_resource_or_insert_with(FixedTime::default);
        let delta = fixed_time.step();
        if !running_frame {
            substeps = Some(std::mem::replace(&mut fixed_time.max_substeps, 1));
        }
        world.insert_resource(TimeUpdateStrategy::ManualDuration(delta));
    }
    let mut control = world.resource_mut::<AgentTimeControl>();
    control.step_strategy = (!fixed).then_some(prior);
    control.step_substeps = substeps;
    control.pin_substeps_at_frame_end = !fixed && running_frame;
    // The countdown starts with the next frame, so `frames` frames of game time run: a paused
    // dispatch frame took no game time (ADR-1411), a running one took a wall-clock delta in
    // `First`, before the call (ADR-11538). Between frames this frame's `Last` already ran, so
    // the next frame is the first stepped frame either way.
    control.step_dispatch_frame = Some(frame);
    // Inside a paused frame the rest of it stays paused: every system that follows
    // `Time::paused` (coroutine frame waits, audio and media holds, the sim-host hold, the scene
    // hold, VFX streaks) sees the dispatch frame as the paused frame it is, so N one-frame steps
    // run what one N-frame step runs, however many paused frames came between them. `Last`
    // lifts the pause before the next `First` takes the stepped frame's delta (ADR-11492).
    // Between frames (or while running) the pause lifts at once, as before.
    let defer = idle && control.ended_frame.is_some_and(|ended| ended != frame);
    control.resume_at_frame_end = defer;
    if !defer {
        world.resource_mut::<Time>().paused = false;
    }
    Ok(())
}

/// `Last`: counts down a running `play.step` and pauses again when it ends. The frame the step
/// was dispatched on does not count (see `step`).
pub fn advance_step(
    mut control: ResMut<AgentTimeControl>,
    mut time: ResMut<Time>,
    mut fixed_time: Option<ResMut<FixedTime>>,
    mut commands: Commands,
) {
    if !time.delta().is_zero() {
        control.game_frames += 1;
    }
    control.ended_frame = Some(time.frame_count());
    // A step dispatched inside this paused frame: its frames start with the next `First`.
    if std::mem::take(&mut control.resume_at_frame_end) {
        time.paused = false;
    }
    // A step dispatched inside this running frame: its frames run at most one fixed step each.
    if std::mem::take(&mut control.pin_substeps_at_frame_end)
        && let Some(fixed_time) = fixed_time.as_deref_mut()
    {
        control.step_substeps = Some(std::mem::replace(&mut fixed_time.max_substeps, 1));
    }
    let dispatch_frame = control.step_dispatch_frame;
    let Some((remaining, _, _)) = control.stepping.as_mut() else {
        return;
    };
    if dispatch_frame == Some(time.frame_count()) {
        return;
    }
    *remaining -= 1;
    if *remaining > 0 {
        return;
    }
    control.step_dispatch_frame = None;
    match control.step_strategy.take() {
        Some(Some(prior)) => commands.insert_resource(prior),
        Some(None) => commands.remove_resource::<TimeUpdateStrategy>(),
        None => {}
    }
    if let (Some(substeps), Some(fixed_time)) = (control.step_substeps.take(), fixed_time.as_deref_mut()) {
        restore_substeps(fixed_time, substeps);
    }
    if let Some((_, id, reply)) = control.stepping.take() {
        time.paused = control.paused;
        let _ = reply.send(Response::ok(
            id,
            json!({ "frame": time.frame_count(), "paused": time.paused }),
        ));
    }
}

/// The `play.step` error when a stage change ends the world the step was counting frames in.
pub(crate) const STAGE_CHANGED: &str = "stage_changed";

/// Registers, in this stage's carry, the hook that answers a running `play.step` before its world
/// is dropped (ADR-11635). The stepped frames belong to the departing stage and never run in the
/// next one, so the caller hears `stage_changed` on the same connection instead of the server's
/// `F0006` "no answer in time" when the reply channel disconnects. Nothing is carried: the next
/// stage starts with its own `AgentTimeControl` and clock strategy.
pub(crate) fn answer_step_at_stage_change(app: &mut App) {
    app.world_mut()
        .get_resource_or_init::<regia_app::stage::StageCarry>()
        .custom("regia_agent::playtest::running_step", |world| {
            end_step_for_stage_change(world);
            None
        });
}

/// Answers a running `play.step` with `stage_changed` and clears it (see
/// [`answer_step_at_stage_change`]). The world is about to be dropped, so the step's clock
/// strategy is not put back.
fn end_step_for_stage_change(world: &mut World) {
    let Some(mut control) = world.get_resource_mut::<AgentTimeControl>() else {
        return;
    };
    control.step_dispatch_frame = None;
    control.step_strategy = None;
    // The step's substep cap and frame-end flags (ADR-11538, ADR-11492) die with the world too.
    control.step_substeps = None;
    control.pin_substeps_at_frame_end = false;
    control.resume_at_frame_end = false;
    let Some((remaining, id, reply)) = control.stepping.take() else {
        return;
    };
    let mut error = RpcError::new(
        crate::protocol::INVALID_REQUEST,
        STAGE_CHANGED,
        "the stage changed while play.step was running; its remaining frames did not run",
        "call play.step again in the new stage (stage.current shows it)",
    );
    if let Some(Value::Object(data)) = error.data.as_mut() {
        data.insert("frames_left".into(), json!(remaining));
    }
    let _ = reply.send(Response::err(id, error));
}

/// `play.set_time_scale`.
pub(crate) fn set_time_scale(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    refuse_during_render_out(world)?;
    let scale = crate::params::opt_f64(params, "scale")?
        .filter(|s| s.is_finite() && (0.0..=MAX_TIME_SCALE).contains(s))
        .ok_or_else(|| RpcError::invalid_params(format!("`scale` (0..={MAX_TIME_SCALE}) is required")))?;
    // Within MAX_TIME_SCALE the f32 is finite (an infinity would panic Duration::mul_f32).
    let narrowed = scale as f32;
    let mut time = world.resource_mut::<Time>();
    let before = f64::from(time.time_scale);
    time.time_scale = narrowed;
    Ok(json!({ "before": before, "after": f64::from(time.time_scale) }))
}

/// Raw input events → engine messages. Shared by `play.inject_input`.
fn state_of(event: &Value) -> Result<ButtonState, RpcError> {
    Ok(match crate::params::opt_str(event, "state")? {
        Some("released" | "up") => ButtonState::Released,
        _ => ButtonState::Pressed,
    })
}

/// The wheel unit of a `wheel` event. Absent is `line`.
fn wheel_unit(event: &Value) -> Result<WheelUnit, RpcError> {
    match crate::params::opt_str(event, "unit")?.unwrap_or("line") {
        "line" => Ok(WheelUnit::Line),
        "pixel" => Ok(WheelUnit::Pixel),
        _ => Err(RpcError::new(
            crate::protocol::INVALID_PARAMS,
            "wheel_unit",
            "wheel unit must be line or pixel",
            "omit unit, or set it to line or pixel",
        )),
    }
}

/// A numeric event field, 0 when absent.
fn event_number(event: &Value, key: &str) -> Result<f64, RpcError> {
    Ok(crate::params::opt_f64(event, key)?.unwrap_or(0.0))
}

/// Reads every optional field of a raw input event once, so a wrong-typed field is refused
/// before the batch writes anything (ADR-2622).
fn check_event_fields(event: &Value) -> Result<(), RpcError> {
    for key in ["key", "text", "button", "phase", "state", "axis", "name", "unit"] {
        crate::params::opt_str(event, key)?;
    }
    // A key's typed text and synthetic mark (ADR-14498). Checked before any batch write.
    crate::params::opt_str(event, "typed")?;
    crate::params::opt_bool(event, "synthetic")?;
    crate::params::opt_u64(event, "id")?;
    crate::params::opt_u64(event, "pad")?;
    let scancode = crate::params::opt_u64(event, "scancode")?;
    for key in ["x", "y", "dx", "dy", "value", "yaw", "pitch", "roll"] {
        crate::params::opt_f64(event, key)?;
    }
    crate::params::opt_array(event, "up")?;
    // A physical key is a scancode. Text on that event is refused before the batch writes
    // anything (ADR-8452). A key that omits `scancode` is unchanged.
    if scancode.is_some() && crate::params::opt_str(event, "text")?.is_some_and(|text| !text.is_empty()) {
        return Err(RpcError::new(
            crate::protocol::INVALID_PARAMS,
            "play_gate_text",
            "a physical key event has no text",
            "send scancode and state, and leave text out",
        ));
    }
    if scancode.is_some_and(|code| code > u64::from(u32::MAX)) {
        return Err(RpcError::invalid_params("scancode does not fit in u32"));
    }
    // A touch's pressure (spec 140 § 6.1, ADR-10925), checked before the batch writes anything.
    if crate::params::opt_f64(event, "pressure")?.is_some_and(|p| !(0.0..=1.0).contains(&p)) {
        return Err(RpcError::invalid_params("`pressure` must be 0..=1"));
    }
    Ok(())
}

/// Device id of injected pad 0 (`gamepad_*` events of `play.inject_input`); pad `n` is this plus
/// `n`. No backend hands out ids in this range, so an injected pad never merges with a real one.
pub const INJECTED_PAD_DEVICE: u64 = 0x494e_4a50_4144_0000;
/// Number of injected pads (`pad` is `0..INJECTED_PADS`).
pub const INJECTED_PADS: u64 = 16;

/// Every standard-layout button, for name lookup.
const PAD_BUTTONS: [GamepadButton; 17] = [
    GamepadButton::South,
    GamepadButton::East,
    GamepadButton::West,
    GamepadButton::North,
    GamepadButton::LeftShoulder,
    GamepadButton::RightShoulder,
    GamepadButton::LeftTrigger,
    GamepadButton::RightTrigger,
    GamepadButton::LeftStick,
    GamepadButton::RightStick,
    GamepadButton::DPadUp,
    GamepadButton::DPadDown,
    GamepadButton::DPadLeft,
    GamepadButton::DPadRight,
    GamepadButton::Start,
    GamepadButton::Select,
    GamepadButton::Mode,
];

/// Every standard-layout axis, for name lookup.
const PAD_AXES: [GamepadAxis; 8] = [
    GamepadAxis::LeftStickX,
    GamepadAxis::LeftStickY,
    GamepadAxis::RightStickX,
    GamepadAxis::RightStickY,
    GamepadAxis::LeftTrigger,
    GamepadAxis::RightTrigger,
    GamepadAxis::DPadX,
    GamepadAxis::DPadY,
];

/// A name compared without case and underscores: `DPadUp`, `dpad_up` and `DPAD_UP` match.
fn name_key(name: &str) -> String {
    name.chars()
        .filter(|c| *c != '_')
        .flat_map(char::to_lowercase)
        .collect()
}

/// The native element code in a `raw:<code>` name (`raw:0x23` or `raw:35`): a joystick axis or
/// button outside the standard layout ([`GamepadAxis::Raw`] / [`GamepadButton::Raw`]). Takes a
/// `name_key` (lowercase, no underscores).
fn raw_code(key: &str) -> Option<u32> {
    let code = key.strip_prefix("raw:")?;
    match code.strip_prefix("0x") {
        Some(hex) => u32::from_str_radix(hex, 16).ok(),
        None => code.parse().ok(),
    }
}

/// A gamepad message parsed from one `gamepad_*` event.
#[derive(Debug, Clone, PartialEq)]
enum PadMessage {
    Connected(GamepadConnected),
    Disconnected(GamepadDisconnected),
    Button(GamepadButtonChanged),
    Axis(GamepadAxisChanged),
    Motion(GamepadMotion),
}

/// Whether `kind` is one of the gamepad event types (they need no window).
fn is_pad_event(kind: Option<&str>) -> bool {
    matches!(
        kind,
        Some("gamepad_button" | "gamepad_axis" | "gamepad_connect" | "gamepad_disconnect" | "gamepad_gyro")
    )
}

/// Parses the `yaw`, `pitch`, `roll` (rad/s, default 0) and optional `up` (`[x, y, z]`, the
/// direction away from the ground in the pad frame) of a `gamepad_gyro` event.
fn gyro_message(i: usize, event: &Value, device: u64) -> Result<GamepadMotion, RpcError> {
    let limit = f64::from(regia_input::MAX_GYRO_RATE);
    let mut rates = [0.0f32; 3];
    for (rate, key) in rates.iter_mut().zip(["yaw", "pitch", "roll"]) {
        let value = crate::params::opt_f64(event, key)?.unwrap_or(0.0);
        if !value.is_finite() || value.abs() > limit {
            return Err(RpcError::invalid_params(format!(
                "event {i}: gamepad_gyro `{key}` must be a finite rate in rad/s within -{limit}..={limit}"
            )));
        }
        *rate = value as f32;
    }
    let up = match crate::params::opt_array(event, "up")? {
        None => None,
        Some(items) => {
            let parsed: Option<Vec<f32>> = items
                .iter()
                .map(|v| v.as_f64().filter(|n| n.is_finite()).map(|n| n as f32))
                .collect();
            match parsed.as_deref() {
                Some(&[x, y, z]) if x != 0.0 || y != 0.0 || z != 0.0 => Some([x, y, z]),
                _ => {
                    return Err(RpcError::invalid_params(format!(
                        "event {i}: gamepad_gyro `up` must be three finite numbers, not all zero"
                    )));
                }
            }
        }
    };
    Ok(GamepadMotion {
        device,
        yaw: rates[0],
        pitch: rates[1],
        roll: rates[2],
        up,
    })
}

/// Parses event `i`, a `gamepad_*` event: `pad` (default 0), and `button`/`state`/`value`,
/// `axis`/`value`, `name` or `yaw`/`pitch`/`roll`/`up`.
fn pad_message(i: usize, event: &Value) -> Result<PadMessage, RpcError> {
    let pad = crate::params::opt_u64(event, "pad")?.unwrap_or(0);
    if pad >= INJECTED_PADS {
        return Err(RpcError::invalid_params(format!(
            "event {i}: `pad` must be 0..{INJECTED_PADS}"
        )));
    }
    let device = INJECTED_PAD_DEVICE + pad;
    let value = crate::params::opt_f64(event, "value")?;
    if value.is_some_and(|v| !v.is_finite()) {
        return Err(RpcError::invalid_params(format!(
            "event {i}: `value` must be finite"
        )));
    }
    Ok(match crate::params::opt_str(event, "type")? {
        Some("gamepad_connect") => PadMessage::Connected(GamepadConnected {
            device,
            name: crate::params::opt_str(event, "name")?
                .unwrap_or("gamepad")
                .to_owned(),
        }),
        Some("gamepad_disconnect") => PadMessage::Disconnected(GamepadDisconnected { device }),
        Some("gamepad_gyro") => PadMessage::Motion(gyro_message(i, event, device)?),
        Some("gamepad_button") => {
            let name = crate::params::opt_str(event, "button")?.ok_or_else(|| {
                RpcError::invalid_params(format!(
                    "event {i}: gamepad_button needs `button` (south, dpad_up, start, raw:0x2c...)"
                ))
            })?;
            let key = name_key(name);
            let button = PAD_BUTTONS
                .iter()
                .copied()
                .find(|b| name_key(&format!("{b:?}")) == key)
                .or_else(|| raw_code(&key).map(GamepadButton::Raw))
                .ok_or_else(|| {
                    RpcError::invalid_params(format!("event {i}: unknown gamepad button {name:?}"))
                })?;
            if value.is_some_and(|v| !(0.0..=1.0).contains(&v)) {
                return Err(RpcError::invalid_params(format!(
                    "event {i}: a button `value` must be 0..=1"
                )));
            }
            let state = match (crate::params::opt_str(event, "state")?, value) {
                (Some(_), _) => state_of(event)?,
                (None, Some(v)) if v <= f64::from(regia_input::BUTTON_THRESHOLD) => ButtonState::Released,
                (None, _) => ButtonState::Pressed,
            };
            let value = value.map_or(if state == ButtonState::Pressed { 1.0 } else { 0.0 }, |v| {
                v as f32
            });
            PadMessage::Button(GamepadButtonChanged {
                device,
                button,
                state,
                value,
            })
        }
        Some("gamepad_axis") => {
            let name = crate::params::opt_str(event, "axis")?.ok_or_else(|| {
                RpcError::invalid_params(format!(
                    "event {i}: gamepad_axis needs `axis` (left_stick_x, right_trigger, raw:0x23...)"
                ))
            })?;
            let key = name_key(name);
            let axis = PAD_AXES
                .iter()
                .copied()
                .find(|a| name_key(&format!("{a:?}")) == key)
                .or_else(|| raw_code(&key).map(GamepadAxis::Raw))
                .ok_or_else(|| {
                    RpcError::invalid_params(format!("event {i}: unknown gamepad axis {name:?}"))
                })?;
            let value = value
                .ok_or_else(|| RpcError::invalid_params(format!("event {i}: gamepad_axis needs `value`")))?;
            let range = match axis {
                GamepadAxis::LeftTrigger | GamepadAxis::RightTrigger => 0.0..=1.0,
                _ => -1.0..=1.0,
            };
            if !range.contains(&value) {
                return Err(RpcError::invalid_params(format!(
                    "event {i}: {name} `value` must be {}..={}",
                    range.start(),
                    range.end()
                )));
            }
            PadMessage::Axis(GamepadAxisChanged {
                device,
                axis,
                value: value as f32,
            })
        }
        other => {
            return Err(RpcError::invalid_params(format!(
                "event {i}: {other:?} is not a gamepad event"
            )));
        }
    })
}

/// Writes one parsed gamepad message.
fn write_pad_message(world: &mut World, message: PadMessage) {
    match message {
        PadMessage::Connected(m) => {
            world.write_message(m);
        }
        PadMessage::Disconnected(m) => {
            world.write_message(m);
        }
        PadMessage::Button(m) => {
            world.write_message(m);
        }
        PadMessage::Axis(m) => {
            world.write_message(m);
        }
        PadMessage::Motion(m) => {
            world.write_message(m);
        }
    }
}

fn primary_window(world: &mut World) -> Result<Entity, RpcError> {
    let mut q = world.query_filtered::<Entity, With<PrimaryWindow>>();
    q.iter(world).next().ok_or_else(|| {
        RpcError::not_found(
            "no primary window yet",
            "wait for the app to resume (lifecycle Started)",
        )
    })
}

/// An action value: a number (x), `[x, y(, z)]` or `{x, y(, z)}`.
fn action_value(value: &Value) -> Result<regia_core::math::Vec3, RpcError> {
    use regia_core::math::Vec3;
    let f = |v: &Value| v.as_f64().map(|n| n as f32);
    Ok(match value {
        Value::Number(n) => Vec3::new(n.as_f64().unwrap_or(0.0) as f32, 0.0, 0.0),
        Value::Array(items) => Vec3::new(
            items.first().and_then(f).unwrap_or(0.0),
            items.get(1).and_then(f).unwrap_or(0.0),
            items.get(2).and_then(f).unwrap_or(0.0),
        ),
        Value::Object(map) => Vec3::new(
            map.get("x").and_then(f).unwrap_or(0.0),
            map.get("y").and_then(f).unwrap_or(0.0),
            map.get("z").and_then(f).unwrap_or(0.0),
        ),
        other => {
            return Err(RpcError::invalid_params(format!(
                "action value must be a number, [x, y(, z)] or {{x, y(, z)}}: {other}"
            )));
        }
    })
}

/// `play.inject_input`: raw events and/or scheduled action values.
pub(crate) fn inject_input(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let events = crate::params::opt_array(params, "events")?
        .cloned()
        .unwrap_or_default();
    let actions = crate::params::opt_array(params, "actions")?
        .cloned()
        .unwrap_or_default();
    if events.is_empty() && actions.is_empty() {
        return Err(RpcError::invalid_params(
            "`events` (raw input events) and/or `actions` ({action, value, at_frame?, duration_frames?}) are required",
        ));
    }
    // Validate the whole batch before writing anything, so a rejected call injects nothing.
    let mut window_events = false;
    let mut pad_events = false;
    let mut gyro_events = false;
    for (i, e) in events.iter().enumerate() {
        check_event_fields(e)?;
        let kind = crate::params::opt_str(e, "type")?;
        if is_pad_event(kind) {
            pad_message(i, e)?;
            pad_events = true;
            gyro_events |= kind == Some("gamepad_gyro");
            continue;
        }
        if !matches!(
            kind,
            Some("key" | "mouse_button" | "cursor" | "wheel" | "touch" | "back")
        ) {
            return Err(RpcError::invalid_params(format!(
                "event {i}: unknown type {kind:?} ({EVENT_TYPES})"
            )));
        }
        if kind == Some("wheel") {
            wheel_unit(e)?;
        }
        window_events = true;
    }
    if (pad_events && world.get_resource::<Messages<GamepadButtonChanged>>().is_none())
        || (gyro_events && world.get_resource::<Messages<GamepadMotion>>().is_none())
    {
        return Err(RpcError::new(
            crate::protocol::UNSUPPORTED,
            "play_inject_no_gamepads",
            "this app reads no gamepads",
            "gamepad events need regia_input::InputPlugin",
        ));
    }
    let frame = world.resource::<Time>().frame_count();
    let mut parsed_actions = Vec::with_capacity(actions.len());
    for (i, action) in actions.iter().enumerate() {
        let name = crate::params::opt_str(action, "action")?
            .ok_or_else(|| RpcError::invalid_params(format!("actions[{i}]: `action` is required")))?;
        let default_value = Value::from(0);
        let value = action_value(action.get("value").unwrap_or(&default_value))?;
        // Clamped so `at_frame + duration` cannot overflow in the injection queue (ADR-1034).
        let at_frame = crate::params::opt_u64(action, "at_frame")?
            .unwrap_or(frame)
            .min(frame.saturating_add(MAX_SCHEDULE_AHEAD_FRAMES))
            .min(MAX_SCHEDULE_FRAME);
        let duration = crate::params::opt_u64(action, "duration_frames")?
            .unwrap_or(1)
            .min(MAX_HOLD_FRAMES);
        parsed_actions.push((name, value, at_frame, duration));
    }
    if !actions.is_empty() && world.get_resource::<regia_input::InputInjection>().is_none() {
        return Err(RpcError::new(
            crate::protocol::UNSUPPORTED,
            "F0013",
            "no InputInjection in this app",
            "action injection needs regia_input::InputPlugin",
        ));
    }
    if !events.is_empty() {
        // Raw events target a window; gamepad events and scheduled actions do not need one.
        let window = if window_events {
            primary_window(world)?
        } else {
            Entity::PLACEHOLDER
        };
        for (i, e) in events.iter().enumerate() {
            match crate::params::opt_str(e, "type")? {
                kind if is_pad_event(kind) => {
                    let message = pad_message(i, e)?;
                    write_pad_message(world, message);
                }
                Some("key") => {
                    let scancode = crate::params::opt_u64(e, "scancode")?;
                    let text = crate::params::opt_str(e, "text")?;
                    let physical = if let Some(code) = scancode {
                        format!("scancode:{code}")
                    } else {
                        crate::params::opt_str(e, "key")?
                            .unwrap_or("Unidentified")
                            .to_string()
                    };
                    // A scancode is the physical key. Its logical key stays empty. A name with
                    // no text still copies the name, as before.
                    let logical = if scancode.is_some() {
                        String::new()
                    } else {
                        text.map(str::to_string).unwrap_or_else(|| physical.clone())
                    };
                    let state = state_of(e)?;
                    let synthetic = crate::params::opt_bool(e, "synthetic")?.unwrap_or(false);
                    let typed = crate::params::opt_str(e, "typed")?;
                    let input = world.write_message(KeyboardInput {
                        window,
                        physical_key: physical,
                        logical_key: logical,
                        state,
                        repeat: false,
                        timestamp: regia_platform::InputTimestamp::ZERO,
                    });
                    // The marks follow their key, as the platform runner writes them (ADR-14498).
                    if let Some(input) = input {
                        if synthetic {
                            world.write_message(KeySynthetic { window, input });
                        }
                        if let Some(typed) = TextTyped::from_key(window, typed, state, synthetic) {
                            world.write_message(typed);
                        }
                    }
                }
                Some("mouse_button") => {
                    let button = match crate::params::opt_str(e, "button")?.unwrap_or("left") {
                        "right" => MouseButton::Right,
                        "middle" => MouseButton::Middle,
                        "back" => MouseButton::Back,
                        "forward" => MouseButton::Forward,
                        _ => MouseButton::Left,
                    };
                    world.write_message(MouseButtonInput {
                        window,
                        button,
                        state: state_of(e)?,
                        timestamp: regia_platform::InputTimestamp::ZERO,
                    });
                }
                Some("cursor") => {
                    world.write_message(CursorMoved {
                        window,
                        position: (event_number(e, "x")?, event_number(e, "y")?),
                        timestamp: regia_platform::InputTimestamp::ZERO,
                    });
                }
                Some("wheel") => {
                    let unit = wheel_unit(e)?;
                    world.write_message(MouseWheel {
                        window,
                        delta: (event_number(e, "dx")? as f32, event_number(e, "dy")? as f32),
                        unit,
                        timestamp: regia_platform::InputTimestamp::ZERO,
                    });
                }
                Some("touch") => {
                    let phase = match crate::params::opt_str(e, "phase")?.unwrap_or("started") {
                        "moved" => TouchPhase::Moved,
                        "ended" => TouchPhase::Ended,
                        "cancelled" => TouchPhase::Cancelled,
                        _ => TouchPhase::Started,
                    };
                    let id = crate::params::opt_u64(e, "id")?.unwrap_or(0);
                    let input = world.write_message(TouchInput {
                        window,
                        id,
                        phase,
                        position: (event_number(e, "x")?, event_number(e, "y")?),
                        timestamp: regia_platform::InputTimestamp::ZERO,
                    });
                    // A force-capable screen's pressure, 0..1 (validated by `check_event_fields`;
                    // spec 140 § 6.1, ADR-10925), linked to this exact touch event.
                    if let (Some(pressure), Some(input)) = (crate::params::opt_f64(e, "pressure")?, input) {
                        world.write_message(regia_platform::TouchForce {
                            window,
                            id,
                            input,
                            pressure: pressure as f32,
                        });
                    }
                }
                Some("back") => {
                    world.write_message(BackPressed);
                }
                other => {
                    return Err(RpcError::invalid_params(format!(
                        "event {i}: unknown type {other:?} ({EVENT_TYPES})"
                    )));
                }
            }
        }
    }
    if let Some(mut control) = world.get_resource_mut::<AgentTimeControl>() {
        let keys = events
            .iter()
            .filter(|e| e.get("type").and_then(Value::as_str) == Some("key"))
            .count() as u64;
        control.injected_events += events.len() as u64;
        control.injected_keys += keys;
    }
    let mut scheduled = 0;
    if let Some(mut injection) = world.get_resource_mut::<regia_input::InputInjection>() {
        for (name, value, at_frame, duration) in parsed_actions {
            injection.schedule(name, value, at_frame, duration);
            scheduled += 1;
        }
    }
    Ok(json!({
        "injected": events.len(),
        "scheduled": scheduled,
        "frame": frame,
    }))
}

/// The raw event types `play.inject_input` accepts, as its errors list them.
const EVENT_TYPES: &str = "key, mouse_button, cursor, wheel, touch, back, gamepad_button, gamepad_axis, \
                           gamepad_connect, gamepad_disconnect, gamepad_gyro";

/// Furthest ahead `play.inject_input` schedules an action (about 46 hours at 60 Hz).
const MAX_SCHEDULE_AHEAD_FRAMES: u64 = 10_000_000;
/// Longest an injected action is held (about 4.6 hours at 60 Hz).
const MAX_HOLD_FRAMES: u64 = 1_000_000;

/// What an evaluation found: the verdict, a human-readable detail line for reports, and the
/// error when the condition could not be evaluated at all.
#[derive(Debug, Clone, PartialEq)]
pub struct Finding {
    /// Does the condition hold?
    pub holds: bool,
    /// One-line explanation ("Transform.translation.y = 2.1, expected gte 2.0").
    pub detail: String,
    /// Why the condition could not be evaluated.
    pub error: Option<String>,
}

impl Finding {
    fn holds(detail: impl Into<String>) -> Self {
        Self {
            holds: true,
            detail: detail.into(),
            error: None,
        }
    }
    fn fails(detail: impl Into<String>) -> Self {
        Self {
            holds: false,
            detail: detail.into(),
            error: None,
        }
    }
    fn broken(error: impl Into<String>) -> Self {
        let error = error.into();
        Self {
            holds: false,
            detail: error.clone(),
            error: Some(error),
        }
    }
}

/// Compares a serialised value against the expected one with a predicate op.
fn compare(actual: &Value, op: &str, expected: &Value) -> Result<bool, String> {
    let numbers = (actual.as_f64(), expected.as_f64());
    let ok = match op {
        "eq" => match numbers {
            (Some(a), Some(b)) => {
                // Relative f32 tolerance: a value stored as f32 equals the f64 the caller typed.
                a == b || (a - b).abs() <= f64::from(f32::EPSILON) * a.abs().max(b.abs()).max(1.0)
            }
            _ => actual == expected,
        },
        "ne" => !compare(actual, "eq", expected)?,
        "gt" | "gte" | "lt" | "lte" => {
            let (Some(a), Some(b)) = numbers else {
                return Err(format!("op {op:?} needs numbers, got {actual} vs {expected}"));
            };
            match op {
                "gt" => a > b,
                "gte" => a >= b,
                "lt" => a < b,
                _ => a <= b,
            }
        }
        other => return Err(format!("unknown op {other:?} (eq, ne, gt, gte, lt, lte)")),
    };
    Ok(ok)
}

/// A dotted path into a JSON value ("translation.y"); numeric parts index arrays ("texts.0").
fn json_path<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    let mut current = value;
    for part in path.split('.') {
        current = match (current, part.parse::<usize>()) {
            (Value::Array(items), Ok(index)) => items.get(index)?,
            _ => current.get(part)?,
        };
    }
    Some(current)
}

/// A JSON snapshot of a well-known resource, for `resource` predicates. Arbitrary reflected
/// resources are listed by `resources.list`; predicate access goes through the typed handlers
/// the engine already exposes.
fn resource_snapshot(world: &mut World, name: &str) -> Result<Value, String> {
    match name {
        "GameSettings" => crate::framework::settings_get(world, &json!({}))
            .map(|v| v["settings"].clone())
            .map_err(|e| e.message),
        "SimCounters" => crate::framework::sim_counters(world)
            .map(|v| {
                let mut object = serde_json::Map::new();
                if let Some(map) = v.as_object() {
                    for (k, val) in map {
                        object.insert(k.clone(), val.clone());
                    }
                }
                Value::Object(object)
            })
            .map_err(|e| e.message),
        "Stage" => crate::stage::current(world, &json!({})).map_err(|e| e.message),
        "Diagnostics" => Ok(diagnostics_value(world)),
        "StreamStats" => Ok(crate::stream::stats_snapshot(world)),
        "BoxCutCache" => Ok(crate::destruction_draw::box_cut_snapshot(world)),
        "Sculpt" => crate::sculpt::snapshot(world).map_err(|e| e.message),
        "QuickDraw" => crate::quick::snapshot(world),
        "Splats" => crate::gaussian_splats::inspect(world, &json!({})).map_err(|e| e.message),
        "QuickDraw2d" => crate::quick::draw2d_snapshot(world),
        "QuickModel" => crate::quick_app::model_snapshot(world),
        "QuickLoop" => crate::quick_app::loop_snapshot(world),
        "RenderStats" => crate::skinned_stats::get(world).map_err(|e| e.message),
        "InputRebind" => crate::input_rebind::state(world, &json!({})).map_err(|e| e.message),
        "Announcer" => {
            let audio = world
                .get_resource::<regia_audio::Audio>()
                .ok_or_else(|| "no Audio in this app".to_owned())?;
            let playing = audio.announcer_line();
            let pacing = audio.announcer_pacing(playing.map_or("", |(bank, _)| bank));
            Ok(
                json!({"playing_bank": playing.map(|(bank, _)| bank), "playing_line_id": playing.map(|(_, index)| index),
                "queued": audio.announcer_queued(), "minimum_gap_ms": u64::try_from(pacing.1.as_millis()).unwrap_or(u64::MAX), "gap_remaining_ms": pacing.2 * 1000.0}),
            )
        }
        "Time" => {
            let time = world.resource::<Time>();
            Ok(json!({
                "frame": time.frame_count(),
                "elapsed_secs": time.elapsed_secs(),
                "time_scale": time.time_scale,
                "paused": time.paused,
            }))
        }
        // The content manager's requests as `content.progress` answers, in id order
        // (spec 40 § 5 recipe step 3 waits on `requests.0.state == "Mounted"`).
        "Content" => {
            let Some(manager) = world.get_resource::<regia_asset::content::ContentManager>() else {
                return Err("no ContentManager in this app".to_owned());
            };
            let requests: Vec<Value> = manager
                .request_snapshots()
                .into_iter()
                .map(|(id, p)| {
                    json!({
                        "request": id,
                        "state": p.state,
                        "done": p.done,
                        "total": p.total,
                        "chunks": p.chunks.iter().map(|(name, state, done, total)| {
                            json!({
                                "name": name,
                                "state": state.label(),
                                "done": done,
                                "total": total,
                            })
                        }).collect::<Vec<_>>(),
                    })
                })
                .collect();
            Ok(json!({
                "build_id": manager.manifest().build_id,
                "requests": requests,
            }))
        }
        "Weather" => Ok(crate::weather::predicate_snapshot(world)),
        "Clouds" => crate::clouds::get(world).map_err(|e| e.message),
        "PhysicsRecorder" => {
            let recorder = world
                .get_resource::<regia_physics::PhysicsRecorder>()
                .ok_or_else(|| "no PhysicsRecorder in this app".to_owned())?;
            let status = recorder.status();
            Ok(json!({
                "state": status.state.as_str(),
                "frames": status.frames,
                "segments": status.segments,
                "capture_id": status.capture_id,
                "first_step": status.step_range.map(|range| range.0),
                "last_step": status.step_range.map(|range| range.1),
            }))
        }
        "BeachLab" => crate::beach_lab::snapshot(world),
        "GpuPhysics" => crate::gpu_physics::expect_snapshot(world),
        other => reflected_resource_snapshot(world, other).ok_or_else(|| {
            format!(
                "resource {other:?} has no predicate snapshot — supported: GameSettings, StreamStats, \
                 BoxCutCache, SimCounters, Diagnostics, Time, Sculpt, QuickDraw, QuickDraw2d, QuickModel, QuickLoop, Content, Stage, InputRebind, Announcer, Weather, Clouds, RenderStats, PhysicsRecorder, BeachLab, Splats, GpuPhysics, \
                 and any resource registered with #[reflect(Resource)] by short or full type path (e.g. KitGameState)"
            )
        }),
    }
}

/// A reflected resource as JSON, found by short or full type path: the fallback for gameplay
/// resources (e.g. the kit's `KitGameState`) that have no typed handler. `None` when the type is
/// not registered as a reflected resource or is not in the world.
fn reflected_resource_snapshot(world: &World, name: &str) -> Option<Value> {
    use regia_ecs::reflect::serde::TypedReflectSerializer;
    let registry = world.get_resource::<AppTypeRegistry>()?.clone();
    let registry = registry.read();
    let registration = registry
        .get_with_short_type_path(name)
        .or_else(|| registry.get_with_type_path(name))?;
    // A `#[reflect(Resource)]` type is a marker, not a `ReflectComponent`. Bevy stores each
    // resource as a component on its resource entity; `get_reflect` reads that value.
    registration.data::<ReflectResource>()?;
    let type_id = registration.type_id();
    let id = world.components().get_valid_id(type_id)?;
    let entity = world.resource_entities().get(id)?;
    let value = world.get_reflect(entity, type_id).ok()?;
    serde_json::to_value(TypedReflectSerializer::new(value.as_partial_reflect(), &registry)).ok()
}

/// The Diagnostics resource as JSON (also `play.get_diagnostics`).
fn diagnostics_value(world: &World) -> Value {
    let mut out = diagnostics_base(world);
    // Game frames and injected input, for a caller in another process (ADR-7831).
    if let (Some(control), Value::Object(map)) = (world.get_resource::<AgentTimeControl>(), &mut out) {
        map.insert("game_frames".into(), json!(control.game_frames));
        map.insert("injected_events".into(), json!(control.injected_events));
        map.insert("injected_keys".into(), json!(control.injected_keys));
    }
    if let Value::Object(map) = &mut out
        && let Some(propagation) = propagation_value(world)
    {
        map.insert("propagation".into(), propagation);
    }
    out
}

/// The last transform propagation run as JSON: the [`PropagationMode`] in force, the
/// deterministic counters of [`PropagationStats`], whether the walk fanned out, and the path
/// (`serial` or `batched`) with the wall time of that run in milliseconds. `None` before the
/// scene plugin's cache exists. `propagation_ms` is a diagnostic, not a budget.
///
/// [`PropagationMode`]: regia_scene::propagate::PropagationMode
/// [`PropagationStats`]: regia_scene::propagate::PropagationStats
fn propagation_value(world: &World) -> Option<Value> {
    use regia_scene::propagate::{PropagationCache, PropagationMode};
    let cache = world.get_resource::<PropagationCache>()?;
    let stats = cache.last_run();
    let mode = match world
        .get_resource::<PropagationMode>()
        .copied()
        .unwrap_or_default()
    {
        PropagationMode::Snapshot => "snapshot",
        PropagationMode::ChangeTicks => "change_ticks",
    };
    Some(json!({
        "mode": mode,
        "tracked": stats.tracked,
        "changed": stats.changed,
        "roots": stats.roots,
        "visited": stats.visited,
        "recomputed": stats.recomputed,
        "settled": stats.settled,
        "snapshot_gets": stats.snapshot_gets,
        "affines": stats.affines,
        "parallel": cache.last_run_parallel(),
        "workers": cache.last_run_workers(),
        "dirty_roots": cache.last_run_dirty_roots(),
        "path": cache.last_run_path(),
        "propagation_ms": cache.last_run_ms(),
    }))
}

/// The Diagnostics fields of [`diagnostics_value`].
fn diagnostics_base(world: &World) -> Value {
    let time = world.resource::<Time>();
    match world.get_resource::<regia_app::Diagnostics>() {
        Some(d) => json!({
            "fps": d.fps,
            "frame_time_avg_ms": d.frame_time_avg.as_secs_f64() * 1000.0,
            "fps_1pct_low": d.fps_1pct_low,
            "entity_count": d.entity_count,
            "draw_calls": d.draw_calls,
            "allocated_bytes": d.allocated_bytes,
            "frames": d.frames,
            "paused": time.paused,
        }),
        None => json!({
            "note": "no Diagnostics in this app (add regia_app::DiagnosticsPlugin)",
            "frame": time.frame_count(),
            "elapsed_secs": time.elapsed_secs(),
            "paused": time.paused,
        }),
    }
}

/// Unwraps a typed parameter read inside [`evaluate`]; a wrong-typed field makes the condition
/// `broken` with the `invalid_params` message (ADR-2622).
macro_rules! cond {
    ($read:expr) => {
        match $read {
            Ok(value) => value,
            Err(error) => return Finding::broken(error.message),
        }
    };
}

/// Evaluates one `play.expect` condition.
///
/// `Ok((holds, detail))` means the grammar accepted the condition.
/// `Err` means it is not a condition, or the world cannot resolve it.
/// The split is the same one the functional-test condition hook uses.
pub fn evaluate_predicate(world: &mut World, condition: &Value) -> Result<(bool, String), String> {
    let finding = evaluate(world, condition);
    match finding.error {
        Some(error) => Err(error),
        None => Ok((finding.holds, finding.detail)),
    }
}

/// Evaluates one condition (atoms and combinators, see the guide's testing page).
#[doc(hidden)]
pub fn evaluate(world: &mut World, condition: &Value) -> Finding {
    let Some(fields) = condition.as_object() else {
        return Finding::broken(format!("condition must be an object: {condition}"));
    };
    // Combinators.
    if let Some(all) = cond!(crate::params::opt_array(fields, "all")) {
        let mut detail = String::new();
        for sub in all {
            let finding = evaluate(world, sub);
            detail.push_str(&finding.detail);
            if !finding.holds {
                return Finding {
                    holds: false,
                    detail,
                    error: finding.error,
                };
            }
        }
        return Finding::holds(detail);
    }
    if let Some(any) = cond!(crate::params::opt_array(fields, "any")) {
        let mut detail = String::new();
        let mut errors = Vec::new();
        for sub in any {
            let finding = evaluate(world, sub);
            detail.push_str(&finding.detail);
            if finding.holds {
                return Finding::holds(format!("any of: {detail}"));
            }
            errors.extend(finding.error);
        }
        return Finding::fails(format!("none of: {detail}")).with_errors(errors);
    }
    if let Some(not) = fields.get("not") {
        let finding = evaluate(world, not);
        if finding.error.is_some() {
            return finding; // a broken condition does not become true by negation
        }
        return Finding {
            holds: !finding.holds,
            detail: format!("not({})", finding.detail),
            error: None,
        };
    }
    // Tween atom: { predicate: "ui.tweening", entity?, is? } (book/agents/ui-animation.md).
    if cond!(crate::params::opt_str(fields, "predicate")) == Some("ui.tweening") {
        return match crate::ui_tween::predicate(world, condition) {
            Ok((true, detail)) => Finding::holds(detail),
            Ok((false, detail)) => Finding::fails(detail),
            Err(error) => Finding::broken(error),
        };
    }
    // Theme fade atom: { predicate: "ui.theme_fading", is? } (book/agents/ui-theme-switch.md).
    if cond!(crate::params::opt_str(fields, "predicate")) == Some("ui.theme_fading") {
        return match crate::ui_theme_mode::predicate(world, condition) {
            Ok((true, detail)) => Finding::holds(detail),
            Ok((false, detail)) => Finding::fails(detail),
            Err(error) => Finding::broken(error),
        };
    }
    // UI atoms: { predicate: "ui.node_exists" | "ui.node_state", ...filters } (book/agents/ui.md).
    if let Some(name) =
        cond!(crate::params::opt_str(fields, "predicate")).filter(|name| name.starts_with("ui."))
    {
        return match crate::ui::predicate(world, name, condition) {
            Ok((true, detail)) => Finding::holds(detail),
            Ok((false, detail)) => Finding::fails(detail),
            Err(error) => Finding::broken(error),
        };
    }
    // Exposure atom: { predicate: "exposure_settled", tolerance? } (book/agents/exposure-zones.md).
    if cond!(crate::params::opt_str(fields, "predicate")) == Some("exposure_settled") {
        return match crate::exposure::settled_predicate(world, condition) {
            Ok((true, detail)) => Finding::holds(detail),
            Ok((false, detail)) => Finding::fails(detail),
            Err(error) => Finding::broken(error),
        };
    }
    // Distance atom: { a, b, op: within|beyond, meters }.
    if let Some(op) =
        cond!(crate::params::opt_str(fields, "op")).filter(|op| *op == "within" || *op == "beyond")
    {
        let (Some(a), Some(b), Some(meters)) = (
            fields.get("a"),
            fields.get("b"),
            cond!(crate::params::opt_f64(fields, "meters")),
        ) else {
            return Finding::broken("distance atom needs a, b and meters");
        };
        let registry = world.resource::<AppTypeRegistry>().clone();
        let registry = registry.read();
        let pa = match crate::scene::resolve_entity(world, a).and_then(|e| {
            crate::scene::translation_of(world, &registry, e)
                .ok_or_else(|| "a: entity has no Transform".to_string())
        }) {
            Ok(p) => p,
            Err(e) => return Finding::broken(e),
        };
        let pb = match crate::scene::resolve_entity(world, b).and_then(|e| {
            crate::scene::translation_of(world, &registry, e)
                .ok_or_else(|| "b: entity has no Transform".to_string())
        }) {
            Ok(p) => p,
            Err(e) => return Finding::broken(e),
        };
        let distance = ((pa[0] - pb[0]).powi(2) + (pa[1] - pb[1]).powi(2) + (pa[2] - pb[2]).powi(2)).sqrt();
        let holds = if op == "within" {
            distance <= meters
        } else {
            distance >= meters
        };
        return if holds {
            Finding::holds(format!("distance = {distance:.3} m, {op} {meters} m"))
        } else {
            Finding::fails(format!("distance = {distance:.3} m, {op} {meters} m"))
        };
    }
    // Live dial atom: { predicate: "tune.value", id, value } (book/agents/live-tuning.md).
    // Reads the committed value. A queued edit does not count until the sim applies it.
    if cond!(crate::params::opt_str(fields, "predicate")) == Some("tune.value") {
        return match crate::tune::expect_value(world, condition) {
            Ok((true, detail)) => Finding::holds(detail),
            Ok((false, detail)) => Finding::fails(detail),
            Err(error) => Finding::broken(error),
        };
    }
    // Resource atom: { resource, path?, op, value }.
    if let Some(resource) = cond!(crate::params::opt_str(fields, "resource")) {
        return evaluate_snapshot(
            resource_snapshot(world, resource),
            resource,
            cond!(crate::params::opt_str(fields, "path")).unwrap_or(""),
            cond!(crate::params::opt_str(fields, "op")).unwrap_or("eq"),
            fields.get("value"),
        );
    }
    // State atom: { state, op?, value } — the state's current value, null while it does not exist.
    if let Some(state) = cond!(crate::params::opt_str(fields, "state")) {
        return evaluate_snapshot(
            crate::states::state_snapshot(world, state),
            state,
            "",
            cond!(crate::params::opt_str(fields, "op")).unwrap_or("eq"),
            fields.get("value"),
        );
    }
    // Logs atom: { logs_contain: text }.
    if let Some(text) = cond!(crate::params::opt_str(fields, "logs_contain")) {
        use regia_core::log::ring::{LogQuery, recent};
        let query = LogQuery {
            contains: Some(text.to_string()),
            limit: Some(usize::MAX),
            ..LogQuery::default()
        };
        let (records, _) = recent(&query);
        let count = records.len();
        return if count > 0 {
            Finding::holds(format!("logs contain {text:?} ({count} records)"))
        } else {
            Finding::fails(format!("logs do not contain {text:?}"))
        };
    }
    // Events atom: { events_contain: text } or { events_contain: { kind?, contains? } }.
    if let Some(events) = fields.get("events_contain") {
        let (kind, contains) = match events {
            Value::String(text) => (None, Some(text.clone())),
            Value::Object(map) => (
                cond!(crate::params::opt_str(map, "kind")).map(String::from),
                cond!(crate::params::opt_str(map, "contains")).map(String::from),
            ),
            _ => return Finding::broken(format!("events_contain must be text or an object: {events}")),
        };
        let log = world
            .get_resource::<crate::events::AgentEventLog>()
            .map(|l| l.records_snapshot(usize::MAX))
            .unwrap_or_default();
        let matched = log
            .iter()
            .filter(|r| kind.as_deref().is_none_or(|k| r.kind == k))
            .filter(|r| {
                contains
                    .as_deref()
                    .is_none_or(|c| serde_json::to_string(&r.data).unwrap_or_default().contains(c))
            })
            .count();
        return if matched > 0 {
            Finding::holds(format!("events match ({matched} records)"))
        } else {
            Finding::fails("no recorded event matches")
        };
    }
    // Field atom: { entity, component, path?, op, value }.
    let (Some(component), Some(op), expected) = (
        cond!(crate::params::opt_str(fields, "component")),
        cond!(crate::params::opt_str(fields, "op")),
        fields.get("value"),
    ) else {
        return Finding::broken(format!(
            "not a condition: expected entity/component/op, resource, state, logs_contain or \
             events_contain — {condition}"
        ));
    };
    let Some(entity_ref) = fields.get("entity") else {
        return Finding::broken(format!("field atom needs `entity`: {condition}"));
    };
    let entity = match crate::scene::resolve_entity(world, entity_ref) {
        Ok(entity) => entity,
        Err(e) => return Finding::broken(e),
    };
    let registry = world.resource::<AppTypeRegistry>().clone();
    let registry = registry.read();
    let resolved = match crate::scene::resolve_component(&registry, component) {
        Ok(resolved) => resolved,
        Err(e) => return Finding::broken(e.message),
    };
    let Ok(entity_cell) = world.get_entity(entity) else {
        return Finding::broken(format!("entity {} does not exist", entity.to_bits()));
    };
    let Some(value) = resolved.data.reflect(entity_cell) else {
        return Finding::broken(format!("entity has no {component}"));
    };
    // The path navigates reflection field names ("translation.y"), so it works for struct
    // fields however the leaf serialises.
    let path = cond!(crate::params::opt_str(fields, "path")).unwrap_or("");
    let leaf: &dyn regia_ecs::reflect::PartialReflect = if path.is_empty() {
        value.as_partial_reflect()
    } else {
        match value.reflect_path(path) {
            Ok(leaf) => leaf,
            Err(_) => return Finding::broken(format!("no field `{path}` in {component}")),
        }
    };
    let actual = match crate::scene::serialize_reflect(leaf, &registry) {
        Ok(actual) => actual,
        Err(e) => return Finding::broken(format!("cannot serialize {component}.{path}: {e}")),
    };
    let Some(expected) = expected else {
        return Finding::broken("field atom needs `value` to compare against");
    };
    let holds = match compare(&actual, op, expected) {
        Ok(holds) => holds,
        Err(e) => return Finding::broken(e),
    };
    let target = if path.is_empty() {
        component.to_string()
    } else {
        format!("{component}.{path}")
    };
    if holds {
        Finding::holds(format!("{target} = {actual}, {op} {expected}"))
    } else {
        Finding::fails(format!("{target} = {actual}, expected {op} {expected}"))
    }
}

impl Finding {
    /// Attaches evaluation errors to a failing finding (for the `any` combinator).
    fn with_errors(mut self, errors: Vec<String>) -> Self {
        if let Some(error) = errors.into_iter().next() {
            self.error = Some(error);
        }
        self
    }
}

/// Compares a snapshot field against the expectation (shared by the resource atom).
fn evaluate_snapshot(
    snapshot: Result<Value, String>,
    resource: &str,
    path: &str,
    op: &str,
    expected: Option<&Value>,
) -> Finding {
    let snapshot = match snapshot {
        Ok(snapshot) => snapshot,
        Err(e) => return Finding::broken(e),
    };
    let actual = if path.is_empty() {
        snapshot.clone()
    } else {
        match json_path(&snapshot, path) {
            Some(v) => v.clone(),
            None => return Finding::broken(format!("no field `{path}` in {resource}")),
        }
    };
    let Some(expected) = expected else {
        return Finding::broken(format!("resource atom needs `value`: {actual}"));
    };
    let holds = match compare(&actual, op, expected) {
        Ok(holds) => holds,
        Err(e) => return Finding::broken(e),
    };
    let target = if path.is_empty() {
        resource.to_string()
    } else {
        format!("{resource}.{path}")
    };
    if holds {
        Finding::holds(format!("{target} = {actual}, {op} {expected}"))
    } else {
        Finding::fails(format!("{target} = {actual}, expected {op} {expected}"))
    }
}

/// `play.wait_until`: defer the reply until the condition holds or the deadline passes.
#[doc(hidden)]
pub fn wait_until(
    world: &mut World,
    params: &Value,
    id: Value,
    reply: Sender<Response>,
) -> Result<(), RpcError> {
    let Some(condition) = params.get("condition").filter(|c| c.is_object()) else {
        return Err(RpcError::new(
            crate::protocol::INVALID_PARAMS,
            "F0014",
            "`condition` (a predicate object, see the guide's testing page) is required",
            "atoms: { entity, component, path, op, value }, { a, b, op: within|beyond, meters }, \
             { resource, path, op, value }, { logs_contain }, { events_contain }; combinators: \
             { all }, { any }, { not }",
        ));
    };
    let timeout = Duration::from_millis(
        crate::params::opt_u64(params, "timeout_ms")?
            .unwrap_or(10_000)
            .min(120_000),
    );
    let pending = world
        .get_resource::<WaitQueue>()
        .map_or(0, |queue| queue.waiters.len());
    if pending >= MAX_WAITERS {
        return Err(crate::seeing::too_many_pending("play.wait_until", MAX_WAITERS));
    }
    world
        .get_resource_or_insert_with(WaitQueue::default)
        .waiters
        .push(Waiter {
            condition: condition.clone(),
            deadline: Instant::now() + timeout,
            started: Instant::now(),
            last_error: None,
            id,
            reply,
        });
    Ok(())
}

/// `Last`: polls every pending `wait_until` condition; answers when it holds or times out.
pub fn advance_waiters(world: &mut World) {
    let mut queue = world.remove_resource::<WaitQueue>().unwrap_or_default();
    let frame = world.resource::<Time>().frame_count();
    let mut remove = Vec::new();
    for (index, waiter) in queue.waiters.iter_mut().enumerate() {
        let finding = evaluate(world, &waiter.condition);
        waiter.last_error = finding.error.clone();
        if finding.holds {
            let waited = waiter.started.elapsed();
            let _ = waiter.reply.send(Response::ok(
                waiter.id.clone(),
                json!({
                    "satisfied": true,
                    "frame": frame,
                    "waited_ms": waited.as_millis() as u64,
                    "detail": finding.detail,
                }),
            ));
            remove.push(index);
        } else if Instant::now() >= waiter.deadline {
            let waited = waiter.started.elapsed();
            let _ = waiter.reply.send(Response::ok(
                waiter.id.clone(),
                json!({
                    "satisfied": false,
                    "frame": frame,
                    "waited_ms": waited.as_millis() as u64,
                    "last_error": waiter.last_error,
                    "detail": finding.detail,
                }),
            ));
            remove.push(index);
        }
    }
    for index in remove.into_iter().rev() {
        queue.waiters.remove(index);
    }
    world.insert_resource(queue);
}

/// `play.expect`: evaluate assertions now and report pass/fail per assertion.
#[doc(hidden)]
pub fn expect(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let assertions = crate::params::opt_array(params, "assertions")?
        .filter(|a| !a.is_empty())
        .ok_or_else(|| RpcError::invalid_params("`assertions` (a non-empty array) is required"))?;
    let mut results = Vec::new();
    let mut passed = 0;
    let mut failed = 0;
    for (index, assertion) in assertions.iter().enumerate() {
        let name = crate::params::opt_str(assertion, "name")?
            .map(String::from)
            .unwrap_or_else(|| format!("assertion {index}"));
        let Some(condition) = assertion.get("condition") else {
            return Err(RpcError::invalid_params(format!(
                "assertions[{index}] ({name}) needs a `condition`"
            )));
        };
        let finding = evaluate(world, condition);
        let entry = json!({
            "name": name,
            "pass": finding.holds,
            "detail": finding.detail,
            "error": finding.error,
        });
        if finding.holds {
            passed += 1;
        } else {
            failed += 1;
        }
        results.push(entry);
    }
    Ok(json!({
        "results": results,
        "passed": passed,
        "failed": failed,
        "pass": failed == 0,
    }))
}

/// `play.get_diagnostics`.
pub(crate) fn get_diagnostics(world: &mut World) -> Value {
    diagnostics_value(world)
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_core::math::{Quat, Vec3};
    use regia_scene::Transform;

    fn app() -> App {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.add_plugins(regia_framework::settings::SettingsPlugin);
        app.insert_resource(regia_framework::settings::SettingsPath(None));
        app.register_type::<Transform>();
        app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(16)));
        // The plugin's own wiring, minus the server: step/wait_until are driven by these.
        app.init_resource::<AgentTimeControl>()
            .add_systems(Last, (advance_step, advance_waiters));
        app
    }

    #[test]
    fn physics_recorder_resource_snapshot_reports_the_capture() {
        let mut app = App::new();
        app.add_plugins((
            MinimalPlugins,
            regia_physics::PhysicsPlugin,
            regia_physics::PhysicsRecorderPlugin,
        ));
        app.world_mut()
            .resource_mut::<regia_physics::PhysicsRecorder>()
            .start(regia_physics::recorder::RecordChannels::default(), "snap");
        let snap = resource_snapshot(app.world_mut(), "PhysicsRecorder").expect("snapshot");
        assert_eq!(snap["state"], "recording");
        assert_eq!(snap["frames"], 0);
    }

    #[test]
    fn weather_and_cloud_predicates_expose_transition_and_renderer_state() {
        let mut world = World::new();
        world.insert_resource(regia_vfx::Weather::default());
        let weather = resource_snapshot(&mut world, "Weather").expect("weather snapshot");
        assert_eq!(weather["transitioning"], false);
        assert!(weather.get("aerial_tables").is_none());
        world.insert_resource(regia_render::CloudSettings::coverage_layer(1.0));
        let clouds = resource_snapshot(&mut world, "Clouds").expect("cloud snapshot");
        assert_eq!(clouds["coverage"], 1.0);
        assert_eq!(clouds["direct_sun"]["renderer_frame"], 0);
        assert_eq!(clouds["direct_sun"]["renderer_settled"], false);
    }

    fn spawn_at(world: &mut World, name: &str, translation: [f32; 3]) -> Entity {
        world
            .spawn((
                Name::new(name.to_string()),
                Transform {
                    translation: translation.into(),
                    rotation: Quat::IDENTITY,
                    scale: Vec3::ONE,
                },
            ))
            .id()
    }

    #[test]
    fn the_theme_fading_atom_routes_to_the_resolver() {
        let mut world = World::new();
        let atom = serde_json::json!({ "predicate": "ui.theme_fading", "is": false });
        let broken = evaluate(&mut world, &atom);
        assert!(
            !broken.holds && broken.error.is_some(),
            "no UI: {}",
            broken.detail
        );
        world.init_resource::<regia_ui::ThemeResolver>();
        assert!(evaluate(&mut world, &atom).holds, "nothing fades before a swap");
        let running = serde_json::json!({ "predicate": "ui.theme_fading" });
        assert!(!evaluate(&mut world, &running).holds);
        let negated = serde_json::json!({ "not": { "predicate": "ui.theme_fading" } });
        assert!(evaluate(&mut world, &negated).holds);
    }

    #[test]
    fn json_paths_index_arrays_and_quick_draw_is_a_predicate_resource() {
        let v = serde_json::json!({ "texts": ["SCORE 1", "PAUSED"], "by_kind": { "text": 2 } });
        assert_eq!(json_path(&v, "texts.1"), Some(&serde_json::json!("PAUSED")));
        assert_eq!(json_path(&v, "texts.2"), None);
        assert_eq!(json_path(&v, "by_kind.text"), Some(&serde_json::json!(2)));
        let mut world = World::new();
        assert!(resource_snapshot(&mut world, "QuickDraw").is_err());
        world.insert_resource(regia_quick::QuickDrawStats {
            texts: vec!["GAME OVER".into()],
            ..Default::default()
        });
        let snap = resource_snapshot(&mut world, "QuickDraw").expect("snapshot");
        assert_eq!(json_path(&snap, "texts.0"), Some(&serde_json::json!("GAME OVER")));
    }

    /// A gameplay resource without a typed handler.
    #[derive(Resource, Reflect, Default)]
    #[reflect(Resource, Default)]
    struct ScoreBoard {
        score: i64,
    }

    #[test]
    fn reflected_resources_are_predicate_resources_by_type_path() {
        let mut world = World::new();
        world.init_resource::<AppTypeRegistry>();
        world
            .resource::<AppTypeRegistry>()
            .write()
            .register::<ScoreBoard>();
        assert!(
            resource_snapshot(&mut world, "ScoreBoard").is_err(),
            "registered, not inserted"
        );
        world.insert_resource(ScoreBoard { score: 5 });
        let snap = resource_snapshot(&mut world, "ScoreBoard").expect("snapshot");
        assert_eq!(json_path(&snap, "score"), Some(&serde_json::json!(5)));
        let full = std::any::type_name::<ScoreBoard>();
        assert!(resource_snapshot(&mut world, full).is_ok(), "{full}");
        let atom = serde_json::json!({ "resource": "ScoreBoard", "path": "score", "op": "gte", "value": 5 });
        assert!(evaluate(&mut world, &atom).holds);
        let unknown = resource_snapshot(&mut world, "NoSuchResource").expect_err("unknown");
        assert!(unknown.contains("#[reflect(Resource)]"), "{unknown}");
    }

    #[test]
    fn huge_time_scale_and_step_counts_are_refused() {
        let mut app = app();
        app.update();
        assert!(set_time_scale(app.world_mut(), &json!({ "scale": 1e39 })).is_err());
        assert_eq!(app.world().resource::<Time>().time_scale, 1.0, "unchanged");

        let (tx, _rx) = crossbeam_channel::bounded(1);
        let err = step(
            app.world_mut(),
            &json!({ "frames": 1_000_000_000_000_000_000u64 }),
            json!(1),
            tx,
        );
        assert!(err.is_err());
        let control = app.world().resource::<AgentTimeControl>();
        assert!(control.stepping.is_none() && !control.paused, "nothing was armed");
    }

    #[test]
    fn events_contain_matches_a_record_older_than_the_newest_200() {
        let mut app = app();
        let mut log = crate::events::AgentEventLog::default();
        log.push(0, "toast", serde_json::json!({ "text": "NEEDLE" }));
        for i in 0..250 {
            log.push(0, "toast", serde_json::json!({ "text": format!("filler {i}") }));
        }
        app.insert_resource(log);
        let finding = evaluate(
            app.world_mut(),
            &serde_json::json!({ "events_contain": "NEEDLE" }),
        );
        assert!(finding.holds, "{finding:?}");
    }

    #[test]
    fn not_of_a_broken_condition_stays_broken() {
        let mut app = app();
        let finding = evaluate(
            app.world_mut(),
            &serde_json::json!({
                "not": { "entity": 1u64 << 40, "component": "Transform", "op": "eq", "value": 0 }
            }),
        );
        assert!(!finding.holds, "{finding:?}");
        assert!(finding.error.is_some(), "{finding:?}");
    }

    #[test]
    fn pause_step_and_time_scale() {
        let mut app = app();
        app.update();
        let paused = set_paused(app.world_mut(), true).expect("pauses");
        assert_eq!(paused["paused"], true);
        assert!(app.world().resource::<Time>().paused);

        let (tx, rx) = crossbeam_channel::bounded(1);
        step(app.world_mut(), &json!({ "frames": 3 }), json!(1), tx).expect("defers");
        for _ in 0..3 {
            app.update();
        }
        let response = rx.recv_timeout(Duration::from_secs(1)).expect("answered");
        assert!(
            response.error.is_none(),
            "{:?}",
            response.error.map(|e| e.message)
        );
        assert!(
            app.world().resource::<Time>().paused,
            "paused again after the step"
        );

        let scale = set_time_scale(app.world_mut(), &json!({ "scale": 0.5 })).expect("scales");
        assert_eq!(scale["before"], 1.0);
        assert_eq!(scale["after"], 0.5);
        let tenth = set_time_scale(app.world_mut(), &json!({ "scale": 0.1 })).expect("scales");
        assert_eq!(tenth["after"], f64::from(0.1_f32), "reports the stored f32");
        assert!(set_time_scale(app.world_mut(), &json!({ "scale": -1 })).is_err());
    }

    /// The game-time delta of each frame, in `Update`.
    #[derive(Resource, Default)]
    struct SeenDeltas(Vec<Duration>);

    fn note_delta(time: Res<Time>, mut seen: ResMut<SeenDeltas>) {
        seen.0.push(time.delta());
    }

    fn step_frames_seen(app: &mut App, frames: u64) -> Vec<Duration> {
        app.init_resource::<SeenDeltas>().add_systems(Update, note_delta);
        app.update();
        set_paused(app.world_mut(), true).expect("pauses");
        app.world_mut().resource_mut::<SeenDeltas>().0.clear();
        let (tx, rx) = crossbeam_channel::bounded(1);
        step(app.world_mut(), &json!({ "frames": frames }), json!(1), tx).expect("defers");
        for _ in 0..frames {
            app.update();
        }
        let answer = rx.recv_timeout(Duration::from_secs(1)).expect("answered");
        assert!(answer.error.is_none(), "{:?}", answer.error.map(|e| e.message));
        std::mem::take(&mut app.world_mut().resource_mut::<SeenDeltas>().0)
    }

    /// KI-GP-040: a stepped frame advances game time by one fixed step, however long the frame
    /// took on the wall clock (a loaded host made a frame's clamped wall delta cover the whole
    /// stair flight in one frame). Fails before ADR-10141: the frames then carry wall-clock
    /// deltas of a few microseconds each.
    #[test]
    fn every_stepped_frame_advances_one_fixed_step_not_the_wall_clock() {
        let mut app = app();
        app.insert_resource(TimeUpdateStrategy::Automatic);
        let deltas = step_frames_seen(&mut app, 4);
        let one = Duration::from_secs_f64(1.0 / 60.0);
        assert_eq!(deltas, vec![one; 4], "four frames of one 60 Hz step each");
        assert_eq!(
            *app.world().resource::<TimeUpdateStrategy>(),
            TimeUpdateStrategy::Automatic,
            "the wall clock comes back when the step ends"
        );
        assert!(app.world().resource::<AgentTimeControl>().step_strategy.is_none());
    }

    /// The step follows the app's fixed-step rate, so one stepped frame is one `FixedUpdate`.
    #[test]
    fn a_step_uses_the_fixed_time_rate_and_restores_a_missing_strategy() {
        let mut app = app();
        app.world_mut().remove_resource::<TimeUpdateStrategy>();
        app.init_resource::<FixedTime>();
        app.world_mut().resource_mut::<FixedTime>().hz = 20.0;
        let deltas = step_frames_seen(&mut app, 3);
        assert_eq!(deltas, vec![Duration::from_millis(50); 3]);
        assert!(
            app.world().get_resource::<TimeUpdateStrategy>().is_none(),
            "no strategy resource before, none after"
        );
    }

    /// An app that already pins its frame delta keeps it.
    #[test]
    fn a_step_keeps_an_app_that_pins_its_own_frame_delta() {
        let mut app = app();
        let deltas = step_frames_seen(&mut app, 2);
        assert_eq!(deltas, vec![Duration::from_millis(16); 2]);
        assert_eq!(
            *app.world().resource::<TimeUpdateStrategy>(),
            TimeUpdateStrategy::ManualDuration(Duration::from_millis(16))
        );
    }

    /// A `play.step` the next `PreUpdate` dispatches (as the server does).
    #[derive(Resource)]
    struct PendingStep(Option<(u64, Sender<Response>)>);

    fn dispatch_pending_step(world: &mut World) {
        let Some((frames, reply)) = world
            .get_resource_mut::<PendingStep>()
            .and_then(|mut p| p.0.take())
        else {
            return;
        };
        step(world, &json!({ "frames": frames }), json!(1), reply).expect("defers");
    }

    #[test]
    fn a_step_dispatched_on_a_paused_frame_runs_that_many_frames_of_game_time() {
        // The server dispatches in `PreUpdate`, after `First` took the paused frame's zero
        // delta: that frame used to count as the first stepped frame, so `frames: 1` ran no game
        // time at all and `frames: n` ran n - 1 frames.
        let mut app = app();
        app.add_systems(PreUpdate, dispatch_pending_step);
        app.update();
        set_paused(app.world_mut(), true).expect("pauses");
        app.update();
        for frames in [1u64, 3] {
            let before = app.world().resource::<Time>().elapsed();
            let (tx, rx) = crossbeam_channel::bounded(1);
            app.insert_resource(PendingStep(Some((frames, tx))));
            let mut updates = 0u64;
            while rx.is_empty() && updates < 10 {
                app.update();
                updates += 1;
            }
            let response = rx.try_recv().expect("answered");
            assert!(
                response.error.is_none(),
                "{:?}",
                response.error.map(|e| e.message)
            );
            let ran = app.world().resource::<Time>().elapsed() - before;
            assert_eq!(
                ran,
                Duration::from_millis(16) * frames as u32,
                "{frames} frame(s) of game time"
            );
            assert_eq!(updates, frames + 1, "the dispatch frame plus the stepped frames");
            assert!(app.world().resource::<Time>().paused, "paused again");
            app.update();
            assert_eq!(
                app.world().resource::<Time>().elapsed() - before,
                ran,
                "no game time after the step"
            );
        }
    }

    /// `Time::paused` and the delta each `Update` saw, in frame order.
    #[derive(Resource, Default)]
    struct SeenPause(Vec<(bool, Duration)>);

    fn note_pause(time: Res<Time>, mut seen: ResMut<SeenPause>) {
        seen.0.push((time.paused, time.delta()));
    }

    /// Pauses an app that dispatches steps in `PreUpdate`, then runs `steps` (frames per
    /// `play.step`), each after `between` extra paused frames; returns what `Update` saw from
    /// the pause on.
    fn stepped_pause_states(steps: &[u64], between: usize) -> Vec<(bool, Duration)> {
        let mut app = app();
        app.init_resource::<SeenPause>()
            .add_systems(PreUpdate, dispatch_pending_step)
            .add_systems(Update, note_pause);
        app.update();
        set_paused(app.world_mut(), true).expect("pauses");
        app.update();
        app.world_mut().resource_mut::<SeenPause>().0.clear();
        for &frames in steps {
            for _ in 0..between {
                app.update();
            }
            let (tx, rx) = crossbeam_channel::bounded(1);
            app.insert_resource(PendingStep(Some((frames, tx))));
            let mut updates = 0;
            while rx.is_empty() && updates < 100 {
                app.update();
                updates += 1;
            }
            let answer = rx.try_recv().expect("answered");
            assert!(answer.error.is_none(), "{:?}", answer.error.map(|e| e.message));
            assert!(
                app.world().resource::<Time>().paused,
                "paused again after the step"
            );
        }
        std::mem::take(&mut app.world_mut().resource_mut::<SeenPause>().0)
    }

    /// ADR-11492: the frame a `play.step` is dispatched on (in `PreUpdate`, after `First` took the
    /// paused frame's zero delta) stays paused for the rest of that frame. Fails before: the step
    /// lifted `Time::paused` at once, so `Update` saw an unpaused frame with no game time, which
    /// coroutine frame waits (`Co::game_frame`), the audio and media holds, the sim-host hold and
    /// VFX streaks count as a game frame.
    #[test]
    fn a_step_dispatched_inside_a_paused_frame_leaves_that_frame_paused() {
        let seen = stepped_pause_states(&[1], 0);
        assert_eq!(
            seen,
            vec![(true, Duration::ZERO), (false, Duration::from_millis(16))],
            "the dispatch frame is paused, the stepped frame runs one frame of game time"
        );
    }

    /// ADR-11492: what `Update` sees under one-frame steps does not depend on how many paused
    /// frames run between them, and counts as many unpaused frames as one step of all of them
    /// (a coroutine's `wait_frames` ends on the same stepped frame). Fails before: each one-frame
    /// step added an unpaused zero-time dispatch frame, so four steps counted eight game frames.
    #[test]
    fn one_frame_steps_count_the_unpaused_frames_one_long_step_counts() {
        let unpaused = |seen: &[(bool, Duration)]| -> Vec<Duration> {
            seen.iter()
                .filter(|(paused, _)| !paused)
                .map(|(_, delta)| *delta)
                .collect()
        };
        let long = stepped_pause_states(&[4], 0);
        assert_eq!(unpaused(&long), vec![Duration::from_millis(16); 4]);
        for between in [0, 1, 3] {
            let short = stepped_pause_states(&[1, 1, 1, 1], between);
            assert_eq!(
                unpaused(&short),
                unpaused(&long),
                "{between} paused frame(s) between one-frame steps"
            );
            assert!(
                short.iter().all(|(paused, delta)| *paused == delta.is_zero()),
                "{between} paused frame(s) between: every zero-time frame is a paused frame: {short:?}"
            );
        }
    }

    /// A step called between frames (a test, the editor console) lifts the pause at once: the
    /// next frame is the first stepped frame, as before ADR-11492.
    #[test]
    fn a_step_called_between_frames_runs_from_the_next_frame() {
        let mut app = app();
        app.init_resource::<SeenPause>().add_systems(Update, note_pause);
        app.update();
        set_paused(app.world_mut(), true).expect("pauses");
        app.update();
        app.world_mut().resource_mut::<SeenPause>().0.clear();
        let (tx, rx) = crossbeam_channel::bounded(1);
        step(app.world_mut(), &json!({ "frames": 2 }), json!(1), tx).expect("defers");
        assert!(
            !app.world().resource::<Time>().paused,
            "lifted at once between frames"
        );
        app.update();
        app.update();
        assert!(rx.try_recv().is_ok(), "answered after two frames");
        assert_eq!(
            app.world().resource::<SeenPause>().0,
            vec![(false, Duration::from_millis(16)); 2]
        );
    }

    /// A `play.pause` after a step's deferred resume, inside the same frame, keeps the game
    /// paused: the later call decides. The step it cut short answers at once, `paused: true` at
    /// the frame it was called on, and no game time runs after it (ADR-11726). Fails before: the
    /// step stayed armed, counted the next five paused frames and answered success with no game
    /// time run.
    #[test]
    fn a_pause_after_a_deferred_resume_keeps_the_game_paused() {
        let mut app = app();
        app.update();
        set_paused(app.world_mut(), true).expect("pauses");
        app.update();
        let frame = app.world().resource::<Time>().frame_count();
        let elapsed = app.world().resource::<Time>().elapsed();
        let strategy = app.world().get_resource::<TimeUpdateStrategy>().copied();
        // As if inside frame `frame + 1`: its `Last` has not run yet.
        app.world_mut().resource_mut::<AgentTimeControl>().ended_frame = Some(frame.saturating_sub(1));
        let (tx, rx) = crossbeam_channel::bounded(1);
        step(app.world_mut(), &json!({ "frames": 5 }), json!(1), tx).expect("defers");
        assert!(app.world().resource::<Time>().paused, "deferred inside the frame");
        assert!(app.world().resource::<AgentTimeControl>().resume_at_frame_end);
        set_paused(app.world_mut(), true).expect("pauses");
        assert!(!app.world().resource::<AgentTimeControl>().resume_at_frame_end);
        let answer = rx.try_recv().expect("the cut-short step answers at once");
        assert!(answer.error.is_none(), "{:?}", answer.error.map(|e| e.message));
        let result = answer.result.expect("a result");
        assert_eq!(result["paused"], json!(true));
        assert_eq!(result["frame"], json!(frame), "no frame ran");
        let control = app.world().resource::<AgentTimeControl>();
        assert!(control.stepping.is_none() && control.step_dispatch_frame.is_none());
        assert_eq!(
            app.world().get_resource::<TimeUpdateStrategy>().copied(),
            strategy,
            "the clock strategy is back"
        );
        for _ in 0..6 {
            app.update();
        }
        assert!(app.world().resource::<Time>().paused, "still paused");
        assert_eq!(
            app.world().resource::<Time>().elapsed(),
            elapsed,
            "no game time ran"
        );
    }

    /// ADR-11726: a `play.pause` in the middle of a running step ends it there: it answers at
    /// once with the frames of game time it ran, and the frames after the pause are not counted
    /// as stepped frames. Fails before: the step answered success three paused frames later.
    #[test]
    fn a_pause_during_a_step_ends_it_with_the_frames_it_ran() {
        let mut app = app();
        app.add_systems(PreUpdate, dispatch_pending_step);
        app.update();
        set_paused(app.world_mut(), true).expect("pauses");
        app.update();
        let before = app.world().resource::<Time>().elapsed();
        let (tx, rx) = crossbeam_channel::bounded(1);
        app.insert_resource(PendingStep(Some((5, tx))));
        // The dispatch frame, then two stepped frames.
        for _ in 0..3 {
            app.update();
        }
        assert!(rx.is_empty(), "still stepping");
        set_paused(app.world_mut(), true).expect("pauses");
        let answer = rx.try_recv().expect("answered at the pause");
        let result = answer.result.expect("a result");
        assert_eq!(result["paused"], json!(true));
        let ran = app.world().resource::<Time>().elapsed() - before;
        assert_eq!(ran, Duration::from_millis(32), "two stepped frames ran");
        for _ in 0..5 {
            app.update();
        }
        assert_eq!(
            app.world().resource::<Time>().elapsed() - before,
            ran,
            "no game time after the pause"
        );
        assert!(app.world().resource::<AgentTimeControl>().stepping.is_none());
    }

    #[test]
    fn a_step_sent_while_running_starts_after_its_dispatch_frame() {
        // Unpaused, the dispatch frame took its delta in `First`, before the call (the wall
        // clock's, for an app on `Automatic`): it is not a stepped frame, so the two stepped
        // frames follow it (ADR-11538; it counted as the first stepped frame under ADR-1411).
        let mut app = app();
        app.add_systems(PreUpdate, dispatch_pending_step);
        app.update();
        let before = app.world().resource::<Time>().elapsed();
        let (tx, rx) = crossbeam_channel::bounded(1);
        app.insert_resource(PendingStep(Some((2, tx))));
        let mut updates = 0u64;
        while rx.is_empty() && updates < 10 {
            app.update();
            updates += 1;
        }
        assert!(rx.try_recv().is_ok(), "answered");
        assert_eq!(updates, 3, "the dispatch frame plus the two stepped frames");
        assert_eq!(
            app.world().resource::<Time>().elapsed() - before,
            Duration::from_millis(48),
            "the dispatch frame's 16 ms plus two stepped frames of 16 ms"
        );
    }

    #[test]
    fn a_second_step_while_stepping_is_rejected() {
        let mut app = app();
        app.update();
        let (tx, _rx) = crossbeam_channel::bounded(1);
        step(app.world_mut(), &json!({ "frames": 5 }), json!(1), tx).expect("defers");
        let (tx2, _rx2) = crossbeam_channel::bounded(1);
        let err = step(app.world_mut(), &json!({ "frames": 1 }), json!(2), tx2).expect_err("rejects");
        assert_eq!(err.data.as_ref().and_then(|d| d["code"].as_str()), Some("F0009"));
    }

    /// ADR-11635: the stage carry's hook answers a running step before the world is dropped (the
    /// reply channel would otherwise disconnect and the server would answer `F0006`).
    #[test]
    fn a_stage_change_answers_a_running_step_with_stage_changed() {
        let mut app = app();
        app.update();
        let (tx, rx) = crossbeam_channel::bounded(1);
        step(app.world_mut(), &json!({ "frames": 50 }), json!(7), tx).expect("defers");
        app.update();
        answer_step_at_stage_change(&mut app);
        let carried = regia_app::stage::take_carried(app.world_mut());
        assert!(carried.is_empty(), "the hook carries nothing");
        let answer = rx.try_recv().expect("answered before the world drops");
        assert_eq!(answer.id, json!(7));
        let data = answer.error.and_then(|e| e.data).expect("an error with data");
        assert_eq!(data["code"], STAGE_CHANGED, "{data}");
        assert_eq!(data["frames_left"], 49, "one of 50 frames ran: {data}");
        let control = app.world().resource::<AgentTimeControl>();
        assert!(control.stepping.is_none() && control.step_strategy.is_none());
        drop(app);
        assert!(rx.try_recv().is_err(), "exactly one answer");
    }

    #[test]
    fn field_distance_resource_logs_and_event_conditions() {
        let mut app = app();
        let a = spawn_at(app.world_mut(), "Player", [0.0, 0.0, 0.0]);
        let b = spawn_at(app.world_mut(), "Door", [3.0, 0.0, 4.0]); // 5 m away
        let world = app.world_mut();

        // Field atom by id and by name; comparison ops both ways.
        let finding = evaluate(
            world,
            &json!({
                "entity": a.to_bits(), "component": "Transform",
                "path": "translation.x", "op": "eq", "value": 0.0
            }),
        );
        assert!(finding.holds, "{finding:?}");
        let finding = evaluate(
            world,
            &json!({
                "entity": { "name": "Door" }, "component": "Transform",
                "path": "translation.x", "op": "gte", "value": 1.0
            }),
        );
        assert!(finding.holds, "{finding:?}");
        let finding = evaluate(
            world,
            &json!({
                "entity": a.to_bits(), "component": "Transform",
                "path": "translation.x", "op": "gt", "value": 0.5
            }),
        );
        assert!(!finding.holds && finding.error.is_none(), "{finding:?}");

        // Distance atom.
        let finding = evaluate(
            world,
            &json!({
                "a": { "name": "Player" }, "b": { "name": "Door" }, "op": "within", "meters": 6.0
            }),
        );
        assert!(finding.holds, "{finding:?}");
        let finding = evaluate(
            world,
            &json!({
                "a": a.to_bits(), "b": b.to_bits(), "op": "within", "meters": 4.0
            }),
        );
        assert!(!finding.holds, "{finding:?}");
        let finding = evaluate(
            world,
            &json!({
                "a": a.to_bits(), "b": b.to_bits(), "op": "beyond", "meters": 4.0
            }),
        );
        assert!(finding.holds, "{finding:?}");

        // Resource atom against GameSettings.
        let finding = evaluate(
            world,
            &json!({
                "resource": "GameSettings", "path": "input.sensitivity", "op": "eq", "value": 1.0
            }),
        );
        assert!(finding.holds, "{finding:?}");
        let finding = evaluate(
            world,
            &json!({
                "resource": "Time", "path": "frame", "op": "gte", "value": 0
            }),
        );
        assert!(finding.holds, "{finding:?}");
        let finding = evaluate(
            world,
            &json!({
                "resource": "Nope", "op": "eq", "value": 0
            }),
        );
        assert!(
            finding.error.is_some(),
            "unknown resources are broken, not false: {finding:?}"
        );

        // Combinators.
        let finding = evaluate(
            world,
            &json!({
                "all": [
                    { "entity": a.to_bits(), "component": "Transform", "path": "translation.x", "op": "eq", "value": 0.0 },
                    { "not": { "entity": a.to_bits(), "component": "Transform", "path": "translation.x", "op": "eq", "value": 1.0 } },
                ]
            }),
        );
        assert!(finding.holds, "{finding:?}");
        let finding = evaluate(
            world,
            &json!({
                "any": [
                    { "entity": a.to_bits(), "component": "Transform", "path": "translation.x", "op": "gt", "value": 99.0 },
                    { "entity": { "name": "Door" }, "component": "Transform", "path": "translation.z", "op": "eq", "value": 4.0 },
                ]
            }),
        );
        assert!(finding.holds, "{finding:?}");

        // Bad conditions are reported, not panicked on.
        assert!(
            evaluate(
                world,
                &json!({ "entity": 1u64 << 40, "component": "Transform", "op": "eq", "value": 0 })
            )
            .error
            .is_some()
        );
        assert!(
            evaluate(
                world,
                &json!({ "entity": a.to_bits(), "component": "Nope", "op": "eq", "value": 0 })
            )
            .error
            .is_some()
        );
        assert!(evaluate(world, &json!(42)).error.is_some());
    }

    #[test]
    fn pending_waiters_are_capped() {
        let mut app = app();
        let condition = json!({
            "condition": { "resource": "Time", "path": "frame", "op": "gte", "value": u64::MAX },
            "timeout_ms": 120_000,
        });
        let mut replies = Vec::new();
        for i in 0..MAX_WAITERS {
            let (tx, rx) = crossbeam_channel::bounded(1);
            wait_until(app.world_mut(), &condition, json!(i), tx).expect("queued");
            replies.push(rx);
        }
        let (tx, _rx) = crossbeam_channel::bounded(1);
        let error = wait_until(app.world_mut(), &condition, json!("one more"), tx).expect_err("capped");
        assert_eq!(error.code, crate::protocol::INVALID_REQUEST);
        assert_eq!(
            error.data.as_ref().and_then(|d| d["code"].as_str()),
            Some("too_many_pending")
        );
        assert_eq!(app.world().resource::<WaitQueue>().waiters.len(), MAX_WAITERS);
    }

    #[test]
    fn wait_until_answers_when_the_condition_becomes_true() {
        let mut app = app();
        app.update();
        let a = spawn_at(app.world_mut(), "Mover", [0.0, 0.0, 0.0]);
        let (tx, rx) = crossbeam_channel::bounded(1);
        wait_until(
            app.world_mut(),
            &json!({
                "condition": {
                    "entity": { "name": "Mover" }, "component": "Transform",
                    "path": "translation.y", "op": "gte", "value": 2.0
                },
                "timeout_ms": 5000,
            }),
            json!(1),
            tx,
        )
        .expect("defers");

        // Nothing yet.
        app.update();
        assert!(rx.try_recv().is_err());
        // Move the entity past the threshold (scoped borrow releases before the update).
        {
            let mut transform = app.world_mut().get_mut::<Transform>(a).expect("transform");
            transform.translation.y = 2.5;
        }
        app.update();
        let response = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("answered once true");
        let result = response.result.expect("satisfied");
        assert_eq!(result["satisfied"], true);
        assert!(result["waited_ms"].is_number(), "wait time reported: {result}");
    }

    #[test]
    fn wait_until_times_out_with_satisfied_false() {
        let mut app = app();
        app.update();
        let (tx, rx) = crossbeam_channel::bounded(1);
        wait_until(
            app.world_mut(),
            &json!({
                "condition": { "entity": { "component": "NopeThere" }, "component": "Transform", "op": "eq", "value": 0 },
                "timeout_ms": 30,
            }),
            json!(1),
            tx,
        )
        .expect("defers");
        std::thread::sleep(Duration::from_millis(60));
        app.update();
        let response = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("answered on timeout");
        let result = response.result.expect("timeout is a result, not an error");
        assert_eq!(result["satisfied"], false);
        assert!(
            result["last_error"].is_string(),
            "the unresolvable entity is reported: {result}"
        );
    }

    #[test]
    fn expect_reports_each_assertion() {
        let mut app = app();
        app.update();
        let a = spawn_at(app.world_mut(), "Player", [1.0, 0.0, 0.0]);
        let bits = a.to_bits();
        let report = expect(
            app.world_mut(),
            &json!({ "assertions": [
                { "name": "player at x=1", "condition": { "entity": bits, "component": "Transform", "path": "translation.x", "op": "eq", "value": 1.0 } },
                { "name": "player moved", "condition": { "entity": bits, "component": "Transform", "path": "translation.x", "op": "gt", "value": 5.0 } },
            ]}),
        )
        .expect("evaluates");
        assert_eq!(report["passed"], 1);
        assert_eq!(report["failed"], 1);
        assert_eq!(report["pass"], false);
        let results = report["results"].as_array().expect("results");
        assert_eq!(results[0]["pass"], true);
        assert_eq!(results[1]["pass"], false);
        assert!(
            results[1]["detail"]
                .as_str()
                .unwrap_or("")
                .contains("expected gt 5.0")
        );

        let broken = expect(
            app.world_mut(),
            &json!({ "assertions": [{ "condition": { "entity": 1u64 << 40, "component": "Transform", "op": "eq", "value": 0 } }] }),
        )
        .expect("broken conditions fail, not error");
        assert_eq!(broken["failed"], 1);
        assert!(broken["results"][0]["error"].is_string());
    }

    #[test]
    fn action_values_parse_all_three_shapes() {
        assert_eq!(action_value(&json!(1.0)).expect("number").x, 1.0);
        assert_eq!(action_value(&json!([1.0, -1.0])).expect("array").y, -1.0);
        assert_eq!(
            action_value(&json!({ "x": 1.0, "y": 2.0, "z": 3.0 }))
                .expect("object")
                .z,
            3.0
        );
        assert!(action_value(&json!("fast")).is_err());
    }

    #[test]
    fn inject_actions_schedule_into_input_injection() {
        let mut app = app();
        app.insert_resource(regia_input::InputInjection::default());
        app.update();
        let frame = app.world().resource::<Time>().frame_count();
        let result = inject_input(
            app.world_mut(),
            &json!({ "actions": [
                { "action": "Move", "value": [0.0, 1.0], "duration_frames": 3 },
                { "action": "Jump", "value": 1.0 },
            ]}),
        )
        .expect("schedules");
        assert_eq!(result["scheduled"], 2);
        let injection = app.world().resource::<regia_input::InputInjection>();
        assert_eq!(injection.value_for("Move", frame).map(|v| v.y), Some(1.0));
        assert_eq!(injection.value_for("Move", frame + 2).map(|v| v.y), Some(1.0));
        assert_eq!(injection.value_for("Move", frame + 3), None, "duration honored");
    }

    /// Spec 140 § 6.1 (ADR-10925): a touch event's `pressure` becomes a `TouchForce` for that
    /// finger; one out of 0..=1 refuses the whole batch before anything is written.
    #[test]
    fn a_touch_event_carries_its_pressure() {
        let mut app = app();
        app.add_message::<TouchInput>()
            .add_message::<regia_platform::TouchForce>();
        app.world_mut()
            .spawn((regia_platform::Window::default(), PrimaryWindow));
        let bad = inject_input(
            app.world_mut(),
            &json!({ "events": [
                { "type": "touch", "id": 3, "x": 1.0, "y": 2.0 },
                { "type": "touch", "id": 4, "x": 1.0, "y": 2.0, "pressure": 1.5 },
            ]}),
        )
        .expect_err("refused");
        assert_eq!(bad.code, crate::protocol::INVALID_PARAMS);
        assert!(
            app.world().resource::<Messages<TouchInput>>().is_empty(),
            "nothing written"
        );

        inject_input(
            app.world_mut(),
            &json!({ "events": [
                { "type": "touch", "id": 3, "phase": "started", "x": 10.0, "y": 20.0, "pressure": 0.25 },
                { "type": "touch", "id": 5, "phase": "started", "x": 30.0, "y": 20.0 },
            ]}),
        )
        .expect("injects");
        let forces: Vec<_> = app
            .world_mut()
            .resource_mut::<Messages<regia_platform::TouchForce>>()
            .drain()
            .map(|f| (f.id, f.pressure))
            .collect();
        assert_eq!(forces, [(3, 0.25)], "only the touch that set a pressure");
    }

    /// PIE-02 (KI-ED-006): `gamepad_*` events reach the game's `Gamepads` as an injected pad,
    /// with no window; a bad gamepad event refuses the whole batch; an app without gamepads
    /// says so.
    #[test]
    fn gamepad_events_drive_an_injected_pad_without_a_window() {
        let mut bare = app();
        let none = inject_input(
            bare.world_mut(),
            &json!({ "events": [{ "type": "gamepad_button", "button": "south" }] }),
        )
        .expect_err("no gamepads");
        assert_eq!(
            none.data
                .as_ref()
                .and_then(|d| d.get("code"))
                .and_then(Value::as_str),
            Some("play_inject_no_gamepads")
        );

        let mut app = app();
        app.add_plugins(regia_input::InputPlugin::default());
        app.update();
        for bad in [
            json!({ "type": "gamepad_button", "button": "jump" }),
            json!({ "type": "gamepad_button" }),
            json!({ "type": "gamepad_button", "button": "south", "value": 2.0 }),
            json!({ "type": "gamepad_axis", "axis": "left_stick_x" }),
            json!({ "type": "gamepad_axis", "axis": "left_trigger", "value": -0.5 }),
            json!({ "type": "gamepad_axis", "axis": "left_stick_x", "value": 0.5, "pad": 16 }),
            json!({ "type": "gamepad_axis", "axis": "left_stick_x", "value": "far" }),
        ] {
            let err = inject_input(
                app.world_mut(),
                &json!({ "events": [{ "type": "gamepad_button", "button": "north" }, bad] }),
            )
            .expect_err("refused");
            assert_eq!(err.code, crate::protocol::INVALID_PARAMS, "{bad}");
        }
        assert!(
            app.world()
                .resource::<Messages<GamepadButtonChanged>>()
                .is_empty(),
            "a refused batch writes nothing"
        );

        let out = inject_input(
            app.world_mut(),
            &json!({ "events": [
                { "type": "gamepad_connect", "pad": 1, "name": "Editor pad" },
                { "type": "gamepad_button", "pad": 1, "button": "DPadUp" },
                { "type": "gamepad_button", "pad": 1, "button": "right_trigger", "value": 0.75 },
                { "type": "gamepad_axis", "pad": 1, "axis": "left_stick_y", "value": -0.5 },
            ]}),
        )
        .expect("injects");
        assert_eq!(out["injected"], 4);
        app.update();
        let device = INJECTED_PAD_DEVICE + 1;
        let pads = app.world().resource::<regia_input::Gamepads>();
        assert_eq!(pads.name(device), Some("Editor pad"));
        assert!(pads.pressed(device, GamepadButton::DPadUp));
        assert!(pads.pressed(device, GamepadButton::RightTrigger));
        assert!((pads.axis(device, GamepadAxis::LeftStickY) + 0.5).abs() < 1e-6);

        inject_input(
            app.world_mut(),
            &json!({ "events": [
                { "type": "gamepad_button", "pad": 1, "button": "dpad_up", "state": "released" },
                { "type": "gamepad_axis", "pad": 1, "axis": "LeftStickY", "value": 0.0 },
            ]}),
        )
        .expect("releases");
        app.update();
        let pads = app.world().resource::<regia_input::Gamepads>();
        assert!(!pads.pressed(device, GamepadButton::DPadUp));
        assert!(pads.axis(device, GamepadAxis::LeftStickY).abs() < 1e-6);
        assert_eq!(app.world().resource::<AgentTimeControl>().injected_events, 6);
    }

    /// `gamepad_gyro` events feed an injected pad's gyro: one second of 1 rad/s yaw moves a gyro
    /// binding by its `Scale` sensitivity, and a bad rate or `up` refuses the whole batch.
    #[test]
    fn gamepad_gyro_events_drive_a_gyro_binding() {
        use regia_core::math::{Vec2, Vec3};
        use regia_input::{ActionKind, Binding, GyroSpace, InputConfig, InputSource, Modifier};
        const DT: f32 = 1.0 / 60.0;
        let sensitivity = 0.75;
        let config = InputConfig::new().action("Look", ActionKind::Axis2D).binding(
            Binding::new(
                "Look",
                InputSource::GamepadGyro {
                    space: GyroSpace::Local,
                },
            )
            .with_modifier(Modifier::Scale(Vec3::new(sensitivity, sensitivity, 0.0))),
        );
        let mut app = app();
        app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f32(DT)));
        app.add_plugins(regia_input::InputPlugin::new(config));
        app.update();

        for bad in [
            json!({ "type": "gamepad_gyro", "yaw": "fast" }),
            json!({ "type": "gamepad_gyro", "yaw": 1000.0 }),
            json!({ "type": "gamepad_gyro", "pitch": -101.0 }),
            json!({ "type": "gamepad_gyro", "yaw": 1.0, "up": [0.0, 0.0] }),
            json!({ "type": "gamepad_gyro", "yaw": 1.0, "up": [0.0, 0.0, 0.0] }),
            json!({ "type": "gamepad_gyro", "yaw": 1.0, "up": [0.0, "sky", 1.0] }),
            json!({ "type": "gamepad_gyro", "yaw": 1.0, "pad": 16 }),
        ] {
            let err = inject_input(
                app.world_mut(),
                &json!({ "events": [{ "type": "gamepad_gyro", "yaw": 1.0 }, bad] }),
            )
            .expect_err("refused");
            assert_eq!(err.code, crate::protocol::INVALID_PARAMS, "{bad}");
        }
        assert!(
            app.world().resource::<Messages<GamepadMotion>>().is_empty(),
            "a refused batch writes nothing"
        );

        let mut turned = Vec2::ZERO;
        for _ in 0..60 {
            inject_input(
                app.world_mut(),
                &json!({ "events": [{ "type": "gamepad_gyro", "pad": 2, "yaw": 1.0, "up": [0.0, 0.0, 1.0] }] }),
            )
            .expect("injects");
            app.update();
            turned += app.world().resource::<regia_input::Actions>().axis2d("Look") * DT;
        }
        assert!(
            (turned.x - sensitivity).abs() < 1e-3 && turned.y.abs() < 1e-6,
            "1 rad/s for 1 s at sensitivity {sensitivity} turns {turned:?}"
        );
        let pads = app.world().resource::<regia_input::Gamepads>();
        let gyro = pads
            .pad(INJECTED_PAD_DEVICE + 2)
            .and_then(|pad| pad.gyro)
            .expect("the injected pad has a gyro reading");
        assert_eq!((gyro.yaw, gyro.up), (1.0, Some([0.0, 0.0, 1.0])));

        inject_input(
            app.world_mut(),
            &json!({ "events": [{ "type": "gamepad_gyro", "pad": 2 }] }),
        )
        .expect("a still pad");
        app.update();
        assert_eq!(
            app.world().resource::<regia_input::Actions>().axis2d("Look"),
            Vec2::ZERO
        );
    }

    #[test]
    fn raw_code_names_inject_joystick_elements_outside_the_standard_layout() {
        assert_eq!(raw_code("raw:0x23"), Some(0x23));
        assert_eq!(raw_code("raw:35"), Some(35));
        assert_eq!(raw_code("raw:"), None);
        assert_eq!(raw_code("raw:0xzz"), None);
        assert_eq!(raw_code("south"), None);

        let mut app = app();
        app.add_plugins(regia_input::InputPlugin::default());
        app.update();
        let out = inject_input(
            app.world_mut(),
            &json!({ "events": [
                { "type": "gamepad_connect", "name": "test stick" },
                { "type": "gamepad_axis", "axis": "raw:0x23", "value": -0.25 },
                { "type": "gamepad_button", "button": "RAW:0X2C" },
            ]}),
        )
        .expect("injects raw elements");
        assert_eq!(out["injected"], 3);
        app.update();
        let pads = app.world().resource::<regia_input::Gamepads>();
        assert!((pads.axis(INJECTED_PAD_DEVICE, GamepadAxis::Raw(0x23)) + 0.25).abs() < 1e-6);
        assert!(pads.pressed(INJECTED_PAD_DEVICE, GamepadButton::Raw(0x2c)));

        let err = inject_input(
            app.world_mut(),
            &json!({ "events": [{ "type": "gamepad_axis", "axis": "raw:0x23", "value": 1.5 }] }),
        )
        .expect_err("a raw axis is -1..=1");
        assert_eq!(err.code, crate::protocol::INVALID_PARAMS);
    }

    #[test]
    fn rejected_inject_batches_commit_nothing() {
        let mut app = app();
        app.insert_resource(regia_input::InputInjection::default());
        app.update();
        // A good action followed by a bad one: neither is scheduled.
        let bad_action = inject_input(
            app.world_mut(),
            &json!({ "actions": [
                { "action": "Move", "value": 1.0 },
                { "value": 1.0 },
            ]}),
        );
        assert!(bad_action.is_err());
        assert_eq!(
            app.world()
                .resource::<regia_input::InputInjection>()
                .scheduled_count(),
            0
        );
        // A good event followed by an unknown type is refused as invalid params, before any
        // window lookup or write.
        let bad_event = inject_input(
            app.world_mut(),
            &json!({
                "events": [{ "type": "key", "key": "KeyA" }, { "type": "warp" }],
                "actions": [{ "action": "Move", "value": 1.0 }],
            }),
        )
        .expect_err("rejects");
        assert_eq!(bad_event.code, crate::protocol::INVALID_PARAMS);
        assert_eq!(
            app.world()
                .resource::<regia_input::InputInjection>()
                .scheduled_count(),
            0
        );
    }

    #[test]
    fn not_of_a_broken_condition_stays_broken_after_an_update() {
        let mut app = app();
        app.update();
        let finding = evaluate(
            app.world_mut(),
            &json!({ "not": { "entity": 1u64 << 40, "component": "Transform", "op": "eq", "value": 0 } }),
        );
        assert!(!finding.holds, "{finding:?}");
        assert!(finding.error.is_some(), "{finding:?}");
    }

    #[test]
    fn comparisons_handle_numbers_and_strings() {
        assert!(compare(&json!(2.0), "gte", &json!(1.0)).expect("works"));
        assert!(compare(&json!(2), "eq", &json!(2.0)).expect("integer vs float"));
        assert!(
            compare(&json!(f64::from(0.1_f32)), "eq", &json!(0.1)).expect("f32 vs f64"),
            "an f32-stored value equals the f64 the caller typed"
        );
        assert!(!compare(&json!(0.1), "eq", &json!(0.2)).expect("distinct"));
        assert!(!compare(&json!("a"), "eq", &json!("b")).expect("strings"));
        assert!(compare(&json!("a"), "eq", &json!("a")).expect("strings"));
        assert!(compare(&json!(2.0), "ne", &json!(3.0)).expect("ne"));
        assert!(compare(&json!("a"), "gt", &json!(1)).is_err(), "gt needs numbers");
        assert!(compare(&json!(1), "warp", &json!(1)).is_err(), "unknown op");
    }

    /// ADR-7831: `play.get_diagnostics` counts frames that ran game time and the raw events
    /// `play.inject_input` wrote, so a caller in another process (the editor's Game tab) sees a
    /// step advance exactly one game frame and a key reach this process.
    #[test]
    fn diagnostics_count_game_frames_and_injected_keys() {
        let mut app = app();
        app.add_systems(PreUpdate, dispatch_pending_step);
        app.world_mut()
            .spawn((regia_platform::Window::default(), PrimaryWindow));
        app.update();
        app.update();
        let running = get_diagnostics(app.world_mut())["game_frames"]
            .as_u64()
            .expect("game_frames");
        assert!(running >= 1, "frames with game time counted: {running}");
        set_paused(app.world_mut(), true).expect("pauses");
        app.update();
        let paused = get_diagnostics(app.world_mut())["game_frames"]
            .as_u64()
            .expect("game_frames");
        app.update();
        app.update();
        assert_eq!(
            get_diagnostics(app.world_mut())["game_frames"],
            paused,
            "no game frames while paused"
        );
        let (tx, rx) = crossbeam_channel::bounded(1);
        app.insert_resource(PendingStep(Some((1, tx))));
        for _ in 0..4 {
            app.update();
        }
        assert!(rx.try_recv().is_ok(), "the step answered");
        assert_eq!(
            get_diagnostics(app.world_mut())["game_frames"],
            paused + 1,
            "one step is exactly one game frame"
        );
        let out = inject_input(
            app.world_mut(),
            &json!({ "events": [
                { "type": "key", "key": "KeyW", "state": "pressed" },
                { "type": "key", "key": "KeyW", "state": "released" },
                { "type": "cursor", "x": 4.0, "y": 2.0 },
            ]}),
        )
        .expect("injects");
        assert_eq!(out["injected"], 3);
        let d = get_diagnostics(app.world_mut());
        assert_eq!(
            (d["injected_events"].as_u64(), d["injected_keys"].as_u64()),
            (Some(3), Some(2))
        );
    }

    /// `play.get_diagnostics` reports the last transform propagation run and the mode in force,
    /// and omits the key when no propagation cache exists.
    #[test]
    fn diagnostics_report_the_last_propagation_run() {
        use regia_scene::propagate::{PropagationCache, PropagationMode, propagate_transforms};
        let mut world = World::new();
        world.init_resource::<Time>();
        assert!(get_diagnostics(&mut world).get("propagation").is_none());
        world.init_resource::<PropagationCache>();
        let parent = world.spawn(Transform::default()).id();
        world.spawn((Transform::default(), ChildOf(parent)));
        propagate_transforms(&mut world);
        let first = get_diagnostics(&mut world)["propagation"].clone();
        assert_eq!(first["mode"], "snapshot", "{first}");
        assert_eq!(first["recomputed"], 2, "{first}");
        assert_eq!(
            (
                &first["parallel"],
                &first["workers"],
                &first["dirty_roots"],
                &first["path"]
            ),
            (&json!(false), &json!(1), &json!(1), &json!("serial")),
            "one dirty root stays on the calling thread: {first}"
        );
        assert!(first["propagation_ms"].as_f64().is_some(), "{first}");
        world.insert_resource(PropagationMode::ChangeTicks);
        propagate_transforms(&mut world);
        let clean = get_diagnostics(&mut world)["propagation"].clone();
        assert_eq!(clean["mode"], "change_ticks", "{clean}");
        assert_eq!(
            (clean["snapshot_gets"].as_u64(), clean["recomputed"].as_u64()),
            (Some(0), Some(0)),
            "{clean}"
        );
        assert_eq!(
            (&clean["workers"], &clean["dirty_roots"]),
            (&json!(0), &json!(0)),
            "{clean}"
        );
    }

    /// ADR-8452: a scancode is a physical key (`scancode:N`, empty logical key). Text on that
    /// event is `play_gate_text` and the batch writes nothing. A named key that omits text
    /// still copies the name into the logical key.
    #[test]
    fn a_scancode_is_a_physical_key_and_text_is_refused() {
        let mut app = app();
        app.add_message::<KeyboardInput>();
        app.world_mut()
            .spawn((regia_platform::Window::default(), PrimaryWindow));
        app.update();
        let refused = inject_input(
            app.world_mut(),
            &json!({ "events": [{
                "type": "key",
                "scancode": 28,
                "text": "confirm",
                "state": "pressed",
            }]}),
        )
        .expect_err("text with a scancode");
        assert_eq!(refused.code, crate::protocol::INVALID_PARAMS);
        assert_eq!(
            refused.data.as_ref().and_then(|data| data["code"].as_str()),
            Some("play_gate_text")
        );
        let written = app
            .world()
            .get_resource::<regia_ecs::prelude::Messages<KeyboardInput>>()
            .map(|messages| messages.get_cursor().read(messages).count())
            .unwrap_or(0);
        assert_eq!(written, 0, "a refused batch writes no key");

        inject_input(
            app.world_mut(),
            &json!({ "events": [
                { "type": "key", "scancode": 28, "state": "pressed" },
                { "type": "key", "key": "KeyW", "state": "pressed" },
            ]}),
        )
        .expect("scancode and a named key");
        let messages = app
            .world()
            .resource::<regia_ecs::prelude::Messages<KeyboardInput>>();
        let keys: Vec<KeyboardInput> = messages.get_cursor().read(messages).cloned().collect();
        assert_eq!(keys.len(), 2);
        assert_eq!(keys[0].physical_key, "scancode:28");
        assert_eq!(keys[0].logical_key, "");
        assert_eq!(keys[1].physical_key, "KeyW");
        assert_eq!(keys[1].logical_key, "KeyW");
    }

    /// ADR-14498: a key event's `typed` text becomes a `TextTyped` after the key, and
    /// `synthetic: true` marks the key with `KeySynthetic` (and types nothing).
    #[test]
    fn a_key_can_type_text_and_be_marked_synthetic() {
        let mut app = app();
        app.add_message::<KeyboardInput>()
            .add_message::<KeySynthetic>()
            .add_message::<TextTyped>();
        app.world_mut()
            .spawn((regia_platform::Window::default(), PrimaryWindow));
        app.update();
        let refused = inject_input(
            app.world_mut(),
            &json!({ "events": [{ "type": "key", "key": "KeyA", "synthetic": "yes", "state": "pressed" }]}),
        );
        assert!(refused.is_err(), "a non-boolean synthetic is refused");
        inject_input(
            app.world_mut(),
            &json!({ "events": [
                { "type": "key", "key": "Digit2", "typed": "é", "state": "pressed" },
                { "type": "key", "key": "Digit2", "typed": "é", "state": "released" },
                { "type": "key", "key": "Space", "synthetic": true, "typed": " ", "state": "pressed" },
            ]}),
        )
        .expect("injects");
        let world = app.world();
        let keys = world.resource::<regia_ecs::prelude::Messages<KeyboardInput>>();
        let keys: Vec<_> = keys
            .get_cursor()
            .read_with_id(keys)
            .map(|(key, id)| (key.physical_key.clone(), id))
            .collect();
        assert_eq!(keys.len(), 3);
        let typed = world.resource::<regia_ecs::prelude::Messages<TextTyped>>();
        let typed: Vec<String> = typed.get_cursor().read(typed).map(|t| t.text.clone()).collect();
        assert_eq!(typed, ["é"], "only the real press types");
        let marks = world.resource::<regia_ecs::prelude::Messages<KeySynthetic>>();
        let marks: Vec<_> = marks.get_cursor().read(marks).map(|m| m.input).collect();
        assert_eq!(marks, [keys[2].1], "the synthetic mark names the Space press");
    }

    /// Gameplay time when a running `play.step` was dispatched.
    #[derive(Resource)]
    struct ElapsedAtStep(Duration);

    /// `PreUpdate`, after `First`: one frame on a clock that is not a fixed step.
    /// The 100 ms `First` already applied stands in for an Automatic wall delta.
    fn dispatch_after_a_real_frame(world: &mut World) {
        let Some((_, reply)) = world
            .get_resource_mut::<PendingStep>()
            .and_then(|mut pending| pending.0.take())
        else {
            return;
        };
        let elapsed = world.resource::<Time>().elapsed();
        world.insert_resource(ElapsedAtStep(elapsed));
        world.insert_resource(TimeUpdateStrategy::Automatic);
        step(world, &json!({ "frames": 1 }), json!(1), reply).expect("defers");
    }

    /// KI-GP-040: `play.step {"frames": 1}` dispatched while the game is running
    /// advances one 60 Hz step. The server dispatches in `PreUpdate`, after
    /// `First`. Failed before ADR-11538: the frame already has a delta, so the step
    /// counted it and, for one frame, restored the old strategy before another frame
    /// ran. The call added no game time. The 100 ms is planted so the test does not
    /// read the wall clock. The step now answers after the frame that follows the
    /// dispatch frame (the proof test's first form expected the answer on the
    /// dispatch frame itself, which no step that adds game time after the call can do).
    #[test]
    fn a_running_step_of_one_frame_advances_one_fixed_step() {
        let mut app = app();
        app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(100)));
        app.add_systems(PreUpdate, dispatch_after_a_real_frame);
        let (tx, rx) = crossbeam_channel::bounded(1);
        app.insert_resource(PendingStep(Some((1, tx))));
        let mut updates = 0u64;
        while rx.is_empty() && updates < 10 {
            app.update();
            updates += 1;
        }
        let answer = rx.try_recv().expect("answered");
        assert!(answer.error.is_none(), "{:?}", answer.error);
        assert_eq!(updates, 2, "the dispatch frame plus one stepped frame");
        assert_eq!(
            *app.world().resource::<TimeUpdateStrategy>(),
            TimeUpdateStrategy::Automatic,
            "the wall clock comes back when the step ends"
        );
        let at_call = app.world().resource::<ElapsedAtStep>().0;
        let ran = app.world().resource::<Time>().elapsed() - at_call;
        assert_eq!(
            ran,
            Duration::from_secs_f64(1.0 / 60.0),
            "game time the step advanced after it was dispatched"
        );
    }

    /// Fixed steps run inside one `play.step` frame.
    #[derive(Resource, Default)]
    struct FixedSteps(u32);

    fn count_fixed_steps(mut steps: ResMut<FixedSteps>) {
        steps.0 += 1;
    }

    /// KI-GP-040: one stepped frame is one `FixedUpdate` when `time_scale` is
    /// above 1. `enable_fixed_step` pins `max_substeps` to 1 so a faster scale
    /// still runs one step, and the step now does the same for its frames
    /// (ADR-11538). Failed before: scale 2 turned the 60 Hz manual duration into
    /// two fixed updates under the default cap of 5.
    #[test]
    fn one_stepped_frame_is_one_fixed_update_at_time_scale_two() {
        let mut app = app();
        app.insert_resource(TimeUpdateStrategy::Automatic);
        app.init_resource::<FixedTime>();
        app.insert_resource(FixedSteps(0));
        app.add_systems(FixedUpdate, count_fixed_steps);
        set_paused(app.world_mut(), true).expect("pauses");
        set_time_scale(app.world_mut(), &json!({ "scale": 2.0 })).expect("scale");
        let (tx, rx) = crossbeam_channel::bounded(1);
        step(app.world_mut(), &json!({ "frames": 1 }), json!(1), tx).expect("defers");
        app.update();
        let answer = rx.try_recv().expect("answered");
        assert!(answer.error.is_none(), "{:?}", answer.error);
        assert_eq!(
            app.world().resource::<FixedSteps>().0,
            1,
            "one stepped frame runs one FixedUpdate"
        );
        assert_eq!(
            app.world().resource::<FixedTime>().max_substeps,
            FixedTime::default().max_substeps,
            "the substep cap comes back when the step ends"
        );
        assert!(app.world().resource::<AgentTimeControl>().step_substeps.is_none());
    }

    /// A substep cap set during a step (`loop.set { max_substeps }`) is kept when the step ends;
    /// only the cap the step pinned to 1 is put back.
    #[test]
    fn a_substep_cap_set_during_a_step_is_kept() {
        let mut app = app();
        app.insert_resource(TimeUpdateStrategy::Automatic);
        app.init_resource::<FixedTime>();
        set_paused(app.world_mut(), true).expect("pauses");
        let (tx, rx) = crossbeam_channel::bounded(1);
        step(app.world_mut(), &json!({ "frames": 2 }), json!(1), tx).expect("defers");
        app.update();
        assert_eq!(
            app.world().resource::<FixedTime>().max_substeps,
            1,
            "pinned for the step"
        );
        app.world_mut().resource_mut::<FixedTime>().max_substeps = 3;
        app.update();
        let answer = rx.try_recv().expect("answered");
        assert!(answer.error.is_none(), "{:?}", answer.error);
        assert_eq!(app.world().resource::<FixedTime>().max_substeps, 3);
        assert!(app.world().resource::<AgentTimeControl>().step_substeps.is_none());
    }

    /// ADR-11538: a step dispatched inside a running frame pins the substep cap at that frame's
    /// end, not before its fixed loop: the dispatch frame still runs the two steps its 40 ms
    /// wall-clock delta pays for, and the stepped frame after it runs one.
    #[test]
    fn a_running_step_leaves_its_dispatch_frame_its_own_fixed_steps() {
        let mut app = app();
        app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(40)));
        app.init_resource::<FixedTime>();
        app.insert_resource(FixedSteps(0));
        app.add_systems(FixedUpdate, count_fixed_steps);
        app.add_systems(PreUpdate, dispatch_after_a_real_frame);
        let (tx, rx) = crossbeam_channel::bounded(1);
        app.insert_resource(PendingStep(Some((1, tx))));
        app.update();
        assert!(rx.is_empty(), "the dispatch frame is not a stepped frame");
        assert_eq!(
            app.world().resource::<FixedSteps>().0,
            2,
            "the dispatch frame's own steps"
        );
        assert_eq!(
            app.world().resource::<FixedTime>().max_substeps,
            1,
            "pinned for the step"
        );
        app.update();
        let answer = rx.try_recv().expect("answered after the stepped frame");
        assert!(answer.error.is_none(), "{:?}", answer.error);
        assert_eq!(
            app.world().resource::<FixedSteps>().0,
            3,
            "one step for the stepped frame"
        );
        assert_eq!(
            app.world().resource::<FixedTime>().max_substeps,
            FixedTime::default().max_substeps,
            "the cap comes back"
        );
    }
}
