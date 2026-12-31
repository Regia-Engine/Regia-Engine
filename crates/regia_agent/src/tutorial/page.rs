// SPDX-License-Identifier: MPL-2.0
//! A tutorial page as titled steps (`book/agents/walkthrough.md`, ADR-16894).
//!
//! A step is a fence tagged `sh,tutorial=<step-id>`, with the optional flags `optional` (a failure
//! does not stop the tutorial), `screenshot` (the editor's view must not be one flat color after
//! the step), `limit=<seconds>s` (the longest the step may take) and `corner=<place>` (the empty
//! corner region of the picture from this step on, for a recording). Fences in a row with the same id
//! are one step. The page stays the only text: a step's title is the heading above it and its text is
//! the paragraph above its first fence.
//!
//! The id is written in the page rather than counted, so a report's step ids do not move when
//! another step is inserted before them.

use std::time::Duration;

use super::{TutorialStep, parse_line};
use crate::presenter::{Corner, CornerPlace};

/// The longest `limit=` a step can have, in seconds.
pub const MAX_STEP_LIMIT_S: u64 = 3600;

/// The tag of a step fence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepTag {
    /// The step id: lowercase letters, digits and `-`.
    pub id: String,
    /// A failure of this step does not stop the tutorial.
    pub optional: bool,
    /// The editor's view must not be one flat color after the step.
    pub screenshot: bool,
    /// The longest the step may take.
    pub limit: Option<Duration>,
    /// The corner region from this step on: `Some(None)` hides it, `None` leaves it as it is.
    pub corner: Option<Option<Corner>>,
}

/// One step of a tutorial page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageStep {
    /// The step id, unique in the page.
    pub id: String,
    /// The heading above the step, without its markdown.
    pub title: String,
    /// The paragraph above the step's first fence, without its markdown.
    pub text: String,
    /// 1-based page line of the step's first fence.
    pub line: usize,
    /// A failure of this step does not stop the tutorial.
    pub optional: bool,
    /// The editor's view must not be one flat color after the step.
    pub screenshot: bool,
    /// The longest the step may take.
    pub limit: Option<Duration>,
    /// The corner region from this step on: `Some(None)` hides it, `None` leaves it as it is.
    pub corner: Option<Option<Corner>>,
    /// The calls and commands, with their checks, in page order.
    pub actions: Vec<TutorialStep>,
}

/// A tutorial page with tagged steps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TutorialPage {
    /// The page's first heading.
    pub title: String,
    /// The steps in page order.
    pub steps: Vec<PageStep>,
}

/// Parses a fence's info string. `None` for a fence without a `tutorial=` token.
///
/// # Errors
///
/// A tagged fence that is not `sh`, an unknown token, a missing or repeated `tutorial=`, `limit=` or `corner=`,
/// an id that is not lowercase letters, digits and `-`, a limit outside 1 to [`MAX_STEP_LIMIT_S`]
/// seconds, or a corner that is no place in the picture.
pub fn parse_tag(info: &str) -> Result<Option<StepTag>, String> {
    let mut tokens = info.trim().split(',').map(str::trim);
    let lang = tokens.next().unwrap_or("");
    let rest: Vec<&str> = tokens.collect();
    if !rest
        .iter()
        .any(|t| t.starts_with("tutorial=") || *t == "tutorial")
    {
        return Ok(None);
    }
    if lang != "sh" {
        return Err(format!(
            "`{info}`: tutorial steps are `sh` fences (commands only, no `$ ` prompts)"
        ));
    }
    let no_id = || format!("`{info}`: `tutorial` needs a step id (`tutorial=<step-id>`)");
    let mut id: Option<&str> = None;
    let (mut optional, mut screenshot) = (false, false);
    let (mut limit, mut corner) = (None, None);
    for token in rest {
        match (token, token.split_once('=')) {
            (_, Some(("tutorial", value))) if id.is_none() => {
                let valid = value.starts_with(|c: char| c.is_ascii_lowercase())
                    && value
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
                if !valid {
                    return Err(format!(
                        "`{info}`: step id `{value}` must start with a lowercase letter and hold only \
                         lowercase letters, digits and `-`"
                    ));
                }
                id = Some(value);
            }
            ("tutorial", _) if id.is_none() => return Err(no_id()),
            ("optional", _) => optional = true,
            ("screenshot", _) => screenshot = true,
            (_, Some(("limit", value))) if limit.is_none() => {
                limit = Some(step_limit(value).ok_or_else(|| {
                    format!("`{info}`: `limit={value}` must be whole seconds, `1s` to `{MAX_STEP_LIMIT_S}s`")
                })?);
            }
            (_, Some(("corner", value))) if corner.is_none() => {
                corner = Some(step_corner(value).ok_or_else(|| {
                    format!(
                        "`{info}`: `corner={value}` must be `off`, `top-left`, `top-right`, `bottom-left` \
                         or `bottom-right`, with an optional width in percent of the picture \
                         (`bottom-right:{}`, {} to {})",
                        Corner::DEFAULT_PERCENT,
                        Corner::PERCENT_RANGE.start(),
                        Corner::PERCENT_RANGE.end()
                    )
                })?);
            }
            _ => return Err(format!("`{info}`: unknown or repeated token `{token}`")),
        }
    }
    id.map(|id| {
        Some(StepTag {
            id: id.to_string(),
            optional,
            screenshot,
            limit,
            corner,
        })
    })
    .ok_or_else(no_id)
}

