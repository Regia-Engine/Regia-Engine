// SPDX-License-Identifier: MPL-2.0
//! The Rig Graph panel's drawing: the file row, the pose row, the control list, the selected
//! control's inspector and the posing viewport (spec 104 § 7).
//!
//! Every control is a focusable widget: Tab moves between them, Enter and Space press a button or
//! select a row. The viewport is focusable too: with focus, the arrow keys move the selected
//! control in the view plane (Shift moves it along the depth axis) and Enter or Space selects the
//! next control, so nothing in the panel needs the mouse. Drawing collects requests; they apply
//! after the draw, once per egui frame (`canvas_keys::first_in_this_frame`).

use egui::{Color32, Pos2, Rect, Sense, Stroke};
use regia_animation::rig_graph::{CompiledBinding, ControlMode, ControlShape};
use regia_core::math::Vec3;
use regia_ecs::prelude::*;

use super::{NUDGE_M, RigGraphEditor};

/// The orthographic view the viewport draws (spec 104 § 7 view of the preview rig).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ViewAxis {
    /// Looking down −Z: X right, Y up.
    #[default]
    Front,
    /// Looking down +X: Z right, Y up.
    Side,
}

/// How the viewport maps rig space to the screen in the frame it was last drawn.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ViewXform {
    /// The canvas rectangle.
    pub rect: Rect,
    /// The rig-space point at the canvas center.
    pub center: Vec3,
    /// Pixels per meter.
    pub scale: f32,
    /// The view.
    pub axis: ViewAxis,
}

impl ViewXform {
    /// The screen position of rig-space point `p` (depth is dropped).
    #[must_use]
    pub fn to_screen(&self, p: Vec3) -> Pos2 {
        let d = p - self.center;
        let h = match self.axis {
            ViewAxis::Front => d.x,
            ViewAxis::Side => d.z,
        };
        let c = self.rect.center();
        Pos2::new(c.x + h * self.scale, c.y - d.y * self.scale)
    }

    /// The rig-space move of a screen move `delta` (in the view plane; depth unchanged).
    #[must_use]
    pub fn delta_to_world(&self, delta: egui::Vec2) -> Vec3 {
        let (h, v) = (delta.x / self.scale, -delta.y / self.scale);
        match self.axis {
            ViewAxis::Front => Vec3::new(h, v, 0.0),
            ViewAxis::Side => Vec3::new(0.0, v, h),
        }
    }

    /// The rig-space unit vectors of screen right, screen up and toward the viewer.
    #[must_use]
    pub fn axes(&self) -> (Vec3, Vec3, Vec3) {
        match self.axis {
            ViewAxis::Front => (Vec3::X, Vec3::Y, Vec3::Z),
            ViewAxis::Side => (Vec3::Z, Vec3::Y, Vec3::NEG_X),
        }
    }
}

/// The panel's view state (not undoable, not in the document).
#[derive(Clone, Debug, Default)]
pub struct PanelState {
    /// The path field (project-relative or absolute).
    pub path: String,
    /// The viewport's view.
    pub axis: ViewAxis,
    /// The viewport's mapping in the frame it was last drawn (`None`: not drawn yet).
    pub view: Option<ViewXform>,
    /// The mapping a drag in progress started with: the pointer offset is read in it until the
    /// release, so a layout change during the drag cannot rescale the move.
    pub drag_view: Option<ViewXform>,
    /// The Clip seed's time, seconds.
    pub clip_time: f32,
    /// The preset name field.
    pub preset_name: String,
    /// What the viewport draws (spec 104 § 7 view modes).
    pub mode: ViewMode,
    /// Per control: hidden in the viewport (the row's Show box; view state, not the document).
    /// A hidden control is neither drawn nor picked.
    pub hidden: Vec<bool>,
    /// The controls the viewport drew in the frame it was last drawn.
    pub drawn: Vec<usize>,
}

/// What the viewport draws (spec 104 § 7: Controls / Bind skeleton / Both).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ViewMode {
    /// The posed skeleton and the controls.
    #[default]
    Controls,
    /// The posed skeleton over the bind skeleton, no controls.
    Bind,
    /// The posed skeleton, the bind skeleton and the controls.
    Both,
}

impl PanelState {
    /// Whether control `control` is hidden in the viewport.
    #[must_use]
    pub fn is_hidden(&self, control: usize) -> bool {
        self.hidden.get(control).copied().unwrap_or(false)
    }
}

