// SPDX-License-Identifier: MPL-2.0
//! Headless dial host for an external launch.
//!
//! Reads `REGIA_AGENT_DIR`, registers `hover.lift` and `pilot.sens`, and advertises a loopback
//! agent endpoint there. `tune.set` only queues; this process commits the queue after each
//! `process_requests` and prints `tune applied tick N` so a caller can see the live value.

use std::io::{Write, stdout};
use std::path::PathBuf;
use std::process::ExitCode;
use std::thread;
use std::time::Duration;

use regia_agent::endpoint;
use regia_agent::protocol::{Endpoint, PROTOCOL_VERSION};
use regia_agent::server;
use regia_agent::tune::TuneSession;
use regia_agent::{AgentConfig, AgentInbox, AgentPermissions, process_requests};
use regia_app::App;
use regia_tune::{DialKind, DialSpec, TuneSet};

fn say(line: &str) {
    println!("{line}");
    let _ = stdout().flush();
}

fn fail(message: impl std::fmt::Display) -> ExitCode {
    eprintln!("tune host: {message}");
    ExitCode::from(1)
}

fn main() -> ExitCode {
    let dir = match std::env::var("REGIA_AGENT_DIR") {
        Ok(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => return fail("REGIA_AGENT_DIR is not set"),
    };
    let pin_shipped = std::env::args().any(|arg| arg == "--pin-shipped");
    let mut set = TuneSet::new();
    let hover = DialSpec::new("hover.lift", "HOVER", DialKind::F32)
        .label("Lift") // l10n: verbatim
        .range(0.0, 100.0)
        .step(1.0)
        .unit("m/s")
        .hints("soft", "hard");
    let pilot = DialSpec::new("pilot.sens", "PILOT", DialKind::F32).range(0.0, 2.0);
    if let Err(err) = set.register_f32(hover, 10.0) {
        return fail(err);
    }
    if let Err(err) = set.register_f32(pilot, 1.0) {
        return fail(err);
    }
    if pin_shipped {
        set.set_allow_save_as_shipped(false);
    }
    let token = endpoint::new_token();
    let server = match server::start(token.clone()) {
        Ok(server) => server,
        Err(err) => return fail(err),
    };
    let endpoint = Endpoint {
        url: format!("ws://{}", server.addr),
        pid: std::process::id(),
        protocol: PROTOCOL_VERSION.to_owned(),
        token_file: dir.join("token").display().to_string(),
        app: "tune_dev_host".to_owned(),
    };
    if let Err(err) = endpoint::write(&dir, &endpoint, &token) {
        return fail(err);
    }
    let inbox = server.inbox;

    let mut app = App::new();
    {
        let world = app.world_mut();
        world.insert_resource(TuneSession(set));
        world.insert_resource(AgentInbox(inbox));
        world.insert_resource(AgentPermissions {
            config: AgentConfig {
                rate_limit_per_second: 10_000,
                heavy_rate_limit_per_second: 10_000,
                ..AgentConfig::default()
            },
            source: None,
        });
    }
    say("tune host ready");
    let mut tick = 0_u64;
    loop {
        process_requests(app.world_mut());
        if app.world().resource::<TuneSession>().0.pending_count() > 0 {
            app.world_mut()
                .resource_mut::<TuneSession>()
                .0
                .apply_pending(tick);
            say(&format!("tune applied tick {tick}"));
            tick = tick.saturating_add(1);
        }
        thread::sleep(Duration::from_millis(10));
    }
}
