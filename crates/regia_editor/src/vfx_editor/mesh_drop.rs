// SPDX-License-Identifier: MPL-2.0
//! Project-confined mesh assignment and preview geometry (P-176).
use super::{VfxChange, VfxEditorPanel, err};
use crate::data_panels::{PanelError, confined};
use regia_ecs::prelude::*;
use regia_vfx::mesh_shape::VfxMesh;
use std::collections::BTreeMap;
use std::path::Path;

pub(super) fn load(root: &Path, path: &str) -> Result<VfxMesh, PanelError> {
    let _span = tracing::info_span!("vfx_editor.load_mesh").entered();
    if crate::dnd::kind_of_path(path) != crate::dnd::ContentKind::Mesh {
        return Err(err("bad_value", "mesh assignment requires a .gltf or .glb asset"));
    }
    let full = confined(root, path, &[".gltf", ".glb"], "vfx_editor")?;
    let material = std::sync::Arc::new(regia_render::LabMaterial::default());
    let model = crate::mesh_source::load_gltf_model(&full, &material)
        .map_err(|e| err("bad_value", format!("mesh could not load: {e}")))?;
    let mut positions = Vec::new();
    let mut indices = Vec::new();
    for part in model.parts {
        let base =
            u32::try_from(positions.len()).map_err(|_| err("bad_value", "mesh has too many vertices"))?;
        positions.extend(part.mesh.vertices.iter().map(|v| v.position));
        for index in &part.mesh.indices {
            indices.push(
                base.checked_add(*index)
                    .ok_or_else(|| err("bad_value", "mesh index overflow"))?,
            );
        }
    }
    VfxMesh::from_triangles(&positions, &indices).map_err(|e| err("bad_value", e.to_string()))
}

pub(super) fn load_definition(
    root: &Path,
    def: &regia_vfx::format::VfxSystemDef,
) -> (BTreeMap<String, VfxMesh>, Option<String>) {
    let mut meshes = BTreeMap::new();
    let mut error = None;
    for emitter in &def.emitters {
        if let Some(path) = &emitter.render.mesh
            && !meshes.contains_key(path)
        {
            match load(root, path) {
                Ok(mesh) => {
                    meshes.insert(path.clone(), mesh);
                }
                Err(e) => {
                    error.get_or_insert(e.message);
                }
            }
        }
    }
    (meshes, error)
}

