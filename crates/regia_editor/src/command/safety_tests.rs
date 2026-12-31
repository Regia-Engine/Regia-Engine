// SPDX-License-Identifier: MPL-2.0
//! Unit tests of the command safety rules (ADR-16776): rollback of one command, of a group and of
//! a request, the read-only check, undo in one document's history, and pending text.

use std::collections::BTreeMap;

use super::*;
use crate::guarded_save::ProjectSession;

/// The document the test commands edit.
#[derive(Resource, Clone, Debug, Default, PartialEq)]
struct Doc(BTreeMap<&'static str, i32>);

/// Where a [`Set`] panics.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Fault {
    #[default]
    Never,
    /// After `apply` wrote its value.
    Apply,
    /// After `revert` wrote its value.
    Revert,
    /// When the history asks about it.
    Bookkeeping,
}

/// Sets one value of [`Doc`].
#[derive(Clone)]
struct Set {
    key: &'static str,
    before: i32,
    after: i32,
    fault: Fault,
    merges: bool,
    scopes: Vec<HistoryScope>,
}

impl Set {
    fn new(key: &'static str, before: i32, after: i32) -> Self {
        Self {
            key,
            before,
            after,
            fault: Fault::Never,
            merges: false,
            scopes: vec![HistoryScope::Project],
        }
    }
    fn fault(mut self, fault: Fault) -> Self {
        self.fault = fault;
        self
    }
    fn merging(mut self) -> Self {
        self.merges = true;
        self
    }
    fn within(mut self, scopes: &[HistoryScope]) -> Self {
        self.scopes = scopes.to_vec();
        self
    }
    fn boxed(self) -> Box<dyn EditorCommand> {
        Box::new(self)
    }
}

impl EditorCommand for Set {
    fn apply(&mut self, world: &mut World) {
        world.resource_mut::<Doc>().0.insert(self.key, self.after);
        assert!(self.fault != Fault::Apply, "apply failed on purpose");
    }
    fn revert(&mut self, world: &mut World) {
        world.resource_mut::<Doc>().0.insert(self.key, self.before);
        assert!(self.fault != Fault::Revert, "revert failed on purpose");
    }
    fn merge(&mut self, next: &dyn EditorCommand) -> bool {
        match downcast_to::<Self>(next) {
            Some(next) if self.merges && next.merges && next.key == self.key => {
                self.after = next.after;
                true
            }
            _ => false,
        }
    }
    fn description(&self) -> String {
        format!("Set {} to {}", self.key, self.after)
    }
    fn changes_level_state(&self) -> bool {
        assert!(self.fault != Fault::Bookkeeping, "bookkeeping failed on purpose");
        true
    }
    fn changes_nothing(&self) -> bool {
        self.before == self.after
    }
    fn scopes(&self) -> Vec<HistoryScope> {
        self.scopes.clone()
    }
}

fn world() -> World {
    let mut world = World::new();
    world.insert_resource(UndoStack::new());
    world.insert_resource(Doc([("a", 0), ("b", 0), ("c", 0)].into()));
    world
}

fn values(world: &World) -> [i32; 3] {
    let doc = &world.resource::<Doc>().0;
    [doc["a"], doc["b"], doc["c"]]
}

fn depth(world: &World) -> (usize, usize) {
    let stack = world.resource::<UndoStack>();
    (stack.undo_depth(), stack.redo_depth())
}

/// Applies `command` and pushes it, as the callers of the undo stack do.
fn edit(world: &mut World, mut command: Set) {
    command.apply(world);
    world.resource_mut::<UndoStack>().push(command.boxed());
}

fn failing(_: &mut World) -> Result<(), String> {
    Err("refused".to_owned())
}

/// A session of a project another session holds, with that other session.
fn read_only(world: &mut World, name: &str) -> ProjectSession {
    let project = regia_test_utils::unique_temp_dir(name);
    std::fs::create_dir_all(&project).expect("project");
    std::fs::write(project.join("Regia.toml"), "[project]\nname = \"Safety\"\n").expect("manifest");
    let writer = ProjectSession::open(&project).expect("writer");
    let reader = ProjectSession::open(&project).expect("reader");
    assert!(!writer.read_only() && reader.read_only());
    world.insert_resource(reader);
    writer
}

