// SPDX-License-Identifier: MPL-2.0
//! Target checks for the load bot: literal addresses only, loopback by default, and a warning for
//! any target outside loopback and the private ranges.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use serde::{Deserialize, Serialize};

/// The default target: the load server's default address on this machine.
pub const DEFAULT_TARGET: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 7777);

/// Where an address points.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AddrScope {
    /// This machine (`127.0.0.0/8`, `::1`).
    Loopback,
    /// A private or local network: RFC 1918, link-local, carrier-grade NAT (`100.64.0.0/10`, the
    /// range overlay VPNs use), IPv6 unique-local (`fc00::/7`) and link-local (`fe80::/10`).
    Private,
    /// Anything else: a machine on the public internet.
    Public,
}

impl AddrScope {
    /// Stable lowercase name (summary JSON, logs).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Loopback => "loopback",
            Self::Private => "private",
            Self::Public => "public",
        }
    }
}

fn scope_v4(ip: Ipv4Addr) -> AddrScope {
    let [a, b, ..] = ip.octets();
    let cgnat = a == 100 && (64..128).contains(&b);
    if ip.is_loopback() {
        AddrScope::Loopback
    } else if ip.is_private() || ip.is_link_local() || cgnat {
        AddrScope::Private
    } else {
        AddrScope::Public
    }
}

fn scope_v6(ip: Ipv6Addr) -> AddrScope {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return scope_v4(v4);
    }
    let first = ip.segments()[0];
    if ip.is_loopback() {
        AddrScope::Loopback
    } else if (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80 {
        AddrScope::Private
    } else {
        AddrScope::Public
    }
}

/// Where `ip` points.
pub fn scope(ip: IpAddr) -> AddrScope {
    match ip {
        IpAddr::V4(v4) => scope_v4(v4),
        IpAddr::V6(v6) => scope_v6(v6),
    }
}

/// The warning to print before loading `target`, when it is neither loopback nor private.
pub fn target_warning(target: SocketAddr) -> Option<String> {
    (scope(target.ip()) == AddrScope::Public).then(|| {
        format!(
            "warning: target {target} is a public address. Only load a server you run or are \
             authorized to test; every bot sends real traffic to it."
        )
    })
}

/// The warning to print before a load server listens on `bind`, when machines beyond this one's
/// network can reach it: every interface (`0.0.0.0`, `::`) or a public address.
pub fn listen_warning(bind: SocketAddr) -> Option<String> {
    let ip = bind.ip();
    let reach = if ip.is_unspecified() {
        "every interface, including any public one"
    } else if scope(ip) == AddrScope::Public {
        "a public address"
    } else {
        return None;
    };
    Some(format!(
        "listening on {bind}, {reach}: any machine that can reach it can join and load it."
    ))
}

/// Parses a target: a literal IP address with or without a port (`default_port` when absent), or
/// `localhost`. Host names are refused (the bot connects to exactly the address it is given), and
/// so are the unspecified, multicast and broadcast addresses.
///
/// # Errors
///
/// The text is not a literal address, or names an address a load test must not send to.
pub fn parse_target(text: &str, default_port: u16) -> Result<SocketAddr, String> {
    let text = text.trim();
    let addr = if let Ok(addr) = text.parse::<SocketAddr>() {
        addr
    } else if let Ok(ip) = text.parse::<IpAddr>() {
        SocketAddr::new(ip, default_port)
    } else if text == "localhost" {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), default_port)
    } else if let Some(port) = text.strip_prefix("localhost:") {
        let port = port
            .parse::<u16>()
            .map_err(|_| format!("bad port in target {text:?}"))?;
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
    } else {
        return Err(format!(
            "target {text:?} is not a literal IP address (host names are not resolved)"
        ));
    };
    let ip = addr.ip();
    let broadcast = matches!(ip, IpAddr::V4(v4) if v4.is_broadcast());
    if ip.is_unspecified() || ip.is_multicast() || broadcast {
        return Err(format!("target {addr} is not a unicast address"));
    }
    if addr.port() == 0 {
        return Err(format!("target {addr} has port 0"));
    }
    Ok(addr)
}

