// SPDX-License-Identifier: MPL-2.0
//! `book/agents/beach-contracts.md` against the code, in both directions: every name in the code is
//! on the page, every name on the page is in the code, and the units, ranges and defaults the page
//! states are what the code does.

use std::collections::BTreeSet;
use std::f32::consts::{FRAC_PI_2, PI, TAU};

use regia_agent::{LocalReply, call_local};
use regia_asset::physics_sidecar::{SIDECAR_DENSITY_GAP, SidecarDensityError, resolve_density};
use regia_audio::StealPolicy;
use regia_audio::surf::{BoreEvent, ShoreBreak, SurfEngine, SurfLevels};
use regia_audio::{UNDERWATER_SNAPSHOT, UnderwaterAudio};
use regia_ecs::prelude::World;
use regia_terrain::SwashConfig;
use regia_terrain::sand_wet::{DEFAULT_TAU_S, ShoreWetness, WetnessMask, step_wetness};
use regia_terrain::wave_wet::{WaveWetInput, WetStep, drying_rate, step_wave_wet};
use serde_json::{Value, json};

const PAGE: &str = include_str!("../../../book/agents/beach-contracts.md");

/// The field names of a struct. The pattern has no `..`, so a new field stops the build here until
/// it is listed, and the list is what the page is compared with.
macro_rules! fields {
    ($ty:ident { $($field:ident),* $(,)? }) => {{
        fn _exhaustive(value: &$ty) {
            let $ty { $($field: _),* } = value;
        }
        [$(stringify!($field)),*].map(String::from).into_iter().collect::<BTreeSet<String>>()
    }};
}

/// The text between a `## ` heading and the next one.
fn section(title: &str) -> &'static str {
    let start = PAGE
        .find(&format!("\n## {title}\n"))
        .unwrap_or_else(|| panic!("no section {title}"));
    let body = &PAGE[start + 4..];
    body.find("\n## ").map_or(body, |end| &body[..end])
}

/// The rows of the `nth` table in `text` whose header line is `header`, as trimmed cells.
fn table(text: &str, header: &str, nth: usize) -> Vec<Vec<String>> {
    let mut lines = text.lines();
    for _ in 0..=nth {
        lines
            .by_ref()
            .find(|line| *line == header)
            .unwrap_or_else(|| panic!("table {nth} with header {header}"));
    }
    let rows: Vec<Vec<String>> = lines
        .skip(1)
        .take_while(|line| line.starts_with('|'))
        .map(|line| {
            line.trim_matches('|')
                .split('|')
                .map(|cell| cell.trim().to_owned())
                .collect()
        })
        .collect();
    assert!(!rows.is_empty(), "{header}");
    rows
}

/// A cell's text without its code marks.
fn plain(cell: &str) -> String {
    cell.replace('`', "")
}

fn first_column(rows: &[Vec<String>]) -> BTreeSet<String> {
    let names: BTreeSet<String> = rows.iter().map(|row| plain(&row[0])).collect();
    assert_eq!(names.len(), rows.len(), "a name is listed twice: {rows:?}");
    names
}

/// The cell of the row named `name`.
fn cell(rows: &[Vec<String>], name: &str, column: usize) -> String {
    plain(
        &rows
            .iter()
            .find(|row| plain(&row[0]) == name)
            .unwrap_or_else(|| panic!("no row {name}"))[column],
    )
}

/// Levels after the followers have settled on the given events (about 2.1 s of audio).
fn settled(shores: &[ShoreBreak], bores: &[BoreEvent]) -> SurfLevels {
    let mut engine = SurfEngine::new(48_000.0, 1, 32, StealPolicy::Oldest);
    for shore in shores {
        engine.push_shore(*shore);
    }
    for bore in bores {
        engine.push_bore(*bore);
    }
    engine.publish();
    let (mut left, mut right) = ([0.0f32; 128], [0.0f32; 128]);
    for _ in 0..800 {
        engine.render_block(&mut left, &mut right);
    }
    engine.levels()
}

