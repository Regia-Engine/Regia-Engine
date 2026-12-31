// SPDX-License-Identifier: MPL-2.0
//! `display.list_monitors`, `display.output_size` and `display.set_fullscreen` (book `agents/display-modes.md`,
//! ADR-10274): the monitor list with each monitor's video modes, and the fullscreen choice
//! (windowed, borderless, exclusive with a video mode and monitor). A choice is written to
//! `GameSettings.display` (`fullscreen`, `exclusive`), so it is applied on the next frame and
//! persisted like `settings.set`.

use regia_ecs::prelude::*;
use regia_framework::settings::{ExclusiveVideoMode, GameSettings};
use regia_platform::{
    FullscreenOutputs, FullscreenPlan, MonitorInfo, MonitorSelector, Monitors, OutputSize, VideoModeInfo,
    WindowStatus, plan_fullscreen,
};
use serde_json::{Value, json};

use crate::protocol::{INVALID_PARAMS, NOT_FOUND, RpcError, UNSUPPORTED};

/// Largest width or height `display.set_fullscreen` accepts, in physical pixels.
const MAX_MODE_EDGE: u64 = 16_384;

fn error(code: i64, name: &'static str, detail: impl Into<String>, hint: &str) -> RpcError {
    RpcError::new(code, name, detail.into(), hint)
}

fn bad_params(detail: impl Into<String>) -> RpcError {
    error(
        INVALID_PARAMS,
        "display_bad_params",
        detail,
        "pass { mode: \"windowed\" | \"borderless\" | \"exclusive\" | \"host\" }; width, height, \
         refresh_hz and monitor only with exclusive",
    )
}

/// One video mode as JSON (also used by `settings.get`'s `applied.display.video_mode`).
pub(crate) fn video_mode_json(mode: VideoModeInfo) -> Value {
    json!({
        "width": mode.size.0,
        "height": mode.size.1,
        "refresh_millihertz": mode.refresh_millihertz,
        "refresh_hz": f64::from(mode.refresh_millihertz) / 1000.0,
        "bit_depth": mode.bit_depth,
    })
}

fn monitor_json(index: usize, monitor: &MonitorInfo) -> Value {
    json!({
        "index": index,
        "name": monitor.name,
        "physical_size": [monitor.physical_size.0, monitor.physical_size.1],
        "position": [monitor.position.0, monitor.position.1],
        "scale_factor": monitor.scale_factor,
        "refresh_millihertz": monitor.refresh_millihertz,
        "primary": monitor.primary,
        "current": monitor.current,
        "video_modes": monitor.video_modes.iter().map(|m| video_mode_json(*m)).collect::<Vec<_>>(),
    })
}

fn setting_json(world: &World) -> Value {
    match world.get_resource::<GameSettings>() {
        None => Value::Null,
        Some(settings) => json!({
            "fullscreen": settings.display.fullscreen,
            "exclusive": settings.display.exclusive.as_ref().map(|e| json!({
                "size": e.size.map(|(w, h)| json!([w, h])),
                "refresh_millihertz": e.refresh_millihertz,
                "monitor": e.monitor,
            })),
        }),
    }
}

/// The primary window's mode and what the window layer did with it.
fn window_json(world: &mut World) -> Value {
    let mut query = world.query_filtered::<(
        Entity,
        &regia_platform::Window,
        Option<&WindowStatus>,
    ), With<regia_platform::PrimaryWindow>>();
    let Some((entity, window, status)) = query.iter(world).min_by_key(|(entity, ..)| *entity) else {
        return Value::Null;
    };
    json!({
        "window": entity.to_bits(),
        "mode": window.mode.name(),
        "applied_mode": status.and_then(|s| s.applied_mode).map(regia_platform::WindowMode::name),
        "video_mode": status.and_then(|s| s.applied_video_mode).map(video_mode_json),
        "fullscreen_fallback": status.and_then(|s| s.fullscreen_fallback),
        "exclusive_yielded": status.is_some_and(|s| s.exclusive_yielded),
        "exclusive_yields": status.map_or(0, |s| s.exclusive_yields),
        "mode_requests": status.map_or(0, |s| s.mode_requests),
        "fullscreen_monitor": status.and_then(|s| s.fullscreen_monitor),
        "fullscreen_monitor_name": status.and_then(|s| s.fullscreen_monitor_name.clone()),
        "physical_size": [window.physical_size.0, window.physical_size.1],
    })
}

