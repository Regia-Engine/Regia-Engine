// SPDX-License-Identifier: MPL-2.0
//! Frame-budgeted runtime scheduler for automatic sand slumping (ADR-16944).
//!
//! Dirty windows wake automatically after `deform::apply_crater`, digging, and dragged bodies,
//! relax over several frames within [`SandSlumpBudget`], stream intermediate visual frames to a
//! linked [`crate::TerrainSharedDraw`], publish final heights once at rest to collision and
//! navigation ([`crate::TerrainHeightsChanged`]), and sleep at zero cost once settled.
//!
//! In networked or replayed simulations (`deterministic_sim = true`), the CPU integer solver on
//! `FixedUpdate` owns authoritative heights and digests; the GPU pass is visual-only there.

use regia_app::prelude::*;
use regia_ecs::ecs::system::SystemParam;
use regia_world_geom::units::{m_to_mm, mm_to_m};

use crate::deform::{DirtyRect, apply_drag_furrow};
use crate::gpu::GpuSandSlumpHandle;
use crate::layer_paint::LayerWeightMap;
use crate::layers::TerrainLayers;
use crate::runtime_patch::{PatchTarget, TerrainHeightPatches, TerrainHeightsChanged};
use crate::sampler::{SlumpTrigger, TerrainMap};
use crate::sand_slump::{
    MAX_SLUMP_ITERATIONS, Q16_ONE, SandLawQ, SandMaterialMap, SandMaterialTable, SandParamError,
    SandRelaxRequest, SandSlumpSettings, SandSlumpStats, SandWetnessMask, max_live_axis_drop,
    moisture_to_milli, rate_to_q16, relax_height_grid_materials, repose_tan_q16, sample_terrain_material_ids,
    sand_law_from_settings,
};
use crate::{Terrain, TerrainDeformation, TerrainEdits, TerrainPaint};

/// Default relaxation passes per active window per frame.
pub const DEFAULT_ITERATIONS_PER_FRAME: u32 = 4;

/// Default maximum total cell-passes executed per frame across all active slump windows.
pub const DEFAULT_MAX_CELLS_PER_FRAME: u32 = 65_536;

/// Smallest allowed [`SandSlumpBudget::max_cells_per_frame`].
pub const MIN_MAX_CELLS_PER_FRAME: u32 = 64;

/// Largest allowed [`SandSlumpBudget::max_cells_per_frame`].
pub const MAX_MAX_CELLS_PER_FRAME: u32 = 16_777_216;

/// Solver backend currently owning sand slump execution.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SandSlumpSolverKind {
    /// Pure-Rust integer CPU reference solver (fallback without compute, and authoritative in
    /// deterministic/replayed simulations).
    #[default]
    Cpu,
    /// GPU compute shader (`sand_slump.wgsl`) producing bit-equal integer heights.
    Gpu,
}

impl SandSlumpSolverKind {
    /// Stable lowercase agent protocol string (`"cpu"` or `"gpu"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cpu => "cpu",
            Self::Gpu => "gpu",
        }
    }
}

/// Per-frame work ceiling for progressive sand slump relaxation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SandSlumpBudget {
    /// Maximum Jacobi passes run on one active window during a single frame (`1..=64`).
    pub iterations_per_frame: u32,
    /// Maximum total window cell-passes executed per frame across all active windows (`>= 64`).
    pub max_cells_per_frame: u32,
}

impl Default for SandSlumpBudget {
    fn default() -> Self {
        Self {
            iterations_per_frame: DEFAULT_ITERATIONS_PER_FRAME,
            max_cells_per_frame: DEFAULT_MAX_CELLS_PER_FRAME,
        }
    }
}

impl SandSlumpBudget {
    /// Validates the budget bounds.
    ///
    /// # Errors
    ///
    /// Returns [`SandParamError::Iterations`] or [`SandParamError::Budget`] when out of range.
    pub fn validate(&self) -> Result<(), SandParamError> {
        if self.iterations_per_frame == 0 || self.iterations_per_frame > MAX_SLUMP_ITERATIONS {
            return Err(SandParamError::Iterations(self.iterations_per_frame));
        }
        if self.max_cells_per_frame < MIN_MAX_CELLS_PER_FRAME
            || self.max_cells_per_frame > MAX_MAX_CELLS_PER_FRAME
        {
            return Err(SandParamError::Budget(format!(
                "max_cells_per_frame must be in {MIN_MAX_CELLS_PER_FRAME}..={MAX_MAX_CELLS_PER_FRAME}, got {}",
                self.max_cells_per_frame
            )));
        }
        Ok(())
    }
}

