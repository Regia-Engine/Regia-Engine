// SPDX-License-Identifier: MPL-2.0
//! Schema-derived toolsets and bounded method discovery (ADR-11271).
use crate::{protocol::RpcError, schema};
use regia_app::prelude::*;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::Path;

#[derive(Deserialize)]
struct Profiles {
    profiles: std::collections::BTreeMap<String, Vec<String>>,
}
fn profiles() -> &'static std::collections::BTreeMap<String, Vec<String>> {
    static PROFILES: std::sync::OnceLock<std::collections::BTreeMap<String, Vec<String>>> =
        std::sync::OnceLock::new();
    PROFILES.get_or_init(|| {
        toml::from_str::<Profiles>(include_str!("toolsets.toml"))
            .map(|p| p.profiles)
            .unwrap_or_default()
    })
}

const fn namespace(name: &str) -> &str {
    let bytes = name.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'.' {
            return name.split_at(i).0;
        }
        i += 1;
    }
    name
}
const fn namespace_table() -> [&'static str; schema::METHODS.len()] {
    let mut rows = [""; schema::METHODS.len()];
    let mut i = 0;
    while i < rows.len() {
        rows[i] = namespace(schema::METHODS[i].name);
        i += 1;
    }
    rows
}
/// Namespace membership for every built-in method, derived at compile time.
pub static NAMESPACE_MEMBERSHIPS: [&str; schema::METHODS.len()] = namespace_table();

/// All groups holding a method, including live host methods by namespace.
#[must_use]
pub fn memberships(method: &str) -> Vec<String> {
    let mut groups = vec![namespace(method).to_string()];
    for (name, patterns) in profiles() {
        if patterns.iter().any(|p| {
            p.strip_suffix('*')
                .map_or_else(|| method == p, |p| method.starts_with(p))
        }) {
            groups.push(name.clone());
        }
    }
    groups.sort();
    groups.dedup();
    groups
}
/// Preferred profile to enable for a disabled method.
#[must_use]
pub fn suggested(method: &str) -> String {
    let groups = memberships(method);
    groups
        .iter()
        .find(|g| g.as_str() != namespace(method) && g.as_str() != "core")
        .or_else(|| groups.iter().find(|g| g.as_str() == "core"))
        .cloned()
        .unwrap_or_else(|| namespace(method).to_string())
}
/// Registry names, including namespaces supplied by the live host schema.
#[must_use]
pub fn names(table: &Value) -> BTreeSet<String> {
    let mut names: BTreeSet<_> = profiles().keys().cloned().collect();
    names.extend(NAMESPACE_MEMBERSHIPS.iter().map(|n| (*n).to_string()));
    if let Some(rows) = table["methods"].as_array() {
        names.extend(
            rows.iter()
                .filter_map(|r| r["name"].as_str())
                .map(|n| namespace(n).to_string()),
        );
    }
    names
}
/// Session-local enabled toolsets. `None` preserves the historical all-tools default.
#[derive(Resource, Debug, Clone, Default)]
pub struct Selection {
    /// Explicit enabled groups, or every group when absent.
    pub enabled: Option<BTreeSet<String>>,
}
impl Selection {
    /// Whether at least one enabled group holds this method.
    #[must_use]
    pub fn allows(&self, method: &str) -> bool {
        self.enabled
            .as_ref()
            .is_none_or(|set| memberships(method).iter().any(|g| set.contains(g)))
    }
    /// Apply a list/enable/disable request atomically and report whether the selection changed.
    pub fn apply(&mut self, params: &Value, table: &Value) -> Result<(Value, bool), RpcError> {
        let known = names(table);
        // A wrong-typed `names` is refused with every action, including `list`.
        let requested = crate::params::opt_array(params, "names")?;
        let action = match params.get("action") {
            None | Some(Value::Null) => "list",
            Some(value) => value
                .as_str()
                .ok_or_else(|| RpcError::invalid_params("action must be a string"))?,
        };
        if !["list", "enable", "disable"].contains(&action) {
            return Err(RpcError::invalid_params("action must be list, enable or disable"));
        }
        let before = self.enabled.clone().unwrap_or_else(|| known.clone());
        if action != "list" {
            let requested = requested
                .ok_or_else(|| RpcError::invalid_params("names must be an array of toolset names"))?;
            if requested.len() > 256 {
                return Err(RpcError::invalid_params("names may contain at most 256 toolsets"));
            }
            let requested: Vec<&str> = requested
                .iter()
                .map(|v| {
                    v.as_str()
                        .ok_or_else(|| RpcError::invalid_params("names must contain strings"))
                })
                .collect::<Result<_, _>>()?;
            for name in &requested {
                if !known.contains(*name) {
                    return Err(RpcError::new(
                        crate::protocol::INVALID_PARAMS,
                        "unknown_toolset",
                        format!("unknown toolset {name}"),
                        "call agent.toolsets with action list",
                    ));
                }
            }
            // Enabling an already enabled group in the default all-tools mode must
            // preserve that mode, including namespaces the host registers later.
            if self.enabled.is_none() && (action == "enable" || requested.iter().all(|name| *name == "core"))
            {
                let rows: Vec<_> = known
                    .iter()
                    .map(|name| json!({"name":name,"enabled":true}))
                    .collect();
                return Ok((json!({"toolsets":rows}), false));
            }
            let enabled = self.enabled.get_or_insert_with(|| known.clone());
            for name in requested {
                if action == "enable" {
                    enabled.insert(name.to_string());
                } else {
                    enabled.remove(name);
                }
            }
            // Discovery always remains available, including the recovery switch.
            enabled.insert("core".to_string());
        }
        let rows: Vec<_> = known
            .iter()
            .map(|name| json!({"name":name,"enabled":self.enabled.as_ref().is_none_or(|s| s.contains(name))}))
            .collect();
        Ok((
            json!({"toolsets":rows}),
            before != self.enabled.clone().unwrap_or_else(|| known.clone()),
        ))
    }
}
/// Optional MCP settings from the project's agent settings file. These never grant permissions.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct McpSettings {
    /// Initial enabled toolsets; absent keeps every tool available.
    #[serde(skip)]
    pub enabled: Option<BTreeSet<String>>,
    /// Prefix concatenated to every MCP tool name.
    #[serde(default)]
    pub tool_prefix: String,
    /// Greatest accepted initialize version (ISO date).
    pub max_protocol_version: Option<String>,
    /// Compact mode (ADR-15305): `tools/list` answers only `find_tool`, `describe_tool`,
    /// `call_tool` and the always-on essentials, and the client drives the rest through
    /// `find_tool`/`describe_tool`/`call_tool`.
    #[serde(default)]
    pub compact: bool,
    /// `tools/list` answers every tool's full description and parameter schema, where the default
    /// is a one-line summary and the parameters' names and types (ADR-16775).
    #[serde(default)]
    pub full_schemas: bool,
    /// Most bytes of text one tool reply carries; a longer reply is capped and says so. Absent:
    /// [`DEFAULT_MAX_REPLY_BYTES`].
    pub max_reply_bytes: Option<usize>,
}

