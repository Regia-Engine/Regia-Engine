// SPDX-License-Identifier: MPL-2.0
//! Chromium DevTools Protocol transport (public protocol documentation: the `Target`, `Page`,
//! `Runtime` and `Input` domains). One WebSocket to the selected page target on the browser's
//! loopback devtools port; calls are `Runtime.evaluate` with `awaitPromise` in the selected
//! frame's main world.

use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tungstenite::{Message, WebSocket};

use crate::devtools::{DevtoolsTransport, http};
use crate::error::{BridgeError, DenyReason};
use crate::policy::{FrameSelector, ensure_loopback, ensure_loopback_url};

/// Deadline for setup commands (target list, frame tree, context discovery).
const SETUP_TIMEOUT: Duration = Duration::from_secs(10);

/// Which page target to drive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PageSelector {
    /// The target with this exact devtools id.
    TargetId(String),
    /// The one page target whose URL is exactly this (refused when none or several match).
    Url(String),
}

/// The CDP transport.
pub struct CdpTransport {
    ws: WebSocket<TcpStream>,
    next_id: u64,
    frame_id: String,
    /// `None`: the top frame's default context (no `contextId` on evaluate).
    context_id: Option<i64>,
    contexts: Vec<Value>,
}

impl std::fmt::Debug for CdpTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CdpTransport")
            .field("frame_id", &self.frame_id)
            .field("context_id", &self.context_id)
            .finish_non_exhaustive()
    }
}

/// Picks the page target from a `/json/list` answer.
pub fn select_target(list: &Value, page: &PageSelector) -> Result<(String, String), BridgeError> {
    let targets = list
        .as_array()
        .ok_or_else(|| BridgeError::devtools("/json/list did not answer an array"))?;
    let matches: Vec<&Value> = targets
        .iter()
        .filter(|t| t.get("type").and_then(Value::as_str) == Some("page"))
        .filter(|t| match page {
            PageSelector::TargetId(id) => t.get("id").and_then(Value::as_str) == Some(id.as_str()),
            PageSelector::Url(url) => t.get("url").and_then(Value::as_str) == Some(url.as_str()),
        })
        .collect();
    let [target] = matches.as_slice() else {
        return Err(BridgeError::denied(
            DenyReason::TargetNotFound,
            format!("{} page targets match {page:?}; exactly one must", matches.len()),
        ));
    };
    let id = target
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let ws = target
        .get("webSocketDebuggerUrl")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            BridgeError::devtools("the target has no webSocketDebuggerUrl (another client attached?)")
        })?
        .to_string();
    Ok((id, ws))
}

/// Finds the frame a selector names in a `Page.getFrameTree` result: `(frame id, url)`.
pub fn resolve_frame(tree: &Value, frame: &FrameSelector) -> Result<(String, String), BridgeError> {
    let mut all = Vec::new();
    collect_frames(tree.get("frameTree").unwrap_or(&Value::Null), true, &mut all);
    let matches: Vec<&(bool, Value)> = all
        .iter()
        .filter(|(top, f)| match frame {
            FrameSelector::Top => *top,
            FrameSelector::Id { id } => f.get("id").and_then(Value::as_str) == Some(id.as_str()),
            FrameSelector::Name { name } => f.get("name").and_then(Value::as_str) == Some(name.as_str()),
        })
        .collect();
    let [(_, f)] = matches.as_slice() else {
        let seen: Vec<String> = all
            .iter()
            .map(|(_, f)| {
                format!(
                    "{}:{}:{}",
                    f.get("id").and_then(Value::as_str).unwrap_or("?"),
                    f.get("name").and_then(Value::as_str).unwrap_or(""),
                    f.get("url").and_then(Value::as_str).unwrap_or("")
                )
            })
            .collect();
        return Err(BridgeError::denied(
            DenyReason::TargetNotFound,
            format!(
                "{} frames match {frame:?}; exactly one must (frames: {})",
                matches.len(),
                seen.join(", ")
            ),
        ));
    };
    let id = f
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let url = f
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    Ok((id, url))
}

