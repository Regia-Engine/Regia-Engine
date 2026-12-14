// SPDX-License-Identifier: MPL-2.0
//! The engine's example editor extension (ADR-9850 (5)): what an editor extension registers and how.
//!
//! - a panel `hello_panel.greeting` (docked at the bottom) that greets with the manifest's display
//!   name, so a project copy of the extension (which overrides this one) shows its own name;
//! - an action `hello_panel.say_hello` in the Extensions menu (submenu "Hello") with a toolbar
//!   button, counting how often it ran in [`HelloCount`];
//! - an asset tool `hello_panel.line_count` for `.ron` files, answering `{ lines }`;
//! - an asset validator `hello_panel.file_name_spaces` that warns about a file name with a space
//!   (switched by the project setting `hello_panel.validate_file_name_spaces`);
//! - a panel `hello_panel.graph` (docked with the viewport): a small arithmetic graph editor built
//!   on the editor's graph toolkit (`regia_editor::graph_kit`): its node canvas, comment frames
//!   that carry their nodes, the fuzzy Add node menu, warning badges on unwired inputs and an
//!   error badge in the Output node's preview when nothing reaches it. The graph and its frames
//!   live in [`HelloGraph`] (session state: nothing is saved and nothing goes on the undo stack).
//!
//! Everything goes through `ToolExtensionContext`, which needs the `editor_panel` capability
//! (requested in `regia-plugin.toml`, granted by the project).

use std::collections::BTreeMap;
use std::sync::Arc;

use regia_ecs::prelude::*;
use regia_editor::extension::validators::{
    AssetEntry, Finding, Severity, ValidationContext, Validator, Verdict,
};
use regia_editor::extension::{
    ActionDesc, AssetToolDesc, AssetToolInput, DockRegion, PanelDesc, ToolExtensionContext,
};
use regia_editor::graph_kit::layout::CanvasLayout;
use regia_editor::graph_kit::overlay::{self, LayoutDrag, LayoutEvent};
use regia_editor::graph_kit::snarl::ui::{
    BackgroundPattern, PinInfo, SnarlPin, SnarlStyle, SnarlViewer, SnarlWidget,
};
use regia_editor::graph_kit::snarl::{InPin, InPinId, NodeId, OutPin, Snarl};
use regia_editor::graph_kit::{badges, canvas, frames, search};
use regia_framework::extension::{ExtensionContext, ExtensionError, ExtensionRegistry, RegiaExtension};
use serde_json::json;

/// The extension's id (`regia-plugin.toml`).
pub const ID: &str = "hello_panel";

/// How often `hello_panel.say_hello` ran in this editor session.
#[derive(Resource, Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct HelloCount(pub u32);

/// The extension.
#[derive(Default)]
pub struct HelloPanel;

/// The resolved manifest's display name (the project copy's when one overrides the engine's).
fn display_name(world: &World) -> String {
    world
        .get_resource::<ExtensionRegistry>()
        .and_then(|registry| registry.discovered(ID))
        .map_or_else(|| ID.to_owned(), |found| found.manifest.name.clone())
}

fn say_hello(world: &mut World) -> Result<String, String> {
    let name = display_name(world);
    let mut count = world.get_resource_or_init::<HelloCount>();
    count.0 += 1;
    Ok(format!("Hello #{} from {name}", count.0))
}

fn line_count(_world: &mut World, input: &AssetToolInput) -> Result<serde_json::Value, String> {
    let text = std::fs::read_to_string(&input.file).map_err(|error| format!("{}: {error}", input.path))?;
    Ok(json!({ "lines": text.lines().count() }))
}

/// The validator `hello_panel.file_name_spaces`: a warning for an asset whose file name holds a
/// space, which some shells and build scripts split.
struct FileNameSpaces;

impl Validator for FileNameSpaces {
    fn name(&self) -> &str {
        "hello_panel.file_name_spaces"
    }

    fn description(&self) -> &str {
        "Warns about asset file names with a space."
    }

