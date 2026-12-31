// SPDX-License-Identifier: MPL-2.0
//! The amortised update of the physical sky's tables.
//!
//! A moved sun, camera height or planet parameter needs new tables (`crate::atmosphere`), and a
//! full integration costs far more than a frame has to spare. [`SkyAmortiser`] integrates them
//! in strips of table rows over one update period instead. Three sets of tables rotate: the two
//! newest complete sets are blended into the tables the frame reads, and the third is the one
//! being built.
//!
//! The tables are integrated on the CPU and uploaded, and the sun light, the ambient light and
//! the image light are derived from them on the CPU as well. The blend is therefore taken on
//! the CPU too, so every reader sees the same sky. A bilinear sample is linear in its texels:
//! sampling the blended table equals blending samples of the two sets.
//!
//! [`StripPlan`] decides which rows a frame builds. It budgets march steps, not rows, because a
//! row of the multiple-scattering table costs several times a sky-view row.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;

use regia_core::clock::Instant;

use crate::atmosphere::{
    AtmosphereBase, AtmosphereLuts, AtmosphereParameters, SunImages, SunInputs, TABLE_ROWS,
};

/// The highest accepted update rate (Hz): above it a period is shorter than a frame.
pub const MAX_SKY_UPDATE_HZ: u32 = 60;

/// A frame advances an update by at most this share of its period, so a hitch does not make the
/// next frame build a whole set at once.
const MAX_FRAME_SHARE: f32 = 1.0 / 3.0;

/// A sun that moved further than this in elevation (degrees) since the newest tables is a jump.
const JUMP_ELEVATION_DEG: f32 = 5.0;
/// A camera that moved further than this in height (metres) since the newest tables is a jump.
const JUMP_HEIGHT_M: f32 = 500.0;
/// A planet parameter that changed by more than this share of its value is a jump.
const JUMP_PARAMETER_SHARE: f32 = 0.25;

/// Slack for sums of frame steps that should reach a whole period.
const TIME_EPS_S: f32 = 1.0e-5;

/// Rows of one table and the work one row takes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct StripTable {
    rows: u32,
    row_cost: u64,
}

/// The order and cost of every row an update builds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StripPlan {
    tables: [StripTable; 4],
}

impl StripPlan {
    /// Every table (`base`), or only the two that depend on the sun and the camera height.
    fn new(base: bool) -> Self {
        let mut tables = TABLE_ROWS.map(|(rows, row_cost)| StripTable { rows, row_cost });
        if !base {
            tables[0].rows = 0;
            tables[1].rows = 0;
        }
        Self { tables }
    }

    fn rows(&self) -> u32 {
        self.tables.iter().map(|t| t.rows).sum()
    }

    /// The work of the first `rows` rows.
    fn cost(&self, rows: u32) -> u64 {
        let mut left = rows;
        let mut cost = 0;
        for table in &self.tables {
            let taken = left.min(table.rows);
            cost += u64::from(taken) * table.row_cost;
            left -= taken;
        }
        cost
    }

    /// How many rows are done `progress` (0 to 1) into the period: the most whose work fits in
    /// that share of the total. Between two frames this grows by at most their share of the
    /// total work plus one row.
    fn target(&self, progress: f32) -> u32 {
        if progress >= 1.0 {
            return self.rows();
        }
        let mut budget = (self.cost(self.rows()) as f64 * f64::from(progress.max(0.0))) as u64;
        let mut rows = 0;
        for table in &self.tables {
            let fit = budget
                .checked_div(table.row_cost)
                .map_or(table.rows, |n| n.min(u64::from(table.rows)) as u32);
            rows += fit;
            if fit < table.rows {
                break;
            }
            budget -= u64::from(fit) * table.row_cost;
        }
        rows
    }

    /// The table and row of step `index`.
    fn row(&self, index: u32) -> Option<(usize, u32)> {
        let mut left = index;
        for (table, strip) in self.tables.iter().enumerate() {
            if left < strip.rows {
                return Some((table, left));
            }
            left -= strip.rows;
        }
        None
    }
}

/// What a set of tables is integrated for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct SkyRequest {
    /// The planet.
    pub(crate) planet: AtmosphereParameters,
    /// Unit vector toward the sun.
    pub(crate) sun: [f32; 3],
    /// Camera height above the ground (metres, not negative).
    pub(crate) height_m: f32,
    /// The quantised sun elevation and camera height (`OutdoorState::lut_key`).
    pub(crate) key: (i32, i32),
}

