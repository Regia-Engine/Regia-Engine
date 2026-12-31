// SPDX-License-Identifier: MIT-0
//! Scripted level-load stamp (ADR-10505).
//!
//! Milliseconds from the load request to the interactive frame of the new level, counted in fixed
//! steps of [`crate::STEP_HZ`]. The JSON object has one number field, `level_load_ms`. A test drives
//! the steps. Nothing in the scripted stamp reads a wall clock. The optional `level_load_wall_ms`
//! file is a measuring output: the fixed-step clock and [`stamp_json`] do not read it.

use std::path::Path;

// The derive emits `bevy_ecs::...` paths. The prelude re-exports that crate for samples
// that do not depend on it directly.
use regia::prelude::{App, Last, Res, ResMut, Resource, bevy_ecs};

/// JSON field the stamp writes and `cargo xtask level-load` reads.
pub const LEVEL_LOAD_MS_FIELD: &str = "level_load_ms";

/// Optional measuring field. Not part of [`stamp_json`].
pub const LEVEL_LOAD_WALL_MS_FIELD: &str = "level_load_wall_ms";

/// Most fixed steps a scripted load will advance: one day at [`crate::STEP_HZ`].
///
/// Above this, [`run_scripted`] fails with `level_load_steps` instead of spinning.
pub const MAX_SCRIPTED_STEPS: u64 = 60 * 60 * 24;

/// A scripted level load on the sample's fixed step clock.
///
/// The request is step 0. The interactive frame is [`ScriptedLevelLoad::steps`] steps later.
/// [`ScriptedLevelLoad::level_load_ms`] is `None` until that frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptedLevelLoad {
    steps: u64,
    taken: u64,
}

impl ScriptedLevelLoad {
    /// Start a load that becomes interactive after `steps` fixed steps.
    ///
    /// `steps` of 0 is already interactive (0 ms). This does not apply [`MAX_SCRIPTED_STEPS`];
    /// [`run_scripted`] does, because that is what walks the steps.
    #[must_use]
    pub fn request(steps: u64) -> Self {
        Self { steps, taken: 0 }
    }

    /// Fixed steps from the request to the interactive frame.
    #[must_use]
    pub fn steps(&self) -> u64 {
        self.steps
    }

    /// Steps advanced since the request.
    #[must_use]
    pub fn taken(&self) -> u64 {
        self.taken
    }

    /// Whether the interactive frame has been reached.
    #[must_use]
    pub fn interactive(&self) -> bool {
        self.taken >= self.steps
    }

    /// Advance one fixed step.
    ///
    /// Returns whether this call is the interactive frame. A later call changes nothing.
    pub fn step(&mut self) -> bool {
        if self.interactive() {
            return false;
        }
        self.taken += 1;
        self.taken == self.steps
    }

    /// Milliseconds from the request to the interactive frame, once that frame is reached.
    #[must_use]
    pub fn level_load_ms(&self) -> Option<f64> {
        self.interactive().then(|| level_load_ms(self.steps))
    }
}

/// Milliseconds of `steps` fixed steps at [`crate::STEP_HZ`].
///
/// `steps * 1000 / STEP_HZ`. For 90 steps at 60 Hz this is 1500.
#[must_use]
pub fn level_load_ms(steps: u64) -> f64 {
    (steps as f64) * 1000.0 / crate::STEP_HZ
}

/// JSON object `{"level_load_ms": <number>}` plus a trailing newline.
#[must_use]
pub fn stamp_json(ms: f64) -> String {
    let mut text = serde_json::json!({ LEVEL_LOAD_MS_FIELD: ms }).to_string();
    text.push('\n');
    text
}

/// Drive `steps` fixed steps from a load request and return the stamp JSON.
///
/// # Errors
///
/// `level_load_steps` when `steps` is above [`MAX_SCRIPTED_STEPS`].
pub fn run_scripted(steps: u64) -> Result<String, String> {
    if steps > MAX_SCRIPTED_STEPS {
        return Err(format!("level_load_steps: {steps} is above {MAX_SCRIPTED_STEPS}"));
    }
    let mut load = ScriptedLevelLoad::request(steps);
    while !load.interactive() {
        load.step();
    }
    Ok(stamp_json(level_load_ms(steps)))
}

/// Write the stamp for a scripted load of `steps` fixed steps.
///
/// # Errors
///
/// [`run_scripted`]'s error, or the IO error from [`crate::write_atomic`].
pub fn write_stamp(path: &Path, steps: u64) -> Result<(), String> {
    let json = run_scripted(steps)?;
    crate::write_atomic(path, json.as_bytes())
}

