// SPDX-License-Identifier: MPL-2.0
//! Game flow (spec 143 § 4.2): the score, lives and play state of the running game.
//!
//! [`KitGameState`] is a world resource, mirrored to the `game` world board (`world/game/score`,
//! `world/game/lives`, `world/game/state`) so a rule compares them, and readable by an agent as the
//! named resource `KitGameState` (`play.wait_until` `resource` atoms). Winning and losing raise
//! `game_won` and `game_lost` on every graph with a rule on them. While the state is
//! [`KitPlayState::Paused`] the kit's step systems do nothing.

use regia_ai::BbValue;
use regia_ecs::prelude::*;

use crate::events::{self, GAME_BOARD};

/// Where the game is (see [`KitGameState`]).
#[derive(Reflect, Debug, Clone, Copy, Default, PartialEq, Eq)]
#[reflect(Default)]
pub enum KitPlayState {
    /// Running.
    #[default]
    Playing,
    /// Paused by `kit::Pause`: the kit's step systems skip their work.
    Paused,
    /// `kit::Win` ran.
    Won,
    /// `kit::Lose` ran, or the lives dropped to zero.
    Lost,
}

impl KitPlayState {
    /// The text the `game` board holds under `state`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Playing => "playing",
            Self::Paused => "paused",
            Self::Won => "won",
            Self::Lost => "lost",
        }
    }
}

/// The running game's score, lives and state (module docs).
#[derive(Resource, Reflect, Debug, Clone, PartialEq)]
#[reflect(Resource, Default)]
pub struct KitGameState {
    /// The score.
    pub score: i64,
    /// Lives left.
    pub lives: i64,
    /// Where the game is.
    pub state: KitPlayState,
}

impl Default for KitGameState {
    fn default() -> Self {
        Self {
            score: 0,
            lives: 3,
            state: KitPlayState::Playing,
        }
    }
}

impl KitGameState {
    /// Whether the kit's step systems run (every state but [`KitPlayState::Paused`]).
    #[must_use]
    pub fn running(&self) -> bool {
        self.state != KitPlayState::Paused
    }
}

/// Whether the kit is paused (no [`KitGameState`] counts as running).
pub(crate) fn paused(world: &World) -> bool {
    world.get_resource::<KitGameState>().is_some_and(|g| !g.running())
}

/// Writes the [`KitGameState`] fields to the `game` world board where they changed.
pub fn sync_game_board(world: &mut World) {
    let Some(state) = world.get_resource::<KitGameState>().cloned() else {
        return;
    };
    events::mirror_world(world, GAME_BOARD, "score", &BbValue::Int(state.score));
    events::mirror_world(world, GAME_BOARD, "lives", &BbValue::Int(state.lives));
    let text = state.state.as_str();
    let same = world
        .get_resource::<regia_ai::logic::LogicWorldBlackboards>()
        .and_then(|b| b.get(GAME_BOARD))
        .and_then(|b| b.get("state"))
        .is_some_and(|v| matches!(v, BbValue::String(s) if s == text));
    if !same {
        events::mirror_world(world, GAME_BOARD, "state", &BbValue::String(text.to_string()));
    }
}

/// Step system: keeps the `game` board in step with [`KitGameState`].
pub(crate) fn kit_game_flow(world: &mut World) {
    let _span = tracing::trace_span!("kit.game_flow").entered();
    sync_game_board(world);
}
