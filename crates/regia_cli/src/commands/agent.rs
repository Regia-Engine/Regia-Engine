// SPDX-License-Identifier: MPL-2.0
//! `regia agent call <method> [PARAMS_JSON] [--project DIR] [--out FILE.png]` and
//! `regia agent web-bridge (--cdp URL | --webdriver URL) --page-url URL --origin ORIGIN...` (ADR-11328)
//! (`docs/specs/23-agent-native.md` § 8 M2).

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::Args;
use regia_agent::client::Client;
use serde_json::Value;

/// Arguments of `regia agent call`.
#[derive(Debug, Clone, Args)]
pub struct AgentCallArgs {
    /// Protocol method, e.g. `agent.hello`.
    pub method: String,
    /// JSON parameters (default `{}`).
    #[arg(default_value = "{}")]
    pub params_json: String,
    /// Project directory (default current directory).
    #[arg(long, default_value = ".")]
    pub project: PathBuf,
    /// Write a screenshot image (PNG, or JPEG for `format: "jpeg"`) to this file instead of printing
    /// base64.
    #[arg(long)]
    pub out: Option<PathBuf>,
}

/// Runs `regia agent call`.
pub fn call(args: &AgentCallArgs) -> Result<()> {
    let params: Value = serde_json::from_str(&args.params_json)
        .with_context(|| format!("invalid PARAMS_JSON: {}", args.params_json))?;
    let project_dir = args
        .project
        .canonicalize()
        .with_context(|| format!("project directory {} not found", args.project.display()))?;
    let mut client =
        Client::connect_project(&project_dir).context("cannot connect to a running Regia Engine app")?;
    let result = client.call(&args.method, params).context("method call failed")?;
    if let Some(out_path) = &args.out {
        let b64 = match ["png_base64", "jpeg_base64"]
            .iter()
            .find_map(|key| result.get(*key).and_then(Value::as_str))
        {
            Some(b64) => b64,
            None => {
                bail!(
                    "method {} did not return png_base64 or jpeg_base64; use --out only with seeing.screenshot",
                    args.method
                )
            }
        };
        let image_bytes =
            decode_base64(b64).map_err(|e| anyhow::anyhow!("cannot decode base64 image: {e}"))?;
        std::fs::write(out_path, &image_bytes)
            .with_context(|| format!("cannot write {}", out_path.display()))?;
        let width = result.get("width").and_then(Value::as_u64).unwrap_or(0);
        let height = result.get("height").and_then(Value::as_u64).unwrap_or(0);
        println!("{width}x{height} {}", out_path.display());
    } else {
        let formatted = serde_json::to_string_pretty(&result).context("cannot serialize result")?;
        println!("{formatted}");
    }
    Ok(())
}

/// Decodes a `png_base64` field of a screenshot result.
///
/// # Errors
///
/// Invalid base64.
pub(crate) fn decode_base64_png(b64: &str) -> Result<Vec<u8>> {
    decode_base64(b64).map_err(|e| anyhow::anyhow!("cannot decode base64 png: {e}"))
}

use regia_cli::session::decode_base64;

/// Arguments of `regia agent web-bridge` (spec 141 § 10, ADR-11328).
#[derive(Debug, Clone, Args)]
pub struct AgentWebBridgeArgs {
    /// Chromium DevTools HTTP endpoint on a loopback port, e.g. `http://127.0.0.1:9222`.
    #[arg(long, conflicts_with = "webdriver", required_unless_present = "webdriver")]
    pub cdp: Option<String>,
    /// WebDriver server on a loopback port (geckodriver, safaridriver), e.g. `http://127.0.0.1:4444`.
    #[arg(long)]
    pub webdriver: Option<String>,
    /// WebDriver `browserName` of the new session (`firefox`, `safari`, `chrome`).
    #[arg(long, default_value = "firefox")]
    pub browser: String,
    /// The exact URL of the development page to drive.
    #[arg(long)]
    pub page_url: String,
    /// A page origin the bridge may drive (repeat for more; there is no wildcard).
    #[arg(long = "origin", required = true)]
    pub origins: Vec<String>,
    /// Drive the frame with this `name` instead of the top frame.
    #[arg(long)]
    pub frame: Option<String>,
    /// Permissions the bridge holds: `read`, `play` (comma separated).
    #[arg(long, value_delimiter = ',', default_value = "read,play")]
    pub permissions: Vec<String>,
    /// Project directory whose agent endpoint advertises the page (default current directory).
    #[arg(long, default_value = ".")]
    pub project: PathBuf,
    /// Seconds to wait for a CDP page to install its development facade.
    #[arg(long, default_value_t = 60)]
    pub wait_secs: u64,
}

