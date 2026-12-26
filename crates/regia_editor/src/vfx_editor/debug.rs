// SPDX-License-Identifier: MPL-2.0
//! The VFX editor's Debug tab: the effect instances running in the scene (the play world while
//! playing, else the edit world) with their significance state, a per-system cost table
//! aggregated from them, and the significance caps of every quality tier side by side, with how
//! the running scene and the open effect fit each tier.
//!
//! Watching is view state (ADR-13425): nothing here edits a document or the scene, so nothing
//! goes on the undo stack. [`pump`] takes the snapshot once per editor frame while the tab is open
//! or an agent watches; its cost is one pass over the live instances plus a sort of the
//! significance entries.

use std::collections::BTreeMap;

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use regia_render::QualityTier;
use regia_vfx::scene::{VfxBudgetStats, VfxInstanceStats};
use regia_vfx::significance::{SignificanceCaps, SignificanceStats};
use regia_vfx::{VfxScene, VfxSettings};
use serde_json::{Value, json};

use super::VfxEditorPanel;
use crate::data_panels::{PanelError, opt_bool};
use crate::viewport_agent::Handler;

const HINT: &str = "see book/agents/vfx.md";

/// Most instance rows `editor.vfx_debug` returns.
pub const INSTANCE_CAP: usize = 4096;
/// Longest instance filter, bytes.
pub const FILTER_MAX: usize = 256;

/// The error codes of `editor.vfx_debug`.
pub const ERROR_CODES: &[&str] = &["vfx_debug_bad_value"];

/// Which world a snapshot was taken from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Source {
    /// No snapshot yet, or neither world has a VFX scene.
    #[default]
    None,
    /// The edit world.
    Edit,
    /// The play-in-editor world.
    Play,
}

impl Source {
    /// The name the agent surface reports (`none`, `edit`, `play`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Edit => "edit",
            Self::Play => "play",
        }
    }
}

/// One effect system's share of the running scene: its live instances summed.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SystemRow {
    /// The library name the instances play.
    pub effect: String,
    /// Live instances.
    pub instances: u32,
    /// Of those, the ones still spawning.
    pub active: u32,
    /// Live particles across the instances.
    pub live: u32,
    /// The most live particles one instance holds.
    pub peak: u32,
    /// The system's per-instance budget.
    pub budget: u32,
    /// Instances at their budget (the scheduler never spawns past it).
    pub over_budget: u32,
}

/// Sums `instances` per effect into `out`, most live particles first (ties by name).
pub fn aggregate(instances: &[VfxInstanceStats], out: &mut Vec<SystemRow>) {
    out.clear();
    let mut by_name: BTreeMap<&str, SystemRow> = BTreeMap::new();
    for i in instances {
        let row = by_name.entry(i.effect.as_str()).or_insert_with(|| SystemRow {
            effect: i.effect.clone(),
            budget: i.budget,
            ..SystemRow::default()
        });
        row.instances += 1;
        row.active += u32::from(i.active);
        row.live = row.live.saturating_add(i.live);
        row.peak = row.peak.max(i.live);
        row.budget = row.budget.max(i.budget);
        row.over_budget += u32::from(i.budget > 0 && i.live >= i.budget);
    }
    out.extend(by_name.into_values());
    out.sort_by(|a, b| b.live.cmp(&a.live).then_with(|| a.effect.cmp(&b.effect)));
}

/// One quality tier's significance caps beside what the scene and the open effect need.
#[derive(Clone, Debug, PartialEq)]
pub struct TierRow {
    /// The tier.
    pub tier: QualityTier,
    /// Instances that spawn at most.
    pub max_instances: u32,
    /// Of those, the ones at the full rate.
    pub full_instances: u32,
    /// Particles spawned per update at most.
    pub max_spawns: u32,
    /// Live particles at most.
    pub max_live: u32,
    /// The running scene's instances and live particles are within both caps (`None`: no scene).
    pub scene_fits: Option<bool>,
    /// Copies of the open effect, at its measured live count, the tier runs at once (`None`: no
    /// effect open).
    pub effect_copies: Option<u32>,
}

