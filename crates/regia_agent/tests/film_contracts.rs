// SPDX-License-Identifier: MPL-2.0
//! `book/agents/film-contracts.md` against the code (ADR-16992).
//!
//! The page holds one table per contract, found by the `<!-- contract: id -->` line above it. Each
//! table is compared with the type or constants it describes in both directions, so a renamed
//! field, a changed default or a row without code fails here. Field names, kinds and defaults come
//! from the `Debug` form of the values; ranges are probed through `validate()`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use regia::prelude::*;
use regia_agent::{LocalReply, call_local};
use regia_audio::hover_drive::{HoverDrive, HoverDriveInput};
use regia_audio::rotor_audio::{
    MAX_ROTORS, RotorAudioConfig, RotorAudioInputs, RotorAudioModel, RotorDriveInput,
};
use regia_audio::sim_sounds::{
    AirWakeSoundConfig, CoolingTickSpec, FireSoundSpec, LimbCreakConfig, SIM_EVENT_LOG_LEN, ShockSoundConfig,
    ShockSoundKind, SimEventAudioBank, SimEventKind, SimEventRecord, SimSoundError, StartleSoundConfig,
};
use regia_audio::supersonic::{
    AudioSupersonic, MAX_SUPERSONIC_TRACKED_SPEED, MIN_SHOCK_GAP_SECS, MachConeState, SonicBoomEvent,
};
use regia_core::math::Vec3;
use regia_framework::drone::rig::{DEPLOYED_CLIP, DroneRigError, FOLDED_CLIP, ROTOR_NODE_PREFIX};
use regia_framework::foliage_breaks::{
    DEFAULT_FOREST_DEBRIS_PER_FRAME, FOLIAGE_FRACTURE_LOG_LEN, FoliageBlowdownTotals, FoliageFractureEvent,
    MAX_FRACTURE_AUDIO_PER_FRAME,
};
use regia_framework::sim_event_audio::{
    AirWakeEvent, AirWakeSource, CoolingTickEmitter, CreatureStartled, FireSoundEmitter, LimbBendEvent,
    SimEventAudioStats, StartleCause, StartleStimulator, StartleStimulus, StartleableCreature,
};
use regia_physics::multirotor::MultirotorConfig;
use serde_json::{Map, Value, json};

type Row = BTreeMap<String, String>;
type Tables = BTreeMap<String, Vec<Row>>;

/// Fields whose type is an enum; `Debug` cannot tell an enum variant from a struct.
const ENUM_FIELDS: &[&str] = &["rolloff", "binding", "state", "cause", "kind"];

fn page_text() -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../book/agents/film-contracts.md");
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn cells(line: &str) -> Vec<String> {
    line.trim()
        .trim_matches('|')
        .split('|')
        .map(|cell| cell.trim().replace('`', ""))
        .collect()
}

/// Every marked table of the page. A marker without a table, a second table of one name and a row
/// with a wrong number of cells are problems.
fn parse_page(text: &str, problems: &mut Vec<String>) -> Tables {
    let mut tables = Tables::new();
    let mut lines = text.lines().peekable();
    while let Some(line) = lines.next() {
        let Some(id) = line
            .strip_prefix("<!-- contract: ")
            .and_then(|rest| rest.strip_suffix(" -->"))
        else {
            continue;
        };
        let Some(header) = lines.next_if(|l| l.starts_with('|')).map(cells) else {
            problems.push(format!("{id}: no table below the marker"));
            continue;
        };
        lines.next_if(|l| l.starts_with("|---"));
        let mut rows = Vec::new();
        while let Some(line) = lines.next_if(|l| l.starts_with('|')) {
            let row = cells(line);
            if row.len() != header.len() {
                problems.push(format!("{id}: wrong number of cells in {line}"));
                continue;
            }
            rows.push(header.iter().cloned().zip(row).collect());
        }
        if tables.insert(id.to_owned(), rows).is_some() {
            problems.push(format!("{id}: two tables of this name"));
        }
    }
    tables
}

fn cell<'a>(row: &'a Row, column: &str) -> &'a str {
    row.get(column).map_or("", String::as_str)
}

/// The rows of `id` by name, after comparing the names with `expected` in both directions.
fn rows_named<'a>(
    page: &'a Tables,
    id: &str,
    expected: &[String],
    problems: &mut Vec<String>,
) -> BTreeMap<String, &'a Row> {
    let mut rows = BTreeMap::new();
    let Some(table) = page.get(id) else {
        problems.push(format!("{id}: the page has no such table"));
        return rows;
    };
    for row in table {
        let name = cell(row, "Name").to_owned();
        if rows.insert(name.clone(), row).is_some() {
            problems.push(format!("{id}: `{name}` is listed twice"));
        }
    }
    let code: BTreeSet<&String> = expected.iter().collect();
    for name in &code {
        if !rows.contains_key(*name) {
            problems.push(format!("{id}: `{name}` is in the code and not on the page"));
        }
    }
    for name in rows.keys() {
        if !code.contains(name) {
            problems.push(format!("{id}: `{name}` is on the page and not in the code"));
        }
    }
    rows
}

