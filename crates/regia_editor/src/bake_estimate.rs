// SPDX-License-Identifier: MPL-2.0
//! Bake cost estimates before a lightmap or GI bake (`book/agents/bake-estimate.md`, ADR-13247).
//!
//! Before a bake starts, the Lightmaps panel shows each static mesh's estimated texel count and
//! texel memory, and the Bake panel shows the GI volume's probe count and memory with each static
//! mesh's share of the probes. A bake whose estimate is above its budget preference
//! (`bake.lightmap_budget_mb`, `bake.gi_budget_mb`) is refused with advice: the density or probe
//! spacing that fits, and the objects that cost the most. A dry run is never refused.
//!
//! The lightmap estimate takes each object's surface as the surface of its world bounding box
//! (exact for a box, an upper bound for most closed shapes inside it), at the bake's density times
//! the object's `LightmapSurface::density_scale`, laid out as one square rect, stored in the bake's
//! texel encoding (`LightmapTexelEncoding::section_bytes`). The GI estimate counts the volume's
//! probes (`BakeVolume::probe_count`) at the runtime's per-probe size (`docs/formats/bake-ron.md`:
//! meta, five SH records and the moment map); an object's share is the probes inside its bounds.

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_asset::baked_gi::{
    GI_COMPONENTS, META_RECORD_BYTES, MOMENT_TEXEL_BYTES, RUNTIME_BRICK_BYTES, SH_RECORD_BYTES,
};
use regia_asset::lightmap::LightmapTexelEncoding;
use regia_core::math::Vec3;
use regia_ecs::prelude::*;
use regia_render::MeshSource;
use regia_scene::components::LightmapSurface;
use regia_scene::prelude::GiMobility;
use serde_json::{Value, json};

use crate::bake_panel::{BakeVolume, MAX_SPACING};
use crate::editor_prefs::EditorPreferences;
use crate::viewport_agent::Handler;

/// The preference that holds the lightmap memory budget, MiB (default 256).
pub const PREF_LIGHTMAP_BUDGET_MB: &str = "bake.lightmap_budget_mb";
/// The preference that holds the GI volume memory budget, MiB (default 256).
pub const PREF_GI_BUDGET_MB: &str = "bake.gi_budget_mb";
/// The moment map side a bake description gets when it names none (`docs/formats/bake-ron.md`).
pub const DEFAULT_MOMENT_RESOLUTION: u64 = 4;
/// Object rows the method returns, largest first; `truncated` says when more were left out.
pub const MAX_OBJECT_ROWS: usize = 500;
/// Object rows the panels list, largest first.
const PANEL_ROWS: usize = 8;
/// Objects the advice names.
const ADVICE_OBJECTS: usize = 3;
/// Steps the fitting setting takes past its first guess before it gives up.
const FIT_STEPS: usize = 64;
/// The smallest density the advice names, texels per metre.
const MIN_DENSITY: f32 = 0.1;

const MIB: u64 = 1 << 20;

/// What one object costs.
#[derive(Clone, Debug, PartialEq)]
pub struct ObjectEstimate {
    /// The entity.
    pub entity: Entity,
    /// Its outliner name.
    pub name: String,
    /// Lightmap texels, or GI probes inside its bounds.
    pub count: u64,
    /// The memory those take, bytes.
    pub bytes: u64,
}

/// Which bake an estimate is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EstimateKind {
    /// `regia bake-lightmaps`: the count is texels.
    Lightmap,
    /// `regia bake-gi`: the count is probes.
    Gi,
}

/// The estimate of one bake.
#[derive(Clone, Debug, PartialEq)]
pub struct BakeEstimate {
    /// Which bake.
    pub kind: EstimateKind,
    /// Every object, largest memory first.
    pub objects: Vec<ObjectEstimate>,
    /// Lightmap texels over every object, or the volume's probes.
    pub count: u64,
    /// The bake's memory, bytes.
    pub bytes: u64,
    /// The budget preference, bytes.
    pub budget_bytes: u64,
    /// The density (texels per metre) or probe spacing (metres) the estimate is at.
    pub setting: f32,
    /// The density or spacing that fits the budget, checked against the same estimate: equal to
    /// `setting` when it already fits.
    pub fitting: f32,
}

impl BakeEstimate {
    /// `true` when the estimate is above the budget.
    #[must_use]
    pub fn over_budget(&self) -> bool {
        self.bytes > self.budget_bytes
    }

    /// The density (lightmap, texels per metre) or spacing (GI, metres) that fits the budget.
    #[must_use]
    pub fn fitting_setting(&self) -> f32 {
        self.fitting
    }

