// SPDX-License-Identifier: MPL-2.0
//! Editor Corridor tool (`docs/specs/82-terrain-editing.md` § 16, ADR-16089): pick a spline and a
//! `.corridor.ron` profile, preview the footprint and left/right catch lines in the viewport,
//! apply non-destructively as one undoable terrain edit layer, and inspect the station earthwork
//! volume and mass-haul table.

use std::path::PathBuf;

use regia_app::prelude::*;
use regia_core::math::{Vec2, Vec3};
use regia_procgen::road::RoadOf;
use regia_procgen::road_corridor::{
    RoadCorridorRequest, apply_road_corridor_to_world, preview_road_corridor_in_world, resolve_road_corridor,
};
use regia_scene::components::Name;
use regia_scene::spline::Spline;
use regia_scene::{GlobalTransform, Transform};
use regia_terrain::{
    CorridorApplyOptions, CorridorApplyOutcome, CorridorBranch, CorridorPreview, CorridorProfile, Terrain,
    VerticalProfileMode, apply_corridor_to_world, preview_corridor_in_world,
    preview_corridor_network_in_world,
};

/// Editor state for the Terrain panel's Corridor tool.
#[derive(Resource, Clone, Debug)]
pub struct CorridorToolState {
    /// Selected spline entity to grade along (`None` uses the primary selected spline if any).
    pub spline_entity: Option<Entity>,
    /// Optional project-relative `.road.ron` asset path driving centerline selection and bed width
    /// (ADR-16096).
    pub road_asset_path: String,
    /// When linked to a road, also include intersecting `RoadOf` splines so junctions blend smoothly.
    pub include_connected_roads: bool,
    /// Automatically re-derive the live preview whenever a linked road spline or `.road.ron`
    /// asset changes.
    pub live_road_sync: bool,
    /// Last evaluated linked-road revision digest (`None` when not synced or standalone spline).
    pub linked_road_revision: Option<String>,
    /// Project-relative `.corridor.ron` profile path.
    pub profile_path: String,
    /// Active editable corridor profile.
    pub profile: CorridorProfile,
    /// Target `Add` edit layer name created on apply.
    pub layer_name: String,
    /// Optional bank material layer channel (`0..8`) painted where `bank_mask > 0`.
    pub bank_material_layer: Option<usize>,
    /// Optional project-relative output directory for PNG cut/fill/bank masks.
    pub mask_dir: String,
    /// Whether the viewport draws the footprint and left/right catch-line preview overlay.
    pub show_preview: bool,
    /// Latest computed preview, catch lines, clamping report and earthwork volume table.
    pub preview: Option<CorridorPreview>,
    /// Status or error message from the last action.
    pub status: String,
}

impl Default for CorridorToolState {
    fn default() -> Self {
        Self {
            spline_entity: None,
            road_asset_path: String::new(),
            include_connected_roads: true,
            live_road_sync: true,
            linked_road_revision: None,
            profile_path: String::new(),
            profile: CorridorProfile::default(),
            layer_name: "corridor".to_owned(),
            bank_material_layer: None,
            mask_dir: String::new(),
            show_preview: true,
            preview: None,
            status: String::new(),
        }
    }
}

/// Lists every entity in `world` carrying a [`Spline`], ordered deterministically by entity id.
pub fn list_spline_entities(world: &mut World) -> Vec<(Entity, String)> {
    let mut query = world.query_filtered::<(Entity, Option<&Name>), With<Spline>>();
    let mut items: Vec<(Entity, String)> = query
        .iter(world)
        .map(|(e, name)| {
            let label = name
                .map(|n| n.as_str().to_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("Spline {}", e.to_bits()));
            (e, label)
        })
        .collect();
    items.sort_by_key(|(e, _)| e.to_bits());
    items
}

fn target_terrain(world: &mut World) -> Option<Entity> {
    let selected = world
        .get_resource::<crate::selection::Selection>()
        .and_then(crate::selection::Selection::primary);
    if let Some(e) = selected
        && world.get::<Terrain>(e).is_some()
    {
        return Some(e);
    }
    let mut q = world.query_filtered::<Entity, With<Terrain>>();
    q.iter(world).min_by_key(|e| e.to_bits())
}

fn active_spline(
    world: &World,
    state: &CorridorToolState,
) -> Option<(Entity, Spline, Option<regia_core::math::Affine3A>)> {
    let ent = state
        .spline_entity
        .filter(|e| world.get::<Spline>(*e).is_some())
        .or_else(|| {
            world
                .get_resource::<crate::selection::Selection>()
                .and_then(crate::selection::Selection::primary)
                .filter(|e| world.get::<Spline>(*e).is_some())
        })?;
    let spline = world.get::<Spline>(ent)?.clone();
    let tf = world
        .get::<GlobalTransform>(ent)
        .map(|gt| gt.0)
        .or_else(|| world.get::<Transform>(ent).map(Transform::compute_affine));
    Some((ent, spline, tf))
}

