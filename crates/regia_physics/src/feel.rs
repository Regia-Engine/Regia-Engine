// SPDX-License-Identifier: MPL-2.0
//! Feel recordings from physics runs (ADR-14443, ADR-14792): the parity harness's capture side.
//!
//! - [`from_handling_trace`] turns a hover handling-rig [`Trace`] into a [`Recording`]
//!   (`fwd`, `lat`, `speed`, `yaw_rate`, `altitude`, `dist`).
//! - [`from_proving_run`] turns a car [`ProvingRun`] into one (`speed`, `rpm`, `gear`, `lateral_g`
//!   and four channels per wheel).
//! - [`run_scenario`] runs one of the built-in [`SCENARIOS`] (three hover, three car) with fixed
//!   inputs, so the same recording comes out of every run on every host: `regia feel record`,
//!   `crates/regia_physics/tests/feel_parity.rs` and a future physics backend all call it.
//! - [`FeelRecorder`] records a running game: the game registers channels (a name, a unit and a
//!   `fn(&World) -> f64`), [`FeelRecorder::start`] begins a scenario, and [`feel_record_system`]
//!   samples every fixed tick at `t = tick × dt` (never the wall clock) until
//!   [`FeelRecorder::stop`].
//!
//! The rig and proving samples are `f32`; every value widens to `f64` exactly (`f64::from`), so a
//! recording holds the simulation's numbers bit for bit. The one conversion is km/h to m/s for
//! the car speed, done in [`kmh_to_m_s`].

use std::path::Path;

use regia_app::prelude::*;
use regia_detsim::handling::{self, Trace};
use regia_detsim::hover::HoverParams;
use regia_detsim::site_physics::EARTH_G;
use regia_feel::{Channel, FeelError, Recorder, Recording, Unit};

use crate::vehicle::{VehicleConfig, VehicleError};
use crate::vehicle_proving::{
    ProvingCourse, ProvingRun, ProvingScript, ProvingTrack, SAMPLES_PER_SECOND, run_proving,
    run_proving_course,
};

/// The `game` meta value of the built-in scenarios: they belong to no game.
pub const BUILTIN_GAME: &str = "regia-builtin";

/// The built-in scenarios, in the order `regia feel record` lists them.
pub const SCENARIOS: [&str; 6] = [
    "hover-accel",
    "hover-coast",
    "hover-turn",
    "car-accel",
    "car-skidpad",
    "car-bump-strip",
];

/// `hover-accel`: seconds of full forward thrust from rest (the handling rig's acceleration window).
pub const HOVER_ACCEL_SECONDS: f32 = 6.0;
/// `hover-coast`: seconds of released input from cruise speed.
pub const HOVER_COAST_SECONDS: f32 = 30.0;
/// `hover-turn`: seconds of full thrust and full right steer from cruise speed.
pub const HOVER_TURN_SECONDS: f32 = 3.0;
/// `hover-turn`: seconds of full thrust with the steer released after the turn.
pub const HOVER_RELEASE_SECONDS: f32 = 3.0;
/// `car-accel` and `car-bump-strip`: seconds of the proving accel script.
pub const CAR_ACCEL_SECONDS: f32 = 12.0;
/// `car-skidpad`: seconds of the proving skid-pad script.
pub const CAR_SKIDPAD_SECONDS: f32 = 15.0;

/// How long one built-in scenario runs, in seconds.
///
/// `None` when `name` is not in [`SCENARIOS`]. The recording uses this length. A caller that
/// also passes a wall-clock budget does not slice the run.
#[must_use]
pub fn scenario_seconds(name: &str) -> Option<f32> {
    match name {
        "hover-accel" => Some(HOVER_ACCEL_SECONDS),
        "hover-coast" => Some(HOVER_COAST_SECONDS),
        "hover-turn" => Some(HOVER_TURN_SECONDS + HOVER_RELEASE_SECONDS),
        "car-accel" | "car-bump-strip" => Some(CAR_ACCEL_SECONDS),
        "car-skidpad" => Some(CAR_SKIDPAD_SECONDS),
        _ => None,
    }
}

/// km/h in one m/s.
const KMH_PER_M_S: f64 = 3.6;

/// A speed in km/h as m/s. The proving ground reports km/h; recordings hold SI units.
#[must_use]
pub fn kmh_to_m_s(kmh: f32) -> f64 {
    f64::from(kmh) / KMH_PER_M_S
}

