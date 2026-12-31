// SPDX-License-Identifier: MPL-2.0
//! Terrain mesh-layer methods (spec 121 § 12, spec 26 § 2a.5, ADR-8386, ADR-8398, ADR-8627,
//! `book/agents/terrain-mesh-layers.md`).
//!
//! `terrain.surface_at`, `terrain.segment`, `terrain.bake_report`, `terrain.blockers`, `terrain.ground_edit` and
//! `terrain.ground_edits` read the cooked [`TerrainMeshLayers`] resource and answer `no_world_geom`
//! without it. A host inserts it, or `AgentPlugin` mirrors a level-loaded map's geometry into it
//! (KI-WD-023, ADR-10491; a host's own resource always wins). The
//! kernel takes the query height the caller passes; a body adds its own waist reach before the
//! call.
//!
//! `terrain.mesh_layers` is read-only and never answers `no_world_geom`: a world with neither that
//! resource nor a `regia_terrain::TerrainMeshLayers` component holding cooked layers answers
//! `loaded: false` and empty lists, because a map without `<map>.meshlayers` is the ordinary case
//! (ADR-8576 item 6). Its presentation keys (`layers`, `chunks`, `grid`, `mouths`, `generation`,
//! `stream`) come from the level's component and chunk stream; its geometry keys come from the
//! resource when it is present, otherwise from the component's geometry; the resource's rows sit
//! under `layer_reports`, `mouth_reports`, `section_rows`, `portal_rows` and `blocker_rows`.
//! Cliff shells (ADR-8597) add `shells` and `cover_windows` from the level component. A component
//! whose only layers are shells still answers `loaded: true`. `cover_windows` is the draw's count:
//! the world's `ShellSettings`, or the defaults when that resource is absent (ADR-10447). The cover
//! follows `enabled && hide_ground`. `draw_meshes: false` leaves it.
//!
//! `terrain.shell_settings` reads `{enabled, hide_ground, draw_meshes}` (ADR-10408).
//! `terrain.set_shell_settings` takes those fields optionally, inserts `ShellSettings` when the
//! resource is missing, and answers the settings after the call. A non-boolean or unknown field
//! is `shell_settings_invalid`.

use regia_app::prelude::*;
use regia_ecs::ecs::{lifecycle::HookContext, world::DeferredWorld};
use regia_terrain::TerrainLayerStream;
use regia_terrain::TerrainMeshLayers as LevelMeshLayers;
use regia_world_geom::cook::CookReport;
use regia_world_geom::cooked::TriKind;
use regia_world_geom::{
    BlockerId, DirtyRect, FaceMask, Generation, GeomState, GroundEdit, GroundMode, SurfaceHit, SurfaceKind,
    TerrainBakeReport, WorldGeom,
};
use serde_json::{Value, json};

use crate::protocol::{self, RpcError};

const HINT: &str = "see book/agents/terrain-mesh-layers.md";

/// Most points one `terrain.surface_at` call accepts (spec 121 § 12).
const MAX_POINTS: usize = 64;

/// Most `(vertex, mm)` rows one `terrain.ground_edits` answer lists (`truncated` past it).
const MAX_OVERRIDE_ROWS: usize = 65_536;

/// Floor-triangle grade at or above this is a K1 facet. Grade is `sqrt(nx² + nz²) / |ny|`.
const K1_SLOPE_MIN: f32 = 1.5;

/// Cooked world geometry the terrain mesh-layer methods read (spec 121 § 12).
///
/// Not the level's `regia_terrain::TerrainMeshLayers` component (the cooked chunks a level load
/// spawns); `terrain.mesh_layers` reads both.
#[derive(Resource, Clone, Debug)]
#[component(on_discard = relinquish_level_mirror)]
pub struct TerrainMeshLayers {
    /// The loaded map.
    pub geom: WorldGeom,
    /// Blocker bits and the generation. `terrain.blockers` with `set` writes this.
    pub state: GeomState,
    /// The cook report kept beside the file: per-layer weld and trim counts, the ground mode and
    /// mouths. `terrain.bake_report` answers `null` for its counts and ground without it.
    pub report: Option<CookReport>,
    /// Every spec 121 § 10 check the cook ran (`CookOutput::bake_report`). `None` makes
    /// `terrain.bake_report` answer `no_bake_report`.
    pub bake: Option<TerrainBakeReport>,
    /// Map id compared with a call's `map` parameter.
    pub map: String,
    /// When true, `{ set, active }` answers `blocker_sim_owned` and changes nothing.
    pub sim_owned: bool,
}

/// Present while a cook is still loading. The four methods then answer `layers_loading`.
#[derive(Resource, Clone, Copy, Debug)]
pub struct TerrainMeshLayersLoading;

fn err(code: i64, reason: &str, message: impl Into<String>) -> RpcError {
    RpcError::new(code, reason, message, HINT)
}

fn refuse_loading(world: &World) -> Result<(), RpcError> {
    if world.get_resource::<TerrainMeshLayersLoading>().is_some() {
        Err(err(
            protocol::INVALID_PARAMS,
            "layers_loading",
            "world geometry is still loading",
        ))
    } else {
        Ok(())
    }
}

fn require_host(world: &World) -> Result<(), RpcError> {
    if world.get_resource::<TerrainMeshLayers>().is_none() {
        Err(err(
            protocol::NOT_FOUND,
            "no_world_geom",
            "no world geometry is loaded",
        ))
    } else {
        Ok(())
    }
}

fn refuse_other_map(host: &TerrainMeshLayers, params: &Value) -> Result<(), RpcError> {
    let Some(asked) = crate::params::opt_str(params, "map")? else {
        return Ok(());
    };
    if asked == host.map {
        Ok(())
    } else {
        Err(RpcError::not_found(
            format!("no world geometry is loaded for map `{asked}`"),
            HINT,
        ))
    }
}

fn section_known(geom: &WorldGeom, id: u16) -> bool {
    geom.sections()
        .get(usize::from(id))
        .is_some_and(|section| section.id == id)
}

fn optional_section(geom: &WorldGeom, params: &Value) -> Result<Option<u16>, RpcError> {
    let Some(id) = crate::params::opt_u64(params, "section")? else {
        return Ok(None);
    };
    match u16::try_from(id) {
        Ok(id) if section_known(geom, id) => Ok(Some(id)),
        _ => Err(err(
            protocol::INVALID_PARAMS,
            "unknown_section",
            format!("section {id} is not in the cooked geometry"),
        )),
    }
}

fn non_finite_token(text: &str) -> bool {
    matches!(
        text.trim().to_ascii_lowercase().as_str(),
        "nan" | "inf" | "infinity" | "+inf" | "+infinity" | "-inf" | "-infinity"
    )
}

enum Coord {
    Finite(f64),
    NonFinite,
    Bad,
}

fn coord(value: &Value) -> Coord {
    match value {
        Value::Number(number) => match number.as_f64() {
            Some(value) if value.is_finite() => Coord::Finite(value),
            Some(_) => Coord::NonFinite,
            None => Coord::Bad,
        },
        Value::String(text) if non_finite_token(text) => Coord::NonFinite,
        _ => Coord::Bad,
    }
}

fn bad_point() -> RpcError {
    err(
        protocol::INVALID_PARAMS,
        "bad_point",
        "each point must be [x, z, near_y] of finite numbers",
    )
}

fn non_finite() -> RpcError {
    err(
        protocol::INVALID_PARAMS,
        "non_finite",
        "a coordinate is NaN or infinite",
    )
}

