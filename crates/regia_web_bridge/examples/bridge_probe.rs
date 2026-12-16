// SPDX-License-Identifier: MPL-2.0
//! Development-package probe for the real-browser bridge tests (`tests/web_agent_browser.rs`):
//! a counter game on `requestAnimationFrame` with the facade installed. Its `WebGameHost` answers
//! from live browser state (origin, frame, `crossOriginIsolated`, `navigator.gpu`,
//! `navigator.userActivation`, visibility) and captures through an offscreen 2D canvas readback.
//! It is a protocol probe, not the game runtime: it has no renderer, package, storage or network
//! subsystem, so it reports no `web.package_status`, `web.storage_status` or `web.network_status`.
//!
//! Build: `cargo build --release --target wasm32-unknown-unknown -p regia_web_bridge --example bridge_probe
//! --features facade-js`, then `wasm-bindgen --target web`.

#[cfg(target_arch = "wasm32")]
mod probe {
    use std::cell::RefCell;
    use std::rc::Rc;

    use js_sys::Reflect;
    use regia_web_bridge::error::{BridgeError, WEB_CAPTURE_FAILED};
    use regia_web_bridge::facade::{
        CaptureRequest, CaptureTicket, CapturedImage, ConditionResult, WebGameHost,
    };
    use regia_web_bridge::status::{
        AudioState, GraphicsBackend, InputLocks, LifecycleStatus, NetworkStatus, PackageStatus,
        StorageBackend, StorageStatus, UnavailableFeature, Visibility, WebCapabilities, WorkerMode,
    };
    use serde_json::{Value, json};
    use wasm_bindgen::JsCast;
    use wasm_bindgen::prelude::*;

    fn prop(target: &JsValue, key: &str) -> JsValue {
        Reflect::get(target, &JsValue::from_str(key)).unwrap_or(JsValue::UNDEFINED)
    }

    struct Probe {
        window: web_sys::Window,
        game_frame: u64,
        page_frames: u64,
        paused: bool,
        steps_left: u64,
        score: u64,
        next_ticket: u64,
        captures: Vec<(u64, CaptureRequest, u64)>,
    }

    impl Probe {
        fn run_frame(&mut self) {
            self.page_frames += 1;
            if !self.paused || self.steps_left > 0 {
                self.steps_left = self.steps_left.saturating_sub(1);
                self.game_frame += 1;
                self.score += 1;
            }
        }

        fn user_activation(&self) -> bool {
            prop(
                &prop(&self.window.navigator().into(), "userActivation"),
                "hasBeenActive",
            )
            .as_bool()
            .unwrap_or(false)
        }

        fn audio(&self) -> AudioState {
            if prop(&self.window.clone().into(), "AudioContext").is_undefined() {
                AudioState::Unavailable
            } else if self.user_activation() {
                // The probe never starts audio; after a real activation it could.
                AudioState::Suspended
            } else {
                AudioState::Locked
            }
        }

        fn read_back(&self, request: &CaptureRequest) -> Result<CapturedImage, BridgeError> {
            let fail = |what: &str| {
                BridgeError::new(
                    -32603,
                    WEB_CAPTURE_FAILED,
                    format!("probe capture: {what}"),
                    "see the browser console",
                )
            };
            let (w, h) = request.size.unwrap_or((64, 32));
            let document = self.window.document().ok_or_else(|| fail("no document"))?;
            let canvas: web_sys::HtmlCanvasElement = document
                .create_element("canvas")
                .map_err(|_| fail("create canvas"))?
                .dyn_into()
                .map_err(|_| fail("not a canvas"))?;
            canvas.set_width(w);
            canvas.set_height(h);
            let ctx: web_sys::CanvasRenderingContext2d = canvas
                .get_context("2d")
                .map_err(|_| fail("2d context"))?
                .ok_or_else(|| fail("no 2d context"))?
                .dyn_into()
                .map_err(|_| fail("not a 2d context"))?;
            ctx.set_fill_style_str(&format!("rgb({}, 64, 128)", self.score % 256));
            ctx.fill_rect(0.0, 0.0, f64::from(w), f64::from(h));
            let data = ctx
                .get_image_data(0.0, 0.0, f64::from(w), f64::from(h))
                .map_err(|_| fail("getImageData (tainted canvas?)"))?;
            Ok(CapturedImage {
                width: w,
                height: h,
                rgba: data.data().0,
            })
        }
    }

