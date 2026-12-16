// SPDX-License-Identifier: MPL-2.0
//! W3C WebDriver transport (WebDriver specification: sessions, frames, Execute Async Script,
//! timeouts, actions), for Firefox (geckodriver) and Safari (safaridriver) on a loopback port.

use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::devtools::{DevtoolsTransport, http, mark_not_sent};
use crate::error::{BridgeError, DenyReason};
use crate::policy::{FrameSelector, ensure_loopback_url};

/// HTTP deadline past the script timeout of the facade wait.
const HTTP_GRACE: Duration = Duration::from_secs(10);

/// Most of a call's timeout kept between the script timeout and the HTTP deadline, so the driver's
/// `script timeout` answer arrives before the HTTP deadline: a quarter of it, at most this.
const SCRIPT_TIMEOUT_MARGIN: Duration = Duration::from_secs(2);

/// Deadline for session, frame and URL commands.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

/// The script `execute/async` runs: forwards the frame and resolves with the facade's answer. A
/// rejection answers a fixed refusal: the page's exception text is withheld, because a page script
/// that replaced `window.regiaAgent.call` can throw the frame (and the run's token) it was given.
pub const ASYNC_CALL_SCRIPT: &str = "const done = arguments[arguments.length - 1];\
 if (typeof window.regiaAgent !== 'object' || window.regiaAgent === null) {\
 done(JSON.stringify({ kind: 'refused', error: { code: -32603, message: 'this page has no Regia development bridge (a shipping package?)', data: { code: 'web_devtools_failed', hint: 'run a development package' } } })); return; }\
 const frame = arguments[0];\
 Promise.resolve().then(() => window.regiaAgent.call(frame)).then(done, () => done(JSON.stringify({ kind: 'refused', error: { code: -32603, message: 'window.regiaAgent.call threw in the page (its text is withheld: it may echo the bridge frame)', data: { code: 'web_devtools_failed', hint: 'the page threw' } } })));";

/// The script `execute/sync` runs to list child frame names in `window.frames` order, from the
/// parent's own `<iframe>`/`<frame>` elements (readable for cross-origin frames, unlike
/// `window.frames[i].name`); `null` when the elements and `window.frames` disagree in number.
pub const FRAME_NAMES_SCRIPT: &str = "const els = Array.from(document.querySelectorAll('iframe, frame'));\
 if (els.length !== window.frames.length) { return null; }\
 return els.map((e) => e.getAttribute('name'));";

/// The script `execute/async` runs to wait for the facade: polls on the page's timer until
/// `window.regiaAgent` exists or `arguments[0]` ms pass, then resolves `true`/`false`.
pub const WAIT_FACADE_SCRIPT: &str = "const done = arguments[arguments.length - 1];\
 const end = performance.now() + arguments[0];\
 const check = () => { if (typeof window.regiaAgent === 'object' && window.regiaAgent !== null) { done(true); }\
 else if (performance.now() > end) { done(false); } else { setTimeout(check, 20); } }; check();";

/// The WebDriver transport.
#[derive(Debug)]
pub struct WebDriverTransport {
    base: String,
    session: String,
    owns_session: bool,
    frame_index: Option<u32>,
    script_timeout: Option<Duration>,
}

impl WebDriverTransport {
    /// Opens a new session for `browser_name` (`firefox`, `safari`, `chrome`) on the loopback
    /// driver at `base` (`http://127.0.0.1:4444`), navigates it to `url` and selects `frame`.
    pub fn new_session(
        base: &str,
        browser_name: &str,
        url: &str,
        frame: &FrameSelector,
    ) -> Result<Self, BridgeError> {
        Self::new_session_with_capabilities(base, &json!({ "browserName": browser_name }), url, frame)
    }

