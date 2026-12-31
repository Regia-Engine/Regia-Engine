// SPDX-License-Identifier: MPL-2.0
//! The tag edits as the panel and the agent methods run them: plan, write, and push one undo
//! step. Every edit that also changes level entities groups the file and entity entries so one
//! Ctrl+Z restores both.

use std::collections::BTreeSet;

use regia_ecs::prelude::*;
use regia_framework::tags::{TagContainer, validate_tag_name};

use super::command::{SetEntityTags, TagFileEdit, held_names, push_undo, write_all};
use super::model::{self, FileChange, TagEditError, TagTree, in_branch, moved};
use crate::command::{CommandGroup, EditorCommand};

/// A refused or failed tag edit: an agent error code and a message for the panel or the agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpError {
    /// The agent error code (lowercase ascii, digits and `_`).
    pub code: &'static str,
    /// What went wrong.
    pub message: String,
}

impl OpError {
    /// An error with a code.
    #[must_use]
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl From<TagEditError> for OpError {
    fn from(e: TagEditError) -> Self {
        Self::new(e.code(), e.to_string())
    }
}

impl std::fmt::Display for OpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.message, self.code)
    }
}

/// What a table edit wrote.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileEditResult {
    /// Project-relative paths written, in write order.
    pub files: Vec<String>,
    /// Tables whose `//` comments the rewrite dropped (the table writer keeps descriptions only).
    pub comments_dropped: Vec<String>,
    /// Tables that do not parse and were left alone.
    pub skipped: Vec<String>,
    /// Level entities whose tags changed.
    pub entities: Vec<u64>,
    /// Names moved by a rename, `(old, new)`.
    pub renamed: Vec<(String, String)>,
    /// Names removed by a delete.
    pub removed: Vec<String>,
}

/// Whether a table text holds a `//` comment outside string literals.
fn has_line_comment(text: &str) -> bool {
    text.lines().any(|line| {
        let mut in_string = false;
        let mut escaped = false;
        let mut previous = '\0';
        for c in line.chars() {
            if in_string {
                match c {
                    '\\' if !escaped => escaped = true,
                    '"' if !escaped => in_string = false,
                    _ => escaped = false,
                }
            } else if c == '"' {
                in_string = true;
            } else if c == '/' && previous == '/' {
                return true;
            }
            previous = c;
        }
        false
    })
}

fn summarize(changes: &[FileChange]) -> (Vec<String>, Vec<String>) {
    let files = changes.iter().map(|c| c.file.clone()).collect();
    let dropped = changes
        .iter()
        .filter(|c| c.file.ends_with(model::TAGS_SUFFIX))
        .filter(|c| c.before.as_deref().is_some_and(has_line_comment))
        .map(|c| c.file.clone())
        .collect();
    (files, dropped)
}

type EntityTagChange = (u64, Option<Vec<String>>, Option<Vec<String>>);
type CommitResult = (Vec<String>, Vec<String>, Vec<u64>);

/// Writes `changes`, applies the entity edits, and pushes one undo step.
fn commit(
    world: &mut World,
    label: &str,
    changes: Vec<FileChange>,
    entities: Vec<EntityTagChange>,
) -> Result<CommitResult, OpError> {
    if changes.is_empty() && entities.is_empty() {
        return Ok((Vec::new(), Vec::new(), Vec::new()));
    }
    write_all(&changes).map_err(|e| OpError::new("tag_io", e))?;
    let (files, dropped) = summarize(&changes);
    let mut group = CommandGroup::new(label);
    if !changes.is_empty() {
        group.push(Box::new(TagFileEdit::new(label, changes)));
    }
    let mut touched = Vec::new();
    for (bits, before, after) in entities {
        let entry = SetEntityTags::new(bits, before, after);
        crate::command::apply_next(world, &mut group.commands, Box::new(entry));
        touched.push(bits);
    }
    let command: Box<dyn EditorCommand> = match group.commands.len() {
        1 => group.commands.remove(0),
        _ => Box::new(group),
    };
    push_undo(world, command);
    Ok((files, dropped, touched))
}

