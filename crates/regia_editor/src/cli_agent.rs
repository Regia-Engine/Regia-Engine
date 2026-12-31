// SPDX-License-Identifier: MPL-2.0
//! `cli.commands`: the `regia` command line as data (ADR-16920, `book/agents/cli-conventions.md`).
//!
//! An agent that is about to write a `regia` command line reads the commands, their flags and their
//! exit codes here instead of running `--help`. The data is `regia_project_upgrade::cli_reference`,
//! which the CLI's own tests keep equal to its parser; the editor does not link the CLI.

use regia_agent::extension::AgentHandler;
use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_project_upgrade::cli_reference;
use serde_json::Value;

/// `cli.commands { command? }`: every command name and the general exit codes, or the usage, flags and
/// exit codes of one command and the commands below it.
///
/// # Errors
///
/// `F0002` when `command` is not a string, `cli_command_unknown` when `regia` has no such command.
fn commands(_world: &mut regia_ecs::prelude::World, params: &Value) -> Result<Value, RpcError> {
    let command = match params.get("command") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.as_str()),
        Some(_) => return Err(RpcError::wrong_type("command", "string")),
    };
    cli_reference::describe(command).ok_or_else(|| {
        RpcError::new(
            INVALID_PARAMS,
            "cli_command_unknown",
            format!("regia has no command `{}`", command.unwrap_or_default()),
            "call cli.commands without parameters for the names; write the words after `regia`, without flags",
        )
    })
}

/// The schema and handler, registered by `agent_ext::install`.
#[must_use]
pub fn agent_method() -> (MethodSchema, AgentHandler) {
    (
        MethodSchema {
            name: "cli.commands",
            tool: "cli_commands",
            description: "The regia command line as data: every command name and the general exit codes, or with command the usage, flags and exit codes of that command and those below it. Nothing is run. See book/agents/cli-conventions.md.",
            params: &[ParamSchema {
                name: "command",
                kind: "string",
                required: false,
                description: "The words after regia, for example package or logs triage. Omit for the list of names.",
            }],
            result: "{ commands, exit_codes }",
            mutating: false,
            permission: Permission::Read,
        },
        commands,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_agent::protocol::{Request, Response};
    use regia_agent::server::Inbound;
    use regia_app::prelude::*;
    use serde_json::json;

    /// `cli.commands` through the editor host.
    fn call(params: Value) -> Response {
        call_method("cli.commands", params)
    }

    /// One call through the editor host: the permission check, the parameter gate and the handler.
    fn call_method(method: &str, params: Value) -> Response {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins)
            .add_plugins(regia_agent::AgentPlugin);
        crate::agent_ext::install(app.world_mut());
        let (inbox, requests) = crossbeam_channel::unbounded();
        app.insert_resource(regia_agent::AgentInbox(requests));
        let (reply, response) = crossbeam_channel::bounded(1);
        inbox
            .send(Inbound {
                request: Request {
                    jsonrpc: "2.0".into(),
                    id: Some(json!(1)),
                    method: method.into(),
                    params,
                },
                reply,
            })
            .expect("queue request");
        for _ in 0..8 {
            app.update();
            if let Ok(answer) = response.try_recv() {
                return answer;
            }
        }
        panic!("no answer");
    }

    #[test]
    fn cli_commands_through_the_protocol_dispatcher() {
        let list = call(json!({})).result.expect("the list");
        let names = list["commands"].as_array().expect("names");
        for name in ["completions", "logs triage", "package"] {
            assert!(names.contains(&json!(name)), "{name}");
        }
        assert_eq!(list["exit_codes"][2]["code"], json!(2));

        let package = call(json!({ "command": "package" })).result.expect("package");
        let row = &package["commands"][0];
        assert_eq!(row["command"], json!("package"));
        assert!(
            row["flags"]
                .as_array()
                .expect("flags")
                .contains(&json!("--project")),
            "{row}"
        );

        for (params, expected) in [
            (json!({ "command": "warp" }), "cli_command_unknown"),
            (json!({ "command": 3 }), "F0002"),
        ] {
            let error = call(params).error.expect(expected);
            assert_eq!(error.data.expect("data")["code"], json!(expected));
        }
    }

    #[test]
    fn the_cli_contract_matches_the_schema() {
        let (schema, _) = agent_method();
        assert_eq!(schema.permission, Permission::Read);
        let contract = regia_agent::contract::contract(schema.name).expect("contract");
        assert_eq!(contract.errors, ["cli_command_unknown"]);
        let example: Value = serde_json::from_str(contract.example).expect("example");
        assert!(cli_reference::describe(example["command"].as_str()).is_some());
        let explained = call_method("errors.explain", json!({ "code": "cli_command_unknown" }));
        assert!(explained.error.is_none(), "{:?}", explained.error);
    }
}