/// The step of the Clip seed's time buttons, seconds.
pub const CLIP_TIME_STEP: f32 = 0.1;

/// The pixel radius inside which a pointer press picks a control.
pub const PICK_RADIUS_PX: f32 = 14.0;

/// The six nudge buttons: label and the rig-space direction (a unit axis).
pub const NUDGES: [(&str, Vec3); 6] = [
    ("-X", Vec3::NEG_X),
    ("+X", Vec3::X),
    ("-Y", Vec3::NEG_Y),
    ("+Y", Vec3::Y),
    ("-Z", Vec3::NEG_Z),
    ("+Z", Vec3::Z),
];

/// The accessible name of the viewport canvas (`Rig Graph viewport, <n> controls`).
#[must_use]
pub fn canvas_name(editor: &RigGraphEditor) -> String {
    let n = editor.doc.as_ref().map_or(0, |d| d.controls.len());
    format!("Rig Graph viewport, {n} controls")
}

/// One thing the user did in the panel, collected while drawing and applied after it by [`run`].
/// `riggraph.panel` builds the same requests, so a control and the method take one path.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Request {
    Open,
    New,
    Save,
    Select(usize),
    Mode(usize, ControlMode),
    Nudge(usize, Vec3),
    Reset,
    Mirror,
    MirrorFollow(bool),
    Axis(ViewAxis),
    Mode2(ViewMode),
    Hide(usize, bool),
    DragBegin(usize),
    DragTo(egui::Vec2),
    DragEnd,
    ClipTime(f32),
    SeedClip(String),
    SavePreset,
    ApplyPreset(String),
    DeletePreset(String),
    KeyPose,
    ViewportPosing(bool),
}

/// Draws the Rig Graph panel and applies what the user did (once per egui frame).
pub fn rig_graph_panel(ui: &mut egui::Ui, world: &mut World) {
    let _span = tracing::debug_span!(target: "regia_editor", "rig_graph_panel").entered();
    let mut requests = Vec::new();
    // The animator tools row and the selected control's motion trail (ADR-11447).
    crate::anim::viewport_tools::tools_row(ui, world);
    let trail = crate::anim::viewport_tools::panel_trail(world);
    {
        let mut editor = world.get_resource_or_insert_with(RigGraphEditor::default);
        draw(ui, &mut editor, &mut requests, &trail);
    }
    if requests.is_empty()
        || !crate::canvas_keys::first_in_this_frame(ui, egui::Id::new("rig_graph_panel_requests"))
    {
        return;
    }
    for request in requests {
        apply(world, request);
    }
}

fn toast(world: &mut World, result: Result<(), super::RigPanelError>) {
    if let Err(e) = result {
        world.get_resource_or_insert_with(RigGraphEditor::default).toast = e.to_string();
    }
}

/// Applies a panel request, showing a refusal as the panel's toast.
pub(super) fn apply(world: &mut World, request: Request) {
    let result = run(world, request);
    toast(world, result);
}

/// The Clip seed's time after a Time - (`forward: false`) or Time + press: one
/// [`CLIP_TIME_STEP`], never below zero.
#[must_use]
pub(super) fn stepped_clip_time(time: f32, forward: bool) -> f32 {
    if forward {
        time + CLIP_TIME_STEP
    } else {
        (time - CLIP_TIME_STEP).max(0.0)
    }
}

/// The nudge of control `control` along rig-space direction `dir`: [`NUDGE_M`] meters for a
/// control that translates, the direction itself for one that turns (`super::nudge` turns it by
/// `NUDGE_RAD` about that axis).
#[must_use]
pub(super) fn nudge_step(editor: &RigGraphEditor, control: usize, dir: Vec3) -> Vec3 {
    if editor.translates(control) {
        dir * NUDGE_M
    } else {
        dir
    }
}

