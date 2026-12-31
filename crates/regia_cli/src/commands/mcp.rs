// SPDX-License-Identifier: MPL-2.0
//! `regia mcp [--project DIR] [--attach|--headless] [--http [ADDR]]` — MCP server over stdio (or
//! Streamable HTTP, `mcp_http`) that attaches to a running Regia Engine app, and with `--headless`
//! starts a headless editor when none answers (`docs/specs/23-agent-native.md` § 2, ADR-014,
//! ADR-2346, ADR-2821).
//!
//! A started editor never outlives the adapter. The adapter holds the write end of the editor's
//! stdin and the editor runs with `--exit-on-stdin-eof`, so the kernel's closing of that pipe ends
//! it (saving, as on SIGTERM) however the adapter ends, SIGKILL included, on every platform. On a
//! normal end the adapter also waits for the editor and kills it after `--editor-timeout`.
//!
//! The tool list is generated from the protocol's own schema table (`regia_agent::schema`),
//! so `agent.hello`, `agent.schema` and MCP can never drift apart. MCP resources (§ 3.8)
//! forward to the matching protocol methods.
//!
//! The listing is short by default (ADR-16775): a one-line summary, the names and types of the
//! parameters and the MCP `readOnlyHint`. `agent.describe_tool` answers one full entry, and
//! `--full-schemas` lists them all. An old name of a method can be called and is not listed. A
//! reply longer than `--max-reply-bytes` is cut into parts that `reply_page` reads (`mcp_reply`).

use std::future::Future;
use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::{Args, Subcommand};
use regia_agent::client::{Client, ClientError};
use regia_agent::protocol::RpcError;
use regia_agent::{schema, tool_list};
use rmcp::{
    ErrorData as McpError, RoleServer, ServerHandler,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
        ListResourcesResult, ListToolsResult, ReadResourceRequestParams, ReadResourceResponse, Resource,
        ResourceContents, ResourceTemplate, ServerCapabilities, ServerConfig, Tool, ToolAnnotations,
    },
    service::{MaybeSendFuture, RequestContext},
};
use serde_json::{Value, json};
use tokio::task;

use super::mcp_reply::{Cap, PageError, ReplyStore};

/// The default of `--editor-timeout`: a cold editor on a loaded machine opens a device and its asset
/// database first.
pub const DEFAULT_EDITOR_TIMEOUT_SECS: u64 = 120;

/// Arguments of `regia mcp`.
#[derive(Debug, Clone, Args)]
#[command(args_conflicts_with_subcommands = true)]
pub struct McpArgs {
    /// A helper instead of a server (`regia mcp token`).
    #[command(subcommand)]
    pub command: Option<McpCommand>,
    /// Project directory (default current directory).
    #[arg(long, default_value = ".")]
    pub project: PathBuf,
    /// Attach to a running app and never start one (also what no flag does).
    #[arg(long, conflicts_with = "headless")]
    pub attach: bool,
    /// When no app of this project answers, start a headless editor for it, wait for its ready
    /// line and attach to it; it exits with this adapter. A running app is attached to and left
    /// alone.
    #[arg(long)]
    pub headless: bool,
    /// With --headless: the started editor opens no GPU device (view methods answer
    /// `editor_headless`).
    #[arg(long, requires = "headless")]
    pub no_gpu: bool,
    /// With --headless: the editor binary (default: `REGIA_EDITOR`, then `regia-editor` next to
    /// this `regia`, then on `PATH`).
    #[arg(long, value_name = "FILE", requires = "headless")]
    pub editor_bin: Option<PathBuf>,
    /// With --headless: seconds to wait for the editor's ready line, and for it to exit at the end.
    #[arg(long, value_name = "SECS", default_value_t = DEFAULT_EDITOR_TIMEOUT_SECS, requires = "headless")]
    pub editor_timeout: u64,
    /// Serve MCP over Streamable HTTP instead of stdio, on ADDR (default 127.0.0.1 on a free port;
    /// the URL and token file are written to .regia/agent/mcp_http.json).
    #[arg(long, value_name = "ADDR", num_args = 0..=1, default_missing_value = "127.0.0.1:0")]
    pub http: Option<std::net::SocketAddr>,
    /// With --http: allow a non-loopback ADDR (the bearer token then guards the endpoint).
    #[arg(long, requires = "http")]
    pub allow_remote: bool,
    /// With --http: also accept requests whose Origin header is this (repeatable); loopback
    /// origins are always accepted.
    #[arg(long = "allow-origin", value_name = "ORIGIN", requires = "http")]
    pub allow_origins: Vec<String>,
    /// With --http: the largest request body in bytes.
    #[arg(long, value_name = "BYTES", default_value_t = regia_agent::mcp_http::DEFAULT_MAX_BODY_BYTES, requires = "http")]
    pub http_max_body: usize,
    /// With --http: read the bearer token from this file instead of minting one per launch.
    #[arg(long, value_name = "FILE", requires = "http")]
    pub token_file: Option<PathBuf>,
    /// Comma-separated initial toolsets (default: project settings, then every tool).
    #[arg(long, value_delimiter = ',')]
    pub toolsets: Option<Vec<String>>,
    /// Prefix concatenated to every MCP tool name.
    #[arg(long)]
    pub tool_prefix: Option<String>,
    /// Refuse initialize requests newer than this ISO-date protocol version.
    #[arg(long)]
    pub max_protocol_version: Option<String>,
    /// Compact tool list (ADR-15305): answer `tools/list` with only find_tool, describe_tool,
    /// call_tool and the always-on essentials.
    #[arg(long)]
    pub compact: bool,
    /// List every tool with its full description and parameter schema. The default entry is a
    /// one-line summary and the parameters' names and types; describe_tool answers the full one.
    #[arg(long)]
    pub full_schemas: bool,
    /// Most bytes of text in one tool reply (default 65536, at least 4096). A longer reply says
    /// that it was capped, and reply_page reads the rest.
    #[arg(long, value_name = "BYTES")]
    pub max_reply_bytes: Option<usize>,
}

/// The helpers of `regia mcp`.
#[derive(Debug, Clone, Subcommand)]
pub enum McpCommand {
    /// Print the bearer token (or with --url the URL) of the running `regia mcp --http`, after
    /// checking its advertisement: a loopback URL and the token file minted in .regia/agent/.
    Token(McpTokenArgs),
}

/// Arguments of `regia mcp token`.
#[derive(Debug, Clone, Args)]
pub struct McpTokenArgs {
    /// Project directory (default current directory).
    #[arg(long, default_value = ".")]
    pub project: PathBuf,
    /// Print the endpoint URL instead of the token.
    #[arg(long)]
    pub url: bool,
}

/// Arguments of `regia agent --stdio`: the same stdio server as `regia mcp`, with no HTTP
/// listener and no editor (`headless` stays false, so this alias opens no window).
///
/// Every field of [`McpArgs`] is set here. A new field fails to compile until this function
/// names it, so the alias cannot grow a listener or a window by default.
pub fn stdio_alias_args() -> McpArgs {
    McpArgs {
        command: None,
        project: PathBuf::from("."),
        attach: false,
        headless: false,
        no_gpu: false,
        editor_bin: None,
        editor_timeout: DEFAULT_EDITOR_TIMEOUT_SECS,
        http: None,
        allow_remote: false,
        allow_origins: Vec::new(),
        http_max_body: regia_agent::mcp_http::DEFAULT_MAX_BODY_BYTES,
        token_file: None,
        toolsets: None,
        tool_prefix: None,
        max_protocol_version: None,
        compact: false,
        full_schemas: false,
        max_reply_bytes: None,
    }
}

/// Runs `regia mcp` as an async fn, returning after the MCP server loop ends.
pub async fn run(args: &McpArgs) -> Result<()> {
    if let Some(McpCommand::Token(token)) = &args.command {
        let advert = super::mcp_http::read_advert(&token.project)?;
        println!("{}", if token.url { &advert.url } else { &advert.token });
        return Ok(());
    }
    let project_dir = args
        .project
        .canonicalize()
        .with_context(|| format!("project directory {} not found", args.project.display()))?;
    // Held for the whole run: dropping it, or this process ending any other way, ends the editor.
    let editor = if args.headless && !args.attach {
        let args = args.clone();
        let project = project_dir.clone();
        let console = regia_cli::console::current();
        task::spawn_blocking(move || {
            let _console = console.enter();
            ManagedEditor::ensure(&args, &project)
        })
        .await
        .map_err(|e| anyhow::anyhow!("task join error: {e}"))??
    } else {
        None
    };
    let result = serve(args, project_dir).await;
    if let Some(editor) = editor {
        let console = regia_cli::console::current();
        let _ = task::spawn_blocking(move || {
            let _console = console.enter();
            drop(editor);
        })
        .await;
    }
    result
}

