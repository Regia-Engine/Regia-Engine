// SPDX-License-Identifier: MPL-2.0
//! Present timing for frame pacing (ADR-14604).
//!
//! [`PresentTimes`] collects one [`PresentStamp`] per present of the primary window: which frame,
//! when it was presented, and where that time came from ([`PresentTimeSource`]). A frame pacer
//! drains the new stamps with [`PresentTimes::take`], reads the display's refresh period with
//! [`PresentTimes::refresh_period`] and asks [`PresentTimes::next_present_estimate`] when the next
//! frame can reach the screen.
//!
//! Sources, best first:
//!
//! - [`PresentTimeSource::Vulkan`]: the driver's `actualPresentTime` from
//!   `VK_GOOGLE_display_timing` (Linux and Android, where the extension's clock is
//!   `CLOCK_MONOTONIC`, the clock `std::time::Instant` reads). The renderer asks for the extension on
//!   a windowed device whose adapter offers it, tags each present with an id and reads the past
//!   presentation timings after each present, so a stamp arrives one or more frames after its
//!   present (when the driver learns it). The driver's `refreshDuration` replaces the monitor mode's
//!   period.
//! - [`PresentTimeSource::Vulkan`] from `VK_KHR_present_wait` (Linux and Android, on drivers
//!   without display timing, with the engine's wgpu-hal): each present carries a
//!   `VK_KHR_present_id` id, and `vkWaitForPresentKHR` is polled without waiting before and after
//!   each present. A present is stamped with the time a poll first finds it shown: no earlier than
//!   the display showed it, and later by at most the time to the next poll.
//! - [`PresentTimeSource::Cpu`]: `Instant::now()` right after the present call returned, on every
//!   other backend and platform, and on a Vulkan driver that never reports a past presentation. It
//!   is when the swapchain took the frame, not when the display showed it: with FIFO it trails the
//!   display by up to the swapchain's queue depth.
//!
//! Stamps are monotonic: a stamp earlier than the previous one is dropped and counted
//! ([`PresentTimes::out_of_order`]).

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use regia_app::prelude::*;

use crate::RenderDevice;

/// Stamps [`PresentTimes`] keeps for [`PresentTimes::take`] before the oldest is dropped (about
/// four seconds at 60 Hz): a host that never drains them holds bounded memory.
pub const PENDING_CAPACITY: usize = 256;

/// Stamps [`PresentTimes::recent`] keeps for inspection (the agent method `render.present_times`)
/// whether or not [`PresentTimes::take`] drained them.
pub const RECENT_CAPACITY: usize = 120;

/// Where a [`PresentStamp`]'s time came from.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PresentTimeSource {
    /// Taken on the CPU right after the present call returned: when the swapchain accepted the
    /// frame, not when the display showed it.
    Cpu,
    /// Reported by the Vulkan driver: `VK_GOOGLE_display_timing`'s `actualPresentTime` (when the
    /// display started to show the frame), or the time a `VK_KHR_present_wait` poll first found
    /// the frame shown (no earlier than the display showed it).
    Vulkan,
}

impl PresentTimeSource {
    /// The lowercase name the agent protocol reports (`cpu`, `vulkan`).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cpu => "cpu",
            Self::Vulkan => "vulkan",
        }
    }
}

/// Where [`PresentTimes::refresh_period`] came from.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RefreshPeriodSource {
    /// The display driver's refresh cycle for the swapchain (`vkGetRefreshCycleDurationGOOGLE`).
    Driver,
    /// The current mode of the monitor the primary window is on
    /// (`regia_platform::Monitors::current_refresh_period`).
    Monitor,
}

impl RefreshPeriodSource {
    /// The lowercase name the agent protocol reports (`driver`, `monitor`).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Driver => "driver",
            Self::Monitor => "monitor",
        }
    }
}

/// One present of the primary window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresentStamp {
    /// The app frame that was presented (`regia_app::Time::frame_count` when the frame was drawn,
    /// or the present's own count where there is no `Time`).
    pub frame: u64,
    /// When it was presented, on the `Instant` timeline.
    pub at: Instant,
    /// Where `at` came from.
    pub source: PresentTimeSource,
}

