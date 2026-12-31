// SPDX-License-Identifier: MPL-2.0
//! Mesh maps panel: bake tangent-space maps from a high mesh onto a low mesh (ADR-15356).
//!
//! The panel sends [`request_json`] to `mesh.bake_maps` and polls `mesh.bake_status`. The bake
//! runs on a worker, so the frame does not trace rays.

use regia_ecs::prelude::*;
use serde_json::{Map, Value, json};

/// Settings the Mesh maps panel sends to `mesh.bake_maps`.
#[derive(Resource, Clone, Debug)]
pub struct MeshMapPanel {
    /// Edge of the square image, in texels.
    pub resolution: u32,
    /// Map names, in bake order.
    pub maps: Vec<String>,
    /// `"cpu"` or `"gpu"`.
    pub device: String,
    /// Dilation radius in texels.
    pub padding: u32,
    /// Auto-cage offset before the low surface.
    pub front: f32,
    /// Extra ray distance past the low surface.
    pub rear: f32,
    /// Ray cap. `0` leaves the cage segment uncapped.
    pub max_ray_distance: f32,
    /// `unorm8`, `unorm16` or `float`.
    pub format: String,
    /// Pairs OBJ parts by the `_low` and `_high` name suffixes.
    pub match_by_name: bool,
    /// Casts along one normal per position, so hard edges leave no gap.
    pub averaged_rays: bool,
    /// Straightens the details averaged rays skew. Used with `averaged_rays` only.
    pub skew_correction: bool,
    /// OBJ path of the low mesh. Empty until the user types one.
    pub low_path: String,
    /// OBJ path of the high mesh.
    pub high_path: String,
    /// Directory for the textures and the sidecar. Empty keeps the bake in memory.
    pub out_dir: String,
    /// Last status line drawn in the panel.
    pub line: String,
    /// While true, each frame reads `mesh.bake_status`.
    pub polling: bool,
}

impl Default for MeshMapPanel {
    fn default() -> Self {
        Self {
            resolution: 64,
            maps: vec!["normal".to_string()],
            device: "cpu".to_string(),
            padding: 4,
            front: 0.05,
            rear: 0.5,
            max_ray_distance: 0.0,
            format: "float".to_string(),
            match_by_name: false,
            averaged_rays: false,
            skew_correction: true,
            low_path: String::new(),
            high_path: String::new(),
            out_dir: String::new(),
            line: String::new(),
            polling: false,
        }
    }
}

const MAPS: &[(&str, crate::l10n::EdStr)] = &[
    ("normal", ed_str!("ed-mesh-map-panel-map-normal", "Normal")),
    (
        "ambient_occlusion",
        ed_str!("ed-mesh-map-panel-map-ambient-occlusion", "Ambient occlusion"),
    ),
    (
        "curvature",
        ed_str!("ed-mesh-map-panel-map-curvature", "Curvature"),
    ),
    (
        "thickness",
        ed_str!("ed-mesh-map-panel-map-thickness", "Thickness"),
    ),
    (
        "world_position",
        ed_str!("ed-mesh-map-panel-map-world-position", "World position"),
    ),
    (
        "object_position",
        ed_str!("ed-mesh-map-panel-map-object-position", "Object position"),
    ),
    (
        "material_id",
        ed_str!("ed-mesh-map-panel-map-material-id", "Material id"),
    ),
    (
        "vertex_color",
        ed_str!("ed-mesh-map-panel-map-vertex-color", "Vertex color"),
    ),
    (
        "bent_normal",
        ed_str!("ed-mesh-map-panel-map-bent-normal", "Bent normal"),
    ),
    ("height", ed_str!("ed-mesh-map-panel-map-height", "Height")),
];