/// The top-level fields of a struct's pretty `Debug` form, in order.
fn debug_fields(value: &impl std::fmt::Debug) -> Vec<(String, String)> {
    let text = format!("{value:#?}");
    let mut fields: Vec<(String, String)> = Vec::new();
    for line in text.lines().skip(1) {
        let Some(inner) = line.strip_prefix("    ") else {
            continue;
        };
        let starts_field = inner.starts_with(|c: char| c.is_ascii_lowercase());
        if let (true, Some((name, value))) = (starts_field, inner.split_once(": ")) {
            fields.push((name.to_owned(), value.to_owned()));
        } else if let Some((_, value)) = fields.last_mut() {
            value.push_str(inner.trim());
        }
    }
    for (_, value) in &mut fields {
        *value = value.trim_end_matches(',').to_owned();
    }
    fields
}

/// The kind the page's Type column shows for a field with this `Debug` value.
fn kind_of(field: &str, debug: &str) -> String {
    let is_entity = debug.split_once('v').is_some_and(|(index, generation)| {
        !index.is_empty()
            && [index, generation]
                .iter()
                .all(|p| p.bytes().all(|b| b.is_ascii_digit()))
    });
    if debug == "true" || debug == "false" {
        "bool".into()
    } else if debug.starts_with('"') {
        "text".into()
    } else if debug == "None" {
        "optional".into()
    } else if let Some(inner) = debug.strip_prefix("Some(") {
        format!("optional {}", kind_of(field, inner.trim_end_matches([')', ','])))
    } else if is_entity {
        "entity".into()
    } else if debug.starts_with("Vec3(") {
        "vec3".into()
    } else if debug.starts_with('[') {
        if debug.contains('{') {
            "list".into()
        } else {
            "vec3".into()
        }
    } else if debug.starts_with('(') {
        "range".into()
    } else if debug.starts_with('{') {
        "map".into()
    } else if debug.parse::<i128>().is_ok() {
        "integer".into()
    } else if debug.parse::<f64>().is_ok() {
        "number".into()
    } else if ENUM_FIELDS.contains(&field) {
        "enum".into()
    } else {
        "struct".into()
    }
}

/// The unit a field's name promises.
fn unit_of(field: &str) -> &'static str {
    const EXACT: &[(&str, &str)] = &[
        ("pitch", "ratio"),
        ("pitch_range", "ratio"),
        ("min_pitch", "ratio"),
        ("max_pitch", "ratio"),
        ("pitch_cap", "ratio"),
        ("pitch_jitter", "ratio"),
        ("pitch_epsilon", "ratio"),
        ("crackle_pitch_jitter", "ratio"),
        ("min_distance", "m"),
        ("max_distance", "m"),
        ("reference_amplitude", "m"),
        ("position", "m"),
        ("airspeed", "m/s"),
        ("velocity", "m/s"),
        ("velocity_override", "m/s"),
        ("rpm", "rpm"),
        ("db_epsilon", "dB"),
    ];
    const SUFFIX: &[(&str, &str)] = &[
        ("db_per_doubling", "dB"),
        ("_rad_s", "rad/s"),
        ("_m_s", "m/s"),
        ("_mps", "m/s"),
        ("_db", "dB"),
        ("_hz", "Hz"),
        ("_c", "°C"),
        ("_rad", "rad"),
        ("_secs", "s"),
        ("_s", "s"),
        ("_steps", "steps"),
        ("_kg", "kg"),
        ("_pa", "Pa"),
        ("_m", "m"),
        ("_position", "m"),
    ];
    EXACT
        .iter()
        .find(|(name, _)| *name == field)
        .or_else(|| SUFFIX.iter().find(|(suffix, _)| field.ends_with(suffix)))
        .map_or("-", |(_, unit)| unit)
}

/// A composite value without spaces, trailing commas and the `.0` of whole numbers.
fn normalized(text: &str) -> String {
    let mut out: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    for close in [")", "]", "}"] {
        out = out.replace(&format!(",{close}"), close);
    }
    let chars: Vec<char> = out.chars().collect();
    let mut kept = String::new();
    let mut i = 0;
    while i < chars.len() {
        let whole = chars[i] == '.'
            && chars.get(i + 1) == Some(&'0')
            && !chars.get(i + 2).is_some_and(char::is_ascii_digit);
        if whole {
            i += 2;
        } else {
            kept.push(chars[i]);
            i += 1;
        }
    }
    kept
}

fn same_default(page: &str, debug: &str) -> bool {
    if let (Ok(a), Ok(b)) = (page.parse::<f32>(), debug.parse::<f32>()) {
        return a == b;
    }
    if let Some(text) = debug.strip_prefix('"').and_then(|t| t.strip_suffix('"')) {
        return page == text || (text.is_empty() && page == "empty");
    }
    let (page, code) = (normalized(page), normalized(debug));
    page == code
        || code.starts_with(&format!("{page}{{"))
        || (page == "all0"
            && code == format!("[{}]", ["RotorDriveInput{rpm:0,load:0}"; MAX_ROTORS].join(",")))
}