#[test]
fn a_command_that_panics_halfway_is_put_back() {
    let _lock = crate::crash_reports::tests::lock();
    let mut world = world();
    let refused = run_command(&mut world, Set::new("a", 0, 1).fault(Fault::Apply).boxed())
        .expect_err("the panic is an error");
    assert!(
        refused.to_string().contains("apply failed on purpose"),
        "{refused}"
    );
    assert_eq!((values(&world), depth(&world)), ([0, 0, 0], (0, 0)));
    run_command(&mut world, Set::new("a", 0, 1).boxed()).expect("runs");
    assert_eq!((values(&world), depth(&world)), ([1, 0, 0], (1, 0)));
}

#[test]
fn a_group_is_all_or_nothing_in_both_directions() {
    let _lock = crate::crash_reports::tests::lock();
    let mut world = world();
    let mut group = CommandGroup::new("Three");
    group.push(Set::new("a", 0, 1).boxed());
    group.push(Set::new("b", 0, 2).boxed());
    group.push(Set::new("c", 0, 3).fault(Fault::Apply).boxed());
    group.try_apply(&mut world).expect_err("the third part fails");
    assert_eq!(values(&world), [0, 0, 0]);

    let mut group = CommandGroup::new("Three");
    group.push(Set::new("a", 0, 1).fault(Fault::Revert).boxed());
    group.push(Set::new("b", 0, 2).boxed());
    group.push(Set::new("c", 0, 3).boxed());
    group.try_apply(&mut world).expect("applies");
    group
        .try_revert(&mut world)
        .expect_err("the last part to revert fails");
    assert_eq!(
        values(&world),
        [1, 2, 3],
        "the parts already reverted are applied again"
    );
}

#[test]
fn a_failing_part_takes_back_the_parts_before_it() {
    let _lock = crate::crash_reports::tests::lock();
    let mut world = world();
    let result = guarded(&mut world, "the paste", |world| {
        let mut done = Vec::new();
        apply_next(world, &mut done, Set::new("a", 0, 1).boxed());
        apply_next(world, &mut done, Set::new("b", 0, 2).fault(Fault::Apply).boxed());
        Ok::<_, String>(done.len())
    });
    let failure = result.expect_err("the panic goes on to the request");
    assert!(failure.reason.contains("apply failed on purpose"), "{failure}");
    assert_eq!((values(&world), depth(&world)), ([0, 0, 0], (0, 0)));
}

#[test]
fn a_failed_request_brings_back_the_redo_branch() {
    let mut world = world();
    edit(&mut world, Set::new("a", 0, 1));
    assert!(undo_world(&mut world));
    let done = guarded(&mut world, "the request", |world| {
        edit(world, Set::new("b", 0, 2));
        assert_eq!(depth(world), (1, 0), "an edit drops the redo branch");
        failing(world)
    });
    assert_eq!(done, Ok(Err("refused".to_owned())));
    assert_eq!((values(&world), depth(&world)), ([0, 0, 0], (0, 1)));
    assert!(redo_world(&mut world));
    assert_eq!(values(&world), [1, 0, 0]);
}

#[test]
fn a_request_that_ends_well_drops_the_redo_branch() {
    let mut world = world();
    edit(&mut world, Set::new("a", 0, 1));
    assert!(undo_world(&mut world));
    let done = guarded(&mut world, "the request", |world| {
        edit(world, Set::new("b", 0, 2));
        Ok::<(), String>(())
    });
    assert_eq!(done, Ok(Ok(())));
    assert_eq!(depth(&world), (1, 0));
}

