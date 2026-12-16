// SPDX-License-Identifier: MPL-2.0
//! The `editor.tag_*` agent methods. Guide: `book/agents/tag-manager.md`.

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use super::model::{self, TagNode};
use super::ops::{self, FileEditResult, OpError};

/// An `editor.tag_*` method handler.
pub type Handler = fn(&mut World, &Value) -> Result<Value, RpcError>;

fn rpc(e: &OpError) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        e.code,
        e.message.clone(),
        "see book/agents/tag-manager.md for the error codes",
    )
}

fn req_str<'a>(params: &'a Value, key: &str) -> Result<&'a str, RpcError> {
    match params.get(key) {
        Some(Value::String(text)) => Ok(text.as_str()),
        None | Some(Value::Null) => Err(RpcError::invalid_params(format!("`{key}` is required"))),
        Some(_) => Err(RpcError::wrong_type(key, "string")),
    }
}

fn opt_str<'a>(params: &'a Value, key: &str) -> Result<Option<&'a str>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.as_str())),
        Some(_) => Err(RpcError::wrong_type(key, "string")),
    }
}

fn root(world: &World) -> Result<std::path::PathBuf, RpcError> {
    world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|p| p.root.clone())
        .ok_or_else(|| {
            RpcError::new(
                INVALID_PARAMS,
                "no_project",
                "no project is open",
                "start the editor with --project <dir>",
            )
        })
}

fn undo_depth(world: &World) -> usize {
    world
        .get_resource::<crate::command::UndoStack>()
        .map_or(0, crate::command::UndoStack::undo_depth)
}

fn node_json(node: &TagNode) -> Value {
    json!({
        "name": node.name,
        "implicit": node.implicit(),
        "duplicate": node.duplicate(),
        "comment": node.comment(),
        "sources": node.sources,
    })
}

fn edit_json(world: &World, result: &FileEditResult) -> Value {
    json!({
        "files": result.files,
        "comments_dropped": result.comments_dropped,
        "skipped": result.skipped,
        "entities": result.entities,
        "renamed": result.renamed,
        "removed": result.removed,
        "undo_depth": undo_depth(world),
    })
}

/// `editor.tag_tree`.
fn tag_tree(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let prefix = opt_str(params, "prefix")?;
    let search = opt_str(params, "search")?.unwrap_or("");
    let root = root(world)?;
    let tree = super::tree_now(&root);
    let tags: Vec<Value> = tree
        .search(search)
        .into_iter()
        .filter(|node| prefix.is_none_or(|p| model::in_branch(&node.name, p)))
        .map(node_json)
        .collect();
    let tables: Vec<Value> = tree
        .tables
        .iter()
        .map(|t| json!({ "file": t.file, "ok": t.table.is_ok() }))
        .collect();
    let duplicates: Vec<&str> = tree.duplicates().into_iter().map(|n| n.name.as_str()).collect();
    let redirects: Vec<&model::TagRedirect> = tree.redirects.values().collect();
    Ok(json!({
        "count": tags.len(),
        "tags": tags,
        "tables": tables,
        "redirects": redirects,
        "duplicates": duplicates,
        "problems": tree.problems,
    }))
}

/// `editor.tag_add`.
fn tag_add(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let name = req_str(params, "name")?;
    let file = opt_str(params, "file")?;
    let comment = opt_str(params, "comment")?.unwrap_or("");
    let root = root(world)?;
    let tree = super::tree_now(&root);
    let result = ops::add_tag(world, &tree, name, file, comment).map_err(|e| rpc(&e))?;
    Ok(json!({ "name": name, "result": edit_json(world, &result) }))
}