fn collect_frames(node: &Value, top: bool, out: &mut Vec<(bool, Value)>) {
    if let Some(frame) = node.get("frame") {
        out.push((top, frame.clone()));
    }
    if let Some(children) = node.get("childFrames").and_then(Value::as_array) {
        for child in children {
            collect_frames(child, false, out);
        }
    }
}

/// The JavaScript expression of one call: a JSON string literal is a valid JS string literal.
#[must_use]
pub fn call_expression(frame_text: &str) -> String {
    let literal = serde_json::to_string(frame_text).unwrap_or_else(|_| "\"\"".into());
    format!(
        "(typeof window.regiaAgent === 'object' && window.regiaAgent !== null) \
         ? window.regiaAgent.call({literal}) \
         : Promise.reject(new Error('{NO_FACADE}'))"
    )
}

impl CdpTransport {
    /// Attaches to the page target `page` on the browser's loopback devtools HTTP endpoint
    /// (`http://127.0.0.1:9222`) and selects `frame`.
    pub fn connect(devtools: &str, page: &PageSelector, frame: &FrameSelector) -> Result<Self, BridgeError> {
        ensure_loopback_url(devtools)?;
        let list = http::request(
            "GET",
            &format!("{}/json/list", devtools.trim_end_matches('/')),
            None,
            SETUP_TIMEOUT,
        )?;
        let list: Value = serde_json::from_str(&list.body)
            .map_err(|e| BridgeError::devtools(format!("/json/list: {e}")))?;
        let (_, ws_url) = select_target(&list, page)?;
        Self::connect_ws(&ws_url, frame)
    }

    /// Attaches to a page target's WebSocket URL directly.
    pub fn connect_ws(ws_url: &str, frame: &FrameSelector) -> Result<Self, BridgeError> {
        ensure_loopback_url(ws_url)?;
        let authority = ws_url
            .strip_prefix("ws://")
            .and_then(|rest| rest.split('/').next())
            .ok_or_else(|| BridgeError::invalid_params(format!("`{ws_url}` is not a ws:// URL")))?;
        let addr: SocketAddr = authority
            .to_socket_addrs()
            .map_err(|e| BridgeError::devtools(format!("resolve {authority}: {e}")))?
            .next()
            .ok_or_else(|| BridgeError::devtools(format!("{authority} resolves to nothing")))?;
        ensure_loopback(&addr)?;
        let stream = TcpStream::connect_timeout(&addr, SETUP_TIMEOUT)
            .map_err(|e| BridgeError::devtools(format!("connect {addr}: {e}")))?;
        stream
            .set_read_timeout(Some(SETUP_TIMEOUT))
            .map_err(|e| BridgeError::devtools(format!("socket timeout: {e}")))?;
        let (ws, _) = tungstenite::client(ws_url, stream)
            .map_err(|e| BridgeError::devtools(format!("devtools handshake: {e}")))?;
        let mut transport = Self {
            ws,
            next_id: 1,
            frame_id: String::new(),
            context_id: None,
            contexts: Vec::new(),
        };
        // Frames exist only once the top document has loaded (its `load` event waits for iframes).
        transport.evaluate_settled(LOAD_EXPRESSION, None, SETUP_TIMEOUT)?;
        let tree = transport.command("Page.getFrameTree", json!({}), SETUP_TIMEOUT)?;
        let (frame_id, _) = resolve_frame(&tree, frame)?;
        transport.frame_id = frame_id;
        if *frame != FrameSelector::Top {
            transport.command("Runtime.enable", json!({}), SETUP_TIMEOUT)?;
            let context = transport
                .contexts
                .iter()
                .find(|c| {
                    let aux = c.get("auxData");
                    aux.and_then(|a| a.get("frameId")).and_then(Value::as_str)
                        == Some(transport.frame_id.as_str())
                        && aux.and_then(|a| a.get("isDefault")).and_then(Value::as_bool) == Some(true)
                })
                .and_then(|c| c.get("id"))
                .and_then(Value::as_i64)
                .ok_or_else(|| {
                    BridgeError::denied(
                        DenyReason::TargetNotFound,
                        "the selected frame has no main-world context",
                    )
                })?;
            transport.context_id = Some(context);
        }
        Ok(transport)
    }