/// Runs a panel request. A refused one changes nothing and says why.
pub(super) fn run(world: &mut World, request: Request) -> Result<(), super::RigPanelError> {
    match request {
        Request::Open => {
            let path = world
                .get_resource_or_insert_with(RigGraphEditor::default)
                .ui
                .path
                .clone();
            let resolved = crate::bt_editor::resolve_path(world, path.trim());
            super::open(world, &resolved)?;
        }
        Request::New => {
            let path = world
                .get_resource_or_insert_with(RigGraphEditor::default)
                .ui
                .path
                .clone();
            let path = path.trim();
            let resolved = (!path.is_empty()).then(|| crate::bt_editor::resolve_path(world, path));
            super::new_document(world, resolved);
        }
        Request::Save => {
            let typed = world
                .get_resource_or_insert_with(RigGraphEditor::default)
                .ui
                .path
                .trim()
                .to_string();
            let path = (!typed.is_empty()).then(|| crate::bt_editor::resolve_path(world, &typed));
            world
                .get_resource_or_insert_with(RigGraphEditor::default)
                .save(path.as_deref())?;
        }
        Request::Select(control) => {
            world
                .get_resource_or_insert_with(RigGraphEditor::default)
                .selected = Some(control);
        }
        Request::Mode(control, mode) => super::set_mode(world, control, mode)?,
        Request::Nudge(control, delta) => super::nudge(world, control, delta)?,
        Request::Reset => super::reset_pose(world)?,
        Request::Mirror => super::mirror_pose(world)?,
        Request::KeyPose => {
            // key_now shows its own message.
            let _ = super::gesture::key_now(world);
        }
        Request::ViewportPosing(on) => {
            world
                .get_resource_or_insert_with(RigGraphEditor::default)
                .viewport
                .active = on;
            if !on {
                super::gesture::release(world);
            }
        }
        Request::MirrorFollow(on) => {
            world
                .get_resource_or_insert_with(RigGraphEditor::default)
                .mirror_follow = on;
        }
        Request::Axis(axis) => {
            world.get_resource_or_insert_with(RigGraphEditor::default).ui.axis = axis;
        }
        Request::Mode2(mode) => {
            world.get_resource_or_insert_with(RigGraphEditor::default).ui.mode = mode;
        }
        Request::Hide(control, hidden) => {
            let mut editor = world.get_resource_or_insert_with(RigGraphEditor::default);
            if editor.ui.hidden.len() <= control {
                editor.ui.hidden.resize(control + 1, false);
            }
            editor.ui.hidden[control] = hidden;
        }
        Request::DragBegin(control) => {
            if super::begin_drag(world, control) {
                let mut editor = world.get_resource_or_insert_with(RigGraphEditor::default);
                editor.ui.drag_view = editor.ui.view;
            }
        }
        Request::DragTo(delta) => {
            let mut editor = world.get_resource_or_insert_with(RigGraphEditor::default);
            let (Some(view), Some(drag)) = (editor.ui.drag_view, editor.drag.as_ref()) else {
                return Ok(());
            };
            let target = drag.start + view.delta_to_world(delta);
            editor.drag_to(target);
        }
        Request::ClipTime(time) => {
            world
                .get_resource_or_insert_with(RigGraphEditor::default)
                .ui
                .clip_time = time;
        }
        Request::SeedClip(clip) => {
            let time = world
                .get_resource_or_insert_with(RigGraphEditor::default)
                .ui
                .clip_time;
            super::seed_clip(world, &clip, time)?;
        }
        Request::SavePreset => {
            let name = world
                .get_resource_or_insert_with(RigGraphEditor::default)
                .ui
                .preset_name
                .clone();
            super::save_preset(world, &name)?;
        }
        Request::ApplyPreset(name) => super::apply_preset(world, &name)?,
        Request::DeletePreset(name) => super::delete_preset(world, &name)?,
        Request::DragEnd => {
            super::end_drag(world);
            world
                .get_resource_or_insert_with(RigGraphEditor::default)
                .ui
                .drag_view = None;
        }
    }
    Ok(())
}

fn binding_text(editor: &RigGraphEditor, control: usize) -> String {
    let Some(c) = editor.doc.as_ref().and_then(|d| d.controls.get(control)) else {
        return String::new();
    };
    let mode = match c.mode {
        ControlMode::Fk => "FK",
        ControlMode::Ik => "IK",
    };
    match &c.binding {
        regia_animation::rig_graph::ControlBinding::Fk { joint, .. } => format!("FK on {joint} · {mode}"),
        regia_animation::rig_graph::ControlBinding::IkEffector { chain } => {
            format!("effector of {chain} · {mode}")
        }
        regia_animation::rig_graph::ControlBinding::IkPole { chain } => format!("pole of {chain}"),
    }
}

