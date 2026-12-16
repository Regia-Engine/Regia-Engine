// SPDX-License-Identifier: MPL-2.0
//! Transition overview kept separate from ordered node-tree connections.

use regia_ecs::prelude::*;
use serde_json::json;

use super::CameraPanel;

pub(super) fn draw(ui: &mut egui::Ui, panel: &mut CameraPanel, world: &mut World, name: &str) {
    egui::CollapsingHeader::new(tr!("ed-camera-panel-transitions", "Transitions"))
        .id_salt("camera-canvas-transition-overview")
        .show(ui, |ui| {
            let Some((graph, mut selected)) = super::canvas::overview(world, name) else {
                return;
            };
            ui.weak(&graph.director);
            let mut indices = std::collections::BTreeMap::new();
            let rows: Vec<_> = graph
                .edges
                .iter()
                .map(|edge| {
                    let index = indices.entry(edge.owner.clone()).or_insert(0usize);
                    let row = (edge, (edge.owner.clone(), *index));
                    *index += 1;
                    row
                })
                .collect();
            let row_height = ui.spacing().interact_size.y;
            egui::ScrollArea::vertical()
                .id_salt("camera-transition-arcs")
                .max_height(row_height * 6.0)
                .show_rows(ui, row_height, rows.len(), |ui, range| {
                    for index in range {
                        let (edge, key) = &rows[index];
                        ui.push_id(index, |ui| {
                            ui.horizontal(|ui| {
                                let tokens = crate::theme::ui_tokens(ui.ctx());
                                let (response, painter) = ui.allocate_painter(
                                    egui::vec2(ui.spacing().interact_size.x, row_height),
                                    egui::Sense::hover(),
                                );
                                let a = response.rect.left_center();
                                let b = response.rect.right_center();
                                painter.arrow(
                                    a,
                                    b - a,
                                    egui::Stroke::new(crate::theme::FOCUS_RING_WIDTH, tokens.signal),
                                );
                                let label = tr!(
                                    "ed-camera-panel-canvas-transition-row",
                                    "{ $from } to { $to }, { $blend }",
                                    from = edge.from.as_str(),
                                    to = edge.to.as_str(),
                                    blend = edge.blend
                                );
                                if ui
                                    .selectable_label(selected.as_ref() == Some(key), label)
                                    .on_hover_text(edge.conditions.join("; "))
                                    .clicked()
                                {
                                    selected = Some(key.clone());
                                    super::canvas::select_transition(world, name, key.clone());
                                }
                            });
                        });
                    }
                });
            if let Some(selected) = &selected {
                let page = world
                    .get_resource::<regia_framework::camera::driver::CameraAssets>()
                    .and_then(|assets| assets.working(name))
                    .map(|asset| json!({"transitions":super::transition_rows(asset)}));
                if let Some(page) = page {
                    super::transitions_editor_filtered(ui, panel, world, name, &page, Some(selected));
                }
            }
        });
}
