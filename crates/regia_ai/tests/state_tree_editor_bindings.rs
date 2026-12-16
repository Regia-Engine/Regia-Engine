// SPDX-License-Identifier: MPL-2.0
//! Canonical state-tree serialization retains both kinds of entry context binding.

use regia_ai::state_tree::{ContextBinding, StateDef, StateTreeDef};
use regia_ai::state_tree_edit::{parse_statetree_ron, to_canonical_ron};

#[test]
fn canonical_writer_preserves_entry_bindings() {
    let mut def = StateTreeDef::new("Root");
    let mut state = StateDef::new("Root");
    state.enter_bind.insert(
        "source".into(),
        ContextBinding::Blackboard("blackboard_source".into()),
    );
    state.enter_bind.insert(
        "height".into(),
        ContextBinding::OwnerField {
            component: "Transform".into(),
            field: "translation.y".into(),
        },
    );
    def.states.push(state);

    let text = to_canonical_ron(&def).expect("writes the definition");
    assert_eq!(parse_statetree_ron(&text).expect("reads the text"), def);
    assert_eq!(
        to_canonical_ron(&parse_statetree_ron(&text).expect("reads again")).expect("writes again"),
        text,
        "canonical output is stable"
    );
}
