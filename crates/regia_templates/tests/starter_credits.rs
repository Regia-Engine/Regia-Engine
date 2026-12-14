// SPDX-License-Identifier: MPL-2.0
//! Credits for the starter content: the book page `book/user-guide/starter-credits.md` lists every
//! file of the `core` pack and of the project templates with its license, and the checker fails
//! when a file has no credit line, when the page names another license or credit, or when the page
//! names a file that is gone. `REGIA_UPDATE_STARTER_CREDITS=1` rewrites the page from the files.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use regia_templates::starter::{
    self, COPYRIGHT_HOLDER, CORE_PACK_ID, CREDIT_MISMATCH, CREDIT_MISSING, CREDIT_STALE, CREDITS_PAGE,
    CreditLine, LICENSE_TEXT, PROVENANCE_SUFFIX, STARTER_CONTENT_DIR, StarterPack, TEMPLATES_DIR,
};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn core_pack() -> StarterPack {
    starter::open_pack(&repo_root(), CORE_PACK_ID).expect("the core pack opens")
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("create the copy folder");
    for entry in std::fs::read_dir(from).expect("read the folder") {
        let entry = entry.expect("read a folder entry");
        let target = to.join(entry.file_name());
        if entry.file_type().expect("file type").is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).expect("copy a file");
        }
    }
}

/// A writable copy of the `core` pack, opened from its new folder.
fn core_copy(tag: &str) -> StarterPack {
    let root = regia_test_utils::unique_temp_dir(tag);
    let dir = starter::pack_dir(&root, CORE_PACK_ID);
    copy_tree(&core_pack().root, &dir);
    starter::open_pack(&root, CORE_PACK_ID).expect("the copied pack opens")
}

/// Every file under `dir`, `/`-separated relative to it.
fn files_under(dir: &Path) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(next) = stack.pop() {
        for entry in std::fs::read_dir(&next).expect("read a folder") {
            let path = entry.expect("read an entry").path();
            if path.is_dir() {
                stack.push(path);
            } else {
                let rel = path.strip_prefix(dir).expect("under the folder");
                let parts: Vec<String> = rel
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect();
                out.insert(parts.join("/"));
            }
        }
    }
    out
}

/// Writes `text` to `path` through a temporary file in the same folder and a rename.
fn write_atomically(path: &Path, text: &str) {
    let tmp = path.with_extension(format!("md.tmp-{}", std::process::id()));
    std::fs::write(&tmp, text).expect("write the temporary page");
    std::fs::rename(&tmp, path).expect("move the page into place");
}

fn codes(problems: &[starter::VerifyProblem]) -> Vec<(String, String)> {
    problems
        .iter()
        .map(|p| (p.asset.clone(), p.code.clone()))
        .collect()
}

/// The checked-in page lists every pack and template file, with exactly the license and credit
/// the files carry, and nothing else; no file in either folder is without a credit line.
#[test]
fn credits_page_lists_every_pack_and_template_file() {
    let root = repo_root();
    let report = starter::engine_credits(&root, CORE_PACK_ID).expect("the credits load");
    assert!(report.uncredited.is_empty(), "{:#?}", report.uncredited);

    let mut expected: BTreeSet<String> = files_under(&core_pack().root)
        .into_iter()
        .map(|f| format!("{STARTER_CONTENT_DIR}/{CORE_PACK_ID}/{f}"))
        .collect();
    expected.extend(
        files_under(&root.join(TEMPLATES_DIR))
            .into_iter()
            .map(|f| format!("{TEMPLATES_DIR}/{f}")),
    );
    let listed: BTreeSet<String> = report.lines.iter().map(|l| l.file.clone()).collect();
    assert_eq!(listed, expected, "a file is missing from the credit lines");

    let rendered = starter::render_credits_page(&report.lines);
    let page_path = root.join(CREDITS_PAGE);
    if std::env::var_os("REGIA_UPDATE_STARTER_CREDITS").is_some() {
        write_atomically(&page_path, &rendered);
    }
    let page = std::fs::read_to_string(&page_path).unwrap_or_default();
    let problems = starter::check_credits_page(&page, &report.lines);
    assert!(
        problems.is_empty(),
        "{CREDITS_PAGE} is out of date (REGIA_UPDATE_STARTER_CREDITS=1 rewrites it): {problems:#?}"
    );
    assert_eq!(
        page, rendered,
        "{CREDITS_PAGE} differs from the rendered page (REGIA_UPDATE_STARTER_CREDITS=1 rewrites it)"
    );
    for file in &expected {
        assert!(page.contains(&format!("| `{file}` |")), "{file} has no row");
    }

    let check = starter::check_engine_credits(&root, CORE_PACK_ID).expect("the check runs");
    assert!(check.page_present);
    assert!(check.ok(), "{check:#?}");
}