/// Declares `name` in `file` (default: its branch's table) with `comment`. One undo step.
///
/// # Errors
/// The plan's refusals ([`TagEditError::code`]) and `tag_io`.
pub fn add_tag(
    world: &mut World,
    tree: &TagTree,
    name: &str,
    file: Option<&str>,
    comment: &str,
) -> Result<FileEditResult, OpError> {
    let changes = model::plan_add(tree, name, file, comment)?;
    let (files, comments_dropped, _) = commit(world, &format!("Add tag {name}"), changes, Vec::new())?;
    Ok(FileEditResult {
        files,
        comments_dropped,
        ..FileEditResult::default()
    })
}

/// Sets the description of `name`. One undo step.
///
/// # Errors
/// The plan's refusals and `tag_io`.
pub fn comment_tag(
    world: &mut World,
    tree: &TagTree,
    name: &str,
    file: Option<&str>,
    comment: &str,
) -> Result<FileEditResult, OpError> {
    let changes = model::plan_comment(tree, name, file, comment)?;
    let (files, comments_dropped, _) =
        commit(world, &format!("Edit tag comment {name}"), changes, Vec::new())?;
    Ok(FileEditResult {
        files,
        comments_dropped,
        ..FileEditResult::default()
    })
}

/// Every level entity holding a tag in `name`'s branch: `(entity bits, its names)`.
#[must_use]
pub fn entity_usages(world: &mut World, name: &str) -> Vec<(u64, Vec<String>)> {
    let mut query = world.query::<(Entity, &TagContainer)>();
    let mut out: Vec<(u64, Vec<String>)> = query
        .iter(world)
        .filter(|(_, tags)| tags.iter().any(|tag| in_branch(tag.name(), name)))
        .map(|(entity, tags)| {
            (
                entity.to_bits(),
                tags.names().into_iter().map(str::to_owned).collect(),
            )
        })
        .collect();
    out.sort();
    out
}

/// Renames `old` (and its branch) to `new` in every table, leaving redirects when `redirect`,
/// rewrites the quoted references in `references` (from [`model::plan_references`], computed off
/// the UI thread) and the tags of level entities. One undo step.
///
/// # Errors
/// The plan's refusals and `tag_io`.
pub fn rename_tag(
    world: &mut World,
    tree: &TagTree,
    old: &str,
    new: &str,
    redirect: bool,
    references: Vec<FileChange>,
) -> Result<FileEditResult, OpError> {
    let plan = model::plan_rename(tree, old, new, redirect)?;
    let mut changes = plan.changes;
    let tables: BTreeSet<String> = changes.iter().map(|c| c.file.clone()).collect();
    changes.extend(references.into_iter().filter(|c| !tables.contains(&c.file)));
    let mut entities = Vec::new();
    for (bits, names) in entity_usages(world, old) {
        let after: Vec<String> = names
            .iter()
            .map(|n| moved(n, old, new).unwrap_or_else(|| n.clone()))
            .collect();
        entities.push((bits, Some(names), Some(after)));
    }
    let (files, comments_dropped, touched) =
        commit(world, &format!("Rename tag {old} to {new}"), changes, entities)?;
    Ok(FileEditResult {
        files,
        comments_dropped,
        skipped: plan.skipped,
        entities: touched,
        renamed: plan.renamed,
        ..FileEditResult::default()
    })
}

/// Deletes `name` and its branch from every table, and removes those tags from level entities.
/// Usages in data files stay and load as unknown tags. One undo step.
///
/// # Errors
/// The plan's refusals and `tag_io`.
pub fn delete_tag(world: &mut World, tree: &TagTree, name: &str) -> Result<FileEditResult, OpError> {
    let plan = model::plan_delete(tree, name)?;
    let mut entities = Vec::new();
    for (bits, names) in entity_usages(world, name) {
        let after: Vec<String> = names.iter().filter(|n| !in_branch(n, name)).cloned().collect();
        entities.push((bits, Some(names), Some(after)));
    }
    let (files, comments_dropped, touched) =
        commit(world, &format!("Delete tag {name}"), plan.changes, entities)?;
    Ok(FileEditResult {
        files,
        comments_dropped,
        skipped: plan.skipped,
        entities: touched,
        removed: plan.removed,
        ..FileEditResult::default()
    })
}

/// The declared name a picker stores for `name`: itself, or a redirect's target.
///
/// # Errors
/// `bad_tag_name` for an invalid name, `undeclared_tag` for a name no table declares.
pub fn check_pick<'a>(tree: &'a TagTree, name: &'a str) -> Result<&'a str, OpError> {
    validate_tag_name(name).map_err(|e| OpError::new("bad_tag_name", e.to_string()))?;
    tree.resolve(name).ok_or_else(|| {
        OpError::new(
            "undeclared_tag",
            format!("tag `{name}` is not declared in a *.tags.ron table"),
        )
    })
}

