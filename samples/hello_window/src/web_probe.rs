// SPDX-License-Identifier: MIT-0
//! Rust browser smoke logic; the HTML is only a loader (ADR-11302).

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use wasm_bindgen::{JsCast, prelude::*};
use wasm_bindgen_futures::JsFuture;
use web_sys::{CustomEvent, Event, HtmlCanvasElement};

thread_local! {
    static ACTIVE: RefCell<Option<Smoke>> = const { RefCell::new(None) };
}

struct Smoke {
    window: web_sys::Window,
    original_pads: JsValue,
    pads: Closure<dyn Fn() -> Result<js_sys::Array, JsValue>>,
    progress: Closure<dyn Fn(Event)>,
    frame: Closure<dyn Fn(Event)>,
    stopped: Closure<dyn Fn(Event)>,
}

impl Drop for Smoke {
    fn drop(&mut self) {
        for (name, closure) in [
            ("regia-web-progress", &self.progress),
            ("regia-web-frame", &self.frame),
            ("regia-web-stopped", &self.stopped),
        ] {
            let _removed = self
                .window
                .remove_event_listener_with_callback(name, closure.as_ref().unchecked_ref());
        }
        let _restored = js_sys::Reflect::set(
            self.window.navigator().as_ref(),
            &"getGamepads".into(),
            &self.original_pads,
        );
        // The function must stay alive until the browser loop stops polling it.
        let _keep_alive = &self.pads;
    }
}

fn set(object: &js_sys::Object, key: &str, value: impl Into<JsValue>) -> Result<(), JsValue> {
    if !js_sys::Reflect::set(object, &key.into(), &value.into())? {
        return Err(JsValue::from_str("web_probe_property_refused"));
    }
    Ok(())
}

fn pads(phase: u8) -> Result<js_sys::Array, JsValue> {
    let result = js_sys::Array::new();
    if phase == 3 {
        return Ok(result);
    }
    let pad = js_sys::Object::new();
    set(&pad, "id", "Regia test controller")?;
    set(&pad, "index", 0)?;
    set(&pad, "connected", true)?;
    set(&pad, "mapping", "standard")?;
    set(&pad, "timestamp", u32::from(phase))?;
    let axes = js_sys::Array::new();
    for value in [0.5, -0.75, 0.25, -0.5] {
        axes.push(&JsValue::from_f64(if phase == 1 { value } else { 0.0 }));
    }
    set(&pad, "axes", axes)?;
    let buttons = js_sys::Array::new();
    for i in 0..17 {
        let button = js_sys::Object::new();
        let down = i == 0 && phase == 1;
        set(&button, "pressed", down)?;
        set(&button, "touched", false)?;
        set(&button, "value", u32::from(down))?;
        buttons.push(&button);
    }
    set(&pad, "buttons", buttons)?;
    result.push(&pad);
    Ok(result)
}

fn inject(canvas: &HtmlCanvasElement, down: bool, secondary: bool) -> Result<(), JsValue> {
    canvas.focus()?;
    let key = web_sys::KeyboardEventInit::new();
    key.set_key(if secondary { " " } else { "w" });
    key.set_code(if secondary { "Space" } else { "KeyW" });
    key.set_bubbles(true);
    let key = web_sys::KeyboardEvent::new_with_keyboard_event_init_dict(
        if down { "keydown" } else { "keyup" },
        &key,
    )?;
    canvas.dispatch_event(&key)?;
    let mouse = web_sys::PointerEventInit::new();
    mouse.set_pointer_id(1);
    mouse.set_pointer_type("mouse");
    mouse.set_is_primary(true);
    mouse.set_button(if secondary { 2 } else { 0 });
    mouse.set_buttons(if down { if secondary { 2 } else { 1 } } else { 0 });
    mouse.set_client_x(20);
    mouse.set_client_y(20);
    mouse.set_bubbles(true);
    let mouse = web_sys::PointerEvent::new_with_event_init_dict(
        if down { "pointerdown" } else { "pointerup" },
        &mouse,
    )?;
    canvas.dispatch_event(&mouse)?;
    Ok(())
}

