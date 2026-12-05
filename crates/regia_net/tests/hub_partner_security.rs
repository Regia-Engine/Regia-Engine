// SPDX-License-Identifier: MPL-2.0
//! R86/R87 hostile allocation regressions (ADR-11098), deterministic core clocks.
use regia_net::lobby::hub::{
    HubError, HubEvent, HubFile, HubLimits, HubServer, HubSettings, ReachKind, ReachOffer, migrate_hub_toml,
};
use regia_net::lobby::{LobbyId, LobbySpec, LobbyVisibility, MemberId};
use regia_net::nat::{Candidate, CandidateKind};
use std::net::IpAddr;

fn source(h: &mut HubServer, name: &str, address: IpAddr) -> MemberId {
    source_at(h, name, address, 0)
}
fn source_at(h: &mut HubServer, name: &str, address: IpAddr, now_ms: u64) -> MemberId {
    let member = h.connect(name, now_ms).expect("session");
    h.set_member_address(member, address);
    member
}
fn ip(n: u8) -> IpAddr {
    IpAddr::from([198, 51, 100, n])
}
fn offer() -> ReachOffer {
    // `ReachOffer` is `non_exhaustive` (ADR-10378): another crate assigns its fields.
    let mut offer = ReachOffer::default();
    offer.candidates = vec![Candidate::new(
        CandidateKind::Mapped,
        "203.0.113.1:7777".parse().expect("addr"),
    )];
    offer
}
fn room(h: &mut HubServer, owner: MemberId) -> LobbyId {
    let lobby = h
        .create(
            owner,
            &LobbySpec {
                max_members: 250,
                visibility: LobbyVisibility::Public,
                ..LobbySpec::default()
            },
            0,
        )
        .expect("room");
    h.offer_reach(owner, lobby, offer(), 0).expect("offer");
    lobby
}

/// Eight hostile addresses could hold 64 open exchanges and block 96 of 107 joins.
/// They now hold at most 32; 107 new clients complete reach without waiting for those peers.
#[test]
fn r86_eight_addresses_cannot_pin_the_join_budget() {
    let mut h = HubServer::with_secret(
        HubSettings {
            max_members: 250,
            ..HubSettings::default()
        },
        [11; 32],
    );
    let owner = source(&mut h, "owner", ip(250));
    let lobby = room(&mut h, owner);
    let mut refused = 0;
    for addr in 1..=8 {
        for n in 0..8u8 {
            let m = source(&mut h, &format!("attack{addr}_{n}"), ip(addr));
            h.join(m, lobby, None, 0).expect("join");
            match h.ask_reach(m, lobby, ReachOffer::default(), 0) {
                Ok(()) => {
                    h.approve(owner, lobby, m, true, 0).expect("plan");
                }
                Err(HubError::AskInflight) => refused += 1,
                result => panic!("unexpected {result:?}"),
            }
            drop(h.take_events(m));
        }
    }
    assert_eq!(refused, 32);
    assert_eq!(h.load().pending_asks, 32);
    let mut completed = 0;
    for addr in 20..127 {
        let m = source_at(&mut h, &format!("real{addr}"), ip(addr), 1);
        h.join(m, lobby, None, 1).expect("join");
        h.ask_reach(m, lobby, ReachOffer::default(), 1)
            .expect("new address admitted");
        h.approve(owner, lobby, m, true, 1).expect("plan");
        h.reach_done(m, lobby, ReachKind::Mapped, 0, 1).expect("reached");
        drop(h.take_events(m));
        drop(h.take_events(owner));
        completed += 1;
    }
    assert_eq!(completed, 107);
    h.expire_reach(29_999);
    assert_eq!(h.load().pending_asks, 32);
    h.expire_reach(30_000);
    assert_eq!(h.load().pending_asks, 0);
    assert_eq!(h.load().expired_asks, 32);
    assert_eq!(h.joins().len(), 107, "successful histories survive expiry");
    println!(
        "R86: 8 addresses/64 hostile asks => 32 admitted, 32 refused; legitimate 107/107 completed; expired 32 at 30000 ms"
    );
}

