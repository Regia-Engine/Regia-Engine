// SPDX-License-Identifier: MPL-2.0
//! The networked child of the session harness tests (spec 41 § 8 item 21): a headless game with one
//! replicated component, started as a server or a client from the harness's role arguments.
//!
//! The test executable runs itself again on `net_child_entry`. The arguments below hold no dash, so
//! the test runner takes them as extra name filters that match nothing, and the child reads them:
//!
//! - `net-listen={port}`: serve on the port the harness assigned;
//! - `net-connect={server}`: join the first server role;
//! - `net-conditioner=<profile>`: condition the outbound packets (`regia_net::ConditionerConfig`);
//! - `net-fault=<fault>`: one of [`Fault`], and `net-fault-index=<n>` limits it to one instance.
//!
//! The app has no window, renderer or GPU device. It runs until its stdin closes, as a session
//! role must, or until [`MAX_FRAMES`].

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use regia_app::prelude::*;
use regia_app::{FramePacing, enable_fixed_step};
use regia_framework::functional::{
    FunctionalAppExt, FunctionalTest, FunctionalTestPlugin, TestBody, TestBodyRef, TestContext, Verdict,
};
use regia_net::bridge::NetFrame;
use regia_net::link::{LinkOptions, NetLink, NetLinkPlugin};
use regia_net::replication::register_replicated;
use regia_net::{
    ConditionerConfig, NetGame, NetMode, NetPlugin, Replicate, ReplicateOptions, Replicated,
    TransformReplication,
};
use regia_scene::components::Name;

/// Update and tick rate.
const HZ: f32 = 60.0;
/// Updates before a child nobody stopped quits: five minutes at [`HZ`].
const MAX_FRAMES: u64 = 5 * 60 * 60;
/// Held locked in the instance directory for as long as the process lives. The OS releases it when
/// the process ends, however it ends, so a test can tell a live child from a dead one.
pub const ALIVE_FILE: &str = "alive.lock";
/// What the child saw, written on a normal quit.
pub const REPORT_FILE: &str = "net-report.json";
/// The line a child prints before it exits on [`Fault::DieOnCounter`] or [`Fault::DieEarly`].
pub const DEATH_LINE: &str = "net child: leaving on purpose";
/// Exit code of [`Fault::DieOnCounter`] and [`Fault::DieEarly`].
pub const DEATH_CODE: i32 = 3;

/// A fault the child plays on request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fault {
    /// Exits with [`DEATH_CODE`] when the counter's first change arrives.
    DieOnCounter,
    /// Exits with [`DEATH_CODE`] after publishing its endpoint and before answering a call.
    DieEarly,
    /// Never publishes an agent endpoint.
    NoEndpoint,
    /// A server that answers the agent and never opens its socket.
    NoSocket,
    /// Ignores a closed stdin.
    IgnoreStop,
}

/// The replicated state: one number the server owns.
#[derive(Component, Reflect, Clone, Debug, PartialEq, Default, Replicate)]
#[reflect(Component, Default)]
pub struct NetCounter {
    /// The number.
    pub value: u32,
}

/// The link as `play.wait_until` reads it, on the entity named `net-probe`.
#[derive(Component, Reflect, Clone, Debug, PartialEq, Default)]
#[reflect(Component, Default)]
struct NetProbe {
    /// A server that listens, or a client that joined.
    connected: bool,
    /// Joined peers (server), or 1 once joined (client).
    peers: u32,
    /// Packets the conditioner dropped.
    dropped: u32,
    /// Packets the conditioner held back.
    delayed: u32,
}

struct CounterGame;

impl NetGame for CounterGame {
    type Message = NetFrame;
    type Input = u8;
    type JoinData = ();
    const GAME_ID: &'static str = "regia.test.session_counter";
    const PROTOCOL_VERSION: u32 = 1;
}

/// The server's test: raises the counter by one each frame up to the `counter` parameter, so the
/// clients receive a run of changes and not one packet.
#[derive(Default)]
struct RaiseCounter;

impl TestBody for RaiseCounter {
    fn begin(&mut self, _cx: &mut TestContext) {}

    fn tick(&mut self, cx: &mut TestContext) {
        let Some(target) = target(cx) else {
            return;
        };
        let world = cx.world();
        let Some(mut counter) = world.query::<&mut NetCounter>().iter_mut(world).next() else {
            cx.conclude(Verdict::Failed, "the server has no counter");
            return;
        };
        if counter.value < target {
            counter.value += 1;
        } else {
            cx.conclude(Verdict::Passed, "the counter is at its target");
        }
    }
}

/// The client's test: the replicated counter holds the `counter` parameter.
#[derive(Default)]
struct CounterArrived;