/// The bridge policy the arguments ask for (a fresh token per run).
pub(crate) fn web_bridge_policy(
    args: &AgentWebBridgeArgs,
) -> Result<regia_agent::web_bridge::bridge::BridgePolicy> {
    use regia_agent::web_bridge::bridge::{
        BridgePermission, BridgePolicy, BridgeToken, FrameSelector, OriginAllowlist,
    };
    let mut permissions = std::collections::BTreeSet::new();
    for name in &args.permissions {
        permissions.insert(match name.trim() {
            "read" => BridgePermission::Read,
            "play" => BridgePermission::Play,
            other => bail!("unknown bridge permission `{other}` (read, play)"),
        });
    }
    let origins =
        OriginAllowlist::new(args.origins.iter().map(String::as_str)).map_err(|e| anyhow::anyhow!("{e}"))?;
    let frame = match &args.frame {
        Some(name) => FrameSelector::Name { name: name.clone() },
        None => FrameSelector::Top,
    };
    Ok(BridgePolicy {
        token: BridgeToken::generate(),
        origins,
        frame,
        permissions,
    })
}

/// Runs `regia agent web-bridge` until interrupted.
pub fn web_bridge(args: &AgentWebBridgeArgs) -> Result<()> {
    use regia_agent::web_bridge::bridge::devtools::cdp::{CdpTransport, PageSelector};
    use regia_agent::web_bridge::bridge::devtools::webdriver::WebDriverTransport;
    let policy = web_bridge_policy(args)?;
    let project = args
        .project
        .canonicalize()
        .with_context(|| format!("project directory {} not found", args.project.display()))?;
    let frame = policy.frame.clone();
    match (&args.cdp, &args.webdriver) {
        (Some(cdp), None) => {
            let mut transport = CdpTransport::connect(cdp, &PageSelector::Url(args.page_url.clone()), &frame)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            if !transport
                .wait_for_facade(std::time::Duration::from_secs(args.wait_secs))
                .map_err(|e| anyhow::anyhow!("{e}"))?
            {
                bail!("the page never installed window.regiaAgent: is it a development package?");
            }
            serve_bridge(policy, transport, &project)
        }
        (None, Some(webdriver)) => {
            let mut transport =
                WebDriverTransport::new_session(webdriver, &args.browser, &args.page_url, &frame)
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
            if !transport
                .wait_for_facade(std::time::Duration::from_secs(args.wait_secs))
                .map_err(|e| anyhow::anyhow!("{e}"))?
            {
                bail!("the page never installed window.regiaAgent: is it a development package?");
            }
            serve_bridge(policy, transport, &project)
        }
        _ => bail!("give exactly one of --cdp and --webdriver"),
    }
}

fn serve_bridge<T: regia_agent::web_bridge::bridge::devtools::DevtoolsTransport>(
    policy: regia_agent::web_bridge::bridge::BridgePolicy,
    transport: T,
    project: &std::path::Path,
) -> Result<()> {
    let mut bridge = regia_agent::web_bridge::bridge::devtools::WebBridge::attach(policy, transport)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let signals = StopSignals::install()?;
    let served = regia_agent::web_bridge::advertise_and_serve(project, &mut bridge, &signals.stop, |url| {
        println!(
            "web bridge on {url} (advertised in {}); Ctrl-C to stop",
            project.display()
        );
    });
    // Serving returned with the advertisement withdrawn; dropping the bridge ends a WebDriver
    // session this command opened.
    let lost = bridge.is_lost();
    drop(bridge);
    signals.stopped.store(true, std::sync::atomic::Ordering::SeqCst);
    served.context("cannot start the agent endpoint")?;
    if lost {
        bail!(
            "the web bridge is lost: a cancel frame could not reach the page, so the endpoint \
             stopped; the page drops the call itself when its lease ends. Attach again"
        );
    }
    Ok(())
}