pub(super) fn controls(ui: &mut egui::Ui, panel: &VfxEditorPanel) -> Option<VfxChange> {
    let doc = panel.doc()?;
    let index = panel.ui.selected;
    let emitter = doc.state.def.emitters.get(index)?;
    let key = ui
        .id()
        .with(("vfx-mesh", doc.path.as_str(), emitter.name.as_str()));
    let (revision, mut path) = ui
        .data_mut(|d| d.get_temp::<(u64, String)>(key))
        .unwrap_or_else(|| (doc.revision, emitter.render.mesh.clone().unwrap_or_default()));
    if revision != doc.revision {
        path = emitter.render.mesh.clone().unwrap_or_default();
    }
    let mut assign = false;
    let mut clear = false;
    ui.horizontal(|ui| {
        ui.label(tr!("ed-vfx-editor-mesh-drop-label", "Mesh asset"));
        let response = ui.add(crate::controls::floor_singleline(ui, &mut path).hint_text(tr!(
            "ed-vfx-editor-mesh-drop-hint",
            "Drop a .gltf/.glb or type its project path"
        )));
        if let Some(payload) = response.dnd_release_payload::<crate::dnd::ContentDrag>() {
            path = payload.path.clone();
            assign = true;
        }
        assign |= ui
            .button(tr!("ed-vfx-editor-mesh-drop-assign", "Assign mesh"))
            .clicked();
        clear = ui
            .add_enabled(
                emitter.render.mesh.is_some(),
                egui::Button::new(tr!("ed-vfx-editor-mesh-drop-clear", "Clear mesh")),
            )
            .clicked();
    });
    ui.data_mut(|d| d.insert_temp(key, (doc.revision, path.clone())));
    if clear {
        Some(VfxChange::ClearMesh(index))
    } else {
        assign.then_some(VfxChange::AssignMesh(index, path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn panel() -> VfxEditorPanel {
        let def = super::super::template("test");
        VfxEditorPanel {
            doc: Some(super::super::VfxDoc {
                path: "test.vfx.ron".into(),
                opened_text: String::new(),
                opened_def: def.clone(),
                saved_text: String::new(),
                saved_def: def.clone(),
                state: super::super::DocState {
                    def,
                    disabled: Vec::new(),
                },
                revision: 1,
            }),
            ..Default::default()
        }
    }
    fn key(key: egui::Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }
    fn frame(ctx: &egui::Context, panel: &VfxEditorPanel, events: Vec<egui::Event>) -> Option<VfxChange> {
        let mut picked = None;
        let mut output = ctx.run_ui(
            egui::RawInput {
                events,
                ..Default::default()
            },
            |ui| {
                if let Some(change) = controls(ui, panel) {
                    picked = Some(change);
                }
            },
        );
        output.textures_delta.clear();
        picked
    }
    #[test]
    fn typed_path_and_keyboard_button_produce_the_mesh_assignment() {
        let panel = panel();
        let ctx = egui::Context::default();
        let _ = frame(&ctx, &panel, Vec::new());
        let _ = frame(&ctx, &panel, vec![key(egui::Key::Tab)]);
        let _ = frame(&ctx, &panel, vec![egui::Event::Text("shard.glb".into())]);
        let _ = frame(&ctx, &panel, vec![key(egui::Key::Tab)]);
        assert_eq!(
            frame(&ctx, &panel, vec![key(egui::Key::Enter)]),
            Some(VfxChange::AssignMesh(0, "shard.glb".into()))
        );
    }
    #[test]
    fn content_browser_payload_released_on_the_mesh_field_assigns_it() {
        let panel = panel();
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let _ = controls(ui, &panel);
        });
        output.textures_delta.clear();
        let tree = output
            .platform_output
            .accesskit_update
            .expect("accessibility tree");
        let bounds = tree
            .nodes
            .iter()
            .find_map(|(_, node)| {
                (node.role() == egui::accesskit::Role::TextInput)
                    .then(|| node.bounds())
                    .flatten()
            })
            .expect("mesh path field");
        let target = egui::pos2(
            ((bounds.x0 + bounds.x1) * 0.5) as f32,
            ((bounds.y0 + bounds.y1) * 0.5) as f32,
        );
        let source = target + egui::vec2(0.0, 100.0);
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let _ = frame(
            &ctx,
            &panel,
            vec![egui::Event::PointerMoved(source), button(source, true)],
        );
        egui::DragAndDrop::set_payload(
            &ctx,
            crate::dnd::ContentDrag {
                path: "assets/shard.glb".into(),
                kind: crate::dnd::ContentKind::Mesh,
            },
        );
        let _ = frame(&ctx, &panel, vec![egui::Event::PointerMoved(target)]);
        assert_eq!(
            frame(&ctx, &panel, vec![button(target, false)]),
            Some(VfxChange::AssignMesh(0, "assets/shard.glb".into()))
        );
    }
    #[test]
    fn an_external_edit_replaces_a_stale_mesh_draft_before_assignment() {
        let mut panel = panel();
        let ctx = egui::Context::default();
        let _ = frame(&ctx, &panel, Vec::new());
        let _ = frame(&ctx, &panel, vec![key(egui::Key::Tab)]);
        let _ = frame(&ctx, &panel, vec![egui::Event::Text("draft.glb".into())]);
        let doc = panel.doc.as_mut().expect("document");
        doc.state.def.emitters[0].render.mode = regia_vfx::format::RenderMode::Mesh;
        doc.state.def.emitters[0].render.mesh = Some("assigned.glb".into());
        doc.revision += 1;
        let _ = frame(&ctx, &panel, Vec::new());
        let _ = frame(&ctx, &panel, vec![key(egui::Key::Tab)]);
        assert_eq!(
            frame(&ctx, &panel, vec![key(egui::Key::Enter)]),
            Some(VfxChange::AssignMesh(0, "assigned.glb".into()))
        );
    }
}