    fn send(&mut self, method: &str, params: Value) -> Result<u64, BridgeError> {
        let id = self.next_id;
        self.next_id += 1;
        let text = json!({ "id": id, "method": method, "params": params }).to_string();
        self.ws
            .send(Message::text(text))
            .map_err(|e| BridgeError::devtools(format!("send {method}: {e}")))?;
        Ok(id)
    }

    /// Waits for the answer to command `id`. `Ok(None)` at the deadline. Answers to other ids
    /// (late answers to timed-out calls) are discarded; context events are kept.
    fn wait(&mut self, id: u64, deadline: Instant) -> Result<Option<Value>, BridgeError> {
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            self.ws
                .get_mut()
                .set_read_timeout(Some(left))
                .map_err(|e| BridgeError::devtools(format!("socket timeout: {e}")))?;
            let message = match self.ws.read() {
                Ok(message) => message,
                Err(tungstenite::Error::Io(e))
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(e) => return Err(BridgeError::devtools(format!("devtools socket: {e}"))),
            };
            let Message::Text(text) = message else { continue };
            let Ok(value) = serde_json::from_str::<Value>(text.as_str()) else {
                continue;
            };
            if value.get("id").and_then(Value::as_u64) == Some(id) {
                if let Some(error) = value.get("error") {
                    return Err(BridgeError::devtools(format!("devtools error: {error}")));
                }
                return Ok(Some(value.get("result").cloned().unwrap_or(Value::Null)));
            }
            if value.get("method").and_then(Value::as_str) == Some("Runtime.executionContextCreated")
                && let Some(context) = value.get("params").and_then(|p| p.get("context"))
            {
                self.contexts.push(context.clone());
            }
        }
    }

    fn command(&mut self, method: &str, params: Value, timeout: Duration) -> Result<Value, BridgeError> {
        let id = self.send(method, params)?;
        self.wait(id, Instant::now() + timeout)?.ok_or_else(|| {
            BridgeError::devtools(format!("no answer to {method} in {} ms", timeout.as_millis()))
        })
    }

    /// Waits until the selected frame has installed `window.regiaAgent` (a development package
    /// still loading its wasm), checking inside the page on its own timer. `Ok(false)` when it did
    /// not appear in `timeout` (a shipping package, or a failed start-up).
    pub fn wait_for_facade(&mut self, timeout: Duration) -> Result<bool, BridgeError> {
        let ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX);
        let expression = format!(
            "new Promise((resolve) => {{ const end = performance.now() + {ms}; \
             const check = () => {{ if (typeof window.regiaAgent === 'object' && window.regiaAgent !== null) {{ resolve(true); }} \
             else if (performance.now() > end) {{ resolve(false); }} else {{ setTimeout(check, 20); }} }}; check(); }})"
        );
        let result = self.evaluate_settled(&expression, self.context_id, timeout + SETUP_TIMEOUT)?;
        Ok(result
            .get("result")
            .and_then(|r| r.get("value"))
            .and_then(Value::as_bool)
            == Some(true))
    }

    /// Evaluates a promise expression, evaluating again when a navigation destroyed the context it
    /// started in (the page is still committing its first document). Bounded by `timeout` overall
    /// and by [`MAX_CONTEXT_RETRIES`].
    fn evaluate_settled(
        &mut self,
        expression: &str,
        context: Option<i64>,
        timeout: Duration,
    ) -> Result<Value, BridgeError> {
        let deadline = Instant::now() + timeout;
        let mut attempts = 0;
        loop {
            let mut params = json!({ "expression": expression, "awaitPromise": true, "returnByValue": true });
            if let Some(context) = context {
                params["contextId"] = json!(context);
            }
            let id = self.send("Runtime.evaluate", params)?;
            match self.wait(id, deadline) {
                Ok(Some(result)) => return Ok(result),
                Ok(None) => {
                    return Err(BridgeError::devtools(format!(
                        "no answer in {} ms",
                        timeout.as_millis()
                    )));
                }
                Err(err) if attempts < MAX_CONTEXT_RETRIES && is_context_gone(&err) => attempts += 1,
                Err(err) => return Err(err),
            }
        }
    }
}

