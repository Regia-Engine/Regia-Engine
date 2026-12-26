// SPDX-License-Identifier: MPL-2.0
//! The `kit::` logic-graph actions (spec 143 § 4.2): one registered [`BtTask`] with a [`TaskDoc`]
//! per action, each calling the [`crate::api`] function of the same name.
//!
//! Every action takes an optional `target` entity (default: the graph's own entity), so a rule on
//! `trigger_enter` acts on the entrant with `target: BbRef("event/other")`. Positions are given as
//! `to` (a `Vec3` value, or an entity whose position is used) or as `x`, `y`, `z` numbers. All are
//! sim actions: they run on the authority only, step on the fixed step, and draw no random numbers.
//! `kit::Wait` and `kit::MoveTo` keep running across steps; they make no progress while the kit is
//! paused.

use regia_ai::state_tree::Literal;
use regia_ai::{
    BbValue, BtContext, BtStatus, BtTask, BtTaskRegistry, EjectCall, EjectResult, ParamDoc, ParamKind,
    TaskDoc,
};
use regia_core::math::Vec3;
use regia_ecs::prelude::*;
use regia_scene::Transform;

use crate::api;

/// The parameters a kit action reads, refilled before each tick without allocating once the text
/// buffers have grown.
#[derive(Debug, Default)]
struct KitArgs {
    target: Option<Entity>,
    source: Option<Entity>,
    to_entity: Option<Entity>,
    to: Option<Vec3>,
    x: Option<f32>,
    y: Option<f32>,
    z: Option<f32>,
    enabled: Option<bool>,
    paused: Option<bool>,
    amount: Option<f32>,
    value: Option<f32>,
    speed: Option<f32>,
    seconds: Option<f32>,
    item: String,
    key: String,
}

pub(crate) fn number(v: &BbValue) -> Option<f32> {
    match v {
        BbValue::Float(f) => Some(*f),
        BbValue::Int(i) => Some(*i as f32),
        _ => None,
    }
}

pub(crate) fn entity(v: &BbValue) -> Option<Entity> {
    match v {
        BbValue::Entity(bits) => Entity::try_from_bits(*bits),
        _ => None,
    }
}

pub(crate) fn flag(v: &BbValue) -> Option<bool> {
    match v {
        BbValue::Bool(b) => Some(*b),
        BbValue::Int(i) => Some(*i != 0),
        _ => None,
    }
}

fn text(out: &mut String, v: &BbValue) {
    out.clear();
    if let BbValue::String(s) = v {
        out.push_str(s);
    }
}

impl KitArgs {
    fn read(&mut self, params: &[(String, BbValue)]) {
        // Keep the text buffers so a refill reuses their capacity.
        let (mut item, mut key) = (std::mem::take(&mut self.item), std::mem::take(&mut self.key));
        item.clear();
        key.clear();
        *self = Self {
            item,
            key,
            ..Self::default()
        };
        for (k, v) in params {
            match k.as_str() {
                "target" => self.target = entity(v),
                "source" => self.source = entity(v),
                "to" => match v {
                    BbValue::Vec3(p) => self.to = Some(*p),
                    other => self.to_entity = entity(other),
                },
                "x" => self.x = number(v),
                "y" => self.y = number(v),
                "z" => self.z = number(v),
                "enabled" => self.enabled = flag(v),
                "paused" => self.paused = flag(v),
                "amount" => self.amount = number(v),
                "value" => self.value = number(v),
                "speed" => self.speed = number(v),
                "seconds" => self.seconds = number(v),
                "item" => text(&mut self.item, v),
                "key" => text(&mut self.key, v),
                _ => {}
            }
        }
    }

    fn target(&self, ctx: &BtContext<'_>) -> Entity {
        self.target.unwrap_or(ctx.entity)
    }

    /// The position `to` (or `x`, `y`, `z`) names; `None` when none was given or the entity is gone.
    fn point(&self, world: &World) -> Option<Vec3> {
        if let Some(p) = self.to {
            return Some(p);
        }
        if let Some(e) = self.to_entity {
            return world.get::<Transform>(e).map(|t| t.translation);
        }
        if self.x.is_none() && self.y.is_none() && self.z.is_none() {
            return None;
        }
        Some(Vec3::new(
            self.x.unwrap_or(0.0),
            self.y.unwrap_or(0.0),
            self.z.unwrap_or(0.0),
        ))
    }
}