/// Component marking an object dragged across sand/soil that carves a furrow and wakes automatic
/// slumping as its XZ position changes (ADR-16944).
#[derive(Component, Clone, Copy, Debug, PartialEq)]
pub struct SandDragBody {
    /// Current world XZ position `[x, z]` in meters.
    pub position_xz: [f32; 2],
    /// Furrow half-width in meters (`> 0`).
    pub radius_m: f32,
    /// Groove depth in meters (`> 0`).
    pub depth_m: f32,
    /// Whether this body is currently dragging in contact with the ground.
    pub active: bool,
    last_xz: Option<[f32; 2]>,
}

impl SandDragBody {
    /// Creates an active dragged-body tracker at `position_xz`.
    #[must_use]
    pub const fn new(position_xz: [f32; 2], radius_m: f32, depth_m: f32) -> Self {
        Self {
            position_xz,
            radius_m,
            depth_m,
            active: true,
            last_xz: None,
        }
    }
}

#[derive(Clone, Debug)]
struct ActiveSlumpWindow {
    dirty_rect: DirtyRect,
    pad_origin: [u32; 2],
    pad_w: u32,
    pad_h: u32,
    heights_mm: Vec<i32>,
    original_heights_mm: Vec<i32>,
    live: Vec<u8>,
    moisture_milli: Vec<u16>,
    uniform_moisture_milli: u16,
    material_ids: Vec<u8>,
    laws: Vec<SandLawQ>,
    global_law: SandLawQ,
    spacing_x_mm: i32,
    spacing_z_mm: i32,
    rate_q16: u32,
    min_mm: i32,
    max_mm: i32,
    iterations_left: u32,
    iterations_run: u32,
    initial_sum_mm: i64,
}

impl ActiveSlumpWindow {
    fn cells(&self) -> u32 {
        self.pad_w.saturating_mul(self.pad_h)
    }

    fn overlaps(&self, other: DirtyRect) -> bool {
        self.dirty_rect.col_start < other.col_end
            && other.col_start < self.dirty_rect.col_end
            && self.dirty_rect.row_start < other.row_end
            && other.row_start < self.dirty_rect.row_end
    }
}

/// ECS resource driving progressive multi-frame sand slumping, GPU/CPU backend selection, and
/// single rest-time publication to collision and navigation (ADR-16944).
#[derive(Resource, Debug)]
pub struct SandSlumpRuntime {
    auto_wake: bool,
    use_gpu: bool,
    deterministic_sim: bool,
    budget: SandSlumpBudget,
    windows: Vec<ActiveSlumpWindow>,
    last_solver: SandSlumpSolverKind,
    last_gpu_time_ms: Option<f64>,
    last_stats: Option<SandSlumpStats>,
    passes_dispatched: u64,
    windows_settled: u64,
    publish_count: u64,
    publish_generation: u64,
    last_frame_cells: u32,
}

impl Default for SandSlumpRuntime {
    fn default() -> Self {
        Self {
            auto_wake: true,
            use_gpu: true,
            deterministic_sim: false,
            budget: SandSlumpBudget::default(),
            windows: Vec::new(),
            last_solver: SandSlumpSolverKind::Cpu,
            last_gpu_time_ms: None,
            last_stats: None,
            passes_dispatched: 0,
            windows_settled: 0,
            publish_count: 0,
            publish_generation: 0,
            last_frame_cells: 0,
        }
    }
}

impl SandSlumpRuntime {
    /// Whether `deform::apply_crater`, digging, and dragged bodies wake slump windows
    /// automatically without an agent call (default `true`).
    #[must_use]
    pub const fn auto_wake(&self) -> bool {
        self.auto_wake
    }

    /// Enables or disables automatic waking of dirty slump windows.
    pub fn set_auto_wake(&mut self, auto_wake: bool) {
        self.auto_wake = auto_wake;
    }

    /// Whether GPU compute slumping is enabled when a compute device is available (default `true`).
    #[must_use]
    pub const fn use_gpu(&self) -> bool {
        self.use_gpu
    }

    /// Enables or disables GPU compute slumping. When `false`, the CPU reference solver runs.
    pub fn set_use_gpu(&mut self, use_gpu: bool) {
        self.use_gpu = use_gpu;
        if !use_gpu {
            self.last_solver = SandSlumpSolverKind::Cpu;
        }
    }

    /// Whether deterministic/networked/replayed simulation mode is active.
    ///
    /// When `true`, the CPU integer solver on `FixedUpdate` owns authoritative heights and the
    /// GPU compute pass is visual-only.
    #[must_use]
    pub const fn deterministic_sim(&self) -> bool {
        self.deterministic_sim
    }