fn unavailable() -> RpcError {
    error(
        UNSUPPORTED,
        "display_unavailable",
        "this app has no monitor list (no platform plugin)",
        "run the app with the platform plugin (every windowed or headless runtime has it)",
    )
}

/// `display.list_monitors { refresh? }`: the monitors, their video modes, whether exclusive
/// fullscreen is offered, the primary window's mode and the saved choice. `refresh: true` asks
/// the window layer to enumerate again on the next frame (`refresh_pending` in the answer).
#[doc(hidden)]
pub fn list_monitors(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let refresh = match params {
        Value::Null => false,
        Value::Object(map) => {
            if let Some(key) = map.keys().find(|k| k.as_str() != "refresh") {
                return Err(bad_params(format!("unknown parameter `{key}`")));
            }
            match map.get("refresh") {
                None | Some(Value::Null) => false,
                Some(Value::Bool(b)) => *b,
                Some(_) => return Err(bad_params("`refresh` must be a boolean")),
            }
        }
        _ => return Err(bad_params("expected an object")),
    };
    let mut monitors = world.get_resource_mut::<Monitors>().ok_or_else(unavailable)?;
    if refresh {
        monitors.request_refresh();
    }
    let monitors = Monitors::clone(&monitors);
    let fullscreen_only = cfg!(target_os = "android");
    Ok(json!({
        "monitors": monitors
            .monitors
            .iter()
            .enumerate()
            .map(|(i, m)| monitor_json(i, m))
            .collect::<Vec<_>>(),
        "exclusive_available": monitors.exclusive_unavailable.is_none() && !fullscreen_only,
        "exclusive_unavailable": monitors.exclusive_unavailable,
        "fullscreen_only": fullscreen_only,
        "refreshes": monitors.refreshes,
        "refresh_pending": monitors.refresh_requested,
        "window": window_json(world),
        "setting": setting_json(world),
    }))
}

/// One monitor's fullscreen size, or the code that says why it has none.
fn output_size_json(size: Result<OutputSize, &'static str>) -> Value {
    match size {
        Err(code) => json!({ "code": code }),
        Ok(size) => {
            let logical = size.logical_size();
            json!({
                "monitor": size.monitor,
                "monitor_name": size.monitor_name,
                "physical_size": [size.physical_size.0, size.physical_size.1],
                "scale_factor": size.scale_factor,
                "logical_size": [logical.0, logical.1],
                "video_mode": size.video_mode.map(video_mode_json),
                "note": size.note,
            })
        }
    }
}