    /// What to do when the estimate is over budget, or `None` when it fits.
    #[must_use]
    pub fn advice(&self) -> Option<String> {
        if !self.over_budget() {
            return None;
        }
        let names: Vec<&str> = self
            .objects
            .iter()
            .filter(|o| o.bytes > 0)
            .take(ADVICE_OBJECTS)
            .map(|o| o.name.as_str())
            .collect();
        let largest = if names.is_empty() {
            String::new()
        } else {
            format!(" The largest are {}.", names.join(", "))
        };
        Some(match self.kind {
            EstimateKind::Lightmap => format!(
                "The lightmaps are estimated at {} MiB, above the {} MiB budget. Lower the density to {} texels per metre, give the largest objects a LightmapSurface density_scale below 1, or raise the budget ({PREF_LIGHTMAP_BUDGET_MB}).{largest}",
                mib(self.bytes),
                mib(self.budget_bytes),
                self.fitting_setting()
            ),
            EstimateKind::Gi => format!(
                "The GI volume is estimated at {} MiB, above the {} MiB budget. Raise the probe spacing to {} m in every finer box, shrink the boxes, or raise the budget ({PREF_GI_BUDGET_MB}).{largest}",
                mib(self.bytes),
                mib(self.budget_bytes),
                self.fitting_setting()
            ),
        })
    }

    /// The method's view of the estimate.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let count_key = match self.kind {
            EstimateKind::Lightmap => "texels",
            EstimateKind::Gi => "probes",
        };
        let objects: Vec<Value> = self
            .objects
            .iter()
            .take(MAX_OBJECT_ROWS)
            .map(|o| {
                let mut row = json!({ "entity": o.entity.to_bits(), "name": o.name, "bytes": o.bytes });
                row[count_key] = json!(o.count);
                row
            })
            .collect();
        let mut out = json!({
            "bytes": self.bytes,
            "budget_bytes": self.budget_bytes,
            "over_budget": self.over_budget(),
            "advice": self.advice(),
            "object_count": self.objects.len(),
            "truncated": self.objects.len() > MAX_OBJECT_ROWS,
            "objects": objects,
        });
        out[count_key] = json!(self.count);
        match self.kind {
            EstimateKind::Lightmap => {
                out["density"] = json!(self.setting);
                out["fitting_density"] = json!(self.fitting_setting());
            }
            EstimateKind::Gi => {
                out["spacing"] = json!(self.setting);
                out["fitting_spacing"] = json!(self.fitting_setting());
            }
        }
        out
    }
}

/// Bytes as MiB with one decimal.
fn mib(bytes: u64) -> String {
    format!("{:.1}", bytes as f64 / MIB as f64)
}

fn budget_bytes(world: &World, key: &str) -> u64 {
    let read = |prefs: &EditorPreferences| prefs.int(key).max(1) as u64;
    let megabytes = match world.get_resource::<EditorPreferences>() {
        Some(prefs) => read(prefs),
        None => read(&EditorPreferences::default()),
    };
    megabytes.saturating_mul(MIB)
}

/// The static meshes a bake reads (`GiMobility::Static` with a `MeshSource`; `builtin` keeps the
/// built-in shapes, which the lightmap bake of a level receives and the GI bake leaves out), with
/// their world bounds and lightmap density scale (0 for a mesh that does not receive).
fn static_meshes(world: &World, builtin: bool) -> Vec<(Entity, Vec3, Vec3, f32)> {
    let mut found = Vec::new();
    // `LightmapSurface` is read per entity: `try_query` yields nothing when any queried component,
    // optional ones included, has never been registered in this world.
    let Some(mut query) = world.try_query::<(Entity, &MeshSource, &GiMobility)>() else {
        return found;
    };
    for (entity, source, mobility) in query.iter(world) {
        if *mobility != GiMobility::Static || source.mesh.is_empty() || (!builtin && source.is_builtin()) {
            continue;
        }
        let Some((min, max)) = crate::overlays::world_aabb(world, entity) else {
            continue;
        };
        let surface = world.get::<LightmapSurface>(entity);
        let scale = surface.map_or(1.0, |s| if s.receive { s.density_scale } else { 0.0 });
        found.push((entity, min, max, scale));
    }
    found.sort_by_key(|(entity, ..)| entity.to_bits());
    found
}

