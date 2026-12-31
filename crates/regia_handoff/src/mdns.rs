// SPDX-License-Identifier: MPL-2.0
//! mDNS fallback. The TXT record carries the game id, manifest path, and expiry, never the key.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};

use crate::addrs::{MAX_ADDRESSES, parse_ipv4};
use crate::platform::browse_bonjour_match;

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
pub(crate) fn browse_match(game_id: &str, manifest_path: &str, cancel: &AtomicBool) -> Option<Announced> {
    discover(Some(game_id), Some(manifest_path), cancel, browse_bonjour_match)
}

/// Browse until a service whose TXT game matches, or the short cap elapses.
pub(crate) fn browse_game(game_id: &str) -> Option<Announced> {
    discover(Some(game_id), None, &AtomicBool::new(false), browse_bonjour_match)
}

/// Browse until any handoff service resolves, or the short cap elapses.
pub(crate) fn browse_any() -> Option<Announced> {
    discover(None, None, &AtomicBool::new(false), browse_bonjour_match)
}

/// Ask the system's own browser first, then browse with multicast sockets of our own. Every kind
/// of search goes through here: an iOS device without the multicast entitlement has only `system`.
fn discover(
    game_id: Option<&str>,
    manifest_path: Option<&str>,
    cancel: &AtomicBool,
    system: impl FnOnce(Option<&str>, Option<&str>, &AtomicBool) -> Option<Announced>,
) -> Option<Announced> {
    system(game_id, manifest_path, cancel).or_else(|| {
        browse(cancel, |hit| {
            game_id.is_none_or(|want| hit.game_id == want)
                && manifest_path.is_none_or(|want| hit.manifest_path == want)
        })
    })
}

/// `true` when both TXT values are present and equal the wanted pair.
#[cfg(test)]
pub(crate) fn txt_matches(game: Option<&str>, path: Option<&str>, want_game: &str, want_path: &str) -> bool {
    game == Some(want_game) && path == Some(want_path)
}

fn browse(cancel: &AtomicBool, pred: impl Fn(&Announced) -> bool) -> Option<Announced> {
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
    while timeouts < 8 && steps < 64 && found.is_none() && !cancel.load(Ordering::Acquire) {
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
    addresses.truncate(MAX_ADDRESSES);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_search_asks_the_system_browser_first() {
        for (game, path) in [
            (Some("sample.game"), Some("/manifest")),
            (Some("sample.game"), None),
            (None, None),
        ] {
            let cancel = AtomicBool::new(false);
            let hit = discover(game, path, &cancel, |asked_game, asked_path, _| {
                assert_eq!((asked_game, asked_path), (game, path));
                Some(Announced {
                    game_id: "from.system".to_string(),
                    manifest_path: "/manifest".to_string(),
                    expiry_unix: 1,
                    addresses: vec!["127.0.0.1".to_string()],
                    port: 1,
                })
            });
            assert_eq!(hit.map(|hit| hit.game_id).as_deref(), Some("from.system"));
        }
    }
}
