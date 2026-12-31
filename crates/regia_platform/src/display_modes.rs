// SPDX-License-Identifier: MPL-2.0
//! Monitors, video modes and the fullscreen plan (ADR-10274): the data half, which a headless
//! build keeps. The window layer (`window_os`) fills [`Monitors`] from the OS and turns a
//! [`WindowMode`] into the winit fullscreen call through [`plan_fullscreen`].
//!
//! Three fullscreen kinds exist. Borderless ([`WindowMode::BorderlessFullscreen`], the default
//! fullscreen) covers a monitor at its desktop mode: the one [`Window::monitor`](crate::Window)
//! selects ([`MonitorSelector`], resolved by [`resolve_monitor`]), else the current one. Exclusive
//! ([`WindowMode::ExclusiveFullscreen`]) switches a monitor to a chosen [`VideoModeInfo`]
//! ([`choose_video_mode`] picks the closest one the monitor offers). Where exclusive is not
//! available (Wayland, which has no protocol for a client to change the output mode; Android,
//! whose window is always the whole screen) an exclusive request is applied as borderless and
//! the reason is recorded ([`WindowStatus::fullscreen_fallback`](crate::WindowStatus)).

use regia_app::prelude::*;
use regia_ecs::reflect::Reflect;
use regia_ecs::reflect::std_traits::ReflectDefault;

use crate::window::{WINDOW_MODE_FIXED, WindowMode};

/// Fallback code: exclusive fullscreen was asked for on Wayland, which offers clients no way to
/// change an output's mode (winit 0.30 ignores `Fullscreen::Exclusive` there); applied as borderless.
pub const EXCLUSIVE_UNAVAILABLE_WAYLAND: &str = "exclusive_unavailable_wayland";
/// Fallback code: exclusive fullscreen was asked for on a platform whose window is always the
/// whole screen (Android); the window stays fullscreen as it is.
pub const EXCLUSIVE_UNAVAILABLE_FIXED_WINDOW: &str = "exclusive_unavailable_fixed_window";
/// Fallback code: the OS reported no monitor. [`plan_fullscreen`] no longer produces it: with no
/// monitor listed every fullscreen request is refused with [`FULLSCREEN_NO_MONITOR`], because a
/// borderless window needs an output. Kept so a host that matches on it still builds.
pub const EXCLUSIVE_NO_MONITOR: &str = "exclusive_no_monitor";
/// Fallback code: the monitor reported no video modes; applied as borderless.
pub const EXCLUSIVE_NO_VIDEO_MODES: &str = "exclusive_no_video_modes";
/// Fallback code: the OS said it would refuse the chosen mode (Windows `CDS_TEST`: a session
/// without the display, such as a disconnected or remote session, or a mode the driver refuses);
/// applied as borderless instead of letting winit's asserting switch fail.
pub const EXCLUSIVE_MODE_REFUSED: &str = "exclusive_mode_refused";
/// Note code: the requested monitor is not in the list (unplugged, renamed); the window's
/// current monitor is used instead, else the primary, else the first listed.
pub const MONITOR_NOT_FOUND: &str = "monitor_not_found";
/// Refusal code: fullscreen was asked for while the OS listed no monitor. The window keeps its
/// mode (a fullscreen request without an output lets the compositor pick any monitor), and the
/// request is planned again when the mode or the monitor selection changes.
pub const FULLSCREEN_NO_MONITOR: &str = "fullscreen_no_monitor";

/// Which monitor a fullscreen window covers ([`Window::monitor`](crate::Window)). A selection
/// that matches no listed monitor falls back to the window's current monitor, then the primary,
/// then the first listed, with [`MONITOR_NOT_FOUND`] ([`resolve_monitor`]).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Reflect)]
#[reflect(Default)]
pub enum MonitorSelector {
    /// The monitor the window is on (before it opens: the primary, else the first listed).
    #[default]
    Current,
    /// The OS's primary monitor. Wayland names no primary output, so there it is the current
    /// monitor (`monitor_not_found` is noted).
    Primary,
    /// The first monitor with this OS name, as [`MonitorInfo::name`] and `display.list_monitors`
    /// report it (`DP-1` on Wayland and X11, `\\.\DISPLAY1` on Windows).
    ByName(String),
    /// An index into [`Monitors::monitors`], in the OS's order. Indices can change when a monitor
    /// is plugged in or out; a name is stable across that.
    ByIndex(u32),
}

impl MonitorSelector {
    /// The selector's kind as a protocol name: `current`, `primary`, `name` or `index`.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Current => "current",
            Self::Primary => "primary",
            Self::ByName(_) => "name",
            Self::ByIndex(_) => "index",
        }
    }
}

