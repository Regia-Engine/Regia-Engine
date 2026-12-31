// SPDX-License-Identifier: MPL-2.0
//! `input.route_trace`, `input.route_query` and `input.route_why`: the session ring of input
//! routing records (book `agents/ui-input.md` "Who took my input", ADR-16405, spec 11 § 11).
//!
//! Recording is off until `input.route_trace` enables it. Query and why read the ring the action
//! evaluation already filled. A missing `RouteTrace` is `input_trace_not_installed`, so a call
//! with empty parameters does not panic when `InputPlugin` is absent.

use regia_app::Time;
use regia_ecs::prelude::*;
use regia_input::{
    DEFAULT_QUERY_LIMIT, DEFAULT_WHY_FRAMES, DEFAULT_WINDOW, GAMEPLAY_CONTEXT, InputConfig, InputContexts,
    MAX_QUERY_LIMIT, MAX_WINDOW, RouteConsumer, RouteHop, RouteQuery, RouteRecord, RouteTrace, TraceDevice,
    bound_physicals,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::protocol::{INVALID_PARAMS, NOT_FOUND, RpcError};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TraceParams {
    enable: bool,
    #[serde(default)]
    frames: Option<u64>,
    #[serde(default)]
    devices: Option<Vec<String>>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct QueryParams {
    #[serde(default)]
    since_frame: Option<u64>,
    #[serde(default)]
    until_frame: Option<u64>,
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    physical: Option<String>,
    #[serde(default)]
    limit: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WhyParams {
    action: String,
    #[serde(default)]
    frames: Option<u64>,
}

fn bad_params(detail: impl std::fmt::Display) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "input_trace_bad_params",
        format!("bad input route-trace parameters: {detail}"),
        "input.route_trace takes enable and optional frames and devices; input.route_query filters records; input.route_why takes an action",
    )
}

fn not_installed() -> RpcError {
    RpcError::new(
        NOT_FOUND,
        "input_trace_not_installed",
        "no RouteTrace resource: the app has no InputPlugin",
        "add regia_input::InputPlugin",
    )
}

fn trace_off() -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "input_trace_off",
        "the input route trace is off",
        "call input.route_trace { enable: true } first",
    )
}

fn unknown_action(action: &str) -> RpcError {
    RpcError::new(
        NOT_FOUND,
        "unknown_action",
        format!("the input config declares no action `{action}`"),
        "use an action name from the input config",
    )
}

fn parse_object<T: for<'de> Deserialize<'de>>(params: &Value) -> Result<T, RpcError> {
    match params {
        Value::Object(_) => serde_json::from_value(params.clone()).map_err(bad_params),
        _ => Err(bad_params("expected an object")),
    }
}

fn check_window(name: &str, value: u64) -> Result<(), RpcError> {
    if (1..=MAX_WINDOW).contains(&value) {
        Ok(())
    } else {
        Err(bad_params(format!("`{name}` must be 1..={MAX_WINDOW}")))
    }
}

fn parse_devices(names: &[String]) -> Result<Vec<TraceDevice>, RpcError> {
    if names.is_empty() {
        return Err(bad_params("`devices` names no device"));
    }
    let mut devices = Vec::with_capacity(names.len());
    for name in names {
        let Some(device) = TraceDevice::parse(name) else {
            return Err(bad_params(format!("unknown device `{name}`")));
        };
        devices.push(device);
    }
    Ok(devices)
}

fn require_trace(world: &World) -> Result<(), RpcError> {
    if world.contains_resource::<RouteTrace>() {
        Ok(())
    } else {
        Err(not_installed())
    }
}

fn query_records(world: &World, query: &RouteQuery) -> Vec<RouteRecord> {
    let Some(trace) = world.get_resource::<RouteTrace>() else {
        return Vec::new();
    };
    match world.get_resource::<InputConfig>() {
        Some(config) => trace.query(query, config),
        None => {
            let empty = InputConfig::default();
            trace.query(query, &empty)
        }
    }
}

/// Bindings plus the newest record in the window, if one concerns `action`.
fn why_match(world: &World, action: &str, frames: u64, now: u64) -> (Vec<String>, Option<RouteRecord>) {
    let Some(config) = world.get_resource::<InputConfig>() else {
        return (Vec::new(), None);
    };
    let bindings = bound_physicals(config, action);
    let Some(trace) = world.get_resource::<RouteTrace>() else {
        return (bindings, None);
    };
    let record = trace
        .records()
        .iter()
        .rev()
        .find(|record| {
            now.saturating_sub(record.frame) < frames && regia_input::concerns_action(record, action, config)
        })
        .cloned();
    (bindings, record)
}