/// The setting that fits `budget`: a first guess from the cost's growth (texels with the square of
/// the density, probes with the inverse cube of the spacing), then steps (density down, spacing up)
/// until `cost` of the setting fits, because per-object rects and per-axis probe counts round up.
fn fitting_setting(
    kind: EstimateKind,
    setting: f32,
    bytes: u64,
    budget: u64,
    cost: impl Fn(f32) -> u64,
) -> f32 {
    if bytes <= budget || bytes == 0 || budget == 0 {
        return setting;
    }
    let ratio = budget as f64 / bytes as f64;
    match kind {
        EstimateKind::Lightmap => {
            // Rounded down to a tenth.
            let tenth = |d: f64| ((d * 10.0).floor() / 10.0).max(f64::from(MIN_DENSITY)) as f32;
            let mut density = tenth(f64::from(setting) * ratio.sqrt());
            for _ in 0..FIT_STEPS {
                if density <= MIN_DENSITY || cost(density) <= budget {
                    break;
                }
                density = tenth(f64::from(density) * 0.95);
            }
            density
        }
        EstimateKind::Gi => {
            // Rounded up to 5 cm; each step adds at least 5 cm.
            let step = |s: f64| ((s * 20.0).ceil() / 20.0) as f32;
            let mut spacing = step(f64::from(setting) / ratio.cbrt());
            // Boxes coarser than the spacing cost the same until it reaches them, so the guess can
            // be far too fine: grow by half while even that does not fit.
            while spacing < MAX_SPACING && cost(spacing * 1.5) > budget {
                spacing = step(f64::from(spacing) * 1.5);
            }
            for _ in 0..FIT_STEPS {
                if cost(spacing) <= budget {
                    break;
                }
                spacing = step(f64::from(spacing) * 1.02 + 0.05);
            }
            spacing
        }
    }
}

fn finish(
    world: &World,
    kind: EstimateKind,
    mut objects: Vec<ObjectEstimate>,
    count: u64,
    bytes: u64,
    setting: f32,
    cost: impl Fn(f32) -> u64,
) -> BakeEstimate {
    objects.sort_by(|a, b| {
        b.bytes
            .cmp(&a.bytes)
            .then(a.entity.to_bits().cmp(&b.entity.to_bits()))
    });
    let key = match kind {
        EstimateKind::Lightmap => PREF_LIGHTMAP_BUDGET_MB,
        EstimateKind::Gi => PREF_GI_BUDGET_MB,
    };
    let budget_bytes = budget_bytes(world, key);
    BakeEstimate {
        kind,
        objects,
        count,
        bytes,
        budget_bytes,
        setting,
        fitting: fitting_setting(kind, setting, bytes, budget_bytes, cost),
    }
}

/// Texels and bytes of one object with `area` m² of box surface at `per_metre` texels per metre:
/// one square rect, at least one texel, in the bake's encoding.
fn lightmap_cost(area: f64, per_metre: f64, encoding: LightmapTexelEncoding) -> (u64, u64) {
    let wanted = (area * per_metre * per_metre).ceil();
    let count = if wanted.is_finite() {
        wanted.min(1e15) as u64
    } else {
        0
    };
    if count == 0 {
        return (0, 0);
    }
    let side = ((count as f64).sqrt().ceil() as u64).min(u64::from(u32::MAX)) as u32;
    (count, encoding.section_bytes(side, side) as u64)
}

/// The lightmap estimate of the open level at `density` texels per metre in `encoding`.
#[must_use]
pub fn lightmap_estimate(world: &World, density: f32, encoding: LightmapTexelEncoding) -> BakeEstimate {
    let _span = tracing::debug_span!(target: "regia_editor", "lightmap_estimate").entered();
    let mut objects = Vec::new();
    // Each object's box surface (m²) and density scale, for costing other densities.
    let mut surfaces = Vec::new();
    let (mut texels, mut bytes) = (0u64, 0u64);
    for (entity, min, max, scale) in static_meshes(world, true) {
        let d = (max - min).max(Vec3::ZERO);
        let area = 2.0
            * (f64::from(d.x) * f64::from(d.y)
                + f64::from(d.y) * f64::from(d.z)
                + f64::from(d.z) * f64::from(d.x));
        let scale = f64::from(scale.max(0.0));
        let (count, size) = lightmap_cost(area, f64::from(density.max(0.0)) * scale, encoding);
        surfaces.push((area, scale));
        texels = texels.saturating_add(count);
        bytes = bytes.saturating_add(size);
        objects.push(ObjectEstimate {
            entity,
            name: crate::outliner::display_name(world, entity),
            count,
            bytes: size,
        });
    }
    let cost = |at: f32| {
        surfaces.iter().fold(0u64, |sum, &(area, scale)| {
            sum.saturating_add(lightmap_cost(area, f64::from(at) * scale, encoding).1)
        })
    };
    finish(
        world,
        EstimateKind::Lightmap,
        objects,
        texels,
        bytes,
        density,
        cost,
    )
}

