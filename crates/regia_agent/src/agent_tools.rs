// SPDX-License-Identifier: MPL-2.0
//! The compact agent tool list (ADR-15305): `agent.find_tool`, `agent.describe_tool` and
//! `agent.call_tool` let an agent discover and drive the full method surface through a few tools.
//!
//! Ranking is deterministic and offline: it matches method names, MCP tool names, one-line
//! summaries and guide-topic keywords, in that order, with no model calls. `agent.call_tool` is
//! rewritten to its target method in [`crate::dispatch`], so the target's own scope, permission,
//! contract, rate-limit, audit and provenance checks all apply exactly as they do to a direct call.

use serde_json::{Value, json};

use regia_app::prelude::*;

use crate::params;
use crate::protocol::RpcError;
use crate::schema;
use crate::tool_list;

/// Schema rows of the methods currently-running out-of-process editor tools provide (ADR-1523,
/// ADR-1554), under the qualified name `tool.<id>.<name>`. The editor refreshes this resource as
/// tools start and stop; `agent.schema`, `agent.find_tool` and `agent.describe_tool` read it so an
/// agent discovers provided methods without knowing a tool id first (ADR-15305).
#[derive(Resource, Debug, Clone, Default)]
pub struct ProvidedMethods(pub Vec<Value>);

/// What `agent.find_tool` keeps besides its query match (ADR-16775). An empty filter keeps
/// everything.
#[derive(Debug, Clone, Copy, Default)]
pub struct ToolFilter<'a> {
    /// Only methods of this toolset.
    pub toolset: Option<&'a str>,
    /// Only methods that carry this tag, the name of a guide topic.
    pub tag: Option<&'a str>,
    /// Only methods whose read-only mark has this value.
    pub read_only: Option<bool>,
}

impl ToolFilter<'_> {
    fn is_empty(&self) -> bool {
        self.toolset.is_none() && self.tag.is_none() && self.read_only.is_none()
    }

    fn keeps(&self, name: &str, read_only: bool) -> bool {
        self.read_only.is_none_or(|wanted| wanted == read_only)
            && self.tag.is_none_or(|tag| tool_list::tags(name).contains(&tag))
            && self
                .toolset
                .is_none_or(|toolset| crate::toolsets::memberships(name).iter().any(|t| t == toolset))
    }
}

/// How well a row matches the lowercase `query`, 0 best; `None` for no match. `topics` says for
/// each guide topic whether its name or summary holds the query.
fn score(row: &Value, name: &str, query: &str, topics: &[bool]) -> Option<u8> {
    let holds = |text: &str| text.to_ascii_lowercase().contains(query);
    let text = |key: &str| row[key].as_str().unwrap_or("");
    let aliases = || {
        row["aliases"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
    };
    let lower = name.to_ascii_lowercase();
    if lower == query || aliases().any(|alias| alias.eq_ignore_ascii_case(query)) {
        Some(0)
    } else if lower.starts_with(query) {
        Some(1)
    } else if lower.contains(query) {
        Some(2)
    } else if holds(text("tool")) || aliases().any(holds) {
        Some(3)
    } else if holds(text("description")) {
        Some(4)
    } else if tool_list::topics_of(name)
        .iter()
        .any(|&topic| topics.get(topic).copied().unwrap_or(false))
    {
        Some(5)
    } else {
        None
    }
}

/// Ranks `query` over the whole table (built-in, host and provided methods), keeps what `filter`
/// keeps, and answers the first `limit` (at most 100) matches with the number of all of them. A
/// row has `name` (JSON-RPC method name or `tool.<id>.<name>`), `tool` (MCP name), a one-line
/// summary, the permission, the read-only mark, the toolsets that hold it, its tags and its old
/// names. No query keeps every method, by name. Deterministic and offline.
#[must_use]
pub fn find_tools(
    table: &Value,
    query: Option<&str>,
    filter: &ToolFilter<'_>,
    limit: usize,
) -> (Vec<Value>, usize) {
    let query = query.unwrap_or("").trim().to_ascii_lowercase();
    let topics: Vec<bool> = crate::GUIDE_TOPICS
        .iter()
        .map(|topic| {
            topic.name.to_ascii_lowercase().contains(&query)
                || topic.summary.to_ascii_lowercase().contains(&query)
        })
        .collect();
    let mut matches: Vec<(u8, &str, &Value)> = table["methods"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let name = row["name"].as_str()?;
            let score = if query.is_empty() {
                0
            } else {
                score(row, name, &query, &topics)?
            };
            filter
                .keeps(name, row["read_only"] == json!(true))
                .then_some((score, name, row))
        })
        .collect();
    matches.sort_by_key(|&(score, name, _)| (score, name));
    let total = matches.len();
    let rows = matches
        .into_iter()
        .take(limit.min(100))
        .map(|(_, name, row)| {
            let mut found = json!({
                "name": name,
                "tool": row["tool"].as_str().unwrap_or(""),
                "summary": tool_list::short_summary(row["description"].as_str().unwrap_or("")),
                "permission": row["permission"].as_str().unwrap_or("read"),
                "read_only": row["read_only"] == json!(true),
                "toolsets": crate::toolsets::memberships(name),
                "tags": tool_list::tags(name),
            });
            if let (Some(found), Some(aliases)) = (found.as_object_mut(), row.get("aliases")) {
                found.insert("aliases".into(), aliases.clone());
            }
            found
        })
        .collect();
    (rows, total)
}

