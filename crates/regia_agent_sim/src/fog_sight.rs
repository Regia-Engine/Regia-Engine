// SPDX-License-Identifier: MPL-2.0
//! The `.sight.ron` sight-table file for `regia upgrade-project` and the fuzz registry
//! (KI-GP-019, ADR-10405). The reader lives in `regia_detsim::fog_sight`.

pub use regia_detsim::fog_sight::{
    FOG_SIGHT_FORMAT_VERSION, FOG_SIGHT_SUFFIX, fog_sight_migration_sources, fog_sight_schema_fingerprint,
    from_ron_str, migrate_bytes, to_ron_string,
};