fn points_of(params: &Value) -> Result<Vec<[f64; 3]>, RpcError> {
    // Required: a missing or wrong-typed `points` is refused.
    let points = params
        .get("points")
        .and_then(Value::as_array)
        .ok_or_else(bad_point)?;
    if points.len() > MAX_POINTS {
        return Err(err(
            protocol::INVALID_PARAMS,
            "too_many_points",
            format!("`points` holds {} items; at most {MAX_POINTS}", points.len()),
        ));
    }
    let mut out = Vec::with_capacity(points.len());
    for point in points {
        let Some(items) = point.as_array() else {
            return Err(bad_point());
        };
        if items.len() != 3 {
            return Err(bad_point());
        }
        let mut xyz = [0.0; 3];
        for (slot, item) in items.iter().enumerate() {
            match coord(item) {
                Coord::Finite(value) => xyz[slot] = value,
                Coord::NonFinite => return Err(non_finite()),
                Coord::Bad => return Err(bad_point()),
            }
        }
        out.push(xyz);
    }
    Ok(out)
}

/// JSON numbers are `f64`. A value that is not a finite `f32` cannot be passed to the kernel or
/// returned: `serde_json` refuses a non-finite number.
fn finite_f32(value: f64) -> Result<f32, RpcError> {
    let narrow = value as f32;
    if narrow.is_finite() {
        Ok(narrow)
    } else {
        Err(non_finite())
    }
}

fn tolerance_m(params: &Value) -> Result<f32, RpcError> {
    match crate::params::opt_f64(params, "tolerance_m")? {
        None => Ok(0.0),
        Some(value) => finite_f32(value),
    }
}

fn outside_map(geom: &WorldGeom, x: f64, z: f64) -> bool {
    let lattice = &geom.cooked().lattice;
    let lo = lattice.vertex_mm(0);
    let hi = lattice.vertex_mm(lattice.cells());
    let x_mm = (x * 1000.0).round_ties_even() as i64;
    let z_mm = (z * 1000.0).round_ties_even() as i64;
    x_mm < lo || x_mm > hi || z_mm < lo || z_mm > hi
}

fn kind_name(kind: SurfaceKind) -> &'static str {
    match kind {
        SurfaceKind::Ground => "ground",
        SurfaceKind::Floor => "floor",
        SurfaceKind::Roof => "roof",
        SurfaceKind::Wall => "wall",
        SurfaceKind::Blocker => "blocker",
        SurfaceKind::Voxel => "voxel",
    }
}

fn hit_json(hit: &SurfaceHit) -> Value {
    json!({
        "y": hit.y,
        "normal": hit.normal,
        "kind": kind_name(hit.kind),
        "material": hit.material,
        "section": hit.section.map(|id| id.0),
        "tri": hit.tri.map(|tri| json!({ "layer": tri.layer, "triangle": tri.triangle })),
    })
}

