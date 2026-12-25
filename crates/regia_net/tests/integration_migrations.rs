// SPDX-License-Identifier: MPL-2.0
//! Frozen network configuration regressions for the K batch 3 integration (ADR-4854).

use regia_net::server_host::config::{SERVER_TOML_FORMAT_VERSION, ServerSettings, migrate_server_toml};

#[test]
fn prior_server_versions_migrate_without_changing_settings_or_comments() {
    assert_eq!(SERVER_TOML_FORMAT_VERSION, 5);
    assert_eq!(regia_net::formats::server_toml_migration_sources(), [1, 2, 3, 4]);
    for version in [1, 2, 3, 4] {
        let text = format!(
            "# retained\nformat_version = {version} # schema\n[levels]\nrotation = [\"arena\"]\n[persistence]\nenabled = true\nkeep = 7\n[bots]\nmin_players = 2\nmax_bots = 3\n"
        );
        let mut before = ServerSettings::from_toml(&text).expect("old version loads");
        let upgraded = migrate_server_toml(&text).expect("prior version migrates");
        assert!(upgraded.starts_with("# retained\nformat_version = 5 # schema\n"));
        let after = ServerSettings::from_toml(&upgraded).expect("new version loads");
        before.format_version = SERVER_TOML_FORMAT_VERSION;
        assert_eq!(after, before, "all settings survive v{version} migration");
        assert_eq!(migrate_server_toml(&upgraded).expect("idempotent"), upgraded);
    }
}

#[test]
fn entropy_configuration_has_a_registered_schema_migration() {
    // Version 4 (ADR-10200) adds `session.rate_control.first_flight`; version 5 (ADR-10900) adds
    // `prediction.max_correction_speed_mps`; version 6 adds `prediction.input_delay` (ADR-16447)
    // and folds in `prediction.tiered` (ADR-16727, ADR-17213, off by default); v1 to v5 migrate.
    assert_eq!(regia_net::settings::NET_SETTINGS_FORMAT_VERSION, 6);
    assert_eq!(
        regia_net::formats::net_settings_migration_sources(),
        [1, 2, 3, 4, 5]
    );
    let old = regia_net::NetSettings::from_ron("(format_version: 1, replication: (send_every_ticks: 7))")
        .expect("v1 still loads");
    assert_eq!(old.replication.send_every_ticks, 7);
    assert_eq!(old.replication.entropy, regia_net::entropy::EntropyMode::Off);
    assert!(!old.prediction.tiered.enabled);
}

#[test]
fn net_settings_migrator_preserves_nondefault_fields_and_rejects_unknown_versions() {
    let text = "(format_version: 1, replication: (send_every_ticks: 7, mtu_bytes: 900), prediction: (history_ticks: 99))";
    let mut before = regia_net::NetSettings::from_ron(text).expect("source");
    let upgraded = regia_net::settings::migrate_net_settings(text).expect("migrate");
    let after = regia_net::NetSettings::from_ron(&upgraded).expect("upgraded");
    before.format_version = regia_net::settings::NET_SETTINGS_FORMAT_VERSION;
    assert_eq!(after, before);
    assert!(!upgraded.contains('\r'));
    assert_eq!(
        regia_net::settings::migrate_net_settings(&upgraded).expect("idempotent"),
        upgraded
    );
    // Version 6 is current since ADR-16447 (with ADR-16727 folded under ADR-17213); 7 is newer.
    for text in ["(format_version: 0)", "(format_version: 7)", "broken"] {
        assert!(regia_net::settings::migrate_net_settings(text).is_err(), "{text}");
    }
}