/// The index in `monitors` a fullscreen window covers for `selector` (`None` is
/// [`MonitorSelector::Current`]), and [`MONITOR_NOT_FOUND`] when the selection matched no monitor
/// and the fallback was used. `current` is the index of the window's monitor, when known. The
/// fallback is the current monitor, then the primary, then the first listed. `None` only when
/// `monitors` is empty.
#[must_use]
pub fn resolve_monitor(
    selector: Option<&MonitorSelector>,
    monitors: &[MonitorInfo],
    current: Option<usize>,
) -> Option<(usize, Option<&'static str>)> {
    if monitors.is_empty() {
        return None;
    }
    let primary = monitors.iter().position(|m| m.primary);
    let fallback = current.filter(|&i| i < monitors.len()).or(primary).unwrap_or(0);
    let found = match selector.unwrap_or(&MonitorSelector::Current) {
        MonitorSelector::Current => return Some((fallback, None)),
        MonitorSelector::Primary => primary,
        MonitorSelector::ByName(name) => monitors.iter().position(|m| m.name.as_deref() == Some(name)),
        MonitorSelector::ByIndex(index) => usize::try_from(*index).ok().filter(|&i| i < monitors.len()),
    };
    Some(found.map_or((fallback, Some(MONITOR_NOT_FOUND)), |index| (index, None)))
}

/// One video mode a monitor offers, as the OS reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct VideoModeInfo {
    /// Resolution in physical pixels.
    pub size: (u32, u32),
    /// Refresh rate in millihertz (59 940 is 59.94 Hz).
    pub refresh_millihertz: u32,
    /// Color depth in bits per pixel.
    pub bit_depth: u16,
}

/// One monitor, as the OS reports it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MonitorInfo {
    /// The OS name (`DP-1`, `\\.\DISPLAY1`, a product name); `None` when the OS gives none.
    pub name: Option<String>,
    /// The desktop resolution in physical pixels.
    pub physical_size: (u32, u32),
    /// Top-left corner on the virtual desktop, in physical pixels.
    pub position: (i32, i32),
    /// Scale factor (physical pixels per logical pixel).
    pub scale_factor: f64,
    /// The desktop refresh rate in millihertz, when the OS reports it.
    pub refresh_millihertz: Option<u32>,
    /// The OS's primary monitor.
    pub primary: bool,
    /// The monitor the primary window is on.
    pub current: bool,
    /// Every video mode the monitor offers, in the OS's order. Wayland reports the modes the
    /// compositor lists (exclusive cannot use them there); Android reports one.
    pub video_modes: Vec<VideoModeInfo>,
}

/// The monitors the OS reports and whether exclusive fullscreen is offered (ADR-10274). The
/// window layer refreshes it when the primary window first appears, after every fullscreen
/// change it applies, and on [`Self::request_refresh`] (the `display.list_monitors` agent method
/// asks for one); winit 0.30 sends no monitor hot-plug event. A build without the window feature
/// leaves it empty.
#[derive(Resource, Debug, Clone, Default, PartialEq)]
pub struct Monitors {
    /// The monitors, in the OS's order; the index is what [`VideoModeRequest::monitor`] names.
    pub monitors: Vec<MonitorInfo>,
    /// Why exclusive fullscreen is not offered on this display connection:
    /// [`EXCLUSIVE_UNAVAILABLE_WAYLAND`] or [`EXCLUSIVE_UNAVAILABLE_FIXED_WINDOW`]; `None` where
    /// it is (Windows, X11 including Xwayland, macOS).
    pub exclusive_unavailable: Option<&'static str>,
    /// Refreshes done so far.
    pub refreshes: u64,
    /// A refresh is wanted on the next `PostUpdate`.
    pub refresh_requested: bool,
}

impl Monitors {
    /// Asks the window layer to enumerate the monitors again on the next `PostUpdate`.
    pub fn request_refresh(&mut self) {
        self.refresh_requested = true;
    }

    /// The index of the monitor the primary window is on.
    #[must_use]
    pub fn current(&self) -> Option<usize> {
        self.monitors.iter().position(|m| m.current)
    }

    /// The refresh rate of the monitor the primary window is on, in hertz, when the OS reports it
    /// (ADR-10907, partner request R40): what a game reads to fit its frame cap to the panel (45 fps on a
    /// 90 Hz panel) without reaching for the OS window. `None` before the window opens, in a build
    /// without the window feature, or when the OS gives no rate. The list follows the window
    /// layer's refreshes ([`Monitors`]); [`Self::request_refresh`] after the window moved to
    /// another monitor.
    #[must_use]
    pub fn current_refresh_hz(&self) -> Option<f32> {
        let mhz = self.monitors.get(self.current()?)?.refresh_millihertz?;
        (mhz > 0).then(|| mhz as f32 / 1000.0)
    }