/// The meta lines every recording needs besides `tick_hz`, which the adaptors fill in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeelMeta {
    /// The game the run belongs to (`partner-game` in shared fixtures, [`BUILTIN_GAME`] for the
    /// built-in scenarios).
    pub game: String,
    /// The scenario name (`hover-accel`, ...).
    pub scenario: String,
    /// The build that made the run (a version, a commit, `fixture`).
    pub build: String,
}

impl FeelMeta {
    /// Meta for `scenario` of `game`, made by `build`.
    pub fn new(game: impl Into<String>, scenario: impl Into<String>, build: impl Into<String>) -> Self {
        Self {
            game: game.into(),
            scenario: scenario.into(),
            build: build.into(),
        }
    }

    fn write(&self, recorder: &mut Recorder, tick_hz: &str) -> Result<(), FeelError> {
        recorder
            .meta("game", &self.game)?
            .meta("scenario", &self.scenario)?
            .meta("build", &self.build)?
            .meta("tick_hz", tick_hz)?;
        Ok(())
    }
}

/// `hz` as the `tick_hz` meta value: an integer rate without a fraction (`60`), else the shortest
/// round-trip decimal.
fn hz_text(hz: f64) -> String {
    if hz.fract() == 0.0 && hz.abs() < 1e15 {
        format!("{hz:.0}")
    } else {
        format!("{hz}")
    }
}

/// A handling-rig trace as a recording at the rig's tick rate: `fwd`, `lat`, `speed` (m/s),
/// `yaw_rate` (rad/s), `altitude` and `dist` (m), one row per tick at the sample's end-of-tick time.
///
/// # Errors
///
/// [`FeelError::Record`] when a value is not finite or a time does not increase;
/// [`FeelError::Recording`] when the meta does not validate.
pub fn from_handling_trace(trace: &Trace, meta: &FeelMeta) -> Result<Recording, FeelError> {
    let mut recorder = Recorder::new(vec![
        Channel::new("fwd", Unit::MetersPerSecond),
        Channel::new("lat", Unit::MetersPerSecond),
        Channel::new("speed", Unit::MetersPerSecond),
        Channel::new("yaw_rate", Unit::RadiansPerSecond),
        Channel::new("altitude", Unit::Meters),
        Channel::new("dist", Unit::Meters),
    ]);
    meta.write(&mut recorder, &hz_text((1.0 / f64::from(handling::DT)).round()))?;
    for s in trace {
        recorder.push(
            f64::from(s.t),
            &[
                f64::from(s.fwd),
                f64::from(s.lat),
                f64::from(s.speed),
                f64::from(s.yaw_rate),
                f64::from(s.altitude),
                f64::from(s.dist),
            ],
        )?;
    }
    recorder.finish()
}

/// A proving run as a recording at [`SAMPLES_PER_SECOND`]: `speed` (m/s, from km/h), `rpm`, `gear`
/// and `lateral_g` (unit `1`), then per wheel `wheel<i>.slip_ratio` (1), `wheel<i>.slip_angle`
/// (rad), `wheel<i>.load` (N) and `wheel<i>.compression` (m). The wheel count is the first sample's.
///
/// # Errors
///
/// [`FeelError::Record`] when a sample has another wheel count than the first, a value is not
/// finite or a time does not increase; [`FeelError::Recording`] when the meta does not validate.
pub fn from_proving_run(run: &ProvingRun, meta: &FeelMeta) -> Result<Recording, FeelError> {
    let wheels = run.samples.first().map_or(0, |s| s.wheels.len());
    let mut channels = vec![
        Channel::new("speed", Unit::MetersPerSecond),
        Channel::new("rpm", Unit::One),
        Channel::new("gear", Unit::One),
        Channel::new("lateral_g", Unit::One),
    ];
    for i in 0..wheels {
        channels.push(Channel::new(format!("wheel{i}.slip_ratio"), Unit::One));
        channels.push(Channel::new(format!("wheel{i}.slip_angle"), Unit::Radians));
        channels.push(Channel::new(format!("wheel{i}.load"), Unit::Newtons));
        channels.push(Channel::new(format!("wheel{i}.compression"), Unit::Meters));
    }
    let mut recorder = Recorder::new(channels);
    meta.write(&mut recorder, &hz_text(f64::from(SAMPLES_PER_SECOND)))?;
    let mut row = Vec::with_capacity(4 + 4 * wheels);
    for (index, s) in run.samples.iter().enumerate() {
        if s.wheels.len() != wheels {
            return Err(FeelError::Record {
                row: index,
                reason: format!("sample has {} wheels, the first had {wheels}", s.wheels.len()),
            });
        }
        row.clear();
        row.extend([
            kmh_to_m_s(s.speed_kmh),
            f64::from(s.rpm),
            f64::from(s.gear),
            f64::from(s.lateral_g),
        ]);
        for w in &s.wheels {
            row.extend([
                f64::from(w.slip_ratio),
                f64::from(w.slip_angle),
                f64::from(w.load),
                f64::from(w.compression),
            ]);
        }
        recorder.push(f64::from(s.time), &row)?;
    }
    recorder.finish()
}

