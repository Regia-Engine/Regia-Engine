// SPDX-License-Identifier: MPL-2.0
//! IPv4 addresses advertised in a pairing URI.

use std::net::Ipv4Addr;

use if_addrs::IfAddr;

/// Most addresses one listener may have. A receiver tries them one after another and an address
/// that does not answer costs it 1.5 seconds.
pub(crate) const MAX_ADDRESSES: usize = 32;

/// Non-loopback, non-link-local IPv4 addresses, then `127.0.0.1`. [`MAX_ADDRESSES`] at most.
pub(crate) fn advertise_addrs() -> Vec<String> {
    let mut lan = Vec::new();
    if let Ok(list) = if_addrs::get_if_addrs() {
        for iface in list {
            if iface.is_loopback() {
                continue;
            }
            let IfAddr::V4(v4) = iface.addr else {
                continue;
            };
            if !usable_v4(v4.ip) {
                continue;
            }
            let text = v4.ip.to_string();
            if !lan.iter().any(|have| have == &text) {
                lan.push(text);
            }
        }
    }
    lan.truncate(MAX_ADDRESSES - 1);
    lan.push(Ipv4Addr::LOCALHOST.to_string());
    lan
}

fn usable_v4(ip: Ipv4Addr) -> bool {
    !ip.is_loopback()
        && !ip.is_link_local()
        && !ip.is_unspecified()
        && !ip.is_multicast()
        && !ip.is_broadcast()
}

/// Parse one advertised IPv4 address.
pub(crate) fn parse_ipv4(text: &str) -> Result<Ipv4Addr, ()> {
    let ip: Ipv4Addr = text.parse().map_err(|_| ())?;
    if ip.is_unspecified() || ip.is_multicast() || ip.is_broadcast() {
        return Err(());
    }
    Ok(ip)
}
