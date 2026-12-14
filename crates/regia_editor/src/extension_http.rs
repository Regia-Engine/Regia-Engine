// SPDX-License-Identifier: MPL-2.0
//! Opt-in loopback HTTP calls through ordinary agent dispatch (ADR-12514).

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::time::{Duration, Instant};

use regia_agent::LocalReply;
use regia_agent::mcp_http::{self, Admitted, BodyKind, HttpPolicy};
use regia_agent::protocol::{INVALID_PARAMS, Request, Response, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use serde::Deserialize;
use serde_json::{Value, json};

const MAX_CLIENTS: usize = 16;
const MAX_BODY: usize = 64 * 1024;
const MAX_REQUEST: usize = mcp_http::MAX_HEAD_BYTES + MAX_BODY;
const LIFETIME: Duration = Duration::from_secs(30);
const PUMP_BUDGET: usize = 4;

type Handler = fn(&mut World, &Value) -> Result<Value, RpcError>;

struct Client {
    stream: TcpStream,
    since: Instant,
    input: Vec<u8>,
    output: Vec<u8>,
    written: usize,
    pending: Option<(Value, crossbeam_channel::Receiver<Response>)>,
}

#[derive(Resource)]
struct Endpoint {
    listener: TcpListener,
    address: SocketAddr,
    policy: HttpPolicy,
    methods: BTreeSet<String>,
    clients: Vec<Client>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Control {
    action: Option<String>,
    methods: Vec<String>,
}

fn bad(code: &str, message: impl Into<String>) -> RpcError {
    RpcError::new(INVALID_PARAMS, code, message, "see book/agents/extension-http.md")
}

fn status(endpoint: Option<&Endpoint>) -> Value {
    endpoint.map_or_else(
        || json!({"running":false}),
        |e| json!({"running":true,"url":format!("http://{}/extension",e.address),"methods":e.methods}),
    )
}

fn control(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let args: Control = serde_json::from_value(params.clone())
        .map_err(|_| bad("http_bad_params", "expected action and an exact methods list"))?;
    match args.action.as_deref().unwrap_or("status") {
        "status" => Ok(status(world.get_resource::<Endpoint>())),
        "stop" => {
            world.remove_resource::<Endpoint>();
            Ok(status(None))
        }
        "start" => {
            if world.contains_resource::<Endpoint>() {
                return Err(bad("http_already_running", "stop the active endpoint first"));
            }
            let known: BTreeSet<_> = regia_agent::schema::method_names()
                .into_iter()
                .chain(
                    world
                        .get_resource::<regia_agent::extension::AgentExtension>()
                        .map(|extension| extension.method_names())
                        .unwrap_or_default(),
                )
                .map(str::to_owned)
                .chain(regia_agent::plugins::method_names(world))
                .collect();
            if args.methods.is_empty()
                || args.methods.len() > 64
                || args
                    .methods
                    .iter()
                    .any(|m| m == "editor.extension_http" || !known.contains(m.as_str()))
            {
                return Err(bad(
                    "http_bad_capabilities",
                    "grant 1–64 registered exact methods; endpoint management cannot be granted",
                ));
            }
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                .map_err(|_| bad("http_io", "could not bind loopback"))?;
            listener
                .set_nonblocking(true)
                .map_err(|_| bad("http_io", "could not set nonblocking mode"))?;
            let address = listener
                .local_addr()
                .map_err(|_| bad("http_io", "could not read bound address"))?;
            let token = regia_agent::endpoint::new_token();
            let endpoint = Endpoint {
                listener,
                address,
                policy: HttpPolicy {
                    token: token.clone(),
                    path: "/extension".into(),
                    loopback_bind: true,
                    allowed_origins: vec![],
                    max_body: MAX_BODY,
                },
                methods: args.methods.into_iter().collect(),
                clients: vec![],
            };
            let mut out = status(Some(&endpoint));
            out["token"] = json!(token);
            world.insert_resource(endpoint);
            Ok(out)
        }
        _ => Err(bad("http_bad_params", "action is status, start or stop")),
    }
}

fn answer(client: &mut Client, status: u16, value: &Value) {
    let body = value.to_string();
    client.output = format!("HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\r\n{body}",mcp_http::status_text(status), body.len()).into_bytes();
}

fn refuse(client: &mut Client, status: u16, code: &str) {
    answer(client, status, &json!({"error":{"reason":code}}));
}

fn rpc_answer(client: &mut Client, id: Value, result: Result<Value, RpcError>) {
    let response = match result {
        Ok(value) => Response::ok(id, value),
        Err(error) => Response::err(id, error),
    };
    answer(client, 200, &json!(response));
}

fn request(client: &mut Client, policy: &HttpPolicy) -> Result<Option<Request>, (u16, &'static str)> {
    let Some(end) = mcp_http::head_end(&client.input) else {
        return if client.input.len() > mcp_http::MAX_HEAD_BYTES {
            Err((431, "head_too_large"))
        } else {
            Ok(None)
        };
    };
    let head = mcp_http::parse_head(&client.input[..end]).map_err(|e| (e.status, e.reason))?;
    let admitted = mcp_http::admit(policy, &head).map_err(|e| (e.status, e.reason))?;
    let Admitted::Post { body_len } = admitted else {
        return Err((405, "method_not_allowed"));
    };
    if client.input.len() < end + body_len {
        return Ok(None);
    }
    if client.input.len() != end + body_len {
        return Err((400, "http_extra_bytes"));
    }
    let (kind, value) = mcp_http::classify_body(&client.input[end..]).map_err(|e| (e.status, e.reason))?;
    if !matches!(kind, BodyKind::Request { .. }) {
        return Err((400, "http_request_required"));
    }
    let request: Request = serde_json::from_value(value).map_err(|_| (400, "http_bad_request"))?;
    if !request.params.is_object() {
        return Err((400, "http_bad_request"));
    }
    Ok(Some(request))
}

/// Pumps bounded nonblocking IO and dispatches on the editor world. No listener is created here.
pub fn tick(world: &mut World) {
    let Some(mut endpoint) = world.remove_resource::<Endpoint>() else {
        return;
    };
    let _span = tracing::info_span!("editor_extension_http").entered();
    for _ in 0..PUMP_BUDGET {
        if endpoint.clients.len() == MAX_CLIENTS {
            break;
        }
        match endpoint.listener.accept() {
            Ok((stream, peer)) if peer.ip().is_loopback() => {
                if stream.set_nonblocking(true).is_ok() {
                    endpoint.clients.push(Client {
                        stream,
                        since: Instant::now(),
                        input: vec![],
                        output: vec![],
                        written: 0,
                        pending: None,
                    });
                }
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    let mut dispatches = 0;
    endpoint.clients.retain_mut(|client| {
        if client.since.elapsed() >= LIFETIME {
            return false;
        }
        if let Some((id, receiver)) = &client.pending {
            match receiver.try_recv() {
                Ok(mut response) => {
                    response.id = id.clone();
                    answer(client, 200, &json!(response));
                    client.pending = None;
                }
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    refuse(client, 503, "http_reply_closed");
                    client.pending = None;
                }
                Err(crossbeam_channel::TryRecvError::Empty) => return true,
            }
        }
        if client.output.is_empty() {
            let mut bytes = [0; 8192];
            match client.stream.read(&mut bytes) {
                Ok(0) if client.input.is_empty() => return false,
                Ok(0) => {}
                Ok(count) => {
                    if client.input.len() + count > MAX_REQUEST {
                        refuse(client, 413, "body_too_large");
                    } else {
                        client.input.extend_from_slice(&bytes[..count]);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(_) => return false,
            }
            if client.output.is_empty() && dispatches < PUMP_BUDGET {
                match request(client, &endpoint.policy) {
                    Ok(Some(request)) => {
                        dispatches += 1;
                        let id = request.id.unwrap_or(Value::Null);
                        if !endpoint.methods.contains(&request.method) {
                            rpc_answer(
                                client,
                                id,
                                Err(bad(
                                    "http_capability_denied",
                                    "method is outside this endpoint's grant",
                                )),
                            );
                        } else {
                            match regia_agent::call_local(
                                world,
                                &request.method,
                                request.params,
                                Some("extension:http"),
                            ) {
                                LocalReply::Done(result) => rpc_answer(client, id, result),
                                LocalReply::Pending(receiver) => client.pending = Some((id, receiver)),
                            }
                        }
                    }
                    Ok(None) => {}
                    Err((status, code)) => refuse(client, status, code),
                }
            }
        }
        if client.output.is_empty() {
            return true;
        }
        match client.stream.write(&client.output[client.written..]) {
            Ok(0) => false,
            Ok(count) => {
                client.written += count;
                client.written < client.output.len()
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => true,
            Err(_) => false,
        }
    });
    world.insert_resource(endpoint);
}

/// Pumps the windowed host and schedules its next poll while the opt-in listener is active.
/// Idle egui hosts otherwise stop updating before a new socket request can be read.
pub fn frame_tick(world: &mut World, ctx: &egui::Context) {
    tick(world);
    if world.contains_resource::<Endpoint>() {
        ctx.request_repaint_after(Duration::from_millis(16));
    }
}

/// The endpoint controller; it requires the tools permission and never reveals a token on status.
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.extension_http",
            tool: "extension_http",
            description: "Start/stop the opt-in loopback extension HTTP endpoint with exact method grants. Only start returns its new bearer token.",
            params: &[
                ParamSchema {
                    name: "action",
                    kind: "string",
                    required: false,
                    description: "status (default), start or stop.",
                },
                ParamSchema {
                    name: "methods",
                    kind: "array",
                    required: false,
                    description: "1–64 exact registered method names for start.",
                },
            ],
            result: "{ running, url?, methods?, token? }",
            mutating: true,
            permission: Permission::Tools,
        },
        control as Handler,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client(bytes: &[u8]) -> Client {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("listener");
        let stream = TcpStream::connect(listener.local_addr().expect("address")).expect("connect");
        let (_peer, _) = listener.accept().expect("accept");
        Client {
            stream,
            since: Instant::now(),
            input: bytes.to_vec(),
            output: vec![],
            written: 0,
            pending: None,
        }
    }

    fn policy() -> HttpPolicy {
        HttpPolicy {
            token: "test-token".into(),
            path: "/extension".into(),
            loopback_bind: true,
            allowed_origins: vec![],
            max_body: MAX_BODY,
        }
    }

    fn head(body: &str) -> Vec<u8> {
        format!("POST /extension HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer test-token\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",body.len()).into_bytes()
    }

    #[test]
    fn http_framing_refuses_batches_notifications_extra_bytes_and_bad_params() {
        for (body, code) in [
            ("[]", "batch_unsupported"),
            (
                r#"{"jsonrpc":"2.0","method":"editor.get_selection","params":{}}"#,
                "http_request_required",
            ),
            (
                r#"{"jsonrpc":"2.0","id":1,"method":"editor.get_selection","params":[]}"#,
                "http_bad_request",
            ),
            ("{", "not_json"),
        ] {
            assert_eq!(
                request(&mut client(&head(body)), &policy())
                    .expect_err("refused")
                    .1,
                code
            );
        }
        let mut bytes = head(r#"{"jsonrpc":"2.0","id":1,"method":"editor.get_selection","params":{}}"#);
        bytes.extend_from_slice(b"second request");
        assert_eq!(
            request(&mut client(&bytes), &policy())
                .expect_err("extra bytes")
                .1,
            "http_extra_bytes"
        );
        let mut partial = client(b"POST /extension HTTP/1.1\r\n");
        assert!(request(&mut partial, &policy()).expect("incomplete").is_none());
        partial.input.resize(mcp_http::MAX_HEAD_BYTES + 1, b'x');
        assert_eq!(
            request(&mut partial, &policy()).expect_err("head cap"),
            (431, "head_too_large")
        );
        let oversized = format!(
            "POST /extension HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer test-token\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            MAX_BODY + 1
        );
        assert_eq!(
            request(&mut client(oversized.as_bytes()), &policy()).expect_err("body cap"),
            (413, "body_too_large")
        );
    }

    #[test]
    fn http_control_refuses_wildcards_unknown_fields_and_self_grants() {
        let mut world = World::new();
        crate::agent_ext::install(&mut world);
        for params in [
            json!({"action":"start","methods":["editor.*"]}),
            json!({"action":"start","methods":["editor.extension_http"]}),
            json!({"action":"start","methods":["editor.get_selection"],"bind":"0.0.0.0"}),
        ] {
            assert!(control(&mut world, &params).is_err());
            assert!(!world.contains_resource::<Endpoint>());
        }
    }
}