/// `display.output_size { mode?, width?, height?, refresh_hz?, monitor? }` (ADR-20134): the size in
/// physical pixels the primary window gets when it switches to borderless (the default) or
/// exclusive fullscreen, on the monitor it would use and on every monitor. Changes nothing.
#[doc(hidden)]
pub fn output_size(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    const KNOWN: &[&str] = &["mode", "width", "height", "refresh_hz", "monitor"];
    let empty = serde_json::Map::new();
    let params = match params {
        Value::Null => &empty,
        Value::Object(map) => map,
        _ => return Err(bad_params("expected an object")),
    };
    if let Some(key) = params.keys().find(|k| !KNOWN.contains(&k.as_str())) {
        return Err(bad_params(format!("unknown parameter `{key}`")));
    }
    let exclusive = match params.get("mode") {
        None | Some(Value::Null) => false,
        Some(Value::String(mode)) if mode == "borderless" => false,
        Some(Value::String(mode)) if mode == "exclusive" => true,
        Some(_) => return Err(bad_params("`mode` must be \"borderless\" or \"exclusive\"")),
    };
    if !exclusive
        && let Some(key) = KNOWN[1..]
            .iter()
            .find(|key| params.get(**key).is_some_and(|v| !v.is_null()))
    {
        return Err(bad_params(format!("`{key}` goes with mode \"exclusive\" only")));
    }
    let selector = primary_window(world)
        .and_then(|entity| world.get::<regia_platform::Window>(entity))
        .and_then(|window| window.monitor.clone());
    let monitors = world.get_resource::<Monitors>().ok_or_else(unavailable)?;
    let choice = exclusive
        .then(|| exclusive_choice(params, Some(monitors)))
        .transpose()?;
    let mode = regia_framework::settings::display_window_mode(Some(true), choice.as_ref(), Some(monitors))
        .unwrap_or(regia_platform::WindowMode::BorderlessFullscreen);
    let default = FullscreenOutputs::default();
    let outputs = world.get_resource::<FullscreenOutputs>().unwrap_or(&default);
    let every: Vec<Value> = (0..monitors.monitors.len())
        .map(|index| output_size_json(outputs.size_on(monitors, index, mode)))
        .collect();
    Ok(json!({
        "mode": if exclusive { "exclusive" } else { "borderless" },
        "next": output_size_json(outputs.next_size(monitors, mode, selector.as_ref())),
        "monitors": every,
    }))
}

fn opt_u64(params: &serde_json::Map<String, Value>, key: &str) -> Result<Option<u64>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .map(Some)
            .ok_or_else(|| bad_params(format!("`{key}` must be a non-negative integer"))),
    }
}

/// The exclusive choice from the parameters, validated against the monitor list.
fn exclusive_choice(
    params: &serde_json::Map<String, Value>,
    monitors: Option<&Monitors>,
) -> Result<ExclusiveVideoMode, RpcError> {
    let size = match (opt_u64(params, "width")?, opt_u64(params, "height")?) {
        (None, None) => None,
        (Some(w), Some(h)) if (1..=MAX_MODE_EDGE).contains(&w) && (1..=MAX_MODE_EDGE).contains(&h) => {
            // Bounded by MAX_MODE_EDGE above.
            Some((w as u32, h as u32))
        }
        (w, h) => {
            return Err(error(
                INVALID_PARAMS,
                "display_bad_size",
                format!("width {w:?} and height {h:?}: pass both, each 1 to {MAX_MODE_EDGE}"),
                "pass both width and height in physical pixels, or neither for the largest mode",
            ));
        }
    };
    let refresh_millihertz = match params.get("refresh_hz") {
        None | Some(Value::Null) => None,
        Some(v) => match v
            .as_f64()
            .filter(|hz| hz.is_finite() && *hz > 0.0 && *hz <= 1000.0)
        {
            // In (0, 1000] Hz, so the millihertz value fits a u32.
            Some(hz) => Some((hz * 1000.0).round() as u32),
            None => {
                return Err(error(
                    INVALID_PARAMS,
                    "display_bad_refresh",
                    format!("refresh_hz {v} is not a rate above 0 and up to 1000"),
                    "pass the refresh rate in hertz (59.94, 144), or leave it out for the highest",
                ));
            }
        },
    };
    let not_found = |what: String| {
        error(
            NOT_FOUND,
            "display_monitor_not_found",
            format!("no connected monitor {what}"),
            "display.list_monitors { refresh: true } lists the monitors; pass a name or index from it",
        )
    };
    let monitor = match params.get("monitor") {
        None | Some(Value::Null) => None,
        Some(Value::String(name)) => {
            let listed = monitors.is_some_and(|m| !m.monitors.is_empty());
            if listed && monitors.and_then(|m| m.find(name)).is_none() {
                return Err(not_found(format!("named `{name}`")));
            }
            Some(name.clone())
        }
        Some(v) => {
            let index = v
                .as_u64()
                .ok_or_else(|| bad_params("`monitor` must be a name or an index"))?;
            let named = usize::try_from(index)
                .ok()
                .and_then(|i| monitors?.monitors.get(i))
                .and_then(|m| m.name.clone());
            Some(named.ok_or_else(|| not_found(format!("with a name at index {index}")))?)
        }
    };
    Ok(ExclusiveVideoMode {
        size,
        refresh_millihertz,
        monitor,
    })
}

