// SPDX-License-Identifier: MPL-2.0
//! Agent-protocol surface for a budgeted deterministic cell search: `nav.det_cell_search`.
//!
//! The search is [`regia_nav::det::search::SearchJob`]. Each call builds a flat canvas (at most
//! 64 by 64 cells), applies the request's directed links and blocked cells, and either starts or
//! resumes. A resume token carries the paused job and the blocked-cell set it last accepted.
//! Rebuilding the grid assigns a new mask clock, so a resume whose reached cells kept the same
//! block bits adopts the new clock. A flip on a reached cell, or a different link set, answers
//! `status: invalid` rather than an error. See book/agents/det-grid.md.

use std::sync::Arc;

use regia_app::prelude::*;
use regia_nav::det::grid::{DirectedLink, GridError, GridSettings, NavGrid, NavStatic, Profile};
use regia_nav::det::search::{SearchJob, SearchSnapshot, SearchStatus};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::params::{check_known_and_types, opt_array, opt_i64, opt_object, opt_u64};
use crate::protocol::{INVALID_PARAMS, RpcError};

const METHOD: &str = "nav.det_cell_search";
const HINT: &str = "see book/agents/det-grid.md";
const MAX_AXIS: i64 = 64;

fn fail(reason: &'static str, message: impl Into<String>) -> RpcError {
    RpcError::new(INVALID_PARAMS, reason, message, HINT)
}

fn bad_size(message: impl Into<String>) -> RpcError {
    fail("det_search_bad_size", message)
}

fn bad_cell(message: impl Into<String>) -> RpcError {
    fail("det_search_bad_cell", message)
}

fn bad_budget(message: impl Into<String>) -> RpcError {
    fail("det_search_bad_budget", message)
}

fn bad_link(message: impl Into<String>) -> RpcError {
    fail("det_search_bad_link", message)
}

fn bad_resume(message: impl Into<String>) -> RpcError {
    fail("det_search_bad_resume", message)
}

/// `nav.det_cell_search`: a budgeted surface search on a flat deterministic grid.
///
/// `width` and `height` are cell counts from 2 to 64. `from` and `goal` are `[x, z]` cell
/// coordinates. `budget` is how many new expansions this call may make (absent means the search
/// runs until it finishes or the open set is empty). `links` are `{ from, to, cost }` cell indices.
/// `blocked` is a list of cell indices. `resume` is the token from a previous `paused` answer.
/// `profile` is a profile index (0 when absent).
///
/// The result always has `status` (`finished`, `paused`, `none`, or `invalid`), `cells`,
/// `expansions`, and `resume` (a token when `paused`, otherwise null).
pub fn det_cell_search(_world: &mut World, params: &Value) -> Result<Value, RpcError> {
    check_known_and_types(METHOD, params, &[])?;
    let width = axis(params, "width")?;
    let height = axis(params, "height")?;
    let profile = profile_of(params)?;
    let budget = budget_of(params)?;
    let start = cell_at(params, "from", width, height)?;
    let goal = cell_at(params, "goal", width, height)?;
    let cells = width.saturating_mul(height);
    let blocked = blocked_cells(params, cells)?;
    let links = link_list(params, cells)?;
    let mut grid = flat_grid(width, height)?;
    apply_blocked(&mut grid, &blocked)?;
    apply_links(&mut grid, &links)?;
    if opt_object(params, "resume")?.is_some() {
        let req = SearchRequest {
            width,
            height,
            profile,
            start,
            goal,
            budget,
            blocked: &blocked,
        };
        return resume_search(&grid, params, &req);
    }
    Ok(status_value(
        SearchJob::start(&grid, profile, start, goal, budget),
        &blocked,
        0,
    ))
}

fn axis(params: &Value, key: &str) -> Result<usize, RpcError> {
    match opt_i64(params, key)? {
        None => Err(bad_size(format!("`{key}` is required"))),
        Some(n) if (2..=MAX_AXIS).contains(&n) => Ok(n as usize),
        Some(_) => Err(bad_size(format!(
            "`{key}` must be an integer from 2 to {MAX_AXIS}"
        ))),
    }
}

fn profile_of(params: &Value) -> Result<Profile, RpcError> {
    match opt_u64(params, "profile")? {
        None => Ok(Profile(0)),
        Some(n) if n <= u64::from(u8::MAX) => Ok(Profile(n as u8)),
        Some(_) => Err(bad_resume("`profile` must be an index from 0 to 255")),
    }
}

fn budget_of(params: &Value) -> Result<u32, RpcError> {
    match opt_i64(params, "budget")? {
        None => Ok(u32::MAX),
        Some(n) if n >= 0 && n <= i64::from(u32::MAX) => Ok(n as u32),
        Some(_) => Err(bad_budget("`budget` must be an integer from 0 to 4294967295")),
    }
}

