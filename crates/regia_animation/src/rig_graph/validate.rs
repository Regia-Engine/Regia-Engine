// SPDX-License-Identifier: MPL-2.0
//! The skeleton-free checks of spec 104 § 4 (rules 1, 2, 4, 5, 6 and 7).

use std::collections::{HashMap, HashSet};

use super::{ControlBinding, MAX_CHAIN_ITERATIONS, RigGraphDocument, RigGraphError};

impl RigGraphDocument {
    /// Run the document checks that need no skeleton (spec 104 § 4 rules 1, 2, 4, 5, 6 and 7),
    /// in that order; the first violation is returned.
    ///
    /// The `.riggraph.ron` loader runs this after parsing; [`RigGraphDocument::compile`] runs it
    /// before the skeleton checks (unknown joints, parent chains, `TwoBone` length and the
    /// mirror partner rules of rule 8).
    ///
    /// # Errors
    ///
    /// `duplicate_control`, `duplicate_chain`, `duplicate_constraint`, `duplicate_pose`,
    /// `unknown_chain`, `unknown_control`, `cyclic_constraint`, `bad_setting`, `bad_mirror`,
    /// `duplicate_chain_span` or `duplicate_binding` (see [`RigGraphError::code`]).
    pub fn validate(&self) -> Result<(), RigGraphError> {
        self.check_unique_names()?;
        self.check_bindings()?;
        self.check_settings()?;
        self.check_constraints()?;
        self.check_mirror_pairs()?;
        Ok(())
    }

    /// Rule 1 (unique names) and the chain half of rule 7 (unique root and tip).
    fn check_unique_names(&self) -> Result<(), RigGraphError> {
        let mut seen = HashSet::new();
        for control in &self.controls {
            if !seen.insert(control.name.as_str()) {
                return Err(RigGraphError::DuplicateControl(control.name.clone()));
            }
        }
        seen.clear();
        for chain in &self.chains {
            if !seen.insert(chain.name.as_str()) {
                return Err(RigGraphError::DuplicateChain(chain.name.clone()));
            }
        }
        seen.clear();
        for constraint in &self.constraints {
            if !seen.insert(constraint.name.as_str()) {
                return Err(RigGraphError::DuplicateConstraint(constraint.name.clone()));
            }
        }
        seen.clear();
        for pose in &self.poses {
            if !seen.insert(pose.name.as_str()) {
                return Err(RigGraphError::DuplicatePose(pose.name.clone()));
            }
        }
        let mut spans: HashMap<(&str, &str), &str> = HashMap::new();
        for chain in &self.chains {
            if let Some(first) = spans.insert((chain.root.as_str(), chain.tip.as_str()), chain.name.as_str())
            {
                return Err(RigGraphError::DuplicateChainSpan {
                    first: first.to_string(),
                    second: chain.name.clone(),
                });
            }
        }
        Ok(())
    }

    /// Rule 2 (effector and pole chains exist) and the control half of rule 7 (one effector and
    /// one pole per chain).
    fn check_bindings(&self) -> Result<(), RigGraphError> {
        let chains: HashSet<&str> = self.chains.iter().map(|c| c.name.as_str()).collect();
        let mut effectors = HashSet::new();
        let mut poles = HashSet::new();
        for control in &self.controls {
            let (chain, kind, taken) = match &control.binding {
                ControlBinding::Fk { .. } => continue,
                ControlBinding::IkEffector { chain } => (chain, "IkEffector", &mut effectors),
                ControlBinding::IkPole { chain } => (chain, "IkPole", &mut poles),
            };
            if !chains.contains(chain.as_str()) {
                return Err(RigGraphError::UnknownChain(chain.clone()));
            }
            if !taken.insert(chain.as_str()) {
                return Err(RigGraphError::DuplicateBinding {
                    chain: chain.clone(),
                    binding: kind,
                    control: control.name.clone(),
                });
            }
        }
        Ok(())
    }

    /// Rule 5: iterations in `1..=256`, tolerance finite and positive, weight in `[0, 1]`.
    fn check_settings(&self) -> Result<(), RigGraphError> {
        for chain in &self.chains {
            if let Some(iterations) = chain.iterations
                && !(1..=MAX_CHAIN_ITERATIONS).contains(&iterations)
            {
                return Err(RigGraphError::BadSetting(format!(
                    "chain {:?}: iterations {iterations} outside 1..={MAX_CHAIN_ITERATIONS}",
                    chain.name
                )));
            }
            if let Some(tolerance) = chain.tolerance
                && !(tolerance.is_finite() && tolerance > 0.0)
            {
                return Err(RigGraphError::BadSetting(format!(
                    "chain {:?}: tolerance {tolerance} is not finite and positive",
                    chain.name
                )));
            }
        }
        for constraint in &self.constraints {
            // `contains` is false for NaN.
            if !(0.0..=1.0).contains(&constraint.weight) {
                return Err(RigGraphError::BadSetting(format!(
                    "constraint {:?}: weight {} outside [0, 1]",
                    constraint.name, constraint.weight
                )));
            }
        }
        Ok(())
    }

    /// Rule 4: constraint controls resolve, and the constraint graph (control → its targets) is
    /// acyclic.
    fn check_constraints(&self) -> Result<(), RigGraphError> {
        let index: HashMap<&str, usize> = self
            .controls
            .iter()
            .enumerate()
            .map(|(i, c)| (c.name.as_str(), i))
            .collect();
        let mut targets: Vec<Vec<usize>> = vec![Vec::new(); self.controls.len()];
        for constraint in &self.constraints {
            let on = *index
                .get(constraint.on.as_str())
                .ok_or_else(|| RigGraphError::UnknownControl(constraint.on.clone()))?;
            let target = constraint.kind.target();
            let target = *index
                .get(target)
                .ok_or_else(|| RigGraphError::UnknownControl(target.to_string()))?;
            targets[on].push(target);
        }
        // Iterative three-color depth-first search, controls in document order.
        const WHITE: u8 = 0;
        const GREY: u8 = 1;
        const BLACK: u8 = 2;
        let mut color = vec![WHITE; self.controls.len()];
        let mut stack: Vec<(usize, usize)> = Vec::new();
        for start in 0..self.controls.len() {
            if color[start] != WHITE {
                continue;
            }
            color[start] = GREY;
            stack.push((start, 0));
            while let Some(&mut (node, ref mut next)) = stack.last_mut() {
                if let Some(&target) = targets[node].get(*next) {
                    *next += 1;
                    match color[target] {
                        WHITE => {
                            color[target] = GREY;
                            stack.push((target, 0));
                        }
                        GREY => {
                            return Err(RigGraphError::CyclicConstraint(
                                self.controls[target].name.clone(),
                            ));
                        }
                        _ => {}
                    }
                } else {
                    color[node] = BLACK;
                    stack.pop();
                }
            }
        }
        Ok(())
    }

    /// Rule 6: mirror tokens are non-empty and pairwise disjoint (no token is used twice, and a
    /// pair's two tokens differ).
    fn check_mirror_pairs(&self) -> Result<(), RigGraphError> {
        let Some(mirror) = &self.mirror else {
            return Ok(());
        };
        let mut tokens = HashSet::new();
        for (a, b) in &mirror.pairs {
            for token in [a, b] {
                if token.is_empty() {
                    return Err(RigGraphError::BadMirror("empty mirror token".to_string()));
                }
                if !tokens.insert(token.as_str()) {
                    return Err(RigGraphError::BadMirror(format!(
                        "mirror token {token:?} is used more than once"
                    )));
                }
            }
        }
        Ok(())
    }
}
