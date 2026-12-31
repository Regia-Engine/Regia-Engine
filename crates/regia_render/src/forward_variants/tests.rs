// SPDX-License-Identifier: MPL-2.0
//! Tests of the per-frame forward variants (ADR-10767), with the size guard over every keyed
//! variant the Adreno forward sets can compose.

use std::collections::{HashMap, HashSet};

use super::*;

#[test]
fn every_device_composes_per_frame_variants_unless_the_environment_says_full() {
    assert_eq!(forward_variant_mode_for(None), ForwardVariantMode::PerFrame);
    assert_eq!(forward_variant_mode_for(Some("1")), ForwardVariantMode::PerFrame);
    assert_eq!(
        forward_variant_mode_for(Some("true")),
        ForwardVariantMode::PerFrame
    );
    assert_eq!(forward_variant_mode_for(Some(" 0 ")), ForwardVariantMode::Full);
    assert_eq!(forward_variant_mode_for(Some("false")), ForwardVariantMode::Full);
    assert_eq!(
        forward_variant_mode_for(Some("maybe")),
        ForwardVariantMode::PerFrame
    );
    assert_eq!(ForwardVariantMode::PerFrame.name(), "per_frame");
    assert_eq!(ForwardVariantMode::Full.name(), "full");
}

#[test]
fn a_frame_uses_a_block_exactly_when_its_uniform_test_passes() {
    let none = FrameExtrasInputs::default();
    assert_eq!(frame_extras(&none), ForwardExtras::NONE);
    let at = |view_mode: [f32; 4]| {
        frame_extras(&FrameExtrasInputs {
            view_mode,
            ..FrameExtrasInputs::default()
        })
    };
    // `u32(x + 0.5) != 0u` in the shader: 0.49 rounds to 0, 0.5 to 1.
    assert_eq!(at([0.49, 0.0, 0.0, 0.0]), ForwardExtras::NONE);
    assert_eq!(at([0.5, 0.0, 0.0, 0.0]), ForwardExtras::DEBUG_VIEWS);
    assert_eq!(at([10.0, 0.0, 0.0, 0.0]), ForwardExtras::DEBUG_VIEWS);
    assert_eq!(at([0.0, 1.0, 0.0, 0.0]), ForwardExtras::EXTRA_LIGHTS);
    assert_eq!(at([0.0, 0.4, 0.0, 0.0]), ForwardExtras::NONE);
    // `view_mode.z > 0.5`.
    assert_eq!(at([0.0, 0.0, 0.5, 0.0]), ForwardExtras::NONE);
    assert_eq!(at([0.0, 0.0, 2.0, 0.0]), ForwardExtras::AMBIENT_VOLUMES);
    let all = frame_extras(&FrameExtrasInputs {
        view_mode: [3.0, 2.0, 1.0, 0.0],
        far_band: true,
        mesh_occluders: true,
        baked_volume: true,
        pane_trace: true,
    });
    assert_eq!(all, ForwardExtras::ALL.without(ForwardExtras::CARD_MAPS));
    assert_eq!(
        all.names(),
        [
            "debug_views",
            "extra_lights",
            "ambient_volumes",
            "far_band",
            "interior_bake",
            "mesh_occluders",
            "pane_trace"
        ]
    );
    // Reflection occlusion (`interior_half.w` bit 3) is the pane trace's test.
    let panes = frame_extras(&FrameExtrasInputs {
        pane_trace: true,
        ..FrameExtrasInputs::default()
    });
    assert_eq!(panes, ForwardExtras::PANE_TRACE);
}