    /// The refresh period of the monitor the primary window is on, from its current mode
    /// (ADR-14604): the time between two scanouts, which a frame pacer schedules against. Computed
    /// from the reported millihertz rate in nanoseconds (rounded), so a 59.94 Hz mode gives
    /// 16 683 350 ns rather than a rounded 60 Hz period. `None` when [`Self::current_refresh_hz`] is.
    /// The renderer's present timing (`regia_render::present_timing`) prefers the display driver's
    /// own period when it reports one.
    #[must_use]
    pub fn current_refresh_period(&self) -> Option<std::time::Duration> {
        let mhz = self.monitors.get(self.current()?)?.refresh_millihertz?;
        refresh_period_from_millihertz(mhz)
    }

    /// The index of the first monitor named `name`.
    #[must_use]
    pub fn find(&self, name: &str) -> Option<usize> {
        self.monitors.iter().position(|m| m.name.as_deref() == Some(name))
    }
}

/// What an exclusive fullscreen request asks for (ADR-10274). Every field is optional: the
/// closest mode the monitor offers is chosen by [`choose_video_mode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Reflect)]
#[reflect(Default)]
pub struct VideoModeRequest {
    /// Resolution in physical pixels; `None` is the monitor's largest mode.
    pub size: Option<(u32, u32)>,
    /// Refresh rate in millihertz; `None` is the highest the chosen size offers.
    pub refresh_millihertz: Option<u32>,
    /// Index into [`Monitors::monitors`]; `None` is the monitor the window is on.
    pub monitor: Option<u32>,
}

/// The index of the mode in `modes` closest to `size` and `refresh_millihertz` (ADR-10274), or
/// `None` when `modes` is empty.
///
/// The order of preference: the smallest size distance (the sum of the per-axis differences),
/// then the closest aspect ratio, then the closest refresh rate (the highest when none is asked
/// for), then the deeper color, then the earlier mode. A `size` of `None` targets the largest mode
/// (by area, the native resolution on a flat panel).
#[must_use]
pub fn choose_video_mode(
    modes: &[VideoModeInfo],
    size: Option<(u32, u32)>,
    refresh_millihertz: Option<u32>,
) -> Option<usize> {
    let (tw, th) = match size {
        Some(size) => size,
        None => {
            modes
                .iter()
                .max_by_key(|m| u64::from(m.size.0) * u64::from(m.size.1))?
                .size
        }
    };
    modes
        .iter()
        .enumerate()
        .min_by_key(|(index, m)| {
            let (w, h) = m.size;
            let size_distance = u64::from(w.abs_diff(tw)) + u64::from(h.abs_diff(th));
            // Cross-multiplied aspect difference: zero for the same shape at any size.
            let aspect = (u64::from(w) * u64::from(th)).abs_diff(u64::from(h) * u64::from(tw));
            let refresh = match refresh_millihertz {
                Some(r) => m.refresh_millihertz.abs_diff(r),
                None => u32::MAX - m.refresh_millihertz,
            };
            (
                size_distance,
                aspect,
                refresh,
                std::cmp::Reverse(m.bit_depth),
                *index,
            )
        })
        .map(|(index, _)| index)
}

/// [`choose_video_mode`] with every mode compared in the orientation of the monitor's desktop
/// (`desktop`, [`MonitorInfo::physical_size`]; ADR-10274): on a landscape desktop a portrait mode
/// is compared turned, and the other way round. A rotated panel lists its native mode in panel
/// orientation (the Steam Deck under Xwayland: desktop 1280x800, native mode 800x1280, emulated
/// modes landscape). A square or unknown desktop turns nothing. The index is into `modes`.
#[must_use]
pub fn choose_video_mode_on(
    modes: &[VideoModeInfo],
    desktop: (u32, u32),
    size: Option<(u32, u32)>,
    refresh_millihertz: Option<u32>,
) -> Option<usize> {
    let turn = |m: &VideoModeInfo| VideoModeInfo {
        size: turned_to_desktop(m.size, desktop),
        ..*m
    };
    let oriented: Vec<VideoModeInfo> = modes.iter().map(turn).collect();
    choose_video_mode(&oriented, size, refresh_millihertz)
}

/// `size` in the orientation of `desktop`: turned when one is landscape and the other portrait. A
/// square or unknown desktop turns nothing.
pub(crate) fn turned_to_desktop(size: (u32, u32), desktop: (u32, u32)) -> (u32, u32) {
    use std::cmp::Ordering::{Greater, Less};
    match (size.0.cmp(&size.1), desktop.0.cmp(&desktop.1)) {
        (Greater, Less) | (Less, Greater) => (size.1, size.0),
        _ => size,
    }
}

