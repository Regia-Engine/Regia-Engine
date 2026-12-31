// SPDX-License-Identifier: MPL-2.0
//! The wasm-bindgen facade: async startup, the `requestAnimationFrame` loop and teardown (wasm32 only,
//! spec 141 § 2.1, ADR-11334).
//!
//! Page glue imports the generated module and calls [`start_fixture`] (async) to get a [`WebGame`], and
//! [`teardown`] (async) or [`WebGame::destroy`] to stop it. Every animation-frame callback holds only a
//! weak reference to the game and the host refuses callbacks after teardown, so neither a pending frame
//! nor a late browser completion can tick a destroyed game. Each frame schedules a one-shot callback;
//! the one cancelled by teardown is the only callback the browser never calls.
//!
//! [`run_self_test`] is the browser half of the W01 core proof: it drives the same fixture plugin through
//! real browser turns and returns a JSON report the native driver checks
//! (`tests/browser_web_game.rs`). It is a development export; the packaging lane decides what ships.

use std::cell::RefCell;
use std::rc::{Rc, Weak};

use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;

use crate::fixture::{FixtureCounters, WebFixturePlugin};
use crate::host::{FrameOutcome, FrameToken, HostConfig, HostState, Refusal, WebGameHost};
use crate::tasks::{CancelToken, LateCompletions, TaskQueue, oneshot, yield_now};

/// Sends panics to the console with their message instead of a bare trap.
#[wasm_bindgen(start)]
pub fn module_start() {
    std::panic::set_hook(Box::new(|info| {
        web_sys::console::error_1(&info.to_string().into());
    }));
}

struct Shared {
    host: WebGameHost,
    token: FrameToken,
    raf_id: Option<i32>,
}

fn window() -> Result<web_sys::Window, JsValue> {
    web_sys::window().ok_or_else(|| JsValue::from_str("web_unsupported: no window"))
}

fn schedule(shared: &Rc<RefCell<Shared>>) -> Result<(), JsValue> {
    let weak = Rc::downgrade(shared);
    let callback = Closure::once_into_js(move |now: f64| on_frame(&weak, now));
    let id = window()?.request_animation_frame(callback.unchecked_ref())?;
    shared.borrow_mut().raf_id = Some(id);
    Ok(())
}

fn on_frame(weak: &Weak<RefCell<Shared>>, now: f64) {
    // The game was dropped: nothing to tick.
    let Some(shared) = weak.upgrade() else {
        return;
    };
    let outcome = {
        let mut shared = shared.borrow_mut();
        shared.raf_id = None;
        let token = shared.token;
        shared.host.frame(token, now)
    };
    if matches!(outcome, FrameOutcome::Ticked { .. })
        && let Err(error) = schedule(&shared)
    {
        web_sys::console::error_1(&error);
    }
}

/// One running browser game (see the module docs).
#[wasm_bindgen]
pub struct WebGame {
    shared: Rc<RefCell<Shared>>,
    late: LateCompletions,
}

#[wasm_bindgen]
impl WebGame {
    /// Stops the game now: cancels the pending frame, closes the task queue and drops the app.
    /// Idempotent. Returns [`WebGame::status`].
    pub fn destroy(&self) -> String {
        let mut shared = self.shared.borrow_mut();
        if let Some(id) = shared.raf_id.take()
            && let Ok(window) = window()
        {
            // Cancel failures leave a callback that the host refuses anyway.
            let _ = window.cancel_animation_frame(id);
        }
        shared.host.destroy();
        drop(shared);
        self.status()
    }

    /// A JSON status: state, frames, fixed steps, refused frames and late completions.
    pub fn status(&self) -> String {
        let shared = self.shared.borrow();
        status_json(&shared.host, &self.late)
    }
}

fn state_name(state: HostState) -> &'static str {
    match state {
        HostState::Created => "created",
        HostState::Running => "running",
        HostState::Exited => "exited",
        HostState::Destroyed => "destroyed",
    }
}

fn status_json(host: &WebGameHost, late: &LateCompletions) -> String {
    let stats = host.stats();
    format!(
        "{{\"state\":\"{}\",\"frames\":{},\"fixed_steps\":{},\"refused_frames\":{},\"late_completions\":{}}}",
        state_name(host.state()),
        stats.frames,
        stats.fixed_steps,
        stats.refused_frames,
        late.count()
    )
}

fn start(plugin: WebFixturePlugin) -> Result<WebGame, JsValue> {
    let late = LateCompletions::new();
    let mut host = WebGameHost::new(HostConfig::default(), plugin, late.clone());
    let token = host.start();
    let shared = Rc::new(RefCell::new(Shared {
        host,
        token,
        raf_id: None,
    }));
    schedule(&shared)?;
    Ok(WebGame { shared, late })
}