fn project_path(world: &World, rel: &str) -> Result<PathBuf, String> {
    let trimmed = rel.trim();
    if trimmed.is_empty() {
        return Err("path is empty".into());
    }
    let root = world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|p| p.root.clone())
        .ok_or_else(|| "open a project first".to_owned())?;
    let rel_path = std::path::Path::new(trimmed);
    if rel_path.is_absolute()
        || rel_path
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return Err("path must be relative to the project root without `..`".into());
    }
    Ok(root.join(rel_path))
}

fn project_root(world: &World) -> Option<PathBuf> {
    world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|p| p.root.clone())
        .or_else(|| {
            world
                .get_resource::<regia_asset::AssetServer>()
                .map(|s| s.project_root().to_path_buf())
        })
}

fn build_road_request(world: &World, state: &CorridorToolState) -> Option<RoadCorridorRequest> {
    let explicit_asset = state.road_asset_path.trim();
    let has_asset = !explicit_asset.is_empty();
    let has_profile_source = state.profile.source_road.is_some();
    let active_road_ent = active_spline(world, state)
        .map(|(ent, _, _)| ent)
        .filter(|ent| world.get::<RoadOf>(*ent).is_some());

    if !has_asset && !has_profile_source && active_road_ent.is_none() {
        return None;
    }
    let road_entities = if has_asset || has_profile_source {
        match state.spline_entity {
            Some(ent) if world.get::<Spline>(ent).is_some() => vec![ent],
            _ => Vec::new(),
        }
    } else if let Some(ent) = active_road_ent {
        vec![ent]
    } else {
        Vec::new()
    };
    Some(RoadCorridorRequest {
        profile: state.profile.clone(),
        road_asset: has_asset.then(|| explicit_asset.to_owned()),
        road_entities,
        road_name: None,
        station_range_m: None,
        include_connected_roads: state.include_connected_roads,
    })
}

/// Loads a `.corridor.ron` profile from `rel_path` under the open project root into
/// [`CorridorToolState`].
///
/// # Errors
///
/// Returns an error message if the path is invalid, unreadable, or malformed.
pub fn load_profile_from_project(world: &mut World, rel_path: &str) -> Result<CorridorProfile, String> {
    let full = project_path(world, rel_path)?;
    let text =
        regia_agent::confined_fs::read_to_string(&full).map_err(|e| format!("read `{rel_path}`: {e}"))?;
    let profile = CorridorProfile::from_ron(&text).map_err(|e| e.to_string())?;
    let mut state = world.get_resource_or_insert_with(CorridorToolState::default);
    state.profile_path = rel_path.to_owned();
    state.road_asset_path = profile
        .source_road
        .as_ref()
        .map_or_else(String::new, |s| s.road_asset.clone());
    state.linked_road_revision = None;
    state.profile = profile.clone();
    state.status = format!("loaded {rel_path}");
    Ok(profile)
}

/// Saves `profile` as canonical `.corridor.ron` to `rel_path` under the open project root.
///
/// # Errors
///
/// Returns an error message if validation, serialization, or writing fails.
pub fn save_profile_to_project(
    world: &World,
    rel_path: &str,
    profile: &CorridorProfile,
) -> Result<PathBuf, String> {
    let full = project_path(world, rel_path)?;
    crate::atomic_write::guard_direct_write(&full)?;
    let text = profile.to_ron().map_err(|e| e.to_string())?;
    if let Some(parent) = full.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create directory: {e}"))?;
    }
    let tmp = full.with_extension(format!("ron.tmp.{}", std::process::id()));
    regia_agent::confined_fs::write(&tmp, text).map_err(|e| format!("write `{rel_path}`: {e}"))?;
    regia_agent::confined_fs::rename(&tmp, &full).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("rename `{rel_path}`: {e}")
    })?;
    Ok(full)
}

