// SPDX-License-Identifier: MPL-2.0
//! Transactional conflict choices and positional keyboard shifts (ADR-11295). A bind plan
//! applies Swap, Replace or Cancel as one write of the config and the player overrides; a
//! home-row shift that would move any selected key past a row edge, or onto a key still bound
//! to an action outside the shift, writes nothing.

use crate::{Binding, InputConfig, InputOverrides, InputSource, RebindSlot};
use regia_app::prelude::*;
use std::collections::BTreeSet;

/// Host-owned overlap exceptions, scoped to a context. Not part of saved player overrides.
#[derive(Resource, Clone, Debug, Default, PartialEq, Eq)]
pub struct BindPolicy {
    pairs: BTreeSet<(String, String, String)>,
}
impl BindPolicy {
    /// Allows both directions of a pair of actions to share sources in this context.
    pub fn allow_overlap(&mut self, context: &str, a: &str, b: &str) {
        let (a, b) = if a <= b { (a, b) } else { (b, a) };
        self.pairs.insert((context.into(), a.into(), b.into()));
    }
    /// All configured `(context, first action, second action)` pairs in stable order.
    pub fn overlaps(&self) -> impl ExactSizeIterator<Item = (&str, &str, &str)> {
        self.pairs
            .iter()
            .map(|(context, a, b)| (context.as_str(), a.as_str(), b.as_str()))
    }

    /// Whether the host permits this overlap.
    pub fn allows(&self, context: &str, a: &str, b: &str) -> bool {
        let (a, b) = if a <= b { (a, b) } else { (b, a) };
        self.pairs.contains(&(context.into(), a.into(), b.into()))
    }
}

/// A user's response to a planned binding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictChoice {
    /// Exchange the two sources. Refused for ambiguous, compound or chord swaps.
    Swap,
    /// Remove conflicting bindings and install the requested binding(s).
    Replace,
    /// Leave config and overrides untouched.
    Cancel,
}

/// A failed plan or application. The string is a stable agent error code.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct BindPlanError(
    /// Stable lowercase protocol error code.
    pub &'static str,
);

/// An immutable proposal. Applying it requires the context still to match the snapshot.
#[derive(Clone, Debug)]
pub struct BindPlan {
    context: String,
    action: String,
    slot: RebindSlot,
    before: InputConfig,
    replacements: Vec<Binding>,
    conflicts: Vec<String>,
    swap: Option<Vec<Binding>>,
    policy: BindPolicy,
}
impl BindPlan {
    /// The context to edit.
    pub fn context(&self) -> &str {
        &self.context
    }
    /// The target action.
    pub fn action(&self) -> &str {
        &self.action
    }
    /// Other actions whose bindings would be removed by Replace, in stable order.
    pub fn conflicts(&self) -> &[String] {
        &self.conflicts
    }
    /// Proposed bindings, main action first followed by any generated chord helpers.
    pub fn bindings(&self) -> &[Binding] {
        &self.replacements
    }

    /// Whether Swap is unambiguous and would introduce no new conflict.
    pub fn can_swap(&self) -> bool {
        self.swap.is_some()
    }
}

fn clashes(bindings: &[Binding], a: &Binding, b: &Binding) -> bool {
    crate::rebind::sources_overlap(&a.input, &b.input)
        && crate::rebind::chord_modifier(bindings, a) == crate::rebind::chord_modifier(bindings, b)
}

