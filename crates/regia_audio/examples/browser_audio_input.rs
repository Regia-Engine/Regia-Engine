// SPDX-License-Identifier: MPL-2.0
//! Browser probe for the audio activation and input backends (ADR-11330, plan W05).
//!
//! Runs in a real browser page against the actual cpal WebAudio mixer context and the actual DOM:
//! synthetic (script-dispatched) gestures must not unlock audio, the enable-sound button must be
//! present and labeled, one-shots must be held while locked, the mixer must use the browser's
//! sample rate, reserved shortcuts and IME keystrokes must not propagate to page targets, injected
//! Gamepad API objects must map (standard), be listed (unknown layout), read neutral while
//! inactive and disconnect, and page signals must reach the guard. Every event here is synthetic:
//! this is NOT trusted-activation or audible-output proof (that needs a headed run with real or
//! devtools-trusted input on the Mac/Windows hosts).

#[cfg(target_arch = "wasm32")]
mod probe {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    use regia_audio::web::{ENABLE_SOUND_LABEL, WebAudioControl, WebAudioState, WebAudioUnlocker};
    use regia_audio::{Audio, AudioSettings, AudioUnlockStatus, OneShotHoldBounds, SoundClip, UnlockPhase};
    use regia_input::web::{WebInputBackend, drain_page_signals, request_pointer_lock_in_event};
    use regia_input::{PointerLockRefusal, WebInputGuard};
    use regia_platform::{ButtonState, GamepadAxis, GamepadButton};
    use wasm_bindgen::JsCast;
    use wasm_bindgen::prelude::*;

    fn fail(what: &str) -> JsValue {
        JsValue::from_str(&format!("probe_failed:{what}"))
    }

    fn check(ok: bool, what: &str) -> Result<(), JsValue> {
        if ok { Ok(()) } else { Err(fail(what)) }
    }

    fn set(object: &js_sys::Object, key: &str, value: impl Into<JsValue>) -> Result<(), JsValue> {
        if js_sys::Reflect::set(object, &key.into(), &value.into())? {
            Ok(())
        } else {
            Err(fail("property_refused"))
        }
    }

    fn pad(index: u32, id: &str, mapping: &str, pressed0: bool, axis1: f64) -> Result<JsValue, JsValue> {
        let pad = js_sys::Object::new();
        set(&pad, "id", id)?;
        set(&pad, "index", index)?;
        set(&pad, "connected", true)?;
        set(&pad, "mapping", mapping)?;
        let axes = js_sys::Array::new();
        for value in [0.0, axis1, 0.0, 0.0] {
            axes.push(&JsValue::from_f64(value));
        }
        set(&pad, "axes", axes)?;
        let buttons = js_sys::Array::new();
        for i in 0..17 {
            let button = js_sys::Object::new();
            let value = if i == 0 && pressed0 { 1.0 } else { 0.0 };
            set(&button, "value", value)?;
            set(&button, "pressed", value > 0.5)?;
            buttons.push(&button);
        }
        set(&pad, "buttons", buttons)?;
        Ok(pad.into())
    }

    fn key_event(code: &str, key: &str, ctrl: bool, composing: bool) -> Result<web_sys::Event, JsValue> {
        let init = web_sys::KeyboardEventInit::new();
        init.set_code(code);
        init.set_key(key);
        init.set_ctrl_key(ctrl);
        init.set_is_composing(composing);
        init.set_bubbles(true);
        init.set_cancelable(true);
        Ok(web_sys::KeyboardEvent::new_with_keyboard_event_init_dict("keydown", &init)?.into())
    }

    /// Phase-one state the trusted phase continues with.
    struct AudioProbe {
        audio: Audio,
        unlocker: WebAudioUnlocker,
        status: AudioUnlockStatus,
        button: web_sys::HtmlButtonElement,
        control: WebAudioControl,
        tap: web_sys::AnalyserNode,
    }

