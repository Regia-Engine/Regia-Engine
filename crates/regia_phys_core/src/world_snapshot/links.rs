// SPDX-License-Identifier: MPL-2.0
//! Cross-list agreement of a decoded world: which island and solver set each joint, island and body
//! belongs to must say the same thing from every side. The parent module checks each contact's links.
//!
//! `World::validate` and the per-record checks accept a list whose own back-links agree. The step,
//! wake and split code also relies on relations between lists: it moves a whole sleeping set, a whole
//! island or a contact with its bodies, and indexes by what the other list says. A snapshot that
//! breaks one of those relations is refused here instead of panicking in a later step.

use super::{DetStateError, FIRST_SLEEPING_SET, JointSet, NULL, World};

/// Every joint names two bodies of the world. `World::validate` indexes the body list by them.
pub(super) fn validate_joint_bodies(world: &World) -> Result<(), DetStateError> {
    for (id, joint) in world.joints.joints.iter().enumerate() {
        let Some(joint) = joint else { continue };
        for body in [joint.body_a, joint.body_b] {
            if usize::try_from(body).map_or(true, |b| b >= world.bodies.len()) {
                return Err(DetStateError::bad_value(format_args!(
                    "joint {id} body {body} out of range"
                )));
            }
        }
    }
    Ok(())
}

/// Check the relations between the joint, island and solver-set lists. Every index must
/// already be in range and every list must already agree with its own back-links.
pub(super) fn validate_links(world: &World) -> Result<(), DetStateError> {
    for (iid, island) in world.islands.iter().enumerate() {
        // An island is destroyed with its last body, and a dead slot keeps no lists.
        if island.alive == island.bodies.is_empty() || (!island.alive && !island.joints.is_empty()) {
            return Err(DetStateError::bad_value(format_args!(
                "island {iid} is live without bodies or dead with links"
            )));
        }
    }
    for (sid, set) in world.sets.iter().enumerate() {
        // A sleeping set is freed when its last body leaves, and a dead slot keeps no lists.
        let empty_sleeping = set.alive && sid >= FIRST_SLEEPING_SET as usize && set.bodies.is_empty();
        if empty_sleeping || (!set.alive && !set.joints.is_empty()) {
            return Err(DetStateError::bad_value(format_args!(
                "solver set {sid} sleeps without bodies or is dead with joints"
            )));
        }
    }
    validate_joint_slots(&world.joints, &world.joint_islands)
}

/// Every empty joint slot is free exactly once and has no island place. A slot listed twice would
/// give two joints one id.
fn validate_joint_slots(joints: &JointSet, joint_islands: &[(i32, i32)]) -> Result<(), DetStateError> {
    if joint_islands.len() > joints.joints.len() {
        return Err(DetStateError::bad_value(
            "more joint island places than joint slots",
        ));
    }
    let mut free = vec![false; joints.joints.len()];
    for &id in &joints.free_ids {
        if std::mem::replace(&mut free[id as usize], true) {
            return Err(DetStateError::bad_value(format_args!(
                "duplicate joint free id {id}"
            )));
        }
    }
    for (id, joint) in joints.joints.iter().enumerate() {
        if joint.is_some() {
            continue;
        }
        if !free[id] {
            return Err(DetStateError::bad_value(format_args!(
                "empty joint slot {id} missing from the free list"
            )));
        }
        if joint_islands.get(id).is_some_and(|&place| place != (NULL, NULL)) {
            return Err(DetStateError::bad_value(format_args!(
                "empty joint slot {id} has an island place"
            )));
        }
    }
    Ok(())
}