/// Most bytes of text one MCP tool reply carries when the settings name no cap.
pub const DEFAULT_MAX_REPLY_BYTES: usize = 64 * 1024;

/// The smallest cap the settings take: room for a capped reply's notice and a useful part.
pub const MIN_MAX_REPLY_BYTES: usize = 4096;

/// The always-on essentials kept visible in compact mode (ADR-15305), by MCP tool name. The
/// brief's "status" is `agent.hello` (the connection status handshake).
pub const COMPACT_ESSENTIALS: &[&str] = &["screenshot", "wait_until", "expect", "hello"];

/// The compact surface's own tools (ADR-15305), by MCP tool name.
pub const COMPACT_TOOLS: &[&str] = &["find_tool", "describe_tool", "call_tool"];

/// Whether `tool` is visible in compact mode.
#[must_use]
pub fn compact_keeps(tool: &str) -> bool {
    COMPACT_TOOLS.contains(&tool) || COMPACT_ESSENTIALS.contains(&tool)
}

impl McpSettings {
    /// Load settings, rejecting unreadable/malformed settings instead of broadening discovery.
    pub fn load(project: &Path) -> Result<Self, String> {
        #[derive(Default, Deserialize)]
        struct Toolsets {
            enabled: Option<BTreeSet<String>>,
        }
        #[derive(Default, Deserialize)]
        struct Config {
            #[serde(default)]
            toolsets: Toolsets,
            #[serde(default)]
            mcp: McpSettings,
        }
        let path = regia_core::brand::project_state_dir(project).join("agent.toml");
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(format!("cannot read MCP settings: {e}")),
        };
        let mut config: Config = toml::from_str(&text).map_err(|e| format!("invalid MCP settings: {e}"))?;
        config.mcp.enabled = config.toolsets.enabled;
        Ok(config.mcp)
    }
}
/// Search full schema without enabling tools. Name/namespace matches precede summary matches;
/// method-name matches precede description-only matches, then names break ties.
#[must_use]
pub fn find_methods(table: &Value, query: &str, limit: usize) -> Vec<Value> {
    let query = query.trim().to_ascii_lowercase();
    let mut matches = Vec::new();
    if let Some(rows) = table["methods"].as_array() {
        for row in rows {
            let Some(name) = row["name"].as_str() else {
                continue;
            };
            let summary = row["description"].as_str().unwrap_or("");
            let lower = name.to_ascii_lowercase();
            let score = if lower == query {
                0
            } else if lower.starts_with(&format!("{query}.")) {
                1
            } else if lower.contains(&query) {
                2
            } else if summary.to_ascii_lowercase().contains(&query) {
                4
            } else {
                continue;
            };
            matches.push((score, name, summary));
        }
    }
    matches.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));
    matches.into_iter().take(limit.min(100)).map(|(_,name,summary)| json!({"name":name,"summary":summary.lines().next().unwrap_or(""),"toolset":suggested(name),"toolsets":memberships(name)})).collect()
}
/// Handle discovery on the unfiltered JSON-RPC transport.
pub(crate) fn call(world: &mut World, method: &str, params: &Value) -> Result<Value, RpcError> {
    let _span = tracing::trace_span!("agent_toolsets", method).entered();
    let probe = crate::params::opt_str(params, "check_method")?;
    let caller = crate::scope::current_caller(world);
    if let (Some(name), Some(scope)) = (probe, caller.as_ref())
        && !scope.allows_method(name)
    {
        return Err(scope.denied_error(name, schema::Permission::Read));
    }
    let table = schema::schema_call(
        &json!({}),
        world.get_resource::<crate::extension::AgentExtension>(),
        crate::plugins::schema_rows(world),
        world
            .get_resource::<crate::agent_tools::ProvidedMethods>()
            .map(|provided| provided.0.clone())
            .unwrap_or_default(),
    )?;
    // A disabled MCP call asks the authoritative host to check its permission first.
    // This probe executes no target handler and cannot widen a permission class.
    if let Some(name) = probe {
        let permission = table["methods"]
            .as_array()
            .and_then(|rows| rows.iter().find(|r| r["name"] == name))
            .and_then(|row| row["permission"].as_str())
            .and_then(schema::Permission::from_name)
            .ok_or_else(|| RpcError::invalid_params("unknown check_method"))?;
        if let Some(scope) = caller.as_ref()
            && !scope.allows_permission(permission)
        {
            return Err(scope.denied_error(name, permission));
        }
        if let Some(permissions) = world.get_resource::<crate::safety::AgentPermissions>()
            && !permissions.allows(permission)
        {
            return Err(permissions.denied_error(permission));
        }
    }
    if method == "agent.find_methods" {
        let query = crate::params::opt_str(params, "query")?
            .filter(|q| !q.trim().is_empty())
            .ok_or_else(|| RpcError::invalid_params("query must be a nonempty string"))?;
        let limit = match params.get("limit") {
            None | Some(Value::Null) => 20,
            Some(v) => v
                .as_u64()
                .ok_or_else(|| RpcError::invalid_params("limit must be a non-negative integer"))?
                .min(100) as usize,
        };
        return Ok(json!({"methods": find_methods(&table,query,limit)}));
    }
    let mut selection = world.remove_resource::<Selection>().unwrap_or_default();
    let result = selection.apply(params, &table).map(|(v, _)| v);
    world.insert_resource(selection);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_tool_probe_hides_out_of_scope_names() {
        let mut world = World::new();
        world.insert_resource(crate::scope::AgentCaller(std::sync::Arc::new(
            crate::scope::ToolScope::new(
                "probe-test",
                [schema::Permission::Read],
                vec!["agent.toolsets".into()],
            ),
        )));
        for name in ["render.set_contact_shadows", "outside.never_registered"] {
            let error = call(
                &mut world,
                "agent.toolsets",
                &json!({"action":"list", "check_method":name}),
            )
            .expect_err("outside scope");
            assert_eq!(error.data.expect("data")["code"], crate::scope::TOOL_SCOPE_DENIED);
            assert!(!error.message.contains("unknown"));
        }
    }
}