/// Checks whether any linked road spline or `.road.ron` asset changed since the last preview and,
/// when so, re-derives [`CorridorToolState::preview`] automatically (ADR-16096).
///
/// Returns `true` when the preview was recomputed. Errors (such as a missing `.road.ron` file)
/// are written to [`CorridorToolState::status`] without panicking.
pub fn sync_linked_road_preview(world: &mut World) -> bool {
    let _span = tracing::info_span!(target: "regia_editor", "terrain_corridor.live_road_sync").entered();
    let Some(terrain_ent) = target_terrain(world) else {
        return false;
    };
    let state = world
        .get_resource::<CorridorToolState>()
        .cloned()
        .unwrap_or_default();
    let Some(req) = build_road_request(world, &state) else {
        return false;
    };
    let root = project_root(world);
    let resolved = match resolve_road_corridor(world, root.as_deref(), &req) {
        Ok(r) => r,
        Err(err) => {
            let mut res = world.get_resource_or_insert_with(CorridorToolState::default);
            res.linked_road_revision = None;
            res.status = err.to_string();
            return false;
        }
    };
    if state.preview.is_some()
        && state.linked_road_revision.as_deref() == Some(resolved.road_revision_hash.as_str())
    {
        return false;
    }
    let branch_refs: Vec<CorridorBranch<'_>> = resolved
        .branches
        .iter()
        .map(|b| CorridorBranch {
            spline: &b.spline,
            transform: b.transform.as_ref(),
            profile: &b.profile,
            junction_margin_m: b.junction_margin_m,
        })
        .collect();
    match preview_corridor_network_in_world(world, terrain_ent, &branch_refs) {
        Ok(eval) => {
            let preview = eval.preview;
            let mut res = world.get_resource_or_insert_with(CorridorToolState::default);
            res.status = format!(
                "road preview ({} branches, {} junctions): {:.1} m, {} cells, cut {:.1} m³, fill {:.1} m³",
                resolved.branches.len(),
                preview.junctions.len(),
                preview.length_m,
                preview.modified_cells,
                preview.volumes.cell_cut_m3,
                preview.volumes.cell_fill_m3
            );
            res.preview = Some(preview);
            res.linked_road_revision = Some(resolved.road_revision_hash);
            true
        }
        Err(err) => {
            let mut res = world.get_resource_or_insert_with(CorridorToolState::default);
            res.linked_road_revision = None;
            res.status = err.to_string();
            false
        }
    }
}

/// Recomputes [`CorridorToolState::preview`] from the linked road or selected spline, active
/// profile and target terrain without mutating the terrain.
///
/// # Errors
///
/// Returns an error message when no terrain, road or spline is available or evaluation fails.
pub fn refresh_preview(world: &mut World) -> Result<CorridorPreview, String> {
    let _span = tracing::info_span!(target: "regia_editor", "terrain_corridor.preview").entered();
    let terrain_ent = target_terrain(world).ok_or_else(|| "no terrain in the level".to_owned())?;
    let state = world
        .get_resource::<CorridorToolState>()
        .cloned()
        .unwrap_or_default();
    if let Some(req) = build_road_request(world, &state) {
        let root = project_root(world);
        let out = preview_road_corridor_in_world(world, terrain_ent, root.as_deref(), &req)
            .map_err(|e| e.to_string())?;
        let preview = out.evaluation.preview;
        let mut res = world.get_resource_or_insert_with(CorridorToolState::default);
        res.preview = Some(preview.clone());
        res.linked_road_revision = Some(out.resolved.road_revision_hash);
        res.status = format!(
            "road preview ({} branches, {} junctions): {:.1} m, {} cells, cut {:.1} m³, fill {:.1} m³",
            out.resolved.branches.len(),
            preview.junctions.len(),
            preview.length_m,
            preview.modified_cells,
            preview.volumes.cell_cut_m3,
            preview.volumes.cell_fill_m3
        );
        return Ok(preview);
    }
    let (_, spline, tf) =
        active_spline(world, &state).ok_or_else(|| "pick or select a spline entity".to_owned())?;
    let eval = preview_corridor_in_world(world, terrain_ent, &spline, tf.as_ref(), &state.profile)
        .map_err(|e| e.to_string())?;
    let preview = eval.preview.clone();
    let mut res = world.get_resource_or_insert_with(CorridorToolState::default);
    res.preview = Some(preview.clone());
    res.linked_road_revision = None;
    res.status = format!(
        "preview: {:.1} m, {} cells, cut {:.1} m³, fill {:.1} m³",
        preview.length_m, preview.modified_cells, preview.volumes.cell_cut_m3, preview.volumes.cell_fill_m3
    );
    Ok(preview)
}

/// Applies the active corridor profile along the linked road(s) or picked spline as one
/// non-destructive, undoable terrain edit layer, updating [`crate::command::UndoStack`] and
/// optionally writing PNG masks.
///
/// # Errors
///
/// Returns an error message when no terrain, road or spline is available or apply fails.
pub fn apply_corridor(world: &mut World) -> Result<CorridorApplyOutcome, String> {
    let _span = tracing::info_span!(target: "regia_editor", "terrain_corridor.apply").entered();
    let terrain_ent = target_terrain(world).ok_or_else(|| "no terrain in the level".to_owned())?;
    let state = world
        .get_resource::<CorridorToolState>()
        .cloned()
        .unwrap_or_default();
    let mask_dir = if state.mask_dir.trim().is_empty() {
        None
    } else {
        Some(project_path(world, &state.mask_dir)?)
    };
    let opts = CorridorApplyOptions {
        layer_name: if state.layer_name.trim().is_empty() {
            "corridor".to_owned()
        } else {
            state.layer_name.trim().to_owned()
        },
        bank_material_layer: state.bank_material_layer,
    };
    let (outcome, rev) = if let Some(req) = build_road_request(world, &state) {
        let root = project_root(world);
        let out = apply_road_corridor_to_world(world, terrain_ent, root.as_deref(), &req, &opts)
            .map_err(|e| e.to_string())?;
        (out.apply, Some(out.resolved.road_revision_hash))
    } else {
        let (_, spline, tf) =
            active_spline(world, &state).ok_or_else(|| "pick or select a spline entity".to_owned())?;
        let out = apply_corridor_to_world(world, terrain_ent, &spline, tf.as_ref(), &state.profile, &opts)
            .map_err(|e| e.to_string())?;
        (out, None)
    };
    crate::terrain_layers::drain_layer_log(world);
    if let Some(dir) = mask_dir {
        let safe_prefix: String = outcome
            .layer_name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        outcome
            .evaluation
            .masks
            .write_pngs(&dir, &safe_prefix)
            .map_err(|e| e.to_string())?;
    }
    let mut res = world.get_resource_or_insert_with(CorridorToolState::default);
    res.preview = Some(outcome.evaluation.preview.clone());
    res.linked_road_revision = rev;
    res.status = format!(
        "applied layer `{}` (id {}): {} cells, cut {:.1} m³, fill {:.1} m³",
        outcome.layer_name,
        outcome.layer_id,
        outcome.evaluation.preview.modified_cells,
        outcome.evaluation.preview.volumes.cell_cut_m3,
        outcome.evaluation.preview.volumes.cell_fill_m3
    );
    Ok(outcome)
}