#[test]
fn an_outer_failure_takes_back_what_an_inner_request_kept() {
    let mut world = world();
    let done = guarded(&mut world, "outer", |world| {
        let inner = guarded(world, "inner", |world| {
            edit(world, Set::new("a", 0, 1));
            Ok::<(), String>(())
        });
        assert_eq!(inner, Ok(Ok(())));
        assert_eq!(depth(world), (1, 0));
        failing(world)
    });
    assert_eq!(done, Ok(Err("refused".to_owned())));
    assert_eq!((values(&world), depth(&world)), ([0, 0, 0], (0, 0)));
}

#[test]
fn an_edit_that_continues_an_older_entry_is_taken_back_alone() {
    let mut world = world();
    edit(&mut world, Set::new("a", 0, 1).merging());
    let done = guarded(&mut world, "the request", |world| {
        edit(world, Set::new("a", 1, 2).merging());
        failing(world)
    });
    assert_eq!(done, Ok(Err("refused".to_owned())));
    assert_eq!((values(&world), depth(&world)), ([1, 0, 0], (1, 0)));

    // The same edit in a request that ends well joins the older entry.
    let done = guarded(&mut world, "the request", |world| {
        edit(world, Set::new("a", 1, 2).merging());
        Ok::<(), String>(())
    });
    assert_eq!(done, Ok(Ok(())));
    assert_eq!((values(&world), depth(&world)), ([2, 0, 0], (1, 0)));
    assert!(undo_world(&mut world));
    assert_eq!(values(&world), [0, 0, 0]);
}

#[test]
fn a_joined_edit_is_taken_back_alone() {
    let mut world = world();
    edit(&mut world, Set::new("a", 0, 1));
    let join = |world: &mut World| {
        let mut command = Set::new("b", 0, 2);
        command.apply(world);
        world.resource_mut::<UndoStack>().join_top(command.boxed());
    };
    let done = guarded(&mut world, "the request", |world| {
        join(world);
        failing(world)
    });
    assert_eq!(done, Ok(Err("refused".to_owned())));
    assert_eq!((values(&world), depth(&world)), ([1, 0, 0], (1, 0)));
    let done = guarded(&mut world, "the request", |world| {
        join(world);
        Ok::<(), String>(())
    });
    assert_eq!(done, Ok(Ok(())));
    assert_eq!(depth(&world), (1, 0), "one step");
    assert!(undo_world(&mut world));
    assert_eq!(values(&world), [0, 0, 0]);
}

#[test]
fn a_full_history_loses_nothing_to_a_failed_request() {
    let mut world = world();
    for n in 0..UNDO_CAP as i32 {
        edit(&mut world, Set::new("a", n, n + 1));
    }
    assert_eq!(depth(&world), (UNDO_CAP, 0));
    let oldest = world.resource::<UndoStack>().undo_descriptions().pop();
    let done = guarded(&mut world, "the request", |world| {
        edit(world, Set::new("b", 0, 1));
        failing(world)
    });
    assert_eq!(done, Ok(Err("refused".to_owned())));
    assert_eq!(depth(&world), (UNDO_CAP, 0));
    assert_eq!(world.resource::<UndoStack>().undo_descriptions().pop(), oldest);
    let done = guarded(&mut world, "the request", |world| {
        edit(world, Set::new("b", 0, 1));
        Ok::<(), String>(())
    });
    assert_eq!(done, Ok(Ok(())));
    assert_eq!(depth(&world), (UNDO_CAP, 0), "the cap holds after it");
}

#[test]
fn a_panicking_request_takes_back_its_undo_steps() {
    let _lock = crate::crash_reports::tests::lock();
    let mut world = world();
    edit(&mut world, Set::new("a", 0, 1));
    edit(&mut world, Set::new("b", 0, 2));
    guarded(&mut world, "the request", |world| -> Result<(), String> {
        assert!(undo_world(world) && undo_world(world));
        panic!("failed on purpose");
    })
    .expect_err("panicked");
    assert_eq!((values(&world), depth(&world)), ([1, 2, 0], (2, 0)));
}