    /// Toggles deterministic/networked/replayed simulation authority.
    pub fn set_deterministic_sim(&mut self, deterministic_sim: bool) {
        self.deterministic_sim = deterministic_sim;
        if deterministic_sim {
            self.last_solver = SandSlumpSolverKind::Cpu;
        }
    }

    /// Current per-frame slump budget.
    #[must_use]
    pub const fn budget(&self) -> SandSlumpBudget {
        self.budget
    }

    /// Validates and updates the per-frame slump budget.
    ///
    /// # Errors
    ///
    /// Returns [`SandParamError::Iterations`] or [`SandParamError::Budget`] when invalid.
    pub fn set_budget(&mut self, budget: SandSlumpBudget) -> Result<(), SandParamError> {
        budget.validate()?;
        self.budget = budget;
        Ok(())
    }

    /// Number of dirty windows currently awake and relaxing.
    #[must_use]
    pub fn active_windows(&self) -> u32 {
        self.windows.len() as u32
    }

    /// Total remaining Jacobi passes across all active windows (`0` when sleeping).
    #[must_use]
    pub fn iterations_left(&self) -> u32 {
        self.windows
            .iter()
            .fold(0u32, |acc, w| acc.saturating_add(w.iterations_left))
    }

    /// `true` when no dirty windows are active and the solver is sleeping at rest.
    #[must_use]
    pub fn is_sleeping(&self) -> bool {
        self.windows.is_empty()
    }

    /// Authoritative solver backend (`gpu` or `cpu`).
    #[must_use]
    pub const fn solver(&self) -> SandSlumpSolverKind {
        if self.deterministic_sim || !self.use_gpu {
            SandSlumpSolverKind::Cpu
        } else {
            self.last_solver
        }
    }

    /// Last measured GPU compute pass duration in milliseconds, if any.
    #[must_use]
    pub const fn last_gpu_time_ms(&self) -> Option<f64> {
        self.last_gpu_time_ms
    }

    /// Stats from the most recent window settlement or synchronous slump.
    #[must_use]
    pub const fn last_stats(&self) -> Option<SandSlumpStats> {
        self.last_stats
    }

    /// Cumulative Jacobi passes dispatched since startup.
    #[must_use]
    pub const fn passes_dispatched(&self) -> u64 {
        self.passes_dispatched
    }

    /// Cumulative dirty windows settled to rest.
    #[must_use]
    pub const fn windows_settled(&self) -> u64 {
        self.windows_settled
    }

    /// Number of rest-time height publications emitted to collision/navigation.
    #[must_use]
    pub const fn publish_count(&self) -> u64 {
        self.publish_count
    }

    /// Total cell-passes executed during the most recent stepped frame.
    #[must_use]
    pub const fn last_frame_cells(&self) -> u32 {
        self.last_frame_cells
    }

    /// Records telemetry from a synchronous `TerrainDeformation` slump commit.
    pub(crate) fn record_external_slump(
        &mut self,
        solver: SandSlumpSolverKind,
        gpu_time_ms: Option<f64>,
        stats: SandSlumpStats,
    ) {
        self.last_solver = if self.deterministic_sim {
            SandSlumpSolverKind::Cpu
        } else {
            solver
        };
        if let Some(ms) = gpu_time_ms {
            self.last_gpu_time_ms = Some(ms);
        }
        self.last_stats = Some(stats);
        self.passes_dispatched = self
            .passes_dispatched
            .saturating_add(u64::from(stats.iterations_run));
    }

    /// Wakes a local dirty window around `trigger` (expanding by the runout distance for the
    /// active material angles and merging any overlapping active window).
    #[allow(clippy::too_many_arguments)] // The trigger and every input that decides its slope law.
    pub(crate) fn wake_trigger(
        &mut self,
        map: &TerrainMap,
        layers: &TerrainLayers,
        paint: Option<&LayerWeightMap>,
        trigger: SlumpTrigger,
        settings: &SandSlumpSettings,
        materials: &SandMaterialTable,
        material_map: Option<&SandMaterialMap>,
        wetness: Option<&SandWetnessMask>,
    ) {
        if trigger.rect.is_empty() {
            return;
        }
        let Ok(global_law) = sand_law_from_settings(settings) else {
            return;
        };
        let Ok(rate_q16) = rate_to_q16(settings.rate) else {
            return;
        };
        let Ok(uniform_moisture_milli) = moisture_to_milli(settings.moisture) else {
            return;
        };
        let iterations = settings.iterations.clamp(1, MAX_SLUMP_ITERATIONS);
        let laws = materials.resolve_laws(global_law, Some(layers));
        let matching_wetness = wetness.filter(|m| m.matches_grid(map.width(), map.height()));
        let min_tan = active_min_positive_tan(
            &laws,
            global_law,
            matching_wetness.is_some(),
            uniform_moisture_milli,
        );
        let rect = expanded_trigger_rect(map, trigger, min_tan);
        let (merged_rect, overlapping) = self.take_overlapping_windows(rect);
        if let Some(window) = build_active_window(
            map,
            layers,
            paint,
            merged_rect,
            overlapping,
            WindowBuildParams {
                laws,
                global_law,
                rate_q16,
                uniform_moisture_milli,
                iterations,
                materials,
                material_map,
                matching_wetness,
            },
        ) {
            self.windows.push(window);
        }
    }