/// What the window layer asks the OS for (ADR-10274).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FullscreenPlan {
    /// A normal window.
    Windowed,
    /// Borderless fullscreen on `monitor` at its desktop mode. `fallback` says why an exclusive
    /// request was applied this way (an `EXCLUSIVE_*` code) or that the selected monitor was not
    /// found ([`MONITOR_NOT_FOUND`]); `None` when borderless was asked for and planned as asked.
    Borderless {
        /// Index into the monitor list.
        monitor: usize,
        /// Why exclusive became borderless, or [`MONITOR_NOT_FOUND`].
        fallback: Option<&'static str>,
    },
    /// Exclusive fullscreen on `monitor` in its video mode `mode`.
    Exclusive {
        /// Index into the monitor list.
        monitor: usize,
        /// Index into that monitor's video modes.
        mode: usize,
        /// The chosen mode.
        chosen: VideoModeInfo,
        /// [`MONITOR_NOT_FOUND`] when the requested monitor was missing and the current one is used.
        note: Option<&'static str>,
    },
}

/// Plans a mode request (ADR-10274): `selector` is [`Window::monitor`](crate::Window), `fixed`
/// a platform whose window is always the whole screen, `exclusive_unavailable` why the display
/// connection has no exclusive mode ([`Monitors::exclusive_unavailable`]), `monitors` the monitor
/// list and `current` the index of the window's monitor.
///
/// Every fullscreen plan names a monitor in `monitors`, so the window layer always passes the OS
/// an output: a borderless request without one lets a Wayland compositor pick any monitor. The
/// monitor is [`VideoModeRequest::monitor`] for an exclusive request that names one, else
/// `selector` ([`resolve_monitor`]). The error is a refusal code: [`WINDOW_MODE_FIXED`], or
/// [`FULLSCREEN_NO_MONITOR`] when the list is empty. An exclusive request that cannot be met falls
/// back to borderless on the same monitor with its code.
pub fn plan_fullscreen(
    mode: WindowMode,
    selector: Option<&MonitorSelector>,
    fixed: bool,
    exclusive_unavailable: Option<&'static str>,
    monitors: &[MonitorInfo],
    current: Option<usize>,
) -> Result<FullscreenPlan, &'static str> {
    let request = match mode {
        WindowMode::Windowed if fixed => return Err(WINDOW_MODE_FIXED),
        WindowMode::Windowed => return Ok(FullscreenPlan::Windowed),
        WindowMode::BorderlessFullscreen => None,
        WindowMode::ExclusiveFullscreen(request) => Some(request),
    };
    let by_index = request.and_then(|r| r.monitor).map(MonitorSelector::ByIndex);
    let selector = by_index.as_ref().or(selector);
    let Some((monitor, note)) = resolve_monitor(selector, monitors, current) else {
        return Err(FULLSCREEN_NO_MONITOR);
    };
    let borderless = |code| {
        Ok(FullscreenPlan::Borderless {
            monitor,
            fallback: Some(code),
        })
    };
    let Some(request) = request else {
        return Ok(FullscreenPlan::Borderless {
            monitor,
            fallback: note,
        });
    };
    if fixed {
        return borderless(EXCLUSIVE_UNAVAILABLE_FIXED_WINDOW);
    }
    if let Some(code) = exclusive_unavailable {
        return borderless(code);
    }
    let modes = &monitors[monitor].video_modes;
    let desktop = monitors[monitor].physical_size;
    let Some(index) = choose_video_mode_on(modes, desktop, request.size, request.refresh_millihertz) else {
        return borderless(EXCLUSIVE_NO_VIDEO_MODES);
    };
    Ok(FullscreenPlan::Exclusive {
        monitor,
        mode: index,
        chosen: modes[index],
        note,
    })
}

/// Whether an exclusive window gives the display back while it is not focused (ADR-10274):
/// `true` on Windows, where winit switches the display mode itself and does not restore the
/// desktop mode on focus loss, so the window layer leaves fullscreen and minimizes on focus loss
/// and enters it again on focus gain. Other platforms keep the window as it is (X11 under
/// gamescope on the Steam Deck moves focus for its own overlays, macOS keeps the captured display
/// in its own space).
#[must_use]
pub fn exclusive_yields_on_focus_loss(windows: bool) -> bool {
    windows
}

