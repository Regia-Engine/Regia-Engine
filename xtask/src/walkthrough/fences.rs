// SPDX-License-Identifier: MPL-2.0
//! The stages of the getting-started walkthrough and the book fences that feed them.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::Serialize;

use crate::book::fenced_blocks;

/// The book pages the walkthrough reads, in reading order (paths under `book/`).
pub const PAGES: &[&str] = &[
    "start/install.md",
    "getting-started.md",
    "start/running.md",
    "start/editor-tour.md",
    "user-guide/quick-start.md",
    "tutorials/third-person.md",
    "tutorials/arena.md",
    "tutorials/networked-game.md",
];

/// Whether a stage runs once for the engine or once per template.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    /// Once, in the engine session.
    Engine,
    /// Once per selected template, in that template's session.
    Template,
    /// Once, for the template named in the stage's fences (`android`: `blank`).
    OneTemplate,
}

/// One stage of the walkthrough.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stage {
    /// The name used in `walkthrough=<name>` and `--stage <name>`.
    pub name: &'static str,
    /// Engine or per template.
    pub scope: Scope,
    /// Run by the harness itself rather than from book fences.
    pub harness: bool,
    /// Time limit of the stage (one template).
    pub timeout: Duration,
}

pub(super) const MIN: u64 = 60;

/// Every stage, in run order.
pub const STAGES: &[Stage] = &[
    Stage {
        name: "engine-package",
        scope: Scope::Engine,
        harness: true,
        timeout: Duration::from_secs(60 * MIN),
    },
    Stage {
        name: "install",
        scope: Scope::Engine,
        harness: false,
        timeout: Duration::from_secs(240 * MIN),
    },
    Stage {
        name: "verify",
        scope: Scope::Engine,
        harness: false,
        timeout: Duration::from_secs(20 * MIN),
    },
    Stage {
        name: "doctor",
        scope: Scope::Engine,
        harness: false,
        timeout: Duration::from_secs(10 * MIN),
    },
    Stage {
        name: "new",
        scope: Scope::Template,
        harness: false,
        timeout: Duration::from_secs(10 * MIN),
    },
    Stage {
        name: "smoke",
        scope: Scope::Template,
        harness: false,
        timeout: Duration::from_secs(180 * MIN),
    },
    Stage {
        name: "cook",
        scope: Scope::Template,
        harness: false,
        timeout: Duration::from_secs(60 * MIN),
    },
    Stage {
        name: "package",
        scope: Scope::Template,
        harness: false,
        timeout: Duration::from_secs(120 * MIN),
    },
    Stage {
        name: "run-package",
        scope: Scope::Template,
        harness: true,
        timeout: Duration::from_secs(10 * MIN),
    },
    Stage {
        name: "upgrade",
        scope: Scope::Template,
        harness: false,
        timeout: Duration::from_secs(10 * MIN),
    },
    Stage {
        name: "android",
        scope: Scope::OneTemplate,
        harness: false,
        timeout: Duration::from_secs(180 * MIN),
    },
];

/// The stage named `name`.
#[must_use]
pub fn stage(name: &str) -> Option<&'static Stage> {
    STAGES.iter().find(|s| s.name == name)
}

/// A `walkthrough=` shell fence of a book page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalkFence {
    /// Page under `book/`.
    pub page: String,
    /// 1-based index of the fence among all fences of the page.
    pub index: usize,
    /// The stage it belongs to.
    pub stage: String,
    /// The template it is limited to (`template=<id>`), if any.
    pub template: Option<String>,
    /// The commands, verbatim.
    pub script: String,
}

impl WalkFence {
    /// `book/<page> (fence #N)`.
    #[must_use]
    pub fn source(&self) -> String {
        format!("book/{} (fence #{})", self.page, self.index)
    }
}

/// The walkthrough tags of a fence info string: `Ok(None)` for a fence that is not a walkthrough
/// fence, `Ok(Some((stage, template)))` for one, and an error for a malformed one (a walkthrough tag
/// on a fence that is not `sh`, an empty value, or an unknown key).
pub fn parse_info(info: &str) -> Result<Option<(String, Option<String>)>, String> {
    let mut tokens = info.split(',').map(str::trim);
    let lang = tokens.next().unwrap_or("");
    let rest: Vec<&str> = tokens.collect();
    if !rest.iter().any(|t| t.starts_with("walkthrough=")) {
        return Ok(None);
    }
    if lang != "sh" {
        return Err(format!(
            "`{info}`: walkthrough fences are `sh` fences (commands only, no `$ ` prompts)"
        ));
    }
    let mut stage = None;
    let mut template = None;
    for token in rest {
        match token.split_once('=') {
            Some(("walkthrough", value)) if !value.is_empty() => stage = Some(value.to_owned()),
            Some(("template", value)) if !value.is_empty() => template = Some(value.to_owned()),
            _ => return Err(format!("`{info}`: unknown or empty token `{token}`")),
        }
    }
    Ok(stage.map(|s| (s, template)))
}