    fn take_overlapping_windows(&mut self, mut rect: DirtyRect) -> (DirtyRect, Vec<ActiveSlumpWindow>) {
        let mut overlapping = Vec::new();
        let mut kept = Vec::with_capacity(self.windows.len());
        for win in self.windows.drain(..) {
            if win.overlaps(rect) {
                rect.col_start = rect.col_start.min(win.dirty_rect.col_start);
                rect.col_end = rect.col_end.max(win.dirty_rect.col_end);
                rect.row_start = rect.row_start.min(win.dirty_rect.row_start);
                rect.row_end = rect.row_end.max(win.dirty_rect.row_end);
                overlapping.push(win);
            } else {
                kept.push(win);
            }
        }
        self.windows = kept;
        (rect, overlapping)
    }

    #[allow(clippy::too_many_arguments)] // The optional consumers of one terrain's heights.
    fn step_active_windows(
        &mut self,
        terrain: &mut Terrain,
        edits: Option<&mut TerrainEdits>,
        patches: Option<&TerrainHeightPatches>,
        gpu: Option<&GpuSandSlumpHandle>,
        allow_gpu_authoritative: bool,
        entity: Entity,
        changed_out: &mut Vec<TerrainHeightsChanged>,
    ) {
        self.last_frame_cells = 0;
        if self.windows.is_empty() {
            return;
        }
        let target = PatchTarget::of(&terrain.map);
        let mut cells_spent = 0u32;
        let mut settled_indices = Vec::new();
        let mut edits = edits;

        for (win_idx, win) in self.windows.iter_mut().enumerate() {
            let win_cells = win.cells().max(1);
            let remaining_cells = self.budget.max_cells_per_frame.saturating_sub(cells_spent);
            let budget_passes = remaining_cells / win_cells;
            if budget_passes == 0 && cells_spent > 0 {
                break;
            }
            let passes = budget_passes
                .max(1)
                .min(self.budget.iterations_per_frame)
                .min(win.iterations_left);
            if passes == 0 {
                settled_indices.push(win_idx);
                continue;
            }

            let req = SandRelaxRequest {
                heights: &mut win.heights_mm,
                width: win.pad_w,
                height: win.pad_h,
                live: &win.live,
                moisture_milli: &win.moisture_milli,
                uniform_moisture_milli: win.uniform_moisture_milli,
                spacing_x_mm: win.spacing_x_mm,
                spacing_z_mm: win.spacing_z_mm,
                law: win.global_law,
                rate_q16: win.rate_q16,
                iterations: passes,
                min_mm: win.min_mm,
                max_mm: win.max_mm,
            };

            let (step_stats, solver_used, gpu_ms) = if allow_gpu_authoritative
                && self.use_gpu
                && let Some(gpu_handle) = gpu
            {
                let mut runner = gpu_handle.lock();
                match runner.relax(req, &win.material_ids, &win.laws) {
                    Ok(out) => (out.stats, SandSlumpSolverKind::Gpu, out.gpu_time_ms),
                    Err(err) => {
                        tracing::warn!(
                            target: "regia_terrain",
                            "GPU sand slump pass failed ({err}); falling back to CPU reference"
                        );
                        let stats = relax_height_grid_materials(
                            SandRelaxRequest {
                                heights: &mut win.heights_mm,
                                width: win.pad_w,
                                height: win.pad_h,
                                live: &win.live,
                                moisture_milli: &win.moisture_milli,
                                uniform_moisture_milli: win.uniform_moisture_milli,
                                spacing_x_mm: win.spacing_x_mm,
                                spacing_z_mm: win.spacing_z_mm,
                                law: win.global_law,
                                rate_q16: win.rate_q16,
                                iterations: passes,
                                min_mm: win.min_mm,
                                max_mm: win.max_mm,
                            },
                            &win.material_ids,
                            &win.laws,
                        );
                        (stats, SandSlumpSolverKind::Cpu, None)
                    }
                }
            } else {
                let stats = relax_height_grid_materials(req, &win.material_ids, &win.laws);
                (stats, SandSlumpSolverKind::Cpu, None)
            };

            self.last_solver = if self.deterministic_sim {
                SandSlumpSolverKind::Cpu
            } else {
                solver_used
            };
            if let Some(ms) = gpu_ms {
                self.last_gpu_time_ms = Some(ms);
            }

            let actual_passes = step_stats.iterations_run.max(1);
            self.passes_dispatched = self.passes_dispatched.saturating_add(u64::from(actual_passes));
            cells_spent = cells_spent.saturating_add(win_cells.saturating_mul(passes));
            win.iterations_run = win.iterations_run.saturating_add(step_stats.iterations_run);
            win.iterations_left = win.iterations_left.saturating_sub(passes);

            // A window is at rest when the solver stopped early (a pass moved zero flux), when
            // nothing moved on this step, or when its iteration quota reached zero.
            let at_rest = step_stats.iterations_run < passes
                || step_stats.samples_moved == 0
                || win.iterations_left == 0;

            if at_rest {
                win.iterations_left = 0;
                settled_indices.push(win_idx);
            } else if let Some(patches) = patches {
                // Intermediate frame: update the visual terrain draw only; collision and
                // navigation wait until the window settles to rest.
                patches.send_window_mm_to_draw(
                    target,
                    win.dirty_rect,
                    win.pad_origin,
                    win.pad_w,
                    &win.heights_mm,
                );
            }
        }
        self.last_frame_cells = cells_spent;

        // Publish settled windows once, at rest, to Terrain.map, minmax, draw, and collision/nav.
        for &idx in settled_indices.iter().rev() {
            let win = self.windows.remove(idx);
            let rect = win.dirty_rect;
            let map_w = terrain.map.width();
            let mut lo = f32::INFINITY;
            let mut hi = f32::NEG_INFINITY;
            let mut any_written = false;
            let mut samples_moved = 0u32;

            for row in rect.row_start..rect.row_end {
                for col in rect.col_start..rect.col_end {
                    let local = ((row - win.pad_origin[1]) * win.pad_w + (col - win.pad_origin[0])) as usize;
                    let map_idx = (row * map_w + col) as usize;
                    let old_m = terrain.map.height_at_index(map_idx);
                    let next_mm = win.heights_mm[local];
                    let next_m = mm_to_m(0, next_mm);
                    lo = lo.min(old_m).min(next_m);
                    hi = hi.max(old_m).max(next_m);
                    if next_mm != win.original_heights_mm[local] {
                        samples_moved = samples_moved.saturating_add(1);
                    }
                    if next_mm != m_to_mm(old_m) {
                        terrain.map.set_height(map_idx, next_m);
                        any_written = true;
                    }
                }
            }

            let sum_after = win.heights_mm.iter().fold(0i64, |acc, h| acc + i64::from(*h));
            let stats = SandSlumpStats {
                samples_moved,
                mass_error_mm: sum_after - win.initial_sum_mm,
                max_axis_drop_mm: max_live_axis_drop(&win.heights_mm, win.pad_w, win.pad_h, &win.live),
                iterations_run: win.iterations_run,
            };
            self.last_stats = Some(stats);
            self.windows_settled = self.windows_settled.saturating_add(1);

            // Noted even when the sand did not move: the dig that opened the window changed the
            // map and left this to the window, so a slope that holds would never be saved.
            terrain.minmax.update_region(&terrain.map, &rect);
            if let Some(ref mut edits) = edits {
                let mut tiles = std::collections::BTreeSet::new();
                let cell = crate::EDIT_CELL_SIZE;
                for ty in rect.row_start / cell..=(rect.row_end - 1) / cell {
                    for tx in rect.col_start / cell..=(rect.col_end - 1) / cell {
                        tiles.insert((tx, ty));
                    }
                }
                edits.note(&terrain.map, &mut terrain.minmax, rect, &tiles);
                edits.take_draw_dirty();
            }

            if any_written {
                if let Some(patches) = patches {
                    patches.send_to_draw(&terrain.map, rect);
                }
                let ([x0, z0], [x1, z1]) = target.footprint(&rect);
                self.publish_count = self.publish_count.saturating_add(1);
                self.publish_generation = self.publish_generation.saturating_add(1);
                changed_out.push(TerrainHeightsChanged {
                    entity: Some(entity),
                    patch: self.publish_generation,
                    rect,
                    world_min: [x0, lo, z0],
                    world_max: [x1, hi, z1],
                    generation: self.publish_generation,
                });
            }
        }
    }
}