/// Names, types and units of a struct's fields, and its defaults when the table has that column.
fn check_fields(page: &Tables, id: &str, value: &impl std::fmt::Debug, problems: &mut Vec<String>) {
    let fields = debug_fields(value);
    let names: Vec<String> = fields.iter().map(|(name, _)| name.clone()).collect();
    let rows = rows_named(page, id, &names, problems);
    for (name, debug) in &fields {
        let Some(row) = rows.get(name) else { continue };
        let kind = kind_of(name, debug);
        if cell(row, "Type") != kind {
            problems.push(format!(
                "{id}.{name}: type {} on the page, {kind} in the code",
                cell(row, "Type")
            ));
        }
        if cell(row, "Unit") != unit_of(name) {
            problems.push(format!(
                "{id}.{name}: unit {} on the page, {} by its name",
                cell(row, "Unit"),
                unit_of(name)
            ));
        }
        if let Some(default) = row.get("Default")
            && !same_default(default, debug)
        {
            problems.push(format!(
                "{id}.{name}: default {default} on the page, {debug} in the code"
            ));
        }
        for (column, text) in row.iter() {
            if text.is_empty() {
                problems.push(format!("{id}.{name}: the {column} cell is empty"));
            }
        }
    }
}

fn check_names(page: &Tables, id: &str, names: &[&str], problems: &mut Vec<String>) {
    let names: Vec<String> = names.iter().map(|n| (*n).to_owned()).collect();
    rows_named(page, id, &names, problems);
}

/// Every value of an enum, from a `next` that matches all variants: a new variant stops the build
/// here until the page has it.
fn all<T: Copy>(first: T, next: impl Fn(T) -> Option<T>) -> Vec<T> {
    std::iter::successors(Some(first), |v| next(*v)).collect()
}

// ---- Ranges, probed through `validate()` -------------------------------------------------------

type Check<'a> = &'a dyn Fn(&Map<String, Value>) -> Result<(), SimSoundError>;

fn number(object: &Map<String, Value>, field: &str) -> f32 {
    object
        .get(field)
        .and_then(Value::as_f64)
        .map_or(f32::NAN, |v| v as f32)
}

/// Lower bounds that name another field, as `(field, the field it follows, strictly above it)`.
fn follows(rows: &BTreeMap<String, &Row>) -> Vec<(String, String, bool)> {
    rows.iter()
        .filter_map(|(name, row)| {
            let (low, _) = cell(row, "Range").split_once("..=")?;
            let strict = low.starts_with('>');
            let low = low.trim_start_matches('>');
            rows.contains_key(low)
                .then(|| (name.clone(), low.to_owned(), strict))
        })
        .collect()
}

/// Sets `field`, and raises the fields whose lower bound it is so that only `field` is on trial.
fn set_with_followers(
    object: &mut Map<String, Value>,
    field: &str,
    value: f32,
    follows: &[(String, String, bool)],
) {
    object.insert(field.to_owned(), json!(value));
    for (follower, _, strict) in follows.iter().filter(|(_, leader, _)| leader == field) {
        let least = if *strict { value.next_up() } else { value };
        if number(object, follower) < least {
            set_with_followers(object, follower, least, follows);
        }
    }
}

