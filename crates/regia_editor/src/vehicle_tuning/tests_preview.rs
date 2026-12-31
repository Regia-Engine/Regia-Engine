// SPDX-License-Identifier: MPL-2.0
//! Authored hover limits and flight on ground that is not flat.
//!
//! The feel slope window and the proving-ground ride are replayed with `step_with` here, not
//! through the feel rig, so a preview that still steps the default limits or a flat floor fails
//! the comparison. Counted ticks, no clock.

use std::path::Path;

use regia::physics::vehicle_proving::{
    BUMP_COUNT, BUMP_HEIGHT, BUMP_LENGTH, BUMP_PITCH, ProvingTrack, RAMP_LENGTH, RAMP_RISE, SLOPE_LENGTH,
    SLOPE_PLATEAU, SLOPE_RISE, TRACK_HALF_WIDTH, TRACK_START_Z,
};
use regia_detsim::ballistic::LowG;
use regia_detsim::float::det_max;
use regia_detsim::handling::{self, Report};
use regia_detsim::hover::{
    ClimbTuning, FlightMode, HoverLimits, HoverParams, HoverState, WorldPhysics, apply_hull_hop_with,
    hop_launch_speed_for, step_with,
};
use regia_detsim::math;
use regia_detsim::tick::tick_dt;
use serde_json::{Value, json};

use super::*;

const HULL_PATH: &str = "assets/preview.hoverhull.ron";
const BIKE_PATH: &str = "assets/preview.bike.ron";
/// Long enough to be on the proving slope (it starts 20 m down the lane and rises for 60 m) and
/// short of the plateau at its top.
const SLOPE_RIDE_STEPS: u32 = 180;

fn project(tag: &str) -> std::path::PathBuf {
    let dir = regia_test_utils::unique_temp_dir(tag);
    std::fs::create_dir_all(dir.join("assets")).expect("assets dir");
    dir
}

fn world_with_project(dir: &Path) -> World {
    let mut world = World::new();
    world.insert_resource(crate::agent_ext::EditorProject {
        root: Some(dir.to_path_buf()),
    });
    world
}

fn reason(e: &RpcError) -> Option<String> {
    e.data
        .as_ref()
        .and_then(|d| d["reason"].as_str())
        .map(str::to_string)
}

fn call(world: &mut World, name: &str, params: Value) -> Result<Value, RpcError> {
    let list = methods();
    let handler = list
        .iter()
        .find(|(m, _)| m.name == name)
        .map(|(_, h)| *h)
        .unwrap_or_else(|| panic!("{name} is not registered"));
    handler(world, &params)
}

fn set(world: &mut World, field: &str, value: Value) -> Value {
    call(
        world,
        "editor.vehicle_tuning_set",
        json!({ "asset": "hoverhull", "field": field, "value": value }),
    )
    .unwrap_or_else(|e| panic!("set {field}: {e:?}"))
}

fn open_hull(dir: &Path, world: &mut World) {
    call(
        world,
        "editor.vehicle_tuning_open",
        json!({ "path": HULL_PATH, "create": true }),
    )
    .unwrap_or_else(|e| panic!("create hull in {}: {e:?}", dir.display()));
}

fn row<'a>(run: &'a Value, metric: &str) -> &'a Value {
    run["rows"]
        .as_array()
        .and_then(|rows| rows.iter().find(|r| r["metric"] == metric))
        .unwrap_or_else(|| panic!("no row {metric} in {run}"))
}

fn feel_bits(run: &Value, metric: &str, side: &str) -> u64 {
    row(run, &format!("feel.{metric}"))[side]
        .as_f64()
        .unwrap_or_else(|| panic!("feel.{metric} {side}"))
        .to_bits()
}

/// The number a feel row stores: `format_report` prints the `f32`, then the panel parses it back.
fn shown(value: f32) -> f32 {
    value
        .to_string()
        .parse()
        .unwrap_or_else(|_| panic!("feel number {value}"))
}

fn assert_feel_side_matches_report(run: &Value, side: &str, report: &Report) {
    let text = handling::format_report(report);
    for pair in text.split_whitespace() {
        let (name, raw) = pair.split_once('=').unwrap_or_else(|| panic!("bad pair {pair}"));
        let parsed: f32 = raw.parse().unwrap_or_else(|_| panic!("parse {pair}"));
        assert_eq!(
            feel_bits(run, name, side),
            f64::from(parsed).to_bits(),
            "feel.{name} {side}"
        );
    }
}

