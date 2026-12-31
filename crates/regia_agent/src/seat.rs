// SPDX-License-Identifier: MPL-2.0
//! Cooperative project control for assistants, independent of client-supplied labels.
use std::path::{Path, PathBuf};

use regia_app::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::protocol::{Request, RpcError};
use crate::schema::{MethodSchema, Permission};

/// The project's ceiling over an assistant's permission profile.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Seat {
    /// No assistant calls; maker automation remains available.
    Off,
    /// Reads and play run directly; edits require a proposal.
    #[default]
    Assist,
    /// Calls use the permission profile.
    Drive,
}
impl Seat {
    /// Manifest spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Assist => "assist",
            Self::Drive => "drive",
        }
    }
    /// Parses a manifest or protocol seat value.
    pub fn parse(value: &str) -> Result<Self, RpcError> {
        match value {
            "off" => Ok(Self::Off),
            "assist" => Ok(Self::Assist),
            "drive" => Ok(Self::Drive),
            _ => Err(error("seat_invalid", "seat must be drive, assist or off")),
        }
    }
    pub(crate) fn rank(self) -> u8 {
        match self {
            Self::Off => 0,
            Self::Assist => 1,
            Self::Drive => 2,
        }
    }
}

/// Cached seat for the currently open project.
#[derive(Resource, Clone)]
pub struct ProjectSeat {
    /// Project root whose manifest supplied the seat.
    pub root: PathBuf,
    /// Current persisted ceiling.
    pub seat: Seat,
    stamp: Option<(std::time::SystemTime, u64)>,
}

/// Resolves the host's currently open project independently of the launch directory.
#[derive(Resource, Clone, Copy)]
pub struct SeatRoot(pub fn(&World) -> PathBuf);

/// The folder whose manifest holds the seat: the host's hook, else the agent's `project_dir`,
/// which also holds the token and the permission profile, else the asset root.
pub(crate) fn root(world: &World) -> PathBuf {
    if let Some(hook) = world.get_resource::<SeatRoot>() {
        return (hook.0)(world);
    }
    world
        .get_resource::<crate::AgentSettings>()
        .and_then(|settings| settings.project_dir.clone())
        .unwrap_or_else(|| crate::req_path::project_root(world))
}

fn stamp(root: &Path) -> Option<(std::time::SystemTime, u64)> {
    let path = regia_core::brand::project_manifest(root).unwrap_or_else(|| root.join("Regia.toml"));
    let metadata = std::fs::metadata(path).ok()?;
    Some((metadata.modified().ok()?, metadata.len()))
}

/// Authenticated assistant identity, installed by transport or the trusted hosted-session dispatcher.
/// Request parameters and hello labels never populate this resource.
#[derive(Resource, Clone, Copy)]
pub struct AssistantContext {
    /// Stable session or transport id.
    pub id: u64,
}

/// Editor hook for assistant calls after profile and parameter validation.
/// Returning a result replaces the handler, for example with a staged proposal.
#[derive(Resource, Clone, Copy)]
pub struct SeatHook(pub fn(&mut World, &Request, &MethodSchema) -> Option<Result<Value, RpcError>>);

/// Host callback invoked after a project seat is lowered or its root changes.
#[derive(Resource, Clone, Copy)]
pub struct SeatLowered(pub fn(&mut World));

/// Refuses queued work after a seat transition and releases its transport bookkeeping.
pub fn cancel_queued(inbound: crate::server::Inbound) {
    crate::server::take_gone(&inbound.reply);
    crate::server::clear_fast_quit(&inbound.reply);
    crate::server::take_connection(&inbound.reply);
    let _ = inbound.reply.send(crate::protocol::Response::err(
        inbound.request.id.unwrap_or(Value::Null),
        error("seat_lowered", "The project seat changed before dispatch"),
    ));
}

fn drain(inbox: &crossbeam_channel::Receiver<crate::server::Inbound>) {
    for _ in 0..inbox.len() {
        if let Ok(inbound) = inbox.try_recv() {
            cancel_queued(inbound);
        }
    }
}

/// Refreshes LAN seat changes even while connected clients are idle.
#[tracing::instrument(skip_all, level = "trace")]
pub(crate) fn refresh_network(world: &mut World) {
    if world
        .get_resource::<crate::server::ListenerBinding>()
        .is_some_and(|binding| !binding.address().ip().is_loopback())
    {
        current(world);
    }
}

pub(crate) fn refresh_lowered(world: &mut World) -> bool {
    let previous = world.get_resource::<ProjectSeat>().cloned();
    let next = current(world);
    previous.is_some_and(|old| old.root != root(world) || next.rank() < old.seat.rank())
}