/// Serves MCP on the chosen transport until the client goes (stdio) or the process ends (HTTP).
async fn serve(args: &McpArgs, project_dir: PathBuf) -> Result<()> {
    let mut settings = regia_agent::toolsets::McpSettings::load(&project_dir).map_err(anyhow::Error::msg)?;
    if let Some(names) = &args.toolsets {
        settings.enabled = Some(names.iter().cloned().collect());
    }
    if let Some(prefix) = &args.tool_prefix {
        settings.tool_prefix.clone_from(prefix);
    }
    if let Some(version) = &args.max_protocol_version {
        settings.max_protocol_version = Some(version.clone());
    }
    if args.compact {
        settings.compact = true;
    }
    if args.full_schemas {
        settings.full_schemas = true;
    }
    if args.max_reply_bytes.is_some() {
        settings.max_reply_bytes = args.max_reply_bytes;
    }
    validate_settings(&settings)?;
    if let Some(bind) = args.http {
        let options = super::mcp_http::HttpOptions {
            settings,
            bind,
            allow_remote: args.allow_remote,
            allowed_origins: args.allow_origins.clone(),
            max_body: args.http_max_body,
            token_file: args.token_file.clone(),
        };
        return super::mcp_http::serve(project_dir, &options).await;
    }
    let server = McpServer::with_settings(project_dir, settings);
    let (stdin, stdout) = rmcp::transport::io::stdio();
    let running = rmcp::serve_server(server, (stdin, stdout))
        .await
        .map_err(|e| anyhow::anyhow!("MCP server failed to start: {e}"))?;
    running
        .waiting()
        .await
        .map_err(|e| anyhow::anyhow!("MCP server loop ended: {e}"))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// A headless editor this adapter started (ADR-2821)
// ---------------------------------------------------------------------------

/// Writes one line to stderr. Never panics: the client that reads it may be gone.
fn note(text: &str) {
    let _ = writeln!(regia_cli::console::stderr(), "regia mcp: {text}");
}

/// A running editor this adapter started. Dropping it ends the editor.
struct ManagedEditor {
    child: Child,
    /// The write end of the editor's stdin: closing it asks the editor to save and exit.
    stdin: Option<ChildStdin>,
    /// How long the end of the run waits for the editor.
    exit_timeout: Duration,
}

impl ManagedEditor {
    /// Attaches when an app of `project` answers (`Ok(None)`), else starts a headless editor.
    fn ensure(args: &McpArgs, project: &Path) -> Result<Option<Self>> {
        regia_agent::endpoint::read_assistant_token(&regia_agent::endpoint::agent_dir(project))
            .context("No assistant credential; run regia setup connect before starting MCP")?;
        if Client::connect_assistant(project).is_ok() {
            note("a running app answers; attaching to it");
            return Ok(None);
        }
        let sibling = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_path_buf));
        let program = super::editor::resolve_editor_bin(
            args.editor_bin.as_deref(),
            regia_core::brand::env_var("REGIA_EDITOR").ok().map(PathBuf::from),
            sibling.as_deref(),
        );
        let editor_args = super::editor::EditorArgs {
            command: None,
            project_dir: None,
            project: None,
            headless: true,
            no_gpu: args.no_gpu,
            game: None,
            exit_after_frames: None,
            play_on_start: false,
            exit_after_play_frames: None,
            timing_stamp: None,
            timing_cold: false,
            render_job: None,
            level: None,
            editor_bin: None,
        };
        let mut argv = super::editor::editor_argv(&editor_args, project);
        argv.push("--exit-on-stdin-eof".to_string());
        Self::start(&program, &argv, Duration::from_secs(args.editor_timeout)).map(Some)
    }

    /// Starts `program argv` and waits for its ready line.
    fn start(program: &Path, argv: &[String], timeout: Duration) -> Result<Self> {
        let mut child = Command::new(program)
            .args(argv)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| {
                anyhow::anyhow!(
                    "mcp_editor_start_failed: cannot start {}: {e} (build it with `cargo build -p regia_editor`, or pass --editor-bin / set REGIA_EDITOR)",
                    program.display()
                )
            })?;
        let stdin = child.stdin.take();
        let mut editor = Self {
            child,
            stdin,
            exit_timeout: timeout,
        };
        // The reader outlives the wait: a full pipe must never block the editor.
        let (lines, ready_lines) = mpsc::channel();
        if let Some(stdout) = editor.child.stdout.take() {
            std::thread::Builder::new()
                .name("regia-mcp-editor-out".into())
                .spawn(move || read_editor_output(stdout, &lines))
                .context("cannot start the editor output reader")?;
        }
        let ready = wait_for_ready(&ready_lines, &mut editor.child, timeout);
        match ready {
            Ok(ready) => {
                note(&format!(
                    "started a headless editor (pid {}): {}",
                    editor.child.id(),
                    ready["url"].as_str().unwrap_or("no url")
                ));
                Ok(editor)
            }
            Err(error) => {
                editor.kill();
                Err(error)
            }
        }
    }

    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for ManagedEditor {
    fn drop(&mut self) {
        // End of stream: the editor saves its dirty documents and exits.
        self.stdin = None;
        match wait_for_exit(&mut self.child, self.exit_timeout) {
            Some(status) => note(&format!("the headless editor exited: {status}")),
            None => {
                note("the headless editor did not exit in time; killing it");
                self.kill();
            }
        }
    }
}

/// Waits for `child` to exit, up to `timeout`.
fn wait_for_exit(child: &mut Child, timeout: Duration) -> Option<std::process::ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) if Instant::now() >= deadline => return None,
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(_) => return None,
        }
    }
}

/// Hands the editor's stdout lines to `lines` and to stderr, until the editor closes it.
fn read_editor_output(stdout: std::process::ChildStdout, lines: &mpsc::Sender<String>) {
    let mut reader = BufReader::new(stdout);
    let mut buffer = Vec::new();
    loop {
        buffer.clear();
        match reader.read_until(b'\n', &mut buffer) {
            Ok(0) | Err(_) => return,
            Ok(_) => {
                let line = String::from_utf8_lossy(&buffer);
                let line = line.trim_end();
                note(&format!("editor: {line}"));
                // Nobody waits for lines once the editor is ready.
                let _ = lines.send(line.to_string());
            }
        }
    }
}

/// Waits for the `{"event":"ready",...}` line.
///
/// # Errors
/// `mcp_editor_exited` when the editor ends first, `mcp_editor_ready_timeout` after `timeout`.
fn wait_for_ready(lines: &mpsc::Receiver<String>, child: &mut Child, timeout: Duration) -> Result<Value> {
    let deadline = Instant::now() + timeout;
    let mut open = true;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            anyhow::bail!(
                "mcp_editor_ready_timeout: the editor printed no ready line in {} s (raise it with --editor-timeout)",
                timeout.as_secs()
            );
        }
        if open {
            match lines.recv_timeout(left.min(Duration::from_millis(100))) {
                Ok(line) => {
                    if let Ok(value) = serde_json::from_str::<Value>(&line)
                        && value["event"] == "ready"
                    {
                        return Ok(value);
                    }
                    continue;
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => open = false,
            }
        } else {
            std::thread::sleep(left.min(Duration::from_millis(100)));
        }
        if let Ok(Some(status)) = child.try_wait() {
            // Lines already read come first: a ready line just before an exit still counts for
            // nothing, as there is no editor left to attach to.
            anyhow::bail!("mcp_editor_exited: the editor ended before its ready line: {status}");
        }
    }
}

// ---------------------------------------------------------------------------
// Tools: generated from the protocol schema table (specs/23 § 3)
// ---------------------------------------------------------------------------

/// The MCP tool list, one per protocol method that has a tool name.
fn tools() -> Vec<Tool> {
    schema::METHODS
        .iter()
        .filter(|method| !method.tool.is_empty())
        .map(|method| {
            let schema = method.params_json_schema();
            let Some(map) = schema.as_object() else {
                // params_json_schema always builds an object schema.
                unreachable!("schema params are always an object");
            };
            Tool::new(method.tool, method.description, map.clone())
                .with_annotations(ToolAnnotations::new().read_only(method.read_only()))
        })
        .collect()
}

/// `tool` with a one-line summary and the names, types and enum values of its parameters. The
/// tools a client needs to read a full entry keep theirs.
fn short_tool(mut tool: Tool) -> Tool {
    if !tool_list::FULL_ENTRY_TOOLS.contains(&tool.name.as_ref()) {
        tool.description = tool
            .description
            .map(|text| tool_list::short_summary(&text).into());
        tool.input_schema = Arc::new(tool_list::short_schema(&tool.input_schema));
    }
    tool
}

/// The attached app's own methods (the editor's `editor.*`, ADR-5628) as MCP tools, read from
/// its live `agent.schema` table: every entry that is not a built-in method and carries a tool
/// name no built-in method uses (a built-in name wins, as in `agent.schema`). Answers each tool
/// with the JSON-RPC method it calls, in table order, each tool name once.
fn host_tools(schema_table: &Value) -> Vec<(Tool, String)> {
    let mut seen = std::collections::BTreeSet::new();
    let Some(entries) = schema_table.get("methods").and_then(Value::as_array) else {
        return Vec::new();
    };
    entries
        .iter()
        .filter_map(|entry| {
            let name = entry.get("name")?.as_str()?;
            let tool = entry.get("tool")?.as_str()?;
            if tool.is_empty()
                || schema::method(name).is_some()
                || schema::method_by_tool(tool).is_some()
                || !seen.insert(tool.to_string())
            {
                return None;
            }
            let description = entry.get("description").and_then(Value::as_str).unwrap_or(name);
            let params = match entry.get("params") {
                Some(Value::Object(map)) if map.contains_key("type") => map.clone(),
                _ => {
                    let Value::Object(map) = json!({ "type": "object" }) else {
                        return None;
                    };
                    map
                }
            };
            // An app older than the mark states the two facts the mark is made of.
            let read_only = entry["read_only"]
                .as_bool()
                .unwrap_or(entry["mutating"] == json!(false) && entry["permission"] == json!("read"));
            Some((
                Tool::new(tool.to_string(), description.to_string(), params)
                    .with_annotations(ToolAnnotations::new().read_only(read_only)),
                name.to_string(),
            ))
        })
        .collect()
}

/// The old names in the attached app's schema table, each with the JSON-RPC method it calls. A
/// built-in tool's name is never an old name.
fn host_aliases(schema_table: &Value) -> Vec<(String, String)> {
    let entries = schema_table["methods"].as_array().into_iter().flatten();
    entries
        .filter_map(|entry| Some((entry["name"].as_str()?, entry["aliases"].as_array()?)))
        .flat_map(|(name, aliases)| {
            aliases
                .iter()
                .filter_map(Value::as_str)
                .filter(|alias| schema::method_by_tool(alias).is_none())
                .map(move |alias| (alias.to_string(), name.to_string()))
        })
        .collect()
}