/// The primary window's present times (ADR-14604). The renderer inserts it and fills it after
/// every primary-window present; a host that presents its own surface fills it through
/// [`present_with_timing`].
#[derive(Resource, Debug, Default)]
pub struct PresentTimes {
    pending: VecDeque<PresentStamp>,
    recent: VecDeque<PresentStamp>,
    last: Option<PresentStamp>,
    driver_period: Option<Duration>,
    monitor_period: Option<Duration>,
    presents: u64,
    recorded: u64,
    overflowed: u64,
    out_of_order: u64,
    unreported: u64,
    driver: DriverTiming,
    /// Reused buffer for the driver's stamps of one present, so a present allocates nothing.
    scratch: Vec<PresentStamp>,
}

impl PresentTimes {
    /// Records a stamp. A stamp earlier than the last recorded one is dropped and counted in
    /// [`Self::out_of_order`] (`false`); when [`PENDING_CAPACITY`] stamps wait for
    /// [`Self::take`] the oldest is dropped and counted in [`Self::overflowed`].
    pub fn record(&mut self, stamp: PresentStamp) -> bool {
        if self.last.is_some_and(|last| stamp.at < last.at) {
            self.out_of_order += 1;
            return false;
        }
        if self.pending.len() == PENDING_CAPACITY {
            self.pending.pop_front();
            self.overflowed += 1;
        }
        self.pending.push_back(stamp);
        if self.recent.len() == RECENT_CAPACITY {
            self.recent.pop_front();
        }
        self.recent.push_back(stamp);
        self.last = Some(stamp);
        self.recorded += 1;
        true
    }

    /// Drains the stamps recorded since the last call, oldest first.
    pub fn take(&mut self) -> Vec<PresentStamp> {
        self.pending.drain(..).collect()
    }

    /// Stamps waiting for [`Self::take`].
    #[must_use]
    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    /// The last [`RECENT_CAPACITY`] stamps, oldest first, whether or not [`Self::take`] drained
    /// them.
    pub fn recent(&self) -> impl ExactSizeIterator<Item = PresentStamp> + '_ {
        self.recent.iter().copied()
    }

    /// The newest stamp.
    #[must_use]
    pub fn last(&self) -> Option<PresentStamp> {
        self.last
    }

    /// The source of the newest stamp: `None` before the first.
    #[must_use]
    pub fn source(&self) -> Option<PresentTimeSource> {
        self.last.map(|stamp| stamp.source)
    }

    /// The display's refresh period: the driver's when it reported one, else the primary
    /// window's monitor mode.
    #[must_use]
    pub fn refresh_period(&self) -> Option<Duration> {
        self.driver_period.or(self.monitor_period)
    }

    /// Where [`Self::refresh_period`] came from.
    #[must_use]
    pub fn refresh_period_source(&self) -> Option<RefreshPeriodSource> {
        if self.driver_period.is_some() {
            Some(RefreshPeriodSource::Driver)
        } else {
            self.monitor_period.map(|_| RefreshPeriodSource::Monitor)
        }
    }

    /// Sets the monitor mode's refresh period. The renderer copies it from
    /// `regia_platform::Monitors` every frame; a host without the platform layer sets its own.
    pub fn set_monitor_refresh_period(&mut self, period: Option<Duration>) {
        self.monitor_period = period.filter(|p| !p.is_zero());
    }

    /// When the next present can reach the screen, seen from `now`: the first refresh after the
    /// newest stamp that is not before `now` ([`estimate_next_present`]). `None` before the first
    /// stamp or without a refresh period.
    #[must_use]
    pub fn next_present_estimate(&self, now: Instant) -> Option<Instant> {
        estimate_next_present(self.last?.at, self.refresh_period()?, now)
    }

    /// The mean time between the [`Self::recent`] stamps: `None` with fewer than two.
    #[must_use]
    pub fn mean_interval(&self) -> Option<Duration> {
        let first = self.recent.front()?;
        let last = self.recent.back()?;
        let gaps = u32::try_from(self.recent.len().checked_sub(1)?).ok()?;
        if gaps == 0 {
            return None;
        }
        Some(last.at.saturating_duration_since(first.at) / gaps)
    }

    /// Presents the renderer (or [`present_with_timing`]) performed.
    #[must_use]
    pub fn presents(&self) -> u64 {
        self.presents
    }

    /// Stamps recorded since start-up.
    #[must_use]
    pub fn recorded(&self) -> u64 {
        self.recorded
    }

    /// Stamps dropped because [`PENDING_CAPACITY`] stamps were waiting for [`Self::take`].
    #[must_use]
    pub fn overflowed(&self) -> u64 {
        self.overflowed
    }

    /// Stamps dropped because they were earlier than the previous stamp.
    #[must_use]
    pub fn out_of_order(&self) -> u64 {
        self.out_of_order
    }

    /// Presents the driver never reported a time for (a frame a mailbox swapchain replaced before
    /// it was shown, or a swapchain recreated before the report): those frames have no stamp.
    #[must_use]
    pub fn unreported(&self) -> u64 {
        self.unreported
    }

    /// Whether driver present times are in use for the current swapchain.
    #[must_use]
    pub fn driver_timing_active(&self) -> bool {
        self.driver.active()
    }

    /// Forgets the driver timing state of the presented surface: call after creating a new
    /// surface (or a new device) for the presents this resource stamps. A new swapchain can get
    /// the handle of a dropped one, so the next present starts driver timing afresh rather than
    /// carrying over the old swapchain's state. Presents still waiting for a report count as
    /// [`Self::unreported`]. The engine's window renderer calls it for the primary window.
    pub fn surface_replaced(&mut self) {
        self.driver.forget(&mut self.unreported);
        self.driver_period = None;
    }

    /// Before a primary-window present: tags it for the driver when driver timing is available
    /// (and records the earlier presents a present-wait poll finds shown).
    pub(crate) fn before_present(
        &mut self,
        device: &RenderDevice,
        surface: &wgpu::Surface<'_>,
        frame: u64,
    ) -> bool {
        let mut stamps = std::mem::take(&mut self.scratch);
        let Self {
            driver,
            unreported,
            driver_period,
            ..
        } = self;
        let tagged = driver.before_present(device, surface, frame, unreported, driver_period, &mut stamps);
        self.record_all(&mut stamps);
        self.scratch = stamps;
        tagged
    }

    /// Records `stamps` in order and empties it (keeping its capacity).
    fn record_all(&mut self, stamps: &mut Vec<PresentStamp>) {
        for stamp in stamps.drain(..) {
            self.record(stamp);
        }
    }

    /// After a primary-window present returned at `returned`: reads the driver's reports when the
    /// present was tagged (`tagged`), else records a CPU stamp.
    pub(crate) fn after_present(
        &mut self,
        device: &RenderDevice,
        surface: &wgpu::Surface<'_>,
        frame: u64,
        tagged: bool,
        returned: Instant,
    ) {
        self.presents += 1;
        if tagged {
            let mut stamps = std::mem::take(&mut self.scratch);
            let Self {
                driver, unreported, ..
            } = self;
            let driver_owns = driver.after_present(device, surface, unreported, &mut stamps);
            // The driver's stamps of earlier presents stand even when timing just failed.
            self.record_all(&mut stamps);
            self.scratch = stamps;
            if driver_owns {
                return;
            }
        }
        self.record(PresentStamp {
            frame,
            at: returned,
            source: PresentTimeSource::Cpu,
        });
    }
}