/// The caps of every tier in [`QualityTier::EVERY`] order (cheapest first). `scene` is the running
/// scene's `(instances, live particles)`; `effect_live` the open effect's measured live count.
#[must_use]
pub fn tier_rows(scene: Option<(u32, u32)>, effect_live: Option<u32>) -> Vec<TierRow> {
    QualityTier::EVERY
        .iter()
        .map(|&tier| {
            let caps = regia_vfx::quality::significance_caps(tier);
            let max_instances = caps.max_instances.unwrap_or(u32::MAX);
            let max_live = caps.max_live.unwrap_or(u32::MAX);
            TierRow {
                tier,
                max_instances,
                full_instances: caps.full_instances.unwrap_or(max_instances),
                max_spawns: caps.max_spawns_per_frame.unwrap_or(u32::MAX),
                max_live,
                scene_fits: scene.map(|(n, live)| n <= max_instances && live <= max_live),
                effect_copies: effect_live.map(|live| (max_live / live.max(1)).min(max_instances)),
            }
        })
        .collect()
}

/// Every tier whose caps equal the scene's, in [`QualityTier::EVERY`] order. Tiers that share
/// caps all match, since the caps alone cannot tell them apart; empty for custom caps.
#[must_use]
pub fn matching_tiers(caps: &SignificanceCaps) -> Vec<QualityTier> {
    QualityTier::EVERY
        .into_iter()
        .filter(|t| regia_vfx::quality::significance_caps(*t).sanitized() == *caps)
        .collect()
}

/// One snapshot of a running scene.
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    /// The world it came from.
    pub source: Source,
    /// The particle pool capacity (the global budget).
    pub capacity: u32,
    /// The alpha (smoke) budget.
    pub smoke_budget: u32,
    /// What the CPU budgets count, with every live instance.
    pub stats: VfxBudgetStats,
    /// Each instance's significance state name, aligned with `stats.instances` (`None`: unranked).
    pub states: Vec<Option<&'static str>>,
    /// Per-system rows ([`aggregate`]).
    pub systems: Vec<SystemRow>,
    /// The last ranking's counts.
    pub significance: SignificanceStats,
    /// The tiers whose caps the scene runs with ([`matching_tiers`]).
    pub tiers: Vec<QualityTier>,
}

impl Snapshot {
    /// The snapshot of `world`'s VFX scene, or `None` when it has none.
    #[must_use]
    pub fn of(world: &World, source: Source) -> Option<Self> {
        let scene = world.get_resource::<VfxScene>()?;
        let profile = world
            .get_resource::<VfxSettings>()
            .map(|s| s.profile)
            .unwrap_or_default();
        let stats = scene.budget_stats();
        let significance = scene.significance();
        let mut ranked: Vec<(u64, &'static str)> = significance
            .entries()
            .filter_map(|e| e.state.map(|s| (e.id, s.name())))
            .collect();
        ranked.sort_unstable_by_key(|(id, _)| *id);
        let states = stats
            .instances
            .iter()
            .map(|i| {
                ranked
                    .binary_search_by_key(&i.id, |(id, _)| *id)
                    .ok()
                    .map(|k| ranked[k].1)
            })
            .collect();
        let mut systems = Vec::new();
        aggregate(&stats.instances, &mut systems);
        Some(Self {
            source,
            capacity: profile.particle_capacity,
            smoke_budget: profile.smoke_budget,
            states,
            systems,
            significance: significance.stats().clone(),
            tiers: matching_tiers(significance.caps()),
            stats,
        })
    }
}

/// The Debug tab's state: view state only, never on the undo stack.
#[derive(Resource, Debug, Default)]
pub struct VfxDebug {
    /// The VFX editor shows the Debug tab (it watches while shown).
    pub open: bool,
    /// An agent watches (`editor.vfx_debug`), so the snapshot follows the play world with the tab
    /// closed.
    pub watch: bool,
    /// Freezes the snapshot for inspection.
    pub paused: bool,
    /// Instance filter: whitespace-separated terms, any term, ASCII case-insensitive, over the
    /// effect name and significance state.
    pub filter: String,
    frames: u64,
    snapshot: Option<Snapshot>,
}

impl VfxDebug {
    /// True while [`pump`] takes snapshots.
    #[must_use]
    pub fn watching(&self) -> bool {
        (self.open || self.watch) && !self.paused
    }