fn cell_at(params: &Value, key: &str, width: usize, height: usize) -> Result<u32, RpcError> {
    let Some(pair) = opt_array(params, key)? else {
        return Err(bad_cell(format!("`{key}` must be [x, z]")));
    };
    if pair.len() != 2 {
        return Err(bad_cell(format!("`{key}` must be [x, z]")));
    }
    let x = coord(&pair[0], key)?;
    let z = coord(&pair[1], key)?;
    if x < 0 || z < 0 || x >= width as i64 || z >= height as i64 {
        return Err(bad_cell(format!("`{key}` is off the grid")));
    }
    Ok((z as u32) * (width as u32) + (x as u32))
}

fn coord(value: &Value, key: &str) -> Result<i64, RpcError> {
    value
        .as_i64()
        .ok_or_else(|| bad_cell(format!("`{key}` must be [x, z] cell indices")))
}

fn blocked_cells(params: &Value, cells: usize) -> Result<Vec<u32>, RpcError> {
    let Some(list) = opt_array(params, "blocked")? else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(list.len());
    for value in list {
        let Some(index) = value.as_u64() else {
            return Err(bad_cell("`blocked` entries are cell indices"));
        };
        if index >= cells as u64 {
            return Err(bad_cell(format!("blocked cell {index} is off the grid")));
        }
        out.push(index as u32);
    }
    out.sort_unstable();
    out.dedup();
    Ok(out)
}

fn link_list(params: &Value, cells: usize) -> Result<Vec<DirectedLink>, RpcError> {
    let Some(list) = opt_array(params, "links")? else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(list.len());
    for value in list {
        let Some(object) = value.as_object() else {
            return Err(bad_link("each link is an object { from, to, cost }"));
        };
        out.push(DirectedLink {
            from: link_field(object, "from", cells)?,
            to: link_field(object, "to", cells)?,
            cost: link_field(object, "cost", cells)?,
        });
    }
    Ok(out)
}

fn link_field(object: &Map<String, Value>, key: &str, cells: usize) -> Result<u32, RpcError> {
    match opt_u64(object, key)? {
        Some(n) if key == "cost" && n >= 1 && n <= u64::from(u32::MAX) => Ok(n as u32),
        Some(n) if key != "cost" && n < cells as u64 => Ok(n as u32),
        _ => Err(bad_link(format!("link `{key}` is not usable on this grid"))),
    }
}

fn flat_grid(width: usize, height: usize) -> Result<NavGrid, RpcError> {
    let mut settings = GridSettings::three_class();
    settings.canvas_cells = [width, height];
    settings.cell_m = 5.0;
    let stat = NavStatic::build(None, Arc::new(settings)).map_err(|error| bad_size(error.to_string()))?;
    NavGrid::new(Arc::new(stat)).map_err(|error| bad_size(error.to_string()))
}

fn apply_blocked(grid: &mut NavGrid, blocked: &[u32]) -> Result<(), RpcError> {
    for cell in blocked {
        grid.set_dynamic_blocked(*cell, true).map_err(mask_error)?;
    }
    Ok(())
}

fn apply_links(grid: &mut NavGrid, links: &[DirectedLink]) -> Result<(), RpcError> {
    grid.set_directed_links(links).map_err(link_error)
}

fn mask_error(error: GridError) -> RpcError {
    bad_cell(error.to_string())
}

fn link_error(error: GridError) -> RpcError {
    bad_link(error.to_string())
}

#[derive(Deserialize)]
struct ResumeToken {
    v: u32,
    #[serde(flatten)]
    snap: SearchSnapshot,
    #[serde(default)]
    blocked: Vec<u32>,
}

struct SearchRequest<'a> {
    width: usize,
    height: usize,
    profile: Profile,
    start: u32,
    goal: u32,
    budget: u32,
    blocked: &'a [u32],
}

fn resume_search(grid: &NavGrid, params: &Value, req: &SearchRequest<'_>) -> Result<Value, RpcError> {
    let raw = opt_object(params, "resume")?.ok_or_else(|| bad_resume("`resume` must be an object"))?;
    let token: ResumeToken = serde_json::from_value(Value::Object(raw.clone()))
        .map_err(|_| bad_resume("`resume` does not hold a paused search"))?;
    if token.v != 1
        || token.snap.width != req.width as u32
        || token.snap.height != req.height as u32
        || token.snap.profile != req.profile.0
        || token.snap.start != req.start
        || token.snap.goal != req.goal
    {
        return Err(bad_resume(
            "`resume` does not match width, height, profile, from, or goal",
        ));
    }
    let mut job = SearchJob::from_snapshot(grid, &token.snap)
        .map_err(|_| bad_resume("`resume` does not fit this grid"))?;
    let spent = job.spent();
    if token.snap.link_stamp != grid.link_stamp() {
        return Ok(invalid_value(spent));
    }
    let mut previous = token.blocked;
    previous.sort_unstable();
    previous.dedup();
    if changed_cells(&previous, req.blocked)
        .into_iter()
        .any(|cell| job.saw(cell))
    {
        return Ok(invalid_value(spent));
    }
    job.adopt_mask_clock(grid.mask_clock());
    Ok(status_value(job.resume(grid, req.budget), req.blocked, spent))
}

