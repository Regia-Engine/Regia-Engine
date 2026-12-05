// SPDX-License-Identifier: MPL-2.0
//! Additional boundary checks for the ADR-10944 hub configuration changes.

use regia_net::lobby::hub::{HUB_TOML_FORMAT_VERSION, HubFile, migrate_hub_toml};

/// What the v1 step appends after the rewritten version (ADR-10397: the relay stays off;
/// ADR-11115). Every byte before it is the source's own.
const V1_APPENDED: &str = "\n[relay]\nenabled = false\nbind = \"0.0.0.0\"\nport = 7812\nallocation_cap = 256\n\
                           per_address_per_sec = 30\n\n[bans]\npath = \"hub-bans.txt\"\n\n[log]\ndir = \"logs\"\n";

#[test]
fn migration_replaces_only_the_root_integer_bytes() {
    for key in [
        "format_version",
        "\"format_version\"",
        "'format_version'",
        "\"format_\\u0076ersion\"",
    ] {
        for value in ["1", "+1", "0x0_1", "0o0_1", "0b0_1"] {
            let prefix = "# Café ☕\r\nkey_path = '''\r\n[limits]\r\nformat_version = 1\r\n'''\r\n";
            let source = format!("{prefix}{key} = {value} # keep this comment\r\nport = 7812\r\n");
            let before = HubFile::from_toml(&source).expect("legacy TOML");
            let migrated = migrate_hub_toml(&source).expect("migration");
            assert_eq!(
                migrated,
                format!(
                    "{prefix}{key} = {HUB_TOML_FORMAT_VERSION} # keep this comment\r\nport = 7812\r\n{V1_APPENDED}"
                )
            );
            let after = HubFile::from_toml(&migrated).expect("current TOML");
            assert_eq!(after.key_path, before.key_path);
            assert_eq!(after.port, before.port);
            assert_eq!(migrate_hub_toml(&migrated).expect("already current"), migrated);
        }
    }
}

#[test]
fn absent_root_version_is_inserted_before_tables_without_changing_data() {
    let source = "key_path = '''\nformat_version = 1\n'''\n[limits]\nper_address_per_sec = 2000\n";
    let migrated = migrate_hub_toml(source).expect("migration");
    assert_eq!(
        migrated,
        format!("format_version = {HUB_TOML_FORMAT_VERSION}\n{source}{V1_APPENDED}")
    );
    let before = HubFile::from_toml(source).expect("legacy file");
    let after = HubFile::from_toml(&migrated).expect("current file");
    assert_eq!(after.key_path, before.key_path);
    assert_eq!(after.limits, before.limits);
}

#[test]
fn omitted_ceiling_preserves_bases_but_explicit_small_ceiling_is_rejected() {
    for base in [30, 1000, 2000, u32::MAX] {
        for version in [1, 2] {
            let source = format!("format_version = {version}\n[limits]\nper_address_per_sec = {base}\n");
            let file = HubFile::from_toml(&source).expect("omitted ceiling");
            assert_eq!(file.limits.per_address_ceiling_per_sec, base.max(1000));
            let migrated = migrate_hub_toml(&source).expect("migration");
            assert_eq!(
                HubFile::from_toml(&migrated).expect("migrated").limits,
                file.limits
            );
        }
    }
    let errors = HubFile::from_toml(
        "format_version = 2\n[limits]\nper_address_per_sec = 2000\nper_address_ceiling_per_sec = 1000\n",
    )
    .expect_err("explicit inconsistent ceiling");
    assert!(
        errors
            .iter()
            .any(|e| e.field == "limits.per_address_ceiling_per_sec")
    );
    let flat = HubFile::from_toml(
        "format_version = 2\n[limits]\nper_address_per_sec = 2000\nper_address_ceiling_per_sec = 2000\n",
    )
    .expect("explicit flat limit");
    assert_eq!(flat.limits.per_address_ceiling_per_sec, 2000);
}

#[cfg(feature = "ecs")]
#[test]
fn inverse_round_trips_near_one_and_across_floor_and_cap_boundaries() {
    use glam::Vec3;
    use regia_net::predict::{decayed_offset, offset_before_decay};

    for keep in [0.125, 0.5, 0.99, f32::from_bits(1.0f32.to_bits() - 1), 1.0] {
        for length in [0.0001, 0.015625, 0.03125, 0.1, 1.0, 100.0] {
            let drawn = Vec3::new(0.0, -length, 0.0);
            for cap in [None, Some(0.125)] {
                let actual = decayed_offset(offset_before_decay(drawn, keep, cap), keep, cap);
                assert!(
                    actual.distance(drawn) <= 1.0e-5,
                    "keep={keep}, drawn={drawn}, cap={cap:?}, actual={actual}"
                );
            }
        }
    }
}