/// `editor.tag_rename`.
fn tag_rename(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let name = req_str(params, "name")?;
    let new_name = req_str(params, "new_name")?;
    let redirect = crate::data_panels::opt_bool(params, "redirect")?.unwrap_or(true);
    let fix_references = crate::data_panels::opt_bool(params, "fix_references")?.unwrap_or(true);
    let root = root(world)?;
    let tree = super::tree_now(&root);
    // Refuse a bad rename before walking the project for references.
    model::plan_rename(&tree, name, new_name, redirect).map_err(|e| rpc(&e.into()))?;
    let references = if fix_references {
        model::plan_references(&root, name, new_name)
    } else {
        Vec::new()
    };
    let result = ops::rename_tag(world, &tree, name, new_name, redirect, references).map_err(|e| rpc(&e))?;
    Ok(json!({ "name": name, "new_name": new_name, "result": edit_json(world, &result) }))
}

/// `editor.tag_delete`.
fn tag_delete(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let name = req_str(params, "name")?;
    let force = crate::data_panels::opt_bool(params, "force")?.unwrap_or(false);
    let root = root(world)?;
    let tree = super::tree_now(&root);
    if !tree.is_declared(name) {
        return Err(rpc(&model::TagEditError::Missing(name.to_owned()).into()));
    }
    let usages = model::find_usages(&root, name);
    let entities = ops::entity_usages(world, name);
    if !force && (!usages.is_empty() || !entities.is_empty()) {
        return Err(RpcError::new(
            INVALID_PARAMS,
            "tag_in_use",
            format!(
                "tag `{name}` is used {} time(s) in data files and by {} level entit(ies)",
                usages.len(),
                entities.len()
            ),
            "call editor.tag_usages to see them, rename instead, or pass force: true",
        ));
    }
    let result = ops::delete_tag(world, &tree, name).map_err(|e| rpc(&e))?;
    Ok(json!({ "name": name, "file_usages": usages.len(), "result": edit_json(world, &result) }))
}

/// `editor.tag_comment`.
fn tag_comment(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let name = req_str(params, "name")?;
    let comment = req_str(params, "comment")?;
    let file = opt_str(params, "file")?;
    let root = root(world)?;
    let tree = super::tree_now(&root);
    let result = ops::comment_tag(world, &tree, name, file, comment).map_err(|e| rpc(&e))?;
    Ok(json!({ "name": name, "comment": comment, "result": edit_json(world, &result) }))
}

/// `editor.tag_usages`.
fn tag_usages(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let name = req_str(params, "name")?;
    model::check_name(name).map_err(|e| rpc(&e.into()))?;
    let root = root(world)?;
    let usages = model::find_usages(&root, name);
    let entities: Vec<Value> = ops::entity_usages(world, name)
        .into_iter()
        .map(|(entity, tags)| json!({ "entity": entity, "tags": tags }))
        .collect();
    Ok(json!({
        "name": name,
        "truncated": usages.len() >= model::MAX_USAGES,
        "files": usages,
        "entities": entities,
    }))
}

/// `editor.tag_pick`.
fn tag_pick(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entity = crate::gameplay_panel::entity_param(params, "entity")?
        .ok_or_else(|| RpcError::invalid_params("`entity` is required"))?;
    let tag = req_str(params, "tag")?;
    let remove = crate::data_panels::opt_bool(params, "remove")?.unwrap_or(false);
    let root = root(world)?;
    let tree = super::tree_now(&root);
    let entity = crate::command::resolve_entity(world, entity.to_bits()).unwrap_or(entity);
    let tags = ops::pick_tag(world, &tree, entity, tag, remove).map_err(|e| rpc(&e))?;
    Ok(json!({ "entity": entity.to_bits(), "tags": tags, "undo_depth": undo_depth(world) }))
}

/// `editor.tag_unknown`.
fn tag_unknown(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let root = root(world)?;
    let tree = super::tree_now(&root);
    let found = ops::find_unknown(world, &tree);
    Ok(json!({ "tables": tree.tables.len(), "count": found.len(), "entities": found }))
}

/// `editor.tag_cleanup`.
fn tag_cleanup(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let root = root(world)?;
    let tree = super::tree_now(&root);
    let found = ops::cleanup_unknown(world, &tree).map_err(|e| rpc(&e))?;
    Ok(json!({ "count": found.len(), "entities": found, "undo_depth": undo_depth(world) }))
}