    /// An explicit, test-only capture of the mixer's actual output: a pass-through analyser in
    /// front of the context's destination. cpal 0.18's WebAudio host connects every scheduled
    /// buffer to `context.destination` when it schedules it, so shadowing that property on this
    /// one context routes the real mixer output through the analyser. No microphone, no
    /// MediaStream, no shared memory. If cpal stops reading the property per buffer, the trusted
    /// check's captured peak stays zero and the browser test fails instead of passing silently.
    fn install_output_tap(context: &web_sys::AudioContext) -> Result<web_sys::AnalyserNode, JsValue> {
        let tap = context.create_analyser()?;
        tap.set_fft_size(2048);
        tap.connect_with_audio_node(&context.destination())?;
        let descriptor = js_sys::Object::new();
        set(&descriptor, "value", tap.clone())?;
        set(&descriptor, "configurable", true)?;
        // Returns the same context object.
        let _ = js_sys::Object::define_property(
            context.unchecked_ref::<js_sys::Object>(),
            &"destination".into(),
            &descriptor,
        );
        Ok(tap)
    }

    /// The largest absolute sample in the analyser's current window.
    fn captured_peak(tap: &web_sys::AnalyserNode) -> f32 {
        let mut window = vec![0.0f32; tap.fft_size() as usize];
        tap.get_float_time_domain_data(&mut window);
        window.iter().fold(0.0f32, |peak, sample| peak.max(sample.abs()))
    }

