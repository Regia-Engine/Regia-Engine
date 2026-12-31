// SPDX-License-Identifier: MIT
// Portions ported from Godot (https://github.com/godotengine/godot, commit ed1daf0bf001b61586d9930840f2f1394092c079),
// editor/doc/editor_help_search.cpp (the term match and the best-match score) and editor/doc/editor_help.cpp
// (the in-page match count and the current-match wrap).
// Copyright (c) 2014-present Godot Engine contributors (see AUTHORS.md).
// Copyright (c) 2007-2014 Juan Linietsky, Ariel Manzur.
// MIT licence (see docs/ported-sources.toml):
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software
// and associated documentation files (the "Software"), to deal in the Software without restriction,
// including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so,
// subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or substantial
// portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT
// LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN
// NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY,
// WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
// SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
//! The API reference viewer's model (HLP-05, ADR-13556, `book/agents/api-reference.md`): an
//! index of the scripting API and the agent API, a search grouped by kind, an in-page find with a
//! match count, deprecated and experimental badges, and the example a Copy button puts on the
//! clipboard.
//!
//! The index is built only from what is compiled into the editor, so the reference works offline:
//!
//! - **Agent methods**: the built-in protocol methods ([`regia_agent::schema::METHODS`]) and the
//!   editor's extension methods, with their parameters, result, permission and (for built-in
//!   methods) the errors, cost and example from [`regia_agent::contract`]. A method without a
//!   contract example gets one built from its required parameters. A method's lifecycle flag
//!   (`deprecated` or `experimental`) is that entry's badge, the same two words reflected items use.
//! - **Reflected types** from the editor's [`AppTypeRegistry`]: components, resources and other
//!   named types, their fields and enum variants, their doc comments, and the
//!   [`EditorStatus`] attribute as a badge.
//! - **The Lua mod API** ([`LUA_API`]): the `regia` table, the entity and vector methods and the
//!   optional hooks a mod defines, each with a signature, a summary and an example.
//!
//! [`SearchRunner`] searches the index a bounded number of entries per [`SearchRunner::step`], so
//! a panel can spread a search over frames; [`search`] runs one to the end. A query's words must
//! all appear in an entry's name, or all in one of its keywords; `.word` matches names that begin
//! with `word`, `word(` names that end with it and `.word(` the exact name. The best match favors
//! a hit near the start of a short name.
//!
//! [`PageFind`] counts the case-insensitive, non-overlapping matches of a text in the open page
//! and steps a current match that wraps at both ends.
//!
//! [`ApiReference`] is the panel's view state (open, query, kind filter, open page, find, a
//! pending copy). None of it is a document edit: nothing goes on the undo stack.
//!
//! Agent methods: `editor.api_reference`, `editor.api_reference_search`,
//! `editor.api_reference_entry`, `editor.api_reference_find` and `editor.api_reference_copy`.

use std::ops::Range;
use std::sync::Arc;

use regia_agent::protocol::{NOT_FOUND, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::attrs::{EditorAttrs, EditorStatus};
use regia_ecs::describe::{FieldDescription, TypeDescription, TypeShape, describe_registration};
use regia_ecs::prelude::*;
use regia_ecs::reflect::AppTypeRegistry;
use serde_json::{Map, Value, json};

use crate::viewport_agent::Handler;

/// The longest find text, in chars; longer text is cut.
pub const MAX_FIND_CHARS: usize = 256;
/// The longest search query, in chars; longer text is cut.
pub const MAX_QUERY_CHARS: usize = 256;
/// The default number of hits `editor.api_reference_search` returns.
pub const DEFAULT_SEARCH_LIMIT: usize = 50;
/// The most hits one `editor.api_reference_search` returns.
pub const MAX_SEARCH_LIMIT: usize = 1000;
/// The hits `editor.api_reference` lists from the panel's search.
const STATE_RESULT_LIMIT: usize = 100;
/// The longest summary in a hit, in chars.
const HIT_SUMMARY_CHARS: usize = 200;

// ---------------------------------------------------------------------------------------------
// Entries

/// What an index entry documents. The order is the order of the search's groups.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EntryKind {
    /// A JSON-RPC method of the agent protocol (built-in or editor).
    AgentMethod,
    /// A reflected component.
    Component,
    /// A reflected resource.
    Resource,
    /// Another reflected named type.
    Type,
    /// A field of a reflected struct, tuple struct or enum variant.
    Field,
    /// A variant of a reflected enum.
    Variant,
    /// A function a Lua mod calls.
    LuaFunction,
    /// A value a Lua mod reads (or sets).
    LuaField,
    /// A method of a Lua entity handle or vector.
    LuaMethod,
    /// An optional global function the host calls in a Lua mod.
    LuaHook,
}

impl EntryKind {
    /// Every kind, in group order.
    pub const ALL: [EntryKind; 10] = [
        EntryKind::AgentMethod,
        EntryKind::Component,
        EntryKind::Resource,
        EntryKind::Type,
        EntryKind::Field,
        EntryKind::Variant,
        EntryKind::LuaFunction,
        EntryKind::LuaField,
        EntryKind::LuaMethod,
        EntryKind::LuaHook,
    ];

    /// The kind's protocol name (`agent_method`, `component`, ...).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            EntryKind::AgentMethod => "agent_method",
            EntryKind::Component => "component",
            EntryKind::Resource => "resource",
            EntryKind::Type => "type",
            EntryKind::Field => "field",
            EntryKind::Variant => "variant",
            EntryKind::LuaFunction => "lua_function",
            EntryKind::LuaField => "lua_field",
            EntryKind::LuaMethod => "lua_method",
            EntryKind::LuaHook => "lua_hook",
        }
    }

    /// The kind with that protocol name.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.name() == name)
    }
}

/// A status badge on an entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Badge {
    /// The item is deprecated.
    Deprecated,
    /// The item is experimental.
    Experimental,
}

impl Badge {
    /// The badge's protocol name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Badge::Deprecated => "deprecated",
            Badge::Experimental => "experimental",
        }
    }

    /// The badge an [`EditorStatus`] attribute shows.
    #[must_use]
    pub fn from_status(status: EditorStatus) -> Self {
        match status {
            EditorStatus::Deprecated => Badge::Deprecated,
            EditorStatus::Experimental => Badge::Experimental,
        }
    }
}

/// One documented item.
#[derive(Debug, Clone, PartialEq)]
pub struct ApiEntry {
    /// Stable id: `agent:<method>`, `type:<type path>`, `type:<type path>.<field>`,
    /// `type:<type path>::<variant>` or `lua:<name>`.
    pub id: String,
    /// What the entry documents.
    pub kind: EntryKind,
    /// The name the search matches and the result list shows.
    pub name: String,
    /// The id of the entry this one is a member of (a field's type, a variant's enum).
    pub parent: Option<String>,
    /// One line: how the item is called or declared.
    pub signature: String,
    /// What the item does (a doc comment or a description).
    pub summary: String,
    /// More lines: parameters, result, permission, errors, fields.
    pub details: Vec<String>,
    /// Other words the search matches (a tool name, a full type path).
    pub keywords: Vec<String>,
    /// The deprecated or experimental badge.
    pub badge: Option<Badge>,
    /// Text the Copy button puts on the clipboard: a JSON-RPC call or a Lua snippet.
    pub example: Option<String>,
    /// Ids of the member entries, in declaration order.
    pub members: Vec<String>,
}

impl ApiEntry {
    /// An entry with only an id, a kind and a name.
    #[must_use]
    pub fn new(id: impl Into<String>, kind: EntryKind, name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            kind,
            name: name.into(),
            parent: None,
            signature: String::new(),
            summary: String::new(),
            details: Vec::new(),
            keywords: Vec::new(),
            badge: None,
            example: None,
            members: Vec::new(),
        }
    }

    /// The page text the in-page find searches: the signature, the summary, the details and the
    /// example, separated by blank lines (empty parts are left out).
    #[must_use]
    pub fn page_text(&self) -> String {
        let details = self.details.join("\n");
        let parts = [
            self.signature.as_str(),
            self.summary.as_str(),
            details.as_str(),
            self.example.as_deref().unwrap_or(""),
        ];
        parts
            .iter()
            .filter(|part| !part.is_empty())
            .copied()
            .collect::<Vec<_>>()
            .join("\n\n")
    }
}

// ---------------------------------------------------------------------------------------------
// Index

/// The searchable index: entries sorted by kind, then name.
#[derive(Debug, Clone, Default)]
pub struct ApiIndex {
    entries: Vec<ApiEntry>,
    by_id: std::collections::HashMap<String, usize>,
    lower_names: Vec<String>,
    lower_keywords: Vec<Vec<String>>,
}

impl ApiIndex {
    /// An index of `entries`, sorted by kind, then case-insensitive name, then id. A repeated id
    /// keeps its first entry.
    #[must_use]
    pub fn from_entries(entries: Vec<ApiEntry>) -> Self {
        let mut seen = std::collections::HashSet::new();
        let mut entries: Vec<ApiEntry> = entries
            .into_iter()
            .filter(|entry| seen.insert(entry.id.clone()))
            .collect();
        entries.sort_by_cached_key(|entry| (entry.kind, entry.name.to_lowercase(), entry.id.clone()));
        let by_id = entries
            .iter()
            .enumerate()
            .map(|(i, entry)| (entry.id.clone(), i))
            .collect();
        let lower_names = entries.iter().map(|entry| entry.name.to_lowercase()).collect();
        let lower_keywords = entries
            .iter()
            .map(|entry| entry.keywords.iter().map(|k| k.trim().to_lowercase()).collect())
            .collect();
        Self {
            entries,
            by_id,
            lower_names,
            lower_keywords,
        }
    }

    /// The editor's index: `methods`, the named types in `registry` and the Lua mod API.
    #[must_use]
    pub fn build<'a>(methods: impl IntoIterator<Item = &'a MethodSchema>, registry: &TypeRegistry) -> Self {
        let _span = tracing::info_span!("api_reference_build").entered();
        let mut entries = agent_method_entries(methods);
        entries.extend(type_entries(registry));
        entries.extend(lua_entries());
        Self::from_entries(entries)
    }

    /// Every entry, in index order.
    #[must_use]
    pub fn entries(&self) -> &[ApiEntry] {
        &self.entries
    }

    /// The entry at `index`.
    #[must_use]
    pub fn at(&self, index: usize) -> Option<&ApiEntry> {
        self.entries.get(index)
    }

    /// The entry with that id.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<&ApiEntry> {
        self.by_id.get(id).and_then(|&i| self.entries.get(i))
    }

    /// How many entries the index holds.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the index holds no entry.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// How many entries of `kind` the index holds.
    #[must_use]
    pub fn count(&self, kind: EntryKind) -> usize {
        self.entries.iter().filter(|entry| entry.kind == kind).count()
    }
}

