// SPDX-License-Identifier: MPL-2.0
//! Command safety (`docs/specs/19-editor.md` § 1, ADR-16776): a panic in a command, in its checks
//! or in its bookkeeping becomes an error and the document is left as it was.
//!
//! Two layers:
//!
//! - One command: [`run_step`] catches a panic in `apply` or `revert` and runs the opposite
//!   operation, so the command is all done or not done at all.
//! - One request (an agent call, a palette or menu command): [`guarded`] marks the undo history,
//!   runs the request, and on a panic or an error reverts every edit pushed since the mark. Edits
//!   that bypass the undo stack (raw world writes) are outside its reach.
//!
//! Both need unwinding. The editor is built with the `release` or `dev` profile, which unwind; the
//! `shipping` profile that aborts is for games, which have no editor.

use std::sync::atomic::Ordering;

use regia_ecs::prelude::{Resource, World, bevy_ecs};

use regia_core::project_save_format::Holder;

use super::{
    CommandGroup, EditorCommand, Entry, HistoryDirection, NEXT_UNDO_ENTRY_ID, StepFailure, UndoStack,
    retain_selection,
};
use crate::guarded_save::{ProjectSession, SaveError};
use crate::panic_trace::{self, CaughtPanic};

/// What a pushed command still has to do when its guard ends well: an edit that would have changed
/// an entry from before the guard is held as its own entry until then, so a rollback can remove it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Fold {
    /// Nothing: it is an entry of its own.
    #[default]
    None,
    /// Offer it to the entry below through [`EditorCommand::merge`].
    Merge,
    /// Group it with the entry below ([`UndoStack::join_top`]).
    Join,
}

/// The history as it was when a guarded request started.
pub(super) struct Guard {
    /// Entries with this id or a larger one were made inside the guard.
    pub(super) first_new: u64,
    /// The newest applied entry.
    top: Option<u64>,
    /// The open transaction: its id, how many commands it held, and its state.
    transaction: Option<(u64, usize, u64)>,
    /// The redo branch a push inside the guard dropped.
    redo: Option<Vec<Entry>>,
    sealed: bool,
    audit_entry: Option<u64>,
}

/// A write that did not run or was rolled back.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CommandRefused {
    /// The project cannot be written (another editor holds it): refused before any change.
    #[error("The project is read-only: {} on {} has it open (PID {})", .0.user, .0.host, .0.pid)]
    ReadOnly(Holder),
    /// The command failed; the document is as it was.
    #[error("{0}")]
    Failed(StepFailure),
}

impl CommandRefused {
    /// The agent error: `project_read_only`, or `command_panicked`.
    #[must_use]
    pub fn rpc(&self) -> regia_agent::protocol::RpcError {
        match self {
            Self::ReadOnly(holder) => SaveError::ReadOnly(holder.clone()).rpc(),
            Self::Failed(failure) => panicked_rpc(failure),
        }
    }
}

/// The agent error for a request that panicked (`command_panicked`).
#[must_use]
pub fn panicked_rpc(failure: &StepFailure) -> regia_agent::protocol::RpcError {
    let mut error = regia_agent::protocol::RpcError::new(
        regia_agent::protocol::INTERNAL_ERROR,
        "F0001",
        failure.reason.clone(),
        "the edits of this request were rolled back; the panic and its backtrace are in the Output Log",
    );
    if let Some(serde_json::Value::Object(data)) = error.data.as_mut() {
        data.insert("reason".to_owned(), "command_panicked".into());
    }
    error
}

/// Refuses a write while the project is read-only in this session.
///
/// # Errors
/// [`CommandRefused::ReadOnly`] names who holds the project.
pub fn write_check(world: &World) -> Result<(), CommandRefused> {
    let Some(session) = world.get_resource::<ProjectSession>() else {
        return Ok(());
    };
    if !session.read_only() {
        return Ok(());
    }
    Err(CommandRefused::ReadOnly(session.holder().clone()))
}

/// [`write_check`] for a person's action: a refusal is also posted as a notice.
pub fn write_check_with_notice(world: &mut World) -> Result<(), CommandRefused> {
    let checked = write_check(world);
    if let Err(refused) = &checked {
        crate::notifications::post(
            world,
            crate::notifications::NotificationLevel::Error,
            "command",
            &refused.to_string(),
        );
    }
    checked
}

