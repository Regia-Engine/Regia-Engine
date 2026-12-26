// SPDX-License-Identifier: MPL-2.0
//! Ordered card layout derived from the behavior tree's original node IDs.

use regia_ai::bt_edit::BtOp;
use regia_ai::{BehaviorTreeDef, DefKind, bt_edit::is_decorator};
use serde::Serialize;

/// The one [`BtOp`] a drag of `child` onto `target` emits.
///
/// Siblings reorder inside their parent. Any other pair connects `child` under `target`. A cycle
/// is refused by [`regia_ai::bt_edit::apply_op`] (`would_cycle`), which rolls the tree back.
///
/// # Errors
///
/// `same_node`, `bad_node` (an index past the arena), `not_a_child` (`child` is the root or is
/// not in any parent's list).
pub(super) fn drag_tree_edit(
    def: &BehaviorTreeDef,
    child: usize,
    target: usize,
) -> Result<BtOp, &'static str> {
    if child == target {
        return Err("same_node");
    }
    if child >= def.nodes.len() || target >= def.nodes.len() {
        return Err("bad_node");
    }
    let parent_of = |index: usize| def.nodes.iter().position(|node| node.children.contains(&index));
    let Some(parent) = parent_of(child) else {
        return Err("not_a_child");
    };
    if parent_of(target) == Some(parent) {
        let siblings = &def.nodes[parent].children;
        let from = siblings
            .iter()
            .position(|index| *index == child)
            .ok_or("not_a_child")?;
        let to = siblings
            .iter()
            .position(|index| *index == target)
            .ok_or("bad_node")?;
        return Ok(BtOp::Reorder { parent, from, to });
    }
    Ok(BtOp::Connect {
        parent: target,
        child,
        index: None,
    })
}

/// Retains the projection until the document changes.
#[derive(Default)]
pub(super) struct Cache(Option<(u64, Projection)>);

impl Cache {
    /// Returns the current projection, building it if the cached revision is stale.
    pub(super) fn get(&mut self, def: &BehaviorTreeDef, revision: u64) -> &Projection {
        if self.0.as_ref().is_some_and(|(cached, _)| *cached != revision) {
            self.0 = None;
        }
        &self.0.get_or_insert_with(|| (revision, Projection::new(def))).1
    }

    /// Returns the cached projection when it was built for `revision`, without building one.
    pub(super) fn peek(&self, revision: u64) -> Option<&Projection> {
        self.0
            .as_ref()
            .filter(|(cached, _)| *cached == revision)
            .map(|(_, projection)| projection)
    }
}

/// Derived layout for a revision of the open tree.
pub(super) struct Projection {
    /// Card containing the tree's root, if the root exists.
    pub(super) root: Option<usize>,
    /// Cards in projected preorder, including disconnected trees.
    pub(super) cards: Vec<Card>,
}

/// A projected node, with its wire endpoint and stacked rows.
#[derive(Serialize)]
pub(super) struct Card {
    /// Original node index at the base of the stack.
    pub(super) node: usize,
    /// One-based traversal order, absent for a disconnected node.
    pub(super) order: Option<usize>,
    /// The parent card's node index.
    pub(super) parent: Option<usize>,
    /// Depth in the projected tree.
    pub(super) row: usize,
    /// Horizontal center in half-leaf slots.
    pub(super) column: usize,
    /// Rows above the base node, in traversal order.
    pub(super) modifiers: Vec<Modifier>,
}

/// A condition or decorator row associated with another node's card.
#[derive(Serialize)]
pub(super) struct Modifier {
    /// Original node index for selection, editing, live state and diagnostics.
    pub(super) node: usize,
    /// One-based traversal order, absent for a disconnected node.
    pub(super) order: Option<usize>,
}

fn is_condition(kind: DefKind) -> bool {
    matches!(kind, DefKind::Condition | DefKind::Compare)
}

/// A single-parent forest over the arena, including drafts with cycles or dangling edges.
struct Forest {
    visited: Vec<bool>,
    parents: Vec<Option<usize>>,
    children: Vec<Vec<usize>>,
    preorder: Vec<usize>,
    reachable: usize,
}

impl Forest {
    pub(super) fn new(def: &BehaviorTreeDef) -> Self {
        let count = def.nodes.len();
        let mut forest = Self {
            visited: vec![false; count],
            parents: vec![None; count],
            children: vec![Vec::new(); count],
            preorder: Vec::with_capacity(count),
            reachable: 0,
        };
        forest.walk(def, def.root);
        forest.reachable = forest.preorder.len();

        // Start disconnected trees at their roots even when their child indices come earlier.
        let mut incoming = vec![false; count];
        for (index, node) in def.nodes.iter().enumerate() {
            if !forest.visited[index] {
                for &child in &node.children {
                    if let Some(incoming) = incoming.get_mut(child) {
                        *incoming = true;
                    }
                }
            }
        }
        for (index, has_parent) in incoming.into_iter().enumerate() {
            if !has_parent {
                forest.walk(def, index);
            }
        }
        // A disconnected cycle has no root. Start it at its earliest arena index.
        for index in 0..count {
            forest.walk(def, index);
        }
        forest
    }