/// The JSON-RPC call text a Copy button puts on the clipboard for `method` with `params`.
#[must_use]
pub fn call_example(method: &str, params: Value) -> String {
    let call = json!({ "method": method, "params": params });
    serde_json::to_string_pretty(&call).unwrap_or_else(|_| call.to_string())
}

/// The params of a call with every required parameter set to an empty value of its kind.
#[must_use]
pub fn placeholder_params(params: &[ParamSchema]) -> Value {
    let mut map = Map::new();
    for param in params.iter().filter(|p| p.required) {
        let value = match param.kind {
            "number" | "integer" => json!(0),
            "boolean" => json!(false),
            "array" => json!([]),
            "object" => json!({}),
            _ => json!(""),
        };
        map.insert(param.name.to_owned(), value);
    }
    Value::Object(map)
}

/// One entry per agent method; the example comes from the method's contract when it has one.
#[must_use]
pub fn agent_method_entries<'a>(methods: impl IntoIterator<Item = &'a MethodSchema>) -> Vec<ApiEntry> {
    methods
        .into_iter()
        .map(|method| {
            let contract = regia_agent::contract::contract(method.name);
            let params = method
                .params
                .iter()
                .map(|p| format!("{}{}: {}", p.name, if p.required { "" } else { "?" }, p.kind))
                .collect::<Vec<_>>()
                .join(", ");
            let mut entry = ApiEntry::new(
                format!("agent:{}", method.name),
                EntryKind::AgentMethod,
                method.name,
            );
            entry.signature = format!("{}({params}) -> {}", method.name, method.result);
            entry.summary = method.description.to_owned();
            entry.details = method
                .params
                .iter()
                .map(|p| {
                    format!(
                        "{}{}: {} - {}",
                        p.name,
                        if p.required { "" } else { "?" },
                        p.kind,
                        p.description
                    )
                })
                .collect();
            entry.details.push(format!("result: {}", method.result));
            entry
                .details
                .push(format!("permission: {}", method.permission.name()));
            entry.details.push(format!("mutating: {}", method.mutating));
            if let Some(contract) = contract {
                if !contract.errors.is_empty() {
                    entry
                        .details
                        .push(format!("errors: {}", contract.errors.join(", ")));
                }
                entry.details.push(format!("cost: {}", contract.cost.name()));
            }
            entry.keywords = vec![method.tool.to_owned()];
            entry.badge = regia_agent::schema::method_lifecycle(method.name).map(|life| match life {
                regia_agent::schema::MethodLifecycle::Deprecated => Badge::Deprecated,
                regia_agent::schema::MethodLifecycle::Experimental => Badge::Experimental,
            });
            let example = contract.map_or_else(|| placeholder_params(method.params), |c| c.example_json());
            entry.example = Some(call_example(method.name, example));
            entry
        })
        .collect()
}

/// Whether a registered type path names a type the reference lists: a path with a module and no
/// generic arguments, array or tuple syntax.
fn listed_type_path(path: &str) -> bool {
    path.contains("::") && !path.contains(['<', '[', '(', '&'])
}

fn shape_word(shape: &TypeShape) -> &'static str {
    match shape {
        TypeShape::Struct(_) => "struct",
        TypeShape::TupleStruct(_) => "tuple struct",
        TypeShape::Tuple(_) => "tuple",
        TypeShape::List { .. } => "list",
        TypeShape::Array { .. } => "array",
        TypeShape::Map { .. } => "map",
        TypeShape::Set { .. } => "set",
        TypeShape::Enum(_) => "enum",
        TypeShape::Opaque => "value",
    }
}

fn badge_of(attrs: &EditorAttrs) -> Option<Badge> {
    attrs.editor_status.map(Badge::from_status)
}

fn docs_text(docs: Option<&str>, attrs: &EditorAttrs) -> String {
    docs.map(str::trim)
        .filter(|d| !d.is_empty())
        .or(attrs.tooltip)
        .unwrap_or("")
        .to_owned()
}

fn first_line(text: &str) -> &str {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
}

fn field_entry(parent: &str, owner_name: &str, field: &FieldDescription) -> ApiEntry {
    let mut entry = ApiEntry::new(
        format!("{parent}.{}", field.name),
        EntryKind::Field,
        format!("{owner_name}.{}", field.name),
    );
    entry.parent = Some(parent.to_owned());
    entry.signature = format!("{owner_name}.{}: {}", field.name, field.type_path);
    entry.summary = docs_text(field.docs, &field.attrs);
    entry.badge = badge_of(&field.attrs);
    if let Some(display) = field.attrs.display_name {
        entry.keywords.push(display.to_owned());
    }
    if let Some(units) = field.attrs.units {
        entry.details.push(format!("units: {units}"));
    }
    if let Some(range) = &field.attrs.range {
        entry
            .details
            .push(format!("range: {} to {}", range.start(), range.end()));
    }
    entry
}