fn detail(event: &Event) -> Result<String, JsValue> {
    event
        .dyn_ref::<CustomEvent>()
        .and_then(|event| event.detail().as_string())
        .ok_or_else(|| JsValue::from_str("web_probe_invalid_event"))
}

fn current_canvas(window: &web_sys::Window) -> Result<HtmlCanvasElement, JsValue> {
    window
        .document()
        .ok_or_else(|| JsValue::from_str("web_probe_no_document"))?
        .get_element_by_id("game")
        .ok_or_else(|| JsValue::from_str("web_probe_no_canvas"))?
        .dyn_into()
        .map_err(Into::into)
}

fn pixels(window: &web_sys::Window, expected_backend: &str, event: &Event) -> Result<String, JsValue> {
    regia::core::profiling::scope!("web_smoke_pixels");
    let detail = detail(event)?;
    let values: Vec<_> = detail.split(',').collect();
    // Frames before the canvas's first layout present nothing (winit reports a zero size until
    // its first ResizeObserver callback): every other frame must present, none may be skipped.
    let awaiting_layout = values
        .get(11)
        .and_then(|value| value.strip_prefix("awaiting_layout="))
        .and_then(|value| value.parse::<u64>().ok());
    let frames_accounted = awaiting_layout
        .zip(values.get(2).and_then(|value| value.parse::<u64>().ok()))
        .is_some_and(|(awaiting, frames)| frames == 120 + awaiting);
    if values.len() != 12
        || values[0] != expected_backend
        || values[1] != "120"
        || !frames_accounted
        || values[7] != "0"
        || values[8] != "0"
        || values[10] != "input=11111111111"
    {
        return Err(JsValue::from_str(&format!("web_probe_counters: {detail}")));
    }
    let expected: Vec<u8> = values[3..7]
        .iter()
        .map(|value| value.parse::<u8>())
        .collect::<Result<_, _>>()
        .map_err(|_| JsValue::from_str("web_probe_invalid_color"))?;
    let document = window
        .document()
        .ok_or_else(|| JsValue::from_str("web_probe_no_document"))?;
    let canvas = current_canvas(window)?;
    let copy: HtmlCanvasElement = document.create_element("canvas")?.dyn_into()?;
    copy.set_width(canvas.width());
    copy.set_height(canvas.height());
    let context: web_sys::CanvasRenderingContext2d = copy
        .get_context("2d")?
        .ok_or_else(|| JsValue::from_str("web_probe_no_2d"))?
        .dyn_into()?;
    context.draw_image_with_html_canvas_element(&canvas, 0.0, 0.0)?;
    let image = context
        .get_image_data(0.0, 0.0, f64::from(copy.width()), f64::from(copy.height()))?
        .data();
    let maximum = image
        .iter()
        .zip(expected.iter().cycle())
        .map(|(a, b)| a.abs_diff(*b))
        .max()
        .ok_or_else(|| JsValue::from_str("web_probe_empty_image"))?;
    if maximum > 2 {
        return Err(JsValue::from_str(&format!(
            "web_probe_pixels: max_error={maximum}"
        )));
    }
    Ok(format!("ok:{detail},max_error={maximum}"))
}

async fn post(result: String) -> Result<(), JsValue> {
    let request = web_sys::RequestInit::new();
    request.set_method("POST");
    request.set_body(&JsValue::from_str(&result));
    let window = web_sys::window().ok_or_else(|| JsValue::from_str("web_probe_no_window"))?;
    JsFuture::from(window.fetch_with_str_and_init("/result", &request)).await?;
    Ok(())
}