fn hex32(bytes: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for byte in bytes {
        out.push(char::from(HEX[usize::from(byte >> 4)]));
        out.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    out
}

fn mode_name(mode: GroundMode) -> String {
    match mode {
        GroundMode::Full => "full".to_string(),
        GroundMode::Nested { max_level } => format!("nested:{max_level}"),
    }
}

fn layers_json(report: Option<&CookReport>) -> Value {
    let Some(report) = report else {
        return json!([]);
    };
    Value::Array(
        report
            .layers
            .iter()
            .map(|layer| {
                json!({
                    "id": layer.id,
                    "triangles": layer.triangles,
                    "welded_vertices": layer.welded_vertices,
                    "trimmed_triangles": layer.trimmed_triangles,
                    "degenerate_triangles": layer.degenerate_triangles,
                    "render_triangles": layer.render_triangles,
                    "sections": layer.sections,
                    "plug_triangles": layer.plug_triangles,
                    "skylight_segments_opened": layer.skylight_segments_opened,
                })
            })
            .collect(),
    )
}

fn mouths_json(report: Option<&CookReport>) -> Value {
    let Some(report) = report else {
        return json!([]);
    };
    Value::Array(
        report
            .ground
            .mouths
            .iter()
            .map(|mouth| {
                json!({
                    "id": mouth.id,
                    "layer": mouth.layer,
                    "cut_triangles": mouth.cut_triangles,
                    "collar_triangles": mouth.collar_triangles,
                })
            })
            .collect(),
    )
}

fn sections_json(geom: &WorldGeom) -> Value {
    Value::Array(
        geom.sections()
            .iter()
            .map(|section| {
                let triangles: u64 = section
                    .triangles
                    .iter()
                    .map(|range| u64::from(range.end.saturating_sub(range.start)))
                    .sum();
                json!({
                    "id": section.id,
                    "source": section.source,
                    "covered": section.covered,
                    "blocker": section.blocker,
                    "portals": section.portals,
                    "triangles": triangles,
                })
            })
            .collect(),
    )
}

fn portals_json(geom: &WorldGeom) -> Value {
    Value::Array(
        geom.portals()
            .iter()
            .map(|portal| {
                json!({
                    "id": portal.id,
                    "sides": portal.sides,
                    "mouth": portal.mouth,
                    "nav_mm": portal.nav_mm,
                    "blocker": portal.blocker,
                })
            })
            .collect(),
    )
}

fn blockers_json(geom: &WorldGeom, state: &GeomState, section: Option<u16>) -> Value {
    Value::Array(
        state
            .blockers(geom)
            .filter(|row| section.is_none_or(|id| row.section.0 == id))
            .map(|row| {
                json!({
                    "id": row.id.0,
                    "section": row.section.0,
                    "active": row.active,
                })
            })
            .collect(),
    )
}

fn facet_of(v: [[f32; 3]; 3]) -> Option<(f32, f32, f32, f32)> {
    let ax = v[1][0] - v[0][0];
    let ay = v[1][1] - v[0][1];
    let az = v[1][2] - v[0][2];
    let bx = v[2][0] - v[0][0];
    let by = v[2][1] - v[0][1];
    let bz = v[2][2] - v[0][2];
    let nx = ay * bz - az * by;
    let ny = az * bx - ax * bz;
    let nz = ax * by - ay * bx;
    let horiz2 = nx * nx + nz * nz;
    if !horiz2.is_finite() || !ny.is_finite() {
        return None;
    }
    let vert = ny.abs();
    if vert < 1.0e-6 {
        return None;
    }
    let slope = horiz2.sqrt() / vert;
    if !slope.is_finite() || slope < K1_SLOPE_MIN {
        return None;
    }
    let x = (v[0][0] + v[1][0] + v[2][0]) / 3.0;
    let y = (v[0][1] + v[1][1] + v[2][1]) / 3.0;
    let z = (v[0][2] + v[1][2] + v[2][2]) / 3.0;
    if x.is_finite() && y.is_finite() && z.is_finite() {
        Some((x, y, z, slope))
    } else {
        None
    }
}

fn facets_json(geom: &WorldGeom) -> Value {
    let mut rows = Vec::new();
    for tri in geom.triangles() {
        if tri.kind != TriKind::Floor {
            continue;
        }
        let Some((x, y, z, slope)) = facet_of(tri.v) else {
            continue;
        };
        rows.push(json!({
            "x": x,
            "y": y,
            "z": z,
            "slope": slope,
            "section": tri.section,
        }));
    }
    Value::Array(rows)
}

fn conditioning(report: &CookReport) -> (u64, u64) {
    let welded = report
        .layers
        .iter()
        .map(|layer| u64::from(layer.welded_vertices))
        .sum();
    let trimmed = report
        .layers
        .iter()
        .map(|layer| u64::from(layer.trimmed_triangles))
        .sum();
    (welded, trimmed)
}

/// `terrain.surface_at`: support span and the surfaces around each point.
#[doc(hidden)]
pub fn surface_at(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    crate::params::check_known_and_types("terrain.surface_at", params, &[])?;
    refuse_loading(world)?;
    require_host(world)?;
    let tolerance = tolerance_m(params)?;
    let points = points_of(params)?;
    let Some(host) = world.get_resource::<TerrainMeshLayers>() else {
        return Err(err(
            protocol::NOT_FOUND,
            "no_world_geom",
            "no world geometry is loaded",
        ));
    };
    refuse_other_map(host, params)?;
    optional_section(&host.geom, params)?;
    let mut results = Vec::with_capacity(points.len());
    for point in points {
        if outside_map(&host.geom, point[0], point[1]) {
            return Err(err(
                protocol::INVALID_PARAMS,
                "out_of_map",
                "a point is outside the cooked ground",
            ));
        }
        let x = finite_f32(point[0])?;
        let z = finite_f32(point[1])?;
        let y = finite_f32(point[2])?;
        let support = host.geom.support(&host.state, x, z, y);
        let surface = host.geom.surface_at(&host.state, x, z, y, tolerance);
        results.push(json!({
            "at": [x, z, y],
            "section": support.floor.section.map(|id| id.0),
            "under": surface.under.as_ref().map(hit_json),
            "over": surface.over.as_ref().map(hit_json),
            "support": {
                "floor": hit_json(&support.floor),
                "ceiling": support.ceiling.as_ref().map(hit_json),
            },
        }));
    }
    let generation = host.state.generation().0;
    Ok(json!({
        "generation": generation,
        "results": results,
    }))
}

/// Farthest height a `terrain.segment` end may have, meters: the cooked geometry's coordinate limit (2^24 mm).
const MAX_SEGMENT_Y_M: f64 = 16_777.0;

/// One end of a segment: `[x, y, z]` in meters, inside the map.
fn segment_end(geom: &WorldGeom, params: &Value, key: &str) -> Result<[f32; 3], RpcError> {
    let wrong = || {
        err(
            protocol::INVALID_PARAMS,
            "bad_point",
            format!("`{key}` must be [x, y, z] of finite numbers"),
        )
    };
    let items = params.get(key).and_then(Value::as_array).ok_or_else(wrong)?;
    if items.len() != 3 {
        return Err(wrong());
    }
    let mut p = [0.0; 3];
    for (slot, item) in p.iter_mut().zip(items) {
        match coord(item) {
            Coord::Finite(value) => *slot = value,
            Coord::NonFinite => return Err(non_finite()),
            Coord::Bad => return Err(wrong()),
        }
    }
    if outside_map(geom, p[0], p[2]) || p[1].abs() > MAX_SEGMENT_Y_M {
        return Err(err(
            protocol::INVALID_PARAMS,
            "out_of_map",
            format!("`{key}` is outside the cooked ground"),
        ));
    }
    Ok([finite_f32(p[0])?, finite_f32(p[1])?, finite_f32(p[2])?])
}

/// The surface kinds a segment tests: every solid one without `mask`.
fn segment_mask(params: &Value) -> Result<FaceMask, RpcError> {
    let Some(names) = crate::params::opt_array(params, "mask")? else {
        return Ok(FaceMask::SOLID);
    };
    let mut mask = 0;
    for name in names {
        mask |= match name.as_str() {
            Some("ground") => FaceMask::GROUND.0,
            Some("floor") => FaceMask::FLOOR.0,
            Some("roof") => FaceMask::ROOF.0,
            Some("wall") => FaceMask::WALL.0,
            Some("blocker") => FaceMask::BLOCKER.0,
            Some("voxel") => FaceMask::VOXEL.0,
            _ => {
                return Err(err(
                    protocol::INVALID_PARAMS,
                    "bad_mask",
                    format!("`mask` lists ground, floor, roof, wall, blocker and voxel, not {name}"),
                ));
            }
        };
    }
    Ok(FaceMask(mask))
}

/// `terrain.segment`: the first solid surface between two points (spec 121 § 5.5 and § 12).
#[doc(hidden)]
pub fn segment(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    crate::params::check_known_and_types("terrain.segment", params, &[])?;
    refuse_loading(world)?;
    let Some(host) = world.get_resource::<TerrainMeshLayers>() else {
        return Err(err(
            protocol::NOT_FOUND,
            "no_world_geom",
            "no world geometry is loaded",
        ));
    };
    refuse_other_map(host, params)?;
    let from = segment_end(&host.geom, params, "from")?;
    let to = segment_end(&host.geom, params, "to")?;
    let mask = segment_mask(params)?;
    let hit = host.geom.segment(&host.state, from, to, mask).map(|hit| {
        let section = hit
            .tri
            .and_then(|tri| host.geom.triangles().into_iter().find(|t| t.tri == tri))
            .and_then(|t| t.section);
        json!({
            "t": hit.t,
            "point": hit.point,
            "kind": kind_name(hit.kind),
            "section": section,
            "tri": hit.tri.map(|tri| json!({ "layer": tri.layer, "triangle": tri.triangle })),
        })
    });
    Ok(json!({ "generation": host.state.generation().0, "hit": hit }))
}

fn stream_json(world: &World) -> Value {
    world
        .get_resource::<TerrainLayerStream>()
        .map_or(Value::Null, |s| {
            let st = s.stats();
            json!({
                "resident": st.resident,
                "pending": st.pending,
                "bytes": st.bytes,
                "budget_bytes": st.budget_bytes,
                "coarsest_bytes": st.coarsest_bytes,
                "resident_bytes": st.resident_bytes,
                "coarsest_resident_bytes": st.coarsest_resident_bytes,
                "drawn": st.drawn,
                "wanted": st.wanted,
                "loads": st.loads,
                "evictions": st.evictions,
                "failed": st.failed,
                "visible_radius": s.visible_radius,
                "fade_frames": s.fade_frames,
                "fading": s.fading(),
                "cell_tagged": s.cell_tagged(),
            })
        })
}

/// Cliff-shell rows for `terrain.mesh_layers` (ADR-8597).
fn shell_rows(layers: &LevelMeshLayers) -> Vec<Value> {
    layers
        .shells()
        .iter()
        .map(|shell| {
            let threshold = shell.cover.hide * 255.0;
            json!({
                "id": shell.id,
                "size": shell.cover.size,
                "cell_m": shell.cover.cell_m,
                "origin": shell.cover.origin,
                "hide": shell.cover.hide,
                "hidden_nodes": shell
                    .cover
                    .weights
                    .iter()
                    .filter(|byte| f32::from(**byte) > threshold)
                    .count(),
            })
        })
        .collect()
}

fn presentation_layers_json(layers: &LevelMeshLayers) -> (Vec<Value>, usize, Value) {
    let Some(p) = layers.presentation() else {
        return (Vec::new(), 0, Value::Null);
    };
    let rows = p
        .layers
        .iter()
        .map(|l| {
            json!({
                "id": l.id,
                "chunks": l.chunks.len(),
                "lods": l.chunks.iter().map(|c| c.lods.len()).max().unwrap_or(0),
                "triangles": l
                    .chunks
                    .iter()
                    .map(|c| c.lods.first().map_or(0, |lod| u64::from(lod.triangles)))
                    .sum::<u64>(),
                "map_layer": l.map_layer,
                "cast_shadows": l.cast_shadows,
                "collider": l.collider,
                "material": l.material,
                "material_id": l.material_id.map(|id| id.to_string()),
            })
        })
        .collect();
    let grid = json!({
        "chunk_level": p.grid.chunk_level,
        "chunk_m": p.grid.node_size(p.grid.chunk_level),
        "root_level": p.grid.root_level,
        "span_m": p.grid.span_m,
        "range_factor": p.grid.range_factor,
    });
    (rows, p.chunk_count(), grid)
}

/// `terrain.mesh_layers`: the one mesh-layer overview (ADR-8576 item 6, ADR-8627).
///
/// Without geometry (no [`TerrainMeshLayers`] resource and no level component holding cooked
/// layers) it answers `loaded: false`, never `no_world_geom`. The level component gives layers,
/// chunks, grid, mouths, generation and the chunk stream's counters; the resource gives `map`,
/// `geom_generation` and the `*_rows` / `*_reports` arrays; the counts, `resident_bytes` and
/// `content_hash` come from the resource's geometry when it is present, otherwise from the
/// component's. `shells` and `cover_windows` (ADR-8597) come from the level component: a terrain
/// whose only layers are shells answers `loaded: true`. `cover_windows` uses the world's
/// `ShellSettings` (the defaults when the resource is absent), so the count follows
/// `enabled && hide_ground` and stays when `draw_meshes` is false (ADR-10447).
#[doc(hidden)]
pub fn mesh_layers(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    crate::params::check_known_and_types("terrain.mesh_layers", params, &[])?;
    refuse_loading(world)?;
    let _ = world.register_component::<LevelMeshLayers>();
    let mut query = world.query::<(&LevelMeshLayers, Option<&regia_terrain::Terrain>)>();
    let world: &World = world;
    let found = query.iter(world).find(|(layers, _)| {
        layers.geom().is_some() || layers.presentation().is_some() || !layers.shells().is_empty()
    });
    let (level, shells, cover_windows) = match found {
        Some((layers, terrain)) => {
            let shells = shell_rows(layers);
            let settings = world
                .get_resource::<regia_terrain::ShellSettings>()
                .copied()
                .unwrap_or_default();
            let cover_windows = terrain
                .and_then(|terrain| layers.lattice_hole_cut_with(&terrain.map, &settings))
                .map_or(0, |cut| cut.cover.len());
            (Some(layers), shells, cover_windows)
        }
        None => (None, Vec::new(), 0),
    };
    let host = world.get_resource::<TerrainMeshLayers>();
    let stream = stream_json(world);
    if let Some(host) = host {
        refuse_other_map(host, params)?;
    }
    let geom = host
        .map(|h| &h.geom)
        .or_else(|| level.and_then(LevelMeshLayers::geom));
    let section = match geom {
        Some(geom) => optional_section(geom, params)?,
        // Nothing to check a section id against: the empty answer lists no rows anyway.
        None => None,
    };
    let loaded = host.is_some() || level.is_some();
    let (layers, chunks, grid) = level.map_or((Vec::new(), 0, Value::Null), presentation_layers_json);
    let (sections, portals, blockers, resident_bytes, content_hash) = match geom {
        Some(g) => (
            g.cooked().sections.len(),
            g.cooked().portals.len(),
            g.cooked().plugs.len(),
            g.resident_bytes(),
            Value::String(hex32(&g.content_hash())),
        ),
        None => (0, 0, 0, 0, Value::Null),
    };
    let (layer_reports, mouth_reports, section_rows, portal_rows, blocker_rows) = match host {
        Some(h) => (
            layers_json(h.report.as_ref()),
            mouths_json(h.report.as_ref()),
            sections_json(&h.geom),
            portals_json(&h.geom),
            blockers_json(&h.geom, &h.state, section),
        ),
        None => (json!([]), json!([]), json!([]), json!([]), json!([])),
    };
    Ok(json!({
        "loaded": loaded,
        "map": host.map(|h| h.map.clone()),
        "layers": layers,
        "chunks": chunks,
        "grid": grid,
        "mouths": level.map_or_else(Vec::new, LevelMeshLayers::filled_holes),
        "sections": sections,
        "portals": portals,
        "blockers": blockers,
        "resident_bytes": resident_bytes,
        "content_hash": content_hash,
        "generation": level.map_or(0, LevelMeshLayers::generation),
        "geom_generation": host.map(|h| h.state.generation().0),
        "shells": shells,
        "cover_windows": cover_windows,
        "stream": stream,
        "layer_reports": layer_reports,
        "mouth_reports": mouth_reports,
        "section_rows": section_rows,
        "portal_rows": portal_rows,
        "blocker_rows": blocker_rows,
    }))
}

/// `terrain.bake_report`: the cook's `TerrainBakeReport` (every spec 121 § 10 check, passed or
/// failed), the weld and trim counts, the ground memory and the K1 facets.
#[doc(hidden)]
pub fn bake_report(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    crate::params::check_known_and_types("terrain.bake_report", params, &[])?;
    refuse_loading(world)?;
    require_host(world)?;
    let Some(host) = world.get_resource::<TerrainMeshLayers>() else {
        return Err(err(
            protocol::NOT_FOUND,
            "no_world_geom",
            "no world geometry is loaded",
        ));
    };
    refuse_other_map(host, params)?;
    let Some(bake) = host.bake.as_ref() else {
        return Err(err(
            protocol::NOT_FOUND,
            "no_bake_report",
            "the loaded world geometry has no bake report",
        ));
    };
    // The same rows `regia terrain check --json` prints (`CheckFinding`'s serde shape).
    let checks = serde_json::to_value(&bake.checks).map_err(|e| {
        RpcError::internal(format!(
            "terrain.bake_report: the check rows did not serialize: {e}"
        ))
    })?;
    let (welded, trimmed, ground) = match host.report.as_ref() {
        Some(report) => {
            let (welded, trimmed) = conditioning(report);
            (
                json!(welded),
                json!(trimmed),
                json!({
                    "mode": mode_name(report.ground.mode),
                    "sim_bytes": report.ground.sim_bytes,
                    "budget_bytes": report.ground.budget_bytes,
                    "tiles_per_side": report.ground.tiles_per_side,
                }),
            )
        }
        None => (Value::Null, Value::Null, Value::Null),
    };
    Ok(json!({
        "map": host.map,
        "generation": host.state.generation().0,
        "content_hash": hex32(&host.geom.content_hash()),
        "resident_bytes": host.geom.resident_bytes(),
        "passed": bake.passed,
        "waived": bake.waived,
        "failure": (!bake.passed).then(|| bake.failure_code()),
        "ground_mode": bake.ground_mode,
        "memory_bytes": bake.memory_bytes,
        "report_content_hash": bake.content_hash,
        "welded_vertices": welded,
        "trimmed_triangles": trimmed,
        "ground": ground,
        "checks": checks,
        "facets": facets_json(&host.geom),
    }))
}

fn both_required() -> RpcError {
    RpcError::invalid_params("`set` and `active` are required together")
}

fn blockers_value(
    host: &TerrainMeshLayers,
    section: Option<u16>,
    set: Option<u16>,
    active: Option<bool>,
    applied: bool,
) -> Value {
    let mut value = json!({
        "generation": host.state.generation().0,
        "blockers": blockers_json(&host.geom, &host.state, section),
        "applied": applied,
    });
    if let (Some(set), Some(active), Some(object)) = (set, active, value.as_object_mut()) {
        object.insert("set".to_string(), json!(set));
        object.insert("active".to_string(), json!(active));
    }
    value
}

/// `terrain.blockers`: plugs with their active flags, and a dev/editor flip.
#[doc(hidden)]
pub fn blockers(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    crate::params::check_known_and_types("terrain.blockers", params, &[])?;
    refuse_loading(world)?;
    require_host(world)?;
    let (section, sim_owned) = {
        let Some(host) = world.get_resource::<TerrainMeshLayers>() else {
            return Err(err(
                protocol::NOT_FOUND,
                "no_world_geom",
                "no world geometry is loaded",
            ));
        };
        refuse_other_map(host, params)?;
        (optional_section(&host.geom, params)?, host.sim_owned)
    };
    let set = crate::params::opt_u64(params, "set")?;
    let active = crate::params::opt_bool(params, "active")?;
    if set.is_some() != active.is_some() {
        return Err(both_required());
    }
    let Some(set) = set else {
        let Some(host) = world.get_resource::<TerrainMeshLayers>() else {
            return Err(err(
                protocol::NOT_FOUND,
                "no_world_geom",
                "no world geometry is loaded",
            ));
        };
        return Ok(blockers_value(host, section, None, None, false));
    };
    let Some(active) = active else {
        return Err(both_required());
    };
    if sim_owned {
        return Err(err(
            protocol::INVALID_PARAMS,
            "blocker_sim_owned",
            "the sim owns blocker flips during a match",
        ));
    }
    let id = u16::try_from(set).map_err(|_| {
        err(
            protocol::NOT_FOUND,
            "blocker_unknown",
            format!("no blocker plug {set}"),
        )
    })?;
    let Some(mut guard) = world.get_resource_mut::<TerrainMeshLayers>() else {
        return Err(err(
            protocol::NOT_FOUND,
            "no_world_geom",
            "no world geometry is loaded",
        ));
    };
    let host = &mut *guard;
    let before = host.state.generation().0;
    let generation: Generation = host
        .state
        .set_blocker(&host.geom, BlockerId(id), active)
        .map_err(|error| err(protocol::NOT_FOUND, error.code(), error.to_string()))?;
    let applied = generation.0 != before;
    let value = blockers_value(host, section, Some(id), Some(active), applied);
    if applied {
        let (content, state) = (host.geom.content_hash(), host.state.clone());
        refresh_audio_geom_state(world, content, state);
    }
    Ok(value)
}

/// KI-AU-025 (ADR-11459): the installed audio field over the same cooked map reads the flipped
/// state, so sound sees the plug at once (`audio.probe_zones`, the mixer's emitter routes). The
/// mixer shares the field immutably, so a field with the new state replaces it. A field over
/// another map, or not over cooked geometry, is left alone.
fn refresh_audio_geom_state(world: &mut World, content: [u8; 32], state: GeomState) {
    let Some(mut rock) = world.get_resource_mut::<regia_audio::AudioRockField>() else {
        return;
    };
    let Some(field) = rock
        .get()
        .and_then(regia_audio::RockField::as_geom)
        .filter(|field| field.geom().content_hash() == content)
        .cloned()
    else {
        return;
    };
    rock.set(std::sync::Arc::new(field.with_state(state)));
}

fn shell_settings_invalid(message: impl Into<String>) -> RpcError {
    RpcError::new(protocol::INVALID_PARAMS, "shell_settings_invalid", message, HINT)
}

fn shell_settings_value(settings: regia_terrain::ShellSettings) -> Value {
    json!({
        "enabled": settings.enabled,
        "hide_ground": settings.hide_ground,
        "draw_meshes": settings.draw_meshes,
    })
}

/// `terrain.shell_settings`: the cliff-shell switches, or the defaults when the resource is absent.
///
/// # Errors
///
/// `invalid_params` (`F0002`) when `params` names a field this method does not take.
pub fn shell_settings(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    crate::params::check_known_and_types("terrain.shell_settings", params, &[])?;
    let settings = world
        .get_resource::<regia_terrain::ShellSettings>()
        .copied()
        .unwrap_or_default();
    Ok(shell_settings_value(settings))
}

/// `terrain.set_shell_settings`: set any of `enabled`, `hide_ground` and `draw_meshes`.
///
/// Inserts the resource when it is missing. Omitted fields keep their current value.
///
/// # Errors
///
/// `shell_settings_invalid` when a field is unknown or not a boolean, or when `params` is not an
/// object.
pub fn set_shell_settings(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let mut settings = world
        .get_resource::<regia_terrain::ShellSettings>()
        .copied()
        .unwrap_or_default();
    let map = match params {
        Value::Null => None,
        Value::Object(map) => Some(map),
        _ => return Err(shell_settings_invalid("params must be an object")),
    };
    if let Some(map) = map {
        for (key, value) in map {
            if key == "timeout_ms" {
                continue;
            }
            let slot = match key.as_str() {
                "enabled" => &mut settings.enabled,
                "hide_ground" => &mut settings.hide_ground,
                "draw_meshes" => &mut settings.draw_meshes,
                _ => {
                    return Err(shell_settings_invalid(format!("unknown field `{key}`")));
                }
            };
            let Some(flag) = value.as_bool() else {
                return Err(shell_settings_invalid(format!("`{key}` must be a boolean")));
            };
            *slot = flag;
        }
    }
    world.insert_resource(settings);
    Ok(shell_settings_value(settings))
}

fn dirty_json(dirty: &DirtyRect, geom: &WorldGeom) -> Value {
    json!({
        "col0": dirty.col0,
        "row0": dirty.row0,
        "col1": dirty.col1,
        "row1": dirty.row1,
        "ground_tiles": dirty.ground_tiles(&geom.cooked().lattice),
    })
}

fn state_hash_hex(state: &GeomState) -> String {
    format!("{:016x}", state.state_hash())
}

/// An `i32` millimetre field of an edit object; absent or not an `i32` is `F0002` naming
/// `<kind>.<key>`. Range checks are the edit's own (`edit_out_of_range`).
fn mm_field(obj: &serde_json::Map<String, Value>, kind: &str, key: &str) -> Result<i32, RpcError> {
    let name = format!("{kind}.{key}");
    let value = obj
        .get(key)
        .ok_or_else(|| RpcError::invalid_params(format!("`{name}` is required")))?;
    value
        .as_i64()
        .and_then(|v| i32::try_from(v).ok())
        .ok_or_else(|| RpcError::wrong_type(&name, "an integer (millimetres, i32)"))
}

fn u32_field(obj: &serde_json::Map<String, Value>, kind: &str, key: &str) -> Result<u32, RpcError> {
    let name = format!("{kind}.{key}");
    let value = obj
        .get(key)
        .ok_or_else(|| RpcError::invalid_params(format!("`{name}` is required")))?;
    value
        .as_u64()
        .and_then(|v| u32::try_from(v).ok())
        .ok_or_else(|| RpcError::wrong_type(&name, "a non-negative integer (u32)"))
}

/// The one edit a `terrain.ground_edit` call names: `crater`, `berm` or `rect` (exactly one).
fn ground_edit_of(params: &Value) -> Result<GroundEdit, RpcError> {
    let crater = crate::params::opt_object(params, "crater")?;
    let berm = crate::params::opt_object(params, "berm")?;
    let rect = crate::params::opt_object(params, "rect")?;
    match (crater, berm, rect) {
        (Some(c), None, None) => Ok(GroundEdit::Crater {
            x_mm: mm_field(c, "crater", "x_mm")?,
            z_mm: mm_field(c, "crater", "z_mm")?,
            radius_mm: mm_field(c, "crater", "radius_mm")?,
            depth_mm: mm_field(c, "crater", "depth_mm")?,
        }),
        (None, Some(b), None) => Ok(GroundEdit::Berm {
            x_mm: mm_field(b, "berm", "x_mm")?,
            z_mm: mm_field(b, "berm", "z_mm")?,
            radius_mm: mm_field(b, "berm", "radius_mm")?,
            height_mm: mm_field(b, "berm", "height_mm")?,
        }),
        (None, None, Some(r)) => {
            let heights = r
                .get("heights_mm")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::wrong_type("rect.heights_mm", "an array of integers"))?;
            // A bound on the array before it is copied: the edit itself allows 128 x 128.
            if heights.len() > 128 * 128 {
                return Err(err(
                    protocol::INVALID_PARAMS,
                    "edit_too_large",
                    "rect.heights_mm holds more than 128 x 128 heights",
                ));
            }
            let heights_mm = heights
                .iter()
                .map(|h| h.as_i64().and_then(|h| i32::try_from(h).ok()))
                .collect::<Option<Vec<i32>>>()
                .ok_or_else(|| RpcError::wrong_type("rect.heights_mm", "an array of i32 millimetres"))?;
            Ok(GroundEdit::Rect {
                col: u32_field(r, "rect", "col")?,
                row: u32_field(r, "rect", "row")?,
                width: u32_field(r, "rect", "width")?,
                height: u32_field(r, "rect", "height")?,
                heights_mm,
            })
        }
        _ => Err(RpcError::invalid_params(
            "pass exactly one of `crater`, `berm` and `rect`",
        )),
    }
}