    fn validate(&self, _ctx: &ValidationContext<'_>, asset: &AssetEntry) -> Verdict {
        let file = asset.path.rsplit('/').next().unwrap_or(&asset.path);
        if file.contains(' ') {
            Verdict::from_findings(vec![
                Finding::new(
                    "file_name_space",
                    Severity::Warning,
                    format!("`{file}` has a space in its name"),
                )
                .with_hint("rename it with `_` or `-` instead of the space"),
            ])
        } else {
            Verdict::pass()
        }
    }
}

/// A node of the example graph.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum HelloNode {
    /// A constant (edited in the node's body).
    Number(f64),
    /// The sum of its two inputs.
    Add,
    /// The product of its two inputs.
    Multiply,
    /// The graph's result.
    Output,
}

/// The node kinds the Add node menu offers, in menu order.
pub const NODE_KINDS: [&str; 3] = ["Number", "Add", "Multiply"];

impl HelloNode {
    /// A new node of the menu kind `kind` (`None` for a kind [`NODE_KINDS`] does not list).
    #[must_use]
    pub fn of_kind(kind: &str) -> Option<Self> {
        match kind {
            "Number" => Some(Self::Number(1.0)),
            "Add" => Some(Self::Add),
            "Multiply" => Some(Self::Multiply),
            _ => None,
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::Number(_) => "Number",
            Self::Add => "Add",
            Self::Multiply => "Multiply",
            Self::Output => "Output",
        }
    }

    fn input_names(self) -> &'static [&'static str] {
        match self {
            Self::Number(_) => &[],
            Self::Add | Self::Multiply => &["a", "b"],
            Self::Output => &["value"],
        }
    }
}

/// The size the example assumes for a node when it fits a frame around nodes (the canvas sizes
/// nodes to their content; this covers the example's nodes).
pub const NODE_SIZE: [f32; 2] = [150.0, 90.0];

/// The example graph editor's state: the graph, its comment frames and the canvas session.
#[derive(Resource)]
pub struct HelloGraph {
    /// The graph (nodes, positions and wires).
    pub snarl: Snarl<HelloNode>,
    /// The canvas's comment frames (the example keeps no reroute points, so its wire key is `()`).
    pub layout: CanvasLayout<()>,
    drag: Option<LayoutDrag<()>>,
    carried: Vec<(NodeId, [f32; 2])>,
    query: String,
}

impl Default for HelloGraph {
    /// `(2 + 3)` into the Output, an unwired Multiply beside it and an "Inputs" frame around the
    /// two numbers.
    fn default() -> Self {
        let mut snarl = Snarl::new();
        let two = snarl.insert_node(egui::pos2(0.0, 0.0), HelloNode::Number(2.0));
        let three = snarl.insert_node(egui::pos2(0.0, 140.0), HelloNode::Number(3.0));
        let add = snarl.insert_node(egui::pos2(260.0, 60.0), HelloNode::Add);
        let out = snarl.insert_node(egui::pos2(500.0, 60.0), HelloNode::Output);
        snarl.insert_node(egui::pos2(260.0, 260.0), HelloNode::Multiply);
        for (from, to, input) in [(two, add, 0), (three, add, 1), (add, out, 0)] {
            snarl.connect(
                regia_editor::graph_kit::snarl::OutPinId {
                    node: from,
                    output: 0,
                },
                InPinId { node: to, input },
            );
        }
        let mut graph = Self {
            snarl,
            layout: CanvasLayout::default(),
            drag: None,
            carried: Vec::new(),
            query: String::new(),
        };
        let _ = graph.frame_nodes(&[two, three], "Inputs");
        graph
    }
}

impl HelloGraph {
    /// The value reaching `node` (`None` when an input on the way is unwired, or for a loop).
    #[must_use]
    pub fn value(&self, node: NodeId) -> Option<f64> {
        self.value_at(node, 0)
    }