#[test]
fn the_sets_are_bit_flags_over_the_blocks() {
    assert_eq!(ForwardExtras::every().count(), 256);
    let mut bits = 0;
    for block in FORWARD_EXTRA_BLOCKS {
        assert_eq!(block.flag.bits().count_ones(), 1, "{}", block.name);
        assert_eq!(bits & block.flag.bits(), 0, "{} shares a bit", block.name);
        bits |= block.flag.bits();
    }
    assert_eq!(ForwardExtras::from_bits(bits), ForwardExtras::ALL);
    assert_eq!(ForwardExtras::from_bits(0xff), ForwardExtras::ALL);
    assert!(ForwardExtras::ALL.contains(ForwardExtras::FAR_BAND));
    assert!(!ForwardExtras::NONE.contains(ForwardExtras::FAR_BAND));
    assert_eq!(
        ForwardExtras::DEBUG_VIEWS
            .union(ForwardExtras::INTERIOR_BAKE)
            .bits(),
        0b1_0001
    );
    assert_eq!(ForwardExtras::MESH_OCCLUDERS.bits(), 32);
    // The far band lives inside the occluder walk: a far band frame keeps the occluders.
    let far = frame_extras(&FrameExtrasInputs {
        far_band: true,
        ..FrameExtrasInputs::default()
    });
    assert_eq!(far, ForwardExtras::FAR_BAND.union(ForwardExtras::MESH_OCCLUDERS));
    let near = frame_extras(&FrameExtrasInputs {
        mesh_occluders: true,
        ..FrameExtrasInputs::default()
    });
    assert_eq!(near, ForwardExtras::MESH_OCCLUDERS);
}

#[test]
fn the_off_defines_are_declared_forward_axes_the_shader_tests() {
    let source = include_str!("../../shaders/lab_forward.wgsl");
    for block in FORWARD_EXTRA_BLOCKS {
        assert!(
            crate::forward_permutations::FORWARD_AXES
                .iter()
                .any(|axis| axis.name == block.off_def),
            "{} is a declared forward axis",
            block.off_def
        );
        assert!(
            source.contains(&format!("#ifndef {}", block.off_def))
                || source.contains(&format!("#ifdef {}", block.off_def)),
            "lab_forward.wgsl reads {}",
            block.off_def
        );
    }
}

#[test]
fn an_unkeyed_module_goes_without_the_five_adreno_blocks_only_on_adreno() {
    // Off Adreno (this test process) an unkeyed module keeps every block in either mode.
    assert!(!crate::shader_workarounds::sun_shadow_pcf_only());
    let mut defs = HashMap::new();
    settle_defs(&mut defs);
    assert!(defs.is_empty(), "{defs:?}");
    assert!(unkeyed_off(true, true) == UNKEYED_OFF);
    assert!(unkeyed_off(true, false) == ForwardExtras::NONE);
    assert!(unkeyed_off(false, true) == ForwardExtras::NONE);
    assert!(unkeyed_off(false, false) == ForwardExtras::NONE);
    let mut defs = HashMap::new();
    add_off_defs(&mut defs, ForwardExtras::ALL.without(UNKEYED_OFF));
    assert_eq!(defs.len(), 5);
    assert!(
        !defs.contains_key("FORWARD_NO_MESH_OCCLUDERS"),
        "unkeyed families keep the mesh occluders they had in v0.7.3"
    );
    assert_eq!(
        ForwardExtras::ALL.without(UNKEYED_OFF),
        ForwardExtras::MESH_OCCLUDERS
            .union(ForwardExtras::PANE_TRACE)
            .union(ForwardExtras::CARD_MAPS),
        "nor the pane trace, which every module had before ADR-10861"
    );
}

#[test]
fn a_keyed_module_gets_the_off_defines_of_its_missing_blocks_only() {
    let mut defs = HashMap::new();
    add_extras_defs(&mut defs, ForwardExtras::ALL);
    settle_defs(&mut defs);
    assert!(defs.is_empty(), "the full module adds no define: {defs:?}");
    let mut defs = HashMap::new();
    add_extras_defs(
        &mut defs,
        ForwardExtras::EXTRA_LIGHTS.union(ForwardExtras::FAR_BAND),
    );
    settle_defs(&mut defs);
    let mut names: Vec<&str> = defs.keys().map(String::as_str).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "FORWARD_NO_AMBIENT_VOLUMES",
            "FORWARD_NO_CARD_MAPS",
            "FORWARD_NO_DEBUG_VIEWS",
            "FORWARD_NO_INTERIOR_BAKE",
            "FORWARD_NO_MESH_OCCLUDERS",
            "FORWARD_NO_PANE_TRACE"
        ]
    );
}