/// The period of a refresh rate given in millihertz, rounded to the nanosecond (ADR-14604).
/// `None` for a zero rate, which winit reports when the OS gives none.
#[must_use]
pub fn refresh_period_from_millihertz(millihertz: u32) -> Option<std::time::Duration> {
    if millihertz == 0 {
        return None;
    }
    // One period is 1e12 / mHz nanoseconds; half the divisor rounds to nearest in integer math.
    let mhz = u64::from(millihertz);
    Some(std::time::Duration::from_nanos(
        (1_000_000_000_000 + mhz / 2) / mhz,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode(w: u32, h: u32, hz: u32) -> VideoModeInfo {
        VideoModeInfo {
            size: (w, h),
            refresh_millihertz: hz,
            bit_depth: 32,
        }
    }

    fn monitor(name: &str, modes: Vec<VideoModeInfo>) -> MonitorInfo {
        MonitorInfo {
            name: Some(name.into()),
            physical_size: modes.first().map_or((0, 0), |m| m.size),
            scale_factor: 1.0,
            video_modes: modes,
            ..MonitorInfo::default()
        }
    }

    /// Pure acceptance test (KI-GP-039): the closest mode wins on size first, then
    /// shape, then refresh, then color depth, and the order of the list never changes the pick.
    #[test]
    fn display_mode_choice_picks_closest_mode() {
        let modes = [
            mode(1280, 720, 60_000),
            mode(1920, 1080, 60_000),
            mode(1920, 1080, 143_981),
            mode(1920, 1080, 120_000),
            mode(2560, 1440, 59_951),
            mode(1600, 1200, 60_000),
            mode(1680, 1050, 60_000),
        ];
        // Exact size, asked refresh: the exact mode.
        assert_eq!(
            choose_video_mode(&modes, Some((1920, 1080)), Some(120_000)),
            Some(3)
        );
        // Exact size, refresh between offered ones: the nearer refresh (143.98 is closer to 144).
        assert_eq!(
            choose_video_mode(&modes, Some((1920, 1080)), Some(144_000)),
            Some(2)
        );
        // Exact size, no refresh: the highest refresh at that size.
        assert_eq!(choose_video_mode(&modes, Some((1920, 1080)), None), Some(2));
        // A size nobody offers: the nearest by per-axis distance (1920x1080 is 20 + 20 = 40 away
        // from 1900x1060; 1680x1050 is 220 + 10 away), then the asked refresh.
        assert_eq!(
            choose_video_mode(&modes, Some((1900, 1060)), Some(60_000)),
            Some(1)
        );
        // Equal size distance: the closer aspect ratio wins. Target 1920x1200 (16:10): 1920x1280
        // and 2000x1200 are both 80 away; the cross products |w*1200 - h*1920| are 153 600 and
        // 96 000, so 2000x1200 wins although it is listed second.
        let shaped = [mode(1920, 1280, 60_000), mode(2000, 1200, 60_000)];
        assert_eq!(choose_video_mode(&shaped, Some((1920, 1200)), None), Some(1));
        // A full tie on size and shape (1600x960 and 1440x1080 are both 140 away from
        // 1520x1020, cross products both 172 800) falls to refresh, depth, then the earlier mode.
        let tie = [mode(1600, 960, 60_000), mode(1440, 1080, 60_000)];
        assert_eq!(choose_video_mode(&tie, Some((1520, 1020)), Some(60_000)), Some(0));
        // No size: the largest mode (the native resolution), highest refresh.
        assert_eq!(choose_video_mode(&modes, None, None), Some(4));
        // Deeper color breaks a full tie.
        let depth = [
            VideoModeInfo {
                bit_depth: 24,
                ..mode(1920, 1080, 60_000)
            },
            mode(1920, 1080, 60_000),
        ];
        assert_eq!(
            choose_video_mode(&depth, Some((1920, 1080)), Some(60_000)),
            Some(1)
        );
        // The pick does not depend on the list order.
        let mut reversed = modes;
        reversed.reverse();
        let picked = choose_video_mode(&reversed, Some((1920, 1080)), Some(144_000)).map(|i| reversed[i]);
        assert_eq!(picked, Some(modes[2]));
        // Nothing offered: nothing chosen.
        assert_eq!(choose_video_mode(&[], Some((1920, 1080)), None), None);
        assert_eq!(choose_video_mode(&[], None, None), None);
    }

    /// Found on the Steam Deck (X11 through Xwayland): the panel is 800x1280 shown landscape. The
    /// desktop reads 1280x800, the native mode reads 800x1280 (panel orientation) and the ten
    /// emulated modes read landscape. A 1280x720 request picked 800x600 when modes were compared as
    /// listed; on the desktop's orientation the native mode (1280x800) is the closest.
    #[test]
    fn mode_choice_compares_modes_in_the_desktop_orientation() {
        let deck = [
            mode(800, 1280, 89_869),
            mode(800, 600, 89_850),
            mode(640, 480, 89_730),
            mode(320, 240, 87_890),
            mode(800, 500, 89_804),
            mode(768, 480, 89_616),
            mode(720, 480, 89_446),
            mode(640, 400, 89_599),
            mode(320, 200, 87_209),
            mode(720, 400, 89_865),
            mode(640, 350, 89_045),
        ];
        let desktop = (1280, 800);
        assert_eq!(
            choose_video_mode_on(&deck, desktop, Some((1280, 720)), None),
            Some(0)
        );
        assert_eq!(
            choose_video_mode_on(&deck, desktop, Some((1280, 800)), None),
            Some(0)
        );
        assert_eq!(choose_video_mode_on(&deck, desktop, None, None), Some(0));
        // A landscape request the emulated modes match still picks them.
        assert_eq!(
            choose_video_mode_on(&deck, desktop, Some((800, 500)), None),
            Some(4)
        );
        assert_eq!(
            choose_video_mode_on(&deck, desktop, Some((640, 480)), None),
            Some(2)
        );
        // Without the desktop orientation (the plain pick) the listed shapes are compared.
        assert_eq!(choose_video_mode(&deck, Some((1280, 720)), None), Some(1));
        // A portrait desktop turns landscape modes; a square or unknown desktop turns nothing.
        let portrait = [mode(1920, 1080, 60_000), mode(800, 600, 60_000)];
        assert_eq!(
            choose_video_mode_on(&portrait, (1080, 1920), Some((1080, 1920)), None),
            Some(0)
        );
        assert_eq!(
            choose_video_mode_on(&portrait, (0, 0), Some((1080, 1920)), None),
            Some(1)
        );
        // Planning uses the monitor's desktop orientation.
        let monitors = [MonitorInfo {
            physical_size: desktop,
            video_modes: deck.to_vec(),
            ..monitor("eDP-1", vec![])
        }];
        let request = WindowMode::ExclusiveFullscreen(VideoModeRequest {
            size: Some((1280, 720)),
            ..VideoModeRequest::default()
        });
        assert!(matches!(
            plan_fullscreen(request, None, false, None, &monitors, Some(0)),
            Ok(FullscreenPlan::Exclusive { mode: 0, .. })
        ));
    }

    #[test]
    fn exclusive_is_planned_on_the_requested_or_current_monitor() {
        let monitors = [
            monitor("DP-1", vec![mode(1920, 1080, 60_000), mode(1920, 1080, 144_000)]),
            monitor("HDMI-1", vec![mode(3840, 2160, 60_000), mode(1920, 1080, 60_000)]),
        ];
        let request = |size, monitor| {
            WindowMode::ExclusiveFullscreen(VideoModeRequest {
                size,
                refresh_millihertz: None,
                monitor,
            })
        };
        // No monitor named: the current one.
        assert_eq!(
            plan_fullscreen(
                request(Some((1920, 1080)), None),
                None,
                false,
                None,
                &monitors,
                Some(1)
            ),
            Ok(FullscreenPlan::Exclusive {
                monitor: 1,
                mode: 1,
                chosen: mode(1920, 1080, 60_000),
                note: None,
            })
        );
        // A named monitor.
        assert_eq!(
            plan_fullscreen(request(None, Some(0)), None, false, None, &monitors, Some(1)),
            Ok(FullscreenPlan::Exclusive {
                monitor: 0,
                mode: 1,
                chosen: mode(1920, 1080, 144_000),
                note: None,
            })
        );
        // A monitor that is gone: the current one, with the note.
        assert_eq!(
            plan_fullscreen(request(None, Some(7)), None, false, None, &monitors, Some(1)),
            Ok(FullscreenPlan::Exclusive {
                monitor: 1,
                mode: 0,
                chosen: mode(3840, 2160, 60_000),
                note: Some(MONITOR_NOT_FOUND),
            })
        );
        // No current monitor known: the primary, else the first.
        let mut with_primary = monitors.clone();
        with_primary[1].primary = true;
        assert!(matches!(
            plan_fullscreen(request(None, None), None, false, None, &with_primary, None),
            Ok(FullscreenPlan::Exclusive { monitor: 1, .. })
        ));
        assert!(matches!(
            plan_fullscreen(request(None, None), None, false, None, &monitors, None),
            Ok(FullscreenPlan::Exclusive { monitor: 0, .. })
        ));
    }

    #[test]
    fn exclusive_falls_back_to_borderless_with_a_reason() {
        let exclusive = WindowMode::ExclusiveFullscreen(VideoModeRequest::default());
        let monitors = [monitor("eDP-1", vec![mode(2560, 1600, 165_000)])];
        // Wayland: no exclusive mode for clients.
        assert_eq!(
            plan_fullscreen(
                exclusive,
                None,
                false,
                Some(EXCLUSIVE_UNAVAILABLE_WAYLAND),
                &monitors,
                Some(0)
            ),
            Ok(FullscreenPlan::Borderless {
                monitor: 0,
                fallback: Some(EXCLUSIVE_UNAVAILABLE_WAYLAND)
            })
        );
        // Android: the window is the screen already.
        assert_eq!(
            plan_fullscreen(exclusive, None, true, None, &monitors, Some(0)),
            Ok(FullscreenPlan::Borderless {
                monitor: 0,
                fallback: Some(EXCLUSIVE_UNAVAILABLE_FIXED_WINDOW)
            })
        );
        // No monitor: refused, since a borderless window needs an output; a monitor without
        // modes: borderless on it.
        assert_eq!(
            plan_fullscreen(exclusive, None, false, None, &[], None),
            Err(FULLSCREEN_NO_MONITOR)
        );
        assert_eq!(
            plan_fullscreen(exclusive, None, false, None, &[monitor("X", vec![])], Some(0)),
            Ok(FullscreenPlan::Borderless {
                monitor: 0,
                fallback: Some(EXCLUSIVE_NO_VIDEO_MODES)
            })
        );
        // Windowed and borderless plan as before; windowed is refused where the window is fixed.
        assert_eq!(
            plan_fullscreen(WindowMode::Windowed, None, true, None, &monitors, Some(0)),
            Err(WINDOW_MODE_FIXED)
        );
        assert_eq!(
            plan_fullscreen(WindowMode::Windowed, None, false, None, &monitors, Some(0)),
            Ok(FullscreenPlan::Windowed)
        );
        assert_eq!(
            plan_fullscreen(
                WindowMode::BorderlessFullscreen,
                None,
                true,
                None,
                &monitors,
                Some(0)
            ),
            Ok(FullscreenPlan::Borderless {
                monitor: 0,
                fallback: None
            })
        );
    }

    /// ADR-10907 (partner request R40): the refresh rate of the primary window's monitor, in hertz.
    #[test]
    fn the_current_monitors_refresh_rate_is_read_in_hertz() {
        let mut list = Monitors {
            monitors: vec![monitor("DP-1", vec![]), monitor("eDP-1", vec![])],
            ..Monitors::default()
        };
        assert_eq!(list.current_refresh_hz(), None, "no current monitor yet");
        list.monitors[0].refresh_millihertz = Some(144_000);
        list.monitors[1].current = true;
        assert_eq!(list.current_refresh_hz(), None, "the OS gave no rate for it");
        list.monitors[1].refresh_millihertz = Some(90_000);
        assert_eq!(
            list.current_refresh_hz(),
            Some(90.0),
            "the OLED Deck's desktop panel"
        );
        list.monitors[1].refresh_millihertz = Some(0);
        assert_eq!(list.current_refresh_hz(), None, "zero is no rate");
    }

    /// ADR-14604: the refresh period of the primary window's monitor, from its current mode.
    #[test]
    fn the_current_monitors_refresh_period_comes_from_its_mode() {
        use std::time::Duration;
        let mut list = Monitors {
            monitors: vec![monitor("DP-1", vec![]), monitor("eDP-1", vec![])],
            ..Monitors::default()
        };
        assert_eq!(list.current_refresh_period(), None, "no current monitor yet");
        list.monitors[0].refresh_millihertz = Some(144_000);
        list.monitors[1].current = true;
        assert_eq!(list.current_refresh_period(), None, "the OS gave no rate for it");
        list.monitors[1].refresh_millihertz = Some(59_940);
        assert_eq!(
            list.current_refresh_period(),
            Some(Duration::from_nanos(16_683_350)),
            "an NTSC-rate mode keeps its fractional period"
        );
        list.monitors[1].refresh_millihertz = Some(90_000);
        assert_eq!(
            list.current_refresh_period(),
            Some(Duration::from_nanos(11_111_111))
        );
        list.monitors[1].refresh_millihertz = Some(0);
        assert_eq!(list.current_refresh_period(), None, "zero is no rate");
        assert_eq!(
            refresh_period_from_millihertz(60_000),
            Some(Duration::from_nanos(16_666_667)),
            "rounded to the nearest nanosecond"
        );
    }

    #[test]
    fn monitors_are_found_by_name_and_current_flag() {
        let mut list = Monitors {
            monitors: vec![monitor("DP-1", vec![]), monitor("HDMI-1", vec![])],
            ..Monitors::default()
        };
        assert_eq!(list.find("HDMI-1"), Some(1));
        assert_eq!(list.find("DP-3"), None);
        assert_eq!(list.current(), None);
        list.monitors[1].current = true;
        assert_eq!(list.current(), Some(1));
        assert!(!list.refresh_requested);
        list.request_refresh();
        assert!(list.refresh_requested);
    }

    #[test]
    fn fallback_codes_are_protocol_safe() {
        for code in [
            EXCLUSIVE_UNAVAILABLE_WAYLAND,
            EXCLUSIVE_UNAVAILABLE_FIXED_WINDOW,
            EXCLUSIVE_NO_MONITOR,
            EXCLUSIVE_NO_VIDEO_MODES,
            EXCLUSIVE_MODE_REFUSED,
            MONITOR_NOT_FOUND,
            FULLSCREEN_NO_MONITOR,
        ] {
            assert!(
                code.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
                "{code}"
            );
        }
    }

    /// Borderless fullscreen with `MonitorSelector::ByName("B")` resolves to monitor B, and every
    /// fullscreen plan names a monitor, so the window layer never sends a fullscreen request
    /// without an output.
    #[test]
    fn borderless_on_a_named_monitor_resolves_to_it() {
        let monitors = [
            monitor("A", vec![mode(1920, 1080, 60_000)]),
            monitor("B", vec![mode(2560, 1440, 144_000)]),
        ];
        let by_name = MonitorSelector::ByName("B".into());
        assert_eq!(
            plan_fullscreen(
                WindowMode::BorderlessFullscreen,
                Some(&by_name),
                false,
                None,
                &monitors,
                Some(0)
            ),
            Ok(FullscreenPlan::Borderless {
                monitor: 1,
                fallback: None
            })
        );
        assert_eq!(
            resolve_monitor(Some(&by_name), &monitors, Some(0)),
            Some((1, None))
        );
        // By index, primary and current.
        let mut with_primary = monitors.clone();
        with_primary[1].primary = true;
        assert_eq!(
            resolve_monitor(Some(&MonitorSelector::ByIndex(0)), &with_primary, Some(1)),
            Some((0, None))
        );
        assert_eq!(
            resolve_monitor(Some(&MonitorSelector::Primary), &with_primary, Some(0)),
            Some((1, None))
        );
        assert_eq!(
            resolve_monitor(Some(&MonitorSelector::Current), &with_primary, Some(0)),
            Some((0, None))
        );
        assert_eq!(resolve_monitor(None, &with_primary, None), Some((1, None)));
        // A selector that matches nothing: the current monitor, then the primary, then the first,
        // with the note.
        let gone = MonitorSelector::ByName("C".into());
        assert_eq!(
            resolve_monitor(Some(&gone), &monitors, Some(1)),
            Some((1, Some(MONITOR_NOT_FOUND)))
        );
        assert_eq!(
            resolve_monitor(Some(&MonitorSelector::ByIndex(9)), &with_primary, None),
            Some((1, Some(MONITOR_NOT_FOUND)))
        );
        assert_eq!(
            resolve_monitor(Some(&MonitorSelector::Primary), &monitors, None),
            Some((0, Some(MONITOR_NOT_FOUND)))
        );
        assert_eq!(resolve_monitor(None, &[], None), None);

        // Every plan path that goes fullscreen carries a monitor index into the list it was given;
        // with no monitor listed, fullscreen is refused rather than sent without an output.
        let exclusive = |monitor| {
            WindowMode::ExclusiveFullscreen(VideoModeRequest {
                size: None,
                refresh_millihertz: None,
                monitor,
            })
        };
        let selectors = [
            None,
            Some(MonitorSelector::Current),
            Some(MonitorSelector::Primary),
            Some(by_name.clone()),
            Some(gone.clone()),
            Some(MonitorSelector::ByIndex(7)),
        ];
        let lists: [&[MonitorInfo]; 3] = [&monitors, &with_primary, &[monitor("X", vec![])]];
        for mode in [
            WindowMode::BorderlessFullscreen,
            exclusive(None),
            exclusive(Some(1)),
            exclusive(Some(5)),
        ] {
            for selector in &selectors {
                for fixed in [false, true] {
                    for unavailable in [None, Some(EXCLUSIVE_UNAVAILABLE_WAYLAND)] {
                        for list in lists {
                            for current in [None, Some(0), Some(1)] {
                                let plan = plan_fullscreen(
                                    mode,
                                    selector.as_ref(),
                                    fixed,
                                    unavailable,
                                    list,
                                    current,
                                );
                                let monitor = match plan {
                                    Ok(FullscreenPlan::Borderless { monitor, .. })
                                    | Ok(FullscreenPlan::Exclusive { monitor, .. }) => monitor,
                                    other => panic!("{mode:?} {selector:?}: {other:?}"),
                                };
                                assert!(monitor < list.len(), "{mode:?} {selector:?} {monitor}");
                            }
                        }
                    }
                }
            }
            assert_eq!(
                plan_fullscreen(mode, None, false, None, &[], None),
                Err(FULLSCREEN_NO_MONITOR)
            );
        }
        // A Wayland exclusive request falls back to borderless on the selected monitor.
        assert_eq!(
            plan_fullscreen(
                exclusive(None),
                Some(&by_name),
                false,
                Some(EXCLUSIVE_UNAVAILABLE_WAYLAND),
                &monitors,
                Some(0)
            ),
            Ok(FullscreenPlan::Borderless {
                monitor: 1,
                fallback: Some(EXCLUSIVE_UNAVAILABLE_WAYLAND)
            })
        );
    }

    #[test]
    fn only_windows_yields_the_display_on_focus_loss() {
        assert!(exclusive_yields_on_focus_loss(true));
        assert!(!exclusive_yields_on_focus_loss(false));
    }
}