struct WindowBuildParams<'a> {
    laws: Vec<SandLawQ>,
    global_law: SandLawQ,
    rate_q16: u32,
    uniform_moisture_milli: u16,
    iterations: u32,
    materials: &'a SandMaterialTable,
    material_map: Option<&'a SandMaterialMap>,
    matching_wetness: Option<&'a SandWetnessMask>,
}

fn expanded_trigger_rect(map: &TerrainMap, trigger: SlumpTrigger, min_tan: u32) -> DirtyRect {
    let sx_m = map.sample_spacing().max(1e-4);
    let sz_m = map.sample_spacing_z().max(1e-4);
    let runout_m = if min_tan > 0 {
        (trigger.depth_m.max(0.0) * (Q16_ONE as f32) / (min_tan as f32)).min(64.0)
    } else {
        (trigger.depth_m.max(0.0) * 8.0).min(64.0)
    };
    let extra_c = (runout_m / sx_m).ceil() as u32 + 2;
    let extra_r = (runout_m / sz_m).ceil() as u32 + 2;
    DirtyRect {
        col_start: trigger.rect.col_start.saturating_sub(extra_c),
        col_end: trigger.rect.col_end.saturating_add(extra_c).min(map.width()),
        row_start: trigger.rect.row_start.saturating_sub(extra_r),
        row_end: trigger.rect.row_end.saturating_add(extra_r).min(map.height()),
    }
}