fn check_ranges(page: &Tables, id: &str, base: &Value, check: Check, problems: &mut Vec<String>) {
    let Some(base) = base.as_object() else {
        problems.push(format!("{id}: the code does not write an object"));
        return;
    };
    let names: Vec<String> = base.keys().cloned().collect();
    let rows = rows_named(page, id, &names, problems);
    let follows = follows(&rows);
    let mut expect = |name: &str, range: &str, object: &Map<String, Value>, accepted: bool| {
        let result = check(object);
        // A refusal has to be about this field, or the probe says nothing about its range.
        let right = match &result {
            Ok(()) => accepted,
            Err(SimSoundError::Value(field) | SimSoundError::EmptyName(field)) => {
                !accepted && field.rsplit('.').next() == Some(name)
            }
            Err(SimSoundError::Version { .. }) => !accepted && name == "format_version",
            Err(SimSoundError::Parse(_)) => false,
        };
        if !right {
            let value = &object[name];
            problems.push(format!(
                "{id}.{name}: range {range} on the page, but {value} gives {result:?}"
            ));
        }
    };
    for (name, row) in &rows {
        let Some(default) = base.get(name) else { continue };
        let range = cell(row, "Range");
        let mut probe = |value: Value, accepted: bool| {
            let mut object = base.clone();
            object.insert(name.clone(), value);
            expect(name, range, &object, accepted);
        };
        match range {
            "-" => {
                if default.is_number() || (default.is_string() && cell(row, "Type") != "enum") {
                    // The field has a range the page leaves out; a null never validates.
                    probe(Value::Null, true);
                }
            }
            "any" => match default {
                Value::Number(_) => {
                    probe(json!(0), true);
                    probe(json!(u32::MAX), true);
                }
                Value::Object(_) => {
                    probe(json!({}), true);
                    probe(json!({"any kind": ""}), true);
                }
                _ => probe(json!(""), true),
            },
            "non-empty" => {
                probe(json!(" "), false);
                probe(json!("SFX"), true);
            }
            "0 < low <= high <= 8" => {
                probe(json!([f32::MIN_POSITIVE, 8.0]), true);
                probe(json!([8.0, 8.0]), true);
                probe(json!([0.0, 1.0]), false);
                probe(json!([2.0, 1.0]), false);
                probe(json!([1.0, 8.0_f32.next_up()]), false);
            }
            _ => {
                let Some((low, high)) = range.split_once("..=") else {
                    probe(Value::Null, true);
                    continue;
                };
                if default.is_u64() {
                    let (Ok(low), Ok(high)) = (low.parse::<u64>(), high.parse::<u64>()) else {
                        probe(Value::Null, true);
                        continue;
                    };
                    probe(json!(low), true);
                    probe(json!(high), true);
                    probe(json!(high + 1), false);
                    if low > 0 {
                        probe(json!(low - 1), false);
                    }
                    continue;
                }
                let strict = low.starts_with('>');
                let low = low.trim_start_matches('>');
                let low = low.parse::<f32>().unwrap_or_else(|_| number(base, low));
                let Ok(high) = high.parse::<f32>() else {
                    probe(Value::Null, true);
                    continue;
                };
                let (least, below) = if strict {
                    (low.next_up(), low)
                } else {
                    (low, low.next_down())
                };
                for (value, accepted) in [
                    (least, true),
                    (below, false),
                    (high, true),
                    (high.next_up(), false),
                ] {
                    let mut object = base.clone();
                    set_with_followers(&mut object, name, value, &follows);
                    expect(name, range, &object, accepted);
                }
            }
        }
    }
}

fn from_object<T: serde::de::DeserializeOwned>(object: &Map<String, Value>) -> Result<T, SimSoundError> {
    serde_json::from_value(Value::Object(object.clone())).map_err(|e| SimSoundError::Parse(e.to_string()))
}

/// `lo..=hi`, or `0 or more` with no upper bound.
fn clamp_range(row: &Row) -> Option<(f32, Option<f32>)> {
    let range = cell(row, "Range");
    if range == "0 or more" {
        return Some((0.0, None));
    }
    let (low, high) = range.split_once("..=")?;
    Some((low.parse().ok()?, Some(high.parse().ok()?)))
}

// ---- The contracts -----------------------------------------------------------------------------

fn sound_hooks(page: &Tables, problems: &mut Vec<String>) {
    let kinds = all(SimEventKind::FireCrackle, |k| match k {
        SimEventKind::FireCrackle => Some(SimEventKind::CoolingTick),
        SimEventKind::CoolingTick => Some(SimEventKind::AirWake),
        SimEventKind::AirWake => Some(SimEventKind::Startle),
        SimEventKind::Startle => Some(SimEventKind::ShockShake),
        SimEventKind::ShockShake => Some(SimEventKind::LimbCreak),
        SimEventKind::LimbCreak => None,
    });
    check_names(
        page,
        "event_kinds",
        &kinds.iter().map(|k| k.as_str()).collect::<Vec<_>>(),
        problems,
    );
    let shocks = all(ShockSoundKind::Blast, |k| match k {
        ShockSoundKind::Blast => Some(ShockSoundKind::Seismic),
        ShockSoundKind::Seismic => Some(ShockSoundKind::Airblast),
        ShockSoundKind::Airblast => None,
    });
    check_names(
        page,
        "shock_kinds",
        &shocks.iter().map(|k| k.as_str()).collect::<Vec<_>>(),
        problems,
    );
    let causes = all(StartleCause::Proximity, |c| match c {
        StartleCause::Proximity => Some(StartleCause::FastApproach),
        StartleCause::FastApproach => Some(StartleCause::Loud),
        StartleCause::Loud => Some(StartleCause::Wake),
        StartleCause::Wake => None,
    });
    check_names(
        page,
        "startle_causes",
        &causes.iter().map(|c| c.as_str()).collect::<Vec<_>>(),
        problems,
    );

    let bank = SimEventAudioBank::default();
    check_fields(page, "bank", &bank, problems);
    check_fields(page, "air_wake", &AirWakeSoundConfig::default(), problems);
    check_fields(page, "startle", &StartleSoundConfig::default(), problems);
    check_fields(page, "shock_shake", &ShockSoundConfig::default(), problems);
    check_fields(page, "limb_creak", &LimbCreakConfig::default(), problems);
    check_fields(page, "fire", &FireSoundSpec::default(), problems);
    check_fields(page, "cooling", &CoolingTickSpec::default(), problems);

    let bank = json!(bank);
    check_ranges(
        page,
        "bank",
        &bank,
        &|o| from_object::<SimEventAudioBank>(o)?.validate(),
        problems,
    );
    for section in ["air_wake", "startle", "shock_shake", "limb_creak"] {
        let check = |object: &Map<String, Value>| {
            let whole = Map::from_iter([(section.to_owned(), Value::Object(object.clone()))]);
            from_object::<SimEventAudioBank>(&whole)?.validate()
        };
        check_ranges(page, section, &bank[section], &check, problems);
    }
    let fire = json!(FireSoundSpec::default());
    check_ranges(
        page,
        "fire",
        &fire,
        &|o| from_object::<FireSoundSpec>(o)?.validate(),
        problems,
    );
    let cooling = json!(CoolingTickSpec::default());
    check_ranges(
        page,
        "cooling",
        &cooling,
        &|o| from_object::<CoolingTickSpec>(o)?.validate(),
        problems,
    );

    check_fields(page, "fire_emitter", &FireSoundEmitter::default(), problems);
    check_fields(page, "cooling_emitter", &CoolingTickEmitter::default(), problems);
    check_fields(
        page,
        "startleable_creature",
        &StartleableCreature::default(),
        problems,
    );
    check_fields(
        page,
        "startle_stimulator",
        &StartleStimulator::default(),
        problems,
    );
    check_fields(page, "air_wake_source", &AirWakeSource::default(), problems);

    let stats: Vec<String> = debug_fields(&SimEventAudioStats::default())
        .into_iter()
        .map(|f| f.0)
        .collect();
    rows_named(page, "stats", &stats, problems);
}