/// The feel rig's world: the caller's gravity and no air, the same world `step_world` builds
/// (vacuum flag clear, so drag reads the density, which is 0).
fn feel_world(gravity: f32) -> WorldPhysics {
    WorldPhysics {
        gravity_m_s2: gravity,
        air_density_kg_m3: 0.0,
        vacuum: false,
        low_g: LowG::Governor,
    }
}

/// Radial grade of [`handling::SLOPE_DEG`], the feel rig's slope window.
fn slope_ground(x: f32, z: f32) -> f32 {
    let slope = handling::SLOPE_DEG.to_radians();
    let grade = math::sin(slope) / math::cos(slope);
    let distance = math::sqrt(x * x + z * z);
    det_max(distance, 0.0) * grade
}

/// Share of cruise kept after 3 s of full throttle on [`slope_ground`], from a cruise start.
/// Position is sampled, then stepped, then integrated, as [`handling::fly`] does.
fn slope_speed_keep(params: &HoverParams, limits: &HoverLimits, climb: &ClimbTuning) -> f32 {
    let gravity = WorldPhysics::EARTH.gravity_m_s2;
    let params = handling::world_params(params, gravity);
    let cruise = params.max_forward_speed;
    let mut state = handling::hover_state_at(&params, cruise);
    let steps = (3.0 / handling::DT).round() as usize;
    let mut pos = [0.0_f32, 0.0];
    let world = feel_world(gravity);
    let input = [1.0, 0.0, 0.0];
    let mut speed = 0.0_f32;
    for _ in 0..steps {
        let terrain = slope_ground(pos[0], pos[1]);
        step_with(
            &params,
            limits,
            climb,
            &world,
            &mut state,
            &input,
            terrain,
            handling::DT,
        );
        pos[0] += state.velocity[0] * handling::DT;
        pos[1] += state.velocity[2] * handling::DT;
        speed = math::sqrt(state.velocity[0] * state.velocity[0] + state.velocity[2] * state.velocity[2]);
    }
    speed / cruise
}

/// Hop height above the launch altitude, the feel rig's hop window with these limits and flight.
fn hop_apex(params: &HoverParams, limits: &HoverLimits, climb: &ClimbTuning) -> f32 {
    let gravity = WorldPhysics::EARTH.gravity_m_s2;
    let params = handling::world_params(params, gravity);
    let world = feel_world(gravity);
    let mut state = handling::hover_state_at(&params, 0.0);
    let launch = hop_launch_speed_for(limits, &world, handling::DT);
    apply_hull_hop_with(limits, &mut state, launch);
    let start = state.altitude;
    let input = [0.0, 0.0, 0.0];
    let mut apex = 0.0_f32;
    for _ in 0..20_000 {
        step_with(
            &params,
            limits,
            climb,
            &world,
            &mut state,
            &input,
            0.0,
            handling::DT,
        );
        apex = det_max(apex, state.altitude - start);
        if !state.airborne {
            break;
        }
    }
    apex
}

fn tight_limits() -> HoverLimits {
    HoverLimits {
        slope_sin_max: 0.0,
        ..HoverLimits::DEFAULT
    }
    .sanitized()
}

/// Height of the proving-ground feature at lane `(x, z)`. The lane runs toward −Z from
/// [`TRACK_START_Z`]; outside the feature's width the floor is the plane.
fn proving_floor(track: ProvingTrack, x: f32, z: f32) -> f32 {
    if x.abs() > TRACK_HALF_WIDTH {
        return 0.0;
    }
    match track {
        ProvingTrack::Flat => 0.0,
        ProvingTrack::Ramp => wedge(z, RAMP_LENGTH, RAMP_RISE),
        ProvingTrack::Slope => {
            let top = TRACK_START_Z - SLOPE_LENGTH;
            let end = top - SLOPE_PLATEAU;
            if z <= top && z >= end {
                SLOPE_RISE
            } else {
                wedge(z, SLOPE_LENGTH, SLOPE_RISE)
            }
        }
        ProvingTrack::BumpStrip => bump_height(x, z),
    }
}

/// Wedge from height 0 at [`TRACK_START_Z`] to `rise` at `TRACK_START_Z - length`.
fn wedge(z: f32, length: f32, rise: f32) -> f32 {
    let z0 = TRACK_START_Z;
    let z1 = z0 - length;
    if z <= z0 && z >= z1 {
        rise * (z0 - z) / length
    } else {
        0.0
    }
}

