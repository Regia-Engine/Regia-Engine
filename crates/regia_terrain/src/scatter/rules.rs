// SPDX-License-Identifier: MPL-2.0
//! Bridson minimum-spacing placement composed with the ordinary scatter class pipeline.
use super::placement::{
    CandidateContext, DensityMap, PlacedInstance, PlacementInputs, PlacementOrigin, place_candidate,
};
use super::{ScatterExclusion, ScatterSet, cell_seed};
use crate::rules::{MissingRule, RuleError, RuleInputs, TerrainRuleSet, mask_cancellable};
use regia_core::math::Rng;
use std::collections::BTreeMap;

/// Largest geometric point set, external disk set or published instance list of one bake.
pub const MAX_RULE_INSTANCES: usize = 262_144;
const MAX_GRID: usize = 4_194_304;

/// Clearance disk contributed by another scatter set, in horizontal meters.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExclusionPoint {
    /// World XZ position.
    pub position: [f32; 2],
    /// Nonnegative disk radius; the rule's radius is added to this.
    pub radius: f32,
}
/// Existing placement sources plus optional rule maps and external exclusion geometry.
#[derive(Clone, Copy)]
pub struct RuleScatterInputs<'a> {
    /// Heightfield, holes, layer stack and class density assets.
    pub placement: PlacementInputs<'a>,
    /// Aligned R1/R6 maps and baked layer weights.
    pub masks: RuleInputs<'a>,
    /// Disks from other scatter sets; input order never changes the result.
    pub external: &'a [ExclusionPoint],
    /// Existing circle/capsule-chain road and corridor clearances.
    pub corridors: &'a [ScatterExclusion],
}
/// Existing instances and explicit optional-input diagnostics.
#[derive(Clone, Debug, PartialEq)]
pub struct ScatterBake {
    /// Existing painted instance records, parallel to `instances`, retaining jitter draws.
    pub painted: Vec<super::painted::PaintedInstance>,
    /// In stable rule order, then Bridson acceptance order.
    pub instances: Vec<PlacedInstance>,
    /// Rules omitted because their optional inputs were absent.
    pub missing: Vec<MissingRule>,
}
impl ScatterBake {
    /// Converts this result to the existing scatter journal and persistence path.
    /// Applying `restore(store,false)` adds the baked records; `restore(store,true)` removes them.
    ///
    /// # Errors
    /// The result and scatter set disagree on class or mesh indices.
    pub fn painted_stroke(
        &self,
        map: &crate::TerrainMap,
        set: &ScatterSet,
    ) -> Result<super::painted::ScatterStroke, RuleError> {
        use super::painted::{ScatterBrushMode, ScatterDelta, ScatterStroke};
        if self.painted.len() != self.instances.len()
            || self.instances.iter().any(|p| {
                set.classes
                    .get(usize::from(p.class))
                    .is_none_or(|c| usize::from(p.mesh) >= c.meshes.len())
            })
        {
            return Err(RuleError(
                "baked instance table does not match scatter set".into(),
            ));
        }
        let mut added = Vec::new();
        for (ci, class) in set.classes.iter().enumerate() {
            let instances: Vec<_> = self
                .instances
                .iter()
                .zip(&self.painted)
                .filter(|(p, _)| usize::from(p.class) == ci)
                .map(|(_, p)| *p)
                .collect();
            if !instances.is_empty() {
                added.push(ScatterDelta {
                    class: class.name.clone(),
                    meshes: class.meshes.iter().map(|m| m.mesh.clone()).collect(),
                    instances,
                });
            }
        }
        Ok(ScatterStroke {
            mode: ScatterBrushMode::Paint,
            added,
            removed: Vec::new(),
            brush: crate::Brush::default(),
            dirty: crate::DirtyRect {
                col_start: 0,
                row_start: 0,
                col_end: map.width(),
                row_end: map.height(),
            },
            tiles: Default::default(),
        })
    }