fn messages(page: &Tables, problems: &mut Vec<String>) {
    let entity = World::new().spawn_empty().id();
    let at = Vec3::new(1.0, 2.0, 3.0);
    let wake = AirWakeEvent {
        source_id: 1,
        position: at,
        speed_m_s: 60.0,
        gust_m_s: 8.0,
    };
    check_fields(page, "air_wake_event", &wake, problems);
    let stimulus = StartleStimulus {
        source_id: 1,
        position: at,
        velocity: at,
        loudness_db: 0.0,
        max_range_m: Some(5.0),
    };
    check_fields(page, "startle_stimulus", &stimulus, problems);
    let bend = LimbBendEvent {
        source_id: 1,
        bone: 2,
        position: at,
        bend_rad: 0.3,
        bend_rate_rad_s: 0.5,
        stress_ratio: 0.5,
        radius_m: 0.1,
    };
    check_fields(page, "limb_bend_event", &bend, problems);
    let startled = CreatureStartled {
        entity,
        step: 1,
        kind: "bird".into(),
        cause: StartleCause::Loud,
        position: at,
        stimulus_position: at,
        flee_direction: Vec3::X,
        cue: "bird_startle".into(),
        started: true,
    };
    check_fields(page, "creature_startled", &startled, problems);
    let record = SimEventRecord {
        kind: SimEventKind::AirWake,
        step: 1,
        source_id: 1,
        cue: "air_wake_whoosh".into(),
        position: Some([1.0, 2.0, 3.0]),
        volume_db: 0.0,
        pitch: 1.0,
        seed: 1,
        started: true,
        detail: String::new(),
    };
    check_fields(page, "sim_event_record", &record, problems);
    let boom = SonicBoomEvent {
        entity,
        emission_time_secs: 1.0,
        arrival_time_secs: 2.0,
        delay_secs: 1.0,
        shock_gap_secs: 0.05,
        emission_position: at,
        propagation_distance_m: 340.0,
        speed_mps: 500.0,
        mach_number: 1.5,
        mach_angle_rad: 0.7,
        overpressure_pa: 50.0,
        amplitude: 0.5,
        pan: 0.0,
        air_cutoff_hz: 8000.0,
    };
    check_fields(page, "sonic_boom_event", &boom, problems);
    let fracture = FoliageFractureEvent {
        entity: Some(entity),
        forest_instance: Some(1),
        instance_key: 1,
        bone: 0,
        is_trunk: true,
        position: [1.0, 2.0, 3.0],
        size_m: 0.4,
        mass_kg: 200.0,
        species: "conifer".into(),
        direction: [0.0, 1.0, 0.0],
        overload: 0.0,
        tick: 1,
        seed: 1,
    };
    check_fields(page, "foliage_fracture_event", &fracture, problems);
    let totals: Vec<String> = debug_fields(&FoliageBlowdownTotals::default())
        .into_iter()
        .map(|f| f.0)
        .collect();
    rows_named(page, "blowdown_totals", &totals, problems);
}

