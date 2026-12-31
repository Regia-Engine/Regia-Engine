// SPDX-License-Identifier: MPL-2.0
//! View ▸ Color Vision (spec addendum § 21, ADR-7838): a color-vision filter for the editor
//! chrome and the viewport at once, so a designer checks panels and the scene with the same eyes.
//!
//! The filter is `regia_render::color_vision::ColorVisionFilter` (the published simulation
//! matrices of Machado, Oliveira and Fernandes 2009 and the Fidaner, Lin and Ozguven compensation,
//! ADR-2646). The chrome goes through it per vertex: after egui tessellates a frame,
//! [`filter_paint_jobs`] maps every vertex color of the meshes that sample egui's font atlas (text,
//! fills, strokes, icons) through `ColorVisionFilter::apply_display`, with the alpha kept. Meshes
//! that sample a user texture (the viewport image, thumbnails, previews) keep their pixels: the
//! viewport gets the same filter as a LUT on its views ([`apply_viewport_color_vision`], the
//! runtime's `render.color_vision` path), and pictures are content, not chrome.
//!
//! [`EditorColorVision`] is the editor's state; [`set_color_vision`] changes the chrome and the
//! viewport together (the View menu and `editor.color_vision` both call it). Off by default, and
//! off is the identity: nothing is touched.

use std::collections::HashMap;

use egui::Color32;
use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use regia_render::color_vision::{ColorVision, ColorVisionDeficiency, ColorVisionFilter, ColorVisionMode};
use serde_json::{Value, json};

/// The editor's color-vision filter (chrome and viewport). Off by default.
#[derive(Resource, Debug, Clone, Copy, Default, PartialEq)]
pub struct EditorColorVision {
    /// The filter the chrome and the viewport use.
    pub filter: ColorVisionFilter,
}

/// One View ▸ Color Vision entry: its menu label and filter.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ColorVisionChoice {
    /// The submenu label (US English).
    pub label: &'static str,
    /// The filter it selects.
    pub mode: ColorVisionMode,
    /// The deficiency it models.
    pub deficiency: ColorVisionDeficiency,
}

/// The View ▸ Color Vision entries, in menu order.
pub const CHOICES: [ColorVisionChoice; 7] = [
    ColorVisionChoice {
        label: "Off",
        mode: ColorVisionMode::Off,
        deficiency: ColorVisionDeficiency::Deuteranopia,
    },
    ColorVisionChoice {
        label: "Simulate protanopia",
        mode: ColorVisionMode::Simulate,
        deficiency: ColorVisionDeficiency::Protanopia,
    },
    ColorVisionChoice {
        label: "Simulate deuteranopia",
        mode: ColorVisionMode::Simulate,
        deficiency: ColorVisionDeficiency::Deuteranopia,
    },
    ColorVisionChoice {
        label: "Simulate tritanopia",
        mode: ColorVisionMode::Simulate,
        deficiency: ColorVisionDeficiency::Tritanopia,
    },
    ColorVisionChoice {
        label: "Compensate for protanopia",
        mode: ColorVisionMode::Compensate,
        deficiency: ColorVisionDeficiency::Protanopia,
    },
    ColorVisionChoice {
        label: "Compensate for deuteranopia",
        mode: ColorVisionMode::Compensate,
        deficiency: ColorVisionDeficiency::Deuteranopia,
    },
    ColorVisionChoice {
        label: "Compensate for tritanopia",
        mode: ColorVisionMode::Compensate,
        deficiency: ColorVisionDeficiency::Tritanopia,
    },
];

impl ColorVisionChoice {
    /// The submenu label in the editor's language (`ed-color-vision-<label>`, spec 126 § 5.2).
    /// The agent's `choices` list keeps the English `label` (spec 126 § 3.2).
    #[must_use]
    pub fn label_text(&self) -> String {
        crate::l10n::table_text(&crate::l10n::table_key("ed-color-vision", self.label), self.label)
    }

    /// The agent parameters of this entry (`editor.color_vision`).
    #[must_use]
    pub fn params(&self) -> Value {
        if self.mode == ColorVisionMode::Off {
            json!({ "mode": "off" })
        } else {
            json!({ "mode": self.mode.as_str(), "deficiency": self.deficiency.as_str() })
        }
    }

    /// Whether `filter` is this entry (any off filter is Off).
    #[must_use]
    pub fn is(&self, filter: &ColorVisionFilter) -> bool {
        if filter.is_off() {
            return self.mode == ColorVisionMode::Off;
        }
        filter.mode == self.mode && filter.deficiency == self.deficiency
    }
}

/// The editor's current filter (off when unset).
#[must_use]
pub fn current(world: &World) -> ColorVisionFilter {
    world
        .get_resource::<EditorColorVision>()
        .map(|v| v.filter)
        .unwrap_or_default()
}