/// Runs the Rust smoke probe: fetch refusals, synthetic DOM/gamepad input, analytic pixels,
/// and 120 fixed frames with a stopped notification. This is not physical-input or audio proof.
#[wasm_bindgen]
pub async fn run_web_smoke(
    canvas: HtmlCanvasElement,
    backend: String,
    expected_backend: String,
    fallback: bool,
) -> Result<(), JsValue> {
    if ACTIVE.with(|active| active.borrow().is_some()) {
        return Err(JsValue::from_str("web_probe_already_running"));
    }
    expect_start_refusal(canvas.clone(), "invalid".into(), 0, "bad_web_backend").await?;
    expect_start_refusal(canvas.clone(), "auto".into(), 10_001, "bad_frame_count").await?;
    let audio = audio_callbacks().await?;
    super::verify_web_fetch().await?;
    let window = web_sys::window().ok_or_else(|| JsValue::from_str("web_probe_no_window"))?;
    if fallback {
        let descriptor = js_sys::Object::new();
        set(&descriptor, "value", JsValue::UNDEFINED)?;
        if !js_sys::Reflect::define_property(window.navigator().as_ref(), &"gpu".into(), &descriptor)? {
            return Err(JsValue::from_str("web_probe_property_refused"));
        }
    }
    let phase = Rc::new(Cell::new(0));
    let pads = Closure::wrap(Box::new({
        let phase = phase.clone();
        move || self::pads(phase.get())
    }) as Box<dyn Fn() -> Result<js_sys::Array, JsValue>>);
    let navigator = window.navigator();
    let original_pads = js_sys::Reflect::get(navigator.as_ref(), &"getGamepads".into())?;
    if !js_sys::Reflect::set(navigator.as_ref(), &"getGamepads".into(), pads.as_ref())? {
        return Err(JsValue::from_str("web_probe_property_refused"));
    }
    let result = Rc::new(RefCell::new(None));
    let progress = Closure::wrap(Box::new({
        let window = window.clone();
        let result = result.clone();
        move |event: Event| {
            let frame = detail(&event).ok().and_then(|value| value.parse::<u64>().ok());
            if matches!(frame, Some(1 | 3)) {
                let down = frame == Some(1);
                phase.set(if down { 1 } else { 2 });
                let injected = current_canvas(&window).and_then(|canvas| inject(&canvas, down, false));
                if let Err(error) = injected {
                    *result.borrow_mut() = Some(format!("failed:{error:?}"));
                }
            }
            if frame == Some(5) {
                phase.set(3);
            }
            if matches!(frame, Some(6..=8)) {
                let injected = current_canvas(&window).and_then(|canvas| match frame {
                    Some(6) => inject(&canvas, true, true),
                    Some(7) => canvas.blur(),
                    _ => canvas.focus(),
                });
                if let Err(error) = injected {
                    *result.borrow_mut() = Some(format!("failed:{error:?}"));
                }
            }
        }
    }) as Box<dyn Fn(Event)>);
    let frame = Closure::wrap(Box::new({
        let result = result.clone();
        let window = window.clone();
        move |event: Event| {
            if result.borrow().is_none() {
                *result.borrow_mut() = Some(
                    pixels(&window, &expected_backend, &event)
                        .map(|result| format!("{result},audio_frames={},audio_rate={}", audio.0, audio.1))
                        .unwrap_or_else(|error| format!("failed:{error:?}")),
                );
            }
        }
    }) as Box<dyn Fn(Event)>);
    let stopped = Closure::wrap(Box::new(move |_: Event| {
        let result = result
            .borrow_mut()
            .take()
            .unwrap_or_else(|| "failed:no_frame".into());
        wasm_bindgen_futures::spawn_local(async move {
            let result = match cleanup() {
                Ok(()) => result,
                Err(error) => format!("failed:{error:?}"),
            };
            if let Err(error) = post(result).await {
                regia::core::log::ring::push(
                    "ERROR",
                    "hello_window",
                    format!("web_probe_post_failed: {error:?}"),
                );
            }
        });
    }) as Box<dyn Fn(Event)>);
    let smoke = Smoke {
        window,
        original_pads,
        pads,
        progress,
        frame,
        stopped,
    };
    for (name, closure) in [
        ("regia-web-progress", &smoke.progress),
        ("regia-web-frame", &smoke.frame),
        ("regia-web-stopped", &smoke.stopped),
    ] {
        smoke
            .window
            .add_event_listener_with_callback(name, closure.as_ref().unchecked_ref())?;
    }
    ACTIVE.with(|active| *active.borrow_mut() = Some(smoke));
    if let Err(error) = super::start_web(canvas.clone(), backend, 120).await {
        ACTIVE.with(|active| {
            active.borrow_mut().take();
        });
        return Err(error);
    }
    expect_start_refusal(canvas, "auto".into(), 120, "web_loop_already_started").await?;
    Ok(())
}