/// What the window layer would do with the choice on the current monitor list, with the primary
/// window's monitor selector (`selector`, [`regia_platform::Window::monitor`]).
fn planned_json(
    world: &World,
    fullscreen: Option<bool>,
    exclusive: Option<&ExclusiveVideoMode>,
    selector: Option<&MonitorSelector>,
) -> Value {
    let monitors = world.get_resource::<Monitors>();
    let Some(mode) = regia_framework::settings::display_window_mode(fullscreen, exclusive, monitors) else {
        return json!({ "kind": "host" });
    };
    let list = monitors.map_or(&[][..], |m| &m.monitors[..]);
    let plan = plan_fullscreen(
        mode,
        selector,
        cfg!(target_os = "android"),
        monitors.and_then(|m| m.exclusive_unavailable),
        list,
        monitors.and_then(Monitors::current),
    );
    match plan {
        Err(code) => json!({ "kind": "refused", "code": code }),
        Ok(FullscreenPlan::Windowed) => json!({ "kind": "windowed" }),
        Ok(FullscreenPlan::Borderless { monitor, fallback }) => json!({
            "kind": "borderless",
            "monitor": monitor,
            "monitor_name": list.get(monitor).and_then(|m| m.name.clone()),
            "fallback": fallback,
        }),
        Ok(FullscreenPlan::Exclusive {
            monitor,
            chosen,
            note,
            ..
        }) => json!({
            "kind": "exclusive",
            "monitor": monitor,
            "monitor_name": list.get(monitor).and_then(|m| m.name.clone()),
            "video_mode": video_mode_json(chosen),
            "note": note,
        }),
    }
}

/// `display.set_fullscreen { mode, width?, height?, refresh_hz?, monitor?, dry_run? }`: writes
/// the choice to `GameSettings.display` (applied next frame, persisted) and answers the saved
/// setting and what the window layer plans for it on the current monitor list.
#[doc(hidden)]
pub fn set_fullscreen(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let Value::Object(params) = params else {
        return Err(bad_params("expected an object with `mode`"));
    };
    const KNOWN: &[&str] = &["mode", "width", "height", "refresh_hz", "monitor", "dry_run"];
    if let Some(key) = params.keys().find(|k| !KNOWN.contains(&k.as_str())) {
        return Err(bad_params(format!("unknown parameter `{key}`")));
    }
    let dry_run = match params.get("dry_run") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(bad_params("`dry_run` must be a boolean")),
    };
    let mode = params
        .get("mode")
        .and_then(Value::as_str)
        .ok_or_else(|| bad_params("`mode` is required"))?;
    let exclusive_only = ["width", "height", "refresh_hz", "monitor"]
        .iter()
        .find(|k| params.get(**k).is_some_and(|v| !v.is_null()));
    let (fullscreen, exclusive) = match mode {
        "exclusive" => (
            Some(true),
            Some(exclusive_choice(params, world.get_resource::<Monitors>())?),
        ),
        "windowed" | "borderless" | "host" if exclusive_only.is_some() => {
            return Err(bad_params(format!(
                "`{}` applies to exclusive mode only",
                exclusive_only.copied().unwrap_or_default()
            )));
        }
        "windowed" => (Some(false), None),
        "borderless" => (Some(true), None),
        "host" => (None, None),
        other => return Err(bad_params(format!("unknown mode `{other}`"))),
    };
    // Without the settings plugin the choice goes onto the primary window's mode (not persisted).
    let persisted = world.contains_resource::<GameSettings>();
    let primary = if persisted { None } else { primary_window(world) };
    if !persisted && primary.is_none() {
        return Err(error(
            UNSUPPORTED,
            "display_unavailable",
            "this app has neither GameSettings (the settings plugin) nor a primary window",
            "add the settings plugin to persist the choice, or open a window",
        ));
    }
    let selector = primary_window(world)
        .and_then(|entity| world.get::<regia_platform::Window>(entity))
        .and_then(|window| window.monitor.clone());
    let planned = planned_json(world, fullscreen, exclusive.as_ref(), selector.as_ref());
    // `host` (None) without the settings layer: no host mode is recorded, so the window keeps its mode.
    let window_mode = primary.and_then(|entity| {
        regia_framework::settings::display_window_mode(
            fullscreen,
            exclusive.as_ref(),
            world.get_resource::<Monitors>(),
        )
        .map(|mode| (entity, mode))
    });
    if !dry_run
        && let Some(mut settings) = world.get_resource_mut::<GameSettings>()
        && (settings.display.fullscreen != fullscreen || settings.display.exclusive != exclusive)
    {
        settings.display.fullscreen = fullscreen;
        settings.display.exclusive = exclusive;
    }
    if !dry_run
        && let Some((entity, wanted)) = window_mode
        && let Some(mut window) = world.get_mut::<regia_platform::Window>(entity)
        && window.mode != wanted
    {
        window.mode = wanted;
    }
    Ok(json!({
        "mode": mode,
        "dry_run": dry_run,
        "persisted": persisted,
        "setting": setting_json(world),
        "planned": planned,
        "fullscreen_only": cfg!(target_os = "android"),
    }))
}

