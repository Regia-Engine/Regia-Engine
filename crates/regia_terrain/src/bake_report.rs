// SPDX-License-Identifier: MPL-2.0
//! A bake report and a pre-run memory estimate for the synthetic heightfield pipeline.
//!
//! The estimate counts the buffers [`synthetic_mountains`], [`droplet_erode`] and
//! [`thermal_erode`] hold at once: the `f32` height grid and, while an erosion step runs,
//! one `f64` working copy of that grid. It does not count the thermal move list, which
//! depends on the heights and is freed inside [`thermal_erode`] before that function returns.
//! A plan whose estimate is above the budget fails with [`BakeError::LimitExceeded`] before
//! any of those buffers is allocated.
//!
//! The byte caps are the platform classes in spec 62 § 5.2 (`RunLimits`: desktop 1 GiB,
//! Android 256 MiB). This crate does not depend on `regia_procgen`; the agent passes that
//! crate's `memory_bytes` in as the budget.

use std::time::Instant;

use crate::generate::{ErosionParams, droplet_erode, synthetic_mountains, thermal_erode};

/// Desktop and Android memory classes from spec 62 § 5.2.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlatformClass {
    /// 1 GiB (`2^30` bytes), the desktop `RunLimits::memory_bytes` cap.
    Desktop,
    /// 256 MiB (`256 * 2^20` bytes), the Android `RunLimits::memory_bytes` cap.
    Android,
}

impl PlatformClass {
    /// The class of this build: Android when `target_os` is `android`, desktop otherwise.
    pub fn host() -> Self {
        if cfg!(target_os = "android") {
            Self::Android
        } else {
            Self::Desktop
        }
    }

    /// The memory budget in bytes.
    pub const fn memory_budget(self) -> u64 {
        match self {
            Self::Desktop => 1 << 30,
            Self::Android => 256 << 20,
        }
    }
}

/// One step of a synthetic heightfield bake.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BakeStep {
    /// [`synthetic_mountains`]: allocates `n²` `f32` samples.
    Mountains,
    /// [`droplet_erode`]: allocates one `f64` copy while the `f32` grid stays live.
    Droplet,
    /// [`thermal_erode`]: allocates one `f64` copy while the `f32` grid stays live.
    Thermal,
}

impl BakeStep {
    /// Stable id used in the report and the agent methods: `mountains`, `droplet`, `thermal`.
    pub const fn id(self) -> &'static str {
        match self {
            Self::Mountains => "mountains",
            Self::Droplet => "droplet",
            Self::Thermal => "thermal",
        }
    }

    /// Parses a step id. `None` when `id` is not one of the three names.
    pub fn parse(id: &str) -> Option<Self> {
        match id {
            "mountains" => Some(Self::Mountains),
            "droplet" => Some(Self::Droplet),
            "thermal" => Some(Self::Thermal),
            _ => None,
        }
    }
}

/// Inputs of one bake. The estimate reads the resolution and the step list. It does not
/// read the height values, because those do not exist until the bake allocates them.
#[derive(Clone, Debug)]
pub struct BakePlan {
    /// Samples on one side. `synthetic_mountains` accepts `2..=65535`.
    pub resolution: u32,
    /// Seed recorded on the report and passed to the mountain and droplet steps.
    pub seed: u64,
    /// World width in metres passed to [`synthetic_mountains`]. Must be finite and positive.
    pub world_width: f32,
    /// Peak height in metres passed to [`synthetic_mountains`]. Must be finite.
    pub height_scale: f32,
    /// Steps in order.
    pub steps: Vec<BakeStep>,
    /// Droplet settings. Every field must be finite or the plan is refused.
    pub erosion: ErosionParams,
    /// Talus in metres of height over one cell, passed to [`thermal_erode`].
    pub talus: f32,
    /// Fraction of the excess moved per thermal sweep.
    pub amount: f32,
    /// Thermal sweeps. Zero still builds the `f64` working copy, then does not move material.
    pub thermal_iterations: u32,
}

/// One warning on a step. A reason appears at most once on that step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BakeWarning {
    /// Stable lowercase code (`step_skipped`).
    pub reason: &'static str,
    /// What happened.
    pub message: String,
}

/// One step of a finished bake.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BakeStepReport {
    /// [`BakeStep::id`].
    pub id: &'static str,
    /// Wall time of the step in milliseconds. Informational; not a budget.
    pub ms: u64,
    /// Buffer high water of the step in bytes: the live `f32` grid plus a new grid or one
    /// `f64` working copy, or 0 when the step does not allocate.
    pub peak_bytes: u64,
    /// Warnings for this step, at most once per reason.
    pub warnings: Vec<BakeWarning>,
}

