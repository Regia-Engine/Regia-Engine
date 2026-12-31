// SPDX-License-Identifier: MPL-2.0
//! A joined peer whose records come from an address it never validated: they are its own all the same.

use super::*;

/// Such a record spends the peer's packet and byte rate and runs its flood timer, as one from the
/// validated address does.
#[test]
fn records_from_an_unvalidated_address_count_against_the_peers_rate() {
    let over_rate_from = |second_port: bool| {
        let mut pair = sealed_pair_with(ServerConfig {
            inbound: InboundRateConfig {
                packets_per_s: 10,
                burst_packets: 1,
                ..InboundRateConfig::default()
            },
            ..ServerConfig::default()
        });
        let from = if second_port {
            SocketAddr::new(pair.client_addr.ip(), 5200)
        } else {
            pair.client_addr
        };
        pair.server.now_ms += 1_000;
        for i in 0..200u16 {
            // A 2-byte packet number and a ping.
            let [lo, hi] = (100 + i).to_le_bytes();
            let datagram = pair
                .client
                .testing_seal_kind(SealedKind::Payload as u8, &[0x01, lo, hi, 0x03])
                .expect("seal");
            pair.server.handle_datagram(&datagram, from);
        }
        let addr = pair.server.session.peer(pair.peer).map(|p| p.addr);
        assert_eq!(addr, Some(pair.client_addr), "the peer did not move");
        pair.server.totals().over_rate
    };
    let validated = over_rate_from(false);
    assert!(validated >= 180, "{validated}");
    assert_eq!(over_rate_from(true), validated);
}
