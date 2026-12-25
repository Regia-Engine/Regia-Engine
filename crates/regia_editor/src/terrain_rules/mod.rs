// SPDX-License-Identifier: MPL-2.0
//! Terrain rule authoring, offline previews and atomic undoable material/scatter bakes.
mod bake;
mod panel;
mod source;

use crate::viewport_agent::Handler;
pub use bake::{operate_layers, operate_scatter, tick_job, wait_job};
pub use panel::panel;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_app::prelude::*;
use regia_terrain::rules::TerrainRuleSet;

/// The terrain's session recipe; save/load uses the additive `.layerrules.ron` sidecar.
#[derive(Component, Clone, Debug, Default, PartialEq)]
pub struct TerrainRules(pub TerrainRuleSet);

/// Agent methods sharing the Terrain rule tools' operations.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    fn make(name: &'static str, tool: &'static str, description: &'static str) -> MethodSchema {
        MethodSchema {
            name,
            tool,
            description,
            params: &[
                ParamSchema {
                    name: "op",
                    kind: "string",
                    required: false,
                    description: "state, configure, preview, apply, status, cancel, load or save.",
                },
                ParamSchema {
                    name: "entity",
                    kind: "integer",
                    required: false,
                    description: "Terrain entity; defaults to the panel terrain.",
                },
                ParamSchema {
                    name: "rules",
                    kind: "object",
                    required: false,
                    description: "Full TerrainRuleSet for configure; omitted fields use defaults.",
                },
                ParamSchema {
                    name: "path",
                    kind: "string",
                    required: false,
                    description: "Project-relative .layerrules.ron path for load/save.",
                },
                ParamSchema {
                    name: "inputs",
                    kind: "object",
                    required: false,
                    description: "Optional aligned flow, deposition, loose_material, snow_coverage, sand_coverage and wetness arrays; null explicitly removes a source.",
                },
                ParamSchema {
                    name: "rule",
                    kind: "integer",
                    required: false,
                    description: "List index for the grayscale rule-mask preview.",
                },
                ParamSchema {
                    name: "live_preview",
                    kind: "boolean",
                    required: false,
                    description: "Configure the panel's live preview toggle.",
                },
                ParamSchema {
                    name: "scatter",
                    kind: "boolean",
                    required: false,
                    description: "Configure the panel's material/scatter tab.",
                },
                ParamSchema {
                    name: "corridors",
                    kind: "array",
                    required: false,
                    description: "Additional existing ScatterExclusion capsule chains; scene terrain splines are included automatically.",
                },
                ParamSchema {
                    name: "external",
                    kind: "array",
                    required: false,
                    description: "Scatter only: exclusion disks from other sets, each with world-XZ position and nonnegative radius in meters; painted instances are included automatically.",
                },
            ],
            result: "{rules,job} | {job,state,result:{hash,missing,width,height,rgba,mask,count,undoable}}",
            mutating: true,
            permission: Permission::EditScene,
        }
    }
    vec![
        (
            make(
                "editor.terrain_rules",
                "terrain_rules",
                "Configure terrain input rules; preview masks and normalized weights; bake with undo or save/load .layerrules.ron. See book/agents/terrain-rules.md.",
            ),
            operate_layers as Handler,
        ),
        (
            make(
                "editor.terrain_scatter_rules",
                "terrain_scatter_rules",
                "Preview or apply minimum-spacing scatter from the terrain recipe and existing scatter set, with exclusions and undo. See book/agents/terrain-rules.md.",
            ),
            operate_scatter as Handler,
        ),
    ]
}
