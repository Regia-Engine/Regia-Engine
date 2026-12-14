// SPDX-License-Identifier: MPL-2.0
//! The property documentation of the inspector field whose row is drawing, kept so that field's
//! widgets can set it as their AccessKit description (ADR-13934).
//!
//! A nested row replaces the stored text for its own widgets and puts the parent's text back
//! afterwards, so a child does not inherit a parent's documentation.

/// Documentation of the field row that is drawing.
#[derive(Clone, Debug)]
struct FieldDoc(String);

fn slot() -> egui::Id {
    egui::Id::new("regia_inspector_field_doc")
}

/// Stores `doc` for the row that is about to draw and returns the previous row's documentation.
/// Blank text clears the slot.
pub(super) fn push(ui: &egui::Ui, doc: Option<&str>) -> Option<String> {
    let id = slot();
    ui.data_mut(|data| {
        let previous = data.get_temp::<FieldDoc>(id).map(|doc| doc.0);
        match doc.map(str::trim).filter(|text| !text.is_empty()) {
            Some(text) => {
                data.insert_temp(id, FieldDoc(text.to_owned()));
            }
            None => {
                data.remove::<FieldDoc>(id);
            }
        }
        previous
    })
}

/// Restores the documentation [`push`] replaced.
pub(super) fn pop(ui: &egui::Ui, previous: Option<String>) {
    let id = slot();
    ui.data_mut(|data| match previous {
        Some(text) => {
            data.insert_temp(id, FieldDoc(text));
        }
        None => data.remove::<FieldDoc>(id),
    });
}

/// Sets `response`'s AccessKit description to the documentation of the row that is drawing.
/// Does nothing while AccessKit is off or the row has no documentation. The data lock is
/// released before the node builder runs, because that builder locks the context again.
pub(super) fn attach(ui: &egui::Ui, response: &egui::Response) {
    let text = ui.data(|data| data.get_temp::<FieldDoc>(slot()).map(|doc| doc.0));
    let Some(text) = text.filter(|text| !text.is_empty()) else {
        return;
    };
    ui.ctx().accesskit_node_builder(response.id, |node| {
        node.set_description(text);
    });
}