/// Plans a capture without changing config or overrides. The main binding must come first;
/// additional bindings may only be its generated chord helpers. An unbound declared action
/// can be rebound. Invalid targets, slots and helper shapes are refused.
pub fn plan_bind(
    config: &InputConfig,
    context: &str,
    action: &str,
    slot: RebindSlot,
    replacements: Vec<Binding>,
    policy: &BindPolicy,
) -> Result<BindPlan, BindPlanError> {
    let ctx = config
        .contexts
        .get(context)
        .ok_or(BindPlanError("rebind_unknown_context"))?;
    if !config.actions.contains_key(action) || crate::is_chord_helper(action) {
        return Err(BindPlanError("rebind_unknown_action"));
    }
    let helpers = [RebindSlot::All, RebindSlot::KeyboardMouse, RebindSlot::Gamepad]
        .map(|s| crate::chord_helper_in(action, s));
    if replacements.first().is_none_or(|b| b.action != action)
        || replacements.iter().any(|b| !slot.holds(&b.input))
        || replacements.iter().skip(1).any(|b| !helpers.contains(&b.action))
    {
        return Err(BindPlanError("rebind_bad_plan"));
    }
    // Resolve the proposed chord against its new helpers, rather than the old helper sources.
    let mut combined = ctx.bindings.clone();
    combined.retain(|b| !replacements.iter().any(|r| r.action == b.action));
    combined.extend(replacements.clone());
    let main = &replacements[0];
    let conflicts: Vec<String> = ctx
        .bindings
        .iter()
        .filter(|b| b.action != action && !crate::is_chord_helper(&b.action))
        .filter(|b| !policy.allows(context, action, &b.action) && clashes(&combined, main, b))
        .map(|b| b.action.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let old: Vec<_> = ctx
        .bindings
        .iter()
        .filter(|b| b.action == action && slot.holds(&b.input))
        .collect();
    let mut swap = None;
    if let [other] = conflicts.as_slice() {
        let peers: Vec<_> = ctx
            .bindings
            .iter()
            .filter(|b| &b.action == other && slot.holds(&b.input))
            .collect();
        if let ([previous], [peer]) = (old.as_slice(), peers.as_slice())
            && replacements.len() == 1
            && config.kind(action) == config.kind(other)
            && matches!(
                previous.input,
                InputSource::Key(_)
                    | InputSource::MouseButton(_)
                    | InputSource::MouseWheel { .. }
                    | InputSource::GamepadButton(_)
            )
            && peer.input == main.input
            && crate::rebind::chord_modifier(&ctx.bindings, previous).is_none()
            && crate::rebind::chord_modifier(&ctx.bindings, peer).is_none()
            && crate::rebind::chord_modifier(&combined, main).is_none()
        {
            let mut exchanged = (*peer).clone();
            exchanged.input = previous.input.clone();
            if !ctx.bindings.iter().any(|b| {
                b.action != action
                    && b.action != *other
                    && !crate::is_chord_helper(&b.action)
                    && !policy.allows(context, other, &b.action)
                    && clashes(&ctx.bindings, &exchanged, b)
            }) {
                swap = Some(vec![exchanged]);
            }
        }
    }
    Ok(BindPlan {
        context: context.into(),
        action: action.into(),
        slot,
        before: config.clone(),
        replacements,
        conflicts,
        swap,
        policy: policy.clone(),
    })
}

/// Applies a choice atomically in memory. Cancel is always a no-op; stale plans and ambiguous
/// swaps return an error without mutation. Replace removes an entire conflicting composite
/// binding, preserving every nonconflicting binding and other device slot.
pub fn apply_planned_bind(
    config: &mut InputConfig,
    overrides: &mut InputOverrides,
    plan: &BindPlan,
    choice: ConflictChoice,
) -> Result<(), BindPlanError> {
    if choice == ConflictChoice::Cancel {
        return Ok(());
    }
    if config.contexts.get(&plan.context) != plan.before.contexts.get(&plan.context)
        || config.actions != plan.before.actions
    {
        return Err(BindPlanError("rebind_stale_plan"));
    }
    if choice == ConflictChoice::Swap && plan.swap.is_none() {
        return Err(BindPlanError("rebind_swap_ambiguous"));
    }
    let mut next = config.clone();
    let ctx = next
        .contexts
        .get_mut(&plan.context)
        .ok_or(BindPlanError("rebind_unknown_context"))?;
    let main = &plan.replacements[0];
    let mut combined = ctx.bindings.clone();
    combined.retain(|b| !plan.replacements.iter().any(|r| r.action == b.action));
    combined.extend(plan.replacements.clone());
    let mut changed = BTreeSet::new();
    ctx.bindings.retain(|b| {
        let remove = (plan.replacements.iter().any(|r| r.action == b.action) && plan.slot.holds(&b.input))
            || (plan.conflicts.contains(&b.action)
                && !plan.policy.allows(&plan.context, &plan.action, &b.action)
                && clashes(&combined, main, b));
        if remove {
            changed.insert(b.action.clone());
        }
        !remove
    });
    ctx.bindings.extend(plan.replacements.clone());
    changed.extend(plan.replacements.iter().map(|b| b.action.clone()));
    if choice == ConflictChoice::Swap
        && let Some(swapped) = &plan.swap
    {
        ctx.bindings.extend(swapped.clone());
    }
    let mut updated = overrides.clone();
    for action in changed {
        record_action_diff(
            &plan.before,
            &next,
            &plan.context,
            &action,
            &mut updated,
            plan.slot == RebindSlot::All,
        );
    }
    // Register any new generated chord actions through the existing merge path.
    next.merge_overrides(&updated);
    *config = next;
    *overrides = updated;
    Ok(())
}

/// Two bindings of different actions in one context that fire on a shared input under the same
/// chord: the overlap [`plan_bind`] reports as a conflict.
#[derive(Clone, Debug, PartialEq)]
pub struct BindingClash {
    /// The action whose name sorts first.
    pub first: String,
    /// The other action.
    pub second: String,
    /// The binding source of `first` that overlaps.
    pub first_input: InputSource,
    /// The binding source of `second` that overlaps.
    pub second_input: InputSource,
}

/// Every pair of actions in `context` whose bindings already overlap, under the same rule as
/// [`plan_bind`]: equal sources, key groups that share a key, or shared pad axes, each with the
/// same chord modifier. Chord helper bindings are not compared themselves, and pairs `policy`
/// allows are left out. One entry per action pair (its first overlapping bindings in context
/// order), sorted by action names.
///
/// # Errors
/// `rebind_unknown_context` when the config has no such context.
pub fn context_clashes(
    config: &InputConfig,
    context: &str,
    policy: &BindPolicy,
) -> Result<Vec<BindingClash>, BindPlanError> {
    let ctx = config
        .contexts
        .get(context)
        .ok_or(BindPlanError("rebind_unknown_context"))?;
    let plain: Vec<&Binding> = ctx
        .bindings
        .iter()
        .filter(|b| !crate::is_chord_helper(&b.action))
        .collect();
    let mut found = std::collections::BTreeMap::new();
    for (i, a) in plain.iter().enumerate() {
        for b in &plain[i + 1..] {
            if a.action == b.action
                || policy.allows(context, &a.action, &b.action)
                || !clashes(&ctx.bindings, a, b)
            {
                continue;
            }
            let (first, second) = if a.action <= b.action { (a, b) } else { (b, a) };
            found
                .entry((first.action.clone(), second.action.clone()))
                .or_insert_with(|| BindingClash {
                    first: first.action.clone(),
                    second: second.action.clone(),
                    first_input: first.input.clone(),
                    second_input: second.input.clone(),
                });
        }
    }
    Ok(found.into_values().collect())
}

/// A binding a home-row shift would move onto a key that an action outside the shift keeps.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ShiftClash {
    /// The shifted action whose binding would land on the kept key.
    pub moved: String,
    /// The action that is not shifted and keeps a binding on that key.
    pub held_by: String,
}

