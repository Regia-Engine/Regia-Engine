// SPDX-License-Identifier: MPL-2.0
//! Print the two artifacts' build steps from `regia_web_jobs::recipe` as shell lines, so the build host runs
//! exactly what the packager will (the browser checks in `tests/browser_threads.rs` consume the output).
//!
//! `cargo run -p regia_web_jobs --example web_threads_recipe -- <out-dir>`

use regia_web_jobs::Variant;
use regia_web_jobs::recipe::recipe;
use regia_web_jobs::resources::worker_module;

fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn main() {
    let out = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "web-threads-out".to_owned());
    println!("set -euo pipefail");
    println!("OUT={}", quote(&out));
    println!(
        ": \"${{CARGO_TARGET_DIR:?set the one lane target dir}}\" \"${{WASM_BINDGEN:?}}\" \"${{WASM_OPT:?}}\""
    );
    for v in [Variant::Single, Variant::Threaded] {
        let r = recipe(v, "regia_web_jobs", Some("web_threads_fixture"));
        let env: Vec<String> = r.env.iter().map(|(k, v)| format!("{k}={}", quote(v))).collect();
        let args: Vec<String> = r.cargo_args().iter().map(|a| quote(a)).collect();
        println!("echo '== {} cargo (needs_review={})'", v.dir(), r.needs_review);
        println!("env {} cargo {}", env.join(" "), args.join(" "));
        let raw = format!(
            "\"$CARGO_TARGET_DIR\"/{}",
            r.cargo_output("examples/web_threads_fixture")
        );
        let bindgen: Vec<String> = r.bindgen.iter().map(|a| quote(a)).collect();
        println!("(cd \"$OUT\" && \"$WASM_BINDGEN\" {raw} {})", bindgen.join(" "));
        let opt: Vec<String> = r.wasm_opt.iter().map(|a| quote(a)).collect();
        let w = format!("\"$OUT\"/{}/game_bg.wasm", v.dir());
        println!("\"$WASM_OPT\" {w} {} -o {w}.opt && mv {w}.opt {w}", opt.join(" "));
        if v == Variant::Threaded {
            println!("cat > \"$OUT\"/threaded/worker.js <<'REGIA_WORKER_EOF'");
            print!("{}", worker_module("game.js"));
            println!("REGIA_WORKER_EOF");
        }
    }
}