/// Draws the Corridor section inside the Terrain panel: spline picker, `.corridor.ron` profile
/// loader/editor, viewport preview toggle, Apply button, and earthwork volume table.
pub fn panel(ui: &mut egui::Ui, world: &mut World) {
    let _span = tracing::info_span!(target: "regia_editor", "terrain_corridor.panel").entered();
    ui.separator();
    ui.heading(tr!("ed-terrain-corridor-heading", "Cut-and-fill corridor"));

    let splines = list_spline_entities(world);
    let mut state = world
        .get_resource_or_insert_with(CorridorToolState::default)
        .clone();

    // Spline picker.
    let current_label = state
        .spline_entity
        .and_then(|e| splines.iter().find(|(ent, _)| *ent == e).map(|(_, l)| l.clone()))
        .unwrap_or_else(|| tr!("ed-terrain-corridor-none-spline", "None (use selection)"));
    ui.horizontal(|ui| {
        ui.label(tr!("ed-terrain-corridor-spline", "Spline"));
        egui::ComboBox::from_id_salt("terrain_corridor_spline_picker")
            .selected_text(current_label)
            .show_ui(ui, |ui| {
                if ui
                    .selectable_label(
                        state.spline_entity.is_none(),
                        tr!("ed-terrain-corridor-none-spline", "None (use selection)"),
                    )
                    .clicked()
                {
                    state.spline_entity = None;
                }
                for (ent, label) in &splines {
                    if ui
                        .selectable_label(state.spline_entity == Some(*ent), label)
                        .clicked()
                    {
                        state.spline_entity = Some(*ent);
                    }
                }
            });
    });

    // Road asset link (.road.ron) driving centerline and bed width (ADR-16096).
    ui.horizontal(|ui| {
        ui.label(tr!("ed-terrain-corridor-road-asset", "Road asset"));
        ui.add(crate::controls::floor_text_line(ui, &mut state.road_asset_path));
    });
    ui.checkbox(
        &mut state.include_connected_roads,
        tr!(
            "ed-terrain-corridor-include-connected",
            "Include connected roads (blend junctions)"
        ),
    );
    ui.checkbox(
        &mut state.live_road_sync,
        tr!("ed-terrain-corridor-live-road-sync", "Live preview on road edit"),
    );

    // Profile file path (.corridor.ron) load / save.
    let mut want_load = false;
    let mut want_save = false;
    ui.horizontal(|ui| {
        ui.label(tr!("ed-terrain-corridor-profile", "Profile"));
        ui.add(crate::controls::floor_text_line(ui, &mut state.profile_path));
        if ui.button(tr!("ed-terrain-corridor-load", "Load")).clicked() {
            want_load = true;
        }
        if ui.button(tr!("ed-terrain-corridor-save", "Save")).clicked() {
            want_save = true;
        }
    });

    // Cross-section and vertical grading controls.
    ui.horizontal_wrapped(|ui| {
        ui.label(tr!("ed-terrain-corridor-bed-left", "Left bed"));
        ui.add(
            egui::DragValue::new(&mut state.profile.bed_half_width_left_m)
                .range(0.0..=1000.0)
                .speed(0.1)
                .suffix(" m"),
        );
        ui.label(tr!("ed-terrain-corridor-bed-right", "Right bed"));
        ui.add(
            egui::DragValue::new(&mut state.profile.bed_half_width_right_m)
                .range(0.0..=1000.0)
                .speed(0.1)
                .suffix(" m"),
        );
        ui.label(tr!("ed-terrain-corridor-crown", "Crown"));
        ui.add(
            egui::DragValue::new(&mut state.profile.cross_fall_pct)
                .range(-50.0..=50.0)
                .speed(0.1)
                .suffix("%"),
        );
    });
    ui.horizontal_wrapped(|ui| {
        ui.label(tr!("ed-terrain-corridor-cut-slope", "Cut H:V"));
        ui.add(
            egui::DragValue::new(&mut state.profile.cut_slope_hv)
                .range(0.05..=20.0)
                .speed(0.05),
        );
        ui.label(tr!("ed-terrain-corridor-fill-slope", "Fill H:V"));
        ui.add(
            egui::DragValue::new(&mut state.profile.fill_slope_hv)
                .range(0.05..=20.0)
                .speed(0.05),
        );
        ui.label(tr!("ed-terrain-corridor-rounding", "Rounding"));
        ui.add(
            egui::DragValue::new(&mut state.profile.catch_rounding_m)
                .range(0.0..=50.0)
                .speed(0.1)
                .suffix(" m"),
        );
    });
    ui.horizontal_wrapped(|ui| {
        ui.label(tr!("ed-terrain-corridor-max-cut", "Max cut"));
        ui.add(
            egui::DragValue::new(&mut state.profile.max_cut_m)
                .range(0.1..=1000.0)
                .speed(0.5)
                .suffix(" m"),
        );
        ui.label(tr!("ed-terrain-corridor-max-fill", "Max fill"));
        ui.add(
            egui::DragValue::new(&mut state.profile.max_fill_m)
                .range(0.1..=1000.0)
                .speed(0.5)
                .suffix(" m"),
        );
        ui.label(tr!("ed-terrain-corridor-max-grade", "Max grade"));
        ui.add(
            egui::DragValue::new(&mut state.profile.vertical.max_grade_pct)
                .range(0.1..=100.0)
                .speed(0.2)
                .suffix("%"),
        );
    });
    ui.horizontal(|ui| {
        ui.label(tr!("ed-terrain-corridor-vertical-mode", "Vertical"));
        let mode_label = match state.profile.vertical.mode {
            VerticalProfileMode::FollowGround => tr!("ed-terrain-corridor-follow-ground", "Follow ground"),
            VerticalProfileMode::SplineY => tr!("ed-terrain-corridor-spline-y", "Spline Y"),
        };
        egui::ComboBox::from_id_salt("terrain_corridor_vertical_mode")
            .selected_text(mode_label)
            .show_ui(ui, |ui| {
                ui.selectable_value(
                    &mut state.profile.vertical.mode,
                    VerticalProfileMode::FollowGround,
                    tr!("ed-terrain-corridor-follow-ground", "Follow ground"),
                );
                ui.selectable_value(
                    &mut state.profile.vertical.mode,
                    VerticalProfileMode::SplineY,
                    tr!("ed-terrain-corridor-spline-y", "Spline Y"),
                );
            });
        ui.label(tr!("ed-terrain-corridor-offset", "Offset"));
        ui.add(
            egui::DragValue::new(&mut state.profile.vertical.elevation_offset_m)
                .range(-1000.0..=1000.0)
                .speed(0.1)
                .suffix(" m"),
        );
    });
    ui.horizontal(|ui| {
        ui.label(tr!("ed-terrain-corridor-layer", "Layer"));
        ui.add(crate::controls::floor_text_line(ui, &mut state.layer_name));
    });
    ui.checkbox(
        &mut state.show_preview,
        tr!(
            "ed-terrain-corridor-show-preview",
            "Show footprint and catch lines"
        ),
    );

    let mut want_preview = false;
    let mut want_apply = false;
    ui.horizontal(|ui| {
        if ui.button(tr!("ed-terrain-corridor-preview", "Preview")).clicked() {
            want_preview = true;
        }
        if ui
            .button(tr!("ed-terrain-corridor-apply", "Apply corridor"))
            .clicked()
        {
            want_apply = true;
        }
    });

    world.insert_resource(state.clone());

    if want_load && let Err(err) = load_profile_from_project(world, &state.profile_path) {
        world
            .get_resource_or_insert_with(CorridorToolState::default)
            .status = err;
    }
    if want_save {
        match save_profile_to_project(world, &state.profile_path, &state.profile) {
            Ok(_) => {
                world
                    .get_resource_or_insert_with(CorridorToolState::default)
                    .status = format!("saved {}", state.profile_path);
            }
            Err(err) => {
                world
                    .get_resource_or_insert_with(CorridorToolState::default)
                    .status = err;
            }
        }
    }
    if want_preview && let Err(err) = refresh_preview(world) {
        world
            .get_resource_or_insert_with(CorridorToolState::default)
            .status = err;
    } else if !want_preview && !want_apply && state.show_preview && state.live_road_sync {
        sync_linked_road_preview(world);
    }
    if want_apply && let Err(err) = apply_corridor(world) {
        world
            .get_resource_or_insert_with(CorridorToolState::default)
            .status = err;
    }

    let final_state = world
        .get_resource::<CorridorToolState>()
        .cloned()
        .unwrap_or_default();
    if !final_state.status.is_empty() {
        ui.label(&final_state.status);
    }

    // Earthwork volume summary and station table.
    if let Some(preview) = &final_state.preview {
        let v = &preview.volumes;
        ui.label(tr!(
            "ed-terrain-corridor-volume-summary",
            "Cell cut { $cell_cut } m³, fill { $cell_fill } m³ | AEA cut { $aea_cut } m³, fill { $aea_fill } m³ (bound ±{ $bound } m³)",
            cell_cut = format!("{:.1}", v.cell_cut_m3),
            cell_fill = format!("{:.1}", v.cell_fill_m3),
            aea_cut = format!("{:.1}", v.aea_cut_m3),
            aea_fill = format!("{:.1}", v.aea_fill_m3),
            bound = format!("{:.1}", v.discretization_bound_m3),
        ));
        if !preview.junctions.is_empty() {
            let max_step = preview
                .junctions
                .iter()
                .map(|j| j.max_bed_step_m)
                .fold(0.0_f64, f64::max);
            ui.label(tr!(
                "ed-terrain-corridor-junction-summary",
                "{ $count } junctions blended (max core step { $step } m)",
                count = preview.junctions.len(),
                step = format!("{max_step:.3}"),
            ));
        }
        if !preview.clamped_stations.is_empty() {
            let color = crate::theme::tone(ui.ctx(), crate::theme::Tone::Warn, egui::Color32::YELLOW);
            ui.colored_label(
                color,
                crate::controls::status_line(
                    crate::theme::Tone::Warn,
                    tr!(
                        "ed-terrain-corridor-clamped-warning",
                        "{ $count } clamped stations (max cut/fill reached)",
                        count = preview.clamped_stations.len()
                    ),
                ),
            );
        }
        egui::CollapsingHeader::new(tr!("ed-terrain-corridor-volume-table", "Station volume table"))
            .id_salt("terrain_corridor_volume_table")
            .show(ui, |ui| {
                egui::ScrollArea::vertical().max_height(160.0).show(ui, |ui| {
                    egui::Grid::new("terrain_corridor_volumes_grid")
                        .striped(true)
                        .show(ui, |ui| {
                            ui.strong(tr!("ed-terrain-corridor-col-sta", "Sta (m)"));
                            ui.strong(tr!("ed-terrain-corridor-col-cut-a", "Cut A (m²)"));
                            ui.strong(tr!("ed-terrain-corridor-col-fill-a", "Fill A (m²)"));
                            ui.strong(tr!("ed-terrain-corridor-col-cum-cut", "Cum Cut"));
                            ui.strong(tr!("ed-terrain-corridor-col-cum-fill", "Cum Fill"));
                            ui.strong(tr!("ed-terrain-corridor-col-mass", "Mass-Haul"));
                            ui.end_row();
                            for st in &v.stations {
                                ui.label(format!("{:.1}", st.station_m));
                                ui.label(format!("{:.2}", st.cut_area_m2));
                                ui.label(format!("{:.2}", st.fill_area_m2));
                                ui.label(format!("{:.1}", st.cumulative_cut_m3));
                                ui.label(format!("{:.1}", st.cumulative_fill_m3));
                                ui.label(format!("{:.1}", st.mass_haul_ordinate_m3));
                                ui.end_row();
                            }
                        });
                });
            });
    }
}

