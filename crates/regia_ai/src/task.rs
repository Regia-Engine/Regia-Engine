// SPDX-License-Identifier: MPL-2.0
//! Behaviour-tree leaf tasks and the tick context (`docs/specs/22-tier2.md` § T2.2).
//!
//! A leaf task is a [`BtTask`] implementation — the small piece of Rust that does one concrete
//! thing (move to the target, check line of sight, fire). Trees are composed in `.bt.ron` and
//! resolve a leaf by its type path (registered with [`BtTaskRegistration`], derived via
//! `#[derive(BtTask)]`). The tick context hands the task the world, its agent entity and the
//! tick delta.

use regia_app::prelude::*;

use crate::blackboard::Blackboard;

/// The result of ticking a behaviour-tree node.
#[derive(Reflect, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BtStatus {
    /// The node succeeded.
    Success,
    /// The node failed.
    Failure,
    /// The node is still working; tick it again next frame.
    #[default]
    Running,
}

/// A leaf task: the Rust unit of behaviour in a tree.
///
/// Implement `tick` by hand and derive [`BtTaskRegistration`] with `#[derive(BtTask)]` (which
/// also requires `Default`). The task is looked up in a tree definition by its type path.
pub trait BtTask: Send + Sync + 'static {
    /// Runs one tick of the task.
    fn tick(&mut self, ctx: &mut BtContext<'_>) -> BtStatus;

    /// Clears the task's own state so the next `tick` starts a fresh run. The tree calls this when
    /// a `Repeat` starts another iteration and when a `Timeout` or a finished `Parallel` aborts the
    /// subtree. The default does nothing. Blackboard keys a task wrote are not cleared by the
    /// tree; a task that latches state there removes it in its own `reset`.
    fn reset(&mut self, _ctx: &mut BtContext<'_>) {}

    /// The resolved `set` map of a logic-graph action, in key order, handed over before each tick
    /// right after the same values were written into the entity blackboard (spec 102 § 4.3). Trees
    /// never call it. The default ignores it; a configured task that must know which parameters it
    /// got keeps them (the Lua call action passes them to its function as a table).
    fn logic_params(&mut self, _params: &[(String, crate::blackboard::BbValue)]) {}
}

/// The registration the derive macro generates so a tree can construct a leaf from its type path.
pub trait BtTaskRegistration {
    /// Constructs a default instance, boxed as a leaf task.
    fn construct() -> Box<dyn BtTask>
    where
        Self: Sized;
    /// The full type path used to look the task up in a tree definition.
    fn task_type_path() -> &'static str
    where
        Self: Sized;
}

/// The per-tick context handed to a leaf task: the world, the agent entity and the frame delta.
pub struct BtContext<'a> {
    /// The world (exclusive access — trees tick in one system).
    pub world: &'a mut World,
    /// The agent entity the tree is attached to.
    pub entity: Entity,
    /// The simulated time of this tick in seconds (one fixed step when driven by
    /// [`crate::AiPlugin`]).
    pub dt: f32,
}

impl<'a> BtContext<'a> {
    /// Reads the agent's [`Blackboard`].
    pub fn blackboard(&self) -> Option<&Blackboard> {
        self.world.get::<Blackboard>(self.entity)
    }

    /// Mutably reads the agent's [`Blackboard`].
    pub fn blackboard_mut(&mut self) -> Option<Mut<'_, Blackboard>> {
        self.world.get_mut::<Blackboard>(self.entity)
    }

    /// Reads the agent's world position (from its `GlobalTransform`, falling back to the local
    /// `Transform` for an entity that has not been propagated yet). The global transform is
    /// refreshed once per frame; `set_position` updates its translation at once.
    pub fn position(&self) -> Option<regia_core::math::Vec3> {
        if let Some(global) = self.world.get::<regia_scene::GlobalTransform>(self.entity) {
            return Some(global.translation());
        }
        self.world
            .get::<regia_scene::Transform>(self.entity)
            .map(|t| t.translation)
    }

    /// Moves the agent to the world position `position`: the `Transform.translation` is set
    /// through the parent's `GlobalTransform` when the agent has a parent. Returns `false` and
    /// leaves the transform unchanged for a non-finite position or an agent without a `Transform`.
    pub fn set_position(&mut self, position: regia_core::math::Vec3) -> bool {
        if !position.is_finite() {
            return false;
        }
        let parent_global = self
            .world
            .get::<ChildOf>(self.entity)
            .and_then(|p| self.world.get::<regia_scene::GlobalTransform>(p.parent()))
            .map(|g| g.0);
        let local = match parent_global {
            Some(parent) => parent.inverse().transform_point3(position),
            None => position,
        };
        let moved = self
            .world
            .get_mut::<regia_scene::Transform>(self.entity)
            .map(|mut t| t.translation = local)
            .is_some();
        // Keep the global translation in step, so `position` reads the new value before the next
        // transform propagation (rotation and scale are left to propagation).
        if moved && let Some(mut global) = self.world.get_mut::<regia_scene::GlobalTransform>(self.entity) {
            global.0.translation = position.into();
        }
        moved
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_core::math::Vec3;
    use regia_scene::{GlobalTransform, Transform};

    #[test]
    fn position_is_world_space_under_a_parent() {
        let mut world = World::new();
        let parent = world
            .spawn((
                Transform::from_translation(Vec3::new(10.0, 0.0, 0.0)),
                GlobalTransform::IDENTITY * Transform::from_translation(Vec3::new(10.0, 0.0, 0.0)),
            ))
            .id();
        let child = world
            .spawn((
                Transform::from_translation(Vec3::new(1.0, 0.0, 0.0)),
                GlobalTransform::IDENTITY * Transform::from_translation(Vec3::new(11.0, 0.0, 0.0)),
                ChildOf(parent),
            ))
            .id();
        let mut ctx = BtContext {
            world: &mut world,
            entity: child,
            dt: 0.0,
        };
        assert_eq!(ctx.position(), Some(Vec3::new(11.0, 0.0, 0.0)));
        assert!(ctx.set_position(Vec3::new(12.0, 0.0, 0.0)));
        let local = world.get::<Transform>(child).expect("transform").translation;
        assert!(
            (local - Vec3::new(2.0, 0.0, 0.0)).length() < 1e-5,
            "local {local}"
        );
    }

    #[test]
    fn set_position_without_a_parent_writes_the_translation() {
        let mut world = World::new();
        let e = world.spawn(Transform::from_translation(Vec3::ZERO)).id();
        let mut ctx = BtContext {
            world: &mut world,
            entity: e,
            dt: 0.0,
        };
        assert_eq!(ctx.position(), Some(Vec3::ZERO));
        assert!(ctx.set_position(Vec3::new(1.0, 2.0, 3.0)));
        assert_eq!(ctx.position(), Some(Vec3::new(1.0, 2.0, 3.0)));
    }
}