fn rotor(page: &Tables, problems: &mut Vec<String>) {
    check_fields(page, "rotor_audio_inputs", &RotorAudioInputs::default(), problems);
    check_fields(page, "rotor_drive_input", &RotorDriveInput::default(), problems);

    // A value at a bound and one beyond it give the same sound; a value inside gives another one.
    let settled = |inputs: &RotorAudioInputs| {
        let mut model = RotorAudioModel::new(RotorAudioConfig::boosted_drone()).expect("the preset is valid");
        model.settle(inputs);
        format!("{:?}", model.params())
    };
    let flying = RotorAudioInputs::uniform(4, 6000.0, 0.5, 0.5, 150.0);
    type Set = fn(&mut RotorAudioInputs, f32);
    let inputs: [(&str, &str, f32, Set); 4] = [
        ("rotor_drive_input", "rpm", 6000.0, |i, v| i.rotors[0].rpm = v),
        ("rotor_drive_input", "load", 0.5, |i, v| i.rotors[0].load = v),
        ("rotor_audio_inputs", "jet_boost", 0.5, |i, v| i.jet_boost = v),
        ("rotor_audio_inputs", "airspeed_mps", 150.0, |i, v| {
            i.airspeed_mps = v
        }),
    ];
    for (id, field, inside, set) in inputs {
        let with = |value: f32| {
            let mut inputs = flying;
            set(&mut inputs, value);
            settled(&inputs)
        };
        let range = page
            .get(id)
            .and_then(|rows| rows.iter().find(|row| cell(row, "Name") == field))
            .and_then(clamp_range);
        let Some((low, Some(high))) = range else {
            problems.push(format!("{id}.{field}: no range"));
            continue;
        };
        let clamps =
            with(low) == with(low - 1.0) && with(high) == with(high * 2.0) && with(f32::NAN) == with(0.0);
        if !clamps || with(inside) == with(low) {
            problems.push(format!(
                "{id}.{field}: the synthesizer does not clamp to {low}..={high}"
            ));
        }
        // The upper bound of the shaft speed is far above any limit of the layers, so it shows in
        // the parameters themselves.
        if matches!(field, "rpm" | "load" | "jet_boost") && with(high * 0.999) == with(high) {
            problems.push(format!("{id}.{field}: the synthesizer clamps below {high}"));
        }
    }

    let presets = page.get("rotor_presets").map(Vec::as_slice).unwrap_or_default();
    check_names(
        page,
        "rotor_presets",
        &["quadcopter", "hexacopter", "boosted_drone"],
        problems,
    );
    for row in presets {
        let name = cell(row, "Name");
        let Some(preset) = RotorAudioConfig::by_preset(name) else {
            problems.push(format!("rotor_presets: no preset `{name}`"));
            continue;
        };
        for (column, value) in [
            ("Rotors", preset.rotor_count as f32),
            ("Blades", f32::from(preset.blade.blades)),
            ("Reference speed (rpm)", preset.blade.ref_rpm),
            ("Motor poles", f32::from(preset.motor.pole_count)),
            ("Boost gain (dB)", preset.jet_boost.gain_db),
            ("Wake gain (dB)", preset.air_wake.gain_db),
            ("Wake reference (m/s)", preset.air_wake.ref_speed_mps),
            ("Wake limit (m/s)", preset.air_wake.max_speed_mps),
        ] {
            if cell(row, column).parse::<f32>() != Ok(value) {
                problems.push(format!("rotor_presets.{name}: {column} is {value} in the code"));
            }
        }
        if preset.name != name || preset.bus.is_some() {
            problems.push(format!(
                "rotor_presets.{name}: name {} on bus {:?}",
                preset.name, preset.bus
            ));
        }
    }
}

fn supersonic(page: &Tables, problems: &mut Vec<String>) {
    check_fields(page, "audio_supersonic", &AudioSupersonic::default(), problems);
    let states = all(MachConeState::Subsonic, |s| match s {
        MachConeState::Subsonic => Some(MachConeState::AheadOfCone),
        MachConeState::AheadOfCone => Some(MachConeState::OnCone),
        MachConeState::OnCone => Some(MachConeState::InsideCone),
        MachConeState::InsideCone => None,
    });
    check_names(
        page,
        "mach_cone_states",
        &states.iter().map(|s| s.name()).collect::<Vec<_>>(),
        problems,
    );
}

fn hover(page: &Tables, problems: &mut Vec<String>) {
    check_fields(page, "hover_drive_input", &HoverDriveInput::default(), problems);
    check_fields(page, "hover_drive", &HoverDrive::default(), problems);

    let settled = |input: HoverDriveInput| {
        let mut drive = HoverDrive::default();
        for _ in 0..64 {
            drive.step(input, 0.1, 0.1, 1.0);
        }
        debug_fields(&drive)
            .into_iter()
            .map(|(name, value)| (name, value.parse::<f32>().unwrap_or(f32::NAN)))
            .collect::<BTreeMap<_, _>>()
    };
    let far = HoverDriveInput {
        energy: 9.0,
        thrust: 9.0,
        load: 9.0,
        airspeed: 1.0e9,
    };
    let below = HoverDriveInput {
        energy: -9.0,
        thrust: -9.0,
        load: -9.0,
        airspeed: -9.0,
    };
    let nan = HoverDriveInput {
        energy: f32::NAN,
        thrust: f32::NAN,
        load: f32::NAN,
        airspeed: f32::NAN,
    };
    if settled(nan) != settled(HoverDriveInput::default()) {
        problems.push("hover_drive_input: a value that is not finite does not count as 0".into());
    }
    let (most, least) = (settled(far), settled(below));
    for id in ["hover_drive_input", "hover_drive"] {
        for row in page.get(id).map(Vec::as_slice).unwrap_or_default() {
            let name = cell(row, "Name");
            let (Some((low, high)), Some(&top), Some(&bottom)) =
                (clamp_range(row), most.get(name), least.get(name))
            else {
                problems.push(format!("{id}.{name}: no range"));
                continue;
            };
            let reached = high.map_or(top > 1.0e6, |high| (top - high).abs() < 1.0e-3);
            if !reached || (bottom - low).abs() > 1.0e-3 {
                problems.push(format!("{id}.{name}: the code gives {bottom} to {top}"));
            }
        }
    }
}