/// Bytes the runtime holds for one probe (`docs/formats/bake-ron.md`).
#[must_use]
pub fn probe_bytes() -> u64 {
    (META_RECORD_BYTES + GI_COMPONENTS * SH_RECORD_BYTES) as u64
        + DEFAULT_MOMENT_RESOLUTION * DEFAULT_MOMENT_RESOLUTION * MOMENT_TEXEL_BYTES as u64
}

/// The probe indices along one axis whose positions lie in `[lo, hi]`: the volume's `count`
/// probes spread evenly over `[start, start + len]`.
fn probes_in(start: f32, len: f32, count: u32, lo: f32, hi: f32) -> u64 {
    if count < 2 || hi < lo {
        return 0;
    }
    let step = len.max(0.0) / (count - 1) as f32;
    if step <= 0.0 {
        return u64::from(lo <= start && start <= hi) * u64::from(count);
    }
    let first = ((lo - start) / step).ceil().max(0.0);
    let last = ((hi - start) / step).floor().min((count - 1) as f32);
    if last < first {
        0
    } else {
        (last - first) as u64 + 1
    }
}

/// The GI estimate of `boxes` over the open level's static meshes: the boxes' probes and bytes
/// together. Its `setting` is the finest spacing, and the fitting spacing is the one that fits when
/// every finer box is raised to it.
#[must_use]
pub fn gi_estimate(world: &World, boxes: &[BakeVolume]) -> BakeEstimate {
    let _span = tracing::debug_span!(target: "regia_editor", "gi_estimate").entered();
    let per_probe = probe_bytes();
    let cost = |spacing: f32| {
        boxes.iter().fold(0u64, |sum, b| {
            let spacing = b.spacing.max(spacing);
            let probes = BakeVolume { spacing, ..*b }.probe_count();
            sum.saturating_add(probes.saturating_mul(per_probe))
                .saturating_add(RUNTIME_BRICK_BYTES)
        })
    };
    let finest = boxes.iter().map(|b| b.spacing).reduce(f32::min).unwrap_or(0.0);
    let grids: Vec<([f32; 3], [f32; 3], [u32; 3])> = boxes
        .iter()
        .map(|b| {
            let (min, max) = (b.min(), b.max());
            (min, std::array::from_fn(|a| max[a] - min[a]), b.counts())
        })
        .collect();
    let objects = static_meshes(world, false)
        .into_iter()
        .map(|(entity, min, max, _)| {
            let count = grids.iter().fold(0u64, |sum, (start, len, counts)| {
                sum.saturating_add((0..3).fold(1u64, |n, a| {
                    n.saturating_mul(probes_in(start[a], len[a], counts[a], min[a], max[a]))
                }))
            });
            ObjectEstimate {
                entity,
                name: crate::outliner::display_name(world, entity),
                count,
                bytes: count.saturating_mul(per_probe),
            }
        })
        .collect();
    finish(
        world,
        EstimateKind::Gi,
        objects,
        crate::bake_panel::boxes::total_probes(boxes),
        cost(finest),
        finest,
        cost,
    )
}

/// What a GI estimate depends on: the undo revision, the boxes' corners and spacings as bits, and
/// the budget.
type GiEstimateKey = (u64, Vec<[u32; 7]>, i64);

/// The Bake panel's last GI estimate and what it was computed for.
#[derive(Resource, Default)]
struct GiEstimateCache {
    key: Option<GiEstimateKey>,
    estimate: Option<BakeEstimate>,
}

/// [`gi_estimate`], computed again only when an edit, a box or the budget changed since the
/// last call, so the panel does not walk the level every frame.
#[must_use]
pub fn cached_gi_estimate(world: &mut World, boxes: &[BakeVolume]) -> BakeEstimate {
    let revision = world
        .get_resource::<crate::command::UndoStack>()
        .map_or(0, crate::command::UndoStack::revision);
    let budget = world
        .get_resource::<EditorPreferences>()
        .map_or(0, |prefs| prefs.int(PREF_GI_BUDGET_MB));
    let bits = boxes
        .iter()
        .map(|b| {
            let (min, max) = (b.min(), b.max());
            [min[0], min[1], min[2], max[0], max[1], max[2], b.spacing].map(f32::to_bits)
        })
        .collect();
    let key = Some((revision, bits, budget));
    if let Some(cache) = world.get_resource::<GiEstimateCache>()
        && cache.key == key
        && let Some(estimate) = &cache.estimate
    {
        return estimate.clone();
    }
    let estimate = gi_estimate(world, boxes);
    world.insert_resource(GiEstimateCache {
        key,
        estimate: Some(estimate.clone()),
    });
    estimate
}

