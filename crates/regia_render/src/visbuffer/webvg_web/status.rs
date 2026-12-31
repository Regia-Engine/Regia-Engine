// SPDX-License-Identifier: MPL-2.0
//! The web visibility path's switch and the status `render.get_webvg` reports (spec 147 § 5.3).
//!
//! [`WebvgPath`] is off until a host turns it on. Off holds no pack: turning the switch off drops
//! the pack session with its arena, so a status read after it reports no resident page.

// The `Resource` derive emits `bevy_ecs::` paths: the prelude re-exports the crate under that name.
use regia_app::prelude::{Resource, bevy_ecs};

use super::super::webvg_stream::{WEBVG_CODE_LIMITS, WebvgArenaStats};
use super::limits::WebvgLimitsReport;

/// The graphics backend the web player draws with, as `render.get_webvg` names it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WebvgBackend {
    /// A WebGPU device.
    Webgpu,
    /// A WebGL2 context: no compute and no storage buffer, so the visibility path never runs.
    Webgl2,
    /// No web device (a native host, or a player that has not started).
    #[default]
    Absent,
}

impl WebvgBackend {
    /// The backend's name in the agent protocol: `webgpu`, `webgl2` or `absent`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Webgpu => "webgpu",
            Self::Webgl2 => "webgl2",
            Self::Absent => "absent",
        }
    }
}

/// The result of `render.get_webvg` (spec 147 § 5.3).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WebvgStatus {
    /// The switch. Off is the default.
    pub enabled: bool,
    /// The backend the player draws with.
    pub backend: WebvgBackend,
    /// `crossOriginIsolated` as the page reported it.
    pub isolated: bool,
    /// Bytes of the page arena; 0 without a pack.
    pub arena_bytes: u64,
    /// Pages resident in the arena; 0 without a pack.
    pub resident_pages: u32,
    /// The device passed the limits gate ([`super::check_webvg_limits`]).
    pub limits_ok: bool,
    /// Status and error codes in force, sorted, each once (spec 147 § 5.3).
    pub codes: Vec<&'static str>,
}

/// What [`WebvgPath`] reads from an open pack. Implemented by [`super::WebvgSession`].
pub trait WebvgPackSession: Send + Sync {
    /// The arena's counters.
    fn arena_stats(&self) -> WebvgArenaStats;
    /// Mode and error codes of the session (spec 147 § 5.3).
    fn session_codes(&self) -> Vec<&'static str>;
}

/// The web visibility path's switch, its device gate result and its pack session.
#[derive(Resource, Default)]
pub struct WebvgPath {
    enabled: bool,
    backend: WebvgBackend,
    isolated: bool,
    limits: Option<WebvgLimitsReport>,
    pack: Option<Box<dyn WebvgPackSession>>,
    error: Option<&'static str>,
}

impl std::fmt::Debug for WebvgPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebvgPath")
            .field("enabled", &self.enabled)
            .field("backend", &self.backend)
            .field("isolated", &self.isolated)
            .field("limits", &self.limits)
            .field("pack", &self.pack.is_some())
            .field("error", &self.error)
            .finish()
    }
}

impl WebvgPath {
    /// A path that is off, for a player drawing with `backend`.
    #[must_use]
    pub fn new(backend: WebvgBackend) -> Self {
        Self {
            backend,
            ..Self::default()
        }
    }

    /// The switch.
    #[must_use]
    pub const fn enabled(&self) -> bool {
        self.enabled
    }

    /// Sets the switch and returns its value before the call. Off drops the pack session (its
    /// arena and every resident page) and the last error.
    pub fn set_enabled(&mut self, enabled: bool) -> bool {
        let before = self.enabled;
        self.enabled = enabled;
        if !enabled {
            self.pack = None;
            self.error = None;
        }
        before
    }

    /// Records the backend the player draws with. Any backend but WebGPU drops the gate result
    /// and the pack: the visibility path does not run there.
    pub fn set_backend(&mut self, backend: WebvgBackend) {
        self.backend = backend;
        if backend != WebvgBackend::Webgpu {
            self.limits = None;
            self.pack = None;
        }
    }

    /// Records `crossOriginIsolated`.
    pub const fn set_isolated(&mut self, isolated: bool) {
        self.isolated = isolated;
    }

    /// Records the limits gate's result for the player's device. A failed gate drops the pack.
    pub fn set_limits(&mut self, report: WebvgLimitsReport) {
        if !report.limits_ok() {
            self.pack = None;
        }
        self.limits = Some(report);
    }

    /// The gate result, when a device was checked.
    #[must_use]
    pub const fn limits(&self) -> Option<&WebvgLimitsReport> {
        self.limits.as_ref()
    }

    /// The device is a WebGPU device that passed the limits gate.
    #[must_use]
    pub fn limits_ok(&self) -> bool {
        self.backend == WebvgBackend::Webgpu && self.limits.as_ref().is_some_and(WebvgLimitsReport::limits_ok)
    }

    /// The visibility path may draw: the switch is on and the device passed the gate.
    #[must_use]
    pub fn active(&self) -> bool {
        self.enabled && self.limits_ok()
    }

    /// Hands the path an open pack. Returns `false` and drops `pack` when the path is not
    /// [`WebvgPath::active`]: off loads no pack.
    pub fn attach_pack(&mut self, pack: Box<dyn WebvgPackSession>) -> bool {
        if !self.active() {
            return false;
        }
        self.pack = Some(pack);
        true
    }

    /// The open pack, if any.
    #[must_use]
    pub fn pack(&self) -> Option<&dyn WebvgPackSession> {
        self.pack.as_deref()
    }

    /// Drops the pack session.
    pub fn close_pack(&mut self) {
        self.pack = None;
    }

    /// Records the code of the last streaming or decode error (spec 147 § 5.3); `None` clears it.
    pub const fn set_error(&mut self, code: Option<&'static str>) {
        self.error = code;
    }

    /// The status `render.get_webvg` reports.
    #[must_use]
    pub fn status(&self) -> WebvgStatus {
        let limits_ok = self.limits_ok();
        let stats = self.pack.as_ref().map(|pack| pack.arena_stats());
        let mut codes = Vec::new();
        if self.enabled {
            if !limits_ok {
                codes.push(WEBVG_CODE_LIMITS);
            }
            if let Some(pack) = &self.pack {
                codes.extend(pack.session_codes());
            }
            codes.extend(self.error);
        }
        codes.sort_unstable();
        codes.dedup();
        WebvgStatus {
            enabled: self.enabled,
            backend: self.backend,
            isolated: self.isolated,
            arena_bytes: stats.map_or(0, |s| s.capacity_bytes),
            resident_pages: stats.map_or(0, |s| s.resident_pages),
            limits_ok,
            codes,
        }
    }
}