/// Copies the primary window's monitor refresh period into [`PresentTimes`] (the period
/// [`PresentTimes::refresh_period`] falls back to when the driver reports none).
pub(crate) fn follow_monitor_refresh(
    monitors: Option<Res<regia_platform::Monitors>>,
    times: Option<ResMut<PresentTimes>>,
) {
    let (Some(monitors), Some(mut times)) = (monitors, times) else {
        return;
    };
    let period = monitors.current_refresh_period();
    if times.monitor_period != period {
        times.set_monitor_refresh_period(period);
    }
}

/// The first `last + k × period` (k ≥ 1) that is not before `now`: when the frame after the one
/// shown at `last` can reach the screen if the display keeps its refresh period. `None` for a zero
/// period or one too long to add to an `Instant`.
#[must_use]
pub fn estimate_next_present(last: Instant, period: Duration, now: Instant) -> Option<Instant> {
    let period_ns = period.as_nanos();
    if period_ns == 0 {
        return None;
    }
    let elapsed_ns = now.saturating_duration_since(last).as_nanos();
    let cycles = elapsed_ns.div_ceil(period_ns).max(1);
    let ahead = u64::try_from(cycles.checked_mul(period_ns)?).ok()?;
    last.checked_add(Duration::from_nanos(ahead))
}

/// Presents `texture` on `surface` and stamps it in `times` (ADR-14604), for a host that drives
/// its own surface (a `FrameRenderer` embedding) rather than the engine's window renderer. `frame`
/// is the host's frame number. With driver timing (a windowed Vulkan device on Linux or Android
/// with `VK_GOOGLE_display_timing` or `VK_KHR_present_wait`) the stamp arrives at a later
/// present; otherwise a CPU stamp is recorded when the present returns.
pub fn present_with_timing(
    times: &mut PresentTimes,
    device: &RenderDevice,
    surface: &wgpu::Surface<'_>,
    frame: u64,
    texture: wgpu::SurfaceTexture,
) {
    let tagged = {
        let _timing = tracing::info_span!("present_timing").entered();
        times.before_present(device, surface, frame)
    };
    {
        let _present = tracing::info_span!("present").entered();
        device.queue.present(texture);
    }
    let returned = Instant::now();
    let _timing = tracing::info_span!("present_timing").entered();
    times.after_present(device, surface, frame, tagged, returned);
}