#[test]
fn the_counts_by_set_are_sorted_and_summed() {
    let counts = count_by_extras(
        [
            ForwardExtras::ALL,
            ForwardExtras::NONE,
            ForwardExtras::ALL,
            ForwardExtras::FAR_BAND,
        ]
        .into_iter(),
    );
    assert_eq!(
        counts,
        [
            (ForwardExtras::NONE, 1),
            (ForwardExtras::FAR_BAND, 1),
            (ForwardExtras::ALL, 2)
        ]
    );
}

/// Expressions reachable from `function` through calls, each callee counted once (the measure
/// ADR-10754 calibrated on the Fairphone 5), and with every call expanded (an upper bound on what
/// a compiler that inlines everything sees).
fn reached(module: &naga::Module, function: &naga::Function) -> (usize, usize) {
    fn calls(block: &naga::Block, out: &mut Vec<naga::Handle<naga::Function>>) {
        for statement in block.iter() {
            match statement {
                naga::Statement::Call { function, .. } => out.push(*function),
                naga::Statement::Block(inner) => calls(inner, out),
                naga::Statement::If { accept, reject, .. } => {
                    calls(accept, out);
                    calls(reject, out);
                }
                naga::Statement::Switch { cases, .. } => {
                    for case in cases {
                        calls(&case.body, out);
                    }
                }
                naga::Statement::Loop { body, continuing, .. } => {
                    calls(body, out);
                    calls(continuing, out);
                }
                _ => {}
            }
        }
    }
    fn inlined(
        module: &naga::Module,
        function: &naga::Function,
        memo: &mut HashMap<naga::Handle<naga::Function>, usize>,
    ) -> usize {
        let mut callees = Vec::new();
        calls(&function.body, &mut callees);
        let mut total = function.expressions.len();
        for callee in callees {
            let size = match memo.get(&callee) {
                Some(size) => *size,
                None => {
                    let size = inlined(module, &module.functions[callee], memo);
                    memo.insert(callee, size);
                    size
                }
            };
            total += size;
        }
        total
    }
    let mut seen = HashSet::new();
    let mut stack = vec![function];
    let mut once = 0;
    while let Some(f) = stack.pop() {
        once += f.expressions.len();
        let mut callees = Vec::new();
        calls(&f.body, &mut callees);
        for callee in callees {
            if seen.insert(callee) {
                stack.push(&module.functions[callee]);
            }
        }
    }
    (once, inlined(module, function, &mut HashMap::new()))
}

/// The two keyed Adreno forward sets of `shader_check::shader_sources` (opaque `ALPHA_TEST`,
/// `GPU_DRIVEN`) composed with `extras`: `(set, entry, once, inlined)` per fragment entry.
fn adreno_sizes(extras: ForwardExtras) -> Vec<(&'static str, String, usize, usize)> {
    let mut out = Vec::new();
    for (name, source, defs) in crate::shader_check::shader_sources() {
        if name != "lab_forward.wgsl" || !defs.contains_key(crate::shader_workarounds::FORWARD_TRIM_DEF) {
            continue;
        }
        let set = if defs.contains_key("GPU_DRIVEN") {
            "GPU_DRIVEN"
        } else {
            "ALPHA_TEST"
        };
        let mut defs = defs.clone();
        add_off_defs(&mut defs, extras);
        let module = crate::shader_lib::compose_source(source, name, defs)
            .unwrap_or_else(|e| panic!("{set} {:?} composes: {e}", extras.names()));
        for entry in &module.entry_points {
            if entry.stage == naga::ShaderStage::Fragment {
                let (once, inlined) = reached(&module, &entry.function);
                out.push((set, entry.name.clone(), once, inlined));
            }
        }
    }
    out
}

#[test]
fn a_set_past_the_ceiling_drops_blocks_in_order_and_says_which() {
    // A fake measure: 100 for the base, +10 per block, +50 for the far band.
    let size = |e: ForwardExtras| {
        let mut s = 100 + 10 * e.bits().count_ones() as usize;
        if e.contains(ForwardExtras::FAR_BAND) {
            s += 50;
        }
        Some(s)
    };
    assert_eq!(
        fit_under(ForwardExtras::ALL, 1000, size),
        (ForwardExtras::ALL, ForwardExtras::NONE)
    );
    let all = fit_under(ForwardExtras::ALL, 150, size);
    assert_eq!(all.0.union(all.1), ForwardExtras::ALL);
    assert!(
        all.1.contains(ForwardExtras::FAR_BAND),
        "the far band goes first: {all:?}"
    );
    assert!(size(all.0).is_some_and(|s| s <= 150), "{all:?}");
    // Dropping the occluders takes the far band with them.
    let (kept, dropped) = fit_under(ForwardExtras::ALL, 105, size);
    assert!(!kept.contains(ForwardExtras::FAR_BAND) && !kept.contains(ForwardExtras::MESH_OCCLUDERS));
    assert_eq!(kept.union(dropped), ForwardExtras::ALL);
    // A set that does not compose drops everything it can.
    assert_eq!(
        fit_under(ForwardExtras::DEBUG_VIEWS, 1000, |_| None).0,
        ForwardExtras::NONE
    );
}