/// Adds `name` to (or, with `remove`, removes it from) the container of `entity`. Adding refuses
/// an undeclared tag; removing takes any held name. One undo step; returns the names now held.
///
/// # Errors
/// `entity_not_found`, `bad_tag_name`, `undeclared_tag`.
pub fn pick_tag(
    world: &mut World,
    tree: &TagTree,
    entity: Entity,
    name: &str,
    remove: bool,
) -> Result<Vec<String>, OpError> {
    if world.get_entity(entity).is_err() {
        return Err(OpError::new(
            "entity_not_found",
            format!("no entity {}", entity.to_bits()),
        ));
    }
    let before = held_names(world, entity);
    let mut after = before.clone().unwrap_or_default();
    if remove {
        after.retain(|held| held != name);
    } else {
        let name = check_pick(tree, name)?;
        if !after.iter().any(|held| held == name) {
            after.push(name.to_owned());
            after.sort();
        }
    }
    if before.as_ref() == Some(&after) || (before.is_none() && after.is_empty() && remove) {
        return Ok(after);
    }
    commit(
        world,
        "Edit tags",
        Vec::new(),
        vec![(entity.to_bits(), before, Some(after.clone()))],
    )?;
    Ok(after)
}

/// A level entity holding tags no table declares, or old names a redirect renames.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct UnknownTags {
    /// Entity bits.
    pub entity: u64,
    /// Held names that no table declares and no redirect names.
    pub unknown: Vec<String>,
    /// Held old names and the names their redirects lead to.
    pub redirected: Vec<(String, String)>,
}

/// Every level entity with unknown or redirected tags, sorted by entity.
#[must_use]
pub fn find_unknown(world: &mut World, tree: &TagTree) -> Vec<UnknownTags> {
    let _span = tracing::info_span!(target: "regia_editor", "tag_find_unknown").entered();
    let mut query = world.query::<(Entity, &TagContainer)>();
    let mut out = Vec::new();
    for (entity, tags) in query.iter(world) {
        let mut found = UnknownTags {
            entity: entity.to_bits(),
            unknown: Vec::new(),
            redirected: Vec::new(),
        };
        for tag in tags.iter() {
            let name = tag.name();
            if tree.is_declared(name) {
                continue;
            }
            match tree.resolve(name) {
                Some(to) => found.redirected.push((name.to_owned(), to.to_owned())),
                None => found.unknown.push(name.to_owned()),
            }
        }
        if !found.unknown.is_empty() || !found.redirected.is_empty() {
            out.push(found);
        }
    }
    out.sort_by_key(|f| f.entity);
    out
}

/// Removes every unknown tag from level entities and replaces redirected old names with their
/// targets, as one undo step. Refuses when the project has no tag table (every tag would be
/// unknown).
///
/// # Errors
/// `no_tag_tables` or `tag_table_invalid`.
pub fn cleanup_unknown(world: &mut World, tree: &TagTree) -> Result<Vec<UnknownTags>, OpError> {
    if tree.tables.is_empty() {
        return Err(OpError::new(
            "no_tag_tables",
            "the project has no *.tags.ron table, so every tag is unknown; add a table first",
        ));
    }
    for table in &tree.tables {
        if let Err(message) = &table.table {
            return Err(TagEditError::TableInvalid {
                file: table.file.clone(),
                message: message.clone(),
            }
            .into());
        }
    }
    let found = find_unknown(world, tree);
    let mut entities = Vec::new();
    for item in &found {
        let Some(entity) = crate::command::resolve_entity(world, item.entity) else {
            continue;
        };
        let Some(before) = held_names(world, entity) else {
            continue;
        };
        let mut after: Vec<String> = before
            .iter()
            .filter(|n| !item.unknown.contains(n))
            .map(|n| {
                item.redirected
                    .iter()
                    .find(|(from, _)| from == n)
                    .map_or_else(|| n.clone(), |(_, to)| to.clone())
            })
            .collect();
        after.sort();
        after.dedup();
        entities.push((item.entity, Some(before), Some(after)));
    }
    commit(world, "Clean up unknown tags", Vec::new(), entities)?;
    Ok(found)
}
