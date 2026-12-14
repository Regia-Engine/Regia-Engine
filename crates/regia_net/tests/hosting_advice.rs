// SPDX-License-Identifier: MPL-2.0
//! Measured CPU hosting advice and manual LAN forwarding guidance (ADR-11296).
use regia_net::host_check::{CpuSample, HostingAdvice};

#[test]
fn weak_host_names_the_strongest_eligible_machine() {
    let peers = [
        CpuSample {
            name: "Host".into(),
            tick_us: 9000,
        },
        CpuSample {
            name: "Fast".into(),
            tick_us: 2000,
        },
        CpuSample {
            name: "Unknown".into(),
            tick_us: 0,
        },
    ];
    let advice = HostingAdvice::assess(
        "Host",
        &peers,
        8000,
        Some("192.168.1.8:7777".parse().expect("test operation")),
    );
    assert_eq!(advice.cpu_ok, Some(false));
    assert_eq!(advice.suggested_host.as_deref(), Some("Fast"));
    assert_eq!(advice.forward_to.as_deref(), Some("192.168.1.8:7777"));
    let advice = HostingAdvice::assess(
        "Fast",
        &peers,
        8000,
        Some("0.0.0.0:7777".parse().expect("test operation")),
    );
    assert_eq!(advice.cpu_ok, Some(true));
    assert!(advice.suggested_host.is_none());
    assert!(advice.forward_to.is_none());
}

#[test]
fn ties_are_stable_and_missing_measurements_are_not_a_failure() {
    let mut peers = [
        CpuSample {
            name: "Z".into(),
            tick_us: 1,
        },
        CpuSample {
            name: "A".into(),
            tick_us: 1,
        },
    ];
    assert_eq!(HostingAdvice::assess("missing", &peers, 1, None).cpu_ok, None);
    assert_eq!(HostingAdvice::assess("missing", &peers, 0, None).cpu_ok, None);
    let weak = CpuSample {
        name: "weak".into(),
        tick_us: 9,
    };
    let a = HostingAdvice::assess(
        "weak",
        &[peers[0].clone(), peers[1].clone(), weak.clone()],
        3,
        None,
    );
    peers.reverse();
    let b = HostingAdvice::assess("weak", &[peers[0].clone(), peers[1].clone(), weak], 3, None);
    assert_eq!(a.suggested_host, b.suggested_host);
    assert_eq!(a.suggested_host.as_deref(), Some("A"));
}

#[test]
fn the_strongest_peer_is_named_even_when_every_machine_is_over_budget() {
    let peers = [
        CpuSample {
            name: "weak".into(),
            tick_us: 9,
        },
        CpuSample {
            name: "stronger".into(),
            tick_us: 7,
        },
    ];
    let advice = HostingAdvice::assess("weak", &peers, 3, None);
    assert_eq!(advice.suggested_host.as_deref(), Some("stronger"));
    assert!(
        HostingAdvice::assess("stronger", &peers, 3, None)
            .suggested_host
            .is_none()
    );
}
