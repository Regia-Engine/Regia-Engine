// SPDX-License-Identifier: MPL-2.0
//! Type names of the resources inserted through [`crate::App`] (ADR-10973).
//!
//! The ECS keeps a component's or resource's type name only when it is built with its debug
//! names, which the engine does not turn on. The clean exit names the drops that hold it up
//! (`regia exit: still dropping <type>`), so [`crate::App::insert_resource`] and
//! [`crate::App::init_resource`] note the type's name here, once per type.

use std::any::TypeId;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock, PoisonError};

fn names() -> &'static Mutex<HashMap<TypeId, &'static str>> {
    static NAMES: OnceLock<Mutex<HashMap<TypeId, &'static str>>> = OnceLock::new();
    NAMES.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Notes `R`'s type name for [`resource_type_name`]. [`crate::App`] calls it for every resource
/// it inserts; a host that inserts one straight into the world may call it too.
pub fn note_resource_name<R: 'static>() {
    names()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .entry(TypeId::of::<R>())
        .or_insert(std::any::type_name::<R>());
}

/// The type name noted for `type_id` ([`note_resource_name`]), if any.
#[must_use]
pub fn resource_type_name(type_id: TypeId) -> Option<&'static str> {
    names()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&type_id)
        .copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Noted;
    struct NeverNoted;

    #[test]
    fn a_noted_type_is_found_by_its_type_id() {
        note_resource_name::<Noted>();
        note_resource_name::<Noted>();
        assert_eq!(
            resource_type_name(TypeId::of::<Noted>()),
            Some(std::any::type_name::<Noted>())
        );
        assert_eq!(resource_type_name(TypeId::of::<NeverNoted>()), None);
    }
}