    impl WebGameHost for Probe {
        fn app_name(&self) -> String {
            "bridge_probe".into()
        }
        fn origin(&self) -> String {
            self.window.location().origin().unwrap_or_default()
        }
        fn frame_label(&self) -> String {
            let top = self.window.top().ok().flatten();
            match top {
                Some(top) if js_sys::Object::is(&top, &self.window) => "top".into(),
                _ => format!("name:{}", self.window.name().unwrap_or_default()),
            }
        }
        fn game_frame(&self) -> u64 {
            self.game_frame
        }
        fn paused(&self) -> bool {
            self.paused
        }
        fn set_paused(&mut self, paused: bool) {
            self.paused = paused;
        }
        fn set_step_budget(&mut self, frames: u64) {
            self.steps_left = frames;
        }
        fn inject_input(&mut self, params: &Value) -> Result<Value, BridgeError> {
            let events = params.get("events").and_then(Value::as_array).map_or(0, Vec::len);
            let actions = params
                .get("actions")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            if events + actions == 0 {
                return Err(BridgeError::invalid_params("give `events` or `actions`"));
            }
            Ok(json!({ "injected": events, "scheduled": actions }))
        }
        fn evaluate(&mut self, condition: &Value) -> Result<ConditionResult, BridgeError> {
            let r = condition
                .get("resource")
                .filter(|r| r.get("name").and_then(Value::as_str) == Some("Score"))
                .ok_or_else(|| BridgeError::invalid_params("the probe knows the Score resource only"))?;
            let want = r.get("value").and_then(Value::as_u64).unwrap_or(0);
            let pass = match r.get("op").and_then(Value::as_str).unwrap_or("==") {
                ">=" => self.score >= want,
                "==" => self.score == want,
                _ => return Err(BridgeError::invalid_params("op")),
            };
            Ok(ConditionResult {
                pass,
                detail: json!({ "Score": self.score, "want": want }),
            })
        }
        fn begin_capture(&mut self, request: &CaptureRequest) -> Result<CaptureTicket, BridgeError> {
            self.next_ticket += 1;
            self.captures
                .push((self.next_ticket, request.clone(), self.page_frames + 1));
            Ok(CaptureTicket(self.next_ticket))
        }
        fn poll_capture(&mut self, ticket: CaptureTicket) -> Option<Result<CapturedImage, BridgeError>> {
            let at = self.captures.iter().position(|(t, _, _)| *t == ticket.0)?;
            if self.page_frames < self.captures[at].2 {
                return None;
            }
            let (_, request, _) = self.captures.remove(at);
            Some(self.read_back(&request))
        }
        fn capabilities(&self) -> Option<WebCapabilities> {
            let window: JsValue = self.window.clone().into();
            let isolated = prop(&window, "crossOriginIsolated").as_bool().unwrap_or(false);
            let gpu = !prop(&self.window.navigator().into(), "gpu").is_undefined();
            let mut unavailable = Vec::new();
            if !isolated {
                unavailable.push(UnavailableFeature {
                    feature: "threads".into(),
                    code: "web_headers_missing".into(),
                });
            }
            Some(WebCapabilities {
                backend: if gpu {
                    GraphicsBackend::Webgpu
                } else {
                    GraphicsBackend::Webgl2
                },
                tier: "probe".into(),
                disabled_passes: Vec::new(),
                cross_origin_isolated: isolated,
                shared_memory: false,
                workers: WorkerMode::SingleThread,
                audio: self.audio(),
                input: InputLocks::default(),
                storage: StorageBackend::MemoryOnly,
                transports: Vec::new(),
                unavailable,
                dev_bridge: true,
            })
        }
        fn package_status(&self) -> Option<PackageStatus> {
            None
        }
        fn storage_status(&self) -> Option<StorageStatus> {
            None
        }
        fn lifecycle_status(&self) -> Option<LifecycleStatus> {
            let hidden = self
                .window
                .document()
                .is_some_and(|d| prop(&d.into(), "visibilityState").as_string().as_deref() == Some("hidden"));
            Some(LifecycleStatus {
                visibility: if hidden {
                    Visibility::Hidden
                } else {
                    Visibility::Visible
                },
                suspended: None,
                frames: self.page_frames,
                fixed_steps: self.game_frame,
                context_losses: 0,
                audio: self.audio(),
                user_activation: self.user_activation(),
            })
        }
        fn network_status(&self) -> Option<NetworkStatus> {
            None
        }
    }

    type FrameCallback = Rc<RefCell<Option<Closure<dyn FnMut(f64)>>>>;

    /// Installs the facade and starts the frame loop.
    #[wasm_bindgen(start)]
    pub fn start() -> Result<(), JsValue> {
        regia_web_bridge::js::install()?;
        let window = web_sys::window().ok_or_else(|| JsValue::from_str("no window"))?;
        let probe = Rc::new(RefCell::new(Probe {
            window: window.clone(),
            game_frame: 0,
            page_frames: 0,
            paused: false,
            steps_left: 0,
            score: 0,
            next_ticket: 0,
            captures: Vec::new(),
        }));
        let callback: FrameCallback = Rc::new(RefCell::new(None));
        let again = callback.clone();
        *callback.borrow_mut() = Some(Closure::new(move |now: f64| {
            {
                let mut p = probe.borrow_mut();
                p.run_frame();
                regia_web_bridge::js::pump(&mut *p, now);
            }
            if let (Some(w), Some(cb)) = (web_sys::window(), again.borrow().as_ref()) {
                let _ = w.request_animation_frame(cb.as_ref().unchecked_ref());
            }
        }));
        let first = callback.borrow();
        let cb = first
            .as_ref()
            .ok_or_else(|| JsValue::from_str("no frame callback"))?;
        window.request_animation_frame(cb.as_ref().unchecked_ref())?;
        Ok(())
    }
}
