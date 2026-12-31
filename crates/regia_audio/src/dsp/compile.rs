// SPDX-License-Identifier: MPL-2.0
//! The authoring compile of a DSP graph document (`docs/specs/130-audio-dsp-graph.md` § 5 and
//! § 9, ADR-10788): every validation issue in one pass, the modulation-loop check, and the
//! runtime hash of what [`crate::Audio::dsp_reload`] would run.
//!
//! The editor's `editor.dsp_compile` and `editor.dsp_save` call [`compile_document`]; they do not
//! evaluate the graph themselves. The hash is taken over the runtime's own compiled form (the same
//! `DspRuntime` compile the loader runs), so the hash the editor reports before a save is the hash
//! [`crate::DspState::graph_hash`] reports after the runtime loads the saved file.

use std::fmt::Write as _;

use crate::dsp_graph::{AudioGraphDef, DspGraphIssue, DspGraphTargets, DspTarget};

/// Codes the authoring compile adds to [`crate::dsp_graph::codes`] (lowercase ascii, digits and
/// `_`; documented in `book/agents/dsp-graph.md`).
pub mod compile_codes {
    /// Enabled modulations form a loop through patch parameters: a `patch_param` modulator reads a
    /// parameter that, through one or more modulations, is driven by that same modulator.
    pub const GRAPH_CYCLE: &str = "dsp_graph_cycle";
}

/// What [`compile_document`] found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DspCompileReport {
    /// Every issue, in one pass: [`AudioGraphDef::validate`], then
    /// [`AudioGraphDef::validate_targets`], then the modulation-loop check
    /// ([`compile_codes::GRAPH_CYCLE`]). Empty when the document may be written.
    pub issues: Vec<DspGraphIssue>,
    /// The runtime hash: 16 lowercase hex digits over the compiled form the runtime evaluates
    /// (`tick_hz`, every modulator and its source, every target with its enabled routes in
    /// declaration order). The canvas layout and disabled modulations do not change it.
    pub graph_hash: String,
    /// Modulators the runtime would run.
    pub modulators: usize,
    /// Targets the runtime would write (distinct targets of enabled modulations).
    pub targets: usize,
}

impl DspCompileReport {
    /// Whether the document has no issue.
    #[must_use]
    pub fn ok(&self) -> bool {
        self.issues.is_empty()
    }
}

/// Validates `def` against `targets` (the project's bus tree and patches), checks it for
/// modulation loops and compiles it with the runtime's compiler to report its hash. Pure: reads no
/// file and touches no mixer.
#[must_use]
pub fn compile_document(def: &AudioGraphDef, targets: &DspGraphTargets) -> DspCompileReport {
    let mut issues = def.validate();
    issues.extend(def.validate_targets(targets));
    issues.extend(modulation_loops(def));
    let mut runtime = super::DspRuntime::default();
    let compiled = runtime.compile(def);
    DspCompileReport {
        issues,
        graph_hash: hash_hex(compiled.hash),
        modulators: compiled.modulators.len(),
        targets: compiled.targets.len(),
    }
}

/// The hash as [`DspCompileReport::graph_hash`] and [`crate::DspState::graph_hash`] print it.
#[must_use]
pub fn hash_hex(hash: u64) -> String {
    format!("{hash:016x}")
}

/// Most loops [`modulation_loops`] reports. One is enough to refuse the document.
const MAX_LOOP_ISSUES: usize = 64;

/// Most steps the search of [`modulation_loops`] takes (a few milliseconds).
const MAX_LOOP_STEPS: usize = 1 << 17;