/// `session.rate_control` (spec 120 § 4.2, ADR-8301) is folded into the unreleased v3 as an
/// additive section (ADR-7724): a v2 file migrates with every setting kept and the rate
/// controller's defaults (on, 16 KiB/s up and 32 KiB/s down floors, 10 s breaker, listen servers
/// share the uplink); a v3 file without the section takes them; a v3 file names its own values.
#[test]
fn net_settings_rate_control_is_additive_in_v3_with_its_defaults() {
    let text = "(format_version: 2, session: (timeout_s: 40.0), replication: (client_rate_bytes: 30000))";
    let mut before = regia_net::NetSettings::from_ron(text).expect("v2");
    let upgraded = regia_net::settings::migrate_net_settings(text).expect("migrate");
    let after = regia_net::NetSettings::from_ron(&upgraded).expect("current");
    // A v2 file migrates to the current version (v6 since ADR-16447 / ADR-17213), rate control kept.
    before.format_version = regia_net::settings::NET_SETTINGS_FORMAT_VERSION;
    assert_eq!(after.replication, before.replication);
    assert_eq!(after.session.rate_control, before.session.rate_control);
    assert!(upgraded.contains("format_version: 6"), "{upgraded}");
    assert!(upgraded.contains("rate_control"), "{upgraded}");
    let plain = regia_net::NetSettings::from_ron("(format_version: 3, session: (timeout_ms: 40000))")
        .expect("v3 without rate_control");
    assert_eq!(plain.session.rate_control, regia_net::cc::RateSettings::default());
    let r = &after.session.rate_control;
    assert!(r.enabled && r.listen_shared_uplink);
    assert_eq!(
        (r.floor_up_bytes_per_second, r.floor_down_bytes_per_second),
        (16_384, 32_768)
    );
    assert_eq!(r.circuit_breaker_ms, 10_000);
    let own = regia_net::NetSettings::from_ron(
        "(format_version: 3, session: (rate_control: (enabled: false, floor_up_bytes_per_second: 8192)))",
    )
    .expect("v3 values");
    assert!(!own.session.rate_control.enabled);
    assert_eq!(own.session.rate_control.client().floor_bytes_per_second, 8_192);
    assert!(!own.session.rate_control.server().enabled);
}

/// Version 4 (ADR-10200, ADR-10231): `session.rate_control.first_flight`, off by default
/// (ADR-10156's first flight is opt-in). A v3 file has no such
/// key: it loads with the first flight off, as before, and migrates by a version step with every
/// other setting kept; a v4 file can switch it on, and the switch reaches both ends' controller
/// settings.
#[test]
fn net_settings_v4_adds_the_first_flight_key_off_by_default() {
    let v3 =
        "(format_version: 3, session: (timeout_ms: 40000, rate_control: (start_bytes_per_second: 65536)))";
    let mut before = regia_net::NetSettings::from_ron(v3).expect("v3 loads");
    assert!(
        !before.session.rate_control.first_flight,
        "a v3 file reads the default"
    );
    assert!(!regia_net::cc::RateSettings::default().first_flight);
    assert!(!regia_net::cc::RateConfig::default().first_flight);
    let upgraded = regia_net::settings::migrate_net_settings(v3).expect("v3 migrates");
    // To the current version (v6 since ADR-16447 / ADR-17213), through v4's first flight.
    assert!(upgraded.contains("format_version: 6"), "{upgraded}");
    assert!(upgraded.contains("first_flight: false"), "{upgraded}");
    let after = regia_net::NetSettings::from_ron(&upgraded).expect("v4 loads");
    before.format_version = regia_net::settings::NET_SETTINGS_FORMAT_VERSION;
    assert_eq!(after, before, "every v3 setting survives");
    assert_eq!(
        regia_net::settings::migrate_net_settings(&upgraded).expect("idempotent"),
        upgraded
    );
    let on = regia_net::NetSettings::from_ron(
        "(format_version: 4, session: (rate_control: (first_flight: true)))",
    )
    .expect("v4 names its own value");
    let r = &on.session.rate_control;
    assert!(r.first_flight);
    assert!(r.server().first_flight && r.client().first_flight);
    let off = regia_net::cc::RateSettings::default();
    assert!(!off.server().first_flight && !off.client().first_flight);
}

#[test]
fn writing_legacy_net_settings_stamps_the_current_schema() {
    let mut old = regia_net::NetSettings::from_ron("(format_version: 1, replication: (mtu_bytes: 900))")
        .expect("legacy load");
    let text = old.to_ron().expect("write settings");
    let current = regia_net::NetSettings::from_ron(&text).expect("read settings");
    assert_eq!(
        current.format_version,
        regia_net::settings::NET_SETTINGS_FORMAT_VERSION
    );
    old.format_version = regia_net::settings::NET_SETTINGS_FORMAT_VERSION;
    assert_eq!(current, old);
}