#[test]
fn every_keyed_adreno_variant_fits_and_the_base_has_headroom() {
    let mut over = Vec::new();
    let mut table = Vec::new();
    let mut transmit_short = Vec::new();
    // Keep the measured drop budget on its original block domain; card sets also retain their
    // material model and pass the same expression ceiling below.
    // Every set measured once, on as many threads as there are cores.
    let measured = in_parallel(ForwardExtras::every().collect(), |extras| {
        (adreno_variant_sizes(extras), adreno_sizes(extras))
    });
    let cached: HashMap<ForwardExtras, Option<[usize; 2]>> = measured
        .iter()
        .map(|(extras, (fit, _))| (*extras, *fit))
        .collect();
    let main = |e: ForwardExtras| cached[&e].map(|s| s[0]);
    let transmit = |e: ForwardExtras| cached[&e].map(|s| s[1]);
    for (extras, (fit_sizes, sizes)) in &measured {
        let extras = *extras;
        assert_eq!(
            sizes.iter().map(|(set, ..)| *set).collect::<HashSet<_>>().len(),
            2,
            "shader_sources lists the opaque and GPU-driven Adreno sets (ADR-1749)"
        );
        let largest = |transmit_add: bool| {
            sizes
                .iter()
                .filter(|(_, entry, ..)| (entry == "fs_transmit_add") == transmit_add)
                .map(|(.., once, _)| *once)
                .max()
                .unwrap_or(0)
        };
        assert_eq!(
            *fit_sizes,
            Some([largest(false), largest(true)]),
            "{:?}",
            extras.names()
        );
        for (set, entry, once, inlined) in sizes {
            table.push(format!("{:>3} {set} {entry} {once} {inlined}", extras.bits()));
            if extras == ForwardExtras::NONE && *once > ADRENO_VARIANT_BUDGET {
                over.push(format!(
                    "base {set} {entry}: {once} > budget {ADRENO_VARIANT_BUDGET}"
                ));
            }
        }
        // What a frame using `extras` composes on Adreno links: every entry at or under the
        // ceiling, `fs_transmit_add` with its own fit of the set's blocks.
        let (kept, dropped) = fit_under(extras, ADRENO_LINKED_MAIN, main);
        let (kept_t, dropped_t) = fit_in_order(kept, transmit_add_ceiling, &TRANSMIT_DROP_ORDER, transmit);
        let kept_size = main(kept).unwrap_or(usize::MAX);
        let kept_t_size = transmit(kept_t).unwrap_or(usize::MAX);
        table.push(format!(
            "FIT {:>3} {:?} -> kept {:?} ({kept_size}) dropped {:?}; transmit add kept {:?} ({kept_t_size}) dropped {:?}",
            extras.bits(),
            extras.names(),
            kept.names(),
            dropped.names(),
            kept_t.names(),
            dropped_t.names()
        ));
        if kept_size > ADRENO_LINKED_MAIN || kept_t_size > transmit_add_ceiling(kept_t) {
            over.push(format!(
                "{:?} composes {kept_size} / {kept_t_size} past {ADRENO_LINKED_MAIN} / {}",
                extras.names(),
                transmit_add_ceiling(kept_t)
            ));
        }
        // ADR-10861: without the pane trace (reflection occlusion off: every mobile preset) the
        // `lab transmit add (depth)` pipeline keeps at least what it kept with the trace, and the
        // sets where it still keeps less than the main pipelines are counted below.
        if !extras.contains(ForwardExtras::PANE_TRACE) {
            let traced = extras.union(ForwardExtras::PANE_TRACE);
            let (kept_traced, _) = fit_under(traced, ADRENO_LINKED_MAIN, main);
            let (kept_t_traced, _) =
                fit_in_order(kept_traced, transmit_add_ceiling, &TRANSMIT_DROP_ORDER, transmit);
            if !kept_t.contains(kept_t_traced.without(ForwardExtras::PANE_TRACE)) {
                over.push(format!(
                    "{:?}: the transmit add keeps {:?} without the trace, {:?} with it",
                    extras.names(),
                    kept_t.names(),
                    kept_t_traced.names()
                ));
            }
            if extras.contains(ForwardExtras::CARD_MAPS) && !kept_t.contains(ForwardExtras::CARD_MAPS) {
                over.push(format!("card math was dropped for {:?}", extras.names()));
            }
            if dropped_t != ForwardExtras::NONE && !extras.contains(ForwardExtras::CARD_MAPS) {
                transmit_short.push(format!("{:?} drops {:?}", extras.names(), dropped_t.names()));
            }
        }
    }
    println!(
        "TRANSMIT_ADD_SHORT {} (ceiling {ADRENO_TRANSMIT_SHORT_SETS})\n{}",
        transmit_short.len(),
        transmit_short.join("\n")
    );
    if transmit_short.len() > ADRENO_TRANSMIT_SHORT_SETS {
        over.push(format!(
            "{} sets without the pane trace drop a block on the transmit add, more than {ADRENO_TRANSMIT_SHORT_SETS}",
            transmit_short.len()
        ));
    }
    // Every block alone fits both entries without dropping, and so do the mesh occluders with
    // the far band (a far band frame always has them) in every entry but `fs_transmit_add`.
    for block in FORWARD_EXTRA_BLOCKS {
        for (name, size, limit) in [
            (
                "main",
                &main as &dyn Fn(ForwardExtras) -> Option<usize>,
                ADRENO_LINKED_MAIN,
            ),
            ("transmit add", &transmit, ADRENO_LINKED),
        ] {
            let (_, dropped) = fit_in_order(block.flag, |_| limit, &TRANSMIT_DROP_ORDER, size);
            if dropped != ForwardExtras::NONE {
                over.push(format!(
                    "{} alone drops {:?} ({name})",
                    block.name,
                    dropped.names()
                ));
            }
        }
    }
    let far = ForwardExtras::FAR_BAND.union(ForwardExtras::MESH_OCCLUDERS);
    if fit_under(far, ADRENO_LINKED_MAIN, main).1 != ForwardExtras::NONE {
        over.push("the far band with the mesh occluders drops a block (main)".to_string());
    }
    println!("FORWARD_VARIANT_SIZES\n{}", table.join("\n"));
    assert!(
        over.is_empty(),
        "Adreno forward variants (ceilings {ADRENO_LINKED_MAIN} / {ADRENO_LINKED}, base budget {ADRENO_VARIANT_BUDGET}): {over:#?}"
    );
}