    fn value_at(&self, node: NodeId, depth: usize) -> Option<f64> {
        if depth > self.snarl.nodes().count() {
            return None;
        }
        let input = |slot: usize| {
            let pin = self.snarl.in_pin(InPinId { node, input: slot });
            let from = pin.remotes.first()?;
            self.value_at(from.node, depth + 1)
        };
        match self.snarl.get_node(node)? {
            HelloNode::Number(v) => Some(*v),
            HelloNode::Add => Some(input(0)? + input(1)?),
            HelloNode::Multiply => Some(input(0)? * input(1)?),
            HelloNode::Output => input(0),
        }
    }

    /// The graph's result: the value reaching its Output node.
    #[must_use]
    pub fn result(&self) -> Option<f64> {
        let out = self
            .snarl
            .nodes_ids_data()
            .find(|(_, node)| node.value == HelloNode::Output)
            .map(|(id, _)| id)?;
        self.value(out)
    }

    /// Adds the node kind that ranks best for `query` in the Add node menu at `pos` (graph space).
    /// Returns the new node, `None` when nothing matches.
    pub fn add_by_search(&mut self, query: &str, pos: egui::Pos2) -> Option<NodeId> {
        let kind = menu_hits(query).into_iter().next()?;
        let node = HelloNode::of_kind(kind)?;
        Some(self.snarl.insert_node(pos, node))
    }

    /// Fits a frame titled `title` around `nodes` ([`NODE_SIZE`] each). Returns the frame's id.
    pub fn frame_nodes(&mut self, nodes: &[NodeId], title: &str) -> Option<u32> {
        let rects = nodes.iter().filter_map(|id| {
            let pos = self.snarl.get_node_info(*id)?.pos;
            Some(egui::Rect::from_min_size(
                pos,
                egui::vec2(NODE_SIZE[0], NODE_SIZE[1]),
            ))
        });
        let frame = overlay::frame_around(rects, title)?;
        self.layout.add_frame(frame).ok()
    }

    /// Answers what the canvas grips did: a grabbed frame notes the nodes inside it and a moved
    /// frame carries them by the same travel.
    pub fn apply_layout_events(&mut self, events: &[LayoutEvent]) {
        for event in events {
            match *event {
                LayoutEvent::FrameGrabbed(id) => {
                    let Some(frame) = self.layout.frame(id) else {
                        continue;
                    };
                    let (min, max) = (frame.min, frame.max);
                    let at: BTreeMap<usize, [f32; 2]> = self
                        .snarl
                        .nodes_pos_ids()
                        .map(|(node, pos, _)| (node.0, [pos.x, pos.y]))
                        .collect();
                    self.carried = frames::nodes_inside(min, max, at.iter().map(|(n, p)| (*n, *p)))
                        .into_iter()
                        .filter_map(|n| Some((NodeId(n), *at.get(&n)?)))
                        .collect();
                }
                LayoutEvent::FrameMoved { travel, .. } => {
                    for (node, at) in frames::carry(&self.carried, travel) {
                        if let Some(info) = self.snarl.get_node_info_mut(node) {
                            info.pos = egui::pos2(at[0], at[1]);
                        }
                    }
                }
                LayoutEvent::RenameFrame(_) => {}
            }
        }
    }
}

/// The node kinds matching `query`, best first.
#[must_use]
pub fn menu_hits(query: &str) -> Vec<&'static str> {
    search::rank(NODE_KINDS, query, |_| true, |kind| vec![(*kind).to_owned()])
}

struct HelloViewer<'a> {
    layout: &'a mut CanvasLayout<()>,
    drag: &'a mut Option<LayoutDrag<()>>,
    query: &'a mut String,
    values: BTreeMap<usize, Option<f64>>,
    transform: egui::emath::TSTransform,
    events: Vec<LayoutEvent>,
    tokens: Arc<regia_editor::theme::ThemeTokens>,
}