    /// BLAKE3 of the instance count and every existing instance field, little endian.
    #[must_use]
    pub fn hash(&self) -> String {
        let mut h = blake3::Hasher::new();
        h.update(&(self.instances.len() as u64).to_le_bytes());
        for p in &self.instances {
            h.update(&p.class.to_le_bytes());
            h.update(&p.mesh.to_le_bytes());
            for v in p
                .position
                .into_iter()
                .chain(p.up)
                .chain([p.yaw, p.scale, p.shade])
                .chain(p.normal)
            {
                h.update(&v.to_bits().to_le_bytes());
            }
        }
        for p in &self.painted {
            h.update(&p.id.to_le_bytes());
            for v in [p.shade, p.tilt[0], p.tilt[1]] {
                h.update(&v.to_bits().to_le_bytes());
            }
        }
        h.finalize().to_hex().to_string()
    }
}
/// Places existing scatter classes with input-driven density and minimum spacing.
///
/// Geometry uses Bridson's active list and a grid with cell edge `r/sqrt(2)`. Candidates
/// are uniform in the annulus through square rejection, using f64 in fixed order. Round
/// positions to f32 before distance/grid checks, so published instances retain spacing.
/// Complete geometry is thinned afterwards, preserving disconnected density islands.
///
/// # Errors
/// Invalid classes/maps, absent named density assets, invalid exclusion geometry, or more
/// than 4,194,304 grid cells / 262,144 geometric points or output instances.
pub fn place_rules(
    recipe: &TerrainRuleSet,
    set: &ScatterSet,
    inputs: RuleScatterInputs<'_>,
) -> Result<ScatterBake, RuleError> {
    place_rules_cancellable(recipe, set, inputs, &|| false)
}
/// [`place_rules`] with cooperative cancellation during masks and active-list iterations.
///
/// # Errors
/// As [`place_rules`], or `cancelled` without publishing a partial placement.
pub fn place_rules_cancellable(
    recipe: &TerrainRuleSet,
    set: &ScatterSet,
    inputs: RuleScatterInputs<'_>,
    cancel: &dyn Fn() -> bool,
) -> Result<ScatterBake, RuleError> {
    let _span = tracing::info_span!("terrain_rule_scatter").entered();
    recipe.validate()?;
    inputs.masks.validate(inputs.placement.map)?;
    set.validate(inputs.placement.layers)
        .map_err(|e| RuleError(e.to_string()))?;
    if inputs.external.len() > MAX_RULE_INSTANCES
        || inputs.corridors.len() > 4096
        || inputs
            .external
            .iter()
            .any(|p| !p.radius.is_finite() || p.radius < 0.0 || p.position.iter().any(|v| !v.is_finite()))
        || inputs.corridors.iter().any(|c| {
            !c.radius.is_finite()
                || c.radius < 0.0
                || c.points.len() > 4096
                || c.points.iter().flatten().any(|v| !v.is_finite())
        })
    {
        return Err(RuleError("invalid or oversized external exclusions".into()));
    }
    let map = inputs.placement.map;
    let origin = PlacementOrigin::from(set.placement_origin);
    let mut ordered: Vec<_> = recipe.scatter.iter().enumerate().collect();
    ordered.sort_by_key(|(i, r)| (r.order, *i));
    let mut result = ScatterBake {
        instances: Vec::new(),
        painted: Vec::new(),
        missing: Vec::new(),
    };
    let radius = recipe
        .scatter
        .iter()
        .map(|r| f64::from(r.exclusion_radius))
        .chain(inputs.external.iter().map(|p| f64::from(p.radius)))
        .fold(0.0_f64, f64::max);
    let max_spacing = recipe
        .scatter
        .iter()
        .map(|r| f64::from(r.min_spacing))
        .fold(1.0_f64, f64::max);
    let mut avoidance = Avoidance {
        edge: (radius * 2.0).max(max_spacing),
        origin: map.world_min(),
        cells: BTreeMap::new(),
    };
    for point in inputs.external {
        avoidance.insert(*point, None, 0.0);
    }

    for (index, rule) in ordered {
        if cancel() {
            return Err(RuleError("cancelled".into()));
        }
        let ci = set
            .classes
            .iter()
            .position(|c| c.name == rule.class)
            .ok_or_else(|| RuleError(format!("missing scatter class {}", rule.class)))?;
        let class = &set.classes[ci];
        let mask = mask_cancellable(map, &rule.ranges, recipe.seed, inputs.masks, cancel)?;
        if !mask.missing.is_empty() {
            result.missing.push(MissingRule {
                index,
                name: rule.name.clone(),
                inputs: mask.missing,
            });
            continue;
        }
        let density =
            DensityMap::new(map.width(), map.height(), mask.values).map_err(|e| RuleError(e.to_string()))?;
        let class_density = match &class.density_map {
            None => None,
            Some(path) => Some(
                inputs
                    .placement
                    .density_maps
                    .and_then(|m| m.get(path))
                    .ok_or_else(|| RuleError(format!("missing density asset {path}")))?,
            ),
        };
        if class.layer_mask != 0 && inputs.placement.layers.is_none() {
            return Err(RuleError(format!(
                "class {} needs a terrain layer stack",
                class.name
            )));
        }
        let seed = cell_seed(recipe.seed ^ set.seed, index as i32, 0);
        let corridors: Vec<_> = inputs
            .corridors
            .iter()
            .map(|c| ScatterExclusion {
                points: c.points.clone(),
                radius: c.radius + rule.exclusion_radius,
            })
            .collect();
        if corridors.iter().any(|c| !c.radius.is_finite()) {
            return Err(RuleError("corridor clearance overflow".into()));
        }
        let points = poisson(map.world_min(), map.world_max(), rule.min_spacing, seed, cancel)?;
        let context = CandidateContext {
            seed: set.seed,
            class_index: ci,
            class,
            density_map: class_density,
            inputs: inputs.placement,
            origin: &origin,
            total_weight: class.meshes.iter().map(|m| m.weight).sum(),
        };
        let mut accepted = Vec::new();
        for (pi, p) in points.into_iter().enumerate() {
            if pi.is_multiple_of(256) && cancel() {
                return Err(RuleError("cancelled".into()));
            }
            let cx = ((f64::from(p[0]) - f64::from(map.world_min()[0])) / f64::from(rule.min_spacing)).floor()
                as i32;
            let cz = ((f64::from(p[1]) - f64::from(map.world_min()[1])) / f64::from(rule.min_spacing)).floor()
                as i32;
            let mut rng = Rng::with_stream(cell_seed(seed ^ pi as u64, cx, cz), 0x7275_6c65);
            let mut u = [0.0; 10];
            for value in &mut u {
                *value = rng.f32();
            }
            let keep = density.sample_over(p[0], p[1], map.world_min(), map.world_extent()) * rule.density;
            if rng.f32() >= keep || corridors.iter().any(|c| c.contains(p[0], p[1])) {
                continue;
            }
            if avoidance.blocks(p, rule.exclusion_radius, ci, rule.min_spacing) {
                continue;
            }
            if let Some(instance) = place_candidate(&context, map, p, u) {
                if result.instances.len() >= MAX_RULE_INSTANCES {
                    return Err(RuleError("scatter output exceeds instance budget".into()));
                }
                accepted.push(ExclusionPoint {
                    position: p,
                    radius: rule.exclusion_radius,
                });
                result.painted.push(super::painted::PaintedInstance {
                    id: cell_seed(seed ^ 0x7265_6369_7065_0001, pi as i32, ci as i32),
                    mesh: instance.mesh,
                    flags: 0,
                    position: instance.position,
                    normal: instance.normal,
                    yaw: instance.yaw,
                    scale: instance.scale,
                    shade: u[7],
                    tilt: [u[5], u[6]],
                });
                result.instances.push(instance);
            }
        }
        for point in accepted {
            avoidance.insert(point, Some(ci), rule.min_spacing);
        }
    }
    Ok(result)
}