/// Draws the corridor centerline, footprint cross-ticks, and left/right catch lines in the
/// perspective viewport when [`CorridorToolState::show_preview`] is enabled.
pub fn paint_overlay(ui: &egui::Ui, world: &World, camera: &crate::viewport::EditorCamera, rect: egui::Rect) {
    let Some(state) = world.get_resource::<CorridorToolState>() else {
        return;
    };
    if !state.show_preview {
        return;
    }
    let Some(preview) = &state.preview else {
        return;
    };
    let terrain = world.iter_entities().find_map(|e| e.get::<Terrain>());
    let sample_y = |xz: [f64; 2]| -> f32 {
        terrain.map_or(0.0, |t| t.map.sample_bilinear(xz[0] as f32, xz[1] as f32)) + 0.08
    };
    let size = Vec2::new(rect.width(), rect.height());
    let to_screen = |p: Vec3| {
        crate::viewport::project_to_screen(camera, p, size).map(|s| rect.left_top() + egui::vec2(s.x, s.y))
    };
    let painter = ui.painter_at(rect);

    let draw_polyline = |pts: &[[f64; 2]], stroke: egui::Stroke| {
        for pair in pts.windows(2) {
            let a = Vec3::new(pair[0][0] as f32, sample_y(pair[0]), pair[0][1] as f32);
            let b = Vec3::new(pair[1][0] as f32, sample_y(pair[1]), pair[1][1] as f32);
            if let (Some(sa), Some(sb)) = (to_screen(a), to_screen(b)) {
                painter.line_segment([sa, sb], stroke);
            }
        }
    };

    let center_stroke = egui::Stroke::new(2.0, egui::Color32::from_rgb(245, 210, 70));
    let left_stroke = egui::Stroke::new(2.0, egui::Color32::from_rgb(80, 200, 255));
    let right_stroke = egui::Stroke::new(2.0, egui::Color32::from_rgb(255, 130, 80));
    if preview.branch_previews.is_empty() {
        let center_pts: Vec<[f64; 2]> = preview.stations.iter().map(|s| s.xz).collect();
        draw_polyline(&center_pts, center_stroke);
        draw_polyline(&preview.left_catch_line, left_stroke);
        draw_polyline(&preview.right_catch_line, right_stroke);
    } else {
        for br in &preview.branch_previews {
            draw_polyline(&br.centerline, center_stroke);
            draw_polyline(&br.left_catch_line, left_stroke);
            draw_polyline(&br.right_catch_line, right_stroke);
        }
    }
    // Junction center markers for linked road intersections.
    let j_stroke = egui::Stroke::new(2.0, egui::Color32::from_rgb(120, 240, 170));
    for j in &preview.junctions {
        let p = Vec3::new(
            j.center_xz[0] as f32,
            sample_y(j.center_xz),
            j.center_xz[1] as f32,
        );
        if let Some(sp) = to_screen(p) {
            painter.circle_stroke(sp, 6.0, j_stroke);
        }
    }
    // Cross-section ribs connecting left catch point to right catch point.
    let stride = (preview.stations.len() / 24).max(1);
    let rib_stroke = egui::Stroke::new(1.0, egui::Color32::from_rgba_unmultiplied(200, 220, 255, 140));
    for (i, st) in preview.stations.iter().enumerate() {
        if i.is_multiple_of(stride) || i + 1 == preview.stations.len() {
            let a = Vec3::new(
                st.left_catch_xz[0] as f32,
                sample_y(st.left_catch_xz),
                st.left_catch_xz[1] as f32,
            );
            let b = Vec3::new(
                st.right_catch_xz[0] as f32,
                sample_y(st.right_catch_xz),
                st.right_catch_xz[1] as f32,
            );
            if let (Some(sa), Some(sb)) = (to_screen(a), to_screen(b)) {
                painter.line_segment([sa, sb], rib_stroke);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::UndoStack;
    use regia_terrain::{CdlodConfig, TerrainLayers, TerrainMap};

    fn world_with_terrain_and_spline() -> (World, Entity, Entity) {
        let mut world = World::new();
        let n = 65u32;
        let map =
            TerrainMap::from_heights(n, n, vec![10.0; (n * n) as usize], 64.0, 100.0, -50.0).expect("map");
        let hf = map.to_heightfield();
        let terrain = Terrain::new(
            &hf,
            64.0,
            100.0,
            -50.0,
            CdlodConfig::default(),
            4,
            TerrainLayers::default(),
        )
        .expect("terrain");
        let terrain_ent = world.spawn(terrain).id();
        let spline_ent = world
            .spawn((
                Name::new("Highway A"),
                regia_terrain::straight_spline([-12.0, 0.0], [12.0, 0.0], 6.0),
                Transform::IDENTITY,
                GlobalTransform::IDENTITY,
            ))
            .id();
        (world, terrain_ent, spline_ent)
    }

    #[test]
    fn corridor_tool_preview_apply_undo_redo_and_profile_io() {
        let dir = regia_test_utils::unique_temp_dir("corridor-editor");
        let (mut world, terrain_ent, spline_ent) = world_with_terrain_and_spline();
        world.insert_resource(crate::agent_ext::EditorProject {
            root: Some(dir.clone()),
        });
        let before_bits: Vec<u32> = world
            .get::<Terrain>(terrain_ent)
            .expect("terrain")
            .map
            .heights()
            .iter()
            .map(|h| h.to_bits())
            .collect();

        let profile = CorridorProfile {
            bed_half_width_left_m: 3.0,
            bed_half_width_right_m: 3.0,
            cross_fall_pct: 0.0,
            cut_slope_hv: 1.5,
            fill_slope_hv: 2.0,
            vertical: regia_terrain::VerticalProfile {
                mode: VerticalProfileMode::SplineY,
                vertical_curve_k_m: 0.0,
                ..regia_terrain::VerticalProfile::default()
            },
            ..CorridorProfile::default()
        };
        save_profile_to_project(&world, "corridors/test.corridor.ron", &profile).expect("save profile");
        let loaded = load_profile_from_project(&mut world, "corridors/test.corridor.ron").expect("load");
        assert_eq!(loaded, profile);

        world.resource_mut::<CorridorToolState>().spline_entity = Some(spline_ent);
        world.resource_mut::<CorridorToolState>().layer_name = "corridor_test".into();

        let preview = refresh_preview(&mut world).expect("preview");
        assert!(preview.modified_cells > 0);
        assert!(!preview.left_catch_line.is_empty());
        assert!(!preview.volumes.stations.is_empty());

        let outcome = apply_corridor(&mut world).expect("apply");
        assert_eq!(outcome.layer_name, "corridor_test");
        let applied_bits: Vec<u32> = world
            .get::<Terrain>(terrain_ent)
            .expect("terrain")
            .map
            .heights()
            .iter()
            .map(|h| h.to_bits())
            .collect();
        assert_ne!(before_bits, applied_bits);

        // Undo restores original terrain bits exactly.
        let mut stack = world.remove_resource::<UndoStack>().expect("undo stack");
        assert!(stack.undo(&mut world));
        let undone_bits: Vec<u32> = world
            .get::<Terrain>(terrain_ent)
            .expect("terrain")
            .map
            .heights()
            .iter()
            .map(|h| h.to_bits())
            .collect();
        assert_eq!(before_bits, undone_bits);

        // Redo restores the corridor bits exactly.
        assert!(stack.redo(&mut world));
        let redone_bits: Vec<u32> = world
            .get::<Terrain>(terrain_ent)
            .expect("terrain")
            .map
            .heights()
            .iter()
            .map(|h| h.to_bits())
            .collect();
        assert_eq!(applied_bits, redone_bits);

        // Headless egui render check.
        let ctx = egui::Context::default();
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            panel(ui, &mut world);
        });
        out.textures_delta.clear();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn road_linked_editor_live_preview_rederives_on_spline_and_road_asset_edit() {
        let dir = regia_test_utils::unique_temp_dir("corridor-editor-road-live");
        let (mut world, _terrain_ent, _) = world_with_terrain_and_spline();
        world.insert_resource(crate::agent_ext::EditorProject {
            root: Some(dir.clone()),
        });

        let road_path = dir.join("roads/main.road.ron");
        std::fs::create_dir_all(road_path.parent().expect("parent")).expect("mkdir");
        std::fs::write(
            &road_path,
            "RoadProfile(format_version: 1, width_m: 6.0, shoulders_m: (0.5, 0.5), cross_slope_pct: 0.0, junction: (margin_m: 1.0, material: None))\n",
        )
        .expect("write road");

        let road_a = world
            .spawn((
                Name::new("MainRoad"),
                regia_terrain::straight_spline([-16.0, 0.0], [16.0, 0.0], 6.5),
                RoadOf::new("roads/main.road.ron"),
                Transform::IDENTITY,
                GlobalTransform::IDENTITY,
            ))
            .id();
        let _road_b = world
            .spawn((
                Name::new("CrossRoad"),
                regia_terrain::straight_spline([0.0, -16.0], [0.0, 16.0], 7.5),
                RoadOf::new("roads/main.road.ron"),
                Transform::IDENTITY,
                GlobalTransform::IDENTITY,
            ))
            .id();

        let mut state = CorridorToolState {
            road_asset_path: "roads/main.road.ron".to_owned(),
            ..CorridorToolState::default()
        };
        state.profile.vertical.mode = VerticalProfileMode::SplineY;
        state.profile.vertical.vertical_curve_k_m = 0.0;
        world.insert_resource(state);

        // Initial live sync computes preview for both linked roads and blends the junction.
        assert!(sync_linked_road_preview(&mut world));
        let first_hash = world
            .resource::<CorridorToolState>()
            .preview
            .as_ref()
            .expect("preview")
            .determinism_hash
            .clone();
        let first_cut = world
            .resource::<CorridorToolState>()
            .preview
            .as_ref()
            .expect("preview")
            .volumes
            .cell_cut_m3;
        assert_eq!(
            world
                .resource::<CorridorToolState>()
                .preview
                .as_ref()
                .expect("preview")
                .junctions
                .len(),
            1
        );

        // Unchanged road is a no-op.
        assert!(!sync_linked_road_preview(&mut world));

        // Moving the road spline triggers automatic live re-derivation.
        *world.get_mut::<Spline>(road_a).expect("spline") =
            regia_terrain::straight_spline([-16.0, 3.0], [16.0, 3.0], 6.5);
        assert!(sync_linked_road_preview(&mut world));
        let moved_hash = world
            .resource::<CorridorToolState>()
            .preview
            .as_ref()
            .expect("preview")
            .determinism_hash
            .clone();
        assert_ne!(first_hash, moved_hash);

        // Editing .road.ron width on disk also triggers automatic live re-derivation.
        std::fs::write(
            &road_path,
            "RoadProfile(format_version: 1, width_m: 9.0, shoulders_m: (0.5, 0.5), cross_slope_pct: 0.0, junction: (margin_m: 1.0, material: None))\n",
        )
        .expect("rewrite road");
        assert!(sync_linked_road_preview(&mut world));
        let widened_cut = world
            .resource::<CorridorToolState>()
            .preview
            .as_ref()
            .expect("preview")
            .volumes
            .cell_cut_m3;
        assert!(widened_cut > first_cut);

        // Missing road asset reports an error status and never panics.
        world.resource_mut::<CorridorToolState>().road_asset_path = "roads/missing.road.ron".to_owned();
        assert!(!sync_linked_road_preview(&mut world));
        assert!(
            world
                .resource::<CorridorToolState>()
                .status
                .contains("missing.road.ron")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
