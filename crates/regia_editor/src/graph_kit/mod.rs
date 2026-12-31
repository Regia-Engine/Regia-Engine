// SPDX-License-Identifier: MPL-2.0
//! The graph toolkit (spec 19 § 10.10, P-186): the pieces every node-graph panel shares, so the
//! material graph, procedural graph and logic graph canvases look and behave alike.
//!
//! - [`search`]: the fuzzy node search: the scorer, ranking with a dragged-pin filter, the
//!   search list a canvas menu shows and the popup the canvas opens on Space or Tab.
//! - [`frames`]: comment frames: their grips, what a drag of each does, and the nodes a frame
//!   carries when it moves.
//! - [`reroute`]: reroute points: the curve a rerouted wire takes through them.
//! - [`badges`]: error and warning badges on a node, colored by theme tokens and spoken as their
//!   message.
//! - [`preview`]: the node preview slot (a swatch, or why there is none).
//! - [`canvas`]: the `canvas_keys` hookup: a canvas shown with the Nodes list's Enter framing and
//!   its accessible name, and the Nodes list focus that follows its node when rows move.
//! - [`layout`]: canvas-local comment frames and ordered wire points with host-owned wire keys.
//! - [`overlay`]: a [`layout`] on a snarl canvas: recorded pins, frames painted behind the
//!   nodes, wires drawn through their points, and the grips that edit them.
//! - [`connect_feedback`]: live connect feedback while a wire is dragged (valid pins ringed, a
//!   refusing pin's reason by the pointer) and the pin modifiers: Alt + click breaks a pin's
//!   wires, a Command drag picks wires up to move them.
//! - [`wire_gestures`]: the wire-editing gestures every graph canvas shares: the Alt cut stroke,
//!   the node-onto-wire splice and the Command wire-end relink, with their pointer state.
//! - [`snarl`]: the node canvas crate the kit draws on, so an extension builds a graph editor
//!   with the editor's own copy.
//!
//! - `clipboard`: box selection, clipboard actions, and relative placement of graph fragments.
//! - `tabs`: open document slots with stable targets for global undo.
//! - [`bezier5`]: the quintic a default snarl style strokes, so a hit test follows the drawn wire.
//! - [`interaction`]: a released Alt cut and a shift-drag that hits frames and folded points.
//!
//! Each panel keeps its own model and maps its node IDs and connections when a fragment is pasted.

pub mod badges;
pub mod canvas;
pub mod frames;
pub mod preview;
pub mod reroute;
pub mod search;

pub mod layout;
pub mod overlay;

pub mod connect_feedback;

pub mod wire_gestures;

pub mod bezier5;
pub mod interaction;

pub use egui_snarl as snarl;

#[cfg(test)]
mod tests;

pub(crate) mod clipboard;
pub(crate) mod tabs;

pub(crate) mod authoring;

/// Layered node placement with stable ordering and pinned-node preservation.
pub mod arrange;