/// Why a built-in scenario did not produce a recording.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ScenarioError {
    /// The name is not one of [`SCENARIOS`].
    #[error("unknown feel scenario {0:?}; the built-in scenarios are {SCENARIOS:?}")]
    Unknown(String),
    /// The car run failed.
    #[error("the proving run failed: {0}")]
    Vehicle(#[from] VehicleError),
    /// The run did not make a valid recording.
    #[error("{0}")]
    Feel(#[from] FeelError),
}

/// The hull the hover scenarios fly by default: the rig's default hull at Earth gravity.
#[must_use]
pub fn default_hover_params() -> HoverParams {
    HoverParams::DEFAULT_HULL
}

/// One built-in scenario with the default hull and the default car, stamped `build`.
///
/// # Errors
///
/// As [`run_scenario_with`].
pub fn run_scenario(name: &str, build: &str) -> Result<Recording, ScenarioError> {
    run_scenario_with(name, build, &default_hover_params(), &VehicleConfig::default())
}

/// One built-in scenario: a `hover-*` one flies `hull` (made a world hull at Earth gravity, as the
/// handling rig does), a `car-*` one drives `car` on the proving ground.
///
/// - `hover-accel`: from rest, full thrust for [`HOVER_ACCEL_SECONDS`].
/// - `hover-coast`: from cruise speed, input released for [`HOVER_COAST_SECONDS`].
/// - `hover-turn`: from cruise speed, full thrust and full right steer for [`HOVER_TURN_SECONDS`],
///   then the steer released for [`HOVER_RELEASE_SECONDS`].
/// - `car-accel`: the proving accel script on flat ground for [`CAR_ACCEL_SECONDS`].
/// - `car-skidpad`: the proving skid-pad script for [`CAR_SKIDPAD_SECONDS`].
/// - `car-bump-strip`: the accel script over the bump strip for [`CAR_ACCEL_SECONDS`].
///
/// # Errors
///
/// [`ScenarioError::Unknown`] for another name; [`ScenarioError::Vehicle`] when the car run fails;
/// [`ScenarioError::Feel`] when the run makes an invalid recording.
pub fn run_scenario_with(
    name: &str,
    build: &str,
    hull: &HoverParams,
    car: &VehicleConfig,
) -> Result<Recording, ScenarioError> {
    let span = tracing::debug_span!("feel_scenario", scenario = name);
    let _enter = span.enter();
    let meta = FeelMeta::new(BUILTIN_GAME, name, build);
    let params = handling::world_params(hull, EARTH_G);
    let cruise = params.max_forward_speed;
    let fly = |fwd: f32, secs: f32, input: &dyn Fn(f32) -> [f32; 3]| {
        let mut state = handling::hover_state_at(&params, fwd);
        handling::fly(&params, &mut state, EARTH_G, secs, input, &handling::flat)
    };
    let recording = match name {
        "hover-accel" => from_handling_trace(&fly(0.0, HOVER_ACCEL_SECONDS, &|_| [1.0, 0.0, 0.0]), &meta)?,
        "hover-coast" => from_handling_trace(&fly(cruise, HOVER_COAST_SECONDS, &|_| [0.0; 3]), &meta)?,
        "hover-turn" => {
            let secs = HOVER_TURN_SECONDS + HOVER_RELEASE_SECONDS;
            // `t` is the tick's start time: the steer is held for the ticks that start inside the
            // turn window.
            let input = |t: f32| {
                if t < HOVER_TURN_SECONDS {
                    [1.0, 0.0, 1.0]
                } else {
                    [1.0, 0.0, 0.0]
                }
            };
            from_handling_trace(&fly(cruise, secs, &input), &meta)?
        }
        "car-accel" => from_proving_run(&run_proving(car, ProvingScript::Accel, CAR_ACCEL_SECONDS)?, &meta)?,
        "car-skidpad" => from_proving_run(
            &run_proving(car, ProvingScript::Skidpad, CAR_SKIDPAD_SECONDS)?,
            &meta,
        )?,
        "car-bump-strip" => {
            let course = ProvingCourse {
                track: ProvingTrack::BumpStrip,
                trailer: None,
            };
            let run = run_proving_course(car, ProvingScript::Accel, CAR_ACCEL_SECONDS, &course)?;
            from_proving_run(&run.run, &meta)?
        }
        other => return Err(ScenarioError::Unknown(other.to_string())),
    };
    Ok(recording)
}

/// Reads one recorded value from the game world.
pub type ChannelProbe = fn(&World) -> f64;

/// A channel a game registered with the [`FeelRecorder`].
#[derive(Debug, Clone)]
pub struct FeelProbe {
    /// The channel name (1 to 64 bytes of `A-Z a-z 0-9 _ . -`).
    pub name: String,
    /// The channel's unit.
    pub unit: Unit,
    /// Reads the value each fixed tick.
    pub read: ChannelProbe,
}

/// A recording in progress.
#[derive(Debug)]
struct Active {
    scenario: String,
    /// Indexes into [`FeelRecorder::probes`], in channel order.
    probes: Vec<usize>,
    recorder: Recorder,
    /// Fixed ticks sampled so far.
    tick: u64,
    dt: f64,
    /// The first push error; the recording stops sampling and [`FeelRecorder::stop`] returns it.
    error: Option<FeelError>,
}

/// The in-game feel recorder (ADR-14792). Off until [`FeelRecorder::start`]: while off,
/// [`feel_record_system`] does not run.
///
/// The game inserts it with [`FeelRecorder::new`] and registers its channels; a test, a tool or
/// the `feel.record` agent method then starts and stops scenarios. Each fixed tick after the start
/// adds one row at `t = tick × dt` (the first row is tick 1, the state at the end of the first
/// recorded tick), where `dt` is [`FixedTime::step`] when the recording started.
#[derive(Resource, Debug, Default)]
pub struct FeelRecorder {
    game: String,
    build: String,
    probes: Vec<FeelProbe>,
    active: Option<Active>,
}

impl FeelRecorder {
    /// A recorder for `game`, stamping recordings with `build`, with no channels.
    pub fn new(game: impl Into<String>, build: impl Into<String>) -> Self {
        Self {
            game: game.into(),
            build: build.into(),
            ..Self::default()
        }
    }

    /// Registers a channel. A recording started later can name it.
    ///
    /// # Errors
    ///
    /// [`FeelError::Record`] when the name is not a valid channel name or is already registered.
    pub fn register(&mut self, name: &str, unit: Unit, read: ChannelProbe) -> Result<&mut Self, FeelError> {
        if self.probes.iter().any(|p| p.name == name) {
            return Err(FeelError::Record {
                row: 0,
                reason: format!("channel {name:?} is already registered"),
            });
        }
        // A one-channel recorder with placeholder meta checks the name with the format's own rule.
        let mut check = Recorder::new(vec![Channel::new(name, unit)]);
        for key in regia_feel::REQUIRED_META {
            check.meta(key, if key == "tick_hz" { "60" } else { "x" })?;
        }
        check.finish().map_err(|e| FeelError::Record {
            row: 0,
            reason: e.to_string(),
        })?;
        self.probes.push(FeelProbe {
            name: name.to_string(),
            unit,
            read,
        });
        Ok(self)
    }

    /// The registered channels, in registration order.
    pub fn probes(&self) -> &[FeelProbe] {
        &self.probes
    }

    /// True while a recording runs.
    pub fn is_recording(&self) -> bool {
        self.active.is_some()
    }

    /// The running scenario's name.
    pub fn scenario(&self) -> Option<&str> {
        self.active.as_ref().map(|a| a.scenario.as_str())
    }

    /// Rows recorded so far (0 when off).
    pub fn rows(&self) -> usize {
        self.active.as_ref().map_or(0, |a| a.recorder.len())
    }

    /// Starts recording `scenario` with `channels` (every registered channel when `None`), one row
    /// per fixed tick `dt` seconds long.
    ///
    /// # Errors
    ///
    /// [`FeelError::Record`] when a recording already runs, `dt` is not positive and finite, no
    /// channel is registered or chosen, or a named channel is not registered; the meta errors of
    /// [`Recorder::meta`] for a bad scenario name.
    pub fn start(&mut self, scenario: &str, channels: Option<&[String]>, dt: f64) -> Result<(), FeelError> {
        let refuse = |reason: String| FeelError::Record { row: 0, reason };
        if let Some(active) = &self.active {
            return Err(refuse(format!(
                "scenario {:?} is still recording; stop it first",
                active.scenario
            )));
        }
        if !(dt.is_finite() && dt > 0.0) {
            return Err(refuse(format!("tick length {dt} s is not positive")));
        }
        let probes: Vec<usize> = match channels {
            None => (0..self.probes.len()).collect(),
            Some(names) => names
                .iter()
                .map(|name| {
                    self.probes
                        .iter()
                        .position(|p| &p.name == name)
                        .ok_or_else(|| refuse(format!("channel {name:?} is not registered")))
                })
                .collect::<Result<_, _>>()?,
        };
        if probes.is_empty() {
            return Err(refuse("no channel to record; register one first".to_string()));
        }
        let mut recorder = Recorder::new(
            probes
                .iter()
                .map(|&i| Channel::new(self.probes[i].name.clone(), self.probes[i].unit))
                .collect(),
        );
        FeelMeta::new(self.game.clone(), scenario, self.build.clone())
            .write(&mut recorder, &hz_text(1.0 / dt))?;
        self.active = Some(Active {
            scenario: scenario.to_string(),
            probes,
            recorder,
            tick: 0,
            dt,
            error: None,
        });
        Ok(())
    }

    /// Stops the running recording and returns it.
    ///
    /// # Errors
    ///
    /// [`FeelError::Record`] when nothing is recording, or the first error a tick hit (a probe
    /// that returned a non-finite value); [`FeelError::Recording`] when the recording does not
    /// validate.
    pub fn stop(&mut self) -> Result<Recording, FeelError> {
        let active = self.active.take().ok_or_else(|| FeelError::Record {
            row: 0,
            reason: "no feel recording is running".to_string(),
        })?;
        if let Some(error) = active.error {
            return Err(error);
        }
        active.recorder.finish()
    }

    /// [`FeelRecorder::stop`], then writes the recording to `out` (through a temporary file and a
    /// rename, so a reader never sees half a file).
    ///
    /// # Errors
    ///
    /// As [`FeelRecorder::stop`]; [`FeelError::Io`] when the file cannot be written.
    pub fn stop_to_file(&mut self, out: &Path) -> Result<Recording, FeelError> {
        let recording = self.stop()?;
        write_recording(&recording, out)?;
        Ok(recording)
    }

    /// Adds one row read from `world`.
    fn sample(&mut self, world: &World) {
        let Some(active) = self.active.as_mut() else {
            return;
        };
        if active.error.is_some() {
            return;
        }
        active.tick += 1;
        // Tick counts stay far below 2^53, so the product is the exact tick time in f64.
        #[allow(clippy::cast_precision_loss)]
        let t = active.tick as f64 * active.dt;
        let values: Vec<f64> = active
            .probes
            .iter()
            .map(|&i| (self.probes[i].read)(world))
            .collect();
        if let Err(error) = active.recorder.push(t, &values) {
            active.error = Some(error);
        }
    }
}

/// Writes `recording` to `out` through a temporary file in the same directory and a rename.
///
/// # Errors
///
/// [`FeelError::Io`] when the file cannot be written; the text errors of [`Recording::to_text`].
pub fn write_recording(recording: &Recording, out: &Path) -> Result<(), FeelError> {
    let text = recording.to_text()?;
    let io = |e: std::io::Error| FeelError::Io(format!("{}: {e}", out.display()));
    if let Some(dir) = out.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).map_err(io)?;
    }
    let mut tmp = out.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = std::path::PathBuf::from(tmp);
    std::fs::write(&tmp, text).map_err(io)?;
    std::fs::rename(&tmp, out).map_err(io)
}