fn changed_cells(previous: &[u32], next: &[u32]) -> Vec<u32> {
    let mut out = Vec::new();
    let mut i = 0;
    let mut j = 0;
    while i < previous.len() || j < next.len() {
        if j == next.len() || (i < previous.len() && previous[i] < next[j]) {
            out.push(previous[i]);
            i += 1;
        } else if i == previous.len() || next[j] < previous[i] {
            out.push(next[j]);
            j += 1;
        } else {
            i += 1;
            j += 1;
        }
    }
    out
}

fn status_value(status: SearchStatus, blocked: &[u32], fallback_spent: u32) -> Value {
    match status {
        SearchStatus::Finished { cells, expansions } => json!({
            "status": "finished",
            "cells": cells,
            "expansions": expansions,
            "resume": Value::Null,
        }),
        SearchStatus::Paused(job) => {
            let expansions = job.spent();
            json!({
                "status": "paused",
                "cells": [],
                "expansions": expansions,
                "resume": token_value(&job, blocked),
            })
        }
        SearchStatus::Exhausted { expansions } => json!({
            "status": "none",
            "cells": [],
            "expansions": expansions,
            "resume": Value::Null,
        }),
        SearchStatus::Invalid => invalid_value(fallback_spent),
    }
}

fn invalid_value(expansions: u32) -> Value {
    json!({
        "status": "invalid",
        "cells": [],
        "expansions": expansions,
        "resume": Value::Null,
    })
}

fn token_value(job: &SearchJob, blocked: &[u32]) -> Value {
    let snap = job.snapshot();
    json!({
        "v": 1,
        "start": snap.start,
        "goal": snap.goal,
        "profile": snap.profile,
        "width": snap.width,
        "height": snap.height,
        "blocked": blocked,
        "g": snap.g,
        "parent": snap.parent,
        "seen": snap.seen,
        "closed": snap.closed,
        "open": snap.open,
        "phase": snap.phase,
        "expand_cell": snap.expand_cell,
        "expand_g": snap.expand_g,
        "spent": snap.spent,
        "mask_clock": snap.mask_clock,
        "link_stamp": snap.link_stamp,
        "area_diag": snap.area_diag,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(error: &RpcError) -> Option<&str> {
        error.data.as_ref()?.get("code")?.as_str()
    }

    fn call(params: Value) -> Result<Value, RpcError> {
        let mut world = World::new();
        crate::dispatch::call_in_process(&mut world, METHOD, params).expect("the method is registered")
    }

    #[test]
    fn an_empty_object_names_bad_size() {
        let error = call(json!({})).expect_err("width is required");
        assert_eq!(code(&error), Some("det_search_bad_size"));
    }

    #[test]
    fn the_contract_example_finishes_a_straight_path() {
        let out = call(json!({"width": 8, "height": 4, "from": [0, 0], "goal": [7, 0], "budget": 64}))
            .expect("open ground");
        assert_eq!(out["status"], "finished");
        assert!(out.get("cells").is_some());
        assert!(out.get("expansions").is_some());
        assert!(out.get("resume").is_some());
        let cells = out["cells"].as_array().expect("cells");
        assert_eq!(cells.first().and_then(Value::as_u64), Some(0));
        assert_eq!(cells.last().and_then(Value::as_u64), Some(7));
    }

    #[test]
    fn a_negative_budget_is_refused() {
        let error = call(json!({
            "width": 8, "height": 4, "from": [0, 0], "goal": [7, 0], "budget": -1
        }))
        .expect_err("negative");
        assert_eq!(code(&error), Some("det_search_bad_budget"));
    }

    #[test]
    fn a_paused_search_resumes_to_the_unbudgeted_path() {
        let once = call(json!({
            "width": 8, "height": 4, "from": [0, 0], "goal": [7, 0], "budget": 64
        }))
        .expect("full");
        let paused = call(json!({
            "width": 8, "height": 4, "from": [0, 0], "goal": [7, 0], "budget": 1
        }))
        .expect("pause");
        assert_eq!(paused["status"], "paused");
        assert_eq!(paused["expansions"], 1);
        let mut again = json!({
            "width": 8, "height": 4, "from": [0, 0], "goal": [7, 0], "budget": 64
        });
        again["resume"] = paused["resume"].clone();
        let finished = call(again).expect("resume");
        assert_eq!(finished["status"], "finished");
        assert_eq!(finished["cells"], once["cells"]);
    }

    #[test]
    fn blocking_a_reached_cell_on_resume_is_invalid() {
        let paused = call(json!({
            "width": 8, "height": 4, "from": [0, 0], "goal": [7, 0], "budget": 1
        }))
        .expect("pause");
        let mut again = json!({
            "width": 8,
            "height": 4,
            "from": [0, 0],
            "goal": [7, 0],
            "budget": 64,
            "blocked": [0]
        });
        again["resume"] = paused["resume"].clone();
        let out = call(again).expect("answers");
        assert_eq!(out["status"], "invalid");
    }
}