/// The `wgpu` feature a windowed device asks for so its presents can carry driver times: only on
/// Linux, FreeBSD and Android (the platforms whose driver clock is `Instant`'s), only when the adapter has
/// it, and never when `REGIA_PRESENT_TIMING=cpu` forces the CPU stamps.
#[must_use]
pub fn display_timing_feature(adapter_features: wgpu::Features) -> wgpu::Features {
    let wanted = wgpu::Features::VULKAN_GOOGLE_DISPLAY_TIMING;
    if !cfg!(any(
        target_os = "linux",
        target_os = "freebsd",
        target_os = "android"
    )) || cpu_forced(std::env::var("REGIA_PRESENT_TIMING").ok().as_deref())
    {
        return wgpu::Features::empty();
    }
    adapter_features & wanted
}

/// Whether `REGIA_PRESENT_TIMING`'s value forces CPU stamps (`cpu`, any case, surrounding space
/// ignored).
fn cpu_forced(value: Option<&str>) -> bool {
    value.is_some_and(|v| v.trim().eq_ignore_ascii_case("cpu"))
}

/// Asks the Vulkan devices opened from now on for `VK_KHR_present_id` and `VK_KHR_present_wait`
/// when the adapter has them (the driver source where `VK_GOOGLE_display_timing` is missing).
/// Only on Linux, FreeBSD and Android with the engine's wgpu-hal, and never when `REGIA_PRESENT_TIMING=cpu`.
pub(crate) fn want_present_wait() {
    #[cfg(all(
        regia_present_wait,
        any(target_os = "linux", target_os = "freebsd", target_os = "android")
    ))]
    if !cpu_forced(std::env::var("REGIA_PRESENT_TIMING").ok().as_deref()) {
        wgpu::hal::vulkan::set_present_wait_wanted(true);
    }
}

/// Presents the driver has not reported yet, after which a driver that never reported one is
/// treated as not reporting at all and the CPU stamps take over for the swapchain.
#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "android"))]
const SILENT_LIMIT: usize = 16;

/// Presents waiting for a report, after which the oldest is counted as unreported.
#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "android"))]
const IN_FLIGHT_LIMIT: usize = 64;

/// A driver time further than this from now is not on the `Instant` clock: driver timing is
/// turned off for the swapchain rather than recording a wrong time.
#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "android"))]
const CLOCK_SANITY: Duration = Duration::from_secs(2);

#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "android"))]
pub(crate) use vulkan::DriverTiming;

/// No driver present times on this platform: every stamp is a CPU stamp.
#[cfg(not(any(target_os = "linux", target_os = "freebsd", target_os = "android")))]
#[derive(Debug, Default)]
pub(crate) struct DriverTiming;

#[cfg(not(any(target_os = "linux", target_os = "freebsd", target_os = "android")))]
impl DriverTiming {
    fn active(&self) -> bool {
        false
    }

    fn forget(&mut self, _: &mut u64) {}

    fn before_present(
        &mut self,
        _: &RenderDevice,
        _: &wgpu::Surface<'_>,
        _: u64,
        _: &mut u64,
        _: &mut Option<Duration>,
        _: &mut Vec<PresentStamp>,
    ) -> bool {
        false
    }

    fn after_present(
        &mut self,
        _: &RenderDevice,
        _: &wgpu::Surface<'_>,
        _: &mut u64,
        _: &mut Vec<PresentStamp>,
    ) -> bool {
        false
    }
}

#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "android"))]
mod vulkan {
    use std::collections::VecDeque;
    use std::time::{Duration, Instant};

    use ash::vk;
    use ash::vk::Handle;
    use wgpu::hal;

    use super::{CLOCK_SANITY, IN_FLIGHT_LIMIT, PresentStamp, PresentTimeSource, SILENT_LIMIT};
    use crate::RenderDevice;