fn build_active_window(
    map: &TerrainMap,
    layers: &TerrainLayers,
    paint: Option<&LayerWeightMap>,
    rect: DirtyRect,
    overlapping: Vec<ActiveSlumpWindow>,
    params: WindowBuildParams<'_>,
) -> Option<ActiveSlumpWindow> {
    let width = map.width();
    let height = map.height();
    let pad_c0 = rect.col_start.saturating_sub(1);
    let pad_c1 = (rect.col_end + 1).min(width);
    let pad_r0 = rect.row_start.saturating_sub(1);
    let pad_r1 = (rect.row_end + 1).min(height);
    let pad_w = pad_c1 - pad_c0;
    let pad_h = pad_r1 - pad_r0;
    let pad_n = (pad_w as usize).saturating_mul(pad_h as usize);
    if pad_w < 2 || pad_h < 2 {
        return None;
    }

    let mut heights_mm = vec![0i32; pad_n];
    let mut original_heights_mm = vec![0i32; pad_n];
    let mut live = vec![0u8; pad_n];
    for row in pad_r0..pad_r1 {
        for col in pad_c0..pad_c1 {
            let local = ((row - pad_r0) * pad_w + (col - pad_c0)) as usize;
            let map_mm = m_to_mm(map.height_at_index((row * width + col) as usize));
            original_heights_mm[local] = map_mm;
            heights_mm[local] = map_mm;
            if col >= rect.col_start && col < rect.col_end && row >= rect.row_start && row < rect.row_end {
                live[local] = 1;
            }
        }
    }

    for prev in overlapping {
        for row in prev.dirty_rect.row_start..prev.dirty_rect.row_end {
            for col in prev.dirty_rect.col_start..prev.dirty_rect.col_end {
                let old_local =
                    ((row - prev.pad_origin[1]) * prev.pad_w + (col - prev.pad_origin[0])) as usize;
                let new_local = ((row - pad_r0) * pad_w + (col - pad_c0)) as usize;
                let map_delta = i64::from(original_heights_mm[new_local])
                    - i64::from(prev.original_heights_mm[old_local]);
                let merged = i64::from(prev.heights_mm[old_local]) + map_delta;
                heights_mm[new_local] =
                    i32::try_from(merged.clamp(i64::from(i32::MIN), i64::from(i32::MAX))).unwrap_or(0);
            }
        }
    }

    let moisture_milli = params
        .matching_wetness
        .map(|mask| {
            let mut samples = Vec::with_capacity(pad_n);
            for row in pad_r0..pad_r1 {
                for col in pad_c0..pad_c1 {
                    samples.push(mask.moisture_milli[(row * width + col) as usize]);
                }
            }
            samples
        })
        .unwrap_or_default();

    let matching_mat_map = params.material_map.filter(|m| m.matches_grid(width, height));
    let pad_rect = DirtyRect {
        col_start: pad_c0,
        col_end: pad_c1,
        row_start: pad_r0,
        row_end: pad_r1,
    };
    let material_ids = if let Some(mat_map) = matching_mat_map {
        let mut ids = Vec::with_capacity(pad_n);
        for row in pad_r0..pad_r1 {
            for col in pad_c0..pad_c1 {
                ids.push(mat_map.material_ids[(row * width + col) as usize]);
            }
        }
        ids
    } else if !params.materials.is_default() {
        sample_terrain_material_ids(map, layers, paint, pad_rect)
    } else {
        Vec::new()
    };

    let spacing_x_mm = m_to_mm(map.sample_spacing().max(1e-4)).max(1);
    let spacing_z_mm = m_to_mm(map.sample_spacing_z().max(1e-4)).max(1);
    let min_mm = m_to_mm(map.height_offset());
    let max_mm = m_to_mm(map.height_offset() + map.height_scale());
    let initial_sum_mm = heights_mm.iter().fold(0i64, |acc, h| acc + i64::from(*h));

    Some(ActiveSlumpWindow {
        dirty_rect: rect,
        pad_origin: [pad_c0, pad_r0],
        pad_w,
        pad_h,
        heights_mm,
        original_heights_mm,
        live,
        moisture_milli,
        uniform_moisture_milli: params.uniform_moisture_milli,
        material_ids,
        laws: params.laws,
        global_law: params.global_law,
        spacing_x_mm,
        spacing_z_mm,
        rate_q16: params.rate_q16,
        min_mm: min_mm.min(max_mm),
        max_mm: min_mm.max(max_mm),
        iterations_left: params.iterations,
        iterations_run: 0,
        initial_sum_mm,
    })
}