    fn walk(&mut self, def: &BehaviorTreeDef, root: usize) {
        if !self.visit(root) {
            return;
        }
        let mut stack = vec![(root, def.nodes[root].children.iter())];
        while let Some((parent, children)) = stack.last_mut() {
            let Some(&child) = children.next() else {
                stack.pop();
                continue;
            };
            if self.visit(child) {
                self.parents[child] = Some(*parent);
                self.children[*parent].push(child);
                stack.push((child, def.nodes[child].children.iter()));
            }
        }
    }

    fn visit(&mut self, index: usize) -> bool {
        let Some(visited) = self.visited.get_mut(index) else {
            return false;
        };
        if std::mem::replace(visited, true) {
            return false;
        }
        self.preorder.push(index);
        true
    }

    fn owners(&self, def: &BehaviorTreeDef) -> Vec<usize> {
        let mut owners: Vec<_> = (0..def.nodes.len()).collect();
        for (index, node) in def.nodes.iter().enumerate() {
            let children = &self.children[index];
            if is_decorator(node.kind)
                && node.children.len() == 1
                && let [child] = children.as_slice()
            {
                owners[index] = *child;
            }
            if node.kind == DefKind::Sequence {
                let mut next = None;
                for &child in children.iter().rev() {
                    let node = &def.nodes[child];
                    if !is_condition(node.kind) {
                        next = Some(child);
                    } else if !node.children.is_empty() {
                        next = None;
                    } else if let Some(target) = next {
                        owners[child] = target;
                    }
                }
            }
        }
        // Every attachment points forward in preorder. Resolve chains from the end in one pass.
        for &index in self.preorder.iter().rev() {
            owners[index] = owners[owners[index]];
        }
        owners
    }
}

impl Projection {
    /// Builds a layout in time proportional to the arena's nodes and edges.
    #[tracing::instrument(target = "regia_editor", skip_all, name = "bt_canvas_projection")]
    pub(super) fn new(def: &BehaviorTreeDef) -> Self {
        let forest = Forest::new(def);
        let owners = forest.owners(def);
        let mut cards: Vec<Card> = Vec::new();
        let mut card_indices = vec![None; def.nodes.len()];
        for (position, &node) in forest.preorder.iter().enumerate() {
            let owner = owners[node];
            let index = if let Some(index) = card_indices[owner] {
                index
            } else {
                let parent = forest.parents[node].map(|id| owners[id]);
                let row = parent
                    .and_then(|id| card_indices[id])
                    .map_or(0, |index: usize| cards[index].row + 1);
                let index = cards.len();
                cards.push(Card {
                    node: owner,
                    order: None,
                    parent,
                    row,
                    column: 0,
                    modifiers: Vec::new(),
                });
                card_indices[owner] = Some(index);
                index
            };
            let order = (position < forest.reachable).then_some(position + 1);
            if node == owner {
                cards[index].order = order;
            } else {
                cards[index].modifiers.push(Modifier { node, order });
            }
        }
        place_cards(&mut cards, &card_indices);
        Self {
            root: owners.get(def.root).copied(),
            cards,
        }
    }
}

fn place_cards(cards: &mut [Card], card_indices: &[Option<usize>]) {
    let parent_indices: Vec<_> = cards
        .iter()
        .map(|card| card.parent.and_then(|id| card_indices[id]))
        .collect();
    let mut is_leaf = vec![true; cards.len()];
    for &parent in parent_indices.iter().flatten() {
        is_leaf[parent] = false;
    }
    let mut column = 0;
    let mut spans: Vec<Option<(usize, usize)>> = is_leaf
        .into_iter()
        .map(|leaf| {
            leaf.then(|| {
                let center = column;
                column += 2;
                (center, center)
            })
        })
        .collect();

    for (index, card) in cards.iter_mut().enumerate().rev() {
        let (left, right) = spans[index].unwrap_or_default();
        card.column = left.midpoint(right);
        if let Some(parent) = parent_indices[index] {
            let (_, last) = spans[parent].unwrap_or((left, right));
            spans[parent] = Some((left, last));
        }
    }
}

#[cfg(test)]
mod tests {
    use regia_ai::DefNode;

