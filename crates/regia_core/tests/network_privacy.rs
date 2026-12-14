// SPDX-License-Identifier: MPL-2.0
//! Network-identifier privacy and outbound log boundary regressions (ADR-11296).
use regia_core::privacy::{redact_network, scrub_report_with};

#[test]
fn private_addresses_and_local_names_are_removed() {
    for address in [
        "10.1.2.3",
        "172.16.0.1",
        "172.31.255.254",
        "192.168.5.6",
        "127.0.0.1",
        "169.254.4.5",
        "100.64.0.1",
        "::1",
        "fd12::a",
        "fe80::1234%eth0",
        "::ffff:192.168.1.2",
        "::192.168.1.2",
        "ff08::1",
        "workstation.local",
        "router.lan",
        "localhost",
    ] {
        let line = format!("连接 [{address}]:7777!");
        assert!(!redact_network(&line, &[]).contains(address), "{address}");
        assert!(redact_network(&line, &[]).contains("[network]"));
    }
    assert_eq!(
        redact_network("host=DESKTOP-ALICE port=3", &["desktop-alice"]),
        "host=[network] port=3"
    );
    assert_eq!(
        redact_network("notdesktop-alice", &["desktop-alice"]),
        "notdesktop-alice"
    );
}

#[test]
fn public_addresses_versions_and_unicode_survive() {
    for line in [
        "203.0.113.5:7777",
        "2001:db8::1",
        "v1.2.3.4",
        "172.32.0.1",
        "example.com",
        "路径 αβγ",
        "192.168.1.999",
        "10.1.2.3.4",
    ] {
        assert_eq!(redact_network(line, &[]), line);
    }
}

#[test]
fn outbound_report_boundary_applies_network_redaction() {
    assert_eq!(scrub_report_with("peer=192.168.1.2:99", &[]), "peer=[network]:99");
}

#[test]
fn text_log_formatter_scrubs_messages_and_structured_fields() {
    use std::io::{self, Write};
    use std::sync::{Arc, Mutex};
    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<u8>>>);
    impl Write for Sink {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().expect("test operation").extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let sink = Sink::default();
    let output = sink.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .event_format(regia_core::log::TickFormat(
            tracing_subscriber::fmt::format().with_ansi(false),
        ))
        .with_writer(move || sink.clone())
        .finish();
    tracing::subscriber::with_default(subscriber, || {
        tracing::warn!(peer = "[fd01::1]:7777", "connect to 192.168.1.3");
    });
    let bytes = output.0.lock().expect("test operation");
    let text = String::from_utf8_lossy(&bytes);
    assert!(!text.contains("192.168.1.3"));
    assert!(!text.contains("fd01::1"));
    assert!(text.contains("[network]"));
}

#[test]
fn agent_ring_drops_private_identifiers_before_retaining_a_record() {
    use regia_core::log::ring::{LogQuery, page, push};
    push(
        "WARN",
        "network_privacy_test",
        "peer=[fe80::1%eth0]:7777 gateway=router.local".into(),
    );
    let result = page(&LogQuery {
        target: Some("network_privacy_test".into()),
        ..Default::default()
    });
    assert!(!result.records.is_empty());
    for record in result.records {
        assert!(!record.message.contains("fe80::1"));
        assert!(!record.message.contains("router.local"));
        assert!(record.message.contains("[network]"));
    }
}

#[test]
fn colon_fields_and_local_multicast_are_scrubbed_without_losing_labels() {
    for (input, expected) in [
        ("peer:10.1.2.3:7777", "peer:[network]:7777"),
        ("address:fd00::1", "address:[network]"),
        ("224.0.0.251", "[network]"),
        ("255.255.255.255", "[network]"),
        ("ff02::fb", "[network]"),
        ("fec0::1", "[network]"),
    ] {
        assert_eq!(redact_network(input, &[]), expected);
    }
}