    /// The last snapshot.
    #[must_use]
    pub fn snapshot(&self) -> Option<&Snapshot> {
        self.snapshot.as_ref()
    }

    /// Snapshots taken since the debug state was created.
    #[must_use]
    pub fn frames(&self) -> u64 {
        self.frames
    }

    /// Takes a snapshot now: the play world's scene when `play` has one, else the edit world's.
    pub fn take(&mut self, edit: &World, play: Option<&World>) {
        self.frames += 1;
        self.snapshot = match play.and_then(|w| Snapshot::of(w, Source::Play)) {
            Some(s) => Some(s),
            None => Snapshot::of(edit, Source::Edit),
        };
    }
}

/// Once per editor frame: refreshes the snapshot while the Debug tab is open or an agent watches
/// (and it is not paused). Does nothing without the debug state.
pub fn pump(edit: &mut World, play: Option<&mut World>) {
    if !edit.get_resource::<VfxDebug>().is_some_and(VfxDebug::watching) {
        return;
    }
    let _span = tracing::info_span!("vfx_debug_pump").entered();
    let Some(mut debug) = edit.remove_resource::<VfxDebug>() else {
        return;
    };
    debug.take(edit, play.as_deref());
    edit.insert_resource(debug);
}

/// True when the filter selects an instance with this effect name and state.
#[must_use]
pub fn matches(filter: &str, effect: &str, state: Option<&str>) -> bool {
    let mut terms = filter.split_whitespace().peekable();
    if terms.peek().is_none() {
        return true;
    }
    let contains = |h: &str, n: &str| {
        let (h, n) = (h.as_bytes(), n.as_bytes());
        n.is_empty() || h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
    };
    terms.any(|t| contains(effect, t) || state.is_some_and(|s| contains(s, t)))
}

/// The open effect's name, per-instance budget and measured live particles (the cost table's
/// alive column summed), or `None` with no effect open.
fn open_effect(panel: &mut VfxEditorPanel) -> Option<(String, u32, u32)> {
    let alive = super::panel::measured_alive(panel)?;
    let def = &panel.doc()?.state.def;
    Some((def.name.clone(), def.system.budget, alive))
}

fn playing(world: &World) -> bool {
    world
        .get_resource::<crate::pie::PieStatus>()
        .is_some_and(|s| s.mode.is_some())
}

fn cap(v: u32) -> String {
    if v == u32::MAX {
        "∞".to_owned()
    } else {
        v.to_string()
    }
}

/// Draws the Debug tab. `panel` is the VFX editor (for the open effect's measured cost).
pub fn debug_tab(ui: &mut egui::Ui, world: &mut World, panel: &mut VfxEditorPanel) {
    let _span = tracing::info_span!("vfx_editor.debug_tab").entered();
    let mut debug = world.remove_resource::<VfxDebug>().unwrap_or_default();
    debug.open = true;
    // The first frame the tab shows, before any pump: take one now outside play.
    if debug.snapshot.is_none() && !playing(world) {
        debug.take(world, None);
    }
    let effect = open_effect(panel);
    tab_body(ui, &mut debug, effect.as_ref());
    world.insert_resource(debug);
}

fn tab_body(ui: &mut egui::Ui, debug: &mut VfxDebug, effect: Option<&(String, u32, u32)>) {
    let tokens = crate::theme::ui_tokens(ui.ctx());
    ui.horizontal(|ui| {
        ui.checkbox(&mut debug.paused, tr!("ed-vfx-editor-debug-pause", "Pause"))
            .on_hover_text(tr!(
                "ed-vfx-editor-debug-pause-tip",
                "Freeze the snapshot to inspect it"
            ));
        let source = match debug.snapshot.as_ref().map(|s| s.source) {
            Some(Source::Play) => tr!("ed-vfx-editor-debug-source-play", "Play world"),
            Some(Source::Edit) => tr!("ed-vfx-editor-debug-source-edit", "Edit world"),
            _ => tr!("ed-vfx-editor-debug-source-none", "No VFX scene"),
        };
        ui.label(egui::RichText::new(source).strong());
        ui.weak(tr!(
            "ed-vfx-editor-debug-frames",
            "snapshot { $frame }",
            frame = debug.frames
        ));
    });
    let Some(snap) = debug.snapshot.as_ref() else {
        ui.weak(tr!(
            "ed-vfx-editor-debug-empty",
            "Nothing is running: play the level or spawn an effect to watch its instances."
        ));
        scalability(ui, None, &[], effect);
        return;
    };
    let s = &snap.stats;
    ui.label(
        egui::RichText::new(tr!(
            "ed-vfx-editor-debug-totals",
            "{ $live } / { $capacity } particles · { $alpha } / { $smoke } smoke · { $mesh } mesh · { $jobs } jobs ({ $pending } pending)",
            live = s.live,
            capacity = snap.capacity,
            alpha = s.live_alpha,
            smoke = snap.smoke_budget,
            mesh = s.live_mesh,
            jobs = s.last_scheduled,
            pending = s.pending_jobs
        ))
        .small()
        .monospace(),
    );
    let sig = &snap.significance;
    if sig.enabled {
        ui.label(
            egui::RichText::new(tr!(
                "ed-vfx-editor-debug-significance",
                "Significance: { $full } full · { $reduced } reduced · { $paused } paused · { $culled } culled · { $finishing } finishing",
                full = sig.full,
                reduced = sig.reduced,
                paused = sig.paused,
                culled = sig.culled,
                finishing = sig.finishing
            ))
            .small()
            .monospace(),
        );
    } else {
        ui.weak(tr!(
            "ed-vfx-editor-debug-significance-off",
            "Significance ranking is off in this scene."
        ));
    }
    ui.separator();

    let row_h = ui.text_style_height(&egui::TextStyle::Small) + 2.0;
    ui.label(egui::RichText::new(tr!("ed-vfx-editor-debug-systems", "Cost per system")).strong());
    ui.label(
        egui::RichText::new(tr!(
            "ed-vfx-editor-debug-systems-head",
            "system  instances  active  live  share  peak / budget  over"
        ))
        .small()
        .monospace()
        .color(tokens.muted),
    );
    let total = s.live.max(1) as f32;
    egui::ScrollArea::vertical()
        .id_salt("vfx-debug-systems")
        .max_height(row_h * 8.0)
        .show_rows(ui, row_h, snap.systems.len(), |ui, range| {
            for r in &snap.systems[range] {
                let text = format!(
                    "{:<20} {:>5} {:>5} {:>7} {:>5.1}% {:>6} / {:<6} {:>3}",
                    r.effect,
                    r.instances,
                    r.active,
                    r.live,
                    100.0 * r.live as f32 / total,
                    r.peak,
                    r.budget,
                    r.over_budget
                );
                let mut rich = egui::RichText::new(text).small().monospace();
                if r.over_budget > 0 {
                    rich = rich.color(tokens.warn);
                }
                ui.label(rich);
            }
        });
    ui.separator();

    ui.label(egui::RichText::new(tr!("ed-vfx-editor-debug-instances", "Running instances")).strong());
    ui.horizontal(|ui| {
        let label = ui.label(tr!("ed-vfx-editor-debug-filter", "Filter"));
        let edit = ui
            .add(
                crate::controls::floor_singleline(ui, &mut debug.filter)
                    .desired_width(160.0)
                    .hint_text(tr!("ed-vfx-editor-debug-filter-hint", "effect or state")),
            )
            .labelled_by(label.id);
        if edit.changed() && debug.filter.len() > FILTER_MAX {
            let mut cut = FILTER_MAX;
            while !debug.filter.is_char_boundary(cut) {
                cut -= 1;
            }
            debug.filter.truncate(cut);
        }
    });
    let Some(snap) = debug.snapshot.as_ref() else {
        return;
    };
    let shown: Vec<usize> = (0..snap.stats.instances.len())
        .filter(|&k| matches(&debug.filter, &snap.stats.instances[k].effect, snap.states[k]))
        .collect();
    let spawning = tr!("ed-vfx-editor-debug-spawning", "spawning");
    let ending = tr!("ed-vfx-editor-debug-ending", "ending");
    egui::ScrollArea::vertical()
        .id_salt("vfx-debug-instances")
        .max_height(row_h * 10.0)
        .show_rows(ui, row_h, shown.len(), |ui, range| {
            for &k in &shown[range] {
                let i = &snap.stats.instances[k];
                let text = format!(
                    "#{:<6} {:<20} {:<9} {:>6} / {:<6} {:<8} {:>6.1} s",
                    i.id,
                    i.effect,
                    snap.states[k].unwrap_or("-"),
                    i.live,
                    i.budget,
                    if i.active { &spawning } else { &ending },
                    i.age
                );
                let mut rich = egui::RichText::new(text).small().monospace();
                if !i.active {
                    rich = rich.color(tokens.muted);
                }
                ui.label(rich);
            }
        });
    ui.separator();
    scalability(
        ui,
        Some((snap.stats.instances.len() as u32, snap.stats.live)),
        &snap.tiers,
        effect,
    );
}

fn scalability(
    ui: &mut egui::Ui,
    scene: Option<(u32, u32)>,
    tiers: &[QualityTier],
    effect: Option<&(String, u32, u32)>,
) {
    let tokens = crate::theme::ui_tokens(ui.ctx());
    ui.label(egui::RichText::new(tr!("ed-vfx-editor-debug-tiers", "Scalability by tier")).strong());
    let rows = tier_rows(scene, effect.map(|e| e.2));
    let yes = tr!("ed-vfx-editor-debug-yes", "yes");
    let no = tr!("ed-vfx-editor-debug-no", "no");
    egui::ScrollArea::horizontal()
        .id_salt("vfx-debug-tiers-scroll")
        .show(ui, |ui| {
            egui::Grid::new("vfx-debug-tiers")
                .num_columns(rows.len() + 1)
                .striped(true)
                .show(ui, |ui| {
                    ui.label("");
                    for r in &rows {
                        let mut name = egui::RichText::new(r.tier.name()).strong();
                        if tiers.contains(&r.tier) {
                            name = name.color(tokens.accents.active);
                        }
                        ui.label(name);
                    }
                    ui.end_row();
                    let line = |ui: &mut egui::Ui, title: String, cells: &mut dyn Iterator<Item = String>| {
                        ui.label(title);
                        for c in cells {
                            ui.label(egui::RichText::new(c).monospace());
                        }
                        ui.end_row();
                    };
                    line(
                        ui,
                        tr!("ed-vfx-editor-debug-tier-instances", "Instances"),
                        &mut rows.iter().map(|r| cap(r.max_instances)),
                    );
                    line(
                        ui,
                        tr!("ed-vfx-editor-debug-tier-full", "Full rate"),
                        &mut rows.iter().map(|r| cap(r.full_instances)),
                    );
                    line(
                        ui,
                        tr!("ed-vfx-editor-debug-tier-spawns", "Spawns per update"),
                        &mut rows.iter().map(|r| cap(r.max_spawns)),
                    );
                    line(
                        ui,
                        tr!("ed-vfx-editor-debug-tier-live", "Live particles"),
                        &mut rows.iter().map(|r| cap(r.max_live)),
                    );
                    if scene.is_some() {
                        line(
                            ui,
                            tr!("ed-vfx-editor-debug-tier-scene", "Scene fits"),
                            &mut rows.iter().map(|r| {
                                if r.scene_fits == Some(true) {
                                    yes.clone()
                                } else {
                                    no.clone()
                                }
                            }),
                        );
                    }
                    if let Some((name, _, _)) = effect {
                        line(
                            ui,
                            tr!(
                                "ed-vfx-editor-debug-tier-copies",
                                "Copies of { $effect }",
                                effect = name.as_str()
                            ),
                            &mut rows.iter().map(|r| r.effect_copies.map_or_else(String::new, cap)),
                        );
                    }
                });
        });
    if tiers.is_empty() && scene.is_some() {
        ui.weak(tr!(
            "ed-vfx-editor-debug-tier-custom",
            "The scene's caps match no tier exactly (custom or per-system caps)."
        ));
    }
}

// ---------------------------------------------------------------------------------------------
// Agent surface.

fn err(message: impl Into<String>) -> RpcError {
    PanelError::new("vfx_debug_bad_value", message).rpc(HINT)
}

/// The `editor.vfx_debug` result for `debug`, at most `limit` instance rows passing `filter`.
#[must_use]
pub fn state_json(
    debug: &VfxDebug,
    effect: Option<&(String, u32, u32)>,
    limit: usize,
    filter: &str,
) -> Value {
    let snap = debug.snapshot.as_ref();
    let scene = snap.map(|s| (s.stats.instances.len() as u32, s.stats.live));
    let tiers: Vec<Value> = tier_rows(scene, effect.map(|e| e.2))
        .iter()
        .map(|r| {
            let n = |v: u32| if v == u32::MAX { Value::Null } else { json!(v) };
            json!({
                "tier": r.tier.name(),
                "max_instances": n(r.max_instances),
                "full_instances": n(r.full_instances),
                "max_spawns_per_update": n(r.max_spawns),
                "max_live": n(r.max_live),
                "scene_fits": r.scene_fits,
                "effect_copies": r.effect_copies,
            })
        })
        .collect();
    let effect = effect.map(|(name, budget, live)| json!({ "name": name, "budget": budget, "live": live }));
    let Some(snap) = snap else {
        return json!({
            "source": Source::None.name(),
            "watching": debug.watching(),
            "paused": debug.paused,
            "frames": debug.frames,
            "filter": debug.filter,
            "scene": Value::Null,
            "systems": [],
            "instances_total": 0,
            "instances": [],
            "tiers": tiers,
            "effect": effect,
        });
    };
    let s = &snap.stats;
    let mut instances = Vec::new();
    let mut matched = 0usize;
    for (i, state) in s.instances.iter().zip(&snap.states) {
        if !matches(filter, &i.effect, *state) {
            continue;
        }
        matched += 1;
        if instances.len() < limit {
            instances.push(json!({
                "id": i.id,
                "effect": i.effect,
                "state": state,
                "live": i.live,
                "budget": i.budget,
                "active": i.active,
                "age": i.age,
            }));
        }
    }
    let systems: Vec<Value> = snap
        .systems
        .iter()
        .map(|r| {
            json!({
                "effect": r.effect,
                "instances": r.instances,
                "active": r.active,
                "live": r.live,
                "share": if s.live == 0 { 0.0 } else { f64::from(r.live) / f64::from(s.live) },
                "peak": r.peak,
                "budget": r.budget,
                "over_budget": r.over_budget,
            })
        })
        .collect();
    let sig = &snap.significance;
    json!({
        "source": snap.source.name(),
        "watching": debug.watching(),
        "paused": debug.paused,
        "frames": debug.frames,
        "filter": debug.filter,
        "scene": {
            "capacity": snap.capacity,
            "smoke_budget": snap.smoke_budget,
            "live": s.live,
            "live_alpha": s.live_alpha,
            "live_mesh": s.live_mesh,
            "last_scheduled": s.last_scheduled,
            "pending_jobs": s.pending_jobs,
            "tiers": snap.tiers.iter().copied().map(QualityTier::name).collect::<Vec<_>>(),
            "significance": {
                "enabled": sig.enabled,
                "full": sig.full,
                "reduced": sig.reduced,
                "paused": sig.paused,
                "culled": sig.culled,
                "finishing": sig.finishing,
            },
        },
        "systems": systems,
        "instances_total": matched,
        "instances": instances,
        "tiers": tiers,
        "effect": effect,
    })
}

fn vfx_debug(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let limit = match params.get("instances") {
        None | Some(Value::Null) => 200,
        Some(v) => v
            .as_u64()
            .ok_or_else(|| err("`instances` must be a whole number"))?
            .min(INSTANCE_CAP as u64) as usize,
    };
    let filter = match params.get("filter") {
        None | Some(Value::Null) => None,
        Some(Value::String(f)) if f.len() <= FILTER_MAX => Some(f.clone()),
        Some(Value::String(_)) => {
            return Err(err(format!("`filter` is longer than {FILTER_MAX} bytes")));
        }
        Some(_) => return Err(err("`filter` must be a string")),
    };
    let watch = opt_bool(params, "watch")?;
    let paused = opt_bool(params, "paused")?;
    let is_playing = playing(world);
    let mut debug = world.remove_resource::<VfxDebug>().unwrap_or_default();
    // While playing the editor frame refreshes the snapshot, so an agent read starts watching.
    debug.watch = watch.unwrap_or(debug.watch || is_playing);
    if let Some(p) = paused {
        debug.paused = p;
    }
    if !is_playing && !debug.paused {
        debug.take(world, None);
    }
    let filter = filter.unwrap_or_else(|| debug.filter.clone());
    let effect = world
        .get_resource_mut::<VfxEditorPanel>()
        .and_then(|mut panel| open_effect(&mut panel));
    let out = state_json(&debug, effect.as_ref(), limit, &filter);
    world.insert_resource(debug);
    Ok(out)
}

const PARAMS: &[ParamSchema] = &[
    ParamSchema {
        name: "instances",
        kind: "integer",
        required: false,
        description: "Instance rows to return (default 200, at most 4096).",
    },
    ParamSchema {
        name: "filter",
        kind: "string",
        required: false,
        description: "Instance filter for this call (default: the tab's): whitespace-separated terms, any term, \
            ASCII case-insensitive, over the effect name and significance state.",
    },
    ParamSchema {
        name: "watch",
        kind: "boolean",
        required: false,
        description: "Keep the snapshot following the play world with the Debug tab closed (default: on once \
            read while playing).",
    },
    ParamSchema {
        name: "paused",
        kind: "boolean",
        required: false,
        description: "Freeze (true) or resume (false) the snapshot.",
    },
];

const RESULT: &str = "{ source, watching, paused, frames, filter, scene: { capacity, smoke_budget, live, live_alpha, \
    live_mesh, last_scheduled, pending_jobs, tiers, significance: { enabled, full, reduced, paused, culled, finishing } } \
    | null, systems: [{ effect, instances, active, live, share, peak, budget, over_budget }], instances_total, \
    instances: [{ id, effect, state, live, budget, active, age }], tiers: [{ tier, max_instances, full_instances, \
    max_spawns_per_update, max_live, scene_fits, effect_copies }], effect: { name, budget, live } | null }";

/// The VFX debugging agent surface.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.vfx_debug",
            tool: "vfx_debug",
            description: "VFX debugging (VFX editor → Debug tab): the effect instances running in the scene (the play \
                world while playing, else the edit world) with live particles, budget and significance state, the \
                cost per system, and every quality tier's significance caps side by side with whether the scene and \
                how many copies of the open effect fit. View state only: never an undo step.",
            params: PARAMS,
            result: RESULT,
            mutating: false,
            permission: Permission::Read,
        },
        vfx_debug as Handler,
    )]
}

#[cfg(test)]
mod tests;