/// Moves keyboard bindings one physical column right (WASD → ESDF) or left (the inverse).
/// Only the selected actions in this context change, including key composites and helpers.
/// Mouse/gamepad bindings are retained unchanged. The whole operation is refused, with nothing
/// changed, when a selected key is on the row edge it would move past (`rebind_shift_edge`) or
/// when a moved binding would land on a key still bound to an action outside the selection
/// (`rebind_shift_clash`; `home_row_shift_clashes` names the pairs).
pub fn shift_home_row(
    config: &mut InputConfig,
    context: &str,
    actions: &[String],
    right: bool,
) -> Result<(), BindPlanError> {
    let (bindings, clashes) = shifted(config, context, actions, right)?;
    if !clashes.is_empty() {
        return Err(BindPlanError("rebind_shift_clash"));
    }
    if let Some(ctx) = config.contexts.get_mut(context) {
        ctx.bindings = bindings;
    }
    Ok(())
}

/// The bindings a `shift_home_row` of `actions` would move onto keys that actions outside the
/// selection keep, in stable order, without changing `config`. Only overlaps the shift creates
/// count: a pair that already shared a source before the shift is not reported. Chord helper
/// bindings are not compared themselves; a chorded binding clashes only with a binding of the
/// same chord, as in `plan_bind`. An empty list means the shift can be applied; row-edge and
/// name errors are returned as by `shift_home_row`.
pub fn home_row_shift_clashes(
    config: &InputConfig,
    context: &str,
    actions: &[String],
    right: bool,
) -> Result<Vec<ShiftClash>, BindPlanError> {
    shifted(config, context, actions, right).map(|(_, clashes)| clashes)
}