/// The local address a bot binds to reach `target`: port 0 on loopback for a loopback target,
/// otherwise the unspecified address of the target's family.
pub fn bind_for(target: SocketAddr) -> SocketAddr {
    match (target.ip(), scope(target.ip())) {
        (IpAddr::V4(_), AddrScope::Loopback) => SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        (IpAddr::V6(_), AddrScope::Loopback) => SocketAddr::from((Ipv6Addr::LOCALHOST, 0)),
        (IpAddr::V4(_), _) => SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
        (IpAddr::V6(_), _) => SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
    }

    #[test]
    fn scopes_cover_loopback_private_and_public_ranges() {
        assert_eq!(scope(ip("127.0.0.1")), AddrScope::Loopback);
        assert_eq!(scope(ip("127.8.9.10")), AddrScope::Loopback);
        assert_eq!(scope(ip("::1")), AddrScope::Loopback);
        for private in [
            "10.1.2.3",
            "172.16.0.1",
            "172.31.255.254",
            "192.0.2.75",
            "169.254.3.4",
            "100.64.0.1",
            "100.127.255.1",
            "fd12::1",
            "fe80::1",
            "::ffff:192.168.0.2",
        ] {
            assert_eq!(scope(ip(private)), AddrScope::Private, "{private}");
        }
        for public in [
            "8.8.8.8",
            "172.32.0.1",
            "100.128.0.1",
            "2001:db8::1",
            "::ffff:1.1.1.1",
        ] {
            assert_eq!(scope(ip(public)), AddrScope::Public, "{public}");
        }
    }

    #[test]
    fn only_public_targets_warn() {
        assert!(target_warning(DEFAULT_TARGET).is_none());
        assert!(target_warning(SocketAddr::from(([192, 168, 1, 9], 7777))).is_none());
        let warning = target_warning(SocketAddr::from(([203, 0, 114, 7], 7777)));
        assert!(warning.is_some_and(|w| w.contains("public address")));
    }

    #[test]
    fn listening_beyond_the_local_network_warns() {
        assert!(listen_warning(DEFAULT_TARGET).is_none());
        assert!(listen_warning(SocketAddr::from(([10, 0, 0, 2], 7777))).is_none());
        let every = listen_warning(SocketAddr::from(([0, 0, 0, 0], 7777)));
        assert!(every.is_some_and(|w| w.contains("every interface")));
        let public = listen_warning(SocketAddr::from(([203, 0, 114, 7], 7777)));
        assert!(public.is_some_and(|w| w.contains("public address") && !w.contains("target")));
    }

    #[test]
    fn targets_are_literal_unicast_addresses() {
        assert_eq!(
            parse_target("127.0.0.1:9000", 7777),
            Ok(SocketAddr::from(([127, 0, 0, 1], 9000)))
        );
        assert_eq!(
            parse_target("10.0.0.2", 7777),
            Ok(SocketAddr::from(([10, 0, 0, 2], 7777)))
        );
        assert_eq!(parse_target("localhost", 7777), Ok(DEFAULT_TARGET));
        assert_eq!(
            parse_target("localhost:7001", 7777),
            Ok(SocketAddr::from(([127, 0, 0, 1], 7001)))
        );
        assert_eq!(parse_target("[::1]:7001", 7777).map(|a| a.port()), Ok(7001));
        for refused in [
            "example.com:7777",
            "0.0.0.0:7777",
            "255.255.255.255:1",
            "224.0.0.1:7777",
            "[::]:1",
            "127.0.0.1:0",
        ] {
            assert!(parse_target(refused, 7777).is_err(), "{refused}");
        }
    }

    #[test]
    fn bind_follows_the_target_scope() {
        assert_eq!(bind_for(DEFAULT_TARGET), SocketAddr::from(([127, 0, 0, 1], 0)));
        assert_eq!(
            bind_for(SocketAddr::from(([192, 168, 0, 4], 1))),
            SocketAddr::from(([0, 0, 0, 0], 0))
        );
    }
}