/// The method an old name stands for, when `name` is no method itself and its target is one. The
/// host's aliases follow the built-in ones. One step: an alias of an alias is no method.
pub(crate) fn alias_target(world: &mut World, name: &str) -> Option<&'static str> {
    let target = schema::alias_target(name).or_else(|| {
        world
            .get_resource::<crate::extension::AgentExtension>()?
            .alias_target(name)
    })?;
    (!is_method(world, name) && is_method(world, target)).then_some(target)
}

/// Whether a built-in, host or extension method has this name.
pub(crate) fn is_method(world: &mut World, name: &str) -> bool {
    schema::method(name).is_some()
        || world
            .get_resource::<crate::extension::AgentExtension>()
            .is_some_and(|extension| extension.method_schema(name).is_some())
        || crate::plugins::extension_schema(world, name).is_some()
}

/// The whole schema table `agent.schema`/search use: built-in methods, the host's methods, active
/// extension methods and the running tools' provided methods.
fn table(world: &World) -> Result<Value, RpcError> {
    schema::schema_call(
        &json!({}),
        world.get_resource::<crate::extension::AgentExtension>(),
        crate::plugins::schema_rows(world),
        world
            .get_resource::<ProvidedMethods>()
            .map(|p| p.0.clone())
            .unwrap_or_default(),
    )
}

/// `agent.find_tool { query?, toolset?, tag?, read_only?, limit? }`: a query, a filter or both.
pub(crate) fn find_tool_call(world: &World, params: &Value) -> Result<Value, RpcError> {
    let _span = tracing::trace_span!("agent_find_tool").entered();
    let query = params::opt_str(params, "query")?;
    let filter = ToolFilter {
        toolset: params::opt_str(params, "toolset")?,
        tag: params::opt_str(params, "tag")?,
        read_only: params::opt_bool(params, "read_only")?,
    };
    if query.map_or(filter.is_empty(), |q| q.trim().is_empty()) {
        return Err(RpcError::invalid_params(
            "query must be a nonempty string, or left out when toolset, tag or read_only is given",
        ));
    }
    if query.is_some_and(|q| q.len() > 1024) {
        return Err(RpcError::invalid_params("query may contain at most 1024 bytes"));
    }
    if let Some(tag) = filter.tag
        && !crate::GUIDE_TOPICS.iter().any(|topic| topic.name == tag)
    {
        return Err(RpcError::invalid_params(format!(
            "unknown tag `{tag}`: a tag is a topic name of agent.guide"
        )));
    }
    let limit = match params.get("limit") {
        None | Some(Value::Null) => 20,
        Some(v) => v
            .as_u64()
            .ok_or_else(|| RpcError::invalid_params("limit must be a non-negative integer"))?
            .min(100) as usize,
    };
    let table = table(world)?;
    if let Some(toolset) = filter.toolset
        && !crate::toolsets::names(&table).contains(toolset)
    {
        return Err(RpcError::new(
            crate::protocol::INVALID_PARAMS,
            "unknown_toolset",
            format!("unknown toolset {toolset}"),
            "agent.toolsets lists the toolsets",
        ));
    }
    let (tools, total) = find_tools(&table, query, &filter, limit);
    Ok(json!({ "tools": tools, "total": total }))
}

/// `agent.describe_tool { name }`: one method's full schema entry plus a guide excerpt (the guide
/// topic that names it and its summary).
pub(crate) fn describe_tool_call(world: &World, params: &Value) -> Result<Value, RpcError> {
    let _span = tracing::trace_span!("agent_describe_tool").entered();
    let name = params::opt_str(params, "name")?
        .filter(|n| !n.trim().is_empty())
        .ok_or_else(|| RpcError::invalid_params("name must be a nonempty string"))?;
    let name = resolve_name(name);
    let table = table(world)?;
    let rows = table["methods"].as_array().map_or(&[][..], Vec::as_slice);
    let entry = rows
        .iter()
        .find(|row| row["name"].as_str() == Some(name.as_str()))
        .or_else(|| {
            rows.iter().find(|row| {
                row["aliases"]
                    .as_array()
                    .is_some_and(|aliases| aliases.iter().any(|alias| *alias == name))
            })
        })
        .cloned()
        .ok_or_else(|| {
            RpcError::not_found(format!("no tool {name}"), "agent.find_tool lists every method")
        })?;
    let mut entry = entry;
    crate::result_schema::publish(&mut entry);
    let guide = guide_excerpt(entry["name"].as_str().unwrap_or(&name));
    if let Some(object) = entry.as_object_mut() {
        object.insert("guide".into(), guide);
    }
    Ok(entry)
}

