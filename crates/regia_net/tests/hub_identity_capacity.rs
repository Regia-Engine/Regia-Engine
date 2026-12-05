// SPDX-License-Identifier: MPL-2.0
//! Live address and identity budgets survive tracking-capacity pressure (ADR-10944).

use std::net::IpAddr;

use regia_net::crypto::PlayerKey;
use regia_net::lobby::hub::{AdmitGate, HubError, MAX_TRACKED_KEYS};

fn key(n: u16) -> PlayerKey {
    let mut bytes = [0; 32];
    bytes[..2].copy_from_slice(&n.to_be_bytes());
    PlayerKey(bytes)
}

fn full_gate() -> AdmitGate {
    let mut gate = AdmitGate::default();
    assert_eq!(MAX_TRACKED_KEYS, 256 * 64);
    for address in 0..256u16 {
        let [hi, lo] = address.to_be_bytes();
        for player in 0..64 {
            gate.admit(
                Some(IpAddr::from([100, 64, hi, lo])),
                Some(&key(address * 64 + player)),
                0,
            )
            .expect("supported proven-player capacity");
        }
    }
    gate
}

#[test]
fn live_identity_budgets_are_not_forgotten_under_capacity_pressure() {
    let mut gate = full_gate();
    let addr = IpAddr::from([100, 64, 0, 0]);
    let admitted = (0..100)
        .filter(|_| gate.admit(Some(addr), Some(&key(0)), 10).is_ok())
        .count();
    assert_eq!(
        admitted, 19,
        "the player's first request already spent one of twenty; live window eviction must not let it flood the NAT"
    );
    for _ in 0..19 {
        gate.admit(Some(addr), Some(&key(1)), 10)
            .expect("the other player retains its own remaining budget");
    }
    for _ in 0..30 {
        gate.admit(Some(addr), None, 10).expect("separate anonymous base");
    }
    assert_eq!(
        gate.admit(Some(addr), None, 10),
        Err(HubError::AddressRateLimited)
    );
}

#[test]
fn full_live_identity_capacity_refuses_new_keys_until_a_window_expires() {
    let mut gate = full_gate();
    let addr = IpAddr::from([100, 65, 0, 1]);
    let newcomer = key(u16::MAX);
    assert_eq!(
        gate.admit(Some(addr), Some(&newcomer), 500),
        Err(HubError::IdentityRateLimited),
        "bounded memory must not be achieved by forgetting live spent budgets"
    );
    assert_eq!(gate.keys_behind(addr), 0, "a refused request adds no allowance");
    gate.admit(Some(addr), Some(&newcomer), 1_000)
        .expect("expired windows release identity capacity at the one-second boundary");
    for _ in 0..19 {
        gate.admit(Some(addr), Some(&newcomer), 1_000)
            .expect("remaining identity allowance");
    }
    assert_eq!(
        gate.admit(Some(addr), Some(&newcomer), 1_000),
        Err(HubError::IdentityRateLimited)
    );
}

#[test]
fn full_address_capacity_preserves_anonymous_spent_budgets() {
    let mut gate = AdmitGate::default();
    for address in 0..4096u16 {
        let [hi, lo] = address.to_be_bytes();
        gate.admit(Some(IpAddr::from([100, 64, hi, lo])), None, 0)
            .expect("supported address capacity");
    }
    let newcomer = IpAddr::from([100, 65, 0, 1]);
    assert_eq!(
        gate.admit(Some(newcomer), None, 10),
        Err(HubError::AddressRateLimited),
        "a new address must not evict a live spent anonymous budget"
    );
    let lowest = IpAddr::from([100, 64, 0, 0]);
    let admitted = (0..100)
        .filter(|_| gate.admit(Some(lowest), None, 10).is_ok())
        .count();
    assert_eq!(admitted, 29, "the first request already spent one of thirty");
    assert_eq!(gate.tracked_addresses(), 4096);
    gate.admit(Some(newcomer), None, 2_011)
        .expect("idle addresses release capacity");
    assert_eq!(gate.tracked_addresses(), 1);
    for _ in 0..29 {
        gate.admit(Some(newcomer), None, 2_011)
            .expect("remaining anonymous allowance");
    }
    assert_eq!(
        gate.admit(Some(newcomer), None, 2_011),
        Err(HubError::AddressRateLimited)
    );
}