/// The Adreno 643 compiler crashes (SIGSEGV in `CreateQGLCShader`) building any forward pipeline
/// whose extra-light shadow calls `receiver_plane_slope`; the inline form links (ADR-10767, an
/// on-phone bisect). The Adreno sets must keep the inline form, and the others the call (their
/// SPIR-V is unchanged).
#[test]
fn the_adreno_extra_light_shadow_keeps_its_inline_receiver_slope() {
    let calls_slope = |module: &naga::Module| {
        let (_, shadow) = module
            .functions
            .iter()
            .find(|(_, f)| f.name.as_deref() == Some("extra_dir_shadow"))
            .expect("the extra-light shadow is composed");
        let mut blocks = vec![&shadow.body];
        let mut found = false;
        while let Some(block) = blocks.pop() {
            for statement in block.iter() {
                match statement {
                    naga::Statement::Call { function, .. } => {
                        found |= module.functions[*function]
                            .name
                            .as_deref()
                            .is_some_and(|name| name.starts_with("receiver_plane_slope"));
                    }
                    naga::Statement::Block(inner) => blocks.push(inner),
                    naga::Statement::If { accept, reject, .. } => {
                        blocks.push(accept);
                        blocks.push(reject);
                    }
                    naga::Statement::Switch { cases, .. } => {
                        blocks.extend(cases.iter().map(|case| &case.body))
                    }
                    naga::Statement::Loop { body, continuing, .. } => {
                        blocks.push(body);
                        blocks.push(continuing);
                    }
                    _ => {}
                }
            }
        }
        found
    };
    let compose = |adreno: bool| {
        let mut defs: HashMap<String, naga_oil::compose::ShaderDefValue> = HashMap::new();
        defs.insert(
            "ALPHA_TEST".to_string(),
            naga_oil::compose::ShaderDefValue::Bool(true),
        );
        if adreno {
            for name in crate::shader_workarounds::workaround_defs(true) {
                defs.insert((*name).to_string(), naga_oil::compose::ShaderDefValue::Bool(true));
            }
        }
        add_off_defs(&mut defs, ForwardExtras::EXTRA_LIGHTS);
        crate::shader_lib::compose_source(
            include_str!("../../shaders/lab_forward.wgsl"),
            "lab_forward.wgsl",
            defs,
        )
        .expect("the forward shader composes")
    };
    assert!(!calls_slope(&compose(true)), "Adreno: the inline slope");
    assert!(
        calls_slope(&compose(false)),
        "elsewhere: the shared function, as before"
    );
}

