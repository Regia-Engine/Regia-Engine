// SPDX-License-Identifier: MPL-2.0
//! Native OS color-scheme feed abstraction for platforms where winit does not deliver
//! appearance changes directly (Linux XDG Desktop Portal `org.freedesktop.portal.Settings`).
//!
//! Windows and macOS report appearance through winit (`Window::theme`, `WindowEvent::ThemeChanged`);
//! Android reads `Configuration.uiMode` night bits through `platform::system_dark_appearance`.
//! On Linux, [`SystemThemeFeed::start_native`] connects to the XDG Desktop Portal Settings
//! interface over the session D-Bus, reads the initial `org.freedesktop.appearance` `color-scheme`
//! value, and subscribes to live `SettingChanged` signals.

/// Color-scheme preference reported by the XDG Desktop Portal Settings interface
/// (`org.freedesktop.appearance` / `color-scheme`).
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PortalColorScheme {
    /// `0`: the desktop environment expresses no preference.
    NoPreference,
    /// `1`: the user prefers a dark appearance.
    PreferDark,
    /// `2`: the user prefers a light appearance.
    PreferLight,
}

#[cfg(any(target_os = "linux", test))]
impl PortalColorScheme {
    /// Decodes the portal `uint32` value (`0` = no preference, `1` = dark, `2` = light).
    /// Unknown values return `None` and are ignored.
    pub(crate) fn from_portal_value(value: u32) -> Option<Self> {
        match value {
            0 => Some(Self::NoPreference),
            1 => Some(Self::PreferDark),
            2 => Some(Self::PreferLight),
            _ => None,
        }
    }

    /// Maps the portal preference to `SystemThemeChanged::dark` (`Some(true)` for dark,
    /// `Some(false)` for light, `None` for no preference).
    pub(crate) fn as_dark(self) -> Option<bool> {
        match self {
            Self::NoPreference => None,
            Self::PreferDark => Some(true),
            Self::PreferLight => Some(false),
        }
    }
}

/// Lifecycle state of a [`SystemThemeFeed`].
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SystemThemeFeedStatus {
    /// The backend is connected and delivering initial and live updates.
    Active,
    /// The platform expects a portal feed, but the portal or session bus is unavailable.
    Unavailable,
    /// This target does not use the background portal feed (winit or Android supplies appearance).
    Inactive,
}

/// Pluggable backend behind [`SystemThemeFeed`] (native Linux XDG Desktop Portal in production;
/// fake backends in tests).
#[cfg(any(target_os = "linux", test))]
pub(crate) trait SystemThemeBackend: Send {
    /// Color-scheme reading captured when the backend started, or `None` if unavailable or unset.
    fn initial(&self) -> Option<PortalColorScheme>;

    /// Drains all live scheme updates received since the previous poll, in arrival order.
    fn poll_changes(&mut self) -> Vec<PortalColorScheme>;

    /// Whether the backend is currently connected and able to deliver updates.
    fn is_available(&self) -> bool;
}

/// Drives native OS color-scheme discovery and live updates for the platform runner.
pub(crate) struct SystemThemeFeed {
    /// True when this feed owns the platform's OS scheme query (Linux native or a test backend),
    /// so the runner does not fall back to synchronous platform probes when the portal is absent.
    #[cfg(any(target_os = "linux", test))]
    handles_platform: bool,
    #[cfg(test)]
    status: SystemThemeFeedStatus,
    #[cfg(any(target_os = "linux", test))]
    current: Option<PortalColorScheme>,
    #[cfg(any(target_os = "linux", test))]
    backend: Option<Box<dyn SystemThemeBackend>>,
}

impl SystemThemeFeed {
    /// An inert feed for targets where winit or Android delivers OS appearance directly.
    #[cfg(any(not(target_os = "linux"), test))]
    pub(crate) fn inactive() -> Self {
        Self {
            #[cfg(any(target_os = "linux", test))]
            handles_platform: false,
            #[cfg(test)]
            status: SystemThemeFeedStatus::Inactive,
            #[cfg(any(target_os = "linux", test))]
            current: None,
            #[cfg(any(target_os = "linux", test))]
            backend: None,
        }
    }

    /// A feed for a platform whose native portal/bus is absent or unreachable. Emits nothing and
    /// does not retry synchronously on later frames.
    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn unavailable() -> Self {
        Self {
            handles_platform: true,
            #[cfg(test)]
            status: SystemThemeFeedStatus::Unavailable,
            current: None,
            backend: None,
        }
    }