/// The entries of one reflected type: the type, its fields and its enum variants (and their
/// fields). Fields the inspector hides are left out.
#[must_use]
pub fn describe_entries(description: &TypeDescription) -> Vec<ApiEntry> {
    let kind = if description.data.component {
        EntryKind::Component
    } else if description.data.resource {
        EntryKind::Resource
    } else {
        EntryKind::Type
    };
    let id = format!("type:{}", description.type_path);
    let short = description.short_path;
    let mut entry = ApiEntry::new(id.clone(), kind, short);
    entry.signature = format!("{} {}", shape_word(&description.shape), description.type_path);
    entry.summary = docs_text(description.docs, &description.attrs);
    entry.badge = badge_of(&description.attrs);
    entry.keywords.push(description.type_path.to_owned());
    let mut members = Vec::new();
    match &description.shape {
        TypeShape::Struct(fields) | TypeShape::TupleStruct(fields) | TypeShape::Tuple(fields) => {
            for field in fields.iter().filter(|f| !f.attrs.hidden) {
                entry.details.push(format!(
                    "{}: {}{}",
                    field.name,
                    field.type_path,
                    match first_line(field.docs.unwrap_or("")) {
                        "" => String::new(),
                        line => format!(" - {line}"),
                    }
                ));
                let member = field_entry(&id, short, field);
                entry.members.push(member.id.clone());
                members.push(member);
            }
        }
        TypeShape::Enum(variants) => {
            for variant in variants {
                let variant_id = format!("{id}::{}", variant.name);
                let variant_name = format!("{short}::{}", variant.name);
                let fields: Vec<&FieldDescription> =
                    variant.fields.iter().filter(|f| !f.attrs.hidden).collect();
                let field_list = fields
                    .iter()
                    .map(|f| {
                        if variant.named {
                            format!("{}: {}", f.name, f.type_path)
                        } else {
                            f.type_path.to_owned()
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                let signature = match (fields.is_empty(), variant.named) {
                    (true, _) => variant_name.clone(),
                    (false, true) => format!("{variant_name} {{ {field_list} }}"),
                    (false, false) => format!("{variant_name}({field_list})"),
                };
                entry.details.push(signature.clone());
                let mut member = ApiEntry::new(variant_id.clone(), EntryKind::Variant, variant_name.clone());
                member.parent = Some(id.clone());
                member.signature = signature;
                member.summary = docs_text(variant.docs, &variant.attrs);
                member.badge = badge_of(&variant.attrs);
                entry.members.push(variant_id.clone());
                for field in fields {
                    let field_member = field_entry(&variant_id, &variant_name, field);
                    member.members.push(field_member.id.clone());
                    members.push(field_member);
                }
                members.push(member);
            }
        }
        TypeShape::List { item } => entry.details.push(format!("item: {item}")),
        TypeShape::Array { item, len } => entry.details.push(format!("item: {item}; len: {len}")),
        TypeShape::Map { key, value } => entry.details.push(format!("key: {key}; value: {value}")),
        TypeShape::Set { value } => entry.details.push(format!("value: {value}")),
        TypeShape::Opaque => {}
    }
    let mut out = Vec::with_capacity(members.len() + 1);
    out.push(entry);
    out.extend(members);
    out
}

/// The entries of every listed type in `registry` (see [`describe_entries`]).
#[must_use]
pub fn type_entries(registry: &TypeRegistry) -> Vec<ApiEntry> {
    registry
        .iter()
        .filter(|registration| listed_type_path(registration.type_info().type_path()))
        .flat_map(|registration| describe_entries(&describe_registration(registration)))
        .collect()
}

// ---------------------------------------------------------------------------------------------
// The Lua mod API

/// One documented item of the Lua mod API.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LuaApiItem {
    /// The name the reference lists (`regia.spawn`, `e:position`, `on_update`).
    pub name: &'static str,
    /// [`EntryKind::LuaFunction`], [`EntryKind::LuaField`], [`EntryKind::LuaMethod`] or
    /// [`EntryKind::LuaHook`].
    pub kind: EntryKind,
    /// How it is called or read.
    pub signature: &'static str,
    /// What it does.
    pub summary: &'static str,
    /// A short Lua snippet the Copy button puts on the clipboard.
    pub example: &'static str,
}

/// The `regia` table keys a mod sets itself or that only some runtimes install, so the host does
/// not install them in every state.
pub const LUA_OPTIONAL_KEYS: &[&str] = &["state_version", "command"];

/// The Lua mod API (`book/agents/lua-mods.md`).
pub const LUA_API: &[LuaApiItem] = &[
    LuaApiItem {
        name: "regia.on",
        kind: EntryKind::LuaFunction,
        signature: "regia.on(name, fn)",
        summary: "Calls fn(value) each time the game sends the event `name`.",
        example: "regia.on(\"door_opened\", function(v)\n  regia.log(\"door\", v.door)\nend)",
    },
    LuaApiItem {
        name: "regia.emit",
        kind: EntryKind::LuaFunction,
        signature: "regia.emit(name, value, target?)",
        summary: "Sends an event to the game; `target`, an entity handle, aims it at that entity. A call sends at most 256 events.",
        example: "regia.emit(\"lamp_toggled\", { on = true })",
    },
    LuaApiItem {
        name: "regia.emit_vec3",
        kind: EntryKind::LuaFunction,
        signature: "regia.emit_vec3(name, x, y, z, target?)",
        summary: "Sends the same event as regia.emit(name, regia.vec3(x, y, z), target) without making the vector value, so a call every tick leaves no garbage.",
        example: "regia.emit_vec3(\"wind\", 1.0, 0.0, 0.5)",
    },
    LuaApiItem {
        name: "regia.log",
        kind: EntryKind::LuaFunction,
        signature: "regia.log(...)",
        summary: "Writes its arguments to the mod's log ring and the engine log.",
        example: "regia.log(\"score\", regia.state.score)",
    },
    LuaApiItem {
        name: "print",
        kind: EntryKind::LuaFunction,
        signature: "print(...)",
        summary: "Writes its arguments to the mod's log ring and the engine log, like regia.log.",
        example: "print(\"ready\")",
    },
    LuaApiItem {
        name: "regia.find",
        kind: EntryKind::LuaFunction,
        signature: "regia.find(name) -> entity | nil",
        summary: "The entity with that name (the same one each time when several share it), or nil.",
        example: "local door = regia.find(\"front_door\")\nif door then regia.log(door:position()) end",
    },
    LuaApiItem {
        name: "regia.spawn",
        kind: EntryKind::LuaFunction,
        signature: "regia.spawn(name, position) -> entity",
        summary: "Spawns a named entity the mod owns (at most 64 per call, and the mod's entity cap in all).",
        example: "local lamp = regia.spawn(\"blink_lamp\", regia.vec3(0, 3, 0))",
    },
    LuaApiItem {
        name: "regia.component",
        kind: EntryKind::LuaFunction,
        signature: "regia.component(name, { props = { ... }, on_update? })",
        summary: "Declares a script component: typed per-entity properties a designer edits in the inspector.",
        example: "regia.component(\"mover\", {\n  props = { speed = { type = \"number\", default = 2.0 } },\n})",
    },
    LuaApiItem {
        name: "regia.vec3",
        kind: EntryKind::LuaFunction,
        signature: "regia.vec3(x, y, z) -> vec3",
        summary: "A vector with .x .y .z, + - * /, unary -, == and the vector methods.",
        example: "local up = regia.vec3(0, 1, 0)",
    },
    LuaApiItem {
        name: "regia.random",
        kind: EntryKind::LuaFunction,
        signature: "regia.random(m?, n?) -> number",
        summary: "A deterministic random number: in [0, 1) with no argument, in [1, m] with one, in [m, n] with two.",
        example: "local roll = regia.random(1, 6)",
    },
    LuaApiItem {
        name: "math.random",
        kind: EntryKind::LuaFunction,
        signature: "math.random(m?, n?) -> number",
        summary: "The same deterministic generator as regia.random.",
        example: "local x = math.random()",
    },
    LuaApiItem {
        name: "math.randomseed",
        kind: EntryKind::LuaFunction,
        signature: "math.randomseed(seed)",
        summary: "Restarts the mod's deterministic generator from `seed`.",
        example: "math.randomseed(42)",
    },
    LuaApiItem {
        name: "require",
        kind: EntryKind::LuaFunction,
        signature: "require(name) -> module",
        summary: "Loads a module from the mod's own files: require(\"lib.util\") loads lib/util.lua.",
        example: "local util = require(\"lib.util\")",
    },
    LuaApiItem {
        name: "regia.command",
        kind: EntryKind::LuaFunction,
        signature: "regia.command(name, value?) -> true | false, reason",
        summary: "Asks the game to run a command. Host runtime only; a presentation runtime has no regia.command.",
        example: "local ok, why = regia.command(\"order\", { to = 3 })\nif not ok then regia.log(why) end",
    },
    LuaApiItem {
        name: "regia.snapshot",
        kind: EntryKind::LuaFunction,
        signature: "regia.snapshot() -> table | nil",
        summary: "The state the game published last, or nil before the first snapshot.",
        example: "local s = regia.snapshot()\nif s then regia.log(s.leader) end",
    },
    LuaApiItem {
        name: "regia.rules",
        kind: EntryKind::LuaFunction,
        signature: "regia.rules() -> table | nil",
        summary: "The active gameplay rules the host sends to every client, or nil before rules are set.",
        example: "local r = regia.rules()\nif r then regia.log(r.speed) end",
    },
    LuaApiItem {
        name: "regia.api_version",
        kind: EntryKind::LuaField,
        signature: "regia.api_version: number",
        summary: "The version of the mod API the host runs.",
        example: "regia.log(\"api\", regia.api_version)",
    },
    LuaApiItem {
        name: "regia.state",
        kind: EntryKind::LuaField,
        signature: "regia.state: table",
        summary: "The mod's saved state: saves keep it and a load or reload fills it again.",
        example: "regia.state.score = (regia.state.score or 0) + 1",
    },
    LuaApiItem {
        name: "regia.state_version",
        kind: EntryKind::LuaField,
        signature: "regia.state_version: number",
        summary: "The version of the shape of regia.state, set by the mod; a change runs on_migrate.",
        example: "regia.state_version = 2",
    },
    LuaApiItem {
        name: "regia.authority",
        kind: EntryKind::LuaField,
        signature: "regia.authority: \"host\" | \"presentation\"",
        summary: "The side the mod runs on.",
        example: "if regia.authority == \"host\" then regia.log(\"host\") end",
    },
    LuaApiItem {
        name: "regia.positions",
        kind: EntryKind::LuaFunction,
        signature: "regia.positions(entities, out?) -> out, found",
        summary: "Reads the positions of a list of entities in one call: out[3i-2], out[3i-1], out[3i] are x, y, z of entities[i], nil for an entity that is gone.",
        example: "local xyz, found = regia.positions(units)\nregia.log(\"found\", found)",
    },
    LuaApiItem {
        name: "regia.set_positions",
        kind: EntryKind::LuaFunction,
        signature: "regia.set_positions(entities, xyz) -> number",
        summary: "Moves entities[i] to the three numbers at 3i-2 of xyz; returns how many moved. An entity whose x is nil stays.",
        example: "regia.positions(units, xyz)\nregia.set_positions(units, xyz)",
    },
    LuaApiItem {
        name: "regia.get_props",
        kind: EntryKind::LuaFunction,
        signature: "regia.get_props(entities, component, key, out?) -> out, found",
        summary: "Reads property key of a script component on a list of entities in one call: out[i] belongs to entities[i], nil when it has no such component.",
        example: "local hp, found = regia.get_props(units, \"health\", \"hp\")",
    },
    LuaApiItem {
        name: "regia.set_props",
        kind: EntryKind::LuaFunction,
        signature: "regia.set_props(entities, component, key, values) -> number",
        summary: "Sets property key of a script component to values[i] on each entities[i]; returns how many were set. A nil value leaves the property.",
        example: "local set = regia.set_props(units, \"health\", \"hp\", hp)",
    },
    LuaApiItem {
        name: "regia.spatial_index",
        kind: EntryKind::LuaFunction,
        signature: "regia.spatial_index(options?) -> index",
        summary: "Makes a grid index for regia.query_batch; options.cell is the grid edge in metres (default 16). Fill it with index:build(count, xyz, masks?, radius?).",
        example: "local index = regia.spatial_index({ cell = 32 })\nindex:build(#units, xyz)",
    },
    LuaApiItem {
        name: "regia.shared_index",
        kind: EntryKind::LuaFunction,
        signature: "regia.shared_index() -> index",
        summary: "Returns a handle to the grid index the host publishes each tick; pass it to regia.query_batch, or read a row with index:position(row).",
        example: "local index = regia.shared_index()\nlocal out, total = regia.query_batch(index, { kind = \"nearest\", from = { 1, 2 }, radius = 50 })",
    },
    LuaApiItem {
        name: "regia.query_batch",
        kind: EntryKind::LuaFunction,
        signature: "regia.query_batch(index, spec, out?) -> out, total",
        summary: "Answers many nearest, within, sector or line queries against a spatial index in one call, in query order.",
        example: "local out, total = regia.query_batch(index, { kind = \"nearest\", from = { 1, 2 }, radius = 50 })",
    },
    LuaApiItem {
        name: "regia.tune",
        kind: EntryKind::LuaField,
        signature: "regia.tune: { dial(options), get(id) }",
        summary: "Live tuning dials: regia.tune.dial{ id, group, kind, value, min, max } registers one, regia.tune.get(id) reads its committed value.",
        example: "regia.tune.dial({ id = \"car.grip\", group = \"car\", kind = \"f32\", value = 1.0, min = 0.5, max = 2.0 })\nlocal grip = regia.tune.get(\"car.grip\")",
    },
    LuaApiItem {
        name: "e:alive",
        kind: EntryKind::LuaMethod,
        signature: "e:alive() -> boolean",
        summary: "Whether the entity the handle names still exists.",
        example: "if lamp:alive() then lamp:despawn() end",
    },
    LuaApiItem {
        name: "e:name",
        kind: EntryKind::LuaMethod,
        signature: "e:name() -> string | nil",
        summary: "The entity's name.",
        example: "regia.log(door:name())",
    },
    LuaApiItem {
        name: "e:position",
        kind: EntryKind::LuaMethod,
        signature: "e:position() -> vec3 | nil",
        summary: "The entity's position.",
        example: "local p = door:position()",
    },
    LuaApiItem {
        name: "e:set_position",
        kind: EntryKind::LuaMethod,
        signature: "e:set_position(v)",
        summary: "Moves the entity to `v`.",
        example: "lamp:set_position(lamp:position() + regia.vec3(0, 0.1, 0))",
    },
    LuaApiItem {
        name: "e:despawn",
        kind: EntryKind::LuaMethod,
        signature: "e:despawn()",
        summary: "Removes an entity the mod spawned.",
        example: "lamp:despawn()",
    },
    LuaApiItem {
        name: "e:id",
        kind: EntryKind::LuaMethod,
        signature: "e:id() -> string",
        summary: "The entity's id as \"{index}v{generation}\"; not a liveness test (use e:alive()).",
        example: "regia.log(lamp:id())",
    },
    LuaApiItem {
        name: "e:metadata",
        kind: EntryKind::LuaMethod,
        signature: "e:metadata(key) -> value | nil",
        summary: "The value of the entity's metadata entry `key` (read-only).",
        example: "local team = door:metadata(\"team\")",
    },
    LuaApiItem {
        name: "e:metadata_keys",
        kind: EntryKind::LuaMethod,
        signature: "e:metadata_keys() -> { string }",
        summary: "The keys of the entity's metadata, in order.",
        example: "for _, k in ipairs(door:metadata_keys()) do regia.log(k) end",
    },
    LuaApiItem {
        name: "v:length",
        kind: EntryKind::LuaMethod,
        signature: "v:length() -> number",
        summary: "The vector's length.",
        example: "local d = (a - b):length()",
    },
    LuaApiItem {
        name: "v:dot",
        kind: EntryKind::LuaMethod,
        signature: "v:dot(w) -> number",
        summary: "The dot product of two vectors.",
        example: "local facing = forward:dot(to_target)",
    },
    LuaApiItem {
        name: "v:cross",
        kind: EntryKind::LuaMethod,
        signature: "v:cross(w) -> vec3",
        summary: "The cross product of two vectors.",
        example: "local side = forward:cross(regia.vec3(0, 1, 0))",
    },
    LuaApiItem {
        name: "v:normalized",
        kind: EntryKind::LuaMethod,
        signature: "v:normalized() -> vec3",
        summary: "The vector scaled to length 1.",
        example: "local dir = (b - a):normalized()",
    },
    LuaApiItem {
        name: "on_start",
        kind: EntryKind::LuaHook,
        signature: "function on_start()",
        summary: "Called once after the mod loads.",
        example: "function on_start()\n  regia.log(\"started\")\nend",
    },
    LuaApiItem {
        name: "on_update",
        kind: EntryKind::LuaHook,
        signature: "function on_update(dt)",
        summary: "Called every frame with the frame time in seconds.",
        example: "function on_update(dt)\n  t = (t or 0) + dt\nend",
    },
    LuaApiItem {
        name: "on_tick",
        kind: EntryKind::LuaHook,
        signature: "function on_tick(dt)",
        summary: "Called every fixed simulation tick with the tick length in seconds.",
        example: "function on_tick(dt)\n  regia.state.ticks = (regia.state.ticks or 0) + 1\nend",
    },
    LuaApiItem {
        name: "on_save",
        kind: EntryKind::LuaHook,
        signature: "function on_save()",
        summary: "Called before a save; copies live data into regia.state.",
        example: "function on_save()\n  regia.state.lamp_on = lamp_on\nend",
    },
    LuaApiItem {
        name: "on_load",
        kind: EntryKind::LuaHook,
        signature: "function on_load(info)",
        summary: "Called after a load or a hot reload filled regia.state; info has reason, state, from_version and to_version.",
        example: "function on_load(info)\n  regia.log(\"loaded\", info.reason)\nend",
    },
    LuaApiItem {
        name: "on_migrate",
        kind: EntryKind::LuaHook,
        signature: "function on_migrate(old, from, to)",
        summary: "Turns state saved at version `from` into the shape of version `to` and returns it.",
        example: "function on_migrate(old, from, to)\n  old.score = old.points\n  return old\nend",
    },
    LuaApiItem {
        name: "on_snapshot",
        kind: EntryKind::LuaHook,
        signature: "function on_snapshot(s)",
        summary: "Called with each state the game publishes.",
        example: "function on_snapshot(s)\n  regia.log(s.leader)\nend",
    },
];

/// One entry per [`LUA_API`] item.
#[must_use]
pub fn lua_entries() -> Vec<ApiEntry> {
    LUA_API
        .iter()
        .map(|item| {
            let mut entry = ApiEntry::new(format!("lua:{}", item.name), item.kind, item.name);
            entry.signature = item.signature.to_owned();
            entry.summary = item.summary.to_owned();
            entry.example = Some(item.example.to_owned());
            entry
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Search

/// How an entry matched a query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchVia {
    /// Through its name (every word, or a `.word` / `word(` / `.word(` form).
    Name,
    /// Through the keyword at this index.
    Keyword(usize),
}

/// A parsed search query: the trimmed, lowercased text and its words.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchQuery {
    term: String,
    terms: Vec<String>,
}

impl SearchQuery {
    /// Parses `text` (trimmed, lowercased, cut to [`MAX_QUERY_CHARS`]; words split on whitespace).
    #[must_use]
    pub fn new(text: &str) -> Self {
        let term: String = text
            .trim()
            .chars()
            .take(MAX_QUERY_CHARS)
            .collect::<String>()
            .to_lowercase();
        let terms = term.split_whitespace().map(str::to_owned).collect();
        Self { term, terms }
    }

    /// The whole query text, trimmed and lowercased.
    #[must_use]
    pub fn term(&self) -> &str {
        &self.term
    }

    /// Whether the query is empty (it then matches every entry).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.terms.is_empty()
    }

    /// How a lowercased `name` with lowercased `keywords` matches the query, if it does: every
    /// word in the name; or every word in one of the keywords (the last word's keyword is
    /// reported); or the name begins with `word` for `.word`, ends with `word` for `word(`, or is
    /// `word` for `.word(`.
    #[must_use]
    pub fn matches(&self, name: &str, keywords: &[String]) -> Option<MatchVia> {
        if self.terms.iter().all(|t| name.contains(t.as_str())) {
            return Some(MatchVia::Name);
        }
        let mut keyword = None;
        for term in &self.terms {
            keyword = keywords.iter().position(|k| k.contains(term.as_str()));
            if keyword.is_none() {
                break;
            }
        }
        if let Some(k) = keyword {
            return Some(MatchVia::Keyword(k));
        }
        let term = self.term.as_str();
        if let Some(rest) = term.strip_prefix('.') {
            if let Some(exact) = rest.strip_suffix('(')
                && name == exact.trim()
            {
                return Some(MatchVia::Name);
            }
            if !rest.is_empty() && name.starts_with(rest) {
                return Some(MatchVia::Name);
            }
        }
        if let Some(head) = term.strip_suffix('(') {
            let head = head.trim();
            if !head.is_empty() && name.ends_with(head) {
                return Some(MatchVia::Name);
            }
        }
        None
    }
}

/// How well a lowercased `text` matches the lowercased query `term`: 1.0 for `text == term`,
/// lower the later the term starts in the text and the longer the text is past the term;
/// `keyword` scales the score by 0.9 (an indirect match).
#[must_use]
pub fn match_score(term: &str, text: &str, keyword: bool) -> f32 {
    let length = text.chars().count();
    if length == 0 {
        return 0.0;
    }
    let inverse_length = 1.0 / length as f32;
    // A hit near the start of the text scores higher.
    let w = 0.5;
    let mut score = match text.find(term) {
        Some(byte) => {
            let pos = text[..byte].chars().count() as f32;
            1.0 - w * (3.0 * pos * inverse_length).min(1.0)
        }
        None => (0.9_f32 - w).max(0.0),
    };
    // A shorter text resembles the term more.
    let w = 0.1;
    score *= (1.0 - w) + w * (term.chars().count() as f32 * inverse_length);
    if keyword {
        score *= 0.9;
    }
    score
}

/// One search hit: an entry index and its score.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SearchHit {
    /// The entry's index in the [`ApiIndex`].
    pub entry: usize,
    /// Its [`match_score`] (the better of the name and the keywords the query is in).
    pub score: f32,
}

/// The hits of one kind, in index order.
#[derive(Debug, Clone, PartialEq)]
pub struct ResultGroup {
    /// The kind every hit in the group has.
    pub kind: EntryKind,
    /// The hits' entry indices.
    pub entries: Vec<usize>,
}

/// A finished search.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SearchResults {
    /// The hits grouped by kind, groups in [`EntryKind::ALL`] order.
    pub groups: Vec<ResultGroup>,
    /// The entry index of the best match (the highest score; a tie keeps the first in group
    /// order). `None` for an empty query or no hit.
    pub best: Option<usize>,
    /// The number of hits.
    pub total: usize,
}