impl SnarlViewer<HelloNode> for HelloViewer<'_> {
    fn title(&mut self, node: &HelloNode) -> String {
        node.title().to_owned()
    }

    fn show_header(
        &mut self,
        node: NodeId,
        inputs: &[InPin],
        _outputs: &[OutPin],
        ui: &mut egui::Ui,
        snarl: &mut Snarl<HelloNode>,
    ) {
        let Some(value) = snarl.get_node(node).copied() else {
            return;
        };
        ui.strong(value.title());
        let unwired = inputs.iter().filter(|pin| pin.remotes.is_empty()).count();
        badges::count_badge(
            ui,
            badges::Severity::Warning,
            unwired,
            &format!("{unwired} inputs not connected"),
        );
    }

    fn current_transform(&mut self, to_global: &mut egui::emath::TSTransform, _snarl: &mut Snarl<HelloNode>) {
        self.transform = *to_global;
    }

    fn inputs(&mut self, node: &HelloNode) -> usize {
        node.input_names().len()
    }

    fn outputs(&mut self, node: &HelloNode) -> usize {
        usize::from(*node != HelloNode::Output)
    }

    fn show_input(
        &mut self,
        pin: &InPin,
        ui: &mut egui::Ui,
        snarl: &mut Snarl<HelloNode>,
    ) -> impl SnarlPin + 'static {
        let name = snarl
            .get_node(pin.id.node)
            .and_then(|node| node.input_names().get(pin.id.input))
            .copied()
            .unwrap_or_default();
        ui.label(name);
        let fill = if pin.remotes.is_empty() {
            self.tokens.warn
        } else {
            self.tokens.accents.ok
        };
        PinInfo::circle().with_fill(fill)
    }

    fn show_output(
        &mut self,
        _pin: &OutPin,
        ui: &mut egui::Ui,
        _snarl: &mut Snarl<HelloNode>,
    ) -> impl SnarlPin + 'static {
        ui.label("value");
        PinInfo::circle().with_fill(self.tokens.signal)
    }

    fn has_body(&mut self, node: &HelloNode) -> bool {
        matches!(node, HelloNode::Number(_) | HelloNode::Output)
    }

    fn show_body(
        &mut self,
        node: NodeId,
        _inputs: &[InPin],
        _outputs: &[OutPin],
        ui: &mut egui::Ui,
        snarl: &mut Snarl<HelloNode>,
    ) {
        match snarl.get_node_mut(node) {
            Some(HelloNode::Number(v)) => {
                let response = ui.add(egui::DragValue::new(v).speed(0.1));
                regia_editor::a11y_audit::named_drag_value(response, &format!("Number {} value", node.0), *v);
            }
            Some(HelloNode::Output) => match self.values.get(&node.0).copied().flatten() {
                Some(v) => {
                    ui.label(format!("= {v}"));
                }
                None => {
                    // The preview slot: why there is no value.
                    ui.horizontal(|ui| {
                        badges::badge(ui, badges::Severity::Error, "Nothing reaches the output");
                        ui.colored_label(self.tokens.error, "No value");
                    });
                }
            },
            _ => {}
        }
    }

    fn connect(&mut self, from: &OutPin, to: &InPin, snarl: &mut Snarl<HelloNode>) {
        // An input takes one wire: a new wire replaces the old one.
        snarl.drop_inputs(to.id);
        snarl.connect(from.id, to.id);
    }

    fn has_graph_menu(&mut self, _pos: egui::Pos2, _snarl: &mut Snarl<HelloNode>) -> bool {
        true
    }

    fn show_graph_menu(&mut self, pos: egui::Pos2, ui: &mut egui::Ui, snarl: &mut Snarl<HelloNode>) {
        ui.label("Add node");
        let list = search::SearchList {
            hint: "Search nodes",
            spoken: "Search nodes",
            max_hits: NODE_KINDS.len(),
            max_height: 200.0,
            empty: Some("No matching nodes"),
            width: Some(160.0),
        };
        if let Some(kind) = list.show(ui, self.query, menu_hits, |kind| (*kind).to_owned())
            && let Some(node) = HelloNode::of_kind(kind)
        {
            snarl.insert_node(pos, node);
            ui.close();
        }
    }

    fn draw_background(
        &mut self,
        background: Option<&BackgroundPattern>,
        viewport: &egui::Rect,
        snarl_style: &SnarlStyle,
        style: &egui::Style,
        painter: &egui::Painter,
        _snarl: &Snarl<HelloNode>,
    ) {
        if let Some(background) = background {
            background.draw(viewport, snarl_style, style, painter);
        }
        let frame_style = overlay::FrameStyle::of(painter.ctx());
        overlay::paint_frames(painter, self.layout, &frame_style, None);
        self.events = overlay::layout_grips(
            overlay::GripCanvas {
                painter,
                to_global: self.transform,
                salt: egui::Id::new("hello_panel.graph.layout"),
                read_only: false,
                point_hint: "",
                point_color: frame_style.point,
            },
            self.layout,
            self.drag,
            |_| false,
        );
    }
}