impl SkyRequest {
    /// Whether tables built for `self` no longer serve `wanted`: another elevation step, another
    /// planet, or a height outside `hysteresis_m`.
    fn is_stale_for(&self, wanted: &Self, hysteresis_m: f32) -> bool {
        self.key.0 != wanted.key.0
            || (self.height_m - wanted.height_m).abs() > hysteresis_m
            || self.planet != wanted.planet
    }

    /// Whether `wanted` is too far from `self` to be blended to.
    fn is_jump_to(&self, wanted: &Self) -> bool {
        let elevation = |sun: [f32; 3]| sun[1].clamp(-1.0, 1.0).asin().to_degrees();
        if (elevation(self.sun) - elevation(wanted.sun)).abs() > JUMP_ELEVATION_DEG
            || (self.height_m - wanted.height_m).abs() > JUMP_HEIGHT_M
        {
            return true;
        }
        let (a, b) = (&self.planet, &wanted.planet);
        if a.is_airless() != b.is_airless()
            || a.bottom_radius_km != b.bottom_radius_km
            || a.top_radius_km != b.top_radius_km
        {
            return true;
        }
        let mut far = false;
        let _ = a.zip(b, |a, b| {
            far |= (a - b).abs() > JUMP_PARAMETER_SHARE * a.abs().max(b.abs());
            a
        });
        far
    }
}

/// One complete set of tables.
struct SkySet {
    request: SkyRequest,
    base: Arc<AtmosphereBase>,
    images: SunImages,
}

/// The planet tables of a set under construction.
enum BaseRows {
    /// Reused from the previous set: the planet did not change.
    Shared(Arc<AtmosphereBase>),
    /// Built with this set.
    Own(AtmosphereBase),
}

impl BaseRows {
    fn get(&self) -> &AtmosphereBase {
        match self {
            Self::Shared(base) => base,
            Self::Own(base) => base,
        }
    }
}

/// A set of tables under construction.
struct SkyBuild {
    request: SkyRequest,
    plan: StripPlan,
    base: BaseRows,
    images: SunImages,
    done: u32,
}

impl SkyBuild {
    /// Fills rows until `target` of them are done.
    fn advance(&mut self, target: u32) {
        while self.done < target {
            let Some((table, y)) = self.plan.row(self.done) else {
                return;
            };
            match (table, &mut self.base) {
                (0, BaseRows::Own(base)) => base.fill_transmittance_row(y),
                (1, BaseRows::Own(base)) => base.fill_multi_scatter_row(y),
                // A shared base has no rows in the plan.
                (0 | 1, BaseRows::Shared(_)) => {}
                (table, base) => {
                    let inputs = SunInputs::new(base.get(), self.request.sun, self.request.height_m);
                    if table == 2 {
                        self.images.fill_sky_view_row(&inputs, y);
                    } else {
                        self.images.fill_aerial_row(&inputs, y);
                    }
                }
            }
            self.done += 1;
        }
    }

    fn finish(mut self) -> SkySet {
        self.advance(self.plan.rows());
        SkySet {
            request: self.request,
            base: match self.base {
                BaseRows::Shared(base) => base,
                BaseRows::Own(base) => Arc::new(base),
            },
            images: self.images,
        }
    }
}

/// Where the rows of a build are integrated.
enum Runner {
    /// In the frame.
    Inline(Box<SkyBuild>),
    /// On a worker thread that fills rows up to the last target it was sent. Dropping `targets`
    /// ends it.
    Worker {
        targets: mpsc::Sender<u32>,
        done: Arc<AtomicU32>,
        handle: std::thread::JoinHandle<Option<SkyBuild>>,
    },
}

impl Runner {
    fn new(build: SkyBuild, worker: bool) -> Self {
        if !worker {
            return Self::Inline(Box::new(build));
        }
        // The build is handed over once the thread runs: a thread that does not start would
        // take the images down with its closure.
        let (hand_over, take) = mpsc::channel::<SkyBuild>();
        let (targets, wanted) = mpsc::channel::<u32>();
        let done = Arc::new(AtomicU32::new(0));
        let progress = Arc::clone(&done);
        // Registered as CPU work: listed at exit, never waited for.
        let spawned = regia_platform::GpuWorkerBuilder::new("regia-sky-strips")
            .driver_calls_marked()
            .spawn(move |_| {
                // Spare cycles only: never the render thread's core on a busy machine.
                let _ = crate::platform::lower_current_thread_priority();
                let mut build = take.recv().ok()?;
                while build.done < build.plan.rows() {
                    let target = wanted.recv().ok()?;
                    let _span = tracing::info_span!("sky_strip").entered();
                    build.advance(target);
                    progress.store(build.done, Ordering::Release);
                }
                Some(build)
            });
        match spawned {
            Ok(handle) => match hand_over.send(build) {
                Ok(()) => Self::Worker {
                    targets,
                    done,
                    handle,
                },
                Err(mpsc::SendError(build)) => Self::Inline(Box::new(build)),
            },
            Err(err) => {
                tracing::warn!(
                    target: "regia_render",
                    "sky strip worker did not start ({err}); building in the frame"
                );
                Self::Inline(Box::new(build))
            }
        }
    }