struct AvoidedPoint {
    disk: ExclusionPoint,
    class: Option<usize>,
    spacing: f32,
}
struct Avoidance {
    edge: f64,
    origin: [f32; 2],
    cells: BTreeMap<(i64, i64), Vec<AvoidedPoint>>,
}
impl Avoidance {
    fn key(&self, p: [f32; 2]) -> (i64, i64) {
        (
            ((f64::from(p[0]) - f64::from(self.origin[0])) / self.edge).floor() as i64,
            ((f64::from(p[1]) - f64::from(self.origin[1])) / self.edge).floor() as i64,
        )
    }
    fn insert(&mut self, p: ExclusionPoint, class: Option<usize>, spacing: f32) {
        self.cells
            .entry(self.key(p.position))
            .or_default()
            .push(AvoidedPoint {
                disk: p,
                class,
                spacing,
            });
    }
    fn blocks(&self, p: [f32; 2], radius: f32, class: usize, spacing: f32) -> bool {
        let (x, z) = self.key(p);
        for zz in z.saturating_sub(1)..=z.saturating_add(1) {
            for xx in x.saturating_sub(1)..=x.saturating_add(1) {
                if self.cells.get(&(xx, zz)).is_some_and(|points| {
                    points.iter().any(|other| {
                        let dx = f64::from(p[0]) - f64::from(other.disk.position[0]);
                        let dz = f64::from(p[1]) - f64::from(other.disk.position[1]);
                        let disk_radius = f64::from(radius) + f64::from(other.disk.radius);
                        let same_class = if other.class == Some(class) {
                            f64::from(spacing.max(other.spacing))
                        } else {
                            0.0
                        };
                        let radius = disk_radius.max(same_class);
                        dx * dx + dz * dz < radius * radius
                    })
                }) {
                    return true;
                }
            }
        }
        false
    }
}

