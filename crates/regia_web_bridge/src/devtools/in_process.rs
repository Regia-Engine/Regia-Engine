// SPDX-License-Identifier: MPL-2.0
//! A transport that runs the facade in the same process with a deterministic frame loop: the
//! fixed-step driver for native tests of a browser game host (and of this crate). It exercises the
//! same frames, checks and facade code as a browser run; it proves nothing about a browser.

use std::time::Duration;

use crate::devtools::DevtoolsTransport;
use crate::error::{BridgeError, WEB_UNSUPPORTED};
use crate::facade::{Answer, Facade, WebGameHost};
use crate::wire::{FromPage, Reply};

/// A host the in-process transport can advance one page frame at a time.
pub trait SteppedHost: WebGameHost {
    /// Runs one page frame (one `requestAnimationFrame` callback of the real host).
    fn run_frame(&mut self);
}

/// The in-process transport.
#[derive(Debug)]
pub struct InProcessTransport<H: SteppedHost> {
    /// The facade.
    pub facade: Facade,
    /// The game host.
    pub host: H,
    /// The URL the "browser" reports for the selected frame (change it to simulate a navigation).
    pub url: String,
    /// Page clock advance per frame, in milliseconds (fixed: no wall clock).
    pub frame_ms: f64,
    /// Page frames run so far.
    pub frames_run: u64,
    now_ms: f64,
    late: Vec<Reply>,
}

impl<H: SteppedHost> InProcessTransport<H> {
    /// A transport over `host` at `url`, with a 60 Hz page clock.
    pub fn new(host: H, url: impl Into<String>) -> Self {
        Self {
            facade: Facade::new(),
            host,
            url: url.into(),
            frame_ms: 1000.0 / 60.0,
            frames_run: 0,
            now_ms: 0.0,
            late: Vec::new(),
        }
    }

    /// Replies that completed after their caller stopped waiting (discarded by a real transport;
    /// kept here so tests can see that a cancelled call answered `web_request_cancelled`). Between
    /// calls every completed reply is late, including one a lease ended during
    /// [`run_frames`](Self::run_frames).
    pub fn late_replies(&mut self) -> Vec<Reply> {
        let completed = self.facade.take_completed();
        self.late.extend(completed);
        std::mem::take(&mut self.late)
    }

    /// Runs `frames` page frames with no call in flight, as a page keeps running while its devtools
    /// link is down (a call's lease then ends it).
    pub fn run_frames(&mut self, frames: u64) {
        for _ in 0..frames {
            self.frame();
        }
    }

    fn frame(&mut self) {
        self.host.run_frame();
        self.frames_run += 1;
        self.now_ms += self.frame_ms;
        self.facade.tick(&mut self.host, self.now_ms);
    }

    fn take_reply(&mut self, seq: u64) -> Option<Reply> {
        let mut found = None;
        for reply in self.facade.take_completed() {
            if reply.seq == seq && found.is_none() {
                found = Some(reply);
            } else {
                self.late.push(reply);
            }
        }
        found
    }
}

impl<H: SteppedHost> DevtoolsTransport for InProcessTransport<H> {
    fn kind(&self) -> &'static str {
        "in_process"
    }

    fn frame_url(&mut self, _timeout: Duration) -> Result<String, BridgeError> {
        Ok(self.url.clone())
    }

    fn evaluate_call(&mut self, frame_text: &str, timeout: Duration) -> Result<Option<String>, BridgeError> {
        let seq = match self.facade.handle(&mut self.host, frame_text) {
            Answer::Now(frame) => {
                // A cancel frame completes its target call: that reply nobody awaits any more.
                let completed = self.facade.take_completed();
                self.late.extend(completed);
                return encode(&frame).map(Some);
            }
            Answer::Later(seq) => seq,
        };
        // The timeout in page frames by the fixed page clock.
        let budget = (timeout.as_secs_f64() * 1000.0 / self.frame_ms).ceil() as u64;
        for _ in 0..=budget {
            if let Some(reply) = self.take_reply(seq) {
                return encode(&FromPage::Reply(reply)).map(Some);
            }
            self.frame();
        }
        Ok(None)
    }

    fn trusted_click(&mut self, _x: f64, _y: f64) -> Result<(), BridgeError> {
        Err(BridgeError::unsupported(
            WEB_UNSUPPORTED,
            "an in-process run has no browser: trusted input needs a CDP or WebDriver transport",
        ))
    }
}

fn encode(frame: &FromPage) -> Result<String, BridgeError> {
    serde_json::to_string(frame).map_err(|e| BridgeError::devtools(format!("encode: {e}")))
}
