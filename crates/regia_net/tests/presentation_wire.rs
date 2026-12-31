// SPDX-License-Identifier: MPL-2.0
//! A presentation report has its own reliable control tag. Loading alone cannot release a seat.

use regia_net::NET_PROTOCOL_VERSION;
use regia_net::connection::{Channel, StreamId};
use regia_net::session::ContentManifest;
use regia_net::session::proto::{Hello, SessionMsg, kind_name, wire_channel};

#[test]
fn presentation_has_a_distinct_strict_reliable_control_message() {
    let bytes = [20, 0x78, 0x56, 0x34, 0x12];
    let report = SessionMsg::decode(&bytes).expect("presentation report");
    assert_eq!(report.encode().expect("encode"), bytes);
    assert_eq!(kind_name(&bytes), "presentation_ready");
    assert_eq!(
        wire_channel(Channel::GAME_RPC, &bytes),
        Channel::Stream(StreamId::CONTROL)
    );
    assert_ne!(
        report,
        SessionMsg::LevelReady {
            travel_id: 0x1234_5678
        }
    );
    assert!(SessionMsg::decode(&bytes[..4]).is_err());
    assert!(SessionMsg::decode(&[20, 1, 0, 0, 0, 1]).is_err());
}

#[test]
fn protocol_six_still_reads_a_protocol_five_hello() {
    let hello = Hello {
        protocol_version: 1,
        protocol_hash: 42,
        manifest: ContentManifest::build("", "", 5, 42, &[]),
        player_names: vec!["Seat".into()],
        password: None,
        auth: None,
        client_rate_bytes: 0,
        reconnect_token: None,
    };
    // Protocol 5 begins with the minimum, then the protocol hash. The version in the
    // empty content manifest names the sender's maximum. No optional trailer follows.
    let old: [u8; 59] = [
        b'R', b'G', b'N', b'H', 1, 0, 0, 0, 42, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 5, 0, 0, 0, 42, 0, 0,
        0, 0, 0, 0, 0, 0xaf, 0x13, 0x49, 0xb9, 0xf5, 0xf9, 0xa1, 0xa6, 0, 0, 0, 0, 1, 4, b'S', b'e', b'a',
        b't', 0, 0, 0, 0, 0, 0, 0,
    ];
    assert_eq!(Hello::decode(&old).expect("decode old handshake"), hello);
    assert_eq!(hello.encode().expect("legacy handshake"), old);
    assert_eq!(NET_PROTOCOL_VERSION, 6);
}