/// 32 addresses publishing eight rooms each could fill lobby_cap=256 (11 of 12 hosts refused).
#[test]
fn r87_thirty_two_addresses_leave_capacity_for_twelve_hosts() {
    let mut h = HubServer::with_secret(HubSettings::default(), [12; 32]);
    let mut denied = 0;
    for addr in 1..=32 {
        for n in 0..8u8 {
            let owner = source(&mut h, &format!("host{addr}_{n}"), ip(addr));
            let result = h.create(
                owner,
                &LobbySpec {
                    visibility: if n.is_multiple_of(2) {
                        LobbyVisibility::Public
                    } else {
                        LobbyVisibility::Private
                    },
                    ..LobbySpec::default()
                },
                0,
            );
            if n < 2 {
                result.expect("within address cap");
            } else {
                assert_eq!(result, Err(HubError::AddressLobbyCap));
                denied += 1;
            }
            drop(h.take_events(owner));
        }
    }
    assert_eq!(h.report().lobbies, 64);
    assert_eq!(denied, 192);
    for addr in 100..112 {
        let m = source(&mut h, &format!("real{addr}"), ip(addr));
        h.create(m, &LobbySpec::default(), 0)
            .expect("new host has capacity");
    }
    assert_eq!(h.report().lobbies, 76);
    println!("R87: 32 addresses/256 attempts => 64 rooms, 192 address refusals; new hosts 12/12 admitted");
}

#[test]
fn r87_handoff_keeps_the_charge_until_the_room_is_destroyed() {
    let mut h = HubServer::with_secret(HubSettings::default(), [13; 32]);
    h.set_admission_limits(HubLimits {
        lobbies_per_address: 1,
        ..HubLimits::default()
    });
    let a = source(&mut h, "a", ip(1));
    let b = source(&mut h, "b", ip(2));
    let c = source(&mut h, "c", ip(1));
    let lobby = h.create(a, &LobbySpec::default(), 0).expect("room");
    h.join(b, lobby, None, 0).expect("join");
    h.leave(a, lobby, 1);
    assert_eq!(h.lobby_info(lobby).expect("room").owner, b);
    assert_eq!(
        h.create(c, &LobbySpec::default(), 1),
        Err(HubError::AddressLobbyCap)
    );
    h.disconnect(a);
    assert_eq!(
        h.create(c, &LobbySpec::default(), 1),
        Err(HubError::AddressLobbyCap)
    );
    h.leave(b, lobby, 2);
    h.create(c, &LobbySpec::default(), 2)
        .expect("charge released with room");
}

#[test]
fn r86_ipv6_rotation_mapped_ipv4_retries_and_late_approval_do_not_bypass_limits() {
    for addresses in [
        ["2001:db8:1:2::1", "2001:db8:1:2::ffff"],
        ["198.51.100.1", "::ffff:198.51.100.1"],
    ] {
        let mut h = HubServer::with_secret(
            HubSettings {
                max_members: 250,
                ..HubSettings::default()
            },
            [14; 32],
        );
        h.set_admission_limits(HubLimits {
            asks_per_address: 1,
            lobbies_per_address: 1,
            ..HubLimits::default()
        });
        let owner = source(&mut h, "owner", ip(250));
        let a = source(&mut h, "a", addresses[0].parse().expect("ip"));
        let b = source(&mut h, "b", addresses[1].parse().expect("ip"));
        let lobby = room(&mut h, owner);
        let other = h.create(a, &LobbySpec::default(), 0).expect("first room");
        assert_eq!(
            h.create(b, &LobbySpec::default(), 0),
            Err(HubError::AddressLobbyCap)
        );
        h.leave(a, other, 0);
        h.join(a, lobby, None, 0).expect("join");
        h.join(b, lobby, None, 0).expect("join");
        h.ask_reach(a, lobby, ReachOffer::default(), 0).expect("ask");
        assert_eq!(
            h.ask_reach(b, lobby, ReachOffer::default(), 1),
            Err(HubError::AskInflight)
        );
        h.ask_reach(a, lobby, ReachOffer::default(), 29_999)
            .expect("retry");
        assert_eq!(h.approve(owner, lobby, a, true, 30_000), Err(HubError::NoAsk));
        assert!(
            !h.take_events(owner)
                .iter()
                .any(|e| matches!(e, HubEvent::ReachAsk { .. }))
        );
        h.ask_reach(b, lobby, ReachOffer::default(), 30_000)
            .expect("expired slot reusable immediately");
    }
}

/// The address limits are `hub.toml` v4 keys (ADR-11098; numbered v4 by ADR-12164 because
/// ADR-11115 had already given v3 to the ceiling keys).
#[test]
fn config_v3_migration_and_positive_limit_validation() {
    for version in [1, 2, 3] {
        let old = format!("# preserved\nformat_version = {version}\n[limits]\nper_address_per_sec = 40\n");
        let migrated = migrate_hub_toml(&old).expect("migrate");
        let rewritten = old.replace(&format!("version = {version}"), "version = 4");
        if version == 1 {
            // From v1 the migrator also appends the relay (off), bans and log tables (ADR-10397).
            assert!(migrated.starts_with(&rewritten), "{migrated}");
        } else {
            assert_eq!(migrated, rewritten);
        }
        let current = HubFile::from_toml(&migrated).expect("v4");
        assert_eq!(current.limits.lobbies_per_address, 2);
        assert_eq!(current.limits.asks_per_address, 4);
        assert_eq!(current.limits.ask_timeout_ms, 30_000);
        assert_eq!(
            HubFile::from_toml(&old).expect("old loads").limits,
            current.limits
        );
        assert_eq!(migrate_hub_toml(&migrated), Ok(migrated));
    }
    for key in ["lobbies_per_address", "asks_per_address", "ask_timeout_ms"] {
        for (version, value) in [(2, 1), (3, 1), (4, 0)] {
            let errors = HubFile::from_toml(&format!(
                "format_version = {version}\n[limits]\n{key} = {value}\n"
            ))
            .expect_err("invalid");
            assert!(errors.iter().any(|e| e.field == format!("limits.{key}")));
        }
    }
}