/// What a logic-graph action parameter holds, for the editor's typed inspector field and the
/// `set_action_param` type check (spec 143 § 4.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParamKind {
    /// A whole number (`Literal::Int`).
    Int,
    /// A number (`Literal::Float`; an `Int` is accepted and widened).
    Number,
    /// Free text (`Literal::String`).
    Text,
    /// On or off (`Literal::Bool`).
    Bool,
    /// An entity, bound from a key that holds one (`BbRef("event/other")`, a key a
    /// `scene.resolve_entity` action wrote); no literal fits.
    Entity,
    /// A project asset path (`Literal::String`); [`ParamDoc::asset_kind`] names the asset kind
    /// the picker offers.
    Asset,
    /// A blackboard key path as text (`Literal::String`), such as `local/count`.
    Key,
}

impl ParamKind {
    /// The kind's name as the agent protocol spells it (`int`, `number`, `text`, …).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Int => "int",
            Self::Number => "number",
            Self::Text => "text",
            Self::Bool => "bool",
            Self::Entity => "entity",
            Self::Asset => "asset",
            Self::Key => "key",
        }
    }

    /// Whether a literal of `literal`'s type fits a parameter of this kind.
    #[must_use]
    pub fn accepts(self, literal: &crate::state_tree::Literal) -> bool {
        use crate::state_tree::Literal;
        match self {
            Self::Int => matches!(literal, Literal::Int(_)),
            Self::Number => matches!(literal, Literal::Int(_) | Literal::Float(_)),
            Self::Text | Self::Asset | Self::Key => matches!(literal, Literal::String(_)),
            Self::Bool => matches!(literal, Literal::Bool(_)),
            Self::Entity => false,
        }
    }
}

/// One documented parameter of a logic-graph action.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ParamDoc {
    /// The `set` key (`amount`).
    pub key: String,
    /// What the parameter holds.
    pub kind: ParamKind,
    /// The value a new action starts with; `None` leaves the parameter out (the task's own
    /// default applies, or for `target` the graph's entity).
    pub default: Option<crate::state_tree::Literal>,
    /// One line for the inspector tooltip.
    pub help: String,
    /// For [`ParamKind::Asset`], the asset kind the picker offers (`cue`, `sequence`, `ui`).
    pub asset_kind: Option<String>,
}

impl ParamDoc {
    /// A parameter with no default and no asset kind.
    #[must_use]
    pub fn new(key: impl Into<String>, kind: ParamKind, help: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            kind,
            default: None,
            help: help.into(),
            asset_kind: None,
        }
    }

    /// The same parameter with a default value.
    #[must_use]
    pub fn with_default(mut self, default: crate::state_tree::Literal) -> Self {
        self.default = Some(default);
        self
    }

    /// The same parameter picking assets of `kind`.
    #[must_use]
    pub fn with_asset_kind(mut self, kind: impl Into<String>) -> Self {
        self.asset_kind = Some(kind.into());
        self
    }
}