fn active_min_positive_tan(
    laws: &[SandLawQ],
    global: SandLawQ,
    has_mask: bool,
    uniform_moisture: u16,
) -> u32 {
    let mut best = u32::MAX;
    let check = |law: SandLawQ, best: &mut u32| {
        if has_mask {
            for t in [law.dry_q16, law.wet_q16, law.soaked_q16] {
                if t > 0 && t < *best {
                    *best = t;
                }
            }
        } else {
            let t = repose_tan_q16(law, uniform_moisture);
            if t > 0 && t < *best {
                *best = t;
            }
        }
    };
    if laws.is_empty() {
        check(global, &mut best);
    } else {
        for &law in laws {
            check(law, &mut best);
        }
    }
    if best == u32::MAX { 0 } else { best }
}

/// ECS system (`Update`, before [`step_sand_slump`]): tracks active [`SandDragBody`] entities and
/// carves mass-conserving furrows into the first terrain when a body moves, queuing slump triggers
/// automatically (ADR-16944).
#[tracing::instrument(skip_all, target = "regia_terrain")]
pub fn track_dragged_sand_bodies(
    mut bodies: Query<&mut SandDragBody>,
    mut terrains: Query<(Entity, &mut Terrain)>,
) {
    let Some(target_entity) = terrains.iter().map(|(e, _)| e).min_by_key(|e| e.to_bits()) else {
        return;
    };
    let Ok((_, mut terrain)) = terrains.get_mut(target_entity) else {
        return;
    };
    for mut body in &mut bodies {
        if !body.active || body.radius_m <= 0.0 || body.depth_m <= 0.0 {
            body.last_xz = Some(body.position_xz);
            continue;
        }
        let pos = body.position_xz;
        if let Some(prev) = body.last_xz {
            let dx = pos[0] - prev[0];
            let dz = pos[1] - prev[1];
            if dx * dx + dz * dz > 1e-4 {
                let terrain = terrain.as_mut();
                if let Ok(dirty) = apply_drag_furrow(&mut terrain.map, prev, pos, body.radius_m, body.depth_m)
                    && !dirty.is_empty()
                {
                    terrain.minmax.update_region(&terrain.map, &dirty);
                }
                body.last_xz = Some(pos);
            }
        } else {
            body.last_xz = Some(pos);
        }
    }
}

/// Bundled optional ECS inputs for [`step_sand_slump`] and [`step_sand_slump_fixed`].
#[derive(SystemParam)]
pub struct SandSlumpInputs<'w> {
    settings: Option<Res<'w, SandSlumpSettings>>,
    deform: Option<Res<'w, TerrainDeformation>>,
    materials: Option<Res<'w, SandMaterialTable>>,
    material_map: Option<Res<'w, SandMaterialMap>>,
    wetness: Option<Res<'w, SandWetnessMask>>,
    patches: Option<Res<'w, TerrainHeightPatches>>,
    gpu: Option<Res<'w, GpuSandSlumpHandle>>,
}