    /// Yields to the browser once (a zero-delay task), so promises, `statechange` and audio
    /// scheduling run. Waits below count these yields; they never assert on elapsed time.
    async fn yield_to_browser() -> Result<(), JsValue> {
        let promise = js_sys::Promise::new(&mut |resolve, _reject| {
            if let Some(window) = web_sys::window() {
                // A refused timer leaves the promise pending; the driver's watchdog reports it.
                let _ = window.set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, 10);
            }
        });
        wasm_bindgen_futures::JsFuture::from(promise).await.map(|_| ())
    }

    /// Yields until `done` holds, at most `limit` times; returns the yields used, or `None`.
    async fn wait_until(limit: u32, mut done: impl FnMut() -> bool) -> Result<Option<u32>, JsValue> {
        for used in 0..limit {
            if done() {
                return Ok(Some(used));
            }
            yield_to_browser().await?;
        }
        Ok(done().then_some(limit))
    }

    /// Asks the native driver for one trusted click (DevTools `Input.dispatchMouseEvent`) at the
    /// enable-sound button's center: `click:<n>:<x>,<y>` on `body[data-regia-stage]`.
    fn request_trusted_click(
        body: &web_sys::HtmlElement,
        button: &web_sys::HtmlButtonElement,
        n: u32,
    ) -> Result<(), JsValue> {
        let rect = button.get_bounding_client_rect();
        let (x, y) = (rect.x() + rect.width() / 2.0, rect.y() + rect.height() / 2.0);
        check(
            rect.width() > 0.0 && rect.height() > 0.0,
            "button_not_visible_for_click",
        )?;
        body.set_attribute("data-regia-stage", &format!("click:{n}:{x:.1},{y:.1}"))
    }

    /// Records the pointer, mouse and click events the window sees (capture phase, so nothing
    /// below can hide them) as `type:isTrusted`, for the trusted run's failure reports only.
    fn record_page_events(window: &web_sys::Window) -> Result<Rc<RefCell<Vec<String>>>, JsValue> {
        let log = Rc::new(RefCell::new(Vec::new()));
        for kind in ["pointerdown", "mousedown", "pointerup", "mouseup", "click"] {
            let log = Rc::clone(&log);
            let listener = Closure::<dyn FnMut(web_sys::Event)>::new(move |e: web_sys::Event| {
                log.borrow_mut().push(format!("{}:{}", e.type_(), e.is_trusted()));
            });
            window.add_event_listener_with_callback_and_bool(
                kind,
                listener.as_ref().unchecked_ref(),
                true,
            )?;
            // The page lives until the browser closes: the listener stays for the whole run.
            listener.forget();
        }
        Ok(log)
    }

    /// The unlock counters and the events seen, appended to a trusted-run failure.
    fn unlock_report(unlocker: &WebAudioUnlocker, events: &RefCell<Vec<String>>) -> String {
        let status = unlocker.unlock().status(None, 0, 0);
        format!(
            "phase={:?},attempts={},denials={},synthetic={},stale={},events={}",
            status.phase,
            status.resume_attempts,
            status.denials,
            status.synthetic_refusals,
            status.stale_results,
            events.borrow().join("+"),
        )
    }

    /// A 440 Hz tone at 0.5 amplitude, long enough for the analyser to see it.
    fn tone() -> Result<SoundClip, JsValue> {
        let rate = 48_000u32;
        let samples = (0..rate / 2)
            .map(|i| 0.5 * (std::f32::consts::TAU * 440.0 * i as f32 / rate as f32).sin())
            .collect::<Vec<f32>>();
        SoundClip::new(samples, rate).map_err(|e| fail(&e.to_string()))
    }

    /// Yield budget for one wait: the native driver's watchdog bounds the whole page anyway.
    const WAIT_LIMIT: u32 = 3000;
    /// A captured peak above this is the tone (even 12 dB down), not silence or the 0.01 held clips.
    const AUDIBLE_PEAK: f32 = 0.05;
    /// A captured peak below this is silence (the tone has ended or nothing is rendering).
    const QUIET_PEAK: f32 = 1e-3;

    /// The trusted phase (`?trusted=1`): a real trusted click resumes the actual mixer context;
    /// released one-shots stay within the hold bounds; the tone reaches the captured output; an
    /// interruption relocks, holds without a burst, and a second trusted click restores output.
    async fn trusted_part(body: &web_sys::HtmlElement, probe: AudioProbe) -> Result<String, JsValue> {
        let AudioProbe {
            mut audio,
            mut unlocker,
            mut status,
            button,
            control,
            tap,
        } = probe;
        let window = web_sys::window().ok_or_else(|| fail("no_window"))?;
        let events = record_page_events(&window)?;
        let initial = control.state();
        check(
            initial == WebAudioState::Locked,
            &format!("trusted_run_not_locked:{initial:?}"),
        )?;
        check(captured_peak(&tap) < 1e-6, "locked_output_not_silent")?;

        // 1. One trusted click unlocks.
        request_trusted_click(body, &button, 1)?;
        let unlock_yields = wait_until(WAIT_LIMIT, || unlocker.unlock().phase() == UnlockPhase::Running)
            .await?
            .ok_or_else(|| {
                fail(&format!(
                    "trusted_click_did_not_unlock:{}",
                    unlock_report(&unlocker, &events)
                ))
            })?;
        check(control.state() == WebAudioState::Running, "context_not_running")?;
        check(button.hidden(), "button_visible_while_running")?;
        unlocker.sync(&mut audio, &mut status);
        check(
            !status.audio_locked && status.resume_attempts == 1,
            "status_after_unlock",
        )?;
        // The held startup one-shots: only the fresh ones, at most max_release, start (no burst).
        let discarded_before = audio.discarded_held_one_shots();
        audio.drain();
        let released = audio.played_count();
        check(released == 2, "held_release_not_bounded")?;
        check(audio.held_one_shots() == 0, "hold_not_emptied")?;
        let stale = audio.discarded_held_one_shots() - discarded_before;

        // 2. The tone reaches the actual output.
        let clip = tone()?;
        audio.play(&clip).map_err(|e| fail(&e.to_string()))?;
        audio.drain();
        let mut peak = 0.0f32;
        let audible_yields = wait_until(WAIT_LIMIT, || {
            peak = peak.max(captured_peak(&tap));
            peak > AUDIBLE_PEAK
        })
        .await?
        .ok_or_else(|| fail("no_captured_output_after_unlock"))?;
        // Let the tone end while the context runs, so the captured window is quiet again. A
        // suspended context stops rendering and the analyser keeps its last window, so without
        // this the check after the second click could read the first tone's stale samples.
        wait_until(WAIT_LIMIT, || captured_peak(&tap) < QUIET_PEAK)
            .await?
            .ok_or_else(|| fail("tone_did_not_end"))?;

        // 3. An interruption (the context suspended while visible) relocks and needs a gesture.
        let suspended = control.request_suspend()?;
        wasm_bindgen_futures::JsFuture::from(suspended).await?;
        wait_until(WAIT_LIMIT, || unlocker.unlock().phase() == UnlockPhase::Locked)
            .await?
            .ok_or_else(|| fail("interruption_did_not_relock"))?;
        check(!button.hidden(), "button_hidden_after_interruption")?;
        let played_before = audio.played_count();
        for _ in 0..10 {
            unlocker.sync(&mut audio, &mut status);
            audio.play(&clip).map_err(|e| fail(&e.to_string()))?;
            audio.drain();
        }
        unlocker.sync(&mut audio, &mut status);
        check(audio.played_count() == played_before, "interrupted_output_played")?;
        check(captured_peak(&tap) < QUIET_PEAK, "interrupted_output_not_silent")?;
        check(
            status.interruptions == 1 && status.audio_locked,
            "interruption_status",
        )?;
        check(status.held_one_shots == 8, "interruption_hold_capacity")?;

        // 4. A second trusted click restores output; the queued one-shots do not burst.
        request_trusted_click(body, &button, 2)?;
        wait_until(WAIT_LIMIT, || unlocker.unlock().phase() == UnlockPhase::Running)
            .await?
            .ok_or_else(|| {
                fail(&format!(
                    "second_trusted_click_did_not_unlock:{}",
                    unlock_report(&unlocker, &events)
                ))
            })?;
        unlocker.sync(&mut audio, &mut status);
        audio.drain();
        let burst = audio.played_count() - played_before;
        check(burst == 2, "interruption_burst")?;
        let mut peak_after = 0.0f32;
        wait_until(WAIT_LIMIT, || {
            peak_after = peak_after.max(captured_peak(&tap));
            peak_after > AUDIBLE_PEAK
        })
        .await?
        .ok_or_else(|| fail("no_captured_output_after_interruption"))?;
        unlocker.sync(&mut audio, &mut status);
        check(
            status.resume_attempts == 2 && status.denials == 0,
            "attempt_counts",
        )?;
        body.set_attribute("data-regia-stage", "done")?;
        Ok(format!(
            ",trusted=1,unlock_yields={unlock_yields},released={released},stale_discarded={stale},\
             audible_yields={audible_yields},peak={peak:.3},interruptions={},burst={burst},peak_after={peak_after:.3},\
             resume_attempts={}",
            status.interruptions, status.resume_attempts
        ))
    }

    /// Rebuild phase (`?rebuild=1`, ADR-11678): after a trusted unlock, hides the
    /// page, drops the mixer stream (closing the `AudioContext`, as `audio_output_gate` does on
    /// `SurfacesHidden`), shows the page before the stream is rebuilt, rebuilds the stream, and
    /// checks both the no-extra-gesture resume (zero denials, both without and with a hidden-frame
    /// `sync`) and a following interruption on the rebuilt context.
    async fn rebuild_part(body: &web_sys::HtmlElement, probe: AudioProbe) -> Result<String, JsValue> {
        let AudioProbe {
            mut audio,
            mut unlocker,
            mut status,
            button,
            control,
            tap,
        } = probe;
        let window = web_sys::window().ok_or_else(|| fail("no_window"))?;
        let events = record_page_events(&window)?;
        let initial = control.state();
        check(
            initial == WebAudioState::Locked,
            &format!("rebuild_run_not_locked:{initial:?}"),
        )?;
        check(captured_peak(&tap) < 1e-6, "locked_output_not_silent")?;

        // 1. One trusted click unlocks C1.
        request_trusted_click(body, &button, 1)?;
        wait_until(WAIT_LIMIT, || unlocker.unlock().phase() == UnlockPhase::Running)
            .await?
            .ok_or_else(|| {
                fail(&format!(
                    "rebuild_first_click_did_not_unlock:{}",
                    unlock_report(&unlocker, &events)
                ))
            })?;
        check(control.state() == WebAudioState::Running, "c1_not_running")?;
        check(button.hidden(), "button_visible_on_c1")?;
        unlocker.sync(&mut audio, &mut status);
        audio.drain();
        let clip = tone()?;
        audio.play(&clip).map_err(|e| fail(&e.to_string()))?;
        audio.drain();
        let mut peak_c1 = 0.0f32;
        wait_until(WAIT_LIMIT, || {
            peak_c1 = peak_c1.max(captured_peak(&tap));
            peak_c1 > AUDIBLE_PEAK
        })
        .await?
        .ok_or_else(|| fail("no_c1_output"))?;
        wait_until(WAIT_LIMIT, || captured_peak(&tap) < QUIET_PEAK)
            .await?
            .ok_or_else(|| fail("c1_tone_did_not_end"))?;

        // 2. Cycle A (no intermediate sync while hidden): pagehide -> suspend_output (closes C1)
        //    -> pageshow (before resume_output!) -> resume_output (builds C2) -> sync.
        window.dispatch_event(&web_sys::Event::new("pagehide")?)?;
        check(
            unlocker.unlock().phase() == UnlockPhase::Hidden,
            "cycle_a_not_hidden",
        )?;
        audio.suspend_output();
        check(audio.output_suspended(), "cycle_a_not_suspended")?;
        wait_until(WAIT_LIMIT, || control.state() == WebAudioState::Closed)
            .await?
            .ok_or_else(|| fail("c1_did_not_close"))?;
        window.dispatch_event(&web_sys::Event::new("pageshow")?)?;
        // Give any wrongly-started closed-context resume promise a turn to settle.
        yield_to_browser().await?;
        check(
            unlocker.unlock().phase() != UnlockPhase::Denied,
            &format!(
                "cycle_a_false_denial_before_rebuild:{}",
                unlock_report(&unlocker, &events)
            ),
        )?;
        check(audio.resume_output(), "cycle_a_resume_output_failed")?;
        let control_c2 = audio.web_audio_control().ok_or_else(|| fail("c2_missing"))?;
        let tap_c2 = install_output_tap(control_c2.context())?;
        unlocker.sync(&mut audio, &mut status);
        wait_until(WAIT_LIMIT, || {
            matches!(
                unlocker.unlock().phase(),
                UnlockPhase::Running | UnlockPhase::Denied
            )
        })
        .await?
        .ok_or_else(|| {
            fail(&format!(
                "cycle_a_did_not_resume_without_gesture:{}",
                unlock_report(&unlocker, &events)
            ))
        })?;
        check(
            unlocker.unlock().phase() == UnlockPhase::Running,
            &format!("cycle_a_not_running:{}", unlock_report(&unlocker, &events)),
        )?;
        check(control_c2.state() == WebAudioState::Running, "c2_not_running")?;
        check(button.hidden(), "button_visible_on_c2")?;
        unlocker.sync(&mut audio, &mut status);
        check(status.denials == 0, "cycle_a_had_denial")?;
        audio.play(&clip).map_err(|e| fail(&e.to_string()))?;
        audio.drain();
        let mut peak_c2 = 0.0f32;
        wait_until(WAIT_LIMIT, || {
            peak_c2 = peak_c2.max(captured_peak(&tap_c2));
            peak_c2 > AUDIBLE_PEAK
        })
        .await?
        .ok_or_else(|| fail("no_c2_output"))?;
        wait_until(WAIT_LIMIT, || captured_peak(&tap_c2) < QUIET_PEAK)
            .await?
            .ok_or_else(|| fail("c2_tone_did_not_end"))?;

        // 3. Cycle B (sync runs while hidden and suspended): pagehide -> suspend_output (closes C2)
        //    -> sync (sees web_audio_control() == None) -> pageshow -> resume_output (builds C3)
        //    -> sync.
        window.dispatch_event(&web_sys::Event::new("pagehide")?)?;
        check(
            unlocker.unlock().phase() == UnlockPhase::Hidden,
            "cycle_b_not_hidden",
        )?;
        audio.suspend_output();
        wait_until(WAIT_LIMIT, || control_c2.state() == WebAudioState::Closed)
            .await?
            .ok_or_else(|| fail("c2_did_not_close"))?;
        unlocker.sync(&mut audio, &mut status);
        window.dispatch_event(&web_sys::Event::new("pageshow")?)?;
        yield_to_browser().await?;
        check(
            unlocker.unlock().phase() != UnlockPhase::Denied,
            &format!(
                "cycle_b_false_denial_before_rebuild:{}",
                unlock_report(&unlocker, &events)
            ),
        )?;
        check(audio.resume_output(), "cycle_b_resume_output_failed")?;
        let control_c3 = audio.web_audio_control().ok_or_else(|| fail("c3_missing"))?;
        let tap_c3 = install_output_tap(control_c3.context())?;
        unlocker.sync(&mut audio, &mut status);
        wait_until(WAIT_LIMIT, || {
            matches!(
                unlocker.unlock().phase(),
                UnlockPhase::Running | UnlockPhase::Denied
            )
        })
        .await?
        .ok_or_else(|| {
            fail(&format!(
                "cycle_b_did_not_resume_without_gesture:{}",
                unlock_report(&unlocker, &events)
            ))
        })?;
        check(
            unlocker.unlock().phase() == UnlockPhase::Running,
            &format!("cycle_b_not_running:{}", unlock_report(&unlocker, &events)),
        )?;
        check(control_c3.state() == WebAudioState::Running, "c3_not_running")?;
        check(button.hidden(), "button_visible_on_c3")?;
        unlocker.sync(&mut audio, &mut status);
        check(status.denials == 0, "cycle_b_had_denial")?;

        // 4. A following browser interruption on the rebuilt context C3 MUST relock.
        let suspended = control_c3.request_suspend()?;
        wasm_bindgen_futures::JsFuture::from(suspended).await?;
        wait_until(WAIT_LIMIT, || unlocker.unlock().phase() == UnlockPhase::Locked)
            .await?
            .ok_or_else(|| {
                fail(&format!(
                    "rebuilt_interruption_did_not_relock:{}",
                    unlock_report(&unlocker, &events)
                ))
            })?;
        check(!button.hidden(), "button_hidden_after_rebuilt_interruption")?;
        let played_before = audio.played_count();
        for _ in 0..10 {
            unlocker.sync(&mut audio, &mut status);
            audio.play(&clip).map_err(|e| fail(&e.to_string()))?;
            audio.drain();
        }
        unlocker.sync(&mut audio, &mut status);
        check(
            audio.played_count() == played_before,
            "rebuilt_interrupted_output_played",
        )?;
        check(
            status.interruptions == 1 && status.audio_locked && status.denials == 0,
            "rebuilt_interruption_status",
        )?;

        // 5. Second trusted click unlocks C3 again and restores captured output.
        request_trusted_click(body, &button, 2)?;
        wait_until(WAIT_LIMIT, || unlocker.unlock().phase() == UnlockPhase::Running)
            .await?
            .ok_or_else(|| {
                fail(&format!(
                    "rebuilt_second_click_did_not_unlock:{}",
                    unlock_report(&unlocker, &events)
                ))
            })?;
        unlocker.sync(&mut audio, &mut status);
        audio.drain();
        let burst = audio.played_count() - played_before;
        check(burst == 2, "rebuilt_interruption_burst")?;
        let mut peak_c3 = 0.0f32;
        wait_until(WAIT_LIMIT, || {
            peak_c3 = peak_c3.max(captured_peak(&tap_c3));
            peak_c3 > AUDIBLE_PEAK
        })
        .await?
        .ok_or_else(|| fail("no_c3_output_after_interruption"))?;
        unlocker.sync(&mut audio, &mut status);
        check(status.denials == 0, "rebuild_final_denials")?;
        body.set_attribute("data-regia-stage", "done")?;
        Ok(format!(
            ",rebuild=1,peak_c1={peak_c1:.3},peak_c2={peak_c2:.3},peak_c3={peak_c3:.3},\
             interruptions={},denials={},burst={burst}",
            status.interruptions, status.denials
        ))
    }

    async fn audio_part(
        document: &web_sys::Document,
        body: &web_sys::HtmlElement,
    ) -> Result<(String, AudioProbe), JsValue> {
        let mut audio = Audio::new(&AudioSettings::default());
        let control = audio.web_audio_control().ok_or_else(|| fail("audio_offline"))?;
        let initial = control.state();
        let tap = install_output_tap(control.context())?;
        // The browser's own default rate, from an independent context (closed right away).
        let reference = web_sys::AudioContext::new()?;
        let reference_rate = reference.sample_rate();
        let _closing = reference.close();
        let mixer_rate = control.sample_rate();

        let mut unlocker = WebAudioUnlocker::new(control.clone());
        let target: web_sys::HtmlElement = document.create_element("div")?.dyn_into()?;
        body.append_child(&target)?;
        unlocker.install_gesture_listeners(&target)?;
        unlocker.install_visibility(document)?;
        unlocker.install_state_listener()?;
        let button = unlocker.install_enable_sound_button(document, body)?;
        check(!button.hidden(), "button_hidden_while_locked")?;
        check(
            button.get_attribute("aria-label").as_deref() == Some(ENABLE_SOUND_LABEL),
            "button_label",
        )?;

        // Script-made gestures: a pointer press, a key press and a button click.
        target.dispatch_event(&web_sys::Event::new("pointerdown")?)?;
        target.dispatch_event(&key_event("KeyE", "e", false, false)?)?;
        button.click();
        let unlock = unlocker.unlock();
        check(unlock.phase() == UnlockPhase::Locked, "synthetic_changed_phase")?;
        let after = control.state();
        if initial == WebAudioState::Locked {
            check(after == WebAudioState::Locked, "synthetic_resumed_context")?;
        }
        check(
            button.get_attribute("data-regia-audio-phase").as_deref() == Some("locked"),
            "button_phase",
        )?;

        // One-shots while locked are held, bounded, and none start.
        audio.set_one_shot_hold_bounds(OneShotHoldBounds {
            capacity: 8,
            max_age_frames: 4,
            max_release: 2,
        });
        let mut status = AudioUnlockStatus::default();
        let clip = SoundClip::new(vec![0.01; 480], 48_000).map_err(|e| fail(&e.to_string()))?;
        for _ in 0..20 {
            unlocker.sync(&mut audio, &mut status);
            audio.play(&clip).map_err(|e| fail(&e.to_string()))?;
            audio.drain();
        }
        unlocker.sync(&mut audio, &mut status);
        check(audio.played_count() == 0, "locked_output_played")?;
        check(status.held_one_shots == 8, "hold_capacity")?;
        check(status.discarded_one_shots == 12, "hold_discards")?;
        check(status.synthetic_refusals == 3, "synthetic_refusals")?;
        check(status.audio_locked && status.backend == "web", "status_locked")?;
        check(
            status.sample_rate_hz == Some(mixer_rate.round() as u32),
            "status_rate",
        )?;
        let summary = format!(
            "audio_initial={initial:?},audio_after={after:?},mixer_rate={mixer_rate},browser_rate={reference_rate},\
             rate_matches_browser={},synthetic_refusals={},held={},discarded={}",
            mixer_rate == reference_rate,
            status.synthetic_refusals,
            status.held_one_shots,
            status.discarded_one_shots
        );
        Ok((
            summary,
            AudioProbe {
                audio,
                unlocker,
                status,
                button,
                control,
                tap,
            },
        ))
    }

    fn input_part(document: &web_sys::Document, body: &web_sys::HtmlElement) -> Result<String, JsValue> {
        let window = web_sys::window().ok_or_else(|| fail("no_window"))?;
        let mut backend = WebInputBackend::install()?;

        // Reserved shortcuts and IME keystrokes stop in the window capture phase.
        let target: web_sys::HtmlElement = document.create_element("div")?.dyn_into()?;
        body.append_child(&target)?;
        let seen: Rc<std::cell::RefCell<Vec<String>>> = Rc::default();
        let log = Rc::clone(&seen);
        let listener = Closure::<dyn FnMut(web_sys::KeyboardEvent)>::new(move |e: web_sys::KeyboardEvent| {
            log.borrow_mut().push(e.code());
        });
        target.add_event_listener_with_callback("keydown", listener.as_ref().unchecked_ref())?;
        for (code, key, ctrl, composing) in [
            ("KeyW", "w", false, false),
            ("F5", "F5", false, false),
            ("KeyR", "r", true, false),
            ("KeyA", "a", false, true),
            ("Digit2", "2", true, false),
            ("Space", " ", false, false),
        ] {
            target.dispatch_event(&key_event(code, key, ctrl, composing)?)?;
        }
        target.remove_event_listener_with_callback("keydown", listener.as_ref().unchecked_ref())?;
        let reached = seen.borrow().join("+");
        check(reached == "KeyW+Space", "reserved_keys_reached_page")?;

        // Gamepad API: injected standard and unknown-layout pads, then inactive, then gone.
        let navigator = window.navigator();
        let original = js_sys::Reflect::get(navigator.as_ref(), &"getGamepads".into())?;
        let phase = Rc::new(Cell::new(1u8));
        let current = Rc::clone(&phase);
        let standard = pad(0, "Regia probe standard pad", "standard", true, -1.0)?;
        let odd = pad(2, "Regia probe odd pad", "", true, 0.0)?;
        let pads = Closure::<dyn Fn() -> js_sys::Array>::new(move || {
            let list = js_sys::Array::new();
            if current.get() < 3 {
                list.push(&standard);
                list.push(&JsValue::NULL);
                list.push(&odd);
            }
            list
        });
        set(navigator.as_ref(), "getGamepads", pads.as_ref().clone())?;
        let first = backend.poll_messages(true);
        let unknown = backend.gamepads_mut().unknown_layouts();
        phase.set(2);
        let neutral = backend.poll_messages(false);
        phase.set(3);
        let gone = backend.poll_messages(true);
        set(navigator.as_ref(), "getGamepads", original)?;
        drop(pads);
        check(first.connected.len() == 2, "pads_connected")?;
        let south = first
            .buttons
            .iter()
            .find(|b| b.button == GamepadButton::South)
            .ok_or_else(|| fail("south_missing"))?;
        check(south.state == ButtonState::Pressed, "south_not_pressed")?;
        check(
            first.buttons.iter().all(|b| b.device == south.device),
            "unknown_layout_sent_input",
        )?;
        let up = first
            .axes
            .iter()
            .find(|a| a.axis == GamepadAxis::LeftStickY)
            .map(|a| a.value);
        check(up == Some(1.0), "stick_y_not_up_positive")?;
        check(
            neutral
                .buttons
                .iter()
                .any(|b| b.button == GamepadButton::South && b.state == ButtonState::Released),
            "inactive_not_neutral",
        )?;
        check(neutral.disconnected.is_empty(), "inactive_disconnected")?;
        check(gone.disconnected.len() == 2, "pads_not_disconnected")?;
        check(
            unknown == ["Regia probe odd pad".to_owned()],
            "unknown_layout_not_listed",
        )?;
        check(
            backend.gamepads_mut().unknown_layouts().is_empty(),
            "unknown_list_not_cleared",
        )?;

        // Page signals reach the guard; a synthetic event cannot request pointer lock.
        let mut guard = WebInputGuard::default();
        document.dispatch_event(&web_sys::Event::new("pointerlockerror")?)?;
        document.dispatch_event(&web_sys::Event::new("visibilitychange")?)?;
        let drained = drain_page_signals(&mut guard);
        check(drained == 2, "page_signals")?;
        check(guard.status(Vec::new()).lock_errors == 1, "lock_error_signal")?;
        let refused =
            request_pointer_lock_in_event(&mut guard, &web_sys::Event::new("pointerdown")?, &target);
        check(
            refused == Err(PointerLockRefusal::Synthetic),
            "synthetic_pointer_lock",
        )?;
        drop(backend);
        Ok(format!("keys={reached},pads=2,signals={drained}"))
    }

    /// Runs both parts; resolves to `ok:<details>` or rejects with `probe_failed:<check>`.
    #[wasm_bindgen]
    pub async fn run_web_audio_input_probe() -> Result<String, JsValue> {
        let window = web_sys::window().ok_or_else(|| fail("no_window"))?;
        let document = window.document().ok_or_else(|| fail("no_document"))?;
        let body = document.body().ok_or_else(|| fail("no_body"))?;
        let search = window.location().search()?;
        let trusted = search.contains("trusted=1");
        let rebuild = search.contains("rebuild=1");
        let input = input_part(&document, &body)?;
        let (audio, probe) = audio_part(&document, &body).await?;
        let extra = if rebuild {
            rebuild_part(&body, probe).await?
        } else if trusted {
            trusted_part(&body, probe).await?
        } else {
            String::new()
        };
        Ok(format!("ok:{audio},{input}{extra}"))
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn main() {
    println!("browser_audio_input is a wasm32 browser probe; see tests/browser_audio_input.rs");
}

#[cfg(target_arch = "wasm32")]
fn main() {}