/// The preference that saves the choice (KI-AU-013): one of [`PREF_CHOICES`].
pub const PREF_KEY: &str = "appearance.color_vision";

/// The values of [`PREF_KEY`], in the order of [`CHOICES`]: `off`, `protanopia`, `deuteranopia`,
/// `tritanopia` (simulate), then `compensate-protanopia`, `compensate-deuteranopia`,
/// `compensate-tritanopia`. The severity is not saved (a saved choice is full strength).
pub const PREF_CHOICES: &[&str] = &[
    "off",
    "protanopia",
    "deuteranopia",
    "tritanopia",
    "compensate-protanopia",
    "compensate-deuteranopia",
    "compensate-tritanopia",
];

/// The [`PREF_KEY`] value of `filter` (every off filter is `off`; the severity is dropped).
#[must_use]
pub fn pref_value(filter: &ColorVisionFilter) -> &'static str {
    if filter.is_off() {
        return "off";
    }
    CHOICES
        .iter()
        .zip(PREF_CHOICES)
        .find(|(choice, _)| choice.mode == filter.mode && choice.deficiency == filter.deficiency)
        .map_or("off", |(_, name)| name)
}

/// The full-strength filter a [`PREF_KEY`] value names (`None` for an unknown name).
#[must_use]
pub fn filter_of_pref(name: &str) -> Option<ColorVisionFilter> {
    let choice = CHOICES.iter().zip(PREF_CHOICES).find(|(_, n)| **n == name)?.0;
    Some(ColorVisionFilter {
        mode: choice.mode,
        deficiency: choice.deficiency,
        severity: 1.0,
    })
}

/// Puts `filter` on the chrome and the viewport without touching the preference.
fn put_filter(world: &mut World, filter: ColorVisionFilter) {
    world.insert_resource(EditorColorVision { filter });
    world.get_resource_or_insert_with(ColorVision::default).filter = filter;
}

/// Sets the editor's filter for the chrome and the viewport (the viewport's `ColorVision` resource,
/// as `render.color_vision` sets it) and saves the choice in the preference [`PREF_KEY`] (the
/// preferences file is written with the other preferences).
pub fn set_color_vision(world: &mut World, filter: ColorVisionFilter) {
    put_filter(world, filter);
    if let Some(mut prefs) = world.get_resource_mut::<crate::editor_prefs::EditorPreferences>() {
        // `pref_value` only names choices the preference accepts.
        let _ = prefs.set(
            PREF_KEY,
            &crate::editor_prefs::PrefValue::Text(pref_value(&filter).to_owned()),
        );
    }
}

/// Applies a loaded or changed [`PREF_KEY`] value (the preferences applier calls this). A value
/// that already matches the current filter's mode and deficiency keeps it, so an agent's partial
/// severity survives the preference write it caused.
pub fn apply_pref(world: &mut World, name: &str) {
    let Some(filter) = filter_of_pref(name) else {
        return;
    };
    let now = current(world);
    if pref_value(&now) == name {
        return;
    }
    put_filter(world, filter);
}

/// Puts the viewport's color-vision filter into every view of a frame the editor is about to render
/// (`crate::render` builds its views after extraction, so the runtime's `apply_color_vision`
/// system never sees them). Does nothing while the filter is off or unset.
pub fn apply_viewport_color_vision(world: &mut World, extracted: &mut regia_render::ExtractedFrame) {
    let Some(mut vision) = world.get_resource_mut::<ColorVision>() else {
        return;
    };
    if vision.filter.is_off() {
        return;
    }
    for view in &mut extracted.views {
        view.post.lut = vision.view_lut(view.post.lut.as_ref());
    }
}

/// One vertex color through the filter: unpremultiplied, display-encoded sRGB in, the same out,
/// alpha kept.
#[must_use]
pub fn filter_color(filter: &ColorVisionFilter, color: Color32) -> Color32 {
    if filter.is_off() || color.a() == 0 {
        return color;
    }
    let [r, g, b, a] = color.to_srgba_unmultiplied();
    let out = filter.apply_display([f32::from(r) / 255.0, f32::from(g) / 255.0, f32::from(b) / 255.0]);
    let byte = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    Color32::from_rgba_unmultiplied(byte(out[0]), byte(out[1]), byte(out[2]), a)
}