#[test]
fn an_edit_whose_bookkeeping_panics_is_taken_back() {
    let _lock = crate::crash_reports::tests::lock();
    let mut world = world();
    let failure = guarded(&mut world, "the request", |world| {
        edit(world, Set::new("a", 0, 1).fault(Fault::Bookkeeping));
        Ok::<(), String>(())
    })
    .expect_err("panicked");
    assert!(
        failure.reason.contains("bookkeeping failed on purpose"),
        "{failure}"
    );
    assert_eq!((values(&world), depth(&world)), ([0, 0, 0], (0, 0)));
}

#[test]
fn a_failed_request_leaves_an_open_transaction_with_its_earlier_edits() {
    let mut world = world();
    world
        .resource_mut::<UndoStack>()
        .transaction_begin("Several")
        .expect("begins");
    edit(&mut world, Set::new("a", 0, 1));
    let done = guarded(&mut world, "the request", |world| {
        edit(world, Set::new("b", 0, 2));
        failing(world)
    });
    assert_eq!(done, Ok(Err("refused".to_owned())));
    assert_eq!(values(&world), [1, 0, 0]);
    assert!(
        world
            .resource_mut::<UndoStack>()
            .transaction_commit()
            .expect("open")
    );
    assert_eq!(depth(&world), (1, 0));
    assert!(undo_world(&mut world));
    assert_eq!(values(&world), [0, 0, 0]);
}

#[test]
fn a_read_only_project_refuses_a_command_and_takes_back_an_unnamed_edit() {
    let mut world = world();
    edit(&mut world, Set::new("a", 0, 1));
    let writer = read_only(&mut world, "command-safety-unit-read-only");
    let refused = run_command(&mut world, Set::new("b", 0, 2).boxed()).expect_err("refused");
    assert!(matches!(refused, CommandRefused::ReadOnly(_)), "{refused}");
    let done = guarded_write(&mut world, "the request", |world| {
        edit(world, Set::new("b", 0, 2));
        Ok::<(), String>(())
    });
    assert!(matches!(done, Err(CommandRefused::ReadOnly(_))), "{done:?}");
    assert_eq!((values(&world), depth(&world)), ([1, 0, 0], (1, 0)));
    // A request that only reads is not refused, and its own error is passed on.
    let done = guarded_write(&mut world, "the request", |_| Ok::<i32, String>(7));
    assert_eq!(done, Ok(Ok(7)));
    let done = guarded_write(&mut world, "the request", failing);
    assert_eq!(done, Ok(Err("refused".to_owned())));
    assert!(matches!(
        step_world(&mut world, HistoryDirection::Undo),
        HistoryOutcome::Failed(_)
    ));
    assert_eq!(values(&world), [1, 0, 0]);
    drop(writer);
}

#[test]
fn a_panel_edit_of_a_read_only_project_is_taken_back_at_the_end_of_the_frame() {
    let mut world = world();
    edit(&mut world, Set::new("a", 0, 1));
    let writer = read_only(&mut world, "command-safety-unit-panel");
    revert_read_only_edits(&mut world);
    assert_eq!(values(&world), [1, 0, 0], "an edit from before stays");
    edit(&mut world, Set::new("b", 0, 2));
    revert_read_only_edits(&mut world);
    assert_eq!((values(&world), depth(&world)), ([1, 0, 0], (1, 0)));
    // Without a session the project is writable again.
    world.remove_resource::<ProjectSession>();
    revert_read_only_edits(&mut world);
    edit(&mut world, Set::new("b", 0, 2));
    revert_read_only_edits(&mut world);
    assert_eq!(values(&world), [1, 2, 0]);
    drop(writer);
}

const KIND: &str = "test_document";

fn focus(scope: &HistoryScope) -> FocusedHistory {
    FocusedHistory {
        scopes: vec![scope.clone()],
        path: None,
    }
}

