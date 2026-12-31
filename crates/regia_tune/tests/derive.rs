// SPDX-License-Identifier: MPL-2.0
//! `#[derive(Tunable)]` against the real registry: every id the derive makes up is one the registry takes.

use regia_macros::Tunable;
use regia_tune::dial::valid_id;
use regia_tune::{Tunable as TuneApply, TuneSet, TuneSource, TuneValue};

#[derive(Tunable)]
#[tune(group = "GUN", prefix = "weapon")]
struct Opts {
    #[tune]
    enabled: bool,
    #[tune(label = "Kind", min = 0.0, max = 9.0)]
    r#type: i32,
}

#[test]
fn bare_and_raw_fields_seed_and_apply() {
    let mut opts = Opts {
        enabled: false,
        r#type: 2,
    };
    for dial in <Opts as TuneApply>::dials() {
        assert!(valid_id(&dial.id), "{}", dial.id);
    }
    let mut set = TuneSet::with_live_edit(true);
    opts.seed(&mut set).unwrap_or_else(|err| panic!("{err}"));
    for (id, value) in [
        ("weapon.enabled", TuneValue::Bool(true)),
        ("weapon.type", TuneValue::I32(7)),
    ] {
        set.set(id, value, TuneSource::Panel)
            .unwrap_or_else(|err| panic!("{id}: {err}"));
    }
    set.apply_pending(0);
    opts.apply(&set);
    assert!(opts.enabled);
    assert_eq!(opts.r#type, 7);
}