#[test]
fn encoded_literals_do_not_escape_the_report_boundary() {
    for value in [
        "192%2E168%2E1%2E2",
        "fe80%3a%3a1%25eth0",
        "%5Bfd00%3A%3A1%5D%3A7777",
        "router%2Elocal",
    ] {
        assert_eq!(redact_network(value, &[]), "[network]", "{value}");
    }
    assert_eq!(redact_network("literal%FFsuffix", &[]), "literal%FFsuffix");
}

#[test]
fn explicit_hostname_fields_do_not_require_environment_hints() {
    for (input, expected) in [
        ("hostname=remote-workstation", "hostname=[network]"),
        ("host=remote-workstation", "host=[network]"),
        ("machine:PRIVATE-PC", "machine:[network]"),
        (
            r#"{"hostname":"remote-workstation"}"#,
            r#"{"hostname":"[network]"}"#,
        ),
        ("hostname=203.0.113.5", "hostname=203.0.113.5"),
        ("machine_count=3", "machine_count=3"),
    ] {
        assert_eq!(redact_network(input, &[]), expected);
    }
}

#[test]
fn sync_and_async_peer_disk_logs_scrub_human_lines_and_keep_exact_checkpoints() {
    use regia_core::log::session::{AsyncWriterBounds, PeerLog, SessionOptions};
    for asynchronous in [false, true] {
        let dir = regia_test_utils::TempDir::new("peer-network-privacy");
        let options = if asynchronous {
            SessionOptions::default().with_async_writer(AsyncWriterBounds::default())
        } else {
            SessionOptions::default()
        };
        let log = PeerLog::create(dir.path(), "session", 1, options).expect("test operation");
        log.line_at(
            3,
            tracing::Level::INFO,
            "192.168.4.5",
            format_args!("peer=192.168.1.3 hostname=private-pc"),
        )
        .expect("test operation");
        log.hash_trace("world", 3, 0xdeadbeef).expect("test operation");
        log.hash_trace("localhost", 4, 1).expect("test operation");
        log.flush().expect("test operation");
        let human = std::fs::read_to_string(log.directory().join("session.log")).expect("test operation");
        assert!(!human.contains("192.168.1.3"));
        assert!(!human.contains("private-pc"));
        assert!(!human.contains("192.168.4.5"));
        assert!(!human.contains("localhost"));
        assert!(human.contains("peer=[network] hostname=[network]"));
        assert_eq!(
            std::fs::read_to_string(log.directory().join("world.hash")).expect("test operation"),
            "3 00000000deadbeef\n"
        );
        assert_eq!(
            std::fs::read_to_string(log.directory().join("localhost.hash")).expect("test operation"),
            "4 0000000000000001\n"
        );
        log.finish().expect("test operation");
    }
}