/// Tent height of the bump whose pitch interval contains `z`, on its half of the lane.
fn bump_height(x: f32, z: f32) -> f32 {
    let along = TRACK_START_Z - z;
    if along < 0.0 {
        return 0.0;
    }
    let index = (along / BUMP_PITCH) as u32;
    if index >= BUMP_COUNT {
        return 0.0;
    }
    let front = TRACK_START_Z - index as f32 * BUMP_PITCH;
    let local = front - z;
    if !(0.0..=BUMP_LENGTH).contains(&local) {
        return 0.0;
    }
    let (x0, x1) = if index.is_multiple_of(2) {
        (-TRACK_HALF_WIDTH, 0.0)
    } else {
        (0.0, TRACK_HALF_WIDTH)
    };
    if x < x0 || x > x1 {
        return 0.0;
    }
    let half = BUMP_LENGTH * 0.5;
    let tent = if local <= half {
        local / half
    } else {
        (BUMP_LENGTH - local) / half
    };
    BUMP_HEIGHT * tent
}

fn spawned(params: &HoverParams) -> HoverState {
    HoverState {
        altitude: params.ride_height,
        prev_terrain: Some(0.0),
        ..HoverState::default()
    }
}

/// One proving-ground replay: the state after `steps`, and the lane cursor those steps left.
struct RideReplay {
    state: HoverState,
    /// Meters down the proving lane (decreasing as the hull drives forward).
    lane_z: f32,
}

/// The ride the panel takes: sanitized hull, these limits and this climb, Earth, height from
/// [`proving_floor`] at x = 0. The lane cursor decreases by the forward speed, because the hull
/// faces +Z and the proving lane runs toward −Z.
fn replay_ride(
    params: &HoverParams,
    limits: &HoverLimits,
    climb: &ClimbTuning,
    track: ProvingTrack,
    steps: u32,
    throttle: f32,
) -> RideReplay {
    let params = params.sanitized();
    let limits = limits.sanitized();
    let mut replay = RideReplay {
        state: spawned(&params),
        lane_z: 0.0,
    };
    extend_ride(&mut replay, &params, &limits, climb, track, steps, throttle);
    replay
}

/// Steps `replay` onward on `track` without respawning.
fn extend_ride(
    replay: &mut RideReplay,
    params: &HoverParams,
    limits: &HoverLimits,
    climb: &ClimbTuning,
    track: ProvingTrack,
    steps: u32,
    throttle: f32,
) {
    let dt = tick_dt();
    let input = [throttle, 0.0, 0.0];
    for _ in 0..steps {
        let terrain = proving_floor(track, 0.0, replay.lane_z);
        step_with(
            params,
            limits,
            climb,
            &WorldPhysics::EARTH,
            &mut replay.state,
            &input,
            terrain,
            dt,
        );
        replay.lane_z -= handling::fwd_of(&replay.state) * dt;
    }
}

fn assert_velocity_and_altitude(got: &Value, state: &HoverState) {
    let velocity = &got["state"]["velocity"];
    for axis in 0..3 {
        assert_eq!(
            velocity[axis].as_f64().expect("velocity").to_bits(),
            f64::from(state.velocity[axis]).to_bits(),
            "velocity[{axis}]"
        );
    }
    assert_eq!(
        got["state"]["altitude"].as_f64().expect("altitude").to_bits(),
        f64::from(state.altitude).to_bits(),
        "altitude"
    );
}

fn ride_call(world: &mut World, steps: u32, throttle: f32, respawn: bool, track: Option<&str>) -> Value {
    let mut params = json!({
        "asset": "hoverhull",
        "steps": steps,
        "throttle": throttle,
        "respawn": respawn,
    });
    if let Some(track) = track {
        params["track"] = json!(track);
    }
    call(world, "editor.vehicle_tuning_ride", params).unwrap_or_else(|e| panic!("ride: {e:?}"))
}