/// Draws the `hello_panel.graph` panel: a toolbar (the result, Frame all, the frame count) over
/// the canvas.
fn graph_panel(ui: &mut egui::Ui, world: &mut World) {
    let mut graph = world.get_resource_or_init::<HelloGraph>();
    let graph = &mut *graph;
    ui.horizontal(|ui| {
        match graph.result() {
            Some(v) => {
                ui.label(format!("Result: {v}"));
            }
            None => {
                badges::badge(ui, badges::Severity::Error, "Nothing reaches the output");
                ui.label("Result: none");
            }
        }
        let all: Vec<NodeId> = graph.snarl.node_ids().map(|(id, _)| id).collect();
        let button = ui.button("Frame all");
        let button = regia_editor::a11y_audit::name(button, egui::WidgetType::Button, "Frame all the nodes");
        if button.clicked() {
            let _ = graph.frame_nodes(&all, "Graph");
        }
        ui.label(format!("Frames: {}", graph.layout.frames().len()));
    });
    let values = graph
        .snarl
        .node_ids()
        .map(|(id, _)| (id.0, graph.value(id)))
        .collect();
    let mut viewer = HelloViewer {
        layout: &mut graph.layout,
        drag: &mut graph.drag,
        query: &mut graph.query,
        values,
        transform: egui::emath::TSTransform::IDENTITY,
        events: Vec::new(),
        tokens: regia_editor::theme::ui_tokens(ui.ctx()),
    };
    let widget = SnarlWidget::new().id_salt("hello_panel.graph");
    canvas::show(
        ui,
        &widget,
        &mut graph.snarl,
        &mut viewer,
        None,
        "Hello graph canvas",
    );
    let events = std::mem::take(&mut viewer.events);
    graph.apply_layout_events(&events);
    if graph.drag.is_none() {
        graph.carried.clear();
    }
}

impl RegiaExtension for HelloPanel {
    fn id(&self) -> &str {
        ID
    }

    fn build(&self, cx: &mut ExtensionContext<'_>) -> Result<(), ExtensionError> {
        let mut editor = ToolExtensionContext::new(cx)?;
        editor.register_editor_panel(PanelDesc {
            id: format!("{ID}.greeting"),
            title_key: "Hello".into(),
            dock_region: DockRegion::Bottom,
            draw: Arc::new(|ui: &mut egui::Ui, world: &mut World| {
                ui.heading(format!("Hello from {}", display_name(world)));
                let count = world.get_resource::<HelloCount>().map_or(0, |count| count.0);
                ui.label(format!("Said hello {count} times"));
            }),
        })?;
        editor.register_editor_panel(PanelDesc {
            id: format!("{ID}.graph"),
            title_key: "Hello graph".into(),
            dock_region: DockRegion::Center,
            draw: Arc::new(graph_panel),
        })?;
        editor.register_editor_action(ActionDesc {
            menu: "Hello".into(),
            toolbar: true,
            category: "Hello".into(),
            ..ActionDesc::new(format!("{ID}.say_hello"), "Say hello", Arc::new(say_hello))
        })?;
        editor.register_asset_tool(AssetToolDesc {
            id: format!("{ID}.line_count"),
            title: "Count lines".into(),
            suffixes: vec![".ron".into()],
            run: Arc::new(line_count),
        })?;
        editor.register_asset_validator(Box::new(FileNameSpaces))
    }
}