#[test]
fn hostname_field_redaction_preserves_unquoted_json_scalars() {
    for value in ["true", "false", "null", "123", "-123", "1e3", "1.25"] {
        let text = format!("{{\"host\": {value}}}");
        assert_eq!(redact_network(&text, &[]), text);
    }
    assert_eq!(
        redact_network(r#"{"hostname": "123"}"#, &[]),
        r#"{"hostname": "[network]"}"#
    );
}

#[test]
fn structured_redaction_keeps_field_names_and_scalar_types_even_with_numeric_hostname_hints() {
    let mut value = serde_json::json!({"host":123,"machine":true,"hostname":"123","true":false,"lan":"10.1.2.3:7777","values":[true,null,123,"true"]});
    assert!(regia_core::privacy::redact_network_value(
        &mut value,
        &["123", "true", "host"]
    ));
    assert_eq!(value["host"], 123);
    assert_eq!(value["machine"], true);
    assert_eq!(value["true"], false);
    assert_eq!(value["hostname"], "[network]");
    assert_eq!(value["lan"], "[network]:7777");
    assert_eq!(value["values"], serde_json::json!([true, null, 123, "[network]"]));
    assert!(!regia_core::privacy::redact_network_value(&mut value, &[]));
}

#[test]
fn structured_private_address_keys_are_anonymized_without_losing_colliding_entries() {
    let mut value =
        serde_json::json!({"192.168.1.2":1,"10.1.2.3":2,"router.local":3,"[network]":4,"host":true});
    assert!(regia_core::privacy::redact_network_value(&mut value, &[]));
    let object = value.as_object().expect("test operation");
    assert_eq!(object.len(), 5);
    assert_eq!(object["host"], true);
    assert_eq!(object["[network]"], 4);
    let text = value.to_string();
    for private in ["192.168.1.2", "10.1.2.3", "router.local"] {
        assert!(!text.contains(private));
    }
    assert!(!regia_core::privacy::redact_network_value(&mut value, &[]));
}

#[test]
fn direct_log_export_scrubs_body_target_and_session_without_changing_numeric_correlation() {
    use regia_core::log::{
        export,
        ring::{LogContext, LogRecord},
    };
    let record = LogRecord {
        seq: 1,
        unix_ms: 2,
        level: "INFO".into(),
        target: "192.168.1.5".into(),
        message: "peer=[fd00::1] hostname=private-pc".into(),
        context: LogContext {
            session: Some("10.1.2.3".into()),
            peer: Some(7),
            tick: Some(11),
            sequence: Some(3),
        },
        completeness: None,
    };
    let text = export::export_json(&[record]);
    for private in ["192.168.1.5", "fd00::1", "private-pc", "10.1.2.3"] {
        assert!(!text.contains(private));
    }
    let value: serde_json::Value = serde_json::from_str(&text).expect("test operation");
    assert_eq!(value["schema"], export::EXPORT_SCHEMA);
    assert_eq!(value["records"][0]["peer"], 7);
    assert_eq!(value["records"][0]["tick"], 11);
    assert_eq!(value["records"][0]["sequence"], 3);
    assert_eq!(value["records"][0]["session"], "[network]");
}

#[test]
fn arbitrary_ascii_log_labels_do_not_hide_addresses_or_consume_hostname_ports() {
    assert_eq!(
        redact_network("gateway:192.168.1.2 transport:fd00::1", &[]),
        "gateway:[network] transport:[network]"
    );
    assert_eq!(
        redact_network("PRIVATE-PC:7777", &["private-pc"]),
        "[network]:7777"
    );
    assert_eq!(redact_network("2001:db8::1", &[]), "2001:db8::1");
}

#[test]
fn unicode_hostnames_are_hidden_without_corrupting_other_unicode_or_adjacent_ips() {
    for name in ["电脑", "PC-电脑", "A\u{301}", "PC🦀"] {
        let line = format!("连接 [{name}]");
        assert_eq!(redact_network(&line, &[name]), "连接 [[network]]");
    }
    assert_eq!(
        redact_network("hostname=电脑 网关:192.168.1.2 服务器10.1.2.3", &[]),
        "hostname=[network] 网关:[network] 服务器[network]"
    );
    assert_eq!(redact_network("电脑%2Elocal", &[]), "[network]");
    assert_eq!(redact_network("路径 αβγ", &[]), "路径 αβγ");
}

#[test]
fn hostname_value_context_handles_quotes_debug_wrappers_and_registered_multiword_names() {
    for (text, expected) in [
        (r#"hostname="Other PC" next=3"#, r#"hostname="[network]" next=3"#),
        (r#"hostname=Some("Other PC") next=3"#, "hostname=[network] next=3"),
        (
            r#"computer-name="电脑 PC" next=3"#,
            r#"computer-name="[network]" next=3"#,
        ),
    ] {
        assert_eq!(redact_network(text, &[]), expected);
    }
    assert_eq!(
        redact_network("hostname=KNOWN PC next=3", &["KNOWN PC"]),
        "hostname=[network] next=3"
    );
    assert_eq!(redact_network("[电脑🦀]", &["电脑", "电脑🦀"]), "[[network]]");
    assert_eq!(
        regia_core::privacy::redact_local_network_field("host_name", "unknown-pc:7777"),
        "[network]:7777"
    );
}