/// `terrain.ground_edit`: one D1 ground edit on the loaded geometry's state (spec 121 § 6 and
/// § 12, KI-WD-025, ADR-10491). Dev builds and the editor; refused while the sim owns the state.
#[doc(hidden)]
pub fn ground_edit(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    crate::params::check_known_and_types("terrain.ground_edit", params, &[])?;
    refuse_loading(world)?;
    require_host(world)?;
    let edit = ground_edit_of(params)?;
    let Some(mut guard) = world.get_resource_mut::<TerrainMeshLayers>() else {
        return Err(err(
            protocol::NOT_FOUND,
            "no_world_geom",
            "no world geometry is loaded",
        ));
    };
    refuse_other_map(&guard, params)?;
    if guard.sim_owned {
        return Err(err(
            protocol::INVALID_PARAMS,
            "blocker_sim_owned",
            "the sim owns ground edits during a match",
        ));
    }
    let host = &mut *guard;
    let before = host.state.generation().0;
    let dirty = host
        .state
        .apply_ground_edit(&host.geom, &edit)
        .map_err(|error| err(protocol::INVALID_PARAMS, error.code(), error.to_string()))?;
    let generation = host.state.generation().0;
    Ok(json!({
        "dirty": dirty_json(&dirty, &host.geom),
        "generation": generation,
        "applied": generation != before,
        "state_hash": state_hash_hex(&host.state),
    }))
}