    fn rows_done(&self) -> u32 {
        match self {
            Self::Inline(build) => build.done,
            Self::Worker { done, .. } => done.load(Ordering::Acquire),
        }
    }
}

/// The set under construction and its clock.
struct ActiveBuild {
    runner: Runner,
    request: SkyRequest,
    plan: StripPlan,
    elapsed_s: f32,
    /// Rows asked for so far.
    asked: u32,
}

impl ActiveBuild {
    /// Asks for the rows due `share` of a period from now on a worker, or due now in the frame.
    /// The worker gets the strip one frame early: it is then done by the frame that needs it.
    /// Returns the march steps asked for.
    fn advance(&mut self, period_s: f32, share: f32) -> u64 {
        let now = (self.elapsed_s + TIME_EPS_S) / period_s;
        let target = match self.runner {
            Runner::Inline(_) => self.plan.target(now),
            Runner::Worker { .. } => self.plan.target(now + share),
        };
        if target <= self.asked {
            return 0;
        }
        let steps = self.plan.cost(target) - self.plan.cost(self.asked);
        self.asked = target;
        match &mut self.runner {
            Runner::Inline(build) => build.advance(target),
            // A worker that ended early is noticed when its result is collected.
            Runner::Worker { targets, .. } => {
                let _ = targets.send(target);
            }
        }
        steps
    }

    /// Whether [`Self::collect`] returns without waiting.
    fn is_finished(&self) -> bool {
        match &self.runner {
            Runner::Inline(build) => build.done >= self.plan.rows(),
            Runner::Worker { handle, .. } => handle.is_finished(),
        }
    }

    /// The finished set (waits for the rest of it). `None` when the worker panicked.
    fn collect(self) -> Option<SkySet> {
        match self.runner {
            Runner::Inline(build) => Some(build.finish()),
            Runner::Worker { targets, handle, .. } => {
                let _ = targets.send(self.plan.rows());
                if let Ok(Some(build)) = handle.join() {
                    return Some(build.finish());
                }
                tracing::warn!(
                    target: "regia_render",
                    "sky strip worker panicked; the next frame starts the update again"
                );
                None
            }
        }
    }
}

/// The amortised sky update as the last frame left it (`FrameRenderer::sky_update_state`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SkyUpdateState {
    /// Updates per second in use this frame; 0 when every change rebuilds the tables at once.
    pub rate_hz: u32,
    /// Sets of tables completed strip by strip since the renderer was created.
    pub sets_completed: u64,
    /// Changes too large to blend, rebuilt whole, since the renderer was created.
    pub jumps: u64,
    /// Seconds since the newest complete set was finished.
    pub newest_age_s: f32,
    /// Table rows of the set under construction that are done (0 with none).
    pub strips_done: u32,
    /// Table rows of the set under construction (0 with none).
    pub strips_total: u32,
    /// Weight of the newest complete set in the tables on screen: 1 when no blend runs.
    pub blend: f32,
    /// March steps the last frame asked for.
    pub frame_steps: u64,
    /// March steps of a whole rebuild for a moved sun.
    pub full_steps: u64,
}

/// What [`SkyAmortiser::step`] did to the tables on screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SkyStep {
    /// The change is too large to blend: rebuild the tables whole.
    Rebuild,
    /// The tables were updated in place.
    Changed,
    /// The tables were left alone.
    Unchanged,
}

/// Three rotating sets of sky tables, one of them built in strips. See the module docs.
#[derive(Default)]
pub(crate) struct SkyAmortiser {
    rate_hz: u32,
    host_dt: Option<f32>,
    last_frame: Option<Instant>,
    /// The newest complete set. `None` until the first update after the tables were rebuilt
    /// whole: the tables on screen are then the newest set.
    newest: Option<SkySet>,
    /// The set the blend leaves, while it runs.
    previous: Option<SkySet>,
    /// The images the next build fills.
    spare: Option<SunImages>,
    build: Option<ActiveBuild>,
    blend_age_s: f32,
    newest_age_s: f32,
    sets_completed: u64,
    jumps: u64,
    frame_steps: u64,
}

