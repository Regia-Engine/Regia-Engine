// SPDX-License-Identifier: MPL-2.0
//! The size a fullscreen switch will give, before it is made (ADR-20134): [`FullscreenOutputs`]
//! answers it per monitor, so a game sizes its render targets once, at the final output size.
//!
//! A borderless window covers its monitor at the desktop mode. On Windows, X11 and macOS that is
//! the monitor's rectangle in physical pixels, whatever the scale factor: a 3840x2160 desktop at
//! 150 percent gives a 3840x2160 window. On Wayland the compositor configures a logical size and a
//! preferred scale, and the window is their product, rounded ([`wayland_fullscreen_extent`]). An
//! exclusive window gets the video mode [`plan_fullscreen`] picks, in the desktop's orientation.

use regia_app::prelude::*;

#[cfg(any(has_window, test, doc))]
use crate::display_modes::MonitorInfo;
use crate::display_modes::{
    EXCLUSIVE_UNAVAILABLE_FIXED_WINDOW, FullscreenPlan, MonitorSelector, Monitors, VideoModeInfo,
    plan_fullscreen, turned_to_desktop,
};
use crate::window::{MonitorExtent, WindowMode};

/// Refusal code of [`FullscreenOutputs::next_size`]: a windowed mode has no fullscreen size.
pub const OUTPUT_SIZE_WINDOWED: &str = "output_size_windowed";
/// Refusal code of [`FullscreenOutputs::next_size`]: the OS reports the monitor without a size (a
/// Wayland output with no current mode).
pub const OUTPUT_SIZE_UNKNOWN: &str = "output_size_unknown";

/// The size a fullscreen or exclusive switch will give a window on one monitor.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct OutputSize {
    /// Index into [`Monitors::monitors`].
    pub monitor: usize,
    /// The monitor's OS name, when the OS gives one.
    pub monitor_name: Option<String>,
    /// The window's (and swapchain's) size in physical pixels.
    pub physical_size: (u32, u32),
    /// Physical pixels per logical pixel on the monitor's desktop. On Wayland this is the
    /// fractional scale (1.5), where [`MonitorInfo::scale_factor`] is the output's integer scale (2).
    pub scale_factor: f64,
    /// The video mode an exclusive switch sets, as the monitor lists it; `None` for borderless.
    pub video_mode: Option<VideoModeInfo>,
    /// Why the switch differs from the request: an `EXCLUSIVE_*` code (it will be borderless) or
    /// [`crate::MONITOR_NOT_FOUND`].
    pub note: Option<&'static str>,
}

impl OutputSize {
    /// The size in logical pixels: the physical size over the scale factor.
    #[must_use]
    pub fn logical_size(&self) -> (f64, f64) {
        MonitorExtent {
            physical_size: self.physical_size,
            scale_factor: self.scale_factor,
        }
        .logical_size()
    }
}

/// What a borderless window gets on each monitor, beside [`Monitors`] (same indices). The window
/// layer fills both when it opens the primary window, before `Startup` runs, and again on every
/// [`Monitors`] refresh. While an exclusive window has replaced a monitor's desktop mode the
/// monitor keeps its desktop extent here, because a borderless switch restores that mode.
#[derive(Resource, Debug, Clone, Default, PartialEq)]
pub struct FullscreenOutputs {
    extents: Vec<MonitorExtent>,
    /// The monitor whose desktop mode an exclusive window had replaced at the last update.
    replaced: Option<usize>,
    /// The Wayland compositor offers fractional scales ([`wayland_fullscreen_extent`]).
    fractional: bool,
}

impl FullscreenOutputs {
    /// Outputs with these borderless extents, one per entry of [`Monitors::monitors`], for a host
    /// that opens its own windows. A monitor without an entry uses its
    /// [`MonitorInfo::physical_size`] and [`MonitorInfo::scale_factor`].
    #[must_use]
    pub fn from_extents(extents: Vec<MonitorExtent>) -> Self {
        Self {
            extents,
            ..Self::default()
        }
    }