/// The primary window (the lowest entity, as the settings layer picks it).
fn primary_window(world: &mut World) -> Option<Entity> {
    let mut query =
        world.query_filtered::<Entity, (With<regia_platform::Window>, With<regia_platform::PrimaryWindow>)>();
    query.iter(world).min()
}

#[cfg(test)]
mod tests {
    use super::*;

    trait DataCode {
        fn data_code(&self) -> Option<&str>;
    }

    impl DataCode for RpcError {
        fn data_code(&self) -> Option<&str> {
            self.data.as_ref()?.get("code")?.as_str()
        }
    }

    fn world_with_monitors() -> World {
        let mut world = World::new();
        world.insert_resource(GameSettings::default());
        let mode = |w, h, hz| VideoModeInfo {
            size: (w, h),
            refresh_millihertz: hz,
            bit_depth: 32,
        };
        world.insert_resource(Monitors {
            monitors: vec![
                MonitorInfo {
                    name: Some("DP-1".into()),
                    physical_size: (2560, 1440),
                    scale_factor: 1.0,
                    current: true,
                    primary: true,
                    video_modes: vec![mode(2560, 1440, 143_912), mode(1920, 1080, 60_000)],
                    ..Default::default()
                },
                MonitorInfo {
                    name: Some("HDMI-1".into()),
                    physical_size: (3840, 2160),
                    scale_factor: 1.5,
                    video_modes: vec![mode(3840, 2160, 60_000), mode(1920, 1080, 120_000)],
                    ..Default::default()
                },
            ],
            ..Default::default()
        });
        world
    }

    #[test]
    fn list_monitors_reports_modes_and_requests_a_refresh() {
        let mut world = world_with_monitors();
        let out = list_monitors(&mut world, &Value::Null).expect("list");
        assert_eq!(out["monitors"].as_array().map(Vec::len), Some(2));
        assert_eq!(out["monitors"][1]["name"], "HDMI-1");
        assert_eq!(out["monitors"][0]["current"], true);
        assert_eq!(out["monitors"][1]["video_modes"][1]["width"], 1920);
        assert_eq!(out["monitors"][1]["video_modes"][1]["refresh_hz"], 120.0);
        assert_eq!(out["exclusive_available"], !cfg!(target_os = "android"));
        assert_eq!(out["refresh_pending"], false);
        assert_eq!(out["window"], Value::Null, "no window in this world");
        let out = list_monitors(&mut world, &json!({ "refresh": true })).expect("refresh");
        assert_eq!(out["refresh_pending"], true);
        assert!(world.resource::<Monitors>().refresh_requested);
        let err = list_monitors(&mut world, &json!({ "refresh": 1 })).expect_err("bad type");
        assert_eq!(err.data_code(), Some("display_bad_params"));
        let err = list_monitors(&mut World::new(), &Value::Null).expect_err("no list");
        assert_eq!(err.data_code(), Some("display_unavailable"));
    }

