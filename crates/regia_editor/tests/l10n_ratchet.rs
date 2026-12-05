// SPDX-License-Identifier: MPL-2.0
//! The un-keyed literal ratchet (`docs/specs/126-editor-localization.md` § 13): non-test editor code
//! passes no string literal (or `format!("…")`) as the text of a label call. The baseline
//! `crates/regia_editor/l10n/unkeyed-baseline.txt` holds one `<module> <count>` line per top-level
//! module with such sites; the test fails when a count is above its line (a new literal) and when it
//! is below (the bar must come down in the same commit).
//!
//! `REGIA_L10N_RATCHET_UPDATE=1 cargo test -p regia_editor --test l10n_ratchet` rewrites the file
//! with the current counts, but refuses when any count is above the file's: it only lowers the bar.
//! `REGIA_L10N_RATCHET_LIST=<path>` writes every counted site as a tab-separated row (file, start,
//! end, call, format flag, literal) for the keying tools.

mod l10n_scan;

use std::collections::BTreeMap;
use std::path::PathBuf;

use l10n_scan::{Unkeyed, module_of, unkeyed_sites};

fn crate_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn baseline_path() -> PathBuf {
    crate_dir().join("l10n/unkeyed-baseline.txt")
}

fn counts(sites: &[Unkeyed]) -> BTreeMap<String, usize> {
    let mut out = BTreeMap::new();
    for site in sites.iter().filter(|s| !s.verbatim) {
        *out.entry(module_of(&site.file)).or_insert(0) += 1;
    }
    out
}

fn read_baseline() -> BTreeMap<String, usize> {
    let text = std::fs::read_to_string(baseline_path()).unwrap_or_default();
    text.lines()
        .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
        .filter_map(|l| {
            let (module, count) = l.split_once(' ')?;
            Some((module.to_owned(), count.trim().parse().ok()?))
        })
        .collect()
}

fn render(counts: &BTreeMap<String, usize>) -> String {
    let mut out = String::from(
        "# Un-keyed literal sites per top-level module (docs/specs/126-editor-localization.md § 13).\n\
         # Only goes down: REGIA_L10N_RATCHET_UPDATE=1 cargo test -p regia_editor --test l10n_ratchet\n",
    );
    for (module, count) in counts {
        out.push_str(&format!("{module} {count}\n"));
    }
    out
}

fn write_list(path: &std::path::Path, sites: &[Unkeyed]) {
    let mut out = String::new();
    for site in sites.iter().filter(|s| !s.verbatim) {
        out.push_str(&format!(
            "{}\t{}\t{}\t{}\t{}\t{:?}\n",
            site.file,
            site.start,
            site.end,
            site.call,
            u8::from(site.format),
            site.literal
        ));
    }
    std::fs::write(path, out).expect("write the site list");
}

#[test]
fn unkeyed_literals_do_not_grow() {
    let sites = unkeyed_sites(&crate_dir().join("src"));
    if let Some(path) = std::env::var_os("REGIA_L10N_RATCHET_LIST") {
        write_list(std::path::Path::new(&path), &sites);
    }
    let now = counts(&sites);
    let bar = read_baseline();
    if std::env::var_os("REGIA_L10N_RATCHET_UPDATE").is_some() {
        let raised: Vec<String> = now
            .iter()
            .filter(|(module, count)| **count > bar.get(*module).copied().unwrap_or(0) && !bar.is_empty())
            .map(|(module, count)| format!("{module}: {} -> {count}", bar.get(module).copied().unwrap_or(0)))
            .collect();
        assert!(
            raised.is_empty(),
            "the update only lowers the bar; these modules gained un-keyed literals:\n{}",
            raised.join("\n")
        );
        let tmp = baseline_path().with_extension("txt.tmp");
        std::fs::write(&tmp, render(&now)).expect("write the baseline");
        std::fs::rename(&tmp, baseline_path()).expect("replace the baseline");
        return;
    }
    let mut grew = Vec::new();
    let mut shrank = Vec::new();
    let modules: std::collections::BTreeSet<&String> = now.keys().chain(bar.keys()).collect();
    for module in modules {
        let (have, want) = (
            now.get(module).copied().unwrap_or(0),
            bar.get(module).copied().unwrap_or(0),
        );
        if have > want {
            let list: Vec<String> = sites
                .iter()
                .filter(|s| !s.verbatim && module_of(&s.file) == *module)
                .map(|s| format!("    {}:{} {}({:?})", s.file, s.line, s.call, s.literal))
                .collect();
            grew.push(format!("{module}: {want} -> {have}\n{}", list.join("\n")));
        } else if have < want {
            shrank.push(format!("{module}: {want} -> {have}"));
        }
    }
    let verbatim: Vec<String> = sites
        .iter()
        .filter(|s| s.verbatim)
        .map(|s| format!("{}:{} {:?}", s.file, s.line, s.literal))
        .collect();
    assert!(
        grew.is_empty() && shrank.is_empty(),
        "un-keyed literals changed.\nGrew (key them with tr!(\"ed-<module>-<slug>\", \"English\")):\n{}\n\
         Shrank (lower the bar with REGIA_L10N_RATCHET_UPDATE=1 cargo test -p regia_editor --test l10n_ratchet):\n{}\n\
         Verbatim sites ({}):\n{}",
        grew.join("\n"),
        shrank.join("\n"),
        verbatim.len(),
        verbatim.join("\n")
    );
}
