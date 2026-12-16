// SPDX-License-Identifier: MPL-2.0
//! Wire checks and pin edits shared by the logic canvas and its agent methods: the verdict the
//! canvas shows while a wire is dragged (LOG-08) and the ops that break a pin's wires (LOG-09).

use regia_ai::logic_edit::{LogicGraphDoc, LogicOp, NodeId, apply_ops};

use super::watch::PinSide;
use crate::graph_kit::connect_feedback::{CYCLE, PIN_BUSY, Refusal, SAME_NODE, TYPE_MISMATCH, Verdict};

/// The connect-feedback reason for a `logic_edit` wire error code.
#[must_use]
pub fn reason_for(code: &str) -> &'static str {
    match code {
        "cycle" => CYCLE,
        "pin_busy" => PIN_BUSY,
        _ => TYPE_MISMATCH,
    }
}

/// Whether a wire dragged from `from`'s out pin may land on `to`'s in pin: the canvas's drop
/// (which frees both pins, then connects) tried on a copy of `doc`.
pub fn connect_verdict(doc: &LogicGraphDoc, from: NodeId, to: NodeId) -> Verdict {
    if from == to {
        return Err(Refusal::new(SAME_NODE, format!("node {from} cannot feed itself")));
    }
    let mut trial = doc.clone();
    match apply_ops(&mut trial, &super::panel::connect_ops(doc, from, to)) {
        Ok(_) => Ok(()),
        Err(e) => Err(Refusal::new(reason_for(e.error.code), e.error.message)),
    }
}

/// The ops that remove every wire on `node`'s `side` pin (a logic pin holds at most one).
#[must_use]
pub fn break_ops(doc: &LogicGraphDoc, node: NodeId, side: PinSide) -> Vec<LogicOp> {
    let wire = match side {
        PinSide::In => doc.wire_into(node).map(|from| (from, node)),
        PinSide::Out => doc.wires.get(&node).map(|&to| (node, to)),
    };
    wire.map(|(from, to)| LogicOp::Disconnect { from, to })
        .into_iter()
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use regia_ai::logic::LogicEvent;
    use regia_ai::state_tree::Condition;

    use super::*;

    /// Event 1 -> condition 2 -> action 3, action 4 loose.
    fn chain() -> LogicGraphDoc {
        let mut doc = LogicGraphDoc::new();
        let action = |id| LogicOp::AddAction {
            task: "logic::EmitEvent".into(),
            set: BTreeMap::new(),
            id: Some(id),
            at: None,
        };
        apply_ops(
            &mut doc,
            &[
                LogicOp::AddEvent {
                    rule: "go".into(),
                    event: LogicEvent::EntityEvent("go".into()),
                    priority: 0,
                    cooldown_ticks: 0,
                    id: Some(1),
                    at: None,
                },
                LogicOp::AddCondition {
                    condition: Condition::Always,
                    id: Some(2),
                    at: None,
                },
                action(3),
                action(4),
                LogicOp::Connect { from: 1, to: 2 },
                LogicOp::Connect { from: 2, to: 3 },
            ],
        )
        .expect("chain builds");
        doc
    }

    #[test]
    fn log08_logic_verdict_names_type_cycle_and_same_node() {
        let doc = chain();
        assert_eq!(connect_verdict(&doc, 3, 4), Ok(()), "action to action fits");
        assert_eq!(
            connect_verdict(&doc, 2, 4),
            Ok(()),
            "a busy out pin is freed by the drop, as the canvas does"
        );
        let reason = |from, to| connect_verdict(&doc, from, to).err().map(|r| r.reason);
        assert_eq!(
            reason(3, 2),
            Some(TYPE_MISMATCH),
            "an action cannot feed a condition"
        );
        assert_eq!(reason(3, 3), Some(SAME_NODE));
        let mut looped = doc.clone();
        apply_ops(&mut looped, &[LogicOp::Connect { from: 3, to: 4 }]).expect("3 -> 4");
        assert_eq!(
            connect_verdict(&looped, 4, 3).err().map(|r| r.reason),
            Some(CYCLE),
            "4 -> 3 closes 3 -> 4"
        );
    }

    #[test]
    fn log09_break_ops_remove_the_pin_wire() {
        let mut doc = chain();
        assert_eq!(
            break_ops(&doc, 2, PinSide::In),
            vec![LogicOp::Disconnect { from: 1, to: 2 }]
        );
        assert_eq!(
            break_ops(&doc, 2, PinSide::Out),
            vec![LogicOp::Disconnect { from: 2, to: 3 }]
        );
        assert!(break_ops(&doc, 4, PinSide::In).is_empty());
        let ops = break_ops(&doc, 2, PinSide::Out);
        apply_ops(&mut doc, &ops).expect("breaks");
        assert!(!doc.wires.contains_key(&2));
    }
}
