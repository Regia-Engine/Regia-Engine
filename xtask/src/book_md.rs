// SPDX-License-Identifier: MPL-2.0
//! `cargo xtask book-md`: after `mdbook build book`, write each page's Markdown beside its HTML
//! and copy `llms.txt` / `llms-full.txt` to the book output with published URLs (spec 125 § 17.2,
//! ADR-16420).
//!
//! The Markdown is the page source after the same link rewrite the llms writer uses, then a second
//! pass that turns book links into page-relative `.html` links. SUMMARY.md order is unchanged.
//! A page listed twice is written once. Chapters outside the book are skipped.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result};
use clap::Args as ClapArgs;

use crate::llms_txt::{check_or_write_mode, map_links, rewrite_links};
use crate::manual::{SummaryItem, parse_summary};

/// Arguments of `cargo xtask book-md`.
#[derive(ClapArgs, Debug, Clone)]
pub struct Args {
    /// Book directory, relative to the workspace root.
    #[arg(long, default_value = "book")]
    pub book: PathBuf,
    /// HTML output directory. Default `<book>/build`.
    #[arg(long, value_name = "DIR")]
    pub out: Option<PathBuf>,
}

/// Runs `cargo xtask book-md`.
pub fn run(root: &Path, args: &Args) -> Result<ExitCode> {
    let book = root.join(&args.book);
    let out = args
        .out
        .as_ref()
        .map(|dir| root.join(dir))
        .unwrap_or_else(|| book.join("build"));
    let problems = write_pages(&book, &out)?;
    if !problems.is_empty() {
        for problem in &problems {
            eprintln!("book-md: {problem}");
        }
        eprintln!("book-md: {} problem(s)", problems.len());
        return Ok(ExitCode::FAILURE);
    }
    let llms_problems = check_or_write_mode(root, &out, false, true)?;
    if !llms_problems.is_empty() {
        for problem in &llms_problems {
            eprintln!("book-md: {problem}");
        }
        eprintln!("book-md: {} problem(s)", llms_problems.len());
        return Ok(ExitCode::FAILURE);
    }
    println!("book-md: wrote page Markdown and llms files in {}", out.display());
    Ok(ExitCode::SUCCESS)
}

/// Writes one `.md` sibling per summary page and inserts the page tools into the HTML.
pub fn write_pages(book: &Path, out: &Path) -> Result<Vec<String>> {
    let summary_path = book.join("SUMMARY.md");
    let summary = std::fs::read_to_string(&summary_path)
        .with_context(|| format!("reading {}", summary_path.display()))?;
    let mut problems = Vec::new();
    let mut seen = BTreeSet::new();
    for item in parse_summary(&summary) {
        let SummaryItem::Chapter { path, .. } = item else {
            continue;
        };
        if path.starts_with("../") || path.contains("://") || path.is_empty() {
            continue;
        }
        let path = path.split('#').next().map(str::to_string).unwrap_or_default();
        if path.is_empty() || !seen.insert(path.clone()) {
            continue;
        }
        // Own the relative path: later formatting of `path` must not borrow it.
        let source_rel = PathBuf::from(&path);
        let source = book.join(&source_rel);
        let text = match std::fs::read_to_string(&source) {
            Ok(text) => text,
            Err(err) => {
                problems.push(format!("cannot read {}: {err}", source.display()));
                continue;
            }
        };
        let repo_page = format!("book/{path}");
        let markdown = page_markdown(&text, &repo_page);
        let md_out = out.join(&source_rel);
        let html_out = md_out.with_extension("html");
        let sibling = source_rel
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("page.md");
        match std::fs::read_to_string(&html_out) {
            Ok(html) => {
                let html = inject_page_tools(&html, sibling);
                write_atomic(&html_out, &html)?;
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                problems.push(format!(
                    "{} is missing; run `mdbook build book` first",
                    html_out.display()
                ));
                continue;
            }
            Err(err) => {
                problems.push(format!("cannot read {}: {err}", html_out.display()));
                continue;
            }
        }
        write_atomic(&md_out, &markdown)?;
    }
    Ok(problems)
}

/// Page Markdown: repository-root links, then book links as page-relative HTML.
pub fn page_markdown(text: &str, repo_page: &str) -> String {
    let linked = rewrite_links(text, repo_page);
    map_links(&linked, |target| page_relative_html(repo_page, target))
}

/// Inserts the Copy page button and the View as Markdown link after `<main>`.
///
/// The link works with scripts off. A second call leaves the markup in place.
pub fn inject_page_tools(html: &str, sibling_md: &str) -> String {
    if html.contains("class=\"regia-page-tools\"") {
        return html.to_string();
    }
    let sibling = html_attr(sibling_md);
    let tools = format!(
        "\n<div class=\"regia-page-tools\">\n  \
         <a class=\"regia-view-md\" href=\"{sibling}\">View as Markdown</a>\n  \
         <button type=\"button\" class=\"regia-copy-page\" data-md=\"{sibling}\">Copy page</button>\n\
         </div>\n"
    );
    if let Some(at) = find_main_end(html) {
        let mut out = String::with_capacity(html.len() + tools.len());
        out.push_str(&html[..at]);
        out.push_str(&tools);
        out.push_str(&html[at..]);
        return out;
    }
    html.to_string()
}

fn find_main_end(html: &str) -> Option<usize> {
    let at = html.find("<main")?;
    let end = html[at..].find('>')?;
    Some(at + end + 1)
}