fn changed(world: &mut World, root: &Path, next: Seat) {
    let lowered = world
        .get_resource::<ProjectSeat>()
        .is_some_and(|old| old.root != root || next.rank() < old.seat.rank());
    if lowered && let Err(error) = restrict_listener(world) {
        tracing::warn!(target: "regia_agent", "seat listener transition failed: {error:?}");
    }
    if lowered && let Some(mut queue) = world.get_resource_mut::<crate::review::ReviewQueue>() {
        let ids: Vec<_> = queue.pending().map(|change| change.id).collect();
        for id in &ids {
            queue.decide(*id, false, "seat", Some("Project seat lowered"));
        }
        if !ids.is_empty() {
            queue.save();
        }
    }
    if lowered && let Some(tokens) = world.get_resource::<crate::automation::AutomationTokens>() {
        tokens.revoke_all();
    }
    if lowered {
        if let Some(inbox) = world.get_resource::<crate::AgentInbox>() {
            drain(&inbox.0);
        }
        if let Some(server) = world.get_resource::<crate::local::LocalServer>() {
            drain(&server.inbox);
        }
        if let Some(scoped) = world.get_resource::<crate::scope::ScopedInbox>() {
            scoped.tokens.revoke_all();
            for _ in 0..scoped.inbox.len() {
                if let Ok(inbound) = scoped.inbox.try_recv() {
                    cancel_queued(crate::server::Inbound {
                        request: inbound.request,
                        reply: inbound.reply,
                    });
                }
            }
        }
    }
    if lowered && let Some(hook) = world.get_resource::<SeatLowered>().copied() {
        (hook.0)(world);
    }
}

fn restrict_listener(world: &mut World) -> Result<(), RpcError> {
    let Some(binding) = world.get_resource::<crate::server::ListenerBinding>() else {
        return Ok(());
    };
    let before = binding.address();
    let address = binding
        .restrict_to_loopback()
        .map_err(|_| error("seat_io", "LAN listener closed; loopback rebind failed"))?;
    if before != address
        && let Some(mut endpoint) = world.get_resource_mut::<crate::AgentEndpoint>()
    {
        endpoint.url = format!("ws://{address}");
        crate::endpoint::update_url(&endpoint.dir, &endpoint.url)
            .map_err(|_| error("seat_io", "Cannot update the loopback endpoint"))?;
        if let Some(mut status) = world.get_resource_mut::<crate::transport::TransportStatus>() {
            status.url = format!("ws://{address}");
            status.port = address.port();
        }
    }
    Ok(())
}

/// Creates a seat protocol error.
#[must_use]
pub fn error(code: &str, message: &str) -> RpcError {
    RpcError::new(
        crate::protocol::PERMISSION_DENIED,
        code,
        message,
        "See book/agents/agent-seat.md",
    )
}

/// Loads the manifest seat; a missing key uses assist. Malformed data is refused.
pub fn read(root: &Path) -> Result<Seat, RpcError> {
    let path = regia_core::brand::project_manifest(root).unwrap_or_else(|| root.join("Regia.toml"));
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Seat::Assist),
        Err(_) => return Err(error("seat_io", "Cannot read the project manifest")),
    };
    let doc: toml::Value =
        toml::from_str(&text).map_err(|_| error("seat_invalid", "Invalid project manifest"))?;
    match doc.get("agent").and_then(|v| v.get("seat")) {
        None => Ok(Seat::Assist),
        Some(value) => value
            .as_str()
            .ok_or_else(|| error("seat_invalid", "seat must be a string"))
            .and_then(Seat::parse),
    }
}

/// Writes a maker-selected seat; every other byte of the manifest is kept.
pub fn write(root: &Path, seat: Seat) -> Result<(), RpcError> {
    let previous = read(root)?;
    let path = regia_core::brand::project_manifest(root).unwrap_or_else(|| root.join("Regia.toml"));
    let text =
        std::fs::read_to_string(&path).map_err(|_| error("seat_io", "Cannot read the project manifest"))?;
    let value = format!("\"{}\"", seat.as_str());
    let text = crate::manifest_edit::set_or_add_table_key(&text, "agent", "seat", &value)
        .map_err(|message| error("seat_invalid", &message))?;
    let temporary = root.join(format!(".regia-seat-{}.tmp", crate::endpoint::new_token()));
    let result = std::fs::write(&temporary, text).and_then(|()| std::fs::rename(&temporary, &path));
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result.map_err(|_| error("seat_io", "Cannot write the project manifest"))?;
    if seat.rank() < previous.rank() {
        let mut queue = crate::review::ReviewQueue::load(root);
        let ids: Vec<_> = queue.pending().map(|change| change.id).collect();
        for id in &ids {
            queue.decide(*id, false, "seat", Some("Project seat lowered"));
        }
        if !ids.is_empty() {
            queue.save();
            if queue.last_error.is_some() {
                return Err(error(
                    "seat_io",
                    "Seat changed, but pending file proposals could not be cancelled",
                ));
            }
        }
    }
    Ok(())
}

/// The current project's seat, refreshed after a root or manifest metadata change.
#[tracing::instrument(skip_all, level = "trace")]
pub fn current(world: &mut World) -> Seat {
    let root = root(world);
    let stamp = stamp(&root);
    if world
        .get_resource::<ProjectSeat>()
        .is_none_or(|s| s.root != root || s.stamp != stamp)
    {
        let seat = read(&root).unwrap_or(Seat::Off);
        changed(world, &root, seat);
        world.insert_resource(ProjectSeat { stamp, root, seat });
    }
    world.resource::<ProjectSeat>().seat
}