/// The documentation of a logic-graph action task (spec 143 § 4.3): the palette groups by
/// `category` and shows `label`, the inspector draws one typed field per [`ParamDoc`], and rule
/// sentences read `label`. Register with [`crate::BtTaskRegistry::register_doc`].
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TaskDoc {
    /// The palette group (`Game flow`, `Audio`).
    pub category: String,
    /// The name people read (`Add score`).
    pub label: String,
    /// One line for the palette tooltip.
    pub summary: String,
    /// The documented parameters, in inspector order.
    pub params: Vec<ParamDoc>,
    /// A presentation task (spec 102 § 8): registering the doc also marks the path presentation.
    pub presentation: bool,
    /// How `regia logic eject` writes an action of this task (spec 143 § 4.5); `None` keeps the task
    /// and ticks it ([`TaskEject::ByPath`] says the same on purpose). Declared in code only: it is
    /// not part of the doc's serialized form, so loaded data can never name a function to call.
    #[serde(skip)]
    pub eject: Option<TaskEject>,
}

/// How an action of a task is written when its logic graph is ejected to Rust (spec 143 § 4.5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskEject {
    /// The ejected step keeps the task instance and ticks it, as the graph did: a task that runs
    /// over several ticks or keeps state between runs.
    ByPath,
    /// The ejected step calls a function in place of the task.
    Call(EjectCall),
}

/// The function an ejected action calls in place of ticking its task. The step first fills the
/// action's parameters and copies them onto the entity blackboard (as a task run does), then makes
/// each argument with its conversion, then calls `function(world, arguments...)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EjectCall {
    /// The Rust path of the function (`regia_kit::api::damage`). Its first parameter is the world
    /// (`&mut World`); one parameter per entry of `args` follows, in order.
    pub function: String,
    /// The arguments after the world.
    pub args: Vec<EjectArg>,
    /// What the function returns, which decides the action's status.
    pub result: EjectResult,
}

impl EjectCall {
    /// A call of `function` with the world alone.
    #[must_use]
    pub fn new(function: impl Into<String>, result: EjectResult) -> Self {
        Self {
            function: function.into(),
            args: Vec::new(),
            result,
        }
    }

    fn push(mut self, convert: impl Into<String>, required: bool, by_ref: bool) -> Self {
        self.args.push(EjectArg {
            convert: convert.into(),
            required,
            by_ref,
        });
        self
    }

    /// The same call with one more argument, made by the conversion at the path `convert`
    /// (`fn(&LogicStep<'_>) -> T`).
    #[must_use]
    pub fn arg(self, convert: impl Into<String>) -> Self {
        self.push(convert, false, false)
    }

    /// The same call with one more argument that the function takes by reference (`&T`, as a
    /// `String` is taken for a `&str`).
    #[must_use]
    pub fn arg_ref(self, convert: impl Into<String>) -> Self {
        self.push(convert, false, true)
    }

    /// The same call with one more argument that must be present: the conversion is
    /// `fn(&LogicStep<'_>) -> Option<T>`, and `None` fails the action before the call.
    #[must_use]
    pub fn required(self, convert: impl Into<String>) -> Self {
        self.push(convert, true, false)
    }

    /// [`EjectCall::required`] for an argument the function takes by reference.
    #[must_use]
    pub fn required_ref(self, convert: impl Into<String>) -> Self {
        self.push(convert, true, true)
    }
}

/// One argument of an [`EjectCall`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EjectArg {
    /// The Rust path of the conversion that makes the argument from the step
    /// (`regia_kit::eject::target`).
    pub convert: String,
    /// The conversion returns an `Option`; `None` fails the action before the call.
    pub required: bool,
    /// The function takes the argument by shared reference.
    pub by_ref: bool,
}

/// What the function of an [`EjectCall`] returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EjectResult {
    /// A `bool`: `true` is `Success`, `false` is `Failure`.
    Bool,
    /// An `Option`: `Some` is `Success`, `None` is `Failure`.
    Some,
    /// Nothing the action reads: the action succeeds once the call returns.
    Done,
}

impl TaskDoc {
    /// A sim task's doc with no parameters.
    #[must_use]
    pub fn new(category: impl Into<String>, label: impl Into<String>, summary: impl Into<String>) -> Self {
        Self {
            category: category.into(),
            label: label.into(),
            summary: summary.into(),
            params: Vec::new(),
            presentation: false,
            eject: None,
        }
    }

    /// The same doc with one more parameter.
    #[must_use]
    pub fn param(mut self, param: ParamDoc) -> Self {
        self.params.push(param);
        self
    }

    /// The same doc marked presentation.
    #[must_use]
    pub fn presentation(mut self) -> Self {
        self.presentation = true;
        self
    }

    /// The same doc whose task ejects as a call of `call` (spec 143 § 4.5).
    #[must_use]
    pub fn eject_call(mut self, call: EjectCall) -> Self {
        self.eject = Some(TaskEject::Call(call));
        self
    }

    /// The same doc whose task is marked as ejecting by path: the ejected step keeps the task and
    /// ticks it.
    #[must_use]
    pub fn eject_by_path(mut self) -> Self {
        self.eject = Some(TaskEject::ByPath);
        self
    }

    /// The parameter documented under `key`.
    #[must_use]
    pub fn param_doc(&self, key: &str) -> Option<&ParamDoc> {
        self.params.iter().find(|p| p.key == key)
    }
}