fn cleanup() -> Result<(), JsValue> {
    let smoke = ACTIVE
        .with(|active| active.borrow_mut().take())
        .ok_or_else(|| JsValue::from_str("web_probe_cleanup"))?;
    let window = smoke.window.clone();
    let original = smoke.original_pads.clone();
    drop(smoke);
    if js_sys::Reflect::get(window.navigator().as_ref(), &"getGamepads".into())? != original {
        return Err(JsValue::from_str("web_probe_cleanup"));
    }
    Ok(())
}

async fn expect_start_refusal(
    canvas: HtmlCanvasElement,
    backend: String,
    frames: u32,
    expected: &str,
) -> Result<(), JsValue> {
    match super::start_web(canvas, backend, frames).await {
        Err(error)
            if error
                .as_string()
                .is_some_and(|message| message.starts_with(expected)) =>
        {
            Ok(())
        }
        _ => Err(JsValue::from_str("web_probe_start_refusal_mismatch")),
    }
}

async fn animation_frame() -> Result<(), JsValue> {
    let window = web_sys::window().ok_or_else(|| JsValue::from_str("web_probe_no_window"))?;
    let mut retained = None;
    let promise = js_sys::Promise::new(&mut |resolve, reject| {
        let callback = Closure::once(move |_: f64| {
            let _resolved = resolve.call0(&JsValue::UNDEFINED);
        });
        match window.request_animation_frame(callback.as_ref().unchecked_ref()) {
            Ok(_) => retained = Some(callback),
            Err(error) => {
                let _rejected = reject.call1(&JsValue::UNDEFINED, &error);
            }
        }
    });
    let result = JsFuture::from(promise).await;
    drop(retained);
    result?;
    Ok(())
}

/// Headless diagnostic only: the Chrome test explicitly permits autoplay.
/// This proves cpal's actual WebAudio mixer callbacks, not trusted activation or audibility.
async fn audio_callbacks() -> Result<(u64, u32), JsValue> {
    use regia::audio::web::WebAudioState;
    let fail = |error: &dyn std::fmt::Display| JsValue::from_str(&format!("web_probe_audio: {error}"));
    let mut audio = regia::audio::Audio::new(&regia::audio::AudioSettings::default());
    let control = audio
        .web_audio_control()
        .ok_or_else(|| JsValue::from_str("web_probe_audio_offline"))?;
    if !control.sample_rate().is_finite() || control.sample_rate() <= 0.0 {
        return Err(JsValue::from_str("web_probe_audio_rate"));
    }
    JsFuture::from(control.request_suspend()?).await?;
    if control.state() != WebAudioState::Locked {
        return Err(JsValue::from_str("web_probe_audio_not_suspended"));
    }
    JsFuture::from(control.request_resume()?).await?;
    if control.state() != WebAudioState::Running {
        return Err(JsValue::from_str("web_probe_audio_not_running"));
    }
    let before = audio.sample_clock().map_or(0, |clock| clock.frames);
    let clip = regia::audio::SoundClip::new(vec![0.01; 4800], 48_000).map_err(|error| fail(&error))?;
    audio.play(&clip).map_err(|error| fail(&error))?;
    audio.drain();
    for _ in 0..120 {
        if audio.played_count() == 1
            && let Some(clock) = audio.sample_clock()
            && clock.frames > before
            && clock.sample_rate > 0
        {
            JsFuture::from(control.request_suspend()?).await?;
            return Ok((clock.frames - before, clock.sample_rate));
        }
        animation_frame().await?;
    }
    Err(JsValue::from_str("web_probe_audio_callbacks_missing"))
}