fn close(a: f32, b: f32, what: &str) {
    assert!(
        (a - b).abs() <= 1.0e-3 * a.abs().max(b.abs()).max(1.0),
        "{what}: {a} and {b}"
    );
}

/// The first number in `text`.
fn number(text: &str) -> f32 {
    text.split(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-'))
        .find_map(|part| part.trim_end_matches('.').parse().ok())
        .unwrap_or_else(|| panic!("no number in {text}"))
}

#[test]
fn surf_names_match_in_both_directions() {
    let inputs = section("Surf inputs");
    let header = "| Field | Unit | Range |";
    assert_eq!(
        first_column(&table(inputs, header, 0)),
        fields!(ShoreBreak {
            breaker_foam,
            shore_foam,
            distance_m,
            azimuth
        })
    );
    assert_eq!(
        first_column(&table(inputs, header, 1)),
        fields!(BoreEvent {
            breaking,
            swash,
            foam,
            distance_m,
            azimuth
        })
    );
    assert_eq!(
        first_column(&table(section("Surf levels"), "| Field | Range | Meaning |", 0)),
        fields!(SurfLevels {
            enabled,
            near,
            far,
            wind,
            breaking,
            foam,
            swash
        })
    );
}

#[test]
fn surf_units_and_ranges_are_what_the_engine_does() {
    let inputs = section("Surf inputs");
    let shore = table(inputs, "| Field | Unit | Range |", 0);
    let bore = table(inputs, "| Field | Unit | Range |", 1);
    for field in ["breaker_foam", "shore_foam"] {
        assert_eq!(cell(&shore, field, 1), "fraction");
        assert_eq!(cell(&shore, field, 2), "0 to 1");
    }
    for field in ["breaking", "swash", "foam"] {
        assert_eq!(cell(&bore, field, 1), "sensor units");
    }
    for rows in [&shore, &bore] {
        assert!(cell(rows, "distance_m", 1).starts_with("meters"));
        assert!(cell(rows, "azimuth", 1).starts_with("radians"));
    }

    // The page's "one unit of drive" per bore field gives the amplitude it states.
    let unit = |field: &str| {
        let text = cell(&bore, field, 2);
        let (_, value) = text.split_once(',').expect("0 and up, <unit>");
        number(value)
    };
    let one = BoreEvent {
        breaking: unit("breaking"),
        swash: unit("swash"),
        foam: unit("foam"),
        ..BoreEvent::default()
    };
    let levels = settled(&[], &[one]);
    let amplitude = (1.0f32 / 1.2).sqrt();
    assert!(section("Surf levels").contains(&format!("amplitude of {amplitude:.2}")));
    close(levels.breaking, amplitude, "breaking");
    close(levels.swash, amplitude, "swash");
    close(levels.foam, amplitude, "foam");
    assert!(levels.wind > 0.0, "the wind bed is on by default");

    // The ceiling of one sector.
    let huge = settled(
        &[],
        &[BoreEvent {
            foam: 1.0e9,
            ..BoreEvent::default()
        }],
    );
    close(huge.foam, 5.0f32.sqrt(), "ceiling");
    assert!(section("Surf levels").contains(&format!("never passes {:.2}", 5.0f32.sqrt())));

    // Shore fractions enter as: breaking = breaker_foam², foam = shore_foam, swash = 0.35 shore_foam.
    assert!(inputs.contains("`0.35 * shore_foam` as swash"));
    let from_shore = settled(
        &[ShoreBreak {
            breaker_foam: 0.6,
            shore_foam: 0.8,
            ..ShoreBreak::default()
        }],
        &[],
    );
    let same_bore = settled(
        &[],
        &[BoreEvent {
            breaking: 0.36,
            swash: 0.35 * 0.8,
            foam: 0.8,
            ..BoreEvent::default()
        }],
    );
    close(from_shore.breaking, same_bore.breaking, "breaking");
    close(from_shore.swash, same_bore.swash, "swash");
    close(from_shore.foam, same_bore.foam, "foam");

    // The push calls do not clamp a fraction above 1; bad values count as 0.
    let over = |shore_foam: f32| {
        settled(
            &[ShoreBreak {
                shore_foam,
                ..ShoreBreak::default()
            }],
            &[],
        )
        .foam
    };
    assert!(over(2.0) > over(1.0) * 1.2);
    assert_eq!(over(f32::NAN), 0.0);
    assert_eq!(over(-1.0), 0.0);
}

#[test]
fn surf_sectors_distance_and_queue_are_as_written() {
    let text = section("Surf inputs");
    assert!(text.contains("eight sectors of π/4 radians. Sector 0 is centered on azimuth 0"));
    let foam_at = |azimuth: f32| BoreEvent {
        foam: 6.5,
        azimuth,
        ..BoreEvent::default()
    };
    let single = settled(&[], &[foam_at(0.0)]).foam;
    let pair = |azimuth: f32| settled(&[], &[foam_at(0.0), foam_at(azimuth)]).foam;
    let edge = PI / 8.0;
    // Sector 0 covers -π/8 to π/8, and events in one sector do not add up.
    for inside in [edge - 0.01, -edge + 0.01, TAU] {
        close(pair(inside), single, "same sector");
    }
    for outside in [edge + 0.01, -edge - 0.01, FRAC_PI_2] {
        close(pair(outside), 2.0 * single, "next sector");
    }
    let ring: Vec<BoreEvent> = (0..8).map(|i| foam_at(i as f32 * TAU / 8.0)).collect();
    close(settled(&[], &ring).foam, 8.0 * single, "eight sectors");

    // Nearness: 1 at the ear, 0.25 at 7 m, far is the rest, and 0 without events.
    let at = |distance_m: f32| {
        settled(
            &[],
            &[BoreEvent {
                breaking: 3.6,
                distance_m,
                ..foam_at(0.0)
            }],
        )
    };
    let (ear, seven) = (at(0.0), at(7.0));
    close(ear.near, 1.0, "near at the ear");
    close(seven.near, 0.25, "near at 7 m");
    close(seven.far, 0.75, "far at 7 m");
    let silent = settled(&[], &[]);
    assert_eq!((silent.near, silent.far), (0.0, 1.0));
    assert!(
        seven.breaking < 0.7 * ear.breaking,
        "breaking falls with distance"
    );
    close(seven.foam, ear.foam, "foam does not");

    // Before any block the levels are the documented defaults.
    let fresh = SurfEngine::new(48_000.0, 1, 32, StealPolicy::Oldest).levels();
    assert_eq!(fresh, SurfLevels::default());
    assert_eq!((fresh.enabled, fresh.far, fresh.near), (true, 1.0, 0.0));

    // The ninth event drops the oldest: the loud one in front is gone, eight quiet ones remain.
    assert!(text.contains("At most 8 events of each kind"));
    let quiet = BoreEvent {
        foam: 0.0,
        ..foam_at(PI)
    };
    let mut events = vec![foam_at(0.0)];
    events.extend([quiet; 7]);
    close(settled(&[], &events).foam, single, "eight events");
    events.push(quiet);
    assert_eq!(settled(&[], &events).foam, 0.0, "nine events");
}

#[test]
fn publish_keeps_the_queue_and_clear_inputs_empties_it() {
    let mut engine = SurfEngine::new(48_000.0, 1, 32, StealPolicy::Oldest);
    let (mut left, mut right) = ([0.0f32; 128], [0.0f32; 128]);
    engine.push_bore(BoreEvent::default());
    engine.publish();
    engine.publish();
    engine.render_block(&mut left, &mut right);
    close(engine.levels().near, 1.0, "still queued after a second publish");
    engine.clear_inputs();
    engine.publish();
    engine.render_block(&mut left, &mut right);
    assert_eq!(engine.levels().near, 0.0);
}

#[test]
fn a_quarter_turn_is_heard_on_the_right() {
    let mut engine = SurfEngine::new(48_000.0, 1, 32, StealPolicy::Oldest);
    engine.set_wind_gain(0.0);
    engine.set_bed_gain(0.0);
    engine.push_bore(BoreEvent {
        breaking: 3.6,
        swash: 3.6,
        foam: 6.5,
        distance_m: 1.0,
        azimuth: FRAC_PI_2,
    });
    engine.publish();
    let (mut left, mut right) = ([0.0f32; 128], [0.0f32; 128]);
    let (mut l, mut r) = (0.0f64, 0.0f64);
    for _ in 0..800 {
        engine.render_block(&mut left, &mut right);
        l += left.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>();
        r += right.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>();
    }
    assert!(r > 2.0 * l, "left {l}, right {r}");
}

#[test]
fn underwater_names_and_defaults_match_in_both_directions() {
    let text = section("Underwater mix");
    assert!(text.contains(&format!("named `{UNDERWATER_SNAPSHOT}`")));
    let rows = table(text, "| Field | Default |", 0);
    let mix = serde_json::to_value(UnderwaterAudio::default()).expect("serialize");
    let map = mix.as_object().expect("object");
    assert_eq!(first_column(&rows), map.keys().cloned().collect::<BTreeSet<_>>());
    for (name, value) in map {
        let page = cell(&rows, name, 1);
        match value {
            Value::Number(n) => assert_eq!(
                page.parse::<f64>().expect(name),
                n.as_f64().expect("number"),
                "{name}"
            ),
            Value::Array(items) => {
                let items: Vec<&str> = items.iter().filter_map(Value::as_str).collect();
                assert_eq!(page, items.join(", "), "{name}");
            }
            Value::String(s) => assert_eq!(&page, s, "{name}"),
            other => assert_eq!(page, other.to_string(), "{name}"),
        }
    }
}

#[test]
fn density_codes_and_rule_match_in_both_directions() {
    let text = section("Density to buoyancy");
    // Every code the module can return is a string literal of the form `=> "physics_sidecar_..."`.
    let source = include_str!("../../regia_asset/src/physics_sidecar.rs");
    let codes: BTreeSet<String> = source
        .split("=> \"")
        .skip(1)
        .filter_map(|rest| rest.split('"').next())
        .filter(|code| code.starts_with("physics_sidecar_"))
        .map(String::from)
        .collect();
    assert!(codes.len() >= 4, "{codes:?}");
    assert_eq!(first_column(&table(text, "| Code | When |", 0)), codes);

    // The rule table, row by row, on a body of 0.5 m³.
    let rows = table(text, "| `mass` | `density` | Result |", 0);
    assert_eq!(rows.len(), 4, "all four combinations");
    for row in &rows {
        let given = |cell: &str, value: f64| match cell {
            "given" => Some(value),
            "absent" => None,
            other => panic!("{other}"),
        };
        let result = resolve_density(given(&row[1], 400.0), given(&row[0], 450.0), 0.5);
        match plain(&row[2]).split(';').next().expect("result") {
            "mass / volume" => assert_eq!(result.expect("density").kg_m3, 900.0),
            "density" => assert_eq!(result.expect("density").kg_m3, 400.0),
            "refused" => assert_eq!(result, Err(SidecarDensityError::Missing)),
            other => panic!("{other}"),
        }
    }
    assert!(text.contains(&format!("a gap above {} %", SIDECAR_DENSITY_GAP * 100.0)));
    let gap = |mass: f64| {
        resolve_density(Some(400.0), Some(mass), 0.5)
            .expect("density")
            .disagrees
    };
    assert!(!gap(200.0 / 0.951) && gap(200.0 / 0.949));
    for bad in [0.0, -400.0, f64::NAN, f64::INFINITY] {
        let code = |result: Result<_, SidecarDensityError>| result.map(|_| ()).expect_err("refused").code();
        let expected = "physics_sidecar_density_not_positive";
        assert_eq!(
            code(resolve_density(Some(bad), Some(200.0), 0.5)),
            expected,
            "{bad}"
        );
        assert_eq!(
            code(resolve_density(Some(400.0), Some(bad), 0.5)),
            expected,
            "{bad}"
        );
    }
}

#[test]
fn wet_sand_dries_by_the_three_documented_laws() {
    let rows = table(
        section("Wet sand"),
        "| Written by | Law after the water leaves | Default |",
        0,
    );
    assert_eq!(rows.len(), 3);
    assert_eq!(DEFAULT_TAU_S, number(&rows[0][2].replace("tau_s", "")));
    assert_eq!(SwashConfig::default().wet_dry_seconds, number(&rows[2][2]));
    let law = plain(&rows[1][1]);
    assert!(
        law.contains(&format!("{} per second on flat", drying_rate(1.0))),
        "{law}"
    );
    assert!(law.contains(&format!("up to {}", drying_rate(0.0))), "{law}");

    // A texel last wet at time 0, with the sea far below the beach.
    let wet = |tau_s: f32| {
        let mut mask = WetnessMask::beach();
        mask.last_wet_s.fill(0.0);
        mask.wetness.fill(1.0);
        mask.tau_s = tau_s;
        mask
    };
    let shore = ShoreWetness {
        water_y: -100.0,
        ..ShoreWetness::default()
    };
    let mut mask = wet(DEFAULT_TAU_S);
    step_wetness(&mut mask, DEFAULT_TAU_S, &shore, None).expect("step");
    close(mask.wetness[0], (-1.0f32).exp(), "one time constant");

    // The moving-water step does not read `tau_s`.
    let input = WaveWetInput {
        time_s: 1.0,
        step: WetStep {
            dt_s: 1.0,
            ..WetStep::default()
        },
        depth_m: None,
        normal_y: None,
        occlusion: None,
    };
    let (mut short, mut long) = (wet(1.0), wet(1000.0));
    step_wave_wet(&mut short, &input).expect("step");
    step_wave_wet(&mut long, &input).expect("step");
    assert_eq!(short.wetness, long.wetness);
    close(
        short.wetness[0],
        1.0 - drying_rate(1.0),
        "one second on flat ground",
    );
}

/// Beach mode shades from the film in the cover map and replaces the ground color. Outside it the
/// ground color is multiplied, which darkens a texture that was painted wet a second time.
#[test]
fn the_terrain_shader_reads_the_documented_wetness() {
    let (_, shader) = regia_terrain::gpu::shader_sources()
        .into_iter()
        .find(|(name, _)| *name == "terrain.wgsl")
        .expect("terrain.wgsl");
    let flat: String = shader.split_whitespace().collect::<Vec<_>>().join(" ");
    for line in [
        "let beach_memory = textureSampleLevel(cover_maps, material_samp, beach_uv, 0, 0.0).b;",
        "wetness = select(wetness, beach_wet, beach_on);",
        "colour = beach_albedo(beach_on,",
        "if (!beach_replaced) { colour *= 1.0 - 0.35 * wetness;",
    ] {
        assert!(flat.contains(line), "terrain.wgsl changed: {line}");
    }
    assert!(section("Wet sand").contains("Multiplied by `1 - 0.35 * wetness`"));

    // The film the host uploads is the blue channel.
    let mut mask = WetnessMask::beach();
    mask.wetness.fill(1.0);
    let (_, _, rgba) = regia_terrain::wave_wet::cover_image(&mask).expect("image");
    assert_eq!(rgba[..4], [0, 0, 255, 255]);
}

#[test]
fn the_guide_topic_names_the_page() {
    let mut world = World::new();
    let reply = call_local(
        &mut world,
        "agent.guide",
        json!({ "topic": "beach_contracts" }),
        Some("beach-contracts-test"),
    );
    let LocalReply::Done(result) = reply else {
        panic!("agent.guide answers at once");
    };
    let topic = result.expect("topic");
    let text = topic["text"].as_str().expect("text");
    assert!(text.contains("beach-contracts.md"));
    assert!(text.contains(UNDERWATER_SNAPSHOT));
}