/// Filters the chrome of a tessellated frame in place: every vertex color of the meshes that sample
/// egui's own atlas (`TextureId::default()`). User textures (the viewport, thumbnails) and paint
/// callbacks are left alone. Returns how many vertices changed color.
pub fn filter_primitives(filter: &ColorVisionFilter, jobs: &mut [egui::ClippedPrimitive]) -> usize {
    if filter.is_off() {
        return 0;
    }
    let _span = tracing::trace_span!(target: "regia_editor", "chrome_color_vision").entered();
    // A frame has thousands of vertices but few distinct colors.
    let mut cache: HashMap<Color32, Color32> = HashMap::new();
    let mut changed = 0;
    for job in jobs {
        let egui::epaint::Primitive::Mesh(mesh) = &mut job.primitive else {
            continue;
        };
        if mesh.texture_id != egui::TextureId::default() {
            continue;
        }
        for vertex in &mut mesh.vertices {
            let out = *cache
                .entry(vertex.color)
                .or_insert_with(|| filter_color(filter, vertex.color));
            if out != vertex.color {
                vertex.color = out;
                changed += 1;
            }
        }
    }
    changed
}

/// [`filter_primitives`] with the world's [`EditorColorVision`] (the editor binary calls it
/// between tessellation and the egui render pass).
pub fn filter_paint_jobs(world: &World, jobs: &mut [egui::ClippedPrimitive]) -> usize {
    filter_primitives(&current(world), jobs)
}

/// Bytes of unfiltered images [`ChromeTextures`] keeps by default (RGBA, four per pixel).
pub const ORIGINALS_BUDGET_BYTES: usize = 64 * 1024 * 1024;

/// Pixels [`ChromeTextures`] re-filters per call when the filter changes (the rest follow on the
/// next frames, so a change never stalls one frame on a large content browser).
pub const REFILTER_PIXELS_PER_CALL: usize = 1 << 18;

/// One chrome image: the pixels as uploaded and the sampling options.
#[derive(Debug, Clone)]
struct StoredImage {
    image: egui::ColorImage,
    options: egui::TextureOptions,
}

/// `image` through `filter`, alpha kept (identity while the filter is off).
#[must_use]
pub fn filter_image(filter: &ColorVisionFilter, image: &egui::ColorImage) -> egui::ColorImage {
    if filter.is_off() {
        return image.clone();
    }
    let mut cache: HashMap<Color32, Color32> = HashMap::new();
    let pixels = image
        .pixels
        .iter()
        .map(|&p| *cache.entry(p).or_insert_with(|| filter_color(filter, p)))
        .collect();
    egui::ColorImage {
        size: image.size,
        source_size: image.source_size,
        pixels,
    }
}

/// The filter for the chrome's CPU images (icons, thumbnails, previews that egui uploads through its
/// texture manager), which the per-vertex filter cannot reach: a texel is mapped by a matrix, not a
/// per-channel tint. The editor binary passes each frame's texture deltas through
/// [`ChromeTextures::process`] before it uploads them. Each image is stored unfiltered while the
/// total stays within [`Self::budget_bytes`], so a change of filter re-uploads it filtered; an
/// image over the budget is filtered when it arrives but is not re-filtered later (it shows the
/// filter it was uploaded under; [`Self::untracked`] counts them). egui's own font atlas
/// (`TextureId::default()`) and native textures (the viewport, panes) are not touched.
#[derive(Resource, Debug)]
pub struct ChromeTextures {
    originals: HashMap<egui::TextureId, StoredImage>,
    untracked: std::collections::HashSet<egui::TextureId>,
    bytes: usize,
    /// The filter the uploaded copies reflect (the ones not in `stale`).
    applied: ColorVisionFilter,
    /// Stored textures whose uploaded copy shows an older filter.
    stale: Vec<egui::TextureId>,
    /// Most bytes of unfiltered images kept.
    pub budget_bytes: usize,
    /// Most pixels re-filtered per [`Self::process`] call.
    pub refilter_pixels: usize,
}

impl Default for ChromeTextures {
    fn default() -> Self {
        Self {
            originals: HashMap::new(),
            untracked: std::collections::HashSet::new(),
            bytes: 0,
            applied: ColorVisionFilter::default(),
            stale: Vec::new(),
            budget_bytes: ORIGINALS_BUDGET_BYTES,
            refilter_pixels: REFILTER_PIXELS_PER_CALL,
        }
    }
}

impl ChromeTextures {
    /// How many images are kept unfiltered.
    #[must_use]
    pub fn tracked(&self) -> usize {
        self.originals.len()
    }

    /// How many images were over the budget (filtered once, never re-filtered).
    #[must_use]
    pub fn untracked(&self) -> usize {
        self.untracked.len()
    }

    /// How many stored images still show an older filter (they follow on the next calls).
    #[must_use]
    pub fn pending(&self) -> usize {
        self.stale.len()
    }

    fn drop_original(&mut self, id: egui::TextureId) {
        if let Some(old) = self.originals.remove(&id) {
            self.bytes = self.bytes.saturating_sub(old.image.pixels.len() * 4);
        }
        self.stale.retain(|s| *s != id);
        self.untracked.remove(&id);
    }