#[test]
fn undo_in_a_document_steps_its_own_newest_edit() {
    let mut world = world();
    let graph = HistoryScope::session(KIND, 1);
    let own = std::slice::from_ref(&graph);
    edit(&mut world, Set::new("a", 0, 1).within(own));
    edit(&mut world, Set::new("a", 1, 2).within(own));
    edit(&mut world, Set::new("b", 0, 5));
    world.resource_mut::<UndoStack>().mark_saved();
    let focus = focus(&graph);

    let step = |world: &mut World, direction| step_in(world, direction, Some(&focus));
    let stepped = |text: &str| HistoryOutcome::Stepped(text.to_owned());
    assert_eq!(step(&mut world, HistoryDirection::Undo), stepped("Set a to 2"));
    assert_eq!(values(&world), [1, 5, 0], "the newer scene edit stays");
    assert!(world.resource::<UndoStack>().is_dirty());
    assert_eq!(step(&mut world, HistoryDirection::Undo), stepped("Set a to 1"));
    assert_eq!(step(&mut world, HistoryDirection::Undo), HistoryOutcome::Nothing);
    assert_eq!((values(&world), depth(&world)), ([0, 5, 0], (1, 2)));

    assert_eq!(step(&mut world, HistoryDirection::Redo), stepped("Set a to 1"));
    assert!(world.resource::<UndoStack>().is_dirty());
    assert_eq!(step(&mut world, HistoryDirection::Redo), stepped("Set a to 2"));
    assert_eq!((values(&world), depth(&world)), ([2, 5, 0], (3, 0)));
    assert!(!world.resource::<UndoStack>().is_dirty(), "as saved again");
    // The whole history still steps, newest first, down to the start.
    while undo_world(&mut world) {}
    assert_eq!(values(&world), [0, 0, 0]);
}

#[test]
fn an_edit_of_a_document_and_the_scene_waits_for_what_is_on_top() {
    let mut world = world();
    let graph = HistoryScope::session(KIND, 1);
    edit(
        &mut world,
        Set::new("a", 0, 1).within(&[graph.clone(), HistoryScope::Project]),
    );
    edit(&mut world, Set::new("b", 0, 5));
    let focus = focus(&graph);
    let blocked = step_in(&mut world, HistoryDirection::Undo, Some(&focus));
    assert!(matches!(blocked, HistoryOutcome::Failed(_)), "{blocked:?}");
    assert_eq!((values(&world), depth(&world)), ([1, 5, 0], (2, 0)));
    assert!(undo_world(&mut world));
    assert!(matches!(
        step_in(&mut world, HistoryDirection::Undo, Some(&focus)),
        HistoryOutcome::Stepped(_)
    ));
    assert_eq!(values(&world), [0, 0, 0]);
}

#[test]
fn a_document_step_that_panics_keeps_every_entry_in_place() {
    let _lock = crate::crash_reports::tests::lock();
    let mut world = world();
    let graph = HistoryScope::session(KIND, 1);
    edit(
        &mut world,
        Set::new("a", 0, 1)
            .within(std::slice::from_ref(&graph))
            .fault(Fault::Revert),
    );
    edit(&mut world, Set::new("b", 0, 5));
    let before = world.resource::<UndoStack>().undo_descriptions();
    let failed = step_in(&mut world, HistoryDirection::Undo, Some(&focus(&graph)));
    assert!(matches!(failed, HistoryOutcome::Failed(_)), "{failed:?}");
    assert_eq!(values(&world), [1, 5, 0]);
    assert_eq!(world.resource::<UndoStack>().undo_descriptions(), before);
}

#[test]
fn pending_text_is_stored_once_as_its_own_step() {
    let mut world = world();
    let field = egui::Id::new("field");
    edit(&mut world, Set::new("a", 0, 1).merging());
    assert!(!pending_text::flush(&mut world), "nothing is being typed");
    // Every frame notes the draft again; the newest note counts.
    for value in [2, 3] {
        pending_text::note(&mut world, field, move |world| {
            edit(world, Set::new("a", 1, value).merging());
        });
    }
    assert!(pending_text::flush(&mut world));
    assert!(!pending_text::flush(&mut world));
    edit(&mut world, Set::new("a", 3, 4).merging());
    assert_eq!((values(&world), depth(&world)), ([4, 0, 0], (3, 0)));
    assert!(undo_world(&mut world));
    assert_eq!(values(&world), [3, 0, 0], "the command comes off first");
    assert!(undo_world(&mut world));
    assert_eq!(values(&world), [1, 0, 0], "then the typing");
}