impl SearchResults {
    /// Every hit's entry index, in group order.
    pub fn hits(&self) -> impl Iterator<Item = usize> + '_ {
        self.groups.iter().flat_map(|group| group.entries.iter().copied())
    }
}

/// A search that runs a bounded number of entries per [`step`](Self::step).
#[derive(Debug, Clone)]
pub struct SearchRunner {
    query: SearchQuery,
    kind: Option<EntryKind>,
    cursor: usize,
    hits: Vec<SearchHit>,
    done: bool,
}

impl SearchRunner {
    /// A search for `query`, only in `kind` when given.
    #[must_use]
    pub fn new(query: &str, kind: Option<EntryKind>) -> Self {
        Self {
            query: SearchQuery::new(query),
            kind,
            cursor: 0,
            hits: Vec::new(),
            done: false,
        }
    }

    /// The parsed query.
    #[must_use]
    pub fn query(&self) -> &SearchQuery {
        &self.query
    }

    /// The kind filter.
    #[must_use]
    pub fn kind(&self) -> Option<EntryKind> {
        self.kind
    }

    /// Whether every entry has been looked at.
    #[must_use]
    pub fn is_done(&self) -> bool {
        self.done
    }

    /// How many entries have been looked at.
    #[must_use]
    pub fn progress(&self) -> usize {
        self.cursor
    }

    /// Looks at up to `budget` more entries of `index`; returns whether the search is done.
    pub fn step(&mut self, index: &ApiIndex, budget: usize) -> bool {
        let end = self.cursor.saturating_add(budget).min(index.len());
        for i in self.cursor..end {
            let entry = &index.entries[i];
            if self.kind.is_some_and(|kind| kind != entry.kind) {
                continue;
            }
            if self.query.is_empty() {
                self.hits.push(SearchHit { entry: i, score: 0.0 });
                continue;
            }
            let name = &index.lower_names[i];
            let keywords = &index.lower_keywords[i];
            if self.query.matches(name, keywords).is_none() {
                continue;
            }
            let term = self.query.term();
            let score = keywords
                .iter()
                .filter(|k| k.contains(term))
                .map(|k| match_score(term, k, true))
                .fold(match_score(term, name, false), f32::max);
            self.hits.push(SearchHit { entry: i, score });
        }
        self.cursor = end;
        self.done = self.cursor >= index.len();
        self.done
    }

    /// The hits found so far, grouped by kind.
    #[must_use]
    pub fn results(&self, index: &ApiIndex) -> SearchResults {
        let mut groups: Vec<ResultGroup> = Vec::new();
        let mut best: Option<SearchHit> = None;
        for hit in &self.hits {
            let Some(entry) = index.at(hit.entry) else {
                continue;
            };
            match groups.last_mut() {
                Some(group) if group.kind == entry.kind => group.entries.push(hit.entry),
                _ => groups.push(ResultGroup {
                    kind: entry.kind,
                    entries: vec![hit.entry],
                }),
            }
            if !self.query.is_empty() && best.is_none_or(|b| hit.score > b.score) {
                best = Some(*hit);
            }
        }
        SearchResults {
            total: self.hits.len(),
            best: best.map(|b| b.entry),
            groups,
        }
    }
}