/// Asks the attached app for its `agent.schema` table; no app, or an app that refuses the call,
/// has none (the built-in tools still work without an app).
fn fetch_host_table(conn: &Mutex<AppConnection>) -> Option<Value> {
    let mut guard = conn.lock().unwrap_or_else(PoisonError::into_inner);
    match guard.call("agent.schema", &json!({})) {
        Ok(table) => Some(table),
        Err(failure) => {
            tracing::debug!(target: "regia_mcp", "no host tools: {}", failure.message());
            None
        }
    }
}

/// The MCP content for a successful tool call. Image tools, and `call_tool` of an image tool,
/// become an image block plus a caption. A retired or unknown image target is an error. Any other
/// result is JSON text within `cap`, whose rest stays in `replies` for `reply_page`.
fn tool_success_blocks(
    tool_name: &str,
    arguments: &Value,
    call_result: &Value,
    replies: &mut ReplyStore,
    cap: &Cap,
) -> Result<Vec<ContentBlock>, String> {
    match regia_agent::mcp_content::image_content_blocks(tool_name, Some(arguments), call_result) {
        regia_agent::mcp_content::ImageContent::NotImage => {
            Ok(text_content(replies.json_blocks(call_result, cap)))
        }
        regia_agent::mcp_content::ImageContent::Blocks(blocks) => content_blocks_from_json(&blocks),
        regia_agent::mcp_content::ImageContent::Refused { code, message } => {
            Err(format!("{code}: {message}"))
        }
    }
}