    /// Builds a feed backed by `backend` (either the live Linux portal watcher or a test fake).
    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn from_backend(backend: Box<dyn SystemThemeBackend>) -> Self {
        let current = backend.initial();
        #[cfg(test)]
        let status = if backend.is_available() {
            SystemThemeFeedStatus::Active
        } else {
            SystemThemeFeedStatus::Unavailable
        };
        Self {
            handles_platform: true,
            #[cfg(test)]
            status,
            current,
            backend: Some(backend),
        }
    }

    /// Starts the native OS theme feed for the current target.
    ///
    /// On Linux this connects to the XDG Desktop Portal Settings interface and invokes `wake`
    /// whenever a live `SettingChanged` signal updates `org.freedesktop.appearance`
    /// `color-scheme`. If the session bus or portal is absent, it returns an unavailable feed
    /// without spawning background threads. On other targets it returns an inactive feed.
    #[cfg(has_window)]
    pub(crate) fn start_native(wake: std::sync::Arc<dyn Fn() + Send + Sync>) -> Self {
        #[cfg(target_os = "linux")]
        {
            match crate::platform::start_linux_theme_feed(wake) {
                Ok(backend) => Self::from_backend(Box::new(backend)),
                Err(reason) => {
                    tracing::debug!(
                        target: "regia_platform",
                        "Linux OS theme portal unavailable: {reason}"
                    );
                    Self::unavailable()
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = wake;
            Self::inactive()
        }
    }

    /// Whether this feed owns the platform's OS appearance query.
    pub(crate) fn handles_platform(&self) -> bool {
        #[cfg(any(target_os = "linux", test))]
        {
            self.handles_platform
        }
        #[cfg(not(any(target_os = "linux", test)))]
        {
            false
        }
    }

    /// Current status of the feed.
    #[cfg(test)]
    pub(crate) fn status(&self) -> SystemThemeFeedStatus {
        self.status
    }

    /// Most recent dark/light preference observed by the feed (`None` if absent or no preference).
    pub(crate) fn current_dark(&self) -> Option<bool> {
        #[cfg(any(target_os = "linux", test))]
        {
            self.current.and_then(PortalColorScheme::as_dark)
        }
        #[cfg(not(any(target_os = "linux", test)))]
        {
            None
        }
    }

    /// Drains any live scheme changes received since the previous poll, updating [`Self::current_dark`].
    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn drain_changes(&mut self) -> Vec<PortalColorScheme> {
        let Some(backend) = self.backend.as_mut() else {
            return Vec::new();
        };
        let mut changes = backend.poll_changes();
        if !backend.is_available() {
            // The watcher can queue a scheme after this poll returns empty and before it
            // marks itself down. Take that batch before the backend (and its receiver) is dropped.
            changes.extend(backend.poll_changes());
            #[cfg(test)]
            {
                self.status = SystemThemeFeedStatus::Unavailable;
            }
            self.backend = None;
        }
        if let Some(&last) = changes.last() {
            self.current = Some(last);
        }
        changes
    }

    /// Drains live scheme changes mapped to `Option<bool>` (`Some(true)` = dark, `Some(false)` =
    /// light, `None` = no preference).
    #[cfg(has_window)]
    pub(crate) fn drain_dark_changes(&mut self) -> Vec<Option<bool>> {
        #[cfg(any(target_os = "linux", test))]
        {
            self.drain_changes()
                .into_iter()
                .map(PortalColorScheme::as_dark)
                .collect()
        }
        #[cfg(not(any(target_os = "linux", test)))]
        {
            Vec::new()
        }
    }

    /// Stops any background watcher thread cleanly.
    #[cfg(has_window)]
    pub(crate) fn stop(&mut self) {
        #[cfg(any(target_os = "linux", test))]
        {
            self.backend = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    struct FakeBackend {
        initial: Option<PortalColorScheme>,
        queue: Arc<Mutex<Vec<PortalColorScheme>>>,
        available: Arc<std::sync::atomic::AtomicBool>,
    }

    impl FakeBackend {
        fn new(
            initial: Option<PortalColorScheme>,
            available: bool,
        ) -> (
            Self,
            Arc<Mutex<Vec<PortalColorScheme>>>,
            Arc<std::sync::atomic::AtomicBool>,
        ) {
            let queue = Arc::new(Mutex::new(Vec::new()));
            let avail = Arc::new(std::sync::atomic::AtomicBool::new(available));
            (
                Self {
                    initial,
                    queue: Arc::clone(&queue),
                    available: Arc::clone(&avail),
                },
                queue,
                avail,
            )
        }
    }

    impl SystemThemeBackend for FakeBackend {
        fn initial(&self) -> Option<PortalColorScheme> {
            self.initial
        }

        fn poll_changes(&mut self) -> Vec<PortalColorScheme> {
            let mut guard = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        }

        fn is_available(&self) -> bool {
            self.available.load(std::sync::atomic::Ordering::Acquire)
        }
    }

    #[test]
    fn kib_linux_theme_feed_portal_value_decoding_rejects_unknown_codes() {
        assert_eq!(
            PortalColorScheme::from_portal_value(0),
            Some(PortalColorScheme::NoPreference)
        );
        assert_eq!(
            PortalColorScheme::from_portal_value(1),
            Some(PortalColorScheme::PreferDark)
        );
        assert_eq!(
            PortalColorScheme::from_portal_value(2),
            Some(PortalColorScheme::PreferLight)
        );
        assert_eq!(PortalColorScheme::from_portal_value(3), None);
        assert_eq!(PortalColorScheme::from_portal_value(u32::MAX), None);

        assert_eq!(PortalColorScheme::NoPreference.as_dark(), None);
        assert_eq!(PortalColorScheme::PreferDark.as_dark(), Some(true));
        assert_eq!(PortalColorScheme::PreferLight.as_dark(), Some(false));
    }

    #[test]
    fn kib_linux_theme_feed_tracks_live_updates_and_disconnect() {
        let (backend, queue, available) = FakeBackend::new(Some(PortalColorScheme::PreferDark), true);
        let mut feed = SystemThemeFeed::from_backend(Box::new(backend));
        assert_eq!(feed.status(), SystemThemeFeedStatus::Active);
        assert_eq!(feed.current_dark(), Some(true));
        assert!(feed.drain_changes().is_empty());

        queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend([PortalColorScheme::PreferLight, PortalColorScheme::NoPreference]);
        assert_eq!(
            feed.drain_changes(),
            vec![PortalColorScheme::PreferLight, PortalColorScheme::NoPreference]
        );
        assert_eq!(feed.current_dark(), None);

        queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(PortalColorScheme::PreferLight);
        available.store(false, std::sync::atomic::Ordering::Release);
        assert_eq!(feed.drain_changes(), vec![PortalColorScheme::PreferLight]);
        assert_eq!(feed.current_dark(), Some(false));
        assert_eq!(feed.status(), SystemThemeFeedStatus::Unavailable);
        assert!(feed.drain_changes().is_empty());
    }

    #[test]
    fn kib_linux_theme_feed_absent_portal_stays_unavailable_and_inert() {
        let mut feed = SystemThemeFeed::unavailable();
        assert!(feed.handles_platform());
        assert_eq!(feed.status(), SystemThemeFeedStatus::Unavailable);
        assert_eq!(feed.current_dark(), None);
        assert!(feed.drain_changes().is_empty());

        let mut inactive = SystemThemeFeed::inactive();
        assert!(!inactive.handles_platform());
        assert_eq!(inactive.status(), SystemThemeFeedStatus::Inactive);
        assert_eq!(inactive.current_dark(), None);
        assert!(inactive.drain_changes().is_empty());
    }

    /// First poll is empty and the backend is already down. The scheme is queued for the
    /// second poll, which must run before the backend is dropped.
    struct LateSchemeBackend {
        queued: Mutex<Vec<PortalColorScheme>>,
        polls: std::sync::atomic::AtomicU32,
    }

    impl SystemThemeBackend for LateSchemeBackend {
        fn initial(&self) -> Option<PortalColorScheme> {
            None
        }

        fn poll_changes(&mut self) -> Vec<PortalColorScheme> {
            let n = self.polls.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            if n == 0 {
                return Vec::new();
            }
            let mut guard = self.queued.lock().unwrap_or_else(|err| err.into_inner());
            std::mem::take(&mut *guard)
        }

        fn is_available(&self) -> bool {
            false
        }
    }

    #[test]
    fn kib_linux_theme_feed_disconnect_keeps_scheme_queued_after_empty_poll() {
        let backend = LateSchemeBackend {
            queued: Mutex::new(vec![PortalColorScheme::PreferLight]),
            polls: std::sync::atomic::AtomicU32::new(0),
        };
        let mut feed = SystemThemeFeed::from_backend(Box::new(backend));
        assert_eq!(feed.drain_changes(), vec![PortalColorScheme::PreferLight]);
        assert_eq!(feed.current_dark(), Some(false));
        assert_eq!(feed.status(), SystemThemeFeedStatus::Unavailable);
        assert!(feed.drain_changes().is_empty());
    }
}