    /// The deltas to upload for one frame's `delta` under `filter`: this frame's images (filtered, a
    /// whole filtered image where the frame patched a stored one) and, after a change of filter, up
    /// to [`Self::refilter_pixels`] more pixels of stored images re-filtered. Frees drop the stored
    /// copies. Call it every frame the editor uploads textures, even with an empty delta, so a
    /// change of filter reaches the stored images.
    pub fn process(
        &mut self,
        filter: &ColorVisionFilter,
        delta: &egui::TexturesDelta,
    ) -> Vec<(egui::TextureId, egui::epaint::ImageDelta)> {
        let _span = tracing::trace_span!(target: "regia_editor", "chrome_textures").entered();
        for id in &delta.free {
            self.drop_original(*id);
        }
        if *filter != self.applied && !(filter.is_off() && self.applied.is_off()) {
            self.applied = *filter;
            self.stale = self.originals.keys().copied().collect();
            self.stale.sort();
        }
        let mut out = Vec::new();
        for (&id, deltas) in &delta.set {
            if id == egui::TextureId::default() {
                out.extend(deltas.iter().map(|d| (id, d.clone())));
                continue;
            }
            self.stale.retain(|s| *s != id);
            let mut whole = false;
            for d in deltas {
                let egui::epaint::ImageData::Color(image) = &d.image;
                match d.pos {
                    None => {
                        self.drop_original(id);
                        let need = image.pixels.len() * 4;
                        if self.bytes + need <= self.budget_bytes {
                            self.bytes += need;
                            self.originals.insert(
                                id,
                                StoredImage {
                                    image: (**image).clone(),
                                    options: d.options,
                                },
                            );
                        } else {
                            self.untracked.insert(id);
                        }
                    }
                    Some([x, y]) => {
                        if let Some(stored) = self.originals.get_mut(&id) {
                            blit(&mut stored.image, image, [x, y]);
                        }
                    }
                }
                whole = self.originals.contains_key(&id);
                if !whole {
                    // Over the budget (or a patch of an image not kept): filter what arrived.
                    let filtered = filter_image(filter, image);
                    out.push((
                        id,
                        egui::epaint::ImageDelta {
                            image: egui::epaint::ImageData::Color(std::sync::Arc::new(filtered)),
                            options: d.options,
                            pos: d.pos,
                        },
                    ));
                }
            }
            if whole && let Some(stored) = self.originals.get(&id) {
                out.push((id, full_delta(filter, stored)));
            }
        }
        // A texture made and freed in one frame is in both lists: the free comes last.
        for id in &delta.free {
            self.drop_original(*id);
        }
        let mut pixels = 0;
        while let Some(&id) = self.stale.first() {
            let Some(stored) = self.originals.get(&id) else {
                self.stale.remove(0);
                continue;
            };
            if pixels > 0 && pixels + stored.image.pixels.len() > self.refilter_pixels {
                break;
            }
            pixels += stored.image.pixels.len();
            out.push((id, full_delta(filter, stored)));
            self.stale.remove(0);
        }
        out
    }
}

fn full_delta(filter: &ColorVisionFilter, stored: &StoredImage) -> egui::epaint::ImageDelta {
    egui::epaint::ImageDelta::full(filter_image(filter, &stored.image), stored.options)
}

/// Copies `patch` into `image` at `pos` (clipped to the image).
fn blit(image: &mut egui::ColorImage, patch: &egui::ColorImage, pos: [usize; 2]) {
    let [w, h] = image.size;
    for row in 0..patch.size[1] {
        let y = pos[1] + row;
        if y >= h {
            break;
        }
        for col in 0..patch.size[0] {
            let x = pos[0] + col;
            if x >= w {
                break;
            }
            image.pixels[y * w + x] = patch.pixels[row * patch.size[0] + col];
        }
    }
}

/// Draws the View ▸ Color Vision submenu: one selectable entry per [`CHOICES`] row, the active one
/// selected. Keyboard: the menu is reached with the menu bar's keys and each entry is a focusable
/// button.
pub fn view_menu(ui: &mut egui::Ui, world: &mut World) {
    let active = current(world);
    let mut picked = None;
    crate::agent_parity::menu(ui, "Color Vision", |ui| {
        for choice in &CHOICES {
            if crate::agent_parity::action_selectable(
                ui,
                &crate::agent_parity::VIEW_COLOR_VISION,
                &choice.label_text(),
                choice.is(&active),
            )
            .clicked()
            {
                picked = Some(*choice);
                ui.close();
            }
        }
    });
    if let Some(choice) = picked {
        let filter = ColorVisionFilter {
            mode: choice.mode,
            deficiency: choice.deficiency,
            severity: 1.0,
        };
        set_color_vision(world, filter);
    }
}

fn bad(code: &str, message: impl Into<String>, hint: &str) -> RpcError {
    RpcError::new(INVALID_PARAMS, code, message, hint)
}