/// The guide excerpt for a method: the first guide topic that names it, as `{ topic, summary }`.
fn guide_excerpt(method: &str) -> Value {
    let topic = tool_list::topics_of(method)
        .first()
        .and_then(|&topic| crate::GUIDE_TOPICS.get(topic));
    match topic {
        Some(topic) => json!({ "topic": topic.name, "summary": topic.summary }),
        None => json!({ "topic": null, "summary": null }),
    }
}

/// Resolves a tool name to its JSON-RPC method name: an MCP tool name (`spawn` → `scene.spawn`),
/// else the name itself (a method name or a provided `tool.<id>.<name>`).
#[must_use]
pub fn resolve_name(name: &str) -> String {
    schema::method_by_tool(name).map_or_else(|| name.to_string(), |method| method.name.to_string())
}

/// Resolves `agent.call_tool { name, params? }` to the target method and its parameters. A
/// provided name `tool.<id>.<name>` becomes `editor.tool_call { tool, method, params }` (ADR-1554);
/// `name` otherwise resolves through [`resolve_name`].
pub(crate) fn resolve_call_target(params: &Value) -> Result<(String, Value), RpcError> {
    let name = params::opt_str(params, "name")?
        .filter(|n| !n.trim().is_empty())
        .ok_or_else(|| RpcError::invalid_params("name must be a nonempty string"))?;
    let args = match params.get("params") {
        None | Some(Value::Null) => json!({}),
        Some(value) if value.is_object() => value.clone(),
        Some(_) => return Err(RpcError::invalid_params("params must be an object")),
    };
    if let Some(rest) = name.strip_prefix("tool.") {
        let (id, method) = rest
            .split_once('.')
            .ok_or_else(|| RpcError::invalid_params("a provided method is tool.<id>.<name>"))?;
        if id.is_empty() || method.is_empty() {
            return Err(RpcError::invalid_params("a provided method is tool.<id>.<name>"));
        }
        return Ok((
            "editor.tool_call".to_string(),
            json!({ "tool": id, "method": method, "params": args }),
        ));
    }
    let target = resolve_name(name);
    if target == "agent.call_tool" || target == "agent.find_tool" || target == "agent.describe_tool" {
        return Err(RpcError::invalid_params("agent.call_tool cannot target itself"));
    }
    Ok((target, args))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find_tool(table: &Value, query: &str, limit: usize) -> Vec<Value> {
        find_tools(table, Some(query), &ToolFilter::default(), limit).0
    }

    #[test]
    fn every_method_is_reachable_by_name() {
        // A method's own name is an exact match and must come first.
        let table = schema::schema_json();
        for method in schema::METHODS {
            let query = method.name;
            let found = find_tool(&table, query, 1);
            assert_eq!(found.len(), 1, "{query}");
            assert_eq!(found[0]["name"], method.name);
        }
    }

    #[test]
    fn summary_words_find_their_method() {
        // Searching a distinctive word of a method's summary returns that method.
        let table = schema::schema_json();
        for (method, word) in [
            ("scene.spawn_primitive", "greybox"),
            ("seeing.screenshot", "colliders"),
            ("agent.build_game", "suggestion"),
            ("play.wait_until", "times out"),
        ] {
            let found = find_tool(&table, word, 100);
            assert!(
                found.iter().any(|row| row["name"] == method),
                "{method} not found for {word}"
            );
        }
    }

    #[test]
    fn tool_names_resolve_to_methods() {
        assert_eq!(resolve_name("spawn"), "scene.spawn");
        assert_eq!(resolve_name("scene.spawn"), "scene.spawn");
    }

    #[test]
    fn call_target_maps_provided_names_to_editor_tool_call() {
        let (method, params) =
            resolve_call_target(&json!({"name":"tool.fixture-tool.a.b","params":{"x":1}})).expect("resolves");
        assert_eq!(method, "editor.tool_call");
        assert_eq!(params["tool"], "fixture-tool");
        assert_eq!(params["method"], "a.b");
        assert_eq!(params["params"]["x"], 1);
    }

    #[test]
    fn call_target_refuses_self_and_malformed_names() {
        assert!(resolve_call_target(&json!({"name":"call_tool"})).is_err());
        assert!(resolve_call_target(&json!({"name":"tool.onlyid"})).is_err());
        assert!(resolve_call_target(&json!({"name":"tool."})).is_err());
        assert!(resolve_call_target(&json!({"name":"tool..x"})).is_err());
        assert!(resolve_call_target(&json!({"name":"scene.spawn","params":[]})).is_err());
    }
}