/// Reads the project seat over the protocol.
pub fn get(world: &mut World) -> Result<Value, RpcError> {
    Ok(json!({"seat":current(world)}))
}

/// Checks seat spelling and transition direction before the general off-seat refusal.
pub(crate) fn check_set(world: &mut World, params: &Value) -> Result<Seat, RpcError> {
    let seat = params
        .get("seat")
        .and_then(Value::as_str)
        .ok_or_else(|| error("seat_invalid", "seat is required"))?;
    let seat = Seat::parse(seat)?;
    if seat.rank() > current(world).rank() {
        return Err(error(
            "seat_owner_only",
            "Use Project Settings or regia project seat to raise the seat",
        ));
    }
    Ok(seat)
}

/// Sets the seat from a protocol caller, which may lower but never raise it.
pub fn set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let seat = check_set(world, params)?;
    set_owner(world, seat)
}

/// Applies a seat selected through the maker's UI; never exposed as an agent handler.
pub fn set_owner(world: &mut World, seat: Seat) -> Result<Value, RpcError> {
    let root = root(world);
    write(&root, seat)?;
    changed(world, &root, seat);
    world.insert_resource(ProjectSeat {
        stamp: stamp(&root),
        root,
        seat,
    });
    get(world)
}

/// Enforces the permission-class ceiling for authenticated assistant calls.
pub fn check(world: &mut World, method: &MethodSchema) -> Result<(), RpcError> {
    if matches!(method.name, "agent.hello" | "project.seat")
        && world.contains_resource::<AssistantContext>()
        && current(world) == Seat::Off
    {
        return Ok(());
    }
    check_permission(world, method.permission)
}

/// The seat's ceiling over one permission; a call that is no assistant's passes.
pub(crate) fn check_permission(world: &mut World, permission: Permission) -> Result<(), RpcError> {
    if !world.contains_resource::<AssistantContext>() {
        return Ok(());
    }
    match current(world) {
        Seat::Off => Err(error("seat_off", "The project's assistant seat is off")),
        Seat::Assist
            if !matches!(
                permission,
                Permission::Read | Permission::Play | Permission::EditScene | Permission::Assets
            ) =>
        {
            Err(error(
                "seat_permission_denied",
                "The assist seat does not grant this permission",
            ))
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_seat_is_read_beside_the_token_not_under_the_asset_root() {
        let assets = regia_test_utils::unique_temp_dir("seat-asset-root");
        let project = regia_test_utils::unique_drive_project("seat-project");
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.add_plugins(regia_asset::AssetPlugin {
            settings: regia_asset::AssetServerSettings {
                project_root: assets.clone(),
                platform: "linux".into(),
                content_dir: None,
            },
        });
        let world = app.world_mut();
        assert_eq!(root(world), crate::req_path::project_root(world));
        assert_eq!(current(world), Seat::Assist);
        world.insert_resource(crate::AgentSettings {
            project_dir: Some(project.clone()),
        });
        assert_eq!(root(world), project);
        assert_eq!(current(world), Seat::Drive);
        world.insert_resource(SeatRoot(|_| PathBuf::from("hosted")));
        assert_eq!(root(world), Path::new("hosted"));
        std::fs::remove_dir_all(assets).ok();
        std::fs::remove_dir_all(project).ok();
    }

    #[test]
    fn seat_values_are_exact_and_unknown_values_are_refused() {
        for (text, seat) in [
            ("drive", Seat::Drive),
            ("assist", Seat::Assist),
            ("off", Seat::Off),
        ] {
            assert_eq!(Seat::parse(text).expect("seat"), seat);
        }
        for text in ["Drive", "pilot", "", " assist"] {
            assert_eq!(
                Seat::parse(text).expect_err("invalid").data.expect("data")["code"],
                "seat_invalid"
            );
        }
    }

    #[test]
    fn seat_writes_preserve_other_keys_and_invalid_data_is_refused() {
        let root = regia_test_utils::unique_temp_dir("seat-manifest");
        std::fs::write(
            root.join("Regia.toml"),
            "[project]\nname='Example'\n[agent]\ncustom=42\n",
        )
        .expect("manifest");
        assert_eq!(read(&root).expect("default"), Seat::Assist);
        write(&root, Seat::Drive).expect("write");
        let text = std::fs::read_to_string(root.join("Regia.toml")).expect("manifest");
        let doc: toml::Value = toml::from_str(&text).expect("TOML");
        assert_eq!(doc["project"]["name"].as_str(), Some("Example"));
        assert_eq!(doc["agent"]["custom"].as_integer(), Some(42));
        assert_eq!(read(&root).expect("seat"), Seat::Drive);
        std::fs::write(root.join("Regia.toml"), "[agent]\nseat=42\n").expect("invalid manifest");
        assert!(read(&root).is_err());
        std::fs::remove_dir_all(root).expect("cleanup");
    }
}