    /// The size the primary window gets when its mode becomes `mode` with `selector` as
    /// [`Window::monitor`](crate::Window), planned as the window layer plans the switch
    /// ([`plan_fullscreen`]). It changes nothing.
    ///
    /// The OS can still refuse an exclusive mode at the switch
    /// ([`crate::EXCLUSIVE_MODE_REFUSED`], the window is then borderless).
    ///
    /// # Errors
    /// [`OUTPUT_SIZE_WINDOWED`] for a windowed `mode`, [`crate::FULLSCREEN_NO_MONITOR`] when no
    /// monitor is listed, [`OUTPUT_SIZE_UNKNOWN`] when the OS gives the monitor no size.
    pub fn next_size(
        &self,
        monitors: &Monitors,
        mode: WindowMode,
        selector: Option<&MonitorSelector>,
    ) -> Result<OutputSize, &'static str> {
        if !mode.is_fullscreen() {
            return Err(OUTPUT_SIZE_WINDOWED);
        }
        let unavailable = monitors.exclusive_unavailable;
        let plan = plan_fullscreen(
            mode,
            selector,
            unavailable == Some(EXCLUSIVE_UNAVAILABLE_FIXED_WINDOW),
            unavailable,
            &monitors.monitors,
            monitors.current(),
        )?;
        let (index, video_mode, note) = match plan {
            FullscreenPlan::Windowed => return Err(OUTPUT_SIZE_WINDOWED),
            FullscreenPlan::Borderless { monitor, fallback } => (monitor, None, fallback),
            FullscreenPlan::Exclusive {
                monitor,
                chosen,
                note,
                ..
            } => (monitor, Some(chosen), note),
        };
        let info = &monitors.monitors[index];
        let desktop = self.extents.get(index).copied().unwrap_or(MonitorExtent {
            physical_size: info.physical_size,
            scale_factor: info.scale_factor,
        });
        let physical_size = video_mode.map_or(desktop.physical_size, |chosen| {
            turned_to_desktop(chosen.size, desktop.physical_size)
        });
        if physical_size.0 == 0 || physical_size.1 == 0 {
            return Err(OUTPUT_SIZE_UNKNOWN);
        }
        Ok(OutputSize {
            monitor: index,
            monitor_name: info.name.clone(),
            physical_size,
            scale_factor: desktop.scale_factor,
            video_mode,
            note,
        })
    }

    /// [`Self::next_size`] on the monitor at `monitor` in [`Monitors::monitors`], for a list of
    /// every monitor's size. An exclusive `mode` keeps its size and refresh rate.
    ///
    /// # Errors
    /// The codes of [`Self::next_size`], and [`crate::MONITOR_NOT_FOUND`] for an index that is not
    /// in the list.
    pub fn size_on(
        &self,
        monitors: &Monitors,
        monitor: usize,
        mode: WindowMode,
    ) -> Result<OutputSize, &'static str> {
        let index = u32::try_from(monitor)
            .ok()
            .filter(|_| monitor < monitors.monitors.len())
            .ok_or(crate::MONITOR_NOT_FOUND)?;
        let mode = match mode {
            WindowMode::ExclusiveFullscreen(request) => {
                WindowMode::ExclusiveFullscreen(crate::VideoModeRequest {
                    monitor: Some(index),
                    ..request
                })
            }
            other => other,
        };
        self.next_size(monitors, mode, Some(&MonitorSelector::ByIndex(index)))
    }

    /// Records whether the Wayland compositor offers fractional scales.
    #[cfg(has_window)]
    pub(crate) fn set_fractional(&mut self, fractional: bool) {
        self.fractional = fractional;
    }

    /// See [`Self::set_fractional`].
    #[cfg(has_window)]
    pub(crate) fn fractional(&self) -> bool {
        self.fractional
    }

    /// Takes the extents of a new monitor list. `old` is the list the present extents belong to
    /// and `exclusive_on` the monitor in `new` that an exclusive window has switched. That monitor
    /// keeps its desktop extent, and so does the one switched at the last update: the OS restores
    /// its desktop mode, and X11 can still list the exclusive mode right after the switch back.
    #[cfg(any(has_window, test))]
    pub(crate) fn update(
        &mut self,
        old: &[MonitorInfo],
        new: &[MonitorInfo],
        mut extents: Vec<MonitorExtent>,
        exclusive_on: Option<usize>,
    ) {
        let now = exclusive_on.and_then(|index| Some((same_monitor(new, index, old)?, index)));
        let before = self
            .replaced
            .and_then(|index| Some((index, same_monitor(old, index, new)?)));
        for (from, to) in [before, now].into_iter().flatten() {
            if let (Some(kept), Some(slot)) = (self.extents.get(from), extents.get_mut(to)) {
                *slot = *kept;
            }
        }
        self.extents = extents;
        self.replaced = exclusive_on;
    }
}

