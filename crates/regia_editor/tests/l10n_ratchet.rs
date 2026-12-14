// SPDX-License-Identifier: MPL-2.0
//! The un-keyed literal check (`docs/specs/126-editor-localization.md` § 13.4): non-test editor
//! code passes no string literal (or `format!("…")`) as the text of a label call. Every label is
//! keyed, so the bar is zero; a literal that must stay as written carries `// l10n: verbatim`.
//!
//! `REGIA_L10N_RATCHET_LIST=<path>` writes every counted site as a tab-separated row (file, start,
//! end, call, format flag, literal) for the keying tools.

mod l10n_scan;

use std::path::PathBuf;

use l10n_scan::{Unkeyed, unkeyed_sites};

fn crate_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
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
fn unkeyed_literals_are_zero() {
    let sites = unkeyed_sites(&crate_dir().join("src"));
    if let Some(path) = std::env::var_os("REGIA_L10N_RATCHET_LIST") {
        write_list(std::path::Path::new(&path), &sites);
    }
    let unkeyed: Vec<String> = sites
        .iter()
        .filter(|s| !s.verbatim)
        .map(|s| format!("    {}:{} {}({:?})", s.file, s.line, s.call, s.literal))
        .collect();
    let verbatim = sites.iter().filter(|s| s.verbatim).count();
    assert!(
        unkeyed.is_empty(),
        "{} un-keyed label literal(s); key them with tr!(\"ed-<module>-<slug>\", \"English\") \
         ({verbatim} verbatim sites are allowed):\n{}",
        unkeyed.len(),
        unkeyed.join("\n")
    );
}