/// Loops of enabled modulations through patch parameters (spec 130 § 9 as refined by ADR-10788).
///
/// The dependency graph has one node per modulator. A modulator `a` reaches `b` when an enabled
/// modulation from `a` targets `patch_parameter(p, x)` and `b` is a `patch_param` modulator
/// reading `(p, x)`. Only `patch_param` modulators have incoming edges, so a loop is a loop of
/// parameters driving themselves with no measurement in between; a `bus_meter` loop (a meter that
/// follows audio a target shapes) stays legal and is not reported. One issue per distinct loop,
/// naming its members in order from the first-declared one. The number of loops grows with the
/// factorial of a dense graph's size, so at most 64 are reported and the search stops after a
/// fixed number of steps; a graph with a loop always gets at least one issue.
#[must_use]
pub fn modulation_loops(def: &AudioGraphDef) -> Vec<DspGraphIssue> {
    let n = def.modulators.len();
    // Edges, by modulator index.
    let mut next: Vec<Vec<(usize, &DspTarget)>> = vec![Vec::new(); n];
    for m in def.modulations.iter().filter(|m| m.enabled) {
        let DspTarget::PatchParameter { patch, parameter } = &m.target else {
            continue;
        };
        let Some(from) = def.modulators.iter().position(|d| d.name == m.from) else {
            continue;
        };
        for (to, reader) in def.modulators.iter().enumerate() {
            if let Some(src) = &reader.patch_param
                && src.patch == *patch
                && src.parameter == *parameter
                && !next[from].iter().any(|(t, _)| *t == to)
            {
                next[from].push((to, &m.target));
            }
        }
    }
    let mut issues = Vec::new();
    // Enumerate simple directed cycles, rooted at their lowest declaration index. A path
    // never repeats a member, and cannot visit a smaller index, so rotations are emitted
    // exactly once while opposite directions remain distinct. No recursion on user data.
    let mut previous = vec![Vec::new(); n];
    for (from, edges) in next.iter().enumerate() {
        for &(to, _) in edges {
            previous[to].push(from);
        }
    }
    let mut on_path = vec![false; n];
    let mut steps = 0;
    'search: for start in 0..n {
        // Only explore nodes that can return to this root without a smaller member.
        // This avoids enumerating exponentially many dead-end paths in an acyclic graph.
        let mut returns = vec![false; n];
        returns[start] = true;
        let mut pending = vec![start];
        while let Some(node) = pending.pop() {
            for &from in &previous[node] {
                if from >= start && !returns[from] {
                    returns[from] = true;
                    pending.push(from);
                }
            }
        }
        let mut path = vec![(start, 0)];
        on_path[start] = true;
        while let Some(&(node, edge)) = path.last() {
            steps += 1;
            if steps > MAX_LOOP_STEPS {
                // Only a root that lies on a loop has paths to search.
                if issues.is_empty()
                    && let Some(members) = shortest_loop(start, &next, &returns)
                {
                    issues.push(loop_issue(def, &members, &next));
                }
                break 'search;
            }
            if let Some(&(to, _)) = next[node].get(edge) {
                if let Some(top) = path.last_mut() {
                    top.1 += 1;
                }
                if to == start {
                    let members: Vec<_> = path.iter().map(|(m, _)| *m).collect();
                    issues.push(loop_issue(def, &members, &next));
                    if issues.len() == MAX_LOOP_ISSUES {
                        break 'search;
                    }
                } else if to > start && returns[to] && !on_path[to] {
                    on_path[to] = true;
                    path.push((to, 0));
                }
            } else {
                on_path[node] = false;
                path.pop();
            }
        }
    }
    issues
}

/// The members of a shortest loop through `start` over the nodes marked in `returns`, in edge
/// order (breadth-first search).
fn shortest_loop(start: usize, next: &[Vec<(usize, &DspTarget)>], returns: &[bool]) -> Option<Vec<usize>> {
    let mut from = vec![None; next.len()];
    let mut queue = std::collections::VecDeque::from([start]);
    while let Some(node) = queue.pop_front() {
        for &(to, _) in &next[node] {
            if to == start {
                let mut members = vec![node];
                let mut at = node;
                while let Some(before) = from[at] {
                    members.push(before);
                    at = before;
                }
                members.reverse();
                return Some(members);
            }
            if to > start && returns[to] && from[to].is_none() {
                from[to] = Some(node);
                queue.push_back(to);
            }
        }
    }
    None
}