/// The index in `to` of the monitor at `index` in `from`: by name, or by index without a name.
#[cfg(any(has_window, test))]
fn same_monitor(from: &[MonitorInfo], index: usize, to: &[MonitorInfo]) -> Option<usize> {
    match from.get(index)?.name.as_deref() {
        Some(name) => to.iter().position(|m| m.name.as_deref() == Some(name)),
        None => (index < to.len()).then_some(index),
    }
}

/// The extent of a fullscreen window on a Wayland output (ADR-20134).
///
/// `mode` is the output's current mode (`wl_output`, in panel orientation), `logical` its size in
/// the compositor's space (`xdg_output`, after rotation), `output_scale` the integer `wl_output`
/// scale and `fractional` whether the compositor offers `wp_fractional_scale_v1`.
///
/// The compositor configures a fullscreen window at `logical`, and the window's buffer is that
/// size times the preferred scale, rounded half away from zero. The protocol counts the scale in
/// 120ths, so the scale is the 120th nearest to mode over logical on the longer axis, which undoes
/// the rounding of the logical size: 3840x2160 over 2560x1440 is 180/120, 1.5. A compositor that
/// rounded the logical size gives a window a pixel off the mode, as the real switch does (2560x1440
/// at 1.5 is 1707x960 logical and a 2561x1440 window). Without fractional scales the window is
/// drawn at the integer scale. Without a logical size the mode is the best answer there is.
#[must_use]
pub fn wayland_fullscreen_extent(
    mode: (u32, u32),
    logical: Option<(u32, u32)>,
    output_scale: f64,
    fractional: bool,
) -> MonitorExtent {
    let output_scale = if output_scale.is_finite() && output_scale >= 1.0 {
        output_scale
    } else {
        1.0
    };
    let Some(logical) = logical.filter(|l| l.0 > 0 && l.1 > 0) else {
        return MonitorExtent {
            physical_size: mode,
            scale_factor: output_scale,
        };
    };
    let long_mode = mode.0.max(mode.1);
    let scale = if fractional && long_mode > 0 {
        let ratio = f64::from(long_mode) / f64::from(logical.0.max(logical.1));
        (ratio * 120.0).round().max(1.0) / 120.0
    } else {
        output_scale
    };
    let physical = |edge: u32| (f64::from(edge) * scale).round() as u32;
    MonitorExtent {
        physical_size: (physical(logical.0), physical(logical.1)),
        scale_factor: scale,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::VideoModeRequest;

    fn extent(physical_size: (u32, u32), scale_factor: f64) -> MonitorExtent {
        MonitorExtent {
            physical_size,
            scale_factor,
        }
    }

    fn mode(w: u32, h: u32) -> VideoModeInfo {
        VideoModeInfo {
            size: (w, h),
            refresh_millihertz: 60_000,
            bit_depth: 32,
        }
    }

    fn monitor(name: &str, size: (u32, u32), scale_factor: f64) -> MonitorInfo {
        MonitorInfo {
            name: Some(name.into()),
            physical_size: size,
            scale_factor,
            video_modes: vec![mode(size.0, size.1), mode(1920, 1080)],
            ..MonitorInfo::default()
        }
    }

    fn list(monitors: Vec<MonitorInfo>) -> Monitors {
        Monitors {
            monitors,
            ..Monitors::default()
        }
    }

    const BORDERLESS: WindowMode = WindowMode::BorderlessFullscreen;

    fn exclusive(size: Option<(u32, u32)>) -> WindowMode {
        WindowMode::ExclusiveFullscreen(VideoModeRequest {
            size,
            ..VideoModeRequest::default()
        })
    }

    /// A 4K monitor at 150 percent gives 3840x2160, not 2560x1440 and not
    /// 5760x3240, and the same at every other desktop scale.
    #[test]
    fn borderless_is_the_desktop_mode_at_every_scale() {
        for scale in [1.0, 1.25, 1.5, 1.75, 2.0, 2.25, 3.0] {
            let monitors = list(vec![monitor("A", (3840, 2160), scale)]);
            let size = FullscreenOutputs::default()
                .next_size(&monitors, BORDERLESS, None)
                .expect("size");
            assert_eq!(size.physical_size, (3840, 2160), "scale {scale}");
            assert_eq!(size.scale_factor, scale);
            assert_eq!(size.logical_size(), (3840.0 / scale, 2160.0 / scale));
            assert_eq!((size.video_mode, size.note), (None, None));
        }
    }

    #[test]
    fn a_wayland_output_gives_logical_size_times_the_fractional_scale() {
        let at = |mode, logical, output_scale| {
            let e = wayland_fullscreen_extent(mode, Some(logical), output_scale, true);
            (e.physical_size, e.scale_factor)
        };
        // 150 percent on 4K: the integer output scale is 2, the window is still the mode.
        assert_eq!(at((3840, 2160), (2560, 1440), 2.0), ((3840, 2160), 1.5));
        assert_eq!(at((3840, 2160), (3840, 2160), 1.0), ((3840, 2160), 1.0));
        assert_eq!(at((3840, 2160), (3072, 1728), 2.0), ((3840, 2160), 1.25));
        assert_eq!(at((3840, 2160), (1920, 1080), 2.0), ((3840, 2160), 2.0));
        // A rounded logical size: the scale is still exact, the window follows the logical size.
        // 175 percent: 2194.29x1234.29 logical, 2194 * 1.75 = 3839.5.
        assert_eq!(at((3840, 2160), (2194, 1234), 2.0), ((3840, 2160), 1.75));
        // 2560x1440 at 150 percent: 1706.67, rounded up or cut off by the compositor.
        assert_eq!(at((2560, 1440), (1707, 960), 2.0), ((2561, 1440), 1.5));
        assert_eq!(at((2560, 1440), (1706, 960), 2.0), ((2559, 1440), 1.5));
        // 4/3 is 160/120.
        assert_eq!(at((3840, 2160), (2880, 1620), 2.0), ((3840, 2160), 160.0 / 120.0));
    }

    #[test]
    fn a_rotated_wayland_output_gives_a_turned_window() {
        let e = wayland_fullscreen_extent((3840, 2160), Some((1440, 2560)), 2.0, true);
        assert_eq!(e, extent((2160, 3840), 1.5));
    }

    #[test]
    fn a_wayland_output_without_fractional_scales_uses_the_integer_scale() {
        // The window is drawn at 2x and the compositor scales it down to the panel.
        assert_eq!(
            wayland_fullscreen_extent((3840, 2160), Some((2560, 1440)), 2.0, false),
            extent((5120, 2880), 2.0)
        );
        // No logical size (no xdg_output): the mode. No mode: the logical size.
        assert_eq!(
            wayland_fullscreen_extent((3840, 2160), None, 2.0, true),
            extent((3840, 2160), 2.0)
        );
        assert_eq!(
            wayland_fullscreen_extent((0, 0), Some((1280, 720)), 1.0, true),
            extent((1280, 720), 1.0)
        );
    }

    #[test]
    fn every_monitor_has_its_own_size() {
        let mut monitors = list(vec![
            monitor("A", (2560, 1440), 1.0),
            monitor("B", (3840, 2160), 2.0),
        ]);
        monitors.monitors[0].current = true;
        let outputs =
            FullscreenOutputs::from_extents(vec![extent((2560, 1440), 1.0), extent((3840, 2160), 1.5)]);
        let on = |index| outputs.size_on(&monitors, index, BORDERLESS);
        assert_eq!(on(0).expect("A").physical_size, (2560, 1440));
        let b = on(1).expect("B");
        assert_eq!((b.physical_size, b.scale_factor), ((3840, 2160), 1.5));
        assert_eq!(b.monitor_name.as_deref(), Some("B"));
        assert_eq!(on(2), Err(crate::MONITOR_NOT_FOUND));
        // The window's own monitor without a selector, the named one with it.
        let next = |selector: Option<&MonitorSelector>| {
            outputs
                .next_size(&monitors, BORDERLESS, selector)
                .expect("size")
                .monitor
        };
        assert_eq!(next(None), 0);
        assert_eq!(next(Some(&MonitorSelector::ByName("B".into()))), 1);
        let gone = MonitorSelector::ByName("C".into());
        let size = outputs
            .next_size(&monitors, BORDERLESS, Some(&gone))
            .expect("fallback");
        assert_eq!((size.monitor, size.note), (0, Some(crate::MONITOR_NOT_FOUND)));
    }

    #[test]
    fn exclusive_is_the_chosen_video_mode_in_the_desktop_orientation() {
        let monitors = list(vec![monitor("A", (3840, 2160), 1.5)]);
        let outputs = FullscreenOutputs::default();
        let size = outputs
            .next_size(&monitors, exclusive(Some((1900, 1060))), None)
            .expect("mode");
        assert_eq!(size.physical_size, (1920, 1080));
        assert_eq!(size.video_mode, Some(mode(1920, 1080)));
        let native = outputs
            .size_on(&monitors, 0, exclusive(None))
            .expect("native mode");
        assert_eq!(native.physical_size, (3840, 2160));
        // A panel mounted turned lists its mode in panel orientation (the Steam Deck).
        let mut deck = monitor("eDP-1", (1280, 800), 1.0);
        deck.video_modes = vec![mode(800, 1280)];
        let size = outputs
            .next_size(&list(vec![deck]), exclusive(None), None)
            .expect("deck");
        assert_eq!(size.physical_size, (1280, 800));
        // Wayland has no exclusive mode: the borderless size, with the reason.
        let mut wayland = monitors;
        wayland.exclusive_unavailable = Some(crate::EXCLUSIVE_UNAVAILABLE_WAYLAND);
        let size = outputs
            .next_size(&wayland, exclusive(Some((1920, 1080))), None)
            .expect("borderless");
        assert_eq!(size.physical_size, (3840, 2160));
        assert_eq!(size.note, Some(crate::EXCLUSIVE_UNAVAILABLE_WAYLAND));
        assert_eq!(size.video_mode, None);
    }

    #[test]
    fn a_size_that_cannot_be_known_is_refused_with_its_code() {
        let outputs = FullscreenOutputs::default();
        let one = list(vec![monitor("A", (1920, 1080), 1.0)]);
        assert_eq!(
            outputs.next_size(&one, WindowMode::Windowed, None),
            Err(OUTPUT_SIZE_WINDOWED)
        );
        assert_eq!(
            outputs.next_size(&Monitors::default(), BORDERLESS, None),
            Err(crate::FULLSCREEN_NO_MONITOR)
        );
        let blank = list(vec![MonitorInfo::default()]);
        assert_eq!(
            outputs.next_size(&blank, BORDERLESS, None),
            Err(OUTPUT_SIZE_UNKNOWN)
        );
    }

    /// While an exclusive window runs 1920x1080 on a 4K desktop the OS lists 1920x1080; the next
    /// borderless switch still gives 3840x2160, also when the list is read right after the switch
    /// back, and a later read takes what the OS lists.
    #[test]
    fn an_exclusive_mode_does_not_hide_the_desktop_size() {
        let desktop = [monitor("B", (2560, 1440), 1.0), monitor("A", (3840, 2160), 1.5)];
        // The same monitors in another order, "A" switched.
        let switched = [monitor("A", (1920, 1080), 1.0), monitor("B", (2560, 1440), 1.0)];
        let extents_of = |infos: &[MonitorInfo]| -> Vec<MonitorExtent> {
            infos
                .iter()
                .map(|m| extent(m.physical_size, m.scale_factor))
                .collect()
        };
        let mut outputs = FullscreenOutputs::default();
        outputs.update(&[], &desktop, extents_of(&desktop), None);
        outputs.update(&desktop, &switched, extents_of(&switched), Some(0));
        let kept = vec![extent((3840, 2160), 1.5), extent((2560, 1440), 1.0)];
        assert_eq!(outputs.extents, kept);
        // A refresh while it is still exclusive, then one right after it left.
        outputs.update(&switched, &switched, extents_of(&switched), Some(0));
        assert_eq!(outputs.extents, kept);
        outputs.update(&switched, &switched, extents_of(&switched), None);
        assert_eq!(outputs.extents, kept);
        // The next one follows the OS.
        outputs.update(&switched, &switched, extents_of(&switched), None);
        assert_eq!(outputs.extents[0], extent((1920, 1080), 1.0));
    }
}