const NAME: ParamSchema = ParamSchema {
    name: "name",
    kind: "string",
    required: true,
    description: "The full dotted tag name, e.g. \"Combat.Damage.Fire\".",
};

/// The tag manager's agent methods.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.tag_tree",
                tool: "tag_tree",
                description: "Every gameplay tag the project's *.tags.ron tables declare, merged into one tree: each tag with its source tables and comments, `implicit` for a parent no table declares, `duplicate` for a tag two tables declare; plus the tables, the redirects (renamed tags) and table problems. Refusals: no_project.",
                params: &[
                    ParamSchema {
                        name: "prefix",
                        kind: "string",
                        required: false,
                        description: "Only this tag and the tags below it.",
                    },
                    ParamSchema {
                        name: "search",
                        kind: "string",
                        required: false,
                        description: "Only tags whose name contains this text (case-insensitive).",
                    },
                ],
                result: "{ count, tags: [{ name, implicit, duplicate, comment, sources: [{ file, comment }] }], tables: [{ file, ok }], redirects: [{ from, to, file }], duplicates, problems: [{ file, message }] }",
                mutating: false,
                permission: Permission::Read,
            },
            tag_tree as Handler,
        ),
        (
            MethodSchema {
                name: "editor.tag_add",
                tool: "tag_add",
                description: "Declare a tag (a child of its dotted parent) in a *.tags.ron table: `file`, else the table of its nearest declared relative, else the project's first table, else assets/game.tags.ron. The table is rewritten (its // comments are dropped; descriptions stay). One undo step. Refusals: bad_tag_name, tag_exists, bad_tag_file, bad_tag_comment, tag_table_invalid, tag_io, no_project.",
                params: &[
                    NAME,
                    ParamSchema {
                        name: "file",
                        kind: "string",
                        required: false,
                        description: "Project-relative *.tags.ron path; created when missing.",
                    },
                    ParamSchema {
                        name: "comment",
                        kind: "string",
                        required: false,
                        description: "The tag's description (its tooltip).",
                    },
                ],
                result: "{ name, result: { files, comments_dropped, skipped, entities, renamed, removed, undo_depth } }",
                mutating: true,
                permission: Permission::EditScene,
            },
            tag_add as Handler,
        ),
        (
            MethodSchema {
                name: "editor.tag_rename",
                tool: "tag_rename",
                description: "Rename a tag and every tag below it in every table. With `redirect` (default true) each old name stays as a redirect, so saved data that names it loads as the new tag. With `fix_references` (default true) quoted references in the project's other .ron files are rewritten as text (comments survive). Level entities holding the tags take the new names. One undo step. Refusals: bad_tag_name, tag_missing, tag_exists, tag_table_invalid, tag_io, no_project.",
                params: &[
                    NAME,
                    ParamSchema {
                        name: "new_name",
                        kind: "string",
                        required: true,
                        description: "The new full name; not inside the old name's branch.",
                    },
                    ParamSchema {
                        name: "redirect",
                        kind: "boolean",
                        required: false,
                        description: "Leave a redirect from every old name (default true).",
                    },
                    ParamSchema {
                        name: "fix_references",
                        kind: "boolean",
                        required: false,
                        description: "Rewrite quoted references in the project's .ron data files (default true).",
                    },
                ],
                result: "{ name, new_name, result: { files, comments_dropped, skipped, entities, renamed: [[old, new]], removed, undo_depth } }",
                mutating: true,
                permission: Permission::EditScene,
            },
            tag_rename as Handler,
        ),
        (
            MethodSchema {
                name: "editor.tag_delete",
                tool: "tag_delete",
                description: "Delete a tag and every tag below it from every table, with the redirects that lead to them. Refused while the project's .ron data files or level entities use them unless `force`; a forced delete also removes them from level entities (data files keep them, and they load as unknown tags). One undo step. Refusals: tag_missing, tag_in_use, tag_table_invalid, tag_io, no_project.",
                params: &[
                    NAME,
                    ParamSchema {
                        name: "force",
                        kind: "boolean",
                        required: false,
                        description: "Delete even when the tag is used (default false).",
                    },
                ],
                result: "{ name, file_usages, result: { files, comments_dropped, skipped, entities, renamed, removed, undo_depth } }",
                mutating: true,
                permission: Permission::EditScene,
            },
            tag_delete as Handler,
        ),
        (
            MethodSchema {
                name: "editor.tag_comment",
                tool: "tag_comment",
                description: "Set a tag's description (the tree's tooltip) in its table; an implicit parent becomes an explicit declaration. One undo step. Refusals: tag_missing, bad_tag_file, bad_tag_comment, tag_table_invalid, tag_io, no_project.",
                params: &[
                    NAME,
                    ParamSchema {
                        name: "comment",
                        kind: "string",
                        required: true,
                        description: "The new description; empty clears it.",
                    },
                    ParamSchema {
                        name: "file",
                        kind: "string",
                        required: false,
                        description: "Which declaring table to edit when the tag is declared twice (default the first).",
                    },
                ],
                result: "{ name, comment, result: { files, comments_dropped, skipped, entities, renamed, removed, undo_depth } }",
                mutating: true,
                permission: Permission::EditScene,
            },
            tag_comment as Handler,
        ),
        (
            MethodSchema {
                name: "editor.tag_usages",
                tool: "tag_usages",
                description: "Where a tag (or a tag below it) is used: quoted names in the project's .ron data files (tag tables excluded; at most 2000, `truncated` past that) and level entities whose TagContainer holds one. Refusals: bad_tag_name, no_project.",
                params: &[NAME],
                result: "{ name, truncated, files: [{ file, line, name }], entities: [{ entity, tags }] }",
                mutating: false,
                permission: Permission::Read,
            },
            tag_usages as Handler,
        ),
        (
            MethodSchema {
                name: "editor.tag_pick",
                tool: "tag_pick",
                description: "Add a declared tag to an entity's TagContainer (adding the component when missing), as the inspector's tag picker does; a redirected old name stores its target. With `remove`, take a held tag off. One undo step. Refusals: undeclared_tag, bad_tag_name, entity_not_found, no_project.",
                params: &[
                    ParamSchema {
                        name: "entity",
                        kind: "integer",
                        required: true,
                        description: "The entity id.",
                    },
                    ParamSchema {
                        name: "tag",
                        kind: "string",
                        required: true,
                        description: "The tag name.",
                    },
                    ParamSchema {
                        name: "remove",
                        kind: "boolean",
                        required: false,
                        description: "Remove the tag instead of adding it (default false).",
                    },
                ],
                result: "{ entity, tags, undo_depth }",
                mutating: true,
                permission: Permission::EditScene,
            },
            tag_pick as Handler,
        ),
        (
            MethodSchema {
                name: "editor.tag_unknown",
                tool: "tag_unknown",
                description: "Level entities whose TagContainer holds tags no table declares (`unknown`) or old names a redirect renames (`redirected`). Refusals: no_project.",
                params: &[],
                result: "{ tables, count, entities: [{ entity, unknown, redirected: [[old, new]] }] }",
                mutating: false,
                permission: Permission::Read,
            },
            tag_unknown as Handler,
        ),
        (
            MethodSchema {
                name: "editor.tag_cleanup",
                tool: "tag_cleanup",
                description: "Remove every unknown tag from level entities and replace redirected old names with their new names, as one undo step. Refusals: no_tag_tables (the project has no tag tables, so every tag would be removed), tag_table_invalid, no_project.",
                params: &[],
                result: "{ count, entities: [{ entity, unknown, redirected }], undo_depth }",
                mutating: true,
                permission: Permission::EditScene,
            },
            tag_cleanup as Handler,
        ),
    ]
}