/// Draws an estimate: the totals against the budget, the advice when over it, and the costliest
/// objects.
pub fn draw_estimate(ui: &mut egui::Ui, estimate: &BakeEstimate) {
    let over = estimate.over_budget();
    let (id, total) = match estimate.kind {
        EstimateKind::Lightmap => (
            "lightmap-estimate",
            tr!(
                "ed-bake-estimate-lightmap-total",
                "Estimate: { $texels } texels, { $mib } MiB of { $budget } MiB",
                texels = estimate.count,
                mib = mib(estimate.bytes),
                budget = mib(estimate.budget_bytes)
            ),
        ),
        EstimateKind::Gi => (
            "gi-estimate",
            tr!(
                "ed-bake-estimate-gi-total",
                "Estimate: { $probes } probes, { $mib } MiB of { $budget } MiB",
                probes = estimate.count,
                mib = mib(estimate.bytes),
                budget = mib(estimate.budget_bytes)
            ),
        ),
    };
    egui::CollapsingHeader::new(total)
        .id_salt(id)
        .default_open(over)
        .show(ui, |ui| {
            if over {
                let kib_status_color_1 =
                    crate::theme::tone(ui.ctx(), crate::theme::Tone::Error, ui.visuals().error_fg_color);
                ui.colored_label(
                    kib_status_color_1,
                    crate::controls::status_line(
                        crate::theme::Tone::Error,
                        tr!("ed-bake-estimate-over-budget", "Over budget: Bake is refused."),
                    ),
                );
                if let Some(advice) = estimate.advice() {
                    ui.label(advice);
                }
            }
            if estimate.objects.is_empty() {
                ui.weak(tr!(
                    "ed-bake-estimate-no-objects",
                    "No static meshes in the open level."
                ));
                return;
            }
            egui::Grid::new(("bake-estimate-rows", id))
                .num_columns(3)
                .show(ui, |ui| {
                    ui.strong(tr!("ed-bake-estimate-object", "Object"));
                    ui.strong(match estimate.kind {
                        EstimateKind::Lightmap => tr!("ed-bake-estimate-texels", "Texels"),
                        EstimateKind::Gi => tr!("ed-bake-estimate-probes", "Probes"),
                    });
                    ui.strong(tr!("ed-bake-estimate-memory", "MiB"));
                    ui.end_row();
                    for object in estimate.objects.iter().take(PANEL_ROWS) {
                        ui.label(object.name.as_str());
                        ui.label(object.count.to_string());
                        ui.label(mib(object.bytes));
                        ui.end_row();
                    }
                });
            let more = estimate.objects.len().saturating_sub(PANEL_ROWS);
            if more > 0 {
                ui.weak(tr!("ed-bake-estimate-more", "and { $count } more", count = more));
            }
        });
}

/// The refusal of a lightmap bake whose estimate is over budget: `lightmap_over_budget` with the
/// advice as its message, or `None` when it fits.
#[must_use]
pub fn lightmap_budget_refusal(estimate: &BakeEstimate) -> Option<crate::bake_runner::BakeFailure> {
    estimate.advice().map(|message| crate::bake_runner::BakeFailure {
        code: "lightmap_over_budget".to_string(),
        path: None,
        message,
    })
}

/// `editor.bake_estimate { kind?, density?, spacing? }`.
fn bake_estimate_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let bad = |message: &str| {
        RpcError::new(
            regia_agent::protocol::INVALID_PARAMS,
            "bake_estimate_bad_params",
            message,
            "kind is \"lightmap\", \"gi\" or omitted; density and spacing are positive numbers",
        )
    };
    let kind = match params.get("kind") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s == "lightmap" => Some(EstimateKind::Lightmap),
        Some(Value::String(s)) if s == "gi" => Some(EstimateKind::Gi),
        Some(_) => return Err(bad("kind must be \"lightmap\" or \"gi\"")),
    };
    let positive = |key: &str| -> Result<Option<f32>, RpcError> {
        match params.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(v) => match v.as_f64() {
                Some(x) if x.is_finite() && x > 0.0 => Ok(Some(x as f32)),
                _ => Err(bad(&format!("{key} must be a positive number"))),
            },
        }
    };
    let density = positive("density")?;
    let spacing = positive("spacing")?;
    let mut out = json!({});
    if kind != Some(EstimateKind::Gi) {
        let fields = world
            .get_resource::<crate::lightmap_panel::LightmapPanel>()
            .map(|panel| panel.fields.clone())
            .unwrap_or_default();
        out["lightmap"] =
            lightmap_estimate(world, density.unwrap_or(fields.density), fields.encoding).to_json();
    }
    if kind != Some(EstimateKind::Lightmap) {
        let mut boxes = crate::bake_panel::boxes::level_boxes(world);
        if let Some(spacing) = spacing {
            for volume in &mut boxes {
                volume.spacing = spacing;
            }
        }
        out["gi"] = gi_estimate(world, &boxes).to_json();
    }
    Ok(out)
}