fn status(trace: &RouteTrace) -> Value {
    json!({
        "enabled": trace.enabled(),
        "frames": trace.window(),
        "devices": trace.devices(),
        "records": trace.records().len(),
    })
}

fn hop_json(hop: &RouteHop) -> Value {
    json!({
        "stage": hop.stage,
        "name": hop.name,
        "result": hop.result,
        "priority": hop.priority,
        "mode": hop.mode,
        "widget": hop.widget,
    })
}

fn consumer_json(consumer: &Option<RouteConsumer>) -> Value {
    match consumer {
        Some(consumer) => json!({
            "stage": consumer.stage,
            "name": consumer.name,
            "widget": consumer.widget,
        }),
        None => Value::Null,
    }
}

fn record_json(record: &RouteRecord) -> Value {
    json!({
        "frame": record.frame,
        "step": record.step,
        "device": record.device,
        "physical": record.physical,
        "edge": record.edge,
        "route": record.route.iter().map(hop_json).collect::<Vec<_>>(),
        "action": record.action,
        "consumer": consumer_json(&record.consumer),
    })
}

/// `input.route_trace { enable, frames?, devices? }`: turn the session ring on or off.
///
/// `frames` defaults to 600 and must be `1..=3600`. Absent `devices` records keyboard, gamepad,
/// pointer and touch. An empty list or an unknown name is `input_trace_bad_params`. Injection is
/// recorded whenever the ring is on, and is not a device filter.
#[doc(hidden)]
pub fn route_trace(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let params: TraceParams = parse_object(params)?;
    require_trace(world)?;
    if let Some(frames) = params.frames {
        check_window("frames", frames)?;
    }
    let devices = params.devices.as_deref().map(parse_devices).transpose()?;
    {
        let mut trace = world.resource_mut::<RouteTrace>();
        if params.enable {
            let window = params.frames.unwrap_or(DEFAULT_WINDOW);
            match devices.as_deref() {
                Some(devices) => trace.enable(window, Some(devices)),
                None => trace.enable(window, None),
            }
        } else {
            trace.disable();
        }
    }
    let Some(trace) = world.get_resource::<RouteTrace>() else {
        return Err(not_installed());
    };
    Ok(status(trace))
}

/// `input.route_query { since_frame?, until_frame?, action?, physical?, limit? }`.
///
/// `limit` defaults to 200. `0` or a value above 200 is `input_trace_bad_params`. A query while
/// the ring is off is `input_trace_off`.
#[doc(hidden)]
pub fn route_query(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let params: QueryParams = match params {
        Value::Null => QueryParams::default(),
        other => parse_object(other)?,
    };
    require_trace(world)?;
    if params.action.as_ref().is_some_and(String::is_empty) {
        return Err(bad_params("`action` is empty"));
    }
    if params.physical.as_ref().is_some_and(String::is_empty) {
        return Err(bad_params("`physical` is empty"));
    }
    if let (Some(since), Some(until)) = (params.since_frame, params.until_frame)
        && since > until
    {
        return Err(bad_params("`since_frame` is after `until_frame`"));
    }
    let limit = match params.limit {
        Some(limit) if limit == 0 || limit > MAX_QUERY_LIMIT as u64 => {
            return Err(bad_params(format!("`limit` must be 1..={MAX_QUERY_LIMIT}")));
        }
        Some(limit) => limit as usize,
        None => DEFAULT_QUERY_LIMIT,
    };
    if !world
        .get_resource::<RouteTrace>()
        .is_some_and(RouteTrace::enabled)
    {
        return Err(trace_off());
    }
    let query = RouteQuery {
        since_frame: params.since_frame,
        until_frame: params.until_frame,
        action: params.action,
        physical: params.physical,
        limit,
    };
    let records = query_records(world, &query);
    Ok(json!({
        "enabled": true,
        "records": records.iter().map(record_json).collect::<Vec<_>>(),
    }))
}