/// Starts the fixture game on the page's animation frames. `exit_after_frames` makes the game request
/// exit after that many frames (0: run until destroyed).
#[wasm_bindgen]
pub async fn start_fixture(exit_after_frames: u32) -> Result<WebGame, JsValue> {
    let plugin = WebFixturePlugin {
        exit_after_frames: (exit_after_frames > 0).then_some(u64::from(exit_after_frames)),
    };
    start(plugin)
}

/// Destroys `game`, then waits one browser macrotask and one animation frame so callbacks scheduled
/// before teardown have run (and been refused). A hidden page gets no animation frames, so there the
/// wait ends without one. Resolves to the final [`WebGame::status`].
#[wasm_bindgen]
pub async fn teardown(game: WebGame) -> Result<String, JsValue> {
    game.destroy();
    macrotask(0)?.await?;
    frame_or_hidden().await?;
    Ok(game.status())
}

/// How often [`frame_or_hidden`] looks whether the page is hidden while no frame comes.
const HIDDEN_CHECK_MS: i32 = 100;

/// Waits for one animation frame, or until the page is hidden: the browser calls no frame callback
/// then, for as long as the page stays hidden.
async fn frame_or_hidden() -> Result<(), JsValue> {
    let window = window()?;
    let mut request = Err(JsValue::UNDEFINED);
    let frame = js_sys::Promise::new(&mut |resolve, _reject| {
        request = window.request_animation_frame(&resolve);
    });
    let request = request?;
    loop {
        let check = timer(HIDDEN_CHECK_MS)?;
        let first = js_sys::Promise::race(&js_sys::Array::of2(&frame, &check));
        // A frame resolves with its timestamp, the timer with `undefined`.
        if !JsFuture::from(first).await?.is_undefined() {
            return Ok(());
        }
        if window.document().is_some_and(|document| document.hidden()) {
            return window.cancel_animation_frame(request);
        }
    }
}

fn animation_frame() -> Result<JsFuture, JsValue> {
    let window = window()?;
    let mut failure = None;
    let promise = js_sys::Promise::new(&mut |resolve, _reject| {
        if let Err(error) = window.request_animation_frame(&resolve) {
            failure = Some(error);
        }
    });
    match failure {
        Some(error) => Err(error),
        None => Ok(JsFuture::from(promise)),
    }
}

fn macrotask(ms: i32) -> Result<JsFuture, JsValue> {
    timer(ms).map(JsFuture::from)
}

/// A promise the browser resolves with `undefined` after `ms` milliseconds.
fn timer(ms: i32) -> Result<js_sys::Promise, JsValue> {
    let window = window()?;
    let mut failure = None;
    let promise = js_sys::Promise::new(&mut |resolve, _reject| {
        if let Err(error) = window.set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, ms) {
            failure = Some(error);
        }
    });
    match failure {
        Some(error) => Err(error),
        None => Ok(promise),
    }
}

/// Collects named checks for the self-test report.
#[derive(Default)]
struct Report {
    fields: Vec<(String, String)>,
    failures: Vec<String>,
}

impl Report {
    fn value(&mut self, name: &str, value: impl std::fmt::Display) {
        self.fields.push((name.to_owned(), value.to_string()));
    }

    fn check(&mut self, name: &str, ok: bool) {
        if !ok {
            self.failures.push(name.to_owned());
        }
    }

    fn json(&self) -> String {
        let mut out = String::from("{");
        for (name, value) in &self.fields {
            out.push_str(&format!("\"{name}\":{value},"));
        }
        let failures: Vec<String> = self.failures.iter().map(|f| format!("\"{f}\"")).collect();
        out.push_str(&format!(
            "\"ok\":{},\"failures\":[{}]}}",
            self.failures.is_empty(),
            failures.join(",")
        ));
        out
    }
}

fn counters(game: &WebGame) -> Option<FixtureCounters> {
    game.shared
        .borrow()
        .host
        .world()
        .and_then(|world| world.get_resource::<FixtureCounters>().copied())
}

/// The browser self-test (see the module docs). Resolves to a JSON report with `"ok"` and
/// `"failures"`; a browser error resolves to a report naming it.
#[wasm_bindgen]
pub async fn run_self_test() -> String {
    let mut report = Report::default();
    if let Err(error) = self_test(&mut report).await {
        report.failures.push(format!(
            "browser_error:{}",
            error
                .as_string()
                .unwrap_or_else(|| format!("{error:?}"))
                .replace('"', "'")
        ));
    }
    report.json()
}