/// Runs one write command: checks that the project can be written, applies the command all or
/// nothing, and records it as one undo step.
///
/// # Errors
/// [`CommandRefused`]; the document and its history are as they were.
pub fn run_command(world: &mut World, mut command: Box<dyn EditorCommand>) -> Result<(), CommandRefused> {
    write_check(world)?;
    world.get_resource_or_insert_with(UndoStack::new);
    guarded(world, "the command", |world| {
        command.try_apply(world)?;
        world.get_resource_or_insert_with(UndoStack::new).push(command);
        Ok::<(), StepFailure>(())
    })
    .and_then(|done| done)
    .map_err(CommandRefused::Failed)
}

/// [`guarded`] for a request whose edits the caller could not name beforehand: on a read-only
/// project, a request that turns out to have pushed an edit is rolled back and refused.
///
/// # Errors
/// [`CommandRefused`]; the document and its history are as they were.
pub fn guarded_write<T, E>(
    world: &mut World,
    what: &str,
    run: impl FnOnce(&mut World) -> Result<T, E>,
) -> Result<Result<T, E>, CommandRefused> {
    enum Stop<E> {
        Own(E),
        Refused(CommandRefused),
    }
    let done = guarded(world, what, |world| {
        let locked = write_check(world).is_err();
        let done = run(world).map_err(Stop::Own)?;
        // Asked again: the request may have opened a project that can be written.
        if locked && let Err(refused) = write_check(world) {
            crate::procgen::undo::drain(world);
            if world
                .get_resource::<UndoStack>()
                .is_some_and(UndoStack::pushed_in_guard)
            {
                return Err(Stop::Refused(refused));
            }
        }
        Ok(done)
    });
    match done {
        Err(failure) => Err(CommandRefused::Failed(failure)),
        Ok(Err(Stop::Refused(refused))) => Err(refused),
        Ok(Err(Stop::Own(error))) => Ok(Err(error)),
        Ok(Ok(done)) => Ok(Ok(done)),
    }
}

/// Marks the first edit made after the project turned read-only ([`revert_read_only_edits`]).
#[derive(Resource)]
struct ReadOnlySince(u64);

/// Takes back edits a panel or a viewport gesture made on a read-only project. Panels write
/// through many paths, so instead of a check in each one the shell calls this once per frame,
/// after every panel ran: what they pushed since the last frame is reverted and a notice says why.
pub fn revert_read_only_edits(world: &mut World) {
    let Err(refused) = write_check(world) else {
        world.remove_resource::<ReadOnlySince>();
        return;
    };
    crate::procgen::undo::drain(world);
    let Some(since) = world.get_resource::<ReadOnlySince>().map(|mark| mark.0) else {
        world.insert_resource(ReadOnlySince(NEXT_UNDO_ENTRY_ID.fetch_add(1, Ordering::Relaxed)));
        if let Some(mut stack) = world.get_resource_mut::<UndoStack>() {
            stack.seal();
        }
        return;
    };
    let reverted = with_stack(world, |world, stack| {
        if stack.transaction.is_some() || stack.top_entry_id().is_none_or(|id| id < since) {
            return None;
        }
        let guard = Guard {
            first_new: since,
            top: None,
            transaction: None,
            redo: None,
            sealed: true,
            audit_entry: None,
        };
        Some(stack.roll_back(world, guard, false))
    })
    .flatten();
    let Some(reverted) = reverted else {
        return;
    };
    retain_selection(world);
    let mut text = refused.to_string();
    if let Err(failure) = reverted {
        tracing::error!(
            target: "regia_editor",
            "an edit of a read-only project could not be reverted: {}",
            failure.reason
        );
        // The edit stays in the history; asking again every frame would fail the same way.
        world.insert_resource(ReadOnlySince(NEXT_UNDO_ENTRY_ID.fetch_add(1, Ordering::Relaxed)));
        text = format!("{text}; {}", failure.reason);
    }
    crate::notifications::post(
        world,
        crate::notifications::NotificationLevel::Error,
        "command",
        &text,
    );
}

fn caught(doing: &str, panic: &CaughtPanic) -> StepFailure {
    tracing::error!(target: "regia_editor", "{doing} panicked: {}", panic.log_text());
    StepFailure::new(format!("{doing} panicked: {}", panic.message))
}