/// The context's bindings after the shift, and the overlaps the shift would create between a
/// moved binding and a binding of an action outside the selection.
fn shifted(
    config: &InputConfig,
    context: &str,
    actions: &[String],
    right: bool,
) -> Result<(Vec<Binding>, Vec<ShiftClash>), BindPlanError> {
    fn shift(key: &mut crate::KeyCode, right: bool) -> Result<(), BindPlanError> {
        for row in [
            &[
                "KeyQ", "KeyW", "KeyE", "KeyR", "KeyT", "KeyY", "KeyU", "KeyI", "KeyO", "KeyP",
            ][..],
            &[
                "KeyA",
                "KeyS",
                "KeyD",
                "KeyF",
                "KeyG",
                "KeyH",
                "KeyJ",
                "KeyK",
                "KeyL",
                "Semicolon",
            ],
            &[
                "KeyZ", "KeyX", "KeyC", "KeyV", "KeyB", "KeyN", "KeyM", "Comma", "Period", "Slash",
            ],
        ] {
            if let Some(i) = row.iter().position(|k| *k == key.as_str()) {
                let j = if right { i.checked_add(1) } else { i.checked_sub(1) };
                let name = j
                    .and_then(|j| row.get(j))
                    .ok_or(BindPlanError("rebind_shift_edge"))?;
                *key = crate::KeyCode::new(*name);
                break;
            }
        }
        Ok(())
    }
    let ctx = config
        .contexts
        .get(context)
        .ok_or(BindPlanError("rebind_unknown_context"))?;
    if actions.iter().any(|a| !config.actions.contains_key(a)) {
        return Err(BindPlanError("rebind_unknown_action"));
    }
    let helpers: BTreeSet<_> = ctx
        .bindings
        .iter()
        .filter(|b| actions.contains(&b.action))
        .flat_map(|b| {
            b.triggers.iter().filter_map(|t| {
                if let crate::Trigger::Chord(h) = t
                    && crate::is_chord_helper(h)
                {
                    Some(h.clone())
                } else {
                    None
                }
            })
        })
        .collect();
    let moving = |b: &Binding| actions.contains(&b.action) || helpers.contains(&b.action);
    let mut bindings = ctx.bindings.clone();
    for b in bindings.iter_mut().filter(|b| moving(b)) {
        match &mut b.input {
            InputSource::Key(k) => shift(k, right)?,
            InputSource::Keys2D {
                up,
                down,
                left,
                right: r,
            } => {
                for k in [up, down, left, r] {
                    shift(k, right)?;
                }
            }
            _ => (),
        }
    }
    // The shift keeps the binding order, so `ctx.bindings[i]` is `bindings[i]` before the move.
    let before = &ctx.bindings;
    let mut found = BTreeSet::new();
    for (i, moved) in bindings.iter().enumerate() {
        if !moving(moved) || crate::is_chord_helper(&moved.action) || moved == &before[i] {
            continue;
        }
        for (j, kept) in bindings.iter().enumerate() {
            if moving(kept) || crate::is_chord_helper(&kept.action) {
                continue;
            }
            if clashes(&bindings, moved, kept) && !clashes(before, &before[i], &before[j]) {
                found.insert(ShiftClash {
                    moved: moved.action.clone(),
                    held_by: kept.action.clone(),
                });
            }
        }
    }
    Ok((bindings, found.into_iter().collect()))
}

