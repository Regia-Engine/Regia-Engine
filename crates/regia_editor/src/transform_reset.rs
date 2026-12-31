// SPDX-License-Identifier: MPL-2.0
//! Reset the selection's position, rotation or scale (ADR-12771, `book/agents/viewport-tools.md`):
//! the three bindable palette commands `transform.reset_position`, `transform.reset_rotation` and
//! `transform.reset_scale`, and the agent method `editor.reset_transform`.
//!
//! A reset writes the identity part of each top-level selected entity's own `Transform`, which
//! is in its parent's space: position (0, 0, 0), no rotation, scale (1, 1, 1). A child selected
//! with its ancestor follows the ancestor and is not reset itself. Locked entities are skipped.
//! Each reset is one undo entry that never merges with the next one.

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_core::math::{Quat, Vec3};
use regia_ecs::prelude::*;
use regia_scene::prelude::Transform;
use serde_json::{Value, json};

use crate::command::{CommandGroup, EditorCommand, SetTransform, UndoStack};
use crate::viewport_agent::Handler;

/// The palette commands of this module.
pub const COMMAND_IDS: &[&str] = &[
    "transform.reset_position",
    "transform.reset_rotation",
    "transform.reset_scale",
];

/// Which part of the transform a reset writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetPart {
    /// Translation to zero.
    Position,
    /// Rotation to none.
    Rotation,
    /// Scale to one.
    Scale,
}

impl ResetPart {
    /// Every part.
    pub const ALL: [Self; 3] = [Self::Position, Self::Rotation, Self::Scale];

    /// The protocol name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Position => "position",
            Self::Rotation => "rotation",
            Self::Scale => "scale",
        }
    }

    /// Parses a protocol name.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.name() == name)
    }

    /// The palette command of this part.
    #[must_use]
    pub fn command_id(self) -> &'static str {
        match self {
            Self::Position => "transform.reset_position",
            Self::Rotation => "transform.reset_rotation",
            Self::Scale => "transform.reset_scale",
        }
    }

    /// The part of a palette command id.
    #[must_use]
    pub fn of_command(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.command_id() == id)
    }

    /// The undo entry's label.
    #[must_use]
    pub fn label(self) -> String {
        match self {
            Self::Position => tr!("ed-transform-reset-reset-position", "Reset position"),
            Self::Rotation => tr!("ed-transform-reset-reset-rotation", "Reset rotation"),
            Self::Scale => tr!("ed-transform-reset-reset-scale", "Reset scale"),
        }
    }

    /// `transform` with this part set to identity.
    #[must_use]
    pub fn reset(self, mut transform: Transform) -> Transform {
        match self {
            Self::Position => transform.translation = Vec3::ZERO,
            Self::Rotation => transform.rotation = Quat::IDENTITY,
            Self::Scale => transform.scale = Vec3::ONE,
        }
        transform
    }
}

/// Why a reset did nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetError {
    /// Nothing is selected.
    NothingSelected,
    /// No top-level selected entity has a transform that is not locked.
    NoTransform,
}

impl ResetError {
    /// The agent error code.
    #[must_use]
    pub fn code(self) -> &'static str {
        match self {
            Self::NothingSelected => "nothing_selected",
            Self::NoTransform => "no_transform",
        }
    }

    /// The status line text.
    #[must_use]
    pub fn message(self) -> String {
        match self {
            Self::NothingSelected => tr!("ed-transform-reset-nothing-selected", "Nothing is selected"),
            Self::NoTransform => tr!(
                "ed-transform-reset-no-unlocked-transform",
                "No selected entity has an unlocked transform"
            ),
        }
    }
}