/// `failure`, with what stopped its rollback when the rollback failed too.
pub(super) fn with_rollback(mut failure: StepFailure, rollback: Result<(), StepFailure>) -> StepFailure {
    if let Err(second) = rollback {
        tracing::error!(target: "regia_editor", "the rollback failed: {}", second.reason);
        failure.reason = format!("{}; the rollback failed too: {}", failure.reason, second.reason);
    }
    failure
}

/// Applies (`Redo`) or reverts (`Undo`) one command. When it panics the opposite operation runs,
/// so what it had already changed is put back.
pub(super) fn run_step<C: EditorCommand + ?Sized>(
    command: &mut C,
    world: &mut World,
    direction: HistoryDirection,
) -> Result<(), StepFailure> {
    let run = |command: &mut C, world: &mut World, direction: HistoryDirection| {
        panic_trace::catch(|| match direction {
            HistoryDirection::Undo => command.revert(world),
            HistoryDirection::Redo => command.apply(world),
        })
        .map_err(|panic| caught(direction.doing(), &panic))
    };
    run(command, world, direction)
        .map_err(|failure| with_rollback(failure, run(command, world, direction.opposite())))
}

/// Steps the commands of a group in order; when one fails, the ones already done are stepped back.
pub(crate) fn run_group(
    commands: &mut [Box<dyn EditorCommand>],
    world: &mut World,
    direction: HistoryDirection,
) -> Result<(), StepFailure> {
    let step = |command: &mut Box<dyn EditorCommand>, world: &mut World, direction| match direction {
        HistoryDirection::Undo => command.try_revert(world),
        HistoryDirection::Redo => command.try_apply(world),
    };
    let count = commands.len();
    // Position `n` of the step in this direction: an undo runs last to first.
    let at = |n: usize| match direction {
        HistoryDirection::Undo => count - 1 - n,
        HistoryDirection::Redo => n,
    };
    for n in 0..count {
        let Err(failure) = step(&mut commands[at(n)], world, direction) else {
            continue;
        };
        let rollback = (0..n)
            .rev()
            .try_for_each(|done| step(&mut commands[at(done)], world, direction.opposite()));
        return Err(with_rollback(failure, rollback));
    }
    Ok(())
}

/// Phase one of a history step, with a panic reported as a refusal and the preparation canceled.
fn prepare(
    command: &mut dyn EditorCommand,
    world: &mut World,
    direction: HistoryDirection,
) -> Result<(), StepFailure> {
    panic_trace::catch(|| match direction {
        HistoryDirection::Undo => command.prepare_revert(world),
        HistoryDirection::Redo => command.prepare_apply(world),
    })
    .unwrap_or_else(|panic| {
        let failure = caught("the check before the step", &panic);
        Err(with_rollback(failure, cancel(command)))
    })
}

/// Cancels a preparation whose step did not run.
fn cancel(command: &mut dyn EditorCommand) -> Result<(), StepFailure> {
    panic_trace::catch(|| command.unprepare()).map_err(|panic| caught("canceling the prepared step", &panic))
}

/// Prepares and runs one entry's command, all or nothing.
pub(super) fn step_command(
    command: &mut dyn EditorCommand,
    world: &mut World,
    direction: HistoryDirection,
) -> Result<(), StepFailure> {
    prepare(command, world, direction)?;
    match direction {
        HistoryDirection::Undo => command.try_revert(world),
        HistoryDirection::Redo => command.try_apply(world),
    }
    .map_err(|failure| with_rollback(failure, cancel(command)))
}

/// Runs bookkeeping that reads a command, with a panic reported as a failure.
pub(super) fn bookkeeping<R>(run: impl FnOnce() -> R) -> Result<R, StepFailure> {
    panic_trace::catch(run).map_err(|panic| caught("the history bookkeeping", &panic))
}