/// Persists all changed action vectors from a config edit into the existing override shape.
pub(crate) fn record_context_diff(
    before: &InputConfig,
    after: &InputConfig,
    context: &str,
    overrides: &mut InputOverrides,
) {
    let names: BTreeSet<_> = before.contexts[context]
        .bindings
        .iter()
        .chain(&after.contexts[context].bindings)
        .map(|b| b.action.clone())
        .collect();
    for action in names {
        record_action_diff(before, after, context, &action, overrides, false);
    }
}

fn record_action_diff(
    before: &InputConfig,
    after: &InputConfig,
    context: &str,
    action: &str,
    overrides: &mut InputOverrides,
    force_whole: bool,
) {
    let bindings = |config: &InputConfig, slot: RebindSlot| -> Vec<Binding> {
        config.contexts[context]
            .bindings
            .iter()
            .filter(|b| b.action == action && slot.holds(&b.input))
            .cloned()
            .collect()
    };
    let whole = force_whole
        || overrides
            .contexts
            .get(context)
            .is_some_and(|a| a.contains_key(action))
        || overrides
            .slots
            .get(context)
            .and_then(|a| a.get(action))
            .is_some_and(|s| s.contains_key(&RebindSlot::All));
    if whole {
        let next = bindings(after, RebindSlot::All);
        if force_whole || bindings(before, RebindSlot::All) != next {
            overrides.clear(context, action);
            overrides.set_slot(context, action, RebindSlot::All, next);
        }
    } else {
        for slot in [RebindSlot::KeyboardMouse, RebindSlot::Gamepad] {
            let next = bindings(after, slot);
            if bindings(before, slot) != next {
                overrides.set_slot(context, action, slot, next);
            }
        }
    }
}

/// Resolves the pending captured proposal and saves the resulting overrides once. A refused
/// choice keeps the proposal available; Cancel drops it without a disk write.
pub fn resolve_planned_bind(world: &mut World, choice: ConflictChoice) -> Result<(), BindPlanError> {
    let plan = world
        .get_resource::<crate::InputRebinder>()
        .and_then(|r| r.planned())
        .cloned()
        .ok_or(BindPlanError("rebind_not_pending"))?;
    if choice != ConflictChoice::Cancel {
        let policy = world.get_resource::<BindPolicy>().cloned().unwrap_or_default();
        if policy != plan.policy {
            return Err(BindPlanError("rebind_stale_plan"));
        }
        let mut config = world
            .get_resource::<InputConfig>()
            .cloned()
            .ok_or(BindPlanError("input_not_installed"))?;
        let mut overrides = world
            .get_resource::<InputOverrides>()
            .cloned()
            .ok_or(BindPlanError("input_not_installed"))?;
        apply_planned_bind(&mut config, &mut overrides, &plan, choice)?;
        let conflicts = crate::binding_conflicts(&config, &plan.context, &plan.action)
            .into_iter()
            .filter(|other| !policy.allows(&plan.context, &plan.action, other))
            .collect();
        world.insert_resource(config);
        world.insert_resource(overrides);
        if let Some(mut rebinder) = world.get_resource_mut::<crate::InputRebinder>() {
            rebinder.outcome = Some(crate::RebindOutcome {
                context: plan.context.clone(),
                action: plan.action.clone(),
                input: plan.replacements[0].input.clone(),
                conflicts,
                slot: plan.slot,
            });
            rebinder.applied = plan.replacements.clone();
            if choice == ConflictChoice::Swap
                && let Some(swapped) = &plan.swap
            {
                rebinder.applied.extend(swapped.clone());
            }
        }
        crate::rebind::save_overrides(world, "planned binding choice");
    }
    if let Some(mut rebinder) = world.get_resource_mut::<crate::InputRebinder>() {
        rebinder.cancel();
    }
    Ok(())
}

