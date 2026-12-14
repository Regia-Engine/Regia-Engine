// SPDX-License-Identifier: MIT-0
//! Browser entry for the real M1 sample plugin. No native process launcher or viewer is used.

use regia::prelude::*;
use regia::render::web::{WebBackend, WebClearPlugin, WebClearSurface, WebSurfaceStats};
use wasm_bindgen::prelude::*;

thread_local! {
    static STARTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[derive(Resource)]
struct Capture {
    frames: u32,
    sent: bool,
}

/// Starts hello_window on a canvas with `auto`, `webgpu` or `webgl2`.
/// `frames = 0` runs interactively; `1..=10_000` runs fixed ticks and publishes one
/// synchronous `regia-web-frame` diagnostic event before stopping its browser loop.
#[wasm_bindgen]
pub async fn start_web(
    canvas: web_sys::HtmlCanvasElement,
    backend: String,
    frames: u32,
) -> Result<(), JsValue> {
    if frames > 10_000 {
        return Err(JsValue::from_str("bad_frame_count"));
    }
    let backend = match backend.as_str() {
        "auto" => WebBackend::Auto,
        "webgpu" => WebBackend::Webgpu,
        "webgl2" => WebBackend::Webgl2,
        _ => return Err(JsValue::from_str("bad_web_backend")),
    };
    if STARTED.with(|started| started.replace(true)) {
        return Err(JsValue::from_str(
            "web_loop_already_started: reload the page before another startup attempt",
        ));
    }
    let _log = regia::core::log::init(regia::core::log::LogConfig {
        profiler: Some(regia::core::profiling::FrameProfiler::new()),
        ..Default::default()
    })
    .map_err(|error| JsValue::from_str(&error.to_string()))?;
    let surface = WebClearSurface::new(canvas, backend)
        .await
        .map_err(|error| JsValue::from_str(&error.to_string()))?;
    let canvas = surface.canvas();
    let logical_size = (
        f64::from(canvas.width().max(1)),
        f64::from(canvas.height().max(1)),
    );
    regia::platform::set_web_canvas(Some(canvas));
    let mut app = App::new();
    app.world_mut().insert_non_send(surface);
    app.insert_resource(WindowSettings {
        window: Window {
            title: "Regia Engine - hello_window".into(),
            logical_size,
            ..Default::default()
        },
    });
    app.add_plugins((
        regia::platform::PlatformPlugin,
        regia::input::InputPlugin::default(),
        WebClearPlugin,
        crate::HelloWindow,
    ));
    if frames > 0 {
        app.insert_resource(TimeUpdateStrategy::ManualDuration(FixedTime::default().step()));
        app.insert_resource(Capture { frames, sent: false });
        app.init_resource::<InputProbe>();
        app.add_systems(Last, (probe_keys, probe_pads, probe_focus, capture).chain());
    }
    match app.run() {
        AppExit::Success => Ok(()),
        AppExit::Error(code) => {
            regia::platform::set_web_canvas(None);
            Err(JsValue::from_str(&format!("web_loop_failed: {code}")))
        }
    }
}

fn capture(
    stats: Res<WebSurfaceStats>,
    clear: Res<ClearColor>,
    time: Res<Time>,
    mut capture: ResMut<Capture>,
    mut exit: MessageWriter<AppExit>,
    input: Res<InputProbe>,
) {
    regia::core::profiling::scope!("web_smoke_capture");
    dispatch("regia-web-progress", &time.frame_count().to_string());
    if capture.sent || stats.frames < u64::from(capture.frames) {
        return;
    }
    let expected = regia::core::math::Color::new(
        clear.0[0] as f32,
        clear.0[1] as f32,
        clear.0[2] as f32,
        clear.0[3] as f32,
    )
    .to_srgb_u8();
    let detail = format!(
        "{},{},{},{},{},{},{},{},{},first_present_ms={},input={},awaiting_layout={}",
        stats.backend.unwrap_or("unknown"),
        stats.frames,
        time.frame_count(),
        expected[0],
        expected[1],
        expected[2],
        expected[3],
        stats.skipped,
        regia::platform::submits_while_suspended(),
        stats.first_present_ms.unwrap_or_default(),
        input.bits(),
        stats.awaiting_layout
    );
    dispatch("regia-web-frame", &detail);
    capture.sent = true;
    exit.write(AppExit::Success);
}

/// Browser smoke probe of the platform's real HTTP→VFS preload bridge.
/// The test driver serves the declared fixture; normal sample startup never invokes this.
#[wasm_bindgen]
pub async fn verify_web_fetch() -> Result<String, JsValue> {
    use regia::platform::{PreloadedMount, VfsMount};
    let fail = |error: regia::platform::web::WebFetchError| JsValue::from_str(&error.to_string());
    let files = vec!["fetch-data.bin".to_owned()];
    let mount: PreloadedMount = regia::platform::web::preload_web_assets("./", &files, 1024)
        .await
        .map_err(fail)?;
    let bytes = mount
        .read("fetch-data.bin")
        .map_err(|e| JsValue::from_str(&e.to_string()))?;
    if bytes != b"Regia browser fetch" {
        return Err(JsValue::from_str("web_fetch_fixture_mismatch"));
    }
    for (base, paths, budget, expected) in [
        ("./", vec!["fetch-data.bin".to_owned()], 4, "web_fetch_limit"),
        ("./", vec!["missing.bin".to_owned()], 1024, "web_fetch_http"),
        (
            "./",
            vec!["fetch-redirect.bin".to_owned()],
            1024,
            "web_fetch_failed",
        ),
        ("./", vec!["../escape".to_owned()], 1024, "web_fetch_path"),
        ("https://example.invalid/", files, 1024, "web_fetch_url"),
    ] {
        match regia::platform::web::preload_web_assets(base, &paths, budget).await {
            Err(error) if error.code == expected => {}
            _ => return Err(JsValue::from_str("web_fetch_refusal_mismatch")),
        }
    }
    Ok("fetch_ok".into())
}

#[derive(Resource, Default)]
struct InputProbe {
    keys: [bool; 2],
    buttons: [bool; 2],
    pads: [bool; 5],
    focus: [bool; 2],
}

impl InputProbe {
    fn bits(&self) -> String {
        self.keys
            .iter()
            .chain(&self.buttons)
            .chain(&self.pads)
            .chain(&self.focus)
            .map(|seen| if *seen { '1' } else { '0' })
            .collect()
    }
}

fn probe_keys(
    mut keys: MessageReader<KeyboardInput>,
    mut buttons: MessageReader<MouseButtonInput>,
    mut probe: ResMut<InputProbe>,
) {
    for key in keys.read().filter(|key| key.physical_key == "KeyW") {
        probe.keys[usize::from(key.state == regia::platform::ButtonState::Released)] = true;
    }
    for button in buttons
        .read()
        .filter(|button| button.button == regia::platform::MouseButton::Left)
    {
        probe.buttons[usize::from(button.state == regia::platform::ButtonState::Released)] = true;
    }
}

fn probe_pads(
    mut connected: MessageReader<regia::platform::GamepadConnected>,
    mut disconnected: MessageReader<regia::platform::GamepadDisconnected>,
    mut buttons: MessageReader<regia::platform::GamepadButtonChanged>,
    mut axes: MessageReader<regia::platform::GamepadAxisChanged>,
    mut probe: ResMut<InputProbe>,
) {
    probe.pads[0] |= connected
        .read()
        .any(|pad| pad.name.contains("Regia test controller"));
    probe.pads[1] |= disconnected.read().next().is_some();
    for button in buttons
        .read()
        .filter(|button| button.button == regia::platform::GamepadButton::South)
    {
        probe.pads[2 + usize::from(button.state == regia::platform::ButtonState::Released)] = true;
    }
    probe.pads[4] |= axes
        .read()
        .any(|axis| axis.axis == regia::platform::GamepadAxis::LeftStickY && axis.value > 0.5);
}

fn dispatch(name: &str, detail: &str) {
    let init = web_sys::CustomEventInit::new();
    init.set_detail(&JsValue::from_str(detail));
    if let (Some(window), Ok(event)) = (
        web_sys::window(),
        web_sys::CustomEvent::new_with_event_init_dict(name, &init),
    ) {
        if let Err(error) = window.dispatch_event(&event) {
            regia::core::log::ring::push("ERROR", "hello_window", format!("web_capture_failed: {error:?}"));
        }
    }
}

#[path = "web_probe.rs"]
mod probe;
pub use probe::run_web_smoke;

fn probe_focus(
    keyboard: Res<regia::input::Keyboard>,
    mouse: Res<regia::input::Mouse>,
    mut events: MessageReader<WindowFocused>,
    mut probe: ResMut<InputProbe>,
) {
    let held = keyboard.pressed("Space") && mouse.pressed(regia::platform::MouseButton::Right);
    probe.focus[0] |= held;
    let mut lost = false;
    for event in events.read() {
        lost |= !event.focused;
    }
    let cleared = probe.focus[0]
        && lost
        && !keyboard.pressed("Space")
        && !mouse.pressed(regia::platform::MouseButton::Right);
    probe.focus[1] |= cleared;
}
