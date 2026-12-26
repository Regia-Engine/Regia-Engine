// SPDX-License-Identifier: MPL-2.0
//! The Retarget panel's solver settings (`book/agents/retargeting.md`): which solver the bake
//! uses, whether feet are held where they land, and both solvers' quality on the preview clip
//! (`Retargeter::compare_solvers`). `editor.retarget_map_set { solver, foot_plant }` and
//! `editor.retarget_preview { compare }` edit and read the same settings.

use regia_animation::{RetargetSolver, SolverComparison, SolverQuality};

use super::*;

/// A solver edit from the panel UI, applied once per frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SolverEdit {
    /// Bake with this solver.
    Solver(RetargetSolver),
    /// Hold planted feet, or not.
    FootPlant(bool),
    /// Compare both solvers on the preview clip.
    Compare,
}

/// The comparison of one edit revision and preview clip.
pub(super) type CachedComparison = (u64, String, SolverComparison);

pub(crate) fn solver_name(solver: RetargetSolver) -> &'static str {
    match solver {
        RetargetSolver::Transfer => "Transfer",
        RetargetSolver::WholeBody => "WholeBody",
    }
}

/// `Transfer` or `WholeBody` as a request gives it.
pub(crate) fn parse_solver(value: &Value) -> Result<RetargetSolver, PanelError> {
    match value.as_str() {
        Some("Transfer" | "transfer") => Ok(RetargetSolver::Transfer),
        Some("WholeBody" | "whole_body") => Ok(RetargetSolver::WholeBody),
        _ => Err(PanelError::new(
            "retarget_bad_solver",
            "`solver` must be Transfer or WholeBody",
        )),
    }
}

impl RetargetPanel {
    /// Sets the solver of the bake; returns whether it changed.
    pub fn set_solver(&mut self, solver: RetargetSolver) -> bool {
        let changed = self.setup.solver != solver;
        if changed {
            self.setup.solver = solver;
            self.dirty = true;
            self.touch();
        }
        changed
    }

    /// Turns foot planting on or off; returns whether it changed.
    pub fn set_foot_plant(&mut self, on: bool) -> bool {
        let changed = self.setup.foot_plant != on;
        if changed {
            self.setup.foot_plant = on;
            self.dirty = true;
            self.touch();
        }
        changed
    }

    /// Whether the preview samples the bake: a goal, the whole-body solver and foot planting all
    /// need the frames before the previewed one.
    pub(super) fn previews_bake(&self) -> bool {
        (self.goal_preview && !self.setup.ik_goals.is_empty())
            || self.setup.solver != RetargetSolver::Transfer
            || self.setup.foot_plant
    }

    /// Both solvers' quality on the preview clip, cached per edit and clip.
    ///
    /// # Errors
    ///
    /// As [`Self::retargeter`]; `retarget_unknown_clip` without a preview clip.
    pub fn compare_solvers(&mut self) -> Result<SolverComparison, PanelError> {
        let retargeter = self.retargeter()?;
        let clip = self.preview_clip()?;
        if let Some(found) = self.comparison()
            && self.comparison.as_ref().is_some_and(|c| c.1 == clip.name)
        {
            return Ok(found.clone());
        }
        let comparison = retargeter.compare_solvers(&clip);
        self.comparison = Some((self.revision, clip.name.clone(), comparison.clone()));
        Ok(comparison)
    }

    /// The last comparison, while the map and the preview clip it was made with are current.
    #[must_use]
    pub fn comparison(&self) -> Option<&SolverComparison> {
        self.comparison
            .as_ref()
            .filter(|(revision, clip, _)| *revision == self.revision && self.clip.as_ref() == Some(clip))
            .map(|(_, _, comparison)| comparison)
    }
}