impl TestBody for CounterArrived {
    fn begin(&mut self, _cx: &mut TestContext) {}

    fn tick(&mut self, cx: &mut TestContext) {
        let Some(target) = target(cx) else {
            return;
        };
        let seen = counter(cx.world());
        if seen == Some(target) {
            cx.conclude(Verdict::Passed, "the counter arrived");
        } else {
            cx.conclude(Verdict::Failed, &format!("the counter is {seen:?}, not {target}"));
        }
    }
}

/// The `counter` parameter of the run; a missing one fails the test.
fn target(cx: &mut TestContext) -> Option<u32> {
    let target = cx.param("counter").and_then(|text| text.parse().ok());
    if target.is_none() {
        cx.conclude(Verdict::Failed, "the run needs `--param counter=<number>`");
    }
    target
}

fn counter(world: &mut World) -> Option<u32> {
    world
        .query::<&NetCounter>()
        .iter(world)
        .next()
        .map(|counter| counter.value)
}

/// Copies the link's state into the probe component each frame.
fn update_probe(link: Res<NetLink>, mut probes: Query<&mut NetProbe>) {
    let status = link.status();
    let count = |n: u64| u32::try_from(n).unwrap_or(u32::MAX);
    let now = NetProbe {
        connected: link.is_connected(),
        peers: status.as_ref().map_or(0, |s| count(s.peer_count as u64)),
        dropped: status.as_ref().map_or(0, |s| count(s.conditioner_stats.dropped)),
        delayed: status.as_ref().map_or(0, |s| count(s.conditioner_stats.delayed)),
    };
    for mut probe in &mut probes {
        probe.set_if_neq(now.clone());
    }
}

/// The end this process plays.
#[derive(Clone, Copy, Debug)]
enum End {
    Server(SocketAddr),
    Client(SocketAddr),
}

/// The role arguments, read from the command line.
struct Plan {
    end: End,
    conditioner: ConditionerConfig,
    fault: Option<Fault>,
    instance_dir: PathBuf,
}

impl Plan {
    /// `None` when the command line names no networked role: an ordinary test run.
    fn from_args() -> Option<Result<Self, String>> {
        let args: Vec<String> = std::env::args().collect();
        let value = |key: &str| args.iter().find_map(|arg| arg.strip_prefix(key));
        let (listen, connect) = (value("net-listen="), value("net-connect="));
        if listen.is_none() && connect.is_none() {
            return None;
        }
        Some(Self::parse(listen, connect, &value))
    }

    fn parse<'a>(
        listen: Option<&str>,
        connect: Option<&str>,
        value: &dyn Fn(&str) -> Option<&'a str>,
    ) -> Result<Self, String> {
        let end = match (listen, connect) {
            (Some(port), None) => {
                let port: u16 = port.parse().map_err(|e| format!("net-listen={port}: {e}"))?;
                End::Server(SocketAddr::from(([127, 0, 0, 1], port)))
            }
            (None, Some(server)) => {
                End::Client(server.parse().map_err(|e| format!("net-connect={server}: {e}"))?)
            }
            _ => return Err("a role listens or connects, not both".into()),
        };
        let conditioner = match value("net-conditioner=") {
            None => ConditionerConfig::default(),
            Some(name) => ConditionerConfig::from_profile(name)
                .ok_or_else(|| format!("net-conditioner={name}: no such profile"))?,
        };
        let index = std::env::var("REGIA_SESSION_INDEX").unwrap_or_default();
        let here = value("net-fault-index=").is_none_or(|wanted| wanted == index);
        let fault = match value("net-fault=") {
            None => None,
            Some("die-on-counter") => Some(Fault::DieOnCounter),
            Some("die-early") => Some(Fault::DieEarly),
            Some("no-endpoint") => Some(Fault::NoEndpoint),
            Some("no-socket") => Some(Fault::NoSocket),
            Some("ignore-stop") => Some(Fault::IgnoreStop),
            Some(other) => return Err(format!("net-fault={other}: no such fault")),
        };
        let agent_dir = std::env::var_os("REGIA_AGENT_DIR").ok_or("the harness sets REGIA_AGENT_DIR")?;
        let instance_dir = Path::new(&agent_dir)
            .parent()
            .ok_or("REGIA_AGENT_DIR has no parent directory")?
            .to_path_buf();
        Ok(Self {
            end,
            conditioner,
            fault: fault.filter(|_| here),
            instance_dir,
        })
    }
}

/// Runs the networked child when the command line names a networked role; returns at once otherwise.
pub fn run_if_asked() {
    let Some(plan) = Plan::from_args() else {
        return;
    };
    if let Err(why) = plan.and_then(|plan| run(&plan)) {
        eprintln!("net child: {why}");
        std::process::exit(9);
    }
}