/// `input.route_why { action, frames? }`: the newest edge in the last `frames` frames (default
/// 120, at most 3600) that concerns `action`, plus one line of text.
///
/// An action the input config does not declare is `unknown_action`, including while the ring is
/// off. A declared action while the ring is off is `input_trace_off`. When nothing in the window
/// concerns the action, `seen` is false and `bindings` lists the physical sources the config
/// binds to it.
#[doc(hidden)]
pub fn route_why(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let params: WhyParams = parse_object(params)?;
    require_trace(world)?;
    if params.action.is_empty() {
        return Err(bad_params("`action` is empty"));
    }
    if let Some(frames) = params.frames {
        check_window("frames", frames)?;
    }
    if !world
        .get_resource::<InputConfig>()
        .is_some_and(|config| config.actions.contains_key(&params.action))
    {
        return Err(unknown_action(&params.action));
    }
    if !world
        .get_resource::<RouteTrace>()
        .is_some_and(RouteTrace::enabled)
    {
        return Err(trace_off());
    }
    let frames = params.frames.unwrap_or(DEFAULT_WHY_FRAMES);
    let now = world.get_resource::<Time>().map(Time::frame_count).unwrap_or(0);
    let gameplay_enabled = world
        .get_resource::<InputContexts>()
        .is_some_and(|contexts| contexts.is_enabled(0, GAMEPLAY_CONTEXT));
    let (bindings, record) = why_match(world, &params.action, frames, now);
    let Some(record) = record else {
        return Ok(json!({
            "seen": false,
            "text": Value::Null,
            "record": Value::Null,
            "bindings": bindings,
        }));
    };
    let text = why_text(&record, &params.action, gameplay_enabled, world);
    Ok(json!({
        "seen": true,
        "text": text,
        "record": record_json(&record),
        "bindings": bindings,
    }))
}