#[test]
fn pending_text_that_cannot_be_stored_changes_nothing() {
    let _lock = crate::crash_reports::tests::lock();
    let mut world = world();
    pending_text::note(&mut world, egui::Id::new("field"), |world| {
        edit(world, Set::new("a", 0, 1).fault(Fault::Bookkeeping));
    });
    assert!(pending_text::flush(&mut world));
    assert_eq!((values(&world), depth(&world)), ([0, 0, 0], (0, 0)));
}

/// An edit that changes nothing records no step in a request either, whether or not the newest
/// step could have taken it.
#[test]
fn an_edit_that_changes_nothing_leaves_the_history_after_a_request() {
    for continues in [false, true] {
        let mut world = world();
        let start = Set::new("a", 0, 1);
        edit(&mut world, if continues { start.merging() } else { start });
        world.resource_mut::<UndoStack>().mark_saved();
        world.resource_mut::<UndoStack>().sealed = false;
        let done = guarded(&mut world, "the request", |world| {
            edit(world, Set::new("b", 0, 0).merging());
            Ok::<(), String>(())
        });
        assert_eq!(done, Ok(Ok(())));
        assert_eq!((values(&world), depth(&world)), ([1, 0, 0], (1, 0)));
        assert!(!world.resource::<UndoStack>().is_dirty(), "as saved as before");
    }
    // The redo branch stays as well.
    let mut world = world();
    edit(&mut world, Set::new("a", 0, 1));
    assert!(undo_world(&mut world));
    let done = guarded(&mut world, "the request", |world| {
        edit(world, Set::new("b", 0, 0));
        Ok::<(), String>(())
    });
    assert_eq!((done, depth(&world)), (Ok(Ok(())), (0, 1)));
}

/// Wraps an edit the way a co-editing commit of `author` arrives.
fn shared(command: Set, author: u64, remote: bool) -> CollabCommand {
    CollabCommand::new(
        command.boxed(),
        CollabOrigin {
            author,
            author_name: format!("Author {author}"),
            color_slot: 0,
            remote,
            seq: None,
            request_id: None,
            affected: Vec::new(),
            undoable: true,
        },
    )
}

/// Another participant's scene edit on top blocks the undo of the scene, not that of a document.
#[test]
fn a_remote_edit_on_top_does_not_block_the_undo_of_a_document() {
    let mut world = world();
    let graph = HistoryScope::session(KIND, 1);
    edit(
        &mut world,
        Set::new("a", 0, 1).within(std::slice::from_ref(&graph)),
    );
    apply_and_push(&mut world, shared(Set::new("b", 0, 5), 2, true));
    let blocked = step_world(&mut world, HistoryDirection::Undo);
    assert!(matches!(blocked, HistoryOutcome::Failed(_)), "{blocked:?}");
    assert_eq!(values(&world), [1, 5, 0]);
    let focus = focus(&graph);
    let own = step_in(&mut world, HistoryDirection::Undo, Some(&focus));
    assert_eq!(own, HistoryOutcome::Stepped("Set a to 1".to_owned()));
    assert_eq!(values(&world), [0, 5, 0], "the shared edit stays");
}

/// A shared edit keeps the documents and the all-or-nothing step of the edit it wraps.
#[test]
fn a_shared_edit_keeps_the_scopes_and_the_rollback_of_its_command() {
    let mut world = world();
    let graph = HistoryScope::session(KIND, 1);
    let command = shared(Set::new("a", 0, 1).within(std::slice::from_ref(&graph)), 1, false);
    assert_eq!(command.scopes(), vec![graph]);
    let _lock = crate::crash_reports::tests::lock();
    let mut failing = shared(Set::new("a", 0, 1).fault(Fault::Apply), 1, false);
    assert!(failing.try_apply(&mut world).is_err());
    assert_eq!(values(&world), [0, 0, 0]);
}