/// Searches all of `index` for `query`, only in `kind` when given.
#[must_use]
pub fn search(index: &ApiIndex, query: &str, kind: Option<EntryKind>) -> SearchResults {
    let _span = tracing::info_span!("api_reference_search").entered();
    let mut runner = SearchRunner::new(query, kind);
    runner.step(index, index.len());
    runner.results(index)
}

// ---------------------------------------------------------------------------------------------
// In-page find

/// The byte ranges of the case-insensitive, non-overlapping matches of `needle` in `hay`, from
/// the start. An empty needle matches nothing.
#[must_use]
pub fn find_ranges(hay: &str, needle: &str) -> Vec<Range<usize>> {
    let needle: Vec<char> = needle.chars().flat_map(char::to_lowercase).collect();
    let mut out = Vec::new();
    if needle.is_empty() {
        return out;
    }
    let mut start = 0;
    while start < hay.len() {
        if let Some(end) = match_at(hay, start, &needle) {
            out.push(start..end);
            start = end;
        } else {
            start += hay[start..].chars().next().map_or(1, char::len_utf8);
        }
    }
    out
}

/// The end of a case-insensitive match of `needle` (lowercased) at byte `start` of `hay`.
fn match_at(hay: &str, start: usize, needle: &[char]) -> Option<usize> {
    let mut want = needle.iter();
    let mut end = start;
    for c in hay[start..].chars() {
        for lower in c.to_lowercase() {
            if want.next() != Some(&lower) {
                return None;
            }
        }
        end += c.len_utf8();
        if want.len() == 0 {
            return Some(end);
        }
    }
    None
}

/// What the find bar's match label shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FindLabel {
    /// Nothing: the find text is empty.
    Hidden,
    /// The text is not in the page.
    NoMatch,
    /// The number of matches, no current one.
    Matches(usize),
    /// The current match (1-based) of the number of matches.
    MatchOf {
        /// The current match, from 1.
        current: usize,
        /// The number of matches.
        count: usize,
    },
}

impl FindLabel {
    /// The label's protocol name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            FindLabel::Hidden => "hidden",
            FindLabel::NoMatch => "no_match",
            FindLabel::Matches(_) => "matches",
            FindLabel::MatchOf { .. } => "match_of",
        }
    }
}

/// The find bar of the open page: a text, its match count and the current match.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PageFind {
    text: String,
    count: usize,
    current: usize,
}

impl PageFind {
    /// The find text.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// The number of matches in the page.
    #[must_use]
    pub fn count(&self) -> usize {
        self.count
    }

    /// The current match, from 1 (0: none).
    #[must_use]
    pub fn current(&self) -> usize {
        self.current
    }

    /// Whether Previous and Next are enabled (there is at least one match).
    #[must_use]
    pub fn can_step(&self) -> bool {
        self.count >= 1
    }

    /// Sets the find text and moves to the next match: a new text starts again at the first
    /// match, the same text steps on.
    pub fn set_text(&mut self, page: &str, text: &str) {
        self.search(page, text, false);
    }

    /// Steps to the next match, after the last back to the first.
    pub fn next(&mut self, page: &str) {
        let text = self.text.clone();
        self.search(page, &text, false);
    }

    /// Steps to the previous match, before the first on to the last.
    pub fn previous(&mut self, page: &str) {
        let text = self.text.clone();
        self.search(page, &text, true);
    }

    /// Counts the matches again in a new page, keeping the text, with no current match.
    pub fn recount(&mut self, page: &str) {
        self.count = find_ranges(page, &self.text).len();
        self.current = 0;
    }

    /// Empties the text.
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    fn search(&mut self, page: &str, text: &str, previous: bool) {
        let text: String = text.chars().take(MAX_FIND_CHARS).collect();
        if text != self.text {
            self.current = 0;
        }
        self.count = find_ranges(page, &text).len();
        self.text = text;
        if self.count == 0 {
            self.current = 0;
            return;
        }
        if previous {
            self.current = if self.current <= 1 {
                self.count
            } else {
                self.current - 1
            };
        } else {
            self.current = if self.current >= self.count {
                1
            } else {
                self.current + 1
            };
        }
    }

    /// The match label.
    #[must_use]
    pub fn label(&self) -> FindLabel {
        if self.text.is_empty() {
            FindLabel::Hidden
        } else if self.count == 0 {
            FindLabel::NoMatch
        } else if self.current == 0 {
            FindLabel::Matches(self.count)
        } else {
            FindLabel::MatchOf {
                current: self.current,
                count: self.count,
            }
        }
    }

    /// The byte range of the current match in `page`.
    #[must_use]
    pub fn current_range(&self, page: &str) -> Option<Range<usize>> {
        let index = self.current.checked_sub(1)?;
        find_ranges(page, &self.text).into_iter().nth(index)
    }
}

// ---------------------------------------------------------------------------------------------
// View state

/// Why [`ApiReference::copy_example`] did not copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CopyError {
    /// No id was given and no page is open.
    NoPage,
    /// No entry has that id.
    NotFound(String),
    /// The entry has no example.
    NoExample(String),
}

/// The API reference panel's view state. None of it is a document edit.
#[derive(Resource, Debug, Clone, Default)]
pub struct ApiReference {
    /// Whether the panel is open.
    pub open: bool,
    query: String,
    kind: Option<EntryKind>,
    page: Option<String>,
    /// The open page's find bar.
    pub find: PageFind,
    index: Option<Arc<ApiIndex>>,
    index_types: usize,
    pending_copy: Option<String>,
    /// An open (`true`) or close (`false`) the dock has not yet carried out.
    pending_open: Option<bool>,
}

impl ApiReference {
    /// The index, once built.
    #[must_use]
    pub fn index(&self) -> Option<&Arc<ApiIndex>> {
        self.index.as_ref()
    }

    /// Replaces the index (built from a registry holding `types` registrations).
    pub fn set_index(&mut self, index: Arc<ApiIndex>, types: usize) {
        self.index = Some(index);
        self.index_types = types;
    }

    /// The search box text.
    #[must_use]
    pub fn query(&self) -> &str {
        &self.query
    }

    /// The kind filter.
    #[must_use]
    pub fn kind(&self) -> Option<EntryKind> {
        self.kind
    }

    /// Sets the search box text and the kind filter.
    pub fn set_query(&mut self, query: &str, kind: Option<EntryKind>) {
        self.query = query.chars().take(MAX_QUERY_CHARS).collect();
        self.kind = kind;
    }

    /// The open page's entry id.
    #[must_use]
    pub fn page(&self) -> Option<&str> {
        self.page.as_deref()
    }

    /// The open page's entry.
    #[must_use]
    pub fn page_entry(&self) -> Option<&ApiEntry> {
        let index = self.index.as_ref()?;
        index.get(self.page.as_deref()?)
    }

    /// Opens (`true`) or closes (`false`) the panel. The shell brings the dock tab forward or
    /// removes it on its next frame ([`Self::take_open_request`]).
    pub fn set_open(&mut self, open: bool) {
        self.open = open;
        self.pending_open = Some(open);
    }

    /// Takes the open or close [`Self::set_open`] asked for, for the shell to carry out on the
    /// dock.
    pub fn take_open_request(&mut self) -> Option<bool> {
        self.pending_open.take()
    }

    /// Opens the page of entry `id` (and the panel) and counts the find text in it; returns
    /// whether the index has that entry.
    pub fn open_page(&mut self, id: &str) -> bool {
        let Some(text) = self
            .index
            .as_ref()
            .and_then(|index| index.get(id))
            .map(ApiEntry::page_text)
        else {
            return false;
        };
        self.page = Some(id.to_owned());
        self.set_open(true);
        self.find.recount(&text);
        true
    }

    /// The open page's text, empty when no page is open.
    #[must_use]
    pub fn page_text(&self) -> String {
        self.page_entry().map(ApiEntry::page_text).unwrap_or_default()
    }

    /// Queues the example of entry `id` (the open page when `None`) for the clipboard and returns
    /// its text.
    ///
    /// # Errors
    /// [`CopyError`] when there is no such page, entry or example.
    pub fn copy_example(&mut self, id: Option<&str>) -> Result<String, CopyError> {
        let id = match id {
            Some(id) => id.to_owned(),
            None => self.page.clone().ok_or(CopyError::NoPage)?,
        };
        let entry = self
            .index
            .as_ref()
            .and_then(|index| index.get(&id))
            .ok_or_else(|| CopyError::NotFound(id.clone()))?;
        let text = entry.example.clone().ok_or(CopyError::NoExample(id))?;
        self.pending_copy = Some(text.clone());
        Ok(text)
    }

    /// Takes the text queued for the clipboard (the panel hands it to the UI context).
    pub fn take_copy(&mut self) -> Option<String> {
        self.pending_copy.take()
    }

    /// Whether a copy is waiting for the clipboard.
    #[must_use]
    pub fn has_pending_copy(&self) -> bool {
        self.pending_copy.is_some()
    }
}

/// The page that documents field `path` (`translation.x`) of `component` (a type path or a short
/// type name, as the Inspector names it): the deepest field entry the path's leading segments
/// name, else the type's own page. `None` when no listed type has that name.
#[must_use]
pub fn field_page(index: &ApiIndex, component: &str, path: &str) -> Option<String> {
    let type_id = {
        let by_path = format!("type:{component}");
        if index.get(&by_path).is_some() {
            by_path
        } else {
            let short = component.rsplit("::").next().unwrap_or(component);
            index
                .entries()
                .iter()
                .find(|entry| {
                    matches!(
                        entry.kind,
                        EntryKind::Component | EntryKind::Resource | EntryKind::Type
                    ) && entry.name == short
                })?
                .id
                .clone()
        }
    };
    // `tint[2]` names field `tint`; the segments after a missing one are not looked up.
    let mut best = type_id.clone();
    let mut id = type_id;
    for segment in path.split('.').filter(|s| !s.is_empty()) {
        let name = segment.split('[').next().unwrap_or(segment);
        id = format!("{id}.{name}");
        if index.get(&id).is_none() {
            break;
        }
        best.clone_from(&id);
    }
    Some(best)
}

