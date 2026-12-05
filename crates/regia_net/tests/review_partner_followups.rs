// SPDX-License-Identifier: MPL-2.0
//! Regression proofs for ADR-10900. Tests of open items fail until the item is resolved;
//! the closed-form scalar arithmetic check must pass. Do not relax their assertions.

use std::net::IpAddr;

use regia_net::crypto::PlayerKey;
use regia_net::lobby::hub::{
    AdmitGate, HUB_TOML_FORMAT_VERSION, HubFile, MAX_TRACKED_KEYS, migrate_hub_toml,
};

/// TOML permits quoted keys, explicit positive signs and radix-prefixed integers. The v1
/// loader accepts them, so migrating them must yield another loadable configuration.
#[test]
fn review_hub_migration_accepts_every_legacy_version_spelling() {
    let mut failures = Vec::new();
    for version in [
        "\"format_version\" = 1",
        "'format_version' = 1",
        "format_version = +1",
        "format_version = 0x1",
        "format_version = 0o1",
        "format_version = 0b1",
    ] {
        let source = format!("{version}\nport = 7812\n");
        let original = HubFile::from_toml(&source).expect("valid legacy hub file");
        assert_eq!(original.format_version, 1);
        let migrated = migrate_hub_toml(&source).expect("migration accepts v1");
        match HubFile::from_toml(&migrated) {
            Ok(file) => {
                assert_eq!(file.format_version, HUB_TOML_FORMAT_VERSION);
                assert_eq!(file.port, original.port);
            }
            Err(errors) => failures.push((source, migrated, errors)),
        }
    }
    assert!(
        failures.is_empty(),
        "migration produced invalid TOML: {failures:#?}"
    );
}

/// A version-looking line inside a multiline string is data. The migrator must update the
/// actual root version and preserve the key path verbatim.
#[test]
fn review_hub_migration_preserves_multiline_string_data() {
    let source = "key_path = '''\nformat_version = 1\n'''\nformat_version = 1\nport = 7812\n";
    let original = HubFile::from_toml(source).expect("valid legacy hub file");
    let migrated = migrate_hub_toml(source).expect("migration accepts v1");
    let current = HubFile::from_toml(&migrated).expect("load migrated hub file");
    assert_eq!(current.key_path, original.key_path, "migration changed user data");
    assert_eq!(current.format_version, HUB_TOML_FORMAT_VERSION);
}

/// Raising the flat rate was the documented workaround before ADR-10900. Such a v1 file
/// must keep loading even when its base exceeds the new ceiling's default.
#[test]
fn review_hub_legacy_raised_address_limit_still_loads() {
    let source = "format_version = 1\n[limits]\nper_address_per_sec = 2000\n";
    let file = HubFile::from_toml(source).expect("valid v1 raised-address-limit configuration");
    assert_eq!(file.limits.per_address_per_sec, 2000);
    let migrated = migrate_hub_toml(source).expect("migrate legacy config");
    let current = HubFile::from_toml(&migrated).expect("migrated legacy config must load");
    assert_eq!(current.limits.per_address_per_sec, 2000);
}

/// Expired player keys must release the global key budget even when their address remains
/// live through anonymous traffic. Otherwise unrelated new NATs lose their scaling allowance.
#[test]
fn review_hub_expired_keys_release_global_capacity_for_other_addresses() {
    let mut gate = AdmitGate::default();
    // 256 addresses with 64 keys apiece: within the default endpoint's per-address peer cap,
    // and enough to fill the gate's global allowance-key budget.
    assert_eq!(MAX_TRACKED_KEYS, 256 * 64);
    for address in 0..256u16 {
        let [hi, lo] = address.to_be_bytes();
        let addr = IpAddr::from([100, 64, hi, lo]);
        for player in 0..64u16 {
            let mut bytes = [0; 32];
            bytes[..2].copy_from_slice(&(address * 64 + player).to_be_bytes());
            gate.admit(Some(addr), Some(&PlayerKey(bytes)), 0)
                .expect("initial keyed request");
        }
    }
    for address in 0..256u16 {
        let [hi, lo] = address.to_be_bytes();
        let addr = IpAddr::from([100, 64, hi, lo]);
        // Keep the address bucket alive after its keys' two-second lifetime ends.
        gate.admit(Some(addr), None, 1500).expect("anonymous request");
    }
    let newcomer = IpAddr::from([100, 65, 0, 1]);
    let key = PlayerKey([255; 32]);
    gate.admit(Some(newcomer), Some(&key), 2501)
        .expect("new address's proven player");
    assert_eq!(
        gate.keys_behind(newcomer),
        1,
        "all previously counted keys expired 501 ms ago; their live address buckets must not pin capacity"
    );
    assert_eq!(gate.address_allowance(newcomer), 50);
}