/// The JSON object `mesh.bake_maps` accepts for these settings. `wait` is false.
#[must_use]
pub fn request_json(panel: &MeshMapPanel) -> Value {
    let mut map = Map::new();
    map.insert("maps".into(), json!(panel.maps));
    map.insert("resolution".into(), json!(panel.resolution));
    map.insert("device".into(), json!(panel.device));
    map.insert("padding".into(), json!(panel.padding));
    map.insert("front".into(), json!(panel.front));
    map.insert("rear".into(), json!(panel.rear));
    map.insert("max_ray_distance".into(), json!(panel.max_ray_distance));
    map.insert("format".into(), json!(panel.format));
    map.insert("wait".into(), json!(false));
    if panel.match_by_name {
        map.insert("match_by_name".into(), json!(true));
    }
    if panel.averaged_rays {
        map.insert("ray_direction".into(), json!("averaged"));
        if panel.skew_correction {
            map.insert("skew".into(), json!({}));
        }
    }
    if !panel.low_path.is_empty() {
        map.insert("low_path".into(), json!(panel.low_path));
        map.insert("mesh_path".into(), json!(panel.low_path));
    }
    if !panel.high_path.is_empty() {
        map.insert("high_path".into(), json!(panel.high_path));
    }
    if !panel.out_dir.is_empty() {
        map.insert("out_dir".into(), json!(panel.out_dir));
    }
    Value::Object(map)
}

/// Draw the Mesh maps tab.
pub fn mesh_map_panel(ui: &mut egui::Ui, world: &mut World) {
    let mut panel = world.remove_resource::<MeshMapPanel>().unwrap_or_default();
    if panel.polling {
        refresh(world, &mut panel);
    }
    ui.heading(tr!("ed-mesh-map-panel-title", "Mesh maps"));
    ui.label(tr!("ed-mesh-map-panel-low-mesh", "Low mesh (OBJ)"));
    ui.add(crate::controls::floor_text_line(ui, &mut panel.low_path));
    ui.label(tr!("ed-mesh-map-panel-high-mesh", "High mesh (OBJ)"));
    ui.add(crate::controls::floor_text_line(ui, &mut panel.high_path));
    ui.label(tr!("ed-mesh-map-panel-output-directory", "Output directory"));
    ui.add(crate::controls::floor_text_line(ui, &mut panel.out_dir));
    ui.horizontal(|ui| {
        ui.label(tr!("ed-mesh-map-panel-resolution", "Resolution"));
        ui.add(egui::DragValue::new(&mut panel.resolution).range(1..=4096));
        ui.label(tr!("ed-mesh-map-panel-padding", "Padding"));
        ui.add(egui::DragValue::new(&mut panel.padding).range(0..=512));
    });
    ui.horizontal(|ui| {
        ui.label(tr!("ed-mesh-map-panel-front", "Front"));
        ui.add(
            egui::DragValue::new(&mut panel.front)
                .speed(0.01)
                .range(0.0..=1.0e6),
        );
        ui.label(tr!("ed-mesh-map-panel-rear", "Rear"));
        ui.add(
            egui::DragValue::new(&mut panel.rear)
                .speed(0.01)
                .range(0.0..=1.0e6),
        );
        ui.label(tr!("ed-mesh-map-panel-max-ray", "Max ray"));
        ui.add(
            egui::DragValue::new(&mut panel.max_ray_distance)
                .speed(0.01)
                .range(0.0..=1.0e6),
        );
    });
    ui.horizontal(|ui| {
        ui.selectable_value(
            &mut panel.device,
            "cpu".to_string(),
            tr!("ed-mesh-map-panel-cpu", "CPU"),
        );
        ui.selectable_value(
            &mut panel.device,
            "gpu".to_string(),
            tr!("ed-mesh-map-panel-gpu", "GPU"),
        );
        ui.selectable_value(
            &mut panel.format,
            "unorm8".to_string(),
            tr!("ed-mesh-map-panel-format-8-bit", "8-bit"),
        );
        ui.selectable_value(
            &mut panel.format,
            "unorm16".to_string(),
            tr!("ed-mesh-map-panel-format-16-bit", "16-bit"),
        );
        ui.selectable_value(
            &mut panel.format,
            "float".to_string(),
            tr!("ed-mesh-map-panel-format-float", "Float"),
        );
    });
    ui.checkbox(
        &mut panel.match_by_name,
        tr!("ed-mesh-map-panel-match-by-name", "Match parts by name"),
    );
    ui.checkbox(
        &mut panel.averaged_rays,
        tr!("ed-mesh-map-panel-averaged-rays", "Averaged rays"),
    );
    ui.add_enabled_ui(panel.averaged_rays, |ui| {
        ui.checkbox(
            &mut panel.skew_correction,
            tr!("ed-mesh-map-panel-skew-correction", "Straighten skewed details"),
        );
    });
    for (name, label) in MAPS {
        let mut on = panel.maps.iter().any(|map| map == name);
        if ui.checkbox(&mut on, label.text()).changed() {
            if on {
                panel.maps.push((*name).to_string());
            } else {
                panel.maps.retain(|map| map != name);
            }
        }
    }
    ui.horizontal(|ui| {
        if ui.button(tr!("ed-mesh-map-panel-bake", "Bake")).clicked() {
            match regia_agent::mesh_map_bake::bake(world, &request_json(&panel)) {
                Ok(value) => {
                    panel.line = status_line(&value);
                    panel.polling = value.get("state").and_then(Value::as_str) == Some("running");
                }
                Err(error) => {
                    panel.line = error.message;
                    panel.polling = false;
                }
            }
        }
        if ui.button(tr!("ed-mesh-map-panel-cancel", "Cancel")).clicked() {
            match regia_agent::mesh_map_bake::cancel(world, &json!({})) {
                Ok(value) => panel.line = status_line(&value),
                Err(error) => panel.line = error.message,
            }
            panel.polling = false;
        }
    });
    if !panel.line.is_empty() {
        ui.label(&panel.line);
    }
    world.insert_resource(panel);
}