/// One sentence. A UI layer is named as not stopping the action map: the layer changes focus,
/// and a disabled Gameplay context is absent from the route rather than swallowed.
fn why_text(record: &RouteRecord, action: &str, gameplay_enabled: bool, world: &World) -> String {
    let mut parts = Vec::new();
    match &record.action {
        Some(name) => parts.push(format!(
            "{} {} at frame {} set action {name}",
            record.physical, record.edge, record.frame
        )),
        None => parts.push(format!(
            "{} {} at frame {} reached no action",
            record.physical, record.edge, record.frame
        )),
    }
    if let Some(layer) = record.route.iter().find(|hop| hop.stage == "ui_layer") {
        let mode = layer.mode.as_deref().unwrap_or("ui_and_game");
        parts.push(format!(
            "UI layer {} is {mode} and does not stop the action map",
            layer.name
        ));
    }
    if let Some(focus) = record
        .route
        .iter()
        .find(|hop| hop.stage == "ui_focus" && hop.result == "consumed")
    {
        parts.push(format!("UI focus {} consumed the edge", focus.name));
    }
    for hop in record.route.iter().filter(|hop| hop.stage == "context") {
        parts.push(format!("context {} {}", hop.name, hop.result));
    }
    if let Some(action_hop) = record.route.iter().find(|hop| hop.stage == "action") {
        parts.push(format!("action {} is {}", action_hop.name, action_hop.result));
    }
    let gameplay_bound = world.get_resource::<InputConfig>().is_some_and(|config| {
        config
            .contexts
            .get(GAMEPLAY_CONTEXT)
            .is_some_and(|context| context.bindings.iter().any(|binding| binding.action == action))
    });
    let gameplay_hop = record
        .route
        .iter()
        .any(|hop| hop.stage == "context" && hop.name == GAMEPLAY_CONTEXT);
    if gameplay_bound && !gameplay_hop && !gameplay_enabled {
        parts.push("context Gameplay was not enabled".to_owned());
    }
    parts.join("; ")
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::time::Duration;

    use regia_app::TimeUpdateStrategy;
    use regia_app::prelude::*;
    use regia_core::math::Vec3;
    use regia_input::prelude::*;
    use regia_input::{InputContext, InputInjection};
    use regia_platform::{ButtonState, KeyboardInput};
    use regia_ui::UiPlugin;
    use regia_ui::a11y::Accessible;
    use regia_ui::layers::{InputLayer, LayerInputMode};

    use super::*;
    use crate::contract::{assert_listed, assert_result_named};

    fn code(err: &RpcError) -> String {
        err.data
            .as_ref()
            .and_then(|data| data["code"].as_str())
            .unwrap_or_default()
            .to_owned()
    }

    fn bare() -> World {
        World::new()
    }

    fn input_app(config: InputConfig) -> App {
        let mut app = App::new();
        app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f32(
            1.0 / 60.0,
        )));
        app.add_plugins(InputPlugin::new(config));
        app
    }

    fn menu_config() -> InputConfig {
        InputConfig::new()
            .action("Confirm", ActionKind::Button)
            .action("Jump", ActionKind::Button)
            .context(
                "Menu",
                InputContext::consuming(10).with_binding(Binding::new("Confirm", InputSource::key("KeyJ"))),
            )
            .context(
                "Gameplay",
                InputContext::new(0).with_binding(Binding::new("Jump", InputSource::key("KeyJ"))),
            )
    }

    #[test]
    fn empty_calls_do_not_panic_and_name_their_codes() {
        let mut world = bare();
        let missing = route_trace(&mut world, &json!({})).expect_err("enable is required");
        assert_eq!(code(&missing), "input_trace_bad_params");
        assert_listed("input.route_trace", "input_trace_bad_params");
        let missing = route_query(&mut world, &json!({})).expect_err("no plugin");
        assert_eq!(code(&missing), "input_trace_not_installed");
        assert_listed("input.route_query", "input_trace_not_installed");
        let missing = route_why(&mut world, &json!({"action": "Jump"})).expect_err("no plugin");
        assert_eq!(code(&missing), "input_trace_not_installed");
        assert_listed("input.route_why", "input_trace_not_installed");
        let missing = route_why(&mut world, &json!({})).expect_err("action is required");
        assert_eq!(code(&missing), "input_trace_bad_params");
        assert_listed("input.route_why", "input_trace_bad_params");

        let mut app = input_app(menu_config());
        let off = route_query(app.world_mut(), &json!({})).expect_err("off");
        assert_eq!(code(&off), "input_trace_off");
        assert_listed("input.route_query", "input_trace_off");
        let off = route_why(app.world_mut(), &json!({"action": "Jump"})).expect_err("off");
        assert_eq!(code(&off), "input_trace_off");
        assert_listed("input.route_why", "input_trace_off");
        let unknown = route_why(app.world_mut(), &json!({"action": "Nope"})).expect_err("unknown");
        assert_eq!(code(&unknown), "unknown_action");
        assert_listed("input.route_why", "unknown_action");

        let bad = route_trace(app.world_mut(), &json!({"enable": true, "frames": 0})).expect_err("window");
        assert_eq!(code(&bad), "input_trace_bad_params");
        let bad = route_trace(app.world_mut(), &json!({"enable": true, "devices": []})).expect_err("devices");
        assert_eq!(code(&bad), "input_trace_bad_params");
        let bad = route_trace(
            app.world_mut(),
            &json!({"enable": true, "devices": ["keyboard", "joystick"]}),
        )
        .expect_err("name");
        assert_eq!(code(&bad), "input_trace_bad_params");
        let bad = route_query(app.world_mut(), &json!({"limit": 0})).expect_err("limit");
        assert_eq!(code(&bad), "input_trace_bad_params");
        let bad = route_query(app.world_mut(), &json!({"limit": 201})).expect_err("limit");
        assert_eq!(code(&bad), "input_trace_bad_params");
        let bad =
            route_query(app.world_mut(), &json!({"since_frame": 4, "until_frame": 1})).expect_err("range");
        assert_eq!(code(&bad), "input_trace_bad_params");
        assert_listed("input.route_trace", "input_trace_not_installed");
    }

    #[test]
    fn query_returns_the_menu_hop_and_disable_drops_the_ring() {
        let mut app = input_app(menu_config());
        app.world_mut().resource_mut::<InputContexts>().push(0, "Menu");
        let turned = route_trace(app.world_mut(), &json!({"enable": true, "frames": 600})).expect("on");
        assert_result_named("input.route_trace", &turned);
        assert_eq!(turned["enabled"], true);
        assert_eq!(turned["frames"], 600);
        assert_eq!(turned["records"], 0);
        app.world_mut().write_message(KeyboardInput {
            window: Entity::PLACEHOLDER,
            physical_key: "KeyJ".into(),
            logical_key: "KeyJ".into(),
            state: ButtonState::Pressed,
            repeat: false,
            timestamp: regia_platform::InputTimestamp::ZERO,
        });
        app.update();
        let queried = route_query(
            app.world_mut(),
            &json!({"action": "Jump", "physical": "KeyJ", "limit": 200}),
        )
        .expect("query");
        assert_result_named("input.route_query", &queried);
        let record = &queried["records"][0];
        assert_eq!(record["device"], "keyboard");
        assert_eq!(record["edge"], "pressed");
        assert_eq!(record["action"], "Confirm");
        let route = record["route"].as_array().expect("route");
        let hop = |stage: &str, name: &str| {
            route
                .iter()
                .find(|hop| hop["stage"] == stage && hop["name"] == name)
                .unwrap_or_else(|| panic!("missing {stage} {name}"))
        };
        assert_eq!(hop("pointer_gate", "")["result"], "passed");
        assert_eq!(hop("context", "Menu")["result"], "matched");
        assert_eq!(hop("context", "Menu")["priority"], 10);
        assert_eq!(hop("context", "Gameplay")["result"], "blocked_by_consume_lower");
        assert_eq!(record["consumer"]["stage"], "context");
        assert_eq!(record["consumer"]["name"], "Menu");

        let why = route_why(app.world_mut(), &json!({"action": "Jump", "frames": 120})).expect("why");
        assert_result_named("input.route_why", &why);
        assert_eq!(why["seen"], true);
        let text = why["text"].as_str().expect("text");
        assert!(text.contains("context Menu matched"), "{text}");
        assert!(
            text.contains("context Gameplay blocked_by_consume_lower"),
            "{text}"
        );
        assert!(!text.contains("swallowed"), "{text}");
        assert!(
            why["bindings"]
                .as_array()
                .expect("bindings")
                .iter()
                .any(|item| item == "KeyJ")
        );

        let off = route_trace(app.world_mut(), &json!({"enable": false})).expect("off");
        assert_eq!(off["enabled"], false);
        assert_eq!(off["records"], 0);
        assert_eq!(app.world().resource::<RouteTrace>().record_capacity(), 0);
        let missed = route_why(app.world_mut(), &json!({"action": "Crouch"})).expect_err("unknown");
        assert_eq!(code(&missed), "unknown_action");
    }

    #[test]
    fn a_paused_injection_names_the_layer_and_says_gameplay_was_not_enabled() {
        let mut app = App::new();
        app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f32(
            1.0 / 60.0,
        )));
        app.add_plugins(UiPlugin::code_only());
        app.add_message::<regia_platform::WindowResized>()
            .add_message::<regia_platform::WindowScaleFactorChanged>()
            .add_message::<regia_platform::KeyboardInput>()
            .add_message::<regia_platform::ImeEvent>();
        app.add_plugins(InputPlugin::new(
            InputConfig::new()
                .action("Jump", ActionKind::Button)
                .binding(Binding::new("Jump", InputSource::key("Space"))),
        ));
        app.world_mut().resource_mut::<InputContexts>().pop(0, "Gameplay");
        app.world_mut().spawn((
            InputLayer {
                mode: LayerInputMode::UiOnly,
            },
            Accessible::default().with_label("PauseMenu"),
        ));
        route_trace(app.world_mut(), &json!({"enable": true, "devices": ["keyboard"]})).expect("on");
        app.update();
        let frame = app.world().resource::<Time>().frame_count();
        app.world_mut()
            .resource_mut::<InputInjection>()
            .schedule("Jump", Vec3::X, frame + 1, 1);
        app.update();
        let why = route_why(app.world_mut(), &json!({"action": "Jump"})).expect("why");
        assert_eq!(why["seen"], true);
        let text = why["text"].as_str().expect("text");
        assert!(text.contains("inject:Jump pressed at frame"), "{text}");
        assert!(text.contains("set action Jump"), "{text}");
        assert!(
            text.contains("UI layer PauseMenu is ui_only and does not stop the action map"),
            "{text}"
        );
        assert!(text.contains("context Gameplay was not enabled"), "{text}");
        assert!(!text.contains("swallowed"), "{text}");
        let record = &why["record"];
        assert_eq!(record["device"], "inject");
        assert_eq!(record["action"], "Jump");
        let route = record["route"].as_array().expect("route");
        assert!(
            route
                .iter()
                .any(|hop| hop["stage"] == "ui_layer" && hop["name"] == "PauseMenu")
        );
        assert!(
            !route
                .iter()
                .any(|hop| hop["stage"] == "context" && hop["name"] == "Gameplay")
        );
        assert_eq!(why["bindings"][0], "Space");
    }
}