/// `terrain.ground_edits`: the loaded geometry state's ground edits, read only (spec 121 § 6,
/// KI-WD-025, ADR-10491): promoted tiles, `(vertex, mm)` overrides, the state hash and the
/// generation.
#[doc(hidden)]
pub fn ground_edits(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    crate::params::check_known_and_types("terrain.ground_edits", params, &[])?;
    refuse_loading(world)?;
    require_host(world)?;
    let Some(host) = world.get_resource::<TerrainMeshLayers>() else {
        return Err(err(
            protocol::NOT_FOUND,
            "no_world_geom",
            "no world geometry is loaded",
        ));
    };
    refuse_other_map(host, params)?;
    let edits = host.state.ground_edits();
    let all = edits.overrides();
    let overrides: Vec<Value> = all
        .iter()
        .take(MAX_OVERRIDE_ROWS)
        .map(|(vertex, mm)| json!([vertex, mm]))
        .collect();
    Ok(json!({
        "map": host.map,
        "promoted": edits.promoted(),
        "override_count": all.len(),
        "overrides": overrides,
        "truncated": all.len() > MAX_OVERRIDE_ROWS,
        "state_hash": state_hash_hex(&host.state),
        "generation": host.state.generation().0,
    }))
}

/// Marks a [`TerrainMeshLayers`] resource that [`mirror_level_geometry`] made from a level's
/// component (KI-WD-023, ADR-10491): the level entity and the address of the geometry it shares.
/// Replacement revokes `owned` through the resource hook (ADR-10783). A resource without an
/// owned marker is the host's and is never replaced or removed.
#[derive(Resource, Clone, Copy, Debug)]
#[doc(hidden)]
pub struct LevelGeomMirror {
    entity: Entity,
    geom: usize,
    owned: bool,
}