fn draw(ui: &mut egui::Ui, editor: &mut RigGraphEditor, requests: &mut Vec<Request>, trail: &[(Vec3, bool)]) {
    ui.horizontal_wrapped(|ui| {
        ui.label(tr!("ed-rig-graph-panel-file", "File"));
        ui.add(
            crate::controls::floor_singleline(ui, &mut editor.ui.path)
                .hint_text(tr!(
                    "ed-rig-graph-panel-assets-rigs-hero-riggraph-ron",
                    "assets/rigs/hero.riggraph.ron"
                ))
                .desired_width(260.0),
        );
        if ui.button(tr!("ed-rig-graph-panel-open", "Open")).clicked() {
            requests.push(Request::Open);
        }
        if ui.button(tr!("ed-rig-graph-panel-new", "New")).clicked() {
            requests.push(Request::New);
        }
        let save = ui.add_enabled(
            editor.is_open(),
            egui::Button::new(tr!("ed-rig-graph-panel-save", "Save")),
        );
        if save.clicked() {
            requests.push(Request::Save);
        }
        if editor.dirty() {
            ui.weak(tr!("ed-rig-graph-panel-unsaved", "(unsaved)"));
        }
    });
    if !editor.is_open() {
        ui.label(tr!(
            "ed-rig-graph-panel-open-a-riggraph-ron-or",
            "Open a .riggraph.ron or start a new one for the preview rig."
        ));
        return;
    }
    let joints = editor.skeleton.as_ref().map_or(0, |s| s.len());
    ui.label(tr!(
        "ed-rig-graph-panel-rig-joints",
        "Rig: { $rig_name } ({ $joints } joints)",
        rig_name = editor.rig_name,
        joints = joints
    ));
    if let Some((code, message)) = &editor.compile_error {
        // The sentence; the code is the hover (ADR-8586 convention, as the bake runner).
        ui.colored_label(
            ui.visuals().error_fg_color,
            tr!(
                "ed-rig-graph-panel-the-rig-does-not-compile",
                "The rig does not compile: { $message }",
                message = message
            ),
        )
        .on_hover_text(tr!(
            "ed-rig-graph-panel-agent-error-code",
            "Agent error code: { $code }",
            code = code
        ));
        return;
    }

    ui.horizontal_wrapped(|ui| {
        if ui
            .button(tr!("ed-rig-graph-panel-reset-pose", "Reset pose"))
            .clicked()
        {
            requests.push(Request::Reset);
        }
        let has_mirror = editor.compiled().is_some_and(|c| c.mirror().is_some());
        if ui
            .add_enabled(
                has_mirror,
                egui::Button::new(tr!("ed-rig-graph-panel-mirror-pose", "Mirror pose")),
            )
            .clicked()
        {
            requests.push(Request::Mirror);
        }
        let mut follow = editor.mirror_follow;
        if ui
            .add_enabled(
                has_mirror,
                egui::Checkbox::new(
                    &mut follow,
                    tr!("ed-rig-graph-panel-mirror-follow", "Mirror follow"),
                ),
            )
            .changed()
        {
            requests.push(Request::MirrorFollow(follow));
        }
        if ui
            .button(tr!("ed-rig-graph-panel-key-pose", "Key pose"))
            .on_hover_text(tr!(
                "ed-rig-graph-panel-key-pose-hint",
                "Key the joints the pose changed into the clip at its time (K)"
            ))
            .clicked()
        {
            requests.push(Request::KeyPose);
        }
        let mut posing = editor.viewport.active;
        if ui
            .checkbox(
                &mut posing,
                tr!("ed-rig-graph-panel-pose-in-viewport", "Pose in level viewport"),
            )
            .on_hover_text(tr!(
                "ed-rig-graph-panel-pose-in-viewport-hint",
                "Draw the controls in the level viewport: drag to move or turn, Shift-drag turns a root, \
                 Alt-click picks the control behind, double-click a bone for its chain's effector, \
                 Esc cancels a drag, Tab switches FK and IK, K keys the pose"
            ))
            .changed()
        {
            requests.push(Request::ViewportPosing(posing));
        }
        ui.separator();
        for (axis, label) in [(ViewAxis::Front, "Front view"), (ViewAxis::Side, "Side view")] {
            if ui.selectable_label(editor.ui.axis == axis, label).clicked() {
                requests.push(Request::Axis(axis));
            }
        }
        ui.separator();
        for (mode, label) in [
            (ViewMode::Controls, "Controls"),
            (ViewMode::Bind, "Bind skeleton"),
            (ViewMode::Both, "Both"),
        ] {
            if ui.selectable_label(editor.ui.mode == mode, label).clicked() {
                requests.push(Request::Mode2(mode));
            }
        }
        ui.separator();
        if let Some(hash) = editor.pose_hash() {
            ui.monospace(tr!(
                "ed-rig-graph-panel-pose",
                "pose { $hash }",
                hash = format!("{:016x}", hash)
            ));
        }
    });

    source_row(ui, editor, requests);
    presets_row(ui, editor, requests);

    ui.separator();
    let controls: Vec<String> = editor
        .doc
        .as_ref()
        .map(|d| d.controls.iter().map(|c| c.name.clone()).collect())
        .unwrap_or_default();
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.strong(tr!("ed-rig-graph-panel-controls", "Controls"));
            if controls.is_empty() {
                ui.weak(tr!("ed-rig-graph-panel-no-controls", "No controls."));
            }
            for (i, name) in controls.iter().enumerate() {
                ui.horizontal(|ui| {
                    let mut shown = !editor.ui.is_hidden(i);
                    if ui
                        .add(egui::Checkbox::new(
                            &mut shown,
                            tr!("ed-rig-graph-panel-show", "Show { $name }", name = name),
                        ))
                        .changed()
                    {
                        requests.push(Request::Hide(i, !shown));
                    }
                    if ui.selectable_label(editor.selected == Some(i), name).clicked() {
                        requests.push(Request::Select(i));
                    }
                    ui.weak(binding_text(editor, i));
                });
            }
            chains_and_constraints(ui, editor);
        });
        ui.separator();
        ui.vertical(|ui| inspector(ui, editor, requests));
    });
    ui.separator();
    viewport(ui, editor, requests, trail);
}