/// KIF-0184: the feel script's slope window follows the hull's limits and flight, and the pinned
/// default-limits hull stays on the rig's default report.
#[test]
fn kib_vehicle_preview_settings_feel_slope_matches_runtime() {
    let dir = project("vt-preview-feel");
    let mut world = world_with_project(&dir);
    open_hull(&dir, &mut world);
    set(&mut world, "limits.slope_sin_max", json!(0.0));
    set(&mut world, "flight", json!("clamped"));

    let answer = call(
        &mut world,
        "editor.vehicle_tuning_run",
        json!({ "asset": "hoverhull", "script": "feel" }),
    )
    .expect("feel");
    let run = &answer["runs"][0];
    assert_eq!(run["script"], "feel");

    let params = HoverParams::DEFAULT_HULL.sanitized();
    let defaults = handling::measure(&params, WorldPhysics::EARTH.gravity_m_s2);
    assert_feel_side_matches_report(run, "a", &defaults);

    let limits = tight_limits();
    let climb = FlightMode::Clamped.climb();
    let authored = slope_speed_keep(&params, &limits, climb);
    assert_ne!(
        shown(authored).to_bits(),
        shown(defaults.slope_speed_keep).to_bits(),
        "the slope oracle must leave the default-limits window"
    );
    assert_ne!(
        feel_bits(run, "slope_speed_keep", "a"),
        feel_bits(run, "slope_speed_keep", "b"),
        "authored slope_sin_max and flight must change the feel slope window"
    );
    assert_eq!(
        feel_bits(run, "slope_speed_keep", "b"),
        f64::from(shown(authored)).to_bits(),
        "feel slope_speed_keep must match the step_with slope window"
    );

    let hopped = hop_apex(&params, &limits, climb);
    let hopped_air = hop_apex(&params, &limits, FlightMode::AirTime.climb());
    assert_eq!(
        feel_bits(run, "hop_apex_m", "b"),
        f64::from(shown(hopped)).to_bits(),
        "feel hop_apex_m must match the hull's limits and flight"
    );
    if shown(hopped).to_bits() != shown(hopped_air).to_bits() {
        assert_ne!(
            feel_bits(run, "hop_apex_m", "a"),
            feel_bits(run, "hop_apex_m", "b"),
            "a clamped flight must change the feel hop"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// KI-ED-082: a hover ride on a named proving track follows that floor and the hull's limits, a
/// bad track name changes nothing, and a bike ride stays on the plane.
#[test]
fn kib_vehicle_preview_settings_ride_slope_matches_runtime() {
    let dir = project("vt-preview-ride");
    let mut world = world_with_project(&dir);
    open_hull(&dir, &mut world);
    set(&mut world, "limits.slope_sin_max", json!(0.0));

    let params = HoverParams::DEFAULT_HULL;
    let limits = tight_limits();
    let air = FlightMode::AirTime.climb();
    let flat = ride_call(&mut world, 45, 1.0, true, None);
    let flat_oracle = replay_ride(&params, &limits, air, ProvingTrack::Flat, 45, 1.0);
    assert_velocity_and_altitude(&flat, &flat_oracle.state);

    let mut on_slope = replay_ride(&params, &limits, air, ProvingTrack::Slope, SLOPE_RIDE_STEPS, 1.0);
    let loose = replay_ride(
        &params,
        &HoverLimits::DEFAULT,
        air,
        ProvingTrack::Slope,
        SLOPE_RIDE_STEPS,
        1.0,
    );
    assert_ne!(
        on_slope.state.velocity[2].to_bits(),
        loose.state.velocity[2].to_bits(),
        "slope_sin_max must change a ride that is actually on the slope"
    );

    let slope = ride_call(&mut world, SLOPE_RIDE_STEPS, 1.0, true, Some("slope"));
    assert_velocity_and_altitude(&slope, &on_slope.state);
    assert_eq!(slope["track"], "slope");
    assert_eq!(slope["spawned"], true);
    let panel = call(&mut world, "editor.vehicle_tuning_state", Value::Null).expect("state");
    assert_eq!(
        panel["track"], "flat",
        "a hover ride does not change the car's proving track"
    );

    let kept_steps = slope["total_steps"].clone();
    let kept_velocity = slope["state"]["velocity"].clone();
    let refused = call(
        &mut world,
        "editor.vehicle_tuning_ride",
        json!({
            "asset": "hoverhull",
            "steps": 30,
            "throttle": 1.0,
            "track": "cliff",
        }),
    )
    .expect_err("unknown track");
    assert_eq!(reason(&refused).as_deref(), Some("vehicle_tuning_bad_track"));
    let after = call(&mut world, "editor.vehicle_tuning_state", Value::Null).expect("state");
    let kept = &after["rides"]["hoverhull"];
    assert_eq!(kept["total_steps"], kept_steps);
    assert_eq!(kept["state"]["velocity"], kept_velocity);

    let continued = ride_call(&mut world, 30, 1.0, false, None);
    extend_ride(
        &mut on_slope,
        &params.sanitized(),
        &limits,
        air,
        ProvingTrack::Slope,
        30,
        1.0,
    );
    assert_velocity_and_altitude(&continued, &on_slope.state);
    assert_eq!(
        continued["track"], "slope",
        "an omitted track keeps the ride's track"
    );
    assert_eq!(continued["spawned"], false);

    let restarted = ride_call(&mut world, SLOPE_RIDE_STEPS, 1.0, true, None);
    let restarted_oracle = replay_ride(&params, &limits, air, ProvingTrack::Slope, SLOPE_RIDE_STEPS, 1.0);
    assert_velocity_and_altitude(&restarted, &restarted_oracle.state);
    assert_eq!(restarted["spawned"], true);
    assert_eq!(restarted["track"], "slope");

    // A separate hull flies the clamped rules over the same slope.
    let mut clamped_world = world_with_project(&dir);
    open_hull(&dir, &mut clamped_world);
    set(&mut clamped_world, "flight", json!("clamped"));
    let clamped = ride_call(&mut clamped_world, SLOPE_RIDE_STEPS, 1.0, true, Some("slope"));
    let clamped_oracle = replay_ride(
        &params,
        &HoverLimits::DEFAULT,
        FlightMode::Clamped.climb(),
        ProvingTrack::Slope,
        SLOPE_RIDE_STEPS,
        1.0,
    );
    let air_oracle = replay_ride(
        &params,
        &HoverLimits::DEFAULT,
        air,
        ProvingTrack::Slope,
        SLOPE_RIDE_STEPS,
        1.0,
    );
    assert_velocity_and_altitude(&clamped, &clamped_oracle.state);
    if air_oracle.state.altitude.to_bits() != clamped_oracle.state.altitude.to_bits()
        || air_oracle.state.velocity[2].to_bits() != clamped_oracle.state.velocity[2].to_bits()
    {
        assert_ne!(
            clamped["state"]["altitude"].as_f64().expect("altitude").to_bits(),
            f64::from(air_oracle.state.altitude).to_bits(),
            "clamped flight must not match the air-time slope ride"
        );
    }

    // The bump strip is a second non-flat floor. x = 0 is the ridge between the two halves.
    let bump = ride_call(&mut world, 90, 1.0, true, Some("bump_strip"));
    let bump_oracle = replay_ride(&params, &limits, air, ProvingTrack::BumpStrip, 90, 1.0);
    assert_velocity_and_altitude(&bump, &bump_oracle.state);
    assert_eq!(bump["track"], "bump_strip");

    // A bike has no floor sample. A slope name does not move it off the plane, and a bad name
    // still refuses before any step.
    call(
        &mut world,
        "editor.vehicle_tuning_open",
        json!({ "path": BIKE_PATH, "create": true }),
    )
    .expect("create bike");
    let bike_plane = call(
        &mut world,
        "editor.vehicle_tuning_ride",
        json!({ "asset": "bike", "steps": 40, "steer": 0.15, "speed": 9.0 }),
    )
    .expect("bike plane");
    let mut bike_world = world_with_project(&dir);
    call(
        &mut bike_world,
        "editor.vehicle_tuning_open",
        json!({ "path": BIKE_PATH, "create": true }),
    )
    .expect("create bike");
    let bike_named = call(
        &mut bike_world,
        "editor.vehicle_tuning_ride",
        json!({
            "asset": "bike",
            "steps": 40,
            "steer": 0.15,
            "speed": 9.0,
            "track": "slope",
        }),
    )
    .expect("bike named track");
    assert_eq!(bike_named["state"], bike_plane["state"]);
    assert_eq!(bike_named["digest"], bike_plane["digest"]);
    let bike_refused = call(
        &mut bike_world,
        "editor.vehicle_tuning_ride",
        json!({ "asset": "bike", "steps": 5, "track": "cliff" }),
    )
    .expect_err("bike bad track");
    assert_eq!(reason(&bike_refused).as_deref(), Some("vehicle_tuning_bad_track"));
    let bike_after = call(&mut bike_world, "editor.vehicle_tuning_state", Value::Null).expect("state");
    assert_eq!(bike_after["rides"]["bike"]["total_steps"], 40);

    let _ = std::fs::remove_dir_all(&dir);
}
