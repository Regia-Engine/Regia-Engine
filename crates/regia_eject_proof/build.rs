// SPDX-License-Identifier: MPL-2.0
//! Ejects every corpus graph and writes the generated modules where the crate includes them, so
//! `cargo test` compiles the generator's output as ordinary Rust.

use std::fmt::Write as _;
use std::path::PathBuf;

use regia_ai::LogicGraph;
use regia_templates::logic_eject::{EjectOptions, eject_logic_graph};

#[path = "src/corpus.rs"]
mod corpus;
#[path = "src/tasks.rs"]
mod tasks;

fn main() {
    for path in [
        "build.rs",
        "src/corpus.rs",
        "src/tasks.rs",
        "fixtures/logic.example.ron",
    ] {
        println!("cargo:rerun-if-changed={path}");
    }
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("cargo sets OUT_DIR for a build script"));
    let registry = tasks::registry();
    let (mut mods, mut graphs, mut sources) = (String::new(), String::new(), String::new());
    let mut errors = Vec::new();
    for (i, graph) in corpus::corpus().iter().enumerate() {
        let compiled = match LogicGraph::compile(&graph.def, &registry) {
            Ok(compiled) => compiled,
            Err(e) => {
                errors.push(format!("{}: does not compile: {e}", graph.name));
                continue;
            }
        };
        let options = EjectOptions {
            label: graph.label.clone(),
        };
        let module = match eject_logic_graph(&compiled, &registry, &options) {
            Ok(module) => module,
            Err(e) => {
                errors.push(format!("{}: does not eject: {e}", graph.name));
                continue;
            }
        };
        let file = out.join(format!("g{i}.rs"));
        std::fs::write(&file, &module.source)
            .unwrap_or_else(|e| panic!("cannot write {}: {e}", file.display()));
        let file = file.display().to_string();
        let _ = writeln!(
            mods,
            "/// Ejected corpus graph {i}.\n#[path = {file:?}]\npub mod g{i};"
        );
        let _ = writeln!(graphs, "    g{i}::graph,");
        let _ = writeln!(sources, "    include_str!({file:?}),");
    }
    assert!(
        errors.is_empty(),
        "{} corpus graphs failed:\n{}",
        errors.len(),
        errors.join("\n")
    );
    let _ = write!(
        mods,
        "\n/// Builds one ejected corpus graph from the registered tasks.\n\
         pub type GraphFactory = fn(\n    &regia_ai::BtTaskRegistry,\n) -> Result<regia_ai::LogicGraph, \
         regia_ai::logic::LogicGraphError>;\n\n\
         /// Builds each ejected corpus graph, in corpus order.\n\
         pub const GRAPHS: &[GraphFactory] = &[\n{graphs}];\n\n\
         /// The generated source of each corpus graph, in corpus order.\n\
         pub const SOURCES: &[&str] = &[\n{sources}];\n"
    );
    let file = out.join("mods.rs");
    std::fs::write(&file, mods).unwrap_or_else(|e| panic!("cannot write {}: {e}", file.display()));
}
