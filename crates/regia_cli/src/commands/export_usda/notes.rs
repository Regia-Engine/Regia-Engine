// SPDX-License-Identifier: MPL-2.0
//! What the stage does not hold: one line for each thing the export cannot express.

use std::collections::HashSet;

use serde_json::Value;

use super::text::{push_indent, push_line, push_quoted};

/// The lines, in the order they were found, each once.
#[derive(Debug, Default)]
pub(super) struct Notes {
    lines: Vec<String>,
    seen: HashSet<String>,
}

impl Notes {
    pub(super) fn add(&mut self, subject: &str, reason: &str) {
        let line = format!("{subject}: {reason}");
        if self.seen.insert(line.clone()) {
            self.lines.push(line);
        }
    }

    /// The layer metadata that carries the lines inside the stage. Nothing when there are none.
    pub(super) fn write(&self, out: &mut String) {
        if self.lines.is_empty() {
            return;
        }
        push_line(out, 1, "customLayerData = {");
        push_line(out, 2, "string[] notCopied = [");
        for line in &self.lines {
            push_indent(out, 3);
            push_quoted(out, line);
            out.push_str(",\n");
        }
        push_line(out, 2, "]");
        push_line(out, 1, "}");
    }

    pub(super) fn into_lines(self) -> Vec<String> {
        self.lines
    }
}

/// `mesh "Door"`, or `mesh 3` when it has no name.
pub(super) fn label(kind: &str, name: Option<&str>, index: usize) -> String {
    match name.filter(|name| !name.is_empty()) {
        Some(name) => format!("{kind} {name:?}"),
        None => format!("{kind} {index}"),
    }
}

/// The glTF extensions the writers read, with the array they sit in.
const WRITTEN_EXTENSIONS: [(&str, &str); 3] = [
    ("nodes", "KHR_lights_punctual"),
    ("materials", "KHR_materials_ior"),
    ("materials", "KHR_materials_emissive_strength"),
];

/// Names every extension and counts the `extras` in the glTF JSON that no writer reads.
///
/// The `gltf` crate drops the extensions it does not know, so this reads the JSON itself.
pub(super) fn scan(json: &Value, notes: &mut Notes) {
    let mut extras = 0;
    for (kind, array) in [
        ("scene", "scenes"),
        ("node", "nodes"),
        ("mesh", "meshes"),
        ("material", "materials"),
        ("texture", "textures"),
        ("image", "images"),
        ("sampler", "samplers"),
        ("skin", "skins"),
        ("animation", "animations"),
        ("camera", "cameras"),
    ] {
        for (index, item) in items(&json[array]).iter().enumerate() {
            let subject = label(kind, item["name"].as_str(), index);
            scan_item(item, array, &subject, notes, &mut extras);
        }
    }
    let root = json["extensions"].as_object().into_iter().flatten();
    for (name, value) in root {
        if name == "KHR_lights_punctual" {
            for (index, light) in items(&value["lights"]).iter().enumerate() {
                let subject = label("light", light["name"].as_str(), index);
                scan_item(light, "lights", &subject, notes, &mut extras);
            }
        } else {
            notes.add("file", &format!("extension {name} is not written"));
        }
    }
    if extras > 0 {
        notes.add("file", &format!("`extras` on {extras} objects are not written"));
    }
}

fn items(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn scan_item(item: &Value, array: &str, subject: &str, notes: &mut Notes, extras: &mut usize) {
    match item {
        Value::Array(list) => {
            for value in list {
                scan_item(value, array, subject, notes, extras);
            }
        }
        Value::Object(fields) => {
            for (key, value) in fields {
                match (key.as_str(), value) {
                    ("extensions", Value::Object(extensions)) => {
                        for name in extensions.keys() {
                            if !WRITTEN_EXTENSIONS.contains(&(array, name.as_str())) {
                                notes.add(subject, &format!("extension {name} is not written"));
                            }
                        }
                    }
                    ("extras", value) => {
                        // Blend shape names are the one part of `extras` the stage holds.
                        let only_names = array == "meshes"
                            && value
                                .as_object()
                                .is_some_and(|fields| fields.keys().all(|key| key == "targetNames"));
                        if !value.is_null() && !only_names {
                            *extras += 1;
                        }
                    }
                    ("primitives", Value::Array(primitives)) if array == "meshes" => {
                        for (index, primitive) in primitives.iter().enumerate() {
                            let subject = format!("{subject} primitive {index}");
                            scan_item(primitive, array, &subject, notes, extras);
                        }
                    }
                    (_, value) => scan_item(value, array, subject, notes, extras),
                }
            }
        }
        _ => {}
    }
}