/// Resets `part` of every top-level selected entity as one undo entry. Returns the entities
/// written (those whose part was already identity are counted too: the entry is still one step).
///
/// # Errors
///
/// [`ResetError::NothingSelected`], or [`ResetError::NoTransform`] when no top-level selected
/// entity has an unlocked `Transform`; the world and the undo stack are unchanged then.
pub fn reset_selection(world: &mut World, part: ResetPart) -> Result<Vec<Entity>, ResetError> {
    let selected = world
        .get_resource::<crate::selection::Selection>()
        .map(|s| s.entities().to_vec())
        .unwrap_or_default();
    if selected.is_empty() {
        return Err(ResetError::NothingSelected);
    }
    let roots = crate::hierarchy_ops::top_level(world, &selected);
    let planned: Vec<(Entity, Transform)> = roots
        .into_iter()
        .filter(|e| !crate::viewport_ops::is_locked(world, *e))
        .filter_map(|e| world.get::<Transform>(e).map(|t| (e, part.reset(*t))))
        .collect();
    if planned.is_empty() {
        return Err(ResetError::NoTransform);
    }
    let mut group = CommandGroup::new(part.label());
    for (entity, new) in &planned {
        group.push(Box::new(SetTransform::capture(world, *entity, *new)));
    }
    let mut command: Box<dyn EditorCommand> = Box::new(group);
    command.apply_or_unwind(world);
    world
        .get_resource_or_insert_with::<UndoStack>(UndoStack::new)
        .push(command);
    regia_scene::propagate::propagate_transforms(world);
    Ok(planned.into_iter().map(|(e, _)| e).collect())
}

/// Runs one of [`COMMAND_IDS`]; returns the status line, `None` for another id.
pub fn run_command(world: &mut World, id: &str) -> Option<String> {
    let part = ResetPart::of_command(id)?;
    Some(match reset_selection(world, part) {
        Ok(done) => tr!(
            "ed-transform-reset-status",
            "{ $what }: { $count } entities",
            what = part.label(),
            count = done.len()
        ),
        Err(err) => format!("{}: {}", part.label(), err.message()),
    })
}

// ---- Agent method (`book/agents/viewport-tools.md`) ---------------------------------------

fn bad(code: &str, message: impl Into<String>) -> RpcError {
    RpcError::new(INVALID_PARAMS, code, message, "see book/agents/viewport-tools.md")
}

/// `editor.reset_transform {part}`.
fn reset_transform(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let part = params
        .get("part")
        .and_then(Value::as_str)
        .and_then(ResetPart::from_name)
        .ok_or_else(|| {
            bad(
                "bad_part",
                "`part` must be \"position\", \"rotation\" or \"scale\"",
            )
        })?;
    let done = reset_selection(world, part).map_err(|err| {
        RpcError::new(
            INVALID_PARAMS,
            err.code(),
            err.message(),
            "select an unlocked entity with a transform (editor.select)",
        )
    })?;
    let entities: Vec<u64> = done.iter().map(|e| e.to_bits()).collect();
    Ok(json!({ "part": part.name(), "entities": entities, "undoable": true }))
}

/// The agent methods of this module.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.reset_transform",
            tool: "regia_reset_transform",
            description: "Reset the position, rotation or scale of every top-level selected entity to identity in its parent's space; one undo step",
            params: &[ParamSchema {
                name: "part",
                kind: "string",
                required: true,
                description: "\"position\", \"rotation\" or \"scale\"",
            }],
            result: "{ part, entities, undoable }",
            mutating: true,
            permission: Permission::EditScene,
        },
        reset_transform as Handler,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_part_resets_only_itself() {
        let t = Transform {
            translation: Vec3::new(1.0, 2.0, 3.0),
            rotation: Quat::from_rotation_y(0.5),
            scale: Vec3::splat(2.0),
        };
        let p = ResetPart::Position.reset(t);
        assert_eq!(
            (p.translation, p.rotation, p.scale),
            (Vec3::ZERO, t.rotation, t.scale)
        );
        let r = ResetPart::Rotation.reset(t);
        assert_eq!(
            (r.translation, r.rotation, r.scale),
            (t.translation, Quat::IDENTITY, t.scale)
        );
        let s = ResetPart::Scale.reset(t);
        assert_eq!(
            (s.translation, s.rotation, s.scale),
            (t.translation, t.rotation, Vec3::ONE)
        );
        for part in ResetPart::ALL {
            assert_eq!(ResetPart::from_name(part.name()), Some(part));
            assert_eq!(ResetPart::of_command(part.command_id()), Some(part));
        }
    }
}
