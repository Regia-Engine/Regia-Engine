// SPDX-License-Identifier: MPL-2.0
//! The presenter mounted in a headless app with the real agent plugin: requests go through the
//! dispatcher's inbox (permission check, rate limit, pacing hook, handler, reply), the
//! `presenter.*` methods reach the presenter's controls, and held calls are shown and released
//! on the presenter's clock. No window, no GPU, no socket: a channel stands in for the WebSocket
//! inbox. The pacing clock is real time, so waits are bounded polls with generous limits.

use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, unbounded};
use regia_agent::protocol::{Request, Response};
use regia_agent::server::Inbound;
use regia_agent::{AgentConfig, AgentInbox, AgentPermissions, AgentPlugin};
use regia_app::prelude::*;
use regia_presenter::Presenter;
use regia_presenter::agent::agent_presenter;
use serde_json::{Value, json};

/// The longest a released call may take to answer on a loaded machine.
const LIMIT: Duration = Duration::from_secs(20);

struct Harness {
    app: App,
    presenter: Presenter,
    inbox: Sender<Inbound>,
    replies: Receiver<Response>,
    reply: Sender<Response>,
}

impl Harness {
    fn new() -> Self {
        let presenter = Presenter::new();
        let mut app = App::new();
        app.add_plugins(MinimalPlugins).add_plugins(AgentPlugin);
        app.finish_plugins();
        let (inbox, inbox_rx) = unbounded();
        app.insert_resource(AgentInbox(inbox_rx));
        app.insert_resource(AgentPermissions {
            config: AgentConfig {
                rate_limit_per_second: u32::MAX,
                ..AgentConfig::default()
            },
            source: None,
        });
        app.insert_resource(agent_presenter(&presenter, None));
        app.update();
        let (reply, replies) = unbounded();
        Self {
            app,
            presenter,
            inbox,
            replies,
            reply,
        }
    }

    fn send(&self, id: u64, method: &str, params: Value) {
        let request = Request {
            jsonrpc: "2.0".into(),
            id: Some(json!(id)),
            method: method.into(),
            params,
        };
        let sent = self.inbox.send(Inbound {
            request,
            reply: self.reply.clone(),
        });
        assert!(sent.is_ok(), "inbox open");
    }

    /// Runs `frames` frames, a few milliseconds apart, and answers the ids replied meanwhile.
    fn run(&mut self, frames: usize) -> Vec<Value> {
        let mut ids = Vec::new();
        for _ in 0..frames {
            self.app.update();
            ids.extend(self.replies.try_iter().map(|response| response.id));
            std::thread::sleep(Duration::from_millis(5));
        }
        ids
    }

    /// Runs frames until `id` is answered; answers every id replied meanwhile, in order.
    fn run_until(&mut self, id: u64) -> Vec<Value> {
        let start = Instant::now();
        let mut ids = Vec::new();
        while !ids.contains(&json!(id)) {
            assert!(
                start.elapsed() < LIMIT,
                "call {id} not answered within {LIMIT:?}: {ids:?}"
            );
            ids.extend(self.run(1));
        }
        ids
    }

    /// Sends one `presenter.*` call and answers its result (these are never held).
    fn control(&mut self, id: u64, method: &str, params: Value) -> Value {
        self.send(id, method, params);
        self.app.update();
        let response = match self.replies.try_recv() {
            Ok(response) => response,
            Err(error) => panic!("{method} answered in its frame: {error}"),
        };
        assert_eq!(response.id, json!(id));
        match (response.result, response.error) {
            (Some(result), None) => result,
            other => panic!("{method} failed: {other:?}"),
        }
    }
}

fn explain(reason: &str) -> Value {
    json!({ "code": "F0012", "reason": reason })
}