/// The images inside a `steps` result, in step order, and the result with each image's base64
/// replaced by `"<image N>"` (its index among the image blocks) so the text block stays small.
/// A step result carries an image under `jpeg_base64`, `png_base64` or `diff_png_base64`.
fn split_step_images(result: &Value) -> (Vec<(String, &'static str)>, Value) {
    let mut images = Vec::new();
    let mut text = result.clone();
    let Some(steps) = text.get_mut("results").and_then(Value::as_array_mut) else {
        return (images, text);
    };
    for step in steps {
        let Some(inner) = step.get_mut("result").and_then(Value::as_object_mut) else {
            continue;
        };
        for (key, mime) in [
            ("jpeg_base64", "image/jpeg"),
            ("png_base64", "image/png"),
            ("diff_png_base64", "image/png"),
        ] {
            if let Some(Value::String(b64)) = inner.get_mut(key) {
                let label = format!("<image {}>", images.len());
                images.push((std::mem::replace(b64, label), mime));
            }
        }
    }
    (images, text)
}

fn content_blocks_from_json(blocks: &[Value]) -> Result<Vec<ContentBlock>, String> {
    let mut out = Vec::with_capacity(blocks.len());
    for block in blocks {
        match block.get("type").and_then(Value::as_str) {
            Some("image") => {
                let Some(data) = block.get("data").and_then(Value::as_str) else {
                    return Err("image block has no data".to_string());
                };
                let mime = block
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .unwrap_or("image/png");
                out.push(ContentBlock::image(data, mime));
            }
            Some("text") => {
                let text = block.get("text").and_then(Value::as_str).unwrap_or("");
                out.push(ContentBlock::text(text));
            }
            _ => return Err("image proxy returned an unknown content block".to_string()),
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Resources (specs/23 § 3.8)
// ---------------------------------------------------------------------------

/// A static resource, with the protocol method that serves it.
struct StaticResource {
    /// MCP resource URI, e.g. `regia://project`.
    uri: &'static str,
    /// Short resource name.
    name: &'static str,
    /// One-line description.
    description: &'static str,
    /// MIME type of the served text.
    mime_type: &'static str,
    /// The protocol method to call, and params for it.
    method: &'static str,
    params: Value,
    /// Which result field to serve as the text (the whole result when `None`).
    field: Option<&'static str>,
}

/// The fixed resources of `regia://` (specs/23 § 3.8).
const RESOURCES: &[StaticResource] = &[
    StaticResource {
        uri: "regia://project",
        name: "project",
        description: "Engine, app and project identity, subsystems and the agent configuration.",
        mime_type: "application/json",
        method: "project.info",
        params: Value::Null,
        field: None,
    },
    StaticResource {
        uri: "regia://project/brief",
        name: "project/brief",
        description: "The project brief.md text. Empty when the file is missing.",
        mime_type: "text/markdown",
        method: "project.brief",
        params: Value::Null,
        field: Some("text"),
    },
    StaticResource {
        uri: "regia://scene/current",
        name: "scene/current",
        description: "The current scene as canonical RON.",
        mime_type: "text/plain",
        method: "scene.serialize",
        params: Value::Null,
        field: Some("ron"),
    },
    StaticResource {
        uri: "regia://logs/recent",
        name: "logs/recent",
        description: "Recent engine log records.",
        mime_type: "application/json",
        method: "logs.read",
        params: Value::Null,
        field: None,
    },
    StaticResource {
        uri: "regia://protocol/schema.json",
        name: "protocol/schema",
        description: "The full protocol schema: every method, its parameters and permissions.",
        mime_type: "application/schema+json",
        method: "agent.schema",
        params: Value::Null,
        field: None,
    },
];

/// Resource templates (parameterised URIs), with the method and the param its argument fills.
struct TemplatedResource {
    /// RFC 6570 URI template.
    template: &'static str,
    /// The path segment pattern this template matches (`regia://types/{path}` → "types").
    prefix: &'static str,
    /// Short template name.
    name: &'static str,
    /// Description.
    description: &'static str,
    /// The protocol method to call.
    method: &'static str,
    /// Which parameter of that method the path suffix fills.
    param: &'static str,
    /// Which result field to serve as the text (the whole result when `None`).
    field: Option<&'static str>,
}

/// The templated resources of `regia://` (specs/23 § 3.8).
const TEMPLATES: &[TemplatedResource] = &[
    TemplatedResource {
        template: "regia://types/{path}",
        prefix: "types",
        name: "types",
        description: "JSON Schema, docs and an example of one reflected type.",
        method: "types.describe",
        param: "type",
        field: None,
    },
    TemplatedResource {
        template: "regia://assets/{id}",
        prefix: "assets",
        name: "assets",
        description: "Manifest entry and load state of one asset (path or id).",
        method: "assets.describe",
        param: "asset",
        field: None,
    },
    TemplatedResource {
        template: "regia://guide/{topic}",
        prefix: "guide",
        name: "guide",
        description: "One bundled agent-guide topic.",
        method: "agent.guide",
        param: "topic",
        field: None,
    },
    TemplatedResource {
        template: "regia://documents/{id}",
        prefix: "documents",
        name: "documents",
        description: "The text of one document open in the editor, unsaved edits included. resources/list has \
            the open ones; an id stays with its document until the editor closes.",
        method: "editor.document_read",
        param: "id",
        field: Some("text"),
    },
];

/// The open documents as resources, from an `editor.documents` result. A row without an id is left
/// out.
fn document_resources(result: &Value) -> Vec<Resource> {
    let text = |row: &Value, key: &str| row.get(key).and_then(Value::as_str).map(str::to_owned);
    result
        .get("documents")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let id = text(row, "id")?;
            let kind = text(row, "kind").unwrap_or_else(|| "document".to_owned());
            let label = text(row, "label").unwrap_or_else(|| id.clone());
            let mut description = format!("Open in the editor: {kind}");
            if let Some(path) = text(row, "path") {
                description.push_str(", ");
                description.push_str(&path);
            }
            if row.get("dirty").and_then(Value::as_bool) == Some(true) {
                description.push_str(", with unsaved edits");
            }
            Some(
                Resource::new(format!("regia://documents/{id}"), label)
                    .with_description(description)
                    .with_mime_type("text/plain"),
            )
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Shared state: lazy connection to the running app
// ---------------------------------------------------------------------------

/// Holds the lazily connected client and the project directory.
pub(crate) struct AppConnection {
    project_dir: PathBuf,
    /// `None` until a tool call connects, and again after a connection failure.
    client: Option<Client>,
}

/// Why a tool call failed. Every variant becomes a tool error the calling model can read.
pub(crate) enum CallFailure {
    /// No app advertised an endpoint, or connecting failed.
    NoApp(String),
    /// The app answered with a protocol error (bad parameters, unknown entity, …).
    Rpc(String),
    /// The connection broke and reconnecting did not help.
    Connection(String),
}

impl CallFailure {
    fn message(&self) -> String {
        match self {
            Self::NoApp(e) => format!(
                "no running Regia Engine app found ({e}). Start `regia mcp --headless` (it starts a \
                 headless editor), or start an app such as `regia editor --headless` or `cargo run -p \
                 hello_window`, then retry."
            ),
            Self::Rpc(e) => e.clone(),
            Self::Connection(e) => format!("connection to the app lost ({e}); is it still running?"),
        }
    }
}

impl AppConnection {
    fn new(project_dir: PathBuf) -> Self {
        Self {
            project_dir,
            client: None,
        }
    }

    /// Calls `method`. A broken connection is re-established once per call (the app may have been
    /// restarted); protocol errors are returned as they are, without retrying.
    pub(crate) fn call(&mut self, method: &str, params: &Value) -> Result<Value, CallFailure> {
        for attempt in 0..2 {
            if self.client.is_none() {
                match Client::connect_assistant(&self.project_dir) {
                    Ok(c) => self.client = Some(c),
                    Err(e) => return Err(CallFailure::NoApp(e.to_string())),
                }
            }
            let Some(client) = self.client.as_mut() else {
                continue;
            };
            match client.call(method, params.clone()) {
                Ok(v) => return Ok(v),
                Err(ClientError::Rpc(e)) => {
                    let hint = e
                        .data
                        .as_ref()
                        .and_then(|d| d.get("hint"))
                        .and_then(Value::as_str);
                    let code = e
                        .data
                        .as_ref()
                        .and_then(|d| d.get("code"))
                        .and_then(Value::as_str);
                    return Err(CallFailure::Rpc(match (code, hint) {
                        (Some(code), Some(hint)) => format!("{} [{code}] — {hint}", e.message),
                        _ => e.message,
                    }));
                }
                Err(e) => {
                    self.client = None;
                    if attempt == 1 {
                        return Err(CallFailure::Connection(e.to_string()));
                    }
                    tracing::info!(target: "regia_mcp", "connection failed ({e}); reconnecting once");
                }
            }
        }
        Err(CallFailure::Connection("reconnect failed".into()))
    }
}

// ---------------------------------------------------------------------------
// The MCP server struct
// ---------------------------------------------------------------------------

/// The `regia mcp` server implementing `rmcp::ServerHandler`.
pub struct McpServer {
    /// Tool definitions returned by `list_tools`.
    tools: Vec<Tool>,
    settings: regia_agent::toolsets::McpSettings,
    selection: Arc<Mutex<regia_agent::toolsets::Selection>>,
    /// Shared mutable connection state.
    conn: Arc<Mutex<AppConnection>>,
    /// The attached app's host tools (tool name → JSON-RPC method) from its last `agent.schema`.
    host: Arc<Mutex<std::collections::BTreeMap<String, String>>>,
    /// The long replies of this session that `reply_page` reads.
    replies: Arc<Mutex<ReplyStore>>,
    /// Log and diagnostics subscriptions (specs/23 § 3.7).
    diag: Arc<super::mcp_diag::DiagHub>,
}

impl McpServer {
    /// Build a session with validated project/CLI settings.
    pub fn with_settings(project_dir: PathBuf, settings: regia_agent::toolsets::McpSettings) -> Self {
        let mut enabled = settings.enabled.clone();
        if let Some(set) = &mut enabled {
            set.insert("core".into());
        }
        Self {
            tools: tools(),
            selection: Arc::new(Mutex::new(regia_agent::toolsets::Selection { enabled })),
            settings,
            conn: Arc::new(Mutex::new(AppConnection::new(project_dir))),
            host: Arc::new(Mutex::new(std::collections::BTreeMap::new())),
            replies: Arc::new(Mutex::new(ReplyStore::default())),
            diag: Arc::new(super::mcp_diag::DiagHub::new()),
        }
    }
}

impl McpServer {
    /// The reply cap of this session, with the words that name its paging tool.
    fn cap(&self) -> Cap {
        let prefix = &self.settings.tool_prefix;
        let how = if self.settings.compact {
            format!("{prefix}call_tool with name \"reply_page\" and params {{reply, offset: next_offset}}")
        } else {
            format!("{prefix}reply_page with this reply and offset = next_offset")
        };
        Cap {
            max_bytes: self
                .settings
                .max_reply_bytes
                .unwrap_or(regia_agent::toolsets::DEFAULT_MAX_REPLY_BYTES),
            next: format!("call {how} for the next part; the method does not run again"),
        }
    }
}

/// The tool a call really runs: `call_tool` answers as its target does, so a screenshot stays an
/// image. Answers the target's tool name and parameters.
fn carried<'a>(tool: &'a str, params: &'a Value) -> (&'a str, &'a Value) {
    let target = (tool == "call_tool")
        .then(|| params["name"].as_str())
        .flatten()
        .and_then(|name| schema::method_by_tool(name).or_else(|| schema::method(name)));
    target.map_or((tool, params), |method| (method.tool, &params["params"]))
}

/// `reply_page { reply, offset? }`, answered from this session's kept replies.
fn reply_page(params: &Value, replies: &ReplyStore, cap: &Cap) -> Result<CallToolResult, McpError> {
    let refused = |error: RpcError| McpError::invalid_params(error.message, error.data);
    if let Some(method) = schema::method("agent.reply_page") {
        method.check_keys(params).map_err(refused)?;
    }
    let reply = params["reply"]
        .as_str()
        .ok_or_else(|| refused(RpcError::invalid_params("reply must be the id of a capped reply")))?;
    let bad_offset = || {
        refused(RpcError::invalid_params(
            "offset must be the next_offset of a part of this reply",
        ))
    };
    let offset = match &params["offset"] {
        Value::Null => 0,
        value => value.as_u64().ok_or_else(bad_offset)?,
    };
    match replies.page(reply, offset, cap) {
        Ok(blocks) => Ok(CallToolResult::success(text_content(blocks))),
        Err(PageError::BadOffset) => Err(bad_offset()),
        Err(PageError::UnknownReply) => Ok(CallToolResult::error(vec![ContentBlock::text(
            "no kept reply has this id [F0003] — only the last few long replies are kept; call the method again",
        )])),
    }
}

fn text_content(blocks: Vec<String>) -> Vec<ContentBlock> {
    blocks.into_iter().map(ContentBlock::text).collect()
}

/// Re-reads the attached app's host tools into `host` and returns them; `None` (and `host`
/// unchanged) when no app answers. The old names of its methods go into `host` alone, so they can
/// be called and are not listed.
fn refresh_host_tools(
    conn: &Mutex<AppConnection>,
    host: &Mutex<std::collections::BTreeMap<String, String>>,
) -> Option<Vec<Tool>> {
    let table = fetch_host_table(conn)?;
    let found = host_tools(&table);
    let mut map = host.lock().unwrap_or_else(PoisonError::into_inner);
    map.clear();
    let mut tools = Vec::with_capacity(found.len());
    for (tool, method) in found {
        map.insert(tool.name.to_string(), method);
        tools.push(tool);
    }
    for (alias, method) in host_aliases(&table) {
        map.entry(alias).or_insert(method);
    }
    Some(tools)
}

fn validate_settings(settings: &regia_agent::toolsets::McpSettings) -> Result<()> {
    anyhow::ensure!(
        settings
            .tool_prefix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b)),
        "tool prefix must use ASCII letters, digits, _, - or ."
    );
    let min = regia_agent::toolsets::MIN_MAX_REPLY_BYTES;
    anyhow::ensure!(
        settings.max_reply_bytes.is_none_or(|bytes| bytes >= min),
        "max reply bytes must be at least {min}"
    );
    if let Some(version) = &settings.max_protocol_version {
        anyhow::ensure!(
            version.len() == 10
                && version.bytes().enumerate().all(|(i, b)| if i == 4 || i == 7 {
                    b == b'-'
                } else {
                    b.is_ascii_digit()
                }),
            "max protocol version must be YYYY-MM-DD"
        );
    }
    Ok(())
}

impl ServerHandler for McpServer {
    fn supported_protocol_versions(&self) -> std::borrow::Cow<'static, [rmcp::model::ProtocolVersion]> {
        match &self.settings.max_protocol_version {
            Some(cap) => std::borrow::Cow::Owned(
                rmcp::model::ProtocolVersion::KNOWN_VERSIONS
                    .iter()
                    .filter(|version| version.to_string() <= *cap)
                    .cloned()
                    .collect(),
            ),
            None => std::borrow::Cow::Borrowed(rmcp::model::ProtocolVersion::KNOWN_VERSIONS),
        }
    }
    fn initialize(
        &self,
        request: rmcp::model::InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<rmcp::model::InitializeResult, McpError>> + MaybeSendFuture + '_ {
        context.peer.set_peer_info(request.clone());
        self.diag.note_peer(context.peer.clone());
        let result = if self
            .settings
            .max_protocol_version
            .as_ref()
            .is_some_and(|cap| request.protocol_version.to_string() > *cap)
        {
            Err(McpError::invalid_request(
                "protocol_version_too_new: initialize version exceeds configured maximum",
                Some(
                    json!({"code":"protocol_version_too_new", "max_protocol_version":self.settings.max_protocol_version}),
                ),
            ))
        } else {
            self.negotiate_initialize(&request)
        };
        std::future::ready(result)
    }

    fn get_info(&self) -> ServerConfig {
        let prefix = &self.settings.tool_prefix;
        let entries = if self.settings.full_schemas || self.settings.compact {
            String::new()
        } else {
            format!(
                "tools/list gives a summary and the parameter names of each tool: {prefix}describe_tool answers one \
                 tool's full description, parameters, errors and limits, and {prefix}find_tool searches by text, \
                 toolset, tag and read_only (`--full-schemas` lists everything in full). "
            )
        };
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_tool_list_changed()
                .enable_resources()
                .enable_resources_subscribe()
                .build(),
        )
        .with_instructions(format!(
            "Regia engine agent protocol bridge (specs/23). Attaches to a running Regia Engine app \
             (`regia mcp --headless` starts a headless editor when none answers). Call agent.hello (tool: {prefix}hello) to \
             see protocol version and capabilities; agent.schema/guide describe every method. \
             Long operations answer a job id ({prefix}job_status polls it); {prefix}review_propose stages file \
             changes for the owner's review. {entries}A reply longer than {max_bytes} bytes is capped: its \
             first text block says so and how to read the rest.",
            prefix = self.settings.tool_prefix,
            max_bytes = self.cap().max_bytes,
        ))
        .with_server_info(Implementation::new("regia-mcp", env!("CARGO_PKG_VERSION")))
    }

    fn list_tools(
        &self,
        _request: Option<rmcp::model::PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, McpError>> + MaybeSendFuture + '_ {
        let mut tools = self.tools.clone();
        let selection = self.selection.clone();
        let prefix = self.settings.tool_prefix.clone();
        let conn = self.conn.clone();
        let host = self.host.clone();
        async move {
            // The attached app's own methods (the editor's) follow the built-in tools (ADR-5628).
            if let Ok(Some(extra)) = task::spawn_blocking(move || refresh_host_tools(&conn, &host)).await {
                tools.extend(extra);
            }
            let selected = selection.lock().unwrap_or_else(PoisonError::into_inner);
            let live_names: Vec<Value> = self
                .host
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .values()
                .map(|name| json!({"name":name}))
                .collect();
            let known = regia_agent::toolsets::names(&json!({"methods":live_names}));
            let unknown: Vec<String> = selected
                .enabled
                .as_ref()
                .map(|enabled| {
                    enabled
                        .iter()
                        .filter(|name| !known.contains(*name))
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            if !unknown.is_empty() {
                tracing::warn!(
                    target: "regia_mcp",
                    unknown_toolsets = ?unknown,
                    "ignoring unknown or not-yet-registered toolsets in tools/list"
                );
                note(&format!(
                    "ignoring unknown or not-yet-registered toolset(s): {}",
                    unknown.join(", ")
                ));
            }
            tools.retain(|tool| {
                let method = schema::method_by_tool(&tool.name)
                    .map(|m| m.name.to_string())
                    .or_else(|| {
                        self.host
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .get(tool.name.as_ref())
                            .cloned()
                    });
                method.is_some_and(|name| selected.allows(&name))
            });
            if self.settings.compact {
                // Compact mode (ADR-15305): keep only the three tools plus the always-on essentials.
                tools.retain(|tool| regia_agent::toolsets::compact_keeps(&tool.name));
            } else if !self.settings.full_schemas {
                tools = tools.into_iter().map(short_tool).collect();
            }
            for tool in &mut tools {
                tool.name = format!("{prefix}{}", tool.name).into();
            }
            let mut result = ListToolsResult::with_all_items(tools);
            if !unknown.is_empty() {
                let mut meta = rmcp::model::MetaObject::new();
                meta.0.insert("unknown_toolsets".to_string(), json!(unknown));
                result.meta = Some(meta);
            }
            Ok(result)
        }
    }

    fn list_resources(
        &self,
        _request: Option<rmcp::model::PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListResourcesResult, McpError>> + MaybeSendFuture + '_ {
        let mut resources: Vec<Resource> = RESOURCES
            .iter()
            .map(|r| {
                Resource::new(r.uri, r.name)
                    .with_description(r.description)
                    .with_mime_type(r.mime_type)
            })
            .collect();
        resources.push(
            Resource::new(regia_agent::diag_push::DIAGNOSTICS_LATEST_URI, "diagnostics/latest")
                .with_description(
                    "Latest editor, Lua and build diagnostics. Subscribe for a notification when an error changes.",
                )
                .with_mime_type("application/json"),
        );
        let conn = self.conn.clone();
        async move {
            // A game without the editor has no `editor.documents`, and there may be no app at all:
            // the fixed resources are listed either way.
            let open = task::spawn_blocking(move || {
                let mut guard = conn.lock().unwrap_or_else(PoisonError::into_inner);
                guard.call("editor.documents", &json!({}))
            })
            .await;
            if let Ok(Ok(result)) = open {
                resources.extend(document_resources(&result));
            }
            Ok(ListResourcesResult::with_all_items(resources))
        }
    }

    fn list_resource_templates(
        &self,
        _request: Option<rmcp::model::PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<rmcp::model::ListResourceTemplatesResult, McpError>> + MaybeSendFuture + '_
    {
        let templates: Vec<ResourceTemplate> = TEMPLATES
            .iter()
            .map(|t| ResourceTemplate::new(t.template, t.name).with_description(t.description))
            .collect();
        async move {
            Ok(rmcp::model::ListResourceTemplatesResult::with_all_items(
                templates,
            ))
        }
    }

    fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ReadResourceResponse, McpError>> + MaybeSendFuture + '_ {
        let conn = self.conn.clone();
        let uri = request.uri.clone();
        async move {
            if regia_agent::diag_push::parse_push_resource(&uri)
                == Some(regia_agent::diag_push::PushResource::Diagnostics)
            {
                let conn_fetch = conn.clone();
                let joined = task::spawn_blocking(move || fetch_push_bodies(&conn_fetch)).await;
                let diagnostics = match joined {
                    Ok((_, diagnostics)) => diagnostics,
                    Err(join_err) => {
                        return Err(McpError::internal_error(
                            format!("task join error: {join_err}"),
                            None,
                        ));
                    }
                };
                let text =
                    serde_json::to_string_pretty(&diagnostics).unwrap_or_else(|_| format!("{diagnostics:?}"));
                return Ok(ReadResourceResponse::Complete(
                    rmcp::model::ReadResourceResult::new(vec![ResourceContents::text(text, uri)]),
                ));
            }
            let Some((method, params, field)) = resource_call_for(&uri) else {
                return Err(McpError::resource_not_found(
                    format!("no regia:// resource {uri} (see resources/list)"),
                    None,
                ));
            };
            let call_method = method.clone();
            let joined = task::spawn_blocking(move || {
                let mut guard = conn.lock().unwrap_or_else(PoisonError::into_inner);
                guard.call(&call_method, &params)
            })
            .await;
            let value = match joined {
                Ok(Ok(value)) => value,
                Ok(Err(failure)) => {
                    return Err(McpError::internal_error(failure.message(), None));
                }
                Err(join_err) => {
                    return Err(McpError::internal_error(
                        format!("task join error: {join_err}"),
                        None,
                    ));
                }
            };
            let text = match field {
                Some(field) => {
                    let Some(text) = value.get(field).and_then(Value::as_str) else {
                        return Err(McpError::internal_error(
                            format!("the app's {method} result has no {field} text"),
                            None,
                        ));
                    };
                    text.to_string()
                }
                None => serde_json::to_string_pretty(&value).unwrap_or_else(|_| format!("{value:?}")),
            };
            Ok(ReadResourceResponse::Complete(
                rmcp::model::ReadResourceResult::new(vec![ResourceContents::text(text, uri)]),
            ))
        }
    }

    fn accepted_subscription_filter(
        &self,
        _requested: &rmcp::model::SubscriptionFilter,
    ) -> Option<rmcp::model::SubscriptionFilter> {
        let mut filter = rmcp::model::SubscriptionFilter::default();
        filter.resource_subscriptions = Some(vec![
            regia_agent::diag_push::LOGS_RECENT_URI.to_string(),
            regia_agent::diag_push::DIAGNOSTICS_LATEST_URI.to_string(),
        ]);
        Some(filter)
    }

    fn listen(
        &self,
        context: rmcp::service::SubscriptionContext,
    ) -> impl Future<Output = Result<(), McpError>> + MaybeSendFuture + '_ {
        let diag = self.diag.clone();
        let conn = self.conn.clone();
        let uris = context
            .accepted()
            .resource_subscriptions
            .clone()
            .unwrap_or_default();
        for uri in &uris {
            let _ = diag.subscribe(uri);
        }
        let sink = context.sink().clone();
        let sink_key = format!("{:?}", sink.id());
        diag.add_sink(sink_key.clone(), sink);
        ensure_diag_poller(diag.clone(), conn);
        async move {
            context.cancelled().await;
            diag.remove_sink(&sink_key);
            for uri in &uris {
                let _ = diag.unsubscribe(uri);
            }
            Ok(())
        }
    }

    // specs/23 § 3.7 names resources/subscribe. rmcp 3.9 deprecates the trait method in favor of
    // subscriptions/listen; both are implemented (ADR-16399).
    #[allow(deprecated)]
    fn subscribe(
        &self,
        request: rmcp::model::SubscribeRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<(), McpError>> + MaybeSendFuture + '_ {
        let diag = self.diag.clone();
        let conn = self.conn.clone();
        async move {
            diag.subscribe(&request.uri).map_err(|_| {
                McpError::resource_not_found(
                    format!(
                        "cannot subscribe to {} (subscribable: {} and {})",
                        request.uri,
                        regia_agent::diag_push::LOGS_RECENT_URI,
                        regia_agent::diag_push::DIAGNOSTICS_LATEST_URI
                    ),
                    None,
                )
            })?;
            ensure_diag_poller(diag, conn);
            Ok(())
        }
    }

    #[allow(deprecated)]
    fn unsubscribe(
        &self,
        request: rmcp::model::UnsubscribeRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<(), McpError>> + MaybeSendFuture + '_ {
        let diag = self.diag.clone();
        async move {
            diag.unsubscribe(&request.uri).map_err(|_| {
                McpError::resource_not_found(format!("cannot unsubscribe from {}", request.uri), None)
            })?;
            Ok(())
        }
    }

    fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<CallToolResponse, McpError>> + MaybeSendFuture + '_ {
        let conn = self.conn.clone();
        let host = self.host.clone();
        let tool_name = request
            .name
            .strip_prefix(&self.settings.tool_prefix)
            .map(str::to_string);
        let selection = self.selection.clone();
        let replies = self.replies.clone();
        let cap = self.cap();
        let arguments = request.arguments.clone();
        async move {
            let Some(tool_name) = tool_name else {
                return Err(McpError::method_not_found::<rmcp::model::CallToolRequestMethod>());
            };
            let params: Value = arguments.map(Value::Object).unwrap_or(Value::Null);
            let image_arguments = params.clone();
            let lookup = tool_name.clone();
            // `call_tool` checks its own envelope in the app, so only a well-formed one is a page.
            let (shape, shape_params) = carried(&tool_name, &params);
            if shape == "reply_page" {
                let replies = replies.lock().unwrap_or_else(PoisonError::into_inner);
                return reply_page(shape_params, &replies, &cap).map(CallToolResponse::Complete);
            }
            let shape = shape.to_string();
            let texts = |text: String| {
                let mut replies = replies.lock().unwrap_or_else(PoisonError::into_inner);
                text_content(replies.text_blocks(text, &cap))
            };
            if lookup == "toolsets" || lookup == "find_methods" {
                if let Some(method) = schema::method_by_tool(&lookup) {
                    method
                        .check_keys(&params)
                        .map_err(|e| McpError::invalid_params(e.message, e.data))?;
                }
                let conn = conn.clone();
                let table = task::spawn_blocking(move || {
                    let mut guard = conn.lock().unwrap_or_else(PoisonError::into_inner);
                    match guard.call("agent.schema", &json!({})) {
                        Ok(table) => Ok(table),
                        Err(error @ CallFailure::Rpc(_)) => Err(error),
                        Err(error @ CallFailure::Connection(_)) => Err(error),
                        Err(CallFailure::NoApp(_)) => {
                            let permissions = regia_agent::AgentPermissions::load(&guard.project_dir);
                            if permissions.allows(schema::Permission::Read) {
                                Ok(schema::schema_json())
                            } else {
                                let denied = permissions.denied_error(schema::Permission::Read);
                                Err(CallFailure::Rpc(json!(denied).to_string()))
                            }
                        }
                    }
                })
                .await
                .map_err(|e| McpError::internal_error(e.to_string(), None))?;
                let table = match table {
                    Ok(table) => table,
                    Err(failure) => {
                        return Ok(CallToolResponse::Complete(CallToolResult::error(texts(
                            failure.message(),
                        ))));
                    }
                };
                let result = if lookup == "toolsets" {
                    let (value, changed) = selection
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .apply(&params, &table)
                        .map_err(|e| McpError::invalid_params(e.message, e.data))?;
                    if changed {
                        context
                            .peer
                            .notify_tool_list_changed()
                            .await
                            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
                    }
                    value
                } else {
                    let query = params
                        .get("query")
                        .and_then(Value::as_str)
                        .filter(|q| !q.trim().is_empty())
                        .ok_or_else(|| McpError::invalid_params("query must be a nonempty string", None))?;
                    if query.len() > 1024 {
                        return Err(McpError::invalid_params(
                            "query may contain at most 1024 bytes",
                            None,
                        ));
                    }
                    let limit = match params.get("limit") {
                        None | Some(Value::Null) => 20,
                        Some(v) => v
                            .as_u64()
                            .ok_or_else(|| {
                                McpError::invalid_params("limit must be a non-negative integer", None)
                            })?
                            .min(100) as usize,
                    };
                    json!({"methods": regia_agent::toolsets::find_methods(&table, query, limit)})
                };
                return Ok(CallToolResponse::Complete(CallToolResult::success(texts(
                    result.to_string(),
                ))));
            }
            // The protocol client is blocking: run it off the async runtime.
            let joined = task::spawn_blocking(move || {
                // A built-in tool, else one of the attached app's host tools (read again once
                // when the name is not known yet: a client may call without listing first).
                let built_in = schema::method_by_tool(&lookup)
                    .map(|method| method.name)
                    .or_else(|| schema::alias_target(&lookup));
                let method = match built_in {
                    Some(name) => name.to_string(),
                    None => {
                        let known = host
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .get(&lookup)
                            .cloned();
                        known.or_else(|| {
                            refresh_host_tools(&conn, &host)?;
                            host.lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .get(&lookup)
                                .cloned()
                        })?
                    }
                };
                let mut guard = conn.lock().unwrap_or_else(PoisonError::into_inner);
                if !selection
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .allows(&method)
                {
                    if let Err(error) =
                        guard.call("agent.toolsets", &json!({"action":"list", "check_method":method}))
                    {
                        return Some(Err(error));
                    }
                    return Some(Err(CallFailure::Rpc(
                        json!({
                            "code":"toolset_disabled",
                            "toolset":regia_agent::toolsets::suggested(&method),
                            "hint":"enable this toolset with agent.toolsets"
                        })
                        .to_string(),
                    )));
                }
                Some(guard.call(&method, &params))
            })
            .await;
            let joined = match joined {
                Ok(None) => {
                    return Err(McpError::method_not_found::<rmcp::model::CallToolRequestMethod>());
                }
                Ok(Some(result)) => Ok(result),
                Err(join_err) => Err(join_err),
            };
            let call_result = match joined {
                Ok(Ok(value)) => value,
                Ok(Err(failure)) => {
                    return Ok(CallToolResponse::Complete(CallToolResult::error(texts(
                        failure.message(),
                    ))));
                }
                Err(join_err) => {
                    return Err(McpError::internal_error(
                        format!("task join error: {join_err}"),
                        None,
                    ));
                }
            };

            // A step list answers with each step's image, then the list result as text; a list
            // that stopped at a failing step is a tool error.
            if shape == "steps" {
                let (images, stripped) = split_step_images(&call_result);
                let mut blocks: Vec<ContentBlock> = images
                    .into_iter()
                    .map(|(b64, mime)| ContentBlock::image(b64, mime))
                    .collect();
                let mut replies = replies.lock().unwrap_or_else(PoisonError::into_inner);
                blocks.extend(text_content(replies.json_blocks(&stripped, &cap)));
                let failed = call_result.get("ok").and_then(Value::as_bool) == Some(false);
                let result = if failed {
                    CallToolResult::error(blocks)
                } else {
                    CallToolResult::success(blocks)
                };
                return Ok(CallToolResponse::Complete(result));
            }

            let mut replies = replies.lock().unwrap_or_else(PoisonError::into_inner);
            match tool_success_blocks(&tool_name, &image_arguments, &call_result, &mut replies, &cap) {
                Ok(blocks) => Ok(CallToolResponse::Complete(CallToolResult::success(blocks))),
                Err(message) => Ok(CallToolResponse::Complete(CallToolResult::error(vec![
                    ContentBlock::text(message),
                ]))),
            }
        }
    }
}