async fn self_test(report: &mut Report) -> Result<(), JsValue> {
    ticks_and_tears_down(report).await?;
    task_yields_and_cancels(report).await?;
    exit_request_stops_the_loop(report).await
}

/// `web_game_ticks_and_tears_down`, browser half.
async fn ticks_and_tears_down(report: &mut Report) -> Result<(), JsValue> {
    let game = start(WebFixturePlugin::default())?;
    // Wait until the game ran 30 frames on real animation frames (bounded so a dead loop fails).
    let mut waits = 0;
    while game.shared.borrow().host.stats().frames < 30 && waits < 600 {
        animation_frame()?.await?;
        waits += 1;
    }
    // A cooperative task doing ten work units, yielding after each, across frame callbacks. The task
    // runs inside the host's frame, so it reads a frame marker this loop advances, not the host.
    let marker = Rc::new(std::cell::Cell::new(0u64));
    let units = Rc::new(RefCell::new(Vec::<u64>::new()));
    let units_in_task = units.clone();
    let marker_in_task = marker.clone();
    let spawned = game.shared.borrow_mut().host.spawn_task(
        CancelToken::new(),
        async move {
            for _ in 0..10 {
                units_in_task.borrow_mut().push(marker_in_task.get());
                yield_now().await;
            }
            10u64
        },
        |world, done| {
            if let Some(mut counters) = world.get_resource_mut::<FixtureCounters>() {
                counters.installed_tasks += done;
            }
        },
    );
    report.check("task_spawned", spawned.is_ok());
    // A task cancelled before its value arrives, and one whose completion arrives after teardown.
    let late = game.late.clone();
    let (cancelled_port, cancelled_completion) = oneshot::<u64>(&late);
    let cancel = CancelToken::new();
    let cancelled =
        game.shared
            .borrow_mut()
            .host
            .spawn_task(cancel.clone(), cancelled_completion, |world, value| {
                if let Some(mut counters) = world.get_resource_mut::<FixtureCounters>() {
                    counters.installed_tasks += value * 1000;
                }
            });
    report.check("cancel_task_spawned", cancelled.is_ok());
    let (late_port, late_completion) = oneshot::<u64>(&late);
    let pending =
        game.shared
            .borrow_mut()
            .host
            .spawn_task(CancelToken::new(), late_completion, |world, value| {
                if let Some(mut counters) = world.get_resource_mut::<FixtureCounters>() {
                    counters.installed_tasks += value * 1_000_000;
                }
            });
    report.check("late_task_spawned", pending.is_ok());
    cancel.cancel();
    // The cancelled task's value arrives anyway: refused at the port (the next turn drops the task).
    let mut waits = 0;
    while counters(&game).is_some_and(|c| c.installed_tasks == 0) && waits < 120 {
        animation_frame()?.await?;
        marker.set(marker.get() + 1);
        waits += 1;
    }
    let delivered_after_cancel = cancelled_port.deliver(7);
    report.check("cancelled_port_refused", delivered_after_cancel.is_err());
    let task_frames = units.borrow().clone();
    let distinct: std::collections::BTreeSet<u64> = task_frames.iter().copied().collect();
    report.value("task_units", task_frames.len());
    report.value("task_frames_spanned", distinct.len());
    report.check("task_ran_all_units", task_frames.len() == 10);
    report.check("task_spanned_several_frames", distinct.len() > 1);

    let before = counters(&game).unwrap_or_default();
    report.value("startups", before.startups);
    report.value("frames", before.frames);
    report.value("fixed_ticks", before.fixed_ticks);
    report.value("animation_samples", before.animation_samples);
    report.value("installed_tasks", before.installed_tasks);
    report.check("one_startup", before.startups == 1);
    report.check("frames_ran", before.frames >= 30);
    report.check("fixed_ticks_ran", before.fixed_ticks > 0);
    report.check("animation_ran", before.animation_samples > 0);
    report.check("task_installed_once", before.installed_tasks == 10);

    // An extra callback scheduled before teardown and never cancelled: it fires after teardown and must
    // be refused.
    let stale_token = game.shared.borrow().token;
    let weak = Rc::downgrade(&game.shared);
    let stray = Closure::once_into_js(move |now: f64| {
        if let Some(shared) = weak.upgrade() {
            let outcome = shared.borrow_mut().host.frame(stale_token, now);
            if outcome != FrameOutcome::Refused(Refusal::TornDown) {
                web_sys::console::error_1(&JsValue::from_str("stray callback ticked a destroyed game"));
            }
        }
    });
    window()?.request_animation_frame(stray.unchecked_ref())?;

    let frames_at_destroy = game.shared.borrow().host.stats().frames;
    game.destroy();
    report.check(
        "host_destroyed",
        game.shared.borrow().host.state() == HostState::Destroyed,
    );
    report.check("world_dropped", game.shared.borrow().host.world().is_none());
    // The late completion arrives from a browser timer after teardown.
    macrotask(10)?.await?;
    let late_delivery = late_port.deliver(3);
    report.check("late_completion_refused", late_delivery.is_err());
    for _ in 0..10 {
        animation_frame()?.await?;
    }
    macrotask(0)?.await?;
    let stats = game.shared.borrow().host.stats();
    report.value("frames_at_destroy", frames_at_destroy);
    report.value("frames_after_teardown", stats.frames);
    report.value("refused_frames", stats.refused_frames);
    report.value("late_completions", late.count());
    report.value("dropped_tasks", stats.dropped_tasks);
    report.check("no_tick_after_teardown", stats.frames == frames_at_destroy);
    report.check("stray_callback_refused", stats.refused_frames >= 1);
    report.check("late_completions_counted", late.count() == 2);
    report.check("pending_task_dropped", stats.dropped_tasks >= 1);
    let direct = game.shared.borrow_mut().host.frame(stale_token, 0.0);
    report.check(
        "stale_token_refused",
        direct == FrameOutcome::Refused(Refusal::TornDown),
    );
    Ok(())
}