/// The issue for the loop `members` (modulator indices in edge order).
fn loop_issue(def: &AudioGraphDef, members: &[usize], next: &[Vec<(usize, &DspTarget)>]) -> DspGraphIssue {
    // Rotate so the first-declared member leads (a stable message whatever the search order).
    let lead = members
        .iter()
        .enumerate()
        .min_by_key(|(_, m)| **m)
        .map_or(0, |(i, _)| i);
    let ordered: Vec<usize> = members[lead..].iter().chain(&members[..lead]).copied().collect();
    let mut chain = String::new();
    let mut first_target = None;
    for (i, &m) in ordered.iter().enumerate() {
        let to = ordered[(i + 1) % ordered.len()];
        let via = next[m].iter().find(|(t, _)| *t == to).map(|(_, target)| *target);
        if first_target.is_none() {
            first_target = via.map(DspTarget::label);
        }
        let _ = write!(
            chain,
            "{:?} -> {} -> ",
            def.modulators[m].name,
            via.map_or_else(String::new, DspTarget::label)
        );
    }
    let _ = write!(chain, "{:?}", def.modulators[ordered[0]].name);
    DspGraphIssue {
        code: compile_codes::GRAPH_CYCLE,
        message: format!(
            "modulation loop through patch parameters: {chain}; a parameter may not drive itself \
             (remove or disable one modulation of the loop)"
        ),
        modulator: Some(def.modulators[ordered[0]].name.clone()),
        target: first_target,
    }
}

/// FNV-1a, 64 bit (public-domain hash by Fowler, Noll and Vo), over the bytes fed to it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Fnv64(u64);