/// Ctrl-C and SIGTERM (Windows: Ctrl+C, Ctrl+Break and console close) set `stop`, so
/// `regia agent web-bridge` withdraws its advertised endpoint and closes its browser session
/// before it exits. A second Ctrl-C or SIGTERM on Unix ends the process at once.
#[derive(Default)]
struct StopSignals {
    /// Set by a signal; the bridge's serve loop polls it.
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Set once the clean-up ran (a Windows console close waits for it).
    stopped: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl StopSignals {
    fn install() -> Result<Self> {
        let signals = Self::default();
        #[cfg(unix)]
        for signal in [signal_hook::consts::SIGTERM, signal_hook::consts::SIGINT] {
            // Registered first, so it sees `stop` before this signal sets it: a repeat ends the process.
            signal_hook::flag::register_conditional_shutdown(signal, 1, signals.stop.clone())
                .context("registering the signal handler")?;
            signal_hook::flag::register(signal, signals.stop.clone())
                .context("registering the signal handler")?;
        }
        #[cfg(windows)]
        regia_platform::console_ctrl::install(regia_platform::console_ctrl::ConsoleFlags {
            shutdown: signals.stop.clone(),
            draining: std::sync::Arc::default(),
            stopped: signals.stopped.clone(),
        })
        .context("registering the console control handler")?;
        Ok(signals)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Wrapper {
        #[command(flatten)]
        args: AgentCallArgs,
    }

    #[test]
    fn agent_call_parsing() {
        let args = Wrapper::try_parse_from([
            "agent-call",
            "agent.hello",
            r#"{"name":"test"}"#,
            "--project",
            "/tmp/p",
        ])
        .expect("parses")
        .args;
        assert_eq!(args.method, "agent.hello");
        assert_eq!(args.params_json, r#"{"name":"test"}"#);
        assert_eq!(args.project, PathBuf::from("/tmp/p"));
        assert_eq!(args.out, None);
    }

    #[test]
    fn agent_call_defaults() {
        let args = Wrapper::try_parse_from(["agent-call", "logs.read"])
            .expect("parses")
            .args;
        assert_eq!(args.method, "logs.read");
        assert_eq!(args.params_json, "{}");
        assert_eq!(args.project, PathBuf::from("."));
    }

    #[test]
    fn agent_call_with_out() {
        let args = Wrapper::try_parse_from(["agent-call", "seeing.screenshot", "--out", "shot.png"])
            .expect("parses")
            .args;
        assert_eq!(args.out, Some(PathBuf::from("shot.png")));
    }

    #[test]
    fn agent_call_bad_json_is_error() {
        let args = AgentCallArgs {
            method: "x".into(),
            params_json: "not json".into(),
            project: PathBuf::from("."),
            out: None,
        };
        let err = call(&args).expect_err("CLI call should fail");
        assert!(format!("{err}").contains("invalid PARAMS_JSON"));
    }

    #[test]
    fn agent_call_no_running_app_is_error() {
        let dir = std::env::temp_dir().join(format!("regia-cli-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let args = AgentCallArgs {
            method: "agent.hello".into(),
            params_json: "{}".into(),
            project: dir.clone(),
            out: None,
        };
        let err = call(&args).expect_err("CLI call should fail");
        let message = format!("{err:#}");
        assert!(message.contains("no running Regia Engine app found"), "{message}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[derive(Parser)]
    struct BridgeWrapper {
        #[command(flatten)]
        args: AgentWebBridgeArgs,
    }

    #[test]
    fn agent_web_bridge_parsing_and_policy() {
        let args = BridgeWrapper::try_parse_from([
            "web-bridge",
            "--cdp",
            "http://127.0.0.1:9222",
            "--page-url",
            "http://127.0.0.1:8080/index.html",
            "--origin",
            "http://127.0.0.1:8080",
            "--frame",
            "game",
            "--permissions",
            "read",
        ])
        .expect("parses")
        .args;
        let policy = web_bridge_policy(&args).expect("policy");
        assert_eq!(policy.frame.label(), "name:game");
        assert_eq!(policy.permissions.len(), 1);
        assert!(policy.origins.allows("http://127.0.0.1:8080/x"));
        // Exactly one transport; at least one origin; no wildcard; known permissions only.
        assert!(
            BridgeWrapper::try_parse_from(["web-bridge", "--page-url", "u", "--origin", "http://a"]).is_err()
        );
        assert!(
            BridgeWrapper::try_parse_from([
                "web-bridge",
                "--cdp",
                "c",
                "--webdriver",
                "w",
                "--page-url",
                "u",
                "--origin",
                "http://a"
            ])
            .is_err()
        );
        assert!(BridgeWrapper::try_parse_from(["web-bridge", "--cdp", "c", "--page-url", "u"]).is_err());
        let mut wild = args.clone();
        wild.origins = vec!["*".into()];
        assert!(web_bridge_policy(&wild).is_err());
        let mut bad = args;
        bad.permissions = vec!["build".into()];
        assert!(web_bridge_policy(&bad).is_err());
    }

    #[test]
    fn decode_base64_rfc4648_vectors() {
        for (input, expected) in [
            ("", &b""[..]),
            ("Zg==", b"f"),
            ("Zm8=", b"fo"),
            ("Zm9v", b"foo"),
            ("Zm9vYg==", b"foob"),
            ("Zm9vYmE=", b"fooba"),
            ("Zm9vYmFy", b"foobar"),
        ] {
            assert_eq!(decode_base64(input).expect("decodes"), expected, "input: {input}");
        }
    }

    #[test]
    fn decode_base64_rejects_malformed_input() {
        for input in ["A", "Zm9vY", "!", "Zm=v", "Zm9v!!!!"] {
            assert!(decode_base64(input).is_err(), "input: {input}");
        }
    }
}