fn die() -> ! {
    eprintln!("{DEATH_LINE}");
    std::process::exit(DEATH_CODE);
}

fn run(plan: &Plan) -> Result<(), String> {
    let alive = std::fs::File::create(plan.instance_dir.join(ALIVE_FILE)).map_err(|e| e.to_string())?;
    alive.try_lock().map_err(|e| format!("{ALIVE_FILE}: {e}"))?;

    let stop = Arc::new(AtomicBool::new(false));
    if plan.fault != Some(Fault::IgnoreStop) {
        let stop = stop.clone();
        std::thread::Builder::new()
            .name("net-child-stdin".into())
            .spawn(move || {
                let mut sink = Vec::new();
                let _ = std::io::Read::read_to_end(&mut std::io::stdin(), &mut sink);
                stop.store(true, Ordering::Release);
            })
            .map_err(|e| e.to_string())?;
    }

    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    enable_fixed_step(&mut app, f64::from(HZ));
    app.world_mut()
        .get_resource_or_insert_with(FramePacing::default)
        .target_fps = Some(HZ);
    if plan.fault == Some(Fault::NoEndpoint) {
        println!("net child: no agent endpoint on purpose");
        return pump(&mut app, plan, &stop);
    }

    let mode = match plan.end {
        End::Server(_) => NetMode::DedicatedServer,
        End::Client(_) => NetMode::Client,
    };
    app.add_plugins((NetPlugin { mode }, NetLinkPlugin));
    app.register_type::<NetCounter>().register_type::<NetProbe>();
    register_replicated::<NetCounter>(app.world_mut(), ReplicateOptions::default());
    app.add_systems(Update, update_probe);
    app.add_plugins(FunctionalTestPlugin)
        .register_functional_test::<RaiseCounter>()
        .register_functional_test::<CounterArrived>();
    app.world_mut()
        .spawn((Name::new("net-probe"), NetProbe::default()));
    let (name, body) = match plan.end {
        End::Server(_) => ("raise_counter", std::any::type_name::<RaiseCounter>()),
        End::Client(_) => ("counter_arrived", std::any::type_name::<CounterArrived>()),
    };
    app.world_mut().spawn((
        Name::new(name),
        FunctionalTest {
            body: TestBodyRef::Rust(body.into()),
            ..FunctionalTest::default()
        },
    ));
    if matches!(plan.end, End::Server(_)) {
        app.world_mut().spawn((
            NetCounter::default(),
            Replicated {
                transform: TransformReplication::None,
                ..Replicated::default()
            },
        ));
    }

    // The socket opens before the agent endpoint is published: a ready server is a listening one.
    if plan.fault != Some(Fault::NoSocket) {
        let options = LinkOptions {
            conditioner: plan.conditioner.clone(),
            ..LinkOptions::default()
        };
        let mut link = app.world_mut().resource_mut::<NetLink>();
        match plan.end {
            End::Server(bind) => link.host_udp::<CounterGame>(bind, &options),
            End::Client(server) => link.connect_udp::<CounterGame>(server, &options),
        }
        .map_err(|e| format!("{:?}: {e}", plan.end))?;
    }
    app.insert_resource(regia_agent::AgentSettings { project_dir: None });
    app.add_plugins(regia_agent::AgentPlugin);
    app.finish_plugins();
    if plan.fault == Some(Fault::DieEarly) {
        die();
    }
    pump(&mut app, plan, &stop)?;
    write_report(&mut app, &plan.instance_dir)
}

/// Updates the app at its paced rate until the harness closes stdin or [`MAX_FRAMES`] pass.
fn pump(app: &mut App, plan: &Plan, stop: &AtomicBool) -> Result<(), String> {
    for _ in 0..MAX_FRAMES {
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
        app.update();
        if plan.fault == Some(Fault::DieOnCounter) && counter(app.world_mut()).is_some_and(|n| n > 0) {
            die();
        }
        app.pace_frame();
    }
    Err(format!("nobody stopped this process within {MAX_FRAMES} updates"))
}

fn write_report(app: &mut App, dir: &Path) -> Result<(), String> {
    let counter = counter(app.world_mut());
    let world = app.world_mut();
    let probe = world
        .query::<&NetProbe>()
        .iter(world)
        .next()
        .cloned()
        .unwrap_or_default();
    let report = serde_json::json!({
        "counter": counter,
        "dropped": probe.dropped,
        "delayed": probe.delayed,
    });
    std::fs::write(dir.join(REPORT_FILE), report.to_string()).map_err(|e| e.to_string())
}