    #[test]
    fn set_fullscreen_writes_the_setting_and_plans_the_closest_mode() {
        let mut world = world_with_monitors();
        let out = set_fullscreen(
            &mut world,
            &json!({ "mode": "exclusive", "width": 1920, "height": 1080, "refresh_hz": 144, "monitor": "HDMI-1" }),
        )
        .expect("exclusive");
        let display = &world.resource::<GameSettings>().display;
        assert_eq!(display.fullscreen, Some(true));
        assert_eq!(
            display.exclusive,
            Some(ExclusiveVideoMode {
                size: Some((1920, 1080)),
                refresh_millihertz: Some(144_000),
                monitor: Some("HDMI-1".into()),
            })
        );
        if cfg!(target_os = "android") {
            assert_eq!(out["planned"]["kind"], "borderless");
        } else {
            assert_eq!(out["planned"]["kind"], "exclusive");
            assert_eq!(out["planned"]["monitor"], 1);
            assert_eq!(out["planned"]["video_mode"]["refresh_millihertz"], 120_000);
        }
        // A monitor by index persists its name.
        set_fullscreen(&mut world, &json!({ "mode": "exclusive", "monitor": 0 })).expect("index");
        assert_eq!(
            world
                .resource::<GameSettings>()
                .display
                .exclusive
                .as_ref()
                .and_then(|e| e.monitor.clone()),
            Some("DP-1".into())
        );
        // A dry run plans without writing.
        let out = set_fullscreen(&mut world, &json!({ "mode": "windowed", "dry_run": true })).expect("dry");
        assert_eq!(
            out["planned"]["kind"],
            if cfg!(target_os = "android") {
                "refused"
            } else {
                "windowed"
            }
        );
        assert_eq!(world.resource::<GameSettings>().display.fullscreen, Some(true));
        set_fullscreen(&mut world, &json!({ "mode": "borderless" })).expect("borderless");
        let display = &world.resource::<GameSettings>().display;
        assert_eq!(
            (display.fullscreen, display.exclusive.clone()),
            (Some(true), None)
        );
        set_fullscreen(&mut world, &json!({ "mode": "host" })).expect("host");
        assert_eq!(world.resource::<GameSettings>().display.fullscreen, None);
    }

    #[test]
    fn set_fullscreen_refuses_bad_choices_with_their_codes() {
        let mut world = world_with_monitors();
        let code = |world: &mut World, params: Value| {
            set_fullscreen(world, &params)
                .expect_err("refused")
                .data_code()
                .map(str::to_owned)
        };
        assert_eq!(code(&mut world, json!({})).as_deref(), Some("display_bad_params"));
        assert_eq!(
            code(&mut world, json!({ "mode": "huge" })).as_deref(),
            Some("display_bad_params")
        );
        assert_eq!(
            code(
                &mut world,
                json!({ "mode": "borderless", "width": 1920, "height": 1080 })
            )
            .as_deref(),
            Some("display_bad_params")
        );
        assert_eq!(
            code(&mut world, json!({ "mode": "exclusive", "speed": 1 })).as_deref(),
            Some("display_bad_params")
        );
        assert_eq!(
            code(&mut world, json!({ "mode": "exclusive", "width": 1920 })).as_deref(),
            Some("display_bad_size")
        );
        assert_eq!(
            code(
                &mut world,
                json!({ "mode": "exclusive", "width": 0, "height": 1080 })
            )
            .as_deref(),
            Some("display_bad_size")
        );
        assert_eq!(
            code(&mut world, json!({ "mode": "exclusive", "refresh_hz": -60 })).as_deref(),
            Some("display_bad_refresh")
        );
        assert_eq!(
            code(&mut world, json!({ "mode": "exclusive", "monitor": "DP-9" })).as_deref(),
            Some("display_monitor_not_found")
        );
        assert_eq!(
            code(&mut world, json!({ "mode": "exclusive", "monitor": 5 })).as_deref(),
            Some("display_monitor_not_found")
        );
        let mut bare = World::new();
        assert_eq!(
            code(&mut bare, json!({ "mode": "borderless" })).as_deref(),
            Some("display_unavailable")
        );
        // Nothing was written by the refusals.
        assert_eq!(world.resource::<GameSettings>().display.fullscreen, None);
    }

