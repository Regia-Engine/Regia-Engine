// SPDX-License-Identifier: MPL-2.0
//! The open tab's blackboard key catalog and the corresponding document edit.

use regia_ai::bt_edit::{BtEditError, BtOp, is_decorator};
use regia_ai::{BtCompareOp, DefKind};
use regia_ecs::prelude::*;
use serde::Deserialize;

use super::{BtEditor, edit};

/// Maximum number of entries supplied in a catalog replacement.
pub(super) const MAX_BLACKBOARD_KEYS: usize = 4096;

/// Sorted, unique key names declared for the active editor tab.
#[derive(Default)]
pub(super) struct KeyCatalog {
    names: Vec<String>,
}

impl KeyCatalog {
    /// A sorted slice for indexed access in the picker.
    pub(super) fn names(&self) -> &[String] {
        &self.names
    }

    /// Atomically replaces the view catalog once every name has been checked.
    pub(super) fn replace(&mut self, mut names: Vec<String>) -> Result<(), BtEditError> {
        if names.len() > MAX_BLACKBOARD_KEYS || names.iter().any(|name| name.trim().is_empty()) {
            return Err(BtEditError {
                code: "bad_blackboard_keys",
                message: tr!(
                    "ed-bt-editor-keys-invalid-catalog",
                    "Supply up to { $limit } nonblank blackboard key names.",
                    limit = MAX_BLACKBOARD_KEYS
                ),
            });
        }
        names.sort_unstable();
        names.dedup();
        self.names = names;
        Ok(())
    }

    fn contains(&self, key: &str) -> bool {
        self.names.binary_search_by(|name| name.as_str().cmp(key)).is_ok()
    }
}

/// The blackboard reference to change on the original node.
#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum KeyField {
    /// The primary condition, comparison or modifier observer key.
    Key,
    /// The comparison's right-hand key.
    RhsKey,
}

/// Assigns a declared name, or clears an optional reference, as a single undoable edit.
pub(super) fn set_key(
    world: &mut World,
    index: usize,
    field: KeyField,
    key: &str,
) -> Result<(), BtEditError> {
    let editor = world
        .get_resource::<BtEditor>()
        .filter(|editor| editor.is_open())
        .ok_or_else(|| BtEditError {
            code: "no_tree_open",
            message: tr!(
                "ed-bt-editor-keys-no-tree",
                "Open a behavior tree before choosing a key."
            ),
        })?;
    let node = editor.doc.nodes.get(index).ok_or_else(|| BtEditError {
        code: "bad_node",
        message: tr!(
            "ed-bt-editor-keys-bad-node",
            "Node { $index } does not exist.",
            index = index
        ),
    })?;

    let modifier = is_decorator(node.kind);
    let supported = match field {
        KeyField::Key => modifier || matches!(node.kind, DefKind::Condition | DefKind::Compare),
        KeyField::RhsKey => {
            node.kind == DefKind::Compare
                && (key.is_empty() || !matches!(node.op, BtCompareOp::InRange | BtCompareOp::IsSet))
        }
    };
    if !supported {
        return Err(BtEditError {
            code: "bad_blackboard_field",
            message: tr!(
                "ed-bt-editor-keys-bad-field",
                "This node does not use that blackboard field."
            ),
        });
    }
    let optional = modifier || matches!(field, KeyField::RhsKey);
    if !(optional && key.is_empty() || editor.key_catalog.contains(key)) {
        return Err(BtEditError {
            code: "unknown_blackboard_key",
            message: tr!(
                "ed-bt-editor-keys-unknown",
                "Blackboard key { $key } is undeclared.",
                key = key
            ),
        });
    }
    let primary = matches!(field, KeyField::Key);
    let op = BtOp::SetNode {
        node: index,
        key: primary.then(|| key.to_owned()),
        rhs_key: (!primary).then(|| key.to_owned()),
        clear_literal: !primary && !key.is_empty(),
        name: None,
        kind: None,
        seconds: None,
        times: None,
        clear_times: false,
        task: None,
        policy: None,
        abort: None,
        op: None,
        value_kind: None,
        literal: None,
        literal_hi: None,
        clear_literal_hi: false,
    };
    let label = tr!("ed-bt-editor-keys-set-key", "Choose blackboard key");
    edit(world, &label, None, &[op])
        .map(|_| ())
        .map_err(|err| err.error)
}
