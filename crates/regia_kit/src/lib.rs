// SPDX-License-Identifier: MPL-2.0
//! The gameplay kit (spec 143 § 4.2): ready-made components, events and `kit::` logic-graph actions
//! for the common parts of a small game, so a game is built from rules rather than code.
//!
//! - **Input:** [`KitInputMap`] reads a player's input actions into a [`KitMoveInput`] and mirrors
//!   each listed action to the blackboard key `input/<action>`.
//! - **Movement:** [`KitMover3d`] (first person, third person or top down; walk, jump, gravity,
//!   ground snap) raises `landed`, `jumped` and `fell_out` and mirrors `grounded`;
//!   [`KitCameraFollow`] trails a target.
//! - **Triggers:** [`KitTrigger`] raises `trigger_enter` and `trigger_exit` with `event/other` set to
//!   the entity that crossed it.
//! - **Health:** [`KitHealth`], [`KitDamageOnTouch`] and [`KitHitbox`] raise `damaged`, `healed` and
//!   `died` and mirror `health`.
//! - **Pickups:** [`KitPickup`] and [`KitInventory`] raise `picked_up` on the collector and
//!   `collected` on the pickup and mirror `items/<item>`.
//! - **Timers:** countdowns on the `game` world board raise `timer_done`.
//! - **Game flow:** the [`KitGameState`] resource (score, lives, playing / paused / won / lost)
//!   raises `game_won` and `game_lost` and mirrors `score`, `lives` and `state` on the `game` board.
//!
//! Every action is a registered task (see [`tasks`]) and a function of the same behavior in
//! [`api`]. The kit's systems run on the fixed step in [`KitStep`], after physics and before logic
//! graphs, so a rule sees the events of the step they happened in. Events go only to graphs with a
//! rule on them ([`events::raise`]).

pub mod api;
pub mod events;
pub mod game_flow;
pub mod health;
pub mod input;
pub mod movement;
pub mod pickup;
pub mod shape;
pub mod tasks;
pub mod timer;
pub mod trigger;
// What ejected logic graphs call (spec 143 § 4.5).
pub mod eject;

use regia_ai::BtTaskRegistry;
use regia_ai::logic::LogicWorldBlackboards;
use regia_app::prelude::*;

pub use game_flow::{KitGameState, KitPlayState};
pub use health::{KitDamageOnTouch, KitHealth};
pub use input::{KitInputMap, KitMoveInput};
pub use movement::{KitCameraFollow, KitMoveStyle, KitMover3d};
pub use pickup::{KitInventory, KitPickup};
pub use shape::KitShape;
pub use timer::{KitCountdown, KitCountdowns};
pub use trigger::{KitFilter, KitTrigger};

/// The volume an entity occupies for kit touch checks: triggers, pickups and touch damage inflate
/// their own shape by its bounding radius, and a [`KitDamageOnTouch`] hurts what is inside it.
/// Without one an entity is a point.
#[derive(Component, Reflect, Debug, Clone, Copy, Default, PartialEq)]
#[reflect(Component, Default)]
pub struct KitHitbox {
    /// The shape, centered on the entity.
    pub shape: KitShape,
}

/// World-wide kit settings.
#[derive(Resource, Debug, Clone, PartialEq)]
pub struct KitSettings {
    /// A flat floor height movers stand on when no collider is below them (`None`: colliders only).
    pub ground_plane: Option<f32>,
    /// A mover whose feet drop below this height raises `fell_out` (once until it is back above).
    pub fell_out_y: f32,
}

impl Default for KitSettings {
    fn default() -> Self {
        Self {
            ground_plane: None,
            fell_out_y: -100.0,
        }
    }
}

/// The system set every kit simulation system runs in, on the fixed step after input evaluation and
/// physics and before logic graphs and behavior trees.
#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KitStep;

/// The simulated time of one kit step in seconds: one fixed step, as logic graphs tick.
pub(crate) fn fixed_dt(world: &World) -> f32 {
    world
        .get_resource::<regia_app::FixedTime>()
        .map_or(1.0 / 60.0, |f| f.step().as_secs_f32())
}

/// Adds the kit: its resources, reflected types, systems and `kit::` actions. Add it after (or
/// with) the logic plugin; it needs no other plugin, and movers fall back to
/// [`KitSettings::ground_plane`] when there is no physics world.
#[derive(Debug, Default, Clone, Copy)]
pub struct KitPlugin;

impl Plugin for KitPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<KitGameState>()
            .init_resource::<KitCountdowns>()
            .init_resource::<KitSettings>()
            .init_resource::<LogicWorldBlackboards>()
            .register_type::<KitShape>()
            .register_type::<KitHitbox>()
            .register_type::<KitInputMap>()
            .register_type::<KitMoveInput>()
            .register_type::<KitMoveStyle>()
            .register_type::<KitMover3d>()
            .register_type::<KitCameraFollow>()
            .register_type::<KitFilter>()
            .register_type::<KitTrigger>()
            .register_type::<KitHealth>()
            .register_type::<KitDamageOnTouch>()
            .register_type::<KitPickup>()
            .register_type::<KitInventory>()
            .register_type::<KitCountdown>()
            .register_type::<KitCountdowns>()
            .register_type::<KitPlayState>()
            .register_type::<KitGameState>()
            .configure_sets(
                FixedUpdate,
                KitStep
                    .after(regia_input::InputSet::Evaluation)
                    .after(regia_physics::PhysicsStep)
                    .before(regia_ai::AiStep),
            )
            .add_systems(
                FixedUpdate,
                (
                    input::kit_input,
                    movement::kit_movement,
                    trigger::kit_triggers,
                    health::kit_touch_damage,
                    pickup::kit_pickups,
                    health::kit_health,
                    timer::kit_timers,
                    game_flow::kit_game_flow,
                )
                    .chain()
                    .in_set(KitStep),
            )
            .add_systems(Update, movement::kit_camera_follow);
        let registry = app
            .world_mut()
            .get_resource_or_init::<BtTaskRegistry>()
            .into_inner();
        tasks::register_kit_tasks(registry);
    }
}

/// The kit components that raise entity events, as (full type path, events) pairs, the first event
/// of each being the one a new rule starts on. The editor's **+ Rule** button reads this list.
#[must_use]
pub fn kit_event_sources() -> [(&'static str, &'static [&'static str]); 5] {
    [
        (
            KitTrigger::type_path(),
            &[events::TRIGGER_ENTER, events::TRIGGER_EXIT],
        ),
        (
            KitMover3d::type_path(),
            &[events::LANDED, events::JUMPED, events::FELL_OUT],
        ),
        (
            KitHealth::type_path(),
            &[events::DIED, events::DAMAGED, events::HEALED],
        ),
        (KitPickup::type_path(), &[events::COLLECTED]),
        (KitInventory::type_path(), &[events::PICKED_UP]),
    ]
}