/// Totals across the step reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BakeTotals {
    /// Number of steps in the report.
    pub steps: u32,
    /// Sum of the step durations in milliseconds.
    pub ms: u64,
    /// The largest step `peak_bytes`.
    pub peak_bytes: u64,
    /// Warning reasons in the order the steps reported them, each reason once.
    pub warnings: Vec<&'static str>,
}

/// The JSON-shaped bake report: the seed, one record per step, and the totals.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BakeReport {
    /// The plan's seed.
    pub seed: u64,
    /// The plan's resolution.
    pub resolution: u32,
    /// One record per requested step, in order.
    pub steps: Vec<BakeStepReport>,
    /// Totals.
    pub totals: BakeTotals,
}

/// Why a bake or an estimate was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BakeError {
    /// A field is missing, out of range, or not finite. No heightfield was allocated.
    InvalidParams {
        /// Parameter name.
        param: &'static str,
        /// What is wrong.
        message: String,
    },
    /// The estimate is above `budget`. No heightfield was allocated.
    /// `limit` is `memory_bytes`.
    LimitExceeded {
        /// The limit that failed. Always `memory_bytes`.
        limit: &'static str,
        /// Estimated peak in bytes.
        estimate: u64,
        /// Budget in bytes.
        budget: u64,
    },
}

impl std::fmt::Display for BakeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidParams { param, message } => write!(f, "{param}: {message}"),
            Self::LimitExceeded {
                limit,
                estimate,
                budget,
            } => write!(f, "{limit}: needs about {estimate} bytes, the limit is {budget}"),
        }
    }
}

impl std::error::Error for BakeError {}

/// Bytes of an `n × n` `f32` grid.
fn grid_f32(n: u32) -> u64 {
    u64::from(n) * u64::from(n) * 4
}

/// Bytes of an `n × n` `f64` grid.
fn grid_f64(n: u32) -> u64 {
    u64::from(n) * u64::from(n) * 8
}

fn finite_erosion(params: &ErosionParams) -> bool {
    [
        params.inertia,
        params.sediment_capacity,
        params.min_slope,
        params.erode_rate,
        params.deposit_rate,
        params.evaporate,
        params.gravity,
    ]
    .iter()
    .all(|value| value.is_finite())
}

fn invalid(param: &'static str, message: impl Into<String>) -> BakeError {
    BakeError::InvalidParams {
        param,
        message: message.into(),
    }
}

fn validate(plan: &BakePlan) -> Result<(), BakeError> {
    if !(2..=65_535).contains(&plan.resolution) {
        return Err(invalid("resolution", "resolution must be from 2 to 65535"));
    }
    if !plan.world_width.is_finite() || plan.world_width <= 0.0 {
        return Err(invalid("world_width", "world_width must be finite and positive"));
    }
    if !plan.height_scale.is_finite() {
        return Err(invalid("height_scale", "height_scale must be finite"));
    }
    if !finite_erosion(&plan.erosion) {
        return Err(invalid("erosion", "erosion parameters must be finite"));
    }
    if !plan.talus.is_finite() {
        return Err(invalid("talus", "talus must be finite"));
    }
    if !plan.amount.is_finite() {
        return Err(invalid("amount", "amount must be finite"));
    }
    Ok(())
}

/// Live bytes of one step, and whether that step allocates.
///
/// `height_bytes` is the `f32` grid still held from an earlier mountains step. A mountains
/// step replaces that grid only after the new one exists, so both are live together.
struct StepAccount {
    peak_bytes: u64,
    warning: Option<BakeWarning>,
}

fn skipped(step: BakeStep) -> BakeWarning {
    BakeWarning {
        reason: "step_skipped",
        message: format!(
            "{} did not run: the height grid is missing or smaller than that step accepts",
            step.id()
        ),
    }
}