    use super::*;

    fn node(kind: DefKind, children: Vec<usize>) -> DefNode {
        DefNode {
            kind,
            children,
            ..DefNode::default()
        }
    }

    #[test]
    fn behavior_tree_canvas_handles_dangling_edges_cycles_and_shared_nodes() {
        let def = BehaviorTreeDef {
            root: 0,
            nodes: vec![
                node(DefKind::Selector, vec![2, 3, 99]),
                node(DefKind::Leaf, vec![]),
                node(DefKind::Timeout, vec![4, 99]),
                node(DefKind::Sequence, vec![4, 0]),
                node(DefKind::Condition, vec![]),
                node(DefKind::Selector, vec![1]),
                node(DefKind::Inverter, vec![7]),
                node(DefKind::Inverter, vec![6]),
            ],
            ..BehaviorTreeDef::default()
        };
        let projection = Projection::new(&def);
        let cards: Vec<_> = projection
            .cards
            .iter()
            .map(|card| (card.node, card.parent, card.order))
            .collect();
        assert_eq!(
            cards,
            [
                (0, None, Some(1)),
                (2, Some(0), Some(2)),
                (4, Some(2), Some(3)),
                (3, Some(0), Some(4)),
                (5, None, None),
                (1, Some(5), None),
                (7, None, None),
            ],
        );
        assert_eq!(projection.cards[6].modifiers[0].node, 6);
        assert_eq!(projection.cards[6].modifiers[0].order, None);

        let without_root = Projection::new(&BehaviorTreeDef { root: 99, ..def });
        assert_eq!(without_root.root, None);
        assert!(without_root.cards.iter().all(|card| card.order.is_none()));
    }

    #[test]
    fn behavior_tree_canvas_projects_a_deep_modifier_chain_without_recursion() {
        let count = regia_ai::bt_edit::MAX_BT_NODES;
        let mut nodes = (1..count)
            .map(|child| node(DefKind::Inverter, vec![child]))
            .collect::<Vec<_>>();
        nodes.push(node(DefKind::Leaf, vec![]));
        let projection = Projection::new(&BehaviorTreeDef {
            nodes,
            ..BehaviorTreeDef::default()
        });
        assert_eq!(projection.root, Some(count - 1));
        let [card] = projection.cards.as_slice() else {
            panic!("the modifier chain should use one card");
        };
        assert_eq!(card.order, Some(count));
        assert_eq!(card.modifiers.len(), count - 1);
        for (index, row) in card.modifiers.iter().enumerate() {
            assert_eq!((row.node, row.order), (index, Some(index + 1)));
        }
    }

    #[test]
    fn kib_editor_graph_interaction_drag_reorders_connects_and_refuses_cycles() {
        let mut def = BehaviorTreeDef {
            root: 0,
            nodes: vec![
                node(DefKind::Sequence, vec![1, 2]),
                node(DefKind::Sequence, vec![3]),
                node(DefKind::Sequence, vec![]),
                node(DefKind::Leaf, vec![]),
            ],
            ..BehaviorTreeDef::default()
        };
        assert_eq!(drag_tree_edit(&def, 1, 1), Err("same_node"));
        assert_eq!(drag_tree_edit(&def, 1, 9), Err("bad_node"));
        assert_eq!(drag_tree_edit(&def, 0, 2), Err("not_a_child"));

        let cycle = drag_tree_edit(&def, 1, 3).expect("connect under a descendant");
        assert!(matches!(
            cycle,
            BtOp::Connect {
                parent: 3,
                child: 1,
                index: None
            }
        ));
        let err = regia_ai::bt_edit::apply_op(&mut def, &cycle).expect_err("cycle");
        assert_eq!(err.code, "would_cycle");
        assert_eq!(def.nodes[0].children, vec![1, 2]);
        assert_eq!(def.nodes[1].children, vec![3]);

        let reorder = drag_tree_edit(&def, 2, 1).expect("sibling reorder");
        assert!(matches!(
            reorder,
            BtOp::Reorder {
                parent: 0,
                from: 1,
                to: 0
            }
        ));
        regia_ai::bt_edit::apply_op(&mut def, &reorder).expect("reorder");
        assert_eq!(def.nodes[0].children, vec![2, 1]);

        let connect = drag_tree_edit(&def, 3, 2).expect("connect");
        assert!(matches!(
            connect,
            BtOp::Connect {
                parent: 2,
                child: 3,
                index: None
            }
        ));
        regia_ai::bt_edit::apply_op(&mut def, &connect).expect("connect");
        assert_eq!(def.nodes[1].children, Vec::<usize>::new());
        assert_eq!(def.nodes[2].children, vec![3]);
    }
}