/// Resets an explicit group of actions to project defaults, validating the entire group before
/// changing anything. Other groups/contexts remain unchanged; the file is saved once.
pub fn reset_group(world: &mut World, context: &str, actions: &[String]) -> Result<usize, BindPlanError> {
    let defaults = &world
        .get_resource::<crate::InputDefaults>()
        .ok_or(BindPlanError("input_not_installed"))?
        .0;
    let default_ctx = defaults
        .contexts
        .get(context)
        .ok_or(BindPlanError("rebind_unknown_context"))?;
    if actions
        .iter()
        .any(|a| !default_ctx.bindings.iter().any(|b| &b.action == a))
    {
        return Err(BindPlanError("rebind_no_default"));
    }
    let mut config = world
        .get_resource::<InputConfig>()
        .cloned()
        .ok_or(BindPlanError("input_not_installed"))?;
    let mut overrides = world
        .get_resource::<InputOverrides>()
        .cloned()
        .ok_or(BindPlanError("input_not_installed"))?;
    let mut names: BTreeSet<_> = actions.iter().cloned().collect();
    for action in actions {
        for slot in [RebindSlot::All, RebindSlot::KeyboardMouse, RebindSlot::Gamepad] {
            names.insert(crate::chord_helper_in(action, slot));
        }
    }
    let ctx = config
        .contexts
        .get_mut(context)
        .ok_or(BindPlanError("rebind_unknown_context"))?;
    ctx.bindings.retain(|b| !names.contains(&b.action));
    ctx.bindings.extend(
        default_ctx
            .bindings
            .iter()
            .filter(|b| names.contains(&b.action))
            .cloned(),
    );
    for name in &names {
        if let Some(kind) = defaults.actions.get(name) {
            config.actions.entry(name.clone()).or_insert(*kind);
        }
    }
    let mut count = 0;
    for name in names {
        count += usize::from(overrides.clear(context, &name));
    }
    world.insert_resource(config);
    world.insert_resource(overrides);
    crate::rebind::cancel_in_context(world, context);
    crate::rebind::save_overrides(world, "group reset");
    Ok(count)
}

/// Shifts a selected group and saves player overrides once; row-edge and clash errors leave
/// memory and disk unchanged. Use `shift_home_row` on project configs before writing project settings.
pub fn shift_home_row_world(
    world: &mut World,
    context: &str,
    actions: &[String],
    right: bool,
) -> Result<(), BindPlanError> {
    let before = world
        .get_resource::<InputConfig>()
        .cloned()
        .ok_or(BindPlanError("input_not_installed"))?;
    let mut after = before.clone();
    shift_home_row(&mut after, context, actions, right)?;
    if before == after {
        return Ok(());
    }
    let mut overrides = world
        .get_resource::<InputOverrides>()
        .cloned()
        .ok_or(BindPlanError("input_not_installed"))?;
    record_context_diff(&before, &after, context, &mut overrides);
    world.insert_resource(after);
    world.insert_resource(overrides);
    crate::rebind::cancel_in_context(world, context);
    crate::rebind::save_overrides(world, "home row shift");
    Ok(())
}