/// True while a [`FeelRecorder`] records: the run condition of [`feel_record_system`].
pub fn feel_recording(recorder: Option<Res<FeelRecorder>>) -> bool {
    recorder.is_some_and(|r| r.is_recording())
}

/// Samples the [`FeelRecorder`]'s channels once. [`FeelPlugin`] runs it in `FixedUpdate` after
/// [`crate::PhysicsStep`] while a recording runs, so each row is the freshly stepped state.
pub fn feel_record_system(world: &mut World) {
    let span = tracing::debug_span!("feel_record");
    let _enter = span.enter();
    if !world.contains_resource::<FeelRecorder>() {
        return;
    }
    world.resource_scope::<FeelRecorder, _>(|world, mut recorder| recorder.sample(world));
}

/// Adds [`feel_record_system`] to `FixedUpdate`, after [`crate::PhysicsStep`], gated on
/// [`feel_recording`]. A separate plugin, so an app that never records keeps
/// [`crate::PhysicsPlugin`]'s fixed schedule as it was. The game inserts its own [`FeelRecorder`]
/// (with its channels); the plugin inserts an empty one when there is none.
#[derive(Debug, Clone, Copy, Default)]
pub struct FeelPlugin;

impl Plugin for FeelPlugin {
    fn build(&self, app: &mut App) {
        if !app.world().contains_resource::<FeelRecorder>() {
            app.insert_resource(FeelRecorder::new(BUILTIN_GAME, "unknown"));
        }
        app.add_systems(
            FixedUpdate,
            feel_record_system
                .run_if(feel_recording)
                .after(crate::PhysicsStep),
        );
    }
}