fn status(ok: bool) -> BtStatus {
    if ok { BtStatus::Success } else { BtStatus::Failure }
}

/// Declares a kit action: a task struct holding [`KitArgs`] and its tick.
macro_rules! kit_task {
    ($(#[$doc:meta])* $name:ident, |$args:ident, $ctx:ident| $body:expr) => {
        $(#[$doc])*
        #[derive(Debug, Default)]
        pub struct $name {
            args: KitArgs,
        }

        impl BtTask for $name {
            fn logic_params(&mut self, params: &[(String, BbValue)]) {
                self.args.read(params);
            }

            fn tick(&mut self, $ctx: &mut BtContext<'_>) -> BtStatus {
                let _span = tracing::trace_span!("kit.task").entered();
                let $args = &self.args;
                $body
            }
        }
    };
}

kit_task!(
    /// `kit::SetInputEnabled { enabled, target? }`.
    SetInputEnabled,
    |a, ctx| {
        let target = a.target(ctx);
        status(api::set_input_enabled(ctx.world, target, a.enabled.unwrap_or(true)))
    }
);

kit_task!(
    /// `kit::SetMoveEnabled { enabled, target? }`.
    SetMoveEnabled,
    |a, ctx| {
        let target = a.target(ctx);
        status(api::set_move_enabled(ctx.world, target, a.enabled.unwrap_or(true)))
    }
);

kit_task!(
    /// `kit::SetSpeed { speed, target? }`.
    SetSpeed,
    |a, ctx| {
        let target = a.target(ctx);
        match a.speed {
            Some(speed) => status(api::set_speed(ctx.world, target, speed)),
            None => BtStatus::Failure,
        }
    }
);

kit_task!(
    /// `kit::Teleport { to | x, y, z, target? }`.
    Teleport,
    |a, ctx| {
        let target = a.target(ctx);
        match a.point(ctx.world) {
            Some(to) => status(api::teleport(ctx.world, target, to)),
            None => BtStatus::Failure,
        }
    }
);

kit_task!(
    /// `kit::Launch { x, y, z, target? }`: adds that velocity.
    Launch,
    |a, ctx| {
        let target = a.target(ctx);
        let v = a.to.unwrap_or(Vec3::new(
            a.x.unwrap_or(0.0),
            a.y.unwrap_or(0.0),
            a.z.unwrap_or(0.0),
        ));
        status(api::launch(ctx.world, target, v))
    }
);

kit_task!(
    /// `kit::FacePoint { to | x, y, z, target? }`.
    FacePoint,
    |a, ctx| {
        let target = a.target(ctx);
        match a.point(ctx.world) {
            Some(to) => status(api::face_point(ctx.world, target, to)),
            None => BtStatus::Failure,
        }
    }
);

kit_task!(
    /// `kit::SetTriggerEnabled { enabled, target? }`.
    SetTriggerEnabled,
    |a, ctx| {
        let target = a.target(ctx);
        status(api::set_trigger_enabled(ctx.world, target, a.enabled.unwrap_or(true)))
    }
);

kit_task!(
    /// `kit::Damage { amount, target?, source? }` (source defaults to the graph's entity).
    Damage,
    |a, ctx| {
        let target = a.target(ctx);
        let source = Some(a.source.unwrap_or(ctx.entity));
        status(api::damage(ctx.world, target, a.amount.unwrap_or(0.0), source))
    }
);

kit_task!(
    /// `kit::Heal { amount, target? }`.
    Heal,
    |a, ctx| {
        let target = a.target(ctx);
        status(api::heal(ctx.world, target, a.amount.unwrap_or(0.0)))
    }
);

kit_task!(
    /// `kit::SetHealth { value, target? }`.
    SetHealth,
    |a, ctx| {
        let target = a.target(ctx);
        match a.value {
            Some(v) => status(api::set_health(ctx.world, target, v)),
            None => BtStatus::Failure,
        }
    }
);

kit_task!(
    /// `kit::Kill { target?, source? }`.
    Kill,
    |a, ctx| {
        let target = a.target(ctx);
        let source = Some(a.source.unwrap_or(ctx.entity));
        status(api::kill(ctx.world, target, source))
    }
);

kit_task!(
    /// `kit::GiveItem { item, amount, target? }`.
    GiveItem,
    |a, ctx| {
        let target = a.target(ctx);
        let amount = a.amount.map_or(1, |n| n as i64);
        status(!a.item.is_empty() && api::give_item(ctx.world, target, &a.item, amount).is_some())
    }
);

kit_task!(
    /// `kit::TakeItem { item, amount, target? }`: fails when fewer are held.
    TakeItem,
    |a, ctx| {
        let target = a.target(ctx);
        let amount = a.amount.map_or(1, |n| n as i64);
        status(api::take_item(ctx.world, target, &a.item, amount).is_some())
    }
);

kit_task!(
    /// `kit::StartCountdown { key, seconds, target? }` (the target gets `timer_done`).
    StartCountdown,
    |a, ctx| {
        let owner = a.target(ctx);
        if a.key.is_empty() {
            return BtStatus::Failure;
        }
        api::start_countdown(ctx.world, owner, &a.key, a.seconds.unwrap_or(0.0));
        BtStatus::Success
    }
);

kit_task!(
    /// `kit::StopCountdown { key }`.
    StopCountdown,
    |a, ctx| status(api::stop_countdown(ctx.world, &a.key))
);

kit_task!(
    /// `kit::AddScore { amount }`.
    AddScore,
    |a, ctx| {
        api::add_score(ctx.world, a.amount.map_or(1, |n| n as i64));
        BtStatus::Success
    }
);

kit_task!(
    /// `kit::AddLives { amount }`.
    AddLives,
    |a, ctx| {
        api::add_lives(ctx.world, a.amount.map_or(1, |n| n as i64));
        BtStatus::Success
    }
);

kit_task!(
    /// `kit::Win`.
    Win,
    |_a, ctx| status(api::win(ctx.world))
);

kit_task!(
    /// `kit::Lose`.
    Lose,
    |_a, ctx| status(api::lose(ctx.world))
);

kit_task!(
    /// `kit::Pause { paused }` (default on).
    Pause,
    |a, ctx| {
        api::pause(ctx.world, a.paused.unwrap_or(true));
        BtStatus::Success
    }
);

/// `kit::Wait { seconds }`: keeps running until that many seconds of fixed steps have passed.
#[derive(Debug, Default)]
pub struct Wait {
    args: KitArgs,
    elapsed: f32,
}

impl BtTask for Wait {
    fn logic_params(&mut self, params: &[(String, BbValue)]) {
        self.args.read(params);
    }

    fn reset(&mut self, _ctx: &mut BtContext<'_>) {
        self.elapsed = 0.0;
    }

    fn tick(&mut self, ctx: &mut BtContext<'_>) -> BtStatus {
        let _span = tracing::trace_span!("kit.task").entered();
        if !crate::game_flow::paused(ctx.world) {
            self.elapsed += ctx.dt;
        }
        // A step's worth of slack so float sums of the step land on the boundary.
        let goal = self.args.seconds.unwrap_or(0.0) - ctx.dt * 1e-3;
        if self.elapsed >= goal {
            BtStatus::Success
        } else {
            BtStatus::Running
        }
    }
}

/// `kit::MoveTo { to | x, y, z, speed?, target? }`: keeps running until the target arrives.
#[derive(Debug, Default)]
pub struct MoveTo {
    args: KitArgs,
}

/// The speed `kit::MoveTo` uses without `speed`: the mover's own, else this many meters per second.
pub const DEFAULT_MOVE_SPEED: f32 = 5.0;

impl BtTask for MoveTo {
    fn logic_params(&mut self, params: &[(String, BbValue)]) {
        self.args.read(params);
    }

    fn tick(&mut self, ctx: &mut BtContext<'_>) -> BtStatus {
        let _span = tracing::trace_span!("kit.task").entered();
        let target = self.args.target(ctx);
        let Some(to) = self.args.point(ctx.world) else {
            return BtStatus::Failure;
        };
        if crate::game_flow::paused(ctx.world) {
            return BtStatus::Running;
        }
        let speed = self.args.speed.unwrap_or_else(|| {
            ctx.world
                .get::<crate::KitMover3d>(target)
                .map_or(DEFAULT_MOVE_SPEED, |m| m.speed)
        });
        match api::move_toward(ctx.world, target, to, speed, ctx.dt) {
            Some(true) => BtStatus::Success,
            Some(false) => BtStatus::Running,
            None => BtStatus::Failure,
        }
    }
}

/// `kit::SetInputEnabled`.
pub const SET_INPUT_ENABLED: &str = "kit::SetInputEnabled";
/// `kit::SetMoveEnabled`.
pub const SET_MOVE_ENABLED: &str = "kit::SetMoveEnabled";
/// `kit::SetSpeed`.
pub const SET_SPEED: &str = "kit::SetSpeed";
/// `kit::Teleport`.
pub const TELEPORT: &str = "kit::Teleport";
/// `kit::Launch`.
pub const LAUNCH: &str = "kit::Launch";
/// `kit::MoveTo`.
pub const MOVE_TO: &str = "kit::MoveTo";
/// `kit::FacePoint`.
pub const FACE_POINT: &str = "kit::FacePoint";
/// `kit::SetTriggerEnabled`.
pub const SET_TRIGGER_ENABLED: &str = "kit::SetTriggerEnabled";
/// `kit::Damage`.
pub const DAMAGE: &str = "kit::Damage";
/// `kit::Heal`.
pub const HEAL: &str = "kit::Heal";
/// `kit::SetHealth`.
pub const SET_HEALTH: &str = "kit::SetHealth";
/// `kit::Kill`.
pub const KILL: &str = "kit::Kill";
/// `kit::GiveItem`.
pub const GIVE_ITEM: &str = "kit::GiveItem";
/// `kit::TakeItem`.
pub const TAKE_ITEM: &str = "kit::TakeItem";
/// `kit::Wait`.
pub const WAIT: &str = "kit::Wait";
/// `kit::StartCountdown`.
pub const START_COUNTDOWN: &str = "kit::StartCountdown";
/// `kit::StopCountdown`.
pub const STOP_COUNTDOWN: &str = "kit::StopCountdown";
/// `kit::AddScore`.
pub const ADD_SCORE: &str = "kit::AddScore";
/// `kit::AddLives`.
pub const ADD_LIVES: &str = "kit::AddLives";
/// `kit::Win`.
pub const WIN: &str = "kit::Win";
/// `kit::Lose`.
pub const LOSE: &str = "kit::Lose";
/// `kit::Pause`.
pub const PAUSE: &str = "kit::Pause";

/// Every kit action path, in the order the agent guide lists them.
pub const KIT_TASKS: [&str; 22] = [
    SET_INPUT_ENABLED,
    SET_MOVE_ENABLED,
    SET_SPEED,
    TELEPORT,
    LAUNCH,
    MOVE_TO,
    FACE_POINT,
    SET_TRIGGER_ENABLED,
    DAMAGE,
    HEAL,
    SET_HEALTH,
    KILL,
    GIVE_ITEM,
    TAKE_ITEM,
    WAIT,
    START_COUNTDOWN,
    STOP_COUNTDOWN,
    ADD_SCORE,
    ADD_LIVES,
    WIN,
    LOSE,
    PAUSE,
];

fn target_param() -> ParamDoc {
    ParamDoc::new(
        "target",
        ParamKind::Entity,
        "The entity acted on (default: this graph's entity).",
    )
}

fn enabled_param() -> ParamDoc {
    ParamDoc::new("enabled", ParamKind::Bool, "On or off.").with_default(Literal::Bool(true))
}

fn point_params(doc: TaskDoc) -> TaskDoc {
    doc.param(ParamDoc::new(
        "to",
        ParamKind::Entity,
        "The point: a position value, or an entity whose position is used.",
    ))
    .param(
        ParamDoc::new("x", ParamKind::Number, "X, when `to` is not set.").with_default(Literal::Float(0.0)),
    )
    .param(
        ParamDoc::new("y", ParamKind::Number, "Y, when `to` is not set.").with_default(Literal::Float(0.0)),
    )
    .param(
        ParamDoc::new("z", ParamKind::Number, "Z, when `to` is not set.").with_default(Literal::Float(0.0)),
    )
}

/// The eject descriptor of a kit action (spec 143 § 4.5): a call of the [`crate::api`] function
/// `name`.
fn call(name: &str, result: EjectResult) -> EjectCall {
    EjectCall::new(format!("regia_kit::api::{name}"), result)
}

/// The path of the [`crate::eject`] conversion `name`.
fn conv(name: &str) -> String {
    format!("regia_kit::eject::{name}")
}

/// Registers every kit action and its doc (what [`crate::KitPlugin`] does). Each doc says how the
/// action ejects to Rust: as a call of its [`crate::api`] function, or by path for the two actions
/// that run over several steps.
pub fn register_kit_tasks(registry: &mut BtTaskRegistry) {
    const INPUT: &str = "Kit: input";
    const MOVE: &str = "Kit: movement";
    const TRIGGER: &str = "Kit: triggers";
    const HEALTH: &str = "Kit: health";
    const ITEMS: &str = "Kit: pickups";
    const TIME: &str = "Kit: timers";
    const FLOW: &str = "Kit: game flow";

    registry.register_factory(SET_INPUT_ENABLED, || Box::new(SetInputEnabled::default()));
    registry.register_doc(
        SET_INPUT_ENABLED,
        TaskDoc::new(INPUT, "Set input enabled", "Turns a player's input on or off.")
            .param(enabled_param())
            .param(target_param())
            .eject_call(
                call("set_input_enabled", EjectResult::Bool)
                    .arg(conv("target"))
                    .arg(conv("enabled")),
            ),
    );

    registry.register_factory(SET_MOVE_ENABLED, || Box::new(SetMoveEnabled::default()));
    registry.register_doc(
        SET_MOVE_ENABLED,
        TaskDoc::new(
            MOVE,
            "Set move enabled",
            "Turns a mover's movement input on or off.",
        )
        .param(enabled_param())
        .param(target_param())
        .eject_call(
            call("set_move_enabled", EjectResult::Bool)
                .arg(conv("target"))
                .arg(conv("enabled")),
        ),
    );

    registry.register_factory(SET_SPEED, || Box::new(SetSpeed::default()));
    registry.register_doc(
        SET_SPEED,
        TaskDoc::new(MOVE, "Set speed", "Sets a mover's speed in meters per second.")
            .param(
                ParamDoc::new("speed", ParamKind::Number, "Meters per second.")
                    .with_default(Literal::Float(5.0)),
            )
            .param(target_param())
            .eject_call(
                call("set_speed", EjectResult::Bool)
                    .arg(conv("target"))
                    .required(conv("speed")),
            ),
    );

    registry.register_factory(TELEPORT, || Box::new(Teleport::default()));
    registry.register_doc(
        TELEPORT,
        point_params(TaskDoc::new(
            MOVE,
            "Teleport",
            "Moves an entity to a point at once.",
        ))
        .param(target_param())
        .eject_call(
            call("teleport", EjectResult::Bool)
                .arg(conv("target"))
                .required(conv("point")),
        ),
    );

    registry.register_factory(LAUNCH, || Box::new(Launch::default()));
    registry.register_doc(
        LAUNCH,
        TaskDoc::new(
            MOVE,
            "Launch",
            "Adds a velocity to a mover (a jump pad, a knockback).",
        )
        .param(ParamDoc::new("x", ParamKind::Number, "Velocity X.").with_default(Literal::Float(0.0)))
        .param(ParamDoc::new("y", ParamKind::Number, "Velocity Y.").with_default(Literal::Float(10.0)))
        .param(ParamDoc::new("z", ParamKind::Number, "Velocity Z.").with_default(Literal::Float(0.0)))
        .param(target_param())
        .eject_call(
            call("launch", EjectResult::Bool)
                .arg(conv("target"))
                .arg(conv("velocity")),
        ),
    );

    registry.register_factory(MOVE_TO, || Box::new(MoveTo::default()));
    registry.register_doc(
        MOVE_TO,
        point_params(TaskDoc::new(
            MOVE,
            "Move to",
            "Moves an entity toward a point until it arrives.",
        ))
        .param(ParamDoc::new(
            "speed",
            ParamKind::Number,
            "Meters per second (default: the mover's speed).",
        ))
        .param(target_param())
        .eject_by_path(),
    );

    registry.register_factory(FACE_POINT, || Box::new(FacePoint::default()));
    registry.register_doc(
        FACE_POINT,
        point_params(TaskDoc::new(
            MOVE,
            "Face point",
            "Turns an entity to face a point.",
        ))
        .param(target_param())
        .eject_call(
            call("face_point", EjectResult::Bool)
                .arg(conv("target"))
                .required(conv("point")),
        ),
    );

    registry.register_factory(SET_TRIGGER_ENABLED, || Box::new(SetTriggerEnabled::default()));
    registry.register_doc(
        SET_TRIGGER_ENABLED,
        TaskDoc::new(
            TRIGGER,
            "Set trigger enabled",
            "Turns a trigger volume on or off.",
        )
        .param(enabled_param())
        .param(target_param())
        .eject_call(
            call("set_trigger_enabled", EjectResult::Bool)
                .arg(conv("target"))
                .arg(conv("enabled")),
        ),
    );

    registry.register_factory(DAMAGE, || Box::new(Damage::default()));
    registry.register_doc(
        DAMAGE,
        TaskDoc::new(HEALTH, "Damage", "Takes health from an entity.")
            .param(
                ParamDoc::new("amount", ParamKind::Number, "Health taken.")
                    .with_default(Literal::Float(10.0)),
            )
            .param(target_param())
            .param(ParamDoc::new(
                "source",
                ParamKind::Entity,
                "Who dealt it (default: this graph's entity).",
            ))
            .eject_call(
                call("damage", EjectResult::Bool)
                    .arg(conv("target"))
                    .arg(conv("amount"))
                    .arg(conv("source")),
            ),
    );

    registry.register_factory(HEAL, || Box::new(Heal::default()));
    registry.register_doc(
        HEAL,
        TaskDoc::new(HEALTH, "Heal", "Gives health back, up to the maximum.")
            .param(
                ParamDoc::new("amount", ParamKind::Number, "Health given.")
                    .with_default(Literal::Float(10.0)),
            )
            .param(target_param())
            .eject_call(
                call("heal", EjectResult::Bool)
                    .arg(conv("target"))
                    .arg(conv("amount")),
            ),
    );

    registry.register_factory(SET_HEALTH, || Box::new(SetHealth::default()));
    registry.register_doc(
        SET_HEALTH,
        TaskDoc::new(HEALTH, "Set health", "Sets an entity's health.")
            .param(
                ParamDoc::new("value", ParamKind::Number, "The new health.")
                    .with_default(Literal::Float(100.0)),
            )
            .param(target_param())
            .eject_call(
                call("set_health", EjectResult::Bool)
                    .arg(conv("target"))
                    .required(conv("value")),
            ),
    );

    registry.register_factory(KILL, || Box::new(Kill::default()));
    registry.register_doc(
        KILL,
        TaskDoc::new(HEALTH, "Kill", "Sets health to zero, ignoring invulnerability.")
            .param(target_param())
            .param(ParamDoc::new(
                "source",
                ParamKind::Entity,
                "Who did it (default: this graph's entity).",
            ))
            .eject_call(
                call("kill", EjectResult::Bool)
                    .arg(conv("target"))
                    .arg(conv("source")),
            ),
    );

    registry.register_factory(GIVE_ITEM, || Box::new(GiveItem::default()));
    registry.register_doc(
        GIVE_ITEM,
        TaskDoc::new(ITEMS, "Give item", "Adds items to an entity's inventory.")
            .param(
                ParamDoc::new("item", ParamKind::Text, "The item name.")
                    .with_default(Literal::String("coin".into())),
            )
            .param(ParamDoc::new("amount", ParamKind::Int, "How many.").with_default(Literal::Int(1)))
            .param(target_param())
            .eject_call(
                call("give_item", EjectResult::Some)
                    .arg(conv("target"))
                    .required_ref(conv("item_named"))
                    .arg(conv("count")),
            ),
    );

    registry.register_factory(TAKE_ITEM, || Box::new(TakeItem::default()));
    registry.register_doc(
        TAKE_ITEM,
        TaskDoc::new(
            ITEMS,
            "Take item",
            "Removes items from an inventory; fails when it holds fewer.",
        )
        .param(
            ParamDoc::new("item", ParamKind::Text, "The item name.")
                .with_default(Literal::String("coin".into())),
        )
        .param(ParamDoc::new("amount", ParamKind::Int, "How many.").with_default(Literal::Int(1)))
        .param(target_param())
        .eject_call(
            call("take_item", EjectResult::Some)
                .arg(conv("target"))
                .arg_ref(conv("item"))
                .arg(conv("count")),
        ),
    );

    registry.register_factory(WAIT, || Box::new(Wait::default()));
    registry.register_doc(
        WAIT,
        TaskDoc::new(TIME, "Wait", "Waits before the next action runs.")
            .param(
                ParamDoc::new("seconds", ParamKind::Number, "Seconds to wait.")
                    .with_default(Literal::Float(1.0)),
            )
            .eject_by_path(),
    );

    registry.register_factory(START_COUNTDOWN, || Box::new(StartCountdown::default()));
    registry.register_doc(
        START_COUNTDOWN,
        TaskDoc::new(
            TIME,
            "Start countdown",
            "Starts a countdown on the game board; raises timer_done at zero.",
        )
        .param(
            ParamDoc::new("key", ParamKind::Text, "The countdown's name on the game board.")
                .with_default(Literal::String("timer".into())),
        )
        .param(
            ParamDoc::new("seconds", ParamKind::Number, "Seconds to count down.")
                .with_default(Literal::Float(10.0)),
        )
        .param(target_param())
        .eject_call(
            call("start_countdown", EjectResult::Done)
                .arg(conv("target"))
                .required_ref(conv("key_named"))
                .arg(conv("seconds")),
        ),
    );

    registry.register_factory(STOP_COUNTDOWN, || Box::new(StopCountdown::default()));
    registry.register_doc(
        STOP_COUNTDOWN,
        TaskDoc::new(
            TIME,
            "Stop countdown",
            "Ends a countdown without raising timer_done.",
        )
        .param(
            ParamDoc::new("key", ParamKind::Text, "The countdown's name.")
                .with_default(Literal::String("timer".into())),
        )
        .eject_call(call("stop_countdown", EjectResult::Bool).arg_ref(conv("key"))),
    );

    registry.register_factory(ADD_SCORE, || Box::new(AddScore::default()));
    registry.register_doc(
        ADD_SCORE,
        TaskDoc::new(FLOW, "Add score", "Adds to the score.")
            .param(
                ParamDoc::new("amount", ParamKind::Int, "Points (may be negative).")
                    .with_default(Literal::Int(1)),
            )
            .eject_call(call("add_score", EjectResult::Done).arg(conv("count"))),
    );

    registry.register_factory(ADD_LIVES, || Box::new(AddLives::default()));
    registry.register_doc(
        ADD_LIVES,
        TaskDoc::new(
            FLOW,
            "Add lives",
            "Adds to the lives; reaching zero loses the game.",
        )
        .param(
            ParamDoc::new("amount", ParamKind::Int, "Lives (may be negative).").with_default(Literal::Int(1)),
        )
        .eject_call(call("add_lives", EjectResult::Done).arg(conv("count"))),
    );

    registry.register_factory(WIN, || Box::new(Win::default()));
    registry.register_doc(
        WIN,
        TaskDoc::new(FLOW, "Win", "Wins the game and raises game_won.")
            .eject_call(call("win", EjectResult::Bool)),
    );

    registry.register_factory(LOSE, || Box::new(Lose::default()));
    registry.register_doc(
        LOSE,
        TaskDoc::new(FLOW, "Lose", "Loses the game and raises game_lost.")
            .eject_call(call("lose", EjectResult::Bool)),
    );

    registry.register_factory(PAUSE, || Box::new(Pause::default()));
    registry.register_doc(
        PAUSE,
        TaskDoc::new(FLOW, "Pause", "Pauses or resumes the kit's systems.")
            .param(
                ParamDoc::new("paused", ParamKind::Bool, "Paused or running.")
                    .with_default(Literal::Bool(true)),
            )
            .eject_call(call("pause", EjectResult::Done).arg(conv("paused"))),
    );
}