/// A very long positive half-life rounds its per-step factor to 1.0. This is still within
/// the inverse helper's contract (`keep` above zero), and the capped decay still has a floor.
#[cfg(feature = "ecs")]
#[test]
fn review_capped_offset_inverse_handles_keep_rounded_to_one() {
    use glam::Vec3;
    use regia_net::predict::{decayed_offset, max_correction_step_m, offset_before_decay};
    use regia_net::settings::PredictionSettings;

    let settings = PredictionSettings {
        smooth_half_life_ms: 1.0e12,
        ..PredictionSettings::default()
    };
    let step_ms = 1000.0 / 60.0;
    let keep = 0.5f32.powf((step_ms / settings.smooth_half_life_ms) as f32);
    assert_eq!(keep, 1.0, "a supported half-life can round to one");
    let cap = max_correction_step_m(&settings, step_ms);
    let drawn = Vec3::new(0.1, -0.05, 0.025);
    let stored = offset_before_decay(drawn, keep, cap);
    let actual = decayed_offset(stored, keep, cap);
    assert!(
        actual.distance(drawn) < 1.0e-6,
        "inverse must preserve the vehicle's drawn offset: wanted {drawn}, got {actual}"
    );
}

/// Sprint rule 8 requires each feature to have a coverage row linking its agent surface.
/// The old hub-v1 and prediction rows do not document these two new feature contracts.
#[test]
fn review_book_coverage_records_both_partner_features() {
    let coverage = include_str!("../../../book/COVERAGE.md");
    let hub = coverage.lines().any(|line| {
        line.starts_with('|') && line.contains("hub-toml") && line.contains("v2") && line.contains("migrat")
    });
    let prediction = coverage.lines().any(|line| {
        line.starts_with('|') && line.contains("max_correction_speed_mps") && line.contains("net.prediction")
    });
    assert!(
        hub && prediction,
        "book/COVERAGE.md must record the hub v2 migration and correction cap's agent surface: hub={hub}, prediction={prediction}"
    );
}

/// The normative prediction spec must describe the new default smoothing behavior, its saved
/// setting, and the agent fields added to observe it, consistently with ADR-10900.
#[test]
fn review_prediction_spec_records_the_capped_decay_contract() {
    let spec = include_str!("../../../docs/specs/73-client-prediction-reconciliation.md");
    let smoothing = spec
        .split_once("### 6.4 Correction smoothing")
        .and_then(|(_, rest)| rest.split_once("### 6.5"))
        .is_some_and(|(section, _)| section.contains("max_correction_speed_mps"));
    let settings = spec
        .split_once("## 10. Files and formats")
        .and_then(|(_, rest)| rest.split_once("## 11."))
        .is_some_and(|(section, _)| section.contains("max_correction_speed_mps"));
    let protocol = spec
        .split_once("## 12. Agent protocol surface")
        .and_then(|(_, rest)| rest.split_once("## 13."))
        .is_some_and(|(section, _)| {
            section.contains("max_correction_step_m") && section.contains("visual_offset_m")
        });
    assert!(
        smoothing && settings && protocol,
        "spec 73 must record ADR-10900: smoothing={smoothing}, settings={settings}, protocol={protocol}"
    );
}

/// Closed-form, binary-rational examples pin all three decay pieces across native hosts.
/// The diagonal vectors have exact Pythagorean lengths, so these expected bits follow from
/// the geometry rather than from a captured implementation output.
#[cfg(feature = "ecs")]
#[test]
fn review_capped_decay_has_identical_bits_in_all_three_pieces() {
    use glam::Vec3;
    use regia_net::predict::{decayed_offset, max_correction_step_m};
    use regia_net::settings::PredictionSettings;

    let settings = PredictionSettings {
        max_correction_speed_mps: 7.5,
        ..PredictionSettings::default()
    };
    let cap = max_correction_step_m(&settings, 1000.0 / 60.0);
    assert_eq!(cap, Some(0.125));
    for (label, start, keep, expected) in [
        (
            "cap: length 3/4 closes by 1/8",
            Vec3::new(0.25, 0.5, 0.5),
            0.5,
            Vec3::new(5.0 / 24.0, 5.0 / 12.0, 5.0 / 12.0),
        ),
        (
            "half-life: length 3/32 halves",
            Vec3::new(0.03125, 0.0625, 0.0625),
            0.5,
            Vec3::new(0.015625, 0.03125, 0.03125),
        ),
        (
            "floor: length 1/32 closes by 1/64",
            Vec3::new(0.03125, 0.0, 0.0),
            0.99,
            Vec3::new(0.015625, 0.0, 0.0),
        ),
        (
            "tail: shorter than the floor clears",
            Vec3::new(0.00390625, 0.0, 0.0),
            0.99,
            Vec3::ZERO,
        ),
    ] {
        let actual = decayed_offset(start, keep, cap);
        assert_eq!(
            actual.to_array().map(f32::to_bits),
            expected.to_array().map(f32::to_bits),
            "{label}: {actual} vs {expected}"
        );
    }
}