fn drone(page: &Tables, problems: &mut Vec<String>) {
    let lod = "_LOD";
    assert_eq!(
        regia_asset::parse_lod_name(&format!("hull{lod}2")),
        Some(("hull", 2))
    );
    check_names(
        page,
        "drone_rig_names",
        &[ROTOR_NODE_PREFIX, FOLDED_CLIP, DEPLOYED_CLIP, lod],
        problems,
    );

    let node = || "rotor_0".to_owned();
    let errors = [
        DroneRigError::MissingRotor {
            node: node(),
            expected: 4,
        },
        DroneRigError::ExtraRotor {
            node: node(),
            expected: 4,
        },
        DroneRigError::DuplicateRotor { node: node() },
        DroneRigError::BadRotorName { node: node() },
        DroneRigError::NodeTransform {
            node: node(),
            reason: "",
        },
        DroneRigError::NodeMesh {
            node: node(),
            reason: "",
        },
        DroneRigError::ArmClip {
            clip: FOLDED_CLIP.into(),
            reason: String::new(),
        },
        DroneRigError::WrongEntity {
            entity: World::new().spawn_empty().id(),
            expected: "",
        },
    ];
    // The match has every variant, so a new one stops the build here until the list has it.
    let index = |e: &DroneRigError| match e {
        DroneRigError::MissingRotor { .. } => 0,
        DroneRigError::ExtraRotor { .. } => 1,
        DroneRigError::DuplicateRotor { .. } => 2,
        DroneRigError::BadRotorName { .. } => 3,
        DroneRigError::NodeTransform { .. } => 4,
        DroneRigError::NodeMesh { .. } => 5,
        DroneRigError::ArmClip { .. } => 6,
        DroneRigError::WrongEntity { .. } => 7,
    };
    assert!(errors.iter().enumerate().all(|(i, e)| index(e) == i));
    check_names(
        page,
        "drone_rig_errors",
        &errors.iter().map(|e| e.code()).collect::<Vec<_>>(),
        problems,
    );

    for (id, config) in [
        ("drone_rotors_quad_x", MultirotorConfig::quad_x()),
        ("drone_rotors_hex_x", MultirotorConfig::hex_x()),
    ] {
        let names: Vec<String> = (0..config.rotors.len())
            .map(|i| format!("{ROTOR_NODE_PREFIX}{i}"))
            .collect();
        let rows = rows_named(page, id, &names, problems);
        for (name, rotor) in names.iter().zip(&config.rotors) {
            let Some(row) = rows.get(name) else { continue };
            for (column, value) in [
                ("X (m)", rotor.position.x),
                ("Y (m)", rotor.position.y),
                ("Z (m)", rotor.position.z),
            ] {
                if !cell(row, column)
                    .parse::<f32>()
                    .is_ok_and(|v| (v - value).abs() < 6.0e-4)
                {
                    problems.push(format!("{id}.{name}: {column} is {value} in the code"));
                }
            }
            let side = if rotor.position.x > 0.0 { "right" } else { "left" };
            let place = match rotor.position.z {
                z if z < -0.01 => format!("front {side}"),
                z if z > 0.01 => format!("rear {side}"),
                _ => side.to_owned(),
            };
            let sign = if rotor.spin.sign() > 0.0 { "+" } else { "-" };
            for (column, value) in [
                ("Place (forward is -Z)", place.as_str()),
                ("Spin", rotor.spin.name()),
                ("Sign about +Y", sign),
            ] {
                if cell(row, column) != value {
                    problems.push(format!("{id}.{name}: {column} is {value} in the code"));
                }
            }
        }
    }
}

fn limits(page: &Tables, problems: &mut Vec<String>) {
    let limits = [
        ("MAX_ROTORS", MAX_ROTORS as f32),
        ("SIM_EVENT_LOG_LEN", SIM_EVENT_LOG_LEN as f32),
        (
            "MAX_FRACTURE_AUDIO_PER_FRAME",
            MAX_FRACTURE_AUDIO_PER_FRAME as f32,
        ),
        (
            "DEFAULT_FOREST_DEBRIS_PER_FRAME",
            DEFAULT_FOREST_DEBRIS_PER_FRAME as f32,
        ),
        ("FOLIAGE_FRACTURE_LOG_LEN", FOLIAGE_FRACTURE_LOG_LEN as f32),
        ("MIN_SHOCK_GAP_SECS", MIN_SHOCK_GAP_SECS),
        ("MAX_SUPERSONIC_TRACKED_SPEED", MAX_SUPERSONIC_TRACKED_SPEED),
    ];
    let names: Vec<String> = limits.iter().map(|(name, _)| (*name).to_owned()).collect();
    let rows = rows_named(page, "limits", &names, problems);
    for (name, value) in limits {
        if let Some(row) = rows.get(name)
            && cell(row, "Value").parse::<f32>() != Ok(value)
        {
            problems.push(format!(
                "limits.{name}: {} on the page, {value} in the code",
                cell(row, "Value")
            ));
        }
    }
}