    /// An app without the settings plugin (the Mac device run found `hello_window` is one) still
    /// switches: the choice goes onto the primary window's mode and is not persisted.
    #[test]
    fn set_fullscreen_without_settings_writes_the_primary_window() {
        use regia_platform::{PrimaryWindow, VideoModeRequest, Window, WindowMode};
        let mut world = world_with_monitors();
        world.remove_resource::<GameSettings>();
        let window = world.spawn((Window::default(), PrimaryWindow)).id();
        let mode = |world: &World| world.get::<Window>(window).map(|w| w.mode);
        let out = set_fullscreen(
            &mut world,
            &json!({ "mode": "exclusive", "width": 1920, "height": 1080, "monitor": "HDMI-1" }),
        )
        .expect("exclusive without settings");
        assert_eq!(out["persisted"], false);
        assert_eq!(out["setting"], Value::Null);
        assert_eq!(
            mode(&world),
            Some(WindowMode::ExclusiveFullscreen(VideoModeRequest {
                size: Some((1920, 1080)),
                refresh_millihertz: None,
                monitor: Some(1),
            }))
        );
        // A dry run leaves the window alone.
        set_fullscreen(&mut world, &json!({ "mode": "windowed", "dry_run": true })).expect("dry");
        assert!(matches!(mode(&world), Some(WindowMode::ExclusiveFullscreen(_))));
        set_fullscreen(&mut world, &json!({ "mode": "borderless" })).expect("borderless");
        assert_eq!(mode(&world), Some(WindowMode::BorderlessFullscreen));
        set_fullscreen(&mut world, &json!({ "mode": "windowed" })).expect("windowed");
        assert_eq!(mode(&world), Some(WindowMode::Windowed));
        // `host` has no host mode to go back to without the settings layer: the window keeps its mode.
        set_fullscreen(&mut world, &json!({ "mode": "exclusive" })).expect("exclusive");
        let out = set_fullscreen(&mut world, &json!({ "mode": "host" })).expect("host");
        assert_eq!(out["planned"]["kind"], "host");
        assert!(matches!(mode(&world), Some(WindowMode::ExclusiveFullscreen(_))));
        // With settings, the setting is persisted as before.
        world.insert_resource(GameSettings::default());
        let out = set_fullscreen(&mut world, &json!({ "mode": "borderless" })).expect("settings");
        assert_eq!(out["persisted"], true);
    }

    /// A 4K monitor at 150 percent answers 3840x2160 before any switch, on the
    /// window's monitor and in the list of every monitor.
    #[test]
    fn output_size_reports_the_size_of_the_next_switch_per_monitor() {
        let mut world = world_with_monitors();
        // The monitors alone (no window layer): their desktop size.
        let out = output_size(&mut world, &Value::Null).expect("borderless");
        assert_eq!(out["mode"], "borderless");
        assert_eq!(out["next"]["monitor_name"], "DP-1");
        assert_eq!(out["next"]["physical_size"], json!([2560, 1440]));
        assert_eq!(out["monitors"][1]["physical_size"], json!([3840, 2160]));
        assert_eq!(out["monitors"][1]["scale_factor"], 1.5);
        assert_eq!(out["monitors"][1]["logical_size"], json!([2560.0, 1440.0]));
        // The window's selector picks `next`; the window layer's own extents win.
        world.spawn((
            regia_platform::Window {
                monitor: Some(MonitorSelector::ByName("HDMI-1".into())),
                ..Default::default()
            },
            regia_platform::PrimaryWindow,
        ));
        world.insert_resource(FullscreenOutputs::from_extents(vec![
            regia_platform::MonitorExtent {
                physical_size: (2561, 1440),
                scale_factor: 1.5,
            },
            regia_platform::MonitorExtent {
                physical_size: (3840, 2160),
                scale_factor: 1.5,
            },
        ]));
        let out = output_size(&mut world, &json!({ "mode": "borderless" })).expect("selected");
        assert_eq!(out["next"]["monitor"], 1);
        assert_eq!(out["next"]["physical_size"], json!([3840, 2160]));
        assert_eq!(out["next"]["video_mode"], Value::Null);
        assert_eq!(out["monitors"][0]["physical_size"], json!([2561, 1440]));
        // Exclusive: the closest mode of each monitor; a named monitor is `next`.
        let ask = json!({ "mode": "exclusive", "width": 1920, "height": 1080, "monitor": "DP-1" });
        let out = output_size(&mut world, &ask).expect("exclusive");
        assert_eq!(out["next"]["monitor_name"], "DP-1");
        assert_eq!(out["next"]["physical_size"], json!([1920, 1080]));
        assert_eq!(out["monitors"][1]["video_mode"]["refresh_millihertz"], 120_000);
        // Nothing was written.
        assert_eq!(world.resource::<GameSettings>().display.fullscreen, None);
    }