/// Pack files are CC0-1.0, template code and project files MIT-0, template assets CC0-1.0, and
/// every credit names the one copyright holder and no other business.
#[test]
fn credits_match_the_license_lines_and_name_only_the_copyright_holder() {
    let report = starter::engine_credits(&repo_root(), CORE_PACK_ID).expect("the credits load");
    let pack_prefix = format!("{STARTER_CONTENT_DIR}/{CORE_PACK_ID}/");
    let mut generated = 0;
    for CreditLine {
        file,
        license,
        credit,
    } in &report.lines
    {
        if file.starts_with(&pack_prefix) {
            assert_eq!(license, "CC0-1.0", "{file}");
            assert!(
                credit.starts_with(&format!("{COPYRIGHT_HOLDER}; ")),
                "{file}: {credit}"
            );
            if credit.contains("; generated by `regia_templates:") {
                generated += 1;
            }
            continue;
        }
        assert!(file.starts_with(&format!("{TEMPLATES_DIR}/")), "{file}");
        let name = file.rsplit('/').next().unwrap_or_default();
        if name.starts_with("LICENSE-") {
            assert_eq!(license, LICENSE_TEXT, "{file}");
            continue;
        }
        assert!(
            credit.starts_with(&format!("{COPYRIGHT_HOLDER}; ")),
            "{file}: {credit}"
        );
        let expected = if file.contains("/assets/") {
            "CC0-1.0"
        } else {
            "MIT-0"
        };
        assert_eq!(license, expected, "{file}");
    }
    assert_eq!(
        generated,
        core_pack().manifest.classes.values().map(Vec::len).sum::<usize>()
    );
    for line in &report.lines {
        for word in ["Inc", "Ltd", "GmbH", "Corp"] {
            assert!(
                !line
                    .credit
                    .split(|c: char| !c.is_alphanumeric())
                    .any(|w| w == word),
                "{}: {}",
                line.file,
                line.credit
            );
        }
        let llc = line.credit.matches("LLC").count();
        assert_eq!(
            llc,
            line.credit.matches(COPYRIGHT_HOLDER).count(),
            "{}: a business other than the copyright holder",
            line.file
        );
    }
}

/// A file in the pack folder that is neither a listed asset, a provenance record of one, nor a
/// pack record file has no credit line: `pack_credits` reports it, `verify` fails with
/// `starter_credit_missing`, and the page check reports its row missing.
#[test]
fn a_pack_file_without_a_credit_line_fails_the_check() {
    let pack = core_copy("starter-credits-stray");
    std::fs::write(pack.root.join("textures/notes.txt"), b"unlisted").expect("write a stray file");
    let stray = format!("{STARTER_CONTENT_DIR}/{CORE_PACK_ID}/textures/notes.txt");

    let credits = starter::pack_credits(&pack).expect("the credits load");
    assert_eq!(
        codes(&credits.uncredited),
        vec![(stray.clone(), CREDIT_MISSING.to_owned())]
    );
    assert!(credits.lines.iter().all(|l| l.file != stray));

    let report = starter::verify(&pack);
    assert!(!report.ok);
    assert_eq!(
        codes(&report.problems),
        vec![("textures/notes.txt".to_owned(), CREDIT_MISSING.to_owned())]
    );

    let mut lines = credits.lines.clone();
    let page = starter::render_credits_page(&lines);
    lines.push(CreditLine {
        file: stray.clone(),
        license: "CC0-1.0".into(),
        credit: format!("{COPYRIGHT_HOLDER}; notes"),
    });
    assert_eq!(
        codes(&starter::check_credits_page(&page, &lines)),
        vec![(stray, CREDIT_MISSING.to_owned())]
    );
    if let Some(root) = pack.root.parent().and_then(Path::parent) {
        let _ = std::fs::remove_dir_all(root);
    }
}

/// An asset whose provenance record is gone has no credit line; `verify` keeps reporting it as a
/// license rejection, not a second time as a stray file.
#[test]
fn an_asset_without_a_record_has_no_credit_line() {
    let pack = core_copy("starter-credits-norecord");
    let asset = "meshes/cube.glb";
    std::fs::remove_file(pack.root.join(format!("{asset}{PROVENANCE_SUFFIX}"))).expect("remove the record");
    let credits = starter::pack_credits(&pack).expect("the credits load");
    let file = format!("{STARTER_CONTENT_DIR}/{CORE_PACK_ID}/{asset}");
    assert_eq!(
        codes(&credits.uncredited),
        vec![(file, CREDIT_MISSING.to_owned())]
    );
    let report = starter::verify(&pack);
    assert!(
        report.problems.iter().all(|p| p.code != CREDIT_MISSING),
        "{:#?}",
        report.problems
    );
    if let Some(root) = pack.root.parent().and_then(Path::parent) {
        let _ = std::fs::remove_dir_all(root);
    }
}