/// The page has no facade (the rejection [`call_expression`] makes).
const NO_FACADE: &str = "this page has no Regia development bridge (a shipping package?)";

/// The error for an exception thrown by the call evaluation. Fixed text only: a page script that
/// replaced `window.regiaAgent.call` can throw the frame it was given, and the frame carries the
/// run's token, so the exception's own text never reaches the client.
fn page_exception(details: &Value) -> BridgeError {
    let no_facade = details
        .get("exception")
        .and_then(|e| e.get("description"))
        .and_then(Value::as_str)
        .and_then(|d| d.strip_prefix("Error: "))
        .and_then(|d| d.strip_prefix(NO_FACADE))
        .is_some_and(|tail| tail.is_empty() || tail.starts_with('\n'));
    if no_facade {
        BridgeError::devtools(NO_FACADE)
    } else {
        BridgeError::devtools(
            "window.regiaAgent.call threw in the page (its text is withheld: it may echo the bridge frame)",
        )
    }
}

/// A promise that resolves once the top document has fired `load`.
const LOAD_EXPRESSION: &str = "new Promise((resolve) => { const done = () => document.readyState === 'complete' && location.href !== 'about:blank'; \
     if (done()) { resolve(true); } else { window.addEventListener('load', () => resolve(true), { once: true }); } })";

/// How many times an evaluation is repeated after a navigation destroyed its context.
pub const MAX_CONTEXT_RETRIES: u32 = 50;

/// Whether a devtools error says the evaluation's context went away under it (a navigation).
fn is_context_gone(err: &BridgeError) -> bool {
    err.message.contains("Execution context was destroyed")
        || err.message.contains("Cannot find context")
        || err.message.contains("Cannot find default execution context")
}