#[test]
fn timeout_policy_migrates_legacy_seconds_and_writes_only_milliseconds() {
    for version in [1, 2] {
        let text = format!("(format_version: {version}, session: (timeout_s: 30.0))");
        let migrated = regia_net::settings::migrate_net_settings(&text).expect("migrate");
        let settings = regia_net::NetSettings::from_ron(&migrated).expect("load");
        assert_eq!(settings.session.timeout_policy().timeout_ms, 30_000);
        assert_eq!(settings.session.interrupt_ms, 1_500);
        assert_eq!(settings.session.start_grace_ms, 30_000);
        assert!(migrated.contains("timeout_ms: 30000"));
        assert!(!migrated.contains("    timeout_s:"));
        assert_eq!(
            regia_net::settings::migrate_net_settings(&migrated).expect("idempotent"),
            migrated
        );
    }
    let settings = regia_net::NetSettings::from_ron(
        "(format_version: 3, session: (timeout_ms: 40000, interrupt_ms: 2500, start_grace_ms: 60000))",
    )
    .expect("v3");
    assert_eq!(
        settings.session.timeout_policy(),
        regia_net::session::TimeoutPolicy {
            timeout_ms: 40_000,
            interrupt_ms: 2_500,
            start_grace_ms: 60_000
        }
    );
}

#[test]
fn server_timeout_policy_is_configurable_and_migrates_without_resetting_it() {
    for version in [1, 2, 3, 4] {
        let text = format!(
            "format_version = {version}\n[levels]\nrotation = [\"arena\"]\n[net]\ntimeout_ms = 40000\ninterrupt_ms = 2500\nstart_grace_ms = 60000\n"
        );
        let migrated = migrate_server_toml(&text).expect("migrate");
        let settings = ServerSettings::from_toml(&migrated).expect("load");
        assert_eq!(
            settings.timeout,
            regia_net::session::TimeoutPolicy {
                timeout_ms: 40_000,
                interrupt_ms: 2_500,
                start_grace_ms: 60_000
            }
        );
    }
}

#[test]
fn timeout_policy_reload_reports_every_restart_only_key() {
    let before = ServerSettings::default();
    let mut after = before.clone();
    after.timeout.interrupt_ms += 1;
    after.timeout.timeout_ms += 1;
    after.timeout.start_grace_ms += 1;
    assert_eq!(
        before.restart_only_changes(&after),
        ["net.interrupt_ms", "net.timeout_ms", "net.start_grace_ms"]
    );
    assert!(before.hot_changes(&after).is_empty());
}

/// Version 5 (ADR-10900): `prediction.max_correction_speed_mps`. A v4 file has no such key: it
/// loads with the default cap (presentation only) and migrates by a version step with every other
/// setting kept; a v5 file can turn the cap off.
#[test]
fn net_settings_v5_adds_the_correction_speed_cap() {
    let v4 = "(format_version: 4, prediction: (smooth_half_life_ms: 50.0, snap_distance_m: 3.0))";
    let mut before = regia_net::NetSettings::from_ron(v4).expect("v4 loads");
    assert_eq!(
        before.prediction.max_correction_speed_mps,
        regia_net::settings::DEFAULT_MAX_CORRECTION_SPEED_MPS
    );
    let upgraded = regia_net::settings::migrate_net_settings(v4).expect("v4 migrates");
    assert!(upgraded.contains("format_version: 6"), "{upgraded}");
    assert!(upgraded.contains("max_correction_speed_mps: 5.0"), "{upgraded}");
    let after = regia_net::NetSettings::from_ron(&upgraded).expect("v6 loads");
    before.format_version = regia_net::settings::NET_SETTINGS_FORMAT_VERSION;
    assert_eq!(after, before, "every v4 setting survives");
    let off =
        regia_net::NetSettings::from_ron("(format_version: 5, prediction: (max_correction_speed_mps: 0.0))")
            .expect("v5 with the cap off");
    assert_eq!(
        regia_net::predict::max_correction_step_m(&off.prediction, 1000.0 / 60.0),
        None
    );
}