/// Applies `solver` and `foot_plant` of `editor.retarget_map_set`; both are checked before
/// either is set. Returns the names given.
pub(super) fn set_from_params(
    panel: &mut RetargetPanel,
    params: &Value,
) -> Result<Vec<&'static str>, PanelError> {
    let solver = params.get("solver").map(parse_solver).transpose()?;
    let foot_plant = params
        .get("foot_plant")
        .map(|v| {
            v.as_bool().ok_or_else(|| {
                PanelError::new("retarget_bad_foot_plant", "`foot_plant` must be true or false")
            })
        })
        .transpose()?;
    let mut changed = Vec::new();
    if let Some(solver) = solver {
        panel.set_solver(solver);
        changed.push("solver");
    }
    if let Some(on) = foot_plant {
        panel.set_foot_plant(on);
        changed.push("foot_plant");
    }
    Ok(changed)
}

/// Applies a UI edit; returns the status line, if the edit has one.
pub(super) fn apply_edit(panel: &mut RetargetPanel, edit: SolverEdit) -> Option<String> {
    match edit {
        SolverEdit::Solver(solver) => {
            panel.set_solver(solver);
            None
        }
        SolverEdit::FootPlant(on) => {
            panel.set_foot_plant(on);
            None
        }
        SolverEdit::Compare => panel.compare_solvers().err().map(|e| e.message),
    }
}

/// Draws the solver settings; edits go through `edit` (applied once per frame).
pub(super) fn solver_settings(
    ui: &mut egui::Ui,
    panel: &RetargetPanel,
    tokens: &crate::theme::ThemeTokens,
    edit: &mut Option<SolverEdit>,
) {
    ui.separator();
    ui.strong(tr!("ed-anim-retarget-solver", "Solver"));
    let label = |solver: RetargetSolver| match solver {
        RetargetSolver::Transfer => tr!("ed-anim-solver-transfer", "Pose transfer"),
        RetargetSolver::WholeBody => tr!("ed-anim-solver-whole-body", "Whole body"),
    };
    ui.horizontal_wrapped(|ui| {
        let current = panel.setup.solver;
        let response = egui::ComboBox::from_id_salt("retarget_solver")
            .selected_text(label(current))
            .show_ui(ui, |ui| {
                for solver in [RetargetSolver::Transfer, RetargetSolver::WholeBody] {
                    if ui.pick_row(solver == current, &label(solver)) && solver != current {
                        *edit = Some(SolverEdit::Solver(solver));
                    }
                }
            })
            .response;
        crate::a11y_audit::name(
            response,
            egui::WidgetType::ComboBox,
            &tr!("ed-anim-retarget-solver", "Solver"),
        );
        let mut plant = panel.setup.foot_plant;
        if ui
            .checkbox(&mut plant, tr!("ed-anim-hold-planted-feet", "Hold planted feet"))
            .changed()
        {
            *edit = Some(SolverEdit::FootPlant(plant));
        }
        if ui
            .add_enabled(
                panel.clip.is_some(),
                egui::Button::new(tr!("ed-anim-compare-solvers", "Compare solvers")),
            )
            .clicked()
        {
            *edit = Some(SolverEdit::Compare);
        }
    });
    let Some(comparison) = panel.comparison() else {
        return;
    };
    egui::Grid::new("retarget_solver_comparison")
        .num_columns(4)
        .striped(true)
        .show(ui, |ui| {
            for heading in [
                String::new(),
                tr!("ed-anim-foot-slide", "Foot slide"),
                tr!("ed-anim-joint-limit-hits", "Joint limit hits"),
                tr!("ed-anim-hand-reach-error", "Hand reach error"),
            ] {
                ui.colored_label(tokens.muted, heading);
            }
            ui.end_row();
            let rows: [(RetargetSolver, &SolverQuality); 2] = [
                (RetargetSolver::Transfer, &comparison.transfer),
                (RetargetSolver::WholeBody, &comparison.whole_body),
            ];
            for (solver, quality) in rows {
                ui.label(label(solver));
                ui.label(format!("{:.1} cm", quality.foot_slide * 100.0)); // l10n: verbatim
                ui.label(quality.joint_limit_hits.to_string());
                ui.label(format!("{:.1} cm", quality.hand_reach_error_max * 100.0)); // l10n: verbatim
                ui.end_row();
            }
        });
}