fn account(plan: &BakePlan, step: BakeStep, have_grid: bool, height_bytes: u64) -> StepAccount {
    let n = plan.resolution;
    match step {
        BakeStep::Mountains => StepAccount {
            peak_bytes: height_bytes + grid_f32(n),
            warning: None,
        },
        BakeStep::Droplet => {
            if !have_grid || n < 4 {
                StepAccount {
                    peak_bytes: 0,
                    warning: Some(skipped(step)),
                }
            } else {
                StepAccount {
                    peak_bytes: height_bytes + grid_f64(n),
                    warning: None,
                }
            }
        }
        BakeStep::Thermal => {
            if !have_grid || n < 3 {
                StepAccount {
                    peak_bytes: 0,
                    warning: Some(skipped(step)),
                }
            } else {
                StepAccount {
                    peak_bytes: height_bytes + grid_f64(n),
                    warning: None,
                }
            }
        }
    }
}

fn apply_account(
    plan: &BakePlan,
    step: BakeStep,
    have_grid: &mut bool,
    height_bytes: &mut u64,
) -> StepAccount {
    let step_account = account(plan, step, *have_grid, *height_bytes);
    if step == BakeStep::Mountains && step_account.warning.is_none() {
        *height_bytes = grid_f32(plan.resolution);
        *have_grid = true;
    }
    step_account
}

/// The estimated peak in bytes for `plan`. Allocates no heightfield.
///
/// # Errors
/// [`BakeError::InvalidParams`] when a field is out of range or not finite.
pub fn estimate_peak_bytes(plan: &BakePlan) -> Result<u64, BakeError> {
    validate(plan)?;
    let mut have_grid = false;
    let mut height_bytes = 0u64;
    let mut peak = 0u64;
    for step in &plan.steps {
        let step_account = apply_account(plan, *step, &mut have_grid, &mut height_bytes);
        peak = peak.max(step_account.peak_bytes);
    }
    Ok(peak)
}

fn elapsed_ms(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn warning_codes(steps: &[BakeStepReport]) -> Vec<&'static str> {
    let mut codes = Vec::new();
    for step in steps {
        for warning in &step.warnings {
            if !codes.contains(&warning.reason) {
                codes.push(warning.reason);
            }
        }
    }
    codes
}

/// Runs `plan` and returns the report.
///
/// When [`estimate_peak_bytes`] is greater than `budget`, returns
/// [`BakeError::LimitExceeded`] and does not call [`synthetic_mountains`],
/// [`droplet_erode`] or [`thermal_erode`].
///
/// # Errors
/// [`BakeError::InvalidParams`] for a bad plan, or [`BakeError::LimitExceeded`] when the
/// estimate is above `budget`.
pub fn bake(plan: &BakePlan, budget: u64) -> Result<BakeReport, BakeError> {
    let estimate = estimate_peak_bytes(plan)?;
    if estimate > budget {
        return Err(BakeError::LimitExceeded {
            limit: "memory_bytes",
            estimate,
            budget,
        });
    }
    let mut heights: Vec<f32> = Vec::new();
    let mut have_grid = false;
    let mut height_bytes = 0u64;
    let mut steps = Vec::with_capacity(plan.steps.len());
    let mut total_ms = 0u64;
    let mut peak = 0u64;
    for step in &plan.steps {
        let started = Instant::now();
        let step_account = apply_account(plan, *step, &mut have_grid, &mut height_bytes);
        if step_account.warning.is_none() {
            match step {
                BakeStep::Mountains => {
                    heights =
                        synthetic_mountains(plan.resolution, plan.world_width, plan.height_scale, plan.seed);
                }
                BakeStep::Droplet => {
                    droplet_erode(&mut heights, plan.resolution, &plan.erosion, plan.seed);
                }
                BakeStep::Thermal => {
                    thermal_erode(
                        &mut heights,
                        plan.resolution,
                        plan.talus,
                        plan.amount,
                        plan.thermal_iterations,
                    );
                }
            }
        }
        let ms = elapsed_ms(started);
        total_ms = total_ms.saturating_add(ms);
        peak = peak.max(step_account.peak_bytes);
        let warnings = match step_account.warning {
            Some(warning) => vec![warning],
            None => Vec::new(),
        };
        steps.push(BakeStepReport {
            id: step.id(),
            ms,
            peak_bytes: step_account.peak_bytes,
            warnings,
        });
    }
    let totals = BakeTotals {
        steps: u32::try_from(steps.len()).unwrap_or(u32::MAX),
        ms: total_ms,
        peak_bytes: peak,
        warnings: warning_codes(&steps),
    };
    debug_assert_eq!(peak, estimate);
    Ok(BakeReport {
        seed: plan.seed,
        resolution: plan.resolution,
        steps,
        totals,
    })
}

