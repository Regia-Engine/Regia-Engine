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

/// Schema rows of the methods currently-running out-of-process editor tools provide (ADR-1523,
/// ADR-1554), under the qualified name `tool.<id>.<name>`. The editor refreshes this resource as
/// tools start and stop; `agent.schema`, `agent.find_tool` and `agent.describe_tool` read it so an
/// agent discovers provided methods without knowing a tool id first (ADR-15305).
#[derive(Resource, Debug, Clone, Default)]
pub struct ProvidedMethods(pub Vec<Value>);

/// The guide-topic keywords a method is discoverable under: the name and summary of every bundled
/// guide topic whose text names the method. Matched last, after name and summary. Built-in methods
/// are indexed once (the guide topics are static); dynamic host and provided methods have none.
fn guide_keywords(method: &str) -> &'static str {
    use std::collections::BTreeMap;
    use std::sync::OnceLock;
    static CACHE: OnceLock<BTreeMap<&'static str, String>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| {
        let mut map = BTreeMap::new();
        for method in schema::METHODS {
            let mut keywords = String::new();
            for topic in crate::GUIDE_TOPICS {
                if crate::mentions_token(topic.text, method.name) {
                    keywords.push(' ');
                    keywords.push_str(topic.name);
                    keywords.push(' ');
                    keywords.push_str(topic.summary);
                }
            }
            map.insert(method.name, keywords);
        }
        map
    });
    cache.get(method).map_or("", String::as_str)
}

/// Ranks `query` over the whole table (built-in, host and provided methods) and answers one row per
/// match: `name` (JSON-RPC method name or `tool.<id>.<name>`), `tool` (MCP name), the one-line
/// summary, the permission and the toolsets that hold it. Deterministic and offline.
#[must_use]
pub fn find_tool(table: &Value, query: &str, limit: usize) -> Vec<Value> {
    let query = query.trim().to_ascii_lowercase();
    let mut matches = Vec::new();
    if let Some(rows) = table["methods"].as_array() {
        for row in rows {
            let Some(name) = row["name"].as_str() else {
                continue;
            };
            let tool = row["tool"].as_str().unwrap_or("");
            let summary = row["description"].as_str().unwrap_or("");
            let lower = name.to_ascii_lowercase();
            let tool_lower = tool.to_ascii_lowercase();
            let score = if lower == query {
                0
            } else if lower.starts_with(&query) {
                1
            } else if lower.contains(&query) {
                2
            } else if tool_lower.contains(&query) {
                3
            } else if summary.to_ascii_lowercase().contains(&query) {
                4
            } else if guide_keywords(name).to_ascii_lowercase().contains(&query) {
                5
            } else {
                continue;
            };
            matches.push((
                score,
                name.to_string(),
                tool.to_string(),
                summary.to_string(),
                row["permission"].as_str().unwrap_or("read").to_string(),
            ));
        }
    }
    matches.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    matches
        .into_iter()
        .take(limit.min(100))
        .map(|(_, name, tool, summary, permission)| {
            let toolsets = crate::toolsets::memberships(&name);
            json!({
                "name": name,
                "tool": tool,
                "summary": summary.lines().next().unwrap_or(""),
                "permission": permission,
                "toolsets": toolsets,
            })
        })
        .collect()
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

/// `agent.find_tool { query, limit? }`.
pub(crate) fn find_tool_call(world: &World, params: &Value) -> Result<Value, RpcError> {
    let _span = tracing::trace_span!("agent_find_tool").entered();
    let query = params::opt_str(params, "query")?
        .filter(|q| !q.trim().is_empty())
        .ok_or_else(|| RpcError::invalid_params("query must be a nonempty string"))?;
    if query.len() > 1024 {
        return Err(RpcError::invalid_params("query may contain at most 1024 bytes"));
    }
    let limit = match params.get("limit") {
        None | Some(Value::Null) => 20,
        Some(v) => v
            .as_u64()
            .ok_or_else(|| RpcError::invalid_params("limit must be a non-negative integer"))?
            .min(100) as usize,
    };
    Ok(json!({ "tools": find_tool(&table(world)?, query, limit) }))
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
    let entry = table["methods"]
        .as_array()
        .and_then(|rows| rows.iter().find(|r| r["name"].as_str() == Some(name.as_str())))
        .cloned()
        .ok_or_else(|| {
            RpcError::not_found(format!("no tool {name}"), "agent.find_tool lists every method")
        })?;
    let mut entry = entry;
    if let Some(object) = entry.as_object_mut() {
        object.insert("guide".into(), guide_excerpt(&name));
    }
    Ok(entry)
}

/// The guide excerpt for a method: the first guide topic that names it, as `{ topic, summary }`.
fn guide_excerpt(method: &str) -> Value {
    let topic = crate::GUIDE_TOPICS
        .iter()
        .find(|topic| crate::mentions_token(topic.text, method));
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