/// Resource replacement/removal revokes the mirror's ownership synchronously (ADR-10783).
/// In-place state edits do not run this hook. The mirror installs its new marker after its
/// resource, so its own replacements restore ownership without adopting a host's later insert.
fn relinquish_level_mirror(mut world: DeferredWorld<'_>, _context: HookContext) {
    if let Some(mut mirror) = world.get_resource_mut::<LevelGeomMirror>() {
        mirror.owned = false;
    }
}

/// The address of a level component's geometry, which identifies the loaded file: a level load
/// builds a new `Arc<WorldGeom>`, a mouth or chunk edit keeps it.
fn geom_address(geom: &WorldGeom) -> usize {
    std::ptr::from_ref(geom) as usize
}

/// The map name of a level's mesh layers: the side files' stem (`maps/canyon` gives `canyon`),
/// or empty when the component was not spawned by a level load.
fn level_map_name(source: Option<&regia_terrain::LevelTerrainSource>) -> String {
    source
        .and_then(|s| s.files.map.file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Keeps the agent's [`TerrainMeshLayers`] resource in step with a level-loaded map (KI-WD-023,
/// ADR-10491). A level load inserts only the `regia_terrain::TerrainMeshLayers` component; without
/// this, `terrain.surface_at`, `terrain.bake_report` and `terrain.blockers` answered
/// `no_world_geom` on such a map. When no host resource exists and a level component holds cooked
/// geometry, this inserts one built from it: the geometry (a copy of the shared map), a fresh
/// [`GeomState`], no cook report and no bake report (the cooked file carries neither, so
/// `terrain.bake_report` answers `no_bake_report`), the map named after the level's side files,
/// and `sim_owned: false`. A later frame keeps that resource (and its blocker state) while the
/// level holds the same geometry, replaces it when the level loads another file, and removes it
/// when the level's geometry goes. A resource the host inserted itself is never touched.
/// Runs in `PreUpdate` before the dispatcher; one change-filtered query when nothing changed.
#[doc(hidden)]
pub fn mirror_level_geometry(
    mut commands: Commands,
    levels: Query<Ref<LevelMeshLayers>>,
    mut removed: RemovedComponents<LevelMeshLayers>,
    host: Option<Res<TerrainMeshLayers>>,
    mirror: Option<Res<LevelGeomMirror>>,
) {
    let any_removed = removed.read().count() > 0;
    let any_changed = levels.iter().any(|layers| layers.is_changed());
    let host_changed = host.as_ref().is_some_and(|h| h.is_changed());
    let mirror_changed = mirror.as_ref().is_some_and(|m| m.is_changed());
    let mirror_lost = host.is_none() && mirror.is_some();
    if !any_removed && !any_changed && !host_changed && !mirror_changed && !mirror_lost {
        return;
    }
    // Another host command can land between this read and ApplyDeferred. Decide ownership and
    // perform the entire update together with exclusive world access, before the dispatcher.
    commands.queue(apply_level_geometry_mirror);
}

/// Rechecks ownership at command application, so a queued insert/removal cannot clobber a
/// host takeover that landed after the system ran (ADR-10783).
fn apply_level_geometry_mirror(world: &mut World) {
    let mirror = world.get_resource::<LevelGeomMirror>().copied();
    let host_present = world.contains_resource::<TerrainMeshLayers>();
    if host_present && mirror.is_none_or(|m| !m.owned) {
        if mirror.is_some() {
            world.remove_resource::<LevelGeomMirror>();
        }
        return;
    }
    let _span = tracing::trace_span!("agent.mirror_level_geometry").entered();
    // Removing an owned mirror allows the level's geometry to be mirrored again.
    let mirror_lost = !host_present && mirror.is_some();
    let mut levels = world.query::<(
        Entity,
        &LevelMeshLayers,
        Option<&regia_terrain::LevelTerrainSource>,
    )>();
    let current = levels
        .iter(world)
        .find_map(|(entity, layers, source)| layers.geom().map(|geom| (entity, geom, source)));
    match (current, mirror) {
        (Some((entity, geom, _)), Some(m))
            if !mirror_lost && m.entity == entity && m.geom == geom_address(geom) => {}
        (Some((entity, geom, source)), _) => {
            let host = TerrainMeshLayers {
                geom: geom.clone(),
                state: geom.new_state(),
                report: None,
                bake: None,
                map: level_map_name(source),
                sim_owned: false,
            };
            let marker = LevelGeomMirror {
                entity,
                geom: geom_address(geom),
                owned: true,
            };
            world.insert_resource(host);
            world.insert_resource(marker);
        }
        (None, Some(_)) => {
            world.remove_resource::<TerrainMeshLayers>();
            world.remove_resource::<LevelGeomMirror>();
        }
        (None, None) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_asset::AssetId;
    use regia_terrain::{
        CdlodConfig, CookedChunkLod, CookedLayer, CookedLayerChunk, LayerChunkGrid, TerrainMeshLayersCooked,
    };

    /// A ground-only cook keeps the deferred-command ownership proofs small and deterministic.
    fn ground_only_geometry() -> WorldGeom {
        use regia_world_geom::cook::{CookInputs, GroundInput, cook};
        let ground = GroundInput {
            lattice_n: 4,
            width_m: 1280.0,
            offset_m: -512.0,
            step_m: 1.0 / 32.0,
            counts: vec![8192; 16],
        };
        let cooked = cook(&CookInputs {
            document: b"(version: 1, ground_tile_cells: 16, layers: [])",
            ground: &ground,
            terrain: None,
            read_file: &|path| Err(format!("unexpected fixture file: {path}")),
        })
        .expect("ground-only fixture cook");
        WorldGeom::from_cooked(&cooked.file.encode().expect("fixture encoding")).expect("fixture geometry")
    }

    #[derive(Clone, Copy)]
    enum PendingMirror {
        Initial,
        Unload,
        Reload,
    }

    fn host_takeover_before_deferred_application(pending: PendingMirror) {
        use regia_ecs::ecs::system::{IntoSystem, System};
        let geom = ground_only_geometry();
        let mut world = World::new();
        let level = world
            .spawn(LevelMeshLayers::with_geom(std::sync::Arc::new(geom.clone())))
            .id();
        let mut system = IntoSystem::into_system(mirror_level_geometry);
        system.initialize(&mut world);
        match pending {
            PendingMirror::Initial => {}
            PendingMirror::Unload | PendingMirror::Reload => {
                system.run((), &mut world).expect("initial mirror");
                assert!(!world.resource::<TerrainMeshLayers>().sim_owned);
                match pending {
                    PendingMirror::Unload => {
                        world.despawn(level);
                    }
                    PendingMirror::Reload => {
                        world
                            .entity_mut(level)
                            .insert(LevelMeshLayers::with_geom(std::sync::Arc::new(geom.clone())));
                    }
                    PendingMirror::Initial => unreachable!(),
                }
            }
        }
        system
            .run_without_applying_deferred((), &mut world)
            .expect("queue mirror update");
        // Deliberately separate the system read from command application: another host command
        // may land in this interval. No sleeps, concurrent scheduling or timing assumptions.
        world.insert_resource(TerrainMeshLayers {
            state: geom.new_state(),
            geom,
            report: None,
            bake: None,
            map: "host_map".into(),
            sim_owned: true,
        });
        system.apply_deferred(&mut world);
        let host = world
            .get_resource::<TerrainMeshLayers>()
            .expect("host resource survived");
        assert_eq!(host.map, "host_map");
        assert!(host.sim_owned);
    }

    #[test]
    fn host_takeover_before_deferred_initial_mirror_is_applied() {
        host_takeover_before_deferred_application(PendingMirror::Initial);
    }

    #[test]
    fn host_takeover_before_deferred_unload_is_applied() {
        host_takeover_before_deferred_application(PendingMirror::Unload);
    }

    #[test]
    fn host_takeover_before_deferred_reload_is_applied() {
        host_takeover_before_deferred_application(PendingMirror::Reload);
    }

    fn presentation() -> TerrainMeshLayersCooked {
        let c = CdlodConfig::default();
        TerrainMeshLayersCooked {
            version: regia_terrain::mesh_layer::PRESENTATION_VERSION,
            chunk_importer: 0,
            grid: LayerChunkGrid::new(1024.0, 6, c.grid_size, c.range_factor, [0.0, 0.0], 64.0),
            layers: vec![CookedLayer {
                id: "tubes".into(),
                map_layer: 1,
                cast_shadows: false,
                collider: false,
                material: String::new(),
                material_id: None,
                chunks: (0..3)
                    .map(|x| CookedLayerChunk {
                        x,
                        z: 0,
                        bounds: [[0.0; 3], [1.0; 3]],
                        lods: (0..2u8)
                            .map(|lod| CookedChunkLod {
                                mesh: AssetId::sub_asset(AssetId::default(), &format!("{x}/{lod}")),
                                triangles: 10 >> lod,
                                bytes: 100 >> lod,
                                error_m: 0.0,
                            })
                            .collect(),
                    })
                    .collect(),
            }],
        }
    }

    fn done(reply: crate::LocalReply) -> Value {
        match reply {
            crate::LocalReply::Done(Ok(v)) => v,
            other => panic!("terrain.mesh_layers did not answer: {other:?}"),
        }
    }

    /// Spec 121 § 12 through the dispatcher: no layers answers `loaded: false`; loaded layers
    /// report their chunks and the stream's per-LOD residency, pending, bytes and budget.
    #[test]
    fn mesh_layers_reports_layers_and_stream_through_the_dispatcher() {
        let mut world = World::new();
        let empty = done(crate::call_local(
            &mut world,
            "terrain.mesh_layers",
            json!({}),
            None,
        ));
        assert_eq!(empty["loaded"], json!(false));
        assert_eq!(empty["stream"], Value::Null);

        let p = presentation();
        let mut stream = TerrainLayerStream::new(f32::INFINITY, 1000);
        let mut fetch = |_: AssetId| {
            Ok(std::sync::Arc::new(regia_render::CpuMesh {
                vertices: Vec::new(),
                indices: Vec::new(),
            }))
        };
        stream.step(&p, &[[-500.0, -500.0]], &mut fetch);
        world.insert_resource(stream);
        world.spawn(LevelMeshLayers::new().with_presentation(p, None));
        let r = done(crate::call_local(
            &mut world,
            "terrain.mesh_layers",
            json!({}),
            None,
        ));
        assert_eq!(r["loaded"], json!(true));
        assert_eq!(r["chunks"], json!(3));
        assert_eq!(r["layers"][0]["id"], json!("tubes"));
        assert_eq!(r["layers"][0]["lods"], json!(2));
        assert_eq!(r["layers"][0]["cast_shadows"], json!(false));
        assert_eq!(r["grid"]["chunk_level"], json!(2));
        assert_eq!(r["stream"]["budget_bytes"], json!(1000));
        // ADR-8842: the cross-fade length and the chunks fading (none: no frame drove the stream).
        assert_eq!(
            r["stream"]["fade_frames"],
            json!(regia_terrain::DEFAULT_LAYER_FADE_FRAMES)
        );
        assert_eq!(r["stream"]["fading"], json!(0));
        // Every chunk keeps its coarsest LOD (LOD 1); the nearest ones also hold LOD 0.
        assert_eq!(r["stream"]["resident"][1], json!(3));
        assert!(r["stream"]["resident"][0].as_u64().is_some_and(|n| n >= 1));
        assert_eq!(r["stream"]["pending"], json!(0));
        assert!(r["stream"]["bytes"].as_u64().is_some_and(|b| b >= 150));
        assert_eq!(r["shells"], json!([]));
        assert_eq!(r["cover_windows"], json!(0));

        let err = match crate::call_local(&mut world, "terrain.mesh_layers", json!({ "x": 1 }), None) {
            crate::LocalReply::Done(Err(e)) => e,
            other => panic!("expected an error: {other:?}"),
        };
        // The unknown key is refused by name (ADR-8627: `map` and `section` are the parameters now).
        assert!(err.message.contains("no parameter `x`"), "{}", err.message);
        assert_eq!(err.data.as_ref().map(|d| d["param"].clone()), Some(json!("x")));
    }

    /// ADR-8597: a terrain whose only layers are cliff shells lists them, with the cover windows
    /// the draw needs.
    #[test]
    fn mesh_layers_lists_shells() {
        use regia_terrain::{MinMaxPyramid, ShellCover, ShellLayer, Terrain, TerrainLayers, TerrainMap};
        let mut world = World::new();
        let n = 65u32;
        let map =
            TerrainMap::from_heights(n, n, vec![0.0; (n * n) as usize], 64.0, 1.0, 0.0).expect("flat map");
        let minmax = MinMaxPyramid::build(&map, 2).expect("minmax");
        let terrain = Terrain {
            map,
            cdlod: CdlodConfig::default(),
            root_level: 2,
            minmax,
            layers: TerrainLayers::default(),
            holes: None,
            water: None,
        };
        let weights: Vec<u8> = (0..9 * 9).map(|i| if i % 9 == 4 { 255 } else { 0 }).collect();
        let cover = ShellCover::new([9, 9], 2.0, [-8.0, -8.0], weights, 0.6).expect("cover");
        let mut layers = LevelMeshLayers::new();
        layers.push_shell(ShellLayer::new("cliff_a", cover).expect("shell"));
        world.spawn((terrain, layers));
        let r = done(crate::call_local(
            &mut world,
            "terrain.mesh_layers",
            json!({}),
            None,
        ));
        assert_eq!(r["loaded"], json!(true));
        assert_eq!(r["shells"][0]["id"], json!("cliff_a"));
        assert_eq!(r["shells"][0]["hidden_nodes"], json!(9));
        assert_eq!(r["shells"][0]["size"], json!([9, 9]));
        assert_eq!(r["cover_windows"], json!(1));
        assert_eq!(r["layers"], json!([]));
    }

    /// ADR-10408: `cover_windows` is the count the draw is using. The cover follows
    /// `enabled && hide_ground`. `draw_meshes` hides meshes and leaves the cover in place.
    #[test]
    fn mesh_layers_cover_windows_follow_the_draw_settings() {
        use regia_terrain::{
            MinMaxPyramid, ShellCover, ShellLayer, ShellSettings, Terrain, TerrainLayers, TerrainMap,
        };
        let n = 65u32;
        let map =
            TerrainMap::from_heights(n, n, vec![0.0; (n * n) as usize], 64.0, 1.0, 0.0).expect("flat map");
        let minmax = MinMaxPyramid::build(&map, 2).expect("minmax");
        let terrain = Terrain {
            map,
            cdlod: CdlodConfig::default(),
            root_level: 2,
            minmax,
            layers: TerrainLayers::default(),
            holes: None,
            water: None,
        };
        let weights: Vec<u8> = (0..9 * 9).map(|i| if i % 9 == 4 { 255 } else { 0 }).collect();
        let cover = ShellCover::new([9, 9], 2.0, [-8.0, -8.0], weights, 0.6).expect("cover");
        let mut layers = LevelMeshLayers::new();
        layers.push_shell(ShellLayer::new("cliff_a", cover).expect("shell"));
        let mut world = World::new();
        world.spawn((terrain, layers));

        let read = |world: &mut World| done(crate::call_local(world, "terrain.mesh_layers", json!({}), None));
        world.insert_resource(ShellSettings {
            hide_ground: false,
            ..ShellSettings::default()
        });
        let hidden = read(&mut world);
        assert_eq!(hidden["shells"][0]["id"], json!("cliff_a"));
        assert_eq!(
            hidden["cover_windows"],
            json!(0),
            "hide_ground off: the draw has no cover windows"
        );

        world.insert_resource(ShellSettings {
            enabled: false,
            ..ShellSettings::default()
        });
        assert_eq!(
            read(&mut world)["cover_windows"],
            json!(0),
            "enabled off: the draw has no cover windows"
        );

        world.insert_resource(ShellSettings {
            draw_meshes: false,
            ..ShellSettings::default()
        });
        assert_eq!(
            read(&mut world)["cover_windows"],
            json!(1),
            "draw_meshes off: the cover still follows hide_ground"
        );
    }

    /// ADR-10408: the setter inserts the resource, applies the fields that were sent, and the
    /// getter reads them back.
    #[test]
    fn terrain_set_shell_settings_round_trips() {
        let mut world = World::new();
        // A successful edit stamps `agent.changes`, which reads `Time`.
        world.insert_resource(Time::default());
        let before = done(crate::call_local(
            &mut world,
            "terrain.shell_settings",
            json!({}),
            None,
        ));
        assert_eq!(
            before,
            json!({"enabled": true, "hide_ground": true, "draw_meshes": true})
        );
        assert!(world.get_resource::<regia_terrain::ShellSettings>().is_none());
        let set = done(crate::call_local(
            &mut world,
            "terrain.set_shell_settings",
            json!({"draw_meshes": false}),
            None,
        ));
        assert_eq!(
            set,
            json!({"enabled": true, "hide_ground": true, "draw_meshes": false})
        );
        assert!(world.get_resource::<regia_terrain::ShellSettings>().is_some());
        let again = done(crate::call_local(
            &mut world,
            "terrain.set_shell_settings",
            json!({"enabled": false, "hide_ground": false}),
            None,
        ));
        assert_eq!(
            again,
            json!({"enabled": false, "hide_ground": false, "draw_meshes": false})
        );
        let read = done(crate::call_local(
            &mut world,
            "terrain.shell_settings",
            json!({}),
            None,
        ));
        assert_eq!(read, again);
    }

    /// ADR-10408: a non-boolean or an unknown field is `shell_settings_invalid`.
    #[test]
    fn terrain_set_shell_settings_refuses_a_bad_field() {
        let mut world = World::new();
        for params in [json!({"draw_meshes": "no"}), json!({"meshes": false})] {
            let err = match crate::call_local(&mut world, "terrain.set_shell_settings", params, None) {
                crate::LocalReply::Done(Err(e)) => e,
                other => panic!("expected an error: {other:?}"),
            };
            assert_eq!(err.code, protocol::INVALID_PARAMS);
            assert_eq!(
                err.data.as_ref().and_then(|d| d["code"].as_str()),
                Some("shell_settings_invalid"),
                "{}",
                err.message
            );
        }
        assert!(world.get_resource::<regia_terrain::ShellSettings>().is_none());
    }
}