#[cfg(test)]
mod tests {
    // A wrong fixture panics; the assertions are the check.
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn plan(resolution: u32, steps: Vec<BakeStep>) -> BakePlan {
        BakePlan {
            resolution,
            seed: 7,
            world_width: 100.0,
            height_scale: 10.0,
            steps,
            erosion: ErosionParams {
                droplets: 1,
                max_steps: 4,
                ..ErosionParams::default()
            },
            talus: 1.0e9,
            amount: 0.5,
            thermal_iterations: 0,
        }
    }

    #[test]
    fn small_bake_records_the_seed_and_the_working_set() {
        let plan = plan(8, vec![BakeStep::Mountains, BakeStep::Droplet, BakeStep::Thermal]);
        let estimate = estimate_peak_bytes(&plan).expect("valid");
        assert_eq!(estimate, grid_f32(8) + grid_f64(8));
        let report = bake(&plan, PlatformClass::Desktop.memory_budget()).expect("fits");
        assert_eq!(report.seed, 7);
        assert_eq!(
            report.steps.iter().map(|step| step.id).collect::<Vec<_>>(),
            vec!["mountains", "droplet", "thermal"]
        );
        assert!(report.steps.iter().all(|step| step.warnings.is_empty()));
        assert_eq!(report.totals.steps, 3);
        assert_eq!(report.totals.peak_bytes, estimate);
        assert!(report.totals.warnings.is_empty());
        assert_eq!(report.steps[0].peak_bytes, grid_f32(8));
        assert_eq!(report.steps[1].peak_bytes, estimate);
    }

    #[test]
    fn droplet_count_does_not_change_the_estimate() {
        let mut few = plan(32, vec![BakeStep::Mountains, BakeStep::Droplet]);
        let mut many = few.clone();
        few.erosion.droplets = 1;
        many.erosion.droplets = 40_000;
        assert_eq!(
            estimate_peak_bytes(&few).expect("few"),
            estimate_peak_bytes(&many).expect("many")
        );
    }

    #[test]
    fn a_second_mountains_step_holds_both_grids() {
        let plan = plan(16, vec![BakeStep::Mountains, BakeStep::Mountains]);
        assert_eq!(estimate_peak_bytes(&plan).expect("valid"), grid_f32(16) * 2);
    }

    #[test]
    fn android_refuses_8193_mountains_before_a_grid_exists() {
        let plan = plan(8193, vec![BakeStep::Mountains]);
        let budget = PlatformClass::Android.memory_budget();
        let estimate = estimate_peak_bytes(&plan).expect("valid");
        assert!(estimate > budget);
        match bake(&plan, budget) {
            Err(BakeError::LimitExceeded {
                limit,
                estimate: got,
                budget: got_budget,
            }) => {
                assert_eq!(limit, "memory_bytes");
                assert_eq!(got, estimate);
                assert_eq!(got_budget, budget);
            }
            other => panic!("expected limit_exceeded, got {other:?}"),
        }
    }

    #[test]
    fn a_droplet_without_a_grid_is_a_skip_and_allocates_nothing() {
        let plan = plan(8, vec![BakeStep::Droplet]);
        assert_eq!(estimate_peak_bytes(&plan).expect("valid"), 0);
        let report = bake(&plan, 0).expect("nothing to allocate");
        assert_eq!(report.steps[0].peak_bytes, 0);
        assert_eq!(report.steps[0].warnings[0].reason, "step_skipped");
        assert_eq!(report.totals.warnings, vec!["step_skipped"]);
    }

    #[test]
    fn a_bad_resolution_is_refused() {
        let plan = plan(1, vec![BakeStep::Mountains]);
        assert!(matches!(
            estimate_peak_bytes(&plan),
            Err(BakeError::InvalidParams {
                param: "resolution",
                ..
            })
        ));
        assert!(matches!(
            bake(&plan, PlatformClass::Desktop.memory_budget()),
            Err(BakeError::InvalidParams {
                param: "resolution",
                ..
            })
        ));
    }

    #[test]
    fn platform_budgets_are_the_spec_caps() {
        assert_eq!(PlatformClass::Desktop.memory_budget(), 1 << 30);
        assert_eq!(PlatformClass::Android.memory_budget(), 256 << 20);
        #[cfg(target_os = "android")]
        assert_eq!(PlatformClass::host(), PlatformClass::Android);
        #[cfg(not(target_os = "android"))]
        assert_eq!(PlatformClass::host(), PlatformClass::Desktop);
    }
}