fn snapshot(world: &World) -> Value {
    let filter = current(world);
    let viewport = world.get_resource::<ColorVision>().map(|v| v.filter);
    json!({
        "mode": filter.mode.as_str(),
        "deficiency": filter.deficiency.as_str(),
        "severity": filter.severity(),
        "active": !filter.is_off(),
        "chrome": !filter.is_off(),
        "viewport": viewport.is_some_and(|v| !v.is_off()),
        "choices": CHOICES.iter().map(|c| c.label).collect::<Vec<_>>(),
    })
}

/// `editor.color_vision { mode?, deficiency?, severity? }`: with no parameters it only reports.
fn editor_color_vision(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let object = match params {
        Value::Null => serde_json::Map::new(),
        Value::Object(object) => object.clone(),
        _ => {
            return Err(bad(
                "color_vision_bad_params",
                "expected an object",
                "pass { mode?, deficiency?, severity? }",
            ));
        }
    };
    if let Some(key) = object
        .keys()
        .find(|k| !matches!(k.as_str(), "mode" | "deficiency" | "severity"))
    {
        return Err(bad(
            "color_vision_bad_params",
            format!("unknown parameter `{key}`"),
            "pass { mode?, deficiency?, severity? }",
        ));
    }
    let text = |key: &str| -> Result<Option<String>, RpcError> {
        match object.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.clone())),
            Some(_) => Err(bad(
                "color_vision_bad_params",
                format!("`{key}` must be a string"),
                "pass { mode?, deficiency?, severity? }",
            )),
        }
    };
    let mode = text("mode")?
        .map(|m| {
            ColorVisionMode::parse(&m).ok_or_else(|| {
                bad(
                    "color_vision_bad_mode",
                    format!("unknown mode `{m}`"),
                    "\"off\", \"simulate\" or \"compensate\"",
                )
            })
        })
        .transpose()?;
    let deficiency = text("deficiency")?
        .map(|d| {
            ColorVisionDeficiency::parse(&d).ok_or_else(|| {
                bad(
                    "color_vision_bad_deficiency",
                    format!("unknown deficiency `{d}`"),
                    "\"protanopia\", \"deuteranopia\" or \"tritanopia\"",
                )
            })
        })
        .transpose()?;
    let severity = match object.get("severity") {
        None | Some(Value::Null) => None,
        Some(value) => match value.as_f64() {
            Some(s) if s.is_finite() && (0.0..=1.0).contains(&s) => Some(s as f32),
            _ => {
                return Err(bad(
                    "color_vision_bad_severity",
                    "`severity` must be a number from 0 to 1",
                    "1 is full dichromacy; 0.5 approximates a milder anomaly",
                ));
            }
        },
    };
    if mode.is_some() || deficiency.is_some() || severity.is_some() {
        let now = current(world);
        set_color_vision(
            world,
            ColorVisionFilter {
                mode: mode.unwrap_or(now.mode),
                deficiency: deficiency.unwrap_or(now.deficiency),
                severity: severity.unwrap_or(now.severity),
            },
        );
    }
    Ok(snapshot(world))
}

type Handler = fn(&mut World, &Value) -> Result<Value, RpcError>;