/// The document's chains and constraints, read-only (editing them is the agent change's).
fn chains_and_constraints(ui: &mut egui::Ui, editor: &RigGraphEditor) {
    let Some(doc) = editor.doc.as_ref() else {
        return;
    };
    ui.strong(tr!("ed-rig-graph-panel-chains", "Chains"));
    if doc.chains.is_empty() {
        ui.weak(tr!("ed-rig-graph-panel-no-chains", "No chains."));
    }
    for chain in &doc.chains {
        ui.weak(tr!(
            "ed-rig-graph-panel-to-iterations",
            "{ $name }: { $root } to { $tip } ({ $solver }, { $effective_iterations } iterations)",
            name = chain.name,
            root = chain.root,
            tip = chain.tip,
            solver = format!("{:?}", chain.solver),
            effective_iterations = chain.effective_iterations()
        ));
    }
    ui.strong(tr!("ed-rig-graph-panel-constraints", "Constraints"));
    if doc.constraints.is_empty() {
        ui.weak(tr!("ed-rig-graph-panel-no-constraints", "No constraints."));
    }
    for c in &doc.constraints {
        let state = if c.enabled { "on" } else { "off" };
        ui.weak(tr!(
            "ed-rig-graph-panel-follows-weight",
            "{ $name }: { $on } follows { $target } (weight { $weight }, { $state })",
            name = c.name,
            on = c.on,
            target = c.kind.target(),
            weight = format!("{:.2}", c.weight),
            state = state
        ));
    }
}

fn inspector(ui: &mut egui::Ui, editor: &RigGraphEditor, requests: &mut Vec<Request>) {
    let Some(control) = editor.selected else {
        ui.weak(tr!("ed-rig-graph-panel-select-a-control", "Select a control."));
        return;
    };
    let Some(c) = editor.compiled().and_then(|c| c.controls().get(control)) else {
        return;
    };
    ui.strong(c.name.clone());
    ui.label(binding_text(editor, control));
    let switchable = matches!(
        c.binding,
        CompiledBinding::IkEffector { .. } | CompiledBinding::Fk { .. }
    );
    if switchable {
        ui.horizontal(|ui| {
            ui.label(tr!("ed-rig-graph-panel-mode", "Mode"));
            for (mode, label) in [(ControlMode::Fk, "FK"), (ControlMode::Ik, "IK")] {
                if ui.selectable_label(c.mode == mode, label).clicked() && c.mode != mode {
                    requests.push(Request::Mode(control, mode));
                }
            }
        });
    }
    let verb = if editor.translates(control) {
        "Move"
    } else {
        "Turn"
    };
    ui.horizontal_wrapped(|ui| {
        ui.label(verb);
        for (label, axis) in NUDGES {
            let step = nudge_step(editor, control, axis);
            if ui.button(label).clicked() {
                requests.push(Request::Nudge(control, step));
            }
        }
    });
    match editor.widget_position(control) {
        Some(p) => ui.monospace(tr!(
            "ed-rig-graph-panel-at-m",
            "at ({ $x }, { $y }, { $z }) m",
            x = format!("{:.3}", p.x),
            y = format!("{:.3}", p.y),
            z = format!("{:.3}", p.z)
        )),
        None => ui.monospace(tr!("ed-rig-graph-panel-at", "at -")),
    };
    // Always one line, so the viewport below keeps its size while a drag starts reporting.
    match editor.report.residuals.last() {
        Some(residual) => ui.weak(tr!(
            "ed-rig-graph-panel-last-chain-residual-m",
            "last chain residual { $residual } m",
            residual = format!("{:.4}", residual.residual)
        )),
        None => ui.weak(tr!(
            "ed-rig-graph-panel-last-chain-residual-none",
            "last chain residual: none"
        )),
    };
}