/// Runs `run` with the undo stack taken out of the world, and puts the stack back even when `run`
/// panics (the panic continues). `None` without a stack.
pub(crate) fn with_stack<R>(
    world: &mut World,
    run: impl FnOnce(&mut World, &mut UndoStack) -> R,
) -> Option<R> {
    let mut stack = world.remove_resource::<UndoStack>()?;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(world, &mut stack)));
    world.insert_resource(stack);
    match result {
        Ok(value) => Some(value),
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

/// Runs one request (an agent call, a palette command). When it panics, or returns `Err`, every
/// edit it pushed is reverted and the redo branch it dropped comes back; after a panic, undo and
/// redo steps it made are stepped back as well. `what` names the request in the error.
///
/// Guards nest: a request that runs another one keeps the inner one's edits only when both end
/// well.
///
/// # Errors
/// [`StepFailure`] when `run` panicked.
pub fn guarded<T, E>(
    world: &mut World,
    what: &str,
    run: impl FnOnce(&mut World) -> Result<T, E>,
) -> Result<Result<T, E>, StepFailure> {
    // Edits recorded before the request become entries now, so that a rollback leaves them alone.
    crate::procgen::undo::drain(world);
    let mark = world
        .get_resource_mut::<UndoStack>()
        .map(|mut stack| stack.begin_guard());
    let result = panic_trace::catch(|| run(world)).map_err(|panic| caught(what, &panic));
    let Some(mark) = mark else {
        return result;
    };
    let failed = !matches!(result, Ok(Ok(_)));
    if failed {
        crate::procgen::undo::drain(world);
    }
    let Some(mut stack) = world.remove_resource::<UndoStack>() else {
        tracing::error!(target: "regia_editor", "{what} lost the undo history");
        world.insert_resource(UndoStack::new());
        return result;
    };
    // A request that opened another level replaced the stack: there is nothing to put back.
    let rollback = match stack.end_guard(mark) {
        Some(guard) if failed => stack.roll_back(world, guard, result.is_err()),
        Some(guard) => {
            stack.keep(guard);
            Ok(())
        }
        None => Ok(()),
    };
    world.insert_resource(stack);
    if failed {
        retain_selection(world);
    }
    match result {
        Err(failure) => Err(with_rollback(failure, rollback)),
        Ok(done) => {
            if let Err(second) = rollback {
                tracing::error!(target: "regia_editor", "{what}: the rollback failed: {}", second.reason);
            }
            Ok(done)
        }
    }
}

impl UndoStack {
    /// Marks the history and returns the mark's id.
    fn begin_guard(&mut self) -> u64 {
        let first_new = NEXT_UNDO_ENTRY_ID.fetch_add(1, Ordering::Relaxed);
        self.guards.push(Guard {
            first_new,
            top: self.top_entry_id(),
            transaction: self
                .transaction
                .as_ref()
                .map(|t| (t.id, t.group.commands.len(), t.state)),
            redo: None,
            sealed: self.sealed,
            audit_entry: self.audit_entry,
        });
        first_new
    }

    /// Takes the guard `mark` (and any left inside it) off the stack.
    fn end_guard(&mut self, mark: u64) -> Option<Guard> {
        let at = self.guards.iter().position(|guard| guard.first_new == mark)?;
        self.guards.drain(at..).next()
    }

    /// Whether an edit was pushed since the innermost guard started.
    fn pushed_in_guard(&self) -> bool {
        let Some(guard) = self.guards.last() else {
            return false;
        };
        let grown = self.transaction.as_ref().is_some_and(|open| {
            let before = guard.transaction.filter(|(id, ..)| *id == open.id);
            open.group.commands.len() > before.map_or(0, |(_, count, _)| count)
        });
        grown || self.top_entry_id().is_some_and(|id| id >= guard.first_new)
    }

    /// Whether entry `id` is from before the innermost guard.
    pub(super) fn before_guard(&self, id: u64) -> bool {
        self.guards.last().is_some_and(|guard| id < guard.first_new)
    }

    /// Drops the redo branch: a guard keeps it until the request ended well.
    pub(super) fn drop_redo(&mut self) {
        let redo = std::mem::take(&mut self.redo);
        if let Some(guard) = self.guards.last_mut() {
            guard.redo.get_or_insert(redo);
        }
    }

    /// Ends a guard whose request succeeded.
    fn keep(&mut self, guard: Guard) {
        let audit_entry = guard.audit_entry;
        if let (Some(outer), Some(redo)) = (self.guards.last_mut(), guard.redo) {
            outer.redo.get_or_insert(redo);
        }
        // Edits held back from an older entry go into it now, oldest first.
        let first = self
            .undo
            .iter()
            .position(|entry| entry.fold != Fold::None)
            .unwrap_or(self.undo.len());
        let mut at = first.max(1);
        while at < self.undo.len() {
            if self.undo[at].fold == Fold::None || self.before_guard(self.undo[at - 1].id) {
                at += 1;
                continue;
            }
            let next = self.undo.remove(at);
            let held_merge = next.fold == Fold::Merge;
            if let Some(next) = self.fold_into(at - 1, next) {
                // A command that changes nothing was only held to see whether it merges.
                if held_merge && bookkeeping(|| next.command.changes_nothing()).unwrap_or(false) {
                    if self.audit_entry == Some(next.id) {
                        self.audit_entry = audit_entry;
                    }
                    self.activity.forget_undo(next.id);
                    self.touch_history();
                    continue;
                }
                self.undo.insert(at, next);
                at += 1;
            }
        }
        self.trim();
    }

    /// Folds `next` into the entry at `at`; hands it back, as an entry of its own, when the older
    /// command does not take it.
    fn fold_into(&mut self, at: usize, mut next: Entry) -> Option<Entry> {
        let fold = std::mem::take(&mut next.fold);
        let below = &mut self.undo[at];
        match fold {
            Fold::Merge if below.command.merge(next.command.as_ref()) => {
                below.utc_unix_ms = next.utc_unix_ms;
            }
            Fold::Join => {
                let mut group = CommandGroup::new(below.command.description());
                let older = std::mem::replace(&mut below.command, Box::new(CommandGroup::new("")));
                group.push(older);
                group.push(next.command);
                below.command = Box::new(group);
            }
            Fold::Merge | Fold::None => return Some(next),
        }
        below.state = next.state;
        for document in next.documents {
            if !below.documents.contains(&document) {
                below.documents.push(document);
            }
        }
        let id = below.id;
        if self.audit_entry == Some(next.id) {
            self.audit_entry = Some(id);
        }
        self.activity.restamp_undo(next.id, id);
        self.touch_history();
        None
    }

    /// Reverts what was pushed since the guard started. After a `panicked` request the undo and
    /// redo steps it made are stepped back too; an ordinary error keeps them, since a jump that
    /// stops partway reports where it stopped.
    fn roll_back(&mut self, world: &mut World, guard: Guard, panicked: bool) -> Result<(), StepFailure> {
        if let Some(mut open) = self.transaction.take() {
            let before = guard.transaction.filter(|(id, ..)| *id == open.id);
            let kept = before
                .map_or(0, |(_, count, _)| count)
                .min(open.group.commands.len());
            let mut added = open.group.commands.split_off(kept);
            if let Err(failure) = run_group(&mut added, world, HistoryDirection::Undo) {
                // The edits stay, so they stay undoable.
                open.group.commands.append(&mut added);
                self.transaction = Some(open);
                if before.is_none() {
                    let _ = self.transaction_commit();
                }
                return Err(failure);
            }
            if let Some((_, _, state)) = before {
                open.state = state;
                self.transaction = Some(open);
            } else {
                self.changes.discard_open();
            }
        }
        while let Some(mut entry) = self.undo.pop_if(|entry| entry.id >= guard.first_new) {
            // Only a rollback that takes an entry out changes the history: a request that failed
            // before its first edit leaves the revision as it was.
            self.touch_history();
            entry.fold = Fold::None;
            let done = step_command(entry.command.as_mut(), world, HistoryDirection::Undo);
            if let Err(failure) = done {
                self.undo.push(entry);
                self.sealed = true;
                return Err(failure);
            }
            // The row is only a record: a panic in it must not stop the rollback.
            let _ = bookkeeping(|| self.activity.record(entry.command.as_ref(), "undo"));
            // A handler that already heard of the edit hears that the value is another one again.
            let _ = bookkeeping(|| {
                self.changes
                    .note(entry.command.as_ref(), self.active_extension.as_ref(), false);
            });
        }
        if let Some(redo) = guard.redo {
            self.redo = redo;
            self.touch_history();
        }
        if panicked && guard.transaction.is_none() && self.transaction.is_none() {
            self.return_to(world, guard.top)?;
        }
        self.sealed = guard.sealed;
        self.audit_entry = guard.audit_entry;
        self.trim();
        Ok(())
    }

    /// Steps back to where `top` was the newest applied entry (`None`: nothing applied). Does
    /// nothing when that entry is gone.
    fn return_to(&mut self, world: &mut World, top: Option<u64>) -> Result<(), StepFailure> {
        let has = |list: &[Entry]| top.is_some_and(|id| list.iter().any(|entry| entry.id == id));
        if top.is_none() || has(&self.undo) {
            while self.top_entry_id() != top && self.try_undo(world)? {}
        } else if has(&self.redo) {
            while self.top_entry_id() != top && self.try_redo(world)? {}
        }
        Ok(())
    }
}
