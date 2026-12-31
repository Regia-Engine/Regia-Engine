// SPDX-License-Identifier: MPL-2.0
//! The stage report, `target/walkthrough/report.json`.

use serde::Serialize;

use super::findings::Finding;

/// Version of `report.json`.
pub const REPORT_SCHEMA: u32 = 1;

/// The result of one stage (for one template).
#[derive(Debug, Clone, Serialize)]
pub struct StageResult {
    /// Stage name.
    pub stage: String,
    /// Template, for per-template stages.
    pub template: Option<String>,
    /// `ok`, `failed`, `timeout` or `skipped`.
    pub status: String,
    /// Where the commands came from (`book/<page> (fence #N)`, or `harness`).
    pub sources: Vec<String>,
    /// The commands as run (after substitution).
    pub commands: String,
    /// Wall-clock seconds.
    pub seconds: f64,
    /// The stage log, relative to the workspace root.
    pub log: String,
    /// Why it failed or was skipped.
    pub detail: Option<String>,
}

impl StageResult {
    pub(super) fn key(&self) -> (String, Option<String>) {
        (self.stage.clone(), self.template.clone())
    }
}

/// `target/walkthrough/report.json`.
#[derive(Debug, Clone, Serialize)]
pub struct Report {
    /// [`REPORT_SCHEMA`].
    pub schema: u32,
    /// `"regia_walkthrough"`.
    pub kind: &'static str,
    /// Every stage that ran passed.
    pub ok: bool,
    /// What this run is, and is not.
    pub note: &'static str,
    /// The engine version of the archive.
    pub engine_version: Option<String>,
    /// The work directory.
    pub work: String,
    /// The templates selected.
    pub templates: Vec<String>,
    /// How this run differs from a clean machine.
    pub differences_from_clean_machine: Vec<String>,
    /// The substitutions applied to book commands.
    pub substitutions: Vec<(String, String)>,
    /// One entry per stage (and template).
    pub stages: Vec<StageResult>,
    /// The reading pass's log: page, problem, fix.
    pub findings: Vec<Finding>,
    /// Questions for the owner.
    pub questions_for_owner: Vec<&'static str>,
}

/// The note every report carries.
pub const NOTE: &str = "Rehearsal on an engine machine, not the outside-tester proof of the v1.0 row: the real \
                        outside tester on a clean machine is the owner's to arrange.";
