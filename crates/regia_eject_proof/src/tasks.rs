// SPDX-License-Identifier: MPL-2.0
//! Tasks of the proof corpus. None carries an eject descriptor, so each ejects by path: the ejected
//! graph holds the boxed task and ticks it through the runtime's task helper.

use regia_ai::blackboard::BbValue;
use regia_ai::{BtContext, BtStatus, BtTask, BtTaskRegistry, ParamDoc, ParamKind, TaskDoc};

/// A registry with the kit's tasks and the proof tasks: what the corpus graphs compile against.
pub fn registry() -> BtTaskRegistry {
    let mut registry = BtTaskRegistry::default();
    regia_kit::tasks::register_kit_tasks(&mut registry);
    register_proof_tasks(&mut registry);
    registry
}

/// Adds the proof tasks to `registry`: `proof::Count` (takes several ticks, then adds to a key),
/// `proof::Flash` (a presentation task that counts its runs), `proof::Fail` (always fails) and
/// `game::OpenDoor` (the game node the format example names).
pub fn register_proof_tasks(registry: &mut BtTaskRegistry) {
    registry.register_factory("proof::Count", || Box::new(Count::default()));
    registry.register_doc(
        "proof::Count",
        TaskDoc::new("Proof", "Count", "Adds `by` to `key` after `ticks` ticks.")
            .param(ParamDoc::new("ticks", ParamKind::Int, "Ticks the action takes."))
            .param(ParamDoc::new(
                "key",
                ParamKind::Text,
                "Entity key the amount is added to.",
            ))
            .param(ParamDoc::new("by", ParamKind::Int, "Amount added.")),
    );
    registry.register_factory("proof::Flash", || Box::new(Flash));
    registry.register_doc(
        "proof::Flash",
        TaskDoc::new("Proof", "Flash", "Counts its runs under `flashes`.").presentation(),
    );
    registry.register_factory("proof::Fail", || Box::new(Fail));
    registry.register_factory("game::OpenDoor", || Box::new(OpenDoor));
}

/// Adds `amount` to the integer under `key` on the entity's blackboard (a missing key counts from 0).
fn bump(ctx: &mut BtContext<'_>, key: &str, amount: i64) {
    if let Some(mut board) = ctx.blackboard_mut() {
        let now = board.try_get_int(key).unwrap_or(0);
        board.insert(key, now.wrapping_add(amount));
    }
}

/// Runs for `ticks` ticks, then adds `by` to `key`. A reset is visible as one more under `resets`.
#[derive(Default)]
struct Count {
    /// Ticks the running action still takes; `None` between runs.
    left: Option<i64>,
    ticks: i64,
    by: i64,
    key: String,
}

impl BtTask for Count {
    fn tick(&mut self, ctx: &mut BtContext<'_>) -> BtStatus {
        let left = self.left.unwrap_or(self.ticks).saturating_sub(1);
        if left > 0 {
            self.left = Some(left);
            return BtStatus::Running;
        }
        self.left = None;
        let key = if self.key.is_empty() {
            "counted"
        } else {
            self.key.as_str()
        };
        bump(ctx, key, self.by);
        BtStatus::Success
    }

    fn reset(&mut self, ctx: &mut BtContext<'_>) {
        self.left = None;
        bump(ctx, "resets", 1);
    }

    fn logic_params(&mut self, params: &[(String, BbValue)]) {
        for (key, value) in params {
            match (key.as_str(), value) {
                ("ticks", BbValue::Int(v)) => self.ticks = *v,
                ("by", BbValue::Int(v)) => self.by = *v,
                ("key", BbValue::String(v)) => self.key.clone_from(v),
                _ => {}
            }
        }
    }
}

/// Counts its runs under `flashes`; registered as a presentation task.
struct Flash;

impl BtTask for Flash {
    fn tick(&mut self, ctx: &mut BtContext<'_>) -> BtStatus {
        bump(ctx, "flashes", 1);
        BtStatus::Success
    }
}

/// Always fails, so the rest of its rule's chain does not run.
struct Fail;

impl BtTask for Fail {
    fn tick(&mut self, _ctx: &mut BtContext<'_>) -> BtStatus {
        BtStatus::Failure
    }
}

/// Counts its runs under `doors_opened`.
struct OpenDoor;

impl BtTask for OpenDoor {
    fn tick(&mut self, ctx: &mut BtContext<'_>) -> BtStatus {
        bump(ctx, "doors_opened", 1);
        BtStatus::Success
    }
}