    /// Like [`Self::new_session`] with the session's whole `alwaysMatch` capability object, for
    /// vendor options such as `goog:chromeOptions` (`binary`, `args`) or `moz:firefoxOptions`.
    /// Refuses (`F0002`) anything but a JSON object.
    pub fn new_session_with_capabilities(
        base: &str,
        always_match: &Value,
        url: &str,
        frame: &FrameSelector,
    ) -> Result<Self, BridgeError> {
        ensure_loopback_url(base)?;
        if !always_match.is_object() {
            return Err(BridgeError::invalid_params(
                "WebDriver capabilities must be a JSON object (the session's alwaysMatch)",
            ));
        }
        let base = base.trim_end_matches('/').to_string();
        let caps = json!({ "capabilities": { "alwaysMatch": always_match } });
        let value = call(&base, "POST", "/session", Some(&caps), COMMAND_TIMEOUT)?;
        let session = value
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| BridgeError::devtools("new session answered no sessionId"))?
            .to_string();
        let mut transport = Self {
            base,
            session,
            owns_session: true,
            frame_index: None,
            script_timeout: None,
        };
        transport.command("POST", "/url", Some(&json!({ "url": url })))?;
        transport.select_frame(frame)?;
        Ok(transport)
    }

    /// Uses an existing session (its current top-level browsing context) and selects `frame`.
    pub fn attach(base: &str, session: &str, frame: &FrameSelector) -> Result<Self, BridgeError> {
        ensure_loopback_url(base)?;
        let mut transport = Self {
            base: base.trim_end_matches('/').to_string(),
            session: session.to_string(),
            owns_session: false,
            frame_index: None,
            script_timeout: None,
        };
        transport.select_frame(frame)?;
        Ok(transport)
    }

    fn command(&mut self, method: &str, path: &str, body: Option<&Value>) -> Result<Value, BridgeError> {
        self.command_by(method, path, body, None)
    }

    /// [`Self::command`] with its HTTP deadline at `end` at the latest (`None`: [`COMMAND_TIMEOUT`]
    /// only). Fails without sending when `end` has passed.
    fn command_by(
        &mut self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        end: Option<Instant>,
    ) -> Result<Value, BridgeError> {
        let timeout = match end {
            Some(end) => COMMAND_TIMEOUT.min(end.saturating_duration_since(Instant::now())),
            None => COMMAND_TIMEOUT,
        };
        if timeout.is_zero() {
            return Err(BridgeError::devtools(format!(
                "WebDriver {path}: the deadline passed before it was sent"
            )));
        }
        call(
            &self.base,
            method,
            &format!("/session/{}{path}", self.session),
            body,
            timeout,
        )
    }

    /// Waits in the selected frame, on the page's own timer, until `window.regiaAgent` is installed
    /// (a module page installs it after load) or `timeout` passes. Whether it was installed.
    pub fn wait_for_facade(&mut self, timeout: Duration) -> Result<bool, BridgeError> {
        self.enter_frame()?;
        let ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX);
        // The script's own deadline answers `false` before the driver's script timeout.
        self.command(
            "POST",
            "/timeouts",
            Some(&json!({ "script": ms.saturating_add(COMMAND_TIMEOUT.as_millis() as u64) })),
        )?;
        self.script_timeout = None;
        let body = json!({ "script": WAIT_FACADE_SCRIPT, "args": [ms] });
        let path = format!("/session/{}/execute/async", self.session);
        let value = call(
            &self.base,
            "POST",
            &path,
            Some(&body),
            timeout + COMMAND_TIMEOUT + HTTP_GRACE,
        )?;
        Ok(value.as_bool() == Some(true))
    }

    /// Resolves `frame` to exactly one child frame index of the top document (WebDriver switches
    /// frames by index or element, not by devtools id). Names come from the parent's frame
    /// elements (`<iframe name>`, as CDP reports them), so a cross-origin frame is found and then
    /// judged by the origin allowlist rather than hidden.
    fn select_frame(&mut self, frame: &FrameSelector) -> Result<(), BridgeError> {
        self.command("POST", "/frame", Some(&json!({ "id": null })))?;
        self.frame_index = match frame {
            FrameSelector::Top => None,
            FrameSelector::Id { .. } => {
                return Err(BridgeError::invalid_params(
                    "WebDriver selects frames by name; a devtools frame id needs the CDP transport",
                ));
            }
            FrameSelector::Name { name } => {
                let names = self.command(
                    "POST",
                    "/execute/sync",
                    Some(&json!({ "script": FRAME_NAMES_SCRIPT, "args": [] })),
                )?;
                if names.is_null() {
                    return Err(BridgeError::denied(
                        DenyReason::TargetNotFound,
                        "the page's frame elements do not line up with window.frames (an <object> or \
                         <embed> frame?); select the frame over CDP by id",
                    ));
                }
                let hits: Vec<usize> = names
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .enumerate()
                            .filter(|(_, n)| n.as_str() == Some(name))
                            .map(|(i, _)| i)
                            .collect()
                    })
                    .unwrap_or_default();
                let [index] = hits.as_slice() else {
                    return Err(BridgeError::denied(
                        DenyReason::TargetNotFound,
                        format!("{} frames are named `{name}`; exactly one must be", hits.len()),
                    ));
                };
                Some(*index as u32)
            }
        };
        self.enter_frame()
    }

    fn enter_frame(&mut self) -> Result<(), BridgeError> {
        self.enter_frame_by(None)
    }

    fn enter_frame_by(&mut self, end: Option<Instant>) -> Result<(), BridgeError> {
        self.command_by("POST", "/frame", Some(&json!({ "id": null })), end)?;
        if let Some(index) = self.frame_index {
            self.command_by("POST", "/frame", Some(&json!({ "id": index })), end)?;
        }
        Ok(())
    }
}

impl Drop for WebDriverTransport {
    fn drop(&mut self) {
        if self.owns_session {
            let _ = call(
                &self.base,
                "DELETE",
                &format!("/session/{}", self.session),
                None,
                COMMAND_TIMEOUT,
            );
        }
    }
}