/// Logs and the composed diagnostics document. A method the app does not serve becomes a null
/// section, so polling still returns a document.
pub(crate) fn fetch_push_bodies(conn: &Mutex<AppConnection>) -> (Value, Value) {
    let mut guard = conn.lock().unwrap_or_else(PoisonError::into_inner);
    let logs = guard.call("logs.read", &Value::Null).unwrap_or(Value::Null);
    let editor = guard.call("editor.diagnostics", &json!({})).ok();
    let lua = guard.call("lua.errors", &json!({})).ok();
    let code = guard.call("editor.code_status", &json!({})).ok();
    let build = code.as_ref().map(|value| {
        json!({
            "diagnostics": value.get("diagnostics").cloned().unwrap_or_else(|| json!([]))
        })
    });
    let diagnostics =
        regia_agent::diag_push::compose_diagnostics(editor.as_ref(), lua.as_ref(), build.as_ref());
    (logs, diagnostics)
}

/// One background poll per hub. The quiet window is the hub clock, so tests of the watch do not
/// sleep. The task holds neither the hub nor the connection between polls, so it ends with its
/// session, and it asks the app for nothing while no client is subscribed.
fn ensure_diag_poller(diag: Arc<super::mcp_diag::DiagHub>, conn: Arc<Mutex<AppConnection>>) {
    if !diag.start_poller() {
        return;
    }
    let (diag, conn) = (Arc::downgrade(&diag), Arc::downgrade(&conn));
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(250)).await;
            let (Some(diag), Some(conn)) = (diag.upgrade(), conn.upgrade()) else {
                return;
            };
            if !diag.has_subscribers() {
                continue;
            }
            let Ok((logs, diagnostics)) = task::spawn_blocking(move || fetch_push_bodies(&conn)).await else {
                continue;
            };
            let now_ms = diag.now_ms();
            let uris = diag.observe_bodies(&logs, &diagnostics, now_ms);
            if !uris.is_empty() {
                diag.fanout(&uris).await;
            }
        }
    });
}