/// The index for `world`, built on first use and again when the type registry's size changes.
pub fn ensure_index(world: &mut World) -> Arc<ApiIndex> {
    let registry = world
        .get_resource_or_insert_with(AppTypeRegistry::default)
        .clone();
    let registry = registry.read();
    let types = registry.iter().count();
    if let Some(state) = world.get_resource::<ApiReference>()
        && let Some(index) = &state.index
        && state.index_types == types
    {
        return Arc::clone(index);
    }
    let editor_methods: Vec<MethodSchema> = crate::agent_ext::all_methods()
        .into_iter()
        .map(|(schema, _)| schema)
        .collect();
    let index = Arc::new(ApiIndex::build(
        regia_agent::schema::METHODS.iter().chain(editor_methods.iter()),
        &registry,
    ));
    world
        .get_resource_or_insert_with(ApiReference::default)
        .set_index(Arc::clone(&index), types);
    index
}

// ---------------------------------------------------------------------------------------------
// Agent methods

fn opt_str<'a>(params: &'a Value, key: &str) -> Result<Option<&'a str>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(_) => Err(RpcError::wrong_type(key, "a string")),
    }
}

fn opt_kind(params: &Value) -> Result<Option<EntryKind>, RpcError> {
    opt_str(params, "kind")?
        .map(|name| {
            EntryKind::parse(name).ok_or_else(|| {
                let names: Vec<&str> = EntryKind::ALL.iter().map(|k| k.name()).collect();
                RpcError::invalid_params(format!(
                    "`kind` must be one of {}, got {name:?}",
                    names.join(", ")
                ))
            })
        })
        .transpose()
}

/// `field: { component, path? }` (the Inspector field context help names).
fn opt_field(params: &Value) -> Result<Option<(String, String)>, RpcError> {
    let field = match params.get("field") {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::Object(field)) => field,
        Some(_) => return Err(RpcError::wrong_type("field", "an object { component, path? }")),
    };
    let component = match field.get("component") {
        Some(Value::String(name)) if !name.is_empty() => name.clone(),
        _ => return Err(RpcError::wrong_type("field.component", "a component name")),
    };
    let path = match field.get("path") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(path)) => path.clone(),
        Some(_) => return Err(RpcError::wrong_type("field.path", "a field path string")),
    };
    Ok(Some((component, path)))
}

fn entry_not_found(id: &str) -> RpcError {
    RpcError::new(
        NOT_FOUND,
        "api_entry_not_found",
        format!("no API reference entry {id:?}"),
        "take ids from editor.api_reference_search",
    )
}

fn page_not_open() -> RpcError {
    RpcError::new(
        NOT_FOUND,
        "api_page_not_open",
        "no API reference page is open",
        "open one with editor.api_reference { page }",
    )
}

/// A search hit's JSON.
#[must_use]
pub fn hit_json(entry: &ApiEntry) -> Value {
    let summary: String = first_line(&entry.summary)
        .chars()
        .take(HIT_SUMMARY_CHARS)
        .collect();
    json!({
        "id": entry.id,
        "kind": entry.kind.name(),
        "name": entry.name,
        "summary": summary,
        "badges": entry.badge.iter().map(|b| b.name()).collect::<Vec<_>>(),
    })
}

/// An entry's page as JSON.
#[must_use]
pub fn entry_json(entry: &ApiEntry) -> Value {
    json!({
        "id": entry.id,
        "kind": entry.kind.name(),
        "name": entry.name,
        "parent": entry.parent,
        "signature": entry.signature,
        "summary": entry.summary,
        "details": entry.details,
        "keywords": entry.keywords,
        "badges": entry.badge.iter().map(|b| b.name()).collect::<Vec<_>>(),
        "example": entry.example,
        "members": entry.members,
    })
}

/// A search's JSON, at most `limit` hits in all.
#[must_use]
pub fn results_json(index: &ApiIndex, results: &SearchResults, limit: usize) -> Value {
    let mut left = limit;
    let groups: Vec<Value> = results
        .groups
        .iter()
        .filter_map(|group| {
            let take = group.entries.len().min(left);
            left -= take;
            (take > 0).then(|| {
                json!({
                    "kind": group.kind.name(),
                    "count": group.entries.len(),
                    "entries": group.entries[..take]
                        .iter()
                        .filter_map(|&i| index.at(i).map(hit_json))
                        .collect::<Vec<_>>(),
                })
            })
        })
        .collect();
    json!({
        "total": results.total,
        "truncated": results.total > limit,
        "best": results.best.and_then(|i| index.at(i)).map(|entry| entry.id.clone()),
        "groups": groups,
    })
}

fn find_json(find: &PageFind) -> Value {
    json!({
        "text": find.text(),
        "count": find.count(),
        "current": find.current(),
        "label": find.label().name(),
    })
}

/// `editor.api_reference`.
fn reference_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let open = crate::data_panels::opt_bool(params, "open")?;
    let query = opt_str(params, "query")?;
    // A present `kind`, null included, replaces the filter; null clears it.
    let kind_given = params.get("kind").is_some();
    let kind = opt_kind(params)?;
    let page = opt_str(params, "page")?;
    let field = opt_field(params)?;
    let index = ensure_index(world);
    if let Some(id) = page
        && index.get(id).is_none()
    {
        return Err(entry_not_found(id));
    }
    let field_page = match &field {
        Some((component, path)) => Some(
            field_page(&index, component, path)
                .ok_or_else(|| entry_not_found(&format!("type:{component}")))?,
        ),
        None => None,
    };
    let mut state = world.get_resource_or_insert_with(ApiReference::default);
    if let Some(open) = open {
        state.set_open(open);
    }
    if query.is_some() || kind_given {
        let text = query.map_or_else(|| state.query.clone(), str::to_owned);
        let kind = if kind_given { kind } else { state.kind };
        state.set_query(&text, kind);
        state.set_open(true);
    }
    if let Some(id) = page.or(field_page.as_deref()) {
        state.open_page(id);
    }
    let results = search(&index, &state.query, state.kind);
    Ok(json!({
        "open": state.open,
        "query": state.query,
        "kind": state.kind.map(EntryKind::name),
        "page": state.page,
        "entries": index.len(),
        "results": results_json(&index, &results, STATE_RESULT_LIMIT),
        "find": find_json(&state.find),
    }))
}

/// `editor.api_reference_search`.
fn search_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let query = opt_str(params, "query")?.unwrap_or("");
    let kind = opt_kind(params)?;
    let limit = match params.get("limit") {
        None | Some(Value::Null) => DEFAULT_SEARCH_LIMIT,
        Some(value) => value
            .as_u64()
            .and_then(|l| usize::try_from(l).ok())
            .ok_or_else(|| RpcError::wrong_type("limit", "a non-negative integer"))?
            .min(MAX_SEARCH_LIMIT),
    };
    let index = ensure_index(world);
    let results = search(&index, query, kind);
    let mut out = results_json(&index, &results, limit);
    if let Value::Object(map) = &mut out {
        map.insert("query".to_owned(), json!(query));
        map.insert("kind".to_owned(), json!(kind.map(EntryKind::name)));
    }
    Ok(out)
}

/// `editor.api_reference_entry`.
fn entry_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let id = opt_str(params, "id")?.ok_or_else(|| RpcError::invalid_params("`id` is required"))?;
    let index = ensure_index(world);
    index.get(id).map(entry_json).ok_or_else(|| entry_not_found(id))
}

/// `editor.api_reference_find`.
fn find_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let text = opt_str(params, "text")?;
    let previous = crate::data_panels::opt_bool(params, "previous")?.unwrap_or(false);
    ensure_index(world);
    let mut state = world.get_resource_or_insert_with(ApiReference::default);
    if state.page_entry().is_none() {
        return Err(page_not_open());
    }
    let page = state.page_text();
    match (text, previous) {
        (Some(text), _) if text != state.find.text() => state.find.set_text(&page, text),
        (_, true) => state.find.previous(&page),
        (_, false) => state.find.next(&page),
    }
    let range = state.find.current_range(&page);
    let mut out = find_json(&state.find);
    if let Value::Object(map) = &mut out {
        map.insert(
            "range".to_owned(),
            range.map_or(Value::Null, |r| json!([r.start, r.end])),
        );
    }
    Ok(out)
}

/// `editor.api_reference_copy`.
fn copy_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let id = opt_str(params, "id")?;
    ensure_index(world);
    let mut state = world.get_resource_or_insert_with(ApiReference::default);
    match state.copy_example(id) {
        Ok(text) => {
            Ok(json!({ "id": id.map_or_else(|| state.page.clone(), |i| Some(i.to_owned())), "text": text }))
        }
        Err(CopyError::NoPage) => Err(page_not_open()),
        Err(CopyError::NotFound(id)) => Err(entry_not_found(&id)),
        Err(CopyError::NoExample(id)) => Err(RpcError::new(
            NOT_FOUND,
            "api_no_example",
            format!("API reference entry {id:?} has no example"),
            "agent methods and Lua items have examples; reflected types do not",
        )),
    }
}

const KIND_PARAM: ParamSchema = ParamSchema {
    name: "kind",
    kind: "string",
    required: false,
    description: "Only entries of this kind: agent_method, component, resource, type, field, variant, lua_function, lua_field, lua_method or lua_hook.",
};