fn html_attr(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
}

/// A book link (`book/user-guide/rendering.md#a`) becomes a page-relative HTML link.
/// Other targets stay as they are.
fn page_relative_html(from_repo_page: &str, target: &str) -> String {
    let (path, frag) = match target.split_once('#') {
        Some((p, f)) => (p, Some(f)),
        None => (target, None),
    };
    let Some(stem) = path
        .strip_prefix("book/")
        .and_then(|rest| rest.strip_suffix(".md"))
    else {
        return target.to_string();
    };
    let html_abs = format!("book/{stem}.html");
    let from_dir = from_repo_page.rsplit_once('/').map_or("", |(dir, _)| dir);
    let rel = relative_from(from_dir, &html_abs);
    match frag {
        Some(f) => format!("{rel}#{f}"),
        None => rel,
    }
}

/// `book/start` to `book/user-guide/rendering.html` is `../user-guide/rendering.html`.
fn relative_from(from_dir: &str, target: &str) -> String {
    let from: Vec<&str> = from_dir.split('/').filter(|s| !s.is_empty()).collect();
    let to: Vec<&str> = target.split('/').filter(|s| !s.is_empty()).collect();
    let mut shared = 0usize;
    while shared < from.len() && shared < to.len() && from[shared] == to[shared] {
        shared += 1;
    }
    // One `..` per directory above the shared prefix.
    let ups = from.len() - shared;
    let mut parts = Vec::with_capacity(ups + to.len() - shared);
    parts.extend(std::iter::repeat_n("..", ups));
    parts.extend(to[shared..].iter().copied());
    if parts.is_empty() {
        to.last().copied().unwrap_or("").to_string()
    } else {
        parts.join("/")
    }
}

fn write_atomic(path: &Path, text: &str) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    std::fs::write(&tmp, text).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path)
        .with_context(|| format!("renaming {} to {}", tmp.display(), path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_markdown_rewrites_book_links_and_keeps_fences() {
        let src = "# Installing\n\nSee [the guide](../user-guide/rendering.md#a) and \
                   [web](https://example.org).\n\n```\n[x](../user-guide/rendering.md)\n```\n";
        let md = page_markdown(src, "book/start/install.md");
        assert!(md.contains("](../user-guide/rendering.html#a)"), "{md}");
        assert!(md.contains("](https://example.org)"), "{md}");
        assert!(md.contains("[x](../user-guide/rendering.md)"), "{md}");
    }

    #[test]
    fn inject_puts_the_tools_once_inside_main() {
        let html = "<main><p>Hi</p></main>";
        let once = inject_page_tools(html, "install.md");
        assert!(once.contains("<main>"));
        assert!(once.contains("class=\"regia-page-tools\""));
        assert!(once.contains("View as Markdown"));
        assert!(once.contains("Copy page"));
        assert!(once.contains("href=\"install.md\""));
        assert!(once.contains("data-md=\"install.md\""));
        let twice = inject_page_tools(&once, "install.md");
        assert_eq!(once.matches("regia-page-tools").count(), 1);
        assert_eq!(twice.matches("regia-page-tools").count(), 1);
    }

    #[test]
    fn write_pages_matches_the_source_and_skips_a_duplicate() {
        let root = regia_test_utils::unique_temp_dir("book_md");
        let book = root.join("book");
        let out = book.join("build");
        let files = [
            (
                "SUMMARY.md",
                "# Summary\n\n- [Installing](start/install.md)\n- [Again](start/install.md)\n\
                 - [Outside](../docs/x.md)\n- [Rendering](user-guide/rendering.md)\n",
            ),
            (
                "start/install.md",
                "# Installing\n\nSee [the guide](../user-guide/rendering.md#a).\n",
            ),
            (
                "user-guide/rendering.md",
                "# Rendering\n\nThe renderer draws frames.\n",
            ),
        ];
        for (path, text) in files {
            let p = book.join(path);
            std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
            std::fs::write(&p, text).expect("write");
        }
        for rel in ["start/install.html", "user-guide/rendering.html"] {
            let p = out.join(rel);
            std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
            std::fs::write(&p, "<main><p>page</p></main>").expect("html");
        }
        let problems = write_pages(&book, &out).expect("write");
        assert!(problems.is_empty(), "{problems:?}");
        let md = std::fs::read_to_string(out.join("start/install.md")).expect("md");
        assert_eq!(
            md,
            page_markdown(
                "# Installing\n\nSee [the guide](../user-guide/rendering.md#a).\n",
                "book/start/install.md"
            )
        );
        assert!(md.contains("../user-guide/rendering.html#a"), "{md}");
        let html = std::fs::read_to_string(out.join("start/install.html")).expect("html");
        assert!(html.contains("Copy page"), "{html}");
        assert!(html.contains("View as Markdown"), "{html}");
        assert!(!out.join("docs").exists());
    }

    #[test]
    fn theme_has_the_copy_page_labels() {
        let theme = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../book/theme");
        let head = std::fs::read_to_string(theme.join("head.hbs")).expect("head");
        assert!(head.contains("regia-copy-page"), "{head}");
        assert!(head.contains("Copy page"));
        assert!(head.contains("View as Markdown"));
        let css = std::fs::read_to_string(theme.join("piercing.css")).expect("css");
        assert!(css.contains(".regia-page-tools"));
    }
}
