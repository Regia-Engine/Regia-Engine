// SPDX-License-Identifier: MIT OR Apache-2.0
// Ported from LightCraft (https://github.com/storytold/lightcraft, commit d26576a151ed065148a160a9a141c9edbc0fa2ad, MIT OR Apache-2.0),
// apps/lightcraft/src/gpu_crash.rs.
// Copyright (c) 2026 ArtCraft Team and the LightCraft contributors.
// Dual-licensed MIT OR Apache-2.0; used here under the MIT licence (see docs/ported-sources.toml).
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software
// and associated documentation files (the "Software"), to deal in the Software without restriction,
// including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so,
// subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or substantial
// portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT
// LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN
// NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY,
// WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
// SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
//! What an app that owns its device does after losing it (ADR-16809): restart once on the same
//! backend, or end when the restarted session loses its device again soon after it started.
//!
//! This is the policy only. The app saves its documents, ends its session and starts the next
//! one; `regia_editor::gpu_recovery` is the user. A lost device is not a failed start, so nothing
//! here touches the start-up fallbacks: [`pin_backend`] keeps the backend of the lost session for
//! this process only and writes no preference.

use std::sync::OnceLock;
use std::time::Duration;

/// How long a restarted session must run before another device loss restarts it again.
///
/// A driver that resets under the same scene does so within seconds of the first frames. Two
/// minutes covers a large project's load before those frames.
pub const RESTART_WINDOW: Duration = Duration::from_secs(120);

/// The next step after a device loss.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AfterLoss {
    /// Start the session again on the backend it had.
    Restart,
    /// End cleanly: this session is itself such a restart and lost its device inside
    /// [`RESTART_WINDOW`].
    Exit,
}

impl AfterLoss {
    /// The word used in logs, records and agent answers.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Restart => "restart",
            Self::Exit => "exit",
        }
    }
}

/// Decides between a restart and an exit. `restarted` is whether this session was started after a
/// device loss, `uptime` how long it has run on a monotonic clock.
#[must_use]
pub fn after_loss(restarted: bool, uptime: Duration) -> AfterLoss {
    if restarted && uptime < RESTART_WINDOW {
        AfterLoss::Exit
    } else {
        AfterLoss::Restart
    }
}

/// Whether a panic with `message` came from a lost device, and the reason to report.
///
/// With `device_lost` any panic counts: code that draws on a dead device fails in many ways, and
/// none of them says anything about the code. Without it only wgpu's own lost-device wording
/// counts, because wgpu can unwrap a lost result before it has called the device-lost callback.
#[must_use]
pub fn lost_device_panic(message: &str, device_lost: bool) -> Option<String> {
    let lower = message.to_ascii_lowercase();
    let says_lost = message.trim_end().ends_with("`Err` value: Lost")
        || lower.contains("device is lost")
        || lower.contains("device lost");
    (device_lost || says_lost).then(|| message.to_owned())
}

/// The text of a panic payload.
#[must_use]
pub fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|text| (*text).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "a panic without a message".to_owned())
}

/// The lowercase name of `backend`, as records and agent answers show it.
#[must_use]
pub fn backend_name(backend: wgpu::Backend) -> &'static str {
    backend.to_str()
}

/// The backend with that [`backend_name`]; `None` for an unknown name.
#[must_use]
pub fn backend_from_name(name: &str) -> Option<wgpu::Backend> {
    wgpu::Backend::ALL
        .into_iter()
        .find(|backend| *backend != wgpu::Backend::Noop && backend.to_str() == name)
}

static PINNED: OnceLock<wgpu::Backend> = OnceLock::new();

/// Makes this process open only `backend`, for a session restarted after a device loss. Call it
/// before the first device; the first call wins. Returns whether this call set it.
pub fn pin_backend(backend: wgpu::Backend) -> bool {
    PINNED.set(backend).is_ok()
}

/// The backend [`pin_backend`] set.
#[must_use]
pub fn pinned_backend() -> Option<wgpu::Backend> {
    PINNED.get().copied()
}

/// `allowed` narrowed to `pinned`. A pin the platform does not open is ignored: the restart then
/// starts on the platform's own choice instead of not at all.
#[must_use]
pub fn narrow_to_pin(allowed: wgpu::Backends, pinned: Option<wgpu::Backend>) -> wgpu::Backends {
    pinned
        .map(wgpu::Backends::from)
        .filter(|pin| allowed.contains(*pin))
        .unwrap_or(allowed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_loss_inside_the_window_ends_the_session() {
        let second = Duration::from_secs(1);
        assert_eq!(after_loss(false, Duration::ZERO), AfterLoss::Restart);
        assert_eq!(after_loss(false, RESTART_WINDOW * 9), AfterLoss::Restart);
        assert_eq!(after_loss(true, Duration::ZERO), AfterLoss::Exit);
        assert_eq!(after_loss(true, RESTART_WINDOW - second), AfterLoss::Exit);
        assert_eq!(after_loss(true, RESTART_WINDOW), AfterLoss::Restart);
    }

    #[test]
    fn only_lost_device_panics_count() {
        let unwrap = "called `Result::unwrap()` on an `Err` value: Lost";
        assert_eq!(lost_device_panic(unwrap, false).as_deref(), Some(unwrap));
        assert!(lost_device_panic("Parent device is lost", false).is_some());
        assert!(lost_device_panic("Validation Error: Device Lost", false).is_some());
        assert!(lost_device_panic("index out of bounds", false).is_none());
        assert!(lost_device_panic("we lost the asset", false).is_none());
        assert!(lost_device_panic("index out of bounds", true).is_some());
    }

    #[test]
    fn a_pin_narrows_only_to_a_backend_the_platform_opens() {
        let windows = wgpu::Backends::VULKAN | wgpu::Backends::DX12;
        assert_eq!(narrow_to_pin(windows, None), windows);
        assert_eq!(
            narrow_to_pin(windows, Some(wgpu::Backend::Dx12)),
            wgpu::Backends::DX12
        );
        assert_eq!(narrow_to_pin(windows, Some(wgpu::Backend::Metal)), windows);
    }

    #[test]
    fn backend_names_round_trip() {
        for backend in [
            wgpu::Backend::Vulkan,
            wgpu::Backend::Metal,
            wgpu::Backend::Dx12,
            wgpu::Backend::Gl,
        ] {
            assert_eq!(backend_from_name(backend_name(backend)), Some(backend));
        }
        assert_eq!(backend_from_name("software"), None);
    }
}