/// The API reference's agent methods.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.api_reference",
                tool: "editor_api_reference",
                description: "The API reference panel (Help): open (true opens, false closes), the search box (query) and kind filter, and the open page (an entry id, or the page of an Inspector field). Returns the panel state with its search grouped by kind. View state only: nothing goes on the undo stack.",
                params: &[
                    ParamSchema {
                        name: "open",
                        kind: "boolean",
                        required: false,
                        description: "Open (true) or close (false) the panel.",
                    },
                    ParamSchema {
                        name: "query",
                        kind: "string",
                        required: false,
                        description: "The search box text (opens the panel).",
                    },
                    KIND_PARAM,
                    ParamSchema {
                        name: "page",
                        kind: "string",
                        required: false,
                        description: "Open this entry's page (an id from the results).",
                    },
                    ParamSchema {
                        name: "field",
                        kind: "object",
                        required: false,
                        description: "Open the page of an Inspector field: { component (type path or short name), path? (`translation.x`) }. The deepest documented field wins, else the type's page.",
                    },
                ],
                result: "{ open, query, kind, page, entries, results: { total, truncated, best, groups: [{ kind, count, entries }] }, find }",
                mutating: true,
                permission: Permission::EditScene,
            },
            reference_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.api_reference_search",
                tool: "editor_api_reference_search",
                description: "Searches the API reference (agent methods, reflected types and their members, the Lua mod API) without touching the panel. Every word must be in an entry's name or in one of its keywords; `.word` matches names that begin with word, `word(` names that end with it, `.word(` the exact name. Hits come grouped by kind with the best match's id.",
                params: &[
                    ParamSchema {
                        name: "query",
                        kind: "string",
                        required: true,
                        description: "The search text; empty lists every entry.",
                    },
                    KIND_PARAM,
                    ParamSchema {
                        name: "limit",
                        kind: "integer",
                        required: false,
                        description: "The most hits returned (default 50, at most 1000).",
                    },
                ],
                result: "{ query, kind, total, truncated, best, groups: [{ kind, count, entries: [{ id, kind, name, summary, badges }] }] }",
                mutating: false,
                permission: Permission::Read,
            },
            search_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.api_reference_entry",
                tool: "editor_api_reference_entry",
                description: "One API reference page: signature, summary, details, keywords, badges (deprecated, experimental), the example the Copy button copies and the member ids.",
                params: &[ParamSchema {
                    name: "id",
                    kind: "string",
                    required: true,
                    description: "The entry id (from editor.api_reference_search).",
                }],
                result: "{ id, kind, name, parent, signature, summary, details, keywords, badges, example, members }",
                mutating: false,
                permission: Permission::Read,
            },
            entry_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.api_reference_find",
                tool: "editor_api_reference_find",
                description: "The open page's find bar: a new text moves to its first match, the same text (or none) steps to the next match, previous: true to the previous one; both wrap. Matches are case-insensitive and do not overlap.",
                params: &[
                    ParamSchema {
                        name: "text",
                        kind: "string",
                        required: false,
                        description: "The find text.",
                    },
                    ParamSchema {
                        name: "previous",
                        kind: "boolean",
                        required: false,
                        description: "Step back instead of forward.",
                    },
                ],
                result: "{ text, count, current, label, range }",
                mutating: true,
                permission: Permission::EditScene,
            },
            find_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.api_reference_copy",
                tool: "editor_api_reference_copy",
                description: "The Copy button on a page's example: puts the example (a JSON-RPC call or a Lua snippet) on the clipboard on the panel's next frame and returns it.",
                params: &[ParamSchema {
                    name: "id",
                    kind: "string",
                    required: false,
                    description: "The entry whose example to copy (default: the open page).",
                }],
                result: "{ id, text }",
                mutating: true,
                permission: Permission::EditScene,
            },
            copy_method as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, kind: EntryKind, name: &str) -> ApiEntry {
        ApiEntry::new(id, kind, name)
    }

    fn sample_index() -> ApiIndex {
        let mut spawn = entry("lua:regia.spawn", EntryKind::LuaFunction, "regia.spawn");
        spawn.example = Some("regia.spawn(\"a\", regia.vec3(0, 0, 0))".into());
        let mut select = entry("agent:editor.select", EntryKind::AgentMethod, "editor.select");
        select.keywords = vec!["select_entities".into()];
        select.example = Some(call_example("editor.select", json!({ "entities": [] })));
        let mut door = entry("type:game::Door", EntryKind::Component, "Door");
        door.badge = Some(Badge::Deprecated);
        door.keywords = vec!["game::Door".into()];
        let mut speed = entry("type:game::Door.speed", EntryKind::Field, "Door.speed");
        speed.parent = Some("type:game::Door".into());
        speed.badge = Some(Badge::Experimental);
        ApiIndex::from_entries(vec![
            spawn,
            select,
            door,
            speed,
            entry(
                "agent:editor.get_selection",
                EntryKind::AgentMethod,
                "editor.get_selection",
            ),
            entry("agent:scene.spawn", EntryKind::AgentMethod, "scene.spawn"),
            entry("type:game::Spawner", EntryKind::Type, "Spawner"),
        ])
    }

    fn ids(index: &ApiIndex, results: &SearchResults) -> Vec<String> {
        results.hits().map(|i| index.entries()[i].id.clone()).collect()
    }

    #[test]
    fn hlp05_index_sorts_by_kind_then_name_and_dedups_ids() {
        let index = sample_index();
        let kinds: Vec<EntryKind> = index.entries().iter().map(|e| e.kind).collect();
        let mut sorted = kinds.clone();
        sorted.sort();
        assert_eq!(kinds, sorted);
        assert_eq!(index.entries()[0].id, "agent:editor.get_selection");
        let twice = ApiIndex::from_entries(vec![
            entry("a", EntryKind::Type, "First"),
            entry("a", EntryKind::Type, "Second"),
        ]);
        assert_eq!(twice.len(), 1);
        assert_eq!(twice.get("a").map(|e| e.name.as_str()), Some("First"));
    }

    #[test]
    fn hlp05_search_needs_every_word_and_groups_by_kind() {
        let index = sample_index();
        let results = search(&index, "spawn", None);
        assert_eq!(
            ids(&index, &results),
            ["agent:scene.spawn", "type:game::Spawner", "lua:regia.spawn"]
        );
        let kinds: Vec<EntryKind> = results.groups.iter().map(|g| g.kind).collect();
        assert_eq!(
            kinds,
            [EntryKind::AgentMethod, EntryKind::Type, EntryKind::LuaFunction]
        );
        assert_eq!(results.total, 3);
        let both = search(&index, "Regia SPAWN", None);
        assert_eq!(ids(&index, &both), ["lua:regia.spawn"]);
        assert!(search(&index, "spawn door", None).groups.is_empty());
        let only_lua = search(&index, "spawn", Some(EntryKind::LuaFunction));
        assert_eq!(ids(&index, &only_lua), ["lua:regia.spawn"]);
    }

    #[test]
    fn hlp05_search_matches_keywords_and_dot_paren_forms() {
        let index = sample_index();
        let by_keyword = search(&index, "select_ent", None);
        assert_eq!(ids(&index, &by_keyword), ["agent:editor.select"]);
        let begins = SearchQuery::new(".edit");
        assert_eq!(begins.matches("editor.select", &[]), Some(MatchVia::Name));
        assert_eq!(begins.matches("my_editor", &[]), None);
        let ends = SearchQuery::new("select(");
        assert_eq!(ends.matches("editor.select", &[]), Some(MatchVia::Name));
        assert_eq!(ends.matches("editor.select_all", &[]), None);
        let exact = SearchQuery::new(".door(");
        assert_eq!(exact.matches("door", &[]), Some(MatchVia::Name));
        assert_eq!(exact.matches("doors", &[]), None);
        let kw = SearchQuery::new("game door");
        assert_eq!(
            kw.matches("x", &["game::door".into()]),
            Some(MatchVia::Keyword(0))
        );
    }

    #[test]
    fn hlp05_best_match_favors_early_short_names() {
        assert!((match_score("door", "door", false) - 1.0).abs() < 1e-6);
        assert!(match_score("door", "door", false) > match_score("door", "doorway", false));
        assert!(match_score("door", "doorway", false) > match_score("door", "front_door", false));
        assert!(match_score("door", "door", true) < match_score("door", "door", false));
        assert!((match_score("zz", "door", false) - 0.4 * (0.9 + 0.1 * 0.5)).abs() < 1e-6);
        let index = sample_index();
        let results = search(&index, "spawn", None);
        let best = results.best.map(|i| index.entries()[i].id.as_str());
        assert_eq!(best, Some("type:game::Spawner"));
        assert_eq!(search(&index, "", None).best, None);
        assert_eq!(search(&index, "", None).total, index.len());
    }

    #[test]
    fn hlp05_runner_steps_in_bounded_chunks() {
        let index = sample_index();
        let mut runner = SearchRunner::new("spawn", None);
        let mut steps = 0;
        while !runner.step(&index, 2) {
            steps += 1;
            assert!(runner.progress() <= index.len());
        }
        assert_eq!(steps, index.len().div_ceil(2) - 1);
        assert_eq!(runner.results(&index), search(&index, "spawn", None));
    }

    #[test]
    fn hlp05_find_counts_case_insensitive_non_overlapping() {
        assert_eq!(find_ranges("aaaa", "aa"), [0..2, 2..4]);
        assert_eq!(find_ranges("Door door DOOR", "door").len(), 3);
        let umlaut = find_ranges("Grüße GRÜSSE", "grüße");
        assert_eq!(umlaut.len(), 1);
        assert_eq!(umlaut[0], 0..7);
        assert!(find_ranges("abc", "").is_empty());
        let page = "spawn a door, then spawn another DOOR";
        let mut find = PageFind::default();
        assert_eq!(find.label(), FindLabel::Hidden);
        find.set_text(page, "door");
        assert_eq!(find.label(), FindLabel::MatchOf { current: 1, count: 2 });
        assert_eq!(find.current_range(page), Some(8..12));
        find.next(page);
        assert_eq!(find.current(), 2);
        find.next(page);
        assert_eq!(find.current(), 1, "next wraps to the first");
        find.previous(page);
        assert_eq!(find.current(), 2, "previous wraps to the last");
        find.set_text(page, "spawn");
        assert_eq!(find.label(), FindLabel::MatchOf { current: 1, count: 2 });
        find.set_text(page, "zebra");
        assert_eq!(find.label(), FindLabel::NoMatch);
        assert!(!find.can_step());
        find.set_text(page, "spawn");
        find.recount("one spawn and spawn and spawn");
        assert_eq!(find.label(), FindLabel::Matches(3));
    }

    #[test]
    fn hlp05_badges_come_from_editor_status() {
        use regia_ecs::attrs::Hidden;

        #[derive(Reflect, Default)]
        #[reflect(@EditorStatus::Experimental)]
        struct Gizmo {
            #[reflect(@EditorStatus::Deprecated)]
            old: f32,
            fresh: bool,
            #[reflect(@Hidden)]
            secret: u8,
        }
        let mut registry = TypeRegistry::default();
        registry.register::<Gizmo>();
        let entries = type_entries(&registry);
        let by_name = |name: &str| entries.iter().find(|e| e.name == name);
        let gizmo = by_name("Gizmo").expect("the type is listed");
        assert_eq!(gizmo.badge, Some(Badge::Experimental));
        assert_eq!(gizmo.kind, EntryKind::Type);
        assert_eq!(
            by_name("Gizmo.old").map(|e| e.badge),
            Some(Some(Badge::Deprecated))
        );
        assert_eq!(by_name("Gizmo.fresh").map(|e| e.badge), Some(None));
        assert!(by_name("Gizmo.secret").is_none(), "hidden fields are left out");
        assert_eq!(gizmo.members.len(), 2);
        assert!(entries.iter().all(|e| !e.name.contains('<')));
        assert_eq!(hit_json(gizmo)["badges"], json!(["experimental"]));
    }

    /// Agent methods take the same deprecated and experimental badges as reflected items, from
    /// the method lifecycle flag. A stable method has no badge.
    #[test]
    fn kib_agent_discovery_contracts_method_badges() {
        let probe = MethodSchema {
            name: "agent.lifecycle_probe",
            tool: "",
            description: "lifecycle fixture",
            params: &[],
            result: "{}",
            mutating: false,
            permission: Permission::Read,
        };
        let entries = agent_method_entries([&probe]);
        assert_eq!(entries[0].badge, Some(Badge::Experimental));
        assert_eq!(hit_json(&entries[0])["badges"], json!(["experimental"]));
        let retired = MethodSchema {
            name: "agent.lifecycle_retired",
            tool: "",
            description: "lifecycle fixture",
            params: &[],
            result: "{}",
            mutating: false,
            permission: Permission::Read,
        };
        let entries = agent_method_entries([&retired]);
        assert_eq!(entries[0].badge, Some(Badge::Deprecated));
        assert_eq!(hit_json(&entries[0])["badges"], json!(["deprecated"]));
        let hello = regia_agent::schema::method("agent.hello").expect("hello");
        let entries = agent_method_entries([hello]);
        assert_eq!(entries[0].badge, None);
    }

    #[test]
    fn hlp05_copy_example_queues_the_call_text() {
        let mut state = ApiReference::default();
        state.set_index(Arc::new(sample_index()), 0);
        assert_eq!(state.copy_example(None), Err(CopyError::NoPage));
        assert!(state.open_page("agent:editor.select"));
        let text = state.copy_example(None).expect("the method has an example");
        let call: Value = serde_json::from_str(&text).expect("the example is JSON");
        assert_eq!(call["method"], "editor.select");
        assert_eq!(state.take_copy(), Some(text));
        assert_eq!(state.take_copy(), None);
        assert_eq!(
            state.copy_example(Some("type:game::Door")),
            Err(CopyError::NoExample("type:game::Door".into()))
        );
        assert_eq!(
            state.copy_example(Some("nope")),
            Err(CopyError::NotFound("nope".into()))
        );
        assert!(!state.open_page("nope"));
    }

    #[test]
    fn hlp05_agent_entries_carry_contract_or_placeholder_examples() {
        let built_in = regia_agent::schema::METHODS
            .iter()
            .find(|m| regia_agent::contract::contract(m.name).is_some_and(|c| c.example != "{}"))
            .expect("a built-in method with a contract example");
        let entries = agent_method_entries([built_in]);
        let call: Value = serde_json::from_str(entries[0].example.as_deref().unwrap_or("")).expect("JSON");
        assert_eq!(call["method"], built_in.name);
        let contract = regia_agent::contract::contract(built_in.name).expect("contract");
        assert_eq!(call["params"], contract.example_json());
        let editor = methods();
        let find = editor
            .iter()
            .map(|(schema, _)| schema)
            .find(|m| m.name == "editor.api_reference_entry")
            .expect("own method");
        let entries = agent_method_entries([find]);
        let call: Value = serde_json::from_str(entries[0].example.as_deref().unwrap_or("")).expect("JSON");
        assert_eq!(call["params"], json!({ "id": "" }));
        assert!(
            entries[0]
                .signature
                .starts_with("editor.api_reference_entry(id: string) -> ")
        );
        assert_eq!(entries[0].keywords, ["editor_api_reference_entry"]);
    }

    #[test]
    fn hlp05_lua_table_matches_the_installed_regia_globals() {
        let mut mods = regia_script_lua::LuaMods::new(1, regia_script_lua::LuaLimits::default());
        let chunk = "local t = {} for k in pairs(regia) do t[#t + 1] = k end table.sort(t) return table.concat(t, ',')";
        let outcome = mods
            .run_chunk(&mut regia_script_lua::NoWorld, None, chunk)
            .expect("the scratch chunk runs");
        assert!(outcome.ok, "{:?}", outcome.error);
        let Some(regia_script_lua::ScriptValue::String(keys)) = outcome.results.first() else {
            panic!("the chunk returns the key list: {:?}", outcome.results);
        };
        let installed: Vec<&str> = keys.split(',').collect();
        let documented: Vec<&str> = LUA_API
            .iter()
            .filter_map(|item| item.name.strip_prefix("regia."))
            .collect();
        for key in &installed {
            assert!(
                documented.contains(key),
                "regia.{key} is installed but not in LUA_API"
            );
        }
        for key in &documented {
            assert!(
                installed.contains(key) || LUA_OPTIONAL_KEYS.contains(key),
                "LUA_API documents regia.{key}, which the host does not install"
            );
        }
        let lua = lua_entries();
        assert_eq!(lua.len(), LUA_API.len());
        assert!(lua.iter().all(|e| e.example.is_some() && !e.summary.is_empty()));
    }

    #[test]
    fn copied_event_index_tuning_and_rules_examples_run_in_the_lua_host() {
        let mut world = World::new();
        world.init_resource::<AppTypeRegistry>();
        let mut mods = regia_script_lua::LuaMods::new(1, regia_script_lua::LuaLimits::default());
        // The shared index answers queries only after the host published rows and a tick built them;
        // its example asks from rows 1 and 2.
        mods.set_shared_rows(Some(regia_script_lua::SharedRows::new(vec![1, 2])))
            .expect("the rows are valid");
        mods.call_tick(&mut regia_script_lua::NoWorld, 1.0 / 60.0);
        for name in ["emit_vec3", "shared_index", "tune", "rules"] {
            let id = format!("lua:regia.{name}");
            let copied = copy_method(&mut world, &json!({ "id": id })).expect("copy example");
            assert_eq!(copied["id"], id);
            let example = copied["text"].as_str().expect("Lua source");
            assert!(example.contains(&format!("regia.{name}")), "{example}");
            let result = mods
                .run_chunk(&mut regia_script_lua::NoWorld, None, example)
                .expect("scratch state");
            assert!(result.ok, "{id}: {:?}", result.error);
        }
    }

    #[test]
    fn hlp05_agent_methods_drive_search_page_find_and_copy() {
        let mut world = World::new();
        world.init_resource::<AppTypeRegistry>();
        let searched =
            search_method(&mut world, &json!({ "query": ".api_reference_entry(" })).expect("search");
        assert_eq!(searched["best"], "agent:editor.api_reference_entry");
        let lua =
            search_method(&mut world, &json!({ "query": "spawn", "kind": "lua_function" })).expect("search");
        assert_eq!(lua["groups"][0]["kind"], "lua_function");
        assert_eq!(lua["best"], "lua:regia.spawn");
        let bad = search_method(&mut world, &json!({ "query": "x", "kind": "class" })).expect_err("bad kind");
        assert!(bad.message.contains("kind"), "{bad:?}");

        let err = find_method(&mut world, &json!({ "text": "x" })).expect_err("no page");
        assert_eq!(
            err.data.as_ref().map(|d| d["code"].clone()),
            Some(json!("api_page_not_open"))
        );
        let missing = reference_method(&mut world, &json!({ "page": "lua:nope" })).expect_err("no entry");
        assert_eq!(
            missing.data.as_ref().map(|d| d["code"].clone()),
            Some(json!("api_entry_not_found"))
        );

        let state = reference_method(
            &mut world,
            &json!({ "query": "spawn", "page": "lua:regia.spawn" }),
        )
        .expect("open");
        assert_eq!(state["open"], true);
        assert_eq!(state["page"], "lua:regia.spawn");
        assert!(state["results"]["total"].as_u64().unwrap_or(0) >= 1);

        let found = find_method(&mut world, &json!({ "text": "SPAWN" })).expect("find");
        assert_eq!(found["current"], 1);
        let count = found["count"].as_u64().unwrap_or(0);
        assert!(count >= 2, "{found}");
        let back = find_method(&mut world, &json!({ "previous": true })).expect("find");
        assert_eq!(back["current"], count, "previous wraps to the last match");

        let copied = copy_method(&mut world, &json!({})).expect("copy");
        assert_eq!(copied["id"], "lua:regia.spawn");
        assert!(copied["text"].as_str().unwrap_or("").contains("regia.spawn"));
        assert!(world.resource::<ApiReference>().has_pending_copy());

        let page =
            entry_method(&mut world, &json!({ "id": "agent:editor.api_reference_copy" })).expect("entry");
        assert_eq!(page["kind"], "agent_method");
        assert!(
            page["example"]
                .as_str()
                .unwrap_or("")
                .contains("editor.api_reference_copy")
        );
        let closed = reference_method(&mut world, &json!({ "open": false })).expect("close");
        assert_eq!(closed["open"], false);
    }

    #[test]
    fn hlp05_field_page_resolves_inspector_fields() {
        let index = sample_index();
        // A short name and a full path both find the type; the deepest documented field wins.
        assert_eq!(
            field_page(&index, "Door", "speed").as_deref(),
            Some("type:game::Door.speed")
        );
        assert_eq!(
            field_page(&index, "game::Door", "speed.x").as_deref(),
            Some("type:game::Door.speed")
        );
        assert_eq!(
            field_page(&index, "Door", "speed[2]").as_deref(),
            Some("type:game::Door.speed")
        );
        assert_eq!(
            field_page(&index, "Door", "width").as_deref(),
            Some("type:game::Door")
        );
        assert_eq!(field_page(&index, "Door", "").as_deref(), Some("type:game::Door"));
        assert_eq!(field_page(&index, "Window", "speed"), None);
    }

    #[test]
    fn hlp05_open_requests_reach_the_dock_once() {
        let mut state = ApiReference::default();
        state.set_index(Arc::new(sample_index()), 0);
        assert_eq!(state.take_open_request(), None);
        assert!(state.open_page("type:game::Door"));
        assert!(state.open);
        assert_eq!(state.take_open_request(), Some(true));
        assert_eq!(state.take_open_request(), None, "a request is taken once");
        state.set_open(false);
        assert!(!state.open);
        assert_eq!(state.take_open_request(), Some(false));
        // A missing entry opens nothing.
        assert!(!state.open_page("type:game::Window"));
        assert_eq!(state.take_open_request(), None);
    }
}