/// Fits the bind pose of the rig into `rect` (a stable mapping: it does not move while posing).
fn fit(editor: &RigGraphEditor, rect: Rect, axis: ViewAxis) -> ViewXform {
    let mut lo = Vec3::splat(f32::MAX);
    let mut hi = Vec3::splat(f32::MIN);
    if let Some(skeleton) = editor.skeleton.as_ref() {
        for m in skeleton.bind_globals() {
            let p = m.w_axis.truncate();
            lo = lo.min(p);
            hi = hi.max(p);
        }
    }
    if lo.x > hi.x {
        (lo, hi) = (Vec3::splat(-1.0), Vec3::splat(1.0));
    }
    let size = hi - lo;
    let extent = match axis {
        ViewAxis::Front => size.x.max(size.y),
        ViewAxis::Side => size.z.max(size.y),
    }
    .max(0.5);
    ViewXform {
        rect,
        center: (lo + hi) * 0.5,
        scale: 0.8 * rect.width().min(rect.height()) / extent,
        axis,
    }
}

fn viewport(
    ui: &mut egui::Ui,
    editor: &mut RigGraphEditor,
    requests: &mut Vec<Request>,
    trail: &[(Vec3, bool)],
) {
    let width = ui.available_width().max(160.0);
    let height = ui.available_height().max(240.0);
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, height), Sense::click_and_drag());
    crate::canvas_keys::name_canvas(ui.ctx(), response.id, &canvas_name(editor));
    let view = fit(editor, rect, editor.ui.axis);
    editor.ui.view = Some(view);
    let _span = tracing::trace_span!("rig_graph::draw").entered();

    let painter = ui.painter_at(rect);
    let visuals = ui.visuals().clone();
    painter.rect_filled(rect, 2.0, visuals.extreme_bg_color);
    if response.has_focus() {
        crate::canvas_keys::focus_ring(&painter, rect.shrink(4.0));
    }

    // The bind skeleton, faint, under the pose (Bind skeleton and Both modes).
    let mode = editor.ui.mode;
    if mode != ViewMode::Controls
        && let Some(skeleton) = editor.skeleton.as_ref()
    {
        let globals = skeleton.bind_globals();
        let ghost = Stroke::new(1.0, visuals.weak_text_color().gamma_multiply(0.5));
        for (i, parent) in skeleton.parents.iter().enumerate() {
            if let (Some(p), Some(child)) = (parent.and_then(|p| globals.get(p as usize)), globals.get(i)) {
                painter.line_segment(
                    [
                        view.to_screen(p.w_axis.truncate()),
                        view.to_screen(child.w_axis.truncate()),
                    ],
                    ghost,
                );
            }
        }
    }

    // Bones of the working pose.
    if let Some(skeleton) = editor.skeleton.as_ref() {
        let globals = skeleton.globals(&editor.pose, None);
        let bone = Stroke::new(2.0, visuals.weak_text_color());
        for (i, parent) in skeleton.parents.iter().enumerate() {
            if let (Some(p), Some(child)) = (parent.and_then(|p| globals.get(p as usize)), globals.get(i)) {
                painter.line_segment(
                    [
                        view.to_screen(p.w_axis.truncate()),
                        view.to_screen(child.w_axis.truncate()),
                    ],
                    bone,
                );
            }
        }
    }

    // The selected control's motion trail (ADR-11447): the path, a tick per frame, a dot per key.
    if trail.len() > 1 {
        let path = Stroke::new(1.5, visuals.selection.bg_fill.gamma_multiply(0.8));
        let points: Vec<Pos2> = trail.iter().map(|(p, _)| view.to_screen(*p)).collect();
        painter.add(egui::Shape::line(points.clone(), path));
        for (pos, (_, key)) in points.iter().zip(trail) {
            if *key {
                painter.circle_filled(*pos, 3.5, visuals.selection.bg_fill);
            } else {
                painter.circle_filled(*pos, 1.5, visuals.weak_text_color());
            }
        }
    }

    // Controls.
    let n = editor.doc.as_ref().map_or(0, |d| d.controls.len());
    let mut widgets: Vec<(usize, Pos2)> = Vec::with_capacity(n);
    // The selected control's mirror partner draws tinted (spec 104 § 7).
    let partner = editor
        .selected
        .and_then(|s| editor.compiled()?.controls().get(s)?.partner);
    if let Some(doc) = editor.doc.as_ref().filter(|_| mode != ViewMode::Bind) {
        for (i, control) in doc.controls.iter().enumerate() {
            if editor.ui.is_hidden(i) {
                continue;
            }
            let Some(at) = editor.widget_position(i) else {
                continue;
            };
            let pos = view.to_screen(at);
            widgets.push((i, pos));
            // The selection fill, not the selection stroke: themes draw a selected row as light
            // fill under dark text, and the dark stroke color vanishes on the dark canvas.
            let color = if editor.selected == Some(i) {
                visuals.selection.bg_fill
            } else if partner == Some(i) {
                visuals.selection.bg_fill.gamma_multiply(0.55)
            } else {
                control.color.map_or(visuals.text_color(), |[r, g, b]| {
                    Color32::from_rgb(
                        (r.clamp(0.0, 1.0) * 255.0) as u8,
                        (g.clamp(0.0, 1.0) * 255.0) as u8,
                        (b.clamp(0.0, 1.0) * 255.0) as u8,
                    )
                })
            };
            let stroke = Stroke::new(2.0, color);
            let r = (control.size * view.scale * 0.5).clamp(5.0, 40.0);
            match control.shape {
                ControlShape::Box => {
                    painter.rect_stroke(
                        Rect::from_center_size(pos, egui::vec2(2.0 * r, 2.0 * r)),
                        0.0,
                        stroke,
                        egui::StrokeKind::Middle,
                    );
                }
                ControlShape::Sphere | ControlShape::Circle => {
                    painter.circle_stroke(pos, r, stroke);
                }
                ControlShape::Arrow => {
                    painter.arrow(pos, egui::vec2(0.0, -2.0 * r), stroke);
                }
                ControlShape::Null => {
                    painter.line_segment([pos - egui::vec2(r, 0.0), pos + egui::vec2(r, 0.0)], stroke);
                    painter.line_segment([pos - egui::vec2(0.0, r), pos + egui::vec2(0.0, r)], stroke);
                }
            }
        }
    }

    editor.ui.drawn = widgets.iter().map(|(i, _)| *i).collect();

    // Pointer: press near a control and drag it; a click selects.
    let nearest = |pointer: Pos2, translating_only: bool| -> Option<usize> {
        widgets
            .iter()
            .filter(|(i, _)| !translating_only || editor.translates(*i))
            .map(|(i, p)| (*i, p.distance(pointer)))
            .filter(|(_, d)| *d <= PICK_RADIUS_PX)
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(i, _)| i)
    };
    if response.drag_started()
        && let Some(origin) = ui.input(|i| i.pointer.press_origin())
        && let Some(control) = nearest(origin, true)
    {
        requests.push(Request::DragBegin(control));
    }
    let dragging = editor.drag.is_some() || requests.iter().any(|r| matches!(r, Request::DragBegin(_)));
    if dragging
        && response.dragged()
        && let (Some(origin), Some(now)) = (
            ui.input(|i| i.pointer.press_origin()),
            response.interact_pointer_pos(),
        )
    {
        requests.push(Request::DragTo(now - origin));
    }
    if response.drag_stopped() && dragging {
        requests.push(Request::DragEnd);
    }
    // K on the focused viewport keys the pose (Tab stays free for panel focus traversal).
    if response.has_focus() && ui.input(|i| i.key_pressed(egui::Key::K) && i.modifiers.is_none()) {
        requests.push(Request::KeyPose);
    }
    // Enter or Space on the focused viewport selects the next control; a pointer click selects
    // the control under it.
    let activated = response.has_focus()
        && ui.input(|i| i.key_pressed(egui::Key::Enter) || i.key_pressed(egui::Key::Space));
    if activated {
        if n > 0 {
            let next = editor.selected.map_or(0, |s| (s + 1) % n);
            requests.push(Request::Select(next));
        }
    } else if response.clicked()
        && let Some(pointer) = response.interact_pointer_pos()
        && let Some(control) = nearest(pointer, false)
    {
        requests.push(Request::Select(control));
    }

    // Keyboard: arrows move (or turn) the selected control in the view plane; Shift+Up/Down
    // along the depth axis.
    if response.has_focus() {
        ui.memory_mut(|m| {
            m.set_focus_lock_filter(
                response.id,
                egui::EventFilter {
                    horizontal_arrows: true,
                    vertical_arrows: true,
                    ..Default::default()
                },
            );
        });
        if let Some(control) = editor.selected {
            let (right, up, toward) = view.axes();
            let (l, r, u, d, shift) = ui.input(|i| {
                (
                    i.key_pressed(egui::Key::ArrowLeft),
                    i.key_pressed(egui::Key::ArrowRight),
                    i.key_pressed(egui::Key::ArrowUp),
                    i.key_pressed(egui::Key::ArrowDown),
                    i.modifiers.shift,
                )
            });
            let vertical = if shift { toward } else { up };
            let mut dir = Vec3::ZERO;
            if l {
                dir -= right;
            }
            if r {
                dir += right;
            }
            if u {
                dir += vertical;
            }
            if d {
                dir -= vertical;
            }
            if dir != Vec3::ZERO {
                requests.push(Request::Nudge(control, nudge_step(editor, control, dir)));
            }
        }
    }
}

