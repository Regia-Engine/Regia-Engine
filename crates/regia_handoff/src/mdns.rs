// SPDX-License-Identifier: MPL-2.0
//! mDNS fallback. The TXT record carries the game id, manifest path, and expiry, never the key.

use std::time::Duration;

use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};

use crate::addrs::parse_ipv4;

/// DNS-SD type. The type label is 14 bytes, under the 15-byte default limit.
pub(crate) const SERVICE_TYPE: &str = "_regia-handoff._tcp.local.";

/// One discovered handoff listener.
#[derive(Debug, Clone)]
pub(crate) struct Announced {
    /// TXT `game`.
    pub game_id: String,
    /// TXT `path`.
    pub manifest_path: String,
    /// TXT `exp`, unix seconds.
    pub expiry_unix: u64,
    /// IPv4 addresses from the resolution.
    pub addresses: Vec<String>,
    /// TCP port.
    pub port: u16,
}

/// Publish the listener. `None` when the daemon cannot start; serving still works.
pub(crate) fn announce(
    game_id: &str,
    manifest_path: &str,
    port: u16,
    expiry_unix: u64,
) -> Option<ServiceDaemon> {
    let daemon = ServiceDaemon::new().ok()?;
    let Some(info) = service_info(game_id, manifest_path, port, expiry_unix) else {
        shutdown(daemon);
        return None;
    };
    if daemon.register(info).is_err() {
        shutdown(daemon);
        return None;
    }
    Some(daemon)
}

fn service_info(game_id: &str, manifest_path: &str, port: u16, expiry_unix: u64) -> Option<ServiceInfo> {
    let exp = expiry_unix.to_string();
    let instance = instance_name(game_id, port);
    let host = "regia-handoff.local.".to_string();
    let properties = [("game", game_id), ("path", manifest_path), ("exp", exp.as_str())];
    Some(
        ServiceInfo::new(SERVICE_TYPE, &instance, &host, "127.0.0.1", port, &properties[..])
            .ok()?
            .enable_addr_auto(),
    )
}

/// Stop a daemon started by [`announce`].
pub(crate) fn shutdown(daemon: ServiceDaemon) {
    let _ = daemon.shutdown();
}

/// Browse until a service whose TXT game and path match, or the short cap elapses.
pub(crate) fn browse_match(game_id: &str, manifest_path: &str) -> Option<Announced> {
    #[cfg(target_os = "ios")]
    if let Some(hit) = crate::platform::browse_bonjour_match(Some(game_id), Some(manifest_path)) {
        return Some(hit);
    }
    browse(|hit| hit.game_id == game_id && hit.manifest_path == manifest_path)
}

/// Browse until a service whose TXT game matches, or the short cap elapses.
pub(crate) fn browse_game(game_id: &str) -> Option<Announced> {
    browse(|hit| hit.game_id == game_id)
}

/// Browse until any handoff service resolves, or the short cap elapses.
pub(crate) fn browse_any() -> Option<Announced> {
    #[cfg(target_os = "ios")]
    if let Some(hit) = crate::platform::browse_bonjour_match(None, None) {
        return Some(hit);
    }
    browse(|_| true)
}

/// `true` when both TXT values are present and equal the wanted pair.
#[cfg(test)]
pub(crate) fn txt_matches(game: Option<&str>, path: Option<&str>, want_game: &str, want_path: &str) -> bool {
    game == Some(want_game) && path == Some(want_path)
}

fn browse(pred: impl Fn(&Announced) -> bool) -> Option<Announced> {
    let daemon = ServiceDaemon::new().ok()?;
    let rx = match daemon.browse(SERVICE_TYPE) {
        Ok(rx) => rx,
        Err(_) => {
            shutdown(daemon);
            return None;
        }
    };
    let mut found = None;
    let mut timeouts = 0u32;
    let mut steps = 0u32;
    while timeouts < 8 && steps < 64 && found.is_none() {
        steps += 1;
        match rx.recv_timeout(Duration::from_millis(40)) {
            Ok(ServiceEvent::ServiceResolved(info)) => {
                if let Some(hit) = from_resolved(&info)
                    && pred(&hit)
                {
                    found = Some(hit);
                }
            }
            Ok(_) => {}
            Err(err) => {
                let text = err.to_string();
                if text.contains("closed") || text.contains("disconnect") {
                    break;
                }
                timeouts += 1;
            }
        }
    }
    shutdown(daemon);
    found
}

fn from_resolved(info: &mdns_sd::ResolvedService) -> Option<Announced> {
    let game_id = info.get_property_val_str("game")?.to_string();
    let manifest_path = info.get_property_val_str("path")?.to_string();
    let expiry_unix = info.get_property_val_str("exp")?.parse().ok()?;
    let port = info.get_port();
    if port == 0 {
        return None;
    }
    let mut addresses = Vec::new();
    for ip in info.get_addresses_v4() {
        if parse_ipv4(&ip.to_string()).is_ok() {
            let text = ip.to_string();
            if !addresses.iter().any(|have| have == &text) {
                addresses.push(text);
            }
        }
    }
    if addresses.is_empty() {
        return None;
    }
    Some(Announced {
        game_id,
        manifest_path,
        expiry_unix,
        addresses,
        port,
    })
}

fn instance_name(game_id: &str, port: u16) -> String {
    let mut name = String::new();
    for ch in game_id.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' {
            name.push(ch);
        } else if !name.ends_with('-') {
            name.push('-');
        }
    }
    if name.is_empty() {
        name.push('g');
    }
    if name.len() > 40 {
        name.truncate(40);
    }
    name.push('-');
    name.push_str(&port.to_string());
    name
}