#[test]
fn a_mounted_presenter_paces_real_dispatch() {
    let mut harness = Harness::new();

    // Off: a call answers in its own frame, as without a presenter.
    harness.send(1, "errors.explain", explain("look up a code"));
    assert_eq!(harness.run(1), vec![json!(1)], "off: no pacing");
    assert!(harness.presenter.view().steps.is_empty(), "off: nothing shown");

    // On and paused: calls wait.
    let state = harness.control(2, "presenter.start", json!({ "speed": 1.0 }));
    assert_eq!(state["on"], json!(true), "{state}");
    let state = harness.control(3, "presenter.pause", json!({}));
    assert_eq!(state["paused"], json!(true), "{state}");
    harness.send(10, "errors.explain", explain("check the first code"));
    harness.send(11, "errors.explain", explain("check the second code"));
    assert!(harness.run(30).is_empty(), "paused: both calls are held");

    // One step releases exactly the oldest call, after it was shown.
    harness.control(4, "presenter.step", json!({}));
    let answered = harness.run_until(10);
    assert_eq!(answered, vec![json!(10)], "only the stepped call ran");
    let view = harness.presenter.view();
    let step = view.steps.last().cloned();
    let step = match step {
        Some(step) => step,
        None => panic!("the stepped call is in the step list: {view:?}"),
    };
    assert!(step.done, "{step:?}");
    assert_eq!(step.caption.what, "errors.explain");
    assert_eq!(step.caption.why.as_deref(), Some("check the first code"));
    assert!(step.caption.background, "no control drawn: a background step");
    assert!(view.paused, "a step leaves the presenter paused");
    assert!(harness.run(30).is_empty(), "the second call stays held");
    let state = harness.control(8, "presenter.pause", json!({ "paused": true }));
    assert_eq!(
        state["held"],
        json!(1),
        "the dispatcher reports the held call: {state}"
    );

    // Running: a call is shown for its whole beat before it runs.
    harness.control(5, "presenter.pause", json!({ "paused": false }));
    let start = Instant::now();
    let answered = harness.run_until(11);
    assert_eq!(answered, vec![json!(11)]);
    assert!(
        start.elapsed() >= Duration::from_millis(500),
        "a background step takes its beat: {:?}",
        start.elapsed()
    );

    // Stop releases whatever is still held, in order, and turns pacing off.
    harness.control(6, "presenter.pause", json!({ "paused": true }));
    harness.send(20, "errors.explain", explain("one"));
    harness.send(21, "errors.explain", explain("two"));
    assert!(harness.run(5).is_empty(), "paused again: held");
    let state = harness.control(7, "presenter.stop", json!({}));
    assert_eq!(state["on"], json!(false), "{state}");
    let mut answered = harness.replies.try_iter().map(|r| r.id).collect::<Vec<_>>();
    answered.extend(harness.run(3));
    assert_eq!(answered, vec![json!(20), json!(21)], "released in arrival order");
    assert!(!harness.presenter.is_active());

    // Off again: same-frame answers.
    harness.send(30, "errors.explain", explain("after"));
    assert_eq!(harness.run(1), vec![json!(30)]);
}

#[test]
fn presenter_methods_answer_their_state_and_errors_through_dispatch() {
    let mut harness = Harness::new();
    harness.send(1, "presenter.step", json!({}));
    harness.app.update();
    let response = match harness.replies.try_recv() {
        Ok(response) => response,
        Err(error) => panic!("presenter.step answered: {error}"),
    };
    let code = response
        .error
        .as_ref()
        .and_then(|error| error.data.as_ref())
        .and_then(|data| data.get("code"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    assert_eq!(code.as_deref(), Some(regia_agent::presenter::OFF), "{response:?}");

    let state = harness.control(2, "presenter.start", json!({ "speed": 0.5 }));
    assert_eq!(
        state,
        json!({ "on": true, "paused": false, "speed": 0.5, "held": 0 })
    );
    let state = harness.control(
        3,
        "presenter.caption",
        json!({ "text": "Tidy the outliner", "why": "find the lamp", "target": "outliner" }),
    );
    assert_eq!(state["target_found"], json!(false), "nothing drawn: {state}");
    let caption = harness.presenter.view().caption;
    assert_eq!(
        caption.map(|c| (c.what, c.why, c.background)),
        Some((
            "Tidy the outliner".to_owned(),
            Some("find the lamp".to_owned()),
            true
        ))
    );
    let state = harness.control(4, "presenter.stop", json!({}));
    assert_eq!(state["on"], json!(false));
}