/// `f` of every item of `items`, on up to as many threads as there are cores, in `items` order.
fn in_parallel<T, R>(items: Vec<T>, f: impl Fn(T) -> R + Sync) -> Vec<(T, R)>
where
    T: Copy + Send + Sync,
    R: Send,
{
    let threads = std::thread::available_parallelism()
        .map_or(4, std::num::NonZeroUsize::get)
        .min(16);
    let chunk = items.len().div_ceil(threads).max(1);
    std::thread::scope(|scope| {
        let handles: Vec<_> = items
            .chunks(chunk)
            .map(|part| {
                let f = &f;
                scope.spawn(move || part.iter().map(|item| (*item, f(*item))).collect::<Vec<_>>())
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|handle| handle.join().unwrap_or_else(|e| std::panic::resume_unwind(e)))
            .collect()
    })
}

/// The sets without the pane trace whose `fs_transmit_add` still drops a block the main entries
/// keep (ADR-10861: without the trace the entry is `fs_main` + 46 under its own ceiling, 10 743;
/// the mesh occluders with debug views and ambient volumes (with or without the far band, a
/// debug-view frame) and with ambient volumes and the far band reach 10 750-10 755). An upper
/// bound: lower it when an Adreno size cut lands.
const ADRENO_TRANSMIT_SHORT_SETS: usize = 3;

/// The single blocks a family cannot compose alone on Adreno (ADR-10861): the lightmap shade of
/// the visibility resolve has the largest base (10 528), 173 under the ceiling.
const FAMILY_SINGLE_DROPS: [(ForwardFamily, ForwardExtras); 2] = [
    (ForwardFamily::VisbufferLightmap, ForwardExtras::DEBUG_VIEWS),
    (ForwardFamily::VisbufferLightmap, ForwardExtras::EXTRA_LIGHTS),
];

/// Upper bound on the `(family, set)` pairs (11 families x 64 sets) that drop a block
/// (ADR-10861), `detail_uv1`'s included (ADR-16444). Lower it when an Adreno size cut lands.
const FAMILY_DROP_PAIRS: usize = 312;

/// The same bound for the weathering family's own 64 sets (ADR-16670), counted apart so that the
/// layer cannot use up headroom of the eleven families above. Every one of them holds the mesh
/// occluders: the weathered base (9 450) leaves room for them alone, or with the ambient volumes
/// and the interior bake, and for any set without them.
const WEATHERING_DROP_PAIRS: usize = 28;

/// ADR-10861: every forward family's Adreno composition, for every block set a frame can give it
/// (the pane trace changes no family entry), measured; what [`family_extras`] keeps of each is
/// under the ceiling, the base and every block but the mesh occluders fit every family without a
/// drop (but [`FAMILY_SINGLE_DROPS`]), and no more than [`FAMILY_DROP_PAIRS`] pairs (and
/// [`WEATHERING_DROP_PAIRS`] of the weathering family) drop a block (mostly the mesh occluders'
/// 1 074 expressions with another block). Prints the table.
#[test]
fn every_family_variant_fits_under_the_adreno_ceiling() {
    let sets: Vec<ForwardExtras> = ForwardExtras::every()
        .filter(|e| !e.contains(ForwardExtras::PANE_TRACE))
        .collect();
    let pairs: Vec<(ForwardFamily, ForwardExtras)> = ForwardFamily::EVERY
        .iter()
        .flat_map(|family| sets.iter().map(move |set| (*family, *set)))
        .collect();
    let measured: HashMap<(ForwardFamily, ForwardExtras), Option<usize>> =
        in_parallel(pairs, |(family, set)| adreno_family_size(family, set))
            .into_iter()
            .collect();
    let mut over = Vec::new();
    let mut table = Vec::new();
    // The original drop-count budget remains over its original 64 sets; the additional card
    // sets must fit the same ceiling while retaining the material model.
    let mut drops: Vec<String> = Vec::new();
    let mut weathering_drops = 0;
    for family in ForwardFamily::EVERY {
        let size = |set: ForwardExtras| measured[&(family, set)];
        let base = size(ForwardExtras::NONE);
        match base {
            Some(base) if base <= ADRENO_FAMILY_LINKED => {}
            other => over.push(format!(
                "{} base {other:?} past {ADRENO_FAMILY_LINKED}",
                family.name()
            )),
        }
        for block in FORWARD_EXTRA_BLOCKS {
            if block.flag == ForwardExtras::MESH_OCCLUDERS || block.flag == ForwardExtras::PANE_TRACE {
                continue;
            }
            let (_, dropped) = fit_under(block.flag, ADRENO_FAMILY_LINKED, size);
            if dropped != ForwardExtras::NONE && !FAMILY_SINGLE_DROPS.contains(&(family, block.flag)) {
                over.push(format!(
                    "{}: {} alone drops {:?}",
                    family.name(),
                    block.name,
                    dropped.names()
                ));
            }
        }
        for set in &sets {
            let (kept, dropped) = fit_under(*set, ADRENO_FAMILY_LINKED, size);
            let kept_size = size(kept).unwrap_or(usize::MAX);
            table.push(format!(
                "{} {:>2} {:?} {:?} -> kept {:?} ({kept_size}) dropped {:?}",
                family.name(),
                set.bits(),
                set.names(),
                size(*set),
                kept.names(),
                dropped.names()
            ));
            if kept_size > ADRENO_FAMILY_LINKED {
                over.push(format!("{} {:?} keeps {kept_size}", family.name(), set.names()));
            }
            if set.contains(ForwardExtras::CARD_MAPS) && !kept.contains(ForwardExtras::CARD_MAPS) {
                over.push(format!(
                    "{} dropped card math for {:?}",
                    family.name(),
                    set.names()
                ));
            }
            if dropped != ForwardExtras::NONE && !set.contains(ForwardExtras::CARD_MAPS) {
                drops.push(format!(
                    "{} {:?} drops {:?}",
                    family.name(),
                    set.names(),
                    dropped.names()
                ));
                if family == ForwardFamily::Weathering {
                    weathering_drops += 1;
                }
            }
        }
    }
    println!("FORWARD_FAMILY_SIZES\n{}", table.join("\n"));
    println!("FORWARD_FAMILY_DROPS {}\n{}", drops.len(), drops.join("\n"));
    let other_drops = drops.len() - weathering_drops;
    if other_drops > FAMILY_DROP_PAIRS {
        over.push(format!(
            "{other_drops} (family, set) pairs drop a block, more than {FAMILY_DROP_PAIRS}"
        ));
    }
    if weathering_drops > WEATHERING_DROP_PAIRS {
        over.push(format!(
            "{weathering_drops} weathering sets drop a block, more than {WEATHERING_DROP_PAIRS}"
        ));
    }
    // A material graph composes every block when its module fits (`compose_full_if_it_fits`):
    // the validation gate's sample graph does.
    let graph_all = measured[&(
        ForwardFamily::Graph,
        ForwardExtras::ALL.without(ForwardExtras::PANE_TRACE.union(ForwardExtras::CARD_MAPS)),
    )];
    if !graph_all.is_some_and(|size| size <= ADRENO_FAMILY_LINKED) {
        over.push(format!("the sample graph with every block: {graph_all:?}"));
    }
    for (family, block) in FAMILY_SINGLE_DROPS {
        if fit_under(block, ADRENO_FAMILY_LINKED, |set| measured[&(family, set)]).1 == ForwardExtras::NONE {
            over.push(format!(
                "{} keeps {:?} alone now: take it off FAMILY_SINGLE_DROPS",
                family.name(),
                block.names()
            ));
        }
    }
    assert!(
        over.is_empty(),
        "Adreno forward families (ceiling {ADRENO_FAMILY_LINKED}): {over:#?}"
    );
}

#[test]
fn the_families_cover_every_entry_their_pipelines_draw_with_and_compose() {
    for family in ForwardFamily::EVERY {
        let (source, file, mut defs) = family.composition();
        add_off_defs(&mut defs, ForwardExtras::NONE);
        let module = crate::shader_lib::compose_source(&source, file, defs)
            .unwrap_or_else(|e| panic!("{} composes: {e}", family.name()));
        let fragments: Vec<&str> = module
            .entry_points
            .iter()
            .filter(|entry| entry.stage == naga::ShaderStage::Fragment)
            .map(|entry| entry.name.as_str())
            .collect();
        assert!(
            family.entries().iter().any(|entry| fragments.contains(entry)),
            "{}: none of {:?} in {fragments:?}",
            family.name(),
            family.entries()
        );
        assert!(
            adreno_family_size(family, ForwardExtras::NONE).is_some(),
            "{} measures",
            family.name()
        );
    }
    // Off Adreno (this process) a family composes the frame's set unchanged, except a graph
    // in per-frame mode, which composes every block (`compose_full_if_it_fits`).
    if !crate::shader_workarounds::sun_shadow_pcf_only() {
        for family in ForwardFamily::EVERY {
            for set in [
                ForwardExtras::NONE,
                ForwardExtras::MESH_OCCLUDERS,
                ForwardExtras::ALL,
            ] {
                let want = if family == ForwardFamily::Graph && per_frame() {
                    ForwardExtras::ALL
                } else {
                    set
                };
                assert_eq!(family_extras(set, family), (want, ForwardExtras::NONE));
            }
        }
    }
}

#[test]
fn the_transmit_add_fit_drops_the_pane_trace_first() {
    // A fake measure where the pane trace alone puts the set over.
    let size = |e: ForwardExtras| {
        Some(
            100 + if e.contains(ForwardExtras::PANE_TRACE) {
                50
            } else {
                0
            } + e.bits().count_ones() as usize,
        )
    };
    let used = ForwardExtras::PANE_TRACE.union(ForwardExtras::EXTRA_LIGHTS);
    let (kept, dropped) = fit_in_order(used, |_| 120, &TRANSMIT_DROP_ORDER, size);
    assert_eq!(kept, ForwardExtras::EXTRA_LIGHTS);
    assert_eq!(dropped, ForwardExtras::PANE_TRACE);
    // The main entries' order never names it: their size does not depend on it.
    assert!(!DROP_ORDER.contains(&ForwardExtras::PANE_TRACE));
}

/// The agent book must name the variant size test that exists. It currently names
/// `every_keyed_adreno_variant_stays_under_the_budget`, which is not a test in this module.
#[test]
fn the_forward_variants_book_names_the_variant_size_test() {
    let book = include_str!("../../../../book/agents/forward-variants.md");
    assert!(
        book.contains("every_keyed_adreno_variant_fits_and_the_base_has_headroom"),
        "book/agents/forward-variants.md does not name the variant size test"
    );
    assert!(
        !book.contains("every_keyed_adreno_variant_stays_under_the_budget"),
        "book/agents/forward-variants.md names a variant size test that does not exist"
    );
}

#[test]
fn families_that_exclude_hair_do_not_compile_card_map_math() {
    for name in ["VISBUFFER", "OIT"] {
        let mut defs = HashMap::from([(name.to_string(), ShaderDefValue::Bool(true))]);
        add_extras_defs(&mut defs, ForwardExtras::ALL);
        assert!(defs.contains_key("FORWARD_NO_CARD_MAPS"), "{name}");
    }
}