    #[test]
    fn output_size_refuses_bad_parameters_and_reports_no_monitor() {
        let mut world = world_with_monitors();
        for params in [
            json!([]),
            json!({ "mode": "windowed" }),
            json!({ "mode": 1 }),
            json!({ "size": 1 }),
            json!({ "width": 1920, "height": 1080 }),
        ] {
            let err = output_size(&mut world, &params).expect_err("refused");
            assert_eq!(err.data_code(), Some("display_bad_params"), "{params}");
        }
        let missing = json!({ "mode": "exclusive", "monitor": "DP-9" });
        let err = output_size(&mut world, &missing).expect_err("no such monitor");
        assert_eq!(err.data_code(), Some("display_monitor_not_found"));
        world.insert_resource(Monitors::default());
        let out = output_size(&mut world, &Value::Null).expect("no monitor listed");
        assert_eq!(out["next"]["code"], regia_platform::FULLSCREEN_NO_MONITOR);
        assert_eq!(out["monitors"], json!([]));
        let err = output_size(&mut World::new(), &Value::Null).expect_err("no list");
        assert_eq!(err.data_code(), Some("display_unavailable"));
    }

    /// The borderless plan names the monitor the primary window's selector resolves to, and
    /// reports a missing one with `monitor_not_found` on the current monitor.
    #[test]
    fn the_borderless_plan_follows_the_window_monitor_selector() {
        let mut world = world_with_monitors();
        let entity = world
            .spawn((regia_platform::Window::default(), regia_platform::PrimaryWindow))
            .id();
        let plan = |world: &mut World| {
            set_fullscreen(world, &json!({ "mode": "borderless", "dry_run": true })).expect("plan")["planned"]
                .clone()
        };
        let out = plan(&mut world);
        assert_eq!(out["kind"], "borderless");
        assert_eq!(
            (out["monitor"].clone(), out["monitor_name"].clone()),
            (json!(0), json!("DP-1"))
        );
        assert_eq!(out["fallback"], Value::Null);
        let select = |world: &mut World, selector| {
            world
                .get_mut::<regia_platform::Window>(entity)
                .expect("window")
                .monitor = Some(selector);
        };
        select(&mut world, MonitorSelector::ByName("HDMI-1".into()));
        let out = plan(&mut world);
        assert_eq!(
            (out["monitor"].clone(), out["monitor_name"].clone()),
            (json!(1), json!("HDMI-1"))
        );
        assert_eq!(out["fallback"], Value::Null);
        select(&mut world, MonitorSelector::ByName("DP-9".into()));
        let out = plan(&mut world);
        assert_eq!(out["monitor"], 0);
        assert_eq!(out["fallback"], regia_platform::MONITOR_NOT_FOUND);
        let listed = list_monitors(&mut world, &Value::Null).expect("list");
        assert_eq!(listed["window"]["fullscreen_monitor"], Value::Null);
    }
}