impl SkyAmortiser {
    /// Sets the update rate (0 turns the amortised update off). Returns whether the tables on
    /// screen were left halfway through a blend, which only a rebuild can end.
    pub(crate) fn set_rate(&mut self, hz: u32) -> bool {
        self.rate_hz = hz.min(MAX_SKY_UPDATE_HZ);
        if self.rate_hz > 0 {
            return false;
        }
        let blending = self.is_blending();
        self.last_frame = None;
        self.frame_steps = 0;
        self.reset();
        blending
    }

    pub(crate) fn is_on(&self) -> bool {
        self.rate_hz > 0
    }

    /// The host's step for the next frame, in seconds. `None` measures the wall clock.
    pub(crate) fn set_frame_dt(&mut self, seconds: Option<f32>) {
        self.host_dt = seconds;
    }

    /// Whether the host gave a step for the next frame.
    pub(crate) fn has_frame_dt(&self) -> bool {
        self.host_dt.is_some()
    }

    /// A frame that rebuilds the tables whole: its time counts toward no update.
    pub(crate) fn skip_frame(&mut self) {
        let _ = self.frame_dt();
        self.frame_steps = 0;
    }

    fn frame_dt(&mut self) -> f32 {
        let now = Instant::now();
        let last = self.last_frame.replace(now);
        let dt = self
            .host_dt
            .take()
            .unwrap_or_else(|| last.map_or(0.0, |last| now.duration_since(last).as_secs_f32()));
        if dt.is_finite() { dt.max(0.0) } else { 0.0 }
    }

    /// The tables on screen are a blend of two sets.
    pub(crate) fn is_blending(&self) -> bool {
        self.previous.is_some()
    }

    /// An update is being built or blended in.
    pub(crate) fn is_busy(&self) -> bool {
        self.build.is_some() || self.is_blending()
    }

    /// What the newest complete set was built for, and its planet tables.
    pub(crate) fn newest(&self) -> Option<(&SkyRequest, &Arc<AtmosphereBase>)> {
        self.newest.as_ref().map(|set| (&set.request, &set.base))
    }

    /// The newest complete set as whole tables under `sun`.
    pub(crate) fn newest_tables(&self, sun: [f32; 3]) -> Option<AtmosphereLuts> {
        self.newest
            .as_ref()
            .map(|set| AtmosphereLuts::from_set(&set.base, &set.images, sun, set.request.height_m))
    }

    /// Drops every set and the running build: the tables were, or will be, rebuilt whole.
    fn reset(&mut self) {
        self.build = None;
        self.newest = None;
        self.previous = None;
        self.spare = None;
        self.blend_age_s = 0.0;
        self.newest_age_s = 0.0;
    }

    /// The tables on screen were rebuilt whole. `jump` when they replaced others.
    pub(crate) fn note_rebuilt(&mut self, jump: bool) {
        self.reset();
        self.jumps += u64::from(jump && self.is_on());
    }