    /// Which driver interface times the current swapchain's presents.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    enum Mode {
        /// None: CPU stamps.
        #[default]
        Off,
        /// `VK_GOOGLE_display_timing`: the driver's `actualPresentTime`, read after later presents.
        DisplayTiming,
        /// `VK_KHR_present_wait`: `vkWaitForPresentKHR` polled without waiting; a present is
        /// stamped with the time a poll first finds it shown.
        PresentWait,
    }

    /// Driver present timing state for the primary window's swapchain.
    #[derive(Default)]
    pub(crate) struct DriverTiming {
        /// The display timing function table, built from the device on first use.
        loader: Option<ash::google::display_timing::Device>,
        /// The swapchain the ids belong to (`0` before the first tagged present).
        swapchain: u64,
        /// The interface timing `swapchain`'s presents.
        mode: Mode,
        /// Driver timing does not work for `swapchain`: CPU stamps until it changes.
        off: bool,
        /// Whether the driver reported any present for `swapchain`.
        reported: bool,
        /// The id the next present is tagged with (present ids are never 0).
        next_id: u64,
        /// Tagged presents not reported yet: (present id, app frame), oldest first.
        in_flight: VecDeque<(u64, u64)>,
        /// The id of the present between its tag and the end of its `after_present`, while the
        /// driver has not stamped it: if driver timing fails in that window it gets the caller's
        /// CPU stamp instead of counting as unreported.
        current: Option<u64>,
    }

    impl std::fmt::Debug for DriverTiming {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("DriverTiming")
                .field("loaded", &self.loader.is_some())
                .field("swapchain", &self.swapchain)
                .field("mode", &self.mode)
                .field("off", &self.off)
                .field("reported", &self.reported)
                .field("in_flight", &self.in_flight.len())
                .field("current", &self.current)
                .finish()
        }
    }

    /// Whether present wait can time `surface`'s presents (the engine's wgpu-hal, a device that
    /// enabled present id and present wait).
    #[cfg(regia_present_wait)]
    fn present_wait_enabled(surface: &hal::vulkan::Surface) -> bool {
        surface.regia_present_wait_enabled()
    }

    #[cfg(not(regia_present_wait))]
    fn present_wait_enabled(_: &hal::vulkan::Surface) -> bool {
        false
    }

    /// Tags the next present of `surface` with `id` for present wait.
    #[cfg(regia_present_wait)]
    fn tag_present_wait(surface: &hal::vulkan::Surface, id: u64) -> bool {
        surface.regia_set_next_present_id(id)
    }

    #[cfg(not(regia_present_wait))]
    fn tag_present_wait(_: &hal::vulkan::Surface, _: u64) -> bool {
        false
    }

    /// Polls whether present `id` has been shown: `Some(Ok(true))` shown, `Some(Ok(false))` not
    /// yet, `Some(Err(..))` the driver failed, `None` present wait unavailable.
    #[cfg(regia_present_wait)]
    fn poll_present_wait(surface: &hal::vulkan::Surface, id: u64) -> Option<Result<bool, vk::Result>> {
        surface
            .regia_wait_for_present(id, 0)
            .map(|poll| poll.map(|poll| poll == hal::vulkan::PresentWaitPoll::Presented))
    }

    #[cfg(not(regia_present_wait))]
    fn poll_present_wait(_: &hal::vulkan::Surface, _: u64) -> Option<Result<bool, vk::Result>> {
        None
    }

    impl DriverTiming {
        pub(super) fn active(&self) -> bool {
            self.swapchain != 0 && !self.off && self.mode != Mode::Off
        }

        /// Tags the next present of `surface` with a present id (and, with present wait, first
        /// polls the presents already in flight). `false` (an untagged present, which gets a CPU
        /// stamp) when the device has neither display timing nor present wait, the surface is
        /// not a native Vulkan swapchain, or driver timing was turned off for this swapchain.
        #[allow(unsafe_code)]
        pub(super) fn before_present(
            &mut self,
            device: &RenderDevice,
            surface: &wgpu::Surface<'_>,
            frame: u64,
            unreported: &mut u64,
            driver_period: &mut Option<Duration>,
            stamps: &mut Vec<PresentStamp>,
        ) -> bool {
            if device.adapter.get_info().backend != wgpu::Backend::Vulkan {
                return false;
            }
            let display_timing = device
                .device
                .features()
                .contains(wgpu::Features::VULKAN_GOOGLE_DISPLAY_TIMING);
            // SAFETY: the guard is used only inside this call, while the wgpu surface is alive, to
            // read the swapchain handle, poll and tag presents; it is dropped before the present
            // takes the surface's own lock.
            let Some(hal_surface) = (unsafe { surface.as_hal::<hal::api::Vulkan>() }) else {
                return false;
            };
            let Some(raw) = hal_surface.raw_native_swapchain() else {
                return false;
            };
            if raw.as_raw() != self.swapchain {
                // A new swapchain (resize, mode change, new surface): the old one's unreported
                // presents never will be. The function table is rebuilt from the current device,
                // which a new surface may belong to.
                *unreported += self.in_flight.len() as u64;
                self.in_flight.clear();
                self.loader = None;
                self.swapchain = raw.as_raw();
                self.off = false;
                self.reported = false;
                *driver_period = None;
                self.mode = if display_timing {
                    Mode::DisplayTiming
                } else if present_wait_enabled(&hal_surface) {
                    Mode::PresentWait
                } else {
                    Mode::Off
                };
                if self.mode == Mode::DisplayTiming
                    && let Some(loader) = self.loader(device)
                {
                    // SAFETY: `raw` is the live swapchain of a surface configured on this device,
                    // and the device enabled VK_GOOGLE_display_timing (checked above).
                    match unsafe { loader.get_refresh_cycle_duration(raw) } {
                        Ok(cycle) if cycle.refresh_duration > 0 => {
                            *driver_period = Some(Duration::from_nanos(cycle.refresh_duration));
                        }
                        Ok(_) => {}
                        Err(err) => {
                            tracing::debug!(target: "regia_render", "vkGetRefreshCycleDurationGOOGLE: {err}");
                        }
                    }
                }
            }
            if self.off || self.mode == Mode::Off {
                return false;
            }
            if self.mode == Mode::PresentWait && !self.poll(&hal_surface, unreported, stamps) {
                return false;
            }
            if self.mode == Mode::DisplayTiming && crate::platform::monotonic_clock_ns().is_none() {
                return false;
            }
            if self.in_flight.len() == IN_FLIGHT_LIMIT {
                self.in_flight.pop_front();
                *unreported += 1;
            }
            let id = self.next_id.max(1);
            self.next_id = id.wrapping_add(1);
            match self.mode {
                Mode::DisplayTiming => hal_surface.set_next_present_time(vk::PresentTimeGOOGLE {
                    // The extension's ids are 32-bit; only the low bits are compared back.
                    present_id: id as u32,
                    // Zero: no earliest-present time, the present runs as it would without the tag.
                    desired_present_time: 0,
                }),
                Mode::PresentWait => {
                    if !tag_present_wait(&hal_surface, id) {
                        return self.turn_off(unreported, "the swapchain refused a present id");
                    }
                }
                Mode::Off => return false,
            }
            self.in_flight.push_back((id, frame));
            self.current = Some(id);
            true
        }

        /// Forgets the swapchain, its presents in flight (counted in `unreported`) and the
        /// function table; keeps the id counter, so ids keep increasing should the next present
        /// go to the same swapchain after all.
        pub(super) fn forget(&mut self, unreported: &mut u64) {
            *unreported += self.in_flight.len() as u64;
            *self = Self {
                next_id: self.next_id,
                ..Self::default()
            };
        }

        /// Reads the driver's reports for the tagged presents into `stamps`. `false` when driver
        /// timing failed for this swapchain before the driver stamped this present: the caller
        /// records a CPU stamp for it, and the next presents go untagged.
        pub(super) fn after_present(
            &mut self,
            device: &RenderDevice,
            surface: &wgpu::Surface<'_>,
            unreported: &mut u64,
            stamps: &mut Vec<PresentStamp>,
        ) -> bool {
            let working = self.read_reports(device, surface, unreported, stamps);
            let unstamped = self.current.take().is_some();
            working || !unstamped
        }

        /// [`Self::after_present`]'s reads: `false` when driver timing failed.
        #[allow(unsafe_code)]
        fn read_reports(
            &mut self,
            device: &RenderDevice,
            surface: &wgpu::Surface<'_>,
            unreported: &mut u64,
            stamps: &mut Vec<PresentStamp>,
        ) -> bool {
            // SAFETY: as in `before_present`; the guard lives only for this call.
            let Some(hal_surface) = (unsafe { surface.as_hal::<hal::api::Vulkan>() }) else {
                return self.turn_off(unreported, "the surface is not a Vulkan surface");
            };
            let raw = hal_surface.raw_native_swapchain();
            let Some(raw) = raw.filter(|raw| raw.as_raw() == self.swapchain) else {
                return self.turn_off(unreported, "swapchain changed during the present");
            };
            match self.mode {
                Mode::DisplayTiming => self.read_display_timing(device, raw, unreported, stamps),
                Mode::PresentWait => self.poll(&hal_surface, unreported, stamps),
                Mode::Off => false,
            }
        }

        /// Reads `VK_GOOGLE_display_timing`'s past presentation timings for `raw`.
        #[allow(unsafe_code)]
        fn read_display_timing(
            &mut self,
            device: &RenderDevice,
            raw: vk::SwapchainKHR,
            unreported: &mut u64,
            stamps: &mut Vec<PresentStamp>,
        ) -> bool {
            let Some(loader) = self.loader(device).cloned() else {
                return self.turn_off(unreported, "no display timing entry points");
            };
            // SAFETY: `raw` is the live swapchain of a surface configured on this device, which
            // enabled VK_GOOGLE_display_timing.
            let timings = match unsafe { loader.get_past_presentation_timing(raw) } {
                Ok(timings) => timings,
                Err(err) => {
                    return self.turn_off(unreported, &format!("vkGetPastPresentationTimingGOOGLE: {err}"));
                }
            };
            let (Some(now_ns), now) = (crate::platform::monotonic_clock_ns(), Instant::now()) else {
                return self.turn_off(unreported, "no monotonic clock");
            };
            for timing in timings {
                // Ids before the reported one that are still waiting were never shown.
                let Some(position) = self
                    .in_flight
                    .iter()
                    .position(|(id, _)| *id as u32 == timing.present_id)
                else {
                    continue;
                };
                *unreported += position as u64;
                self.in_flight.drain(..position);
                let Some(&(id, frame)) = self.in_flight.front() else {
                    continue;
                };
                let Some(at) = to_instant(timing.actual_present_time, now_ns, now) else {
                    return self.turn_off(unreported, "driver present time is not on the monotonic clock");
                };
                self.in_flight.pop_front();
                self.stamped(id, frame, at, stamps);
            }
            self.check_silent(unreported)
        }

        /// Polls `VK_KHR_present_wait` for the presents in flight, oldest first, and stamps the
        /// newest one found shown with the current time. Older ones the same poll finds shown were
        /// shown before this poll at a time it cannot tell apart, so they are counted unreported
        /// rather than stamped with a time later than their own.
        fn poll(
            &mut self,
            surface: &hal::vulkan::Surface,
            unreported: &mut u64,
            stamps: &mut Vec<PresentStamp>,
        ) -> bool {
            let mut shown = None;
            let mut failure = None;
            for (position, (id, _)) in self.in_flight.iter().enumerate() {
                match poll_present_wait(surface, *id) {
                    Some(Ok(true)) => shown = Some(position),
                    Some(Ok(false)) => break,
                    Some(Err(err)) => {
                        failure = Some(format!("vkWaitForPresentKHR: {err}"));
                        break;
                    }
                    None => {
                        failure = Some("present wait is not enabled".to_owned());
                        break;
                    }
                }
            }
            if let Some(why) = failure {
                return self.turn_off(unreported, &why);
            }
            let now = Instant::now();
            if let Some(position) = shown {
                *unreported += position as u64;
                self.in_flight.drain(..position);
                if let Some((id, frame)) = self.in_flight.pop_front() {
                    self.stamped(id, frame, now, stamps);
                }
            }
            self.check_silent(unreported)
        }

        /// Records the driver's time for present `id` of app frame `frame`.
        fn stamped(&mut self, id: u64, frame: u64, at: Instant, stamps: &mut Vec<PresentStamp>) {
            self.reported = true;
            if self.current == Some(id) {
                self.current = None;
            }
            stamps.push(PresentStamp {
                frame,
                at,
                source: PresentTimeSource::Vulkan,
            });
        }

        /// Turns driver timing off when the driver has reported no present of this swapchain
        /// after [`SILENT_LIMIT`] tagged ones. `false` when it did.
        fn check_silent(&mut self, unreported: &mut u64) -> bool {
            if !self.reported && self.in_flight.len() >= SILENT_LIMIT {
                return self.turn_off(unreported, "the driver reported no present");
            }
            true
        }

        /// Turns driver timing off for the current swapchain. Always `false`. The presents in
        /// flight count as unreported, except the one in its own `after_present` (`current`),
        /// which gets a CPU stamp.
        fn turn_off(&mut self, unreported: &mut u64, why: &str) -> bool {
            tracing::info!(target: "regia_render", "present timing: CPU stamps for this swapchain ({why})");
            let current = self.current;
            *unreported += self
                .in_flight
                .iter()
                .filter(|(id, _)| Some(*id) != current)
                .count() as u64;
            self.in_flight.clear();
            self.off = true;
            false
        }

        /// The display timing function table for `device`, built once.
        #[allow(unsafe_code)]
        fn loader(&mut self, device: &RenderDevice) -> Option<&ash::google::display_timing::Device> {
            if self.loader.is_none() {
                // SAFETY: the guard is used only to clone the instance and device dispatch tables
                // while the wgpu device is alive; the loader is used only with this device.
                let hal_device = unsafe { device.device.as_hal::<hal::api::Vulkan>() }?;
                let instance = hal_device.shared_instance().raw_instance();
                self.loader = Some(ash::google::display_timing::Device::new(
                    instance,
                    hal_device.raw_device(),
                ));
            }
            self.loader.as_ref()
        }
    }

    /// Places a `CLOCK_MONOTONIC` time in nanoseconds on the `Instant` timeline, given the clock
    /// and `Instant` read together (`now_ns`, `now`). `None` when it is further than
    /// [`CLOCK_SANITY`] from now (another clock domain).
    pub(super) fn to_instant(present_ns: u64, now_ns: u64, now: Instant) -> Option<Instant> {
        if present_ns <= now_ns {
            let ago = Duration::from_nanos(now_ns - present_ns);
            (ago <= CLOCK_SANITY).then(|| now.checked_sub(ago)).flatten()
        } else {
            let ahead = Duration::from_nanos(present_ns - now_ns);
            (ahead <= CLOCK_SANITY).then(|| now.checked_add(ahead)).flatten()
        }
    }

    #[cfg(test)]
    mod tests {
        use std::collections::VecDeque;
        use std::time::Instant;

        use super::{DriverTiming, Mode};

        fn timing_with(in_flight: &[(u64, u64)], current: Option<u64>) -> DriverTiming {
            DriverTiming {
                swapchain: 5,
                mode: Mode::PresentWait,
                next_id: in_flight.last().map_or(1, |(id, _)| id + 1),
                in_flight: in_flight.iter().copied().collect::<VecDeque<_>>(),
                current,
                ..DriverTiming::default()
            }
        }

        #[test]
        fn turning_off_in_a_presents_own_read_leaves_it_to_the_cpu_stamp() {
            let mut timing = timing_with(&[(1, 10), (2, 11), (3, 12)], Some(3));
            let mut unreported = 0;
            assert!(!timing.turn_off(&mut unreported, "test"));
            // Presents 1 and 2 are lost; present 3 gets the caller's CPU stamp, not both.
            assert_eq!(unreported, 2);
            assert!(timing.in_flight.is_empty());
            assert!(!timing.active());
            assert_eq!(timing.current, Some(3));
        }

        #[test]
        fn turning_off_before_a_present_counts_every_present_in_flight() {
            let mut timing = timing_with(&[(1, 10), (2, 11)], None);
            let mut unreported = 0;
            assert!(!timing.turn_off(&mut unreported, "test"));
            assert_eq!(unreported, 2);
        }

        #[test]
        fn a_stamped_current_present_needs_no_cpu_stamp() {
            let mut timing = timing_with(&[(1, 10), (2, 11)], Some(2));
            let mut stamps = Vec::new();
            timing.in_flight.pop_front();
            timing.stamped(1, 10, Instant::now(), &mut stamps);
            assert_eq!(timing.current, Some(2));
            timing.in_flight.pop_front();
            timing.stamped(2, 11, Instant::now(), &mut stamps);
            assert_eq!(timing.current, None);
            assert_eq!(stamps.iter().map(|s| s.frame).collect::<Vec<_>>(), [10, 11]);
            // A failure after the stamp counts nothing more and keeps the driver's stamp.
            let mut unreported = 0;
            timing.turn_off(&mut unreported, "test");
            assert_eq!(unreported, 0);
        }

        #[test]
        fn forgetting_the_surface_resets_the_swapchain_state_but_not_the_ids() {
            let mut timing = timing_with(&[(6, 10), (7, 11)], None);
            timing.off = true;
            timing.reported = true;
            let mut unreported = 0;
            timing.forget(&mut unreported);
            assert_eq!(unreported, 2);
            assert_eq!(timing.swapchain, 0);
            assert!(!timing.off);
            assert!(!timing.reported);
            assert_eq!(timing.mode, Mode::Off);
            assert!(timing.in_flight.is_empty());
            assert!(timing.loader.is_none());
            assert_eq!(timing.next_id, 8);
        }
    }
}

#[cfg(test)]
mod tests;