impl DevtoolsTransport for CdpTransport {
    fn kind(&self) -> &'static str {
        "cdp"
    }

    fn frame_url(&mut self, timeout: Duration) -> Result<String, BridgeError> {
        let tree = self.command("Page.getFrameTree", json!({}), SETUP_TIMEOUT.min(timeout))?;
        let frame = FrameSelector::Id {
            id: self.frame_id.clone(),
        };
        resolve_frame(&tree, &frame).map(|(_, url)| url)
    }

    fn evaluate_call(&mut self, frame_text: &str, timeout: Duration) -> Result<Option<String>, BridgeError> {
        let mut params = json!({
            "expression": call_expression(frame_text),
            "awaitPromise": true,
            "returnByValue": true,
            "userGesture": false,
        });
        if let Some(context) = self.context_id {
            params["contextId"] = json!(context);
        }
        let id = self.send("Runtime.evaluate", params)?;
        let Some(result) = self.wait(id, Instant::now() + timeout)? else {
            return Ok(None);
        };
        if let Some(details) = result.get("exceptionDetails") {
            return Err(page_exception(details));
        }
        result
            .get("result")
            .and_then(|r| r.get("value"))
            .and_then(Value::as_str)
            .map(|s| Some(s.to_string()))
            .ok_or_else(|| BridgeError::devtools("window.regiaAgent.call did not resolve to a string"))
    }

    fn trusted_click(&mut self, x: f64, y: f64) -> Result<(), BridgeError> {
        for kind in ["mousePressed", "mouseReleased"] {
            self.command(
                "Input.dispatchMouseEvent",
                json!({ "type": kind, "x": x, "y": y, "button": "left", "buttons": 1, "clickCount": 1 }),
                SETUP_TIMEOUT,
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_selection_is_exact() {
        let list = json!([
            { "id": "A", "type": "page", "url": "http://127.0.0.1:8080/", "webSocketDebuggerUrl": "ws://127.0.0.1:9222/devtools/page/A" },
            { "id": "B", "type": "page", "url": "http://127.0.0.1:8080/", "webSocketDebuggerUrl": "ws://127.0.0.1:9222/devtools/page/B" },
            { "id": "C", "type": "service_worker", "url": "http://127.0.0.1:8081/sw.js" },
            { "id": "D", "type": "page", "url": "http://127.0.0.1:8081/", "webSocketDebuggerUrl": "ws://127.0.0.1:9222/devtools/page/D" },
        ]);
        assert_eq!(
            select_target(&list, &PageSelector::TargetId("B".into()))
                .expect("B")
                .0,
            "B"
        );
        assert_eq!(
            select_target(&list, &PageSelector::Url("http://127.0.0.1:8081/".into()))
                .expect("D")
                .0,
            "D"
        );
        let ambiguous =
            select_target(&list, &PageSelector::Url("http://127.0.0.1:8080/".into())).expect_err("two");
        assert_eq!(ambiguous.reason(), Some("target_not_found"));
        assert!(
            select_target(&list, &PageSelector::TargetId("C".into())).is_err(),
            "not a page"
        );
    }

    #[test]
    fn frame_resolution() {
        let tree = json!({ "frameTree": {
            "frame": { "id": "F0", "url": "http://127.0.0.1:8080/" },
            "childFrames": [
                { "frame": { "id": "F1", "name": "game", "url": "http://127.0.0.1:8080/game.html" } },
                { "frame": { "id": "F2", "name": "ad", "url": "https://ads.test/x" } },
            ]
        }});
        assert_eq!(resolve_frame(&tree, &FrameSelector::Top).expect("top").0, "F0");
        assert_eq!(
            resolve_frame(&tree, &FrameSelector::Name { name: "game".into() })
                .expect("game")
                .0,
            "F1"
        );
        assert_eq!(
            resolve_frame(&tree, &FrameSelector::Id { id: "F2".into() })
                .expect("F2")
                .1,
            "https://ads.test/x"
        );
        assert!(resolve_frame(&tree, &FrameSelector::Name { name: "nope".into() }).is_err());
    }

    #[test]
    fn page_exception_text_is_withheld() {
        let token = "ab".repeat(32);
        let echoed = json!({ "text": "Uncaught", "exception": { "description": format!("Error: {{\"token\":\"{token}\"}}") } });
        let err = page_exception(&echoed);
        assert!(!err.to_string().contains(&token), "{err}");
        assert_eq!(err.regia_code(), Some("web_devtools_failed"));
        let missing =
            json!({ "exception": { "description": format!("Error: {NO_FACADE}\n    at <anonymous>:1:1") } });
        assert_eq!(page_exception(&missing).message, NO_FACADE);
        // A page cannot smuggle text by starting its exception with the no-facade words.
        let smuggled = json!({ "exception": { "description": format!("Error: {NO_FACADE} {token}") } });
        assert!(!page_exception(&smuggled).to_string().contains(&token));
    }

    #[test]
    fn call_expression_quotes_the_frame() {
        let expr = call_expression("{\"a\":\"</script>\\u2028\"}");
        assert!(expr.contains("window.regiaAgent.call(\"{\\\"a\\\""));
        assert!(expr.contains("Promise.reject"));
    }
}