/// The bake estimate agent method.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.bake_estimate",
            tool: "bake_estimate",
            description: "Estimated texels, probes and memory of a lightmap or GI bake of the open level, per static mesh, before baking (ADR-13247). The lightmap estimate is at the Lightmaps panel's density and encoding (or density); the GI estimate covers every box of the Bake panel (at spacing, when given); its spacing is the finest box's, and fitting_spacing fits when every finer box is raised to it. Each part has bytes, budget_bytes (the bake.lightmap_budget_mb or bake.gi_budget_mb preference), over_budget, advice (null when it fits) and objects largest first. editor.lightmap_bake and editor.bake_start refuse a bake over budget (lightmap_over_budget, bake_over_budget). Refusal: bake_estimate_bad_params.",
            params: &[
                ParamSchema {
                    name: "kind",
                    kind: "string",
                    required: false,
                    description: "\"lightmap\" or \"gi\"; omitted returns both.",
                },
                ParamSchema {
                    name: "density",
                    kind: "number",
                    required: false,
                    description: "Lightmap texels per metre in place of the panel's.",
                },
                ParamSchema {
                    name: "spacing",
                    kind: "number",
                    required: false,
                    description: "GI probe spacing of every box, metres, in place of the panel's.",
                },
            ],
            result: "{ lightmap?: { texels, bytes, budget_bytes, over_budget, advice, density, fitting_density, object_count, truncated, objects: [{ entity, name, texels, bytes }] }, gi?: { probes, bytes, budget_bytes, over_budget, advice, spacing, fitting_spacing, object_count, truncated, objects: [{ entity, name, probes, bytes }] } }",
            mutating: false,
            permission: Permission::Read,
        },
        bake_estimate_method as Handler,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor_prefs::PrefValue;
    use regia_ecs::ecs::name::Name;
    use regia_scene::GlobalTransform;
    use regia_scene::prelude::Transform;

    /// A static mesh entity: a built-in cube scaled to `size`, at `at`.
    fn static_cube(world: &mut World, at: Vec3, size: Vec3) -> Entity {
        let transform = Transform {
            translation: at,
            scale: size,
            ..Transform::IDENTITY
        };
        world
            .spawn((
                MeshSource::new(MeshSource::BUILTIN_CUBE, ""),
                GiMobility::Static,
                Name::new("Cube"),
                transform,
                GlobalTransform(transform.compute_affine()),
            ))
            .id()
    }

    fn set_budget(world: &mut World, key: &str, mb: i64) {
        let mut prefs = world
            .get_resource::<EditorPreferences>()
            .cloned()
            .unwrap_or_default();
        prefs.set(key, &PrefValue::Int(mb)).expect("budget in range");
        world.insert_resource(prefs);
    }

    #[test]
    fn lightmap_estimate_counts_texels_and_memory_per_object() {
        let mut world = World::new();
        // A 10 m x 1 m x 10 m slab: box surface 2 * (10 + 10 + 100) = 240 m².
        let slab = static_cube(&mut world, Vec3::ZERO, Vec3::new(10.0, 1.0, 10.0));
        let small = static_cube(&mut world, Vec3::new(20.0, 0.0, 0.0), Vec3::ONE);
        world.spawn((
            MeshSource::new(MeshSource::BUILTIN_CUBE, ""),
            GiMobility::Dynamic,
            GlobalTransform::default(),
        ));
        let estimate = lightmap_estimate(&world, 4.0, LightmapTexelEncoding::Rgb9e5);
        assert_eq!(estimate.objects.len(), 2, "dynamic meshes are not baked");
        assert_eq!(estimate.objects[0].entity, slab, "largest first");
        assert_eq!(estimate.objects[0].count, 240 * 16);
        // ceil(sqrt(3840)) = 62: a 62 x 62 rect of 4-byte texels.
        assert_eq!(estimate.objects[0].bytes, 62 * 62 * 4);
        assert_eq!(estimate.objects[1].entity, small);
        assert_eq!(estimate.objects[1].count, 6 * 16);
        assert_eq!(estimate.count, 240 * 16 + 6 * 16);
        assert!(!estimate.over_budget());
        assert_eq!(estimate.advice(), None);
        // A non-receiving surface costs nothing; a density scale scales the texels.
        world.entity_mut(small).insert(LightmapSurface {
            density_scale: 1.0,
            receive: false,
        });
        world.entity_mut(slab).insert(LightmapSurface {
            density_scale: 0.5,
            receive: true,
        });
        let estimate = lightmap_estimate(&world, 4.0, LightmapTexelEncoding::Rgb9e5);
        assert_eq!(estimate.count, 240 * 4);
        // Block encodings take a byte a texel, in whole 4 x 4 blocks.
        let block = lightmap_estimate(&world, 4.0, LightmapTexelEncoding::Bc6h);
        assert!(
            block.bytes < estimate.bytes,
            "{} vs {}",
            block.bytes,
            estimate.bytes
        );
    }

    /// The named WLD-21 test: past the budget the estimate refuses with advice, and the density it
    /// advises fits.
    #[test]
    fn a_lightmap_bake_over_budget_is_refused_with_advice() {
        let mut world = World::new();
        static_cube(&mut world, Vec3::ZERO, Vec3::new(200.0, 1.0, 200.0));
        let big = lightmap_estimate(&world, 64.0, LightmapTexelEncoding::Rgb9e5);
        // 2 * (200 + 200 + 40000) m² at 4096 texels/m², 4 bytes each: about 1263 MiB.
        assert!(big.over_budget(), "{} bytes", big.bytes);
        let advice = big.advice().expect("advice");
        assert!(advice.contains("Lower the density to"), "{advice}");
        assert!(advice.contains(PREF_LIGHTMAP_BUDGET_MB), "{advice}");
        assert!(advice.contains("Cube"), "names the largest object: {advice}");
        let fitting = big.fitting_setting();
        assert!(fitting > 0.0 && fitting < 64.0, "{fitting}");
        assert!(!lightmap_estimate(&world, fitting, LightmapTexelEncoding::Rgb9e5).over_budget());
        let refusal = lightmap_budget_refusal(&big).expect("refused");
        assert_eq!(refusal.code, "lightmap_over_budget");
        assert_eq!(refusal.message, advice);
        // Raising the budget lets it through.
        set_budget(&mut world, PREF_LIGHTMAP_BUDGET_MB, 2048);
        let raised = lightmap_estimate(&world, 64.0, LightmapTexelEncoding::Rgb9e5);
        assert!(!raised.over_budget());
        assert!(lightmap_budget_refusal(&raised).is_none());
    }

    /// Many small objects round up to whole rects and whole 4 x 4 blocks, so the square-root guess
    /// alone lands over budget; the advised density is checked and still fits.
    #[test]
    fn the_fitting_density_fits_when_rects_round_up() {
        let mut world = World::new();
        for i in 0..200 {
            static_cube(&mut world, Vec3::new(i as f32 * 2.0, 0.0, 0.0), Vec3::splat(0.5));
        }
        set_budget(&mut world, PREF_LIGHTMAP_BUDGET_MB, 1);
        for encoding in [LightmapTexelEncoding::Rgb9e5, LightmapTexelEncoding::Bc6h] {
            let over = lightmap_estimate(&world, 64.0, encoding);
            assert!(over.over_budget(), "{encoding:?}: {} bytes", over.bytes);
            let fitting = over.fitting_setting();
            assert!(fitting > 0.0 && fitting < 64.0, "{encoding:?}: {fitting}");
            let at = lightmap_estimate(&world, fitting, encoding);
            assert!(!at.over_budget(), "{encoding:?}: {fitting} -> {} bytes", at.bytes);
            assert_eq!(at.fitting_setting(), fitting, "a fitting density is kept");
        }
    }

    #[test]
    fn gi_estimate_counts_probes_and_each_objects_share() {
        let mut world = World::new();
        let volume = BakeVolume {
            center: [0.0, 0.0, 0.0],
            size: [10.0, 10.0, 10.0],
            spacing: 1.0,
            ..BakeVolume::default()
        };
        // A static mesh asset inside: its bounds hold probes 0..=2 on x (-5, -4, -3) and 5..=5 on y, z.
        let entity = world
            .spawn((
                MeshSource::new("meshes/rock.glb", ""),
                GiMobility::Static,
                GlobalTransform(
                    Transform {
                        translation: Vec3::new(-4.0, 0.0, 0.0),
                        scale: Vec3::new(2.0, 0.2, 0.2),
                        ..Transform::IDENTITY
                    }
                    .compute_affine(),
                ),
            ))
            .id();
        let estimate = gi_estimate(&world, &[volume]);
        assert_eq!(estimate.count, 11 * 11 * 11);
        assert_eq!(probe_bytes(), 8 + 5 * 16 + 16 * 4);
        assert_eq!(estimate.bytes, 11 * 11 * 11 * probe_bytes() + RUNTIME_BRICK_BYTES);
        assert_eq!(estimate.objects.len(), 1);
        assert_eq!(estimate.objects[0].entity, entity);
        assert_eq!(estimate.objects[0].count, 3);
        assert!(!estimate.over_budget());
        assert_eq!(
            estimate.fitting_setting(),
            1.0,
            "a fitting bake keeps its spacing"
        );
        // 41³ probes (about 10 MiB) over a 1 MiB budget refuse with a spacing that fits, although
        // the per-axis counts round up past the cube-root guess.
        set_budget(&mut world, PREF_GI_BUDGET_MB, 1);
        let big = BakeVolume {
            size: [40.0, 40.0, 40.0],
            ..volume
        };
        let estimate = gi_estimate(&world, &[big]);
        assert!(estimate.over_budget(), "{} bytes", estimate.bytes);
        let spacing = estimate.fitting_setting();
        assert!(spacing > 1.0, "{spacing}");
        let fits = BakeVolume { spacing, ..big };
        assert!(!gi_estimate(&world, &[fits]).over_budget(), "{spacing}");
        assert!(
            estimate
                .advice()
                .is_some_and(|a| a.contains("Raise the probe spacing"))
        );
    }

    /// The named WLD-21 GI test: a GI bake past `bake.gi_budget_mb` is refused with advice by
    /// the Bake panel's start; a dry run of it is not.
    #[test]
    fn a_gi_bake_over_budget_is_refused_with_advice() {
        let mut world = World::new();
        set_budget(&mut world, PREF_GI_BUDGET_MB, 1);
        let mut state = crate::bake_panel::BakePanelState {
            volumes: vec![BakeVolume {
                center: [0.0, 0.0, 0.0],
                size: [20.0, 20.0, 20.0],
                spacing: 1.0,
                ..BakeVolume::default()
            }],
            ..Default::default()
        };
        // 21³ probes at 152 bytes: about 1.3 MiB.
        let err = state.start(&mut world, false).expect_err("over budget");
        assert_eq!(err.code, "bake_over_budget");
        assert!(
            err.message.contains("Raise the probe spacing to"),
            "{}",
            err.message
        );
        assert_eq!(
            err.rpc().data.as_ref().expect("data")["bake_error"],
            "bake_over_budget"
        );
        if let Err(err) = state.start(&mut world, true) {
            assert_ne!(err.code, "bake_over_budget", "{}", err.message);
        }
        set_budget(&mut world, PREF_GI_BUDGET_MB, 4);
        if let Err(err) = state.start(&mut world, false) {
            assert_ne!(err.code, "bake_over_budget", "{}", err.message);
        }
        // The panel's cache recomputes when the budget changes.
        let cached = cached_gi_estimate(&mut world, &state.volumes);
        assert!(!cached.over_budget());
        set_budget(&mut world, PREF_GI_BUDGET_MB, 1);
        assert!(cached_gi_estimate(&mut world, &state.volumes).over_budget());
    }

    #[test]
    fn the_method_reports_both_and_refuses_bad_params() {
        let (_, call) = methods()
            .into_iter()
            .find(|(schema, _)| schema.name == "editor.bake_estimate")
            .expect("registered");
        let mut world = World::new();
        static_cube(&mut world, Vec3::ZERO, Vec3::ONE);
        let out = call(&mut world, &json!({})).expect("both");
        assert_eq!(out["lightmap"]["object_count"], 1, "{out}");
        assert_eq!(out["lightmap"]["over_budget"], false, "{out}");
        assert_eq!(out["lightmap"]["advice"], Value::Null, "{out}");
        assert!(
            out["lightmap"]["objects"][0]["texels"].as_u64().is_some(),
            "{out}"
        );
        // Built-in shapes are left out of the GI bake's meshes.
        assert_eq!(out["gi"]["object_count"], 0, "{out}");
        assert!(out["gi"]["probes"].as_u64().is_some_and(|p| p > 0), "{out}");
        let out = call(&mut world, &json!({ "kind": "lightmap", "density": 2.0 })).expect("lightmap");
        assert_eq!(out["lightmap"]["density"], 2.0, "{out}");
        assert!(out.get("gi").is_none(), "{out}");
        for params in [
            json!({ "kind": "probe" }),
            json!({ "density": -1 }),
            json!({ "spacing": "x" }),
        ] {
            let err = call(&mut world, &params).expect_err("bad params");
            assert_eq!(
                err.data.as_ref().and_then(|d| d["code"].as_str()),
                Some("bake_estimate_bad_params"),
                "{params}"
            );
        }
    }
}