fn resolved_inputs(
    inputs: &SandSlumpInputs<'_>,
) -> (
    SandSlumpSettings,
    SandMaterialTable,
    Option<SandMaterialMap>,
    Option<SandWetnessMask>,
) {
    let settings = inputs
        .settings
        .as_deref()
        .copied()
        .or_else(|| inputs.deform.as_deref().map(TerrainDeformation::slump_settings))
        .unwrap_or_default();
    let materials = inputs
        .materials
        .as_deref()
        .cloned()
        .or_else(|| inputs.deform.as_deref().map(|d| d.material_table().clone()))
        .unwrap_or_default();
    let material_map = inputs
        .material_map
        .as_deref()
        .cloned()
        .or_else(|| inputs.deform.as_deref().and_then(|d| d.material_map().cloned()));
    let wetness = inputs
        .wetness
        .as_deref()
        .cloned()
        .or_else(|| inputs.deform.as_deref().and_then(|d| d.wetness_mask().cloned()));
    (settings, materials, material_map, wetness)
}

fn run_sand_slump_step(
    runtime: &mut SandSlumpRuntime,
    inputs: &SandSlumpInputs<'_>,
    terrains: &mut Query<(
        Entity,
        &mut Terrain,
        Option<&TerrainPaint>,
        Option<&mut TerrainEdits>,
    )>,
    changed: &mut MessageWriter<TerrainHeightsChanged>,
    allow_gpu_authoritative: bool,
) {
    let Some(target_entity) = terrains.iter().map(|(e, ..)| e).min_by_key(|e| e.to_bits()) else {
        return;
    };
    let Ok((entity, mut terrain, paint, edits)) = terrains.get_mut(target_entity) else {
        return;
    };
    let triggers = if runtime.auto_wake() {
        terrain.map.take_slump_triggers()
    } else {
        let _ = terrain.map.take_slump_triggers();
        Vec::new()
    };
    if triggers.is_empty() && runtime.is_sleeping() {
        runtime.last_frame_cells = 0;
        return;
    }

    let (settings, materials, material_map, wetness) = resolved_inputs(inputs);
    for trigger in triggers {
        runtime.wake_trigger(
            &terrain.map,
            &terrain.layers,
            paint.map(|p| &p.0),
            trigger,
            &settings,
            &materials,
            material_map.as_ref(),
            wetness.as_ref(),
        );
    }

    let mut out_msgs = Vec::new();
    runtime.step_active_windows(
        &mut terrain,
        edits.map(Mut::into_inner),
        inputs.patches.as_deref(),
        inputs.gpu.as_deref(),
        allow_gpu_authoritative,
        entity,
        &mut out_msgs,
    );
    for msg in out_msgs {
        changed.write(msg);
    }
}

/// ECS system (`Update`, after [`crate::apply_terrain_height_patches`]): wakes dirty slump windows
/// from direct terrain deformations and relaxes active windows within [`SandSlumpBudget`].
///
/// Skipped when [`SandSlumpRuntime::deterministic_sim`] is `true` (in networked or replayed mode
/// [`step_sand_slump_fixed`] on `FixedUpdate` owns authoritative heights).
#[tracing::instrument(skip_all, target = "regia_terrain")]
pub fn step_sand_slump(
    mut runtime: ResMut<SandSlumpRuntime>,
    inputs: SandSlumpInputs<'_>,
    mut terrains: Query<(
        Entity,
        &mut Terrain,
        Option<&TerrainPaint>,
        Option<&mut TerrainEdits>,
    )>,
    mut changed: MessageWriter<TerrainHeightsChanged>,
) {
    if runtime.deterministic_sim() {
        return;
    }
    run_sand_slump_step(&mut runtime, &inputs, &mut terrains, &mut changed, true);
}

/// ECS system (`FixedUpdate`): deterministic CPU-authoritative slump step active when
/// [`SandSlumpRuntime::deterministic_sim`] is `true`.
#[tracing::instrument(skip_all, target = "regia_terrain")]
pub fn step_sand_slump_fixed(
    mut runtime: ResMut<SandSlumpRuntime>,
    inputs: SandSlumpInputs<'_>,
    mut terrains: Query<(
        Entity,
        &mut Terrain,
        Option<&TerrainPaint>,
        Option<&mut TerrainEdits>,
    )>,
    mut changed: MessageWriter<TerrainHeightsChanged>,
) {
    if !runtime.deterministic_sim() {
        return;
    }
    run_sand_slump_step(&mut runtime, &inputs, &mut terrains, &mut changed, false);
}