/// The page check reports a removed row as missing, a row with another license as a mismatch,
/// and a row for a file that does not exist as stale.
#[test]
fn the_page_check_reports_missing_mismatched_and_stale_rows() {
    let report = starter::engine_credits(&repo_root(), CORE_PACK_ID).expect("the credits load");
    let page = starter::render_credits_page(&report.lines);
    let removed = &report.lines[0];
    let changed = &report.lines[1];
    let edited: String = page
        .lines()
        .filter(|l| !l.starts_with(&format!("| `{}` |", removed.file)))
        .map(|l| {
            if l.starts_with(&format!("| `{}` |", changed.file)) {
                format!("| `{}` | CC-BY-4.0 | {} |", changed.file, changed.credit)
            } else {
                l.to_owned()
            }
        })
        .chain(std::iter::once(format!(
            "| `{STARTER_CONTENT_DIR}/{CORE_PACK_ID}/ghost.png` | CC0-1.0 | {COPYRIGHT_HOLDER}; ghost |"
        )))
        .collect::<Vec<_>>()
        .join("\n");
    let mut expected = vec![
        (removed.file.clone(), CREDIT_MISSING.to_owned()),
        (changed.file.clone(), CREDIT_MISMATCH.to_owned()),
        (
            format!("{STARTER_CONTENT_DIR}/{CORE_PACK_ID}/ghost.png"),
            CREDIT_STALE.to_owned(),
        ),
    ];
    expected.sort();
    assert_eq!(
        codes(&starter::check_credits_page(&edited, &report.lines)),
        expected
    );
}

/// In a templates folder, a `.rs` file is credited as MIT-0 only with the MIT-0 SPDX first line;
/// license texts, assets and other project files get their own lines.
#[test]
fn a_template_rust_file_without_the_mit0_header_has_no_credit() {
    let dir = regia_test_utils::unique_temp_dir("starter-credits-templates");
    let write = |rel: &str, text: &str| {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("create a folder");
        std::fs::write(path, text).expect("write a template file");
    };
    write(
        "blank/src/main.rs",
        "// SPDX-License-Identifier: MIT-0\nfn main() {}\n",
    );
    write("quick/src/lib.rs", "//! no header\n");
    write("LICENSE-MIT-0.txt", "MIT No Attribution\n");
    write("assets/levels/start.level.ron", "()\n");
    write("Cargo.toml.tmpl", "[package]\n");
    let report = starter::template_credits(&dir, "t/").expect("the credits load");
    assert_eq!(
        codes(&report.uncredited),
        vec![("t/quick/src/lib.rs".to_owned(), CREDIT_MISSING.to_owned())]
    );
    let licenses: Vec<(&str, &str)> = report
        .lines
        .iter()
        .map(|l| (l.file.as_str(), l.license.as_str()))
        .collect();
    assert_eq!(
        licenses,
        vec![
            ("t/Cargo.toml.tmpl", "MIT-0"),
            ("t/LICENSE-MIT-0.txt", LICENSE_TEXT),
            ("t/assets/levels/start.level.ron", "CC0-1.0"),
            ("t/blank/src/main.rs", "MIT-0"),
        ]
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// An engine distribution can ship the pack without the source templates or the book. Its
/// assets still have credit lines, and the absent optional page does not reject the pack.
#[test]
fn a_distribution_without_templates_or_book_still_has_pack_credits() {
    let pack = core_copy("starter-credits-distribution");
    let root = pack.root.parent().and_then(Path::parent).expect("engine root");
    let check = starter::check_engine_credits(root, CORE_PACK_ID).expect("distribution credits");
    assert!(check.ok(), "{check:#?}");
    assert!(!check.page_present);
    assert!(check.page_problems.is_empty());
    let files = files_under(&pack.root);
    let credited: BTreeSet<String> = check.report.lines.iter().map(|line| line.file.clone()).collect();
    let expected: BTreeSet<String> = files
        .into_iter()
        .map(|file| format!("{STARTER_CONTENT_DIR}/{CORE_PACK_ID}/{file}"))
        .collect();
    assert_eq!(credited, expected);
    std::fs::remove_dir_all(root).expect("remove distribution copy");
}

/// Credit collection follows the same asset-id boundary as verification, even when an invalid
/// id happens to name a file inside the pack. Such ids must not select provenance outside it.
#[test]
fn invalid_asset_ids_cannot_supply_credit_records() {
    let mut pack = core_copy("starter-credits-invalid-id");
    let asset = "textures/invalid..png";
    let mut record = starter::read_provenance(&pack, "meshes/cube.glb").expect("cube record");
    record.asset = asset.into();
    std::fs::write(pack.root.join(asset), b"invalid asset").expect("write invalid asset");
    let sidecar = format!("{asset}{PROVENANCE_SUFFIX}");
    std::fs::write(
        pack.root.join(&sidecar),
        starter::to_ron(&record).expect("serialize record"),
    )
    .expect("write record");
    pack.manifest
        .classes
        .entry("textures".into())
        .or_default()
        .push(asset.into());

    let report = starter::pack_credits(&pack).expect("collect credits");
    let prefix = format!("{STARTER_CONTENT_DIR}/{CORE_PACK_ID}/");
    let actual = codes(&report.uncredited);
    let root = pack.root.parent().and_then(Path::parent).expect("engine root");
    std::fs::remove_dir_all(root).expect("remove pack copy");
    assert_eq!(
        actual,
        vec![
            (format!("{prefix}{asset}"), CREDIT_MISSING.into()),
            (format!("{prefix}{sidecar}"), CREDIT_MISSING.into()),
        ]
    );
}