/// `editor.color_vision` (`book/agents/theme.md`).
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.color_vision",
            tool: "color_vision",
            description: "Read or change the editor's color-vision filter (View ▸ Color Vision): simulate or \
                compensate protanopia, deuteranopia or tritanopia on the editor chrome (every panel color) and \
                the viewport at once, with the published matrices render.color_vision uses. No parameters only \
                reports. Errors: color_vision_bad_params, color_vision_bad_mode, color_vision_bad_deficiency, \
                color_vision_bad_severity.",
            params: &[
                ParamSchema {
                    name: "mode",
                    kind: "string",
                    required: false,
                    description: "\"off\" | \"simulate\" | \"compensate\".",
                },
                ParamSchema {
                    name: "deficiency",
                    kind: "string",
                    required: false,
                    description: "\"protanopia\" | \"deuteranopia\" | \"tritanopia\".",
                },
                ParamSchema {
                    name: "severity",
                    kind: "number",
                    required: false,
                    description: "0 to 1 (default 1, full dichromacy).",
                },
            ],
            result: "{ mode, deficiency, severity, active, chrome, viewport, choices: [label] }",
            mutating: true,
            permission: Permission::EditScene,
        },
        editor_color_vision as Handler,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mesh_job(texture: egui::TextureId, colors: &[Color32]) -> egui::ClippedPrimitive {
        let mut mesh = egui::epaint::Mesh::with_texture(texture);
        for &color in colors {
            mesh.vertices.push(egui::epaint::Vertex {
                pos: egui::Pos2::ZERO,
                uv: egui::Pos2::ZERO,
                color,
            });
        }
        egui::ClippedPrimitive {
            clip_rect: egui::Rect::EVERYTHING,
            primitive: egui::epaint::Primitive::Mesh(mesh),
        }
    }

    fn colors(job: &egui::ClippedPrimitive) -> Vec<Color32> {
        match &job.primitive {
            egui::epaint::Primitive::Mesh(mesh) => mesh.vertices.iter().map(|v| v.color).collect(),
            egui::epaint::Primitive::Callback(_) => Vec::new(),
        }
    }

    #[test]
    fn off_leaves_every_vertex_alone() {
        let red = Color32::from_rgb(220, 30, 30);
        let mut jobs = vec![mesh_job(egui::TextureId::default(), &[red])];
        assert_eq!(filter_primitives(&ColorVisionFilter::default(), &mut jobs), 0);
        assert_eq!(colors(&jobs[0]), [red]);
    }

    /// The chrome goes through the same filter as the renderer's LUT: one vertex color equals
    /// `apply_display` of it, red and green collapse toward one hue under deuteranopia, gray stays
    /// gray, alpha is kept, and a user texture (the viewport image) is not touched.
    #[test]
    fn simulation_moves_chrome_colors_through_the_published_matrices() {
        let filter = ColorVisionFilter::new(ColorVisionMode::Simulate, ColorVisionDeficiency::Deuteranopia);
        let red = Color32::from_rgb(220, 40, 40);
        let green = Color32::from_rgb(40, 200, 60);
        let gray = Color32::from_gray(128);
        let faded = Color32::from_rgba_unmultiplied(220, 40, 40, 128);
        let mut jobs = vec![
            mesh_job(egui::TextureId::default(), &[red, green, gray, faded]),
            mesh_job(egui::TextureId::User(7), &[red]),
        ];
        let changed = filter_primitives(&filter, &mut jobs);
        assert!(changed >= 3, "{changed}");
        let out = colors(&jobs[0]);
        let want = filter.apply_display([220.0 / 255.0, 40.0 / 255.0, 40.0 / 255.0]);
        for (got, want) in [out[0].r(), out[0].g(), out[0].b()].into_iter().zip(want) {
            assert!(
                (f32::from(got) - want * 255.0).abs() <= 1.0,
                "{out:?} vs {want:?}"
            );
        }
        // Red and green are much closer after the simulation (the confusion it shows).
        let dist = |a: Color32, b: Color32| {
            let d = |x: u8, y: u8| (f32::from(x) - f32::from(y)).powi(2);
            (d(a.r(), b.r()) + d(a.g(), b.g()) + d(a.b(), b.b())).sqrt()
        };
        assert!(dist(out[0], out[1]) < dist(red, green) * 0.7);
        assert!(out[2].r().abs_diff(128) <= 1 && out[2].g().abs_diff(128) <= 1);
        assert_eq!(out[3].a(), 128, "alpha kept");
        assert_eq!(colors(&jobs[1]), [red], "user textures keep their pixels");
    }

    fn image(size: [usize; 2], color: Color32) -> egui::ColorImage {
        egui::ColorImage::new(size, vec![color; size[0] * size[1]])
    }

    fn delta_of(id: u64, image: egui::ColorImage, pos: Option<[usize; 2]>) -> egui::TexturesDelta {
        let mut delta = egui::TexturesDelta::default();
        let image = egui::epaint::ImageData::Color(std::sync::Arc::new(image));
        let d = match pos {
            None => egui::epaint::ImageDelta::full(image, egui::TextureOptions::LINEAR),
            Some(pos) => egui::epaint::ImageDelta::partial(pos, image, egui::TextureOptions::LINEAR),
        };
        delta.set.entry(egui::TextureId::Managed(id)).or_default().push(d);
        delta
    }

    /// `process` for one frame's delta, which egui insists is cleared before it is dropped.
    fn run(
        textures: &mut ChromeTextures,
        filter: &ColorVisionFilter,
        mut delta: egui::TexturesDelta,
    ) -> Vec<(egui::TextureId, egui::epaint::ImageDelta)> {
        let out = textures.process(filter, &delta);
        delta.clear();
        out
    }

    fn pixels(upload: &(egui::TextureId, egui::epaint::ImageDelta)) -> Vec<Color32> {
        let egui::epaint::ImageData::Color(image) = &upload.1.image;
        image.pixels.clone()
    }

    fn deuteranopia() -> ColorVisionFilter {
        ColorVisionFilter::new(ColorVisionMode::Simulate, ColorVisionDeficiency::Deuteranopia)
    }

    /// KI-AU-013 (ADR-10283): a chrome image (an icon or thumbnail uploaded through egui's texture
    /// manager) goes through the filter when it uploads; with the filter off the delta is the
    /// image unchanged; the font atlas is not touched.
    #[test]
    fn a_chrome_image_uploads_filtered_and_the_font_atlas_does_not() {
        let red = Color32::from_rgb(220, 40, 40);
        let mut textures = ChromeTextures::default();
        let uploads = run(
            &mut textures,
            &ColorVisionFilter::default(),
            delta_of(5, image([2, 2], red), None),
        );
        assert_eq!(pixels(&uploads[0]), vec![red; 4], "off is the identity");
        let mut textures = ChromeTextures::default();
        let uploads = run(
            &mut textures,
            &deuteranopia(),
            delta_of(5, image([2, 2], red), None),
        );
        assert_eq!(uploads.len(), 1);
        let want = filter_color(&deuteranopia(), red);
        assert_ne!(want, red);
        assert_eq!(
            pixels(&uploads[0]),
            vec![want; 4],
            "the same filter the vertices use"
        );
        let atlas = run(
            &mut textures,
            &deuteranopia(),
            delta_of(0, image([2, 2], Color32::WHITE), None),
        );
        assert_eq!(
            pixels(&atlas[0]),
            vec![Color32::WHITE; 4],
            "egui's atlas keeps its pixels"
        );
        assert_eq!(textures.tracked(), 1, "the atlas is not stored");
    }

    /// A change of filter re-uploads the stored images (filtered, then the originals back when the
    /// filter goes off), a few per call within the pixel budget, and a free drops the copy.
    #[test]
    fn a_change_of_filter_re_uploads_stored_images_within_the_pixel_budget() {
        let red = Color32::from_rgb(220, 40, 40);
        let blue = Color32::from_rgb(30, 60, 200);
        let mut textures = ChromeTextures {
            refilter_pixels: 4,
            ..ChromeTextures::default()
        };
        let off = ColorVisionFilter::default();
        let mut first = delta_of(1, image([2, 2], red), None);
        let mut second = delta_of(2, image([2, 2], blue), None);
        first.set.extend(second.set.clone());
        second.clear();
        assert_eq!(run(&mut textures, &off, first).len(), 2);
        assert_eq!(textures.tracked(), 2);
        let filter = deuteranopia();
        let one = run(&mut textures, &filter, egui::TexturesDelta::default());
        assert_eq!(one.len(), 1, "four pixels per call: one 2x2 image");
        assert_eq!(textures.pending(), 1);
        let two = run(&mut textures, &filter, egui::TexturesDelta::default());
        assert_eq!(two.len(), 1);
        assert_eq!(textures.pending(), 0);
        for upload in one.iter().chain(&two) {
            let source = if upload.0 == egui::TextureId::Managed(1) {
                red
            } else {
                blue
            };
            assert_eq!(pixels(upload), vec![filter_color(&filter, source); 4]);
        }
        assert!(
            run(&mut textures, &filter, egui::TexturesDelta::default()).is_empty(),
            "settled"
        );
        // Off again: the originals, exactly.
        let back: Vec<_> = (0..2)
            .flat_map(|_| run(&mut textures, &off, egui::TexturesDelta::default()))
            .collect();
        assert_eq!(back.len(), 2);
        for upload in &back {
            let source = if upload.0 == egui::TextureId::Managed(1) {
                red
            } else {
                blue
            };
            assert_eq!(pixels(upload), vec![source; 4]);
        }
        // Freed: no copy, nothing to re-upload.
        let mut free = egui::TexturesDelta::default();
        free.free.insert(egui::TextureId::Managed(1));
        run(&mut textures, &filter, free);
        assert_eq!(textures.tracked(), 1);
    }

    /// A patch of a stored image updates the copy and uploads the whole filtered image.
    #[test]
    fn a_patched_image_uploads_whole_and_filtered() {
        let red = Color32::from_rgb(220, 40, 40);
        let green = Color32::from_rgb(40, 200, 60);
        let filter = deuteranopia();
        let mut textures = ChromeTextures::default();
        run(&mut textures, &filter, delta_of(3, image([2, 2], red), None));
        let uploads = run(
            &mut textures,
            &filter,
            delta_of(3, image([1, 1], green), Some([1, 1])),
        );
        assert_eq!(uploads.len(), 1);
        assert_eq!(uploads[0].1.pos, None, "the whole image");
        let (r, g) = (filter_color(&filter, red), filter_color(&filter, green));
        assert_eq!(pixels(&uploads[0]), vec![r, r, r, g]);
    }

    /// An image over the byte budget is filtered once and never stored (counted as untracked).
    #[test]
    fn an_image_over_the_budget_is_filtered_but_not_kept() {
        let red = Color32::from_rgb(220, 40, 40);
        let filter = deuteranopia();
        let mut textures = ChromeTextures {
            budget_bytes: 8,
            ..ChromeTextures::default()
        };
        let uploads = run(&mut textures, &filter, delta_of(9, image([2, 2], red), None));
        assert_eq!(pixels(&uploads[0]), vec![filter_color(&filter, red); 4]);
        assert_eq!((textures.tracked(), textures.untracked()), (0, 1));
    }

    /// KI-AU-013 (ADR-10283): the choice is saved in `appearance.color_vision` and a new session
    /// that loads the preferences file starts with it.
    #[test]
    fn the_choice_is_saved_and_a_new_session_restores_it() {
        use crate::editor_prefs::{EditorPreferences, apply_prefs};
        let mut world = World::new();
        world.insert_resource(EditorPreferences::default());
        for choice in &CHOICES {
            let filter = ColorVisionFilter::new(choice.mode, choice.deficiency);
            set_color_vision(&mut world, filter);
            let prefs = world.resource::<EditorPreferences>();
            let text = prefs.to_text();
            let (loaded, notes) = EditorPreferences::from_text(&text).expect("reads back");
            assert!(notes.is_empty(), "{notes:?}");
            let mut next = World::new();
            next.insert_resource(loaded);
            apply_prefs(None, &mut next);
            assert!(
                choice.is(&current(&next)),
                "{}: {:?}",
                choice.label,
                current(&next)
            );
            if choice.mode != ColorVisionMode::Off {
                assert_eq!(
                    next.resource::<ColorVision>().filter,
                    current(&next),
                    "the viewport follows"
                );
            }
        }
        // The names are the contract of the file.
        assert_eq!(PREF_CHOICES.len(), CHOICES.len());
        assert_eq!(pref_value(&deuteranopia()), "deuteranopia");
        assert_eq!(pref_value(&ColorVisionFilter::default()), "off");
    }

    /// A partial severity set by the agent survives the preference write it causes.
    #[test]
    fn a_partial_severity_survives_its_own_preference_write() {
        use crate::editor_prefs::{EditorPreferences, apply_prefs};
        let mut world = World::new();
        world.insert_resource(EditorPreferences::default());
        apply_prefs(None, &mut world);
        editor_color_vision(
            &mut world,
            &json!({ "mode": "simulate", "deficiency": "protanopia", "severity": 0.5 }),
        )
        .expect("set");
        apply_prefs(None, &mut world);
        assert_eq!(current(&world).severity(), 0.5);
        assert_eq!(world.resource::<EditorPreferences>().text(PREF_KEY), "protanopia");
    }

    #[test]
    fn every_menu_choice_round_trips_through_the_agent_method() {
        let mut world = World::new();
        let out = editor_color_vision(&mut world, &json!({})).expect("report");
        assert_eq!(out["mode"], "off");
        assert_eq!(out["active"], false);
        for choice in &CHOICES {
            let out = editor_color_vision(&mut world, &choice.params()).expect("set");
            assert_eq!(out["mode"], choice.mode.as_str());
            assert!(choice.is(&current(&world)), "{}", choice.label);
            assert_eq!(out["viewport"], json!(choice.mode != ColorVisionMode::Off));
            assert_eq!(
                world.resource::<ColorVision>().filter,
                current(&world),
                "chrome and viewport share the filter"
            );
        }
        for (params, code) in [
            (json!({ "mode": "blur" }), "color_vision_bad_mode"),
            (
                json!({ "deficiency": "achromatopsia" }),
                "color_vision_bad_deficiency",
            ),
            (json!({ "severity": 2 }), "color_vision_bad_severity"),
            (json!({ "chrome": true }), "color_vision_bad_params"),
            (json!(5), "color_vision_bad_params"),
        ] {
            let err = editor_color_vision(&mut world, &params).expect_err("refused");
            assert_eq!(
                err.data.as_ref().and_then(|d| d.get("code")),
                Some(&json!(code)),
                "{params}"
            );
        }
    }

    /// A texture made and freed in the same frame is uploaded and not kept.
    #[test]
    fn a_texture_freed_in_the_frame_that_made_it_is_not_kept() {
        let red = Color32::from_rgb(220, 40, 40);
        for budget_bytes in [ChromeTextures::default().budget_bytes, 0] {
            let mut textures = ChromeTextures {
                budget_bytes,
                ..ChromeTextures::default()
            };
            let mut delta = delta_of(42, image([2, 2], red), None);
            delta.free.insert(egui::TextureId::Managed(42));
            let uploads = run(&mut textures, &ColorVisionFilter::default(), delta);
            assert_eq!(uploads.len(), 1);
            assert_eq!((textures.tracked(), textures.untracked()), (0, 0));
            let later = run(&mut textures, &deuteranopia(), egui::TexturesDelta::default());
            assert!(later.is_empty(), "a freed texture is never uploaded again");
        }
    }
}