impl Fnv64 {
    pub(crate) const fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }

    pub(crate) fn bytes(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.0 ^= u64::from(*b);
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }

    /// A length-prefixed string, so `("ab", "c")` and `("a", "bc")` differ.
    pub(crate) fn str(&mut self, s: &str) {
        self.u64(s.len() as u64);
        self.bytes(s.as_bytes());
    }

    pub(crate) fn u64(&mut self, v: u64) {
        self.bytes(&v.to_le_bytes());
    }

    pub(crate) fn f32(&mut self, v: f32) {
        self.bytes(&v.to_bits().to_le_bytes());
    }

    pub(crate) fn f64(&mut self, v: f64) {
        self.bytes(&v.to_bits().to_le_bytes());
    }

    pub(crate) const fn finish(self) -> u64 {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::dsp_graph::{
        BusMeterDef, ConstantDef, LayoutPos, MeterFigure, ModulationDef, ModulatorDef, ModulatorSource,
        PatchParamSourceDef,
    };

    fn param(name: &str, patch: &str, parameter: &str) -> ModulatorDef {
        ModulatorDef::new(
            name,
            ModulatorSource::PatchParam(PatchParamSourceDef {
                patch: patch.into(),
                parameter: parameter.into(),
            }),
        )
    }

    fn drive(from: &str, patch: &str, parameter: &str) -> ModulationDef {
        ModulationDef::new(
            DspTarget::PatchParameter {
                patch: patch.into(),
                parameter: parameter.into(),
            },
            from,
            0.5,
        )
    }

    fn targets() -> DspGraphTargets {
        let mut t = DspGraphTargets::default();
        t.buses.insert("World".into(), BTreeSet::new());
        t.patches.insert(
            "rover".into(),
            ["a", "b", "c"].iter().map(|s| (*s).to_owned()).collect(),
        );
        t
    }

    #[test]
    fn a_parameter_loop_is_one_cycle_issue() {
        // a -> b -> c -> a
        let def = AudioGraphDef {
            modulators: vec![
                param("pa", "rover", "a"),
                param("pb", "rover", "b"),
                param("pc", "rover", "c"),
            ],
            modulations: vec![
                drive("pa", "rover", "b"),
                drive("pb", "rover", "c"),
                drive("pc", "rover", "a"),
            ],
            ..AudioGraphDef::default()
        };
        let report = compile_document(&def, &targets());
        let cycles: Vec<_> = report
            .issues
            .iter()
            .filter(|i| i.code == compile_codes::GRAPH_CYCLE)
            .collect();
        assert_eq!(cycles.len(), 1, "{:?}", report.issues);
        assert_eq!(cycles[0].modulator.as_deref(), Some("pa"));
        assert_eq!(cycles[0].target.as_deref(), Some("patch_parameter(rover, b)"));
        assert!(cycles[0].message.contains("\"pb\""), "{}", cycles[0].message);
        assert!(!report.ok());
    }

    #[test]
    fn a_self_loop_is_a_cycle_and_a_disabled_edge_breaks_it() {
        let mut def = AudioGraphDef {
            modulators: vec![param("pa", "rover", "a")],
            modulations: vec![drive("pa", "rover", "a")],
            ..AudioGraphDef::default()
        };
        assert_eq!(modulation_loops(&def).len(), 1);
        def.modulations[0].enabled = false;
        assert!(modulation_loops(&def).is_empty());
    }

    #[test]
    fn chains_and_meter_loops_are_not_cycles() {
        let def = AudioGraphDef {
            modulators: vec![
                param("pa", "rover", "a"),
                param("pb", "rover", "b"),
                ModulatorDef::new(
                    "loud",
                    ModulatorSource::BusMeter(BusMeterDef {
                        bus: "World".into(),
                        figure: MeterFigure::PeakDb,
                        attack_secs: 0.01,
                        release_secs: 0.1,
                    }),
                ),
            ],
            modulations: vec![
                drive("pa", "rover", "b"),
                drive("pb", "rover", "c"),
                ModulationDef::new(DspTarget::BusVolume { bus: "World".into() }, "loud", -0.5),
            ],
            ..AudioGraphDef::default()
        };
        let report = compile_document(&def, &targets());
        assert!(report.ok(), "{:?}", report.issues);
        assert_eq!(report.modulators, 3);
        assert_eq!(report.targets, 3);
    }

    #[test]
    fn the_hash_follows_what_runs_not_the_layout() {
        let def = AudioGraphDef {
            modulators: vec![ModulatorDef::new(
                "k",
                ModulatorSource::Constant(ConstantDef { value: 1.0 }),
            )],
            modulations: vec![ModulationDef::new(
                DspTarget::BusVolume { bus: "World".into() },
                "k",
                2.0,
            )],
            ..AudioGraphDef::default()
        };
        let base = compile_document(&def, &targets()).graph_hash;
        assert_eq!(base.len(), 16);
        assert_eq!(
            compile_document(&def, &targets()).graph_hash,
            base,
            "deterministic"
        );
        let mut moved = def.clone();
        moved
            .layout
            .nodes
            .insert("mod:k".into(), LayoutPos { x: 1.0, y: 2.0 });
        assert_eq!(compile_document(&moved, &targets()).graph_hash, base);
        let mut amount = def.clone();
        amount.modulations[0].amount = 2.5;
        assert_ne!(compile_document(&amount, &targets()).graph_hash, base);
        let mut off = def.clone();
        off.modulations[0].enabled = false;
        assert_ne!(compile_document(&off, &targets()).graph_hash, base);
        let mut tick = def;
        tick.tick_hz = 30;
        assert_ne!(compile_document(&tick, &targets()).graph_hash, base);
    }

    /// Two loops through the same three modulators, opposite directions, are two loops
    /// (ADR-10788: one issue per distinct loop). Each direction uses its own edges:
    /// p0 to b to p1 to c to p2 to a to p0, and p0 to c to p2 to b to p1 to a to p0.
    #[test]
    fn two_opposite_parameter_loops_are_both_reported() {
        let def = AudioGraphDef {
            modulators: vec![
                param("p0", "rover", "a"),
                param("p1", "rover", "b"),
                param("p2", "rover", "c"),
            ],
            modulations: vec![
                drive("p0", "rover", "b"),
                drive("p1", "rover", "c"),
                drive("p2", "rover", "a"),
                drive("p0", "rover", "c"),
                drive("p2", "rover", "b"),
                drive("p1", "rover", "a"),
            ],
            ..AudioGraphDef::default()
        };
        let issues = modulation_loops(&def);
        let both_ways = issues
            .iter()
            .filter(|i| {
                i.code == compile_codes::GRAPH_CYCLE
                    && i.message.contains("p0")
                    && i.message.contains("p1")
                    && i.message.contains("p2")
            })
            .count();
        assert_eq!(both_ways, 2, "{issues:?}");
    }

    #[test]
    fn every_three_node_graph_reports_each_directed_simple_cycle_once() {
        // Independent reference: the complete list of directed cycles on three vertices,
        // rotated to their smallest vertex. Each edge subset must retain exactly its cycles.
        let cycles: &[&[usize]] = &[
            &[0],
            &[1],
            &[2],
            &[0, 1],
            &[0, 2],
            &[1, 2],
            &[0, 1, 2],
            &[0, 2, 1],
        ];
        for mask in 0u16..(1 << 9) {
            let has_edge = |from: usize, to: usize| mask & (1 << (from * 3 + to)) != 0;
            let mut def = AudioGraphDef {
                modulators: vec![
                    param("p0", "rover", "a"),
                    param("p1", "rover", "b"),
                    param("p2", "rover", "c"),
                ],
                ..AudioGraphDef::default()
            };
            for (from, name) in ["p0", "p1", "p2"].iter().enumerate() {
                for (to, parameter) in ["a", "b", "c"].iter().enumerate() {
                    if has_edge(from, to) {
                        // Parallel routes represent the same dependency, hence the same cycles.
                        def.modulations.push(drive(name, "rover", parameter));
                        def.modulations.push(drive(name, "rover", parameter));
                    }
                }
            }
            let expected = cycles
                .iter()
                .filter(|cycle| {
                    cycle
                        .iter()
                        .enumerate()
                        .all(|(i, &from)| has_edge(from, cycle[(i + 1) % cycle.len()]))
                })
                .count();
            let issues = modulation_loops(&def);
            assert_eq!(issues.len(), expected, "edge mask {mask:09b}: {issues:?}");
            let unique: BTreeSet<_> = issues.iter().map(|issue| &issue.message).collect();
            assert_eq!(unique.len(), expected, "no duplicate rotations: {mask:09b}");
        }
    }

    #[test]
    fn dense_acyclic_parameter_graph_has_no_cycles() {
        let mut def = AudioGraphDef::default();
        for i in 0..22 {
            def.modulators
                .push(param(&format!("p{i}"), "rover", &format!("x{i}")));
            for to in (i + 1)..22 {
                def.modulations
                    .push(drive(&format!("p{i}"), "rover", &format!("x{to}")));
            }
        }
        assert!(modulation_loops(&def).is_empty());
    }

    /// The number of loops in a dense graph grows with the factorial of its size: the search
    /// stops at its limits and still says that there is a loop.
    #[test]
    fn a_dense_cyclic_graph_reports_a_bounded_number_of_loops() {
        let mut def = AudioGraphDef::default();
        for from in 0..14 {
            def.modulators
                .push(param(&format!("p{from}"), "rover", &format!("x{from}")));
            for to in (0..14).filter(|&to| to != from) {
                def.modulations
                    .push(drive(&format!("p{from}"), "rover", &format!("x{to}")));
            }
        }
        assert!(def.validate().is_empty(), "within the document's limits");
        let (done, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || done.send(modulation_loops(&def).len()));
        let found = result
            .recv_timeout(std::time::Duration::from_secs(20))
            .expect("the search ends");
        assert_eq!(found, 64);
    }

    /// A single long loop is found behind the many paths of a dense graph that end nowhere.
    #[test]
    fn a_loop_is_reported_whatever_the_search_limit() {
        // p0 enters a dense cluster p1..p14 whose only way out to p15, and so back to p0, is p2: a
        // depth-first search spends its steps inside the cluster first.
        let mut def = AudioGraphDef::default();
        for from in 0..16 {
            def.modulators
                .push(param(&format!("p{from}"), "rover", &format!("x{from}")));
        }
        for from in 1..15 {
            for to in (1..15).filter(|&to| to != from) {
                def.modulations
                    .push(drive(&format!("p{from}"), "rover", &format!("x{to}")));
            }
        }
        for (from, to) in [(0, 1), (2, 15), (15, 0)] {
            def.modulations
                .push(drive(&format!("p{from}"), "rover", &format!("x{to}")));
        }
        let (done, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || done.send(modulation_loops(&def)));
        let found = result
            .recv_timeout(std::time::Duration::from_secs(20))
            .expect("the search ends");
        assert!(!found.is_empty());
        assert!(found.iter().all(|issue| issue.code == compile_codes::GRAPH_CYCLE));
    }
}