/// Version 6 (ADR-16447): `prediction.input_delay`, off by default. A v5 file has no such key: it
/// loads with input delay off and migrates to the current version with every other setting kept; a
/// v6 file can configure a fixed or adaptive policy.
#[test]
fn net_settings_v6_adds_input_delay_off_by_default() {
    let v5 = "(format_version: 5, prediction: (smooth_half_life_ms: 50.0, max_correction_speed_mps: 6.0))";
    let mut before = regia_net::NetSettings::from_ron(v5).expect("v5 loads");
    assert_eq!(before.prediction.input_delay, regia_net::InputDelayPolicy::off());
    let upgraded = regia_net::settings::migrate_net_settings(v5).expect("v5 migrates");
    assert!(upgraded.contains("format_version: 6"), "{upgraded}");
    assert!(upgraded.contains("input_delay:"), "{upgraded}");
    let after = regia_net::NetSettings::from_ron(&upgraded).expect("v6 loads");
    before.format_version = regia_net::settings::NET_SETTINGS_FORMAT_VERSION;
    assert_eq!(after, before, "every v5 setting survives");
    assert_eq!(
        regia_net::settings::migrate_net_settings(&upgraded).expect("idempotent"),
        upgraded
    );
    let adaptive = regia_net::NetSettings::from_ron(
        "(format_version: 6, prediction: (input_delay: (min_ticks: 1, max_ticks: 4, max_predicted_ticks: Some(6))))",
    )
    .expect("v6 with adaptive policy");
    assert_eq!(
        adaptive.prediction.input_delay,
        regia_net::InputDelayPolicy {
            min_ticks: 1,
            max_ticks: 4,
            max_predicted_ticks: Some(6),
        }
    );
}

/// Version 6 fold (ADR-16727, folded into the unreleased v6 under ADR-7724 and ADR-17213):
/// `prediction.tiered`, off by default until net soak confirms no regression. A v5 file migrates
/// to v6 carrying both `input_delay` and `tiered` (both off by default); a pre-fold v6 file
/// without `tiered` loads with tiered prediction off and stays idempotent; a v6 file can opt in
/// and customize radii; version 7 is refused as newer.
#[test]
fn net_settings_v6_folds_tiered_prediction_off_by_default() {
    let v5 = "(format_version: 5, prediction: (max_correction_speed_mps: 4.0, snap_distance_m: 3.0))";
    let mut before_v5 = regia_net::NetSettings::from_ron(v5).expect("v5 loads");
    assert!(!before_v5.prediction.tiered.enabled);
    assert_eq!(before_v5.prediction.tiered.near_radius_m, 30.0);
    assert_eq!(before_v5.prediction.tiered.mid_radius_m, 100.0);
    let upgraded_v5 = regia_net::settings::migrate_net_settings(v5).expect("v5 migrates");
    assert!(upgraded_v5.contains("format_version: 6"), "{upgraded_v5}");
    assert!(upgraded_v5.contains("input_delay:"), "{upgraded_v5}");
    assert!(upgraded_v5.contains("tiered:"), "{upgraded_v5}");
    let after_v5 = regia_net::NetSettings::from_ron(&upgraded_v5).expect("v6 loads");
    before_v5.format_version = regia_net::settings::NET_SETTINGS_FORMAT_VERSION;
    assert_eq!(after_v5, before_v5, "every v5 setting survives");
    assert_eq!(
        regia_net::settings::migrate_net_settings(&upgraded_v5).expect("idempotent"),
        upgraded_v5
    );

    let v6_plain = "(format_version: 6, prediction: (max_correction_speed_mps: 4.0, snap_distance_m: 3.0))";
    let plain = regia_net::NetSettings::from_ron(v6_plain).expect("v6 without tiered loads");
    assert!(!plain.prediction.tiered.enabled);
    assert_eq!(plain.prediction.tiered.near_radius_m, 30.0);
    assert_eq!(plain.prediction.tiered.mid_radius_m, 100.0);
    assert_eq!(
        regia_net::settings::migrate_net_settings(v6_plain).expect("v6 stays unchanged"),
        v6_plain
    );

    let on = regia_net::NetSettings::from_ron(
        "(format_version: 6, prediction: (tiered: (enabled: true, near_radius_m: 20.0, mid_radius_m: 80.0)))",
    )
    .expect("v6 opt-in");
    assert!(on.prediction.tiered.enabled);
    assert_eq!(on.prediction.tiered.near_radius_m, 20.0);
    assert_eq!(on.prediction.tiered.mid_radius_m, 80.0);
    assert!(matches!(
        regia_net::NetSettings::from_ron("(format_version: 7)"),
        Err(regia_net::settings::NetSettingsError::TooNew {
            found: 7,
            supported: 6
        })
    ));
}