/// One WebDriver command: answers its `value`, or the WebDriver error as `web_devtools_failed`.
fn call(
    base: &str,
    method: &str,
    path: &str,
    body: Option<&Value>,
    timeout: Duration,
) -> Result<Value, BridgeError> {
    let body = body.map(Value::to_string);
    let response = http::request(method, &format!("{base}{path}"), body.as_deref(), timeout)?;
    let value: Value = serde_json::from_str(&response.body).map_err(|e| {
        BridgeError::devtools(format!(
            "WebDriver {path}: HTTP {} with a non-JSON body: {e}",
            response.status
        ))
    })?;
    let value = value.get("value").cloned().unwrap_or(Value::Null);
    if response.status >= 400 {
        let kind = value
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("unknown error");
        let message = value.get("message").and_then(Value::as_str).unwrap_or_default();
        let mut err = BridgeError::devtools(format!("WebDriver {path}: {kind}: {message}"));
        err.insert("webdriver_error", Value::String(kind.into()));
        return Err(err);
    }
    Ok(value)
}

/// WebDriver error names that mean an Execute Async Script ran past the session's script timeout:
/// the W3C `script timeout`, and `timeout`, which safaridriver answers instead (ADR-12287). On
/// `execute/async` no other timeout applies, so both mean "no answer in time".
const SCRIPT_TIMEOUT_ERRORS: [&str; 2] = ["script timeout", "timeout"];

/// Whether `err` is a WebDriver script timeout (any name in `SCRIPT_TIMEOUT_ERRORS`).
fn is_script_timeout(err: &BridgeError) -> bool {
    err.data
        .as_ref()
        .and_then(|d| d.get("webdriver_error"))
        .and_then(Value::as_str)
        .is_some_and(|kind| SCRIPT_TIMEOUT_ERRORS.contains(&kind))
}

/// An `execute/async` failure with a fixed message. The driver's `message` for a script error
/// (`javascript error`, `unexpected alert open`) is page text: a page that replaced a built-in the
/// call script uses can throw or `alert` the frame it was given, and the frame carries the run's
/// token. The W3C error name stays in `data.webdriver_error`.
fn withhold_page_text(err: BridgeError) -> BridgeError {
    let Some(kind) = err
        .data
        .as_ref()
        .and_then(|d| d.get("webdriver_error"))
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        return err;
    };
    let mut fixed = BridgeError::devtools(format!(
        "WebDriver execute/async: {kind} (the driver's message is withheld: it may echo the bridge frame)"
    ));
    fixed.insert("webdriver_error", Value::String(kind));
    fixed
}

impl DevtoolsTransport for WebDriverTransport {
    fn kind(&self) -> &'static str {
        "webdriver"
    }

    fn frame_url(&mut self, timeout: Duration) -> Result<String, BridgeError> {
        // Every command of the lookup shares `timeout`.
        let end = Instant::now().checked_add(timeout);
        self.enter_frame_by(end)?;
        let url = self.command_by(
            "POST",
            "/execute/sync",
            Some(&json!({ "script": "return location.href;", "args": [] })),
            end,
        )?;
        url.as_str()
            .map(str::to_string)
            .ok_or_else(|| BridgeError::devtools("location.href is not a string"))
    }

    fn evaluate_call(&mut self, frame_text: &str, timeout: Duration) -> Result<Option<String>, BridgeError> {
        // The whole evaluation, the script-timeout command included, ends by `end`; the script
        // timeout ends a margin before it so the driver's `script timeout` answer gets back in time.
        let end = Instant::now().checked_add(timeout);
        let script = Duration::from_millis(
            u64::try_from((timeout - SCRIPT_TIMEOUT_MARGIN.min(timeout / 4)).as_millis()).unwrap_or(u64::MAX),
        );
        if self.script_timeout != Some(script) {
            let ms = u64::try_from(script.as_millis()).unwrap_or(u64::MAX);
            // The frame is not sent when the script timeout cannot be set.
            self.command_by("POST", "/timeouts", Some(&json!({ "script": ms })), end)
                .map_err(mark_not_sent)?;
            self.script_timeout = Some(script);
        }
        let body = json!({ "script": ASYNC_CALL_SCRIPT, "args": [frame_text] });
        let path = format!("/session/{}/execute/async", self.session);
        let left = end.map_or(timeout, |end| end.saturating_duration_since(Instant::now()));
        if left.is_zero() {
            return Err(mark_not_sent(BridgeError::devtools(
                "WebDriver execute/async: the deadline passed before the frame was sent",
            )));
        }
        match call(&self.base, "POST", &path, Some(&body), left) {
            Ok(value) => value
                .as_str()
                .map(|s| Some(s.to_string()))
                .ok_or_else(|| BridgeError::devtools("window.regiaAgent.call did not resolve to a string")),
            Err(err) if is_script_timeout(&err) => Ok(None),
            Err(err) => Err(withhold_page_text(err)),
        }
    }

    fn trusted_click(&mut self, x: f64, y: f64) -> Result<(), BridgeError> {
        let actions = json!({ "actions": [{
            "type": "pointer", "id": "regia-trusted", "parameters": { "pointerType": "mouse" },
            "actions": [
                { "type": "pointerMove", "x": x.round() as i64, "y": y.round() as i64, "origin": "viewport" },
                { "type": "pointerDown", "button": 0 },
                { "type": "pointerUp", "button": 0 },
            ]
        }]});
        self.command("POST", "/actions", Some(&actions))?;
        self.command("DELETE", "/actions", None)?;
        Ok(())
    }
}
