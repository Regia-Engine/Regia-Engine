// SPDX-License-Identifier: MPL-2.0
//! The DSP graph editor (`docs/specs/130-audio-dsp-graph.md` § 5 and § 8, ADR-10788): the DSP
//! Graph panel (`Panel::DspGraph`) and the agent methods `editor.dsp_open`, `editor.dsp_new`,
//! `editor.dsp_get`, `editor.dsp_edit`, `editor.dsp_compile` and `editor.dsp_save`
//! (`book/agents/dsp-graph.md`).
//!
//! - [`doc`]: the open `config/audio_graph.ron` document, its edit ops and undo entries, and the
//!   compile and save flow. Compile is the runtime's own
//!   ([`regia_audio::dsp::compile::compile_document`]): validation in one pass, the
//!   modulation-loop check (`dsp_graph_cycle`) and the runtime hash.
//! - [`agent`]: the JSON surface.
//! - [`panel`]: the egui panel; every control is reachable and operable from the keyboard.
//!
//! The file is written only through `AudioGraphDef::to_ron`, atomically, and only when the
//! document changed; a graph with any issue writes nothing.

pub mod agent;
pub(crate) mod canvas;
pub mod doc;
pub mod panel;
pub(crate) mod reload;
mod view;

pub use agent::methods;
pub use doc::{DspDoc, DspGraphPanel, DspOp, editor_codes};
pub use panel::dsp_graph_panel;

#[cfg(test)]
mod tests;