fn poisson(
    min: [f32; 2],
    max: [f32; 2],
    radius: f32,
    seed: u64,
    cancel: &dyn Fn() -> bool,
) -> Result<Vec<[f32; 2]>, RuleError> {
    let r = f64::from(radius);
    let edge = r / std::f64::consts::SQRT_2;
    let nx = ((f64::from(max[0]) - f64::from(min[0])) / edge).ceil() as usize;
    let nz = ((f64::from(max[1]) - f64::from(min[1])) / edge).ceil() as usize;
    let cells = nx
        .checked_mul(nz)
        .filter(|v| *v > 0 && *v <= MAX_GRID)
        .ok_or_else(|| RuleError("Poisson grid exceeds cell budget; increase spacing".into()))?;
    let mut grid = vec![usize::MAX; cells];
    let cell = |p: [f32; 2]| {
        [
            ((f64::from(p[0]) - f64::from(min[0])) / edge).floor() as usize,
            ((f64::from(p[1]) - f64::from(min[1])) / edge).floor() as usize,
        ]
    };
    let mut selector = Rng::new(seed);
    let first = [
        (f64::from(min[0]) + (f64::from(max[0]) - f64::from(min[0])) * selector.f64()) as f32,
        (f64::from(min[1]) + (f64::from(max[1]) - f64::from(min[1])) * selector.f64()) as f32,
    ];
    let first = [first[0].min(max[0]), first[1].min(max[1])];
    let mut points = vec![first];
    let mut active = vec![0_usize];
    let mut visits = vec![0_u64];
    let c = cell(first);
    grid[c[1].min(nz - 1) * nx + c[0].min(nx - 1)] = 0;
    while !active.is_empty() {
        if cancel() {
            return Err(RuleError("cancelled".into()));
        }
        let ai = (selector.f64() * active.len() as f64) as usize;
        let parent = active[ai];
        let c = cell(points[parent]);
        let mut rng = Rng::new(cell_seed(seed ^ visits[parent], c[0] as i32, c[1] as i32));
        visits[parent] += 1;
        let mut found = false;
        for _ in 0..30 {
            let mut offset = None;
            for _ in 0..128 {
                let x = (rng.f64() * 4.0 - 2.0) * r;
                let z = (rng.f64() * 4.0 - 2.0) * r;
                let d = x * x + z * z;
                if d >= r * r && d <= 4.0 * r * r {
                    offset = Some([x, z]);
                    break;
                }
            }
            let Some(offset) = offset else { continue };
            let p = [
                (f64::from(points[parent][0]) + offset[0]) as f32,
                (f64::from(points[parent][1]) + offset[1]) as f32,
            ];
            if p[0] < min[0] || p[1] < min[1] || p[0] >= max[0] || p[1] >= max[1] {
                continue;
            }
            let c = cell(p);
            if c[0] >= nx || c[1] >= nz || grid[c[1] * nx + c[0]] != usize::MAX {
                continue;
            }
            let mut clear = true;
            for z in c[1].saturating_sub(2)..=(c[1] + 2).min(nz - 1) {
                for x in c[0].saturating_sub(2)..=(c[0] + 2).min(nx - 1) {
                    let i = grid[z * nx + x];
                    if i != usize::MAX {
                        let dx = f64::from(p[0]) - f64::from(points[i][0]);
                        let dz = f64::from(p[1]) - f64::from(points[i][1]);
                        if dx * dx + dz * dz < r * r {
                            clear = false;
                        }
                    }
                }
            }
            if !clear {
                continue;
            }
            if points.len() >= MAX_RULE_INSTANCES {
                return Err(RuleError("Poisson points exceed budget; increase spacing".into()));
            }
            grid[c[1] * nx + c[0]] = points.len();
            active.push(points.len());
            points.push(p);
            visits.push(0);
            found = true;
            break;
        }
        if !found {
            active.swap_remove(ai);
        }
    }
    Ok(points)
}