/// The source picker (spec 104 § 7): the bind pose (Reset pose above) or a clip of the preview rig
/// at a time.
fn source_row(ui: &mut egui::Ui, editor: &RigGraphEditor, requests: &mut Vec<Request>) {
    ui.horizontal_wrapped(|ui| {
        let source = match &editor.source {
            None => "Source: bind pose".to_string(),
            Some(regia_animation::rig_graph::PresetSource::Bind) => "Source: bind pose".to_string(),
            Some(regia_animation::rig_graph::PresetSource::Clip { clip, time }) => {
                format!("Source: {clip} at {time:.2} s")
            }
        };
        ui.label(source);
        ui.separator();
        let time = editor.ui.clip_time;
        if ui.button(tr!("ed-rig-graph-panel-time", "Time -")).clicked() {
            requests.push(Request::ClipTime(stepped_clip_time(time, false)));
        }
        ui.monospace(tr!(
            "ed-rig-graph-panel-s",
            "{ $time } s",
            time = format!("{:.2}", time)
        ));
        if ui.button(tr!("ed-rig-graph-panel-time-2", "Time +")).clicked() {
            requests.push(Request::ClipTime(stepped_clip_time(time, true)));
        }
        for clip in &editor.clips {
            if ui
                .button(tr!("ed-rig-graph-panel-seed", "Seed { $clip }", clip = clip))
                .clicked()
            {
                requests.push(Request::SeedClip(clip.clone()));
            }
        }
    });
}