/// Only pending work spends the address share: successful/denied, leaving and disconnecting
/// release it immediately. A changed deadline is applied to existing work on the next expiry.
#[test]
fn r86_completion_denial_leave_and_disconnect_release_the_source_share() {
    let mut h = HubServer::with_secret(
        HubSettings {
            max_members: 250,
            ..HubSettings::default()
        },
        [15; 32],
    );
    h.set_admission_limits(HubLimits {
        asks_per_address: 1,
        ..HubLimits::default()
    });
    let owner = source(&mut h, "owner", ip(250));
    let lobby = room(&mut h, owner);
    let a = source(&mut h, "a", ip(1));
    let b = source(&mut h, "b", ip(1));
    for m in [a, b] {
        h.join(m, lobby, None, 0).expect("join");
    }
    h.ask_reach(a, lobby, ReachOffer::default(), 0).expect("ask");
    h.approve(owner, lobby, a, true, 0).expect("plan");
    assert_eq!(
        h.ask_reach(b, lobby, ReachOffer::default(), 1),
        Err(HubError::AskInflight)
    );
    h.reach_done(a, lobby, ReachKind::Mapped, 0, 1)
        .expect("completed");
    h.ask_reach(b, lobby, ReachOffer::default(), 1)
        .expect("completion freed share");
    h.approve(owner, lobby, b, false, 1).expect("denied");
    h.ask_reach(a, lobby, ReachOffer::default(), 1)
        .expect("denial freed share");
    h.disconnect(a);
    h.ask_reach(b, lobby, ReachOffer::default(), 2)
        .expect("disconnect freed share");
    h.leave(b, lobby, 2);
    assert_eq!(h.load().pending_asks, 0);
    h.join(b, lobby, None, 2).expect("rejoin");
    h.ask_reach(b, lobby, ReachOffer::default(), 2).expect("new ask");
    h.set_admission_limits(HubLimits {
        asks_per_address: 1,
        ask_timeout_ms: 10,
        ..HubLimits::default()
    });
    assert_eq!(h.approve(owner, lobby, b, true, 12), Err(HubError::NoAsk));
    assert_eq!(h.load().expired_asks, 1);
}

/// A keyed reconnect updates the trusted session address. It must not move existing
/// pending charges into another block and let a source allocate a second share.
#[test]
fn r86_reconnect_churn_cannot_move_a_pending_allocation_charge() {
    let mut h = HubServer::with_secret(
        HubSettings {
            max_members: 250,
            ..HubSettings::default()
        },
        [16; 32],
    );
    h.set_admission_limits(HubLimits {
        asks_per_address: 1,
        ..HubLimits::default()
    });
    let owner = source(&mut h, "owner", ip(250));
    let lobby = room(&mut h, owner);
    let a = source(&mut h, "a", ip(1));
    let b = source(&mut h, "b", ip(1));
    let c = source(&mut h, "c", ip(2));
    for m in [a, b, c] {
        h.join(m, lobby, None, 0).expect("join");
    }
    h.ask_reach(a, lobby, ReachOffer::default(), 0)
        .expect("original allocation");
    h.approve(owner, lobby, a, true, 0).expect("plan");
    h.set_member_address(a, ip(2)); // What a proven reconnect from a new source does.
    assert_eq!(
        h.ask_reach(b, lobby, ReachOffer::default(), 1),
        Err(HubError::AskInflight)
    );
    h.ask_reach(c, lobby, ReachOffer::default(), 1)
        .expect("new source keeps its own allowance");
    h.ask_reach(a, lobby, ReachOffer::default(), 29_999)
        .expect("retry keeps original charge even though new block is full");
    assert_eq!(
        h.ask_reach(b, lobby, ReachOffer::default(), 29_999),
        Err(HubError::AskInflight)
    );
    h.ask_reach(b, lobby, ReachOffer::default(), 30_000)
        .expect("original source freed at original deadline");
    assert_eq!(
        h.load().pending_asks,
        2,
        "b and c each hold one independent share"
    );
}