fn refresh(world: &mut World, panel: &mut MeshMapPanel) {
    match regia_agent::mesh_map_bake::status(world, &json!({})) {
        Ok(value) => {
            panel.line = status_line(&value);
            panel.polling = value.get("running") == Some(&json!(true));
        }
        Err(error) => {
            panel.line = error.message;
            panel.polling = false;
        }
    }
}

fn status_line(value: &Value) -> String {
    let state = value.get("state").and_then(Value::as_str).unwrap_or("idle");
    let done = value.get("done").and_then(Value::as_u64).unwrap_or(0);
    let total = value.get("total").and_then(Value::as_u64).unwrap_or(0);
    let missed = value.get("missed_texels").and_then(Value::as_u64).unwrap_or(0);
    let reason = value.get("reason").and_then(Value::as_str).unwrap_or("");
    if reason.is_empty() {
        format!("{state} {done}/{total} missed {missed}")
    } else {
        format!("{state} {done}/{total} {reason}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mesh_maps_panel_is_registered_and_builds_a_cpu_request() {
        use crate::editor_layout::BUILT_IN_PANELS;
        use crate::shell::Panel;
        assert!(BUILT_IN_PANELS.contains(&Panel::MeshMaps));
        assert_eq!(Panel::MeshMaps.id(), "mesh_maps");
        assert_eq!(Panel::MeshMaps.title(), "Mesh maps");
        assert_eq!(Panel::from_id("mesh_maps"), Some(Panel::MeshMaps));
        assert!(crate::about::panel_help(Panel::MeshMaps).is_ok());
        let panel = MeshMapPanel {
            resolution: 8,
            maps: vec!["normal".to_string()],
            device: "cpu".to_string(),
            padding: 0,
            low_path: "low.obj".to_string(),
            high_path: "high.obj".to_string(),
            ..MeshMapPanel::default()
        };
        let request = request_json(&panel);
        assert_eq!(request["device"], "cpu");
        assert_eq!(request["resolution"], 8);
        assert_eq!(request["maps"][0], "normal");
        assert_eq!(request["wait"], false);
        assert_eq!(request["padding"], 0);
        assert_eq!(request["low_path"], "low.obj");
        assert_eq!(request["high_path"], "high.obj");
        assert!(request.get("out_dir").is_none());
        assert!(request.get("match_by_name").is_none());
        assert!(request.get("skew").is_none());
        let matched = request_json(&MeshMapPanel {
            maps: vec!["height".to_string()],
            match_by_name: true,
            averaged_rays: true,
            ..panel
        });
        assert_eq!(matched["match_by_name"], true);
        assert_eq!(matched["ray_direction"], "averaged");
        assert_eq!(matched["skew"], json!({}));
    }
}