/// The pose-preset row (spec 104 § 7): save the working pose under a name, apply, delete.
fn presets_row(ui: &mut egui::Ui, editor: &mut RigGraphEditor, requests: &mut Vec<Request>) {
    let presets: Vec<String> = editor
        .doc
        .as_ref()
        .map(|d| d.poses.iter().map(|p| p.name.clone()).collect())
        .unwrap_or_default();
    ui.horizontal_wrapped(|ui| {
        ui.label(tr!("ed-rig-graph-panel-presets", "Presets"));
        ui.add(
            crate::controls::floor_singleline(ui, &mut editor.ui.preset_name)
                .hint_text(tr!("ed-rig-graph-panel-preset-name", "preset name"))
                .desired_width(120.0),
        );
        if ui
            .button(tr!("ed-rig-graph-panel-save-preset", "Save preset"))
            .clicked()
        {
            requests.push(Request::SavePreset);
        }
        for name in &presets {
            if ui
                .button(tr!("ed-rig-graph-panel-apply", "Apply { $name }", name = name))
                .clicked()
            {
                requests.push(Request::ApplyPreset(name.clone()));
            }
            if ui
                .button(tr!("ed-rig-graph-panel-delete", "Delete { $name }", name = name))
                .clicked()
            {
                requests.push(Request::DeletePreset(name.clone()));
            }
        }
    });
}