/// [`stamp_json`] plus `level_load_wall_ms` when `wall` is `Some`. `None` is [`stamp_json`].
#[must_use]
pub fn stamp_json_with_wall(ms: f64, wall: Option<u64>) -> String {
    let Some(wall) = wall else {
        return stamp_json(ms);
    };
    let mut text = serde_json::json!({
        LEVEL_LOAD_MS_FIELD: ms,
        LEVEL_LOAD_WALL_MS_FIELD: wall,
    })
    .to_string();
    text.push('\n');
    text
}

/// JSON object with only `level_load_wall_ms`, plus a trailing newline.
///
/// This does not invent `level_load_ms`.
#[must_use]
pub fn wall_stamp_json(ms: u64) -> String {
    let mut text = serde_json::json!({ LEVEL_LOAD_WALL_MS_FIELD: ms }).to_string();
    text.push('\n');
    text
}

/// State for one measuring run. `streams` waits until the streamed scatter field is resident.
#[derive(Resource)]
pub struct LevelLoadWall {
    started: std::time::Instant,
    out: std::path::PathBuf,
    streams: bool,
    wrote: bool,
}

/// Record `level_load_wall_ms` on the first `Last` frame that meets the residency rule.
///
/// `streams` is true when the scene builds a streamed scatter field. The system then waits until
/// that field is resident, or until the build records an error. A scene that does not stream
/// records the first `Last` frame. The value is milliseconds from `started`.
pub fn install_level_load_wall(
    app: &mut App,
    started: std::time::Instant,
    out: std::path::PathBuf,
    streams: bool,
) {
    app.insert_resource(LevelLoadWall {
        started,
        out,
        streams,
        wrote: false,
    });
    app.add_systems(Last, record_level_load_wall);
}

fn record_level_load_wall(mut wall: ResMut<LevelLoadWall>, stats: Res<crate::app::ShowcaseStats>) {
    if wall.wrote {
        return;
    }
    if wall.streams && !stats.scatter_streamed && stats.scatter_error.is_none() {
        return;
    }
    let ms = u64::try_from(wall.started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let json = wall_stamp_json(ms);
    if let Err(err) = crate::write_atomic(&wall.out, json.as_bytes()) {
        tracing::warn!(target: "showcase", "level_load_wall_ms was not written: {err}");
    }
    wall.wrote = true;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scripted_load_of_a_fixed_step_count_stamps_level_load_ms() {
        const STEPS: u64 = 90;
        let mut load = ScriptedLevelLoad::request(STEPS);
        let mut interactive_at = None;
        for n in 1..=STEPS {
            if load.step() {
                interactive_at = Some(n);
            }
            if n < STEPS {
                assert!(
                    load.level_load_ms().is_none(),
                    "no stamp before the interactive frame"
                );
            }
        }
        assert_eq!(interactive_at, Some(STEPS));
        assert_eq!(load.taken(), STEPS);
        assert_eq!(load.level_load_ms(), Some(1500.0));

        let dir = regia_test_utils::TempDir::new("showcase-level-load");
        let path = dir.join("level_load.json");
        let written = write_stamp(&path, STEPS);
        assert!(written.is_ok(), "{written:?}");
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err) => panic!("read stamp: {err}"),
        };
        let value: serde_json::Value = match serde_json::from_str(&text) {
            Ok(value) => value,
            Err(err) => panic!("stamp json: {err}"),
        };
        assert!(
            value.get(LEVEL_LOAD_MS_FIELD).is_some(),
            "stamp field missing: {text}"
        );
        assert_eq!(
            value.get(LEVEL_LOAD_MS_FIELD).and_then(serde_json::Value::as_f64),
            Some(1500.0)
        );
    }

    #[test]
    fn zero_steps_is_interactive_at_the_request() {
        let load = ScriptedLevelLoad::request(0);
        assert!(load.interactive());
        assert_eq!(load.level_load_ms(), Some(0.0));
        assert_eq!(level_load_ms(60), 1000.0);
    }

    #[test]
    fn an_over_long_script_fails_before_it_walks() {
        match run_scripted(MAX_SCRIPTED_STEPS + 1) {
            Err(err) => assert!(err.starts_with("level_load_steps"), "{err}"),
            Ok(_) => panic!("an over-long script should fail"),
        }
    }

    #[test]
    fn the_scripted_stamp_omits_the_wall_field() {
        let scripted = stamp_json(1500.0);
        assert!(!scripted.contains(LEVEL_LOAD_WALL_MS_FIELD), "{scripted}");
        assert_eq!(stamp_json_with_wall(1500.0, None), scripted);
        let with_wall = stamp_json_with_wall(1500.0, Some(40));
        assert!(with_wall.contains(LEVEL_LOAD_WALL_MS_FIELD));
        let wall_only = wall_stamp_json(40);
        assert!(wall_only.contains(LEVEL_LOAD_WALL_MS_FIELD));
        assert!(!wall_only.contains(LEVEL_LOAD_MS_FIELD));
    }
}
