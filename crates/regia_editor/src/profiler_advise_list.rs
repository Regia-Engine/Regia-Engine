// SPDX-License-Identifier: MPL-2.0
//! The Profiler Advise tab lists `profiler.advise` causes (spec 83 § 10, ADR-16416).
//!
//! The tab calls the same function as the agent method with `verify` left false, so the
//! window never changes a setting. A short history shows the method's error text.

use regia_ecs::prelude::*;
use serde_json::json;

/// The lines or the error the Advise tab shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdviseList {
    /// One line per ranked cause. Empty when the call failed.
    pub lines: Vec<String>,
    /// The method's error message when the call failed.
    pub error: Option<String>,
}

/// `profiler.advise` with verify off, formatted for the window.
#[must_use]
pub fn advise_list(world: &mut World) -> AdviseList {
    match regia_agent::profiler_advise::advise(world, &json!({ "verify": false })) {
        Ok(report) => AdviseList {
            lines: regia_agent::profiler_advise::cause_lines(&report),
            error: None,
        },
        Err(error) => AdviseList {
            lines: Vec::new(),
            error: Some(error.message),
        },
    }
}

/// The Advise tab: the ranked causes, or the method's error.
pub fn advise_tab(ui: &mut egui::Ui, world: &mut World) {
    ui.label(tr!("ed-profiler-advise-list-heading", "What to change first"));
    let list = advise_list(world);
    if let Some(error) = list.error {
        let color = crate::theme::tone(
            ui.ctx(),
            crate::theme::Tone::Error,
            egui::Color32::from_rgb(230, 90, 70),
        );
        ui.colored_label(
            color,
            crate::controls::status_line(crate::theme::Tone::Error, error),
        );
        return;
    }
    if list.lines.is_empty() {
        ui.weak(tr!(
            "ed-profiler-advise-list-none",
            "No cause matched this window."
        ));
        return;
    }
    for line in list.lines {
        ui.label(egui::RichText::new(line).monospace());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_agent::profiler_advise::{AdviseFrame, AdvisePlant};

    #[test]
    fn a_short_history_shows_the_method_error() {
        let mut world = World::new();
        let list = advise_list(&mut world);
        let error = list.error.expect("error");
        assert!(error.contains("30"), "{error}");
        assert!(list.lines.is_empty());
    }

    #[test]
    fn a_planted_gpu_pass_lists_the_resolution_cause() {
        let mut world = World::new();
        let frame = AdviseFrame {
            frame_ms: 22.0,
            gpu_ms: 21.0,
            gpu_known: true,
            passes_reported: true,
            passes: vec![("forward".into(), 8.0)],
            render_scale: 1.0,
            ..AdviseFrame::default()
        };
        world.insert_resource(AdvisePlant {
            frames: vec![frame; 40],
        });
        let list = advise_list(&mut world);
        assert!(list.error.is_none(), "{:?}", list.error);
        assert!(
            list.lines[0].starts_with("1. gpu_pass_resolution"),
            "{:?}",
            list.lines
        );
    }
}