/// `90s` as a time, or `None` when it is not whole seconds in range.
fn step_limit(value: &str) -> Option<Duration> {
    let digits = value.strip_suffix('s')?;
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let seconds = digits.parse::<u64>().ok()?;
    (1..=MAX_STEP_LIMIT_S)
        .contains(&seconds)
        .then(|| Duration::from_secs(seconds))
}

/// `off`, `<place>` or `<place>:<percent>` as a corner region, or `None` when it is neither.
fn step_corner(value: &str) -> Option<Option<Corner>> {
    if value == "off" {
        return Some(None);
    }
    let (place, percent) = match value.split_once(':') {
        Some((place, percent)) => (place, percent.parse().ok()?),
        None => (value, Corner::DEFAULT_PERCENT),
    };
    let at = CornerPlace::ALL
        .into_iter()
        .find(|at| at.name().replace('_', "-") == place)?;
    Corner::PERCENT_RANGE
        .contains(&percent)
        .then_some(Some(Corner { at, percent }))
}

/// Removes inline markdown a reader does not see: link targets, code ticks and emphasis marks.
/// Underscores stay, because they are part of method and file names.
#[must_use]
pub fn plain_text(markdown: &str) -> String {
    let mut out = String::with_capacity(markdown.len());
    let mut rest = markdown;
    while let Some(c) = rest.chars().next() {
        let mut taken = c.len_utf8();
        match c {
            '`' | '*' => {}
            '[' => {
                // `[text](target)`: keep the text. A bracket that starts no link is kept.
                if let Some((text, after)) = rest[1..].split_once("](")
                    && !text.contains(['[', ']'])
                    && let Some(end) = after.find(')')
                {
                    out.push_str(&plain_text(text));
                    taken = 1 + text.len() + 2 + end + 1;
                } else {
                    out.push(c);
                }
            }
            _ => out.push(c),
        }
        rest = &rest[taken..];
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The text of an ATX heading line (`## Step 1`), without its marks.
fn heading(line: &str) -> Option<String> {
    let text = line.trim_start_matches('#');
    let level = line.len() - text.len();
    ((1..=6).contains(&level) && text.starts_with(' ')).then(|| plain_text(text))
}

/// The tagged steps of a page, or `None` when the page has no `tutorial=` fence.
///
/// # Errors
///
/// `line N: ...` for a malformed tag, a line that is not a step, a step with no heading or no text
/// above it, a step with no commands, a repeated id, flags that differ between the fences of one
/// step, a plain `sh` fence beside tagged ones (its commands would be left out of the run), or an
/// unclosed fence.
pub fn tutorial_page(markdown: &str) -> Result<Option<TutorialPage>, String> {
    enum Fence {
        Step,
        Other,
    }
    let mut page_title = None;
    let mut section: Option<String> = None;
    // The last paragraph since the heading, and whether the next text line continues it.
    let mut paragraph = String::new();
    let mut open_paragraph = false;
    let mut steps: Vec<PageStep> = Vec::new();
    let mut plain_fence: Option<usize> = None;
    let mut fence: Option<Fence> = None;
    for (index, raw) in markdown.lines().enumerate() {
        let line = index + 1;
        let trimmed = raw.trim();
        if let Some(info) = trimmed.strip_prefix("```") {
            open_paragraph = false;
            if fence.take().is_some() {
                continue;
            }
            let Some(tag) = parse_tag(info).map_err(|e| format!("line {line}: {e}"))? else {
                if info.trim() == "sh" && plain_fence.is_none() {
                    plain_fence = Some(line);
                }
                fence = Some(Fence::Other);
                continue;
            };
            fence = Some(Fence::Step);
            if let Some(last) = steps.last()
                && last.id == tag.id
            {
                if (last.optional, last.screenshot, last.limit, last.corner)
                    != (tag.optional, tag.screenshot, tag.limit, tag.corner)
                {
                    return Err(format!(
                        "line {line}: the fences of step `{}` have different flags",
                        tag.id
                    ));
                }
                continue;
            }
            if let Some(earlier) = steps.iter().find(|s| s.id == tag.id) {
                return Err(format!(
                    "line {line}: step id `{}` is already used on line {}",
                    tag.id, earlier.line
                ));
            }
            let Some(title) = section.clone() else {
                return Err(format!("line {line}: step `{}` has no heading above it", tag.id));
            };
            let text = plain_text(&paragraph);
            if text.is_empty() {
                return Err(format!(
                    "line {line}: step `{}` has no text between its heading and its fence",
                    tag.id
                ));
            }
            steps.push(PageStep {
                id: tag.id,
                title,
                text,
                line,
                optional: tag.optional,
                screenshot: tag.screenshot,
                limit: tag.limit,
                corner: tag.corner,
                actions: Vec::new(),
            });
            continue;
        }
        match fence {
            Some(Fence::Step) => {
                if let (Some(action), Some(step)) = (parse_line(raw, line)?, steps.last_mut()) {
                    step.actions.push(action);
                }
            }
            Some(Fence::Other) => {}
            None => {
                if let Some(title) = heading(trimmed) {
                    page_title.get_or_insert_with(|| title.clone());
                    section = Some(title);
                    paragraph.clear();
                    open_paragraph = false;
                } else if trimmed.is_empty() {
                    open_paragraph = false;
                } else {
                    if !open_paragraph {
                        paragraph.clear();
                    }
                    paragraph.push_str(trimmed);
                    paragraph.push(' ');
                    open_paragraph = true;
                }
            }
        }
    }
    if fence.is_some() {
        return Err("a fence is not closed".to_string());
    }
    if steps.is_empty() {
        return Ok(None);
    }
    if let Some(line) = plain_fence {
        return Err(format!(
            "line {line}: a plain `sh` fence on a page with tutorial steps would not run; tag it \
             `sh,tutorial=<step-id>`, or make it a `text` fence"
        ));
    }
    if let Some(step) = steps.iter().find(|s| s.actions.is_empty()) {
        return Err(format!("line {}: step `{}` has no commands", step.line, step.id));
    }
    Ok(Some(TutorialPage {
        title: page_title.unwrap_or_default(),
        steps,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tutorial::tutorial_steps;

    const PAGE: &str = "# Tutorial: a *small* page\n\nIntro.\n\n## Step 1: a project\n\nOne.\n\nRun \
                        [the tool](../a.md) as `regia new`\nor **by hand**:\n\n\
                        ```sh,tutorial=new-project\nregia new \"A\"\ncd a\n```\n\n\
                        ```sh,tutorial=new-project\nregia agent call editor.play_state  # expect /mode == \"stopped\"\n```\n\n\
                        ```text\nanything\n```\n\n## Step 2: look\n\nSee it.\n\n\
                        ```sh,tutorial=look,optional,screenshot\nregia agent call editor.undo\n```\n";

    #[test]
    fn steps_take_their_title_and_text_from_the_page() {
        let page = tutorial_page(PAGE).expect("parses").expect("has steps");
        assert_eq!(page.title, "Tutorial: a small page");
        assert_eq!(page.steps.len(), 2, "{page:#?}");
        let first = &page.steps[0];
        assert_eq!(first.id, "new-project");
        assert_eq!(first.title, "Step 1: a project");
        assert_eq!(first.text, "Run the tool as regia new or by hand:");
        assert_eq!(first.line, 12);
        assert_eq!(first.actions.len(), 3, "both fences are one step");
        assert!(!first.optional && !first.screenshot);
        assert!(page.steps[1].optional && page.steps[1].screenshot);
        // The doc tests read the same commands.
        assert_eq!(tutorial_steps(PAGE).expect("parses").len(), 4);
    }

    #[test]
    fn a_step_can_have_a_limit_and_a_corner() {
        let tag = |flags: &str| {
            parse_tag(&format!("sh,tutorial=a{flags}"))
                .expect("parses")
                .expect("is tagged")
        };
        assert_eq!((tag("").limit, tag("").corner), (None, None));
        assert_eq!(tag(",limit=90s").limit, Some(Duration::from_secs(90)));
        assert_eq!(tag(",corner=off").corner, Some(None));
        assert_eq!(
            tag(",corner=top-left").corner,
            Some(Some(Corner {
                at: CornerPlace::TopLeft,
                percent: Corner::DEFAULT_PERCENT
            }))
        );
        assert_eq!(
            tag(",optional,corner=bottom-right:30").corner,
            Some(Some(Corner {
                at: CornerPlace::BottomRight,
                percent: 30
            }))
        );
    }

    #[test]
    fn a_page_without_tagged_fences_is_no_tutorial_page() {
        assert_eq!(
            tutorial_page("# A\n\nText.\n\n```sh\nregia new x\n```\n"),
            Ok(None)
        );
    }

    #[test]
    fn malformed_pages_name_their_line() {
        let step = |info: &str, body: &str| format!("# A\n\nText.\n\n```{info}\n{body}\n```\n");
        let ok = "regia agent call a.b";
        for (page, needle) in [
            (step("sh,tutorial=", ok), "step id"),
            (step("sh,tutorial", ok), "needs a step id"),
            (step("sh,tutorial=Big", ok), "step id `Big`"),
            (step("sh,tutorial=1-a", ok), "step id `1-a`"),
            (step("sh,tutorial=a,colour=red", ok), "unknown or repeated token"),
            (step("sh,tutorial=a,tutorial=b", ok), "unknown or repeated token"),
            (step("sh,tutorial=a,limit=90", ok), "whole seconds"),
            (step("sh,tutorial=a,limit=+9s", ok), "whole seconds"),
            (step("sh,tutorial=a,limit=0s", ok), "whole seconds"),
            (step("sh,tutorial=a,limit=3601s", ok), "whole seconds"),
            (
                step("sh,tutorial=a,limit=9s,limit=9s", ok),
                "unknown or repeated token",
            ),
            (step("sh,tutorial=a,corner=middle", ok), "`corner=middle`"),
            (step("sh,tutorial=a,corner=top_left", ok), "`corner=top_left`"),
            (step("sh,tutorial=a,corner=top-left:9", ok), "in percent"),
            (step("console,tutorial=a", ok), "`sh` fences"),
            (step("sh,tutorial=a", "echo hi"), "not a tutorial step"),
            (step("sh,tutorial=a", "# nothing"), "no commands"),
            (
                "# A\n\n```sh,tutorial=a\nregia agent call a.b\n```\n".into(),
                "no text",
            ),
            (
                "Text.\n\n```sh,tutorial=a\nregia agent call a.b\n```\n".into(),
                "no heading",
            ),
            (
                step("sh,tutorial=a", ok) + "\n```sh\nregia agent call a.c\n```\n",
                "would not run",
            ),
            (
                step("sh,tutorial=a", ok) + "\n```sh,tutorial=a,optional\nregia agent call a.c\n```\n",
                "different flags",
            ),
            (
                step("sh,tutorial=a", ok) + "\n```sh,tutorial=a,limit=5s\nregia agent call a.c\n```\n",
                "different flags",
            ),
        ] {
            let err = tutorial_page(&page).expect_err(needle);
            assert!(
                err.contains(needle) && err.starts_with("line "),
                "{needle}: {err}"
            );
        }
        let again = step("sh,tutorial=a", ok) + &step("sh,tutorial=b", ok) + &step("sh,tutorial=a", ok);
        let err = tutorial_page(&again).expect_err("a repeated id");
        assert!(err.contains("`a` is already used on line 5"), "{err}");
        assert!(
            tutorial_page("# A\n\nT.\n\n```sh,tutorial=a\n").is_err(),
            "unclosed"
        );
    }

    #[test]
    fn plain_text_keeps_names_and_brackets() {
        assert_eq!(
            plain_text("`editor.set_property` **▶ Play** ([a page](x.md)) [0, 1]"),
            "editor.set_property ▶ Play (a page) [0, 1]"
        );
    }
}