/// `web_task_yields_and_cancels`, browser half: a queue driven by one turn per browser macrotask.
async fn task_yields_and_cancels(report: &mut Report) -> Result<(), JsValue> {
    let late = LateCompletions::new();
    let mut queue = TaskQueue::<Vec<u64>>::new(late.clone());
    let progress = Rc::new(RefCell::new(0u64));
    let progress_in_task = progress.clone();
    let worker = queue.spawn(
        CancelToken::new(),
        async move {
            for _ in 0..8 {
                *progress_in_task.borrow_mut() += 1;
                yield_now().await;
            }
            8u64
        },
        |out: &mut Vec<u64>, v| out.push(v),
    );
    // A task awaiting a browser timer, cancelled before the timer fires.
    let (port, completion) = oneshot::<u64>(&late);
    let cancel = CancelToken::new();
    let cancelled = queue.spawn(cancel.clone(), completion, |out: &mut Vec<u64>, v| {
        out.push(v * 100)
    });
    report.check("queue_spawned", worker.is_ok() && cancelled.is_ok());
    let mut installed = Vec::new();
    let mut progress_by_turn = Vec::new();
    let mut turns = 0u32;
    while queue.pending() > 0 && turns < 64 {
        let turn = queue.turn(&mut installed, 1);
        report.check("budget_respected", turn.polled <= 1);
        progress_by_turn.push(*progress.borrow());
        if turns == 2 {
            cancel.cancel();
        }
        turns += 1;
        macrotask(0)?.await?;
    }
    let refused = port.deliver(5).is_err();
    report.value("queue_turns", turns);
    report.value("queue_installed", format!("{installed:?}"));
    report.check(
        "progress_across_turns",
        progress_by_turn.windows(2).filter(|w| w[1] > w[0]).count() >= 7,
    );
    report.check("worker_installed_once", installed == vec![8]);
    report.check("cancelled_never_installed", !installed.contains(&500));
    report.check(
        "cancelled_port_refused_after_cancel",
        refused && late.count() == 1,
    );
    report.check("queue_cancel_counted", queue.totals().cancelled == 1);
    Ok(())
}

/// The game's own exit request stops the loop without a teardown call.
async fn exit_request_stops_the_loop(report: &mut Report) -> Result<(), JsValue> {
    let game = start(WebFixturePlugin {
        exit_after_frames: Some(5),
    })?;
    let mut waits = 0;
    while game.shared.borrow().host.state() == HostState::Running && waits < 300 {
        animation_frame()?.await?;
        waits += 1;
    }
    for _ in 0..5 {
        animation_frame()?.await?;
    }
    let stats = game.shared.borrow().host.stats();
    report.value("exit_frames", stats.frames);
    report.check(
        "exit_state",
        game.shared.borrow().host.state() == HostState::Exited,
    );
    report.check("exit_after_five_frames", stats.frames == 5);
    report.check("exit_stopped_scheduling", game.shared.borrow().raf_id.is_none());
    let status = teardown(game).await?;
    report.check("teardown_after_exit", status.contains("\"state\":\"exited\""));
    Ok(())
}