/// The resource URI scheme from before the rename (ADR-1388, ADR-1421): read for one release,
/// so an agent with an old URI written down still gets the resource.
const LEGACY_URI_SCHEME: &str = "ferrite://"; // rename-keep

/// Maps a `regia://` resource URI (or one with the legacy scheme) to the protocol call that
/// serves it: `(method, params, result-field-to-serve)`.
fn resource_call_for(uri: &str) -> Option<(String, Value, Option<&'static str>)> {
    let current;
    let uri = match uri.strip_prefix(LEGACY_URI_SCHEME) {
        Some(rest) => {
            current = format!("regia://{rest}");
            current.as_str()
        }
        None => uri,
    };
    for resource in RESOURCES {
        if resource.uri == uri {
            return Some((
                resource.method.to_string(),
                resource.params.clone(),
                resource.field,
            ));
        }
    }
    let rest = uri.strip_prefix("regia://")?;
    let (prefix, argument) = rest.split_once('/')?;
    if argument.is_empty() {
        return None;
    }
    for template in TEMPLATES {
        if template.prefix == prefix {
            let mut params = json!({});
            params[template.param] = json!(argument);
            return Some((template.method.to_string(), params, template.field));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_agent::protocol::{Endpoint, Response};
    use regia_agent::schema::MethodSchema;

    /// The editor's methods, which are registered by the editor and not in [`schema::METHODS`].
    const EDITOR_METHODS: &str = include_str!("../../../../docs/api-snapshots/editor-agent-methods.txt");

    /// A protocol error reaches the model as a readable message, without a reconnect or retry.
    #[test]
    fn protocol_errors_are_returned_not_retried() {
        let token = "t0ken".to_string();
        let server = regia_agent::server::start(token.clone()).expect("server");
        let dir = std::env::temp_dir().join(format!("regia-mcp-rpc-{}", std::process::id()));
        let agent_dir = regia_agent::endpoint::agent_dir(&dir);
        let endpoint = Endpoint {
            url: format!("ws://{}", server.addr),
            pid: 1,
            protocol: "0.2".into(),
            token_file: agent_dir.join("token").display().to_string(),
            app: "test".into(),
        };
        regia_agent::endpoint::write(&agent_dir, &endpoint, &token).expect("endpoint");
        regia_agent::endpoint::write_owner_only(&agent_dir, "assistant-token", token.as_bytes())
            .expect("assistant fixture credential");
        let inbox = server.inbox.clone();
        let answered = std::thread::spawn(move || {
            let mut n = 0;
            while let Ok(inbound) = inbox.recv_timeout(std::time::Duration::from_secs(2)) {
                n += 1;
                let id = inbound.request.id.clone().unwrap_or(Value::Null);
                let _ = inbound.reply.send(Response::err(
                    id,
                    RpcError::not_found("no field `x`", "check the names"),
                ));
            }
            n
        });
        let mut conn = AppConnection::new(dir.clone());
        let failure = conn.call("scene.set_property", &json!({ "path": "x" })).err();
        let message = failure.map(|f| f.message()).unwrap_or_default();
        assert!(
            message.contains("no field `x`") && message.contains("F0003"),
            "{message}"
        );
        drop(conn);
        assert_eq!(answered.join().unwrap_or(0), 1, "exactly one request, no retry");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The poller belongs to its server: when the session's hub and connection are dropped it ends,
    /// and with nobody subscribed it leaves the app alone.
    #[test]
    fn the_diagnostics_poller_ends_with_its_session_and_polls_only_for_subscribers() {
        let token = "t0ken".to_string();
        let server = regia_agent::server::start(token.clone()).expect("server");
        let dir = regia_test_utils::unique_temp_dir("mcp-poller");
        let agent_dir = regia_agent::endpoint::agent_dir(&dir);
        let endpoint = Endpoint {
            url: format!("ws://{}", server.addr),
            pid: 1,
            protocol: "0.2".into(),
            token_file: agent_dir.join("token").display().to_string(),
            app: "test".into(),
        };
        regia_agent::endpoint::write(&agent_dir, &endpoint, &token).expect("endpoint");
        regia_agent::endpoint::write_owner_only(&agent_dir, "assistant-token", token.as_bytes())
            .expect("assistant fixture credential");
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let inbox = server.inbox.clone();
        let counted = Arc::clone(&calls);
        std::thread::spawn(move || {
            while let Ok(inbound) = inbox.recv_timeout(Duration::from_secs(10)) {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let id = inbound.request.id.clone().unwrap_or(Value::Null);
                let _ = inbound
                    .reply
                    .send(Response::err(id, RpcError::not_found("none", "none")));
            }
        });
        let served = || calls.load(std::sync::atomic::Ordering::SeqCst);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let hub = Arc::new(super::super::mcp_diag::DiagHub::new());
            let conn = Arc::new(Mutex::new(AppConnection::new(dir.clone())));
            let uri = regia_agent::diag_push::LOGS_RECENT_URI;
            hub.subscribe(uri).expect("subscribe");
            ensure_diag_poller(Arc::clone(&hub), Arc::clone(&conn));
            let wait = async |done: &dyn Fn() -> bool| {
                for _ in 0..200 {
                    if done() {
                        return true;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                false
            };
            assert!(wait(&|| served() > 0).await, "a subscriber is polled for");

            hub.unsubscribe(uri).expect("unsubscribe");
            tokio::time::sleep(Duration::from_secs(1)).await;
            let idle = served();
            tokio::time::sleep(Duration::from_secs(1)).await;
            assert_eq!(served(), idle, "nobody is subscribed");
            hub.subscribe(uri).expect("subscribe again");
            assert!(wait(&|| served() > idle).await, "polling goes on");

            let (weak_hub, weak_conn) = (Arc::downgrade(&hub), Arc::downgrade(&conn));
            drop((hub, conn));
            assert!(
                wait(&|| weak_hub.strong_count() == 0 && weak_conn.strong_count() == 0).await,
                "the poller lets the session go"
            );
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_tool_list_is_the_schema_table() {
        let tools = tools();
        let expected: Vec<&str> = schema::METHODS
            .iter()
            .filter(|m: &&MethodSchema| !m.tool.is_empty())
            .map(|m| m.tool)
            .collect();
        assert_eq!(tools.len(), expected.len(), "one tool per schema method");
        for tool in &tools {
            let method = schema::method_by_tool(tool.name.as_ref()).expect("tool maps to a method");
            assert_eq!(method.tool, tool.name.as_ref());
            assert!(
                tool.description.as_ref().is_some_and(|d| !d.is_empty()),
                "{} described",
                tool.name
            );
            assert!(tool.input_schema.contains_key("type"), "{} typed", tool.name);
        }
        for tool in [
            "hello",
            "spawn",
            "wait_until",
            "expect",
            "capture_sequence",
            "read_events",
        ] {
            assert!(
                expected.contains(&tool),
                "the M11 surface is exposed ({tool} missing)"
            );
        }
    }

    /// Lines before the ready line are skipped, whatever they are.
    #[test]
    fn the_ready_line_is_found_among_other_output() {
        let (tx, rx) = mpsc::channel();
        for line in [
            "not json",
            "{\"event\":\"other\"}",
            "{\"event\":\"ready\",\"url\":\"ws://x\"}",
        ] {
            tx.send(line.to_string()).expect("line");
        }
        // A real child to poll: this test's own binary listing its tests ends at once, so a wait
        // that looks at it first could only fail by reading the lines too late.
        let mut child = Command::new(std::env::current_exe().expect("exe"))
            .arg("--list")
            .stdout(Stdio::null())
            .spawn()
            .expect("child");
        let ready = wait_for_ready(&rx, &mut child, Duration::from_secs(600)).expect("ready");
        assert_eq!(ready["url"], "ws://x");
        let _ = child.wait();
    }

    #[test]
    fn unknown_tools_are_rejected_by_lookup() {
        assert!(schema::method_by_tool("unknown_tool").is_none());
    }

    /// The attached editor's methods become MCP tools (spec 23 § 2/§ 3, ADR-5628): built-in
    /// method names and built-in tool names win, tool-less and repeated entries are skipped, and
    /// each tool keeps its method, description and params schema.
    #[test]
    fn host_tools_add_the_editors_methods_and_built_ins_win() {
        let table = json!({
            "methods": [
                { "name": "agent.hello", "tool": "hello", "description": "built in" },
                { "name": "editor.save_level", "tool": "save_level", "description": "Save the level.",
                  "params": { "type": "object", "properties": { "path": { "type": "string" } },
                              "required": [], "additionalProperties": false } },
                // The editor's PIE pause uses the runtime's tool name: the runtime method keeps it.
                { "name": "editor.pause", "tool": "pause", "description": "Pause PIE." },
                { "name": "editor.play_state", "tool": "", "description": "no tool" },
                { "name": "editor.undo", "tool": "undo" },
                { "name": "editor.undo_again", "tool": "undo", "description": "repeated tool" },
                { "name": "editor.no_tool_field" },
            ],
            "extension_methods": [ { "name": "ext.verb", "description": "no tool field" } ],
        });
        let found = host_tools(&table);
        let pairs: Vec<(&str, &str)> = found
            .iter()
            .map(|(tool, method)| (tool.name.as_ref(), method.as_str()))
            .collect();
        assert_eq!(
            pairs,
            vec![("save_level", "editor.save_level"), ("undo", "editor.undo")]
        );
        let (save, _) = &found[0];
        assert_eq!(save.description.as_deref(), Some("Save the level."));
        assert!(save.input_schema["properties"]["path"].is_object());
        // An entry without a description or params schema still gets a usable tool.
        let (undo, _) = &found[1];
        assert_eq!(undo.description.as_deref(), Some("editor.undo"));
        assert_eq!(undo.input_schema["type"], "object");
        // Every built-in tool still maps to its runtime method.
        assert_eq!(
            schema::method_by_tool("pause").map(|m| m.name),
            Some("play.pause")
        );
    }

    #[test]
    fn host_tools_of_a_table_without_methods_are_empty() {
        assert!(host_tools(&json!({})).is_empty());
        assert!(host_tools(&json!({ "methods": "not an array" })).is_empty());
        assert!(host_tools(&Value::Null).is_empty());
    }

    #[test]
    fn image_tools_carry_a_png_key() {
        use regia_agent::mcp_content::png_key_of_tool;
        assert_eq!(png_key_of_tool("screenshot"), Some("png_base64"));
        assert_eq!(png_key_of_tool("compare_images"), Some("diff_png_base64"));
        assert_eq!(png_key_of_tool("hello"), None);
        assert_eq!(png_key_of_tool("telemetry_screenshot_mark"), None);
        assert_eq!(png_key_of_tool("call_tool"), None);
    }

    /// `call_tool` of an image tool is an image content block. An unknown target that carries a
    /// PNG field is refused, and a known non-image tool stays JSON text.
    #[test]
    fn kib_agent_discovery_contracts_call_tool_image_wire() {
        let wire = |tool: &str, arguments: &Value, result: &Value| {
            let cap = Cap {
                max_bytes: regia_agent::toolsets::DEFAULT_MAX_REPLY_BYTES,
                next: String::new(),
            };
            tool_success_blocks(tool, arguments, result, &mut ReplyStore::default(), &cap)
        };
        let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
        let result = json!({"png_base64": png, "width": 1, "height": 1});
        let blocks = wire("call_tool", &json!({"name": "screenshot"}), &result).expect("image wire");
        assert!(
            blocks.iter().any(|block| matches!(block, ContentBlock::Image(_))),
            "call_tool screenshot is an image block: {blocks:?}"
        );
        assert!(
            blocks
                .iter()
                .any(|block| matches!(block, ContentBlock::Text(text) if text.text.contains("Screenshot"))),
            "caption names the screenshot: {blocks:?}"
        );
        let refused = wire("call_tool", &json!({"name": "no_such_tool"}), &result);
        let message = refused.expect_err("unknown image target");
        assert!(message.contains("unknown_method"), "{message}");
        let retired = wire("call_tool", &json!({"name": "agent.lifecycle_retired"}), &result);
        let message = retired.expect_err("retired image target");
        assert!(message.contains("retired_method"), "{message}");
        let hello = wire("call_tool", &json!({"name": "hello"}), &json!({"ok": true})).expect("text");
        assert!(
            hello.iter().all(|block| matches!(block, ContentBlock::Text(_))),
            "a known non-image tool stays text: {hello:?}"
        );
        let saved =
            wire("call_tool", &json!({"name": "save_level"}), &json!({"ok": true})).expect("editor json");
        assert!(
            saved.iter().all(|block| matches!(block, ContentBlock::Text(_))),
            "an editor host tool stays text: {saved:?}"
        );
    }

    #[test]
    fn a_jpeg_screenshot_answers_an_image_jpeg_block() {
        use regia_agent::mcp_content::{image_of_result, screenshot_caption};
        let png = json!({ "width": 4, "height": 2, "mime": "image/png", "png_base64": "iVBO" });
        assert_eq!(image_of_result("screenshot", &png), Some(("iVBO", "image/png")));
        assert_eq!(screenshot_caption(&png, 4, 2), "Screenshot: 4x2");
        let jpeg = json!({
            "width": 1024, "height": 576, "mime": "image/jpeg", "jpeg_base64": "/9j/",
            "scaled_from": [1920, 1080],
        });
        assert_eq!(image_of_result("screenshot", &jpeg), Some(("/9j/", "image/jpeg")));
        assert_eq!(
            screenshot_caption(&jpeg, 1024, 576),
            "Screenshot: 1024x576 JPEG (scaled from 1920x1080)"
        );
        // Only image tools answer image blocks.
        assert_eq!(image_of_result("hello", &jpeg), None);
        assert_eq!(image_of_result("screenshot", &json!({ "width": 1 })), None);
    }

    #[test]
    fn call_tool_answers_in_the_shape_of_its_target() {
        use regia_agent::mcp_content::image_of_result;
        let direct = json!({ "name": "screenshot", "params": { "width": 4 } });
        assert_eq!(
            carried("call_tool", &direct),
            ("screenshot", &json!({ "width": 4 }))
        );
        // A target may be named by its method name too.
        let by_method = json!({ "name": "agent.steps", "params": { "steps": [] } });
        assert_eq!(
            carried("call_tool", &by_method),
            ("steps", &json!({ "steps": [] }))
        );
        let png = json!({ "width": 4, "height": 2, "mime": "image/png", "png_base64": "iVBO" });
        let (shape, _) = carried("call_tool", &direct);
        assert_eq!(image_of_result(shape, &png), Some(("iVBO", "image/png")));
        // A name no built-in method has, and any other tool, answers as it is.
        let unknown = json!({ "name": "no_such_tool", "params": {} });
        assert_eq!(carried("call_tool", &unknown), ("call_tool", &unknown));
        assert_eq!(carried("hello", &direct), ("hello", &direct));
    }

    #[test]
    fn a_step_list_answers_its_images_and_a_small_text_block() {
        let result = json!({
            "ok": true, "completed": 3, "failed_step": null, "permission": "play",
            "results": [
                { "step": 0, "method": "play.pause", "result": { "paused": true, "frame": 7 } },
                { "step": 1, "method": "seeing.screenshot",
                  "result": { "width": 64, "height": 48, "mime": "image/jpeg", "jpeg_base64": "/9j/" } },
                { "step": 2, "method": "seeing.screenshot",
                  "result": { "width": 64, "height": 48, "mime": "image/png", "png_base64": "iVBO" } },
            ],
        });
        let (images, text) = split_step_images(&result);
        assert_eq!(
            images,
            [
                ("/9j/".to_string(), "image/jpeg"),
                ("iVBO".to_string(), "image/png")
            ]
        );
        assert_eq!(text["results"][1]["result"]["jpeg_base64"], "<image 0>");
        assert_eq!(text["results"][2]["result"]["png_base64"], "<image 1>");
        assert_eq!(text["results"][0], result["results"][0]);
        // A failed step carries an error, not a result, and adds no image.
        let failed = json!({
            "ok": false, "completed": 1, "failed_step": 1,
            "results": [
                { "step": 0, "method": "play.pause", "result": { "paused": true } },
                { "step": 1, "method": "seeing.screenshot", "error": { "code": -32602 } },
            ],
        });
        let (images, text) = split_step_images(&failed);
        assert!(images.is_empty());
        assert_eq!(text, failed);
    }

    #[test]
    fn resource_uris_map_to_protocol_calls() {
        let (method, _params, field) = resource_call_for("regia://scene/current").expect("scene resource");
        assert_eq!(method, "scene.serialize");
        assert_eq!(field, Some("ron"));

        let (method, _params, field) = resource_call_for("regia://project/brief").expect("brief resource");
        assert_eq!(method, "project.brief");
        assert_eq!(field, Some("text"));

        let (method, params, field) =
            resource_call_for("regia://types/regia_scene::Transform").expect("type resource");
        assert_eq!(method, "types.describe");
        assert_eq!(params["type"], "regia_scene::Transform");
        assert_eq!(field, None);

        let (method, params, _) =
            resource_call_for("regia://assets/assets/khronos/helmet.glb").expect("asset");
        assert_eq!(method, "assets.describe");
        assert_eq!(params["asset"], "assets/khronos/helmet.glb");

        let (method, params, _) = resource_call_for("regia://guide/testing").expect("guide");
        assert_eq!(method, "agent.guide");
        assert_eq!(params["topic"], "testing");

        let (method, params, field) = resource_call_for("regia://documents/d2").expect("document");
        assert_eq!(method, "editor.document_read");
        assert_eq!(params["id"], "d2");
        assert_eq!(field, Some("text"), "the document's text, not its JSON");

        assert!(resource_call_for("regia://nope").is_none());
        assert!(resource_call_for("http://example.com").is_none());
        assert!(resource_call_for("regia://types/").is_none(), "empty argument");
    }

    /// Every open document is listed at the URI that reads it.
    #[test]
    fn open_documents_are_listed_as_resources_that_read_them() {
        let resources = document_resources(&json!({ "count": 3, "documents": [
            { "id": "d1", "kind": "level", "label": "start.level.ron", "path": "assets/start.level.ron", "dirty": true },
            { "id": "d2", "kind": "matgraph", "label": "untitled material graph 1", "path": null, "dirty": false },
            { "kind": "level" },
        ] }));
        let rows: Vec<Value> = resources
            .iter()
            .map(|resource| serde_json::to_value(resource).expect("json"))
            .collect();
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert_eq!(rows[0]["uri"], "regia://documents/d1");
        assert_eq!(rows[0]["name"], "start.level.ron");
        assert_eq!(
            rows[0]["description"],
            "Open in the editor: level, assets/start.level.ron, with unsaved edits"
        );
        assert_eq!(rows[1]["uri"], "regia://documents/d2");
        assert_eq!(rows[1]["description"], "Open in the editor: matgraph");
        for row in &rows {
            let uri = row["uri"].as_str().expect("uri");
            let (method, params, _) = resource_call_for(uri).expect("maps");
            assert_eq!(method, "editor.document_read");
            assert_eq!(
                format!("regia://documents/{}", params["id"].as_str().expect("id")),
                uri
            );
        }
        assert!(document_resources(&json!({})).is_empty());
    }

    /// URIs with the scheme from before the rename still map, to the same calls (ADR-1421).
    #[test]
    fn legacy_scheme_uris_map_like_current_ones() {
        let legacy = |path: &str| format!("{LEGACY_URI_SCHEME}{path}");
        assert_eq!(
            resource_call_for(&legacy("scene/current")),
            resource_call_for("regia://scene/current")
        );
        let (method, params, _) = resource_call_for(&legacy("guide/testing")).expect("legacy guide");
        assert_eq!(method, "agent.guide");
        assert_eq!(params["topic"], "testing");
        for resource in RESOURCES {
            let path = resource.uri.strip_prefix("regia://").expect("current scheme");
            assert!(
                resource_call_for(&legacy(path)).is_some(),
                "{path} maps with the legacy scheme"
            );
        }
        assert!(resource_call_for(&legacy("nope")).is_none());
    }

    /// ADR-1917: the JSON-RPC frame is fuzzed by the `agent.request` target and rmcp parses the MCP frames; a resource
    /// URI is the one string this adapter parses itself. A mutated URI must end in a real method or in nothing.
    #[test]
    fn mutated_resource_uris_reach_real_methods_or_nothing() {
        let mut rng = regia_core::fuzz::FuzzRng::new(0x0917_0003);
        let listed = RESOURCES.iter().map(|r| r.uri.to_string());
        let templated = TEMPLATES.iter().map(|t| format!("regia://{}/argument", t.prefix));
        let mut mapped = 0;
        for uri in listed.chain(templated) {
            for _ in 0..300 {
                let mutated = regia_core::fuzz::mutate_text(&uri, &mut rng);
                if let Some((method, _, _)) = resource_call_for(&mutated) {
                    mapped += 1;
                    let editor_method = EDITOR_METHODS
                        .lines()
                        .any(|line| line.split('(').next() == Some(method.as_str()));
                    assert!(
                        schema::method(&method).is_some() || editor_method,
                        "{mutated:?} maps to {method}, which is no method"
                    );
                }
            }
        }
        assert!(mapped > 0, "no mutation mapped: the check never ran");
    }

    #[test]
    fn every_listed_resource_maps_to_a_call() {
        for resource in RESOURCES {
            assert!(resource_call_for(resource.uri).is_some(), "{} maps", resource.uri);
        }
        for template in TEMPLATES {
            let example = format!("regia://{}/example", template.prefix);
            assert!(resource_call_for(&example).is_some(), "{example} maps");
        }
    }
}