/// Unified unreleased v6 (ADR-17213, ADR-17195, ADR-17220): `prediction.tiered` (default off) and
/// `session.predict_on_rules_mismatch` (default `true`, skipped on write when `true`) coexist in
/// the single v6 schema. The frozen `v6.ron` corpus fixture loads with both defaults, v5 files
/// migrate to v6 preserving explicit settings for both, and combined v6 files round-trip cleanly.
#[test]
fn net_settings_v6_combines_tiered_prediction_and_rules_mismatch_policy() {
    let frozen_v6 = include_str!("../../regia_agent/tests/fixtures/format-corpus/net-settings/v6.ron");
    let loaded_frozen = regia_net::NetSettings::from_ron(frozen_v6).expect("frozen v6.ron parses");
    assert_eq!(loaded_frozen.format_version, 6);
    assert!(!loaded_frozen.prediction.tiered.enabled);
    assert!(loaded_frozen.session.predict_on_rules_mismatch);
    assert_eq!(
        loaded_frozen.session.rules_transfer_max_bytes,
        regia_net::DEFAULT_RULES_TRANSFER_MAX_BYTES
    );

    // v5 file without either new key migrates to v6 with default values and omits default-true
    // `predict_on_rules_mismatch` and default `rules_transfer_max_bytes` on write.
    let v5 = "(format_version: 5, session: (timeout_ms: 25000), prediction: (snap_distance_m: 3.5))";
    let upgraded_v5 = regia_net::settings::migrate_net_settings(v5).expect("v5 migrates");
    assert!(upgraded_v5.contains("format_version: 6"), "{upgraded_v5}");
    assert!(upgraded_v5.contains("tiered:"), "{upgraded_v5}");
    assert!(
        !upgraded_v5.contains("predict_on_rules_mismatch"),
        "default true is omitted on write: {upgraded_v5}"
    );
    assert!(
        !upgraded_v5.contains("rules_transfer_max_bytes"),
        "default 1 MiB cap is omitted on write: {upgraded_v5}"
    );
    let after_v5 = regia_net::NetSettings::from_ron(&upgraded_v5).expect("migrated v5 loads");
    assert_eq!(after_v5.session.timeout_ms, 25_000);
    assert!(after_v5.session.predict_on_rules_mismatch);
    assert_eq!(
        after_v5.session.rules_transfer_max_bytes,
        regia_net::DEFAULT_RULES_TRANSFER_MAX_BYTES
    );
    assert!(!after_v5.prediction.tiered.enabled);
    assert_eq!(after_v5.prediction.snap_distance_m, 3.5);

    // v5 -> v6 migration preserves explicit `predict_on_rules_mismatch: false` and custom
    // `rules_transfer_max_bytes` alongside custom `prediction.tiered` settings, and round-trips.
    let v5_custom = "(format_version: 5, session: (predict_on_rules_mismatch: false, rules_transfer_max_bytes: 262144), prediction: (tiered: (enabled: true, near_radius_m: 18.0, mid_radius_m: 72.0)))";
    let upgraded_custom = regia_net::settings::migrate_net_settings(v5_custom).expect("v5 custom migrates");
    assert!(upgraded_custom.contains("format_version: 6"), "{upgraded_custom}");
    assert!(
        upgraded_custom.contains("predict_on_rules_mismatch: false"),
        "{upgraded_custom}"
    );
    assert!(
        upgraded_custom.contains("rules_transfer_max_bytes: 262144"),
        "{upgraded_custom}"
    );
    let parsed_custom = regia_net::NetSettings::from_ron(&upgraded_custom).expect("v6 custom loads");
    assert!(!parsed_custom.session.predict_on_rules_mismatch);
    assert_eq!(parsed_custom.session.rules_transfer_max_bytes, 262_144);
    assert!(parsed_custom.prediction.tiered.enabled);
    assert_eq!(parsed_custom.prediction.tiered.near_radius_m, 18.0);
    assert_eq!(parsed_custom.prediction.tiered.mid_radius_m, 72.0);
    assert_eq!(
        regia_net::settings::migrate_net_settings(&upgraded_custom).expect("idempotent"),
        upgraded_custom
    );
    let round_trip =
        regia_net::NetSettings::from_ron(&parsed_custom.to_ron().expect("to_ron")).expect("round-trip");
    assert_eq!(round_trip, parsed_custom);
}