const CONTRACTS: &[&str] = &[
    "air_wake",
    "air_wake_event",
    "air_wake_source",
    "audio_supersonic",
    "bank",
    "blowdown_totals",
    "cooling",
    "cooling_emitter",
    "creature_startled",
    "drone_rig_errors",
    "drone_rig_names",
    "drone_rotors_hex_x",
    "drone_rotors_quad_x",
    "event_kinds",
    "fire",
    "fire_emitter",
    "foliage_fracture_event",
    "hover_drive",
    "hover_drive_input",
    "limb_bend_event",
    "limb_creak",
    "limits",
    "mach_cone_states",
    "rotor_audio_inputs",
    "rotor_drive_input",
    "rotor_presets",
    "shock_kinds",
    "shock_shake",
    "sim_event_record",
    "sonic_boom_event",
    "startle",
    "startle_causes",
    "startle_stimulator",
    "startle_stimulus",
    "startleable_creature",
    "stats",
];

/// Every difference between the page and the code.
fn problems_of(text: &str) -> Vec<String> {
    let mut problems = Vec::new();
    let page = parse_page(text, &mut problems);
    for id in page.keys().filter(|id| !CONTRACTS.contains(&id.as_str())) {
        problems.push(format!("{id}: the code has no such contract"));
    }
    sound_hooks(&page, &mut problems);
    messages(&page, &mut problems);
    rotor(&page, &mut problems);
    supersonic(&page, &mut problems);
    hover(&page, &mut problems);
    drone(&page, &mut problems);
    limits(&page, &mut problems);
    problems.sort();
    problems.dedup();
    problems
}

#[test]
fn film_contracts_page_and_code_agree() {
    let problems = problems_of(&page_text());
    assert!(
        problems.is_empty(),
        "{} differences:\n{}",
        problems.len(),
        problems.join("\n")
    );
}

/// One change of each sort in the page, each found and named.
#[test]
fn film_contracts_notice_a_changed_page() {
    let page = page_text();
    for (from, to, expected) in [
        (
            "| `air_wake_whoosh` |",
            "| `air_wake_swoosh` |",
            "air_wake.cue: default",
        ),
        (
            "| `overload` | number |",
            "| `overstress` | number |",
            "`overstress` is on the page and not in the code",
        ),
        (
            "| `overload` | number |",
            "| `overstress` | number |",
            "`overload` is in the code and not on the page",
        ),
        (
            "| `quadcopter` | 4 |",
            "| `quadrotor` | 4 |",
            "`quadcopter` is in the code",
        ),
        (
            "| `min_speed_m_s` | number | m/s | `0..=5000` |",
            "| `min_speed_m_s` | number | m/s | `0..=4000` |",
            "air_wake.min_speed_m_s: range",
        ),
        (
            "| `rpm` | number | rpm | `0..=100000` |",
            "| `rpm` | number | rpm | `0..=90000` |",
            "rotor_drive_input.rpm",
        ),
        (
            "| `pitch` | number | ratio | `0.5..=2` |",
            "| `pitch` | number | ratio | `0.5..=4` |",
            "hover_drive.pitch",
        ),
        (
            "| `size_m` | number | m |",
            "| `size_m` | number | cm |",
            "foliage_fracture_event.size_m: unit",
        ),
        ("| ccw | + |", "| ccw | - |", "Sign about +Y"),
        (
            "| `MAX_ROTORS` | 8 |",
            "| `MAX_ROTORS` | 6 |",
            "limits.MAX_ROTORS",
        ),
        (
            "<!-- contract: stats -->",
            "",
            "stats: the page has no such table",
        ),
    ] {
        assert!(page.contains(from), "the page no longer has {from}");
        let problems = problems_of(&page.replacen(from, to, 1));
        assert!(
            problems.iter().any(|p| p.contains(expected)),
            "{from} -> {to}: expected {expected}, got:\n{}",
            problems.join("\n")
        );
    }
}

#[test]
fn film_contracts_are_an_agent_guide_topic() {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    match call_local(
        app.world_mut(),
        "agent.guide",
        json!({"topic": "film_contracts"}),
        None,
    ) {
        LocalReply::Done(Ok(guide)) => {
            let text = guide.to_string();
            for name in [
                "film-contracts.md",
                "rotor_0",
                "air_wake_whoosh",
                "FoliageFractureEvent",
            ] {
                assert!(text.contains(name), "{name} is missing in {text}");
            }
        }
        reply => panic!("agent.guide: {reply:?}"),
    }
}