/// The walkthrough fences of one page's markdown, in order.
///
/// # Errors
///
/// A malformed walkthrough info string (see [`parse_info`]).
pub fn page_fences(page: &str, markdown: &str) -> Result<Vec<WalkFence>> {
    let mut out = Vec::new();
    for (i, (info, body)) in fenced_blocks(markdown).into_iter().enumerate() {
        let parsed = parse_info(&info).map_err(|e| anyhow::anyhow!("book/{page} (fence #{}): {e}", i + 1))?;
        if let Some((stage, template)) = parsed {
            out.push(WalkFence {
                page: page.to_owned(),
                index: i + 1,
                stage,
                template,
                script: body,
            });
        }
    }
    Ok(out)
}

/// Every walkthrough fence of [`PAGES`] under `book`.
///
/// # Errors
///
/// An unreadable page or a malformed fence.
pub fn book_fences(book: &Path) -> Result<Vec<WalkFence>> {
    let mut out = Vec::new();
    for page in PAGES {
        let path = book.join(page);
        let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        out.extend(page_fences(page, &text)?);
    }
    Ok(out)
}

/// Problems with a fence set: unknown stages or templates, a fence for a harness stage, a template
/// with no `new` fence, a one-template stage with no fence.
#[must_use]
pub fn fence_problems(fences: &[WalkFence], templates: &[&str]) -> Vec<String> {
    let mut problems = Vec::new();
    for fence in fences {
        match stage(&fence.stage) {
            None => problems.push(format!("{}: unknown stage `{}`", fence.source(), fence.stage)),
            Some(s) if s.harness => {
                problems.push(format!(
                    "{}: `{}` is run by the harness, not from the book",
                    fence.source(),
                    s.name
                ));
            }
            Some(s) if s.scope == Scope::Engine && fence.template.is_some() => {
                problems.push(format!(
                    "{}: `{}` runs once; drop `template=`",
                    fence.source(),
                    s.name
                ));
            }
            Some(_) => {}
        }
        if let Some(t) = &fence.template
            && !regia_templates::TEMPLATE_IDS.contains(&t.as_str())
        {
            problems.push(format!("{}: unknown template `{t}`", fence.source()));
        }
    }
    for template in templates {
        if fences_for(fences, "new", Some(template)).is_empty() {
            problems.push(format!(
                "no `walkthrough=new,template={template}` fence: the book never creates it"
            ));
        }
    }
    for s in STAGES.iter().filter(|s| !s.harness) {
        let any = fences.iter().any(|f| f.stage == s.name);
        if !any {
            problems.push(format!("no fence for stage `{}`", s.name));
        }
    }
    problems
}

/// The fences that run for `stage` and `template`: the fences tagged with that template when there
/// are any, otherwise the untagged ones. Engine stages take every fence of the stage.
#[must_use]
pub fn fences_for<'a>(
    fences: &'a [WalkFence],
    stage_name: &str,
    template: Option<&str>,
) -> Vec<&'a WalkFence> {
    let of_stage = fences.iter().filter(|f| f.stage == stage_name);
    let Some(template) = template else {
        return of_stage.collect();
    };
    let tagged: Vec<&WalkFence> = of_stage
        .clone()
        .filter(|f| f.template.as_deref() == Some(template))
        .collect();
    if tagged.is_empty() {
        of_stage.filter(|f| f.template.is_none()).collect()
    } else {
        tagged
    }
}

/// The template a one-template stage runs for: the template of its first tagged fence.
#[must_use]
pub fn one_template_of<'a>(fences: &'a [WalkFence], stage_name: &str) -> Option<&'a str> {
    fences
        .iter()
        .filter(|f| f.stage == stage_name)
        .find_map(|f| f.template.as_deref())
}

/// The only rewrites applied to book commands: placeholders that stand for a value the reader
/// knows (the version on the archive they were given).
#[must_use]
pub fn substitutions(version: &str) -> Vec<(String, String)> {
    vec![("<version>".to_owned(), version.to_owned())]
}

/// `script` with every `(from, to)` of `subs` replaced, in order.
#[must_use]
pub fn substitute(script: &str, subs: &[(String, String)]) -> String {
    subs.iter()
        .fold(script.to_owned(), |text, (from, to)| text.replace(from, to))
}