/// Starts the world's [`FeelRecorder`] with the app's fixed tick length, `1 / FixedTime::hz` (1/60 s
/// when the app has no `FixedTime`). The length comes from the rate rather than
/// [`FixedTime::step`], whose `Duration` rounds to whole nanoseconds, so the row times do not
/// carry that rounding.
///
/// # Errors
///
/// As [`FeelRecorder::start`]; [`FeelError::Record`] when the world has no [`FeelRecorder`].
pub fn start_in_world(
    world: &mut World,
    scenario: &str,
    channels: Option<&[String]>,
) -> Result<(), FeelError> {
    let dt = world
        .get_resource::<FixedTime>()
        .map_or(1.0 / 60.0, |fixed| 1.0 / fixed.hz);
    let mut recorder = world
        .get_resource_mut::<FeelRecorder>()
        .ok_or_else(|| FeelError::Record {
            row: 0,
            reason: "the game has no FeelRecorder resource".to_string(),
        })?;
    recorder.start(scenario, channels, dt)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::vehicle_proving::{ProvingSample, ProvingWheel};

    #[test]
    fn handling_trace_widens_every_value_exactly() {
        let trace = vec![
            handling::Sample {
                t: handling::DT,
                fwd: 0.1,
                lat: -0.2,
                speed: 0.3,
                yaw_rate: 0.7,
                altitude: 1.9,
                terrain: 0.0,
                dist: 0.005,
            },
            handling::Sample {
                t: 2.0 * handling::DT,
                fwd: 1.1,
                lat: -1.2,
                speed: 1.3,
                yaw_rate: 1.7,
                altitude: 2.9,
                terrain: 0.0,
                dist: 0.025,
            },
        ];
        let rec =
            from_handling_trace(&trace, &FeelMeta::new("partner-game", "hover-accel", "fixture")).unwrap();
        assert_eq!(rec.meta_value("tick_hz"), Some("60"));
        assert_eq!(
            rec.times(),
            vec![f64::from(handling::DT), f64::from(2.0 * handling::DT)]
        );
        let fwd = rec.column(rec.channel_index("fwd").unwrap()).unwrap();
        assert_eq!(fwd, vec![f64::from(0.1_f32), f64::from(1.1_f32)]);
        let yaw = rec.channel("yaw_rate").unwrap();
        assert_eq!(yaw.unit, Unit::RadiansPerSecond);
        // The text round trip keeps the widened values bit for bit.
        let back = Recording::parse(&rec.to_text().unwrap()).unwrap();
        assert_eq!(back, rec);
    }

    #[test]
    fn proving_run_converts_speed_once_and_names_wheel_channels() {
        let wheel = ProvingWheel {
            slip_ratio: 0.05,
            slip_angle: 0.01,
            load: 3500.0,
            compression: 0.12,
        };
        let sample = |time: f32, kmh: f32| ProvingSample {
            time,
            speed_kmh: kmh,
            rpm: 3000.0,
            gear: 2,
            lateral_g: 0.25,
            wheels: vec![wheel, wheel],
        };
        let mut run = run_proving(&VehicleConfig::default(), ProvingScript::Accel, 0.2).unwrap();
        run.samples = vec![sample(0.1, 36.0), sample(0.2, 72.0)];
        let rec = from_proving_run(&run, &FeelMeta::new("partner-game", "car-accel", "fixture")).unwrap();
        assert_eq!(rec.meta_value("tick_hz"), Some("10"));
        assert_eq!(rec.column(0).unwrap(), vec![10.0, 20.0]);
        assert_eq!(
            rec.column(rec.channel_index("gear").unwrap()).unwrap(),
            vec![2.0, 2.0]
        );
        assert_eq!(rec.channel("wheel1.load").unwrap().unit, Unit::Newtons);
        assert_eq!(
            rec.column(rec.channel_index("wheel1.compression").unwrap())
                .unwrap(),
            vec![f64::from(0.12_f32); 2]
        );
        run.samples[1].wheels.pop();
        let err = from_proving_run(&run, &FeelMeta::new("partner-game", "car-accel", "fixture")).unwrap_err();
        assert_eq!(err.code(), "feel_record_invalid");
    }

    #[test]
    fn every_builtin_scenario_runs_and_unknown_names_are_refused() {
        for name in SCENARIOS {
            let rec = run_scenario(name, "test").unwrap();
            assert_eq!(rec.meta_value("scenario"), Some(name));
            assert!(rec.times().len() > 10, "{name}");
        }
        assert!(matches!(
            run_scenario("hover-loop", "test"),
            Err(ScenarioError::Unknown(_))
        ));
    }

    fn ticks(world: &World) -> f64 {
        f64::from(world.resource::<Counter>().0)
    }

    #[derive(Resource, Default)]
    struct Counter(u32);

    fn count(mut counter: ResMut<Counter>) {
        counter.0 += 1;
    }

    #[test]
    fn recorder_is_off_until_started_and_stamps_tick_times() {
        let mut world = World::new();
        world.init_resource::<Counter>();
        let mut recorder = FeelRecorder::new("partner-game", "test");
        recorder.register("ticks", Unit::One, ticks).unwrap();
        assert!(recorder.register("ticks", Unit::One, ticks).is_err());
        assert!(recorder.register("bad name", Unit::One, ticks).is_err());
        world.insert_resource(recorder);
        let mut schedule = bevy_schedule();
        schedule.add_systems((count, feel_record_system.run_if(feel_recording)).chain());
        schedule.run(&mut world);
        assert_eq!(world.resource::<FeelRecorder>().rows(), 0, "off until started");
        world
            .resource_mut::<FeelRecorder>()
            .start("hover-accel", None, 0.25)
            .unwrap();
        assert!(
            world
                .resource_mut::<FeelRecorder>()
                .start("again", None, 0.25)
                .is_err()
        );
        for _ in 0..3 {
            schedule.run(&mut world);
        }
        let rec = world.resource_mut::<FeelRecorder>().stop().unwrap();
        assert_eq!(rec.times(), vec![0.25, 0.5, 0.75]);
        assert_eq!(rec.column(0).unwrap(), vec![2.0, 3.0, 4.0]);
        assert_eq!(rec.meta_value("tick_hz"), Some("4"));
        assert_eq!(rec.meta_value("scenario"), Some("hover-accel"));
        schedule.run(&mut world);
        assert!(world.resource_mut::<FeelRecorder>().stop().is_err(), "stopped");
        let unknown = ["nope".to_string()];
        assert!(
            world
                .resource_mut::<FeelRecorder>()
                .start("s", Some(&unknown), 0.25)
                .is_err()
        );
    }

    fn bevy_schedule() -> Schedule {
        Schedule::default()
    }
}