    /// One frame of the update: builds the strip that is due, rotates a finished set in, starts
    /// the next set when `wanted` has moved on, and writes the blend into `luts`.
    ///
    /// `shown` and `base` describe the tables in `luts` when they were rebuilt whole (`None`
    /// when they were not finished). `hysteresis_m` is the height drift one set serves. `worker`
    /// builds the strips on a thread. The sun direction of `luts` is left to the caller.
    #[tracing::instrument(name = "sky_amortised_step", skip_all)]
    pub(crate) fn step(
        &mut self,
        luts: &mut AtmosphereLuts,
        (shown, base): (Option<SkyRequest>, &Arc<AtmosphereBase>),
        wanted: &SkyRequest,
        hysteresis_m: f32,
        worker: bool,
    ) -> SkyStep {
        let period_s = 1.0 / self.rate_hz.max(1) as f32;
        let dt = self.frame_dt().min(period_s * MAX_FRAME_SHARE);
        self.frame_steps = 0;
        let latest = self
            .build
            .as_ref()
            .map(|build| build.request)
            .or(self.newest.as_ref().map(|set| set.request))
            .or(shown);
        let Some(latest) = latest.filter(|latest| !latest.is_jump_to(wanted)) else {
            self.reset();
            return SkyStep::Rebuild;
        };
        self.blend_age_s += dt;
        self.newest_age_s += dt;
        let share = dt / period_s;
        let mut changed = false;
        if let Some(build) = self.build.as_mut() {
            build.elapsed_s += dt;
            self.frame_steps = build.advance(period_s, share);
            if build.elapsed_s + TIME_EPS_S >= period_s && build.is_finished() {
                changed |= self.rotate(luts);
            }
        }
        if self.is_blending() && self.blend_age_s + TIME_EPS_S >= period_s {
            changed |= self.end_blend(luts);
        }
        if self.build.is_none() && latest.is_stale_for(wanted, hysteresis_m) {
            if self.newest.is_none() {
                self.newest = Some(SkySet {
                    request: latest,
                    base: Arc::clone(base),
                    images: SunImages::of(luts),
                });
            }
            self.start(wanted, worker);
            if let Some(build) = self.build.as_mut() {
                self.frame_steps += build.advance(period_s, share);
            }
        }
        if let (Some(from), Some(to)) = (&self.previous, &self.newest) {
            luts.write_blend(
                (&from.base, &from.images, from.request.height_m),
                (&to.base, &to.images, to.request.height_m),
                (self.blend_age_s / period_s).clamp(0.0, 1.0),
                Arc::ptr_eq(&from.base, &to.base),
            );
            changed = true;
        }
        if changed {
            SkyStep::Changed
        } else {
            SkyStep::Unchanged
        }
    }

    /// Starts building the set for `wanted` over the newest set's planet tables, or over new
    /// ones when the planet changed.
    fn start(&mut self, wanted: &SkyRequest, worker: bool) {
        let shared = self
            .newest
            .as_ref()
            .filter(|set| set.request.planet == wanted.planet)
            .map(|set| Arc::clone(&set.base));
        let plan = StripPlan::new(shared.is_none());
        let build = SkyBuild {
            request: *wanted,
            plan,
            base: shared.map_or_else(
                || BaseRows::Own(AtmosphereBase::unfilled(&wanted.planet)),
                BaseRows::Shared,
            ),
            images: self.spare.take().unwrap_or_else(SunImages::new),
            done: 0,
        };
        self.build = Some(ActiveBuild {
            runner: Runner::new(build, worker),
            request: *wanted,
            plan,
            elapsed_s: 0.0,
            asked: 0,
        });
    }

    /// Makes the finished build the newest set and starts blending to it.
    fn rotate(&mut self, luts: &mut AtmosphereLuts) -> bool {
        let Some(set) = self.build.take().and_then(ActiveBuild::collect) else {
            return false;
        };
        // The new blend starts from exactly the set the last one led to.
        let changed = self.is_blending() && self.end_blend(luts);
        self.previous = self.newest.replace(set);
        self.blend_age_s = 0.0;
        self.newest_age_s = 0.0;
        self.sets_completed += 1;
        changed
    }

    /// Puts the newest set on screen exactly and frees the images of the one before it.
    fn end_blend(&mut self, luts: &mut AtmosphereLuts) -> bool {
        if let Some(previous) = self.previous.take() {
            self.spare = Some(previous.images);
        }
        let Some(newest) = self.newest.as_ref() else {
            return false;
        };
        luts.write_set(&newest.base, &newest.images, newest.request.height_m);
        true
    }

    /// Finishes the running build (waiting for its worker) and puts it on screen. Returns
    /// whether the tables changed.
    pub(crate) fn settle(&mut self, luts: &mut AtmosphereLuts) -> bool {
        let rotated = self.build.is_some() && self.rotate(luts);
        let ended = self.is_blending() && self.end_blend(luts);
        rotated || ended
    }

    pub(crate) fn state(&self) -> SkyUpdateState {
        let sun_plan = StripPlan::new(false);
        let period_s = 1.0 / self.rate_hz.max(1) as f32;
        SkyUpdateState {
            rate_hz: self.rate_hz,
            sets_completed: self.sets_completed,
            jumps: self.jumps,
            newest_age_s: self.newest_age_s,
            strips_done: self.build.as_ref().map_or(0, |build| build.runner.rows_done()),
            strips_total: self.build.as_ref().map_or(0, |build| build.plan.rows()),
            blend: if self.is_blending() {
                (self.blend_age_s / period_s).clamp(0.0, 1.0)
            } else {
                1.0
            },
            frame_steps: self.frame_steps,
            full_steps: sun_plan.cost(sun_plan.rows()),
        }
    }
}

#[cfg(test)]
mod tests;
